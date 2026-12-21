//! Rust client for the protocol. Used by the CLI and by cluster links.
//!
//! The reader task never waits on a consumer: if a subscription's buffer is
//! full, the subscription is dropped locally (its receiver gets a synthetic
//! `resync`, then ends) and unsubscribed upstream, so one slow consumer cannot
//! stall the calls and subscriptions sharing the connection. The client pings
//! every 20s and treats 45s without any frame as a dead connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use paseo_protocol::codec::{ChannelCodecs, ZSTD};
use paseo_protocol::{
    ApiError, CONTROL_CHANNEL, ClientMsg, Frame, Hello, PROTOCOL_VERSION, ServerMsg, Welcome, flags,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_util::sync::CancellationToken;

use crate::ApiResult;
use crate::progress::Tracked;

/// What this process's clients say about themselves in every hello ([`set_identity`]).
static IDENTITY: std::sync::OnceLock<(Option<String>, paseo_protocol::ClientInfo)> =
    std::sync::OnceLock::new();

/// Describe this process's device in the hello of every connection it opens from now on: the
/// app version and device that prompts sent through it record as their origin. The CLI sets
/// it once at start; the first call wins.
pub fn set_identity(app_version: Option<String>, info: paseo_protocol::ClientInfo) {
    let _ = IDENTITY.set((app_version, info));
}
use crate::server::{IDLE_TIMEOUT, PING_INTERVAL};

/// Events buffered per subscription before it is dropped with a resync.
const SUB_BUFFER: usize = 1024;

#[derive(Debug)]
pub enum ClientEvent {
    /// Delta, resync or closed for this subscription.
    Msg(Box<ServerMsg>),
    /// Bytes on the subscription's binary channel.
    Bytes(Bytes),
}

pub struct SubHandle {
    pub id: u64,
    /// The subscribe answer: snapshot, seq and maybe a channel.
    pub first: ServerMsg,
    /// Ends after a `resync` or `closed` message, or when the connection drops.
    /// A consumer that falls 1024 events behind gets a `resync` and the end.
    pub events: mpsc::Receiver<ClientEvent>,
}

enum Cmd {
    Msg(Box<ClientMsg>),
    Upload(u16, Bytes, bool),
}

#[derive(Default)]
struct Pending {
    calls: HashMap<u64, oneshot::Sender<ServerMsg>>,
    /// Calls that want their `{id, event, data}` frames.
    call_events: HashMap<u64, mpsc::UnboundedSender<CallEvent>>,
    subs: HashMap<u64, mpsc::Sender<ClientEvent>>,
    channels: HashMap<u16, u64>,
    /// Channels unmapped since the reader last looked. The reader owns the
    /// decoders, so it frees these on its next message.
    dead_channels: Vec<u16>,
}

impl Pending {
    /// Remove subscription `sid` and its channel, queueing the channel's
    /// decoder to be freed.
    fn drop_sub(&mut self, sid: u64) -> Option<mpsc::Sender<ClientEvent>> {
        let dead = &mut self.dead_channels;
        self.channels.retain(|ch, s| {
            let keep = *s != sid;
            if !keep {
                dead.push(*ch);
            }
            keep
        });
        self.subs.remove(&sid)
    }
}

/// An event the daemon sent on a running call, ahead of its reply.
#[derive(Debug, Clone)]
pub struct CallEvent {
    pub event: String,
    pub data: Value,
}

/// The reader's view of one binary frame.
enum Inbound {
    Control(Bytes),
    /// Bytes for a subscription's channel.
    Sub(u64, mpsc::Sender<ClientEvent>, Bytes),
    /// Stale or unknown: nobody maps this channel.
    Skip,
    /// Undecodable: the connection is unusable.
    Fail,
}

/// Decoder state owned by the reader task.
struct Reader {
    dec: ChannelCodecs,
    pending: Arc<Mutex<Pending>>,
}

impl Reader {
    /// Free the decoders of channels unmapped elsewhere.
    fn reap(&mut self) {
        let dead = std::mem::take(&mut crate::lock(&self.pending).dead_channels);
        for ch in dead {
            self.dec.close(ch);
        }
    }

    /// Decode a binary frame. Frames on a channel no subscription maps are
    /// stale (sent before an unsubscribe landed): they are dropped undecoded,
    /// so they cannot desync the decoder a later subscription will use.
    fn binary(&mut self, f: &Frame) -> Inbound {
        if f.channel == CONTROL_CHANNEL {
            return match self.dec.decode_payload(f) {
                Ok(p) => Inbound::Control(p),
                Err(_) => Inbound::Fail,
            };
        }
        let target = {
            let g = crate::lock(&self.pending);
            g.channels
                .get(&f.channel)
                .map(|sid| (*sid, g.subs.get(sid).cloned()))
        };
        let Some((sid, tx)) = target else {
            self.dec.close(f.channel);
            return Inbound::Skip;
        };
        match (self.dec.decode_payload(f), tx) {
            (Err(_), _) => Inbound::Fail,
            (Ok(p), Some(tx)) => Inbound::Sub(sid, tx, p),
            (Ok(_), None) => Inbound::Skip,
        }
    }

    /// A subscribe answer gave `id` channel `ch`. The server starts a fresh
    /// stream on a newly opened channel, so any old decoder for it goes.
    fn map_channel(&mut self, ch: u16, id: u64) {
        self.dec.close(ch);
        crate::lock(&self.pending).channels.insert(ch, id);
    }
}

#[derive(Default)]
struct Latency {
    sequence: u64,
    sent: Option<tokio::time::Instant>,
    smoothed_ms: Option<u32>,
}

impl Latency {
    fn ping(&mut self) -> Bytes {
        self.sequence = self.sequence.wrapping_add(1);
        self.sent = Some(tokio::time::Instant::now());
        Bytes::copy_from_slice(&self.sequence.to_be_bytes())
    }

    fn pong(&mut self, payload: &[u8]) {
        if payload != self.sequence.to_be_bytes() {
            return;
        }
        if let Some(sent) = self.sent.take() {
            let sample = sent.elapsed().as_millis().clamp(1, u32::MAX as u128) as u32;
            // Give the newest observation a quarter of the weight.
            self.smoothed_ms = Some(self.smoothed_ms.map_or(sample, |old| {
                ((3 * u64::from(old) + u64::from(sample) + 2) / 4) as u32
            }));
        }
    }
}

#[derive(Clone)]
pub struct Client {
    pub welcome: Welcome,
    latency: Arc<Mutex<Latency>>,
    next: Arc<AtomicU64>,
    tx: mpsc::Sender<Cmd>,
    pending: Arc<Mutex<Pending>>,
    /// Fires when the connection is gone (socket closed or [`Client::close`]).
    /// Every waiting call fails with `unavailable` then, so nothing hangs on a dead link.
    closed: CancellationToken,
    /// The server's close frame (code, reason), once one arrived.
    close_reason: Arc<Mutex<Option<(u16, String)>>>,
    /// Cancelled once the writer sent its close frame (or gave up).
    sent_close: CancellationToken,
    /// Closes the connection when the last clone is dropped.
    _drop: Arc<tokio_util::sync::DropGuard>,
}

/// The daemon refused the token: a 401 handshake (no token sent) or a 4003
/// close before the welcome (a wrong or revoked token).
#[derive(Debug)]
pub struct Unauthorized(pub String);

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unauthorized: {}", self.0)
    }
}

impl std::error::Error for Unauthorized {}

/// Whether a [`Client::connect`] error means the token was refused.
pub fn is_unauthorized(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unauthorized>().is_some()
        || matches!(
            e.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
            Some(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401
        )
}

impl Client {
    /// Connect to `ws://host:port/ws` with a bearer token.
    pub async fn connect(url: &str, token: &str) -> anyhow::Result<Self> {
        Self::connect_with_keepalive(url, token, PING_INTERVAL, IDLE_TIMEOUT).await
    }

    /// [`Client::connect`], pinging every `ping` and closing after `idle`
    /// without traffic (cluster links use a short one). Traffic is bytes
    /// read or written on the socket, not whole messages: a 20 MB reply on a
    /// slow link, or a big upload that holds back the pings, keeps it alive.
    pub async fn connect_with_keepalive(
        url: &str,
        token: &str,
        ping: Duration,
        idle: Duration,
    ) -> anyhow::Result<Self> {
        Self::dial(url, token, ping, idle, None).await
    }

    /// Redeem invitation `invite` for `token`, a client token this client
    /// chose ([`crate::auth::is_standard_token`]), and stay connected as it.
    /// Retrying with the same pair after a lost welcome connects as the token.
    pub async fn redeem(url: &str, invite: &str, token: &str) -> anyhow::Result<Self> {
        Self::dial(url, token, PING_INTERVAL, IDLE_TIMEOUT, Some(invite)).await
    }

    async fn dial(
        url: &str,
        token: &str,
        ping: Duration,
        idle: Duration,
        invite: Option<&str>,
    ) -> anyhow::Result<Self> {
        let mut req = url.into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let host = req.uri().host().unwrap_or_default();
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = req.uri().port_u16().unwrap_or(80);
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
        // TCP_NODELAY, so small messages are not held back by Nagle.
        tcp.set_nodelay(true)?;
        let redeem = invite.map(|i| (i, token));
        Self::over(req, Tracked::new(tcp), ping, idle, redeem).await
    }

    /// [`Client::connect_with_keepalive`] over a byte stream the caller
    /// already opened (an ET tunnel to the daemon's port, say). `url` only
    /// fills the request line and `Host` header.
    pub async fn connect_stream<S>(
        url: &str,
        token: &str,
        io: S,
        ping: Duration,
        idle: Duration,
    ) -> anyhow::Result<Self>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let mut req = url.into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        Self::over(req, Tracked::new(io), ping, idle, None).await
    }

    /// Connect over the daemon's local Unix socket (`$PASEO_RS_HOME/paseo.sock`).
    /// No token: the socket's file mode (0600) is the authority, and the
    /// daemon treats the caller as a client.
    #[cfg(unix)]
    pub async fn connect_unix(path: &std::path::Path) -> anyhow::Result<Self> {
        let stream = tokio::net::UnixStream::connect(path).await?;
        let req = "ws://localhost/ws".into_client_request()?;
        Self::over(req, Tracked::new(stream), PING_INTERVAL, IDLE_TIMEOUT, None).await
    }

    /// Speak the protocol over an open byte stream. `redeem` is an
    /// `(invitation, token)` pair the hello redeems.
    async fn over<S>(
        req: tokio_tungstenite::tungstenite::handshake::client::Request,
        io: Tracked<S>,
        ping: Duration,
        idle: Duration,
        redeem: Option<(&str, &str)>,
    ) -> anyhow::Result<Self>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let progress = io.progress().clone();
        let (ws, _) = tokio_tungstenite::client_async_with_config(req, io, None).await?;
        let (mut sink, mut stream) = ws.split();
        let hello = ClientMsg {
            hello: Some(Hello {
                protocol: PROTOCOL_VERSION,
                codecs: vec![ZSTD.into()],
                client: Some("rust".into()),
                app_version: IDENTITY.get().and_then(|(v, _)| v.clone()),
                client_info: IDENTITY.get().map(|(_, info)| info.clone()),
                invite: redeem.map(|(invite, _)| invite.to_string()),
                token: redeem.map(|(_, token)| token.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        sink.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        let welcome = loop {
            match stream.next().await {
                Some(Ok(Message::Text(t))) => {
                    let m: ServerMsg = serde_json::from_str(&t)?;
                    if let Some(e) = m.err {
                        // A refused invitation names the TS reason (`invalid_invite`, ...).
                        if e.code == paseo_protocol::code::UNAUTHORIZED {
                            let reason = e.data.as_ref().and_then(|d| d["reason"].as_str());
                            return Err(Unauthorized(match reason {
                                Some(r) => format!("{r}: {}", e.message),
                                None => e.message,
                            })
                            .into());
                        }
                        anyhow::bail!("{e}");
                    }
                    if let Some(w) = m.welcome {
                        break w;
                    }
                }
                Some(Ok(Message::Close(Some(f))))
                    if u16::from(f.code) == crate::server::CLOSE_TOKEN_REVOKED =>
                {
                    return Err(Unauthorized(f.reason.to_string()).into());
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
                None => anyhow::bail!("connection closed before welcome"),
            }
        };
        let compressed = welcome.codec.is_some();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (tx, mut rx) = mpsc::channel::<Cmd>(256);
        let closed = CancellationToken::new();
        let sent_close = CancellationToken::new();

        let latency = Arc::new(Mutex::new(Latency::default()));
        let writer_latency = latency.clone();
        let reader_latency = latency.clone();
        let wclosed = closed.clone();
        let wsent = sent_close.clone();
        tokio::spawn(async move {
            let mut enc = ChannelCodecs::default();
            let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + ping, ping);
            loop {
                let cmd = tokio::select! {
                    c = rx.recv() => match c { Some(c) => c, None => break },
                    _ = wclosed.cancelled() => break,
                    _ = ping.tick() => {
                        let payload = crate::lock(&writer_latency).ping();
                        if sink.send(Message::Ping(payload)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let msg = match cmd {
                    Cmd::Msg(m) => {
                        let json = serde_json::to_string(&m).unwrap_or_default();
                        if !compressed {
                            Message::Text(json.into())
                        } else {
                            match enc.encode_frame(CONTROL_CHANNEL, json.as_bytes(), true, 0) {
                                Ok(b) => Message::Binary(b),
                                Err(_) => break,
                            }
                        }
                    }
                    Cmd::Upload(ch, b, end) => {
                        let fl = if end { flags::END } else { 0 };
                        match enc.encode_frame(ch, &b, false, fl) {
                            Ok(b) => Message::Binary(b),
                            Err(_) => break,
                        }
                    }
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
            wclosed.cancel();
            let _ = sink.close().await;
            wsent.cancel();
        });

        let close_reason = Arc::new(Mutex::new(None));
        let reason = close_reason.clone();
        let p = pending.clone();
        let rclosed = closed.clone();
        let rtx = tx.clone();
        tokio::spawn(async move {
            let mut rd = Reader {
                dec: ChannelCodecs::default(),
                pending: p.clone(),
            };
            loop {
                let msg = tokio::select! {
                    m = stream.next() => match m {
                        Some(Ok(m)) => m,
                        _ => break,
                    },
                    _ = progress.stalled(idle) => break,
                    _ = rclosed.cancelled() => break,
                };
                rd.reap();
                let payload = match msg {
                    Message::Text(t) => Bytes::from(t.as_bytes().to_vec()),
                    Message::Binary(b) => {
                        let Some(f) = Frame::decode(&b) else { continue };
                        match rd.binary(&f) {
                            Inbound::Control(payload) => payload,
                            Inbound::Sub(sid, tx, payload) => {
                                deliver(&p, &rtx, sid, &tx, ClientEvent::Bytes(payload));
                                continue;
                            }
                            Inbound::Skip => continue,
                            Inbound::Fail => break,
                        }
                    }
                    Message::Pong(payload) => {
                        crate::lock(&reader_latency).pong(&payload);
                        continue;
                    }
                    Message::Close(frame) => {
                        if let Some(CloseFrame { code, reason: why }) = frame {
                            *crate::lock(&reason) = Some((code.into(), why.to_string()));
                        }
                        break;
                    }
                    _ => continue,
                };
                let Ok(m) = serde_json::from_slice::<ServerMsg>(&payload) else {
                    continue;
                };
                if let Some(sid) = m.sub {
                    let ends = m.resync.is_some() || m.closed.is_some();
                    let tx = {
                        let mut g = crate::lock(&p);
                        if ends {
                            g.drop_sub(sid)
                        } else {
                            g.subs.get(&sid).cloned()
                        }
                    };
                    if let Some(tx) = tx {
                        if ends {
                            // Final message: wait for room off the reader task.
                            tokio::spawn(async move {
                                let _ = tx.send(ClientEvent::Msg(Box::new(m))).await;
                            });
                        } else {
                            deliver(&p, &rtx, sid, &tx, ClientEvent::Msg(Box::new(m)));
                        }
                    }
                } else if let (Some(id), Some(event)) = (m.id, m.event.clone()) {
                    // A call event is not the reply: hand it on, or drop it.
                    let tx = crate::lock(&p).call_events.get(&id).cloned();
                    if let Some(tx) = tx {
                        let _ = tx.send(CallEvent {
                            event,
                            data: m.data.unwrap_or(Value::Null),
                        });
                    }
                } else if let Some(id) = m.id {
                    if let Some(ch) = m.channel {
                        rd.map_channel(ch, id);
                    }
                    let waiter = {
                        let mut g = crate::lock(&p);
                        g.call_events.remove(&id);
                        g.calls.remove(&id)
                    };
                    if let Some(w) = waiter {
                        let _ = w.send(m);
                    }
                }
            }
            // Connection gone: fail everything outstanding. Cancel first, so
            // `register` (which checks under the lock) cannot add after this.
            rclosed.cancel();
            *crate::lock(&p) = Pending::default();
        });

        Ok(Self {
            welcome,
            latency,
            next: Arc::new(AtomicU64::new(1)),
            tx,
            pending,
            close_reason,
            sent_close,
            _drop: Arc::new(closed.clone().drop_guard()),
            closed,
        })
    }

    /// Smoothed round-trip time of this connection's WebSocket keepalives.
    pub fn rtt_ms(&self) -> Option<u32> {
        crate::lock(&self.latency).smoothed_ms
    }

    /// Drop the connection. Pending calls fail and subscriptions end. Dropping
    /// the last clone of a client does the same.
    pub fn close(&self) {
        self.closed.cancel();
    }

    /// [`Client::close`], then wait (up to a second) until the close frame is
    /// on the wire. Call it before the process exits, which would otherwise
    /// drop the socket without one.
    pub async fn shutdown(&self) {
        self.close();
        let _ = tokio::time::timeout(Duration::from_secs(1), self.sent_close.cancelled()).await;
    }

    /// Resolves once the connection is gone.
    pub async fn closed(&self) {
        self.closed.cancelled().await
    }

    /// The server's close code and reason, when it closed the connection
    /// with one (e.g. 4003 `token revoked`).
    pub fn close_reason(&self) -> Option<(u16, String)> {
        crate::lock(&self.close_reason).clone()
    }

    /// Forget `id` if the request future is dropped before its reply (the
    /// caller timed out or was cancelled). A subscription is also
    /// unsubscribed upstream, or the server would keep it running.
    fn in_flight(&self, id: u64, sub: bool) -> InFlight<'_> {
        InFlight {
            client: self,
            id,
            sub,
            armed: true,
        }
    }

    /// Wait for a reply unless the connection dies first.
    async fn wait(&self, id: u64, rx: oneshot::Receiver<ServerMsg>) -> ApiResult<ServerMsg> {
        let lost = || ApiError::unavailable("connection closed");
        // Biased: a reply that arrived before the close frame (a call that
        // revokes its own token) is the answer, not a lost connection.
        let r = tokio::select! {
            biased;
            r = rx => r.map_err(|_| lost()),
            _ = self.closed.cancelled() => Err(lost()),
        };
        if r.is_err() {
            self.forget(id);
        }
        r
    }

    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Add waiters for `id`, unless the connection is already gone.
    fn register(
        &self,
        id: u64,
        call: oneshot::Sender<ServerMsg>,
        sub: Option<mpsc::Sender<ClientEvent>>,
    ) -> ApiResult<()> {
        let mut g = crate::lock(&self.pending);
        if self.closed.is_cancelled() {
            return Err(ApiError::unavailable("connection closed"));
        }
        g.calls.insert(id, call);
        if let Some(s) = sub {
            g.subs.insert(id, s);
        }
        Ok(())
    }

    fn forget(&self, id: u64) {
        let mut g = crate::lock(&self.pending);
        g.calls.remove(&id);
        g.call_events.remove(&id);
        g.drop_sub(id);
    }

    async fn send(&self, m: ClientMsg) -> ApiResult<()> {
        if self.closed.is_cancelled() {
            return Err(ApiError::unavailable("connection closed"));
        }
        self.tx
            .send(Cmd::Msg(Box::new(m)))
            .await
            .map_err(|_| ApiError::unavailable("connection closed"))
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        host: Option<String>,
    ) -> ApiResult<Value> {
        self.call_inner(method, params, host, None).await
    }

    /// Like [`Client::call`], also passing the call's events (`{id, event, data}` frames) to
    /// `events` as they arrive. They all arrive before this returns.
    pub async fn call_with_events(
        &self,
        method: &str,
        params: Value,
        host: Option<String>,
        events: mpsc::UnboundedSender<CallEvent>,
    ) -> ApiResult<Value> {
        self.call_inner(method, params, host, Some(events)).await
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Value,
        host: Option<String>,
        events: Option<mpsc::UnboundedSender<CallEvent>>,
    ) -> ApiResult<Value> {
        let id = self.id();
        let (tx, rx) = oneshot::channel();
        self.register(id, tx, None)?;
        if let Some(events) = events {
            crate::lock(&self.pending).call_events.insert(id, events);
        }
        let mut guard = self.in_flight(id, false);
        let m = ClientMsg::call(id, method, params).with_host(host);
        if let Err(e) = self.send(m).await {
            self.forget(id);
            return Err(e);
        }
        let r = self.wait(id, rx).await;
        guard.armed = false;
        let r = r?;
        match (r.ok, r.err) {
            (_, Some(e)) => Err(e),
            (Some(v), None) => Ok(v),
            (None, None) => Ok(Value::Null),
        }
    }

    pub async fn subscribe(
        &self,
        topic: &str,
        params: Value,
        from: Option<u64>,
        host: Option<String>,
    ) -> ApiResult<SubHandle> {
        let id = self.id();
        let (tx, rx) = oneshot::channel();
        let (etx, erx) = mpsc::channel(SUB_BUFFER);
        self.register(id, tx, Some(etx))?;
        let mut guard = self.in_flight(id, true);
        if let Err(e) = self
            .send(ClientMsg::sub(id, topic, params, from).with_host(host))
            .await
        {
            self.forget(id);
            return Err(e);
        }
        let first = self.wait(id, rx).await;
        guard.armed = false;
        let first = first?;
        if let Some(e) = first.err {
            self.forget(id);
            return Err(e);
        }
        Ok(SubHandle {
            id,
            first,
            events: erx,
        })
    }

    pub async fn unsubscribe(&self, sub: u64) -> ApiResult<()> {
        self.forget(sub);
        self.send(ClientMsg::unsub(sub)).await
    }

    /// Send bytes on an upload channel the daemon allocated; `end` closes it.
    pub async fn upload(&self, channel: u16, data: Bytes, end: bool) -> ApiResult<()> {
        self.tx
            .send(Cmd::Upload(channel, data, end))
            .await
            .map_err(|_| ApiError::unavailable("connection closed"))
    }
}

/// See [`Client::in_flight`].
struct InFlight<'a> {
    client: &'a Client,
    id: u64,
    sub: bool,
    armed: bool,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.client.forget(self.id);
        if self.sub
            && !self.client.closed.is_cancelled()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let (tx, id) = (self.client.tx.clone(), self.id);
            h.spawn(async move {
                let _ = tx.send(Cmd::Msg(Box::new(ClientMsg::unsub(id)))).await;
            });
        }
    }
}

/// Hand an event to a subscription without waiting. A full buffer drops the
/// subscription: it gets a synthetic `resync` once there is room, and the
/// server is told to unsubscribe.
fn deliver(
    pending: &Mutex<Pending>,
    cmds: &mpsc::Sender<Cmd>,
    sid: u64,
    tx: &mpsc::Sender<ClientEvent>,
    ev: ClientEvent,
) {
    match tx.try_send(ev) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::debug!(sub = sid, "subscriber too slow; dropping with resync");
            let removed = crate::lock(pending).drop_sub(sid);
            if let Some(tx) = removed {
                let cmds = cmds.clone();
                tokio::spawn(async move {
                    let _ = cmds.send(Cmd::Msg(Box::new(ClientMsg::unsub(sid)))).await;
                    let _ = tx
                        .send(ClientEvent::Msg(Box::new(ServerMsg::resync(sid))))
                        .await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(enc: &mut ChannelCodecs, ch: u16, data: &[u8]) -> anyhow::Result<Frame> {
        let b = enc.encode_frame(ch, data, true, 0)?;
        Frame::decode(&b).ok_or_else(|| anyhow::anyhow!("bad frame"))
    }

    fn reader() -> Reader {
        Reader {
            dec: ChannelCodecs::default(),
            pending: Arc::new(Mutex::new(Pending::default())),
        }
    }

    /// Map `ch` to a new subscription `sid` and return its event receiver.
    fn subscribe(rd: &mut Reader, sid: u64, ch: u16) -> mpsc::Receiver<ClientEvent> {
        let (tx, rx) = mpsc::channel(1);
        crate::lock(&rd.pending).subs.insert(sid, tx);
        rd.map_channel(ch, sid);
        rx
    }

    fn decode(rd: &mut Reader, f: &Frame) -> Option<Bytes> {
        match rd.binary(f) {
            Inbound::Sub(_, _, p) => Some(p),
            _ => None,
        }
    }

    #[test]
    fn decoders_are_freed_when_a_channel_unmaps() -> anyhow::Result<()> {
        let mut enc = ChannelCodecs::default();
        let mut rd = reader();
        let _rx = (1..=3u16)
            .map(|ch| subscribe(&mut rd, u64::from(ch), ch))
            .collect::<Vec<_>>();
        for ch in 1..=3u16 {
            assert!(decode(&mut rd, &frame(&mut enc, ch, b"data")?).is_some());
        }
        assert_eq!(rd.dec.decoder_count(), 3);

        // Unsubscribe / forget, and a resync or closed message.
        crate::lock(&rd.pending).drop_sub(1);
        crate::lock(&rd.pending).drop_sub(2);
        rd.reap();
        assert_eq!(rd.dec.decoder_count(), 1);

        // A slow subscriber dropped by `deliver`.
        let (cmds, _cmd_rx) = mpsc::channel(4);
        let full = crate::lock(&rd.pending).subs.get(&3).cloned();
        let full = full.ok_or_else(|| anyhow::anyhow!("sub 3"))?;
        full.try_send(ClientEvent::Bytes(Bytes::new()))?;
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        rt.block_on(async {
            deliver(
                &rd.pending,
                &cmds,
                3,
                &full,
                ClientEvent::Bytes(Bytes::new()),
            )
        });
        rd.reap();
        assert_eq!(rd.dec.decoder_count(), 0);

        // Stale frames on an unmapped channel never open a decoder.
        assert!(decode(&mut rd, &frame(&mut enc, 3, b"late")?).is_none());
        assert_eq!(rd.dec.decoder_count(), 0);
        Ok(())
    }

    /// The server closes a channel's encoder when its subscription ends and
    /// starts a fresh zstd frame when it reuses the id. A decoder left
    /// mid-frame would fail with "Data corruption detected".
    #[test]
    fn a_reused_channel_decodes_with_a_fresh_decoder() -> anyhow::Result<()> {
        let mut enc = ChannelCodecs::default();
        let mut rd = reader();
        let _a = subscribe(&mut rd, 1, 7);
        assert!(decode(&mut rd, &frame(&mut enc, 7, b"first stream")?).is_some());
        enc.close(7);

        // The old mapping is overwritten, with no unsubscribe in between.
        let _b = subscribe(&mut rd, 2, 7);
        let p = decode(&mut rd, &frame(&mut enc, 7, b"second stream")?);
        assert_eq!(p.as_deref(), Some(&b"second stream"[..]));

        // And after an unsubscribe that the reader has not reaped yet.
        crate::lock(&rd.pending).drop_sub(2);
        enc.close(7);
        let _c = subscribe(&mut rd, 3, 7);
        let p = decode(&mut rd, &frame(&mut enc, 7, b"third stream")?);
        assert_eq!(p.as_deref(), Some(&b"third stream"[..]));
        Ok(())
    }
}
