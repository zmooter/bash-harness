use crate::config::{Model, Settings};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use image::{ImageFormat, ImageReader, Limits};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Write},
    path::Path,
};
use tempfile::NamedTempFile;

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

// Hydration revisits the same attachments every step. Cache only successful
// decodes, keyed by the actual bytes and declared format, not the file path.
fn validated_name(settings: &Settings, ext: &str, mime: &str, bytes: &[u8]) -> Result<String> {
    let name = format!("{:x}.{ext}", Sha256::digest(bytes));
    if mime.starts_with("image/") {
        if settings.validated_images.borrow().contains(&name) {
            return Ok(name);
        }
        let format = ImageFormat::from_mime_type(mime).context("unsupported image type")?;
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = Limits::default();
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        reader
            .decode()
            .with_context(|| format!("cannot decode {mime}; resize or re-encode the image"))?;
        settings.validated_images.borrow_mut().insert(name.clone());
        return Ok(name);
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
    Ok(name)
}

fn store(settings: &Settings, model: &Model, ext: &str, bytes: &[u8]) -> Result<[Value; 2]> {
    let (ext, mime) = format(ext)?;
    let kind = mime.split_once('/').unwrap().0;
    ensure!(
        model.supports(kind),
        "{} does not accept {kind}; choose another model or convert the file",
        model.id
    );
    ensure!(
        !bytes.is_empty() && bytes.len() <= settings.media_bytes,
        "media must contain 1..={} bytes",
        settings.media_bytes
    );
    let name = validated_name(settings, ext, mime, bytes)?;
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
    Ok([
        json!({"type":"input_text","text":format!("[{mime}, {} bytes: {}]", bytes.len(), path.display())}),
        part,
    ])
}

pub fn prompt(settings: &Settings, model: &Model, blocks: &[Value]) -> Result<Value> {
    ensure!(!blocks.is_empty(), "empty prompt");
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str().context("missing content type")? {
            "text" => parts.push(json!({"type":"input_text","text":b["text"].as_str().context("missing text")?})),
            "resource_link" => parts.push(json!({"type":"input_text","text":format!("[{}: {}]",b["name"].as_str().context("missing name")?,b["uri"].as_str().context("missing URI")?)})),
            kind @ ("image" | "audio" | "video") => {
                let mime = b["mimeType"].as_str().context("missing mimeType")?;
                let (ext, _) = FORMATS.iter().find(|f| f.1 == mime && mime.starts_with(kind)).context("unsupported or mismatched mimeType")?;
                let data = b["data"].as_str().context("missing base64 data")?;
                ensure!(data.len() <= settings.media_bytes.div_ceil(3).saturating_mul(4), "media too large");
                parts.extend(store(settings, model, ext, &B64.decode(data)?)?);
            }
            kind => bail!("unsupported block: {kind}; render documents to images or use bash"),
        }
    }
    Ok(json!({"type":"message","role":"user","content":parts}))
}

pub fn collect(
    settings: &Settings,
    model: &Model,
    dir: &Path,
    errors: &mut String,
) -> Result<Vec<Value>> {
    let mut names = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    let mut parts = Vec::new();
    for name in names {
        let ingest = || {
            let path = dir.join(&name);
            let meta = path.symlink_metadata()?;
            ensure!(
                !meta.is_dir(),
                "directory; place files directly in $AGENT_MEDIA"
            );
            ensure!(meta.is_file(), "copy a regular file instead");
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            format(&ext)?;
            ensure!(
                meta.len() <= settings.media_bytes as u64,
                "reduce file to {} bytes or less",
                settings.media_bytes
            );
            store(settings, model, &ext, &fs::read(&path)?)
        };
        match ingest() {
            Ok(data) => parts.extend(data),
            Err(e) => errors.push_str(&format!("\nMedia error ({}): {e}", name.to_string_lossy())),
        }
    }
    Ok(parts)
}

fn reference(part: &Value) -> Option<&str> {
    match part["type"].as_str()? {
        "input_image" => &part["image_url"],
        "input_audio" => &part["input_audio"]["data"],
        "input_video" => &part["video_url"],
        _ => return None,
    }
    .as_str()?
    .strip_prefix("media://")
}

enum Loaded {
    Media(&'static str, String),
    InvalidImage(String),
}

fn load(settings: &Settings, name: &str) -> Result<Loaded> {
    let (hash, ext) = name.split_once('.').context("invalid media reference")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid media hash"
    );
    let (_, mime) = format(ext)?;
    let bytes = fs::read(settings.root.join("media").join(name))?;
    // Older ledgers can contain images that passed only a signature check.
    if mime.starts_with("image/")
        && let Err(e) = validated_name(settings, ext, mime, &bytes)
    {
        return Ok(Loaded::InvalidImage(format!("[Media error: {e}]")));
    }
    Ok(Loaded::Media(mime, B64.encode(bytes)))
}

pub fn check_model(model: &Model, item: &Value) -> Result<()> {
    for field in ["content", "output"] {
        for part in item[field].as_array().into_iter().flatten() {
            if let Some(name) = reference(part) {
                let (_, ext) = name.split_once('.').context("invalid media reference")?;
                let (_, mime) = format(ext)?;
                let kind = mime.split_once('/').unwrap().0;
                ensure!(
                    model.supports(kind),
                    "model does not support retained {kind}"
                );
            }
        }
    }
    Ok(())
}

pub fn hydrate(settings: &Settings, model: &Model, mut item: Value) -> Result<Value> {
    check_model(model, &item)?;
    for field in ["content", "output"] {
        if let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) {
            for part in parts {
                if let Some(name) = reference(part) {
                    let (mime, data) = match load(settings, name)? {
                        Loaded::Media(mime, data) => (mime, data),
                        Loaded::InvalidImage(text) => {
                            *part = json!({"type":"input_text","text":text});
                            continue;
                        }
                    };
                    let kind = mime.split_once('/').unwrap().0;
                    match kind {
                        "audio" => part["input_audio"]["data"] = data.into(),
                        "image" => part["image_url"] = format!("data:{mime};base64,{data}").into(),
                        _ => part["video_url"] = format!("data:{mime};base64,{data}").into(),
                    }
                }
            }
        }
    }
    Ok(item)
}

pub fn replay(settings: &Settings, parts: &[Value]) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if let Some(name) = reference(part) {
            blocks.push(match load(settings, name)? {
                Loaded::Media(mime, data) => {
                    json!({"type":mime.split_once('/').unwrap().0,"mimeType":mime,"data":data})
                }
                Loaded::InvalidImage(text) => json!({"type":"text","text":text}),
            });
        } else if parts.get(i + 1).and_then(reference).is_none() {
            blocks.push(json!({"type":"text","text":part["text"]}));
        }
    }
    Ok(blocks)
}
