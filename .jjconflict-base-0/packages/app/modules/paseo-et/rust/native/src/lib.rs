use std::ffi::c_int;
use std::io;
use std::net::ToSocketAddrs;
use std::ptr;
use std::slice;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::prelude::*;
use et_tunnel::{ssh, Config, OpenCancellation, Tunnel};
use paseo_et_websocket::{ByteStream, DialOptions, NativeSocket};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

const FRAME_LIMIT: usize = 16 * 1024 * 1024;
const SETTINGS_LIMIT: usize = 160 * 1024;
const OK: c_int = 0;
const END: c_int = 1;
const INVALID: c_int = 2;
const SSH: c_int = 3;
const TUNNEL: c_int = 4;
const UPGRADE: c_int = 5;
const IO: c_int = 6;
const CLOSED: c_int = 7;

pub struct Socket {
    websocket: NativeSocket,
    opening: OpenCancellation,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    started: bool,
    closed: bool,
    tunnel: Option<Arc<Tunnel>>,
    first_password: Option<String>,
}

pub struct Frame {
    data: Vec<u8>,
    binary: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    host: String,
    ssh_port: u16,
    et_port: u16,
    daemon_port: u16,
    username: String,
    private_key: String,
    host_key: String,
    password: String,
    headers: Vec<(String, String)>,
    protocols: Vec<String>,
}

struct Stream(Arc<Tunnel>);

impl ByteStream for Stream {
    fn read(&self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes).map_err(io_error)
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        self.0.write(bytes).map_err(io_error)
    }

    fn close(&self) {
        self.0.close();
    }
}

fn io_error(error: et_tunnel::Error) -> io::Error {
    io::Error::other(format!("ET stream failed ({error:?})"))
}

// Arguments are caller-owned for the duration of each C call. Swift keeps Socket
// alive through concurrent I/O and calls close before releasing it.
unsafe fn input<'a>(data: *const u8, len: usize, cap: usize) -> Result<&'a [u8], c_int> {
    if len > cap || (len != 0 && data.is_null()) {
        return Err(INVALID);
    }
    if len == 0 {
        return Ok(&[]);
    }
    Ok(unsafe { slice::from_raw_parts(data, len) })
}

#[no_mangle]
pub extern "C" fn paseo_et_new() -> *mut Socket {
    Box::into_raw(Box::new(Socket {
        websocket: NativeSocket::new(),
        opening: OpenCancellation::default(),
        state: Mutex::new(State::default()),
    }))
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_free(socket: *mut Socket) {
    if !socket.is_null() {
        unsafe { drop(Box::from_raw(socket)) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_validate_key(data: *const u8, len: usize) -> c_int {
    let validated = unsafe { input(data, len, 64 * 1024) }
        .ok()
        .and_then(|data| std::str::from_utf8(data).ok())
        .and_then(|pem| ssh_key::PrivateKey::from_openssh(pem).ok())
        .is_some_and(|key| !key.is_encrypted());
    if validated {
        OK
    } else {
        INVALID
    }
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_connect(
    socket: *const Socket,
    data: *const u8,
    len: usize,
) -> c_int {
    let Some(socket) = (unsafe { socket.as_ref() }) else {
        return INVALID;
    };
    let result = (|| {
        let data = unsafe { input(data, len, SETTINGS_LIMIT) }?;
        let settings = serde_json::from_slice::<Settings>(data).map_err(|_| INVALID)?;
        socket.connect(settings)
    })();
    result.map_or_else(|code| code, |()| OK)
}

impl Socket {
    fn connect(&self, settings: Settings) -> Result<(), c_int> {
        if settings.host.is_empty()
            || settings.host.len() > 253
            || settings.username.is_empty()
            || settings.username.len() > 256
            || settings.password.len() > 4096
            || settings.ssh_port == 0
            || settings.et_port == 0
            || settings.daemon_port == 0
        {
            return Err(INVALID);
        }
        {
            let mut state = self.state.lock().unwrap();
            if state.started || state.closed {
                return Err(CLOSED);
            }
            state.started = true;
        }
        let private_key = BASE64_STANDARD
            .decode(settings.private_key)
            .map_err(|_| INVALID)?;
        if private_key.len() > 64 * 1024 {
            return Err(INVALID);
        }
        let pem = std::str::from_utf8(&private_key).map_err(|_| INVALID)?;
        let mut fields = settings.host_key.split_ascii_whitespace();
        if fields.next() != Some("ssh-ed25519") {
            return Err(INVALID);
        }
        let expected = BASE64_STANDARD
            .decode(fields.next().ok_or(INVALID)?)
            .map_err(|_| INVALID)?;
        if expected.len() != 51 || !expected.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20") {
            return Err(INVALID);
        }
        let hostname = settings
            .host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&settings.host);
        let mut addresses = (hostname, settings.ssh_port)
            .to_socket_addrs()
            .map_err(|_| SSH)?;
        let first_address = addresses.next().ok_or(SSH)?;
        let address = if first_address.is_ipv4() {
            first_address
        } else {
            addresses
                .find(|address| address.is_ipv4())
                .unwrap_or(first_address)
        };
        let credentials = ssh::bootstrap_cancellable(
            address,
            &settings.username,
            ssh::Authentication::PrivateKey {
                pem,
                passphrase: None,
            },
            |offered| expected == offered,
            Duration::from_secs(8),
            &self.opening,
        )
        .map_err(|error| {
            if error == et_tunnel::Error::Closed {
                CLOSED
            } else {
                SSH
            }
        })?;
        let stream = Arc::new(
            Tunnel::open_cancellable_with_recovery_host(
                Config {
                    endpoint: (address.ip(), settings.et_port).into(),
                    id: credentials.id,
                    key: credentials.key,
                    target: "127.0.0.1".into(),
                    port: settings.daemon_port,
                    budget: Duration::from_secs(12),
                },
                hostname,
                &self.opening,
            )
            .map_err(|error| {
                if error == et_tunnel::Error::Closed {
                    CLOSED
                } else {
                    TUNNEL
                }
            })?,
        );
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                stream.close();
                return Err(CLOSED);
            }
            state.tunnel = Some(stream.clone());
            state.first_password = Some(settings.password);
        }
        let result = self.websocket.connect(
            Stream(stream),
            DialOptions {
                port: settings.daemon_port,
                headers: settings.headers,
                subprotocols: settings.protocols,
                ..DialOptions::default()
            },
        );
        if result.is_err() {
            self.close();
            return Err(UPGRADE);
        }
        Ok(())
    }

    fn send(&self, data: &[u8], binary: bool) -> Result<(), c_int> {
        let password = self.state.lock().unwrap().first_password.take();
        let message = if let Some(password) = password.filter(|password| !password.is_empty()) {
            if binary {
                return Err(INVALID);
            }
            let mut value: Value = serde_json::from_slice(data).map_err(|_| INVALID)?;
            let hello = value.as_object_mut().ok_or(INVALID)?;
            if hello.get("type").and_then(Value::as_str) != Some("hello") {
                return Err(INVALID);
            }
            hello
                .entry("auth")
                .or_insert_with(|| json!({"kind":"password","password":password}));
            let text = serde_json::to_string(&value).map_err(|_| INVALID)?;
            if text.len() > FRAME_LIMIT {
                return Err(INVALID);
            }
            Message::text(text)
        } else if binary {
            Message::binary(data.to_vec())
        } else {
            Message::text(std::str::from_utf8(data).map_err(|_| INVALID)?.to_owned())
        };
        self.websocket.send(message).map_err(|_| IO)
    }

    fn close(&self) {
        let stream = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.first_password.take();
            state.tunnel.take()
        };
        self.opening.cancel();
        self.websocket.close();
        if let Some(stream) = stream {
            stream.close();
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.close();
    }
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_send(
    socket: *const Socket,
    data: *const u8,
    len: usize,
    binary: bool,
) -> c_int {
    let Some(socket) = (unsafe { socket.as_ref() }) else {
        return INVALID;
    };
    let result =
        unsafe { input(data, len, FRAME_LIMIT) }.and_then(|data| socket.send(data, binary));
    result.map_or_else(|code| code, |()| OK)
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_read(socket: *const Socket, output: *mut *mut Frame) -> c_int {
    let (Some(socket), Some(output)) = (unsafe { (socket.as_ref(), output.as_mut()) }) else {
        return INVALID;
    };
    *output = ptr::null_mut();
    let frame = match socket.websocket.read() {
        Ok(Some(Message::Text(text))) => Frame {
            data: text.as_bytes().to_vec(),
            binary: false,
        },
        Ok(Some(Message::Binary(bytes))) => Frame {
            data: bytes.to_vec(),
            binary: true,
        },
        Ok(_) => return END,
        Err(_) => return IO,
    };
    *output = Box::into_raw(Box::new(frame));
    OK
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_frame_data(
    frame: *const Frame,
    length: *mut usize,
    binary: *mut bool,
) -> *const u8 {
    let (Some(frame), Some(length), Some(binary)) =
        (unsafe { (frame.as_ref(), length.as_mut(), binary.as_mut()) })
    else {
        return ptr::null();
    };
    *length = frame.data.len();
    *binary = frame.binary;
    frame.data.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_frame_free(frame: *mut Frame) {
    if !frame.is_null() {
        unsafe { drop(Box::from_raw(frame)) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_path_changed(socket: *const Socket) {
    if let Some(socket) = unsafe { socket.as_ref() } {
        if let Some(tunnel) = &socket.state.lock().unwrap().tunnel {
            tunnel.path_changed();
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn paseo_et_close(socket: *const Socket) {
    if let Some(socket) = unsafe { socket.as_ref() } {
        socket.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_settings_and_invalid_keys_at_the_abi_boundary() {
        let socket = paseo_et_new();
        let malformed = b"not a key or settings";
        unsafe {
            assert_eq!(paseo_et_connect(socket, ptr::null(), 1), INVALID);
            assert_eq!(
                paseo_et_connect(socket, malformed.as_ptr(), malformed.len()),
                INVALID
            );
            assert_eq!(
                paseo_et_validate_key(malformed.as_ptr(), malformed.len()),
                INVALID
            );
            paseo_et_close(socket);
            paseo_et_close(socket);
            paseo_et_free(socket);
        }
    }

    #[test]
    fn closes_a_socket_idempotently_before_connect() {
        let socket = paseo_et_new();
        let bytes = [0u8, 255];
        let mut frame = ptr::null_mut();
        unsafe {
            paseo_et_close(socket);
            paseo_et_close(socket);
            assert_eq!(paseo_et_send(socket, bytes.as_ptr(), bytes.len(), true), IO);
            assert_eq!(paseo_et_read(socket, &mut frame), END);
            assert!(frame.is_null());
            paseo_et_free(socket);
        }
    }

    #[test]
    fn close_interrupts_a_stalled_ssh_handshake() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let owner: Arc<Socket> = Arc::from(unsafe { Box::from_raw(paseo_et_new()) });
        let connecting = owner.clone();

        let mut host_key = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        host_key.extend([1u8; 32]);
        let settings = json!({
            "host": "127.0.0.1", "sshPort": port, "etPort": port, "daemonPort": port,
            "username": "fixture", "privateKey": BASE64_STANDARD.encode(b"fixture"),
            "hostKey": format!("ssh-ed25519 {}", BASE64_STANDARD.encode(host_key)),
            "password": "", "headers": [], "protocols": []
        })
        .to_string();
        let (completed, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let status = unsafe {
                paseo_et_connect(Arc::as_ptr(&connecting), settings.as_ptr(), settings.len())
            };
            completed.send(status).ok();
        });

        // Wait for libssh2 to send its identification, then leave it waiting for
        // the server banner. Closing the app socket must cut this TCP connection.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut peer = loop {
            match listener.accept() {
                Ok((peer, _)) => break peer,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "SSH did not reach its fixture");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Could not accept SSH fixture connection: {error}"),
            }
        };
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'S']);
        unsafe { paseo_et_close(Arc::as_ptr(&owner)) };
        let status = result.recv_timeout(Duration::from_secs(1));
        drop(peer);
        worker.join().unwrap();
        assert_eq!(status, Ok(CLOSED));
    }
}
