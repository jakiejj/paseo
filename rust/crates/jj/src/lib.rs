//! `paseo-jj`: every jj and git process the daemon runs (docs/jj.md).
//!
//! - [`runner`]: lanes, the spawn rate limit, timeouts, errors. Reads run
//!   with `--ignore-working-copy` and no lock; writes hold the workspace's
//!   [`WcLock`].
//! - [`version`]: finding jj and git, and the jj version gate.
//! - [`template`]: `json()` templates and their parsers. Output is never
//!   parsed from jj's human formats.
//! - [`diff`]: `jj diff --git` through the streaming patch splitter.
//! - [`workspace`]: one jj workspace's reads and snapshot.
//! - [`doctor`]: the `jj.doctor` report.
//! - [`agents`]: what the daemon and the agent shims share: env names,
//!   the shim directory and `.jj/paseo-agents`.
//! - [`push_guard`]: fast-forward-only pushes of protected bookmarks, for
//!   the shim and `jj.git.push`.
//! - [`stale`]: recovering a stale working copy without losing edits.
//! - [`symbol`]: quoting a bookmark name for jj's revsets and name patterns.
//!
//! VCS only: nothing here knows about agents, providers or Paseo workspaces.

pub mod agents;
pub mod diff;
pub mod doctor;
pub mod lock;
pub mod model;
pub mod push_guard;
pub mod runner;
pub mod stale;
pub mod symbol;
pub mod template;
pub mod version;
pub mod workspace;

pub use diff::DiffRange;
pub use doctor::{Doctor, doctor};
pub use lock::WcLock;
pub use model::{
    Author, Bookmark, BookmarkRemote, Change, DiffFile, DiffStats, FileStatus, Operation,
};
pub use runner::{ApiResult, Jj, JjCmd, Lane};
pub use version::{MIN_JJ, Tools, Version};
pub use workspace::Workspace;
