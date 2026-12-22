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
    fs::{self, File},
    io::Write,
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Args {
    command: String,
    timeout_sec: Option<f64>,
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
    pub spill: Option<PathBuf>,
    pub code: Option<i32>,
    pub cancelled: bool,
    pub seconds: f64,
    pub media: Vec<Value>,
    pub compact: Option<(String, String)>,
}

impl Output {
    pub fn error(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

struct Capture<'a> {
    settings: &'a Settings,
    preview: Vec<u8>,
    stdout: Vec<u8>,
    spill: Option<(File, PathBuf)>,
}

impl Capture<'_> {
    fn push(&mut self, data: &[u8], stdout: bool) -> Result<()> {
        let cap = self.settings.inline_bytes;
        if self.spill.is_none() && self.preview.len() + data.len() > cap {
            let path = self
                .settings
                .root
                .join("spills")
                .join(format!("{}.log", id()));
            let mut file = File::create_new(&path)?;
            file.write_all(&self.preview)?;
            self.spill = Some((file, path));
        }
        if let Some((file, _)) = &mut self.spill {
            file.write_all(data)?;
        }
        self.preview
            .extend_from_slice(&data[..data.len().min(cap - self.preview.len())]);
        if stdout {
            self.stdout
                .extend_from_slice(&data[..data.len().min(cap - self.stdout.len())]);
        }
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
        let temp = tempfile::tempdir_in(&self.scratch)?;
        let media_dir = temp.path().join("media");
        let control = temp.path().join("compact");
        fs::create_dir(&media_dir)?;
        let start = Instant::now();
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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("AGENT_SESSION", &self.transcript)
            .env("AGENT_SCRATCH", &self.scratch)
            .env("AGENT_MEDIA", &media_dir)
            .env("AGENT_COMPACT", &control)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = Pid::from_raw(child.id().unwrap() as i32);
        let mut group = Group(Some(pid));
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let mut capture = Capture {
            settings,
            preview: vec![],
            stdout: vec![],
            spill: None,
        };
        let read = async {
            let (mut a, mut b) = ([0; 8192], [0; 8192]);
            let (mut stdout, mut stderr) = (true, true);
            while stdout || stderr {
                let (chunk, is_out) = tokio::select! {
                    n = out.read(&mut a), if stdout => (&a[..n?],true),
                    n = err.read(&mut b), if stderr => (&b[..n?],false),
                };
                if chunk.is_empty() {
                    if is_out {
                        stdout = false;
                    } else {
                        stderr = false;
                    }
                } else {
                    events.chunk(&self.terminal, chunk);
                    capture.push(chunk, is_out)?;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let mut result = Output::default();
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
            // A detached descendant can inherit the pipes. Don't wait forever for its EOF.
            if !drained && let Ok(done) = timeout(Duration::from_millis(200), read).await {
                done?;
            }
        }
        result.seconds = start.elapsed().as_secs_f64();
        result.text = String::from_utf8_lossy(&capture.preview).into_owned();
        result.preview = capture.preview;
        if let Some((_, path)) = capture.spill {
            diagnostic.push_str(&format!("\n[truncated; full output: {}]", path.display()));
            result.spill = Some(path);
        }
        if !result.cancelled {
            result.media = media::collect(settings, model, &media_dir, &mut diagnostic)
                .unwrap_or_else(|e| {
                    diagnostic.push_str(&format!("\nCannot read AGENT_MEDIA: {e}"));
                    vec![]
                });
        }
        if let Ok(meta) = control.symlink_metadata() {
            let cut = if meta.is_file() && meta.len() <= 128 {
                fs::read_to_string(control).ok()
            } else {
                None
            };
            let handoff = format!("{}{diagnostic}", String::from_utf8_lossy(&capture.stdout));
            result.compact = Some((
                cut.unwrap_or_else(|| "invalid".into()).trim().into(),
                handoff,
            ));
        }
        result.text.push_str(&diagnostic);
        Ok(result)
    }
}
