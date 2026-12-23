//! Provider sessions started outside Paseo, for `agent.sessions.list` (the
//! import sheet). Read straight from the transcripts the CLIs write: the
//! [`Transcripts`] impls of the built-in providers, [`Claude`] and [`Codex`].

use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use paseo_plugin::{EnvLookup, TranscriptItem, TranscriptSession, TranscriptSubagent, Transcripts};
use paseo_protocol::types::Timestamp;
use schemars::JsonSchema;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Transcripts read per call at most (newest first).
const SCAN_LIMIT: usize = 500;
/// Prompt previews are cut to this many characters.
const PREVIEW_CHARS: usize = 160;
/// A title taken from the first prompt is cut to this many characters.
const TITLE_CHARS: usize = 200;
/// Claude Code caps the encoded project directory name at this length.
const PROJECT_DIR_CAP: usize = 200;
/// Codex transcript lines this long are skipped unread (pasted images, huge
/// tool output). Discovery stream-parses Claude lines this long instead, and a
/// Claude conversation reads them whole ([`ClaudeRecords`]).
const MAX_LINE: u64 = 1 << 20;
/// The longest Claude record read: V8's longest string, where the TS reader stops too.
const MAX_CLAUDE_RECORD: u64 = 0x1fff_ffe8;

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct ProviderSession {
    pub provider: String,
    /// Pass to `agent.import` as `session_id`.
    pub session_id: String,
    pub cwd: String,
    /// The session's own name, else its first prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    /// Transcript mtime, unix millis.
    pub last_activity_at: Timestamp,
}

impl ProviderSession {
    /// A session from provider `provider`'s transcripts.
    pub fn new(provider: &str, s: TranscriptSession) -> Self {
        Self {
            provider: provider.into(),
            session_id: s.session_id,
            cwd: s.cwd,
            title: s.title,
            first_prompt: s.first_prompt,
            last_prompt: s.last_prompt,
            last_activity_at: s.last_activity_at,
        }
    }
}

impl From<ProviderSession> for TranscriptSession {
    fn from(s: ProviderSession) -> Self {
        Self {
            session_id: s.session_id,
            cwd: s.cwd,
            title: s.title,
            first_prompt: s.first_prompt,
            last_prompt: s.last_prompt,
            last_activity_at: s.last_activity_at,
        }
    }
}

/// Claude Code's transcripts, under `$CLAUDE_CONFIG_DIR` (default `~/.claude`)
/// `/projects/<encoded cwd>/<session id>.jsonl`.
pub(crate) struct Claude;

impl Transcripts for Claude {
    fn state_dir(&self, env: EnvLookup<'_>) -> Option<PathBuf> {
        home_state(env, "CLAUDE_CONFIG_DIR", ".claude")
    }

    fn list(&self, state_dir: &Path, cwd: &Path, limit: usize) -> Vec<TranscriptSession> {
        let cwd = canonical(cwd);
        let root = state_dir.join("projects").join(encode(&cwd));
        list(root, 0, parse_claude, cwd, limit)
    }

    fn ran_in(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> bool {
        let file = claude_transcript(state_dir, cwd, session_id);
        ran_in(&[file], parse_claude, cwd, session_id)
    }

    /// Whether or not it exists yet.
    fn path(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Option<PathBuf> {
        Some(claude_transcript(state_dir, cwd, session_id))
    }

    /// Sidechain records (a subagent's) are skipped; `crate::subagents`
    /// reads them from the subagent's own file.
    fn items(&self, bytes: &[u8]) -> Vec<TranscriptItem> {
        crate::external_sessions::items(bytes, |v, out| {
            if v["isSidechain"] != true {
                crate::external_sessions::claude_record(v, out);
            }
        })
    }

    fn subagents(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Vec<TranscriptSubagent> {
        crate::subagents::claude_list(state_dir, cwd, session_id)
    }

    fn subagent_items(
        &self,
        state_dir: &Path,
        cwd: &Path,
        session_id: &str,
        id: &str,
    ) -> Option<Vec<(TranscriptItem, i64)>> {
        crate::subagents::claude_items(state_dir, cwd, session_id, id)
    }

    /// The transcript and the project folder Claude Code made for `cwd`.
    fn discard(&self, state_dir: &Path, cwd: &Path, session_id: &str) {
        let path = claude_transcript(state_dir, cwd, session_id);
        let _ = std::fs::remove_file(&path);
        if let Some(project) = path.parent() {
            let _ = std::fs::remove_dir_all(project);
        }
    }

    /// Claude Code makes `<config>/projects/<cwd>/memory/` for every session,
    /// even one that never ran a turn (no transcript, so nothing to import).
    /// Removed when that empty directory is all there is.
    fn discard_unused(&self, state_dir: &Path, cwd: &Path) {
        let slug: String = cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = state_dir.join("projects").join(slug);
        // `remove_dir` leaves anything that is not empty.
        let _ = std::fs::remove_dir(project.join("memory"));
        let _ = std::fs::remove_dir(&project);
    }
}

/// Codex's transcripts, under `$CODEX_HOME` (default `~/.codex`)
/// `/sessions/YYYY/MM/DD/rollout-*-<session id>.jsonl`.
pub(crate) struct Codex;

impl Transcripts for Codex {
    fn state_dir(&self, env: EnvLookup<'_>) -> Option<PathBuf> {
        home_state(env, "CODEX_HOME", ".codex")
    }

    fn list(&self, state_dir: &Path, cwd: &Path, limit: usize) -> Vec<TranscriptSession> {
        list(
            state_dir.join("sessions"),
            3,
            parse_codex,
            canonical(cwd),
            limit,
        )
    }

    fn ran_in(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> bool {
        let files: Vec<_> = codex_rollouts(state_dir, session_id).collect();
        ran_in(&files, parse_codex, cwd, session_id)
    }

    /// Once it exists.
    fn path(&self, state_dir: &Path, _cwd: &Path, session_id: &str) -> Option<PathBuf> {
        codex_rollouts(state_dir, session_id).next()
    }

    fn items(&self, bytes: &[u8]) -> Vec<TranscriptItem> {
        crate::external_sessions::items(bytes, crate::external_sessions::codex_record)
    }

    fn subagents(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Vec<TranscriptSubagent> {
        crate::subagents::codex_list(state_dir, cwd, session_id)
    }

    fn subagent_items(
        &self,
        state_dir: &Path,
        cwd: &Path,
        session_id: &str,
        id: &str,
    ) -> Option<Vec<(TranscriptItem, i64)>> {
        crate::subagents::codex_items(state_dir, cwd, session_id, id)
    }
}

/// `$<var>` when set, else `~/<default>`: where a CLI keeps its state.
fn home_state(env: EnvLookup<'_>, var: &str, default: &str) -> Option<PathBuf> {
    env(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(default)))
}

/// Claude Code's `<id>.jsonl` in the cwd's project folder.
pub(crate) fn claude_transcript(state_dir: &Path, cwd: &Path, session_id: &str) -> PathBuf {
    state_dir
        .join("projects")
        .join(encode(&canonical(cwd)))
        .join(format!("{session_id}.jsonl"))
}

/// Where a session's transcript is, for reading it: Claude Code resumes a session from any
/// directory and keeps appending to the transcript in the project folder where it started.
/// The expected path when there is none (port of `claudeTranscriptPath`, claude/project-dir.ts).
pub(crate) fn find_claude_transcript(state_dir: &Path, cwd: &Path, session_id: &str) -> PathBuf {
    let expected = claude_transcript(state_dir, cwd, session_id);
    if expected.exists() {
        return expected;
    }
    let name = format!("{session_id}.jsonl");
    let mut projects: Vec<_> = std::fs::read_dir(state_dir.join("projects"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    projects.sort();
    projects
        .into_iter()
        .map(|p| p.join(&name))
        .find(|p| p.exists())
        .unwrap_or(expected)
}

/// Codex's `rollout-*-<id>.jsonl` files.
pub(crate) fn codex_rollouts(state_dir: &Path, session_id: &str) -> impl Iterator<Item = PathBuf> {
    let suffix = format!("-{session_id}.jsonl");
    jsonl_files(&state_dir.join("sessions"), 3)
        .into_iter()
        .filter(move |p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix))
        })
}

/// `(transcript, wanted cwd)`: a parser may stop early on another cwd.
type Parser = fn(&Path, &Path) -> Option<ProviderSession>;

/// A transcript's parse, valid while its mtime and length are unchanged.
struct Cached {
    mtime: Timestamp,
    len: u64,
    session: Option<ProviderSession>,
}

/// Directories (with their wanted cwd) whose parses are kept, most recently
/// listed last.
const CACHE_DIRS: usize = 16;

/// Parses by scanned directory and wanted cwd (a Codex parse depends on
/// it), then transcript. Each `list` keeps only the transcripts it read, so
/// an entry is bounded by [`SCAN_LIMIT`], and only the last [`CACHE_DIRS`]
/// listed directories are kept.
type Cache = Vec<((PathBuf, PathBuf), HashMap<PathBuf, Cached>)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

/// Sessions in the transcripts under `root` (`depth` directory levels down)
/// whose cwd is `cwd` (canonical), newest first. Transcripts unchanged since
/// the last call are not parsed again.
fn list(
    root: PathBuf,
    depth: usize,
    parse: Parser,
    cwd: PathBuf,
    limit: usize,
) -> Vec<TranscriptSession> {
    let mut files: Vec<(PathBuf, Timestamp, u64)> = jsonl_files(&root, depth)
        .into_iter()
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?;
            Some((p, mtime(&m)?, m.len()))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    let key = (root, cwd.clone());
    let mut old = {
        let mut cache = paseo_core::lock(&CACHE);
        let at = cache.iter().position(|(k, _)| *k == key);
        at.map(|i| cache.remove(i).1).unwrap_or_default()
    };
    let mut kept = HashMap::new();
    let out = files
        .into_iter()
        .take(SCAN_LIMIT)
        .filter_map(|(path, t, len)| {
            let session = match old.remove(&path) {
                Some(c) if c.mtime == t && c.len == len => c.session,
                _ => parse(&path, &cwd),
            };
            let found = session.clone();
            kept.insert(
                path,
                Cached {
                    mtime: t,
                    len,
                    session,
                },
            );
            let mut s = found?;
            (canonical(Path::new(&s.cwd)) == cwd).then(|| {
                s.last_activity_at = t;
                s.into()
            })
        })
        .take(limit)
        .collect();
    let mut cache = paseo_core::lock(&CACHE);
    // A concurrent `list` of the same directory may have put it back.
    cache.retain(|(k, _)| *k != key);
    if cache.len() >= CACHE_DIRS {
        cache.remove(0);
    }
    cache.push((key, kept));
    drop(cache);
    out
}

/// Whether session `session_id` ran in `cwd` (the import's cwd check),
/// looking only at `files`, the transcripts named after the session.
fn ran_in(files: &[PathBuf], parse: Parser, cwd: &Path, session_id: &str) -> bool {
    let cwd = canonical(cwd);
    files.iter().filter(|p| p.is_file()).any(|p| {
        parse(p, &cwd)
            .is_some_and(|s| s.session_id == session_id && canonical(Path::new(&s.cwd)) == cwd)
    })
}

pub(crate) fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn mtime(m: &std::fs::Metadata) -> Option<Timestamp> {
    let t = m.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as Timestamp)
}

/// `*.jsonl` files under `dir`, descending `depth` more directory levels.
pub(crate) fn jsonl_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out = vec![];
    for e in entries.flatten() {
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() && depth > 0 {
            out.extend(jsonl_files(&path, depth - 1));
        } else if ft.is_file() && path.extension().is_some_and(|x| x == "jsonl") {
            out.push(path);
        }
    }
    out
}

/// Claude Code's project directory name for a cwd (a port of the Agent
/// SDK's encoding; see `packages/server/.../claude/project-dir.ts`).
pub(crate) fn encode(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let replaced: String = s
        .encode_utf16()
        .map(|u| match char::from_u32(u32::from(u)) {
            Some(c) if c.is_ascii_alphanumeric() => c,
            _ => '-',
        })
        .collect();
    if replaced.len() <= PROJECT_DIR_CAP {
        return replaced;
    }
    format!("{}-{}", &replaced[..PROJECT_DIR_CAP], hash_suffix(&s))
}

/// JS `Math.abs(h).toString(36)` of the `h = (h << 5) - h + charCode | 0` hash.
fn hash_suffix(s: &str) -> String {
    let h = s.encode_utf16().fold(0i32, |h, u| {
        (h << 5).wrapping_sub(h).wrapping_add(i32::from(u))
    });
    let mut n = i64::from(h).unsigned_abs();
    if n == 0 {
        return "0".into();
    }
    let mut digits = vec![];
    while n > 0 {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
    }
    digits.iter().rev().collect()
}

/// The records of one Claude transcript, one in memory at a time (`locatedRecords` in
/// transcript-history.ts). A line that is no JSON object is skipped. A read error is an item,
/// and the last one: what came before it is not the whole transcript.
pub(crate) struct ClaudeRecords {
    path: PathBuf,
    /// Up to the length at opening, so a transcript that is still written to has an end.
    reader: Option<std::io::Take<BufReader<std::fs::File>>>,
}

impl ClaudeRecords {
    pub(crate) fn open(path: &Path) -> std::io::Result<Self> {
        let at = |e| with_path(&e, path);
        // Opening a folder succeeds on some platforms, and must not look like an empty transcript.
        let folder = || {
            let path = path.display();
            std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                format!("EISDIR: illegal operation on a directory, read '{path}'"),
            )
        };
        if std::fs::metadata(path).map_err(at)?.is_dir() {
            return Err(folder());
        }
        let file = std::fs::File::open(path).map_err(at)?;
        let len = file.metadata().map_err(at)?.len();
        Ok(Self {
            path: path.into(),
            reader: Some(BufReader::with_capacity(64 * 1024, file).take(len)),
        })
    }

    fn read(&mut self) -> std::io::Result<Option<Value>> {
        let Some(r) = &mut self.reader else {
            return Ok(None);
        };
        loop {
            // A new buffer per record: a long one must not stay for the rest of the file.
            let mut line = vec![];
            if r.by_ref()
                .take(MAX_CLAUDE_RECORD + 1)
                .read_until(b'\n', &mut line)?
                == 0
            {
                return Ok(None);
            }
            if line.len() as u64 > MAX_CLAUDE_RECORD && line.last() != Some(&b'\n') {
                skip_line(r)?;
            } else if let Some(v) = parse_line::<Value>(&line).filter(Value::is_object) {
                return Ok(Some(v));
            }
        }
    }
}

impl Iterator for ClaudeRecords {
    type Item = std::io::Result<Value>;

    fn next(&mut self) -> Option<Self::Item> {
        let next = self.read().map_err(|e| with_path(&e, &self.path));
        if !matches!(next, Ok(Some(_))) {
            self.reader = None;
        }
        next.transpose()
    }
}

/// `e` with the path it is about, which the user needs to fix it.
pub(crate) fn with_path(e: &std::io::Error, path: &Path) -> std::io::Error {
    std::io::Error::new(e.kind(), format!("{e}: {}", path.display()))
}

/// Each JSON line of a Codex rollout; unparsable lines and lines over
/// [`MAX_LINE`] are skipped.
pub(crate) fn records(path: &Path) -> impl Iterator<Item = Value> {
    let reader = std::fs::File::open(path).ok().map(BufReader::new);
    reader.into_iter().flat_map(|mut r| {
        std::iter::from_fn(move || {
            let mut buf = vec![];
            loop {
                buf.clear();
                match (&mut r).take(MAX_LINE).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) if buf.last() != Some(&b'\n') && buf.len() as u64 == MAX_LINE => {
                        skip_line(&mut r).ok()?;
                    }
                    Ok(_) => {
                        if let Some(v) = parse_line(&buf) {
                            return Some(v);
                        }
                    }
                }
            }
        })
    })
}

/// One transcript line, parsed as JSON's own readers would (TS): invalid
/// UTF-8 becomes U+FFFD, and so does a `\uXXXX` escape of an unpaired
/// surrogate (Claude Code writes one when it cuts a string mid-pair).
fn parse_line<T: serde::de::DeserializeOwned>(buf: &[u8]) -> Option<T> {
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
fn sanitize(input: &[u8], eof: bool, out: &mut Vec<u8>) -> usize {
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

/// `inner` passed through [`sanitize`] as it streams.
struct Sanitized<R> {
    inner: R,
    raw: Vec<u8>,
    out: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<R> Sanitized<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            raw: vec![],
            out: vec![],
            pos: 0,
            eof: false,
        }
    }
}

impl<R: Read> Read for Sanitized<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos == self.out.len() {
            if self.eof && self.raw.is_empty() {
                return Ok(0);
            }
            if !self.eof {
                let start = self.raw.len();
                self.raw.resize(start + 64 * 1024, 0);
                let read = self.inner.read(&mut self.raw[start..]);
                self.raw.truncate(start + *read.as_ref().unwrap_or(&0));
                self.eof = read? == 0;
            }
            self.out.clear();
            self.pos = 0;
            let used = sanitize(&self.raw, self.eof, &mut self.out);
            self.raw.drain(..used);
        }
        let n = buf.len().min(self.out.len() - self.pos);
        buf[..n].copy_from_slice(&self.out[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Consume the rest of the current line without buffering it.
fn skip_line(r: &mut impl BufRead) -> std::io::Result<()> {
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

fn preview(text: &str) -> Option<String> {
    let s = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!s.is_empty()).then(|| s.chars().take(PREVIEW_CHARS).collect())
}

fn non_empty(v: &Value) -> Option<String> {
    let s = v.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

#[derive(Default)]
struct Acc {
    session_id: Option<String>,
    cwd: Option<String>,
    name: Option<String>,
    first: Option<String>,
    last: Option<String>,
}

impl Acc {
    fn prompt(&mut self, text: &str) {
        if let Some(p) = preview(text) {
            self.first.get_or_insert_with(|| p.clone());
            self.last = Some(p);
        }
    }

    fn finish(self, provider: &str) -> Option<ProviderSession> {
        Some(ProviderSession {
            provider: provider.into(),
            session_id: self.session_id?,
            cwd: self.cwd?,
            title: self
                .name
                .as_deref()
                .map(cap_title)
                .or_else(|| self.first.clone()),
            first_prompt: self.first,
            last_prompt: self.last,
            last_activity_at: 0,
        })
    }
}

/// Text Codex injects as a user message (context, instructions).
pub(crate) fn is_codex_noise(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with('<') || t.starts_with("# AGENTS.md") || t.starts_with("Caveat:")
}

// ---------------------------------------------------------------- Claude
//
// A port of the TS daemon's `parseClaudeSessionDescriptor`
// (packages/server/.../claude/agent.ts), plus one fix: whole
// `<system-reminder>` blocks are not prompts (TS titled such sessions with
// the reminder text).

/// JS `\s` and `String.prototype.trim`: U+FEFF is whitespace, U+0085 is not.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// The first `n` UTF-16 units of `s` (JS `slice(0, n)`), backing off one
/// unit rather than splitting a surrogate pair.
fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// `normalizeImportablePromptPreview`: whitespace runs become one space, cut
/// to [`PREVIEW_CHARS`] UTF-16 units.
fn import_preview(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len().min(4 * PREVIEW_CHARS));
    let mut in_space = false;
    let mut units = 0;
    for c in js_trim(text).chars() {
        let c = if is_js_space(c) {
            if in_space {
                continue;
            }
            in_space = true;
            ' '
        } else {
            in_space = false;
            c
        };
        units += c.len_utf16();
        if units > PREVIEW_CHARS {
            break;
        }
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

/// The text between the first `<tag>` and the first `</tag>` after it.
pub(crate) fn tag_body<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

/// "[Request interrupted by user]", "... for tool use]", ...
fn is_interrupt_placeholder(t: &str) -> bool {
    t.strip_prefix("[Request interrupted by user")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|middle| !middle.contains(']'))
}

/// Text Claude Code writes as a user message that the user did not type:
/// interrupt placeholders, "No response requested.", command output echoes
/// and background task notifications.
fn is_transcript_noise(t: &str) -> bool {
    is_interrupt_placeholder(t)
        || t == "No response requested."
        || (t.starts_with("<local-command-stdout>") && t.ends_with("</local-command-stdout>"))
        || is_task_notification(t)
}

/// A `<task-notification>` Claude Code delivers as a user message when a
/// background task finishes. `t` is already stripped of reminders.
pub(crate) fn is_task_notification(t: &str) -> bool {
    t.starts_with("<task-notification>") && t.ends_with("</task-notification>")
}

const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

/// `t` without the whole `<system-reminder>` blocks Claude Code puts before
/// or after a prompt.
pub(crate) fn strip_reminders(mut t: &str) -> &str {
    loop {
        t = js_trim(t);
        if let Some(rest) = t.strip_prefix(REMINDER_OPEN)
            && let Some(end) = rest.find(REMINDER_CLOSE)
        {
            t = &rest[end + REMINDER_CLOSE.len()..];
            continue;
        }
        if let Some(head) = t.strip_suffix(REMINDER_CLOSE)
            && let Some(start) = head.rfind(REMINDER_OPEN)
            && !head[start..].contains(REMINDER_CLOSE)
        {
            t = &head[..start];
            continue;
        }
        return t;
    }
}

/// `/name` from a slash command's `<command-name>` (else `<command-message>`).
fn command_prompt_name(text: &str) -> Option<String> {
    let name = tag_body(text, "command-name")
        .map(js_trim)
        .filter(|n| !n.is_empty())
        .or_else(|| {
            tag_body(text, "command-message")
                .map(js_trim)
                .filter(|m| !m.is_empty())
        })?;
    Some(if name.starts_with('/') {
        name.to_string()
    } else {
        format!("/{name}")
    })
}

/// `normalizeClaudeUserPromptText`: a slash command's wrapper becomes
/// `/name args`.
pub(crate) fn user_prompt_text(t: &str) -> Option<String> {
    if tag_body(t, "command-message").is_none() {
        return (!t.is_empty()).then(|| t.to_string());
    }
    let command = command_prompt_name(t)?;
    match tag_body(t, "command-args").map(js_trim) {
        Some(args) if !args.is_empty() => Some(format!("{command} {args}")),
        _ => Some(command),
    }
}

/// A text the user typed, trimmed and without reminder blocks; `None` for
/// blanks and noise.
pub(crate) fn typed_text(text: &str) -> Option<&str> {
    let t = strip_reminders(text);
    (!t.is_empty() && !is_transcript_noise(t)).then_some(t)
}

/// One JSON value of a transcript record, reduced to what the import reads.
/// Arrays and objects are skipped without buffering them.
enum Peek {
    Str(String),
    Bool(bool),
    Num(f64),
    Null,
    Compound,
}

impl Peek {
    /// JS truthiness.
    fn truthy(&self) -> bool {
        match self {
            Peek::Str(s) => !s.is_empty(),
            Peek::Bool(b) => *b,
            Peek::Num(n) => *n != 0.0 && !n.is_nan(),
            Peek::Null => false,
            Peek::Compound => true,
        }
    }

    fn into_string(self) -> Option<String> {
        match self {
            Peek::Str(s) => Some(s),
            _ => None,
        }
    }
}

struct PeekVisitor;

impl<'de> Visitor<'de> for PeekVisitor {
    type Value = Peek;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Peek, E> {
        Ok(Peek::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Peek, E> {
        Ok(Peek::Num(v as f64))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Peek, E> {
        Ok(Peek::Num(v as f64))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Peek, E> {
        Ok(Peek::Num(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Peek, E> {
        Ok(Peek::Str(v.to_string()))
    }
    fn visit_string<E>(self, v: String) -> Result<Peek, E> {
        Ok(Peek::Str(v))
    }
    fn visit_unit<E>(self) -> Result<Peek, E> {
        Ok(Peek::Null)
    }
    fn visit_none<E>(self) -> Result<Peek, E> {
        Ok(Peek::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Peek, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Peek::Compound)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Peek, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Peek::Compound)
    }
}

impl<'de> Deserialize<'de> for Peek {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(PeekVisitor)
    }
}

/// `message.content`: a string, the prompt found in a block list (the first
/// typed text block decides), or anything else.
enum Content {
    Str(String),
    Blocks(Option<String>),
    Other,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Content;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("message content")
            }
            fn visit_str<E>(self, v: &str) -> Result<Content, E> {
                Ok(Content::Str(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Content, E> {
                Ok(Content::Str(v))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
                let mut found = None;
                while let Some(block) = seq.next_element::<BlockText>()? {
                    if let Some(t) = block.0.as_deref().and_then(typed_text) {
                        found = Some(user_prompt_text(t));
                        break;
                    }
                }
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Content::Blocks(found.flatten()))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Content, A::Error> {
                PeekVisitor.visit_map(map).map(|_| Content::Other)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Content, E> {
                Ok(Content::Other)
            }
            fn visit_unit<E>(self) -> Result<Content, E> {
                Ok(Content::Other)
            }
        }
        d.deserialize_any(V)
    }
}

/// A content block's string `text`; the rest of the block (image data) is
/// skipped unread.
struct BlockText(Option<String>);

impl<'de> Deserialize<'de> for BlockText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = BlockText;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a content block")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<BlockText, A::Error> {
                let mut text = None;
                while let Some(key) = map.next_key::<KeyName>()? {
                    if key.0 == "text" {
                        text = map.next_value::<Peek>()?.into_string();
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(BlockText(text))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<BlockText, A::Error> {
                PeekVisitor.visit_seq(seq).map(|_| BlockText(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
            fn visit_unit<E>(self) -> Result<BlockText, E> {
                Ok(BlockText(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// An object key (keys are short; borrowed or not).
struct KeyName(String);

impl<'de> Deserialize<'de> for KeyName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(KeyName)
    }
}

/// A record's `message`: whether it is truthy, and the prompt it carries
/// (`extractClaudeUserText`).
struct Message {
    truthy: bool,
    text: Option<String>,
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Message;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a message")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Message, A::Error> {
                let (mut content, mut text) = (Content::Other, None);
                while let Some(key) = map.next_key::<KeyName>()? {
                    match key.0.as_str() {
                        "content" => content = map.next_value()?,
                        "text" => text = map.next_value::<Peek>()?.into_string(),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let one = |s: &str| typed_text(s).and_then(user_prompt_text);
                let text = match (content, text) {
                    (Content::Str(s), _) => one(&s),
                    (_, Some(s)) => one(&s),
                    (Content::Blocks(found), None) => found,
                    (Content::Other, None) => None,
                };
                Ok(Message { truthy: true, text })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Message, A::Error> {
                PeekVisitor.visit_seq(seq).map(Message::scalar)
            }
            fn visit_str<E>(self, v: &str) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Str(v.to_string())))
            }
            fn visit_bool<E>(self, v: bool) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Num(v as f64)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Num(v as f64)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Num(v)))
            }
            fn visit_unit<E>(self) -> Result<Message, E> {
                Ok(Message::scalar(Peek::Null))
            }
        }
        d.deserialize_any(V)
    }
}

impl Message {
    fn scalar(p: Peek) -> Self {
        Self {
            truthy: p.truthy(),
            text: None,
        }
    }
}

/// The fields of one transcript record that the import reads.
#[derive(Default)]
struct Entry {
    is_object: bool,
    sidechain: bool,
    ty: Option<String>,
    synthetic: bool,
    session_id: Option<String>,
    cwd: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    message: Option<Message>,
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Entry;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a transcript record")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
                let mut e = Entry {
                    is_object: true,
                    ..Entry::default()
                };
                let (mut meta, mut synth, mut no_command, mut tool_result) =
                    (false, false, false, false);
                while let Some(key) = map.next_key::<KeyName>()? {
                    let peek = |map: &mut A| map.next_value::<Peek>();
                    match key.0.as_str() {
                        "isSidechain" => e.sidechain = peek(&mut map)?.truthy(),
                        "type" => e.ty = peek(&mut map)?.into_string(),
                        "isMeta" => meta = matches!(peek(&mut map)?, Peek::Bool(true)),
                        "isSynthetic" => synth = matches!(peek(&mut map)?, Peek::Bool(true)),
                        "noCommandRan" => {
                            no_command = matches!(peek(&mut map)?, Peek::Bool(true));
                        }
                        "toolUseResult" => tool_result = peek(&mut map)?.truthy(),
                        "sessionId" => e.session_id = peek(&mut map)?.into_string(),
                        "cwd" => e.cwd = peek(&mut map)?.into_string(),
                        "customTitle" => e.custom_title = peek(&mut map)?.into_string(),
                        "aiTitle" => e.ai_title = peek(&mut map)?.into_string(),
                        // Only user records' messages are read; an assistant
                        // message is skipped when its type came first.
                        "message" if e.ty.as_deref().is_none_or(|t| t == "user") => {
                            e.message = Some(map.next_value()?);
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                e.synthetic = meta || synth || no_command || tool_result;
                Ok(e)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Entry, A::Error> {
                PeekVisitor.visit_seq(seq).map(|_| Entry::default())
            }
            fn visit_str<E>(self, _: &str) -> Result<Entry, E> {
                Ok(Entry::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<Entry, E> {
                Ok(Entry::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Entry, E> {
                Ok(Entry::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Entry, E> {
                Ok(Entry::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Entry, E> {
                Ok(Entry::default())
            }
            fn visit_unit<E>(self) -> Result<Entry, E> {
                Ok(Entry::default())
            }
        }
        d.deserialize_any(V)
    }
}

/// `normalizeClaudeSessionTitle`, cut to [`TITLE_CHARS`].
fn session_title(title: &str) -> Option<String> {
    let t = js_trim(title);
    (!t.is_empty()).then(|| cap_title(t))
}

/// `t` cut to [`TITLE_CHARS`] characters.
fn cap_title(t: &str) -> String {
    match t.char_indices().nth(TITLE_CHARS) {
        Some((i, _)) => t[..i].to_string(),
        None => t.to_string(),
    }
}

#[derive(Default)]
struct ClaudeAcc {
    session_id: Option<String>,
    /// `session_id` came from the transcript's UUID file name, so records
    /// do not change it.
    file_session_id: bool,
    cwd: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    first_preview: Option<String>,
    last_preview: Option<String>,
}

/// JS `!value` for the accumulator's string slots.
fn unset(v: &Option<String>) -> bool {
    v.as_deref().is_none_or(str::is_empty)
}

impl ClaudeAcc {
    /// `applyClaudeSessionEntryToAccumulator`: sidechain and synthetic
    /// (`isMeta`, `isSynthetic`, a `/model` switch's `noCommandRan`, tool
    /// result) user records count for nothing, not even their cwd.
    fn apply(&mut self, e: Entry) {
        if !e.is_object || e.sidechain {
            return;
        }
        let ty = e.ty.as_deref();
        if ty == Some("user") && e.synthetic {
            return;
        }
        // Claude Code names a transcript `<sessionId>.jsonl`. A fork's
        // transcript starts with lines copied from the parent, which carry
        // the parent's `sessionId`, so a UUID file name decides; otherwise
        // the latest non-blank `sessionId` does.
        if !self.file_session_id
            && e.session_id
                .as_deref()
                .is_some_and(|s| !js_trim(s).is_empty())
        {
            self.session_id = e.session_id;
        }
        if unset(&self.cwd) && e.cwd.is_some() {
            self.cwd = e.cwd;
        }
        match ty {
            // A blank rename clears the title, as in TS.
            Some("custom-title") if e.custom_title.is_some() => {
                self.custom_title = e.custom_title.as_deref().and_then(session_title);
            }
            Some("ai-title") if e.ai_title.is_some() => {
                self.ai_title = e.ai_title.as_deref().and_then(session_title);
            }
            Some("user") => {
                if let Some(text) = e.message.filter(|m| m.truthy).and_then(|m| m.text) {
                    let preview = import_preview(&text);
                    if self.first_prompt.is_none() {
                        self.first_preview.clone_from(&preview);
                        self.first_prompt = Some(text);
                    }
                    self.last_preview = preview;
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Option<ProviderSession> {
        let session_id = self.session_id.filter(|s| !s.is_empty())?;
        let cwd = self.cwd.filter(|s| !s.is_empty())?;
        let title = self
            .custom_title
            .or(self.ai_title)
            .or_else(|| session_title(self.first_prompt.as_deref()?))
            .unwrap_or_else(|| format!("Claude session {}", utf16_prefix(&session_id, 8)));
        Some(ProviderSession {
            provider: "claude".into(),
            session_id,
            cwd,
            title: Some(title),
            first_prompt: self.first_preview,
            last_prompt: self.last_preview,
            last_activity_at: 0,
        })
    }
}

/// The rest of the current line, then EOF.
struct LineRead<'a, R> {
    inner: &'a mut R,
    done: bool,
}

impl<R: BufRead> Read for LineRead<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        let chunk = self.inner.fill_buf()?;
        if chunk.is_empty() {
            self.done = true;
            return Ok(0);
        }
        let k = chunk.len().min(out.len());
        let (n, eol) = match chunk[..k].iter().position(|&b| b == b'\n') {
            Some(i) => (i, true),
            None => (k, false),
        };
        out[..n].copy_from_slice(&chunk[..n]);
        self.inner.consume(n + usize::from(eol));
        self.done = eol;
        Ok(n)
    }
}

/// `"<key>"\s*:` at each match of `key` in `line`: the bytes after the colon.
fn after_key<'a>(line: &'a [u8], key: &'a [u8]) -> impl Iterator<Item = &'a [u8]> + 'a {
    let ws = |b: &&u8| b.is_ascii_whitespace();
    (0..line.len()).filter_map(move |i| {
        let rest = line[i..].strip_prefix(b"\"")?.strip_prefix(key)?;
        let rest = rest.strip_prefix(b"\"")?;
        let rest = &rest[rest.iter().take_while(ws).count()..];
        let rest = rest.strip_prefix(b":")?;
        Some(&rest[rest.iter().take_while(ws).count()..])
    })
}

impl ClaudeAcc {
    /// `shouldParseClaudeSessionDescriptorLine`: only a line that can change
    /// the descriptor is parsed (an assistant reply is not).
    fn wants(&self, line: &[u8]) -> bool {
        let titled = |v: &[u8]| {
            [&b"\"user\""[..], b"\"custom-title\"", b"\"ai-title\""]
                .iter()
                .any(|t| v.starts_with(t))
        };
        after_key(line, b"type").any(titled)
            || (!self.file_session_id && after_key(line, b"sessionId").next().is_some())
            || (unset(&self.cwd) && after_key(line, b"cwd").next().is_some())
    }
}

/// Each record of a Claude transcript that can change `acc`. A line of
/// [`MAX_LINE`] or more (a prompt with a pasted image) is parsed as it
/// streams in, so its prompt is still read while image data is skipped
/// unbuffered.
fn claude_entries(r: &mut impl BufRead, acc: &mut ClaudeAcc, discovery: bool) {
    let mut buf = vec![];
    loop {
        // Project discovery only needs the first prompt to reject metadata sessions.
        if discovery && acc.first_preview.is_some() && !unset(&acc.cwd) && !unset(&acc.session_id) {
            return;
        }
        buf.clear();
        match (&mut *r).take(MAX_LINE).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if buf.last() == Some(&b'\n') || (buf.len() as u64) < MAX_LINE {
            if acc.wants(&buf)
                && let Some(e) = parse_line::<Entry>(&buf)
            {
                acc.apply(e);
            }
            continue;
        }
        let mut line = LineRead {
            inner: &mut *r,
            done: false,
        };
        let reader =
            BufReader::with_capacity(64 * 1024, Sanitized::new(buf.as_slice().chain(&mut line)));
        let mut de = serde_json::Deserializer::from_reader(reader);
        let entry = Entry::deserialize(&mut de).and_then(|e| de.end().map(|()| e));
        if !line.done && skip_line(r).is_err() {
            return;
        }
        if let Ok(e) = entry {
            acc.apply(e);
        }
    }
}

fn parse_claude(path: &Path, _cwd: &Path) -> Option<ProviderSession> {
    claude_session(path, false)
}

/// The session id a transcript's file name gives: its stem, when that is a
/// UUID (`resolveClaudeSessionIdFromFilePath`).
fn claude_file_session_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl").unwrap_or(name);
    let groups: Vec<&str> = stem.split('-').collect();
    let uuid = groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()));
    uuid.then(|| stem.to_string())
}

fn claude_session(path: &Path, discovery: bool) -> Option<ProviderSession> {
    let mut r = BufReader::with_capacity(64 * 1024, std::fs::File::open(path).ok()?);
    let session_id = claude_file_session_id(path);
    let mut acc = ClaudeAcc {
        file_session_id: session_id.is_some(),
        session_id,
        ..ClaudeAcc::default()
    };
    claude_entries(&mut r, &mut acc, discovery);
    acc.finish()
}
fn parse_codex(path: &Path, cwd: &Path) -> Option<ProviderSession> {
    codex_session(path, Some(cwd))
}

fn codex_session(path: &Path, cwd: Option<&Path>) -> Option<ProviderSession> {
    let mut acc = Acc::default();
    // Older rollouts log typed prompts as `event_msg/user_message`; newer
    // ones only as `response_item` messages (mixed with injected context).
    let mut events = Acc::default();
    let mut records = records(path);
    // The first line is the `session_meta`: skip other directories' rollouts
    // without reading them.
    let meta = records.next()?;
    let p = &meta["payload"];
    if meta["type"] != "session_meta" {
        return None;
    }
    acc.session_id = non_empty(&p["id"]);
    acc.cwd = non_empty(&p["cwd"]);
    let actual = Path::new(acc.cwd.as_deref()?);
    if cwd.is_some_and(|c| canonical(actual) != c) {
        return None;
    }
    for r in records {
        let p = &r["payload"];
        match (r["type"].as_str(), p["type"].as_str()) {
            (Some("event_msg"), Some("user_message")) => {
                if let Some(t) = p["message"].as_str().filter(|t| !is_codex_noise(t)) {
                    events.prompt(t);
                }
            }
            (Some("event_msg"), Some("thread_name_updated")) => {
                acc.name = non_empty(&p["thread_name"]).or(acc.name);
            }
            (Some("response_item"), Some("message")) if p["role"] == "user" => {
                let text = p["content"].as_array().and_then(|c| {
                    c.iter()
                        .filter_map(|b| b["text"].as_str())
                        .find(|t| !t.trim().is_empty() && !is_codex_noise(t))
                });
                if let Some(t) = text {
                    acc.prompt(t);
                }
            }
            _ => {}
        }
        if cwd.is_none() && (events.first.is_some() || acc.first.is_some()) {
            break;
        }
    }
    if events.first.is_some() {
        acc.first = events.first;
        acc.last = events.last;
    }
    acc.finish("codex")
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct RecentParams {
    providers: Option<Vec<String>>,
    since: Timestamp,
}

pub(crate) fn recent(
    providers: &crate::providers::Providers,
    p: RecentParams,
) -> paseo_core::agent_api::RecentSessions {
    use paseo_core::agent_api::{RecentSession, RecentSessions, SessionProviderError};
    let mut found = RecentSessions::default();
    let mut selected = p.providers.unwrap_or_else(|| providers.ids());
    selected.sort();
    selected.dedup();
    for provider in selected {
        if !providers.enabled(&provider) {
            continue;
        }
        let Some((_, dir)) = providers.transcripts(&provider) else {
            continue;
        };
        let (root, depth) = match provider.as_str() {
            "claude" => (dir.join("projects"), 1),
            "codex" => (dir.join("sessions"), 3),
            _ => continue,
        };
        if let Err(error) = std::fs::read_dir(&root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                found.provider_errors.push(SessionProviderError {
                    provider,
                    message: error.to_string(),
                });
            }
            continue;
        }
        let mut files: Vec<_> = jsonl_files(&root, depth)
            .into_iter()
            .filter_map(|path| {
                let time = mtime(&path.metadata().ok()?)?;
                (time >= p.since).then_some((time, path))
            })
            .collect();
        files.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (last_activity_at, path) in files.into_iter().take(SCAN_LIMIT) {
            let session = if provider == "claude" {
                claude_session(&path, true)
            } else {
                codex_session(&path, None)
            };
            let Some(session) = session else { continue };
            if !Path::new(&session.cwd).is_absolute()
                || session.first_prompt.as_deref().is_some_and(|s| {
                    s.trim_start().starts_with(
                        "Generate metadata for a coding agent based on the user prompt.",
                    )
                })
            {
                continue;
            }
            found.sessions.push(RecentSession {
                provider: provider.clone(),
                cwd: session.cwd,
                last_activity_at,
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_the_claude_sdk() {
        assert_eq!(encode(Path::new("/home/x/my.repo")), "-home-x-my-repo");
        // Values from the JS implementation.
        let long = format!("/tmp/{}", "a".repeat(250));
        assert_eq!(
            encode(Path::new(&long)),
            format!("{}-bxbzwn", &long.replace('/', "-")[..200])
        );
        assert_eq!(hash_suffix("/home/x/é😀"), "lp9lis");
        // Each UTF-16 unit becomes one dash, as in JS.
        assert_eq!(encode(Path::new("/é😀")), "----");
    }

    /// Claude Code composes accents before it names the folder on macOS, and a path from the
    /// file system can hold them decomposed. The search by session finds the transcript.
    #[test]
    fn finds_a_transcript_whose_path_has_a_decomposed_accent() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (composed, decomposed) = (Path::new("/w/caf\u{e9}"), Path::new("/w/cafe\u{301}"));
        let written = claude_transcript(dir.path(), composed, "s1");
        assert_ne!(written, claude_transcript(dir.path(), decomposed, "s1"));
        std::fs::create_dir_all(written.parent().unwrap())?;
        std::fs::write(&written, "{}\n")?;
        assert_eq!(
            find_claude_transcript(dir.path(), decomposed, "s1"),
            written
        );
        Ok(())
    }

    #[test]
    fn skips_long_lines_and_other_cwds() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout.jsonl");
        let big = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_LINE as usize + 10));
        let meta = r#"{"type":"session_meta","payload":{"id":"s1","cwd":"/nowhere/a"}}"#;
        let prompt = r#"{"type":"event_msg","payload":{"type":"user_message","message":"hi"}}"#;
        std::fs::write(&path, format!("{meta}\n{big}\n{prompt}\n"))?;
        let got: Vec<Value> = records(&path).collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1]["payload"]["message"], "hi");
        let s = parse_codex(&path, Path::new("/nowhere/a"));
        assert_eq!(s.and_then(|s| s.first_prompt).as_deref(), Some("hi"));
        assert!(parse_codex(&path, Path::new("/nowhere/b")).is_none());
        Ok(())
    }

    fn claude_json(lines: &[String]) -> std::io::Result<Value> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, lines.join("\n"))?;
        Ok(parse_claude(&path, dir.path()).map_or(Value::Null, |s| {
            serde_json::json!({
                "providerHandleId": s.session_id,
                "cwd": s.cwd,
                "title": s.title,
                "firstPromptPreview": s.first_prompt,
                "lastPromptPreview": s.last_prompt,
            })
        }))
    }

    /// Cases recorded from the TS daemon (`parseClaudeSessionDescriptor`,
    /// `extractClaudeUserText`, `normalizeImportablePromptPreview`). Three
    /// deliberate differences are baked into the expectations: a preview cut
    /// never splits a surrogate pair, whole `<system-reminder>` blocks are
    /// not prompts, and a title is cut to [`TITLE_CHARS`].
    #[test]
    fn matches_the_recorded_ts_cases() -> std::io::Result<()> {
        let cases = include_str!("../tests/fixtures/claude_sessions.jsonl");
        let mut n = 0;
        for line in cases.lines().filter(|l| !l.is_empty()) {
            let case: Value = serde_json::from_str(line)?;
            let (arg, want) = (&case["arg"], &case["expect"]);
            let got = match case["fn"].as_str() {
                Some("claudeDescriptorFromLines") => {
                    let lines: Vec<String> = serde_json::from_value(arg.clone())?;
                    claude_json(&lines)?
                }
                Some("claudeUserText") => {
                    let m: Message = serde_json::from_value(arg.clone())?;
                    m.text.map_or(Value::Null, Value::String)
                }
                Some("promptPreview") => arg
                    .as_str()
                    .and_then(import_preview)
                    .map_or(Value::Null, Value::String),
                other => panic!("unknown case {other:?}"),
            };
            assert_eq!(&got, want, "case {line}");
            n += 1;
        }
        assert_eq!(n, 168);
        Ok(())
    }

    fn user(content: Value) -> String {
        serde_json::json!({
            "sessionId": "5f1c2a9e-1111", "cwd": "/p", "type": "user",
            "message": {"role": "user", "content": content},
        })
        .to_string()
    }

    #[test]
    fn reads_the_prompt_of_a_line_over_the_limit() -> std::io::Result<()> {
        let image = "A".repeat(MAX_LINE as usize + 200_000);
        let first = user(serde_json::json!([
            {"type": "image", "source": {"type": "base64", "data": image}},
            {"type": "text", "text": "what is in this screenshot?"},
        ]));
        assert!(first.len() as u64 > MAX_LINE);
        let got = claude_json(&[first, user(serde_json::json!("thanks"))])?;
        assert_eq!(got["title"], "what is in this screenshot?");
        assert_eq!(got["firstPromptPreview"], "what is in this screenshot?");
        assert_eq!(got["lastPromptPreview"], "thanks");

        // A long assistant line, a long broken line, then a prompt.
        let long = "b".repeat(MAX_LINE as usize * 2);
        let assistant = serde_json::json!({
            "type": "assistant", "sessionId": "5f1c2a9e-1111", "cwd": "/p",
            "message": {"content": [{"type": "text", "text": long}]},
        })
        .to_string();
        let broken = format!("{{\"type\":\"user\",\"x\":\"{long}");
        let got = claude_json(&[assistant, broken, user(serde_json::json!("next"))])?;
        assert_eq!(got["title"], "next");
        assert_eq!(got["cwd"], "/p");
        Ok(())
    }

    #[test]
    fn line_reader_stops_at_the_newline() -> std::io::Result<()> {
        let mut r = BufReader::with_capacity(4, &b"abcdefgh\nrest"[..]);
        let mut line = LineRead {
            inner: &mut r,
            done: false,
        };
        let mut got = String::new();
        line.read_to_string(&mut got)?;
        assert!(line.done);
        assert_eq!(got, "abcdefgh");
        let mut rest = String::new();
        r.read_to_string(&mut rest)?;
        assert_eq!(rest, "rest");
        Ok(())
    }

    #[test]
    fn reminders_and_meta_records_are_not_prompts() -> std::io::Result<()> {
        let meta = serde_json::json!({
            "sessionId": "5f1c2a9e-1111", "cwd": "/other", "type": "user", "isMeta": true,
            "message": {"content": "Caveat: generated by local commands"},
        })
        .to_string();
        let got = claude_json(&[
            meta,
            user(serde_json::json!(
                "<system-reminder>ctx</system-reminder>\n  fix the bug\n<system-reminder>more</system-reminder>"
            )),
            user(serde_json::json!(
                "<system-reminder>only context</system-reminder>"
            )),
            user(serde_json::json!([{"type": "text", "text": "[Request interrupted by user]"}])),
        ])?;
        assert_eq!(got["cwd"], "/p");
        assert_eq!(got["title"], "fix the bug");
        assert_eq!(got["lastPromptPreview"], "fix the bug");
        assert_eq!(strip_reminders("<system-reminder>a</system-reminder>"), "");
        assert_eq!(
            strip_reminders("<div>x</div> <system-reminder>"),
            "<div>x</div> <system-reminder>"
        );
        Ok(())
    }

    /// Upstream `claude/agent.model-switch-history.test.ts`: the `/model`
    /// row a model switch leaves (`noCommandRan`) is not the last prompt.
    #[test]
    fn a_model_switch_is_not_a_prompt() -> std::io::Result<()> {
        let switched = include_str!("../tests/fixtures/claude_model_switch.jsonl");
        let lines: Vec<String> = switched.lines().map(str::to_string).collect();
        let got = claude_json(&lines[..lines.len() - 3])?;
        assert_eq!(got["firstPromptPreview"], "first");
        assert_eq!(got["lastPromptPreview"], "second");
        let got = claude_json(&lines)?;
        assert_eq!(got["lastPromptPreview"], "third");
        Ok(())
    }

    #[test]
    fn lone_surrogates_and_bad_utf8_still_parse() -> std::io::Result<()> {
        let fix = |b: &[u8]| {
            let mut out = vec![];
            assert_eq!(sanitize(b, true, &mut out), b.len());
            out
        };
        assert_eq!(
            fix(br#"a\ud83d b\ud83d\ude00 \\ud83d \\\udc00 \ud83d\ud83d\ude00 \u00e9"#),
            br#"a\uFFFD b\ud83d\ude00 \\ud83d \\\uFFFD \uFFFD\ud83d\ude00 \u00e9"#
        );
        // Invalid UTF-8, as `String::from_utf8_lossy` decodes it.
        let bad: &[u8] = b"a\xE9b\xF0\x9F\x98c\xFF\xC3\xA9\xED\xA0\x80 \xE2\x82";
        assert_eq!(fix(bad), String::from_utf8_lossy(bad).as_bytes());
        let lone = r#"{"type":"user","sessionId":"s","cwd":"/p","message":{"content":"fix emoji \ud83d bug"}}"#;
        assert_eq!(
            claude_json(&[lone.into()])?["title"],
            "fix emoji \u{FFFD} bug"
        );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.jsonl");
        let mut bad =
            br#"{"type":"user","sessionId":"s","cwd":"/p","message":{"content":"caf"#.to_vec();
        bad.extend(b"\xE9\"}}\n");
        std::fs::write(&path, bad)?;
        let s = parse_claude(&path, dir.path());
        assert_eq!(s.and_then(|s| s.title).as_deref(), Some("caf\u{FFFD}"));
        Ok(())
    }

    #[test]
    fn the_stream_is_sanitized_across_chunk_boundaries() -> std::io::Result<()> {
        /// Hands out one byte per read.
        struct Trickle<'a>(&'a [u8]);
        impl Read for Trickle<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let Some((&b, rest)) = self.0.split_first() else {
                    return Ok(0);
                };
                out[0] = b;
                self.0 = rest;
                Ok(1)
            }
        }
        let input: &[u8] =
            b"x\\ud83d\\ude00 \\ud83d y \\\\ud83d \xF0\x9F\x98\x80\xE9 \\ud83d\\u0041 \xE2\x82";
        let mut whole = vec![];
        sanitize(input, true, &mut whole);
        let mut streamed = vec![];
        Sanitized::new(Trickle(input)).read_to_end(&mut streamed)?;
        assert_eq!(streamed, whole);
        assert_eq!(
            String::from_utf8(whole).ok().as_deref(),
            Some("x\\ud83d\\ude00 \\uFFFD y \\\\ud83d \u{1F600}\u{FFFD} \\uFFFD\\u0041 \u{FFFD}")
        );
        Ok(())
    }

    #[test]
    fn a_streamed_line_with_bad_text_still_parses() -> std::io::Result<()> {
        let image = "A".repeat(MAX_LINE as usize + 10);
        let line = |text: &str| {
            format!(
                r#"{{"type":"user","sessionId":"s","cwd":"/p","message":{{"content":[{{"type":"image","data":"{image}"}},{{"type":"text","text":"{text}"}}]}}}}"#
            )
            .into_bytes()
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.jsonl");
        let mut bytes = line("caf\u{E9}");
        let n = bytes.len();
        bytes[n - 7] = 0xE9; // `é` cut to its lead byte, then `"}]}}`
        bytes.remove(n - 6);
        bytes.push(b'\n');
        bytes.extend(line(r"emoji \ud83d bug"));
        std::fs::write(&path, bytes)?;
        let s = parse_claude(&path, dir.path());
        assert_eq!(
            s.as_ref().and_then(|s| s.first_prompt.as_deref()),
            Some("caf\u{FFFD}")
        );
        assert_eq!(
            s.as_ref().and_then(|s| s.last_prompt.as_deref()),
            Some("emoji \u{FFFD} bug")
        );
        Ok(())
    }

    #[test]
    fn only_lines_that_can_change_the_session_are_parsed() {
        let mut acc = ClaudeAcc::default();
        assert!(acc.wants(br#"{"type" : "user","x":1}"#));
        assert!(acc.wants(br#"{"a":{"type":"text"},"type":"ai-title"}"#));
        assert!(acc.wants(br#"{"type":"summary","sessionId":"s"}"#));
        assert!(acc.wants(br#"{"type":"summary","cwd" :"/p"}"#));
        acc.session_id = Some("s".into());
        acc.cwd = Some("/p".into());
        // Without a UUID file name the latest `sessionId` wins, so every
        // line carrying one is read.
        assert!(acc.wants(br#"{"type":"assistant","sessionId":"s","cwd":"/p"}"#));
        acc.file_session_id = true;
        assert!(!acc.wants(br#"{"type":"assistant","sessionId":"s","cwd":"/p"}"#));
        assert!(!acc.wants(br#"{"type":"assistant","text":"\"type\":\"user\""}"#));
        assert!(acc.wants(br#"{"type":"custom-title","customTitle":"t"}"#));
        // A skipped line is not even valid JSON-checked, as in TS.
        let got = claude_json(&[
            user(serde_json::json!("hello")),
            r#"{"type":"assistant","message":"#.into(),
        ]);
        assert_eq!(got.ok().map(|g| g["title"].clone()), Some("hello".into()));
    }

    #[test]
    fn custom_ai_and_codex_titles_are_capped() -> std::io::Result<()> {
        let long = "é".repeat(TITLE_CHARS + 50);
        let custom = serde_json::json!({"type": "custom-title", "customTitle": long});
        let ai = serde_json::json!({"type": "ai-title", "aiTitle": long});
        for title in [custom, ai] {
            let got = claude_json(&[user(serde_json::json!("hi")), title.to_string()])?;
            assert_eq!(got["title"], "é".repeat(TITLE_CHARS));
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout.jsonl");
        let lines = [
            serde_json::json!({"type": "session_meta", "payload": {"id": "c", "cwd": "/nowhere/a"}}),
            serde_json::json!({"type": "event_msg",
                "payload": {"type": "thread_name_updated", "thread_name": long}}),
        ];
        std::fs::write(&path, lines.map(|l| l.to_string()).join("\n"))?;
        let s = parse_codex(&path, Path::new("/nowhere/a"));
        assert_eq!(s.and_then(|s| s.title), Some("é".repeat(TITLE_CHARS)));
        Ok(())
    }

    #[test]
    fn the_cache_keeps_only_recent_directories() -> std::io::Result<()> {
        let state = tempfile::tempdir()?;
        let cwds = (0..CACHE_DIRS + 3)
            .map(|_| tempfile::tempdir())
            .collect::<std::io::Result<Vec<_>>>()?;
        for cwd in &cwds {
            Claude.list(state.path(), cwd.path(), 10);
        }
        let cache = paseo_core::lock(&CACHE);
        assert!(cache.len() <= CACHE_DIRS);
        let last = canonical(cwds[CACHE_DIRS + 2].path());
        assert!(cache.iter().any(|((_, cwd), _)| *cwd == last));
        Ok(())
    }

    #[test]
    fn a_title_from_the_first_prompt_is_capped() -> std::io::Result<()> {
        let long = "é".repeat(TITLE_CHARS + 50);
        let line = serde_json::json!({"type": "user", "sessionId": "s", "cwd": "/p",
            "message": {"content": long}});
        let got = claude_json(&[line.to_string()])?;
        assert_eq!(got["title"], "é".repeat(TITLE_CHARS));
        Ok(())
    }

    #[test]
    fn unchanged_transcripts_are_not_parsed_again() -> std::io::Result<()> {
        let state = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let cwd_s = canonical(cwd.path()).to_string_lossy().to_string();
        let dir = state
            .path()
            .join("projects")
            .join(encode(&canonical(cwd.path())));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("s.jsonl");
        let line = |text: &str| {
            serde_json::json!({"type": "user", "sessionId": "s", "cwd": cwd_s,
                "message": {"content": text}})
            .to_string()
        };
        std::fs::write(&path, line("first") + "\n")?;
        let titles = || -> Vec<Option<String>> {
            Claude
                .list(state.path(), cwd.path(), 10)
                .into_iter()
                .map(|s| s.title)
                .collect()
        };
        assert_eq!(titles(), [Some("first".to_string())]);
        // Same mtime and length: the cached parse is returned.
        let mtime = std::fs::metadata(&path)?.modified()?;
        std::fs::write(&path, line("other") + "\n")?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(mtime)?;
        assert_eq!(titles(), [Some("first".to_string())]);
        // A longer file is parsed again.
        std::fs::write(&path, line("changed") + "\n")?;
        assert_eq!(titles(), [Some("changed".to_string())]);
        // Only the transcripts listed stay cached.
        std::fs::remove_file(&path)?;
        assert!(titles().is_empty());
        let key = (dir, canonical(cwd.path()));
        let cache = paseo_core::lock(&CACHE);
        assert!(cache.iter().any(|(k, c)| *k == key && c.is_empty()));
        Ok(())
    }

    /// Lines of a transcript, one JSON record each.
    fn jsonl(records: &[Value]) -> String {
        records.iter().map(|r| format!("{r}\n")).collect()
    }

    /// A Claude transcript `<name>.jsonl` in `cwd`'s project folder, with
    /// mtime `secs` after the epoch.
    fn write_claude(
        state: &Path,
        cwd: &Path,
        name: &str,
        records: &[Value],
        secs: u64,
    ) -> std::io::Result<PathBuf> {
        let dir = state.join("projects").join(encode(&canonical(cwd)));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{name}.jsonl"));
        std::fs::write(&path, jsonl(records))?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))?;
        Ok(path)
    }

    fn claude_user(session: &str, cwd: &str, text: &str) -> Value {
        serde_json::json!({"type": "user", "isSidechain": false, "sessionId": session,
            "cwd": cwd, "message": {"role": "user", "content": text}})
    }

    fn claude_title(session: &str, title: &str) -> Value {
        serde_json::json!({"type": "custom-title", "customTitle": title, "sessionId": session})
    }

    fn queued(session: &str, text: &str) -> Value {
        serde_json::json!({"type": "queue-operation", "operation": "enqueue",
            "timestamp": "2026-06-12T10:00:00.000Z", "sessionId": session, "content": text})
    }

    /// Upstream `claude/agent.test.ts` "lists and imports a forked Claude
    /// session when its parent is already imported": the fork is listed
    /// under its own id, so hiding the adopted parent leaves it.
    #[test]
    fn a_forked_session_is_listed_under_its_own_id() -> std::io::Result<()> {
        let (state, cwd) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let c = canonical(cwd.path()).to_string_lossy().into_owned();
        let parent = "11111111-2222-4333-8444-555555555555";
        let fork = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let shared = claude_user(parent, &c, "Parent initial prompt");
        write_claude(
            state.path(),
            cwd.path(),
            parent,
            &[shared.clone(), claude_title(parent, "Parent session")],
            1_000,
        )?;
        write_claude(
            state.path(),
            cwd.path(),
            fork,
            &[
                queued(parent, "Parent initial prompt"),
                shared,
                claude_user(fork, &c, "Fork follow-up prompt"),
                claude_title(fork, "Parent session (fork)"),
            ],
            2_000,
        )?;
        let listed = Claude.list(state.path(), cwd.path(), 10);
        let got: Vec<_> = listed
            .iter()
            .map(|s| {
                (
                    s.session_id.as_str(),
                    s.title.as_deref(),
                    s.first_prompt.as_deref(),
                    s.last_prompt.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    fork,
                    Some("Parent session (fork)"),
                    Some("Parent initial prompt"),
                    Some("Fork follow-up prompt"),
                ),
                (
                    parent,
                    Some("Parent session"),
                    Some("Parent initial prompt"),
                    Some("Parent initial prompt"),
                ),
            ]
        );
        // `agent.sessions.list` hides the adopted parent by id.
        let unadopted: Vec<_> = listed.iter().filter(|s| s.session_id != parent).collect();
        assert_eq!(unadopted.len(), 1);
        assert_eq!(unadopted[0].session_id, fork);
        Ok(())
    }

    /// Upstream "imports a forked Claude session's own transcript rather
    /// than its unimported parent": the import's check finds the fork under
    /// its own id, and it resolves to the fork's own transcript.
    #[test]
    fn a_forked_session_imports_from_its_own_transcript() -> std::io::Result<()> {
        let (state, cwd) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let c = canonical(cwd.path()).to_string_lossy().into_owned();
        let parent = "22222222-3333-4444-8555-666666666666";
        let fork = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
        write_claude(
            state.path(),
            cwd.path(),
            parent,
            &[
                claude_user(parent, &c, "Shared parent prompt"),
                claude_user(parent, &c, "Parent-only later turn"),
                claude_title(parent, "Parent session"),
            ],
            1_000,
        )?;
        let fork_file = write_claude(
            state.path(),
            cwd.path(),
            fork,
            &[
                queued(parent, "Shared parent prompt"),
                claude_user(parent, &c, "Shared parent prompt"),
                claude_user(fork, &c, "Fork-specific prompt"),
                claude_title(fork, "Forked session"),
            ],
            2_000,
        )?;
        let listed = Claude.list(state.path(), cwd.path(), 10);
        let found = listed
            .iter()
            .find(|s| s.title.as_deref() == Some("Forked session"));
        assert_eq!(found.map(|s| s.session_id.as_str()), Some(fork));
        assert!(Claude.ran_in(state.path(), cwd.path(), fork));
        assert!(Claude.ran_in(state.path(), cwd.path(), parent));
        assert_eq!(
            Claude
                .path(state.path(), cwd.path(), fork)
                .map(|p| canonical(&p)),
            Some(canonical(&fork_file))
        );
        let texts: Vec<String> = Claude
            .items(&std::fs::read(&fork_file)?)
            .into_iter()
            .filter(|i| i.kind == "user_message")
            .filter_map(|i| i.data["text"].as_str().map(str::to_string))
            .collect();
        assert!(texts.iter().any(|t| t == "Fork-specific prompt"));
        assert!(!texts.iter().any(|t| t == "Parent-only later turn"));
        Ok(())
    }

    /// Upstream "derives providerHandleId from UUID filename even when all
    /// transcript entries carry parent sessionId, and falls back on non-UUID
    /// filenames".
    #[test]
    fn a_uuid_file_name_decides_else_the_latest_session_id() -> std::io::Result<()> {
        let (state, cwd) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let c = canonical(cwd.path()).to_string_lossy().into_owned();
        let parent = "33333333-4444-4555-8666-777777777777";
        let fork = "cccccccc-dddd-4eee-8fff-000000000000";
        write_claude(
            state.path(),
            cwd.path(),
            fork,
            &[claude_user(parent, &c, "Copied parent prompt")],
            3_000,
        )?;
        write_claude(
            state.path(),
            cwd.path(),
            "custom-fork",
            &[
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                    "sessionId": "custom-parent-id"}),
                claude_user("custom-parent-id", &c, "Custom fork prompt"),
                serde_json::json!({"type": "assistant", "isSidechain": false,
                    "sessionId": "custom-fork-id", "cwd": c, "message": {"role": "assistant",
                    "content": [{"type": "text", "text": "Custom fork reply"}]}}),
            ],
            2_000,
        )?;
        let ids: Vec<_> = Claude
            .list(state.path(), cwd.path(), 10)
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(ids, [fork, "custom-fork-id"]);
        assert_eq!(
            claude_file_session_id(Path::new("/x/CCCCCCCC-dddd-4eee-8fff-000000000000.jsonl"))
                .as_deref(),
            Some("CCCCCCCC-dddd-4eee-8fff-000000000000")
        );
        assert_eq!(
            claude_file_session_id(Path::new("/x/cccccccc-dddd-4eee-8fff-00000000000.jsonl")),
            None
        );
        assert_eq!(claude_file_session_id(Path::new("/x/s.jsonl")), None);
        Ok(())
    }

    #[test]
    fn state_dir_prefers_the_specific_variable() {
        let env = |k: &str| match k {
            "HOME" => Some("/h".to_string()),
            "CODEX_HOME" => Some("/c".to_string()),
            _ => None,
        };
        assert_eq!(Claude.state_dir(&env), Some(PathBuf::from("/h/.claude")));
        assert_eq!(Codex.state_dir(&env), Some(PathBuf::from("/c")));
    }
}
