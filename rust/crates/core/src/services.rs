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
use crate::{ApiError, ApiResult, Caller, Ctx, Permission};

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

/// Expand a leading home component, matching native workspace file targets.
pub fn expand_home(path: &std::path::Path) -> std::path::PathBuf {
    match (path.strip_prefix("~"), dirs::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Provided by `paseo-workspaces`. Look workspaces up with [`Ctx::workspace`].
#[async_trait]
pub trait WorkspaceService: Send + Sync {
    async fn get(&self, id: &str) -> ApiResult<Workspace>;
    /// Find an existing active workspace containing an absolute directory.
    async fn find_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported(
            "workspace directory lookup is unavailable",
        ))
    }
    /// The workspace for a directory, opening its project first when needed.
    async fn ensure_for_dir(&self, dir: &str) -> ApiResult<Workspace>;
}

impl Ctx {
    /// Refuse a read of host directory `dir` for method `name` unless it is
    /// inside an active workspace or `caller` holds `workspace.write`. A
    /// Viewer reads workspace content only; an Operator already acts as the
    /// host user through terminals (docs/rs-accounts.md, "Classification").
    pub async fn check_host_read(&self, caller: &Caller, dir: &str, name: &str) -> ApiResult<()> {
        let service = self.services.get::<dyn WorkspaceService>();
        if let Some(s) = service
            && s.find_for_dir(dir).await.is_ok()
        {
            return Ok(());
        }
        self.check_permission(caller, Some(Permission::WorkspaceWrite), name)
            .await
    }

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

/// Provided by `paseo-extras`: an OpenAI-compatible endpoint (`[llm]`, Groq by
/// default), else a cluster host that has a key for it.
#[async_trait]
pub trait LlmService: Send + Sync {
    /// This host answers itself: it has a key, or `[llm] base_url` names an
    /// endpoint that needs none. Read per call (a stored key works at once).
    fn configured(&self) -> bool {
        true
    }
    /// One structured-generation call. `schema` is a JSON Schema for the output.
    async fn generate_json(
        &self,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value>;
}

/// Provided by `paseo-agents`: structured generation by a short-lived,
/// tool-less session on an agent's provider that never becomes an agent (W7).
#[async_trait]
pub trait ProviderLlm: Send + Sync {
    /// `agent` (`<host>/<id>` or a local id) picks the provider.
    async fn generate_json(
        &self,
        agent: &str,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value>;
}

impl Ctx {
    /// Whether [`Ctx::generate_json`] has a backend to try.
    pub fn can_generate(&self, agent: Option<&str>) -> bool {
        self.services.get::<dyn LlmService>().is_some()
            || (agent.is_some() && self.services.get::<dyn ProviderLlm>().is_some())
    }

    /// Structured generation (W7). Order: this host's `[llm]` endpoint or Groq
    /// key; else, given `agent`, a hidden session on that agent's provider;
    /// else a cluster host with a key. Without `agent` the provider is skipped,
    /// for callers that run often enough that a session per call would cost
    /// too much.
    pub async fn generate_json(
        &self,
        agent: Option<&str>,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        let llm = self.services.get::<dyn LlmService>();
        if let Some(llm) = &llm
            && llm.configured()
        {
            return llm.generate_json(instructions, input, schema).await;
        }
        if let (Some(agent), Some(p)) = (agent, self.services.get::<dyn ProviderLlm>()) {
            let r = p
                .generate_json(agent, instructions, input, schema.clone())
                .await;
            match (&r, &llm) {
                (Err(e), Some(_)) => {
                    tracing::warn!("generation on the agent's provider failed, trying a peer: {e}")
                }
                _ => return r,
            }
        }
        match llm {
            Some(llm) => llm.generate_json(instructions, input, schema).await,
            None => Err(ApiError::unavailable(
                "no LLM: set [llm] or a Groq key, or give an agent whose provider can answer",
            )),
        }
    }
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
