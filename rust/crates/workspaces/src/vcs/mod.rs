//! jj for projects and workspaces (docs/jj.md): status, log, diff, changes,
//! bookmarks, and git push/fetch through jj. Everything here runs the `jj`
//! CLI through `paseo-jj`; nothing here speaks git except the colocated
//! checkout's own files, which the watcher observes.

mod bookmarks;
mod changes;
mod conflict;
pub(crate) mod ops;
mod status;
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

impl Vcs {
    /// Look up jj on the daemon's `PATH`. A missing or too-old jj is kept as
    /// an error: every method that needs it answers `failed_precondition`
    /// with the install hint, and the daemon keeps running.
    pub async fn detect() -> Vcs {
        let tools = Tools::detect_from_env(None).await;
        Vcs {
            jj: tools.jj(),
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

/// The jj workspace behind a Paseo workspace.
///
/// STUB for chunk 3 (projects and workspaces on jj): that chunk stores each
/// workspace's jj name and colocation on `Workspace` and this function reads
/// them. Until then the Main workspace is jj's `default` and a worktree
/// workspace is `paseo-<dir>`, which is what chunk 3 will also name them.
pub(crate) fn jj_workspace(jj: &Jj, w: &Workspace) -> paseo_jj::Workspace {
    paseo_jj::Workspace::new(jj.clone(), &w.path, jj_name(w))
}

/// The jj workspace name of a Paseo workspace (STUB for chunk 3, as above).
pub(crate) fn jj_name(w: &Workspace) -> String {
    match w.kind {
        WorkspaceKind::Main => "default".to_string(),
        WorkspaceKind::Worktree => format!("paseo-{}", dir_name(&w.path)),
    }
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
            all.iter().map(|x| (jj_name(x), x.id.clone())).collect(),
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

/// The bookmark a workspace pushes when the caller names none.
///
/// STUB for chunk 3, which stores `Workspace.bookmark`. Until then: the
/// directory's name.
pub(crate) fn default_bookmark(w: &Workspace) -> String {
    dir_name(&w.path)
}

fn dir_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// A Paseo workspace the caller may use, as a jj workspace. A workspace whose
/// directory has no `.jj` (a project not colocated yet) answers
/// `failed_precondition`.
pub(crate) async fn jj_ws(ctx: &Ctx, caller: &Caller, vcs: &Vcs, id: &str) -> ApiResult<JjWs> {
    let w = crate::ws_for(ctx, caller, id).await?;
    let jj = vcs.jj()?;
    if !Path::new(&w.path).join(".jj").is_dir() {
        return Err(ApiError::failed_precondition(format!(
            "{} is not a jj workspace; colocate its project first",
            w.path
        )));
    }
    let ws = jj_workspace(&jj, &w);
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
