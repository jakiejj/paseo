//! The pure helpers of `ClaudeAgentSession` (claude/agent.ts) that turns need: what counts as a
//! slash command, an interrupt placeholder, an abort or a missing conversation, and how a failed
//! turn reads. No `crate::` imports, so rust-anything compiles this file against the TypeScript.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::redact::redact;

/// `CLAUDE_MCP_SERVERS_VIA_INITIALIZE_MIN_VERSION` (model-manifest.ts).
const MCP_VIA_INITIALIZE_MIN_VERSION: &str = "2.1.326";
/// How much stderr the Claude Agent SDK quotes in an exit error, in UTF-16 units.
const SDK_STDERR_TAIL: usize = 2048;
pub const REWIND_COMMAND: &str = "rewind";
/// `CLAUDE_ROOT_ONLY_COMMANDS` (agent.ts).
const ROOT_ONLY_COMMANDS: [&str; 10] = [
    "clear",
    "compact",
    "context",
    "debug",
    "extra-usage",
    "heapdump",
    "init",
    "loop",
    "schedule",
    "usage",
];

/// JavaScript's whitespace: `\s` and what `trim` strips.
fn is_js_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// A JavaScript pattern. `\s` becomes JavaScript's whitespace and `.` its non-terminators.
fn js(pattern: &str) -> Regex {
    let pattern = pattern
        .replace(r"\s", r"[\s\x{FEFF}--\x{85}]")
        .replace("<any>", r"[^\n\r\x{2028}\x{2029}]");
    Regex::new(&pattern).expect("a constant pattern")
}

static TOO_OLD_FOR_MCP: LazyLock<Regex> = LazyLock::new(|| {
    js(
        r"(?i-u:This Claude Code)(?:\s+(?i-u:\(version)\s+(<any>+?)\))?\s+(?i-u:is too old to read MCP servers (?:from the initialize request|over stdin))",
    )
});
static MISSING_CONVERSATION: LazyLock<Regex> =
    LazyLock::new(|| js(r"(?:^|:\s*|\n)(No conversation found with session ID:\s*([^\r\n;]+))"));
static MISSING_CONVERSATION_ERROR: LazyLock<Regex> =
    LazyLock::new(|| js(r"^No conversation found with session ID:\s*(<any>+)$"));
static EXIT_CODE: LazyLock<Regex> = LazyLock::new(|| js(r"(?-u:\b)(?i-u:code)\s+([0-9]+)(?-u:\b)"));
static ABORTED: LazyLock<Regex> = LazyLock::new(|| js(r"(?i-u:\baborted\b)"));
static PROMPT_CHECK_STOPPED: LazyLock<Regex> =
    LazyLock::new(|| js(r"(?i-u:the turn was stopped before its prompt was checked)"));

/// Port of `isClaudeInterruptPlaceholderText` (interrupt-placeholder.ts).
pub fn is_interrupt_placeholder(text: &str) -> bool {
    trim(text)
        .strip_prefix("[Request interrupted by user")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|rest| !rest.contains(']'))
}

/// Port of `matchClaudeSdkMcpInitializeVersionError` (agent.ts): the version it names, if any.
pub fn mcp_initialize_version_error(message: &str) -> Option<Option<String>> {
    let found = TOO_OLD_FOR_MCP.captures(message)?;
    Some(
        found
            .get(1)
            .map(|v| trim(v.as_str()).to_string())
            .filter(|v| !v.is_empty()),
    )
}

/// Port of `normalizeClaudeSdkErrorMessage` (agent.ts).
pub fn normalize_sdk_error(message: &str) -> String {
    match mcp_initialize_version_error(message) {
        None => message.into(),
        Some(version) => {
            let found = version.map_or(String::new(), |v| format!(" (found {v})"));
            format!(
                "Update Claude Code to {MCP_VIA_INITIALIZE_MIN_VERSION} or later to use MCP servers with Paseo{found}."
            )
        }
    }
}

/// `SlashCommandInvocation` (agent.ts).
#[derive(Debug, PartialEq)]
pub struct SlashCommand {
    pub name: String,
    pub args: Option<String>,
    pub raw: String,
}

/// Port of `parseSlashCommandInput` (agent.ts).
pub fn slash_command(text: &str) -> Option<SlashCommand> {
    let raw = trim(text);
    let body = raw.strip_prefix('/').filter(|b| !b.is_empty())?;
    let (name, args) = match body.find(is_js_space) {
        None => (body, ""),
        Some(at) => (&body[..at], trim(&body[at..])),
    };
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(SlashCommand {
        name: name.into(),
        args: (!args.is_empty()).then(|| args.into()),
        raw: raw.into(),
    })
}

/// Port of `classifyClaudeSlashCommand` (agent.ts).
pub fn command_kind(name: &str) -> &'static str {
    if ROOT_ONLY_COMMANDS.contains(&name) {
        "command"
    } else {
        "skill"
    }
}

/// `ClaudeAgentSession.listCommands` (agent.ts): the names to publish, in order. `rewind` is
/// Paseo's own and always there.
pub fn command_names(names: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    // Claude Code keeps `__` commands for the sessions its own server launches.
    let mut out: Vec<String> = names
        .iter()
        .filter(|n| !n.starts_with("__") && seen.insert(n.as_str()))
        .cloned()
        .collect();
    if !seen.contains(REWIND_COMMAND) {
        out.push(REWIND_COMMAND.into());
    }
    out.sort_by(|a, b| locale_compare(a, b));
    out
}

/// `a.localeCompare(b)` in English for ASCII: letters ignore case until everything else ties.
/// Other characters sort after it, by code point.
fn locale_compare(a: &str, b: &str) -> Ordering {
    const ORDER: &str =
        "\t\n\u{b}\u{c}\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";
    // ICU ignores control characters.
    let key = |s: &str| -> Vec<(u32, bool)> {
        s.chars()
            .filter_map(|c| {
                let lower = c.to_ascii_lowercase();
                match ORDER.find(lower) {
                    Some(at) if c.is_ascii() => Some((at as u32, c.is_ascii_uppercase())),
                    _ if c.is_ascii() => None,
                    _ => Some((0x100 + c as u32, false)),
                }
            })
            .collect()
    };
    let (a, b) = (key(a), key(b));
    let primary = |k: &[(u32, bool)]| k.iter().map(|(p, _)| *p).collect::<Vec<_>>();
    let case = |k: &[(u32, bool)]| k.iter().map(|(_, c)| *c).collect::<Vec<_>>();
    primary(&a)
        .cmp(&primary(&b))
        .then_with(|| case(&a).cmp(&case(&b)))
}

/// Port of `isAbortError` (agent.ts), for a result's `errors`.
pub fn is_abort_error(errors: &[String]) -> bool {
    errors.iter().any(|e| ABORTED.is_match(e))
}

/// Port of `isPromptCheckStoppedError` (agent.ts), for a result's `errors`.
pub fn is_prompt_check_stopped(errors: &[String]) -> bool {
    errors.iter().any(|e| PROMPT_CHECK_STOPPED.is_match(e))
}

/// Port of `readMissingResumedConversationLine` (agent.ts).
fn missing_conversation_line(text: &str, session_id: &str) -> Option<String> {
    if session_id.is_empty() {
        return None;
    }
    let found = MISSING_CONVERSATION.captures(text)?;
    (trim(found.get(2)?.as_str()) == session_id).then(|| trim(&found[1]).to_string())
}

/// Port of `readMissingResumedConversationError` (agent.ts), for the `errors` of an
/// `error_during_execution` result.
pub fn missing_conversation_error(errors: &[String], session_id: &str) -> Option<String> {
    errors
        .iter()
        .find(|e| {
            MISSING_CONVERSATION_ERROR.is_match(e)
                && missing_conversation_line(e, session_id).is_some()
        })
        .map(|e| trim(e).to_string())
}

/// The `turn_failed` event (agent.ts) as far as the worker passes it on.
#[derive(Debug, PartialEq)]
pub struct TurnFailure {
    pub error: String,
    pub code: Option<String>,
    /// The stderr that named the missing conversation is spent.
    pub missing_session: bool,
}

/// Port of `buildTurnFailedEvent` and `formatTurnFailedContent` (agent.ts).
pub fn turn_failure(
    message: &str,
    recent_stderr: &str,
    session_id: &str,
    config_dir: &str,
) -> TurnFailure {
    let normalized = normalize_sdk_error(message);
    let normalized = match trim(&normalized) {
        "" => "Claude run failed",
        text => text,
    };
    let code = EXIT_CODE.captures(normalized).map(|c| c[1].to_string());
    let missing = if missing_conversation_line(normalized, session_id).is_some() {
        Some(normalized.to_string())
    } else {
        missing_conversation_line(trim(recent_stderr), session_id)
    };
    let missing_session = missing.is_some();
    let error = match missing {
        Some(line) if !config_dir.is_empty() => format!("{line} (Claude config dir: {config_dir})"),
        Some(line) => line,
        None => normalized.into(),
    };
    TurnFailure {
        error,
        code,
        missing_session,
    }
}

/// One block of a prompt, as `toSdkUserMessage` sorts it.
pub enum Block<'a> {
    Text(&'a str),
    Image { mime_type: &'a str },
}

/// The block order of `toSdkUserMessage` (agent.ts): Claude Code expands a slash command only as
/// the message's last block. An image Claude does not take is left out.
pub fn content_order(blocks: &[Block<'_>]) -> Vec<usize> {
    let mut content = vec![];
    let mut typed = None;
    for (index, block) in blocks.iter().enumerate() {
        match block {
            Block::Text(text) => {
                if slash_command(text).is_some() {
                    typed = Some(content.len());
                }
            }
            Block::Image { mime_type }
                if ["image/jpeg", "image/png", "image/gif", "image/webp"].contains(mime_type) => {}
            Block::Image { .. } => continue,
        }
        content.push(index);
    }
    if let Some(at) = typed {
        let command = content.remove(at);
        content.push(command);
    }
    content
}

static EXIT_CAUSE_LINE: LazyLock<Regex> =
    LazyLock::new(|| js(r"(^|[\n\r\x{2028}\x{2029}])cli_exit_cause=<any>*"));
/// What the SDK adds when a Claude Code without `--await-initialize` refused the flag.
const TOO_OLD_FOR_AWAIT: &str = ". This SDK sends MCP servers over stdin by default (--await-initialize), which needs Claude Code 2.1.326 or newer: update the Claude Code you start, or set mcpServersDelivery: 'argv', which puts the servers' env and headers on its command line";

/// Port of the Claude Agent SDK's `shownStderrTail`: the end of stderr, without tokens.
fn shown_stderr(stderr: &str) -> String {
    let text = redact(stderr);
    let text = EXIT_CAUSE_LINE.replace_all(&text, "$1");
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut from = units.len().saturating_sub(SDK_STDERR_TAIL);
    if from > 0 && (0xdc00..0xe000).contains(&units[from]) {
        from += 1;
    }
    trim(&String::from_utf16_lossy(&units[from..])).into()
}

/// Port of the Claude Agent SDK's `getProcessExitError`. None for a clean exit.
/// `mcp_in_initialize`: the launch sent MCP servers with `--await-initialize`.
pub fn process_exit_error(
    code: Option<i64>,
    signal: Option<&str>,
    stderr: &str,
    mcp_in_initialize: bool,
) -> Option<String> {
    let error = match (code, signal) {
        (Some(code), _) if code != 0 => {
            let refused =
                mcp_in_initialize && stderr.contains("unknown option '--await-initialize'");
            let advice = if refused { TOO_OLD_FOR_AWAIT } else { "" };
            format!("Claude Code process exited with code {code}{advice}")
        }
        (_, Some(signal)) if !signal.is_empty() => {
            format!("Claude Code process terminated by signal {signal}")
        }
        _ => return None,
    };
    Some(match shown_stderr(stderr).as_str() {
        "" => error,
        tail => format!("{error}. stderr: {tail}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn slash_commands_are_the_typed_text_only() {
        let parsed = |t: &str| slash_command(t).map(|c| (c.name, c.args));
        assert_eq!(
            parsed(" /compact  keep the plan "),
            Some(("compact".into(), Some("keep the plan".into())))
        );
        assert_eq!(parsed("/usage"), Some(("usage".into(), None)));
        for text in ["/", "/ x", "/tmp/file", "say /usage", ""] {
            assert_eq!(parsed(text), None, "{text}");
        }
    }

    #[test]
    fn a_typed_slash_command_is_sent_last() {
        let png = Block::Image {
            mime_type: "image/png",
        };
        let bmp = Block::Image {
            mime_type: "image/bmp",
        };
        assert_eq!(
            content_order(&[Block::Text("/review"), png, bmp, Block::Text("<link>")]),
            [1, 3, 0]
        );
        assert_eq!(content_order(&[Block::Text("a"), Block::Text("b")]), [0, 1]);
    }

    #[test]
    fn commands_are_listed_as_typescript_lists_them() {
        assert_eq!(
            command_names(&strings(&[
                "usage", "__remote", "Zed", "a-b", "a_b", "usage", "ab"
            ])),
            ["a_b", "a-b", "ab", "rewind", "usage", "Zed"]
        );
        assert_eq!(
            (command_kind("loop"), command_kind("review")),
            ("command", "skill")
        );
    }

    // agent.runtime-exit.test.ts and agent.error-result.test.ts.
    #[test]
    fn a_failed_turn_names_a_missing_conversation_and_the_exit_code() {
        let line = "No conversation found with session ID: s1";
        let f = turn_failure(
            "Claude Code process exited with code 1",
            &format!("warn\n{line}\n"),
            "s1",
            "/cfg",
        );
        assert_eq!(f.error, format!("{line} (Claude config dir: /cfg)"));
        assert_eq!((f.code.as_deref(), f.missing_session), (Some("1"), true));
        assert_eq!(
            turn_failure("  ", "", "s1", "/cfg").error,
            "Claude run failed"
        );
        assert_eq!(turn_failure(line, "", "s2", "/cfg").error, line);
        assert_eq!(
            missing_conversation_error(&strings(&["x", line]), "s1"),
            Some(line.into())
        );
        assert_eq!(missing_conversation_error(&strings(&[line]), "s2"), None);
    }

    #[test]
    fn an_old_claude_code_asks_for_an_update() {
        assert_eq!(
            normalize_sdk_error(
                "This Claude Code (version 2.1.300) is too old to read MCP servers over stdin"
            ),
            "Update Claude Code to 2.1.326 or later to use MCP servers with Paseo (found 2.1.300)."
        );
        assert_eq!(normalize_sdk_error("other"), "other");
    }

    #[test]
    fn exits_read_as_the_sdk_reports_them() {
        let exit = |code, signal, stderr| process_exit_error(code, signal, stderr, false);
        assert_eq!(
            exit(Some(143), None, " bye \ncli_exit_cause=x\n").as_deref(),
            Some("Claude Code process exited with code 143. stderr: bye")
        );
        assert_eq!(
            exit(None, Some("SIGKILL"), "").as_deref(),
            Some("Claude Code process terminated by signal SIGKILL")
        );
        assert_eq!(exit(Some(0), None, "bye"), None);
        let refused = "error: unknown option '--await-initialize'";
        assert!(
            process_exit_error(Some(1), None, refused, true)
                .is_some_and(|e| e.contains("needs Claude Code 2.1.326 or newer"))
        );
    }

    #[test]
    fn an_exit_error_hides_tokens() {
        let secret = format!("{}abcDEF0123456789abcDEF0123456789", "sk-ant-api03-");
        let error = process_exit_error(Some(1), None, &format!("bad key {secret}\n"), false);
        assert_eq!(
            error.as_deref(),
            Some("Claude Code process exited with code 1. stderr: bad key <token>")
        );
    }

    #[test]
    fn interrupts_and_aborts_are_recognized_by_text() {
        assert!(is_interrupt_placeholder(
            " [Request interrupted by user for tool use]\n"
        ));
        assert!(!is_interrupt_placeholder(
            "[Request interrupted by user] no"
        ));
        assert!(is_abort_error(&strings(&["x", "Request was Aborted."])));
        assert!(!is_abort_error(&strings(&["abortedly"])));
        assert!(is_prompt_check_stopped(&strings(&[
            "prompt_check: the turn was stopped before its prompt was checked"
        ])));
    }
}
