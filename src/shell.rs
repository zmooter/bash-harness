use crate::{
    config::{Config, Settings},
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
    os::fd::AsRawFd,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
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
    compact_after: Option<u64>,
}

pub struct Invocation {
    pub config: Config,
    pub cwd: PathBuf,
    pub scratch: PathBuf,
    pub transcript: File,
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct Output {
    pub text: String,
    pub spill_path: Option<PathBuf>,
    command_len: usize,
    incomplete: bool,
    raw: Vec<u8>,
    overflow: Option<(usize, usize)>,
    pub code: Option<i32>,
    pub cancelled: bool,
    pub seconds: f64,
    pub media: Vec<Value>,
}

impl Output {
    pub fn error(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    pub fn skipped() -> Self {
        Self {
            cancelled: true,
            ..Self::error("Skipped: batch stopped".into())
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
        if let Some((total, cap)) = self.overflow {
            anyhow::bail!(
                "handoff is {total} bytes, exceeding max_inline_bytes={cap}; shorten or redirect output or raise the budget"
            );
        }
        Ok(summary)
    }

    fn spill_note(&self, total: usize) -> String {
        let Some(path) = &self.spill_path else {
            return "Could not save command output".into();
        };
        let path = path.display();
        if total > SPILL_LIMIT {
            format!("partial log (first {SPILL_LIMIT} bytes): {path}")
        } else if self.incomplete || self.code.is_none() {
            format!("partial log: {path}")
        } else {
            format!("full output: {path}")
        }
    }

    pub fn abort_compaction(&mut self, settings: &Settings, reason: &anyhow::Error) {
        let spills = settings.root.join("spills");
        self.text = format!("Compaction aborted: {reason}");
        self.command_len = 0;
        self.media.clear();
        let raw = std::mem::take(&mut self.raw);
        // Overflow already streamed to disk. Otherwise save the original bytes,
        // not the display text (which escapes NULs and replaces invalid UTF-8).
        let total = if let Some((total, _)) = self.overflow {
            total
        } else if !raw.is_empty() {
            self.spill_path = spill(&spills, &raw).and_then(keep_spill);
            raw.len()
        } else {
            return;
        };
        self.text
            .push_str(&format!("\n[{}]", self.spill_note(total)));
    }
}

// Logging is best-effort. Failure must not kill a running command or mask
// a rejected handoff. Dropping a failed tempfile removes the partial log.
fn spill(dir: &Path, bytes: &[u8]) -> Option<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(&id())
        .rand_bytes(0)
        .suffix(".log")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(dir)
        .ok()?;
    file.write_all(&bytes[..bytes.len().min(SPILL_LIMIT)])
        .ok()?;
    Some(file)
}

fn keep_spill(file: NamedTempFile) -> Option<PathBuf> {
    Some(file.keep().ok()?.1)
}

fn model_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\0', "\\0")
}

fn is_utf8_cont(b: u8) -> bool {
    b & 0xc0 == 0x80
}

fn trim_head(bytes: &[u8], limit: usize) -> usize {
    let mut head = limit;
    while head > limit.saturating_sub(3) && is_utf8_cont(bytes[head]) {
        head -= 1;
    }
    if let Some(i) = bytes[..head].iter().rposition(|&b| b == b'\n')
        && i + 1 >= head / 2
    {
        head = i + 1;
    }
    head
}

fn trim_tail(end: &[u8]) -> &[u8] {
    let Some((&prev, tail)) = end.split_first() else {
        return &[];
    };
    if prev == b'\n' {
        return tail;
    }
    if let Some(i) = tail.iter().position(|&b| b == b'\n')
        && i < tail.len() / 2
    {
        return &tail[i + 1..];
    }
    let skip = tail
        .iter()
        .take(3)
        .take_while(|&&b| is_utf8_cont(b))
        .count();
    &tail[skip..]
}

#[derive(Default)]
struct Capture {
    cap: usize,
    total: usize,
    // All bytes until the first overflow; then only the rolling tail.
    bytes: VecDeque<u8>,
    head: Vec<u8>,
    spill: Option<NamedTempFile>,
}

impl Capture {
    fn push(&mut self, dir: &Path, data: &[u8]) {
        let offset = self.total;
        self.total += data.len();
        self.bytes.extend(data);
        if self.total <= self.cap {
            return;
        }
        if offset <= self.cap {
            // Crossed the inline limit: spill the buffered prefix exactly once.
            let bytes = self.bytes.make_contiguous();
            self.spill = spill(dir, bytes);
            self.head = bytes[..trim_head(bytes, self.cap / 4)].to_vec();
        } else if offset < SPILL_LIMIT
            && let Some(file) = &mut self.spill
        {
            let n = data.len().min(SPILL_LIMIT - offset);
            if file.write_all(&data[..n]).is_err() {
                self.spill = None;
            }
        }
        // The actual tail can be beyond the spill limit. Keep one extra byte
        // so trim_tail knows whether it starts on a line boundary.
        let keep = self.cap - self.cap / 4 + 1;
        self.bytes.drain(..self.bytes.len() - keep);
    }

    fn finish(mut self, out: &mut Output, compact: bool) {
        if self.total <= self.cap {
            out.text = model_text(self.bytes.make_contiguous());
            if compact {
                out.raw = self.bytes.into();
            }
            return;
        }
        out.overflow = Some((self.total, self.cap));
        out.spill_path = self.spill.and_then(keep_spill);
        if compact {
            return;
        }
        let saved = out.spill_note(self.total);
        let tail = trim_tail(self.bytes.make_contiguous());
        out.text = format!(
            "{}\n[truncated: showed {} of {} bytes; {saved}]\n{}",
            model_text(&self.head),
            self.head.len() + tail.len(),
            self.total,
            model_text(tail)
        );
    }
}

struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }

    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Invocation {
    pub async fn run(
        &self,
        settings: &Settings,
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
        let spills = settings.root.join("spills");
        let media_dir = tempfile::Builder::new()
            .prefix(".media-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&settings.root)?;
        let start = Instant::now();
        let (writer, mut out) = pipe::pipe()?;
        let writer = writer.into_blocking_fd()?;
        let mut command = Command::new("bash");
        command.env_remove("AGENT_MCP_SOCKET");
        if let Some(mcp) = mcp {
            mcp.apply(&mut command);
        }
        let fd = self.transcript.as_raw_fd();
        // SAFETY: only async-signal-safe fcntl in the child. The reader lives
        // through spawn. Neither it nor the writer leaks into unrelated execs.
        unsafe {
            command.pre_exec(move || {
                if nix::libc::fcntl(fd, nix::libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .arg("-c")
            .arg(args.command)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .env("AGENT_SESSION", format!("/proc/self/fd/{fd}"))
            .env("AGENT_SCRATCH", &self.scratch)
            .env("AGENT_MEDIA", media_dir.path())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        drop(command); // Close the parent's copies of the pipe writers.
        let pid = Pid::from_raw(child.id().expect("new child has a PID") as i32);
        // Declared after `child` so drop kills the process group before `child` is reaped.
        let mut group = ProcessGroup(Some(pid));
        let mut capture = Capture {
            cap,
            ..Capture::default()
        };
        let mut result = Output::default();
        let mut diagnostic = String::new();
        {
            let read = async {
                let mut buf = [0; 8192];
                loop {
                    let n = out.read(&mut buf).await?;
                    if n == 0 {
                        return Ok::<_, anyhow::Error>(());
                    }
                    capture.push(&spills, &buf[..n]);
                }
            };
            let wait = async {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        result.cancelled = true;
                        diagnostic.push_str("\nCommand cancelled");
                    }
                    status = child.wait() => {
                        let status = status?;
                        group.disarm();
                        result.code = status.code().or_else(|| status.signal().map(|s| 128 + s));
                        return Ok::<_, anyhow::Error>(());
                    }
                    _ = sleep(limit) => {
                        diagnostic.push_str(&format!("\nCommand timed out after {}s", limit.as_secs_f64()));
                    }
                }
                let _ = killpg(pid, Signal::SIGTERM);
                sleep(SIGTERM_GRACE).await;
                group.kill(); // SIGKILL the group before reaping its leader.
                child.wait().await?;
                Ok(())
            };
            // Drain even during SIGTERM cleanup. Only bound the drain once the
            // foreground shell has exited: background writers may keep the pipe open.
            tokio::pin!(read, wait);
            tokio::select! {
                done = &mut read => {
                    done?;
                    wait.await?;
                }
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
        let compact = args.compact_after.is_some();
        capture.finish(&mut result, compact);
        // Only command output belongs in the handoff, not harness diagnostics.
        result.command_len = result.text.len();
        // Don't decode and persist attachments that a failed cut will discard.
        if !result.cancelled && (!compact || result.handoff().is_ok()) {
            result.media =
                media::collect(settings, &self.config, media_dir.path(), &mut diagnostic)
                    .unwrap_or_else(|e| {
                        diagnostic.push_str(&format!("\nCannot read AGENT_MEDIA: {e}"));
                        vec![]
                    });
        }
        result.text.push_str(&diagnostic);
        Ok(result)
    }
}
