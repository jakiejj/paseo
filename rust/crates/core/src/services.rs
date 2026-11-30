//! Typed service map so feature crates can use each other without depending
//! on each other. A crate stores `Arc<dyn Trait>` at init; others fetch it.
//! Prefer calling registered methods with `Caller::Internal` (`ctx.call`);
//! use a service only when a method would be awkward (hot paths, non-JSON data).

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use paseo_protocol::types::Workspace;
use serde_json::{Value, json};

use crate::project_config::{self, ProjectConfig};
use crate::{ApiError, ApiResult, Ctx};

#[derive(Default)]
pub struct Services {
    map: RwLock<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
}

impl Services {
    pub fn put<T: ?Sized + Send + Sync + 'static>(&self, v: Arc<T>) {
        self.map
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(TypeId::of::<Arc<T>>(), Box::new(v));
    }

    pub fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&TypeId::of::<Arc<T>>())?
            .downcast_ref::<Arc<T>>()
            .cloned()
    }
}

/// Provided by `paseo-workspaces`. Look workspaces up with [`Ctx::workspace`].
#[async_trait]
pub trait WorkspaceService: Send + Sync {
    async fn get(&self, id: &str) -> ApiResult<Workspace>;
    /// The workspace for a directory, opening its project first when needed.
    async fn ensure_for_dir(&self, dir: &str) -> ApiResult<Workspace>;
}

impl Ctx {
    /// A workspace on this host by id, through the [`WorkspaceService`];
    /// `unavailable` when no crate provides one.
    pub async fn workspace(&self, id: &str) -> ApiResult<Workspace> {
        match self.services.get::<dyn WorkspaceService>() {
            Some(s) => s.get(id).await,
            None => Err(ApiError::unavailable("no workspace service")),
        }
    }

    /// The trusted project config for a workspace: `project.config` from
    /// `paseo-workspaces`, which keys host overrides by the project path (a
    /// worktree's path differs). Without that method (crate tests), the
    /// workspace directory is loaded as its own project.
    pub async fn project_config(&self, workspace_id: &str) -> ApiResult<ProjectConfig> {
        match self
            .call_internal::<ProjectConfig>(
                "project.config",
                json!({ "workspace_id": workspace_id }),
            )
            .await
        {
            Err(e) if e.code == paseo_protocol::code::UNKNOWN_METHOD => {
                let ws = self.workspace(workspace_id).await?;
                project_config::load_trusted_for(self, std::path::Path::new(&ws.path), &ws.id)
                    .await
                    .map_err(|e| ApiError::bad_request(format!("project config: {e}")))
            }
            r => r,
        }
    }
}

/// Provided by `paseo-extras` when `[llm]` (or the Groq key) is configured.
#[async_trait]
pub trait LlmService: Send + Sync {
    /// One structured-generation call. `schema` is a JSON Schema for the output.
    async fn generate_json(
        &self,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    struct OneWorkspace(Workspace);

    #[async_trait]
    impl WorkspaceService for OneWorkspace {
        async fn get(&self, id: &str) -> ApiResult<Workspace> {
            if id == self.0.id {
                return Ok(self.0.clone());
            }
            Err(ApiError::not_found(id.to_string()))
        }
        async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn workspace_and_project_config_helpers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join(".paseo"))?;
        std::fs::write(
            dir.path().join(project_config::PROJECT_CONFIG),
            "[scripts]\ndev='npm run dev'\n",
        )?;
        let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        ctx.install_registry(ctx.new_registry());
        let err = ctx.workspace("wks_1").await.err().map(|e| e.code);
        assert_eq!(err.as_deref(), Some(paseo_protocol::code::UNAVAILABLE));

        let ws: Workspace = serde_json::from_value(json!({
            "id": "wks_1", "project_id": "prj_1", "kind": "main",
            "path": dir.path(), "title": "t", "archived": false,
            "created_by_daemon": false, "created_at": 0,
        }))?;
        ctx.services
            .put::<dyn WorkspaceService>(Arc::new(OneWorkspace(ws)));
        assert_eq!(ctx.workspace("wks_1").await?.project_id, "prj_1");
        let err = ctx.workspace("wks_2").await.err().map(|e| e.code);
        assert_eq!(err.as_deref(), Some(paseo_protocol::code::NOT_FOUND));

        // No `project.config` method here: the workspace dir is the project.
        // Untrusted gated sections are dropped until trusted.
        assert!(ctx.project_config("wks_1").await?.scripts.is_empty());
        project_config::set_trust(&ctx, dir.path(), false).await?;
        let pc = ctx.project_config("wks_1").await?;
        assert_eq!(pc.scripts["dev"].command(), "npm run dev");
        Ok(())
    }
}
