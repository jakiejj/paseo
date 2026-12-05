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
}
