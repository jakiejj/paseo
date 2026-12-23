//! External MCP delivery checks and messages from model-manifest.ts and agent.ts.

const MIN_VERSION: &str = "2.1.326";

// JS \s and trim include BOM and exclude NEXT LINE.
fn space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

fn after_space(text: &str) -> Option<&str> {
    text.starts_with(space)
        .then(|| text.trim_start_matches(space))
}

fn version_prefix(text: &str) -> Option<([u64; 3], &str)> {
    fn number(text: &str) -> Option<(u64, &str)> {
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        Some((text[..digits].parse::<f64>().ok()? as u64, &text[digits..]))
    }
    let (major, rest) = number(text)?;
    let (minor, rest) = number(rest.strip_prefix('.')?)?;
    let (patch, rest) = number(rest.strip_prefix('.')?)?;
    Some(([major, minor, patch], rest))
}

/// Port of parseClaudeCodeVersion (model-manifest.ts). Prefer a labelled version
/// anywhere in the output over the first bare version printed by a wrapper.
pub(in super::super) fn parse_claude_code_version(value: &str) -> Option<[u64; 3]> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut bare = None;
    for (i, b) in value.bytes().enumerate() {
        if !b.is_ascii_digit() || (i > 0 && word(value.as_bytes()[i - 1])) {
            continue;
        }
        let Some((parts, rest)) = version_prefix(&value[i..]) else {
            continue;
        };
        if rest.bytes().next().is_some_and(word) {
            continue;
        }
        if after_space(rest)
            .and_then(|s| s.get(.."(Claude Code)".len()))
            .is_some_and(|label| label.eq_ignore_ascii_case("(Claude Code)"))
        {
            return Some(parts);
        }
        bare.get_or_insert(parts);
    }
    bare
}

/// Port of compareVersions (model-manifest.ts), including -1 for either invalid input.
fn compare_versions(left: &str, right: &str) -> i128 {
    let (Some(left), Some(right)) = (
        parse_claude_code_version(left),
        parse_claude_code_version(right),
    ) else {
        return -1;
    };
    left.into_iter()
        .zip(right)
        .map(|(a, b)| i128::from(a) - i128::from(b))
        .find(|&d| d != 0)
        .unwrap_or(0)
}

/// Port of supportsClaudeMcpServersViaInitialize (model-manifest.ts).
pub(in super::super) fn supports_mcp_servers_via_initialize(version: Option<&str>) -> bool {
    version.is_none_or(|v| compare_versions(v, MIN_VERSION) >= 0)
}

/// Port of matchClaudeSdkMcpInitializeVersionError (agent.ts). JS /i without
/// /u folds ASCII only for these literals. Byte offsets preserve the original capture.
pub(in super::super) fn match_initialize_version_error(message: &str) -> Option<Option<String>> {
    fn delivery(rest: &str) -> bool {
        let Some(tail) = rest.strip_prefix("is too old to read mcp servers ") else {
            return false;
        };
        tail.starts_with("from the initialize request") || tail.starts_with("over stdin")
    }
    let lower = message.to_ascii_lowercase();
    for (i, prefix) in lower.match_indices("this claude code") {
        let Some(rest) = after_space(&lower[i + prefix.len()..]) else {
            continue;
        };
        if delivery(rest) {
            return Some(None);
        }
        let Some(raw) = rest.strip_prefix("(version") else {
            continue;
        };
        let Some(version) = after_space(raw) else {
            continue;
        };
        // .+? cannot cross line breaks. For a blank capture, \s+ must be
        // able to give its last character back to the dot.
        let breaks = ['\n', '\r', '\u{2028}', '\u{2029}'];
        let whitespace = &raw[..raw.len() - version.len()];
        let line = version.split(breaks).next()?;
        for (end, _) in line.match_indices(')') {
            if end == 0 && (whitespace.chars().count() < 2 || whitespace.ends_with(breaks)) {
                continue;
            }
            if after_space(&version[end + 1..]).is_some_and(delivery) {
                let start = message.len() - version.len();
                let reported = message[start..start + end].trim_matches(space);
                return Some((!reported.is_empty()).then(|| reported.to_owned()));
            }
        }
    }
    None
}

/// Port of formatSkippedExternalMcpServersWarning (agent.ts).
pub(in super::super) fn skipped_external_servers_warning(
    names: &[String],
    version: Option<&str>,
) -> String {
    let quoted = names
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let (label, pronoun) = if names.len() == 1 {
        ("server", "it")
    } else {
        ("servers", "them")
    };
    let phrase = match version {
        Some(v) if !v.is_empty() => format!("Claude Code {v}"),
        _ => "this Claude Code binary".to_owned(),
    };
    format!(
        "Skipped external MCP {label} {quoted} because {phrase} is older than {MIN_VERSION}. Update Claude Code to {MIN_VERSION} or later to re-enable {pronoun}."
    )
}

/// Port of formatClaudeMcpVersionUpdateMessage (agent.ts).
pub(in super::super) fn version_update_message(version: Option<&str>) -> String {
    let suffix = match version {
        Some(v) if !v.is_empty() => format!(" (found {v})"),
        _ => String::new(),
    };
    format!("Update Claude Code to {MIN_VERSION} or later to use MCP servers with Paseo{suffix}.")
}

/// Port of normalizeClaudeSdkErrorMessage (agent.ts).
pub(in super::super) fn normalize_sdk_error_message(message: &str) -> String {
    match match_initialize_version_error(message) {
        None => message.to_owned(),
        Some(version) => version_update_message(version.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labelled_version_precedes_bare() {
        assert_eq!(
            parse_claude_code_version("wrapper 1.0.0\n2.1.219 (Claude Code)"),
            Some([2, 1, 219])
        );
        assert_eq!(parse_claude_code_version("é2.1.333"), Some([2, 1, 333]));
        for text in ["_2.1.333", "2.1.326a", "2.1", "", "garbage"] {
            assert_eq!(parse_claude_code_version(text), None);
        }
    }

    #[test]
    fn initialize_threshold() {
        assert!(supports_mcp_servers_via_initialize(None));
        for v in ["2.1.326", "2.1.400 (Claude Code)", "3.0.0", "2.2.0"] {
            assert!(supports_mcp_servers_via_initialize(Some(v)));
        }
        for v in ["2.1.325", "2.0.999", "1.99.99", "garbage", "", "2.1"] {
            assert!(!supports_mcp_servers_via_initialize(Some(v)));
        }
        assert_eq!(compare_versions("2.1.326", "garbage"), -1);
    }

    #[test]
    fn warning_preserves_names_and_number() {
        assert_eq!(
            skipped_external_servers_warning(&["docs".into()], None),
            "Skipped external MCP server 'docs' because this Claude Code binary is older than 2.1.326. Update Claude Code to 2.1.326 or later to re-enable it."
        );
        assert_eq!(
            skipped_external_servers_warning(&["z".into(), "a".into()], Some("2.1.325")),
            "Skipped external MCP servers 'z', 'a' because Claude Code 2.1.325 is older than 2.1.326. Update Claude Code to 2.1.326 or later to re-enable them."
        );
        assert_eq!(
            skipped_external_servers_warning(&[], Some("2.1.325")),
            "Skipped external MCP servers  because Claude Code 2.1.325 is older than 2.1.326. Update Claude Code to 2.1.326 or later to re-enable them."
        );
    }

    #[test]
    fn reported_version_is_trimmed() {
        let text = "THIS CLAUDE CODE (VERSION  xyz ) IS TOO OLD TO READ MCP SERVERS OVER STDIN";
        assert_eq!(
            match_initialize_version_error(text),
            Some(Some("xyz".into()))
        );
        assert_eq!(
            normalize_sdk_error_message(text),
            "Update Claude Code to 2.1.326 or later to use MCP servers with Paseo (found xyz)."
        );
    }

    #[test]
    fn absent_or_blank_version() {
        for text in [
            "This Claude Code is too old to read MCP servers from the initialize request",
            "This Claude Code (version   ) is too old to read MCP servers over stdin",
        ] {
            assert_eq!(match_initialize_version_error(text), Some(None));
            assert_eq!(
                normalize_sdk_error_message(text),
                "Update Claude Code to 2.1.326 or later to use MCP servers with Paseo."
            );
        }
    }

    #[test]
    fn unrelated_errors_pass_through() {
        for text in [
            "",
            "Claude Code too old to read MCP servers from initialize",
            "Thiſ Claude Code is too old to read MCP servers over stdin",
        ] {
            assert_eq!(match_initialize_version_error(text), None);
            assert_eq!(normalize_sdk_error_message(text), text);
        }
    }
}
