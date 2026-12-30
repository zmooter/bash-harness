use crate::config::{Config, Settings};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use image::{ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use tempfile::NamedTempFile;

const MEDIA_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Text(String),
    // Keep the frozen model-only label with its attachment, not in the user text.
    Media { label: String, name: String },
}

impl Part {
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Media { name, .. } => Some(name),
            Self::Text(_) => None,
        }
    }
}

fn accepts(config: &Config, kind: &str) -> bool {
    config.modalities.iter().any(|m| m == kind)
}

// Stored extension, input type and MIME type.
type Format = (&'static str, &'static str, &'static str);

const FORMATS: &[Format] = &[
    ("png", "image", "image/png"),
    ("jpg", "image", "image/jpeg"),
    ("gif", "image", "image/gif"),
    ("webp", "image", "image/webp"),
    ("wav", "audio", "audio/wav"),
    ("mp3", "audio", "audio/mpeg"),
    ("mp4", "video", "video/mp4"),
    ("webm", "video", "video/webm"),
];

fn format(ext: &str) -> Result<Format> {
    let ext = if ext == "jpeg" { "jpg" } else { ext };
    FORMATS
        .iter()
        .copied()
        .find(|f| f.0 == ext)
        .context("unsupported format; convert to a supported image, audio or video file first")
}

fn validate(ext: &str, mime: &str, bytes: &[u8]) -> Result<()> {
    if let Some(format) = ImageFormat::from_mime_type(mime) {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = Limits::default();
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        reader
            .decode()
            .with_context(|| format!("cannot decode {mime}; resize or re-encode the image"))?;
        return Ok(());
    }
    let matches_format = match ext {
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "mp3" => bytes.starts_with(b"ID3") || matches!(bytes, [0xff, b, ..] if b & 0xe0 == 0xe0),
        "mp4" => bytes.get(4..8) == Some(b"ftyp"),
        "webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        _ => false,
    };
    ensure!(
        matches_format,
        "expected {mime} data; convert the file before attaching it"
    );
    Ok(())
}

fn store(
    settings: &Settings,
    config: &Config,
    (ext, kind, mime): Format,
    bytes: &[u8],
    label: Option<&str>,
) -> Result<Part> {
    ensure!(
        accepts(config, kind),
        "{} does not accept {kind}; convert the file or switch models",
        config.model
    );
    ensure!(
        !bytes.is_empty() && bytes.len() <= MEDIA_BYTES,
        "media must contain 1..={MEDIA_BYTES} bytes"
    );
    validate(ext, mime, bytes)?;
    let name = format!("{}.{ext}", hex::encode(Sha256::digest(bytes)));
    let dir = settings.root.join("media");
    let path = dir.join(&name);
    if !path.exists() {
        let mut tmp = NamedTempFile::new_in(&dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)?;
        fs::File::open(&dir)?.sync_all()?;
    }
    let prefix = label.map(|name| format!("{name} | ")).unwrap_or_default();
    let text = format!(
        "[{prefix}{mime}, {} bytes: {}]",
        bytes.len(),
        path.display()
    );
    Ok(Part::Media { label: text, name })
}

pub fn prompt(settings: &Settings, config: &Config, blocks: &[Value]) -> Result<Vec<Part>> {
    ensure!(!blocks.is_empty(), "empty prompt");
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str().context("missing content type")? {
            "text" => {
                let text = b["text"].as_str().context("missing text")?;
                parts.push(Part::Text(text.into()));
            }
            "resource_link" => {
                let name = b["name"].as_str().context("missing name")?;
                let uri = b["uri"].as_str().context("missing URI")?;
                parts.push(Part::Text(format!("[{name}: {uri}]")));
            }
            kind @ ("image" | "audio" | "video") => {
                let mime = b["mimeType"].as_str().context("missing mimeType")?;
                let format = FORMATS
                    .iter()
                    .copied()
                    .find(|&(_, k, m)| k == kind && m == mime)
                    .context("unsupported or mismatched mimeType")?;
                let data = b["data"].as_str().context("missing base64 data")?;
                ensure!(data.len() <= MEDIA_BYTES.div_ceil(3) * 4, "media too large");
                parts.push(store(settings, config, format, &B64.decode(data)?, None)?);
            }
            kind => bail!("unsupported block: {kind}; render documents to images or use bash"),
        }
    }
    Ok(parts)
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    // Open with O_NOFOLLOW | O_NONBLOCK and inspect the opened fd so a
    // concurrent background job cannot swap in a symlink or block on a FIFO.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "copy a regular file instead");
    ensure!(
        meta.len() <= MEDIA_BYTES as u64,
        "reduce file to {MEDIA_BYTES} bytes or less"
    );
    // Bound the read itself: a background writer can still be appending.
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take((MEDIA_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MEDIA_BYTES,
        "media must contain 1..={MEDIA_BYTES} bytes"
    );
    Ok(bytes)
}

fn ingest(settings: &Settings, config: &Config, entry: &fs::DirEntry) -> Result<Part> {
    let kind = entry.file_type()?;
    ensure!(
        !kind.is_dir(),
        "directory; place files directly in $AGENT_MEDIA"
    );
    ensure!(kind.is_file(), "copy a regular file instead");
    let name = entry.file_name();
    let ext = Path::new(&name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let format = format(&ext)?;
    let bytes = read_file(&entry.path())?;
    store(
        settings,
        config,
        format,
        &bytes,
        Some(&name.to_string_lossy()),
    )
}

pub fn collect(
    settings: &Settings,
    config: &Config,
    dir: &Path,
    errors: &mut String,
) -> Result<Vec<Part>> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_cached_key(fs::DirEntry::file_name);
    let mut parts = Vec::new();
    for entry in entries {
        match ingest(settings, config, &entry) {
            Ok(data) => parts.push(data),
            Err(e) => errors.push_str(&format!(
                "\nMedia error ({}): {e}",
                entry.file_name().to_string_lossy()
            )),
        }
    }
    Ok(parts)
}

fn stored_format(name: &str) -> Result<Format> {
    let (hash, ext) = name.split_once('.').context("invalid media reference")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid media hash"
    );
    format(ext)
}

fn load(settings: &Settings, name: &str) -> Result<Vec<u8>> {
    read_file(&settings.root.join("media").join(name))
        .with_context(|| format!("reading attachment {name}"))
}

pub fn input_text(text: &str) -> Value {
    json!({"type":"input_text", "text":text})
}

// Requests and estimates share labels, omissions and ordering. An estimate
// needs each attachment's type but never its bytes.
#[derive(Clone, Copy)]
pub enum Attachments<'a> {
    Inline(&'a Settings),
    Estimate,
}

impl Attachments<'_> {
    pub fn model_parts(self, config: &Config, parts: &[Part]) -> Result<Vec<Value>> {
        let mut content = Vec::new();
        for part in parts {
            match part {
                Part::Text(text) => content.push(input_text(text)),
                Part::Media { label, name } => {
                    let format @ (_, kind, _) = stored_format(name)?;
                    if accepts(config, kind) {
                        content.push(input_text(label));
                        content.push(self.input(name, format)?);
                    } else {
                        // The label keeps the path usable from Bash; never read the file.
                        let text = format!("{label} (media omitted: unsupported by current model)");
                        content.push(input_text(&text));
                    }
                }
            }
        }
        Ok(content)
    }

    fn input(self, name: &str, (ext, kind, mime): Format) -> Result<Value> {
        let mut input = json!({"type":format!("input_{kind}")});
        let Self::Inline(settings) = self else {
            return Ok(input);
        };
        let bytes = load(settings, name)?;
        if kind == "audio" {
            input["input_audio"]["data"] = B64.encode(bytes).into();
            input["input_audio"]["format"] = ext.into();
        } else {
            let mut url = format!("data:{mime};base64,");
            B64.encode_string(bytes, &mut url);
            input[format!("{kind}_url")] = url.into();
            if kind == "image" {
                input["detail"] = "auto".into();
            }
        }
        Ok(input)
    }
}

pub fn replay(settings: &Settings, parts: &[Part]) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => blocks.push(json!({"type":"text","text":text})),
            Part::Media { name, .. } => {
                let (_, kind, mime) = stored_format(name)?;
                let mut block = json!({"type":kind,"mimeType":mime});
                block["data"] = B64.encode(load(settings, name)?).into();
                blocks.push(block);
            }
        }
    }
    Ok(blocks)
}
