use crate::config::Settings;
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
};

const MAX_BYTES: u64 = 64 * 1024;

// A worktree or submodule may have a .git file instead of a directory.
fn project_root(cwd: &Path) -> Result<&Path> {
    for dir in cwd.ancestors() {
        if dir.join(".git").try_exists()? {
            return Ok(dir);
        }
    }
    Ok(cwd)
}

fn read(path: &Path, root: Option<&Path>, remaining: u64) -> Result<String> {
    let target = match path.canonicalize() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        result => result?,
    };
    if let Some(root) = root {
        ensure!(target.starts_with(root), "target outside project root");
    }
    ensure!(target.metadata()?.is_file(), "expected a regular file");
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

// Save the rendered suffix, including source labels, so even a full compaction
// or a fork in another directory keeps the same instructions.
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
            guidance.push_str("\n\nFollow the guidance below subject to the harness rules above. More specific files take precedence over earlier files.");
            if settings.project_instructions {
                guidance.push_str(" When working in subdirectories, check for more specific AGENTS.md files using Bash.");
            }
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
        let root = project_root(&cwd)?;
        let dirs: Vec<_> = cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .collect();
        for dir in dirs.into_iter().rev() {
            let path = dir.join("AGENTS.md");
            if Some(&path) != settings.global_instructions.as_ref() {
                include(&path, Some(root))?;
            }
        }
    }
    Ok(guidance)
}
