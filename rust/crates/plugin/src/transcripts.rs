//! Transcripts: the session files a provider's CLI writes. A provider that keeps them offers
//! them with [`ProviderPlugin::transcripts`]; the daemon then lists its sessions for import,
//! checks an import ran in the workspace, follows turns continued outside Paseo, and removes the
//! transcripts of the throwaway sessions it runs itself.
//!
//! The daemon sees one shape for every provider. Where the files live, how they are named and
//! what their records mean stays inside the implementation.
//!
//! [`ProviderPlugin::transcripts`]: crate::ProviderPlugin::transcripts

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A provider's environment lookup: the provider's own configured env, then the daemon's.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// A session found in the provider's transcripts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSession {
    /// The provider's session id: what `agent.import` resumes.
    pub session_id: String,
    pub cwd: String,
    /// The session's own name, else its first prompt.
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub last_prompt: Option<String>,
    /// Transcript mtime, ms since the epoch.
    pub last_activity_at: i64,
}

/// One timeline item read from a transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptItem {
    /// The timeline kind, snake_case: `user_message`, `assistant_message`, `tool_call`, ...
    pub kind: String,
    /// The item's data in the timeline's shape.
    pub data: Value,
}

/// Where a subagent's run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

/// A subagent a provider session launched, read from the transcripts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSubagent {
    /// Claude: the launching tool call's id. Codex: the child thread id.
    pub id: String,
    /// The subagent that launched this one, when it is nested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
    /// Claude: the subagent type. Codex: the agent path's last segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Claude: the task description. Codex sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: SubagentStatus,
    /// The parent's tool call that launched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// `title · model · effort · tokens`, the parts the transcript has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// Ms since the epoch.
    pub created_at: i64,
    /// Ms since the epoch.
    pub updated_at: i64,
}

/// Reads the transcripts of a provider's sessions. Every method but [`Transcripts::state_dir`]
/// gets the directory it returned. They read files, so the daemon calls them off its async
/// threads.
pub trait Transcripts: Send + Sync {
    /// Where the CLI keeps its state, `None` when it cannot be found.
    fn state_dir(&self, env: EnvLookup<'_>) -> Option<PathBuf>;

    /// Sessions that ran in `cwd`, newest first, `limit` at most.
    fn list(&self, state_dir: &Path, cwd: &Path, limit: usize) -> Vec<TranscriptSession>;

    /// Whether session `session_id` ran in `cwd`.
    fn ran_in(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> bool;

    /// The transcript session `session_id` writes to, `None` when it cannot be found yet.
    fn path(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Option<PathBuf>;

    /// Timeline items for whole transcript lines (`bytes` ends at a line end): turns appended by
    /// the CLI outside Paseo.
    fn items(&self, bytes: &[u8]) -> Vec<TranscriptItem>;

    /// Remove what a throwaway session the daemon ran in `cwd` left behind, so it does not show
    /// up for import. By default its transcript.
    fn discard(&self, state_dir: &Path, cwd: &Path, session_id: &str) {
        if let Some(path) = self.path(state_dir, cwd, session_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Remove what starting the adapter in the empty directory `cwd` left behind when no session
    /// ran there (the daemon's catalog probe). Nothing by default.
    fn discard_unused(&self, state_dir: &Path, cwd: &Path) {
        let _ = (state_dir, cwd);
    }

    /// Finish reading historical child turns before a loaded session can receive new work.
    fn session_loaded(&self, _state_dir: &Path, _cwd: &Path, _session_id: &str) {}

    /// Subagents session `session_id` launched, oldest first; none by default.
    fn subagents(&self, state_dir: &Path, cwd: &Path, session_id: &str) -> Vec<TranscriptSubagent> {
        let _ = (state_dir, cwd, session_id);
        Vec::new()
    }

    /// Subagent `id`'s timeline items with their times (ms since the epoch), `None` when the
    /// session has no such subagent.
    fn subagent_items(
        &self,
        state_dir: &Path,
        cwd: &Path,
        session_id: &str,
        id: &str,
    ) -> Option<Vec<(TranscriptItem, i64)>> {
        let _ = (state_dir, cwd, session_id, id);
        None
    }
}

/// Unix millis of an RFC 3339 time (`2026-11-26T22:35:18.245Z`).
pub fn parse_iso(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = s.get(19..)?;
    let mut ms = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        let head: String = frac[..digits]
            .chars()
            .chain("000".chars())
            .take(3)
            .collect();
        ms = head.parse::<i64>().ok()?;
        rest = &frac[digits..];
    }
    let offset = match rest.as_bytes().first() {
        None | Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            let o = (oh * 60 + om) * 60;
            if *sign == b'-' { -o } else { o }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    Some(secs * 1000 + ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
