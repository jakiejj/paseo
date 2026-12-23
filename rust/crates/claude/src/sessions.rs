//! Claude project paths, transcript records and user prompts.
use paseo_provider::transcript::{canonical, home_state, parse_line, skip_line};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub fn state_dir(env: paseo_plugin::EnvLookup<'_>) -> Option<PathBuf> {
    home_state(env, "CLAUDE_CONFIG_DIR", ".claude")
}

/// Claude Code caps the encoded project directory name at this length.
const PROJECT_DIR_CAP: usize = 200;
/// The longest Claude record read: V8's longest string, where the TS reader stops too.
const MAX_CLAUDE_RECORD: u64 = 0x1fff_ffe8;

/// Claude Code's `<id>.jsonl` in the cwd's project folder.
pub fn claude_transcript(state_dir: &Path, cwd: &Path, session_id: &str) -> PathBuf {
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

/// Claude Code's project directory name for a cwd (a port of the Agent
/// SDK's encoding; see `packages/server/.../claude/project-dir.ts`).
pub fn encode(cwd: &Path) -> String {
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
pub struct ClaudeRecords {
    path: PathBuf,
    /// Up to the length at opening, so a transcript that is still written to has an end.
    reader: Option<std::io::Take<BufReader<std::fs::File>>>,
}

impl ClaudeRecords {
    pub fn open(path: &Path) -> std::io::Result<Self> {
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

/// JS `\s` and `String.prototype.trim`: U+FEFF is whitespace, U+0085 is not.
pub fn is_js_space(c: char) -> bool {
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

pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// The text between the first `<tag>` and the first `</tag>` after it.
pub fn tag_body<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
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
pub fn user_prompt_text(t: &str) -> Option<String> {
    if tag_body(t, "command-message").is_none() {
        return (!t.is_empty()).then(|| t.to_string());
    }
    let command = command_prompt_name(t)?;
    match tag_body(t, "command-args").map(js_trim) {
        Some(args) if !args.is_empty() => Some(format!("{command} {args}")),
        _ => Some(command),
    }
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
}
