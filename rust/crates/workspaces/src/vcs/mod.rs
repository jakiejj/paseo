//! jj for projects and workspaces (docs/jj.md): status, log, diff, changes,
//! bookmarks, and git push/fetch through jj. Everything here runs the `jj`
//! CLI through `paseo-jj`; nothing here speaks git except the colocated
//! checkout's own files, which the watcher observes.

mod bookmarks;
mod changes;
mod conflict;
pub(crate) mod ops;
pub(crate) mod status;
mod watch;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use paseo_core::{ApiError, ApiResult, Caller, Ctx, Registry};
use paseo_jj::model::Change;
use paseo_jj::{Jj, Tools};
use paseo_protocol::types::{Workspace, WorkspaceKind};
use serde::Deserialize;

use crate::store;

/// What the workspaces crate knows about the host's jj: found and
/// version-checked once at start, and the watchers of `jj.status`.
pub struct Vcs {
    jj: ApiResult<Jj>,
    watchers: Arc<watch::Watchers>,
    ops_watchers: Arc<ops::OpsWatchers>,
}

/// jj and git on the daemon's `PATH`, looked up once per process.
pub(crate) async fn tools() -> &'static Tools {
    static TOOLS: tokio::sync::OnceCell<Tools> = tokio::sync::OnceCell::const_new();
    TOOLS.get_or_init(|| Tools::detect_from_env(None)).await
}

/// The host's jj, or `failed_precondition` with the install hint.
pub(crate) async fn host_jj() -> ApiResult<Jj> {
    tools().await.jj()
}

impl Vcs {
    /// Look up jj on the daemon's `PATH`. A missing or too-old jj is kept as
    /// an error: every method that needs it answers `failed_precondition`
    /// with the install hint, and the daemon keeps running.
    pub async fn detect() -> Vcs {
        Vcs {
            jj: host_jj().await,
            watchers: Arc::default(),
            ops_watchers: Arc::default(),
        }
    }

    fn jj(&self) -> ApiResult<Jj> {
        self.jj.clone()
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WsParams {
    pub workspace_id: String,
}

/// The jj workspace behind a Paseo workspace, `None` without one (a plain
/// directory, or a git worktree from before jj).
pub(crate) fn jj_workspace(jj: &Jj, w: &Workspace) -> Option<paseo_jj::Workspace> {
    let name = &w.jj.as_ref()?.name;
    Some(paseo_jj::Workspace::new(jj.clone(), &w.path, name))
}

/// jj workspace names of one project, mapped to Paseo workspace ids. jj
/// reports working copies by name; the API reports Paseo workspace ids, and
/// drops jj workspaces Paseo doesn't know.
#[derive(Debug, Clone, Default)]
pub(crate) struct Names(HashMap<String, String>);

impl Names {
    pub(crate) async fn load(ctx: &Ctx, w: &Workspace) -> ApiResult<Names> {
        let all = store::workspaces(ctx, Some(w.project_id.clone()), Some(false)).await?;
        Ok(Names(
            all.iter()
                .filter(|peer| !w.project_id.is_empty() || peer.path == w.path)
                .filter_map(|x| Some((x.jj.as_ref()?.name.clone(), x.id.clone())))
                .collect(),
        ))
    }

    pub(crate) fn change(&self, mut c: Change) -> Change {
        c.working_copies = c
            .working_copies
            .into_iter()
            .filter_map(|n| self.0.get(&n).cloned())
            .collect();
        c
    }

    /// The Paseo workspace id of jj workspace `name`.
    pub(crate) fn id(&self, name: &str) -> Option<&String> {
        self.0.get(name)
    }

    pub(crate) fn changes(&self, cs: Vec<Change>) -> Vec<Change> {
        cs.into_iter().map(|c| self.change(c)).collect()
    }
}

/// A Paseo workspace resolved to its jj workspace.
pub(crate) struct JjWs {
    pub w: Workspace,
    pub ws: paseo_jj::Workspace,
    pub names: Names,
}

impl JjWs {
    /// Changes in `revset`, with working copies as Paseo workspace ids.
    pub(crate) async fn log(
        &self,
        revset: &str,
        limit: usize,
        stats: bool,
    ) -> ApiResult<Vec<Change>> {
        Ok(self.names.changes(self.ws.log(revset, limit, stats).await?))
    }

    /// The one change `revset` names; jj's revset errors are `bad_request`.
    pub(crate) async fn change(&self, revset: &str) -> ApiResult<Change> {
        self.log(revset, 1, true)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::not_found(format!("no change matches {revset}")))
    }
}

/// The destination of an implicit push, shared by status, push and forge.
pub fn default_bookmark(w: &Workspace) -> String {
    w.bookmark.clone().unwrap_or_else(|| match w.kind {
        WorkspaceKind::Main => "main".into(),
        WorkspaceKind::Added => dir_name(&w.path),
    })
}

fn dir_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// A Paseo workspace the caller may use, as a jj workspace. A workspace with
/// no jj workspace behind it answers `failed_precondition`.
pub(crate) async fn jj_ws(ctx: &Ctx, caller: &Caller, vcs: &Vcs, id: &str) -> ApiResult<JjWs> {
    let w = crate::ws_for(ctx, caller, id).await?;
    let jj = vcs.jj()?;
    let ws = jj_workspace(&jj, &w)
        .filter(|_| Path::new(&w.path).join(".jj").is_dir())
        .ok_or_else(|| {
            ApiError::failed_precondition(format!(
                "{} is not a jj workspace. If its project is a git repository, run `{}` in it and open it again",
                w.path,
                crate::repo::CONVERT
            ))
        })?;
    let names = Names::load(ctx, &w).await?;
    Ok(JjWs { w, ws, names })
}

/// Register every jj method and the `jj.status` and `jj.ops` topics, and
/// start labelling turn checkpoints.
pub fn register(ctx: &Ctx, reg: &mut Registry, vcs: Arc<Vcs>) {
    status::register(reg, vcs.clone());
    changes::register(reg, vcs.clone());
    bookmarks::register(reg, vcs.clone());
    ops::register(reg, vcs.clone(), vcs.ops_watchers.clone());
    ops::spawn_turn_labels(ctx, vcs);
}
