use crate::{
    config::{Model, Settings},
    id, media,
    wire::Events,
};
use anyhow::{Result, ensure};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::{File, Permissions},
    io::Write,
    os::unix::{
        fs::{FileExt, OpenOptionsExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::unix::pipe,
    process::Command,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_INLINE_BYTES: usize = 32 * 1024;
pub const MAX_INLINE_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
struct Args {
    command: String,
    timeout_sec: Option<f64>,
    max_inline_bytes: Option<usize>,
}

pub struct Invocation {
    pub cwd: PathBuf,
    pub scratch: PathBuf,
    pub transcript: PathBuf,
    pub terminal: String,
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct Output {
    pub text: String,
    pub preview: Vec<u8>,
    pub spill: Option<Spill>,
    pub incomplete: bool,
    pub code: Option<i32>,
    pub cancelled: bool,
    pub seconds: f64,
    pub media: Vec<Value>,
}

pub struct Spill {
    pub path: PathBuf,
    total: usize,
    cap: usize,
}

impl Output {
    pub fn error(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    pub fn handoff(&self) -> Result<String> {
        ensure!(
            !self.incomplete,
            "output pipe was left open; wait for background writers or redirect their output"
        );
        if let Some(spill) = &self.spill {
            anyhow::bail!(
                "handoff is {} bytes, exceeding max_inline_bytes={}; shorten or redirect output or raise the budget (maximum {MAX_INLINE_BYTES})",
                spill.total,
                spill.cap
            );
        }
        Ok(model_text(&self.preview))
    }
}

fn model_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\0', "\\0")
}

#[derive(Default)]
struct Capture {
    preview: Vec<u8>,
    total: usize,
    spill: Option<(File, PathBuf)>,
}

impl Capture {
    fn push(&mut self, settings: &Settings, cap: usize, data: &[u8]) -> Result<()> {
        self.total += data.len();
        if self.spill.is_none() && self.total > cap {
            let path = settings.root.join("spills").join(format!("{}.log", id()));
            let mut file = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(&self.preview)?;
            self.spill = Some((file, path));
        }
        if let Some((file, _)) = &mut self.spill {
            file.write_all(data)?;
        }
        self.preview
            .extend_from_slice(&data[..data.len().min(cap - self.preview.len())]);
        Ok(())
    }

    fn finish(mut self, out: &mut Output) -> Result<()> {
        if let Some((file, path)) = self.spill {
            let cap = self.preview.len();
            let mut head = cap / 4;
            let tail_len = cap - head;
            while head > 0 && self.preview[head] & 0xc0 == 0x80 {
                head -= 1;
            }
            if let Some(i) = self.preview[..head].iter().rposition(|&b| b == b'\n')
                && i + 1 >= head / 2
            {
                head = i + 1;
            }
            self.preview.truncate(head);

            // Read one preceding byte to recognize an already aligned last line.
            let mut end = vec![0; tail_len + 1];
            file.read_exact_at(&mut end, (self.total - tail_len - 1) as u64)?;
            let mut tail = &end[1..];
            if end[0] != b'\n'
                && let Some(i) = tail.iter().position(|&b| b == b'\n')
                && i < tail_len / 2
            {
                tail = &tail[i + 1..];
            }
            while tail.first().is_some_and(|b| b & 0xc0 == 0x80) {
                tail = &tail[1..];
            }
            out.text = format!(
                "{}\n[truncated: showed {} of {} bytes; full output: {}]\n{}",
                model_text(&self.preview),
                head + tail.len(),
                self.total,
                path.display(),
                model_text(tail)
            );
            out.spill = Some(Spill {
                path,
                total: self.total,
                cap,
            });
        } else {
            out.text = model_text(&self.preview);
        }
        out.preview = self.preview;
        Ok(())
    }
}

struct Group(Option<Pid>);
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}

impl Invocation {
    pub async fn run(
        &self,
        settings: &Settings,
        model: &Model,
        args: Value,
        events: &Events,
        mcp: Option<&mcp_cli::Environment>,
    ) -> Result<Output> {
        let args: Args = serde_json::from_value(args)?;
        let limit = args
            .timeout_sec
            .map(Duration::try_from_secs_f64)
            .transpose()?;
        ensure!(
            limit.is_none_or(|d| !d.is_zero()),
            "timeout_sec must be positive"
        );
        let cap = args.max_inline_bytes.unwrap_or(DEFAULT_INLINE_BYTES);
        ensure!(
            cap <= MAX_INLINE_BYTES,
            "max_inline_bytes must be between 0 and {MAX_INLINE_BYTES}"
        );
        let media_dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&self.scratch)?;
        let start = Instant::now();
        let (writer, mut out) = pipe::pipe()?;
        let writer = writer.into_blocking_fd()?;
        let mut command = Command::new("bash");
        command.env_remove("AGENT_MCP_SOCKET");
        if let Some(mcp) = mcp {
            mcp.apply(&mut command);
        }
        let mut child = command
            .arg("-c")
            .arg(args.command)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .env("AGENT_SESSION", &self.transcript)
            .env("AGENT_SCRATCH", &self.scratch)
            .env("AGENT_MEDIA", media_dir.path())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        drop(command); // Close the parent's copies of the pipe writers.
        let pid = Pid::from_raw(child.id().unwrap() as i32);
        let mut group = Group(Some(pid));
        let mut capture = Capture::default();
        let mut result = Output::default();
        let read = async {
            let mut buf = [0; 8192];
            loop {
                let n = out.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<_, anyhow::Error>(());
                }
                events.chunk(&self.terminal, &buf[..n]);
                capture.push(settings, cap, &buf[..n])?;
            }
        };
        let mut diagnostic = String::new();
        {
            tokio::pin!(read);
            let mut drained = false;
            let deadline = async {
                match limit {
                    Some(d) => sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {result.cancelled = true; diagnostic.push_str("\nCommand cancelled"); break;}
                    _ = &mut deadline => {diagnostic.push_str("\nCommand timed out"); break;}
                    status = child.wait() => {
                        let status = status?;
                        group.0 = None;
                        result.code = status.code().or_else(|| status.signal().map(|s| 128+s));
                        break;
                    }
                    outcome = &mut read, if !drained => { outcome?; drained = true; }
                }
            }
            if group.0.is_some() {
                let _ = killpg(pid, Signal::SIGTERM);
                sleep(Duration::from_millis(150)).await;
                let _ = killpg(pid, Signal::SIGKILL);
                child.wait().await?;
                group.0 = None;
            }
            // A detached descendant can inherit the pipe. Never compact a partial read.
            if !drained {
                match timeout(Duration::from_millis(200), read).await {
                    Ok(done) => done?,
                    Err(_) => result.incomplete = true,
                }
            }
        }
        result.seconds = start.elapsed().as_secs_f64();
        capture.finish(&mut result)?;
        if !result.cancelled {
            result.media = media::collect(settings, model, media_dir.path(), &mut diagnostic)
                .unwrap_or_else(|e| {
                    diagnostic.push_str(&format!("\nCannot read AGENT_MEDIA: {e}"));
                    vec![]
                });
        }
        result.text.push_str(&diagnostic);
        Ok(result)
    }
}
