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

pub struct Vcs {
    jj: ApiResult<Jj>,
    watchers: Arc<watch::Watchers>,
    ops_watchers: Arc<ops::OpsWatchers>,
}

pub(crate) async fn tools() -> &'static Tools {
    static TOOLS: tokio::sync::OnceCell<Tools> = tokio::sync::OnceCell::const_new();
    TOOLS.get_or_init(|| Tools::detect_from_env(None)).await
}

pub(crate) async fn host_jj() -> ApiResult<Jj> {
    tools().await.jj()
}

impl Vcs {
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

pub(crate) fn jj_workspace(jj: &Jj, w: &Workspace) -> Option<paseo_jj::Workspace> {
    let name = &w.jj.as_ref()?.name;
    Some(paseo_jj::Workspace::new(jj.clone(), &w.path, name))
}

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

    pub(crate) fn id(&self, name: &str) -> Option<&String> {
        self.0.get(name)
    }

    pub(crate) fn changes(&self, cs: Vec<Change>) -> Vec<Change> {
        cs.into_iter().map(|c| self.change(c)).collect()
    }
}

pub(crate) struct JjWs {
    pub w: Workspace,
    pub ws: paseo_jj::Workspace,
    pub names: Names,
}

impl JjWs {
    pub(crate) async fn log(
        &self,
        revset: &str,
        limit: usize,
        stats: bool,
    ) -> ApiResult<Vec<Change>> {
        Ok(self.names.changes(self.ws.log(revset, limit, stats).await?))
    }

    pub(crate) async fn change(&self, revset: &str) -> ApiResult<Change> {
        self.log(revset, 1, true)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::not_found(format!("no change matches {revset}")))
    }
}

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

pub fn register(ctx: &Ctx, reg: &mut Registry, vcs: Arc<Vcs>) {
    status::register(reg, vcs.clone());
    changes::register(reg, vcs.clone());
    bookmarks::register(reg, vcs.clone());
    ops::register(reg, vcs.clone(), vcs.ops_watchers.clone());
    ops::spawn_turn_labels(ctx, vcs);
}
