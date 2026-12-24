//! Agent methods and topics the daemon forwards to the holder, each on its
//! own socket opened under the controller lease. A wait, a subscription or a
//! slow mutation then never occupies the command socket.
//!
//! The holder runs them through its own registry, so the in-process handlers
//! and their scope and lineage checks apply unchanged. The daemon only
//! authenticates the caller.

use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::services::ProviderLlm;
use paseo_core::{Perm, SubEvent, Subscription, internal};
use serde_json::Value;
use tokio::sync::RwLock;

use super::*;

pub(super) const MAX_CALLS: usize = 512;
pub(super) const LEASE_EXPIRED: &str = "agent holder call lease expired";
// Match the host WebSocket frame bound for public timeline snapshots.
const MAX_CALL_RESPONSE: usize = 64 << 20;

/// Reads: dropped when the daemon stops waiting. Every other method runs to
/// completion in the holder, so a daemon exit never cuts a mutation short.
const READS: &[&str] = &[
    // Not a read, but dropping it takes the question back.
    paseo_core::agent_api::HOST_APPROVAL_ASK,
    "agent.btw.list",
    "agent.commands.list",
    "agent.get",
    "agent.idle_cleanup.get",
    "agent.list",
    "agent.options.list",
    "agent.permissions",
    "agent.queue",
    "agent.queue.draft",
    "agent.search",
    "agent.sessions.list",
    "agent.sessions.recent",
    "agent.subagent.timeline",
    "agent.subagents",
    "agent.subscription.list",
    "agent.tasks",
    "agent.timeline.get",
    "agent.timeline.page",
    "agent.wait",
    "provider.controls.list",
    "provider.installation.check_updates.request",
    paseo_core::agent_api::PROVIDER_ACCOUNTS,
    "provider.instances.list",
    "provider.list",
];

/// Mutations that only reduce or relabel work: open while a holder stop
/// drains, so a user can let it finish. Every other mutation is refused
/// once a stop begins, like `agent.prompt` and `agent.create`.
const DRAIN_OPEN: &[&str] = &[
    "agent.cancel",
    "agent.detach",
    "agent.queue.remove",
    "agent.reaction.add",
    "agent.rename",
    "agent.tab.set",
    "agent.subscription.remove",
    "agent.subscription.observe",
    "agent.task.stop",
];

/// One method or topic of the holder's registry, as the daemon registers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteMethod {
    pub name: String,
    pub topic: bool,
    /// A busy holder can predate the daemon forwarding its topics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topic_capabilities: Vec<String>,
    pub perm: Perm,
    /// What a client or agent needs to call it. A holder that predates
    /// permissions sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<Permission>,
    pub doc: String,
    pub mcp: bool,
    pub ordered: bool,
    pub params: Value,
    pub result: Value,
    pub snapshot: Value,
    pub delta: Value,
}

pub(super) fn methods(ctx: &Ctx) -> Vec<RemoteMethod> {
    let reg = ctx.registry();
    let methods = reg.methods.values().map(|m| RemoteMethod {
        name: m.name.clone(),
        topic: false,
        topic_capabilities: Vec::new(),
        perm: m.opts.perm,
        permission: m.opts.permission,
        doc: m.opts.doc.into(),
        mcp: m.opts.mcp,
        ordered: m.opts.ordered,
        params: m.params_schema.clone(),
        result: m.result_schema.clone(),
        snapshot: Value::Null,
        delta: Value::Null,
    });
    let topics = reg.topics.values().map(|t| RemoteMethod {
        name: t.name.clone(),
        topic: true,
        topic_capabilities: crate::TOPIC_CAPABILITIES
            .iter()
            .filter(|(_, topic)| *topic == t.name)
            .map(|(cap, _)| cap.to_string())
            .collect(),
        perm: t.opts.perm,
        permission: t.opts.permission,
        doc: t.opts.doc.into(),
        mcp: t.opts.mcp,
        ordered: t.opts.ordered,
        params: t.params_schema.clone(),
        result: Value::Null,
        snapshot: t.snapshot_schema.clone(),
        delta: t.delta_schema.clone(),
    });
    methods.chain(topics).collect()
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum Call {
    Host,
    Routing,
    Generate {
        agent: String,
        instructions: String,
        input: String,
        schema: Value,
    },
    Method {
        method: String,
        params: Value,
        caller: Caller,
        /// Who sent the call ([`paseo_core::origin`]); ignored by a holder that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<paseo_core::origin::MessageOrigin>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dispatch: Option<String>,
    },
    Subscribe {
        topic: String,
        params: Value,
        from: Option<u64>,
        caller: Caller,
    },
    /// The holder's half of the scope rule: does `agent` own `workspace_id`
    /// through one of its descendants ([`paseo_core::ScopeProvider`]).
    Owns {
        agent: String,
        workspace_id: String,
    },
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    snapshot: Option<Value>,
    seq: u64,
    watch: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Event {
    Delta { seq: u64, delta: Value },
    Resync,
    Closed(ApiError),
}

pub(super) async fn serve(
    agents: Arc<Agents>,
    mut stream: UnixStream,
    lease: CancellationToken,
    admission: Arc<RwLock<stop::Admission>>,
    ack: HelloAck,
) -> anyhow::Result<()> {
    tokio::select! {
        biased;
        _ = lease.cancelled() => Ok(()),
        result = serve_call(agents, &mut stream, admission, ack) => result,
    }
}

async fn serve_call(
    agents: Arc<Agents>,
    stream: &mut UnixStream,
    admission: Arc<RwLock<stop::Admission>>,
    ack: HelloAck,
) -> anyhow::Result<()> {
    let request = tokio::time::timeout(IO_TIMEOUT, async {
        write_frame(stream, &ack, MAX_RESPONSE).await?;
        read_frame::<Call>(stream, MAX_REQUEST).await
    })
    .await??;
    let ctx = agents.ctx.clone();
    if matches!(request, Call::Routing) {
        return routing::serve(&ctx, stream, ack.lease).await;
    }
    if matches!(request, Call::Host) {
        return host::serve(&ctx, stream, ack.lease).await;
    }
    let (mut receiver, mut sender) = stream.split();
    let reply = async {
        match request {
            Call::Host | Call::Routing => unreachable!(),
            Call::Generate {
                agent,
                instructions,
                input,
                schema,
            } => {
                // Keep the hidden provider session and its cleanup with the
                // runtime even if its requesting daemon disconnects.
                let admitted = admission.read_owned().await;
                let result = if *admitted != stop::Admission::Open {
                    Err(stop::admission_closed())
                } else if let Some(provider) = ctx.services.get::<dyn ProviderLlm>() {
                    tokio::spawn(async move {
                        let _admitted = admitted;
                        provider
                            .generate_json(&agent, &instructions, &input, schema)
                            .await
                    })
                    .await
                    .unwrap_or_else(|e| Err(internal(e)))
                } else {
                    Err(ApiError::unavailable("no agent provider for generation"))
                };
                write_result(&mut sender, &result).await
            }
            Call::Method {
                method,
                params,
                caller,
                origin,
                dispatch,
            } => {
                let result = if READS.contains(&method.as_str()) {
                    ctx.call_local(caller, &method, params, None, None).await
                } else {
                    // Held until the mutation finishes, so a holder stop
                    // waits for it, as for a prompt.
                    let admitted = admission.read_owned().await;
                    if *admitted != stop::Admission::Open && !DRAIN_OPEN.contains(&method.as_str())
                    {
                        Err(stop::admission_closed())
                    } else {
                        // Detached: finishes even when the daemon goes away.
                        let ctx = ctx.clone();
                        tokio::spawn(origin::with_dispatch(
                            dispatch,
                            origin::scope(origin, async move {
                                let _admitted = admitted;
                                ctx.call_local(caller, &method, params, None, None).await
                            }),
                        ))
                        .await
                        .unwrap_or_else(|e| Err(internal(e)))
                    }
                };
                write_result(&mut sender, &result).await
            }
            Call::Subscribe {
                topic,
                params,
                from,
                caller,
            } => {
                let sub = ctx.subscribe_local(caller, &topic, params, from).await;
                write_subscription(&mut sender, sub).await
            }
            Call::Owns {
                agent,
                workspace_id,
            } => {
                let owns = ctx.scopes.owns(&agent, &workspace_id).await;
                write_result(&mut sender, &Ok::<_, ApiError>(owns)).await
            }
        }
    };
    // The daemon sends one request per socket. Any further inbound traffic,
    // including EOF when the daemon stops waiting, ends the call.
    tokio::select! {
        biased;
        _ = receiver.read_u8() => Ok(()),
        result = reply => result,
    }
}

async fn write_result<T: Serialize>(
    sender: &mut (impl AsyncWriteExt + Unpin),
    result: &T,
) -> anyhow::Result<()> {
    tokio::time::timeout(IO_TIMEOUT, write_frame(sender, result, MAX_CALL_RESPONSE)).await??;
    Ok(())
}

async fn write_subscription(
    sender: &mut (impl AsyncWriteExt + Unpin),
    result: ApiResult<Subscription>,
) -> anyhow::Result<()> {
    let mut sub = match result {
        Ok(sub) => sub,
        Err(error) => return write_result(sender, &Err::<Snapshot, _>(error)).await,
    };
    if sub.binary {
        let error = internal("binary topics are not forwarded from the agent holder");
        return write_result(sender, &Err::<Snapshot, _>(error)).await;
    }
    let snapshot = Snapshot {
        snapshot: sub.snapshot,
        seq: sub.seq,
        watch: sub.watch,
    };
    write_result(sender, &Ok::<_, ApiError>(snapshot)).await?;
    while let Some(event) = sub.events.next().await {
        let frame = match event {
            SubEvent::Delta { seq, delta } => Event::Delta { seq, delta },
            SubEvent::Resync => Event::Resync,
            SubEvent::Closed(error) => Event::Closed(error),
            SubEvent::Bytes(_) => Event::Closed(internal("unexpected binary holder event")),
        };
        write_result(sender, &frame).await?;
        if matches!(frame, Event::Resync | Event::Closed(_)) {
            break;
        }
    }
    Ok(())
}

/// The holder refused a call socket because the controller lease it was
/// opened under is gone. Nothing was sent; renew the lease and open again
/// ([`Controller::call_client`]).
#[derive(Debug)]
pub struct LeaseExpired;

impl std::fmt::Display for LeaseExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(LEASE_EXPIRED)
    }
}

impl std::error::Error for LeaseExpired {}

/// Opens call sockets as part of the controller's current authenticated lease.
#[derive(Clone)]
pub struct CallClient {
    home: PathBuf,
    pid: Option<u32>,
    lease: u64,
    hello: Arc<Hello>,
}

impl CallClient {
    pub(super) fn new(link: &Link) -> Self {
        Self {
            home: link.home.clone(),
            pid: link.pid,
            lease: link.lease,
            hello: Arc::new(Hello {
                protocol: protocol(),
                secret: link.secret.clone(),
                store: link.store.clone(),
                probe: false,
                controller: Some(link.id.clone()),
                resume: false,
                call_lease: Some(link.lease),
                stop_wait_secs: None,
            }),
        }
    }

    pub(super) async fn open(&self, request: &Call) -> anyhow::Result<UnixStream> {
        let (mut stream, ack, pid) = say_hello(&self.home, &self.hello).await?;
        match ack.refused {
            Some(reason) if reason == LEASE_EXPIRED => return Err(LeaseExpired.into()),
            Some(reason) => anyhow::bail!("{reason}"),
            None => {}
        }
        ensure!(
            ack.lease == self.lease && pid == self.pid,
            "agent holder call socket changed owner"
        );
        patiently("the agent holder", self.pid, Patience::HOLDER, async {
            write_frame(&mut stream, request, MAX_REQUEST).await
        })
        .await??;
        Ok(stream)
    }

    /// Run `method` in the holder for `caller`. A read may be cut short by
    /// dropping the future; anything else finishes in the holder, and a lost
    /// reply leaves its outcome unknown.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        caller: &Caller,
    ) -> anyhow::Result<Value> {
        let mut stream = self
            .open(&Call::Method {
                method: method.into(),
                params,
                caller: caller.clone(),
                origin: origin::current(),
                dispatch: origin::dispatch_id(),
            })
            .await?;
        let reply = read_frame::<ApiResult<Value>>(&mut stream, MAX_CALL_RESPONSE)
            .await
            .with_context(|| {
                if READS.contains(&method) {
                    format!("the agent holder connection was lost during {method}")
                } else {
                    format!(
                        "the agent holder connection was lost before the reply to {method}; \
                         it may have been applied: check the agent before retrying"
                    )
                }
            })?;
        Ok(reply?)
    }

    /// Whether the holder's scope rule lets `agent` use `workspace_id`.
    pub async fn owns(&self, agent: &str, workspace_id: &str) -> anyhow::Result<bool> {
        let mut stream = self
            .open(&Call::Owns {
                agent: agent.into(),
                workspace_id: workspace_id.into(),
            })
            .await?;
        let reply = patiently(
            "the agent holder",
            self.pid,
            Patience::HOLDER,
            read_frame::<ApiResult<bool>>(&mut stream, MAX_RESPONSE),
        )
        .await??;
        Ok(reply?)
    }

    /// Subscribe to `topic` in the holder for `caller`. A lost socket ends
    /// the stream with a resync.
    pub async fn subscribe(
        &self,
        topic: &str,
        params: Value,
        from: Option<u64>,
        caller: &Caller,
    ) -> anyhow::Result<Subscription> {
        let mut stream = self
            .open(&Call::Subscribe {
                topic: topic.into(),
                params,
                from,
                caller: caller.clone(),
            })
            .await?;
        let first = patiently(
            "the agent holder",
            self.pid,
            Patience::HOLDER,
            read_frame::<ApiResult<Snapshot>>(&mut stream, MAX_CALL_RESPONSE),
        )
        .await???;
        let events = futures::stream::unfold(Some(stream), |stream| async move {
            let mut stream = stream?;
            match read_frame::<Event>(&mut stream, MAX_CALL_RESPONSE).await {
                Ok(Event::Delta { seq, delta }) => {
                    Some((SubEvent::Delta { seq, delta }, Some(stream)))
                }
                Ok(Event::Closed(error)) => Some((SubEvent::Closed(error), None)),
                Ok(Event::Resync) | Err(_) => Some((SubEvent::Resync, None)),
            }
        })
        .boxed();
        Ok(Subscription {
            snapshot: first.snapshot,
            seq: first.seq,
            binary: false,
            watch: first.watch,
            events,
        })
    }
}

/// The daemon's fallback for workspace naming when no host LLM is configured.
/// This client belongs to one lease and is replaced on controller reattach.
#[async_trait::async_trait]
impl ProviderLlm for CallClient {
    async fn generate_json(
        &self,
        agent: &str,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        let mut stream = self
            .open(&Call::Generate {
                agent: agent.into(),
                instructions: instructions.into(),
                input: input.into(),
                schema,
            })
            .await
            .map_err(|e| ApiError::unavailable(e.to_string()))?;
        read_frame(&mut stream, MAX_CALL_RESPONSE)
            .await
            .map_err(|e| ApiError::unavailable(e.to_string()))?
    }
}
