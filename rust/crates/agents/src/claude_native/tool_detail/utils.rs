//! Port of `tool-call-mapper-utils.ts`: the string and read/diff helpers the tool detail
//! parser uses. Strings are Rust UTF-8; JS lengths and slices are UTF-16 code units.

use serde_json::Value;

/// JS `String.prototype.trim`: WhiteSpace and LineTerminator code points.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// Port of `nonEmptyString`: a JS string of length > 0, returned as it is.
pub(super) fn non_empty(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Port of `extractCodexShellOutput`: the body of a Codex-style shell envelope, or the text as is.
pub(super) fn extract_codex_shell_output(value: Option<&str>) -> Option<String> {
    let text = value.filter(|s| !s.is_empty())?;
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    if !looks_like_codex_shell_envelope(&lines) {
        return Some(text.to_string());
    }
    if let Some(index) = lines.iter().position(|line| js_trim(line) == "Output:") {
        return non_empty_string(&lines[index + 1..].join("\n"));
    }
    let first_body = (1..lines.len()).find(|&i| !is_codex_shell_envelope_header_line(lines[i]));
    let index = first_body?;
    non_empty_string(&lines[index..].join("\n"))
}

fn non_empty_string(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

const CODEX_SHELL_ENVELOPE_HEADER_LINES: [&str; 4] = [
    "chunk id:",
    "wall time:",
    "process exited with code",
    "original token count:",
];

fn is_codex_shell_envelope_header_line(line: &str) -> bool {
    let normalized = js_trim(line).to_lowercase();
    CODEX_SHELL_ENVELOPE_HEADER_LINES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
}

fn looks_like_codex_shell_envelope(lines: &[&str]) -> bool {
    let Some(first) = lines.first() else {
        return false;
    };
    if !js_trim(first).to_lowercase().starts_with("chunk id:") {
        return false;
    }
    let header: Vec<String> = lines
        .iter()
        .take(8)
        .map(|line| js_trim(line).to_lowercase())
        .collect();
    let has_wall_time = header.iter().any(|line| line.starts_with("wall time:"));
    let has_exit_code = header
        .iter()
        .any(|line| line.starts_with("process exited with code"));
    has_wall_time && has_exit_code
}

/// Port of `ReadChunkLike` flattening (`flattenReadContent`) for one chunk: text, then
/// content, then output, each as a non-empty string.
pub(super) fn chunk_text(
    text: Option<&Value>,
    content: Option<&Value>,
    output: Option<&Value>,
) -> Option<String> {
    non_empty(text)
        .or_else(|| non_empty(content))
        .or_else(|| non_empty(output))
        .map(String::from)
}

/// JS `String.prototype.length` of a Rust string, in UTF-16 code units.
pub(super) fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Port of `truncateDiffText` (default `TOOL_CALL_DIFF_MAX_CHARS` = 12000). Slices in UTF-16
/// units; a cut inside a surrogate pair cannot be held in a Rust string, so it is replaced.
pub(super) fn truncate_diff_text(text: Option<&str>) -> Option<String> {
    const MAX_CHARS: usize = 12_000;
    let text = text?;
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= MAX_CHARS {
        return Some(text.to_string());
    }
    let truncated = units.len() - MAX_CHARS;
    Some(format!(
        "{}\n...[truncated {truncated} chars]",
        String::from_utf16_lossy(&units[..MAX_CHARS])
    ))
}

/// The result of `stripReadLineNumberGutter`.
pub(super) struct StrippedRead {
    pub(super) content: String,
    pub(super) start_line: Option<f64>,
}

/// Port of `stripReadLineNumberGutter`: removes Claude's `cat -n` line-number gutter when every
/// non-empty line carries it in sequence.
pub(super) fn strip_read_line_number_gutter(content: Option<&str>) -> Option<StrippedRead> {
    let text = content.filter(|s| !s.is_empty())?;
    let lines: Vec<String> = text
        .replace("\r\n", "\n")
        .split('\n')
        .map(String::from)
        .collect();
    let mut stripped: Vec<String> = Vec::with_capacity(lines.len());
    let mut non_empty_count = 0usize;
    let mut matched = 0usize;
    let mut start_line: Option<f64> = None;
    let mut prev_number: Option<f64> = None;
    let mut sequential = true;
    let mut first_non_empty_matched = false;
    let mut saw_non_empty = false;
    for line in &lines {
        if line.is_empty() {
            stripped.push(String::new());
            continue;
        }
        non_empty_count += 1;
        let Some((number, rest)) = read_gutter_line(line) else {
            if !saw_non_empty {
                return None;
            }
            stripped.push(line.clone());
            saw_non_empty = true;
            continue;
        };
        if !saw_non_empty {
            first_non_empty_matched = true;
        }
        saw_non_empty = true;
        matched += 1;
        if start_line.is_none() {
            start_line = Some(number);
        }
        if prev_number.is_some_and(|p| number != p + 1.0) {
            sequential = false;
        }
        prev_number = Some(number);
        stripped.push(rest.to_string());
    }
    if !first_non_empty_matched || !sequential || non_empty_count == 0 {
        return None;
    }
    if (matched as f64) / (non_empty_count as f64) < 0.5 {
        return None;
    }
    Some(StrippedRead {
        content: stripped.join("\n"),
        start_line,
    })
}

/// `/^\s*(\d+)\t(.*)$/` on one line: the number and the text after the tab.
fn read_gutter_line(line: &str) -> Option<(f64, &str)> {
    let trimmed = line.trim_start_matches(is_js_space);
    let digits_end = trimmed
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map_or(trimmed.len(), |(i, _)| i);
    if digits_end == 0 {
        return None;
    }
    let rest = trimmed[digits_end..].strip_prefix('\t')?;
    if rest.contains('\n')
        || rest.contains('\r')
        || rest.contains('\u{2028}')
        || rest.contains('\u{2029}')
    {
        return None;
    }
    let number: f64 = trimmed[..digits_end].parse().ok()?;
    Some((number, rest))
}
