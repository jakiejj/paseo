//! Warnings are advisory. Only `force` skips them, never the ownership and
//! nested-checkout guards in the archive operation itself.
use super::*;
use futures::{FutureExt, future::join_all};
use paseo_core::agent_api::AgentApi;
use paseo_plugin::{ArchiveChecks, ArchiveWorkspace};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use tokio::sync::OnceCell;

#[derive(Deserialize, JsonSchema)]
pub(super) struct ArchiveParams {
    pub id: String,
    /// Omitted by legacy clients that cannot confirm built-in warnings.
    pub force: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct InspectArchiveParams {
    pub workspace_ids: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ArchiveInspection {
    pub results: Vec<ArchiveInspectionEntry>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ArchiveInspectionEntry {
    workspace_id: String,
    warnings: Vec<WorkspaceArchiveWarning>,
    error: Option<String>,
}

#[derive(Clone, Serialize, JsonSchema)]
struct WarningPlugin {
    id: String,
    name: String,
}

#[derive(Clone, Default, Serialize, JsonSchema)]
struct WorkspaceArchiveWarning {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    params: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin: Option<WarningPlugin>,
}

impl WorkspaceArchiveWarning {
    fn failed(message: String) -> Self {
        Self {
            code: Some("check_failed".into()),
            message,
            ..Self::default()
        }
    }
}

async fn plugin_warnings(ctx: &Ctx, w: &Workspace) -> Vec<WorkspaceArchiveWarning> {
    let Some(source) = ctx.services.get::<dyn ArchiveChecks>() else {
        return vec![];
    };
    let target = ArchiveWorkspace {
        id: w.id.clone(),
        project_id: w.project_id.clone(),
        cwd: w.path.clone(),
        name: w.title.clone(),
    };
    let checks = source.enabled().await;
    let results = join_all(checks.iter().map(|(info, check)| async {
        let run = AssertUnwindSafe(async { check.check(&target).await }).catch_unwind();
        let mut warnings = match tokio::time::timeout(Duration::from_secs(30), run).await {
            Ok(Ok(Ok(rows))) if rows.iter().all(|row| !row.message.trim().is_empty()) => rows
                .into_iter()
                .map(|row| WorkspaceArchiveWarning {
                    message: row.message,
                    code: row.code,
                    ..Default::default()
                })
                .collect(),
            Ok(Ok(Ok(_))) => vec![WorkspaceArchiveWarning::failed(
                "workspace.archive.before returned an invalid result".into(),
            )],
            Ok(Ok(Err(e))) => vec![WorkspaceArchiveWarning::failed(e.to_string())],
            Ok(Err(_)) => vec![WorkspaceArchiveWarning::failed(
                "workspace.archive.before panicked".into(),
            )],
            Err(_) => vec![WorkspaceArchiveWarning::failed(
                "workspace.archive.before timed out".into(),
            )],
        };
        for warning in &mut warnings {
            warning.plugin = Some(WarningPlugin {
                id: info.id.clone(),
                name: info.name.clone(),
            });
        }
        warnings
    }))
    .await;
    results.into_iter().flatten().collect()
}

async fn running(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<WorkspaceArchiveWarning>> {
    let agents = match ctx
        .agent_list(&Caller::Internal, Some(&w.id), Some(false))
        .await
    {
        Ok(agents) => agents,
        Err(e) if e.code == paseo_protocol::code::UNKNOWN_METHOD => return Ok(None),
        Err(e) => return Err(e),
    };
    let count = agents.iter().filter(|a| a.busy()).count();
    Ok((count > 0).then(|| WorkspaceArchiveWarning {
        code: Some("agents.running".into()),
        params: BTreeMap::from([("count".into(), count as u64)]),
        message: if count == 1 {
            "1 agent is still running and will be stopped.".into()
        } else {
            format!("{count} agents are still running and will be stopped.")
        },
        plugin: None,
    }))
}

async fn managed_warning(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<WorkspaceArchiveWarning>> {
    let Some(path) = managed::disposable(ctx, w).await? else {
        return Ok(None);
    };
    let entries = managed::entries(&path).await?;
    let noun = if entries == 1 { "item" } else { "items" };
    Ok((entries > 0).then(|| WorkspaceArchiveWarning {
        code: Some("directory.not_empty".into()),
        params: BTreeMap::from([("entries".into(), entries)]),
        message: format!(
            "This workspace's folder contains {entries} {noun} that will be permanently deleted."
        ),
        plugin: None,
    }))
}

async fn disposal(w: &Workspace) -> ApiResult<Option<WorkspaceArchiveWarning>> {
    let dir = Path::new(&w.path);
    if !dir.try_exists().map_err(internal)? {
        return Ok(None);
    }
    let (files, additions, deletions) = if w.jj.is_some() {
        let jj = vcs::host_jj().await?;
        let ws =
            vcs::jj_workspace(&jj, w).ok_or_else(|| ApiError::conflict("Missing jj workspace"))?;
        ws.snapshot().await?;
        let diff = ws.diff(paseo_jj::DiffRange::Revisions("@"), &[]).await?;
        (
            diff.len(),
            diff.iter().map(|f| u64::from(f.additions)).sum(),
            diff.iter().map(|f| u64::from(f.deletions)).sum(),
        )
    } else {
        // Daemon-created git worktrees from before the jj migration.
        if !dir.join(".git").exists() {
            return Err(ApiError::conflict(
                "Git could not check the worktree for uncommitted changes.",
            ));
        }
        let git = git::git(dir).env("GIT_OPTIONAL_LOCKS", "0");
        let status = git
            .run(&[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ])
            .await?;
        let mut additions = 0;
        let mut deletions = 0;
        if !status.is_empty()
            && let Ok(stat) = git.run(&["diff", "--numstat", "HEAD"]).await
        {
            for line in stat.lines() {
                let mut parts = line.split('\t');
                additions += parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_default();
                deletions += parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_default();
            }
        }
        (status.lines().count(), additions, deletions)
    };
    Ok((files > 0).then(|| WorkspaceArchiveWarning {
        code: Some("worktree.uncommitted_changes".into()),
        params: BTreeMap::from([
            ("files".into(), files as u64),
            ("additions".into(), additions),
            ("deletions".into(), deletions),
        ]),
        message: if files == 1 {
            "1 file has uncommitted changes.".into()
        } else {
            format!("{files} files have uncommitted changes.")
        },
        plugin: None,
    }))
}

type Disposal = OnceCell<ApiResult<Option<WorkspaceArchiveWarning>>>;

async fn warnings(
    ctx: &Ctx,
    w: &Workspace,
    builtins: bool,
    checkout: Option<&Disposal>,
) -> Vec<WorkspaceArchiveWarning> {
    // Read live state after slow plugins, but put built-ins first in the dialog.
    let plugins = plugin_warnings(ctx, w).await;
    let mut warnings = vec![];
    if builtins {
        let mut add = |result: ApiResult<Option<WorkspaceArchiveWarning>>| match result {
            Ok(Some(warning)) => warnings.push(warning),
            Ok(None) => {}
            Err(e) => warnings.push(WorkspaceArchiveWarning::failed(e.message)),
        };
        add(running(ctx, w).await);
        if managed::owned(w) {
            add(managed_warning(ctx, w).await);
        } else if let Some(checkout) = checkout {
            add(checkout.get_or_init(|| disposal(w)).await.clone());
        }
    }
    warnings.extend(plugins);
    warnings
}

pub(super) async fn inspect(
    ctx: &Ctx,
    ids: &[String],
    builtins: bool,
) -> ApiResult<ArchiveInspection> {
    let active = store::workspaces(ctx, None, Some(false)).await?;
    let selected: HashSet<_> = ids.iter().collect();
    let retained: HashSet<_> = active
        .iter()
        .filter(|w| !selected.contains(&w.id))
        .map(|w| &w.path)
        .collect();
    // Multiple workspace records may share one jj working copy. Take one
    // snapshot and reuse its diff for every reference selected together.
    let checkouts: HashMap<_, _> = active
        .iter()
        .filter(|w| {
            w.kind == WorkspaceKind::Added && w.created_by_daemon && !retained.contains(&w.path)
        })
        .map(|w| (w.path.as_str(), Disposal::new()))
        .collect();
    let results = join_all(ids.iter().map(|id| async {
        let mut entry = ArchiveInspectionEntry {
            workspace_id: id.clone(),
            warnings: vec![],
            error: None,
        };
        match store::workspace(ctx, id).await {
            Err(e) => entry.error = Some(e.message),
            Ok(w) if w.archived => entry.error = Some("Workspace is already archived".into()),
            Ok(w) => {
                entry.warnings = warnings(ctx, &w, builtins, checkouts.get(w.path.as_str())).await;
            }
        }
        entry
    }))
    .await;
    Ok(ArchiveInspection { results })
}

pub(super) async fn guard(ctx: &Ctx, w: &Workspace, force: Option<bool>) -> ApiResult<()> {
    if force == Some(true) || w.archived {
        return Ok(());
    }
    let dispose =
        w.kind == WorkspaceKind::Added && w.created_by_daemon && !has_checkout_peer(ctx, w).await?;
    let checkout = dispose.then(Disposal::new);
    let warnings = warnings(ctx, w, force.is_some(), checkout.as_ref()).await;
    if let Some(first) = warnings.first() {
        let mut message = match &first.plugin {
            Some(plugin) => format!("{}: {}", plugin.name, first.message),
            None => first.message.clone(),
        };
        match warnings.len() - 1 {
            0 => {}
            1 => message.push_str(" (+1 more warning)"),
            n => message.push_str(&format!(" (+{n} more warnings)")),
        }
        return Err(ApiError::conflict(message).with_data(json!({"warnings":warnings})));
    }
    Ok(())
}

pub(super) async fn guard_project(
    ctx: &Ctx,
    workspaces: &[Workspace],
    force: Option<bool>,
) -> ApiResult<()> {
    if force == Some(true) {
        return Ok(());
    }
    let ids = workspaces
        .iter()
        .filter(|w| !w.archived)
        .map(|w| w.id.clone())
        .collect::<Vec<_>>();
    let result = inspect(ctx, &ids, force.is_some()).await?;
    let mut blocked = vec![];
    for entry in result.results {
        if let Some(error) = entry.error {
            return Err(ApiError::conflict(error));
        }
        if !entry.warnings.is_empty() {
            blocked.push(json!({"workspace_id":entry.workspace_id,"warnings":entry.warnings}));
        }
    }
    if !blocked.is_empty() {
        return Err(
            ApiError::conflict("Project removal blocked").with_data(json!({"blocked":blocked}))
        );
    }
    Ok(())
}
