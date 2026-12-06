//! What the daemon reads out of jj: changes, bookmarks, operations and diff
//! files. Shapes follow docs/jj.md, "API changes / Types". Workspace fields
//! hold jj workspace names (`default`, `paseo-<slug>`); the workspaces crate
//! maps them to Paseo workspace ids.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A jj change at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Change {
    /// The full change id (`kpqxywonksrlqnvw...`). Survives rewrites.
    pub change_id: String,
    /// The shortest prefix of `change_id` that is unique in the repo.
    pub short_change_id: String,
    pub commit_id: String,
    /// Change ids of the parents; empty only for the root commit.
    pub parents: Vec<String>,
    /// The full description as jj stores it (usually ending in `\n`); `""`
    /// when undescribed.
    pub description: String,
    pub author: Author,
    pub empty: bool,
    pub conflict: bool,
    /// More than one visible commit has this change id.
    pub divergent: bool,
    pub immutable: bool,
    pub conflicted_paths: Vec<String>,
    /// Local bookmarks on this change.
    pub bookmarks: Vec<String>,
    /// Workspaces whose working copy (`@`) is this change: jj workspace names
    /// as parsed; the daemon API maps them to Paseo workspace ids and drops
    /// names it doesn't know.
    pub working_copies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<DiffStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Author {
    pub name: String,
    pub email: String,
    /// Milliseconds since the Unix epoch, like every time in the API.
    pub at: i64,
}

/// Lines changed against the parents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiffStats {
    pub files: u32,
    pub additions: u32,
    pub deletions: u32,
}

/// A bookmark with its remote counterparts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Bookmark {
    pub name: String,
    /// Absent when the bookmark is deleted locally, exists only on a remote,
    /// or is conflicted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    /// The commit `change_id` names; what a pushed branch head is compared to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
    /// The local bookmark points at more than one commit.
    pub conflict: bool,
    /// One entry per remote (never jj's internal `git` remote).
    pub remotes: Vec<BookmarkRemote>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BookmarkRemote {
    pub remote: String,
    /// Absent when conflicted or deleted on the remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
    /// A local bookmark tracks this remote one.
    pub tracked: bool,
    /// The remote bookmark and its tracking local bookmark point at the same
    /// commit.
    pub synced: bool,
}

/// One entry in the repo's operation log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Operation {
    pub id: String,
    /// The 12-character prefix jj prints.
    pub short_id: String,
    pub parents: Vec<String>,
    pub description: String,
    /// The jj workspace the operation came from; `""` when none (for
    /// example `jj git fetch --ignore-working-copy`).
    pub workspace_name: String,
    /// `operation.username`: an agent id (set by the shim), `paseo` for the
    /// daemon, or the user's login.
    pub username: String,
    pub hostname: String,
    /// When the operation finished, in milliseconds since the Unix epoch.
    pub at: i64,
    pub is_snapshot: bool,
    /// The jj command line that made it, when jj recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

/// One file in a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiffFile {
    pub path: String,
    /// The source path of a rename or copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub binary: bool,
    pub additions: u32,
    pub deletions: u32,
    /// The file is conflicted on the `to` side. Its patch shows jj's
    /// conflict markers.
    pub conflicted: bool,
    /// The Git-format patch for this file; empty when `truncated`.
    pub patch: String,
    /// The patch was left out: the file is too big, or past the diff's caps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}
