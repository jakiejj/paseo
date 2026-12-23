//! Shared transcript files and per-file summary caching.
use paseo_plugin::EnvLookup;
use std::collections::HashMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `$<var>` when set, else `~/<default>`: where a CLI keeps its state.
pub fn home_state(env: EnvLookup<'_>, var: &str, default: &str) -> Option<PathBuf> {
    env(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(default)))
}

/// One transcript line, parsed as JSON's own readers would (TS): invalid
/// UTF-8 becomes U+FFFD, and so does a `\uXXXX` escape of an unpaired
/// surrogate (Claude Code writes one when it cuts a string mid-pair).
pub fn parse_line<T: serde::de::DeserializeOwned>(buf: &[u8]) -> Option<T> {
    if let Ok(v) = serde_json::from_slice(buf) {
        return Some(v);
    }
    let mut fixed = Vec::with_capacity(buf.len());
    sanitize(buf, true, &mut fixed);
    if fixed == buf {
        return None;
    }
    serde_json::from_slice(&fixed).ok()
}

/// The UTF-16 unit of the `\uXXXX` escape `b` starts with.
fn escape_unit(b: &[u8]) -> Option<u16> {
    if !b.starts_with(b"\\u") {
        return None;
    }
    let hex = std::str::from_utf8(b.get(2..6)?).ok()?;
    u16::from_str_radix(hex, 16).ok()
}

/// Appends JSON bytes `input` to `out` as JS reads them: each invalid UTF-8
/// sequence becomes U+FFFD (as `String::from_utf8_lossy`), and each
/// `\uXXXX` escape of an unpaired surrogate becomes `\uFFFD`. Paired
/// escapes and escaped backslashes are left alone. Returns the bytes
/// consumed: unless `eof`, a tail the next bytes could still change is left
/// for the next call.
pub fn sanitize(input: &[u8], eof: bool, out: &mut Vec<u8>) -> usize {
    let high = |u: u16| (0xD800..0xDC00).contains(&u);
    let low = |u: u16| (0xDC00..0xE000).contains(&u);
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let b = rest[0];
        if b == b'\\' {
            let unit = escape_unit(rest);
            let need = match (rest.get(1), unit) {
                (Some(b'u'), Some(u)) if high(u) => 12,
                (Some(b'u'), _) => 6,
                _ => 2,
            };
            if rest.len() < need && !eof {
                break;
            }
            let take = match unit {
                Some(u) if high(u) && escape_unit(&rest[6..]).is_some_and(low) => 12,
                Some(u) if high(u) || low(u) => {
                    out.extend_from_slice(b"\\uFFFD");
                    i += 6;
                    continue;
                }
                Some(_) => 6,
                // Another escape, `\\` included.
                None => rest.len().min(2),
            };
            out.extend_from_slice(&rest[..take]);
            i += take;
        } else if b < 0x80 {
            out.push(b);
            i += 1;
        } else {
            let width = match b {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 1,
            };
            let seq = &rest[..rest.len().min(width)];
            match std::str::from_utf8(seq) {
                Ok(_) => {
                    out.extend_from_slice(seq);
                    i += seq.len();
                }
                Err(e) => match e.error_len() {
                    None if !eof => break,
                    n => {
                        out.extend_from_slice("\u{FFFD}".as_bytes());
                        i += n.unwrap_or(seq.len());
                    }
                },
            }
        }
    }
    i
}

/// Transcript summaries kept; the cache is dropped when it grows past this.
const CACHE_FILES: usize = 512;
/// Per-file summaries, valid while the file's length and mtime hold.
pub type SummaryCache<T> = Mutex<HashMap<PathBuf, (u64, Option<SystemTime>, Arc<T>)>>;

pub fn cached<T>(cache: &SummaryCache<T>, path: &Path, build: impl FnOnce(&Path) -> T) -> Arc<T> {
    match try_cached(cache, path, |p| Ok::<_, std::convert::Infallible>(build(p))) {
        Ok(s) => s,
        Err(e) => match e {},
    }
}

/// [`cached`] for a summary that can fail. A failure is not kept, so the next call retries.
pub fn try_cached<T, E>(
    cache: &SummaryCache<T>,
    path: &Path,
    build: impl FnOnce(&Path) -> Result<T, E>,
) -> Result<Arc<T>, E> {
    let meta = std::fs::metadata(path).ok();
    let key = (
        meta.as_ref().map_or(0, std::fs::Metadata::len),
        meta.and_then(|m| m.modified().ok()),
    );
    if let Ok(c) = cache.lock()
        && let Some((len, mtime, s)) = c.get(path)
        && (*len, *mtime) == key
    {
        return Ok(s.clone());
    }
    let s = Arc::new(build(path)?);
    if let Ok(mut c) = cache.lock() {
        if c.len() >= CACHE_FILES {
            c.clear();
        }
        c.insert(path.to_path_buf(), (key.0, key.1, s.clone()));
    }
    Ok(s)
}

/// Consume the rest of the current line without buffering it.
pub fn skip_line(r: &mut impl BufRead) -> std::io::Result<()> {
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                r.consume(i + 1);
                return Ok(());
            }
            None => {
                let n = chunk.len();
                r.consume(n);
            }
        }
    }
}
