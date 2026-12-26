use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::Future;
use std::net::Ipv6Addr;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::channel::mpsc as fmpsc;
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::{self, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::keypair::DaemonKeypair;
use crate::stream::{self, RelayStream};

pub const MAX_RELAY_WEBSOCKET_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

pub const MAX_PENDING_HANDSHAKES: usize = 32;

const PUMP_CHANNEL_CAPACITY: usize = 16;

const CLOSE_FRAME_LIMIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub endpoint: String,
    pub use_tls: bool,
    pub server_id: String,
}

pub struct Incoming {
    pub connection_id: String,
    pub stream: RelayStream,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Connecting,
    Connected,
    Disconnected { error: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    pub handshake: Duration,
    pub control_ready: Duration,
    pub control_ping: Duration,
    pub control_stale: Duration,
    pub data_open: Duration,
    pub reconnect_step: Duration,
    pub reconnect_max: Duration,
    pub write: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            control_ready: Duration::from_secs(8),
            control_ping: Duration::from_secs(10),
            control_stale: Duration::from_secs(30),
            data_open: Duration::from_secs(15),
            reconnect_step: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
            write: Duration::from_secs(30),
        }
    }
}

pub async fn run(
    cfg: RelayConfig,
    key: Arc<DaemonKeypair>,
    out: mpsc::Sender<Incoming>,
    status: watch::Sender<Status>,
    cancel: CancellationToken,
) {
    run_with_timings(Timings::default(), cfg, key, out, status, cancel).await;
}

pub async fn run_with_timings(
    timings: Timings,
    cfg: RelayConfig,
    key: Arc<DaemonKeypair>,
    out: mpsc::Sender<Incoming>,
    status: watch::Sender<Status>,
    cancel: CancellationToken,
) {
    let shared = Arc::new(Shared {
        cfg,
        key,
        out,
        status,
        timings,
        cancel,
        handshakes: Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES)),
        tracker: TaskTracker::new(),
        data: Mutex::new(DataRegistry::default()),
    });

    let mut attempt: u32 = 0;
    loop {
        shared.status.send_replace(Status::Connecting);
        match control_session(&shared, &mut attempt).await {
            ControlEnd::Cancelled => break,
            ControlEnd::Lost(error) => {
                tracing::warn!(error = %error, "relay_control_disconnected");
                shared
                    .status
                    .send_replace(Status::Disconnected { error: Some(error) });
            }
        }
        attempt = attempt.saturating_add(1);
        let delay = reconnect_delay(attempt, &shared.timings);
        tokio::select! {
            biased;
            _ = shared.cancel.cancelled() => break,
            _ = time::sleep(delay) => {}
        }
    }

    shared
        .status
        .send_replace(Status::Disconnected { error: None });
    shared.tracker.close();
    shared.tracker.wait().await;
}

pub fn reconnect_delay(attempt: u32, timings: &Timings) -> Duration {
    timings
        .reconnect_step
        .saturating_mul(attempt)
        .min(timings.reconnect_max)
}

enum Stop {
    Cancelled,
    Failed(String),
}

enum ControlEnd {
    Cancelled,
    Lost(String),
}

struct Shared {
    cfg: RelayConfig,
    key: Arc<DaemonKeypair>,
    out: mpsc::Sender<Incoming>,
    status: watch::Sender<Status>,
    timings: Timings,
    cancel: CancellationToken,
    handshakes: Arc<Semaphore>,
    tracker: TaskTracker,
    data: Mutex<DataRegistry>,
}

#[derive(Default)]
struct DataRegistry {
    next_generation: u64,
    sockets: HashMap<String, DataEntry>,
}

struct DataEntry {
    generation: u64,
    cancel: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, thiserror::Error)]
enum DialError {
    #[error("relay handshake timed out")]
    Handshake,
    #[error("relay dial failed: {0}")]
    Ws(WsError),
}

fn socket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_RELAY_WEBSOCKET_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_RELAY_WEBSOCKET_MESSAGE_BYTES))
}

async fn dial(url: String, handshake: Duration) -> Result<RelaySocket, DialError> {
    match time::timeout(
        handshake,
        connect_async_with_config(url, Some(socket_config()), true),
    )
    .await
    {
        Ok(Ok((ws, _response))) => Ok(ws),
        Ok(Err(error)) => Err(DialError::Ws(error)),
        Err(_) => Err(DialError::Handshake),
    }
}

pub fn build_relay_websocket_url(
    endpoint: &str,
    use_tls: bool,
    server_id: &str,
    connection_id: Option<&str>,
) -> Result<String, InvalidRelayEndpoint> {
    let (host, port, is_ipv6) = parse_host_port(endpoint).ok_or(InvalidRelayEndpoint)?;
    let (scheme, default_port) = if use_tls { ("wss", 443) } else { ("ws", 80) };
    let host_part = whatwg_host(&host, is_ipv6).ok_or(InvalidRelayEndpoint)?;
    let authority = if port == default_port {
        host_part
    } else {
        format!("{host_part}:{port}")
    };

    let mut query = format!("serverId={}&role=server&v=2", form_encode(server_id));
    if let Some(connection_id) = connection_id.filter(|id| !id.is_empty()) {
        query.push_str("&connectionId=");
        query.push_str(&form_encode(connection_id));
    }
    Ok(format!("{scheme}://{authority}/ws?{query}"))
}

#[derive(Debug, thiserror::Error)]
#[error("relay endpoint must be host:port with a port from 1 to 65535")]
pub struct InvalidRelayEndpoint;

fn parse_host_port(input: &str) -> Option<(String, u16, bool)> {
    let trimmed = js_trim(input);
    if trimmed.is_empty() {
        return None;
    }
    let (host, port_text, is_ipv6) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        (host, after.strip_prefix(':')?, true)
    } else {
        let (host, port_text) = trimmed.rsplit_once(':')?;
        if has_line_terminator(host) {
            return None;
        }
        (host, port_text, false)
    };
    let host = js_trim(host);
    if host.is_empty() || !is_port_digits(port_text) {
        return None;
    }
    let port: u16 = port_text.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_owned(), port, is_ipv6))
}

fn is_port_digits(text: &str) -> bool {
    !text.is_empty() && text.len() <= 5 && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn has_line_terminator(text: &str) -> bool {
    text.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

fn whatwg_host(host: &str, is_ipv6: bool) -> Option<String> {
    if is_ipv6 {
        let address = Ipv6Addr::from_str(host).ok()?;
        return Some(serialize_ipv6(address));
    }
    if ends_in_number(host) {
        let address = parse_ipv4(host)?;
        return Some(format!(
            "{}.{}.{}.{}",
            address >> 24,
            (address >> 16) & 0xff,
            (address >> 8) & 0xff,
            address & 0xff
        ));
    }
    let forbidden = host.chars().any(|c| {
        c.is_ascii_control()
            || !c.is_ascii()
            || matches!(
                c,
                ' ' | '#' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|' | '%'
            )
    });
    if forbidden || host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn ipv4_number(part: &str) -> Option<u64> {
    let (digits, radix) =
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(digits, radix).ok()
}

fn ends_in_number(host: &str) -> bool {
    let mut parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    let Some(last) = parts.last() else {
        return false;
    };
    if !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    match last.strip_prefix("0x").or_else(|| last.strip_prefix("0X")) {
        Some(hex) => hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
        None => false,
    }
}

fn parse_ipv4(host: &str) -> Option<u32> {
    let mut parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    if parts.len() > 4 {
        return None;
    }
    let numbers = parts
        .iter()
        .map(|part| ipv4_number(part))
        .collect::<Option<Vec<u64>>>()?;
    let (last, head) = numbers.split_last()?;
    if head.iter().any(|&number| number > 255) {
        return None;
    }
    if *last >= 256u64.pow(5 - numbers.len() as u32) {
        return None;
    }
    let mut address = *last;
    for (index, number) in head.iter().enumerate() {
        address += number * 256u64.pow(3 - index as u32);
    }
    u32::try_from(address).ok()
}

fn serialize_ipv6(address: Ipv6Addr) -> String {
    let segments = address.segments();
    let mut best: Option<(usize, usize)> = None;
    let mut index = 0;
    while index < 8 {
        if segments[index] != 0 {
            index += 1;
            continue;
        }
        let start = index;
        while index < 8 && segments[index] == 0 {
            index += 1;
        }
        let length = index - start;
        if length > 1 && best.is_none_or(|(_, best_length)| length > best_length) {
            best = Some((start, length));
        }
    }
    let mut out = String::from("[");
    let mut index = 0;
    while index < 8 {
        if let Some((start, length)) = best.filter(|(start, _)| *start == index) {
            out.push_str(if start == 0 { "::" } else { ":" });
            index += length;
            continue;
        }
        let _ = write!(out, "{:x}", segments[index]);
        if index < 7 {
            out.push(':');
        }
        index += 1;
    }
    out.push(']');
    out
}

fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

#[derive(Debug, PartialEq, Eq)]
pub enum ControlMessage {
    Sync(Vec<String>),
    Connected(String),
    Disconnected(String),
    Ping,
    Pong,
}

pub fn parse_control_message(raw: &[u8]) -> Option<ControlMessage> {
    let text = String::from_utf8_lossy(raw);
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&text) else {
        return None;
    };
    match fields.get("type")?.as_str()? {
        "ping" => Some(ControlMessage::Ping),
        "pong" => Some(ControlMessage::Pong),
        "sync" => {
            let ids = fields.get("connectionIds")?.as_array()?;
            Some(ControlMessage::Sync(
                ids.iter()
                    .filter_map(Value::as_str)
                    .filter(|id| !js_trim(id).is_empty())
                    .map(str::to_owned)
                    .collect(),
            ))
        }
        "connected" => trimmed_connection_id(&fields).map(ControlMessage::Connected),
        "disconnected" => trimmed_connection_id(&fields).map(ControlMessage::Disconnected),
        _ => None,
    }
}

fn trimmed_connection_id(fields: &Map<String, Value>) -> Option<String> {
    let id = js_trim(fields.get("connectionId")?.as_str()?);
    (!id.is_empty()).then(|| id.to_owned())
}

async fn control_session(shared: &Arc<Shared>, attempt: &mut u32) -> ControlEnd {
    let url = match build_relay_websocket_url(
        &shared.cfg.endpoint,
        shared.cfg.use_tls,
        &shared.cfg.server_id,
        None,
    ) {
        Ok(url) => url,
        Err(error) => return ControlEnd::Lost(error.to_string()),
    };
    let dialed = tokio::select! {
        biased;
        _ = shared.cancel.cancelled() => return ControlEnd::Cancelled,
        result = dial(url, shared.timings.handshake) => result,
    };
    let ws = match dialed {
        Ok(ws) => ws,
        Err(error) => return ControlEnd::Lost(error.to_string()),
    };
    tracing::debug!("relay_control_open_waiting_for_ready");
    let (mut sink, mut source) = ws.split();
    match serve_control(shared, &mut sink, &mut source, attempt).await {
        Ok(never) => match never {},
        Err(Stop::Failed(reason)) => ControlEnd::Lost(reason),
        Err(Stop::Cancelled) => {
            close_frame(&mut sink, None).await;
            ControlEnd::Cancelled
        }
    }
}

enum ControlEvent {
    Tick,
    Frame(Option<Result<Message, WsError>>),
}

async fn serve_control<Si, St>(
    shared: &Arc<Shared>,
    sink: &mut Si,
    source: &mut St,
    attempt: &mut u32,
) -> Result<Infallible, Stop>
where
    Si: Sink<Message, Error = WsError> + Unpin,
    St: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let opened = Instant::now();
    let ready_deadline = time::sleep(shared.timings.control_ready);
    tokio::pin!(ready_deadline);
    let mut ping_timer = time::interval_at(
        opened + shared.timings.control_ping,
        shared.timings.control_ping,
    );
    ping_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_seen = opened;
    let mut ready = false;

    write(
        sink,
        Message::Ping(Bytes::new()),
        &shared.cancel,
        shared.timings.write,
    )
    .await?;

    loop {
        let event = tokio::select! {
            biased;
            _ = shared.cancel.cancelled() => return Err(Stop::Cancelled),
            _ = &mut ready_deadline, if !ready => {
                tracing::warn!("relay_control_ready_timeout_terminating");
                return Err(Stop::Failed("control socket never became ready".to_owned()));
            }
            _ = ping_timer.tick() => ControlEvent::Tick,
            frame = source.next() => ControlEvent::Frame(frame),
        };

        match event {
            ControlEvent::Tick => {
                if last_seen.elapsed() > shared.timings.control_stale {
                    tracing::warn!("relay_control_stale_terminating");
                    return Err(Stop::Failed("control socket went stale".to_owned()));
                }
                write(
                    sink,
                    Message::Ping(Bytes::new()),
                    &shared.cancel,
                    shared.timings.write,
                )
                .await?;
            }
            ControlEvent::Frame(frame) => {
                let message = match frame {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => {
                        return Err(Stop::Failed(format!("control socket error: {error}")));
                    }
                    None => return Err(Stop::Failed("control socket closed".to_owned())),
                };
                let control = match &message {
                    Message::Text(text) => {
                        last_seen = Instant::now();
                        parse_control_message(text.as_bytes())
                    }
                    Message::Binary(bytes) => {
                        last_seen = Instant::now();
                        parse_control_message(bytes)
                    }
                    Message::Pong(_) => {
                        last_seen = Instant::now();
                        tracing::debug!("relay_control_pong_received");
                        None
                    }
                    Message::Ping(_) => {
                        flush(sink, &shared.cancel, shared.timings.write).await?;
                        None
                    }
                    Message::Close(_) => {
                        return Err(Stop::Failed("control socket closed".to_owned()));
                    }
                    Message::Frame(_) => None,
                };
                let Some(control) = control else {
                    continue;
                };
                if !ready {
                    ready = true;
                    *attempt = 0;
                    shared.status.send_replace(Status::Connected);
                    tracing::info!("relay_control_connected");
                }
                match control {
                    ControlMessage::Ping => {
                        let pong = serde_json::json!({ "type": "pong", "ts": now_millis() });
                        write(
                            sink,
                            Message::text(pong.to_string()),
                            &shared.cancel,
                            shared.timings.write,
                        )
                        .await?;
                    }
                    ControlMessage::Pong => {}
                    ControlMessage::Sync(connection_ids) => {
                        for connection_id in &connection_ids {
                            ensure_data(shared, connection_id);
                        }
                    }
                    ControlMessage::Connected(connection_id) => ensure_data(shared, &connection_id),
                    ControlMessage::Disconnected(connection_id) => {
                        close_data(shared, &connection_id);
                    }
                }
            }
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn ensure_data(shared: &Arc<Shared>, connection_id: &str) {
    if connection_id.is_empty() || shared.cancel.is_cancelled() {
        return;
    }
    let mut data = lock(&shared.data);
    if data.sockets.contains_key(connection_id) {
        return;
    }
    let Ok(permit) = Arc::clone(&shared.handshakes).try_acquire_owned() else {
        tracing::warn!(connection_id, "relay_data_handshake_limit_dropped");
        return;
    };
    data.next_generation += 1;
    let generation = data.next_generation;
    let cancel = shared.cancel.child_token();
    data.sockets.insert(
        connection_id.to_owned(),
        DataEntry {
            generation,
            cancel: cancel.clone(),
        },
    );
    drop(data);

    let task_shared = Arc::clone(shared);
    let connection_id = connection_id.to_owned();
    shared.tracker.spawn(async move {
        data_connection(task_shared, connection_id, generation, cancel, permit).await;
    });
}

fn close_data(shared: &Shared, connection_id: &str) {
    let entry = lock(&shared.data).sockets.remove(connection_id);
    if let Some(entry) = entry {
        entry.cancel.cancel();
    }
}

fn forget_data(shared: &Shared, connection_id: &str, generation: u64) {
    let mut data = lock(&shared.data);
    if data
        .sockets
        .get(connection_id)
        .is_some_and(|entry| entry.generation == generation)
    {
        data.sockets.remove(connection_id);
    }
}

async fn data_connection(
    shared: Arc<Shared>,
    connection_id: String,
    generation: u64,
    token: CancellationToken,
    permit: OwnedSemaphorePermit,
) {
    let url = match build_relay_websocket_url(
        &shared.cfg.endpoint,
        shared.cfg.use_tls,
        &shared.cfg.server_id,
        Some(&connection_id),
    ) {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(connection_id = %connection_id, error = %error, "relay_data_error");
            forget_data(&shared, &connection_id, generation);
            return;
        }
    };
    let dialed = tokio::select! {
        biased;
        _ = token.cancelled() => {
            forget_data(&shared, &connection_id, generation);
            return;
        }
        result = time::timeout(shared.timings.data_open, dial(url, shared.timings.handshake)) => result,
    };
    let ws = match dialed {
        Ok(Ok(ws)) => ws,
        Ok(Err(error)) => {
            tracing::warn!(connection_id = %connection_id, error = %error, "relay_data_error");
            forget_data(&shared, &connection_id, generation);
            return;
        }
        Err(_) => {
            tracing::warn!(connection_id = %connection_id, "relay_data_open_timeout_terminating");
            forget_data(&shared, &connection_id, generation);
            return;
        }
    };
    tracing::info!(connection_id = %connection_id, "relay_data_connected");

    let (to_daemon, from_pump) = fmpsc::channel(PUMP_CHANNEL_CAPACITY);
    let (to_pump, from_daemon) = fmpsc::channel(PUMP_CHANNEL_CAPACITY);
    let pump_shared = Arc::clone(&shared);
    let pump_token = token.clone();
    let pump_id = connection_id.clone();
    shared.tracker.spawn(async move {
        let end = pump(&pump_shared, ws, &pump_token, to_daemon, from_daemon).await;
        tracing::info!(connection_id = %pump_id, end = ?end, "relay_data_disconnected");
        forget_data(&pump_shared, &pump_id, generation);
    });

    let socket = ChannelSocket {
        inbound: from_pump,
        outbound: to_pump,
    };
    let handshake = tokio::select! {
        biased;
        _ = token.cancelled() => None,
        result = stream::accept(socket, Arc::clone(&shared.key)) => Some(result),
    };
    drop(permit);
    match handshake {
        None => {}
        Some(Err(error)) => {
            tracing::warn!(connection_id = %connection_id, error = %error, "relay_data_handshake_failed");
        }
        Some(Ok(stream)) => {
            let incoming = Incoming {
                connection_id,
                stream,
            };
            tokio::select! {
                biased;
                _ = token.cancelled() => {}
                _ = shared.out.send(incoming) => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PumpEnd {
    Cancelled,
    DaemonDropped,
    RemoteClosed,
}

enum PumpEvent {
    Outbound(Option<Message>),
    Inbound(Option<Result<Message, WsError>>),
}

async fn pump(
    shared: &Shared,
    ws: RelaySocket,
    token: &CancellationToken,
    mut to_daemon: fmpsc::Sender<Result<Message, WsError>>,
    mut from_daemon: fmpsc::Receiver<Message>,
) -> PumpEnd {
    let (mut sink, mut source) = ws.split();
    let end = serve_pump(
        shared,
        &mut sink,
        &mut source,
        &mut to_daemon,
        &mut from_daemon,
        token,
    )
    .await;
    match end {
        PumpEnd::Cancelled if shared.cancel.is_cancelled() => {
            close_frame(&mut sink, None).await;
        }
        PumpEnd::Cancelled => {
            close_frame(
                &mut sink,
                Some(CloseFrame {
                    code: CloseCode::Away,
                    reason: "Client disconnected".into(),
                }),
            )
            .await;
        }
        PumpEnd::DaemonDropped => close_frame(&mut sink, None).await,
        PumpEnd::RemoteClosed => {}
    }
    end
}

async fn serve_pump<Si, St>(
    shared: &Shared,
    sink: &mut Si,
    source: &mut St,
    to_daemon: &mut fmpsc::Sender<Result<Message, WsError>>,
    from_daemon: &mut fmpsc::Receiver<Message>,
    token: &CancellationToken,
) -> PumpEnd
where
    Si: Sink<Message, Error = WsError> + Unpin,
    St: Stream<Item = Result<Message, WsError>> + Unpin,
{
    loop {
        let event = tokio::select! {
            biased;
            _ = token.cancelled() => return PumpEnd::Cancelled,
            message = from_daemon.next() => PumpEvent::Outbound(message),
            frame = source.next() => PumpEvent::Inbound(frame),
        };
        match event {
            PumpEvent::Outbound(None) => return PumpEnd::DaemonDropped,
            PumpEvent::Outbound(Some(message)) => {
                if let Err(stop) = write(sink, message, token, shared.timings.write).await {
                    return stop_to_end(stop);
                }
            }
            PumpEvent::Inbound(None | Some(Ok(Message::Close(_)))) => return PumpEnd::RemoteClosed,
            PumpEvent::Inbound(Some(Err(error))) => {
                tracing::warn!(error = %error, "relay_data_error");
                return PumpEnd::RemoteClosed;
            }
            PumpEvent::Inbound(Some(Ok(Message::Ping(_)))) => {
                if let Err(stop) = flush(sink, token, shared.timings.write).await {
                    return stop_to_end(stop);
                }
            }
            PumpEvent::Inbound(Some(Ok(Message::Pong(_) | Message::Frame(_)))) => {}
            PumpEvent::Inbound(Some(Ok(message @ (Message::Text(_) | Message::Binary(_))))) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return PumpEnd::Cancelled,
                    sent = to_daemon.send(Ok(message)) => {
                        if sent.is_err() {
                            return PumpEnd::DaemonDropped;
                        }
                    }
                }
            }
        }
    }
}

fn stop_to_end(stop: Stop) -> PumpEnd {
    match stop {
        Stop::Cancelled => PumpEnd::Cancelled,
        Stop::Failed(_) => PumpEnd::RemoteClosed,
    }
}

async fn write<S>(
    sink: &mut S,
    message: Message,
    token: &CancellationToken,
    limit: Duration,
) -> Result<(), Stop>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    send_within(token, limit, sink.send(message)).await
}

async fn flush<S>(sink: &mut S, token: &CancellationToken, limit: Duration) -> Result<(), Stop>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    send_within(token, limit, sink.flush()).await
}

async fn send_within<E, F>(
    token: &CancellationToken,
    limit: Duration,
    operation: F,
) -> Result<(), Stop>
where
    E: std::fmt::Display,
    F: Future<Output = Result<(), E>>,
{
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(Stop::Cancelled),
        result = time::timeout(limit, operation) => match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Stop::Failed(format!("write failed: {error}"))),
            Err(_) => Err(Stop::Failed("write timed out".to_owned())),
        },
    }
}

async fn close_frame<S>(sink: &mut S, frame: Option<CloseFrame>)
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let _ = time::timeout(CLOSE_FRAME_LIMIT, sink.send(Message::Close(frame))).await;
}

struct ChannelSocket {
    inbound: fmpsc::Receiver<Result<Message, WsError>>,
    outbound: fmpsc::Sender<Message>,
}

impl Stream for ChannelSocket {
    type Item = Result<Message, WsError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inbound).poll_next(cx)
    }
}

impl Sink<Message> for ChannelSocket {
    type Error = WsError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.outbound)
            .poll_ready(cx)
            .map_err(|_| WsError::ConnectionClosed)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), WsError> {
        Pin::new(&mut self.outbound)
            .start_send(item)
            .map_err(|_| WsError::ConnectionClosed)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.outbound)
            .poll_flush(cx)
            .map_err(|_| WsError::ConnectionClosed)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        Pin::new(&mut self.outbound)
            .poll_close(cx)
            .map_err(|_| WsError::ConnectionClosed)
    }
}
