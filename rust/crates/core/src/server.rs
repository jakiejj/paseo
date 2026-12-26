use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::Permission;
use crate::progress::{Progress, Tracked};
use anyhow::Context as _;
use axum::Extension;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use paseo_protocol::codec::{ChannelCodecs, Codec, ENCODER_IDLE};
use paseo_protocol::{
    ApiError, CONTROL_CHANNEL, ClientMsg, Frame, PROTOCOL_VERSION, ServerMsg, Welcome, code,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_util::task::TaskTracker;

use crate::auth::TokenInfo;
use crate::registry::{Caller, ConnHandle, Empty, MethodInfo, MethodOpts, Registry, SubEvent};
use crate::{ApiResult, Ctx, internal};

pub(crate) mod diagnostics;
mod machine_kind;

pub const TOKEN_COOKIE: &str = "paseo_token";
pub const SECURE_TOKEN_COOKIE: &str = "__Host-paseo_token";

pub const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
pub const CLOSE_NO_HELLO: u16 = 4001;
pub const CLOSE_TOKEN_REVOKED: u16 = 4003;
pub const CLOSE_EVICTED: u16 = 4401;
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
#[cfg(not(test))]
const CONN_IDLE: Duration = IDLE_TIMEOUT;
#[cfg(test)]
const CONN_IDLE: Duration = Duration::from_millis(500);
pub const MAX_CALLS_IN_FLIGHT: usize = 64;
pub const MAX_SUBSCRIPTIONS: usize = 256;
pub const MAX_DECODERS: usize = 16;
const COOKIE_MAX_AGE_SECS: u64 = 30 * 24 * 3600;
const REVOKE_GRACE: Duration = Duration::from_secs(2);

pub const SOCKET_FILE: &str = "paseo.sock";
pub const LOCAL_CALLER: &str = "local";

pub async fn serve(ctx: Ctx) -> anyhow::Result<()> {
    let mut listeners = Vec::new();
    for a in ctx.config.server.listen.addrs() {
        let listener = tokio::net::TcpListener::bind(a)
            .await
            .with_context(|| format!("listen on {a}"))?;
        let addr = listener.local_addr()?;
        tracing::info!("listening on {addr}");
        if !is_private_ip(addr.ip()) {
            tracing::warn!(
                "listening on {addr}, which is neither loopback, Tailscale nor a private LAN \
                 address: traffic, tokens included, is unencrypted; put the daemon behind \
                 a tunnel (ET, ssh -L, Tailscale) or a TLS proxy"
            );
        }
        listeners.push(listener);
    }
    futures::future::try_join_all(listeners.into_iter().map(|l| serve_on(ctx.clone(), l))).await?;
    Ok(())
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments()[0];
            v6.is_loopback() || (seg & 0xfe00) == 0xfc00 || (seg & 0xffc0) == 0xfe80
        }
    }
}

pub async fn serve_on(ctx: Ctx, listener: tokio::net::TcpListener) -> anyhow::Result<()> {
    if let Ok(addr) = listener.local_addr() {
        ctx.add_listening(addr);
    }
    let app = router(ctx.clone());
    let cancel = ctx.cancel.clone();
    axum::serve(
        TrackedListener(listener),
        app.into_make_service_with_connect_info::<Peer>(),
    )
    .with_graceful_shutdown(async move { cancel.cancelled().await })
    .await?;
    Ok(())
}

#[cfg(unix)]
pub async fn serve_unix(ctx: Ctx, path: &std::path::Path) -> anyhow::Result<()> {
    let listener = bind_unix(path).await?;
    let res = serve_unix_on(ctx, listener).await;
    let _ = std::fs::remove_file(path);
    res
}

#[cfg(unix)]
pub async fn serve_unix_on(ctx: Ctx, listener: tokio::net::UnixListener) -> anyhow::Result<()> {
    let owner = rustix::process::getuid().as_raw();
    if let Ok(addr) = listener.local_addr()
        && let Some(p) = addr.as_pathname()
    {
        tracing::info!("listening on {}", p.display());
    }
    let app = router(ctx.clone());
    let cancel = ctx.cancel.clone();
    axum::serve(
        UnixTrackedListener { listener, owner },
        app.into_make_service_with_connect_info::<Peer>(),
    )
    .with_graceful_shutdown(async move { cancel.cancelled().await })
    .await?;
    Ok(())
}

#[cfg(unix)]
pub async fn bind_unix(path: &std::path::Path) -> anyhow::Result<tokio::net::UnixListener> {
    if path.exists() {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            anyhow::bail!("{} is in use by another daemon", path.display());
        }
        std::fs::remove_file(path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("listen on {}", path.display()))?;
    crate::fsutil::restrict(path, 0o600)?;
    Ok(listener)
}

#[cfg(unix)]
struct UnixTrackedListener {
    listener: tokio::net::UnixListener,
    owner: u32,
}

#[cfg(unix)]
impl axum::serve::Listener for UnixTrackedListener {
    type Io = Tracked<tokio::net::UnixStream>;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((s, addr)) => {
                    let peer = s.peer_cred().ok().map(|c| c.uid());
                    if peer.is_some_and(|p| p == self.owner || p == 0) {
                        return (Tracked::new(s), addr);
                    }
                    tracing::warn!(peer_uid = ?peer, "local socket: refused another user");
                }
                Err(e) => {
                    tracing::warn!("local socket accept: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

#[cfg(unix)]
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, UnixTrackedListener>>
    for Peer
{
    fn connect_info(s: axum::serve::IncomingStream<'_, UnixTrackedListener>) -> Self {
        Self {
            addr: "local socket".into(),
            local: true,
            progress: s.io().progress().clone(),
        }
    }
}

struct TrackedListener(tokio::net::TcpListener);

impl axum::serve::Listener for TrackedListener {
    type Io = Tracked;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Tracked, SocketAddr) {
        let (tcp, addr) = axum::serve::Listener::accept(&mut self.0).await;
        let _ = tcp.set_nodelay(true);
        (Tracked::new(tcp), addr)
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

#[derive(Clone)]
pub struct Peer {
    pub addr: String,
    pub local: bool,
    progress: Progress,
}

impl Peer {
    pub fn is_loopback(&self) -> bool {
        self.local
            || self
                .addr
                .parse::<SocketAddr>()
                .is_ok_and(|a| a.ip().to_canonical().is_loopback())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TrackedListener>>
    for Peer
{
    fn connect_info(s: axum::serve::IncomingStream<'_, TrackedListener>) -> Self {
        Self {
            addr: s.remote_addr().to_string(),
            local: false,
            progress: s.io().progress().clone(),
        }
    }
}

pub trait ByteStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> ByteStream for T {}

pub type BoxedStream = Box<dyn ByteStream>;

pub async fn serve_streams(
    ctx: Ctx,
    streams: mpsc::Receiver<(BoxedStream, String)>,
) -> anyhow::Result<()> {
    let app = router(ctx.clone());
    let cancel = ctx.cancel.clone();
    axum::serve(
        StreamListener(streams),
        app.into_make_service_with_connect_info::<Peer>(),
    )
    .with_graceful_shutdown(async move { cancel.cancelled().await })
    .await?;
    Ok(())
}

struct StreamListener(mpsc::Receiver<(BoxedStream, String)>);

impl axum::serve::Listener for StreamListener {
    type Io = Tracked<BoxedStream>;
    type Addr = String;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.0.recv().await {
            Some((stream, label)) => (Tracked::new(stream), label),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok("relay".into())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, StreamListener>>
    for Peer
{
    fn connect_info(s: axum::serve::IncomingStream<'_, StreamListener>) -> Self {
        Self {
            addr: format!("relay:{}", s.remote_addr()),
            local: false,
            progress: s.io().progress().clone(),
        }
    }
}

pub fn router(ctx: Ctx) -> axum::Router {
    let mut app = axum::Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(|| async { "ok" }))
        .route("/login", get(login_page).post(login))
        .with_state(ctx.clone());
    for r in ctx.registry().routes.iter() {
        app = app.merge(r.clone());
    }
    if let Some(root) = &ctx.config.server.web_root {
        app = app.fallback_service(web_ui(root));
    }
    app
}

const WEB_FILE_DIRS: [&str; 2] = ["/_expo/static", "/assets"];

const NO_SPA_PREFIXES: [&str; 3] = ["/api", "/mcp", "/.well-known"];

async fn no_spa_for_api(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path();
    let api = NO_SPA_PREFIXES
        .iter()
        .any(|p| path == *p || path.strip_prefix(p).is_some_and(|r| r.starts_with('/')));
    if api {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(req).await
}

fn web_ui(root: &std::path::Path) -> axum::Router {
    use tower_http::services::{ServeDir, ServeFile};
    let mut app = axum::Router::new();
    for dir in WEB_FILE_DIRS {
        app = app.nest_service(dir, ServeDir::new(root.join(&dir[1..])));
    }
    app.fallback_service(ServeDir::new(root).fallback(ServeFile::new(root.join("index.html"))))
        .layer(axum::middleware::from_fn(no_spa_for_api))
        .layer(axum::middleware::from_fn(web_cache_headers))
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(GzipCache::default()),
            gzip_web,
        ))
}

struct GzipCache {
    entries: Mutex<HashMap<(String, u64, String), Bytes>>,
    busy: tokio::sync::Semaphore,
}

impl Default for GzipCache {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            busy: tokio::sync::Semaphore::new(1),
        }
    }
}

const GZIP_CACHE_MAX: usize = 128 << 20;
const GZIP_HASHED_MAX: u64 = 64 << 20;
const GZIP_OTHER_MAX: u64 = 1 << 20;
const GZIP_MIN: u64 = 1024;

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|e| {
            let mut parts = e.split(';').map(str::trim);
            parts.next() == Some("gzip")
                && parts.all(|p| {
                    p.strip_prefix("q=")
                        .is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0))
                })
        })
}

fn compressible(headers: &HeaderMap) -> bool {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    ct.starts_with("text/")
        || ct.starts_with("application/javascript")
        || ct.starts_with("application/json")
        || ct.starts_with("application/xml")
        || ct.starts_with("application/wasm")
        || ct.starts_with("image/svg+xml")
}

fn gzip(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(raw)?;
    enc.finish()
}

async fn gzip_web(
    State(cache): State<Arc<GzipCache>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if req.method() != axum::http::Method::GET
        || req.headers().contains_key(header::RANGE)
        || !accepts_gzip(req.headers())
    {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if !plain_web_path(&path) {
        return next.run(req).await;
    }
    req.headers_mut().remove(header::ACCEPT_ENCODING);
    let res = next.run(req).await;
    let len = res
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let Some(len) = len else { return res };
    let hashed = is_hashed_web_file(&path);
    let max = if hashed {
        GZIP_HASHED_MAX
    } else {
        GZIP_OTHER_MAX
    };
    if res.status() != StatusCode::OK || len < GZIP_MIN || len > max || !compressible(res.headers())
    {
        return res;
    }
    let modified = res
        .headers()
        .get(header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let key = hashed.then(|| (path.to_ascii_lowercase(), len, modified));
    let cached = || {
        key.as_ref()
            .and_then(|k| crate::lock(&cache.entries).get(k).cloned())
    };
    let (mut parts, body) = res.into_parts();
    let gz = match cached() {
        Some(gz) => gz,
        None => {
            let Ok(_permit) = cache.busy.acquire().await else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            match cached() {
                Some(gz) => gz,
                None => {
                    let raw = match axum::body::to_bytes(body, max as usize).await {
                        Ok(b) => b,
                        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    };
                    let gz = match tokio::task::spawn_blocking(move || gzip(&raw)).await {
                        Ok(Ok(gz)) => Bytes::from(gz),
                        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    };
                    if let Some(k) = key {
                        let mut entries = crate::lock(&cache.entries);
                        if entries.values().map(Bytes::len).sum::<usize>() + gz.len()
                            > GZIP_CACHE_MAX
                        {
                            entries.clear();
                        }
                        entries.insert(k, gz.clone());
                    }
                    gz
                }
            }
        }
    };
    let h = &mut parts.headers;
    h.remove(header::ACCEPT_RANGES);
    h.insert(
        header::CONTENT_ENCODING,
        header::HeaderValue::from_static("gzip"),
    );
    h.insert(header::CONTENT_LENGTH, header::HeaderValue::from(gz.len()));
    h.append(
        header::VARY,
        header::HeaderValue::from_static("accept-encoding"),
    );
    Response::from_parts(parts, axum::body::Body::from(gz))
}

fn plain_web_path(path: &str) -> bool {
    !path.contains('%') && !path.contains("//") && !path.split('/').any(|s| s == "." || s == "..")
}

fn is_hashed_web_file(path: &str) -> bool {
    if path.starts_with("/_expo/static/") {
        return true;
    }
    path.starts_with("/assets/")
        && path.rsplit('/').next().is_some_and(|name| {
            name.split(['.', '@'])
                .any(|seg| seg.len() == 32 && seg.bytes().all(|b| b.is_ascii_hexdigit()))
        })
}

async fn web_cache_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let hashed = is_hashed_web_file(req.uri().path());
    let mut res = next.run(req).await;
    let value = if hashed && res.status().is_success() {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(value),
    );
    res
}

fn token_candidates(headers: &HeaderMap, query: Option<&str>) -> Vec<String> {
    let mut out = vec![];
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(t) = v.strip_prefix("Bearer ")
    {
        out.push(t.trim().to_string());
    }
    for c in headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        for kv in c.split(';') {
            if let Some((k, v)) = kv.trim().split_once('=')
                && (k == SECURE_TOKEN_COOKIE || k == TOKEN_COOKIE)
            {
                out.push(v.to_string());
            }
        }
    }
    out.extend(query.map(String::from));
    out
}

fn host_only(h: &str) -> String {
    let h = h.trim();
    let bare = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if h.matches(':').count() == 1 {
        h.split(':').next().unwrap_or(h)
    } else {
        h
    };
    bare.trim_end_matches('.').to_ascii_lowercase()
}

fn port_of(h: &str) -> &str {
    let h = h.trim();
    let after = match h.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or("", |(_, p)| p),
        None if h.matches(':').count() == 1 => h.split_once(':').map_or("", |(_, p)| p),
        None => "",
    };
    after.strip_prefix(':').unwrap_or(after)
}

fn is_loopback_name(h: &str) -> bool {
    h == "localhost" || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn same_origin_host(ctx: &Ctx, origin_host: &str, host: &str) -> bool {
    if origin_host.eq_ignore_ascii_case(host) {
        return true;
    }
    let (o, h) = (host_only(origin_host), host_only(host));
    let listen = ctx.config.server.listen.addrs();
    listen.iter().any(|a| is_loopback_name(&host_only(a)))
        && is_loopback_name(&o)
        && is_loopback_name(&h)
        && port_of(origin_host) == port_of(host)
}

fn host_allowed(ctx: &Ctx, host_header: &str) -> bool {
    let h = host_only(host_header);
    if h.is_empty() {
        return false;
    }
    if h.parse::<IpAddr>().is_ok() || h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    let cfg = &ctx.config.server;
    let listen = cfg.listen.addrs().iter().map(|a| host_only(a));
    let origin_hosts = cfg
        .allowed_origins
        .iter()
        .map(|o| host_only(o.split("://").nth(1).unwrap_or(o)));
    listen
        .chain(std::iter::once(ctx.host_name.to_ascii_lowercase()))
        .chain(cfg.allowed_hosts.iter().map(|a| host_only(a)))
        .chain(origin_hosts)
        .any(|a| a == h)
}

fn origin_ok(ctx: &Ctx, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !host_allowed(ctx, host) {
        return false;
    }
    if origin == "paseo://app" && is_loopback_name(&host_only(host)) {
        return true;
    }
    let origin_host = origin.split("://").nth(1).unwrap_or(origin);
    same_origin_host(ctx, origin_host, host)
        || ctx
            .config
            .server
            .allowed_origins
            .iter()
            .any(|o| o == origin)
}

pub async fn authenticate(
    ctx: &Ctx,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<Caller, Box<Response>> {
    authenticate_id(ctx, headers, query_token)
        .await
        .map(|(_, c)| c)
}

pub async fn authenticate_id(
    ctx: &Ctx,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(String, Caller), Box<Response>> {
    if !origin_ok(ctx, headers) {
        let hv = |n| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
        tracing::warn!(
            origin = hv(header::ORIGIN),
            host = hv(header::HOST),
            "auth failed: foreign origin or host"
        );
        return Err(Box::new(
            (StatusCode::FORBIDDEN, "foreign origin or host").into_response(),
        ));
    }
    let candidates = token_candidates(headers, query_token);
    if candidates.is_empty() {
        tracing::warn!("auth failed: no token");
        return Err(Box::new(
            (StatusCode::UNAUTHORIZED, "token required").into_response(),
        ));
    }
    for token in candidates {
        match ctx.auth.verify_id(&token).await {
            Ok(Some(c)) => return Ok(c),
            Ok(None) => {}
            Err(e) => {
                tracing::error!("auth failed: token lookup error: {e:#}");
                return Err(Box::new(
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "authentication unavailable",
                    )
                        .into_response(),
                ));
            }
        }
    }
    tracing::warn!("auth failed: invalid or revoked token");
    Err(Box::new(
        (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    ))
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

async fn ws_handler(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    ws: WebSocketUpgrade,
) -> Response {
    let (peer, local, progress) = peer.map_or_else(
        || ("unknown".into(), false, Progress::default()),
        |Extension(ConnectInfo(p))| (p.addr, p.local, p.progress),
    );
    if local {
        let admission = Admission::Known(Caller::client(LOCAL_CALLER), None);
        return ws
            .max_message_size(64 << 20)
            .on_upgrade(move |s| connection(ctx, admission, peer, progress, s));
    }
    match authenticate_id(&ctx, &headers, q.token.as_deref()).await {
        Ok((token_id, caller)) => {
            let admission = Admission::Known(caller, Some(token_id));
            ws.max_message_size(64 << 20)
                .on_upgrade(move |s| connection(ctx, admission, peer, progress, s))
        }
        Err(r)
            if r.status() == StatusCode::UNAUTHORIZED
                && let Some(token) = token_candidates(&headers, q.token.as_deref())
                    .into_iter()
                    .find(|t| crate::auth::is_standard_token(t)) =>
        {
            let admission = Admission::Redeem(token);
            ws.max_message_size(64 << 20)
                .on_upgrade(move |s| connection(ctx, admission, peer, progress, s))
        }
        Err(r)
            if r.status() == StatusCode::UNAUTHORIZED
                && token_candidates(&headers, q.token.as_deref())
                    .iter()
                    .any(|t| !t.is_empty()) =>
        {
            tracing::warn!(peer = %peer, "websocket rejected: invalid token");
            ws.on_upgrade(|mut s| async move {
                let _ = s
                    .send(Message::Close(Some(CloseFrame {
                        code: CLOSE_TOKEN_REVOKED,
                        reason: "invalid token".into(),
                    })))
                    .await;
            })
        }
        Err(r) => {
            tracing::warn!(peer = %peer, status = r.status().as_u16(), "websocket rejected");
            *r
        }
    }
}

const WEB_CODE_TTL: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct LoginQuery {
    code: String,
}

const LOGIN_CSS: &str = "body{margin:0;min-height:100vh;display:flex;align-items:center;\
justify-content:center;background:#0f0f10;color:#e8e8ea;font:16px/1.5 system-ui,sans-serif}\
form{background:#1a1a1c;border:1px solid #2c2c30;border-radius:12px;padding:32px;\
max-width:320px;text-align:center}h1{margin:0 0 8px;font-size:20px}p{margin:0 0 24px;color:#a8a8b0}\
button{font:inherit;font-weight:600;border:0;border-radius:8px;padding:10px 24px;\
background:#e8e8ea;color:#0f0f10;cursor:pointer}button:hover{background:#fff}";

async fn login_page(State(ctx): State<Ctx>, Query(q): Query<LoginQuery>) -> Response {
    let valid = {
        let mut codes = crate::lock(&ctx.web_codes);
        prune_web_codes(&mut codes);
        codes.contains_key(&q.code)
    };
    if !valid {
        return (StatusCode::UNAUTHORIZED, "code expired or already used").into_response();
    }
    let page = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
         <title>Paseo sign-in</title><style>{LOGIN_CSS}</style><form method=post action=/login>\
         <input type=hidden name=code value=\"{}\"><h1>Paseo</h1>\
         <p>Sign this browser in to Paseo?</p>\
         <button type=submit>Sign in</button></form>",
        q.code
    );
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        axum::response::Html(page),
    )
        .into_response()
}

async fn login(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    axum::Form(q): axum::Form<LoginQuery>,
) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !origin_ok(&ctx, &headers) || !host_allowed(&ctx, host) {
        tracing::warn!("web login refused: foreign origin or host");
        return (StatusCode::FORBIDDEN, "foreign origin or host").into_response();
    }
    let code = {
        let mut codes = crate::lock(&ctx.web_codes);
        prune_web_codes(&mut codes);
        codes.remove(&q.code)
    };
    let Some(WebCode { name, account, .. }) = code else {
        tracing::warn!("web login failed: code expired or already used");
        return (StatusCode::UNAUTHORIZED, "code expired or already used").into_response();
    };
    let issued = match &account {
        Some(account) => ctx.auth.issue_client_for(&name, account).await,
        None => ctx.auth.issue_client(&name).await,
    };
    match issued {
        Ok((_, t)) => {
            tracing::info!(name = %name, "web login redeemed");
            let cookie = login_cookie(&t, ctx.config.server.https);
            ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "login: issuing the client token failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "could not issue a token").into_response()
        }
    }
}

pub(crate) struct WebCode {
    name: String,
    account: Option<String>,
    at: Instant,
}

fn prune_web_codes(codes: &mut HashMap<String, WebCode>) {
    codes.retain(|_, code| code.at.elapsed() < WEB_CODE_TTL);
}

fn login_cookie(token: &str, secure: bool) -> String {
    if secure {
        format!(
            "{SECURE_TOKEN_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={COOKIE_MAX_AGE_SECS}; Secure"
        )
    } else {
        format!(
            "{TOKEN_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={COOKIE_MAX_AGE_SECS}"
        )
    }
}

enum Out {
    Msg(Box<ServerMsg>),
    OpenChannel(Lease),
    Bytes(Lease, Bytes),
    CloseChannel(Lease),
    Close(u16, &'static str),
}

impl Out {
    fn msg(m: ServerMsg) -> Self {
        Out::Msg(Box::new(m))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
    channel: u16,
    generation: u64,
}

#[derive(Default)]
struct ConnState {
    diagnostic_connection: Arc<()>,
    calls: HashMap<u64, AbortHandle>,
    subs: HashMap<u64, (AbortHandle, Option<Lease>)>,
    next_channel: u16,
    next_generation: u64,
    ordered_tail: Option<tokio::sync::oneshot::Receiver<()>>,
    refused: std::collections::BTreeMap<String, u64>,
    origin: Option<crate::origin::MessageOrigin>,
}

impl ConnState {
    fn open_channel(&mut self, id: u64) -> Lease {
        let mut ch = self.next_channel;
        loop {
            ch = if ch >= 0x7fff { 1 } else { ch + 1 };
            if !self
                .subs
                .values()
                .any(|(_, l)| l.is_some_and(|l| l.channel == ch))
            {
                break;
            }
        }
        self.next_channel = ch;
        self.next_generation += 1;
        let lease = Lease {
            channel: ch,
            generation: self.next_generation,
        };
        if let Some(e) = self.subs.get_mut(&id) {
            e.1 = Some(lease);
        }
        lease
    }
}

fn parse_client_msg(bytes: &[u8]) -> Result<ClientMsg, (Option<u64>, String)> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| (None, e.to_string()))?;
    let id = v.get("id").and_then(Value::as_u64);
    serde_json::from_value(v).map_err(|e| (id, e.to_string()))
}

fn bad_msg(id: Option<u64>, e: String) -> Out {
    Out::msg(ServerMsg {
        id,
        err: Some(ApiError::bad_request(e)),
        ..Default::default()
    })
}

type Sink = futures::stream::SplitSink<WebSocket, Message>;
type Stream = futures::stream::SplitStream<WebSocket>;

enum Admission {
    Known(Caller, Option<String>),
    Redeem(String),
}

async fn connection(
    ctx: Ctx,
    admission: Admission,
    peer: String,
    progress: Progress,
    socket: WebSocket,
) {
    let started = Instant::now();
    let (name, kind) = match &admission {
        Admission::Known(caller, _) => (caller.name().to_string(), caller.kind()),
        Admission::Redeem(_) => ("(invitation)".to_string(), "client"),
    };
    tracing::info!(peer = %peer, caller = %name, kind, "connection opened");
    let (reason, name) = run_connection(ctx, admission, &peer, &progress, socket).await;
    tracing::info!(
        peer = %peer,
        caller = %name.unwrap_or_default(),
        reason = %reason,
        duration_ms = started.elapsed().as_millis() as u64,
        "connection closed"
    );
}

async fn run_connection(
    ctx: Ctx,
    admission: Admission,
    peer: &str,
    progress: &Progress,
    socket: WebSocket,
) -> (String, Option<String>) {
    let (mut sink, mut stream) = socket.split();
    let registry = ctx.services.get::<crate::clients::ClientRegistry>();
    let session = registry.as_ref().map(|r| r.allocate());
    let Admitted {
        caller,
        token_id,
        revoked,
        codec,
        hello,
    } = match handshake(&ctx, admission, session, &mut sink, &mut stream).await {
        Ok(done) => done,
        Err(reason) => return (reason, None),
    };
    let name = caller.name().to_string();
    let reason = serve_admitted(
        ctx, caller, token_id, revoked, codec, hello, registry, session, peer, progress, sink,
        stream,
    )
    .await;
    (reason, Some(name))
}

#[allow(clippy::too_many_arguments)]
async fn serve_admitted(
    ctx: Ctx,
    caller: Caller,
    token_id: Option<String>,
    revoked: crate::auth::TokenWatch,
    codec: Option<Codec>,
    hello: paseo_protocol::Hello,
    registry: Option<Arc<crate::clients::ClientRegistry>>,
    session: Option<u64>,
    peer: &str,
    progress: &Progress,
    sink: Sink,
    mut stream: Stream,
) -> String {
    let token_id = token_id.as_deref();
    let identity = crate::clients::Identity {
        principal: caller.name(),
        account_id: caller.account_id(),
        credential_id: token_id,
    };
    let listed = registry
        .zip(session)
        .map(|(registry, id)| registry.register_as(id, identity, &hello, peer));
    let ctx = listed
        .as_ref()
        .map(|guard| ctx.for_connection(guard))
        .unwrap_or(ctx);
    let evicted = listed.as_ref().map(|l| l.evicted()).unwrap_or_default();
    let compressed = codec.is_some();
    let (out_tx, out_rx) = mpsc::channel::<Out>(1024);
    let writer = tokio::spawn(write_loop(sink, out_rx, codec));

    let author = match caller.account_id() {
        Some(account) => match ctx.auth.prompt_author(account).await {
            Ok(author) => author,
            Err(e) => {
                tracing::warn!(%account, "cannot read the account's kind: {e:#}");
                Some(account.to_string())
            }
        },
        None => None,
    };
    let state = Arc::new(Mutex::new(ConnState {
        origin: caller.account_id().map(|_| crate::origin::MessageOrigin {
            account_id: author,
            ..crate::origin::from_hello(&hello)
        }),
        ..Default::default()
    }));
    let calls = TaskTracker::new();
    let conn = ConnHandle::default();
    let mut dec = ChannelCodecs::new(codec.unwrap_or_default());

    let mut closing: Option<(u16, &'static str)> = None;
    let reason: String = loop {
        let msg = tokio::select! {
            _ = revoked.cancelled() => {
                closing = Some((CLOSE_TOKEN_REVOKED, "token revoked"));
                break format!("token revoked (close {CLOSE_TOKEN_REVOKED})");
            }
            _ = evicted.cancelled() => {
                closing = Some((CLOSE_EVICTED, "session evicted"));
                break format!("session evicted (close {CLOSE_EVICTED})");
            }
            _ = ctx.cancel.cancelled() => break "daemon shutting down".into(),
            _ = progress.stalled(CONN_IDLE) => break "idle timeout".into(),
            r = stream.next() => match r {
                Some(Ok(m)) => m,
                Some(Err(e)) => break format!("read error: {e}"),
                None => break "stream ended".into(),
            },
        };
        progress.touch();
        let payload = match msg {
            Message::Text(t) => Bytes::copy_from_slice(t.as_bytes()),
            Message::Binary(b) => {
                let Some(f) = Frame::decode(&b) else { continue };
                match inbound_frame(&mut dec, &conn, compressed, &f) {
                    Inbound::Control(payload) => payload,
                    Inbound::Upload(tx, payload) => {
                        let aborted = !payload.is_empty() && tx.send(payload).await.is_err();
                        if aborted || f.is_end() {
                            conn.end_upload(f.channel);
                            dec.close(f.channel);
                        }
                        continue;
                    }
                    Inbound::Drop => continue,
                    Inbound::Close(why) => {
                        tracing::warn!(caller = caller.name(), "{why}; closing connection");
                        break why.into();
                    }
                }
            }
            Message::Close(f) => {
                break match f {
                    Some(f) => format!("client closed (code {}, {:?})", f.code, f.reason.as_str()),
                    None => "client closed".into(),
                };
            }
            _ => continue,
        };
        let reply = match parse_client_msg(&payload) {
            Ok(cm) => handle(&ctx, &caller, &conn, &state, &calls, &out_tx, cm),
            Err((id, e)) => Some(bad_msg(id, e)),
        };
        if let Some(reply) = reply
            && !send_reply(&out_tx, progress, reply).await
        {
            tracing::warn!(
                caller = caller.name(),
                "slow client: not reading replies; disconnecting"
            );
            break "slow client (back-pressure)".into();
        }
    };

    conn.close_all();
    abort_all(&mut crate::lock(&state).subs);
    if let Some((code, why)) = closing {
        calls.close();
        let _ = tokio::time::timeout(REVOKE_GRACE, calls.wait()).await;
        let _ = out_tx.send(Out::Close(code, why)).await;
    }
    crate::lock(&state).calls.clear();
    drop(out_tx);
    let _ = writer.await;
    reason
}

async fn send_reply(out: &mpsc::Sender<Out>, progress: &Progress, reply: Out) -> bool {
    tokio::select! {
        r = out.send(reply) => r.is_ok(),
        _ = progress.stalled(CONN_IDLE) => false,
    }
}

fn abort_all(subs: &mut HashMap<u64, (AbortHandle, Option<Lease>)>) {
    for (_, (h, _)) in subs.drain() {
        h.abort();
    }
}

struct Admitted {
    caller: Caller,
    token_id: Option<String>,
    revoked: crate::auth::TokenWatch,
    codec: Option<Codec>,
    hello: paseo_protocol::Hello,
}

async fn refuse(sink: &mut Sink, reason: &'static str) {
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code: CLOSE_TOKEN_REVOKED,
            reason: reason.into(),
        })))
        .await;
}

async fn admit(
    ctx: &Ctx,
    admission: Admission,
    hello: &paseo_protocol::Hello,
    sink: &mut Sink,
) -> Result<(Caller, Option<String>, crate::auth::TokenWatch), String> {
    let (caller, token_id) = match admission {
        Admission::Known(caller, token_id) => (caller, token_id),
        Admission::Redeem(presented) => {
            let token = hello.token.as_deref().unwrap_or(&presented);
            let Some(invite) = hello.invite.as_deref().filter(|_| token == presented) else {
                refuse(sink, "invalid token").await;
                return Err(format!("invalid token (close {CLOSE_TOKEN_REVOKED})"));
            };
            let name = hello
                .client_info
                .as_ref()
                .and_then(|i| i.name.clone())
                .or_else(|| hello.client.clone())
                .unwrap_or_default();
            let name: String = name.chars().take(64).collect();
            match ctx.auth.redeem_invitation(invite, token, &name).await {
                Ok(Ok((token_id, caller))) => (caller, Some(token_id)),
                Ok(Err(rejected)) => {
                    tracing::warn!(
                        reason = rejected.reason,
                        "invitation refused: {}",
                        rejected.message
                    );
                    let e = ApiError::new(code::UNAUTHORIZED, rejected.message)
                        .with_data(serde_json::json!({ "reason": rejected.reason }));
                    send_err(sink, e).await;
                    refuse(sink, rejected.reason).await;
                    return Err(format!("invitation refused ({})", rejected.reason));
                }
                Err(e) => {
                    tracing::error!("invitation redemption failed: {e:#}");
                    send_err(sink, ApiError::new(code::INTERNAL, "redemption failed")).await;
                    return Err("invitation redemption failed".into());
                }
            }
        }
    };
    let revoked = match &token_id {
        Some(id) => {
            let w = ctx.auth.watch(id);
            if !ctx.auth.is_active(id).await.unwrap_or(false) {
                refuse(sink, "token revoked").await;
                return Err("token revoked before welcome".into());
            }
            w
        }
        None => crate::auth::TokenWatch::none(),
    };
    Ok((caller, token_id, revoked))
}

async fn read_hello(
    timeout: Duration,
    deadline: tokio::time::Instant,
    sink: &mut Sink,
    stream: &mut Stream,
) -> Result<paseo_protocol::Hello, String> {
    let hello = loop {
        let Ok(next) = tokio::time::timeout_at(deadline, stream.next()).await else {
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_NO_HELLO,
                    reason: format!("no hello within {}ms", timeout.as_millis()).into(),
                })))
                .await;
            return Err(format!("no hello (close {CLOSE_NO_HELLO})"));
        };
        match next {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<ClientMsg>(&t) {
                Ok(ClientMsg { hello: Some(h), .. }) => break h,
                _ => {
                    send_err(sink, ApiError::bad_request("expected hello")).await;
                    return Err("first message was not hello".into());
                }
            },
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return Err("closed before hello".into()),
        }
    };
    if hello.protocol != PROTOCOL_VERSION {
        let e = ApiError::new(
            code::VERSION_MISMATCH,
            format!("daemon speaks protocol {PROTOCOL_VERSION}"),
        );
        send_err(sink, e).await;
        return Err(format!("protocol mismatch (client {})", hello.protocol));
    }
    Ok(hello)
}

async fn handshake(
    ctx: &Ctx,
    admission: Admission,
    session: Option<u64>,
    sink: &mut Sink,
    stream: &mut Stream,
) -> Result<Admitted, String> {
    let timeout = ctx.config.server.hello_timeout();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut hello = read_hello(timeout, deadline, sink, stream).await?;
    if hello.identify {
        let msg = ServerMsg {
            identity: Some(paseo_protocol::HostIdentity {
                host: ctx.host_id.clone(),
            }),
            ..Default::default()
        };
        sink.send(Message::Text(json_text(&msg).into()))
            .await
            .map_err(|e| format!("identity not sent: {e}"))?;
        hello = read_hello(timeout, deadline, sink, stream).await?;
        if hello.identify {
            send_err(sink, ApiError::bad_request("already identified")).await;
            return Err("second identify hello".into());
        }
    }
    let (caller, token_id, revoked) = admit(ctx, admission, &hello, sink).await?;
    let codec = Codec::negotiate(&hello.codecs);
    let welcome = Welcome {
        protocol: PROTOCOL_VERSION,
        version: ctx.version.clone(),
        version_label: Some(ctx.version_label.clone()),
        codec: codec.map(|c| c.name().to_string()),
        host: ctx.host_id.clone(),
        cluster: ctx.router().and_then(|r| r.cluster_id()),
        capabilities: ctx.capabilities().await,
        caller: caller.name().to_string(),
        session_id: session.map(|id| id.to_string()),
    };
    let msg = ServerMsg {
        welcome: Some(welcome),
        ..Default::default()
    };
    sink.send(Message::Text(json_text(&msg).into()))
        .await
        .map_err(|e| format!("welcome not sent: {e}"))?;
    tracing::debug!(client = ?hello.client, caller = caller.name(), codec = codec.map(Codec::name), "handshake done");
    Ok(Admitted {
        caller,
        token_id,
        revoked,
        codec,
        hello,
    })
}

async fn send_err(sink: &mut Sink, e: ApiError) {
    let msg = ServerMsg {
        err: Some(e),
        ..Default::default()
    };
    let _ = sink.send(Message::Text(json_text(&msg).into())).await;
}

async fn write_loop(mut sink: Sink, mut out_rx: mpsc::Receiver<Out>, codec: Option<Codec>) {
    let mut w = Writer {
        codecs: ChannelCodecs::new(codec.unwrap_or_default()),
        owners: HashMap::new(),
        compressed: codec.is_some(),
    };
    let mut ping =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    loop {
        let out = tokio::select! {
            o = out_rx.recv() => match o { Some(o) => o, None => break },
            _ = ping.tick() => {
                if sink.send(Message::Ping(Bytes::new())).await.is_err()
                    || w.codecs.park_idle(ENCODER_IDLE).is_err()
                {
                    break;
                }
                continue;
            }
        };
        let msg = match w.encode(out) {
            Write::Send(m) => m,
            Write::Skip => continue,
            Write::Fail => break,
            Write::Close(frame) => {
                let _ = sink.send(Message::Close(Some(frame))).await;
                return;
            }
        };
        if sink.send(msg).await.is_err() {
            break;
        }
    }
    let _ = sink.close().await;
}

enum Write {
    Send(Message),
    Skip,
    Fail,
    Close(CloseFrame),
}

struct Writer {
    codecs: ChannelCodecs,
    owners: HashMap<u16, u64>,
    compressed: bool,
}

impl Writer {
    fn owns(&self, l: Lease) -> bool {
        self.owners.get(&l.channel) == Some(&l.generation)
    }

    fn encode(&mut self, out: Out) -> Write {
        let res = match out {
            Out::Msg(m) => {
                if !self.compressed {
                    return Write::Send(Message::Text(json_text(&m).into()));
                }
                self.codecs
                    .encode_frame(CONTROL_CHANNEL, json_text(&m).as_bytes(), true, 0)
            }
            Out::OpenChannel(l) => {
                self.codecs.close(l.channel);
                self.owners.insert(l.channel, l.generation);
                return Write::Skip;
            }
            Out::Bytes(l, _) if !self.owns(l) => return Write::Skip,
            Out::Bytes(l, b) => self.codecs.encode_frame(l.channel, &b, self.compressed, 0),
            Out::CloseChannel(l) => {
                if self.owns(l) {
                    self.owners.remove(&l.channel);
                    self.codecs.close(l.channel);
                }
                return Write::Skip;
            }
            Out::Close(code, reason) => {
                return Write::Close(CloseFrame {
                    code,
                    reason: reason.into(),
                });
            }
        };
        match res {
            Ok(b) => Write::Send(Message::Binary(b)),
            Err(_) => Write::Fail,
        }
    }
}

enum Inbound {
    Control(Bytes),
    Upload(mpsc::Sender<Bytes>, Bytes),
    Drop,
    Close(&'static str),
}

fn inbound_frame(
    dec: &mut ChannelCodecs,
    conn: &ConnHandle,
    compressed: bool,
    f: &Frame,
) -> Inbound {
    if f.is_compressed() && !compressed {
        return Inbound::Close("compressed frame without a negotiated codec");
    }
    let upload = if f.channel == CONTROL_CHANNEL {
        None
    } else {
        match conn.upload_sender(f.channel) {
            Some(tx) => Some(tx),
            None => {
                dec.close(f.channel);
                return Inbound::Drop;
            }
        }
    };
    let payload = if f.is_compressed() {
        if f.channel != CONTROL_CHANNEL && !dec.has_decoder(f.channel) {
            dec.retain_decoders(|ch| ch == CONTROL_CHANNEL || conn.upload_open(ch));
            if dec.decoder_count() >= MAX_DECODERS {
                tracing::debug!(channel = f.channel, "decoder limit; ending upload");
                conn.end_upload(f.channel);
                return Inbound::Drop;
            }
        }
        match dec.decompress(f.channel, &f.payload) {
            Ok(p) => Bytes::from(p),
            Err(_) => return Inbound::Close("undecodable compressed frame"),
        }
    } else {
        f.payload.clone()
    };
    match upload {
        Some(tx) => Inbound::Upload(tx, payload),
        None => Inbound::Control(payload),
    }
}

fn handle(
    ctx: &Ctx,
    caller: &Caller,
    conn: &ConnHandle,
    state: &Arc<Mutex<ConnState>>,
    calls: &TaskTracker,
    out: &mpsc::Sender<Out>,
    m: ClientMsg,
) -> Option<Out> {
    if let Some(cid) = m.cancel {
        let h = crate::lock(state).calls.remove(&cid)?;
        h.abort();
        return Some(Out::msg(ServerMsg::err(cid, ApiError::cancelled())));
    }
    if let Some(sid) = m.unsub {
        let (h, ch) = crate::lock(state).subs.remove(&sid)?;
        h.abort();
        return ch.map(Out::CloseChannel);
    }
    let Some(id) = m.id else {
        return Some(bad_msg(None, "missing id".into()));
    };
    let mut st = crate::lock(state);
    if st.calls.contains_key(&id) || st.subs.contains_key(&id) {
        return Some(Out::msg(ServerMsg::err(
            id,
            ApiError::conflict(format!("id {id} is already in use on this connection")),
        )));
    }
    if m.call.is_some() && st.calls.len() >= MAX_CALLS_IN_FLIGHT {
        let method = m.call.clone().unwrap_or_default();
        *st.refused.entry(method).or_default() += 1;
        return Some(Out::msg(ServerMsg::err(
            id,
            ApiError::limit_exceeded(format!(
                "at most {MAX_CALLS_IN_FLIGHT} calls in flight per connection"
            )),
        )));
    }
    if m.call.is_some() && !st.refused.is_empty() {
        let burst = std::mem::take(&mut st.refused);
        let total: u64 = burst.values().sum();
        let mut top: Vec<(String, u64)> = burst.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(5);
        let top = top
            .iter()
            .map(|(method, count)| format!("{method}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            caller = caller.name(),
            refused = total,
            top = %top,
            "limit_exceeded: burst of refused calls ended"
        );
    }
    if m.sub.is_some() && st.subs.len() >= MAX_SUBSCRIPTIONS {
        tracing::warn!(caller = caller.name(), id, "limit_exceeded: subscriptions");
        return Some(Out::msg(ServerMsg::err(
            id,
            ApiError::limit_exceeded(format!(
                "at most {MAX_SUBSCRIPTIONS} subscriptions per connection"
            )),
        )));
    }
    if let Some(method) = m.call {
        let sink_out = out.clone();
        let sink: crate::registry::EventSink = Arc::new(move |event, data| {
            let out = sink_out.clone();
            Box::pin(async move {
                let _ = out.send(Out::msg(ServerMsg::event(id, event, data))).await;
            })
        });
        let (ctx2, caller2, conn2, out2, st2) = (
            ctx.clone(),
            caller.clone(),
            conn.for_call(sink),
            out.clone(),
            state.clone(),
        );
        let order = ctx
            .registry()
            .methods
            .get(&method)
            .is_some_and(|m| m.opts.ordered)
            .then(|| {
                let (done, next) = tokio::sync::oneshot::channel::<()>();
                (st.ordered_tail.replace(next), done)
            });
        let origin = st.origin.clone();
        let diagnostic_connection = st.diagnostic_connection.clone();
        let queued_at = tokio::time::Instant::now();
        let task = calls.spawn(crate::origin::scope(origin, async move {
            let _done = match order {
                Some((prev, done)) => {
                    if let Some(prev) = prev {
                        let _ = prev.await;
                    }
                    Some(done)
                }
                None => None,
            };
            let diagnostic = ctx2.ws_calls.start(diagnostic_connection, queued_at);
            let started = Instant::now();
            let local = ctx2.is_local_host(m.host.as_deref());
            let res = if local {
                ctx2.call_local(caller2.clone(), &method, m.params, Some(conn2), None)
                    .await
            } else {
                ctx2.call(&caller2, m.host.as_deref(), &method, m.params)
                    .await
            };
            let duration_ms = started.elapsed().as_millis() as u64;
            let error = res.as_ref().err().map(|e| e.code.as_str());
            diagnostic.finish(&method, id, caller2.name(), error);
            tracing::debug!(
                method = %method,
                id,
                caller = caller2.name(),
                duration_ms,
                err = error,
                "call"
            );
            if crate::lock(&st2).calls.remove(&id).is_none() {
                return;
            }
            let msg = match res {
                Ok(v) => ServerMsg::ok(id, v),
                Err(e) => ServerMsg::err(id, e),
            };
            let _ = out2.send(Out::msg(msg)).await;
        }));
        st.calls.insert(id, task.abort_handle());
        return None;
    }
    if let Some(topic) = m.sub {
        let (ctx2, caller2, out2, st2) = (ctx.clone(), caller.clone(), out.clone(), state.clone());
        let task = tokio::spawn(async move {
            let mut scope = ctx2.watch_session_scope();
            let sub = match ctx2
                .subscribe(&caller2, m.host.as_deref(), &topic, m.params, m.from)
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    let _ = out2.send(Out::msg(ServerMsg::err(id, e))).await;
                    crate::lock(&st2).subs.remove(&id);
                    return;
                }
            };
            if scope.invalidated() {
                let _ = out2.send(Out::msg(ServerMsg::resync(id))).await;
                crate::lock(&st2).subs.remove(&id);
                return;
            }
            let lease = sub.binary.then(|| crate::lock(&st2).open_channel(id));
            if let Some(l) = lease
                && out2.send(Out::OpenChannel(l)).await.is_err()
            {
                return;
            }
            let channel = lease.map(|l| l.channel);
            if out2
                .send(Out::msg(ServerMsg::snapshot(
                    id,
                    sub.snapshot,
                    sub.seq,
                    channel,
                )))
                .await
                .is_err()
            {
                return;
            }
            let mut events = sub.events;
            while let Some(ev) = tokio::select! {
                biased;
                _ = scope.changed() => Some(SubEvent::Resync),
                ev = events.next() => ev,
            } {
                let o = match ev {
                    SubEvent::Delta { seq, delta } => Out::msg(ServerMsg::delta(id, seq, delta)),
                    SubEvent::Bytes(b) => match lease {
                        Some(l) => Out::Bytes(l, b),
                        None => continue,
                    },
                    SubEvent::Resync => {
                        let _ = out2.send(Out::msg(ServerMsg::resync(id))).await;
                        break;
                    }
                    SubEvent::Closed(e) => {
                        let _ = out2.send(Out::msg(ServerMsg::closed(id, e))).await;
                        break;
                    }
                };
                if out2.send(o).await.is_err() {
                    return;
                }
            }
            crate::lock(&st2).subs.remove(&id);
            if let Some(l) = lease {
                let _ = out2.send(Out::CloseChannel(l)).await;
            }
        });
        st.subs.insert(id, (task.abort_handle(), None));
        return None;
    }
    Some(Out::msg(ServerMsg::err(
        id,
        ApiError::bad_request("expected call, sub, unsub or cancel"),
    )))
}

fn json_text(v: &impl Serialize) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
}

impl Ctx {
    pub fn is_local_host(&self, host: Option<&str>) -> bool {
        host.is_none_or(|h| h.is_empty() || h == self.host_id || h == "local")
    }
}

#[derive(Serialize, JsonSchema)]
struct PingResult {
    /// Milliseconds since the Unix epoch on this host.
    now: i64,
}

#[derive(Serialize, JsonSchema)]
struct HostInfoResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_kind: Option<&'static str>,
    id: String,
    name: String,
    version: String,
    /// What to show people: `version` plus the build revision.
    version_label: String,
    /// The build revision, when the build has one. Clients format it with `version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    protocol: u32,
    /// Everything advertised, including dynamic capabilities.
    capabilities: Vec<String>,
    /// Only what this host has by itself (no dynamic callbacks). Read this
    /// from other hosts when computing a dynamic capability.
    own_capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct IssueParams {
    /// Device name, e.g. `phone`, `laptop-browser`.
    name: String,
}

#[derive(Serialize, JsonSchema)]
struct IssueResult {
    token: String,
    info: TokenInfo,
}

#[derive(Deserialize, JsonSchema)]
struct RevokeParams {
    /// Token id or name.
    token: String,
}

#[derive(Serialize, JsonSchema)]
struct RevokeResult {
    /// Tokens revoked (a name can match several).
    revoked: usize,
}

#[derive(Serialize, JsonSchema)]
struct WebCodeResult {
    /// Open `/login?code=<code>` within 5 minutes; it sets the cookie once.
    code: String,
    path: String,
}

pub(crate) fn register_core(reg: &mut Registry) {
    reg.method(
        "host.info",
        MethodOpts::agent("This host's id, name, version and capabilities")
            .permission(Permission::DaemonRead),
        |req, _: Empty| async move {
            let ctx = req.ctx;
            Ok(HostInfoResult {
                machine_kind: machine_kind::get().await,
                id: ctx.host_id.clone(),
                name: ctx.host_name.clone(),
                version: ctx.version.clone(),
                version_label: ctx.version_label.clone(),
                revision: crate::protocol::build_revision().map(String::from),
                protocol: PROTOCOL_VERSION,
                capabilities: ctx.capabilities().await,
                own_capabilities: ctx.registry().capabilities.clone(),
                cluster: ctx.router().and_then(|r| r.cluster_id()),
            })
        },
    );
    reg.method(
        "host.ping",
        MethodOpts::agent("Cheap liveness check: this host's clock in ms")
            .permission(Permission::DaemonRead),
        |_req, _: Empty| async move {
            Ok(PingResult {
                now: crate::ids::now_ms(),
            })
        },
    );
    reg.method(
        "rpc.list",
        MethodOpts::agent("Every method and topic with JSON schemas")
            .permission(Permission::DaemonRead),
        |req, _: Empty| async move { Ok::<Vec<MethodInfo>, _>(req.ctx.registry().describe()) },
    );
    reg.method(
        "token.issue",
        MethodOpts::client("Issue a client token for a device")
            .permission(Permission::AccessManage),
        |req, p: IssueParams| async move {
            check_token_name(&p.name)?;
            let issued = match req.caller.account_id() {
                Some(account) => req.ctx.auth.issue_client_for(&p.name, account).await,
                None => req.ctx.auth.issue_client(&p.name).await,
            };
            let (info, token) = issued.map_err(internal)?;
            Ok(IssueResult { token, info })
        },
    );
    reg.method(
        "token.list",
        MethodOpts::client("List tokens").permission(Permission::AccessManage),
        |req, _: Empty| async move {
            let tokens = if acts_as_owner(&req.caller) {
                req.ctx.auth.list().await
            } else {
                req.ctx.auth.list_non_owner().await
            };
            tokens.map_err(internal)
        },
    );
    reg.method(
        "token.revoke",
        MethodOpts::client(
            "Revoke a token by id or name; managers other than the owner reach only other accounts' devices",
        )
        .permission(Permission::AccessManage),
        |req, p: RevokeParams| async move {
            let revoked = if acts_as_owner(&req.caller) {
                req.ctx.auth.revoke(&p.token).await
            } else {
                req.ctx.auth.revoke_non_owner(&p.token).await
            };
            let n = revoked.map_err(internal)?;
            if n == 0 {
                return Err(ApiError::not_found(format!("no active token {}", p.token)));
            }
            Ok(RevokeResult { revoked: n })
        },
    );
    reg.method(
        "token.web_code",
        MethodOpts::client("One-time browser login code for a new client token")
            .permission(Permission::AccessManage),
        |req, p: IssueParams| async move {
            web_code(&req.ctx, &p.name, req.caller.account_id()).await
        },
    );
}

fn acts_as_owner(caller: &Caller) -> bool {
    caller.grant_account().unwrap_or(crate::auth::OWNER_ACCOUNT) == crate::auth::OWNER_ACCOUNT
}

fn check_token_name(name: &str) -> ApiResult<()> {
    crate::auth::check_client_name(name).map_err(|e| ApiError::bad_request(e.to_string()))
}

async fn web_code(ctx: &Ctx, name: &str, account: Option<&str>) -> ApiResult<WebCodeResult> {
    check_token_name(name)?;
    let code = crate::ids::secret(16);
    let mut codes = crate::lock(&ctx.web_codes);
    prune_web_codes(&mut codes);
    codes.insert(
        code.clone(),
        WebCode {
            name: name.to_string(),
            account: account.map(str::to_string),
            at: Instant::now(),
        },
    );
    Ok(WebCodeResult {
        path: format!("/login?code={code}"),
        code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    fn ctx(cfg: Config) -> anyhow::Result<Ctx> {
        Ctx::with_db(cfg, Db::open_in_memory()?)
    }

    #[test]
    fn host_allowlist_blocks_rebound_names() -> anyhow::Result<()> {
        let mut cfg = Config {
            host_name: Some("box".into()),
            ..Default::default()
        };
        cfg.server.allowed_hosts = vec!["box.tail1234.ts.net".into()];
        cfg.server.allowed_origins = vec!["https://paseo.example".into()];
        let ctx = ctx(cfg)?;
        for ok in [
            "127.0.0.1:7767",
            "localhost:7767",
            "[::1]:7767",
            "10.0.0.5",
            "box:7767",
            "BOX.tail1234.ts.net",
            "paseo.example",
        ] {
            assert!(host_allowed(&ctx, ok), "{ok}");
        }
        for bad in ["attacker.com", "attacker.com:7767", ""] {
            assert!(!host_allowed(&ctx, bad), "{bad}");
        }

        let mut h = HeaderMap::new();
        h.insert(header::HOST, "attacker.com:7767".parse()?);
        h.insert(header::ORIGIN, "http://attacker.com:7767".parse()?);
        assert!(!origin_ok(&ctx, &h), "rebinding: origin matches host");
        h.insert(header::HOST, "localhost:7767".parse()?);
        h.insert(header::ORIGIN, "http://localhost:7767".parse()?);
        assert!(origin_ok(&ctx, &h));
        h.insert(header::ORIGIN, "http://evil.com".parse()?);
        assert!(!origin_ok(&ctx, &h));
        h.remove(header::ORIGIN);
        h.insert(header::HOST, "anything.example".parse()?);
        assert!(origin_ok(&ctx, &h), "native clients send no Origin");
        Ok(())
    }

    #[test]
    fn desktop_origin_is_allowed_only_for_loopback_hosts() -> anyhow::Result<()> {
        let ctx = ctx(Config::default())?;
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "paseo://app".parse()?);
        headers.insert(header::HOST, "localhost:7767".parse()?);
        assert!(origin_ok(&ctx, &headers));

        headers.insert(header::ORIGIN, "paseo://other".parse()?);
        assert!(!origin_ok(&ctx, &headers));
        headers.insert(header::ORIGIN, "paseo://app".parse()?);
        headers.insert(header::HOST, "10.0.0.5:7767".parse()?);
        assert!(!origin_ok(&ctx, &headers));
        Ok(())
    }

    fn zframe(enc: &mut ChannelCodecs, ch: u16, data: &[u8]) -> anyhow::Result<Frame> {
        let bytes = enc.encode_frame(ch, data, true, 0)?;
        Frame::decode(&bytes).ok_or_else(|| anyhow::anyhow!("bad frame"))
    }

    #[test]
    fn compressed_frames_only_open_decoders_for_takers() -> anyhow::Result<()> {
        let conn = ConnHandle::default();
        let mut enc = ChannelCodecs::default();
        let mut dec = ChannelCodecs::default();

        let f = zframe(&mut ChannelCodecs::default(), CONTROL_CHANNEL, b"{}")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, false, &f),
            Inbound::Close(_)
        ));

        for ch in 1..2000u16 {
            let f = zframe(&mut enc, ch, b"junk")?;
            assert!(matches!(
                inbound_frame(&mut dec, &conn, true, &f),
                Inbound::Drop
            ));
        }
        assert_eq!(dec.decoder_count(), 0);

        let f = zframe(&mut enc, CONTROL_CHANNEL, b"{}")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, true, &f),
            Inbound::Control(_)
        ));
        let mut uploads = vec![];
        for _ in 0..MAX_DECODERS - 1 {
            let (ch, rx) = conn.open_upload();
            let f = zframe(&mut enc, ch, b"data")?;
            assert!(matches!(
                inbound_frame(&mut dec, &conn, true, &f),
                Inbound::Upload(..)
            ));
            uploads.push((ch, rx));
        }
        assert_eq!(dec.decoder_count(), MAX_DECODERS);

        let (over, _rx) = conn.open_upload();
        let f = zframe(&mut enc, over, b"data")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, true, &f),
            Inbound::Drop
        ));
        assert!(!conn.upload_open(over));
        assert_eq!(dec.decoder_count(), MAX_DECODERS);

        let (gone, rx) = uploads.remove(0);
        drop(rx);
        let f = zframe(&mut enc, gone, b"more")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, true, &f),
            Inbound::Drop
        ));
        assert!(!dec.has_decoder(gone));
        let (next, _rx2) = conn.open_upload();
        let mut enc2 = ChannelCodecs::default();
        let f = zframe(&mut enc2, next, b"data")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, true, &f),
            Inbound::Upload(..)
        ));
        assert_eq!(dec.decoder_count(), MAX_DECODERS);

        let (swept, rx) = uploads.remove(0);
        drop(rx);
        let (last, _rx3) = conn.open_upload();
        let f = zframe(&mut enc2, last, b"data")?;
        assert!(matches!(
            inbound_frame(&mut dec, &conn, true, &f),
            Inbound::Upload(..)
        ));
        assert!(!dec.has_decoder(swept));
        assert_eq!(dec.decoder_count(), MAX_DECODERS);
        Ok(())
    }

    fn parked() -> AbortHandle {
        tokio::spawn(std::future::pending::<()>()).abort_handle()
    }

    fn reply_err(o: Option<Out>) -> Option<(Option<u64>, String)> {
        match o? {
            Out::Msg(m) => Some((m.id, m.err?.code)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn direct_replies_survive_a_full_queue() -> anyhow::Result<()> {
        let ctx = ctx(Config::default())?;
        ctx.install_registry(ctx.new_registry());
        let caller = Caller::client("c");
        let conn = ConnHandle::default();
        let calls = TaskTracker::new();
        let state = Arc::new(Mutex::new(ConnState::default()));
        let (out, mut rx) = mpsc::channel::<Out>(1);
        let stale = Lease {
            channel: 99,
            generation: 99,
        };
        out.send(Out::CloseChannel(stale)).await?;
        {
            let mut st = crate::lock(&state);
            st.subs.insert(7, (parked(), None));
            st.subs.insert(8, (parked(), None));
            let l = st.open_channel(8);
            st.calls.insert(9, parked());
            assert_eq!(l.channel, 1);
        }
        let h = |m: ClientMsg| handle(&ctx, &caller, &conn, &state, &calls, &out, m);

        let dup = h(ClientMsg::sub(7, "attention", Value::Null, None));
        assert_eq!(reply_err(dup), Some((Some(7), code::CONFLICT.into())));
        let cancel = h(ClientMsg {
            cancel: Some(9),
            ..Default::default()
        });
        assert_eq!(reply_err(cancel), Some((Some(9), code::CANCELLED.into())));
        assert!(matches!(
            h(ClientMsg::unsub(8)),
            Some(Out::CloseChannel(Lease { channel: 1, .. }))
        ));
        let missing = h(ClientMsg {
            call: Some("host.ping".into()),
            ..Default::default()
        });
        assert_eq!(reply_err(missing), Some((None, code::BAD_REQUEST.into())));

        let reply = Out::msg(ServerMsg::err(7, ApiError::cancelled()));
        let send = tokio::spawn({
            let out = out.clone();
            async move { send_reply(&out, &Progress::default(), reply).await }
        });
        assert!(matches!(rx.recv().await, Some(Out::CloseChannel(l)) if l == stale));
        assert!(send.await?);
        assert!(matches!(rx.recv().await, Some(Out::Msg(m)) if m.id == Some(7)));
        Ok(())
    }

    #[tokio::test]
    async fn trickled_message_outlasts_idle() -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        use tokio_tungstenite::tungstenite::Message as WsMsg;
        let ctx = ctx(Config::default())?;
        ctx.install_registry(ctx.new_registry());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(serve_on(ctx.clone(), listener));
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let (_, token) = ctx.auth.issue_client("phone").await?;
        let url = format!("ws://{addr}/ws?token={token}");
        let (mut ws, _) = tokio_tungstenite::client_async(url, tcp).await?;
        let hello = ClientMsg {
            hello: Some(paseo_protocol::Hello {
                protocol: paseo_protocol::PROTOCOL_VERSION,
                codecs: vec![],
                client: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        ws.send(WsMsg::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        let welcome = ws.next().await.ok_or_else(|| anyhow::anyhow!("closed"))??;
        assert!(matches!(welcome, WsMsg::Text(_)));

        let payload = vec![b'x'; 4000];
        let mut frame = vec![0x81, 0x80 | 126];
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(&payload);
        for chunk in frame.chunks(frame.len().div_ceil(20)) {
            ws.get_mut().write_all(chunk).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("closed"))??;
        let WsMsg::Text(t) = reply else {
            anyhow::bail!("expected the bad_request reply, got {reply:?}");
        };
        let m: ServerMsg = serde_json::from_str(&t)?;
        assert_eq!(m.err.map(|e| e.code), Some(code::BAD_REQUEST.into()));

        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "idle connection stayed open");
        Ok(())
    }

    fn writer() -> Writer {
        Writer {
            codecs: ChannelCodecs::default(),
            owners: HashMap::new(),
            compressed: true,
        }
    }

    #[test]
    fn writer_drops_bytes_for_a_closed_channel() {
        let mut w = writer();
        let l = Lease {
            channel: 5,
            generation: 1,
        };
        let bytes = || Out::Bytes(l, Bytes::from_static(b"data"));
        assert!(matches!(w.encode(Out::OpenChannel(l)), Write::Skip));
        assert!(matches!(w.encode(bytes()), Write::Send(_)));
        assert_eq!(w.codecs.encoder_count(), 1);
        assert!(matches!(w.encode(Out::CloseChannel(l)), Write::Skip));
        assert!(matches!(w.encode(bytes()), Write::Skip));
        assert_eq!(w.codecs.encoder_count(), 0);
    }

    #[test]
    fn writer_keeps_a_recycled_channel_for_its_new_owner() {
        let mut w = writer();
        let (old, new) = (
            Lease {
                channel: 5,
                generation: 1,
            },
            Lease {
                channel: 5,
                generation: 2,
            },
        );
        let data = |l| Out::Bytes(l, Bytes::from_static(b"data"));
        assert!(matches!(w.encode(Out::OpenChannel(old)), Write::Skip));
        assert!(matches!(w.encode(data(old)), Write::Send(_)));
        assert!(matches!(w.encode(Out::OpenChannel(new)), Write::Skip));
        assert_eq!(w.codecs.encoder_count(), 0, "fresh stream for new");
        assert!(matches!(w.encode(data(old)), Write::Skip));
        assert!(matches!(w.encode(Out::CloseChannel(old)), Write::Skip));
        assert!(matches!(w.encode(data(new)), Write::Send(_)));
        assert_eq!(w.codecs.encoder_count(), 1);
        assert!(matches!(w.encode(Out::CloseChannel(new)), Write::Skip));
        assert_eq!(w.codecs.encoder_count(), 0);
    }

    #[test]
    fn open_channel_never_repeats_a_generation() {
        let mut st = ConnState::default();
        let a = st.open_channel(1);
        st.next_channel = 0;
        let b = st.open_channel(2);
        assert_eq!(a.channel, b.channel);
        assert_ne!(a.generation, b.generation);
    }

    #[derive(Clone, Default)]
    struct DiagnosticLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for DiagnosticLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            crate::lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl DiagnosticLog {
        fn slow_calls(&self) -> Vec<String> {
            String::from_utf8_lossy(&crate::lock(&self.0))
                .lines()
                .filter(|line| line.contains("ws_slow_request"))
                .map(str::to_owned)
                .collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_calls_separate_queue_wait_and_execution_and_report_concurrency()
    -> anyhow::Result<()> {
        let log = DiagnosticLog::default();
        let writer = log.clone();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let ctx = ctx(Config::default())?;
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let gated = move |_req, _: Empty| {
            let started_tx = started_tx.clone();
            async move {
                let (release, wait) = tokio::sync::oneshot::channel::<()>();
                started_tx.send(release).expect("test receives call starts");
                wait.await.expect("test releases the call");
                Ok(PingResult { now: 0 })
            }
        };
        let mut reg = ctx.new_registry();
        let mut ordered =
            MethodOpts::agent("gated ordered call").permission(Permission::WorkspaceRead);
        ordered.ordered = true;
        reg.method("test.ordered", ordered, gated.clone());
        reg.method(
            "test.parallel",
            MethodOpts::agent("gated call").permission(Permission::WorkspaceRead),
            gated,
        );
        ctx.install_registry(reg);

        let caller = Caller::client("c");
        let conn = ConnHandle::default();
        let other_conn = ConnHandle::default();
        let state = Arc::new(Mutex::new(ConnState::default()));
        let other_state = Arc::new(Mutex::new(ConnState::default()));
        let calls = TaskTracker::new();
        let (out, mut replies) = mpsc::channel(8);
        let call = |connection, state, id, method| {
            assert!(
                handle(
                    &ctx,
                    &caller,
                    connection,
                    state,
                    &calls,
                    &out,
                    ClientMsg::call(id, method, Value::Null),
                )
                .is_none()
            );
        };

        call(&conn, &state, 1, "test.ordered");
        let first = started_rx.recv().await.expect("call enters execution");
        tokio::time::advance(Duration::from_millis(100)).await;

        call(&conn, &state, 2, "test.ordered");
        call(&conn, &state, 3, "test.parallel");
        let parallel = started_rx.recv().await.expect("call enters execution");
        call(&other_conn, &other_state, 4, "test.parallel");
        let other = started_rx.recv().await.expect("call enters execution");
        assert!(
            started_rx.try_recv().is_err(),
            "the ordered call stays queued"
        );

        tokio::time::advance(Duration::from_millis(550)).await;
        for (release, id) in [(other, 4), (parallel, 3), (first, 1)] {
            assert!(release.send(()).is_ok());
            assert!(matches!(replies.recv().await, Some(Out::Msg(reply)) if reply.id == Some(id)));
        }
        let second = started_rx.recv().await.expect("call enters execution");
        tokio::time::advance(Duration::from_millis(20)).await;
        assert!(second.send(()).is_ok());
        assert!(matches!(replies.recv().await, Some(Out::Msg(reply)) if reply.id == Some(2)));
        calls.close();
        calls.wait().await;

        let lines = log.slow_calls();
        assert_eq!(lines.len(), 4, "{lines:?}");
        for (id, wait, execution, conn_start, conn_peak, daemon_start, daemon_peak) in [
            (1, 0, 650, 1, 2, 1, 3),
            (2, 550, 20, 1, 1, 1, 1),
            (3, 0, 550, 2, 2, 2, 3),
            (4, 0, 550, 1, 1, 3, 3),
        ] {
            let line = lines
                .iter()
                .find(|line| line.contains(&format!("request_id={id} ")))
                .expect("slow call logged its request id");
            for (field, expected) in [
                ("queue_wait_ms", wait),
                ("execution_ms", execution),
                ("duration_ms", wait + execution),
                ("connection_inflight_at_start", conn_start),
                ("connection_inflight_peak", conn_peak),
                ("daemon_inflight_at_start", daemon_start),
                ("daemon_inflight_peak", daemon_peak),
            ] {
                assert!(
                    line.split_whitespace()
                        .any(|part| part == format!("{field}={expected}")),
                    "{line}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_racing_completion_sends_one_reply() -> anyhow::Result<()> {
        let ctx = ctx(Config::default())?;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let done_tx = Arc::new(Mutex::new(done_tx));
        let mut reg = ctx.new_registry();
        let g = gate.clone();
        reg.method(
            "test.gated",
            MethodOpts::agent("waits for the test").permission(Permission::WorkspaceRead),
            move |_req, _: Empty| {
                let (g, done) = (g.clone(), done_tx.clone());
                async move {
                    let _permit = g.acquire().await;
                    let _ = crate::lock(&done).send(());
                    Ok(PingResult { now: 0 })
                }
            },
        );
        ctx.install_registry(reg);
        let caller = Caller::client("c");
        let conn = ConnHandle::default();
        let calls = TaskTracker::new();
        let state = Arc::new(Mutex::new(ConnState::default()));
        let (out, mut rx) = mpsc::channel::<Out>(8);
        let call = ClientMsg::call(1, "test.gated", Value::Null);
        assert!(handle(&ctx, &caller, &conn, &state, &calls, &out, call).is_none());

        {
            let mut st = crate::lock(&state);
            gate.add_permits(1);
            done_rx.recv_timeout(Duration::from_secs(10))?;
            let h = st.calls.remove(&1);
            assert!(h.is_some(), "call still registered");
            if let Some(h) = h {
                h.abort();
            }
        }
        calls.close();
        calls.wait().await;
        drop(out);
        let mut replies = vec![];
        while let Some(o) = rx.recv().await {
            if let Out::Msg(m) = o {
                replies.push(m);
            }
        }
        assert!(replies.is_empty(), "the cancel owns the reply: {replies:?}");
        Ok(())
    }

    #[tokio::test]
    async fn web_code_mints_nothing_and_prunes_expired_codes() -> anyhow::Result<()> {
        let ctx = ctx(Config::default())?;
        let old = Instant::now()
            .checked_sub(WEB_CODE_TTL + Duration::from_secs(1))
            .ok_or_else(|| anyhow::anyhow!("clock too early"))?;
        crate::lock(&ctx.web_codes).insert(
            "stale".into(),
            WebCode {
                name: "old".into(),
                account: None,
                at: old,
            },
        );
        let r = web_code(&ctx, "laptop-browser", None).await?;
        {
            let codes = crate::lock(&ctx.web_codes);
            assert!(
                !codes.contains_key("stale"),
                "expired code pruned on insert"
            );
            assert!(codes.contains_key(&r.code));
        }
        assert!(ctx.auth.list().await?.is_empty(), "no token before /login");
        Ok(())
    }

    #[tokio::test]
    async fn subscription_channels_skip_live_ones_on_wrap() {
        let mut st = ConnState::default();
        st.subs.insert(1, (parked(), None));
        let live = st.open_channel(1).channel;
        for id in 2..0x9000u64 {
            st.subs.insert(id, (parked(), None));
            let ch = st.open_channel(id).channel;
            assert_ne!(ch, live);
            assert!((1..=0x7fff).contains(&ch));
            st.subs.remove(&id);
        }
    }

    #[test]
    fn login_cookie_is_secure_only_by_config() {
        let c = login_cookie("t", false);
        assert!(
            c.starts_with("paseo_token=t;")
                && c.contains("Max-Age=2592000")
                && !c.contains("Secure"),
            "{c}"
        );
        let c = login_cookie("t", true);
        assert!(
            c.starts_with("__Host-paseo_token=t;")
                && c.contains("Path=/")
                && c.ends_with("; Secure"),
            "{c}"
        );
    }

    #[test]
    fn header_and_cookie_come_before_the_query_token() -> anyhow::Result<()> {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "Bearer hdr".parse()?);
        h.insert(
            header::COOKIE,
            "a=b; __Host-paseo_token=sec; paseo_token=plain".parse()?,
        );
        assert_eq!(
            token_candidates(&h, Some("q")),
            vec!["hdr", "sec", "plain", "q"]
        );
        assert_eq!(token_candidates(&HeaderMap::new(), Some("q")), vec!["q"]);
        Ok(())
    }

    #[test]
    fn private_listen_addresses() {
        for ok in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.5",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.1.1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
        ] {
            assert!(is_private_ip(ok.parse().expect("ip")), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "8.8.8.8",
            "100.128.0.1",
            "100.63.0.1",
            "2001:db8::1",
        ] {
            assert!(!is_private_ip(bad.parse().expect("ip")), "{bad}");
        }
    }

    #[tokio::test]
    async fn dynamic_capabilities_are_merged() -> anyhow::Result<()> {
        let ctx = ctx(Config::default())?;
        let mut reg = ctx.new_registry();
        reg.capability("b");
        reg.dynamic_capability(|_ctx| async { vec!["a".to_string(), "b".to_string()] });
        ctx.install_registry(reg);
        assert_eq!(
            ctx.capabilities().await,
            vec![
                "a",
                "attention_mark_read",
                "b",
                "permission_grants",
                "usageFeatures",
                "workspace_mark_unread"
            ]
        );
        let info = ctx
            .call_local(Caller::Internal, "host.info", Value::Null, None, None)
            .await?;
        let mut own_capabilities: Vec<String> =
            serde_json::from_value(info["own_capabilities"].clone())?;
        own_capabilities.sort();
        assert_eq!(
            own_capabilities,
            vec![
                "attention_mark_read",
                "b",
                "permission_grants",
                "usageFeatures",
                "workspace_mark_unread"
            ]
        );
        Ok(())
    }
}
