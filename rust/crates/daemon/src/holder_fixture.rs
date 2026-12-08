//! The marked-home daemon front used by the persistent holder integration test.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use paseo_agents::holder::{Controller, Image, RespondParams};
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, Req};
use paseo_protocol::types::Agent;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};

const STORE: &str = "agent-runtime/paseo.db";

pub struct Front(Mutex<Option<Controller>>);

#[derive(Deserialize, JsonSchema)]
struct ListParams {
    workspace_id: Option<String>,
    archived: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

/// `agent.prompt`'s parameters, as the in-process daemon takes them.
#[derive(Deserialize, JsonSchema)]
struct PromptParams {
    id: String,
    text: String,
    #[serde(default)]
    images: Vec<Image>,
    /// Idempotency key: a retried prompt with the same `op` returns the
    /// first call's result instead of sending again.
    #[serde(default)]
    op: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct WorkspaceParams {
    workspace_id: String,
}

fn holder_error(error: anyhow::Error) -> ApiError {
    error
        .downcast::<ApiError>()
        .unwrap_or_else(|error| ApiError::unavailable(format!("agent holder: {error:#}")))
}

/// The home and the private store its ownership marker names.
fn marked_store(home: &Path, marker: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let home = home.canonicalize()?;
    let home_owner = std::fs::metadata(&home)?.uid();
    let store = home.join(STORE);
    let owner = std::fs::symlink_metadata(marker)?;
    ensure!(
        owner.is_symlink() && owner.uid() == home_owner,
        "invalid agent store ownership marker"
    );
    let target = marker
        .canonicalize()
        .context("resolve marked agent store")?;
    let metadata = std::fs::symlink_metadata(&store).context("open marked agent store")?;
    ensure!(
        target == store
            && metadata.is_file()
            && metadata.uid() == home_owner
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0,
        "agent store ownership marker must name the private fixture store"
    );
    Ok((home, store))
}

/// Check, without taking the controller lease, that this build can attach
/// to the holder that owns `home`'s marked store. Returns the holder protocol.
pub async fn probe(home: &Path) -> anyhow::Result<u32> {
    let (home, store) = marked_store(home, &home.join(crate::AGENT_STORE_OWNER_FILE))?;
    Controller::probe_store(&home, &store)
        .await
        .context("probe the marked agent holder")
}

impl Front {
    pub async fn connect(home: &Path, marker: &Path) -> anyhow::Result<Self> {
        let (home, store) = marked_store(home, marker)?;
        let controller = Controller::connect_to_store(&home, &store)
            .await
            .context("attach to marked agent holder")?;
        Ok(Self(Mutex::new(Some(controller))))
    }

    /// Release the controller lease. The holder keeps its agents, turns and
    /// provider processes for the next daemon to attach to.
    pub async fn disconnect(&self) {
        self.0.lock().await.take();
    }

    async fn controller(&self) -> ApiResult<MappedMutexGuard<'_, Controller>> {
        MutexGuard::try_map(self.0.lock().await, Option::as_mut)
            .map_err(|_| ApiError::unavailable("agent holder is disconnected"))
    }

    async fn scoped_get(&self, req: &Req, id: &str) -> ApiResult<Agent> {
        let agent = self
            .controller()
            .await?
            .get(id)
            .await
            .map_err(holder_error)?;
        req.ctx
            .check_workspace(&req.caller, &agent.workspace_id)
            .await?;
        Ok(agent)
    }

    pub fn register(self: &Arc<Self>, reg: &mut Registry) {
        let holder = self.clone();
        reg.method(
            "agent.list",
            MethodOpts::agent("List agents in the holder"),
            move |req, p: ListParams| {
                let holder = holder.clone();
                async move {
                    if let Some(workspace_id) = &p.workspace_id {
                        req.ctx.check_workspace(&req.caller, workspace_id).await?;
                    }
                    let mut agents = holder
                        .controller()
                        .await?
                        .list(p.workspace_id, p.archived)
                        .await
                        .map_err(holder_error)?;
                    req.ctx
                        .retain_in_scope(&req.caller, &mut agents, |agent| &agent.workspace_id)
                        .await;
                    Ok::<_, ApiError>(agents)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.get",
            MethodOpts::agent("Read an agent in the holder"),
            move |req, p: IdParams| {
                let holder = holder.clone();
                async move { holder.scoped_get(&req, &p.id).await }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.permissions",
            MethodOpts::agent("Read an agent's pending permissions from the holder"),
            move |req, p: IdParams| {
                let holder = holder.clone();
                async move {
                    holder.scoped_get(&req, &p.id).await?;
                    holder
                        .controller()
                        .await?
                        .permissions(&p.id)
                        .await
                        .map_err(holder_error)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.queue",
            MethodOpts::agent("Read an agent's prompt queue from the holder"),
            move |req, p: IdParams| {
                let holder = holder.clone();
                async move {
                    holder.scoped_get(&req, &p.id).await?;
                    holder
                        .controller()
                        .await?
                        .queue(&p.id)
                        .await
                        .map_err(holder_error)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.permission.respond",
            MethodOpts::client("Answer a permission request with one of its options"),
            move |req, p: RespondParams| {
                let holder = holder.clone();
                async move {
                    holder.scoped_get(&req, &p.id).await?;
                    holder
                        .controller()
                        .await?
                        .respond(p, req.caller.name())
                        .await
                        .map_err(holder_error)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.prompt",
            MethodOpts::agent("Send a prompt; queued while a turn runs").mcp(),
            move |req, p: PromptParams| {
                let holder = holder.clone();
                async move {
                    if p.text.trim().is_empty() && p.images.is_empty() {
                        return Err(ApiError::bad_request("empty prompt"));
                    }
                    // The daemon authorizes the workspace; the holder owns
                    // lineage, attribution and the op record, and is the only
                    // provider owner for this home.
                    holder.scoped_get(&req, &p.id).await?;
                    holder
                        .controller()
                        .await?
                        .prompt(&p.id, p.text, p.images, p.op, &req.caller)
                        .await
                        .map_err(holder_error)
                }
            },
        );
        reg.method(
            "agent.archive_workspace",
            MethodOpts::internal("Archive every live agent in a workspace"),
            |_req, p: WorkspaceParams| async move {
                Err::<Value, _>(ApiError::unavailable(format!(
                    "cannot archive workspace {} while the holder fixture is active",
                    p.workspace_id
                )))
            },
        );
    }
}
