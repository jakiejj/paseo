//! A managed directory has no owning project. The RS protocol and SQLite both
//! require a string, so reserve the empty id (real project ids start with prj_).
use super::*;

pub(super) async fn contains(ctx: &Ctx, path: &Path) -> bool {
    let Ok(base) = tokio::fs::canonicalize(ctx.config.home.join("workspaces")).await else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(base) else {
        return false;
    };
    relative
        .iter()
        .next()
        .and_then(|id| id.to_str())
        .is_some_and(valid_id)
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("wks_")
        .is_some_and(|suffix| suffix.len() == 16 && suffix.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) struct Directory {
    pub path: Option<PathBuf>,
    pub title: Option<String>,
    pub op: Option<String>,
    pub hidden: bool,
    pub background: bool,
}

pub(super) async fn create(ctx: &Ctx, caller: &Caller, input: Directory) -> ApiResult<Workspace> {
    let op = input
        .op
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let guard = create_lock("").lock_owned().await;
    if let Some(key) = op.as_deref()
        && let Some(w) = store::workspace_by_op(ctx, key).await?
    {
        if !w.project_id.is_empty()
            || input.path.as_deref().map_or(!w.created_by_daemon, |p| {
                w.created_by_daemon || p != Path::new(&w.path)
            })
        {
            return Err(ApiError::conflict(
                "operation already used for another checkout",
            ));
        }
        ctx.check_workspace(caller, &w.id).await?;
        return Ok(w);
    }
    let id = paseo_core::ids::new_id("wks");
    let owned = input.path.is_none();
    let path = match input.path {
        Some(path) => path,
        None => {
            let base = ctx.config.home.join("workspaces");
            tokio::fs::create_dir_all(&base)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
            tokio::fs::canonicalize(base)
                .await
                .map_err(|e| ApiError::from_io(&e))?
                .join(&id)
        }
    };
    let title = input
        .title
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let insert = store::Insert {
        created_by: caller.agent_ref(),
        create_op: op,
        title_auto: title.is_none(),
        ..Default::default()
    };
    let workspace = Workspace {
        id,
        project_id: String::new(),
        kind: WorkspaceKind::Main,
        path: path.to_string_lossy().into_owned(),
        title: title.unwrap_or_else(|| "New workspace".into()),
        jj: None,
        bookmark: None,
        populate: None,
        caches: Vec::new(),
        archived: false,
        local_checkout: None,
        created_by_daemon: owned,
        created_at: now_ms(),
        auto_archive_on_merge: false,
        favorite: false,
        last_opened_at: None,
        archived_at: None,
        background: input.background,
        hidden: input.hidden,
        origin: insert
            .created_by
            .clone()
            .map(|agent| MessageOrigin::source("agent", agent))
            .or_else(paseo_core::origin::current),
    };
    // Finish a disconnected request so a retry can recover it by op.
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let _guard = guard;
        if owned {
            tokio::fs::create_dir(&path)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
        }
        if let Err(error) = store::insert_workspace(&ctx, &workspace, insert).await {
            if owned {
                // Never remove files that arrived between allocation and rollback.
                let _ = tokio::fs::remove_dir(path).await;
            }
            return Err(error);
        }
        Ok(workspace)
    })
    .await
    .map_err(internal)?
}

pub(super) fn owned(w: &Workspace) -> bool {
    // Initializing jj inside the directory changes checkout metadata, not ownership.
    w.created_by_daemon && w.project_id.is_empty() && w.kind == WorkspaceKind::Main
}

// Match resolveOwnedManagedWorkspaceRoot in the TS daemon. Never follow a
// replacement symlink, even when the caller confirmed deletion.
pub(super) async fn root(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<PathBuf>> {
    if !owned(w) || !valid_id(&w.id) {
        return Ok(None);
    }
    let base = tokio::fs::canonicalize(&ctx.config.home)
        .await
        .map_err(|e| ApiError::from_io(&e))?
        .join("workspaces");
    let path = base.join(&w.id);
    if path != Path::new(&w.path) {
        return Ok(None);
    }
    for dir in [&base, &path] {
        match tokio::fs::symlink_metadata(dir).await {
            Ok(meta) if !meta.is_dir() => return Ok(None),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(ApiError::from_io(&e)),
        }
    }
    Ok(Some(path))
}

pub(super) async fn disposable(ctx: &Ctx, w: &Workspace) -> ApiResult<Option<PathBuf>> {
    let Some(path) = root(ctx, w).await? else {
        return Ok(None);
    };
    if store::workspaces(ctx, None, Some(false))
        .await?
        .iter()
        .any(|other| other.id != w.id && Path::new(&other.path).starts_with(&path))
    {
        return Ok(None);
    }
    Ok(Some(path))
}

pub(super) async fn entries(path: &Path) -> ApiResult<u64> {
    let mut dir = match tokio::fs::read_dir(path).await {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(ApiError::from_io(&e)),
    };
    let mut n = 0;
    while dir
        .next_entry()
        .await
        .map_err(|e| ApiError::from_io(&e))?
        .is_some()
    {
        n += 1;
    }
    Ok(n)
}

pub(super) async fn dispose(ctx: &Ctx, w: &Workspace, force: bool) -> ApiResult<()> {
    let Some(path) = disposable(ctx, w).await? else {
        return Ok(());
    };
    // rmdir atomically preserves anything written since inspection.
    let result = if force {
        tokio::fs::remove_dir_all(&path).await
    } else {
        tokio::fs::remove_dir(&path).await
    };
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(workspace_id = %w.id, "archived managed directory retained: {e}");
    }
    Ok(())
}
