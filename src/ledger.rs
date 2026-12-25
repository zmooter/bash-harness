use crate::{
    config::{Config, Settings},
    guidance,
    history::Transcript,
    id, responses,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct Submission {
    pub message_id: String,
    pub cursor_id: String,
    pub idempotency_key: Option<String>,
    pub item: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PromptPrefix {
    pub instructions: String,
    pub step_one_guidance: String,
    pub tools: Vec<Value>,
    pub prompt_cache_key: String,
}

pub fn input_tokens(usage: &Value) -> Option<usize> {
    usage["input_tokens"].as_u64()?.try_into().ok()
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Item {
    pub item: Value,
    // On the first response item: measures the active prefix *before* this item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<usize>,
    // A rendered footer marks the last record of a complete step, even without usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_path: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub compact_after: u64,
    pub compaction_id: String,
    pub seed: Value,
    pub footer: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Meta {
        cwd: PathBuf,
        config: Config,
        #[serde(flatten)]
        prefix: PromptPrefix,
    },
    Title {
        title: String,
    },
    Queued {
        #[serde(flatten)]
        prompt: Submission,
    },
    Item {
        turn: u64,
        step: u64,
        #[serde(flatten)]
        data: Item,
    },
    Compact {
        turn: u64,
        step: u64,
        #[serde(flatten)]
        handoff: Handoff,
    },
    TurnEnd {
        turn: u64,
        stop_reason: String,
        usage: Value,
    },
}

impl Record {
    // Set on the records that make up a turn, which are also the ACP history.
    fn turn(&self) -> Option<u64> {
        match self {
            Self::Item { turn, .. } | Self::Compact { turn, .. } | Self::TurnEnd { turn, .. } => {
                Some(*turn)
            }
            _ => None,
        }
    }

    pub fn step(&self) -> Option<u64> {
        match self {
            Self::Item { step, .. } | Self::Compact { step, .. } => Some(*step),
            _ => None,
        }
    }

    pub fn footer(&self) -> Option<&str> {
        match self {
            Self::Item { data, .. } => data.footer.as_deref(),
            Self::Compact { handoff, .. } => Some(&handoff.footer),
            _ => None,
        }
    }

    pub fn input(&self) -> &Value {
        match self {
            Self::Item { data, .. } => &data.item,
            Self::Compact { handoff, .. } => &handoff.seed,
            _ => unreachable!("only items and seeds are active"),
        }
    }
}

pub struct Ledger {
    pub id: String,
    transcript: Transcript,
    pub scratch: PathBuf,
    file: File,
    // The file holds exactly `records`, in `end` bytes.
    end: u64,
    pub cwd: PathBuf,
    pub config: Config,
    pub turn: u64,
    pub step: u64,
    pub queue: VecDeque<Submission>,
    pub records: Vec<Record>,
    // Ascending indices into `records`. ACP retains compacted history; the provider
    // does not. Both are stacks: later records only pop a suffix or push themselves.
    pub history: Vec<usize>,
    pub active: Vec<usize>,
    pub notices: Vec<String>,
}

fn locked(root: &Path, sid: &str) -> Result<(PathBuf, File)> {
    ensure!(
        Uuid::parse_str(sid)?.to_string() == sid,
        "invalid session ID"
    );
    let path = root.join("sessions").join(format!("{sid}.jsonl"));
    let file = File::options().read(true).write(true).open(&path)?;
    file.try_lock().context("session already in use")?;
    // A delete or rewind may have unlinked this inode between open and lock.
    check_current(&file, &path)?;
    Ok((path, file))
}

fn check_current(file: &File, path: &Path) -> Result<()> {
    let held = file.metadata()?;
    let current = fs::metadata(path)?;
    ensure!(
        (held.dev(), held.ino()) == (current.dev(), current.ino()),
        "ledger replaced; reopen the session"
    );
    Ok(())
}

// Only newline-terminated records count. Listing ignores a torn tail;
// opening under lock also truncates it at the returned offset.
fn scan(file: &File, mut visit: impl FnMut(&[u8]) -> Result<()>) -> Result<Option<u64>> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut end = 0;
    while reader.read_until(b'\n', &mut line)? != 0 {
        if !line.ends_with(b"\n") {
            return Ok(Some(end));
        }
        visit(&line).with_context(|| format!("invalid ledger at byte {end}"))?;
        end += line.len() as u64;
        line.clear();
    }
    Ok(None)
}

fn stage(dir: &Path, records: &[Record]) -> Result<NamedTempFile> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.as_file().try_lock()?;
    {
        let mut writer = BufWriter::new(&mut tmp);
        for rec in records {
            serde_json::to_writer(&mut writer, rec)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

impl Ledger {
    // A queued submission is already represented by its user item once consumed.
    // Copying the queue record alone could resurrect a discarded prompt on resume.
    fn branch_prefix(&self, end: usize) -> Vec<Record> {
        self.records[..end]
            .iter()
            .filter(|r| !matches!(r, Record::Queued { .. }))
            .cloned()
            .collect()
    }

    pub fn create(settings: &Settings, cwd: PathBuf) -> Result<Self> {
        let sid = id();
        let meta = Record::Meta {
            prefix: PromptPrefix::new(&sid, guidance::snapshot(settings, &cwd)?, &settings.default),
            cwd,
            config: settings.default.clone(),
        };
        Self::publish(settings, sid, vec![meta], None)
    }

    pub fn fork(&self, settings: &Settings, cwd: PathBuf, cursor: Option<&str>) -> Result<Self> {
        let end = match cursor {
            Some(cid) => self.cursor(cid)?,
            None => self.records.len(),
        };
        let mut prefix = self.branch_prefix(end);
        if let Record::Meta { cwd: original, .. } = &mut prefix[0] {
            *original = cwd;
        }
        Self::publish(settings, id(), prefix, None)
    }

    pub fn open(settings: &Settings, sid: &str) -> Result<Self> {
        let (_, file) = locked(&settings.root, sid)?;
        let mut records = Vec::new();
        let torn = scan(&file, |line| {
            records.push(serde_json::from_slice(line)?);
            Ok(())
        })?;
        if let Some(end) = torn {
            file.set_len(end)?;
            file.sync_data()?;
        }
        let mut log = Self::fold(settings, sid.into(), file, records)?;
        if torn.is_some() {
            log.notices.push("Trimmed a torn ledger line".into());
        }
        // Recovery is an ordinary write: ending the interrupted turn drops its
        // partial step from both views and leaves every other record in place.
        if let Some(turn) = log.open_turn() {
            let active = log.active.len();
            log.append(Record::TurnEnd {
                turn,
                stop_reason: "cancelled".into(),
                usage: Value::Null,
            })?;
            log.notices.push(if log.active.len() < active {
                format!("Dropped unfinished step from turn {turn}; workspace changes may remain")
            } else {
                format!("Marked interrupted turn {turn} as cancelled")
            });
        }
        Ok(log)
    }

    fn fold(settings: &Settings, id: String, file: File, records: Vec<Record>) -> Result<Self> {
        let Some(Record::Meta { cwd, config, .. }) = records.first() else {
            anyhow::bail!("missing session metadata")
        };
        let scratch = settings.root.join("scratch").join(&id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&scratch)?;
        let mut log = Self {
            id,
            transcript: Transcript::default(),
            end: file.metadata()?.len(),
            file,
            scratch,
            cwd: cwd.clone(),
            config: config.clone(),
            turn: 0,
            step: 0,
            queue: VecDeque::new(),
            records: vec![],
            history: vec![],
            active: vec![],
            notices: vec![],
        };
        for rec in records {
            log.apply(rec);
        }
        Ok(log)
    }

    // Compaction shortens active input, not the history of measurements. Rewind
    // removes both. A turn can also end with usage but no response items.
    pub fn last_input_tokens(&self) -> Option<usize> {
        self.history
            .iter()
            .rev()
            .find_map(|&i| match &self.records[i] {
                Record::Item { data, .. } => data.input_tokens,
                Record::TurnEnd { usage, .. } => input_tokens(usage),
                _ => None,
            })
    }

    pub fn title(&self) -> Option<&str> {
        self.records.iter().rev().find_map(|record| match record {
            Record::Title { title } => Some(title.as_str()),
            _ => None,
        })
    }

    pub fn prefix(&self) -> &PromptPrefix {
        let Record::Meta { prefix, .. } = &self.records[0] else {
            unreachable!("fold requires session metadata")
        };
        prefix
    }

    // The last turn stays open until its end is recorded.
    fn open_turn(&self) -> Option<u64> {
        match &self.records[*self.history.last()?] {
            Record::TurnEnd { .. } => None,
            record => record.turn(),
        }
    }

    fn apply(&mut self, rec: Record) {
        let i = self.records.len();
        match &rec {
            Record::Meta { .. } | Record::Title { .. } => {}
            Record::Queued { prompt } => self.queue.push_back(prompt.clone()),
            Record::Item { data, .. } => {
                // Message IDs are unique, so only the queued prompt's own item matches.
                if let Some(head) = self.queue.front()
                    && Some(&head.message_id) == data.message_id.as_ref()
                {
                    self.queue.pop_front();
                }
                self.active.push(i);
            }
            Record::Compact { handoff, .. } => {
                self.active
                    .truncate(self.through(handoff.compact_after).len());
                self.active.push(i);
            }
            Record::TurnEnd { .. } => {
                // A turn ends at its last complete step. Live turns only end there;
                // recovery ends an interrupted one after a partial step.
                let partial = |idx: &usize| {
                    let record = &self.records[*idx];
                    matches!(record, Record::Item { .. }) && record.footer().is_none()
                };
                for view in [&mut self.active, &mut self.history] {
                    while view.pop_if(|idx| partial(idx)).is_some() {}
                }
            }
        }
        if let Some(step) = rec.step() {
            self.step = self.step.max(step);
        }
        if let Some(turn) = rec.turn() {
            self.turn = self.turn.max(turn);
            self.history.push(i);
        }
        self.records.push(rec);
    }

    // Do not overwrite an external edit or append after a failed rollback.
    fn check_length(&self) -> Result<()> {
        ensure!(
            self.file.metadata()?.len() == self.end,
            "ledger length changed; reopen the session"
        );
        Ok(())
    }

    pub fn append(&mut self, rec: Record) -> Result<()> {
        let mut line = serde_json::to_vec(&rec)?;
        line.push(b'\n');
        self.check_length()?;
        if let Err(error) = self
            .file
            .write_all_at(&line, self.end)
            .and_then(|_| self.file.sync_data())
        {
            // Sync the truncation too: otherwise a crash could resurrect a
            // record that was reported as failed and never applied.
            self.file
                .set_len(self.end)
                .and_then(|()| self.file.sync_data())
                .with_context(|| format!("failed to roll back ledger append after: {error}"))?;
            return Err(error.into());
        }
        self.end += line.len() as u64;
        self.apply(rec);
        Ok(())
    }

    // Publish live snapshots from the same saved items used for replay.
    pub fn record_item(&mut self, step: u64, data: Item) -> Result<&Item> {
        self.append(Record::Item {
            turn: self.turn,
            step,
            data,
        })?;
        let Some(Record::Item { data, .. }) = self.records.last() else {
            unreachable!("just appended an item")
        };
        Ok(data)
    }

    pub fn finish_turn(&mut self, reason: &str, usage: Value) -> Result<()> {
        // Only recovery may close a turn in the middle of a step.
        ensure!(
            self.active
                .last()
                .is_some_and(|&i| self.records[i].footer().is_some()),
            "cannot finish a turn with an incomplete step"
        );
        self.append(Record::TurnEnd {
            turn: self.turn,
            stop_reason: reason.into(),
            usage,
        })
    }

    pub fn user_record(&self, p: Submission) -> Record {
        let step = self.step + 1;
        let mut footer = responses::step_footer(&self.config, step, self.last_input_tokens());
        // Recovery keeps the interrupted step number but removes it from active input.
        if self
            .active
            .last()
            .is_some_and(|&i| self.records[i].step() != Some(self.step))
        {
            footer = format!(
                "[Step {} was interrupted. Commands may have changed the workspace; check before repeating them.]\n{footer}",
                self.step
            );
        }
        let data = Item {
            item: p.item,
            footer: Some(footer),
            message_id: Some(p.message_id),
            cursor_id: Some(p.cursor_id),
            idempotency_key: p.idempotency_key,
            ..Item::default()
        };
        Record::Item {
            turn: self.turn + 1,
            step,
            data,
        }
    }

    pub fn duplicate(&self, key: &str) -> Option<&str> {
        self.queue
            .iter()
            .find(|p| p.idempotency_key.as_deref() == Some(key))
            .map(|p| p.message_id.as_str())
            .or_else(|| {
                self.history.iter().find_map(|&i| match &self.records[i] {
                    Record::Item { data, .. } if data.idempotency_key.as_deref() == Some(key) => {
                        data.message_id.as_deref()
                    }
                    _ => None,
                })
            })
    }

    // Active step numbers are monotonic, but not necessarily contiguous.
    pub fn through(&self, step: u64) -> &[usize] {
        let end = self
            .active
            .partition_point(|&i| self.records[i].step().unwrap() <= step);
        &self.active[..end]
    }

    pub fn cursors_from(&self, start: usize) -> impl Iterator<Item = (usize, &str)> {
        self.active[start..]
            .iter()
            .filter_map(|&i| match &self.records[i] {
                Record::Item { data, .. } => Some((i, data.cursor_id.as_deref()?)),
                _ => None,
            })
    }

    fn cursor(&self, cid: &str) -> Result<usize> {
        self.cursors_from(0)
            .find(|(_, c)| *c == cid)
            .map(|(i, _)| i)
            .context("unknown or expired cursor")
    }

    pub fn transcript(&mut self, settings: &Settings) -> Result<File> {
        self.transcript
            .reader(&self.records, self.step, &settings.root)
    }

    // Before the first prompt there is no provider history to invalidate. Replace
    // the metadata and frozen instructions together, not as replayable switches.
    pub fn configure(&mut self, settings: &Settings, config: Config) -> Result<()> {
        ensure!(
            self.turn == 0,
            "This session is locked to model {:?} and effort {:?}. Start a new session or fork/rewind before the first prompt to change them.",
            self.config.model,
            self.config.effort
        );
        let mut records = self.records.clone();
        records[0] = Record::Meta {
            cwd: self.cwd.clone(),
            prefix: PromptPrefix::new(&self.id, self.prefix().step_one_guidance.clone(), &config),
            config,
        };
        self.replace(settings, records)
    }

    pub fn rewind(&mut self, settings: &Settings, cursor: &str) -> Result<()> {
        ensure!(self.queue.is_empty(), "cannot rewind with queued prompts");
        let end = self.cursor(cursor)?;
        let mut records = self.branch_prefix(end);
        // The title belongs to the session, not the conversation.
        records.extend(
            self.records[end..]
                .iter()
                .filter(|r| matches!(r, Record::Title { .. }))
                .cloned(),
        );

        self.replace(settings, records)
    }

    fn replace(&mut self, settings: &Settings, records: Vec<Record>) -> Result<()> {
        *self = Self::publish(settings, self.id.clone(), records, Some(self))?;
        Ok(())
    }

    // Create, fork, configure and rewind all publish a fully folded ledger.
    // Keep both locks across replacement. After rename, never report failure
    // to the caller: the new file is authoritative even if directory sync fails.
    fn publish(
        settings: &Settings,
        sid: String,
        records: Vec<Record>,
        previous: Option<&Self>,
    ) -> Result<Self> {
        let dir = settings.root.join("sessions");
        let path = dir.join(format!("{sid}.jsonl"));
        let directory = File::open(&dir)?;
        let (file, tmp) = stage(&dir, &records)?.into_parts();
        let mut log = Self::fold(settings, sid, file, records)?;
        if let Some(old) = previous {
            check_current(&old.file, &path)?;
            old.check_length()?;
        }
        tmp.persist(&path)?;
        if let Err(error) = directory.sync_all() {
            log.notices.push(format!(
                "Published ledger, but could not sync its directory: {error}"
            ));
        }
        Ok(log)
    }

    pub fn list(root: &Path, filter: Option<&Path>) -> Result<Value> {
        let mut sessions = Vec::new();
        for entry in fs::read_dir(root.join("sessions"))? {
            let path = entry?.path();
            if path.extension().is_none_or(|s| s != "jsonl") {
                continue;
            }
            // Deserialize just the two top-level fields we need. Don't allocate
            // the entire conversation to populate a session picker.
            #[derive(Deserialize)]
            struct Info {
                cwd: Option<PathBuf>,
                title: Option<String>,
            }
            let mut title = None;
            let mut cwd = None;
            let file = match File::open(&path) {
                Ok(file) => file,
                // Another process can delete a session while we list.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            scan(&file, |line| {
                if let Ok(info) = serde_json::from_slice::<Info>(line) {
                    if info.cwd.is_some() {
                        cwd = info.cwd;
                    }
                    if info.title.is_some() {
                        title = info.title;
                    }
                }
                Ok(())
            })?;
            if let Some(dir) = cwd
                && filter.is_none_or(|f| f == dir)
            {
                sessions.push(
                    json!({"sessionId":path.file_stem().unwrap().to_str(),"cwd":dir,"title":title}),
                );
            }
        }
        Ok(json!({"sessions":sessions}))
    }

    pub fn delete(root: &Path, sid: &str) -> Result<()> {
        let (path, _lock) = locked(root, sid)?;
        // Keep the ledger until its scratch is gone, so a failure can be retried.
        match fs::remove_dir_all(root.join("scratch").join(sid)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        fs::remove_file(path)?;
        Ok(())
    }
}
