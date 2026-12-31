use crate::{
    config::{Config, Settings},
    guidance,
    history::Transcript,
    id, input,
    media::Part,
    shell::{Output, ProcessGroup},
};
use acp::v2;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt},
    path::{Path, PathBuf},
    rc::Rc,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct Submission {
    pub message_id: String,
    pub cursor_id: String,
    pub idempotency_key: Option<String>,
    pub parts: Vec<Part>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub cwd: PathBuf,
    config: Config,
    instructions: String,
    pub step_one_guidance: String,
    pub tools: Vec<Value>,
    pub prompt_cache_key: String,
}

pub fn input_tokens(usage: &Value) -> Option<usize> {
    usage["input_tokens"].as_u64()?.try_into().ok()
}

// Preserve the provider item verbatim. Its local ID identifies either an ACP
// message or, for a function call, both the tool and its associated terminal.
#[derive(Clone, Serialize, Deserialize)]
pub struct ResponseItem {
    pub acp_id: String,
    pub preview_order: Option<usize>,
    pub item: Value,
}

impl ResponseItem {
    pub fn same_thought(left: &Value, right: &Value) -> bool {
        left["type"] == "reasoning" && right["type"] == "reasoning"
    }

    pub fn groups(items: &[Self]) -> impl Iterator<Item = &[Self]> {
        items.chunk_by(|a, b| Self::same_thought(&a.item, &b.item))
    }

    pub fn is_call(&self) -> bool {
        self.item["type"] == "function_call"
    }

    pub fn message_text(&self) -> impl Iterator<Item = &str> {
        let summary = &self.item["summary"];
        let parts = if self.item["type"] == "reasoning"
            && summary.as_array().is_some_and(|s| !s.is_empty())
        {
            summary
        } else {
            &self.item["content"]
        };
        parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str().or_else(|| part["refusal"].as_str()))
    }

    pub fn arguments(&self) -> Value {
        arguments(&self.item)
    }
}

pub fn arguments(item: &Value) -> Value {
    let raw = &item["arguments"];
    match raw.as_str() {
        Some(s) => serde_json::from_str(s).unwrap_or_default(),
        None => raw.clone(),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub call_id: String,
    pub terminal_id: String,
    pub output: Output,
    pub annotation: String,
}

impl CommandResult {
    pub fn text(&self) -> String {
        format!(
            "{}{}{}",
            self.output.text, self.output.diagnostics, self.annotation
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub compact_after: u64,
    pub compaction_id: String,
    pub terminal_id: String,
    pub heading: String,
    pub footer: String,
}

impl Handoff {
    // The result owns the text and attachments. A terminal ID survives branching
    // and identifies the call even with skipped siblings.
    pub fn source<'a>(&self, prior: &'a [Record]) -> Result<&'a Output> {
        prior
            .iter()
            .rev()
            .find_map(|record| match record {
                Record::Result { result, .. } if result.terminal_id == self.terminal_id => {
                    Some(&result.output)
                }
                _ => None,
            })
            .context("missing handoff result")
    }

    pub fn summary(&self, output: &Output) -> String {
        format!("{}{}", self.heading, output.text)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Meta(SessionMeta),
    Config {
        config: Config,
        instructions: String,
    },
    Title {
        title: String,
    },
    Queued {
        #[serde(flatten)]
        prompt: Rc<Submission>,
    },
    QueueCleared,
    Prompt {
        turn: u64,
        step: u64,
        #[serde(flatten)]
        prompt: Rc<Submission>,
        footer: String,
    },
    Response {
        cwd: PathBuf,
        turn: u64,
        step: u64,
        items: Rc<[ResponseItem]>,
        usage: Value,
        footer: Option<String>,
    },
    Result {
        turn: u64,
        step: u64,
        #[serde(flatten)]
        result: Rc<CommandResult>,
        footer: Option<String>,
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
            Self::Prompt { turn, .. }
            | Self::Response { turn, .. }
            | Self::Result { turn, .. }
            | Self::Compact { turn, .. }
            | Self::TurnEnd { turn, .. } => Some(*turn),
            _ => None,
        }
    }

    pub fn step(&self) -> Option<u64> {
        match self {
            Self::Prompt { step, .. }
            | Self::Response { step, .. }
            | Self::Result { step, .. }
            | Self::Compact { step, .. } => Some(*step),
            _ => None,
        }
    }

    pub fn footer(&self) -> Option<&str> {
        match self {
            Self::Prompt { footer, .. } => Some(footer),
            Self::Response { footer, .. } | Self::Result { footer, .. } => footer.as_deref(),
            Self::Compact { handoff, .. } => Some(&handoff.footer),
            _ => None,
        }
    }
}

pub struct Ledger {
    pub id: String,
    transcript: Option<Transcript>,
    pub scratch: PathBuf,
    file: File,
    // Durable length, including queue transitions folded directly into the FIFO.
    end: u64,
    // A selection made during a turn takes effect at its TurnEnd, even on recovery.
    selected: usize,
    config_index: usize,
    config_boundary: usize,
    pub turn: u64,
    pub step: u64,
    pub queue: VecDeque<Rc<Submission>>,
    pub receipts: HashMap<String, String>,
    pub records: Vec<Record>,
    // Ascending indices into `records`. ACP retains compacted history; the provider
    // does not. Both are stacks: later records only pop a suffix or push themselves.
    pub history: Vec<usize>,
    pub active: Vec<usize>,
    pub notices: Vec<String>,
    pub jobs: Vec<ProcessGroup>,
}

fn locked(root: &Path, sid: &str) -> Result<Option<(PathBuf, File)>> {
    // Session IDs are opaque to the client. Never use an unknown ID as a path.
    if !Uuid::parse_str(sid).is_ok_and(|uuid| uuid.to_string() == sid) {
        return Ok(None);
    }
    let path = root.join("sessions").join(format!("{sid}.jsonl"));
    let file = match File::options().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    file.try_lock().context("session already in use")?;
    // A delete or rewind may have unlinked this inode between open and lock.
    check_current(&file, &path)?;
    Ok(Some((path, file)))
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
    fn branch_prefix(&self, end: usize) -> Vec<Record> {
        let mut records = self.records[..end].to_vec();
        // Keep the current selection. A cut before the switch puts the
        // boundary after all retained responses, before any new ones.
        if self.selected >= end {
            records.push(self.records[self.selected].clone());
        }
        records
    }

    pub fn create(settings: &Settings, cwd: PathBuf) -> Result<Self> {
        let sid = id();
        let meta = Record::Meta(SessionMeta {
            step_one_guidance: guidance::snapshot(settings, &cwd)?,
            tools: vec![input::bash_tool()],
            prompt_cache_key: sid.clone(),
            instructions: input::instructions(&settings.default),
            cwd,
            config: settings.default.clone(),
        });
        Self::publish(settings, sid, vec![meta], None)
    }

    pub fn fork(&self, settings: &Settings, cwd: PathBuf, cursor: Option<&str>) -> Result<Self> {
        let end = match cursor {
            Some(cid) => self.cursor(cid)?,
            None => {
                ensure!(
                    self.open_turn().is_none(),
                    "fork during a turn requires a cursor"
                );
                self.records.len()
            }
        };
        let mut prefix = self.branch_prefix(end);
        // Copied messages are history, not submissions to the new session.
        for record in &mut prefix {
            if let Record::Prompt { prompt, .. } = record {
                Rc::make_mut(prompt).idempotency_key = None;
            }
        }
        if let Record::Meta(meta) = &mut prefix[0] {
            meta.cwd = cwd;
        }
        Self::publish(settings, id(), prefix, None)
    }

    pub fn open(settings: &Settings, sid: &str) -> Result<Self> {
        let (_, file) =
            locked(&settings.root, sid)?.ok_or_else(|| v2::Error::session_not_found(sid))?;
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
        ensure!(
            matches!(records.first(), Some(Record::Meta(_))),
            "missing session metadata"
        );
        let scratch = settings.root.join("scratch").join(&id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&scratch)?;
        let mut log = Self {
            id,
            transcript: None,
            end: file.metadata()?.len(),
            file,
            scratch,
            selected: 0,
            config_index: 0,
            config_boundary: 0,
            turn: 0,
            step: 0,
            queue: VecDeque::new(),
            receipts: HashMap::new(),
            records: vec![],
            history: vec![],
            active: vec![],
            notices: vec![],
            jobs: vec![],
        };
        for rec in records {
            log.apply(rec);
        }
        Ok(log)
    }

    fn selection(&self, index: usize) -> (&Config, &str) {
        match &self.records[index] {
            Record::Meta(meta) => (&meta.config, &meta.instructions),
            Record::Config {
                config,
                instructions,
            } => (config, instructions),
            _ => unreachable!("configuration index must point at a selection"),
        }
    }

    pub fn selected(&self) -> &Config {
        self.selection(self.selected).0
    }

    fn switch_pending(&self) -> bool {
        self.selected != self.config_index
    }

    pub fn config(&self) -> &Config {
        self.selection(self.config_index).0
    }

    pub fn instructions(&self) -> &str {
        self.selection(self.config_index).1
    }

    pub fn in_current_config(&self, index: usize) -> bool {
        index > self.config_boundary
    }

    // Compaction shortens active input, not the history of measurements. Rewind
    // removes both. A turn can also end with usage but no response items.
    pub fn last_input_tokens(&self) -> Option<usize> {
        self.measurement(false)
    }

    // Unlike the model's historical meter, ACP describes the current context.
    pub fn context_tokens(&self) -> Option<usize> {
        if self.switch_pending() {
            return None;
        }
        self.measurement(true)
    }

    fn measurement(&self, stop_at_compaction: bool) -> Option<usize> {
        self.history
            .iter()
            .rev()
            .take_while(|&&i| {
                self.in_current_config(i)
                    && (!stop_at_compaction || !matches!(self.records[i], Record::Compact { .. }))
            })
            .find_map(|&i| match &self.records[i] {
                Record::Response { usage, .. } | Record::TurnEnd { usage, .. } => {
                    input_tokens(usage)
                }
                _ => None,
            })
    }

    pub fn title(&self) -> Option<&str> {
        self.records.iter().rev().find_map(|record| match record {
            Record::Title { title } => Some(title.as_str()),
            _ => None,
        })
    }

    pub fn meta(&self) -> &SessionMeta {
        let Record::Meta(meta) = &self.records[0] else {
            unreachable!("fold requires session metadata")
        };
        meta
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
        match rec {
            Record::Config { .. } => self.selected = i,
            Record::Meta(_)
            | Record::Title { .. }
            | Record::Response { .. }
            | Record::Result { .. } => {}
            // No queue record belongs to history or to a branch. Move the
            // submission into the FIFO instead of keeping a second copy.
            Record::Queued { prompt } => return self.queue.push_back(prompt),
            Record::QueueCleared => return self.queue.clear(),
            Record::Prompt { ref prompt, .. } => {
                if let Some(key) = &prompt.idempotency_key {
                    self.receipts.insert(key.clone(), prompt.message_id.clone());
                }
                // Message IDs are unique, so a prompt consumes only its own queue entry.
                self.queue
                    .pop_front_if(|head| head.message_id == prompt.message_id);
            }
            Record::Compact { ref handoff, .. } => {
                self.active
                    .truncate(self.through(handoff.compact_after).len());
            }
            Record::TurnEnd { .. } => {
                // A turn ends at its last complete step. Live turns only end there;
                // recovery ends an interrupted one after a partial step.
                let partial = |idx: &usize| {
                    let record = &self.records[*idx];
                    record.step().is_some() && record.footer().is_none()
                };
                for view in [&mut self.active, &mut self.history] {
                    while view.pop_if(|idx| partial(idx)).is_some() {}
                }
            }
        }
        if let Some(step) = rec.step() {
            self.active.push(i);
            self.step = self.step.max(step);
        }
        if let Some(turn) = rec.turn() {
            self.turn = self.turn.max(turn);
            self.history.push(i);
        }
        self.records.push(rec);
        if self.switch_pending() && self.open_turn().is_none() {
            self.config_index = self.selected;
            self.config_boundary = i;
        }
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

    pub fn user_record(&self, p: Rc<Submission>) -> Record {
        let step = self.step + 1;
        let mut footer = input::step_footer(self.config(), step, self.last_input_tokens());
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
        Record::Prompt {
            turn: self.turn + 1,
            step,
            prompt: p,
            footer,
        }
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
                Record::Prompt { prompt, .. } => Some((i, prompt.cursor_id.as_str())),
                _ => None,
            })
    }

    pub fn cursor(&self, cid: &str) -> Result<usize> {
        self.cursors_from(0)
            .find(|(_, c)| *c == cid)
            .map(|(i, _)| i)
            .context("unknown or expired cursor")
    }

    pub fn transcript(&mut self, settings: &Settings) -> Result<File> {
        // Discard a partially written cache on any error; retry from the ledger.
        let mut transcript = match self.transcript.take() {
            Some(t) => t,
            None => Transcript::new()?,
        };
        let reader = transcript.reader(&self.records, self.step, &settings.root)?;
        self.transcript = Some(transcript);
        Ok(reader)
    }

    pub fn configure(&mut self, config: Config) -> Result<()> {
        let instructions = input::instructions(&config);
        self.append(Record::Config {
            config,
            instructions,
        })
    }

    pub fn rewind(&mut self, settings: &Settings, end: usize) -> Result<()> {
        let mut records = self.branch_prefix(end);
        // The title belongs to the session, not the conversation.
        records.extend(
            self.records[end..]
                .iter()
                .rfind(|r| matches!(r, Record::Title { .. }))
                .cloned(),
        );

        let mut new = Self::publish(settings, self.id.clone(), records, Some(self))?;
        // The active session remembers *all* insertions until close. Reopening
        // rebuilds this index from just the messages that survived the cut.
        new.receipts = std::mem::take(&mut self.receipts);
        *self = new;
        Ok(())
    }

    // Create, fork and rewind all publish a fully folded ledger.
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
        let Some((path, _lock)) = locked(root, sid)? else {
            return Ok(());
        };
        // Keep the ledger until its scratch is gone, so a failure can be retried.
        match fs::remove_dir_all(root.join("scratch").join(sid)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        fs::remove_file(path)?;
        Ok(())
    }
}
