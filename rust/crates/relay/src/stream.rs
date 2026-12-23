//! One duplex byte stream over an encrypted relay WebSocket.
//!
//! A driver task owns the socket, so the reading and the writing half of a
//! [`RelayStream`] can live in different tasks and pings and hello retries are
//! answered while the stream is idle. A bounded pipe joins the two: when the
//! application stops reading, the driver stops reading the socket, and when the
//! socket stops accepting, the application's writes wait.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures::stream::{SplitSink, SplitStream};
use futures::task::AtomicWaker;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, WriteHalf,
};
use tokio::sync::Notify;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::keypair::DaemonKeypair;
use crate::records::{FrameKind, MAX_CHUNK_DATA_BYTES};
use crate::secure::{
    ChannelError, ClientHandshake, DaemonHandshake, Inbound, Opener, Sealer, SecureChannel, Wire,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_RETRY: Duration = Duration::from_secs(1);
/// How long a dropped stream may take to send what it accepted, and how long
/// each step of the closing handshake may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes buffered in each direction between the application and the driver.
const PIPE_BYTES: usize = 256 * 1024;
/// A WebSocket close frame has room for this much reason text.
const MAX_CLOSE_REASON_BYTES: usize = 123;

/// The message socket under a channel.
pub trait MessageSocket:
    Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Send + Unpin + 'static
{
}

impl<S> MessageSocket for S where
    S: Stream<Item = Result<Message, WsError>>
        + Sink<Message, Error = WsError>
        + Send
        + Unpin
        + 'static
{
}

#[derive(Debug, thiserror::Error)]
pub enum HandshakeError {
    #[error("relay handshake timed out")]
    Timeout,
    #[error("connection closed during handshake")]
    Closed,
    /// The relay or the peer closed with a reason, such as the relay's own checks of the hello.
    #[error("connection closed during handshake: {code} {reason}")]
    ClosedWith { code: u16, reason: String },
    #[error("connection failed during handshake: {0}")]
    Socket(#[from] WsError),
    #[error("relay handshake refused: {0}")]
    Channel(#[from] ChannelError),
    #[error("invalid daemon key: {0}")]
    Key(String),
}

/// Secures `socket` as the daemon. On an error the socket is closed with the
/// matching code, or dropped when the client never finished the handshake.
pub async fn accept<S: MessageSocket>(
    mut socket: S,
    key: Arc<DaemonKeypair>,
) -> Result<RelayStream, HandshakeError> {
    match timeout(HANDSHAKE_TIMEOUT, daemon_handshake(&mut socket, &key)).await {
        Ok(Ok((channel, ready_text))) => Ok(RelayStream::spawn(socket, channel, ready_text)),
        Ok(Err(error)) => Err(refuse(socket, error)),
        Err(_) => Err(HandshakeError::Timeout),
    }
}

async fn daemon_handshake<S: MessageSocket>(
    socket: &mut S,
    key: &DaemonKeypair,
) -> Result<(SecureChannel, Utf8Bytes), HandshakeError> {
    let hello = loop {
        match socket.next().await.ok_or(HandshakeError::Closed)?? {
            Message::Text(text) => break text,
            Message::Binary(_) => {
                return Err(ChannelError::handshake("Invalid hello message (binary frame)").into());
            }
            Message::Close(frame) => return Err(closed(frame)),
            Message::Ping(_) => socket.flush().await?,
            Message::Pong(_) | Message::Frame(_) => {}
        }
    };
    let (ready_text, channel) = DaemonHandshake::new(key).accept_hello(&hello)?;
    let ready_text = Utf8Bytes::from(ready_text);
    socket.send(Message::Text(ready_text.clone())).await?;
    Ok((channel, ready_text))
}

/// Secures `socket` as a client of the daemon that owns `daemon_public_key_b64`.
/// The app has its own client; this one is for Rust callers and tests.
pub async fn connect<S: MessageSocket>(
    mut socket: S,
    daemon_public_key_b64: &str,
) -> Result<RelayStream, HandshakeError> {
    let handshake = ClientHandshake::new(daemon_public_key_b64)
        .map_err(|error| HandshakeError::Key(error.to_string()))?;
    match timeout(HANDSHAKE_TIMEOUT, client_handshake(&mut socket, handshake)).await {
        Ok(Ok(channel)) => Ok(RelayStream::spawn(socket, channel, Utf8Bytes::default())),
        Ok(Err(error)) => Err(refuse(socket, error)),
        Err(_) => Err(HandshakeError::Timeout),
    }
}

async fn client_handshake<S: MessageSocket>(
    socket: &mut S,
    handshake: ClientHandshake,
) -> Result<SecureChannel, HandshakeError> {
    let mut retry = interval(HANDSHAKE_RETRY);
    retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let message = tokio::select! {
            _ = retry.tick() => {
                socket.send(Message::text(handshake.hello_text())).await?;
                continue;
            }
            message = socket.next() => message.ok_or(HandshakeError::Closed)??,
        };
        match message {
            Message::Text(text) => return Ok(handshake.accept_ready(&text)?),
            Message::Close(frame) => return Err(closed(frame)),
            Message::Ping(_) => socket.flush().await?,
            Message::Binary(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

fn closed(frame: Option<CloseFrame>) -> HandshakeError {
    frame.map_or(HandshakeError::Closed, |frame| HandshakeError::ClosedWith {
        code: frame.code.into(),
        reason: frame.reason.to_string(),
    })
}

/// Closes a socket whose handshake failed, without holding up the caller.
fn refuse<S: MessageSocket>(socket: S, error: HandshakeError) -> HandshakeError {
    if let HandshakeError::Channel(channel) = &error {
        let frame = close_frame(channel.close_code, &channel.close_reason);
        tokio::spawn(async move {
            let (mut sink, mut stream) = socket.split();
            send_close(&mut sink, Some(frame)).await;
            drain(&mut stream).await;
        });
    }
    error
}

/// The decrypted byte stream. Reads end with EOF when the peer closes the
/// WebSocket and with an error when the connection or a record fails.
///
/// `flush` waits until the socket took everything written so far. `shutdown`
/// also closes the WebSocket: there is no half-close. Dropping the stream sends
/// what was written, then closes.
pub struct RelayStream {
    pipe: DuplexStream,
    shared: Arc<Shared>,
    accepted: u64,
    _dropped: DropGuard,
}

/// What the driver tells the application's side.
#[derive(Default)]
struct Shared {
    /// Application bytes the socket has taken.
    flushed: AtomicU64,
    /// The driver will take no more bytes.
    finished: AtomicBool,
    write_waker: AtomicWaker,
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        self.write_waker.wake();
    }

    fn fail(&self, reason: String) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
    }

    fn failure(&self) -> Option<io::Error> {
        let failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        let reason = failure.as_ref()?;
        Some(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            reason.clone(),
        ))
    }

    fn broken(&self) -> io::Error {
        self.failure()
            .unwrap_or_else(|| io::ErrorKind::BrokenPipe.into())
    }
}

impl RelayStream {
    fn spawn<S: MessageSocket>(socket: S, channel: SecureChannel, ready_text: Utf8Bytes) -> Self {
        let (pipe, driver_pipe) = tokio::io::duplex(PIPE_BYTES);
        let shared = Arc::new(Shared::default());
        let dropped = CancellationToken::new();
        tokio::spawn(drive(
            socket,
            channel,
            ready_text,
            driver_pipe,
            Finisher(shared.clone()),
            dropped.clone(),
        ));
        Self {
            pipe,
            shared,
            accepted: 0,
            _dropped: dropped.drop_guard(),
        }
    }

    /// Ready once `done` holds. `done` is checked again after the waker is
    /// registered, so a change in between is not missed.
    fn poll_driver(&self, cx: &Context<'_>, done: impl Fn(&Shared) -> bool) -> Poll<()> {
        if done(&self.shared) {
            return Poll::Ready(());
        }
        self.shared.write_waker.register(cx.waker());
        if done(&self.shared) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn all_flushed(&self) -> bool {
        self.shared.flushed.load(Ordering::Acquire) >= self.accepted
    }
}

impl AsyncRead for RelayStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.pipe).poll_read(cx, buf))?;
        // The driver records a failure before it closes the pipe.
        if buf.filled().len() == before
            && buf.remaining() > 0
            && let Some(error) = self.shared.failure()
        {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for RelayStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match ready!(Pin::new(&mut self.pipe).poll_write(cx, buf)) {
            Ok(written) => {
                self.accepted += written as u64;
                Poll::Ready(Ok(written))
            }
            Err(_) => Poll::Ready(Err(self.shared.broken())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let accepted = self.accepted;
        ready!(self.poll_driver(cx, |shared| {
            shared.flushed.load(Ordering::Acquire) >= accepted
                || shared.finished.load(Ordering::Acquire)
        }));
        Poll::Ready(if self.all_flushed() {
            Ok(())
        } else {
            Err(self.shared.broken())
        })
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.pipe).poll_shutdown(cx))?;
        ready!(self.poll_driver(cx, |shared| shared.finished.load(Ordering::Acquire)));
        Poll::Ready(if self.all_flushed() {
            Ok(())
        } else {
            Err(self.shared.broken())
        })
    }
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// Wakes the application's side even if the driver is aborted.
struct Finisher(Arc<Shared>);

impl Drop for Finisher {
    fn drop(&mut self) {
        self.0.finish();
    }
}

enum End {
    /// The application shut the stream down, and everything it wrote is sent.
    Local,
    /// The peer closed the WebSocket.
    Peer,
    /// The socket failed; there is nothing left to say on it.
    Socket(String),
    Channel(ChannelError),
}

/// Work the receiving loop leaves to the sending loop, which owns the sink.
#[derive(Default)]
struct Replies {
    ready_due: AtomicBool,
    due: Notify,
}

async fn drive<S: MessageSocket>(
    socket: S,
    channel: SecureChannel,
    ready_text: Utf8Bytes,
    pipe: DuplexStream,
    finisher: Finisher,
    dropped: CancellationToken,
) {
    let SecureChannel { sealer, opener } = channel;
    let shared = finisher.0.clone();
    let (mut sink, mut stream) = socket.split();
    let (mut from_app, mut to_app) = tokio::io::split(pipe);
    let replies = Replies::default();
    // Whichever loop ends first ends the connection, and both drop their keys.
    let end = tokio::select! {
        end = receive(&mut stream, opener, &mut to_app, &replies) => end,
        end = transmit(&mut sink, sealer, &mut from_app, &replies, &ready_text, &shared) => end,
        () = abandoned(&dropped) => End::Socket("closed before all data was sent".into()),
    };
    // Record a failure before the pipe closes, so a reader can't mistake it for EOF.
    match &end {
        End::Local | End::Peer => {}
        End::Socket(reason) => shared.fail(reason.clone()),
        End::Channel(error) => shared.fail(error.to_string()),
    }
    drop((from_app, to_app));
    let close = match end {
        End::Socket(reason) => {
            tracing::debug!(reason, "relay connection lost");
            return;
        }
        End::Local => {
            // `shutdown` waits for `finish`, so the close frame goes first.
            send_close(&mut sink, Some(close_frame(1000, "Normal closure"))).await;
            drop(finisher);
            drain(&mut stream).await;
            return;
        }
        End::Peer => None,
        End::Channel(error) => {
            tracing::warn!(%error, code = error.close_code, "relay channel failed");
            Some(close_frame(error.close_code, &error.close_reason))
        }
    };
    drop(finisher);
    send_close(&mut sink, close).await;
    drain(&mut stream).await;
}

/// Opens the peer's messages and passes their bytes to the application. Waits
/// while the application's pipe is full, which stops reading from the socket.
async fn receive<S: MessageSocket>(
    stream: &mut SplitStream<S>,
    mut opener: Opener,
    to_app: &mut WriteHalf<DuplexStream>,
    replies: &Replies,
) -> End {
    let mut app_reads = true;
    loop {
        let inbound = match stream.next().await {
            Some(Ok(Message::Binary(record))) => opener.open_binary(&record),
            Some(Ok(Message::Text(text))) => opener.open_text(&text),
            Some(Ok(Message::Ping(_))) => {
                // The WebSocket layer queued the pong; the sending loop flushes it.
                replies.due.notify_one();
                continue;
            }
            Some(Ok(Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Ok(Message::Close(_))) | None => return End::Peer,
            Some(Err(error)) => return End::Socket(error.to_string()),
        };
        match inbound {
            Ok(Inbound::Frame(frame)) if frame.kind == FrameKind::Binary => {
                // A dropped stream still has to send what it accepted, so keep
                // reading: the peer may not read until it is done writing.
                app_reads = app_reads && to_app.write_all(&frame.data).await.is_ok();
            }
            Ok(Inbound::Frame(_)) => {
                return End::Channel(ChannelError::new(
                    opener.failure_close_code(),
                    "text record on a byte stream",
                ));
            }
            Ok(Inbound::RepeatReady) => {
                replies.ready_due.store(true, Ordering::Release);
                replies.due.notify_one();
            }
            Ok(Inbound::Ignored) => {}
            Err(error) => return End::Channel(error),
        }
    }
}

/// Sends the application's bytes, and the replies `receive` asks for.
async fn transmit<S: MessageSocket>(
    sink: &mut SplitSink<S, Message>,
    mut sealer: Sealer,
    from_app: &mut ReadHalf<DuplexStream>,
    replies: &Replies,
    ready_text: &Utf8Bytes,
    shared: &Shared,
) -> End {
    let mut buffer = vec![0; MAX_CHUNK_DATA_BYTES];
    loop {
        // Both branches only wait here; a send, once started, runs to its end.
        let read = tokio::select! {
            biased;
            () = replies.due.notified() => None,
            read = from_app.read(&mut buffer) => Some(read),
        };
        let sent = match read {
            // Copies of the hello that arrive while one ready is due share it.
            None if replies.ready_due.swap(false, Ordering::AcqRel) => {
                sink.send(Message::Text(ready_text.clone())).await
            }
            None => sink.flush().await,
            Some(Ok(0)) => return End::Local,
            Some(Ok(bytes)) => {
                let message = match sealer.seal(FrameKind::Binary, &buffer[..bytes]) {
                    Ok(Wire::Binary(record)) => Message::Binary(record.into()),
                    Ok(Wire::Text(record)) => Message::Text(record.into()),
                    Err(error) => return End::Channel(error),
                };
                let sent = sink.send(message).await;
                if sent.is_ok() {
                    shared.flushed.fetch_add(bytes as u64, Ordering::AcqRel);
                    shared.write_waker.wake();
                }
                sent
            }
            Some(Err(error)) => return End::Socket(error.to_string()),
        };
        if let Err(error) = sent {
            return End::Socket(error.to_string());
        }
    }
}

/// Resolves when the application dropped the stream and its data has had
/// [`CLOSE_TIMEOUT`] to leave.
async fn abandoned(dropped: &CancellationToken) {
    dropped.cancelled().await;
    sleep(CLOSE_TIMEOUT).await;
}

fn close_frame(code: u16, reason: &str) -> CloseFrame {
    let end = reason.floor_char_boundary(MAX_CLOSE_REASON_BYTES);
    CloseFrame {
        code: code.into(),
        reason: Utf8Bytes::from(&reason[..end]),
    }
}

/// Sends our close frame, or with `None` answers the peer's.
async fn send_close<S: MessageSocket>(sink: &mut SplitSink<S, Message>, frame: Option<CloseFrame>) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        match frame {
            Some(frame) => sink.send(Message::Close(Some(frame))).await,
            None => sink.close().await,
        }
    })
    .await;
}

/// Reads until the peer's close. Dropping a TCP socket with unread data resets
/// it, which can destroy the last bytes and the close frame on their way out.
async fn drain<S: MessageSocket>(stream: &mut SplitStream<S>) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        while let Some(Ok(_)) = stream.next().await {}
    })
    .await;
}
