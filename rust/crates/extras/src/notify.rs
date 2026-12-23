//! Notifications through ntfy (spec 5.5). Anyone who knows the topic can read
//! it, so a notification carries only provider names, workspace titles
//! and a script name, or an upgrade verdict and short build hashes. Never agent titles (the prompt's first line until
//! renamed), terminal titles (set by programs, often a path), prompt text,
//! output, paths or error messages.
//!
//! The topic is the only secret: whoever knows it reads every notification
//! and can post fake ones. Reading it takes `workspace.read`, as TS push
//! registration does, and when an account that could read it is revoked or
//! loses `workspace.read`, the host where that happened moves every reachable
//! cluster host to a new random topic ([`Notifier::rotate_topic`]).
//!
//! Off by default: nothing is posted until `[notify] enabled = true`, the user
//! runs `notify.test` (opts in this host and every reachable cluster host,
//! stored in the kv table so it survives restarts), or `notify.config.set`
//! turns it on.
//!
//! Tapping a notification opens its `Click` URL. It is an app deep link that
//! expo-router maps onto the app's own routes (`packages/app/src/app/h/...`):
//! `paseo-rs://h/<host>/agent/<agent>` and
//! `paseo-rs://h/<host>/workspace/<workspace>?open=terminal:<terminal>`. The
//! app adapter uses the host id as the app's `serverId`. `paseo-rs` is the
//! Paseo RS app's scheme (`[notify] scheme`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use paseo_core::Permission;
use paseo_core::agent_api::{AgentApi, Listener};
use paseo_core::events::Event;
use paseo_core::protocol::types::{AttentionKind, HostInfo};
use paseo_core::services::WorkspaceService;
use paseo_core::{
    ApiError, ApiResult, Caller, Ctx, Done, Empty, MethodOpts, Registry, internal, lock,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::config::NotifyConfig;

/// The seen check, title lookups and POST of one notification.
type Push = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The agent events that notify.
const AGENT_KINDS: &[&str] = &["agent.finished", "agent.permission", "agent.error"];
/// Repeats of the same notification for one agent or terminal inside this window are dropped.
const DEBOUNCE: Duration = Duration::from_secs(10);
/// A finished, failed or blocked agent is pushed only if its attention item
/// is still open this long after: the app clears a finished or error item at
/// once when the user is looking at the agent, and answering a permission
/// clears its item. An open timeline subscription is no sign of either (the
/// app keeps it after navigating away).
const SEEN_GRACE: Duration = Duration::from_secs(2);
/// Budget for reaching one peer from `notify.test` / `notify.config.set`.
const PEER_TIMEOUT: Duration = Duration::from_secs(2);
const OPT_IN_KEY: &str = "extras.notify_opt_in";
const SETTINGS_KEY: &str = "extras.notify_settings";
const TOPIC_KEY: &str = "extras.ntfy_topic";

pub struct Notifier {
    ctx: Ctx,
    cfg: NotifyConfig,
    http: reqwest::Client,
    last: Mutex<HashMap<String, Instant>>,
    /// `kind:target` (`terminal_waiting:reason:target` for a terminal) to the
    /// attention item last pushed for it. An item keeps its id when raised
    /// again and gets a new one once cleared (read), so the same id still
    /// open means the user has not seen the earlier push.
    pushed: Mutex<HashMap<String, String>>,
    /// The user ran `notify.test` here or on a cluster peer.
    opted_in: AtomicBool,
    /// Set through `notify.config.set`; wins over `[notify]`.
    settings: Mutex<Settings>,
    /// Held across `apply`'s read, patch and store.
    apply_lock: tokio::sync::Mutex<()>,
    /// When `register` ran, before other crates start: agent recovery
    /// records `agent.error` for turns a restart cut off before `spawn` runs,
    /// and a first run follows agent events from here.
    since_ms: i64,
    /// Subscribed in `register`, for the same reason (terminal attention).
    rx: Mutex<Option<tokio::sync::broadcast::Receiver<Event>>>,
}

/// Overrides stored by `notify.config.set`. `None` falls back to `[notify]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    server: Option<String>,
}

struct Message {
    title: &'static str,
    tags: &'static str,
    body: String,
    click: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct TestResult {
    topic: String,
    server: String,
    /// Add this in the ntfy app (or open it in a browser) to receive notifications.
    subscribe_url: String,
    /// Whether agent notifications are on.
    enabled: bool,
}

#[derive(Serialize, JsonSchema)]
struct ConfigView {
    /// This daemon handles upgrade verdicts when enabled. Older hosts omit this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    upgrade_verdicts: bool,
    /// Whether notifications are posted from this host.
    enabled: bool,
    topic: String,
    server: String,
    /// `<server>/<topic>`, as in `notify.test`.
    subscribe_url: String,
    /// Cluster hosts `notify.config.set` could not reach (they keep their old settings).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreached: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
struct SetParams {
    enabled: bool,
    /// ntfy topic (`[-_A-Za-z0-9]{1,64}`); `""` clears the override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    /// ntfy server base URL (`http(s)://host[:port]`); `""` clears the override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct SubscribeUrl {
    /// `https://<server>/<topic>`: opens the topic in any browser; safe to put in a QR code.
    url: String,
    /// `ntfy://<host>/<topic>?display=Paseo` (`&secure=false` for http): the
    /// ntfy Android app subscribes directly when it opens this.
    app_url: String,
    topic: String,
    server: String,
}

pub fn register(
    ctx: &Ctx,
    reg: &mut Registry,
    http: reqwest::Client,
) -> anyhow::Result<Arc<Notifier>> {
    let cfg: NotifyConfig = ctx.config.section("notify")?;
    let opted_in = ctx.db.kv_get_now(OPT_IN_KEY)?.is_some();
    let settings = ctx
        .db
        .kv_get_now(SETTINGS_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let n = Arc::new(Notifier {
        ctx: ctx.clone(),
        cfg,
        http,
        last: Mutex::new(HashMap::new()),
        pushed: Mutex::new(HashMap::new()),
        opted_in: AtomicBool::new(opted_in),
        settings: Mutex::new(settings),
        apply_lock: tokio::sync::Mutex::new(()),
        since_ms: paseo_core::ids::now_ms(),
        rx: Mutex::new(Some(ctx.events.subscribe())),
    });
    let st = n.clone();
    reg.method(
        "notify.test",
        MethodOpts::client("Send a test notification; returns the ntfy topic to subscribe to")
            .permission(Permission::DaemonManage),
        move |_req, _: Empty| {
            let st = st.clone();
            async move {
                let topic = st.topic().await?;
                let body = format!("Notifications from {} work.", st.ctx.host_name);
                st.post(
                    &topic,
                    &Message {
                        title: "Paseo test",
                        tags: "bell",
                        body,
                        click: None,
                    },
                )
                .await
                .inspect_err(|e| {
                    tracing::warn!(kind = "test", "notification failed: {}", e.message)
                })?;
                tracing::info!(kind = "test", "notification sent");
                st.opt_in().await?;
                st.for_peers("notify.opt_in", json!({})).await;
                Ok(TestResult {
                    subscribe_url: st.url(&topic),
                    server: st.server(),
                    topic,
                    enabled: st.enabled(),
                })
            }
        },
    );
    let st = n.clone();
    reg.method(
        "notify.opt_in",
        MethodOpts::internal("Turn agent notifications on (sent by notify.test on a peer)"),
        move |_req, _: Empty| {
            let st = st.clone();
            async move {
                st.opt_in().await?;
                Ok(Done::ok())
            }
        },
    );
    let st = n.clone();
    reg.method(
        "notify.config.get",
        MethodOpts::client("Notification settings of this host: enabled, ntfy topic and server")
            .permission(Permission::WorkspaceRead),
        move |_req, _: Empty| {
            let st = st.clone();
            async move { st.view(vec![]).await }
        },
    );
    let st = n.clone();
    reg.method(
        "notify.config.set",
        MethodOpts::client(
            "Turn notifications on or off and set the ntfy topic or server, here and on every reachable cluster host",
        ).permission(Permission::DaemonManage),
        move |_req, p: SetParams| {
            let st = st.clone();
            async move {
                st.apply(p.clone()).await?;
                let params = serde_json::to_value(&p).map_err(internal)?;
                let unreached = st.for_peers("notify.config.apply", params).await;
                st.view(unreached).await
            }
        },
    );
    let st = n.clone();
    reg.method(
        "notify.config.apply",
        MethodOpts::internal("Store notification settings (sent by notify.config.set on a peer)"),
        move |_req, p: SetParams| {
            let st = st.clone();
            async move {
                st.apply(p).await?;
                Ok(Done::ok())
            }
        },
    );
    let st = n.clone();
    reg.method(
        "notify.subscribe_url",
        MethodOpts::client("ntfy subscribe URLs for this host's topic, for a QR code or link")
            .permission(Permission::WorkspaceRead),
        move |_req, _: Empty| {
            let st = st.clone();
            async move {
                let topic = st.topic().await?;
                let server = st.server();
                Ok(SubscribeUrl {
                    url: st.url(&topic),
                    app_url: app_url(&server, &topic),
                    topic,
                    server,
                })
            }
        },
    );
    let weak = Arc::downgrade(&n);
    ctx.auth.on_account_changed(Arc::new(move |change| {
        // Another host made the change and moved the cluster already.
        if change.local
            && change.may_have_held(Permission::WorkspaceRead)
            && !change.holds(Permission::WorkspaceRead)
            && let Some(n) = weak.upgrade()
        {
            tokio::spawn(async move {
                if let Err(e) = n.rotate_topic().await {
                    tracing::warn!("rotate the ntfy topic: {}", e.message);
                }
            });
        }
        Box::pin(async {})
    }));
    Ok(n)
}

/// ntfy topic names: <https://docs.ntfy.sh/publish/>.
fn valid_topic(t: &str) -> bool {
    (1..=64).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An http(s) base URL. No query or fragment: the topic is appended as a
/// path segment and would otherwise land in one of them.
fn valid_server(s: &str) -> bool {
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    matches!(rest, Some(r) if !r.trim_end_matches('/').is_empty()
        && !r.contains(|c: char| c.is_whitespace() || c == '?' || c == '#'))
}

/// The ntfy Android app's subscribe deep link
/// (<https://docs.ntfy.sh/subscribe/phone/>): `ntfy://<host>/<topic>`.
fn app_url(server: &str, topic: &str) -> String {
    let (rest, secure) = match server.strip_prefix("http://") {
        Some(r) => (r, false),
        None => (server.strip_prefix("https://").unwrap_or(server), true),
    };
    let host = rest.trim_end_matches('/');
    let insecure = if secure { "" } else { "&secure=false" };
    format!("ntfy://{host}/{topic}?display=Paseo{insecure}")
}

/// `encodeURIComponent` for the characters our ids can hold.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The app's workspace path segment (`encodeWorkspaceIdForPathSegment` in
/// packages/app/src/utils/host-routes.ts): the id when URL safe, else `b64_` + base64url.
fn workspace_segment(id: &str) -> String {
    let safe = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'));
    if safe {
        id.to_string()
    } else {
        enc(&format!("b64_{}", B64URL.encode(id)))
    }
}

/// Route `h/[serverId]/agent/[agentId]`: resolves the agent's workspace and opens it.
fn agent_link(scheme: &str, host: &str, agent_id: &str) -> String {
    format!("{scheme}://h/{}/agent/{}", enc(host), enc(agent_id))
}

/// Route `h/[serverId]/workspace/[workspaceId]` with the `terminal:<id>` open intent.
fn terminal_link(scheme: &str, host: &str, workspace_id: &str, terminal_id: &str) -> String {
    format!(
        "{scheme}://h/{}/workspace/{}?open={}",
        enc(host),
        workspace_segment(workspace_id),
        enc(&format!("terminal:{terminal_id}"))
    )
}

/// Only the serving daemon sends the verdict. Labels, installation paths
/// and failure reasons can all contain private, user-supplied text.
pub fn notify_upgrade(ctx: &Ctx, title: &'static str, from: &str, to: &str) {
    let body = format!("{from:.12} → {to:.12} · View host");
    notify_host(ctx, title, body);
}

const OLD_HOLDER: &str = "Agents still run an old build";

/// Agents still run on the old build hours after an update. `busy` holds
/// them up: each one's provider and workspace id. With notifications off,
/// returns the text instead of posting it.
pub async fn notify_old_holder(ctx: &Ctx, busy: &[(String, String)]) -> Option<String> {
    let n = ctx.services.get::<Notifier>()?;
    let mut names = Vec::new();
    for (provider, workspace) in busy {
        let provider = n.provider_name(provider).await;
        names.push(match n.workspace_title(workspace).await {
            Some(w) => format!("{provider} in {w}"),
            None => provider,
        });
    }
    let body = if names.is_empty() {
        "Restart the agent holder to finish the update".to_owned()
    } else {
        format!("Waiting for {}", names.join(", "))
    };
    if !n.enabled() {
        return Some(format!("{OLD_HOLDER}. {body}"));
    }
    notify_host(ctx, OLD_HOLDER, format!("{body} · View host"));
    None
}

/// Opens this host's Daemon settings when tapped.
fn notify_host(ctx: &Ctx, title: &'static str, body: String) {
    let Some(n) = ctx.services.get::<Notifier>() else {
        return;
    };
    if !n.enabled() {
        return;
    }
    let message = Message {
        title,
        tags: "package",
        body,
        click: Some(format!(
            "{}://settings/hosts/{}/daemon",
            n.cfg.scheme,
            enc(&ctx.host_id)
        )),
    };
    tokio::spawn(async move {
        let result = match n.topic().await {
            Ok(topic) if n.enabled() => n.post(&topic, &message).await,
            Ok(_) => return,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!("host notification failed: {}", e.message);
        }
    });
}

impl Notifier {
    fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// `notify.config.set`, else `[notify] enabled`, else whether `notify.test` ran.
    fn enabled(&self) -> bool {
        self.settings()
            .enabled
            .or(self.cfg.enabled)
            .unwrap_or_else(|| self.opted_in.load(Ordering::Relaxed))
    }

    fn server(&self) -> String {
        self.settings()
            .server
            .unwrap_or_else(|| self.cfg.server.clone())
            .trim_end_matches('/')
            .to_string()
    }

    async fn opt_in(&self) -> ApiResult<()> {
        self.ctx
            .db
            .kv_set(OPT_IN_KEY, "1")
            .await
            .map_err(internal)?;
        self.opted_in.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Validate and store `notify.config.set` params on this host.
    async fn apply(&self, p: SetParams) -> ApiResult<()> {
        let clean = |v: Option<String>| v.map(|s| s.trim().to_string());
        let (topic, server) = (clean(p.topic), clean(p.server));
        if let Some(t) = topic.as_deref().filter(|t| !t.is_empty())
            && !valid_topic(t)
        {
            return Err(ApiError::bad_request(
                "topic must be 1-64 letters, digits, '-' or '_'",
            ));
        }
        if let Some(s) = server.as_deref().filter(|s| !s.is_empty())
            && !valid_server(s)
        {
            return Err(ApiError::bad_request(
                "server must be an http:// or https:// URL",
            ));
        }
        // Read, patch and store as one step: two concurrent sets would
        // otherwise each patch the same old settings and one change is lost.
        let _held = self.apply_lock.lock().await;
        let mut next = self.settings();
        next.enabled = Some(p.enabled);
        // Absent = unchanged, "" = back to `[notify]` / the cluster topic.
        if let Some(t) = topic {
            next.topic = Some(t).filter(|t| !t.is_empty());
        }
        if let Some(s) = server {
            next.server = Some(s.trim_end_matches('/').to_string()).filter(|s| !s.is_empty());
        }
        let raw = serde_json::to_string(&next).map_err(internal)?;
        self.ctx
            .db
            .kv_set(SETTINGS_KEY, raw)
            .await
            .map_err(internal)?;
        tracing::info!(
            enabled = p.enabled,
            custom_topic = next.topic.is_some(),
            custom_server = next.server.is_some(),
            "notification settings saved"
        );
        *lock(&self.settings) = next;
        Ok(())
    }

    async fn view(&self, unreached: Vec<String>) -> ApiResult<ConfigView> {
        let topic = self.topic().await?;
        Ok(ConfigView {
            upgrade_verdicts: true,
            enabled: self.enabled(),
            subscribe_url: self.url(&topic),
            server: self.server(),
            topic,
            unreached,
        })
    }

    /// Best effort: the phone follows one topic for the whole cluster. Returns
    /// the reachable-looking hosts the call failed on (unreachable ones too).
    async fn for_peers(&self, method: &str, params: Value) -> Vec<String> {
        let Ok(hosts) = self
            .ctx
            .call_internal::<Vec<HostInfo>>("host.list", Value::Null)
            .await
        else {
            return vec![];
        };
        let mut failed = vec![];
        for h in hosts.into_iter().filter(|h| h.id != self.ctx.host_id) {
            if !h.reachable {
                failed.push(h.id);
                continue;
            }
            let call = self
                .ctx
                .call(&Caller::Internal, Some(&h.id), method, params.clone());
            if !matches!(tokio::time::timeout(PEER_TIMEOUT, call).await, Ok(Ok(_))) {
                tracing::warn!(host_id = %h.id, "{method} on peer failed");
                failed.push(h.id);
            }
        }
        failed
    }

    fn url(&self, topic: &str) -> String {
        format!("{}/{topic}", self.server())
    }

    /// Move to a new random topic after an account that could read the old
    /// one lost it. The old topic gets one last notification telling its
    /// subscribers to subscribe again from the settings, which show the new
    /// one. A topic this host generated is replaced where it is kept; any
    /// other (set with `notify.config.set`, the cluster's, `[notify] topic`)
    /// is overridden with `notify.config.set`'s setting on this host and
    /// every reachable cluster host. A host that cannot be reached keeps the
    /// old topic.
    async fn rotate_topic(&self) -> ApiResult<()> {
        let old = self.topic().await?;
        if self.enabled() {
            let notice = Message {
                title: "Paseo notifications moved",
                tags: "bell",
                body: "Subscribe again from Paseo's notification settings.".into(),
                click: None,
            };
            if let Err(e) = self.post(&old, &notice).await {
                tracing::warn!("ntfy topic notice failed: {}", e.message);
            }
        }
        let topic = format!("paseo-{}", paseo_core::ids::secret(16));
        let generated = self.ctx.db.kv_get(TOPIC_KEY).await.map_err(internal)?;
        if generated.as_deref() == Some(old.as_str()) {
            self.ctx
                .db
                .kv_set(TOPIC_KEY, topic)
                .await
                .map_err(internal)?;
            tracing::info!("ntfy topic rotated after an account change");
            return Ok(());
        }
        let p = SetParams {
            enabled: self.enabled(),
            topic: Some(topic),
            server: None,
        };
        self.apply(p.clone()).await?;
        let params = serde_json::to_value(&p).map_err(internal)?;
        let unreached = self.for_peers("notify.config.apply", params).await;
        tracing::info!(
            unreached = unreached.len(),
            "ntfy topic rotated after an account change"
        );
        Ok(())
    }

    /// The topic set with `notify.config.set`; else the cluster's, so every
    /// host posts to the one the phone follows; else `[notify] topic`; else a
    /// random secret kept in the database.
    async fn topic(&self) -> ApiResult<String> {
        if let Some(t) = self.settings().topic {
            return Ok(t);
        }
        if let Ok(v) = self
            .ctx
            .call_internal::<Value>("cluster.get", Value::Null)
            .await
            && let Some(t) = v
                .get("ntfy_topic")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
        {
            return Ok(t.to_string());
        }
        if let Some(t) = self.cfg.topic.clone().filter(|t| !t.is_empty()) {
            return Ok(t);
        }
        self.ctx
            .db
            .kv_get_or_insert_with(TOPIC_KEY, || {
                format!("paseo-{}", paseo_core::ids::secret(16))
            })
            .await
            .map_err(internal)
    }

    async fn post(&self, topic: &str, m: &Message) -> ApiResult<()> {
        let mut req = self
            .http
            .post(self.url(topic))
            .header("Title", m.title)
            .header("Tags", m.tags)
            .body(m.body.clone());
        if let Some(c) = &m.click {
            req = req.header("Click", c);
        }
        let resp = req
            .send()
            .await
            // Without the URL: its path is the topic, which anyone can subscribe to.
            .map_err(|e| {
                ApiError::unavailable(format!("ntfy request failed: {}", e.without_url()))
            })?;
        if !resp.status().is_success() {
            return Err(ApiError::unavailable(format!(
                "ntfy returned {}",
                resp.status()
            )));
        }
        Ok(())
    }

    /// Listen until the daemon stops, starting from the events since
    /// `register`. Agent events come through the agent interface, wherever
    /// the runtime runs, and each is pushed once across daemon restarts and
    /// replacements; terminal attention comes from this daemon's event bus.
    pub fn spawn(self: Arc<Self>) {
        let n = self.clone();
        paseo_core::agent_api::follow(
            &self.ctx,
            Listener::durable("notify", AGENT_KINDS).since(self.since_ms),
            move |ev| {
                let ev = Event {
                    kind: ev.kind,
                    data: ev.data,
                };
                n.clone().on_event(ev).unwrap_or_else(|| Box::pin(async {}))
            },
        );
        let mut rx = lock(&self.rx)
            .take()
            .unwrap_or_else(|| self.ctx.events.subscribe());
        let cancel = self.ctx.cancel.clone();
        tokio::spawn(async move {
            loop {
                let ev = tokio::select! {
                    _ = cancel.cancelled() => return,
                    ev = rx.recv() => ev,
                };
                match ev {
                    // Agent events come from `follow` above.
                    Ok(ev) if ev.kind.starts_with("agent.") => {}
                    Ok(ev) => {
                        if let Some(push) = self.clone().on_event(ev) {
                            tokio::spawn(push);
                        }
                    }
                    Err(RecvError::Lagged(n)) => tracing::warn!("notifier skipped {n} events"),
                    Err(RecvError::Closed) => return,
                }
            }
        });
    }

    /// Filters synchronously (watched, debounce) so ordering is stable; the
    /// returned push does the seen check, the title lookups and the POST.
    fn on_event(self: Arc<Self>, ev: Event) -> Option<Push> {
        let data = ev.data.clone();
        let str_at = move |k: &str| data.get(k).and_then(Value::as_str).map(String::from);
        let terminal = ev.kind == "attention.raised"
            && ev.data.get("kind").and_then(Value::as_str) == Some("terminal_waiting");
        let (title, tags) = match ev.kind.as_str() {
            "agent.finished" => ("Agent finished", "white_check_mark"),
            "agent.permission" => ("Permission needed", "lock"),
            "agent.error" => ("Agent error", "x"),
            // `reason` tells a finished command from one waiting on input.
            _ if terminal => match ev.data.get("reason").and_then(Value::as_str) {
                Some("finished") => ("Terminal finished", "white_check_mark"),
                Some("needs_input") => ("Terminal needs input", "keyboard"),
                _ => ("Terminal waiting", "keyboard"),
            },
            _ => return None,
        };
        if !self.enabled() {
            return None;
        }
        let target = if terminal {
            str_at("target")
        } else {
            str_at("agent_id")
        };
        let target = target?;
        // A terminal's item is reused when its reason changes, so the reason
        // is part of the key: finished then needs_input is two pushes.
        let key = if terminal {
            let reason = ev.data.get("reason").and_then(Value::as_str);
            format!("terminal_waiting:{}", reason.unwrap_or("waiting"))
        } else {
            ev.kind.clone()
        };
        let seen_kind = match ev.kind.as_str() {
            "agent.finished" => Some(AttentionKind::AgentFinished),
            "agent.error" => Some(AttentionKind::AgentError),
            "agent.permission" => Some(AttentionKind::PermissionPending),
            _ => None,
        };
        let push_key = format!("{key}:{target}");
        // Agents wait for their attention item instead (see SEEN_GRACE).
        if (terminal && self.ctx.is_watched(&target)) || !self.debounce(&push_key) {
            return None;
        }
        Some(Box::pin(async move {
            // The attention item this push is for: the raised one for a
            // terminal, the open one after the grace for an agent.
            let item = match seen_kind {
                Some(kind) => {
                    tokio::time::sleep(SEEN_GRACE).await;
                    let Ok(open) = paseo_core::attention::list(&self.ctx).await else {
                        return;
                    };
                    let ids: std::collections::HashSet<&str> =
                        open.iter().map(|a| a.id.as_str()).collect();
                    lock(&self.pushed).retain(|_, id| ids.contains(id.as_str()));
                    match open.iter().find(|a| a.kind == kind && a.target == target) {
                        Some(a) => a.id.clone(),
                        None => return,
                    }
                }
                None => str_at("id").unwrap_or_default(),
            };
            // Once per unread item: still open since the last push, skip.
            if !item.is_empty() {
                let mut pushed = lock(&self.pushed);
                if pushed.get(&push_key) == Some(&item) {
                    tracing::debug!(kind = %key, target = %target, "already notified, unread");
                    return;
                }
                pushed.insert(push_key, item);
            }
            let (body, click) = if terminal {
                // Never the terminal's title: programs set it, and it often
                // holds a path or file name (`user@host: ~/src`, `vim a.rs`).
                let ws = str_at("workspace_id").unwrap_or_default();
                let name = self
                    .script_name(&ws, &target)
                    .await
                    .unwrap_or_else(|| "Terminal".into());
                let body = match self.workspace_title(&ws).await {
                    Some(w) => format!("{name} in {w}"),
                    None => name,
                };
                let click = terminal_link(&self.cfg.scheme, &self.ctx.host_id, &ws, &target);
                (body, click)
            } else {
                // Never the event's or agent's `title`: a permission title is
                // the tool call, and an agent title is the prompt's first line
                // until it is renamed (or never, with no LLM key).
                let ws = str_at("workspace_id");
                let body = self.body(&ev.kind, &target, ws).await;
                (
                    body,
                    agent_link(&self.cfg.scheme, &self.ctx.host_id, &target),
                )
            };
            let res = match self.topic().await {
                Ok(topic) => {
                    self.post(
                        &topic,
                        &Message {
                            title,
                            tags,
                            body,
                            click: Some(click),
                        },
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => tracing::info!(kind = %key, target = %target, "notification sent"),
                Err(e) => {
                    tracing::warn!(kind = %key, target = %target, "notification failed: {}", e.message)
                }
            }
        }))
    }

    fn debounce(&self, key: &str) -> bool {
        let mut last = lock(&self.last);
        let now = Instant::now();
        last.retain(|_, at| now.duration_since(*at) < DEBOUNCE);
        if last.contains_key(key) {
            return false;
        }
        last.insert(key.to_string(), now);
        true
    }

    /// The workspace script terminal `terminal_id` runs, if it runs one.
    async fn script_name(&self, workspace_id: &str, terminal_id: &str) -> Option<String> {
        let list: Value = self
            .ctx
            .call_internal(
                "terminal.list",
                json!({"workspace_id": (!workspace_id.is_empty()).then_some(workspace_id)}),
            )
            .await
            .ok()?;
        list.as_array()?
            .iter()
            .find(|t| t.get("id").and_then(Value::as_str) == Some(terminal_id))?
            .get("script")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    async fn workspace_title(&self, workspace_id: &str) -> Option<String> {
        if workspace_id.is_empty() {
            return None;
        }
        let svc = self.ctx.services.get::<dyn WorkspaceService>()?;
        let ws = svc.get(workspace_id).await.ok()?;
        Some(ws.title).filter(|t| !t.is_empty())
    }

    /// `<provider> finished in <workspace title>`: the provider's display
    /// name and the workspace title, never the agent's title.
    async fn body(&self, kind: &str, agent_id: &str, workspace_id: Option<String>) -> String {
        let agent = self.ctx.agent_get(&Caller::Internal, agent_id).await.ok();
        let field = |f: fn(&paseo_core::agent_api::AgentView) -> &str| {
            agent
                .as_ref()
                .map(f)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        let workspace_id = workspace_id
            .filter(|w| !w.is_empty())
            .or_else(|| field(|a| &a.workspace_id));
        let provider = match field(|a| &a.provider) {
            Some(p) => self.provider_name(&p).await,
            None => "Agent".into(),
        };
        let workspace = match &workspace_id {
            Some(w) => self.workspace_title(w).await,
            None => None,
        };
        agent_body(kind, &provider, workspace.as_deref())
    }

    /// The provider's display name from `provider.list`, else its id.
    async fn provider_name(&self, id: &str) -> String {
        let list = self
            .ctx
            .call_internal::<Vec<Value>>("provider.list", json!({"probe": false}))
            .await
            .unwrap_or_default();
        list.iter()
            .find(|p| p["id"] == id)
            .and_then(|p| p["name"].as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(id)
            .to_string()
    }
}

fn agent_body(kind: &str, provider: &str, workspace: Option<&str>) -> String {
    let what = match kind {
        "agent.permission" => "needs permission",
        "agent.error" => "hit an error",
        _ => "finished",
    };
    match workspace {
        Some(w) => format!("{provider} {what} in {w}"),
        None => format!("{provider} {what}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::config::Config;
    use paseo_core::db::Db;

    #[tokio::test]
    async fn random_topic_is_persisted_and_debounce_holds() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        let n = register(&ctx, &mut reg, reqwest::Client::new())?;
        ctx.install_registry(reg);
        let a = n.topic().await?;
        assert!(a.starts_with("paseo-") && a.len() > 30);
        assert_eq!(n.topic().await?, a);
        assert!(n.debounce("agent.finished:agt_1"));
        assert!(!n.debounce("agent.finished:agt_1"));
        assert!(n.debounce("agent.error:agt_1"));

        // Off until opted in; the opt-in survives a restart.
        assert!(!n.enabled());
        n.opt_in().await?;
        assert!(n.enabled());
        let mut reg = ctx.new_registry();
        assert!(register(&ctx, &mut reg, reqwest::Client::new())?.enabled());
        Ok(())
    }

    /// A target is pushed once per unread attention item: past the debounce,
    /// a repeat while the earlier item is still open stays quiet; once the
    /// item is cleared (read), the next one pushes again.
    #[tokio::test]
    async fn one_push_per_unread_item() -> anyhow::Result<()> {
        use paseo_core::attention;
        let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
        let clicks: Arc<Mutex<Vec<String>>> = Arc::default();
        let (b, c) = (bodies.clone(), clicks.clone());
        let app = axum::Router::new().fallback(
            move |headers: axum::http::HeaderMap, body: bytes::Bytes| {
                let (b, c) = (b.clone(), c.clone());
                async move {
                    lock(&b).push(String::from_utf8_lossy(&body).into_owned());
                    let click = headers.get("click").and_then(|v| v.to_str().ok());
                    lock(&c).push(click.unwrap_or_default().to_string());
                    "{}"
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n"),
        )?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        paseo_core::agent_api::register_events(&mut reg);
        let n = register(&ctx, &mut reg, reqwest::Client::new())?;
        ctx.install_registry(reg);
        n.clone().spawn();
        let wait_for = |count: usize| {
            let bodies = bodies.clone();
            async move {
                for _ in 0..200 {
                    if lock(&bodies).len() >= count {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                anyhow::bail!("{count} pushes expected: {:?}", lock(&bodies))
            }
        };
        let finish = |agent: &'static str| {
            let ctx = ctx.clone();
            async move {
                attention::raise(&ctx, AttentionKind::AgentFinished, agent, "", "").await?;
                paseo_core::agent_api::record(
                    &ctx,
                    agent,
                    "agent.finished",
                    json!({"agent_id": agent}),
                )
                .await;
                anyhow::Ok(())
            }
        };
        let waiting = |terminal: &'static str| {
            let ctx = ctx.clone();
            async move { attention::raise(&ctx, AttentionKind::TerminalWaiting, terminal, "", "").await }
        };
        // Stands in for the debounce window running out.
        let expire_debounce = || lock(&n.last).clear();

        finish("agt_1").await?;
        waiting("trm_1").await?;
        wait_for(2).await?;
        expire_debounce();
        // Raised again, never read: the same items, no new push.
        finish("agt_1").await?;
        waiting("trm_1").await?;
        tokio::time::sleep(SEEN_GRACE + Duration::from_millis(500)).await;
        // Read, then raised: new items, pushed.
        expire_debounce();
        attention::clear(&ctx, None, Some("agt_1".into()), None).await?;
        attention::clear(&ctx, None, Some("trm_1".into()), None).await?;
        finish("agt_1").await?;
        waiting("trm_1").await?;
        wait_for(4).await?;
        tokio::time::sleep(SEEN_GRACE + Duration::from_millis(500)).await;
        assert_eq!(lock(&bodies).len(), 4, "{:?}", lock(&bodies));
        // The default scheme opens the Paseo RS app (scheme `paseo-rs` in
        // packages/app/app.config.js), not the Paseo app.
        for click in lock(&clicks).iter() {
            assert!(click.starts_with("paseo-rs://h/"), "{click}");
        }
        ctx.cancel.cancel();
        Ok(())
    }

    /// Agent recovery runs before `extras::start` and emits `agent.error`
    /// for turns a restart cut off; the notifier must still push those.
    #[tokio::test]
    async fn pushes_events_emitted_before_spawn() -> anyhow::Result<()> {
        use paseo_core::attention;
        let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
        let b = bodies.clone();
        let app = axum::Router::new().fallback(move |body: bytes::Bytes| {
            let b = b.clone();
            async move {
                lock(&b).push(String::from_utf8_lossy(&body).into_owned());
                "{}"
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n"),
        )?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        paseo_core::agent_api::register_events(&mut reg);
        let n = register(&ctx, &mut reg, reqwest::Client::new())?;
        ctx.install_registry(reg);
        attention::raise(&ctx, AttentionKind::AgentError, "agt_1", "", "").await?;
        paseo_core::agent_api::record(&ctx, "agt_1", "agent.error", json!({"agent_id": "agt_1"}))
            .await;
        n.clone().spawn();
        for _ in 0..200 {
            if !lock(&bodies).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(lock(&bodies).len(), 1, "{:?}", lock(&bodies));
        assert!(
            lock(&bodies)[0].contains("hit an error"),
            "{:?}",
            lock(&bodies)
        );
        ctx.cancel.cancel();
        Ok(())
    }

    #[test]
    fn links_match_the_app_routes() {
        assert_eq!(
            agent_link("paseo", "hst_1", "agt_2"),
            "paseo://h/hst_1/agent/agt_2"
        );
        assert_eq!(
            agent_link("paseo", "my host", "a/b"),
            "paseo://h/my%20host/agent/a%2Fb"
        );
        assert_eq!(
            terminal_link("paseo", "hst_1", "wks_3", "trm_4"),
            "paseo://h/hst_1/workspace/wks_3?open=terminal%3Atrm_4"
        );
        // Same as the app's encodeWorkspaceIdForPathSegment("/a b").
        assert_eq!(workspace_segment("/a b"), "b64_L2EgYg");
        assert_eq!(
            app_url("https://ntfy.sh/", "t1"),
            "ntfy://ntfy.sh/t1?display=Paseo"
        );
        assert_eq!(
            app_url("http://10.0.0.2:8080", "t1"),
            "ntfy://10.0.0.2:8080/t1?display=Paseo&secure=false"
        );
        assert!(valid_topic("paseo-abc_1") && !valid_topic("a b") && !valid_topic(""));
        assert!(valid_server("https://ntfy.example.com") && !valid_server("ntfy.sh"));
        assert!(valid_server("https://ntfy.example.com/base/"));
        for bad in ["https://ntfy.sh#x", "https://ntfy.sh/?a=b", "http://h/p?"] {
            assert!(!valid_server(bad), "{bad}");
        }
    }
}
