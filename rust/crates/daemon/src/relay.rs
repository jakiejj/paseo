//! The relay route to this host: `[relay]` in config.toml, the daemon's
//! keypair, and `relay.status.get`, `relay.enabled.set`, `relay.enabled.request`,
//! `relay.offer.create`.
//! TS reference: `packages/server/src/server/relay-runtime.ts` (start, stop,
//! the enabled flag) and `pairing-offer.ts` (the offer's defaults).
//!
//! One run of the daemon owns the relay slot. [`start_run`] runs as a run
//! begins serving; [`finish_run`] waits for the relay's sockets to close after
//! the run's `ctx.cancel`. `main.rs` only starts the next run (a candidate, or
//! the standby after a failed trial) once `run_with` returned, so a draining
//! daemon never holds the slot while its successor serves.
//!
//! A relay failure never stops the daemon: a bad `[relay]` section leaves the
//! relay off, and a keypair or transport error is logged and reported by
//! `relay.status.get`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_core::config::Config;
use paseo_core::server::BoxedStream;
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, Empty, MethodOpts, Permission, Registry, internal, lock,
};
use paseo_relay::keypair::DaemonKeypair;
use paseo_relay::offer::Offer;
use paseo_relay::transport::{self, Incoming, RelayConfig, Status};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The `welcome` capability: this build can serve the relay route.
pub const CAPABILITY: &str = "relay";

/// The public relay's endpoint (TS `DEFAULT_RELAY_ENDPOINT`).
pub const DEFAULT_ENDPOINT: &str = "relay.paseo.sh:443";

/// Connections the relay may hand over before the server takes them.
const BACKLOG: usize = 16;

/// How long a run waits for the relay to close its sockets on the way out.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an approved request waits for the relay before it reports back.
const CONNECT_WAIT: Duration = Duration::from_secs(10);

/// `[relay]` in config.toml, as written. Absent keys take the TS defaults in
/// [`Settings`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Section {
    enabled: bool,
    endpoint: Option<String>,
    use_tls: Option<bool>,
    public_endpoint: Option<String>,
    public_use_tls: Option<bool>,
}

/// The relay's settings with the defaults applied.
#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    /// Where this daemon dials the relay.
    pub endpoint: String,
    pub use_tls: bool,
    /// What an offer tells the phone to dial.
    pub public_endpoint: String,
    pub public_use_tls: bool,
}

impl Settings {
    fn resolve(s: Section) -> Self {
        let endpoint = s.endpoint.unwrap_or_else(|| DEFAULT_ENDPOINT.into());
        let use_tls = s.use_tls.unwrap_or(endpoint == DEFAULT_ENDPOINT);
        let public_endpoint = s.public_endpoint.unwrap_or_else(|| endpoint.clone());
        let public_use_tls = s.public_use_tls.unwrap_or(use_tls);
        Self {
            enabled: s.enabled,
            endpoint,
            use_tls,
            public_endpoint,
            public_use_tls,
        }
    }

    /// `[relay]` as config.toml says it now. Read from disk, not from a
    /// running daemon's copy, so a value saved before an upgrade's candidate
    /// starts is the one it serves with. A section that does not parse leaves
    /// the relay off; the daemon still starts.
    pub fn load(home: &Path) -> Self {
        match Config::load(home).and_then(|c| c.section::<Section>("relay")) {
            Ok(s) => Self::resolve(s),
            Err(e) => {
                tracing::warn!("relay: {e:#}; the relay stays off");
                Self::resolve(Section::default())
            }
        }
    }
}

/// The relay route of one run of the daemon.
pub struct Relay {
    home: PathBuf,
    /// The host id, the relay's `serverId`.
    host_id: String,
    settings: Settings,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The desired state: set at start from config.toml, then by `relay.enabled.set`.
    enabled: bool,
    /// The latest run. Cancelled when the relay is disabled or the run ends.
    run: Option<Run>,
    /// Why no run exists while enabled (the keypair could not load).
    error: Option<String>,
}

struct Run {
    cancel: CancellationToken,
    status: watch::Receiver<Status>,
    task: JoinHandle<()>,
}

impl Relay {
    fn new(home: PathBuf, host_id: String, settings: Settings) -> Self {
        let state = State {
            enabled: settings.enabled,
            ..State::default()
        };
        Self {
            home,
            host_id,
            settings,
            state: Mutex::new(state),
        }
    }

    /// Start the route if it is enabled. Never fails: problems are logged and
    /// reported by [`Relay::status`].
    fn start(&self, ctx: &Ctx) {
        let mut st = lock(&self.state);
        if st.enabled {
            self.spawn(ctx, &mut st);
        }
    }

    /// Turn the route on or off now. Off cancels the run; its sockets close
    /// and it ends on its own. Nothing is persisted here.
    fn set_enabled(&self, ctx: &Ctx, enabled: bool) {
        let mut st = lock(&self.state);
        st.enabled = enabled;
        if enabled {
            self.spawn(ctx, &mut st);
        } else {
            st.error = None;
            if let Some(run) = &st.run {
                run.cancel.cancel();
            }
        }
    }

    /// Start a run unless one is live. The run is a child of `ctx.cancel`,
    /// so the daemon's shutdown stops it too.
    fn spawn(&self, ctx: &Ctx, st: &mut State) {
        if st.run.as_ref().is_some_and(|r| !r.cancel.is_cancelled()) {
            return;
        }
        let key = match DaemonKeypair::load_or_create(&self.home) {
            Ok(key) => Arc::new(key),
            Err(e) => {
                tracing::warn!("relay: {e:#}");
                st.error = Some(format!("{e:#}"));
                st.run = None;
                return;
            }
        };
        st.error = None;
        let cancel = ctx.cancel.child_token();
        let (status_tx, status_rx) = watch::channel(Status::Connecting);
        let (out_tx, mut out_rx) = mpsc::channel::<Incoming>(BACKLOG);
        let (streams_tx, streams_rx) = mpsc::channel::<(BoxedStream, String)>(BACKLOG);
        let config = RelayConfig {
            endpoint: self.settings.endpoint.clone(),
            use_tls: self.settings.use_tls,
            server_id: self.host_id.clone(),
        };
        let serve = tokio::spawn(paseo_core::server::serve_streams(ctx.clone(), streams_rx));
        let run_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let transport = transport::run(config, key, out_tx, status_tx, run_cancel);
            let forward = async {
                while let Some(incoming) = out_rx.recv().await {
                    let stream: BoxedStream = Box::new(incoming.stream);
                    if streams_tx
                        .send((stream, incoming.connection_id))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            };
            tokio::join!(transport, forward);
            // Nothing feeds `serve` any more; the connections it took have
            // seen their relay sockets close.
            serve.abort();
        });
        st.run = Some(Run {
            cancel,
            status: status_rx,
            task,
        });
    }

    /// Wait for this run's relay to end, cancelling it first. Bounded: a
    /// relay that does not close in time is left behind with a warning.
    async fn join(&self) {
        let run = lock(&self.state).run.take();
        if let Some(run) = run {
            run.cancel.cancel();
            if tokio::time::timeout(JOIN_TIMEOUT, run.task).await.is_err() {
                tracing::warn!("relay did not close within {JOIN_TIMEOUT:?}");
            }
        }
    }

    /// Wait, up to [`CONNECT_WAIT`], for a started run to connect.
    async fn settle(&self) {
        let status = lock(&self.state).run.as_ref().map(|r| r.status.clone());
        if let Some(mut status) = status {
            let connected = status.wait_for(|s| matches!(s, Status::Connected));
            let _ = tokio::time::timeout(CONNECT_WAIT, connected).await;
        }
    }

    fn enabled(&self) -> bool {
        lock(&self.state).enabled
    }

    fn status(&self) -> StatusResult {
        let st = lock(&self.state);
        let (state, error) = if !st.enabled {
            ("disconnected".to_string(), None)
        } else if let Some(run) = &st.run {
            // Status serializes as `{"state": ..., "error"?: ...}`.
            let v = serde_json::to_value(&*run.status.borrow()).unwrap_or(Value::Null);
            (
                v["state"].as_str().unwrap_or("connecting").to_string(),
                v["error"].as_str().map(str::to_string),
            )
        } else {
            ("disconnected".to_string(), st.error.clone())
        };
        StatusResult {
            enabled: st.enabled,
            endpoint: self.settings.endpoint.clone(),
            state,
            error,
        }
    }
}

/// Start this run's relay if it is enabled. Called as a run begins serving.
pub fn start_run(ctx: &Ctx) {
    if let Some(relay) = ctx.services.get::<Relay>() {
        relay.start(ctx);
    }
}

/// Wait for this run's relay to close. Called after the run's shutdown.
pub async fn finish_run(ctx: &Ctx) {
    if let Some(relay) = ctx.services.get::<Relay>() {
        relay.join().await;
    }
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatusResult {
    pub enabled: bool,
    pub endpoint: String,
    /// `connecting`, `connected` or `disconnected`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnabledParams {
    pub enabled: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OfferParams {
    /// How long the invitation in the offer lives (default 24 hours, at most 30 days).
    #[serde(default)]
    pub expires_in_ms: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OfferResult {
    /// `paseo-rs://pair#offer=<base64url JSON>`: the phone opens it to pair.
    pub url: String,
    pub expires_at: String,
}

/// `relay.enabled.request`: the user's answer and the relay as it is after it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RelayRequestResult {
    /// False when the user declined; the relay is unchanged then.
    pub approved: bool,
    #[serde(flatten)]
    pub relay: StatusResult,
}

/// Register the relay methods and put the [`Relay`] service. Reads `[relay]`
/// from disk now: this is the registry of the run that is about to start.
pub fn init(ctx: &Ctx, reg: &mut Registry) {
    let settings = Settings::load(&ctx.config.home);
    let relay = Relay::new(ctx.config.home.clone(), ctx.host_id.clone(), settings);
    ctx.services.put(Arc::new(relay));
    reg.capability(CAPABILITY);
    reg.method(
        "relay.status.get",
        MethodOpts::client(
            "The relay route: whether it is enabled, its endpoint and connection state",
        )
        .permission(Permission::DaemonRead),
        |req, _: Empty| async move { Ok(service(&req.ctx)?.status()) },
    );
    reg.method(
        "relay.enabled.set",
        MethodOpts::client(
            "Turn the relay route on or off: persisted to [relay] enabled in config.toml and applied now, without a restart",
        )
        .permission(Permission::TunnelManage),
        |req, p: EnabledParams| async move { set_enabled(&req.ctx, p.enabled) },
    );
    reg.method(
        "relay.enabled.request",
        MethodOpts::agent(
            "Ask the user to turn on this host's relay, so their paired devices can reach it away from its network. Use it only when the user asked for that. The user approves in your chat; this waits up to 10 minutes for the answer",
        )
        .permission(Permission::WorkspaceWrite)
        .mcp(),
        |req, _: Empty| async move { request_enabled(&req.ctx, &req.caller).await },
    );
    reg.method(
        "relay.offer.create",
        MethodOpts::client(
            "A pairing offer for this host over the relay, with a single-use invitation for the caller's own account. Needs the relay enabled",
        )
        .permission(Permission::AccessManage),
        |req, p: OfferParams| async move {
            offer(&req.ctx, &req.caller, p.expires_in_ms).await
        },
    );
}

fn service(ctx: &Ctx) -> ApiResult<Arc<Relay>> {
    ctx.services
        .get::<Relay>()
        .ok_or_else(|| ApiError::internal("no relay service"))
}

fn set_enabled(ctx: &Ctx, enabled: bool) -> ApiResult<StatusResult> {
    let relay = service(ctx)?;
    paseo_core::config::write_section_key(
        &ctx.config.home,
        "relay",
        "enabled",
        toml::Value::Boolean(enabled),
    )
    .map_err(internal)?;
    relay.set_enabled(ctx, enabled);
    Ok(relay.status())
}

/// An agent may ask for the relay but not switch it: a person who may manage
/// tunnels approves each time, in the agent's own chat (see
/// [`paseo_core::grants::HOST_APPROVAL`]). There is no such tool for turning
/// it off.
async fn request_enabled(ctx: &Ctx, caller: &Caller) -> ApiResult<RelayRequestResult> {
    let relay = service(ctx)?;
    let agent = match caller {
        Caller::Agent { agent_id, host, .. } if *host == ctx.host_id => agent_id,
        _ => {
            return Err(ApiError::forbidden(
                "only an agent running on this host can ask for its relay",
            ));
        }
    };
    if relay.enabled() {
        return Ok(RelayRequestResult {
            approved: true,
            relay: relay.status(),
        });
    }
    let ask = paseo_core::agent_api::HOST_APPROVAL_ASK;
    if !ctx.registry().methods.contains_key(ask) {
        return Err(ApiError::unavailable(
            "this host's agent runtime is older than its daemon and cannot ask yet: turn the relay on in the app, under the host's Daemon settings",
        ));
    }
    let answer = ctx
        .call_local(
            Caller::Internal,
            ask,
            json!({
                "id": agent,
                "title": "Turn on this host's relay?",
                "text": format!(
                    "This agent asks to connect this host to the relay at {}. Your paired devices can then reach it from any network. Traffic is end-to-end encrypted. The relay stays on until you turn it off in the host's Daemon settings.",
                    relay.settings.endpoint
                ),
                "approve": "Turn on",
            }),
            None,
            None,
        )
        .await?;
    if answer["approved"] != true {
        return Ok(RelayRequestResult {
            approved: false,
            relay: relay.status(),
        });
    }
    tracing::info!(agent = %agent, "relay turned on: the user approved an agent's request");
    set_enabled(ctx, true)?;
    relay.settle().await;
    Ok(RelayRequestResult {
        approved: true,
        relay: relay.status(),
    })
}

/// The offer carries an invitation for the caller's own account, minted
/// through `access.invitation.create` as the caller, so that method's checks
/// (access.manage, expiry bounds) apply unchanged. An agent never reaches
/// here: the method is client-only.
async fn offer(ctx: &Ctx, caller: &Caller, expires_in_ms: Option<i64>) -> ApiResult<OfferResult> {
    let relay = service(ctx)?;
    if !relay.enabled() {
        return Err(ApiError::new(
            paseo_protocol::code::FAILED_PRECONDITION,
            "the relay is disabled: enable it with relay.enabled.set first",
        ));
    }
    let account = caller
        .account_id()
        .ok_or_else(|| ApiError::forbidden("a relay offer needs a client account"))?;
    let key = DaemonKeypair::load_or_create(&ctx.config.home).map_err(internal)?;
    let created = ctx
        .call_local(
            caller.clone(),
            "access.invitation.create",
            json!({
                "targetKind": "existing_account",
                "targetAccountId": account,
                "expiresInMs": expires_in_ms,
            }),
            None,
            None,
        )
        .await?;
    let invite = created["token"]
        .as_str()
        .ok_or_else(|| ApiError::internal("invitation has no token"))?;
    let expires_at = created["invitation"]["expiresAt"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let s = &relay.settings;
    let offer = Offer::new(
        &relay.host_id,
        &key.public_key_b64(),
        &s.public_endpoint,
        s.public_use_tls,
        Some(invite),
    );
    Ok(OfferResult {
        url: offer.to_url(),
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use futures::{SinkExt, StreamExt};
    use paseo_core::PermissionSet;
    use paseo_core::auth::OWNER_ACCOUNT;
    use paseo_core::db::Db;
    use paseo_core::protocol::{ClientMsg, Hello, PROTOCOL_VERSION, ServerMsg, code};
    use paseo_core::server::serve_streams;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    use super::*;

    const RELAY_TOML: &str = "[relay]\nendpoint = \"127.0.0.1:9\"\nuse_tls = false\n";

    /// A host over a temp home with `toml` as its config.toml, the access
    /// methods and this relay registered. The relay dials a closed port, so a
    /// started run only retries.
    async fn host(toml: &str) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("config.toml"), toml)?;
        let config = Config::load(dir.path())?;
        let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        paseo_core::access::register(&mut reg);
        init(&ctx, &mut reg);
        ctx.install_registry(reg);
        Ok((dir, ctx))
    }

    fn owner() -> Caller {
        Caller::Client {
            name: "laptop".into(),
            account_id: OWNER_ACCOUNT.into(),
            grants: Some(PermissionSet::ALL),
        }
    }

    async fn call(ctx: &Ctx, caller: &Caller, method: &str, params: Value) -> ApiResult<Value> {
        ctx.call_local(caller.clone(), method, params, None, None)
            .await
    }

    /// Whether this ctx's relay has a run that has not been cancelled.
    fn running(ctx: &Ctx) -> bool {
        let relay = ctx.services.get::<Relay>().expect("relay service");
        let st = lock(&relay.state);
        st.run.as_ref().is_some_and(|r| !r.cancel.is_cancelled())
    }

    fn saved_enabled(dir: &tempfile::TempDir) -> anyhow::Result<bool> {
        let cfg = Config::load(dir.path())?;
        Ok(cfg.section::<Section>("relay")?.enabled)
    }

    #[tokio::test]
    async fn enable_and_disable_apply_now_and_persist() -> anyhow::Result<()> {
        let (dir, ctx) = host(RELAY_TOML).await?;
        let before = call(&ctx, &owner(), "relay.status.get", json!({})).await?;
        assert_eq!(before["enabled"], false);
        assert_eq!(before["endpoint"], "127.0.0.1:9");
        assert!(!running(&ctx));

        let on = call(
            &ctx,
            &owner(),
            "relay.enabled.set",
            json!({"enabled": true}),
        )
        .await?;
        assert_eq!(on["enabled"], true);
        assert!(running(&ctx), "enabling starts the route in this run");
        assert!(saved_enabled(&dir)?, "enabled is written to config.toml");
        // The rest of [relay] stays as it was.
        let text = std::fs::read_to_string(dir.path().join("config.toml"))?;
        assert!(text.contains("127.0.0.1:9"), "{text}");

        let off = call(
            &ctx,
            &owner(),
            "relay.enabled.set",
            json!({"enabled": false}),
        )
        .await?;
        assert_eq!(off["enabled"], false);
        assert!(!running(&ctx), "disabling stops the route now");
        assert!(!saved_enabled(&dir)?);
        tokio::time::timeout(Duration::from_secs(5), finish_run(&ctx)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_run_starts_the_route_only_when_config_enables_it() -> anyhow::Result<()> {
        let (_dir, ctx) = host(RELAY_TOML).await?;
        start_run(&ctx);
        assert!(!running(&ctx));
        tokio::time::timeout(Duration::from_secs(5), finish_run(&ctx)).await?;

        let (_dir, ctx) = host(&format!("{RELAY_TOML}enabled = true\n")).await?;
        start_run(&ctx);
        assert!(running(&ctx));
        tokio::time::timeout(Duration::from_secs(5), finish_run(&ctx)).await?;
        assert!(!running(&ctx), "the run's end stops the route");
        Ok(())
    }

    #[tokio::test]
    async fn a_bad_relay_section_leaves_the_relay_off() -> anyhow::Result<()> {
        let (_dir, ctx) = host("[relay]\nenabled = true\nlisten = \"x\"\n").await?;
        let status = call(&ctx, &owner(), "relay.status.get", json!({})).await?;
        assert_eq!(status["enabled"], false);
        assert_eq!(status["endpoint"], DEFAULT_ENDPOINT);
        assert!(!running(&ctx));
        Ok(())
    }

    #[tokio::test]
    async fn an_offer_needs_the_relay_enabled() -> anyhow::Result<()> {
        let (_dir, ctx) = host(RELAY_TOML).await?;
        let err = call(&ctx, &owner(), "relay.offer.create", json!({}))
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("an offer while disabled was minted"))?;
        assert_eq!(err.code, code::FAILED_PRECONDITION);
        Ok(())
    }

    type Ws = tokio_tungstenite::WebSocketStream<DuplexStream>;

    /// Redeem `invite` over a relay stream, choosing `token`: the welcome, or
    /// the reason the daemon refused it (its close frame).
    async fn redeem(
        handoff: &mpsc::Sender<(BoxedStream, String)>,
        invite: &str,
        token: &str,
    ) -> anyhow::Result<Result<Ws, String>> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let server: BoxedStream = Box::new(server);
        handoff
            .send((server, "redeem".into()))
            .await
            .map_err(|_| anyhow::anyhow!("the server stopped taking streams"))?;
        let mut req = "ws://127.0.0.1/ws".into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let (mut ws, _) = tokio_tungstenite::client_async(req, client).await?;
        let hello = ClientMsg {
            hello: Some(Hello {
                protocol: PROTOCOL_VERSION,
                codecs: vec![],
                client: None,
                invite: Some(invite.into()),
                token: Some(token.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("closed without a reply"))??;
            match msg {
                Message::Text(t) => {
                    let reply: ServerMsg = serde_json::from_str(&t)?;
                    if reply.welcome.is_some() {
                        return Ok(Ok(ws));
                    }
                }
                Message::Close(frame) => {
                    let reason = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                    return Ok(Err(reason));
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn an_offer_invitation_redeems_once_over_the_relay() -> anyhow::Result<()> {
        let (_dir, ctx) = host(RELAY_TOML).await?;
        call(
            &ctx,
            &owner(),
            "relay.enabled.set",
            json!({"enabled": true}),
        )
        .await?;
        let offer = call(&ctx, &owner(), "relay.offer.create", json!({})).await?;
        let url = offer["url"].as_str().unwrap_or_default();
        let payload = url
            .strip_prefix("paseo-rs://pair#offer=")
            .ok_or_else(|| anyhow::anyhow!("not an RS pairing link: {url}"))?;
        let decoded: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
        assert_eq!(decoded["runtime"], "rs");
        assert_eq!(decoded["minimumSecurityMode"], "protected");
        assert_eq!(decoded["serverId"], ctx.host_id.as_str());
        assert_eq!(decoded["relay"]["endpoint"], "127.0.0.1:9");
        assert_eq!(decoded["relay"]["useTls"], false);
        let invite = decoded["invite"].as_str().unwrap_or_default();
        assert!(invite.starts_with("paseo_inv_"), "invite in the offer");
        assert!(offer["expiresAt"].as_str().is_some());

        let (handoff, rx) = mpsc::channel(8);
        tokio::spawn(serve_streams(ctx.clone(), rx));
        let token = format!("psk_{}", paseo_core::ids::secret(24));
        let first = redeem(&handoff, invite, &token).await?;
        assert!(first.is_ok(), "first redemption welcomes: {first:?}");
        let second = redeem(
            &handoff,
            invite,
            &format!("psk_{}", paseo_core::ids::secret(24)),
        )
        .await?;
        assert_eq!(second.err().as_deref(), Some("invite_used"));

        let pending = call(&ctx, &owner(), "access.invitation.list", json!({})).await?;
        assert_eq!(pending["invitations"].as_array().map(Vec::len), Some(0));
        finish_run(&ctx).await;
        Ok(())
    }

    #[tokio::test]
    async fn agents_and_readers_cannot_change_the_relay_or_offer() -> anyhow::Result<()> {
        let (dir, ctx) = host(RELAY_TOML).await?;
        let agent = Caller::Agent {
            name: "agent".into(),
            agent_id: "agt_1".into(),
            workspace_id: "ws_1".into(),
            host: ctx.host_id.clone(),
            account_id: Some(OWNER_ACCOUNT.into()),
            grants: None,
        };
        let reader = Caller::Client {
            name: "viewer".into(),
            account_id: OWNER_ACCOUNT.into(),
            grants: Some(PermissionSet::of(&[Permission::DaemonRead])),
        };
        for caller in [&agent, &reader] {
            let set = call(&ctx, caller, "relay.enabled.set", json!({"enabled": true})).await;
            assert_eq!(set.err().map(|e| e.code).as_deref(), Some(code::FORBIDDEN));
        }
        for caller in [&agent, &reader] {
            let offer = call(&ctx, caller, "relay.offer.create", json!({})).await;
            assert_eq!(
                offer.err().map(|e| e.code).as_deref(),
                Some(code::FORBIDDEN)
            );
        }
        let status = call(&ctx, &agent, "relay.status.get", json!({})).await;
        assert_eq!(
            status.err().map(|e| e.code).as_deref(),
            Some(code::FORBIDDEN)
        );
        // Nothing changed: still off, nothing running, nothing persisted.
        assert!(!running(&ctx));
        assert!(!saved_enabled(&dir)?);
        // A reader may read the status.
        let read = call(&ctx, &reader, "relay.status.get", json!({})).await?;
        assert_eq!(read["enabled"], false);
        Ok(())
    }

    /// A host connected to the real relay.
    async fn live_host() -> anyhow::Result<(tempfile::TempDir, Ctx)> {
        let (dir, ctx) = host("").await?;
        call(
            &ctx,
            &owner(),
            "relay.enabled.set",
            json!({"enabled": true}),
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let s = call(&ctx, &owner(), "relay.status.get", json!({})).await?;
                if s["state"] == "connected" {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        Ok((dir, ctx))
    }

    /// The daemon half of `packages/app/src/rust-host/relay/live-daemon.test.ts`: serves until the
    /// app test deletes the offer file named by `PASEO_RELAY_OFFER_FILE`.
    #[tokio::test]
    #[ignore = "dials relay.paseo.sh and waits for the app test"]
    async fn live_relay_serves_the_app() -> anyhow::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::path::PathBuf::from(std::env::var("PASEO_RELAY_OFFER_FILE")?);
        let (_dir, ctx) = live_host().await?;
        let offer = call(&ctx, &owner(), "relay.offer.create", json!({})).await?;
        // The offer holds a login. Renamed into place, so the app test never reads half of it.
        let partial = path.with_extension("partial");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)?;
        std::io::Write::write_all(
            &mut file,
            offer["url"].as_str().unwrap_or_default().as_bytes(),
        )?;
        std::fs::rename(&partial, &path)?;
        let served = tokio::time::timeout(Duration::from_secs(180), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        let _ = std::fs::remove_file(&path);
        tokio::time::timeout(Duration::from_secs(5), finish_run(&ctx)).await?;
        Ok(served?)
    }

    /// The whole route through a real relay: offer, encrypted pipe, invitation, calls, and
    /// reconnecting with the token alone. Needs the internet, so it runs by hand:
    /// `cargo test -p paseo-daemon --lib relay::tests::live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "dials relay.paseo.sh"]
    async fn live_relay_carries_a_session() -> anyhow::Result<()> {
        let (_dir, ctx) = live_host().await?;
        let offer = call(&ctx, &owner(), "relay.offer.create", json!({})).await?;
        let payload = offer["url"].as_str().unwrap_or_default();
        let payload = payload.rsplit('=').next().unwrap_or_default();
        let offer: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
        let key = offer["daemonPublicKeyB64"].as_str().unwrap_or_default();
        let invite = offer["invite"].as_str().unwrap_or_default();
        let token = format!("psk_{}", paseo_core::ids::secret(24));
        for (round, invite) in [Some(invite.to_string()), None].into_iter().enumerate() {
            let started = std::time::Instant::now();
            let url = format!(
                "wss://relay.paseo.sh/ws?serverId={}&role=client&v=2",
                ctx.host_id
            );
            let (socket, _) = tokio_tungstenite::connect_async_with_config(url, None, true).await?;
            let pipe = paseo_relay::stream::connect(socket, key).await?;
            let mut req = "ws://127.0.0.1/ws".into_client_request()?;
            req.headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse()?);
            let (mut ws, _) = tokio_tungstenite::client_async(req, pipe).await?;
            let hello = ClientMsg {
                hello: Some(Hello {
                    protocol: PROTOCOL_VERSION,
                    token: invite.is_some().then(|| token.clone()),
                    invite,
                    ..Default::default()
                }),
                ..Default::default()
            };
            ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
                .await?;
            let next = |ws: tokio_tungstenite::WebSocketStream<_>| async move {
                let mut ws = ws;
                loop {
                    let msg = tokio::time::timeout(Duration::from_secs(10), ws.next()).await?;
                    match msg.ok_or_else(|| anyhow::anyhow!("closed"))?? {
                        Message::Text(t) => {
                            return anyhow::Ok((ws, serde_json::from_str::<Value>(&t)?));
                        }
                        Message::Close(f) => anyhow::bail!("closed: {f:?}"),
                        _ => {}
                    }
                }
            };
            let (back, welcome) = next(ws).await?;
            ws = back;
            assert!(welcome["welcome"].is_object(), "{welcome}");
            println!("round {round}: connected in {:?}", started.elapsed());
            for id in 1..=5 {
                let at = std::time::Instant::now();
                let msg = json!({"id": id, "call": "relay.status.get", "params": {}});
                ws.send(Message::Text(msg.to_string().into())).await?;
                let (back, reply) = next(ws).await?;
                ws = back;
                assert_eq!(reply["id"], id, "{reply}");
                assert!(reply["err"].is_null(), "{reply}");
                println!("  call {id}: {:?}", at.elapsed());
            }
            ws.close(None).await?;
        }
        tokio::time::timeout(Duration::from_secs(5), finish_run(&ctx)).await?;
        Ok(())
    }
}
