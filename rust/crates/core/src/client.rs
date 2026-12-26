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

static IDENTITY: std::sync::OnceLock<(Option<String>, paseo_protocol::ClientInfo)> =
    std::sync::OnceLock::new();

pub fn set_identity(app_version: Option<String>, info: paseo_protocol::ClientInfo) {
    let _ = IDENTITY.set((app_version, info));
}
use crate::server::{IDLE_TIMEOUT, PING_INTERVAL};

const SUB_BUFFER: usize = 1024;

#[derive(Debug)]
pub enum ClientEvent {
    Msg(Box<ServerMsg>),
    Bytes(Bytes),
}

pub struct SubHandle {
    pub id: u64,
    pub first: ServerMsg,
    pub events: mpsc::Receiver<ClientEvent>,
}

enum Cmd {
    Msg(Box<ClientMsg>),
    Upload(u16, Bytes, bool),
}

#[derive(Default)]
struct Pending {
    calls: HashMap<u64, oneshot::Sender<ServerMsg>>,
    call_events: HashMap<u64, mpsc::UnboundedSender<CallEvent>>,
    subs: HashMap<u64, mpsc::Sender<ClientEvent>>,
    channels: HashMap<u16, u64>,
    dead_channels: Vec<u16>,
}

impl Pending {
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

#[derive(Debug, Clone)]
pub struct CallEvent {
    pub event: String,
    pub data: Value,
}

enum Inbound {
    Control(Bytes),
    Sub(u64, mpsc::Sender<ClientEvent>, Bytes),
    Skip,
    Fail,
}

struct Reader {
    dec: ChannelCodecs,
    pending: Arc<Mutex<Pending>>,
}

impl Reader {
    fn reap(&mut self) {
        let dead = std::mem::take(&mut crate::lock(&self.pending).dead_channels);
        for ch in dead {
            self.dec.close(ch);
        }
    }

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
    closed: CancellationToken,
    close_reason: Arc<Mutex<Option<(u16, String)>>>,
    sent_close: CancellationToken,
    _drop: Arc<tokio_util::sync::DropGuard>,
}

#[derive(Debug)]
pub struct Unauthorized(pub String);

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unauthorized: {}", self.0)
    }
}

impl std::error::Error for Unauthorized {}

pub fn is_unauthorized(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unauthorized>().is_some()
        || matches!(
            e.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
            Some(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401
        )
}

impl Client {
    pub async fn connect(url: &str, token: &str) -> anyhow::Result<Self> {
        Self::connect_with_keepalive(url, token, PING_INTERVAL, IDLE_TIMEOUT).await
    }

    pub async fn connect_with_keepalive(
        url: &str,
        token: &str,
        ping: Duration,
        idle: Duration,
    ) -> anyhow::Result<Self> {
        Self::dial(url, token, ping, idle, None).await
    }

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
        tcp.set_nodelay(true)?;
        let redeem = invite.map(|i| (i, token));
        Self::over(req, Tracked::new(tcp), ping, idle, redeem).await
    }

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

    #[cfg(unix)]
    pub async fn connect_unix(path: &std::path::Path) -> anyhow::Result<Self> {
        let stream = tokio::net::UnixStream::connect(path).await?;
        let req = "ws://localhost/ws".into_client_request()?;
        Self::over(req, Tracked::new(stream), PING_INTERVAL, IDLE_TIMEOUT, None).await
    }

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
                            tokio::spawn(async move {
                                let _ = tx.send(ClientEvent::Msg(Box::new(m))).await;
                            });
                        } else {
                            deliver(&p, &rtx, sid, &tx, ClientEvent::Msg(Box::new(m)));
                        }
                    }
                } else if let (Some(id), Some(event)) = (m.id, m.event.clone()) {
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

    pub fn rtt_ms(&self) -> Option<u32> {
        crate::lock(&self.latency).smoothed_ms
    }

    pub fn close(&self) {
        self.closed.cancel();
    }

    pub async fn shutdown(&self) {
        self.close();
        let _ = tokio::time::timeout(Duration::from_secs(1), self.sent_close.cancelled()).await;
    }

    pub async fn closed(&self) {
        self.closed.cancelled().await
    }

    pub fn close_reason(&self) -> Option<(u16, String)> {
        crate::lock(&self.close_reason).clone()
    }

    fn in_flight(&self, id: u64, sub: bool) -> InFlight<'_> {
        InFlight {
            client: self,
            id,
            sub,
            armed: true,
        }
    }

    async fn wait(&self, id: u64, rx: oneshot::Receiver<ServerMsg>) -> ApiResult<ServerMsg> {
        let lost = || ApiError::unavailable("connection closed");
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

    pub async fn upload(&self, channel: u16, data: Bytes, end: bool) -> ApiResult<()> {
        self.tx
            .send(Cmd::Upload(channel, data, end))
            .await
            .map_err(|_| ApiError::unavailable("connection closed"))
    }
}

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

        crate::lock(&rd.pending).drop_sub(1);
        crate::lock(&rd.pending).drop_sub(2);
        rd.reap();
        assert_eq!(rd.dec.decoder_count(), 1);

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

        assert!(decode(&mut rd, &frame(&mut enc, 3, b"late")?).is_none());
        assert_eq!(rd.dec.decoder_count(), 0);
        Ok(())
    }

    #[test]
    fn a_reused_channel_decodes_with_a_fresh_decoder() -> anyhow::Result<()> {
        let mut enc = ChannelCodecs::default();
        let mut rd = reader();
        let _a = subscribe(&mut rd, 1, 7);
        assert!(decode(&mut rd, &frame(&mut enc, 7, b"first stream")?).is_some());
        enc.close(7);

        let _b = subscribe(&mut rd, 2, 7);
        let p = decode(&mut rd, &frame(&mut enc, 7, b"second stream")?);
        assert_eq!(p.as_deref(), Some(&b"second stream"[..]));

        crate::lock(&rd.pending).drop_sub(2);
        enc.close(7);
        let _c = subscribe(&mut rd, 3, 7);
        let p = decode(&mut rd, &frame(&mut enc, 7, b"third stream")?);
        assert_eq!(p.as_deref(), Some(&b"third stream"[..]));
        Ok(())
    }
}
