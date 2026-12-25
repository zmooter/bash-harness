use crate::{
    config::{Config, Settings},
    guidance, id,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    os::unix::fs::DirBuilderExt,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub step_one_guidance: String,
    pub tools: Vec<Value>,
    pub prompt_cache_key: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RequestUsage {
    pub model: String,
    pub input_tokens: usize,
}

pub fn input_tokens(usage: &Value) -> Option<usize> {
    usage["input_tokens"].as_u64()?.try_into().ok()
}

// Present on every completed step, even without a footer or usage data.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct StepEnd {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Item {
    pub item: Value,
    // On the first response item: measures the active prefix *before* this item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<StepEnd>,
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
    pub spill_path: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Handoff {
    pub compact_after: u64,
    pub compaction_id: String,
    pub seed: Value,
    pub context: StepEnd,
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
    Config {
        config: Config,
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
    Rewind {
        turn: u64,
        cursor_id: String,
    },
    TurnEnd {
        turn: u64,
        stop_reason: String,
        usage: Value,
    },
}

impl Record {
    pub fn turn(&self) -> Option<u64> {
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

    pub fn context(&self) -> Option<&StepEnd> {
        match self {
            Self::Item { data, .. } => data.context.as_ref(),
            Self::Compact { handoff, .. } => Some(&handoff.context),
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
    pub path: PathBuf,
    pub scratch: PathBuf,
    file: File,
    pub cwd: PathBuf,
    pub config: Config,
    pub turn: u64,
    pub step: u64,
    pub queue: VecDeque<Submission>,
    pub records: Vec<Record>,
    // Indices into the same ledger: ACP retains compacted history; the provider does not.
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
    let file = File::options().read(true).append(true).open(&path)?;
    file.try_lock().context("session already in use")?;
    Ok((path, file))
}

fn publish(path: &Path, records: &[Record]) -> Result<File> {
    let dir = path.parent().unwrap();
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
    let file = tmp.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(file)
}

impl Ledger {
    pub fn create(
        settings: &Settings,
        cwd: PathBuf,
        source: Option<(&Self, Option<&str>)>,
    ) -> Result<Self> {
        let sid = id();
        let path = settings.root.join("sessions").join(format!("{sid}.jsonl"));
        let records = if let Some((src, cursor)) = source {
            let end = match cursor {
                Some(cid) => src.cursor(cid)?,
                None => src.records.len(),
            };
            let mut prefix: Vec<_> = src.records[..end]
                .iter()
                .filter(|r| !matches!(r, Record::Queued { .. }))
                .cloned()
                .collect();
            if let Record::Meta { cwd: original, .. } = &mut prefix[0] {
                *original = cwd;
            }
            prefix
        } else {
            vec![Record::Meta {
                prefix: PromptPrefix::new(&sid, guidance::snapshot(settings, &cwd)?),
                cwd,
                config: settings.default.clone(),
            }]
        };
        let file = publish(&path, &records)?;
        Self::fold(settings, sid, path, file, records)
    }

    pub fn open(settings: &Settings, sid: &str) -> Result<Self> {
        let (path, mut file) = locked(&settings.root, sid)?;
        let mut reader = BufReader::new(&file);
        let mut records = Vec::new();
        let mut notices = vec![];
        let mut line = Vec::new();
        let mut offset = 0;
        let mut safe_end = 0;
        let mut unfinished = None;
        while reader.read_until(b'\n', &mut line)? != 0 {
            let rec: Record = match serde_json::from_slice(&line) {
                Ok(record) => record,
                Err(e) if (e.is_eof() || e.is_syntax()) && reader.fill_buf()?.is_empty() => {
                    file.set_len(offset)?;
                    file.sync_data()?;
                    notices.push("Trimmed a torn ledger line".into());
                    break;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("invalid ledger at byte {offset}"));
                }
            };
            if !line.ends_with(b"\n") {
                (&file).write_all(b"\n")?;
                file.sync_data()?;
                notices.push("Restored the missing ledger line terminator".into());
            }
            // A step end marks a recovery boundary even when usage was missing.
            if rec.context().is_some() {
                safe_end = records.len() + 1;
            }
            match &rec {
                Record::Item { turn, .. } => unfinished = Some(*turn),
                Record::TurnEnd { .. } => unfinished = None,
                _ => {}
            }
            records.push(rec);
            offset += line.len() as u64;
            line.clear();
        }
        if let Some(turn) = unfinished {
            // Drop the incomplete step but keep queue and title records written during it.
            let original_len = records.len();
            let tail = records.split_off(safe_end);
            records.extend(tail.into_iter().filter(|r| r.turn() != Some(turn)));
            notices.push(if records.len() < original_len {
                format!("Trimmed unfinished step from turn {turn}; workspace changes may remain")
            } else {
                format!("Marked interrupted turn {turn} as cancelled")
            });
            records.push(Record::TurnEnd {
                turn,
                stop_reason: "cancelled".into(),
                usage: Value::Null,
            });
            file = publish(&path, &records)?;
        }
        let mut ledger = Self::fold(settings, sid.into(), path, file, records)?;
        ledger.notices = notices;
        Ok(ledger)
    }

    fn fold(
        settings: &Settings,
        id: String,
        path: PathBuf,
        file: File,
        records: Vec<Record>,
    ) -> Result<Self> {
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
            path,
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
    pub fn last_input_tokens(&self) -> usize {
        self.history
            .iter()
            .rev()
            .find_map(|&i| match &self.records[i] {
                Record::Item { data, .. } => data.request.as_ref().map(|r| r.input_tokens),
                Record::TurnEnd { usage, .. } => input_tokens(usage),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn prefix(&self) -> &PromptPrefix {
        let Record::Meta { prefix, .. } = &self.records[0] else {
            unreachable!("fold requires session metadata")
        };
        prefix
    }

    fn apply(&mut self, rec: Record) {
        let i = self.records.len();
        if let Some(step) = rec.step() {
            self.step = self.step.max(step);
        }
        if let Some(turn) = rec.turn() {
            self.turn = self.turn.max(turn);
            self.history.push(i);
        }
        match &rec {
            Record::Meta { .. } | Record::Title { .. } => {}
            Record::Config { config } => self.config = config.clone(),
            Record::Queued { prompt } => self.queue.push_back(prompt.clone()),
            Record::Item { data, .. } => {
                if data.cursor_id.is_some()
                    && self
                        .queue
                        .front()
                        .is_some_and(|p| Some(&p.message_id) == data.message_id.as_ref())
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
            Record::Rewind { turn, .. } => {
                let before = |idx: &usize| self.records[*idx].turn().unwrap() < *turn;
                self.active.retain(before);
                self.history.retain(before);
            }
            Record::TurnEnd { .. } => {}
        }
        self.records.push(rec);
    }

    pub fn append(&mut self, rec: Record) -> Result<()> {
        let mut line = serde_json::to_vec(&rec)?;
        line.push(b'\n');
        let offset = self.file.metadata()?.len();
        if let Err(error) = self
            .file
            .write_all(&line)
            .and_then(|_| self.file.sync_data())
        {
            self.file.set_len(offset)?;
            return Err(error.into());
        }
        self.apply(rec);
        Ok(())
    }

    pub fn insert(&mut self, p: Submission, context: StepEnd) -> Result<()> {
        let data = Item {
            item: p.item,
            context: Some(context),
            message_id: Some(p.message_id),
            cursor_id: Some(p.cursor_id),
            idempotency_key: p.idempotency_key,
            ..Item::default()
        };
        self.append(Record::Item {
            turn: self.turn + 1,
            step: self.step + 1,
            data,
        })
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

    pub fn cursor(&self, cid: &str) -> Result<usize> {
        self.cursors_from(0)
            .find(|(_, c)| *c == cid)
            .map(|(i, _)| i)
            .context("unknown or expired cursor")
    }

    pub fn list(root: &Path, filter: Option<&Path>) -> Result<Value> {
        let mut sessions = Vec::new();
        for entry in fs::read_dir(root.join("sessions"))? {
            let path = entry?.path();
            if path.extension().is_none_or(|s| s != "jsonl") {
                continue;
            }
            let mut title = None;
            let mut cwd = None;
            for line in BufReader::new(File::open(&path)?).lines() {
                match serde_json::from_str::<Record>(&line?) {
                    Ok(Record::Meta { cwd: dir, .. }) => cwd = Some(dir),
                    Ok(Record::Title { title: t }) => title = Some(t),
                    _ => {}
                }
            }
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
        let scratch = root.join("scratch").join(sid);
        if scratch.exists() {
            fs::remove_dir_all(scratch)?;
        }
        fs::remove_file(path)?;
        Ok(())
    }
}
