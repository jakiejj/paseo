//! Private Unix connection to an existing agent runtime owner.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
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

/// Under the home: the holder's socket and private endpoint record.
pub const DIRECTORY: &str = "agent-holder";
const RECORD: &str = "endpoint.json";
const SOCKET: &str = "s";
const PROTOCOL: u32 = 6;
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
}

#[derive(Serialize, Deserialize)]
struct HelloAck {
    protocol: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    List {
        workspace_id: Option<String>,
        archived: Option<bool>,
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
    },
    /// `agent.create`'s parameters after the daemon's workspace check
    /// ([`authorize_create`]).
    Create {
        params: serde_json::Value,
        caller: Caller,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Response {
    Agents(ApiResult<Vec<Agent>>),
    Agent(ApiResult<Agent>),
    Permissions(ApiResult<Vec<PendingPermission>>),
    Queue(ApiResult<Vec<QueuedPrompt>>),
    Answered(ApiResult<TimelineItem>),
    Prompted(ApiResult<PromptResult>),
}

struct EndpointDirectory(PathBuf);

impl Drop for EndpointDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join(RECORD));
        let _ = fs::remove_file(self.0.join(SOCKET));
        let _ = fs::remove_dir(&self.0);
    }
}

pub struct Listener {
    listener: UnixListener,
    owner: u32,
    hello: Hello,
    agents: Arc<Agents>,
    _directory: EndpointDirectory,
}

impl Listener {
    /// Publish the endpoint for the home that owns `agents`. An existing
    /// directory fences startup, including after an unclean holder exit.
    pub fn bind(agents: Arc<Agents>) -> anyhow::Result<Self> {
        Self::bind_endpoint(agents, None)
    }

    /// Bind a controller endpoint to the actual persistent runtime database.
    pub fn bind_for_store(agents: Arc<Agents>, store: &Path) -> anyhow::Result<Self> {
        let store = store.canonicalize()?;
        let database = agents.ctx.db.with(|conn| {
            Ok(conn.query_row("PRAGMA database_list", [], |row| row.get::<_, String>(2))?)
        })?;
        ensure!(
            !database.is_empty() && Path::new(&database).canonicalize()? == store,
            "agent holder runtime did not open the marked store"
        );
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
        let directory = EndpointDirectory(path);

        let socket = directory.0.join(SOCKET);
        let listener = UnixListener::bind(&socket)?;
        fsutil::restrict(&socket, 0o600)?;
        ensure!(
            fs::metadata(&socket)?.uid() == owner,
            "agent holder socket owner does not own the Paseo home"
        );
        let hello = Hello {
            protocol: PROTOCOL,
            secret: ids::secret(32),
            store,
            probe: false,
        };
        fsutil::write_private(&directory.0.join(RECORD), &serde_json::to_vec(&hello)?)?;
        Ok(Self {
            listener,
            owner,
            hello,
            agents,
            _directory: directory,
        })
    }

    pub async fn serve(self) -> anyhow::Result<()> {
        let mut controller = JoinSet::new();
        let mut lease = CancellationToken::new();
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            if !matches!(stream.peer_cred(), Ok(peer) if peer.uid() == self.owner) {
                continue;
            }

            let hello =
                tokio::time::timeout(IO_TIMEOUT, read_frame::<Hello>(&mut stream, MAX_HELLO)).await;
            let Ok(Ok(hello)) = hello else { continue };
            if hello.protocol != PROTOCOL
                || hello.store != self.hello.store
                || !bool::from(hello.secret.as_bytes().ct_eq(self.hello.secret.as_bytes()))
            {
                continue;
            }
            if hello.probe {
                // Passive: the current controller keeps its lease.
                let _ = tokio::time::timeout(
                    IO_TIMEOUT,
                    write_frame(&mut stream, &HelloAck { protocol: PROTOCOL }, MAX_RESPONSE),
                )
                .await;
                continue;
            }

            // Wait for an in-flight request to finish before granting another lease.
            lease.cancel();
            let _ = controller.join_next().await;
            lease = CancellationToken::new();
            controller.spawn(serve_controller(self.agents.clone(), stream, lease.clone()));
        }
    }
}

async fn serve_controller(
    agents: Arc<Agents>,
    mut stream: UnixStream,
    lease: CancellationToken,
) -> anyhow::Result<()> {
    tokio::time::timeout(
        IO_TIMEOUT,
        write_frame(&mut stream, &HelloAck { protocol: PROTOCOL }, MAX_RESPONSE),
    )
    .await??;
    loop {
        let request = tokio::select! {
            biased;
            _ = lease.cancelled() => return Ok(()),
            request = read_frame(&mut stream, MAX_REQUEST) => request?,
        };
        let result = match request {
            Request::List {
                workspace_id,
                archived,
            } => Response::Agents(agents.list(workspace_id, archived).await),
            Request::Get { id } => Response::Agent(agents.get(&id).await),
            Request::Permissions { id } => Response::Permissions(agents.permissions(&id).await),
            Request::Queue { id } => Response::Queue(agents.queue(&id).await),
            Request::Respond { params, actor } => Response::Answered(
                agents
                    .respond(
                        &params.id,
                        &params.request_id,
                        &params.option_id,
                        params.answers.as_ref(),
                        &actor,
                    )
                    .await,
            ),
            Request::Prompt {
                id,
                text,
                images,
                op_key,
                caller,
            } => Response::Prompted(
                crate::api::prompt_as(&agents.ctx, &agents, &caller, &id, text, images, op_key)
                    .await,
            ),
            Request::Create { params, caller } => {
                Response::Agent(match serde_json::from_value(params) {
                    Ok(params) => {
                        crate::api::create_as(&agents.ctx, &agents, &caller, params).await
                    }
                    Err(e) => Err(ApiError::bad_request(format!("agent.create: {e}"))),
                })
            }
        };
        tokio::select! {
            biased;
            _ = lease.cancelled() => return Ok(()),
            written = tokio::time::timeout(
                IO_TIMEOUT, write_frame(&mut stream, &result, MAX_RESPONSE)
            ) => written??,
        }
    }
}

pub struct Controller(Option<UnixStream>);

impl Controller {
    pub async fn connect(home: &Path) -> anyhow::Result<Self> {
        Self::connect_endpoint(home, None).await
    }

    pub async fn connect_to_store(home: &Path, store: &Path) -> anyhow::Result<Self> {
        Self::connect_endpoint(home, Some(store)).await
    }

    /// Check that the holder for `store` is running, authenticates this
    /// build and speaks its protocol, without taking the controller lease.
    pub async fn probe_store(home: &Path, store: &Path) -> anyhow::Result<u32> {
        Ok(Self::probe_peer(home, store).await?.0)
    }

    /// [`Self::probe_store`], also returning the pid of the process that
    /// answered, when the platform reports it.
    pub async fn probe_peer(home: &Path, store: &Path) -> anyhow::Result<(u32, Option<u32>)> {
        let stream = handshake(home, Some(store), true).await?;
        let pid = stream
            .peer_cred()?
            .pid()
            .and_then(|pid| u32::try_from(pid).ok());
        Ok((PROTOCOL, pid))
    }

    async fn connect_endpoint(home: &Path, store: Option<&Path>) -> anyhow::Result<Self> {
        Ok(Self(Some(handshake(home, store, false).await?)))
    }

    pub async fn list(
        &mut self,
        workspace_id: Option<String>,
        archived: Option<bool>,
    ) -> anyhow::Result<Vec<Agent>> {
        self.exchange(Request::List {
            workspace_id,
            archived,
        })
        .await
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

    /// Forward `agent.prompt` for `caller`, whose workspace scope the daemon
    /// has checked. A retry with the same `op` returns the stored result.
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
        })
        .await
    }

    async fn exchange<T: DeserializeOwned>(&mut self, request: Request) -> anyhow::Result<T> {
        let mut stream = self.0.take().context("agent holder connection closed")?;
        let result = tokio::time::timeout(IO_TIMEOUT, async {
            write_frame(&mut stream, &request, MAX_REQUEST).await?;
            read_frame::<ApiResult<T>>(&mut stream, MAX_RESPONSE).await
        })
        .await??;
        // An interrupted exchange drops the stream so a later read cannot
        // take the response for the previous request.
        self.0 = Some(stream);
        Ok(result?)
    }
}

/// The daemon's half of `agent.create`: may `caller` start an agent in
/// `workspace_id`. The same rule the in-process handler applies.
pub async fn authorize_create(ctx: &Ctx, caller: &Caller, workspace_id: &str) -> ApiResult<()> {
    crate::api::check_child_workspace(ctx, caller, workspace_id).await
}

/// Authenticate to the holder endpoint of `home`; see [`Hello::probe`].
async fn handshake(home: &Path, store: Option<&Path>, probe: bool) -> anyhow::Result<UnixStream> {
    let directory = home.join(DIRECTORY);
    let record = directory.join(RECORD);
    let owner = fs::metadata(home)?.uid();
    let metadata = fs::symlink_metadata(&record)?;
    ensure!(
        metadata.is_file() && metadata.uid() == owner && metadata.mode() & 0o077 == 0,
        "agent holder endpoint is not a private file owned by the Paseo home owner"
    );
    let mut hello: Hello = serde_json::from_slice(&fs::read(record)?)?;
    ensure!(
        hello.store.as_deref() == store,
        "agent holder endpoint does not own the marked store"
    );
    ensure!(
        hello.protocol == PROTOCOL,
        "incompatible agent holder protocol {}",
        hello.protocol
    );
    hello.probe = probe;
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut stream = UnixStream::connect(directory.join(SOCKET)).await?;
        ensure!(
            stream.peer_cred()?.uid() == owner,
            "agent holder peer does not own the endpoint"
        );
        write_frame(&mut stream, &hello, MAX_HELLO).await?;
        let ack: HelloAck = read_frame(&mut stream, MAX_RESPONSE).await?;
        ensure!(
            ack.protocol == PROTOCOL,
            "incompatible agent holder protocol"
        );
        anyhow::Ok(stream)
    })
    .await?
}

async fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream, limit: usize) -> io::Result<T> {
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
    stream: &mut UnixStream,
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
