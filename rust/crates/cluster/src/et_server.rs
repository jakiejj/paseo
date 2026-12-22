//! Embedded Eternal Terminal server (feature `et`, unix): the server half of
//! the `et://` transport, so a host needs no `etserver`/`etterminal`.
//!
//! It speaks ET protocol 6 (EternalTerminal 7.1.1) with the challenge
//! handshake, and only what the `et-tunnel` client uses: one port forward per
//! session, to one of this daemon's own listen ports on loopback. No shell,
//! no reverse tunnels, no jump host.
//!
//! A session starts as a pending credential from [`EtServer::create_session`]
//! (`et.session.create`, fetched by the dialing host over SSH). The first
//! connection that proves the key turns it into a live session; later
//! connections with the same id recover it (ET catchup replays what the
//! dropped transport lost). Threads, not tasks: `et-net` is blocking I/O.
//!
//! Never log keys or stream bytes.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use et_core::PROTOCOL_VERSION;
use et_core::crypto::{
    AUTH_CHALLENGE_BYTES, KEY_LEN, random_bytes, reset_decision_proof, verify_connection_proof,
};
use et_core::proto::{
    ConnectAuth, ConnectResponse, ConnectStatus, EtPacketType, InitialPayload, InitialResponse,
    PortForwardData, PortForwardDestinationRequest, PortForwardDestinationResponse,
    TerminalPacketType,
};
use et_net::connection::{ConnError, Connection, RecoveryExchange, WritePacketError};
use et_net::handshake::{
    HANDSHAKE_TIMEOUT, MAX_HANDSHAKE_PROTO_LEN, protocol_matches, read_request_deadline,
    response_status, supports_challenge, write_response,
};
use prost::Message;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// The only socket id a session has: one forward per session.
const SOCKET_ID: i32 = 1;
const CHUNK: usize = 16 * 1024;
/// The client pings every 5s; this much silence means the transport is gone.
const PEER_SILENCE: Duration = Duration::from_secs(15);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_DISCONNECT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct Limits {
    /// An unused credential expires after this.
    pub pending_ttl: Duration,
    pub max_pending: usize,
    pub max_sessions: usize,
    /// Connections in the handshake at once; more are dropped.
    pub max_handshakes: usize,
    /// Cap on the client's `disconnect_timeout_seconds`.
    pub max_disconnect: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            pending_ttl: Duration::from_secs(60),
            max_pending: 64,
            max_sessions: 64,
            max_handshakes: 16,
            max_disconnect: Duration::from_secs(300),
        }
    }
}

/// A fresh credential: what the dialing host passes to `et-tunnel`.
#[derive(Clone, Debug)]
pub struct Credential {
    pub id: String,
    /// 32 alphanumeric characters; their ASCII bytes are the key.
    pub passkey: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("too many unused ET sessions; try again in a minute")]
    TooManyPending,
    #[error("the ET listener is shutting down")]
    Stopped,
}

pub struct EtServer {
    inner: Arc<Inner>,
}

struct Inner {
    port: u16,
    /// Ports a session may forward to, on loopback.
    destinations: Vec<u16>,
    limits: Limits,
    state: Mutex<State>,
    stopping: AtomicBool,
    handshakes: AtomicUsize,
    recoveries: AtomicUsize,
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Pending>,
    sessions: HashMap<String, Live>,
    /// Accounts [`EtServer::end_account`] ended, until they ask for a new
    /// session: a credential claimed before the end cannot start one after.
    ended: std::collections::HashSet<String>,
}

struct Pending {
    key: [u8; KEY_LEN],
    created: Instant,
    account: Option<String>,
}

struct Live {
    key: [u8; KEY_LEN],
    tx: mpsc::Sender<Msg>,
    wake: UnixDatagram,
    /// The account that asked for the session ([`EtServer::create_session_for`]).
    account: Option<String>,
}

impl Live {
    fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            let _ = self.wake.send(&[1]);
        }
    }
}

enum Msg {
    /// A connection that proved the key and was told ReturningClient.
    Resume(TcpStream),
    Shutdown,
    /// Drop everything without a word to the client.
    Abort,
}

impl EtServer {
    /// Bind `addr` and serve. `destinations` are the ports sessions may reach
    /// on loopback: this daemon's own listeners.
    pub fn bind(addr: &str, destinations: Vec<u16>, limits: Limits) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let inner = Arc::new(Inner {
            port: listener.local_addr()?.port(),
            destinations,
            limits,
            state: Mutex::default(),
            stopping: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
            recoveries: AtomicUsize::new(0),
        });
        let accept = inner.clone();
        thread::Builder::new()
            .name("et-accept".into())
            .spawn(move || accept_loop(&accept, &listener))?;
        Ok(Self { inner })
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// A credential for one new session, valid for [`Limits::pending_ttl`] until used.
    pub fn create_session(&self) -> Result<Credential, CreateError> {
        self.create_session_for(None)
    }

    /// [`EtServer::create_session`] on behalf of `account`, whose sessions
    /// [`EtServer::end_account`] ends.
    pub fn create_session_for(&self, account: Option<String>) -> Result<Credential, CreateError> {
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(CreateError::Stopped);
        }
        let mut state = self.inner.lock();
        if let Some(a) = &account {
            state.ended.remove(a);
        }
        let ttl = self.inner.limits.pending_ttl;
        state.pending.retain(|_, p| p.created.elapsed() < ttl);
        if state.pending.len() >= self.inner.limits.max_pending {
            return Err(CreateError::TooManyPending);
        }
        loop {
            let (id, passkey) = et_core::keys::gen_id_passkey();
            if state.pending.contains_key(&id) || state.sessions.contains_key(&id) {
                continue;
            }
            let Some(key) = et_core::keys::passkey_to_key(&passkey) else {
                continue;
            };
            state.pending.insert(
                id.clone(),
                Pending {
                    key,
                    created: Instant::now(),
                    account,
                },
            );
            return Ok(Credential { id, passkey });
        }
    }

    /// `account` may no longer open sessions: forget its unused credentials
    /// and end its live sessions as [`EtServer::shutdown`] does. Returns how
    /// many were live.
    pub fn end_account(&self, account: &str) -> usize {
        let mut state = self.inner.lock();
        state.ended.insert(account.to_string());
        state
            .pending
            .retain(|_, p| p.account.as_deref() != Some(account));
        let mut ended = 0;
        for live in state.sessions.values() {
            if live.account.as_deref() == Some(account) {
                live.send(Msg::Shutdown);
                ended += 1;
            }
        }
        ended
    }

    /// Live sessions (connected or waiting for the client to come back).
    pub fn session_count(&self) -> usize {
        self.inner.lock().sessions.len()
    }

    /// Sessions recovered onto a new transport since start.
    pub fn recoveries(&self) -> usize {
        self.inner.recoveries.load(Ordering::Relaxed)
    }

    /// Stop accepting, tell every live session's client the stream ended
    /// (`closed`, so it sees EOF now instead of after its recovery budget),
    /// and wait up to `wait` for the sessions to finish. Idempotent.
    pub fn shutdown(&self, wait: Duration) {
        self.inner.stopping.store(true, Ordering::Release);
        {
            let mut state = self.inner.lock();
            state.pending.clear();
            for live in state.sessions.values() {
                live.send(Msg::Shutdown);
            }
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline && !self.inner.lock().sessions.is_empty() {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Dropped without [`EtServer::shutdown`]: as if the process died. Sessions
/// close their transports without telling the client, which then fails to
/// recover against whatever listens next.
impl Drop for EtServer {
    fn drop(&mut self) {
        self.inner.stopping.store(true, Ordering::Release);
        let state = self.inner.lock();
        for live in state.sessions.values() {
            live.send(Msg::Abort);
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

fn accept_loop(inner: &Arc<Inner>, listener: &TcpListener) {
    let timeout = Timespec::try_from(Duration::from_millis(250)).unwrap_or_default();
    while !inner.stopping() {
        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        if let Err(e) = poll(&mut fds, Some(&timeout))
            && e != rustix::io::Errno::INTR
        {
            tracing::warn!("et: poll on the listener failed: {e}");
            thread::sleep(Duration::from_millis(250));
            continue;
        }
        loop {
            let (stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    tracing::debug!("et: accept failed: {e}");
                    break;
                }
            };
            if inner.handshakes.fetch_add(1, Ordering::AcqRel) >= inner.limits.max_handshakes {
                inner.handshakes.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let inner = inner.clone();
            let spawned = thread::Builder::new()
                .name("et-handshake".into())
                .spawn(move || {
                    handshake(&inner, stream);
                    inner.handshakes.fetch_sub(1, Ordering::AcqRel);
                });
            if spawned.is_err() {
                tracing::warn!("et: could not start a handshake thread");
            }
        }
    }
}

enum Found {
    Pending([u8; KEY_LEN]),
    Live([u8; KEY_LEN]),
}

fn reject(stream: &mut TcpStream, status: ConnectStatus) {
    let _ = write_response(stream, &response_status(status));
}

/// The connect handshake, then hand the connection to a new or live session.
fn handshake(inner: &Arc<Inner>, mut stream: TcpStream) {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    if stream.set_nonblocking(false).is_err() || stream.set_nodelay(true).is_err() {
        return;
    }
    let Ok(request) = read_request_deadline(&mut stream, deadline) else {
        return;
    };
    if !protocol_matches(&request) {
        reject(&mut stream, ConnectStatus::MismatchedProtocol);
        return;
    }
    let id = request.client_id.clone().unwrap_or_default();
    // Only challenge clients that never ask to reset: et-tunnel. A legacy
    // handshake carries no proof of the key.
    if !supports_challenge(&request) || request.reset_intent.unwrap_or(false) || inner.stopping() {
        reject(&mut stream, ConnectStatus::InvalidKey);
        return;
    }
    let found = {
        let state = inner.lock();
        match (state.pending.get(&id), state.sessions.get(&id)) {
            (Some(p), _) if p.created.elapsed() < inner.limits.pending_ttl => {
                Some(Found::Pending(p.key))
            }
            (_, Some(live)) => Some(Found::Live(live.key)),
            _ => None,
        }
    };
    let Some(found) = found else {
        reject(&mut stream, ConnectStatus::InvalidKey);
        return;
    };
    let key = match found {
        Found::Pending(k) | Found::Live(k) => k,
    };
    let Some(challenge) = challenge(&mut stream, &id, &key, deadline) else {
        reject(&mut stream, ConnectStatus::InvalidKey);
        return;
    };
    match found {
        Found::Pending(key) => {
            // Single use: claim it, and check the session cap, under one lock.
            let claimed = {
                let mut state = inner.lock();
                if state.sessions.len() >= inner.limits.max_sessions {
                    None
                } else {
                    state.pending.remove(&id)
                }
            };
            let Some(claimed) = claimed else {
                reject(&mut stream, ConnectStatus::RetryLater);
                return;
            };
            if decide(&mut stream, &key, &id, &challenge, ConnectStatus::NewClient).is_err() {
                return;
            }
            start_session(inner, stream, id, key, claimed.account, deadline);
        }
        Found::Live(key) => {
            let live = {
                let state = inner.lock();
                state
                    .sessions
                    .get(&id)
                    .map(|l| (l.tx.clone(), l.wake.try_clone()))
            };
            let Some((tx, Ok(wake))) = live else {
                reject(&mut stream, ConnectStatus::InvalidKey);
                return;
            };
            if decide(
                &mut stream,
                &key,
                &id,
                &challenge,
                ConnectStatus::ReturningClient,
            )
            .is_err()
            {
                return;
            }
            if tx.send(Msg::Resume(stream)).is_ok() {
                let _ = wake.send(&[1]);
            }
        }
    }
}

/// Send a challenge and verify the client's proof; the challenge on success.
fn challenge(
    stream: &mut TcpStream,
    id: &str,
    key: &[u8; KEY_LEN],
    deadline: Instant,
) -> Option<Vec<u8>> {
    let challenge = random_bytes::<AUTH_CHALLENGE_BYTES>().to_vec();
    let ask = ConnectResponse {
        auth_challenge: Some(challenge.clone()),
        ..Default::default()
    };
    write_response(stream, &ask).ok()?;
    let auth: ConnectAuth =
        et_net::framing_io::read_proto_limited_deadline(stream, MAX_HANDSHAKE_PROTO_LEN, deadline)
            .ok()?;
    let proof = auth.proof.unwrap_or_default();
    verify_connection_proof(&proof, key, id, PROTOCOL_VERSION, &challenge, false)
        .then_some(challenge)
}

/// The final status with its decision proof (never a reset).
fn decide(
    stream: &mut TcpStream,
    key: &[u8; KEY_LEN],
    id: &str,
    challenge: &[u8],
    status: ConnectStatus,
) -> io::Result<()> {
    let proof = reset_decision_proof(
        key,
        id,
        PROTOCOL_VERSION,
        challenge,
        status as i32,
        false,
        &[],
    )
    .map_err(|e| io::Error::other(e.to_string()))?;
    let response = ConnectResponse {
        status: Some(status as i32),
        reset_required: Some(false),
        reset_proof: Some(proof.to_vec()),
        ..Default::default()
    };
    write_response(stream, &response)
}

/// The ET setup after NewClient: InitialPayload, then the one port forward.
fn start_session(
    inner: &Arc<Inner>,
    stream: TcpStream,
    id: String,
    key: [u8; KEY_LEN],
    account: Option<String>,
    deadline: Instant,
) {
    let mut conn = Connection::new_server(stream, &key);
    let Ok(p) = conn.read_packet_deadline(deadline) else {
        return;
    };
    if p.header() != EtPacketType::InitialPayload as u8 {
        return;
    }
    let Ok(payload) = InitialPayload::decode(p.payload()) else {
        return;
    };
    let disconnect = payload
        .disconnect_timeout_seconds
        .filter(|s| *s > 0)
        .map_or(DEFAULT_DISCONNECT, |s| Duration::from_secs(s as u64))
        .min(inner.limits.max_disconnect);
    let refuse = (payload.jumphost.unwrap_or(false) || !payload.reversetunnels.is_empty())
        .then(|| "this server only forwards a port".to_string());
    let reply = InitialResponse {
        error: refuse.clone(),
    };
    if conn
        .write_packet_live_until(
            EtPacketType::InitialResponse as u8,
            &reply.encode_to_vec(),
            deadline,
        )
        .is_err()
        || refuse.is_some()
    {
        return;
    }
    let request = loop {
        let Ok(p) = conn.read_packet_deadline(deadline) else {
            return;
        };
        if p.header() == TerminalPacketType::KeepAlive as u8 {
            continue;
        }
        if p.header() != TerminalPacketType::PortForwardDestinationRequest as u8 {
            return;
        }
        let Ok(request) = PortForwardDestinationRequest::decode(p.payload()) else {
            return;
        };
        break request;
    };
    let (dest, error) = match connect_destination(inner, &request) {
        Ok(dest) => (Some(dest), None),
        Err(e) => (None, Some(e)),
    };
    let response = PortForwardDestinationResponse {
        clientfd: request.fd,
        socketid: dest.is_some().then_some(SOCKET_ID),
        error,
        window: None,
    };
    if conn
        .write_packet_live_until(
            TerminalPacketType::PortForwardDestinationResponse as u8,
            &response.encode_to_vec(),
            deadline,
        )
        .is_err()
    {
        return;
    }
    let Some(dest) = dest else {
        return;
    };
    let Ok((wake_tx, wake_rx)) = UnixDatagram::pair() else {
        return;
    };
    if wake_rx.set_nonblocking(true).is_err() || wake_tx.set_nonblocking(true).is_err() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    {
        let mut state = inner.lock();
        if inner.stopping() || account.as_ref().is_some_and(|a| state.ended.contains(a)) {
            return;
        }
        state.sessions.insert(
            id.clone(),
            Live {
                key,
                tx,
                wake: wake_tx,
                account,
            },
        );
    }
    tracing::debug!(session = %id, "et: session opened");
    let session = Session {
        inner: inner.clone(),
        conn,
        dest,
        rx,
        wake: wake_rx,
        disconnect,
    };
    session.run();
    inner.lock().sessions.remove(&id);
    tracing::debug!(session = %id, "et: session ended");
}

/// Connect to the requested destination if it is one of this daemon's own
/// listeners on loopback; the error text for the client otherwise.
fn connect_destination(
    inner: &Inner,
    request: &PortForwardDestinationRequest,
) -> Result<TcpStream, String> {
    let endpoint = request.destination.as_ref().ok_or("no destination")?;
    let name = endpoint.name.as_deref().unwrap_or_default();
    let port = endpoint
        .port
        .and_then(|p| u16::try_from(p).ok())
        .ok_or("bad port")?;
    let ip = match name {
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        n => n
            .parse::<IpAddr>()
            .map_err(|_| "destination must be loopback")?,
    };
    if !ip.is_loopback() || !inner.destinations.contains(&port) {
        return Err("destination is not this daemon".into());
    }
    let ip = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    let dest = TcpStream::connect_timeout(&SocketAddr::new(ip, port), Duration::from_secs(2))
        .map_err(|e| format!("connect failed: {e}"))?;
    let _ = dest.set_nodelay(true);
    Ok(dest)
}

struct Session {
    inner: Arc<Inner>,
    conn: Connection,
    dest: TcpStream,
    rx: mpsc::Receiver<Msg>,
    wake: UnixDatagram,
    disconnect: Duration,
}

enum Step {
    Continue,
    End,
}

impl Session {
    fn run(mut self) {
        let mut transport = self.conn.try_clone_stream().ok();
        let mut last_receive = Instant::now();
        let mut lost_at: Option<Instant> = None;
        let mut dest_open = true;
        let mut buf = vec![0u8; CHUNK];
        loop {
            // Messages first: a resume or a shutdown.
            loop {
                match self.rx.try_recv() {
                    Ok(Msg::Resume(stream)) => {
                        if self.resume(stream) {
                            transport = self.conn.try_clone_stream().ok();
                            last_receive = Instant::now();
                            lost_at = None;
                        }
                    }
                    Ok(Msg::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                        self.close_peer();
                        return;
                    }
                    Ok(Msg::Abort) => {
                        let _ = self.dest.shutdown(Shutdown::Both);
                        let _ = self.conn.shutdown();
                        return;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if !self.conn.connected() || transport.is_none() {
                let since = *lost_at.get_or_insert_with(Instant::now);
                let Some(left) = self.disconnect.checked_sub(since.elapsed()) else {
                    return;
                };
                match self.rx.recv_timeout(left) {
                    Ok(Msg::Resume(stream)) => {
                        if self.resume(stream) {
                            transport = self.conn.try_clone_stream().ok();
                            last_receive = Instant::now();
                            lost_at = None;
                        }
                    }
                    Ok(Msg::Shutdown | Msg::Abort) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => return,
                }
                continue;
            }
            // Everything the client sent.
            loop {
                match self.conn.try_read_packet() {
                    Ok(Some(p)) => {
                        last_receive = Instant::now();
                        match self.packet(p.header(), p.payload(), &mut dest_open) {
                            Step::Continue => {}
                            Step::End => return,
                        }
                    }
                    Ok(None) => break,
                    Err(ConnError::Io(_)) => break,
                    Err(_) => return,
                }
            }
            if !self.conn.connected() {
                continue;
            }
            if last_receive.elapsed() >= PEER_SILENCE {
                let _ = self.conn.shutdown();
                continue;
            }
            if self.conn.has_buffered_read() {
                continue;
            }
            let Some(t) = transport.as_ref() else {
                continue;
            };
            let read_dest = dest_open && self.conn.can_buffer_write(CHUNK as i64 * 2);
            let mut fds = [
                PollFd::new(&self.wake, PollFlags::IN),
                PollFd::new(t, PollFlags::IN),
                PollFd::new(&self.dest, PollFlags::IN),
            ];
            let count = if read_dest { 3 } else { 2 };
            let wait = PEER_SILENCE.saturating_sub(last_receive.elapsed());
            let timeout = Timespec::try_from(wait).unwrap_or_default();
            match poll(&mut fds[..count], Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => return,
            }
            let woke = !fds[0].revents().is_empty();
            let dest_ready = read_dest && !fds[2].revents().is_empty();
            if woke {
                while self.wake.recv(&mut [0]).is_ok() {}
            }
            if dest_ready {
                let n = match self.dest.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(_) => 0,
                };
                if n == 0 {
                    // The daemon closed the connection: end the client's stream.
                    // It answers with TerminalClose, replayed after a recovery.
                    dest_open = false;
                    if self.send_data(Vec::new(), true).is_err() {
                        return;
                    }
                } else if self.send_data(buf[..n].to_vec(), false).is_err() {
                    return;
                }
            }
        }
    }

    fn packet(&mut self, header: u8, payload: &[u8], dest_open: &mut bool) -> Step {
        if header == TerminalPacketType::KeepAlive as u8 {
            let _ = self
                .conn
                .write_packet_live(TerminalPacketType::KeepAlive as u8, &[]);
            return Step::Continue;
        }
        if header == TerminalPacketType::TerminalClose as u8 {
            let _ = self.dest.shutdown(Shutdown::Both);
            let _ = self.conn.shutdown();
            return Step::End;
        }
        if header != TerminalPacketType::PortForwardData as u8 {
            return Step::Continue;
        }
        let Ok(data) = PortForwardData::decode(payload) else {
            return Step::End;
        };
        if data.socketid != Some(SOCKET_ID) || data.sourcetodestination != Some(true) {
            return Step::Continue;
        }
        let bytes = data.buffer.unwrap_or_default();
        if *dest_open && !bytes.is_empty() && self.dest.write_all(&bytes).is_err() {
            *dest_open = false;
            if self.send_data(Vec::new(), true).is_err() {
                return Step::End;
            }
        }
        if data.closed.unwrap_or(false) {
            let _ = self.dest.shutdown(Shutdown::Both);
            let _ = self.conn.shutdown();
            return Step::End;
        }
        if data.half_close.unwrap_or(false) {
            let _ = self.dest.shutdown(Shutdown::Write);
        }
        Step::Continue
    }

    /// Bytes to the client, or `closed` when the destination is done. A soft
    /// disconnect keeps them for replay; only a lost replay is fatal.
    fn send_data(&mut self, buffer: Vec<u8>, closed: bool) -> Result<(), ()> {
        let frame = PortForwardData {
            sourcetodestination: Some(false),
            socketid: Some(SOCKET_ID),
            buffer: (!buffer.is_empty()).then_some(buffer),
            closed: closed.then_some(true),
            ..Default::default()
        };
        match self.conn.write_packet_owned(
            TerminalPacketType::PortForwardData as u8,
            &frame.encode_to_vec(),
        ) {
            Ok(()) | Err(WritePacketError::ReplayOwned(_)) => Ok(()),
            Err(WritePacketError::BeforeReplay(_)) => Err(()),
        }
    }

    /// Recover onto a reconnected transport (server order: our catchup first),
    /// then a KeepAlive, which the client waits for before trusting the link.
    fn resume(&mut self, stream: TcpStream) -> bool {
        if stream.set_nodelay(true).is_err() {
            return false;
        }
        if self
            .conn
            .recover_with_exchange(stream, RECOVERY_TIMEOUT, RecoveryExchange::default())
            .is_err()
        {
            return false;
        }
        let ok = self
            .conn
            .write_packet_live(TerminalPacketType::KeepAlive as u8, &[])
            .is_ok();
        if ok {
            self.inner.recoveries.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    /// Daemon shutdown: end the client's stream now and drop the destination.
    fn close_peer(&mut self) {
        if self.conn.connected() {
            let frame = PortForwardData {
                sourcetodestination: Some(false),
                socketid: Some(SOCKET_ID),
                closed: Some(true),
                ..Default::default()
            };
            let _ = self.conn.write_packet_live_until(
                TerminalPacketType::PortForwardData as u8,
                &frame.encode_to_vec(),
                Instant::now() + Duration::from_millis(500),
            );
        }
        let _ = self.dest.shutdown(Shutdown::Both);
        let _ = self.conn.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(destinations: Vec<u16>, limits: Limits) -> EtServer {
        EtServer::bind("127.0.0.1:0", destinations, limits).expect("bind")
    }

    #[test]
    fn credentials_are_single_use_shaped_and_bounded() {
        let s = server(
            vec![],
            Limits {
                max_pending: 2,
                ..Limits::default()
            },
        );
        let a = s.create_session().expect("first");
        assert_eq!(a.passkey.len(), 32);
        assert!(et_core::keys::passkey_to_key(&a.passkey).is_some());
        let b = s.create_session().expect("second");
        assert_ne!(a.id, b.id);
        assert!(matches!(
            s.create_session(),
            Err(CreateError::TooManyPending)
        ));
        s.shutdown(Duration::ZERO);
        assert!(matches!(s.create_session(), Err(CreateError::Stopped)));
    }

    #[test]
    fn expired_credentials_free_their_slot() {
        let s = server(
            vec![],
            Limits {
                max_pending: 1,
                pending_ttl: Duration::from_millis(20),
                ..Limits::default()
            },
        );
        s.create_session().expect("first");
        thread::sleep(Duration::from_millis(40));
        s.create_session().expect("after expiry");
    }

    #[test]
    fn destination_must_be_an_own_loopback_listener() {
        let own = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = own.local_addr().expect("addr").port();
        let inner = Inner {
            port: 0,
            destinations: vec![port],
            limits: Limits::default(),
            state: Mutex::default(),
            stopping: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
            recoveries: AtomicUsize::new(0),
        };
        let req = |name: &str, port: u16| PortForwardDestinationRequest {
            fd: Some(1),
            destination: Some(et_core::proto::SocketEndpoint {
                name: Some(name.into()),
                port: Some(port.into()),
            }),
            window: None,
        };
        assert!(connect_destination(&inner, &req("127.0.0.1", port)).is_ok());
        assert!(connect_destination(&inner, &req("localhost", port)).is_ok());
        assert!(connect_destination(&inner, &req("127.0.0.1", port.wrapping_add(1))).is_err());
        assert!(connect_destination(&inner, &req("10.0.0.1", port)).is_err());
        assert!(connect_destination(&inner, &req("example.com", port)).is_err());
    }
}
