//! A handoff can call back to its source for timeline pages before create
//! returns. Correlate replies and leave both directions open under the lease.
use super::*;
use crate::runtime::Route;
use futures::StreamExt;
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};

const LIMIT: usize = 32;
type Pending = (
    Route,
    Option<MessageOrigin>,
    Option<String>,
    oneshot::Sender<ApiResult<Value>>,
);
type Request = (u64, Route, Option<MessageOrigin>, Option<String>);
type Reply = (u64, ApiResult<Value>);

#[derive(Default)]
pub(in crate::runtime) struct RouteChannel {
    lease: u64,
    sender: std::sync::Mutex<Option<mpsc::Sender<Pending>>>,
}

impl RouteChannel {
    pub(super) fn new(lease: u64) -> Self {
        Self {
            lease,
            ..Self::default()
        }
    }

    pub(in crate::runtime) async fn call(&self, request: Route) -> ApiResult<Value> {
        let unavailable = || ApiError::unavailable("agent holder has no connected routing host");
        let tx = paseo_core::lock(&self.sender)
            .clone()
            .ok_or_else(unavailable)?;
        let (reply, result) = oneshot::channel();
        tx.send((request, origin::current(), origin::dispatch_id(), reply))
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| {
            ApiError::unavailable("routing host disconnected; check the outcome before retrying")
        })?
    }
}

// Keep partially read frames alive across select! iterations.
fn frames<T: DeserializeOwned>(
    reader: impl AsyncReadExt + Unpin,
) -> impl futures::Stream<Item = io::Result<T>> {
    futures::stream::unfold(reader, |mut reader| async move {
        let frame = read_frame(&mut reader, MAX_REQUEST).await;
        Some((frame, reader))
    })
}

pub(super) async fn serve(ctx: &Ctx, stream: &mut UnixStream, lease: u64) -> anyhow::Result<()> {
    let channel = ctx
        .services
        .get::<RouteChannel>()
        .context("no routing channel")?;
    ensure!(channel.lease == lease, "{}", call::LEASE_EXPIRED);
    let (tx, mut pending) = mpsc::channel(LIMIT);
    *paseo_core::lock(&channel.sender) = Some(tx);
    write_frame(stream, &(), MAX_RESPONSE).await?;
    // A large seed page may be in flight while the next request fills
    // the socket buffer. Keep reading even while a write is blocked.
    let (mut reader, mut writer) = stream.split();
    let waiting = std::sync::Mutex::new(HashMap::<u64, oneshot::Sender<ApiResult<Value>>>::new());
    let send = async {
        let mut next = 0u64;
        while let Some((op, origin, dispatch, reply)) = pending.recv().await {
            next += 1;
            {
                let mut waiting = paseo_core::lock(&waiting);
                if waiting.len() >= LIMIT {
                    let _ = reply.send(Err(ApiError::unavailable("too many pending agent routes")));
                    continue;
                }
                waiting.insert(next, reply);
            }
            write_frame(&mut writer, &(next, op, origin, dispatch), MAX_REQUEST).await?;
        }
        Ok(())
    };
    let receive = async {
        loop {
            let (id, result) = read_frame::<Reply>(&mut reader, MAX_REQUEST).await?;
            let Some(sender) = paseo_core::lock(&waiting).remove(&id) else {
                anyhow::bail!("unknown routing response");
            };
            let _ = sender.send(result);
        }
    };
    tokio::select! {
        result = send => result,
        result = receive => result,
    }
}

pub(super) async fn connect(
    ctx: &Ctx,
    client: &CallClient,
    pid: Option<u32>,
) -> anyhow::Result<()> {
    let mut stream = client.open(&call::Call::Routing).await?;
    patiently(
        "the agent holder",
        pid,
        Patience::HOLDER,
        read_frame::<()>(&mut stream, MAX_RESPONSE),
    )
    .await??;
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let (reader, mut writer) = stream.split();
        let mut requests = std::pin::pin!(frames::<Request>(reader));
        let mut running = JoinSet::<Reply>::new();
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return,
                request = requests.next(), if running.len() < LIMIT => {
                    let Some(Ok((id, op, origin, dispatch))) = request else {return};
                    let ctx = ctx.clone();
                    running.spawn(async move { (id, origin::with_dispatch(dispatch, origin::scope(origin, op.local(&ctx))).await) });
                }
                reply = running.join_next(), if !running.is_empty() => {
                    let Some(Ok(reply)) = reply else {return};
                    if write_frame(&mut writer, &reply, MAX_REQUEST).await.is_err() {return;}
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::{MethodOpts, config::Config, db::Db};
    use serde_json::json;

    #[tokio::test]
    async fn nested_reads_share_the_current_lease_only() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = Ctx::with_db(Config::load(home.path())?, Db::open_in_memory()?)?;
        let listener = Listener::bind(Arc::new(Agents::new(runtime.clone())?))?;
        let serving = tokio::spawn(listener.serve());
        let daemon = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        let mut reg = daemon.new_registry();
        reg.method(
            "agent.get",
            MethodOpts::internal("test"),
            |_, p: Value| async move {
                assert_eq!(p, json!({"id":"middle"}));
                ApiResult::Ok(json!({"parent":"home/root","title":"private"}))
            },
        );
        let source = runtime.clone();
        reg.method(
            "agent.create",
            MethodOpts::agent("test"),
            move |req, _: Value| {
                let source = source.clone();
                async move {
                    assert_eq!(req.caller.name(), "phone");
                    assert_eq!(
                        origin::current().and_then(|o| o.client_id).as_deref(),
                        Some("device")
                    );
                    let parent = Route::Parent {
                        host: req.ctx.host_id.clone(),
                        id: "middle".into(),
                    }
                    .run(&source)
                    .await?;
                    ApiResult::Ok(json!({"parent":parent}))
                }
            },
        );
        daemon.install_registry(reg);
        let handoff = || {
            origin::scope(
                Some(MessageOrigin {
                    client_id: Some("device".into()),
                    ..Default::default()
                }),
                Route::Handoff {
                    caller: Caller::Client {
                        name: "phone".into(),
                    },
                    host: daemon.host_id.clone(),
                    params: json!({}),
                }
                .run(&runtime),
            )
        };
        let mut old = Controller::connect(home.path()).await?;
        old.routing = false;
        old.serve_host(&daemon).await?;
        assert!(handoff().await.is_err());
        let mut first = Controller::connect(home.path()).await?;
        first.serve_host(&daemon).await?;
        assert_eq!(
            tokio::time::timeout(IO_TIMEOUT, handoff()).await??,
            json!({"parent":"home/root"})
        );
        let mut second = Controller::connect(home.path()).await?;
        assert!(first.serve_host(&daemon).await.is_err());
        assert!(handoff().await.is_err());
        second.serve_host(&daemon).await?;
        assert_eq!(
            tokio::time::timeout(IO_TIMEOUT, handoff()).await??,
            json!({"parent":"home/root"})
        );
        serving.abort();
        Ok(())
    }
}
