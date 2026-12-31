use crate::{
    config::{Config, Settings},
    id, media,
    wire::PREVIEW_INTERVAL,
};
use anyhow::{Context, Result, ensure};
use nix::{
    libc,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::{File, Permissions},
    io::Write,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempDir};
use tokio::{
    io::AsyncReadExt,
    net::unix::pipe,
    process::Command,
    time::{MissedTickBehavior, interval_at, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_INLINE_BYTES: usize = 32 * 1024;
// The inline preview and the raw spill file each have this ceiling.
pub const OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
const PREVIEW_CHUNK: usize = 32 * 1024;
const SIGTERM_GRACE: Duration = Duration::from_millis(150);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

pub struct BashArgs<'a> {
    command: &'a str,
    timeout: Duration,
    max_inline_bytes: usize,
    pub compact_after: Option<u64>,
}

impl<'a> BashArgs<'a> {
    pub fn parse(args: &'a Value) -> Result<Self> {
        let command = args["command"]
            .as_str()
            .context("expected a command string")?;
        let timeout = match args.get("timeout_sec") {
            Some(v) => {
                Duration::try_from_secs_f64(v.as_f64().context("expected numeric timeout_sec")?)?
            }
            None => DEFAULT_TIMEOUT,
        };
        ensure!(!timeout.is_zero(), "timeout_sec must be positive");
        let integer = |key: &str| {
            args.get(key)
                .map(|v| {
                    v.as_u64()
                        .with_context(|| format!("{key} must be a nonnegative integer"))
                })
                .transpose()
        };
        let max_inline_bytes = integer("max_inline_bytes")?.unwrap_or(DEFAULT_INLINE_BYTES as u64);
        ensure!(
            max_inline_bytes <= OUTPUT_LIMIT as u64,
            "max_inline_bytes must be at most {OUTPUT_LIMIT}"
        );
        Ok(Self {
            command,
            timeout,
            max_inline_bytes: max_inline_bytes as usize,
            compact_after: integer("compact_after")?,
        })
    }
}

pub struct Invocation {
    pub cwd: PathBuf,
    pub scratch: PathBuf,
    pub transcript: File,
    pub cancel: CancellationToken,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    #[default]
    Failed,
    Cancelled,
    Skipped,
}

// The inline preview is durable. Raw capture buffers and temporary files aren't.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Output {
    pub text: String,
    pub diagnostics: String,
    pub media: Vec<media::Part>,
    pub spill_path: Option<PathBuf>,
    pub code: Option<i32>,
    pub status: Status,
    pub seconds: f64,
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
            status: Status::Skipped,
            ..Self::error("Skipped: batch stopped".into())
        }
    }

    pub fn annotation(&self) -> String {
        let exit = match self.code {
            Some(code) => code.to_string(),
            None if self.status == Status::Failed => "failed".into(),
            None => "cancelled".into(),
        };
        format!("\n[exit={exit} | {:.1}s]", self.seconds)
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
    file.write_all(&bytes[..bytes.len().min(OUTPUT_LIMIT)])
        .ok()?;
    Some(file)
}

fn keep_spill(file: NamedTempFile) -> Option<PathBuf> {
    Some(file.keep().ok()?.1)
}

fn model_text(bytes: &[u8]) -> String {
    match String::from_utf8_lossy(bytes) {
        s if s.contains('\0') => s.replace('\0', "\\0"),
        s => s.into_owned(),
    }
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

// The shell's exit and the tool's status are distinct: a command can exit 0
// but produce a rejected handoff.
#[derive(Clone, Copy, Default, PartialEq)]
enum Exit {
    #[default]
    NotRun,
    Code(i32),
    Cancelled,
    TimedOut(Duration),
}

impl Exit {
    fn diagnostic(self) -> String {
        match self {
            Self::Cancelled => "Command cancelled".into(),
            Self::TimedOut(limit) => format!("Command timed out after {}s", limit.as_secs_f64()),
            Self::NotRun => "command did not exit normally".into(),
            Self::Code(_) => String::new(),
        }
    }
}

#[derive(Default)]
pub struct Capture {
    media_dir: Option<TempDir>,
    exit: Exit,
    seconds: f64,
    incomplete: bool,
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
        } else if offset < OUTPUT_LIMIT
            && let Some(file) = &mut self.spill
        {
            let n = data.len().min(OUTPUT_LIMIT - offset);
            if file.write_all(&data[..n]).is_err() {
                self.spill = None;
            }
        }
        // The actual tail can be beyond the spill limit. Keep one extra byte
        // so trim_tail knows whether it starts on a line boundary.
        let keep = self.cap - self.cap / 4 + 1;
        self.bytes.drain(..self.bytes.len() - keep);
    }

    // Borrow only the stable prefix. After overflow the rolling tail may change
    // on every read, so leave it for the authoritative final snapshot.
    fn prefix(&mut self) -> &[u8] {
        if self.total > self.cap {
            &self.head
        } else {
            self.bytes.make_contiguous()
        }
    }

    pub fn check_handoff(&self) -> Result<()> {
        let Exit::Code(code) = self.exit else {
            anyhow::bail!(self.exit.diagnostic());
        };
        ensure!(code == 0, "command exited with status {code}");
        ensure!(
            !self.incomplete,
            "output pipe was left open; wait for background writers or redirect their output"
        );
        ensure!(
            self.total <= self.cap,
            "handoff is {} bytes, exceeding max_inline_bytes={} (maximum {OUTPUT_LIMIT}); shorten or redirect output",
            self.total,
            self.cap
        );
        Ok(())
    }

    fn spill_note(&self, path: Option<&Path>) -> String {
        let Some(path) = path else {
            return "Could not save command output".into();
        };
        let path = path.display();
        if self.total > OUTPUT_LIMIT {
            format!("partial log (first {OUTPUT_LIMIT} bytes): {path}")
        } else if self.incomplete || !matches!(self.exit, Exit::Code(_)) {
            format!("partial log: {path}")
        } else {
            format!("full output: {path}")
        }
    }

    fn output(&self, text: String, spill_path: Option<PathBuf>) -> Output {
        let (status, code) = match self.exit {
            Exit::Code(0) => (Status::Completed, Some(0)),
            Exit::Code(code) => (Status::Failed, Some(code)),
            Exit::Cancelled => (Status::Cancelled, None),
            Exit::TimedOut(_) | Exit::NotRun => (Status::Failed, None),
        };
        Output {
            text,
            spill_path,
            status,
            code,
            seconds: self.seconds,
            ..Output::default()
        }
    }

    // Overflow spills are finalized here, so validate handoffs before rendering.
    pub fn render(&mut self, settings: &Settings, config: &Config) -> Output {
        let path = self.spill.take().and_then(keep_spill);
        let text = if self.total <= self.cap {
            model_text(self.bytes.make_contiguous())
        } else {
            let saved = self.spill_note(path.as_deref());
            let tail = trim_tail(self.bytes.make_contiguous());
            format!(
                "{}\n[truncated: showed {} of {} bytes; {saved}]\n{}",
                model_text(&self.head),
                self.head.len() + tail.len(),
                self.total,
                model_text(tail)
            )
        };
        let mut out = self.output(text, path);
        if out.code.is_none() {
            out.diagnostics = format!("\n{}", self.exit.diagnostic());
        }
        if self.exit != Exit::Cancelled
            && let Some(dir) = &self.media_dir
        {
            out.media = media::collect(settings, config, dir.path(), &mut out.diagnostics)
                .unwrap_or_else(|e| {
                    out.diagnostics
                        .push_str(&format!("\nCannot read AGENT_MEDIA: {e}"));
                    vec![]
                });
        }
        out
    }

    pub fn rejected(mut self, settings: &Settings, reason: &anyhow::Error) -> Output {
        let mut text = format!("Compaction aborted: {reason}");
        if self.total > 0 && self.total <= self.cap {
            self.spill = spill(&settings.root.join("spills"), self.bytes.make_contiguous());
        }
        let path = self.spill.take().and_then(keep_spill);
        if self.total > 0 {
            text.push_str(&format!("\n[{}]", self.spill_note(path.as_deref())));
        }
        let mut out = self.output(text, path);
        if out.status == Status::Completed {
            out.status = Status::Failed;
        }
        out
    }
}

// A reaped shell's numeric PGID can be recycled. A pidfd opened before wait
// still identifies *its* group, even if only background writers remain.
pub struct ProcessGroup(OwnedFd);

fn pidfd(pid: Pid) -> std::io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a PID and flags, returning a new owned fd.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw(), 0u32) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful pidfd_open transferred this descriptor to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn signal_group(fd: &OwnedFd, signal: i32) -> std::io::Result<bool> {
    // SAFETY: the pidfd is live; a null siginfo selects kernel defaults.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            libc::PIDFD_SIGNAL_PROCESS_GROUP,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(e)
    }
}

// Fail before accepting commands, not after starting the first one. Signal 0
// sends nothing; ESRCH is expected if we aren't a process-group leader.
pub fn check_support() -> Result<()> {
    let fd = pidfd(Pid::this()).context("opening Linux pidfd")?;
    signal_group(&fd, 0).context("process-group pidfd signaling requires Linux 6.9+")?;
    Ok(())
}

impl ProcessGroup {
    pub fn alive(&self) -> bool {
        signal_group(&self.0, 0).unwrap_or(true)
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Err(e) = signal_group(&self.0, libc::SIGKILL) {
            eprintln!("Cannot stop process group: {e}");
        }
    }
}

impl Invocation {
    pub async fn run(
        &self,
        settings: &Settings,
        args: BashArgs<'_>,
        mut chunk: impl FnMut(&[u8]),
    ) -> Result<(Capture, ProcessGroup)> {
        let limit = args.timeout;
        let cap = args.max_inline_bytes;
        let spills = settings.root.join("spills");
        let media_dir = tempfile::Builder::new()
            .prefix(".media-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&settings.root)?;
        let start = Instant::now();
        let (writer, mut out) = pipe::pipe()?;
        let writer = writer.into_blocking_fd()?;
        let mut command = Command::new("bash");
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
        let group = pidfd(pid).map(ProcessGroup).inspect_err(|_| {
            // The child has not been reaped, so this PGID still belongs to us.
            let _ = killpg(pid, Signal::SIGKILL);
        })?;
        let mut capture = Capture {
            cap,
            ..Capture::default()
        };
        let (exit, incomplete) = {
            let read = async {
                let mut buf = [0; 8192];
                let mut sent = 0;
                let mut tick = interval_at((start + PREVIEW_INTERVAL).into(), PREVIEW_INTERVAL);
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    let n = tokio::select! {
                        n = out.read(&mut buf) => n?,
                        _ = tick.tick(), if args.compact_after.is_none() && sent < capture.prefix().len() => {
                            let prefix = capture.prefix();
                            let end = (sent + PREVIEW_CHUNK).min(prefix.len());
                            chunk(&prefix[sent..end]);
                            sent = end;
                            continue;
                        }
                    };
                    if n == 0 {
                        return Ok::<_, anyhow::Error>(());
                    }
                    capture.push(&spills, &buf[..n]);
                }
            };
            let wait = async {
                let exit = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => Exit::Cancelled,
                    status = child.wait() => {
                        let status = status?;
                        let code = status.code().or_else(|| status.signal().map(|s| 128 + s))
                            .context("command did not exit normally")?;
                        return Ok::<_, anyhow::Error>(Exit::Code(code));
                    }
                    _ = sleep(limit) => Exit::TimedOut(limit),
                };
                let _ = killpg(pid, Signal::SIGTERM);
                sleep(SIGTERM_GRACE).await;
                signal_group(&group.0, libc::SIGKILL)?;
                child.wait().await?;
                Ok(exit)
            };
            // Drain even during SIGTERM cleanup. Only bound the drain once the
            // foreground shell has exited: background writers may keep the pipe open.
            tokio::pin!(read, wait);
            tokio::select! {
                done = &mut read => {
                    done?;
                    (wait.await?, false)
                }
                outcome = &mut wait => {
                    let outcome = outcome?;
                    let incomplete = match timeout(PIPE_DRAIN_TIMEOUT, read).await {
                        Ok(done) => {
                            done?;
                            false
                        }
                        Err(_) => true,
                    };
                    (outcome, incomplete)
                }
            }
        };
        capture.incomplete = incomplete;
        capture.seconds = start.elapsed().as_secs_f64();
        capture.exit = exit;
        capture.media_dir = Some(media_dir);
        Ok((capture, group))
    }
}
