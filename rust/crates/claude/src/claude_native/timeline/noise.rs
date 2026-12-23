//! Transcript noise (`isClaudeTranscriptNoiseText` and the placeholders it covers): text
//! Claude Code writes for things that were not a model reply, which Paseo does not show.

use super::super::tool_detail::utils::js_trim;

/// The text Claude Code writes in place of a turn an interrupt stopped (`agent.ts`).
pub(super) const INTERRUPT_TOOL_USE_PLACEHOLDER: &str =
    "[Request interrupted by user for tool use]";

const NO_RESPONSE_REQUESTED_PLACEHOLDER: &str = "No response requested.";
const LOCAL_COMMAND_STDOUT_OPEN: &str = "<local-command-stdout>";
const LOCAL_COMMAND_STDOUT_CLOSE: &str = "</local-command-stdout>";

/// `isClaudeInterruptPlaceholderText`: `/^\[Request interrupted by user(?:[^\]]*)\]$/` on the trimmed text.
fn is_interrupt_placeholder(text: &str) -> bool {
    const PREFIX: &str = "[Request interrupted by user";
    let trimmed = js_trim(text);
    let Some(rest) = trimmed.strip_prefix(PREFIX) else {
        return false;
    };
    let Some(inner) = rest.strip_suffix(']') else {
        return false;
    };
    !inner.contains(']')
}

/// `isClaudeLocalCommandStdout`: a `<local-command-stdout>` block, on the trimmed text.
fn is_local_command_stdout(text: &str) -> bool {
    let trimmed = js_trim(text);
    trimmed.starts_with(LOCAL_COMMAND_STDOUT_OPEN)
        && trimmed.ends_with(LOCAL_COMMAND_STDOUT_CLOSE)
        && trimmed.len() >= LOCAL_COMMAND_STDOUT_OPEN.len() + LOCAL_COMMAND_STDOUT_CLOSE.len()
}

/// `isClaudeTranscriptNoiseText`.
pub(super) fn is_transcript_noise_text(text: &str) -> bool {
    is_interrupt_placeholder(text)
        || js_trim(text) == NO_RESPONSE_REQUESTED_PLACEHOLDER
        || is_local_command_stdout(text)
}
