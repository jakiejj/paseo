//! One jj workspace: the reads the daemon polls and the snapshot it takes.

use std::path::{Path, PathBuf};

use paseo_protocol::ApiError;

use crate::diff::{DiffRange, diff};
use crate::model::{Bookmark, Change, DiffFile, Operation};
use crate::runner::{ApiResult, Jj, JjCmd, Lane};
use crate::template::{self, parse_bookmarks, parse_changes, parse_operations};

/// A jj workspace on disk: its root (the directory holding `.jj`) and its
/// jj workspace name.
#[derive(Debug, Clone)]
pub struct Workspace {
    jj: Jj,
    root: PathBuf,
    name: String,
}

impl Workspace {
    pub fn new(jj: Jj, root: impl Into<PathBuf>, name: impl Into<String>) -> Self {
        Self {
            jj,
            root: root.into(),
            name: name.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn jj(&self) -> &Jj {
        &self.jj
    }

    /// A read: `--ignore-working-copy`, no lock, no operation.
    pub fn read(&self) -> JjCmd<'_> {
        self.jj.read(&self.root)
    }

    /// A write under the working-copy lock.
    pub fn write(&self) -> JjCmd<'_> {
        self.jj.write(&self.root)
    }

    /// Changes in `revset`, in jj's log order (newest first), at most
    /// `limit`. `stats` adds each change's diff stat. A revset jj can't
    /// parse answers `bad_request` with jj's message.
    pub async fn log(&self, revset: &str, limit: usize, stats: bool) -> ApiResult<Vec<Change>> {
        let out = self
            .read()
            .lane(Lane::High)
            .run(&[
                "log".to_string(),
                "--no-graph".into(),
                format!("--revisions={revset}"),
                format!("--limit={limit}"),
                "--template".into(),
                template::change(stats),
            ])
            .await
            .map_err(revset_error)?;
        parse_changes(&out, &self.name)
    }

    /// Every bookmark, with its remotes.
    pub async fn bookmarks(&self) -> ApiResult<Vec<Bookmark>> {
        let out = self
            .read()
            .lane(Lane::High)
            .run(&[
                "bookmark",
                "list",
                "--all-remotes",
                "--template",
                template::BOOKMARK,
            ])
            .await?;
        parse_bookmarks(&out)
    }

    /// The newest `limit` operations of the repo, newest first.
    pub async fn op_log(&self, limit: usize) -> ApiResult<Vec<Operation>> {
        let out = self
            .read()
            .run(&[
                "op".to_string(),
                "log".into(),
                "--no-graph".into(),
                format!("--limit={limit}"),
                "--template".into(),
                template::OPERATION.into(),
            ])
            .await?;
        parse_operations(&out)
    }

    /// The diff of `range`, optionally limited to `paths`.
    pub async fn diff(&self, range: DiffRange<'_>, paths: &[&str]) -> ApiResult<Vec<DiffFile>> {
        diff(&self.jj, &self.root, range, paths)
            .await
            .map_err(revset_error)
    }

    /// Record the files on disk into `@` (`jj util snapshot`), under the
    /// lock. Makes an operation only when something changed.
    pub async fn snapshot(&self) -> ApiResult<()> {
        self.write().run(&["util", "snapshot"]).await.map(drop)
    }
}

/// jj's revset and fileset errors are the caller's input: `bad_request`.
fn revset_error(e: ApiError) -> ApiError {
    let stderr = e
        .data
        .as_ref()
        .and_then(|d| d.get("stderr"))
        .and_then(|s| s.as_str())
        .unwrap_or_default();
    if stderr.contains("Failed to parse revset")
        || stderr.contains("Failed to parse fileset")
        || stderr.contains("doesn't exist")
        || stderr.contains("Revision `")
    {
        ApiError {
            code: paseo_protocol::code::BAD_REQUEST.to_string(),
            ..e
        }
    } else {
        e
    }
}
