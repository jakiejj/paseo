mod routes;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use paseo_agents::holder::{
    Controller, DIRECTORY, Image, Patience, Progress, RECORD, RemoteMethod, RespondParams, SOCKET,
    authorize_create,
};
use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, Req};
use paseo_protocol::types::Agent;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};

pub(crate) const STORE: &str = "agent-runtime/paseo.db";

pub struct Front {
    controller: Mutex<Option<Controller>>,
    pub(crate) pid: Option<u32>,
    methods: Vec<RemoteMethod>,
}

pub(crate) use routes::HolderScope;

#[derive(Deserialize, JsonSchema)]
struct ListParams {
    workspace_id: Option<String>,
    archived: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct OptIdParams {
    #[serde(default)]
    id: Option<String>,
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

/// `agent.queue_prompt`'s parameters, as the in-process daemon takes them.
#[derive(Deserialize, JsonSchema)]
struct QueuePromptParams {
    id: String,
    text: String,
    /// Label shown in `agent.queue` and on the user item (`schedule:<name>`).
    sender: String,
    /// Idempotency key: a retry returns the first call's prompt id.
    #[serde(default)]
    op: Option<String>,
}

const FENCED: &str = "not served while the agent session holder owns this home's agents";

fn holder_error(error: anyhow::Error) -> ApiError {
    error.downcast::<ApiError>().unwrap_or_else(|error| {
        ApiError::unavailable(format!(
            "agent holder: {error:#} (see paseo daemon holder-status)"
        ))
    })
}

pub(crate) fn marked_store(home: &Path, marker: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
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
        "agent store ownership marker must name the private agent store"
    );
    Ok((home, store))
}

pub async fn probe(home: &Path) -> anyhow::Result<u32> {
    Ok(probe_holder(home).await?.protocol)
}

pub async fn probe_holder(home: &Path) -> anyhow::Result<paseo_agents::holder::Probe> {
    let (home, store) = marked_store(home, &home.join(crate::AGENT_STORE_OWNER_FILE))?;
    Controller::probe(&home, &store)
        .await
        .context("probe the marked agent holder")
}

pub(crate) const HOLDER_LOG: &str = "agent-runtime/holder.log";

pub async fn ensure_started(home: &Path, marker: &Path, exe: &Path) -> anyhow::Result<()> {
    start(home, marker, exe, true).await
}

pub(crate) async fn ensure_started_candidate(
    home: &Path,
    marker: &Path,
    exe: &Path,
) -> anyhow::Result<()> {
    start(home, marker, exe, false).await
}

async fn start(home: &Path, marker: &Path, exe: &Path, this_build: bool) -> anyhow::Result<()> {
    let (home, store) = marked_store(home, marker)?;
    let endpoint = home.join(DIRECTORY);
    let stale = std::fs::symlink_metadata(&endpoint)
        .is_ok()
        .then(|| std::fs::read(endpoint.join(RECORD)).unwrap_or_default());
    let claimed = crate::holder_owner::claimed(&home)?;
    match (&stale, claimed) {
        (Some(_), true) if published_by_owner(&home) => return Ok(()),
        (Some(_), true) => {
            return wait_for_endpoint(&home, stale.as_deref(), None)
                .await
                .context(
                    "an agent holder owns the store but its endpoint does not answer; \
                     it may still run providers, so this daemon will not start another",
                );
        }
        (Some(_), false) if answers(&endpoint) => return Ok(()),
        (Some(_), false) => {
            tracing::warn!("the agent holder died; starting a new one on the same store");
        }
        (None, true) => {
            return wait_for_endpoint(&home, None, None).await.context(
                "an agent holder owns the store but published no endpoint; \
                 it may still run providers, so this daemon will not start another",
            );
        }
        (None, false) => {}
    }
    if this_build {
        crate::holder_owner::check_store(&store, None)?;
    }
    paseo_core::ctx::host_id(&paseo_core::db::Db::open(&home.join("paseo.db"))?)?;
    let log = paseo_core::fsutil::private_options()
        .create(true)
        .append(true)
        .open(home.join(HOLDER_LOG))?;
    let mut child = std::process::Command::new(exe)
        .args(["daemon", "holder-run"])
        .env("PASEO_RS_HOME", &home)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("start the agent holder")?;
    tracing::info!(pid = child.id(), "started the agent holder");
    let ready = wait_for_endpoint(&home, stale.as_deref(), Some(&mut child)).await;
    std::thread::spawn(move || drop(child.wait()));
    ready.context("the agent holder did not start; see agent-runtime/holder.log")
}

fn answers(endpoint: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(endpoint.join(SOCKET)).is_ok()
}

fn published_by_owner(home: &Path) -> bool {
    let lock = home.join(crate::holder_owner::OWNER_LOCK);
    let Ok(Some(owner)) = crate::holder_status::lock_owner(&lock) else {
        return false;
    };
    let recorded = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok());
    if recorded != Some(owner) {
        return false;
    }
    let modified = |path: PathBuf| std::fs::metadata(path).and_then(|m| m.modified());
    match (modified(home.join(DIRECTORY).join(RECORD)), modified(lock)) {
        (Ok(record), Ok(lock)) => record >= lock,
        _ => false,
    }
}

async fn wait_for_endpoint(
    home: &Path,
    stale: Option<&[u8]>,
    mut child: Option<&mut std::process::Child>,
) -> anyhow::Result<()> {
    let record = home.join(DIRECTORY).join(RECORD);
    let lock = home.join(crate::holder_owner::OWNER_LOCK);
    let lock_owner = || crate::holder_status::lock_owner(&lock).ok().flatten();
    let pid = child
        .as_deref()
        .map(std::process::Child::id)
        .or_else(lock_owner);
    let mut progress = Progress::new(
        "the starting agent holder",
        pid,
        Some(home.join(HOLDER_LOG)),
        Patience::HOLDER,
    );
    loop {
        if let Ok(bytes) = std::fs::read(&record)
            && stale != Some(bytes.as_slice())
        {
            return Ok(());
        }
        if let Some(c) = child.as_deref_mut()
            && let Some(status) = c.try_wait()?
        {
            ensure!(
                crate::holder_owner::claimed(home)?,
                "the agent holder exited ({status})"
            );
            tracing::info!("another agent holder took the store; attaching to it");
            child = None;
        }
        if child.is_none() {
            ensure!(
                crate::holder_owner::claimed(home)?,
                "the agent holder that owned the store exited without publishing its endpoint"
            );
            progress.follow(lock_owner());
        }
        progress.check()?;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub struct HolderTokens(pub Arc<Front>);

#[async_trait::async_trait]
impl paseo_core::auth::AgentTokenAuthority for HolderTokens {
    async fn verify(&self, token: &str) -> anyhow::Result<Option<(String, paseo_core::Caller)>> {
        self.0
            .controller()
            .await
            .map_err(anyhow::Error::from)?
            .verify_token(token)
            .await
    }

    async fn is_active(&self, token_id: &str) -> anyhow::Result<bool> {
        self.0
            .controller()
            .await
            .map_err(anyhow::Error::from)?
            .token_active(token_id)
            .await
    }
}

impl Front {
    pub async fn connect(home: &Path, marker: &Path) -> anyhow::Result<Self> {
        let (home, store) = marked_store(home, marker)?;
        let mut controller = Controller::connect_to_store(&home, &store)
            .await
            .context("attach to marked agent holder")?;
        let methods = controller
            .methods()
            .await
            .context("read the agent holder's methods")?;
        Ok(Self {
            controller: Mutex::new(Some(controller)),
            pid: crate::holder_owner::recorded_pid(&home),
            methods,
        })
    }

    pub async fn serve_host(&self, ctx: &paseo_core::Ctx) -> anyhow::Result<()> {
        self.controller().await?.serve_host(ctx).await
    }

    pub async fn disconnect(&self) {
        self.controller.lock().await.take();
    }

    async fn controller(&self) -> ApiResult<MappedMutexGuard<'_, Controller>> {
        MutexGuard::try_map(self.controller.lock().await, Option::as_mut)
            .map_err(|_| ApiError::unavailable("agent holder is disconnected"))
    }

    pub(crate) async fn busy_agents(
        ctx: &paseo_core::Ctx,
        caller: &paseo_core::Caller,
    ) -> ApiResult<Vec<Agent>> {
        let front = ctx
            .services
            .get::<Self>()
            .ok_or_else(|| ApiError::unavailable("agent holder is disconnected"))?;
        let mut agents = front
            .controller()
            .await?
            .busy_agents()
            .await
            .map_err(holder_error)?;
        ctx.retain_in_scope(caller, &mut agents, |a| &a.workspace_id)
            .await;
        Ok(agents)
    }

    async fn open_get(&self, id: &str) -> ApiResult<Agent> {
        self.controller().await?.get(id).await.map_err(holder_error)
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
            MethodOpts::agent("List agents in the holder").permission(Permission::WorkspaceRead),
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
            MethodOpts::agent("Read an agent in the holder").permission(Permission::WorkspaceRead),
            move |_req, p: IdParams| {
                let holder = holder.clone();
                async move { holder.open_get(&p.id).await }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.permissions",
            MethodOpts::agent(
                "Permission requests waiting for an answer, oldest first: of one agent, or of all",
            )
            .permission(Permission::WorkspaceRead),
            move |req, p: OptIdParams| {
                let holder = holder.clone();
                async move {
                    let Some(id) = p.id else {
                        return holder
                            .forward(
                                "agent.permissions".into(),
                                serde_json::json!({}),
                                req.caller,
                            )
                            .await;
                    };
                    holder.open_get(&id).await?;
                    let pending = holder
                        .controller()
                        .await?
                        .permissions(&id)
                        .await
                        .map_err(holder_error)?;
                    serde_json::to_value(pending).map_err(paseo_core::internal)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.queue",
            MethodOpts::agent("Read an agent's prompt queue from the holder")
                .permission(Permission::WorkspaceRead),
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
            MethodOpts::agent(
                "Answer a permission request with one of its options (agents: only with the user's grant)",
            ).permission(Permission::WorkspaceWrite)
            .mcp(),
            move |req, p: RespondParams| {
                let holder = holder.clone();
                async move {
                    holder.open_get(&p.id).await?;
                    paseo_core::grants::check_answer(&req.ctx, &req.caller, &p.id, &p.request_id).await?;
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
            "agent.create",
            MethodOpts::agent("Create an agent in a workspace, optionally sending a first prompt").permission(Permission::WorkspaceWrite)
                .mcp(),
            move |req, mut p: Value| {
                let holder = holder.clone();
                async move {
                    let params = p
                        .as_object_mut()
                        .ok_or_else(|| ApiError::bad_request("expected agent.create parameters"))?;
                    let requested = serde_json::from_value(
                        params.remove("workspace_id").unwrap_or(Value::Null),
                    )
                    .map_err(|_| ApiError::bad_request("expected a workspace ID"))?;
                    let workspace = authorize_create(&req.ctx, &req.caller, requested).await?;
                    params.insert("workspace_id".into(), Value::String(workspace));
                    if params.contains_key("seed")
                        || matches!(&req.caller, paseo_core::Caller::Agent { host, .. } if host != &req.ctx.host_id)
                    {
                        let created = holder.forward("agent.create".into(), p, req.caller).await?;
                        return serde_json::from_value::<Agent>(created).map_err(paseo_core::internal);
                    }
                    holder
                        .controller()
                        .await?
                        .create(p, &req.caller)
                        .await
                        .map_err(holder_error)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.prompt",
            MethodOpts::agent("Send a prompt; queued while a turn runs")
                .permission(Permission::WorkspaceWrite)
                .mcp(),
            move |req, p: PromptParams| {
                let holder = holder.clone();
                async move {
                    if p.text.trim().is_empty() && p.images.is_empty() {
                        return Err(ApiError::bad_request("empty prompt"));
                    }
                    holder.open_get(&p.id).await?;
                    holder
                        .controller()
                        .await?
                        .prompt(&p.id, p.text, p.images, p.op, &req.caller)
                        .await
                        .map_err(holder_error)
                }
            },
        );
        let holder = self.clone();
        reg.method(
            "agent.queue_prompt",
            MethodOpts::internal(
                "Queue a prompt for an agent in the holder as `sender`; never interrupts \
                 (schedules and heartbeats)",
            ),
            move |_req, p: QueuePromptParams| {
                let holder = holder.clone();
                async move {
                    let prompt = holder
                        .controller()
                        .await?
                        .queue_prompt(&p.id, p.text, &p.sender, p.op)
                        .await
                        .map_err(holder_error)?;
                    Ok::<_, ApiError>(serde_json::json!({ "prompt": prompt }))
                }
            },
        );
        for prefix in ["agent.", "provider.", "profiles."] {
            reg.fence(prefix, FENCED);
        }
        self.register_forwarded(reg);
    }
}
