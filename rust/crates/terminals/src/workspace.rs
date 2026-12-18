//! Resolve a terminal's workspace and launch directory from the caller's request.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller};

use crate::manager::{self, Manager};

/// Resolve a terminal's target on the host and enforce the caller's workspace scope.
///
/// Clients may explicitly name a workspace and launch elsewhere (for example, a terminal
/// opened from a project settings action). Agents remain confined to their workspace.
pub(super) async fn resolve(
    manager: &Arc<Manager>,
    caller: &Caller,
    workspace_id: Option<&str>,
    cwd: Option<&str>,
) -> ApiResult<(String, PathBuf)> {
    let ctx = manager.ctx();
    let (workspace, cwd) = match workspace_id {
        Some(id) => {
            ctx.check_workspace(caller, id).await?;
            let workspace = ctx.workspace(id).await?;
            (workspace, cwd.map(str::to_owned))
        }
        None => {
            let cwd =
                cwd.ok_or_else(|| ApiError::bad_request("workspace_id or cwd is required"))?;
            let cwd = paseo_core::services::expand_home(Path::new(cwd.trim()));
            if !cwd.is_absolute() {
                return Err(ApiError::bad_request(
                    "cwd must be absolute without workspace_id",
                ));
            }
            let service = ctx
                .services
                .get::<dyn WorkspaceService>()
                .ok_or_else(|| ApiError::unavailable("no workspace service"))?;
            let workspace = service.find_for_dir(&cwd.to_string_lossy()).await?;
            ctx.check_workspace(caller, &workspace.id).await?;
            (workspace, Some(cwd.to_string_lossy().into_owned()))
        }
    };

    if workspace.archived {
        return Err(ApiError::conflict("workspace is archived"));
    }
    let launch_dir = if caller.is_agent() {
        manager::resolve_cwd_inside(&workspace.path, cwd.as_deref())?
    } else {
        manager::resolve_cwd(&workspace.path, cwd.as_deref())
    };
    Ok((workspace.id, launch_dir))
}
