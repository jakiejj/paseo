//! Automatic project icons. Validate during traversal so a rejected candidate
//! never masks a usable one later in the same directory or search order.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Serialize;

use crate::daemon_state::DaemonState;

const LIMIT: u64 = 32 * 1024;
const PATTERNS: &[&str] = &[
    "favicon.svg",
    "favicon.png",
    "favicon-*.svg",
    "favicon-*.png",
    "favico.svg",
    "favico.png",
    "icon.svg",
    "icon.png",
    "app-icon.svg",
    "app-icon.png",
    "apple-touch-icon.png",
    "apple-touch-icon-*.png",
    "icon-*.png",
    "android-chrome-*.png",
    "safari-pinned-tab.svg",
    "mstile-*.png",
    "logo.svg",
    "logo.png",
    "favicon.ico",
    "favico.ico",
];
const IGNORED: &[&str] = &[
    ".git",
    ".jj",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    "coverage",
    ".cache",
    "vendor",
    "src",
    "lib",
    "test",
    "tests",
    "__tests__",
];

#[derive(Serialize, JsonSchema)]
pub(super) struct ProjectIconResult {
    pub icon: Option<ProjectIcon>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ProjectIcon {
    data: String,
    mime_type: &'static str,
}

pub(super) fn find(state: &DaemonState, root: &Path) -> Option<ProjectIcon> {
    let root = root.canonicalize().ok()?;
    let search = Search { state, root: &root };
    if state.refuses(&root) {
        return None;
    }
    search
        .priority(&root)
        .or_else(|| {
            ["packages", "apps"].into_iter().find_map(|group| {
                let dir = search.resolve(&root.join(group))?;
                entries(&dir).into_iter().find_map(|entry| {
                    let package = search.resolve(&entry)?;
                    if !package.is_dir() {
                        return None;
                    }
                    search
                        .priority(&package)
                        .or_else(|| search.scan(&package, 0))
                })
            })
        })
        .or_else(|| search.scan(&root, 0))
}

struct Search<'a> {
    state: &'a DaemonState,
    root: &'a Path,
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

impl Search<'_> {
    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        let real = path.canonicalize().ok()?;
        (real.starts_with(self.root) && !self.state.refuses(&real)).then_some(real)
    }

    fn priority(&self, root: &Path) -> Option<ProjectIcon> {
        ["public", "static", "priv/static", "assets", "images", "img"]
            .into_iter()
            .find_map(|dir| self.scan(&self.resolve(&root.join(dir))?, 2))
    }

    fn scan(&self, dir: &Path, depth: u8) -> Option<ProjectIcon> {
        let paths = entries(dir);
        for pattern in PATTERNS {
            for path in &paths {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let matches = match pattern.split_once('*') {
                    Some((prefix, suffix)) => name
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.ends_with(suffix)),
                    None => name == *pattern,
                };
                if matches && let Some(icon) = self.load(path) {
                    return Some(icon);
                }
            }
        }
        if depth == 0 {
            return None;
        }
        paths.iter().find_map(|path| {
            if IGNORED.contains(&path.file_name()?.to_str()?) || !path.is_dir() {
                return None;
            }
            self.scan(&self.resolve(path)?, depth - 1)
        })
    }

    fn load(&self, path: &Path) -> Option<ProjectIcon> {
        let real = self.resolve(path)?;
        let meta = real.metadata().ok()?;
        if !meta.is_file() || meta.len() > LIMIT {
            return None;
        }
        let mut data = Vec::new();
        fs::File::open(real)
            .ok()?
            .take(LIMIT + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 > LIMIT {
            return None;
        }
        decode(&data, path.extension()?.to_str()?)
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn decode(data: &[u8], extension: &str) -> Option<ProjectIcon> {
    let (mime_type, bytes) = if data.starts_with(PNG) {
        ("image/png", data)
    } else if data.starts_with(b"\xff\xd8\xff") {
        let (w, h) = jpeg_size(data)?;
        if w != h {
            return None;
        }
        ("image/jpeg", data)
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        if data.get(6..8)? != data.get(8..10)? {
            return None;
        }
        ("image/gif", data)
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        let (w, h) = match data.get(12..16)? {
            b"VP8 " => (le16(data, 26)? & 0x3fff, le16(data, 28)? & 0x3fff),
            b"VP8L" => {
                let bits = le32(data, 21)?;
                ((bits & 0x3fff) as u16, ((bits >> 14) & 0x3fff) as u16)
            }
            _ => return None,
        };
        if w != h {
            return None;
        }
        ("image/webp", data)
    } else if extension == "ico"
        || (data.len() >= 22 && data.starts_with(&[0, 0, 1, 0]) && le16(data, 4)? > 0)
    {
        match ico_png(data) {
            Some(frame) => ("image/png", frame),
            None => ("image/x-icon", data),
        }
    } else if extension == "svg" {
        ("image/svg+xml", data)
    } else {
        return None;
    };
    if mime_type == "image/png" && bytes.get(16..20)? != bytes.get(20..24)? {
        return None;
    }
    Some(ProjectIcon {
        data: STANDARD.encode(bytes),
        mime_type,
    })
}

fn le16(data: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(off..off + 2)?.try_into().ok()?))
}

fn le32(data: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(off..off + 4)?.try_into().ok()?))
}

// Native clients can display the largest embedded PNG directly.
fn ico_png(data: &[u8]) -> Option<&[u8]> {
    if !data.starts_with(&[0, 0, 1, 0]) {
        return None;
    }
    data.get(6..)?
        .as_chunks::<16>()
        .0
        .iter()
        .take(le16(data, 4)? as usize)
        .filter_map(|entry| {
            let offset = le32(entry, 12)? as usize;
            let size = le32(entry, 8)? as usize;
            let frame = data.get(offset..offset.checked_add(size)?)?;
            let width = if entry[0] == 0 { 256 } else { entry[0] as u16 };
            frame.starts_with(PNG).then_some((width, frame))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, frame)| frame)
}

fn jpeg_size(data: &[u8]) -> Option<(u16, u16)> {
    let mut segment = data.get(2..)?;
    while segment.len() >= 9 {
        if segment[0] != 0xff {
            segment = &segment[1..];
            continue;
        }
        let word = |i: usize| u16::from_be_bytes([segment[i], segment[i + 1]]);
        if matches!(segment[1], 0xc0..=0xc2) {
            return Some((word(7), word(5)));
        }
        segment = segment.get(2 + word(2) as usize..)?;
    }
    None
}
