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
    Media { label: String, input: Value },
}

impl Part {
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Media { input, .. } => Some(reference(input)?.1),
            Self::Text(_) => None,
        }
    }
}

fn accepts(config: &Config, kind: &str) -> bool {
    config.modalities.iter().any(|m| m == kind)
}

// Keep the path usable from Bash even when the selected model cannot
// receive the attachment. Only supported references reach hydration.
pub fn model_parts(config: &Config, parts: &[Part]) -> Result<Vec<Value>> {
    let mut content = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => content.push(json!({"type":"input_text", "text":text})),
            Part::Media { label, input } => {
                let (kind, _) = reference(input).context("invalid attachment")?;
                if accepts(config, kind) {
                    content.push(json!({"type":"input_text", "text":label}));
                    content.push(input.clone());
                } else {
                    let text = format!("{label} (media omitted: unsupported by current model)");
                    content.push(json!({"type":"input_text", "text":text}));
                }
            }
        }
    }
    Ok(content)
}

const FORMATS: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("wav", "audio/wav"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
];

fn format(ext: &str) -> Result<(&'static str, &'static str)> {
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
    (ext, mime): (&str, &str),
    bytes: &[u8],
    label: Option<&str>,
) -> Result<Part> {
    let kind = mime.split_once('/').unwrap().0;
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
    let uri = format!("media://{name}");
    let part = match kind {
        "image" => json!({"type":"input_image","image_url":uri,"detail":"auto"}),
        "audio" => json!({"type":"input_audio","input_audio":{"data":uri,"format":ext}}),
        _ => json!({"type":"input_video","video_url":uri}),
    };
    let prefix = label.map(|name| format!("{name} | ")).unwrap_or_default();
    let text = format!(
        "[{prefix}{mime}, {} bytes: {}]",
        bytes.len(),
        path.display()
    );
    Ok(Part::Media {
        label: text,
        input: part,
    })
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
                    .find(|(_, ty)| *ty == mime && mime.starts_with(kind))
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

fn reference(part: &Value) -> Option<(&'static str, &str)> {
    let (kind, uri) = match part["type"].as_str()? {
        "input_image" => ("image", &part["image_url"]),
        "input_audio" => ("audio", &part["input_audio"]["data"]),
        "input_video" => ("video", &part["video_url"]),
        _ => return None,
    };
    Some((kind, uri.as_str()?.strip_prefix("media://")?))
}

pub fn references(item: &Value) -> impl Iterator<Item = (&'static str, &str)> {
    ["content", "output"]
        .into_iter()
        .filter_map(|field| item[field].as_array())
        .flatten()
        .filter_map(reference)
}

fn load(settings: &Settings, name: &str) -> Result<(&'static str, Vec<u8>)> {
    let (hash, ext) = name.split_once('.').context("invalid media reference")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid media hash"
    );
    let (_, mime) = format(ext)?;
    let bytes = read_file(&settings.root.join("media").join(name))
        .with_context(|| format!("reading attachment {name}"))?;
    Ok((mime, bytes))
}

pub fn hydrate(settings: &Settings, mut item: Value) -> Result<Value> {
    for field in ["content", "output"] {
        let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let Some((kind, name)) = reference(part) else {
                continue;
            };
            let (mime, bytes) = load(settings, name)?;
            if kind == "audio" {
                part["input_audio"]["data"] = B64.encode(bytes).into();
            } else {
                let mut url = format!("data:{mime};base64,");
                B64.encode_string(bytes, &mut url);
                part[format!("{kind}_url")] = url.into();
            }
        }
    }
    Ok(item)
}

pub fn replay(settings: &Settings, parts: &[Part]) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => blocks.push(json!({"type":"text","text":text})),
            Part::Media { input, .. } => {
                let (kind, name) = reference(input).context("invalid attachment")?;
                let (mime, bytes) = load(settings, name)?;
                let mut block = json!({"type":kind,"mimeType":mime});
                block["data"] = B64.encode(bytes).into();
                blocks.push(block);
            }
        }
    }
    Ok(blocks)
}
