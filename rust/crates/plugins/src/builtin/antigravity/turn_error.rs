//! The error agy reports in its reply (TS `plugins/antigravity-provider/server/turn-error.ts`).

use std::sync::LazyLock;

use regex::Regex;

#[allow(clippy::expect_used)]
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a constant pattern")
}

// After prose, require both newline boundaries to avoid matching quoted warnings.
static TRAILING_WARNING: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\r?\n⚠\x{fe0f}?[ \t]+([^\r\n]+)\r?\n$"));
static STANDALONE_WARNING: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:\r?\n)?⚠\x{fe0f}?[ \t]*([^\r\n]+)(?:\r?\n)?$"));
static STATUS_ERROR: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Z][A-Z0-9_]+ \(code [0-9]{3}\): [^\r\n]+$"));
static EXECUTOR_ERROR: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:agent executor error|failed to construct executor): [^\r\n]+$"));
static LEGACY_ICON: LazyLock<Regex> = LazyLock::new(|| regex(r"^⚠\x{fe0f}?\s*"));

/// agy can end a failed turn with `end_turn` and put the error in assistant text.
pub fn parse_turn_error(text: &str) -> Option<String> {
    let warning = |pattern: &Regex| {
        pattern
            .captures(text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
    };
    if let Some(error) = warning(&TRAILING_WARNING)
        && (STATUS_ERROR.is_match(error) || EXECUTOR_ERROR.is_match(error))
    {
        return Some(error.to_string());
    }
    if let Some(error) = warning(&STANDALONE_WARNING)
        && STATUS_ERROR.is_match(error)
    {
        return Some(error.to_string());
    }
    // Older executor errors can omit the icon or separate it with arbitrary whitespace.
    let legacy = LEGACY_ICON.replace(text, "");
    let legacy = legacy
        .strip_suffix("\r\n")
        .or_else(|| legacy.strip_suffix('\n'))
        .unwrap_or(&legacy);
    EXECUTOR_ERROR.is_match(legacy).then(|| legacy.to_string())
}
