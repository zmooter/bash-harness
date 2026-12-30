use crate::config::Settings;
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
};

const MAX_BYTES: u64 = 64 * 1024;

fn read(path: &Path, root: Option<&Path>, remaining: u64) -> Result<String> {
    // Pin the target without opening a possible device or FIFO. Check and
    // read this same file even if the project replaces the path meanwhile.
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_PATH)
        .open(path)
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        result => result?,
    };
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    let target = format!("/proc/self/fd/{}", file.as_raw_fd());
    if let Some(root) = root {
        ensure!(
            fs::read_link(&target)?.starts_with(root),
            "target outside session working directory"
        );
    }
    let mut text = String::new();
    File::open(target)?
        .take(remaining + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= remaining,
        "combined AGENTS.md exceeds {MAX_BYTES} bytes"
    );
    Ok(text)
}

// Snapshot the model-only opening text of step 1, including source labels.
pub fn snapshot(settings: &Settings, cwd: &Path) -> Result<String> {
    let mut guidance = String::new();
    let mut remaining = MAX_BYTES;
    let mut include = |path: &Path, root: Option<&Path>| -> Result<()> {
        let text =
            read(path, root, remaining).with_context(|| format!("reading {}", path.display()))?;
        remaining -= text.len() as u64;
        if text.trim().is_empty() {
            return Ok(());
        }
        if guidance.is_empty() {
            guidance.push_str("AGENTS.md guidance for this session. Project guidance takes precedence over global guidance.");
        }
        let scope = if root.is_some() { "Project" } else { "Global" };
        guidance.push_str(&format!("\n\n--- {scope}: {} ---\n", path.display()));
        guidance.push_str(&text);
        Ok(())
    };
    if let Some(path) = &settings.global_instructions {
        include(path, None)?;
    }
    if settings.project_instructions {
        let cwd = cwd.canonicalize()?;
        let path = cwd.join("AGENTS.md");
        if Some(&path) != settings.global_instructions.as_ref() {
            include(&path, Some(&cwd))?;
        }
    }
    if !guidance.is_empty() {
        guidance.push_str("\n\n--- User request ---\n");
    }
    Ok(guidance)
}
