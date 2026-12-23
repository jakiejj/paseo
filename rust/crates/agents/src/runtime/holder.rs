//! Private Unix connection to an existing agent runtime owner.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod call;
mod host;
mod routing;
pub(super) use host::HostChannel;
pub(super) use routing::RouteChannel;

use anyhow::{Context, ensure};
use paseo_core::origin::{self, MessageOrigin};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, fsutil, ids};
use paseo_protocol::types::{Agent, TimelineItem};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{Agents, QueuedPrompt};
pub use super::{Image, PendingPermission, RespondParams};
use crate::PromptResult;
pub use call::{CallClient, LeaseExpired, RemoteMethod};

mod progress;
pub use progress::{Patience, Progress, Seen, patiently};

mod stop;
pub use stop::{MAX_STOP_WAIT_SECS, StopReply, stop_store, wait_for_provider_exit};

/// Under the home: the holder's socket and private endpoint record.
pub const DIRECTORY: &str = "agent-holder";
/// Under the home: held exclusively, with the holder's pid in it, for as long
/// as a holder owns the store ([`OwnerLock`]).
pub const OWNER_LOCK: &str = "agent-runtime/owner.lock";
/// In [`DIRECTORY`]: the endpoint record and the socket.
pub const RECORD: &str = "endpoint.json";
pub const SOCKET: &str = "s";
/// Bump it whenever a daemon of this build cannot run beside a holder of
/// the previous one: a changed message, or a method or topic the daemon now
/// needs the holder to serve ([`paseo_core::agent_api::METHODS`] and
/// [`paseo_core::agent_api::TOPICS`], pinned by a test below). An upgrade then
/// replaces the running holder; without the bump the candidate attaches to
/// the old holder and exits at startup.
///
/// 10: the holder serves `provider.plugins.reload` and reads the plugin
/// settings from the daemon's database.
/// 11: the daemon serves the provider profiles and needs `provider.list`
/// from the holder; the holder reads a profile from the daemon's database.
/// 12: no interface change; replaces the holders that hand agents port 0 for
/// MCP after a bump, kill a turn the adapter starts on its own, and cannot be
/// probed on macOS.
/// 13: the holder serves `agent.session.reload`.
/// 14: the holder records the account that started an agent, declares a
/// permission for every method, and serves `agent.account.changed`. A daemon
/// never runs beside an older holder, whose agents would act for the owner
/// whoever started them.
/// 15: the daemon retries `agent.queue_prompt` with an operation key. Older
/// holders ignore the key and could deliver the same watch update twice.
pub const PROTOCOL: u32 = 15;

/// The holder protocol this process speaks: [`PROTOCOL`], or, in a
/// `holder-fault` build, `PASEO_HOLDER_FAULT_PROTOCOL`, so a test can deploy
/// a candidate that looks like a protocol bump.
pub fn protocol() -> u32 {
    #[cfg(feature = "holder-fault")]
    {
        static FAULT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *FAULT.get_or_init(|| {
            std::env::var("PASEO_HOLDER_FAULT_PROTOCOL")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(PROTOCOL)
        })
    }
    #[cfg(not(feature = "holder-fault"))]
    PROTOCOL
}
/// The holder's code id, as the process that runs the holder knows it
/// (`paseo_daemon::HOLDER_CODE`). Put it in the runtime's services before
/// binding the [`Listener`].
pub struct Code(pub &'static str);

/// The build a holder reports in its acks: an upgrade replaces an idle
/// holder whose build differs from the candidate's (a holder refresh),
/// without a protocol bump. `code` is the holder's code id, so a deploy that
/// changes no holder code keeps the holder; without one (a holder the daemon
/// did not start, as in tests) the version label (`<stamp>-<revision>`).
/// `holder-fault` builds take it from `$PASEO_HOLDER_FAULT_BUILD`.
pub fn build(code: Option<&str>) -> String {
    #[cfg(feature = "holder-fault")]
    if let Ok(b) = std::env::var("PASEO_HOLDER_FAULT_BUILD") {
        return b;
    }
    code.map_or_else(paseo_protocol::build_label, str::to_owned)
}

fn build_of(agents: &Agents) -> String {
    build(agents.ctx.services.get::<Code>().map(|c| c.0))
}
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HELLO: usize = 8 * 1024;
/// After authentication: a prompt carries its images, as on the client socket.
const MAX_REQUEST: usize = 64 << 20;
const MAX_RESPONSE: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Hello {
    protocol: u32,
    secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store: Option<PathBuf>,
    /// Authenticate and get the ack without taking the controller lease.
    /// A holder older than protocol 5 rejects the hello's protocol first, so
    /// a probe never fences its controller.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    probe: bool,
    /// A stop request is passive, including when sent to an older listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_wait_secs: Option<u64>,
    /// Who asks for the lease: random per controller, kept across its
    /// reattaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    controller: Option<String>,
    /// Reattach after losing the connection: take the lease only while this
    /// `controller` still holds it, so a reattach never takes it from
    /// another controller.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    resume: bool,
    /// Open a call socket ([`CallClient`]) under this controller lease
    /// instead of taking the lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call_lease: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct HelloAck {
    protocol: u32,
    /// The controller lease this holder generation granted last; each
    /// granted controller hello adds one. A probe changes nothing.
    #[serde(default)]
    lease: u64,
    /// Why a resume hello was refused; no lease changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_supported: bool,
    #[serde(default)]
    host_calls: bool,
    #[serde(default)]
    routing: bool,
    /// The holder's [`build`]; holders before it send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    List {
        workspace_id: Option<String>,
        archived: Option<bool>,
        /// A stop preview includes running adapters' background work. Older
        /// holders ignore this flag and reply with their ordinary list.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        for_stop: bool,
    },
    Get {
        id: String,
    },
    Permissions {
        id: String,
    },
    Queue {
        id: String,
    },
    Respond {
        params: RespondParams,
        actor: String,
    },
    /// `agent.prompt` after the daemon's workspace scope check. The runtime
    /// checks lineage, attributes the caller and applies `op` once.
    Prompt {
        id: String,
        text: String,
        images: Vec<Image>,
        /// `agent.prompt`'s `op`; `op` itself tags the request.
        op_key: Option<String>,
        caller: Caller,
        /// Who sent it ([`paseo_core::origin`]); a holder of the same protocol that predates
        /// it ignores the field, and its user message records an unknown sender.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,
    },
    /// An agent token the runtime issued at launch, presented to the
    /// daemon (its MCP endpoint): `(token id, caller)` when it is live.
    VerifyToken {
        token: String,
    },
    /// Whether the token with this id is still live.
    TokenActive {
        id: String,
    },
    /// `agent.queue_prompt` (internal: schedules, heartbeats): queue as
    /// `sender`, never interrupting.
    QueuePrompt {
        id: String,
        text: String,
        sender: String,
        /// Who sent it ([`paseo_core::origin`]); a holder of the same protocol that predates
        /// it ignores the field, and its user message records an unknown sender.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,

        /// Idempotency key; a holder that predates it ignores the field and
        /// queues a retry again.
        #[serde(rename = "op_key", default, skip_serializing_if = "Option::is_none")]
        op: Option<String>,
    },
    /// `agent.create`'s parameters after the daemon's workspace check
    /// ([`authorize_create`]).
    Create {
        params: serde_json::Value,
        caller: Caller,
        /// Who sent it ([`paseo_core::origin`]); a holder of the same protocol that predates
        /// it ignores the field, and its user message records an unknown sender.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,
    },
    /// The agent methods and topics the holder serves, for the daemon to
    /// forward ([`CallClient`]).
    Methods,
}

impl Request {
    fn kind(&self) -> &'static str {
        match self {
            Self::List { .. } => "agent.list",
            Self::Get { .. } => "agent.get",
            Self::Permissions { .. } => "agent.permissions",
            Self::Queue { .. } => "agent.queue",
            Self::Respond { .. } => "agent.permission.respond",
            Self::Prompt { .. } => "agent.prompt",
            Self::QueuePrompt { .. } => "agent.queue_prompt",
            Self::VerifyToken { .. } => "auth.verify",
            Self::TokenActive { .. } => "auth.active",
            Self::Create { .. } => "agent.create",
            Self::Methods => "holder.methods",
        }
    }

    /// Safe to send again after a lost reply: a read, or a prompt or
    /// create whose `op` the holder applies once.
    fn idempotent(&self) -> bool {
        match self {
            Self::List { .. }
            | Self::Get { .. }
            | Self::Permissions { .. }
            | Self::Queue { .. }
            | Self::Methods
            | Self::VerifyToken { .. }
            | Self::TokenActive { .. } => true,
            Self::Prompt { op_key, .. } => op_key.is_some(),
            Self::Create { params, .. } => params.get("op").is_some_and(|op| op.is_string()),
            Self::QueuePrompt { op, .. } => op.is_some(),
            Self::Respond { .. } => false,
        }
    }

    /// The fault-injection label: the method, and `:<op>` when it has one.
    fn label(&self) -> String {
        let op = match self {
            Self::Prompt { op_key, .. } => op_key.clone(),
            Self::QueuePrompt { op, .. } => op.clone(),
            Self::Create { params, .. } => params
                .get("op")
                .and_then(|op| op.as_str())
                .map(str::to_owned),
            _ => None,
        };
        match op {
            Some(op) => format!("{}:{op}", self.kind()),
            None => self.kind().to_owned(),
        }
    }
}

/// Test faults for the holder fixture; always empty without the
/// `holder-fault` feature. `PASEO_HOLDER_FAULT_DROP_REPLY` lists request labels
/// ([`Request::label`]), comma-separated: the next request with each label
/// is applied and its reply dropped with the connection, once.
#[derive(Clone, Default)]
struct Faults(Arc<std::sync::Mutex<Vec<String>>>);

impl Faults {
    fn from_env() -> Self {
        #[cfg(not(feature = "holder-fault"))]
        let labels = String::new();
        #[cfg(feature = "holder-fault")]
        let labels = std::env::var("PASEO_HOLDER_FAULT_DROP_REPLY").unwrap_or_default();
        Self(Arc::new(std::sync::Mutex::new(
            labels
                .split(',')
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        )))
    }

    fn armed(&self) -> bool {
        !self.0.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    fn drop_reply(&self, label: &str) -> bool {
        let mut labels = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let found = labels.iter().position(|l| l == label);
        found.map(|i| labels.remove(i)).is_some()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StopPreview {
    Current { busy: Vec<Agent> },
    Legacy(Vec<Agent>),
}

impl StopPreview {
    fn into_busy(self) -> Vec<Agent> {
        use paseo_protocol::types::AgentStatus;
        match self {
            StopPreview::Current { busy } => busy,
            StopPreview::Legacy(agents) => agents
                .into_iter()
                .filter(|a| {
                    a.background_tasks > 0
                        || matches!(
                            a.status,
                            AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
                        )
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    StopPreview(ApiResult<StopPreview>),
    Agents(ApiResult<Vec<Agent>>),
    Agent(ApiResult<Agent>),
    Permissions(ApiResult<Vec<PendingPermission>>),
    Queue(ApiResult<Vec<QueuedPrompt>>),
    Answered(ApiResult<TimelineItem>),
    Prompted(ApiResult<PromptResult>),
    Methods(ApiResult<Vec<RemoteMethod>>),
    Queued(ApiResult<String>),
    Token(ApiResult<Option<(String, Caller)>>),
    Active(ApiResult<bool>),
}

struct EndpointDirectory {
    path: PathBuf,
    remove_on_drop: bool,
}

impl Drop for EndpointDirectory {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = fs::remove_file(self.path.join(RECORD));
            let _ = fs::remove_file(self.path.join(SOCKET));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

/// The store's exclusive owner lock ([`OWNER_LOCK`]), held until dropped.
/// The kernel releases it when the holder exits however it exits, so a lock
/// this process takes proves that no live holder owns the home.
pub struct OwnerLock {
    _file: fs::File,
    home: PathBuf,
}

impl OwnerLock {
    /// Take `home`'s owner lock without waiting and record this pid in it.
    /// Fails while another process holds it.
    pub fn claim(home: &Path) -> anyhow::Result<Self> {
        use std::io::Write as _;
        let path = home.join(OWNER_LOCK);
        let mut file = fsutil::private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()
            .map_err(|e| anyhow::anyhow!("another agent holder owns {}: {e}", path.display()))?;
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        file.sync_all()?;
        Ok(Self {
            _file: file,
            home: home.canonicalize()?,
        })
    }
}

/// Remove the endpoint a holder left behind when it died without a clean
/// stop. Only the owner lock's holder may call this: no live holder can be
/// serving there. Removes only the record and the socket; with anything else
/// in the directory nothing is removed and the start stays fenced.
fn clear_dead_endpoint(home: &Path, _owner: &OwnerLock) -> anyhow::Result<()> {
    let path = home.join(DIRECTORY);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_dir(),
        "{} is not an agent holder endpoint directory",
        path.display()
    );
    for entry in fs::read_dir(&path)? {
        let name = entry?.file_name();
        ensure!(
            name == RECORD || name == SOCKET,
            "{} holds {name:?}, which no agent holder writes; leaving it for an operator",
            path.display()
        );
    }
    for name in [RECORD, SOCKET] {
        match fs::remove_file(path.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    fs::remove_dir(&path).with_context(|| {
        format!(
            "clear the endpoint a dead agent holder left at {}",
            path.display()
        )
    })?;
    tracing::warn!(endpoint = %path.display(), "cleared the endpoint a dead agent holder left behind");
    Ok(())
}

pub struct Listener {
    listener: UnixListener,
    owner: u32,
    hello: Hello,
    agents: Arc<Agents>,
    directory: EndpointDirectory,
}

impl Listener {
    /// Publish the endpoint for the home that owns `agents`. An existing
    /// directory fences startup, including after an unclean holder exit.
    pub fn bind(agents: Arc<Agents>) -> anyhow::Result<Self> {
        Self::bind_endpoint(agents, None)
    }

    /// Bind a controller endpoint to the actual persistent runtime database.
    /// `owner` proves no live holder serves this home, so an endpoint left
    /// by one that died is cleared first ([`clear_dead_endpoint`]).
    pub fn bind_for_store(
        agents: Arc<Agents>,
        store: &Path,
        owner: &OwnerLock,
    ) -> anyhow::Result<Self> {
        let home = agents.ctx.config.home.canonicalize()?;
        ensure!(
            owner.home == home,
            "the owner lock is for {}, not {}",
            owner.home.display(),
            home.display()
        );
        let store = store.canonicalize()?;
        let database = agents.ctx.db.with(|conn| {
            Ok(conn.query_row("PRAGMA database_list", [], |row| row.get::<_, String>(2))?)
        })?;
        ensure!(
            !database.is_empty() && Path::new(&database).canonicalize()? == store,
            "agent holder runtime did not open the marked store"
        );
        clear_dead_endpoint(&home, owner)?;
        Self::bind_endpoint(agents, Some(store))
    }

    fn bind_endpoint(agents: Arc<Agents>, store: Option<PathBuf>) -> anyhow::Result<Self> {
        let home = &agents.ctx.config.home;
        let owner = fs::metadata(home)?.uid();
        let path = home.join(DIRECTORY);
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("claim agent holder endpoint at {}", path.display()))?;
        let directory = EndpointDirectory {
            path,
            remove_on_drop: true,
        };

        let socket = directory.path.join(SOCKET);
        let listener = UnixListener::bind(&socket)?;
        fsutil::restrict(&socket, 0o600)?;
        ensure!(
            fs::metadata(&socket)?.uid() == owner,
            "agent holder socket owner does not own the Paseo home"
        );
        let hello = Hello {
            protocol: protocol(),
            secret: ids::secret(32),
            store,
            probe: false,
            stop_wait_secs: None,
            controller: None,
            resume: false,
            call_lease: None,
        };
        fsutil::write_private(&directory.path.join(RECORD), &serde_json::to_vec(&hello)?)?;
        agents.ctx.services.put(Arc::new(HostChannel::default()));
        agents.ctx.services.put(Arc::new(RouteChannel::default()));
        Ok(Self {
            listener,
            owner,
            hello,
            agents,
            directory,
        })
    }

    pub async fn serve(self) -> anyhow::Result<()> {
        self.serve_inner(false).await.map(|_| ())
    }

    /// The owner finishes shutdown and then sends the stop reply.
    pub async fn serve_until_stop(&self) -> anyhow::Result<StopReply> {
        self.serve_inner(true)
            .await?
            .context("holder listener exited without a stop request")
    }

    /// Leave evidence of an unclean release to fence the next owner.
    pub fn retain_endpoint(&mut self) {
        self.directory.remove_on_drop = false;
    }

    async fn serve_inner(&self, allow_stop: bool) -> anyhow::Result<Option<StopReply>> {
        let mut controller = JoinSet::new();
        let mut calls = JoinSet::new();
        let mut stops = JoinSet::new();
        let admission = Arc::new(tokio::sync::RwLock::new(stop::Admission::Open));
        let mut lease = CancellationToken::new();
        let mut granted = 0u64;
        let mut holder_of_lease: Option<String> = None;
        let faults = Faults::from_env();
        loop {
            let (mut stream, _) = tokio::select! {
                biased;
                result = stops.join_next(), if !stops.is_empty() => {
                    if let Some(result) = result
                        && let Some(reply) = result?
                    {
                        return Ok(Some(reply));
                    }
                    continue;
                }
                _ = calls.join_next(), if !calls.is_empty() => continue,
                connection = self.listener.accept() => connection?,
            };
            if !matches!(stream.peer_cred(), Ok(peer) if peer.uid() == self.owner) {
                continue;
            }

            let hello =
                tokio::time::timeout(IO_TIMEOUT, read_frame::<Hello>(&mut stream, MAX_HELLO)).await;
            let Ok(Ok(hello)) = hello else { continue };
            if hello.protocol != protocol()
                || hello.store != self.hello.store
                || !bool::from(hello.secret.as_bytes().ct_eq(self.hello.secret.as_bytes()))
            {
                continue;
            }
            if let Some(call_lease) = hello.call_lease {
                let refused = if call_lease != granted
                    || hello.controller.is_none()
                    || hello.controller != holder_of_lease
                    || lease.is_cancelled()
                {
                    Some(call::LEASE_EXPIRED.to_owned())
                } else if calls.len() >= call::MAX_CALLS {
                    Some("agent holder has too many open calls".to_owned())
                } else {
                    None
                };
                let ack = HelloAck {
                    protocol: protocol(),
                    lease: granted,
                    refused,
                    stop_supported: false,
                    host_calls: true,
                    routing: true,
                    build: Some(build_of(&self.agents)),
                };
                if ack.refused.is_some() {
                    let _ = tokio::time::timeout(
                        IO_TIMEOUT,
                        write_frame(&mut stream, &ack, MAX_RESPONSE),
                    )
                    .await;
                } else {
                    calls.spawn(call::serve(
                        self.agents.clone(),
                        stream,
                        lease.clone(),
                        admission.clone(),
                        ack,
                    ));
                }
                continue;
            }
            let refused = (hello.resume
                && (hello.controller.is_none() || hello.controller != holder_of_lease))
                .then(|| format!("another controller took the lease (now {granted})"));
            if hello.probe || refused.is_some() {
                // Passive: the current controller keeps its lease.
                let ack = HelloAck {
                    protocol: protocol(),
                    lease: granted,
                    refused,
                    stop_supported: allow_stop,
                    host_calls: true,
                    routing: true,
                    build: Some(build_of(&self.agents)),
                };
                let written =
                    tokio::time::timeout(IO_TIMEOUT, write_frame(&mut stream, &ack, MAX_RESPONSE))
                        .await;
                if allow_stop
                    && matches!(written, Ok(Ok(())))
                    && let Some(wait_secs) = hello.stop_wait_secs
                {
                    stops.spawn(stop::serve(
                        self.agents.clone(),
                        stream,
                        admission.clone(),
                        wait_secs,
                    ));
                }
                continue;
            }

            // Wait for an in-flight request to finish before granting another lease.
            lease.cancel();
            let _ = controller.join_next().await;
            lease = CancellationToken::new();
            granted += 1;
            // A detached mutation may ask for host work before the new
            // daemon finishes attaching. Never offer it the previous socket.
            self.agents
                .ctx
                .services
                .put(Arc::new(HostChannel::new(granted)));
            self.agents
                .ctx
                .services
                .put(Arc::new(RouteChannel::new(granted)));
            holder_of_lease = hello.controller.clone();
            tracing::info!(
                lease = granted,
                resumed = hello.resume,
                "agent holder controller attached"
            );
            controller.spawn(serve_controller(
                self.agents.clone(),
                stream,
                lease.clone(),
                granted,
                faults.clone(),
                admission.clone(),
            ));
        }
    }
}

async fn serve_controller(
    agents: Arc<Agents>,
    mut stream: UnixStream,
    lease: CancellationToken,
    granted: u64,
    faults: Faults,
    admission: Arc<tokio::sync::RwLock<stop::Admission>>,
) -> anyhow::Result<()> {
    let _cancel_on_disconnect = lease.clone().drop_guard();
    let ack = HelloAck {
        protocol: protocol(),
        lease: granted,
        refused: None,
        stop_supported: false,
        host_calls: true,
        routing: true,
        build: Some(build_of(&agents)),
    };
    tokio::time::timeout(IO_TIMEOUT, write_frame(&mut stream, &ack, MAX_RESPONSE)).await??;
    loop {
        let request: Request = tokio::select! {
            biased;
            _ = lease.cancelled() => return Ok(()),
            request = read_frame(&mut stream, MAX_REQUEST) => request?,
        };
        let label = faults.armed().then(|| request.label());
        let result = match request {
            Request::List { for_stop: true, .. } => {
                Response::StopPreview(Ok(StopPreview::Current {
                    busy: stop::busy_agents(&agents).await,
                }))
            }
            Request::List {
                workspace_id,
                archived,
                for_stop: false,
            } => Response::Agents(agents.list(workspace_id, archived).await),
            Request::Get { id } => Response::Agent(agents.get(&id).await),
            Request::Permissions { id } => Response::Permissions(agents.permissions(&id).await),
            Request::Queue { id } => Response::Queue(agents.queue(&id).await),
            Request::Respond { params, actor } => {
                let stopping = *admission.read().await == stop::Admission::Stopping;
                Response::Answered(if stopping {
                    Err(stop::admission_closed())
                } else {
                    agents
                        .respond(
                            &params.id,
                            &params.request_id,
                            &params.option_id,
                            params.answers.as_ref(),
                            &actor,
                        )
                        .await
                })
            }
            Request::Prompt {
                id,
                text,
                images,
                op_key,
                caller,
                origin,
            } => Response::Prompted(match *admission.read().await {
                stop::Admission::Open => {
                    let prompt = crate::api::prompt_as(
                        &agents.ctx,
                        &agents,
                        &caller,
                        &id,
                        text,
                        images,
                        op_key,
                    );
                    origin::scope(origin, prompt).await
                }
                _ => Err(stop::admission_closed()),
            }),
            // Only agent tokens: the holder issues no other kind.
            Request::VerifyToken { token } => {
                Response::Token(match agents.ctx.auth.verify_id(&token).await {
                    Ok(Some((id, caller @ Caller::Agent { .. }))) => Ok(Some((id, caller))),
                    Ok(_) => Ok(None),
                    Err(e) => Err(paseo_core::internal(e)),
                })
            }
            Request::TokenActive { id } => Response::Active(
                agents
                    .ctx
                    .auth
                    .is_active(&id)
                    .await
                    .map_err(paseo_core::internal),
            ),
            Request::QueuePrompt {
                id,
                text,
                sender,
                origin,
                op,
            } => Response::Queued(match *admission.read().await {
                stop::Admission::Open => {
                    origin::scope(
                        origin,
                        agents.queue_prompt(&id, text, &sender, op.as_deref()),
                    )
                    .await
                }
                _ => Err(stop::admission_closed()),
            }),
            Request::Methods => Response::Methods(Ok(call::methods(&agents.ctx))),
            Request::Create {
                params,
                caller,
                origin,
            } => Response::Agent(match *admission.read().await {
                stop::Admission::Open => match serde_json::from_value(params) {
                    Ok(params) => {
                        let create = crate::api::create_as(&agents.ctx, &agents, &caller, params);
                        origin::scope(origin, create).await
                    }
                    Err(e) => Err(ApiError::bad_request(format!("agent.create: {e}"))),
                },
                _ => Err(stop::admission_closed()),
            }),
        };
        if let Some(label) = label
            && faults.drop_reply(&label)
        {
            tracing::warn!(request = %label, "fault injection: applied, reply dropped");
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = lease.cancelled() => return Ok(()),
            written = tokio::time::timeout(
                IO_TIMEOUT, write_frame(&mut stream, &result, MAX_RESPONSE)
            ) => written??,
        }
    }
}

/// A daemon's connection to one holder generation.
///
/// After socket I/O loss it reattaches on the next request, but only to the
/// generation it first authenticated with (the endpoint secret), served by
/// the same running process, and only while no other controller took the
/// lease since ([`Hello::resume`]). It never starts or adopts a holder. Any
/// other finding fences it for good: the daemon has to attach again from the
/// start, with its checks.
///
/// After a loss, idempotent requests (reads, and a prompt or create with an
/// `op`) are sent once more; the holder applies an `op` once. Others report
/// that their outcome is unknown instead of being sent again.
pub struct Controller {
    stream: Option<UnixStream>,
    link: Link,
    host_calls: bool,
    routing: bool,
    host: Option<Ctx>,
}

struct Link {
    /// This controller's id in its hellos ([`Hello::controller`]).
    id: String,
    home: PathBuf,
    store: Option<PathBuf>,
    secret: String,
    /// The holder process, and its start time and command line.
    pid: Option<u32>,
    identity: Option<(String, String)>,
    lease: u64,
    fenced: Option<String>,
}

/// What a passive probe saw.
pub struct Probe {
    pub protocol: u32,
    /// The process that answered, when the platform reports it.
    pub pid: Option<u32>,
    /// The holder's last granted controller lease.
    pub lease: u64,
    /// The holder's [`build`]; `None` from a holder that does not say.
    pub build: Option<String>,
}

enum Lost {
    /// Worth another try on a later request.
    Transient(anyhow::Error),
    /// Never reattach: the holder is gone, replaced or controlled by another.
    Fenced(String),
}

impl Controller {
    pub async fn connect(home: &Path) -> anyhow::Result<Self> {
        Self::attach(home, None).await
    }

    pub async fn connect_to_store(home: &Path, store: &Path) -> anyhow::Result<Self> {
        Self::attach(home, Some(store)).await
    }

    /// Check that the holder for `store` is running, authenticates this
    /// build and speaks its protocol, without taking the controller lease.
    pub async fn probe_store(home: &Path, store: &Path) -> anyhow::Result<u32> {
        Ok(Self::probe(home, store).await?.protocol)
    }

    /// [`Self::probe_store`], with what the probe saw.
    pub async fn probe(home: &Path, store: &Path) -> anyhow::Result<Probe> {
        let mut record = read_record(home, Some(store))?;
        record.probe = true;
        let (_, ack, pid) = say_hello(home, &record).await?;
        Ok(Probe {
            protocol: ack.protocol,
            pid,
            lease: ack.lease,
            build: ack.build,
        })
    }

    async fn attach(home: &Path, store: Option<&Path>) -> anyhow::Result<Self> {
        let id = ids::secret(16);
        let mut record = read_record(home, store)?;
        record.controller = Some(id.clone());
        let (stream, ack, pid) = say_hello(home, &record).await?;
        Ok(Self {
            stream: Some(stream),
            host_calls: ack.host_calls,
            routing: ack.routing,
            host: None,
            link: Link {
                id,
                home: home.to_path_buf(),
                store: store.map(Path::to_path_buf),
                secret: record.secret,
                pid,
                identity: pid.and_then(paseo_provider::procs::identity),
                lease: ack.lease,
                fenced: None,
            },
        })
    }

    /// The controller lease this connection holds.
    pub fn lease(&self) -> u64 {
        self.link.lease
    }

    /// Why this connection will not reattach, once it is fenced.
    pub fn fenced(&self) -> Option<&str> {
        self.link.fenced.as_deref()
    }

    pub async fn list(
        &mut self,
        workspace_id: Option<String>,
        archived: Option<bool>,
    ) -> anyhow::Result<Vec<Agent>> {
        self.exchange(Request::List {
            workspace_id,
            archived,
            for_stop: false,
        })
        .await
    }

    /// An advisory snapshot for the upgrade wait and restart confirmation.
    /// The holder checks again with admission closed during the actual stop.
    pub async fn busy_agents(&mut self) -> anyhow::Result<Vec<Agent>> {
        let preview: StopPreview = self
            .exchange(Request::List {
                workspace_id: None,
                archived: Some(false),
                for_stop: true,
            })
            .await?;
        Ok(preview.into_busy())
    }

    pub async fn get(&mut self, id: &str) -> anyhow::Result<Agent> {
        self.exchange(Request::Get { id: id.into() }).await
    }

    pub async fn permissions(&mut self, id: &str) -> anyhow::Result<Vec<PendingPermission>> {
        self.exchange(Request::Permissions { id: id.into() }).await
    }

    pub async fn queue(&mut self, id: &str) -> anyhow::Result<Vec<QueuedPrompt>> {
        self.exchange(Request::Queue { id: id.into() }).await
    }

    /// Not sent again after a loss: a second answer would fail or answer a
    /// later request.
    pub async fn respond(
        &mut self,
        params: RespondParams,
        actor: &str,
    ) -> anyhow::Result<TimelineItem> {
        self.exchange(Request::Respond {
            params,
            actor: actor.into(),
        })
        .await
    }

    /// Forward `agent.prompt` for `caller`. A retry with the same `op` returns the stored result.
    pub async fn prompt(
        &mut self,
        id: &str,
        text: String,
        images: Vec<Image>,
        op: Option<String>,
        caller: &Caller,
    ) -> anyhow::Result<PromptResult> {
        self.exchange(Request::Prompt {
            id: id.into(),
            text,
            images,
            op_key: op,
            caller: caller.clone(),
            origin: origin::current(),
        })
        .await
    }

    /// Verify an agent token this holder issued ([`Request::VerifyToken`]).
    pub async fn verify_token(&mut self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        self.exchange(Request::VerifyToken {
            token: token.into(),
        })
        .await
    }

    /// Whether the agent token with this id is live.
    pub async fn token_active(&mut self, id: &str) -> anyhow::Result<bool> {
        self.exchange(Request::TokenActive { id: id.into() }).await
    }

    /// Forward `agent.queue_prompt`; returns the queued prompt's id. Sent
    /// again after a loss only with an `op`.
    pub async fn queue_prompt(
        &mut self,
        id: &str,
        text: String,
        sender: &str,
        op: Option<String>,
    ) -> anyhow::Result<String> {
        self.exchange(Request::QueuePrompt {
            id: id.into(),
            text,
            sender: sender.into(),
            origin: origin::current(),
            op,
        })
        .await
    }

    /// Forward `agent.create` for `caller`, whose workspace the daemon
    /// authorized with [`authorize_create`].
    pub async fn create(
        &mut self,
        params: serde_json::Value,
        caller: &Caller,
    ) -> anyhow::Result<Agent> {
        self.exchange(Request::Create {
            params,
            caller: caller.clone(),
            origin: origin::current(),
        })
        .await
    }

    /// The agent methods and topics the holder serves.
    pub async fn methods(&mut self) -> anyhow::Result<Vec<RemoteMethod>> {
        self.exchange(Request::Methods).await
    }

    /// A client for calls and subscriptions on their own sockets, under
    /// this controller's current lease. With `renew`, reattach first: the
    /// holder refused the last one because it dropped this lease
    /// ([`LeaseExpired`]) after losing the controller socket.
    pub async fn call_client(&mut self, renew: bool) -> anyhow::Result<CallClient> {
        if renew {
            self.stream = None;
        }
        if self.stream.is_none() {
            self.reattach().await?;
        }
        Ok(CallClient::new(&self.link))
    }

    async fn exchange<T: DeserializeOwned>(&mut self, request: Request) -> anyhow::Result<T> {
        let kind = request.kind();
        let mut lost_once = false;
        loop {
            if self.stream.is_none() {
                let again = if lost_once { " again" } else { "" };
                self.reattach()
                    .await
                    .with_context(|| format!("{kind} was not sent{again}"))?;
            }
            let mut stream = self
                .stream
                .take()
                .context("agent holder connection closed")?;
            // As long as the holder runs and makes progress: a loaded host
            // stalls it for minutes, and a fixed deadline would cut a request
            // it is still applying.
            let exchanged = patiently("the agent holder", self.link.pid, Patience::HOLDER, async {
                write_frame(&mut stream, &request, MAX_REQUEST).await?;
                read_frame::<ApiResult<T>>(&mut stream, MAX_RESPONSE).await
            })
            .await;
            let error = match exchanged {
                Ok(Ok(result)) => {
                    self.stream = Some(stream);
                    return Ok(result?);
                }
                Ok(Err(e)) => anyhow::Error::from(e),
                Err(e) => e,
            };
            // Dropped, so a later read never takes the reply to this request.
            drop(stream);
            if !request.idempotent() {
                anyhow::bail!(
                    "the agent holder connection was lost before the reply to {kind} \
                     ({error:#}); it may have been applied, so it was not sent again: \
                     check the agent before retrying"
                );
            }
            if lost_once {
                return Err(error.context(format!(
                    "the agent holder connection was lost twice during {kind}"
                )));
            }
            lost_once = true;
            tracing::warn!(
                request = kind,
                "agent holder connection lost ({error:#}); reattaching to send it again"
            );
        }
    }

    async fn reattach(&mut self) -> anyhow::Result<()> {
        if let Some(why) = &self.link.fenced {
            anyhow::bail!("{}", fenced_message(why));
        }
        match self.resume().await {
            Ok(()) => Ok(()),
            Err(Lost::Transient(e)) => Err(e.context("reattach to the agent holder")),
            Err(Lost::Fenced(why)) => {
                tracing::warn!("agent holder link fenced: {why}");
                let message = fenced_message(&why);
                self.link.fenced = Some(why);
                anyhow::bail!("{message}")
            }
        }
    }

    async fn resume(&mut self) -> Result<(), Lost> {
        let link = &self.link;
        if !link.home.join(DIRECTORY).join(RECORD).exists() {
            return Err(Lost::Fenced(
                "its endpoint is gone: the holder stopped".into(),
            ));
        }
        let mut record = read_record(&link.home, link.store.as_deref())
            .map_err(|e| Lost::Fenced(format!("its endpoint is not valid: {e:#}")))?;
        if !bool::from(record.secret.as_bytes().ct_eq(link.secret.as_bytes())) {
            return Err(Lost::Fenced(
                "its endpoint belongs to a new holder generation".into(),
            ));
        }
        if let Some(pid) = link.pid
            && link.identity.is_some()
            && paseo_provider::procs::identity(pid) != link.identity
        {
            return Err(Lost::Fenced(format!(
                "holder pid {pid} is no longer running"
            )));
        }
        record.controller = Some(link.id.clone());
        record.resume = true;
        let (stream, ack, peer) = say_hello(&link.home, &record)
            .await
            .map_err(Lost::Transient)?;
        if let Some(refused) = ack.refused {
            return Err(Lost::Fenced(refused));
        }
        if link.pid.is_some() && peer != link.pid {
            return Err(Lost::Fenced(format!(
                "pid {peer:?} answered, not holder pid {:?}",
                link.pid
            )));
        }
        tracing::info!(
            lease = ack.lease,
            previous = link.lease,
            "reattached to the agent holder"
        );
        self.link.lease = ack.lease;
        if let Some(ctx) = self.host.clone() {
            self.serve_host(&ctx).await.map_err(Lost::Transient)?;
        }
        self.stream = Some(stream);
        Ok(())
    }
}

fn fenced_message(why: &str) -> String {
    format!(
        "the agent holder link is fenced ({why}); restart the daemon to attach again \
         (it never starts or adopts another holder by itself)"
    )
}

/// The daemon's half of `agent.create`: may `caller` start an agent in
/// `workspace_id`. The same rule the in-process handler applies.
pub async fn authorize_create(
    ctx: &Ctx,
    caller: &Caller,
    workspace_id: Option<String>,
) -> ApiResult<String> {
    crate::api::check_child_workspace(ctx, caller, workspace_id).await
}

/// The holder's endpoint record for `store`, checked; see [`Hello`].
fn read_record(home: &Path, store: Option<&Path>) -> anyhow::Result<Hello> {
    let record = home.join(DIRECTORY).join(RECORD);
    let owner = fs::metadata(home)?.uid();
    let metadata = fs::symlink_metadata(&record)?;
    ensure!(
        metadata.is_file() && metadata.uid() == owner && metadata.mode() & 0o077 == 0,
        "agent holder endpoint is not a private file owned by the Paseo home owner"
    );
    let hello: Hello = serde_json::from_slice(&fs::read(record)?)?;
    // The holder records the resolved path; the home may be reached through a symlink.
    let store = store.map(|s| s.canonicalize().unwrap_or_else(|_| s.to_path_buf()));
    ensure!(
        hello.store == store,
        "agent holder endpoint does not own the marked store"
    );
    ensure!(
        hello.protocol == protocol(),
        "incompatible agent holder protocol {}",
        hello.protocol
    );
    Ok(hello)
}

/// Authenticate with `hello` (see [`Hello::probe`], [`Hello::resume`]).
/// Also returns the holder's pid, read before the exchange: the holder
/// closes a probe or a refused connection after its ack, and on macOS a
/// socket whose peer closed has no peer credentials (`ENOTCONN`).
async fn say_hello(
    home: &Path,
    hello: &Hello,
) -> anyhow::Result<(UnixStream, HelloAck, Option<u32>)> {
    let owner = fs::metadata(home)?.uid();
    let socket = home.join(DIRECTORY).join(SOCKET);
    let mut stream = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(socket)).await??;
    ensure!(
        stream.peer_cred()?.uid() == owner,
        "agent holder peer does not own the endpoint"
    );
    // The holder reads hellos one at a time; on a loaded host it may take
    // minutes. Wait while it runs and makes progress.
    let peer = peer_pid(&stream)?;
    let ack = patiently("the agent holder's hello", peer, Patience::HOLDER, async {
        write_frame(&mut stream, hello, MAX_HELLO).await?;
        let ack: HelloAck = read_frame(&mut stream, MAX_RESPONSE).await?;
        ensure!(
            ack.protocol == protocol(),
            "incompatible agent holder protocol"
        );
        anyhow::Ok(ack)
    })
    .await??;
    Ok((stream, ack, peer))
}

fn peer_pid(stream: &UnixStream) -> anyhow::Result<Option<u32>> {
    Ok(stream
        .peer_cred()?
        .pid()
        .and_then(|pid| u32::try_from(pid).ok()))
}

async fn read_frame<T: DeserializeOwned>(
    stream: &mut (impl AsyncReadExt + Unpin),
    limit: usize,
) -> io::Result<T> {
    let length = stream.read_u32().await? as usize;
    if length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent holder frame too large",
        ));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

async fn write_frame<T: Serialize>(
    stream: &mut (impl AsyncWriteExt + Unpin),
    frame: &T,
    limit: usize,
) -> io::Result<()> {
    let payload = serde_json::to_vec(frame).map_err(io::Error::other)?;
    if payload.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent holder frame too large",
        ));
    }
    stream.write_u32(payload.len() as u32).await?;
    stream.write_all(&payload).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_preview_accepts_a_previous_holders_list() {
        let agent = |id: &str, status: &str, tasks: u32| {
            serde_json::json!({
                "id": id, "provider": "claude", "workspace_id": "w", "title": id,
                "status": status, "background_tasks": tasks, "archived": false,
                "created_at": 0, "updated_at": 0
            })
        };
        let preview: StopPreview = serde_json::from_value(serde_json::json!([
            agent("ready", "idle", 0),
            agent("shell", "idle", 1),
            agent("turn", "running", 0),
            agent("approval", "blocked", 0),
        ]))
        .unwrap();
        let ids: Vec<_> = preview.into_busy().into_iter().map(|a| a.id).collect();
        assert_eq!(ids, ["shell", "turn", "approval"]);
        let request: Request = serde_json::from_value(serde_json::json!({"op": "list"})).unwrap();
        assert!(matches!(
            request,
            Request::List {
                for_stop: false,
                ..
            }
        ));
    }

    /// The daemon refuses to start unless whatever runs its agents serves
    /// every method and topic of the agent interface, and a daemon attaches to
    /// a running holder of its own protocol. A change to the interface
    /// therefore needs a [`PROTOCOL`] bump: update both together.
    #[test]
    fn the_agent_interface_changes_with_the_protocol() {
        let mut interface: Vec<&str> = paseo_core::agent_api::METHODS
            .iter()
            .chain(paseo_core::agent_api::TOPICS)
            .copied()
            .collect();
        interface.sort_unstable();
        assert_eq!(
            (PROTOCOL, interface),
            (
                15,
                vec![
                    "agent.account.changed",
                    "agent.archive",
                    "agent.archive_workspace",
                    "agent.create",
                    "agent.events",
                    "agent.get",
                    "agent.handoff",
                    "agent.list",
                    "agent.queue_prompt",
                    "agent.session.reload",
                    "agent.wait",
                    "provider.list",
                    "provider.plugins.reload",
                ]
            ),
            "the agent interface changed: bump holder::PROTOCOL with it"
        );
    }

    fn caller() -> Caller {
        Caller::client("test")
    }

    #[test]
    fn only_idempotent_requests_are_sent_again() {
        let prompt = |op: Option<&str>| Request::Prompt {
            id: "agt_1".into(),
            text: "hi".into(),
            images: Vec::new(),
            op_key: op.map(str::to_owned),
            caller: caller(),
            origin: None,
        };
        let create = |params| Request::Create {
            params,
            caller: caller(),
            origin: None,
        };
        for read in [
            Request::List {
                workspace_id: None,
                archived: None,
                for_stop: false,
            },
            Request::Get { id: "a".into() },
            Request::Permissions { id: "a".into() },
            Request::Queue { id: "a".into() },
        ] {
            assert!(read.idempotent(), "{}", read.kind());
        }
        assert!(prompt(Some("op-1")).idempotent());
        assert!(!prompt(None).idempotent());
        assert!(create(serde_json::json!({"op": "op-1"})).idempotent());
        assert!(!create(serde_json::json!({})).idempotent());
        assert!(!create(serde_json::json!({"op": 1})).idempotent());
        assert!(
            !Request::QueuePrompt {
                id: "a".into(),
                text: "t".into(),
                sender: "schedule:s".into(),
                origin: None,
                op: None,
            }
            .idempotent()
        );
        assert!(
            Request::QueuePrompt {
                id: "a".into(),
                text: "t".into(),
                sender: "change-request:u".into(),
                origin: None,
                op: Some("op-1".into()),
            }
            .idempotent()
        );
        let respond: RespondParams = serde_json::from_value(serde_json::json!({
            "id": "a", "request_id": "r", "option_id": "accept",
        }))
        .expect("respond params");
        assert!(
            !Request::Respond {
                params: respond,
                actor: "x".into(),
            }
            .idempotent()
        );
        assert_eq!(prompt(Some("op-1")).label(), "agent.prompt:op-1");
        assert_eq!(prompt(None).label(), "agent.prompt");
    }
}
