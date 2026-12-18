//! Reverse direction on a dedicated, lease-fenced call socket. Never retry:
//! a lost response can mean the workspace files have already changed.
use super::*;
use crate::runtime::host::Host;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

type Pending = (Host, oneshot::Sender<ApiResult<Value>>);

#[derive(Default)]
pub(in crate::runtime) struct HostChannel {
    lease: u64,
    sender: std::sync::Mutex<Option<mpsc::Sender<Pending>>>,
}

impl HostChannel {
    pub(super) fn new(lease: u64) -> Self {
        Self {
            lease,
            ..Self::default()
        }
    }

    pub(in crate::runtime) async fn call(&self, request: Host) -> ApiResult<Value> {
        let unavailable = || ApiError::unavailable("agent holder has no connected workspace host");
        let tx = paseo_core::lock(&self.sender)
            .clone()
            .ok_or_else(unavailable)?;
        let (reply, result) = oneshot::channel();
        tx.send((request, reply)).await.map_err(|_| unavailable())?;
        result.await.map_err(|_| ApiError::unavailable("workspace host disconnected; the operation may have completed, check the workspace before retrying"))?
    }
}

pub(super) async fn serve(ctx: &Ctx, stream: &mut UnixStream, lease: u64) -> anyhow::Result<()> {
    let channel = ctx
        .services
        .get::<HostChannel>()
        .context("no host channel")?;
    let (tx, mut pending) = mpsc::channel(32);
    ensure!(channel.lease == lease, "{}", call::LEASE_EXPIRED);
    *paseo_core::lock(&channel.sender) = Some(tx);
    write_frame(stream, &(), MAX_RESPONSE).await?;
    loop {
        tokio::select! {
            biased;
            _ = stream.read_u8() => return Ok(()),
            request = pending.recv() => {
                let Some((op, reply)) = request else { return Ok(()) };
                write_frame(stream, &op, MAX_REQUEST).await?;
                let _ = reply.send(read_frame(stream, MAX_REQUEST).await?);
            }
        }
    }
}

impl Controller {
    /// Call once after the daemon installs its registry. Older holders have
    /// no reverse channel and keep serving their existing methods.
    pub async fn serve_host(&mut self, ctx: &Ctx) -> anyhow::Result<()> {
        if !self.host_calls {
            return Ok(());
        }
        let client = CallClient::new(&self.link);
        if self.routing {
            routing::connect(ctx, &client, self.link.pid).await?;
        }
        let mut stream = client.open(&call::Call::Host).await?;
        patiently(
            "the agent holder",
            self.link.pid,
            Patience::HOLDER,
            read_frame::<()>(&mut stream, MAX_RESPONSE),
        )
        .await??;
        ctx.services
            .put::<dyn paseo_core::services::ProviderLlm>(Arc::new(client));
        self.host = Some(ctx.clone());
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                let op = tokio::select! {
                    _ = ctx.cancel.cancelled() => return,
                    result = read_frame::<Host>(&mut stream, MAX_REQUEST) => {
                        let Ok(op) = result else {return};
                        op
                    }
                };
                let result = match op {
                    // Naming is best effort. An LLM may take minutes, and
                    // must not delay the next provider launch.
                    Host::Autoname { .. } => {
                        let ctx = ctx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = op.local(&ctx).await {
                                tracing::debug!("workspace.autoname: {e}");
                            }
                        });
                        Ok(Value::Null)
                    }
                    _ => op.local(&ctx).await,
                };
                if write_frame(&mut stream, &result, MAX_REQUEST)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::{MethodOpts, config::Config, db::Db};
    use serde_json::json;

    struct Provider;
    #[async_trait::async_trait]
    impl paseo_core::services::ProviderLlm for Provider {
        async fn generate_json(
            &self,
            agent: &str,
            _: &str,
            input: &str,
            _: Value,
        ) -> ApiResult<Value> {
            Ok(json!({"title":format!("{agent} {input}")}))
        }
    }

    #[tokio::test]
    async fn workspace_operations_follow_the_controller_lease() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = Ctx::with_db(Config::load(home.path())?, Db::open_in_memory()?)?;
        runtime
            .services
            .put::<dyn paseo_core::services::ProviderLlm>(Arc::new(Provider));
        let agents = Arc::new(Agents::new(runtime.clone())?);
        let listener = Listener::bind(agents)?;
        let serving = tokio::spawn(listener.serve());
        let daemon = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        let mut reg = daemon.new_registry();
        let (named, mut names) = mpsc::channel(1);
        reg.method(
            "workspace.autoname",
            MethodOpts::internal("test"),
            move |req, p: Value| {
                let named = named.clone();
                async move {
                    let title = req
                        .ctx
                        .generate_json(
                            p["agent"].as_str(),
                            "name",
                            p["text"].as_str().unwrap_or_default(),
                            Value::Null,
                        )
                        .await;
                    named.send((p, title)).await.expect("test receiver");
                    ApiResult::Ok(Value::Null)
                }
            },
        );
        reg.method(
            "jj.op.turn_checkpoint",
            MethodOpts::internal("test"),
            |_, p: Value| async move {
                assert_eq!(p, json!({"workspace_id":"w","agent_id":"a","rev":7}));
                ApiResult::Ok(json!({"op_id":"turn"}))
            },
        );
        reg.method(
            "jj.op.restore",
            MethodOpts::internal("test"),
            |_, p: Value| async move {
                assert_eq!(p, json!({"workspace_id":"w","op_id":"turn"}));
                ApiResult::Ok(json!({"before":{"id":"undo"}}))
            },
        );
        reg.method(
            "project.config",
            MethodOpts::internal("test"),
            |_, p: Value| async move {
                assert_eq!(p, json!({"workspace_id":"w"}));
                ApiResult::Ok(json!({"mcp":{"trusted":{"command":"daemon-override"}}}))
            },
        );
        daemon.install_registry(reg);
        let restore = || {
            Host::RestoreTurnFiles {
                workspace_id: "w".into(),
                agent_id: "a".into(),
                rev: 7,
            }
            .run(&runtime)
        };
        assert!(restore().await.is_err());
        let mut first = Controller::connect(home.path()).await?;
        first.serve_host(&daemon).await?;
        assert_eq!(restore().await?, "undo");
        Host::Autoname {
            id: "w".into(),
            agent: "a".into(),
            text: "prompt".into(),
        }
        .run(&runtime)
        .await?;
        let (params, title) = names.recv().await.context("no workspace name")?;
        assert_eq!(params, json!({"id":"w","agent":"a","text":"prompt"}));
        assert_eq!(title?, json!({"title":"a prompt"}));
        let config = crate::runtime::host::project_config(&runtime, "w").await?;
        assert_eq!(
            config.mcp["trusted"].command.as_deref(),
            Some("daemon-override")
        );
        first.stream.take();
        first.reattach().await?;
        assert_eq!(restore().await?, "undo");
        let mut second = Controller::connect(home.path()).await?;
        assert!(first.serve_host(&daemon).await.is_err());
        assert!(restore().await.is_err());
        // A host that receives a restore but dies before the reply leaves an
        // unknown outcome. Recovery does not issue that operation again.
        let mut socket = CallClient::new(&second.link)
            .open(&call::Call::Host)
            .await?;
        read_frame::<()>(&mut socket, MAX_RESPONSE).await?;
        let (result, ()) = tokio::join!(restore(), async move {
            assert!(matches!(
                read_frame::<Host>(&mut socket, MAX_REQUEST).await,
                Ok(Host::RestoreTurnFiles { .. })
            ));
            drop(socket);
        });
        assert!(
            result
                .expect_err("lost response")
                .message
                .contains("may have completed")
        );
        second.serve_host(&daemon).await?;
        assert_eq!(restore().await?, "undo");
        serving.abort();
        Ok(())
    }
}
