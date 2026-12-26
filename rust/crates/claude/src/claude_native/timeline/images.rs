use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

use crate::claude_native::random_uuid;

const ATTACHMENT_DIR: &str = "paseo-attachments";
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
pub(super) const OMITTED: &str =
    "Image output was omitted because it was not available as a file path or URL.";

pub(super) fn paseo_home(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let blank = |v: &String| v.trim().is_empty();
    match env.get("PASEO_HOME").filter(|v| !blank(v)) {
        Some(home) => Some(PathBuf::from(home)),
        None => match env.get("HOME").filter(|v| !blank(v)) {
            Some(home) => Some(PathBuf::from(home).join(".paseo")),
            None => dirs::home_dir().map(|home| home.join(".paseo")),
        },
    }
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "bin",
    }
}

pub(super) fn materialize(home: &Path, data: &str, mime: Option<&str>) -> Option<PathBuf> {
    let (mime, payload) = split_data_url(data, mime);
    let bytes = decode(&payload)?;
    let hash = Sha256::digest(&bytes);
    let name = format!("{}.{}", hex(&hash), extension(&mime));
    let dir = home.join(ATTACHMENT_DIR);
    write_once(&dir, &name, &bytes).ok()?;
    Some(dir.join(name))
}

fn split_data_url(data: &str, mime: Option<&str>) -> (String, String) {
    let mime = mime.unwrap_or("image/png").to_string();
    if let Some(rest) = data.strip_prefix("data:")
        && let Some(separator) = rest.find(";base64,")
        && separator < 256
    {
        return (
            rest[..separator].to_string(),
            rest[separator + 8..].to_string(),
        );
    }
    (mime, data.to_string())
}

fn decode(payload: &str) -> Option<Vec<u8>> {
    if payload.len() > MAX_IMAGE_BYTES / 3 * 4 + 256 {
        return None;
    }
    let cleaned: String = payload
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '=' | '-'))
        .collect();
    let standard: String = cleaned.replace('-', "+").replace('_', "/");
    let trimmed = standard.trim_end_matches('=');
    let padding = trimmed.len().next_multiple_of(4) - trimmed.len();
    let padded = trimmed.to_string() + &"=".repeat(padding);
    let bytes = STANDARD.decode(padded).ok()?;
    (bytes.len() <= MAX_IMAGE_BYTES).then_some(bytes)
}

fn write_once(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let target = dir.join(name);
    if target.exists() {
        return Ok(());
    }
    create_private_dir(dir)?;
    let staging = dir.join(format!(".pending-{}-{name}", random_uuid()));
    let mut file = private_file(&staging)?;
    file.write_all(bytes)?;
    file.sync_all().ok();
    drop(file);
    std::fs::rename(&staging, &target)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn markdown(path: &Path) -> String {
    let source = format!(
        "file://{}",
        path.to_string_lossy()
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/")
    );
    let escaped = source.replace('\\', "\\\\").replace(')', "\\)");
    format!("\n\n![Image]({escaped})\n\n")
}

pub(super) fn omitted() -> &'static str {
    OMITTED
}

fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(char::from(byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{markdown, materialize};

    const ONE_BY_ONE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X1r0AAAAASUVORK5CYII=";

    #[test]
    fn writes_the_image_under_its_content_hash() {
        let home = std::env::temp_dir().join(format!("paseo-images-test-{}", std::process::id()));
        let path = materialize(&home, ONE_BY_ONE_PNG, Some("image/png")).expect("written");
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("a file name")
            .to_string();
        assert_eq!(name.len(), 64 + ".png".len());
        assert!(name.ends_with(".png"));
        assert!(path.exists());
        assert_eq!(
            materialize(&home, ONE_BY_ONE_PNG, Some("image/png")).as_deref(),
            Some(path.as_path())
        );
    }

    #[test]
    fn markdown_escapes_the_source_as_a_file_url() {
        let md = markdown(std::path::Path::new("/tmp/a b/x(1).png"));
        assert_eq!(md, "\n\n![Image](file:///tmp/a%20b/x(1\\).png)\n\n");
    }
}
