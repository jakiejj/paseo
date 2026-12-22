//! Logical workspaces sharing a checkout. project.open still reopens its original row.
use super::*;

#[derive(Deserialize, JsonSchema)]
pub(super) struct LocalParams {
    project_id: Option<String>,
    path: String,
    title: Option<String>,
    op: Option<String>,
}

pub(super) async fn create(ctx: &Ctx, p: LocalParams) -> ApiResult<Workspace> {
    let root = tokio::fs::canonicalize(&p.path)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let canonical = root.to_string_lossy().into_owned();
    if managed::contains(ctx, &root).await {
        if p.project_id.is_some() || !root.is_dir() {
            return Err(ApiError::bad_request(
                "expected a managed directory without a project",
            ));
        }
        return managed::create(
            ctx,
            &Caller::Internal,
            managed::Directory {
                path: Some(root),
                title: p.title,
                op: p.op,
                hidden: false,
                background: false,
            },
        )
        .await;
    }
    let project_id = match p.project_id {
        Some(id) => id,
        None => {
            let main = match repo::find(&root).await {
                repo::Found::Secondary { main, .. } => main,
                _ => root.clone(),
            };
            match store::project_by_path(ctx, &main.to_string_lossy()).await? {
                Some(project) => project.id,
                None => open_project(ctx, &canonical).await?.project.id,
            }
        }
    };
    let _guard = create_lock(&project_id).lock_owned().await;
    let project = store::project(ctx, &project_id).await?;
    let op = p.op.filter(|s| !s.trim().is_empty());
    if let Some(key) = &op
        && let Some(w) = store::workspace_by_op(ctx, key).await?
    {
        if w.project_id != project.id || w.path != canonical {
            return Err(ApiError::conflict(
                "operation already used for another checkout",
            ));
        }
        return Ok(w);
    }
    let path = root.as_path();
    if !path.is_dir() {
        return Err(ApiError::not_found("checkout directory is missing"));
    }
    let main = path == Path::new(&project.path);
    let jj = if project.jj.is_some() {
        let jj = vcs::host_jj().await?;
        let name = repo::workspaces(&jj, Path::new(&project.path))
            .await?
            .into_iter()
            .find(|(_, root)| root == path)
            .ok_or_else(|| ApiError::bad_request("checkout is outside this project"))?
            .0;
        Some(WorkspaceJjInfo {
            name,
            colocated: repo::colocated(path),
        })
    } else if main {
        None
    } else {
        return Err(ApiError::bad_request("expected the project directory"));
    };
    let shared = store::workspaces(ctx, Some(project.id.clone()), Some(false))
        .await?
        .into_iter()
        .find(|w| Path::new(&w.path) == path && w.jj == jj);
    let title = p.title.filter(|s| !s.trim().is_empty());
    let insert = store::Insert {
        create_op: op,
        title_auto: title.is_none(),
        ..Default::default()
    };
    let workspace = Workspace {
        id: paseo_core::ids::new_id("wks"),
        project_id: project.id,
        kind: if main {
            WorkspaceKind::Main
        } else {
            WorkspaceKind::Added
        },
        title: title.unwrap_or_else(|| dir_name(path)),
        path: canonical,
        jj,
        bookmark: shared.as_ref().and_then(|w| w.bookmark.clone()),
        populate: None,
        caches: Vec::new(),
        archived: false,
        local_checkout: None,
        created_by_daemon: !main && shared.is_some_and(|w| w.created_by_daemon),
        created_at: now_ms(),
        auto_archive_on_merge: false,
        favorite: false,
        last_opened_at: None,
        archived_at: None,
        background: false,
        hidden: false,
        origin: paseo_core::origin::current(),
    };
    store::insert_workspace(ctx, &workspace, insert).await?;
    Ok(workspace)
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CheckoutDirectory {
    path: PathBuf,
    created_at: Option<u64>,
}

pub(super) async fn checkouts(ctx: &Ctx, path: &str) -> ApiResult<Vec<CheckoutDirectory>> {
    let project = store::project_by_path(ctx, path)
        .await?
        .ok_or_else(|| ApiError::not_found("unknown project directory"))?;
    if project.jj.is_none() {
        return Ok(Vec::new());
    }
    let jj = vcs::host_jj().await?;
    let mut result = Vec::new();
    for (_, root) in repo::workspaces(&jj, Path::new(path)).await? {
        let Ok(metadata) = tokio::fs::metadata(&root).await else {
            continue;
        };
        let created_at = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as u64);
        result.push(CheckoutDirectory {
            path: root,
            created_at,
        });
    }
    Ok(result)
}
