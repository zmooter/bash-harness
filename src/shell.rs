use crate::{
    config::{Model, Settings},
    id, media,
};
use anyhow::{Result, ensure};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::{File, Permissions},
    io::Write,
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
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

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_INLINE_BYTES: usize = 32 * 1024;
pub const SPILL_LIMIT_MIB: usize = 32;
const SPILL_LIMIT: usize = SPILL_LIMIT_MIB * 1024 * 1024;
const SIGTERM_GRACE: Duration = Duration::from_millis(150);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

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
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct Output {
    pub text: String,
    pub command_len: usize,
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

    pub fn handoff(&self) -> Result<&str> {
        let (summary, diagnostics) = self.text.split_at(self.command_len);
        let Some(code) = self.code else {
            // Timeout, cancellation or a Bash setup error precedes any media diagnostics.
            let reason = diagnostics
                .trim_start()
                .lines()
                .next()
                .unwrap_or("command did not exit normally");
            anyhow::bail!("{reason}");
        };
        ensure!(code == 0, "command exited with status {code}");
        ensure!(
            !self.incomplete,
            "output pipe was left open; wait for background writers or redirect their output"
        );
        if let Some(spill) = &self.spill {
            anyhow::bail!(
                "handoff is {} bytes, exceeding max_inline_bytes={}; shorten or redirect output or raise the budget",
                spill.total,
                spill.cap
            );
        }
        Ok(summary)
    }
}

fn model_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\0', "\\0")
}

fn is_utf8_cont(b: u8) -> bool {
    b & 0xc0 == 0x80
}

fn trim_head(bytes: &[u8], limit: usize) -> usize {
    let mut head = limit;
    let mut backed = 0;
    while head > 0 && backed < 3 && is_utf8_cont(bytes[head]) {
        head -= 1;
        backed += 1;
    }
    if let Some(i) = bytes[..head].iter().rposition(|&b| b == b'\n')
        && i + 1 >= head / 2
    {
        head = i + 1;
    }
    head
}

fn trim_tail(end: &[u8]) -> &[u8] {
    let Some((&prev, mut tail)) = end.split_first() else {
        return &[];
    };
    if prev != b'\n'
        && let Some(i) = tail.iter().position(|&b| b == b'\n')
        && i < tail.len() / 2
    {
        tail = &tail[i + 1..];
    }
    let mut skipped = 0;
    while skipped < 3 && tail.first().is_some_and(|&b| is_utf8_cont(b)) {
        tail = &tail[1..];
        skipped += 1;
    }
    tail
}

#[derive(Default)]
struct Capture {
    bytes: VecDeque<u8>,
    head: Vec<u8>,
    total: usize,
    spill: Option<(File, PathBuf)>,
}

impl Capture {
    fn push(&mut self, settings: &Settings, cap: usize, data: &[u8]) -> Result<()> {
        let offset = self.total;
        self.total += data.len();
        self.bytes.extend(data);
        if self.total <= cap {
            return Ok(());
        }
        if let Some((file, _)) = &mut self.spill {
            let n = data.len().min(SPILL_LIMIT.saturating_sub(offset));
            file.write_all(&data[..n])?;
        } else {
            let path = settings.root.join("spills").join(format!("{}.log", id()));
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            let bytes = self.bytes.make_contiguous();
            file.write_all(&bytes[..self.total.min(SPILL_LIMIT)])?;
            self.spill = Some((file, path));
            let head = trim_head(bytes, cap / 4);
            self.head.extend_from_slice(&bytes[..head]);
        }
        // The real tail may be beyond the spill limit. Keep one extra byte for line alignment.
        let keep = cap - cap / 4 + 1;
        self.bytes.drain(..self.bytes.len() - keep);
        Ok(())
    }

    fn finish(mut self, cap: usize, out: &mut Output) {
        if let Some((_, path)) = self.spill {
            let tail = trim_tail(self.bytes.make_contiguous());
            let saved = if self.total > SPILL_LIMIT {
                format!("partial log (first {SPILL_LIMIT} bytes)")
            } else {
                "full output".to_owned()
            };
            out.text = format!(
                "{}\n[truncated: showed {} of {} bytes; {saved}: {}]\n{}",
                model_text(&self.head),
                self.head.len() + tail.len(),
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
            out.text = model_text(self.bytes.make_contiguous());
        }
    }
}

struct KillGroupOnDrop(Option<Pid>);

impl Drop for KillGroupOnDrop {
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
        mcp: Option<&mcp_cli::Environment>,
    ) -> Result<Output> {
        let args: Args = serde_json::from_value(args)?;
        let limit = args
            .timeout_sec
            .map(Duration::try_from_secs_f64)
            .transpose()?
            .unwrap_or(DEFAULT_TIMEOUT);
        ensure!(!limit.is_zero(), "timeout_sec must be positive");
        let cap = args.max_inline_bytes.unwrap_or(DEFAULT_INLINE_BYTES);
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
        let mut group = KillGroupOnDrop(Some(pid));
        let mut capture = Capture::default();
        let mut result = Output::default();
        let read = async {
            let mut buf = [0; 8192];
            loop {
                let n = out.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<_, anyhow::Error>(());
                }
                capture.push(settings, cap, &buf[..n])?;
            }
        };
        let mut diagnostic = String::new();
        {
            let wait = async {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        result.cancelled = true;
                        diagnostic.push_str("\nCommand cancelled");
                    }
                    _ = sleep(limit) => {
                        diagnostic.push_str(&format!("\nCommand timed out after {}s", limit.as_secs_f64()));
                    }
                    status = child.wait() => {
                        let status = status?;
                        group.0.take();
                        result.code = status.code().or_else(|| status.signal().map(|s| 128 + s));
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                let _ = killpg(pid, Signal::SIGTERM);
                sleep(SIGTERM_GRACE).await;
                drop(group); // SIGKILL the group before reaping its leader.
                child.wait().await?;
                Ok(())
            };
            // Drain even during SIGTERM cleanup. Only bound the drain once the
            // foreground shell has exited: background writers may keep the pipe open.
            tokio::pin!(read, wait);
            tokio::select! {
                done = &mut read => { done?; wait.await?; }
                status = &mut wait => {
                    status?;
                    match timeout(PIPE_DRAIN_TIMEOUT, read).await {
                        Ok(done) => done?,
                        Err(_) => result.incomplete = true,
                    }
                }
            }
        }
        result.seconds = start.elapsed().as_secs_f64();
        capture.finish(cap, &mut result);
        if !result.cancelled {
            result.media = media::collect(settings, model, media_dir.path(), &mut diagnostic)
                .unwrap_or_else(|e| {
                    diagnostic.push_str(&format!("\nCannot read AGENT_MEDIA: {e}"));
                    vec![]
                });
        }
        // Only command output belongs in the handoff, not harness diagnostics.
        result.command_len = result.text.len();
        result.text.push_str(&diagnostic);
        Ok(result)
    }
}
