//! Paseo's WebSocket handshake over an already established byte tunnel.
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread;

use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{
    CONNECTION, HOST, SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const BRIDGE_CHUNK: usize = 16 * 1024;
const SOCKBUF: usize = 16 * 1024;
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
const MAX_FRAME_HEADER_SIZE: usize = 14;

/// The SDK's blocking byte stream. One read and one write may run at the same
/// time. Closing must wake both operations and prevent future use.
pub trait ByteStream: Send + Sync + 'static {
    fn read(&self, bytes: &mut [u8]) -> io::Result<usize>;
    fn write_all(&self, bytes: &[u8]) -> io::Result<()>;
    fn close(&self);
}

struct Control {
    tunnel: Box<dyn ByteStream>,
    socket: UnixStream,
    failure: Mutex<Option<(io::ErrorKind, String)>>,
}

impl Control {
    fn stop(&self, error: io::Error) {
        {
            let mut failure = self.failure.lock().unwrap();
            if failure.is_some() {
                return;
            }
            *failure = Some((error.kind(), error.to_string()));
        }
        let _ = self.socket.shutdown(Shutdown::Both);
        self.tunnel.close();
    }

    fn check(&self) -> io::Result<()> {
        match &*self.failure.lock().unwrap() {
            Some((kind, message)) => Err(io::Error::new(*kind, message.clone())),
            None => Ok(()),
        }
    }
}

#[derive(Clone)]
pub struct Cancellation(Arc<Control>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.stop(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "ET bridge cancelled",
        ));
    }
}

/// A bounded async adapter using a connected Unix socket pair. There is no
/// filesystem socket, local listen port, or loopback proxy to connect to.
pub struct Bridge {
    socket: tokio::net::UnixStream,
    cancellation: Cancellation,
}

impl Bridge {
    pub fn attach(tunnel: impl ByteStream) -> io::Result<Self> {
        let (async_socket, socket) = UnixStream::pair()?;
        for endpoint in [&async_socket, &socket] {
            SockRef::from(endpoint).set_send_buffer_size(SOCKBUF)?;
        }
        async_socket.set_nonblocking(true)?;
        let async_socket = tokio::net::UnixStream::from_std(async_socket)?;
        let control = Arc::new(Control {
            tunnel: Box::new(tunnel),
            socket,
            failure: Mutex::new(None),
        });
        let bridge = Self {
            socket: async_socket,
            cancellation: Cancellation(control.clone()),
        };
        start_pump("et-bridge-read", control.clone(), pump_read)?;
        start_pump("et-bridge-write", control, pump_write)?;
        Ok(bridge)
    }

    pub fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

fn start_pump(
    name: &str,
    control: Arc<Control>,
    pump: fn(&Control) -> io::Result<()>,
) -> io::Result<()> {
    thread::Builder::new().name(name.into()).spawn(move || {
        if let Err(error) = pump(&control) {
            control.stop(error);
        }
    })?;
    Ok(())
}

fn pump_read(control: &Control) -> io::Result<()> {
    let mut buffer = [0; BRIDGE_CHUNK];
    loop {
        let length = control.tunnel.read(&mut buffer)?;
        if length == 0 {
            return control.socket.shutdown(Shutdown::Write);
        }
        (&control.socket).write_all(&buffer[..length])?;
    }
}

fn pump_write(control: &Control) -> io::Result<()> {
    let mut buffer = [0; BRIDGE_CHUNK];
    loop {
        let length = (&control.socket).read(&mut buffer)?;
        if length == 0 {
            return Ok(());
        }
        control.tunnel.write_all(&buffer[..length])?;
    }
}

impl AsyncRead for Bridge {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.cancellation.0.check()?;
        let before = output.filled().len();
        match Pin::new(&mut self.socket).poll_read(cx, output) {
            Poll::Ready(Ok(())) if before == output.filled().len() => {
                Poll::Ready(self.cancellation.0.check())
            }
            other => other,
        }
    }
}

impl AsyncWrite for Bridge {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.cancellation.0.check()?;
        Pin::new(&mut self.socket).poll_write(cx, input)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.cancellation.0.check()?;
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

pub struct DialOptions {
    pub port: u16,
    pub headers: Vec<(String, String)>,
    pub subprotocols: Vec<String>,
    pub max_message_bytes: usize,
}

impl Default for DialOptions {
    fn default() -> Self {
        Self {
            port: 6767,
            headers: Vec::new(),
            subprotocols: Vec::new(),
            max_message_bytes: MAX_MESSAGE_SIZE,
        }
    }
}

pub type WebSocket = tokio_tungstenite::WebSocketStream<Bridge>;

pub async fn dial(bridge: Bridge, options: &DialOptions) -> io::Result<WebSocket> {
    if options.port == 0 || !(1..=MAX_MESSAGE_SIZE).contains(&options.max_message_bytes) {
        return Err(invalid_options());
    }
    let mut request = format!("ws://127.0.0.1:{}/ws", options.port)
        .into_client_request()
        .map_err(|_| invalid_options())?;
    let headers = request.headers_mut();
    let reserved = [
        HOST,
        CONNECTION,
        UPGRADE,
        SEC_WEBSOCKET_EXTENSIONS,
        SEC_WEBSOCKET_KEY,
        SEC_WEBSOCKET_PROTOCOL,
        SEC_WEBSOCKET_VERSION,
    ];
    for (name, value) in &options.headers {
        let name = HeaderName::try_from(name).map_err(|_| invalid_options())?;
        if reserved.contains(&name) {
            return Err(invalid_options());
        }
        headers.insert(
            name,
            HeaderValue::try_from(value).map_err(|_| invalid_options())?,
        );
    }
    if !options.subprotocols.is_empty() {
        if options
            .subprotocols
            .iter()
            .any(|protocol| HeaderName::try_from(protocol).is_err())
        {
            return Err(invalid_options());
        }
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::try_from(options.subprotocols.join(", "))
                .map_err(|_| invalid_options())?,
        );
    }
    let config = WebSocketConfig::default()
        .read_buffer_size(BRIDGE_CHUNK)
        .write_buffer_size(0)
        .max_write_buffer_size(options.max_message_bytes + MAX_FRAME_HEADER_SIZE)
        .max_message_size(Some(options.max_message_bytes))
        .max_frame_size(Some(options.max_message_bytes));
    tokio_tungstenite::client_async_with_config(request, bridge, Some(config))
        .await
        .map(|(socket, _)| socket)
        .map_err(|error| match error {
            tokio_tungstenite::tungstenite::Error::Io(error) => error,
            // HTTP errors can contain the daemon response. Keep diagnostics
            // free of header values, bodies, and other peer-controlled data.
            _ => io::Error::new(io::ErrorKind::InvalidData, "Paseo WebSocket upgrade failed"),
        })
}

fn invalid_options() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid Paseo WebSocket options",
    )
}

mod native_socket;
pub use native_socket::NativeSocket;
