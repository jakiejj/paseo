//! Port of `packages/server/src/server/relay-transport.test.ts` against an in-process
//! fake relay (a tokio-tungstenite server on an ephemeral port), plus the pure URL,
//! control-message and backoff rules of relay-transport.ts.
//!
//! Waits end when the event happens. Timers are injected with short values. The only
//! fixed-length waits are bounded absence checks, marked where they occur.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use paseo_relay::keypair::DaemonKeypair;
use paseo_relay::stream;
use paseo_relay::transport::{
    self, ControlMessage, Incoming, RelayConfig, Status, Timings, build_relay_websocket_url,
    parse_control_message, reconnect_delay,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};
use tokio_util::sync::CancellationToken;

/// Upper bound on any wait for a relay event. A passing wait returns as soon as the
/// event happens, so this only bounds a failing one.
const WAIT: Duration = Duration::from_secs(10);

/// Window for a bounded absence check: the daemon must not dial in this long.
const ABSENCE_WINDOW: Duration = Duration::from_millis(300);

/// Bound for "closes at once" on cancel: the sockets close without any timer firing.
const PROMPT: Duration = Duration::from_secs(2);

type Query = HashMap<String, String>;

/// A socket the fake relay accepted from the daemon.
struct RelayConn {
    query: Query,
    ws: WebSocketStream<TcpStream>,
}

impl RelayConn {
    fn connection_id(&self) -> Option<&str> {
        self.query.get("connectionId").map(String::as_str)
    }
}

/// Every upgrade request reaches `attempts`. Accepted sockets reach `conns`.
struct FakeRelay {
    endpoint: String,
    attempts: mpsc::UnboundedReceiver<Query>,
    conns: mpsc::UnboundedReceiver<RelayConn>,
}

async fn start_fake_relay(refused_ids: Vec<String>) -> FakeRelay {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake relay");
    let endpoint = format!(
        "127.0.0.1:{}",
        listener.local_addr().expect("local addr").port()
    );
    let (attempts_tx, attempts) = mpsc::unbounded_channel();
    let (conns_tx, conns) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let attempts_tx = attempts_tx.clone();
            let conns_tx = conns_tx.clone();
            let refused_ids = refused_ids.clone();
            tokio::spawn(async move {
                let mut query = Query::new();
                #[allow(
                    clippy::result_large_err,
                    reason = "tungstenite's Callback fixes the ErrorResponse type"
                )]
                let accepted = accept_hdr_async(tcp, |request: &Request, response: Response| {
                    query = parse_query(request.uri().query().unwrap_or_default());
                    let _ = attempts_tx.send(query.clone());
                    let refused = query
                        .get("connectionId")
                        .is_some_and(|id| refused_ids.contains(id));
                    if refused {
                        let refusal = tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(503)
                            .body(None::<String>)
                            .expect("refusal response");
                        return Err::<Response, ErrorResponse>(refusal);
                    }
                    Ok(response)
                })
                .await;
                if let Ok(ws) = accepted {
                    let _ = conns_tx.send(RelayConn { query, ws });
                }
            });
        }
    });
    FakeRelay {
        endpoint,
        attempts,
        conns,
    }
}

fn parse_query(raw: &str) -> Query {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match hex {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Short timers so the timing rules run in tens of milliseconds.
fn fast_timings() -> Timings {
    Timings {
        handshake: Duration::from_secs(5),
        control_ready: Duration::from_millis(300),
        control_ping: Duration::from_millis(50),
        // Generous, so only the stale test sees a stale socket.
        control_stale: Duration::from_secs(5),
        data_open: Duration::from_secs(5),
        reconnect_step: Duration::from_millis(10),
        reconnect_max: Duration::from_millis(50),
        write: Duration::from_secs(5),
    }
}

const SERVER_ID: &str = "srv_test";

struct Harness {
    relay: FakeRelay,
    incoming: mpsc::Receiver<Incoming>,
    status: watch::Receiver<Status>,
    cancel: CancellationToken,
    run: JoinHandle<()>,
    key: Arc<DaemonKeypair>,
}

impl Harness {
    async fn start(timings: Timings, refused_ids: Vec<String>) -> Self {
        let relay = start_fake_relay(refused_ids).await;
        let key = Arc::new(DaemonKeypair::generate().expect("daemon keypair"));
        let (out, incoming) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let cancel = CancellationToken::new();
        let cfg = RelayConfig {
            endpoint: relay.endpoint.clone(),
            use_tls: false,
            server_id: SERVER_ID.to_owned(),
        };
        let run = tokio::spawn(transport::run_with_timings(
            timings,
            cfg,
            Arc::clone(&key),
            out,
            status_tx,
            cancel.clone(),
        ));
        Self {
            relay,
            incoming,
            status,
            cancel,
            run,
            key,
        }
    }

    async fn next_conn(&mut self) -> RelayConn {
        timeout(WAIT, self.relay.conns.recv())
            .await
            .expect("daemon dialed the relay in time")
            .expect("fake relay still running")
    }

    async fn wait_status(&mut self, want: impl Fn(&Status) -> bool) -> Status {
        let status = timeout(WAIT, self.status.wait_for(want))
            .await
            .expect("status reached in time")
            .expect("status channel open");
        status.clone()
    }
}

async fn send_text(ws: &mut WebSocketStream<TcpStream>, text: &str) {
    ws.send(Message::text(text)).await.expect("send to daemon");
}

/// Reads until the daemon's close frame, or the socket ends without one.
async fn read_close(ws: &mut WebSocketStream<TcpStream>) -> Option<Option<CloseCode>> {
    timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(frame))) => {
                    return Some(frame.map(|frame| frame.code));
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return None,
            }
        }
    })
    .await
    .expect("socket ended in time")
}

/// Reads until the first text frame and returns it.
async fn next_text(ws: &mut WebSocketStream<TcpStream>) -> String {
    timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return text.to_string(),
                Some(Ok(_)) => {}
                other => panic!("socket ended before a text frame: {other:?}"),
            }
        }
    })
    .await
    .expect("text frame in time")
}

/// Waits for a protocol pong. The daemon sends one only after it has handled every
/// frame before the ping, so a pong proves the earlier frames were processed.
async fn expect_pong(ws: &mut WebSocketStream<TcpStream>) {
    timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Pong(_))) => return,
                Some(Ok(_)) => {}
                other => panic!("socket ended before a pong: {other:?}"),
            }
        }
    })
    .await
    .expect("pong in time");
}

/// A round trip through the control socket: the JSON pong proves the control loop
/// has processed everything sent before the ping.
async fn control_barrier(ws: &mut WebSocketStream<TcpStream>) {
    send_text(ws, r#"{"type":"ping"}"#).await;
    let text = next_text(ws).await;
    assert!(text.contains(r#""type":"pong""#), "barrier reply: {text}");
}

fn is_connected(status: &Status) -> bool {
    matches!(status, Status::Connected)
}

#[tokio::test]
async fn control_is_connected_only_after_the_first_valid_control_message() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    assert!(control.connection_id().is_none());
    assert_eq!(
        control.query.get("role").map(String::as_str),
        Some("server")
    );
    assert_eq!(control.query.get("v").map(String::as_str), Some("2"));
    assert_eq!(
        control.query.get("serverId").map(String::as_str),
        Some(SERVER_ID)
    );

    // Not a control message: the socket stays unready. The relay's protocol ping
    // comes after it, and the pong proves the garbage was read first.
    send_text(&mut control.ws, r#"{"type":"nope"}"#).await;
    control
        .ws
        .send(Message::Ping(Bytes::new()))
        .await
        .expect("ping");
    expect_pong(&mut control.ws).await;
    assert!(!is_connected(&harness.status.borrow()));

    send_text(&mut control.ws, r#"{"type":"sync","connectionIds":[]}"#).await;
    harness.wait_status(is_connected).await;
    harness.cancel.cancel();
}

#[tokio::test]
async fn terminates_and_reconnects_when_control_never_becomes_ready() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut first = harness.next_conn().await;

    // Nothing is sent. The daemon gives up after the ready timeout. The status is read
    // before the next dial, since the next loop iteration replaces it with Connecting.
    let status = harness
        .wait_status(|status| matches!(status, Status::Disconnected { error: Some(_) }))
        .await;
    let Status::Disconnected { error: Some(error) } = status else {
        panic!("expected a disconnect reason");
    };
    assert!(error.contains("never became ready"), "reason: {error}");
    // TS "never logs raw relay URLs": the reason surfaces through status, so check it.
    assert!(
        !error.contains("://") && !error.contains(SERVER_ID),
        "reason: {error}"
    );
    assert!(
        read_close(&mut first.ws).await.is_none(),
        "first control socket was dropped without a close frame"
    );
    let _second = harness.next_conn().await;
    harness.cancel.cancel();
}

#[tokio::test]
async fn terminates_stale_control_sockets() {
    let timings = Timings {
        control_stale: Duration::from_millis(300),
        ..fast_timings()
    };
    let mut harness = Harness::start(timings, Vec::new()).await;
    let mut first = harness.next_conn().await;
    send_text(&mut first.ws, r#"{"type":"sync","connectionIds":[]}"#).await;
    harness.wait_status(is_connected).await;

    // The test never reads again, so no protocol pong comes back. The daemon treats
    // the socket as stale and drops it, then dials again.
    let status = harness
        .wait_status(|status| matches!(status, Status::Disconnected { error: Some(_) }))
        .await;
    let Status::Disconnected { error: Some(error) } = status else {
        panic!("expected a disconnect reason");
    };
    assert!(error.contains("stale"), "reason: {error}");
    assert!(
        !error.contains("://") && !error.contains(SERVER_ID),
        "reason: {error}"
    );
    let _second = harness.next_conn().await;
    harness.cancel.cancel();
}

#[tokio::test]
async fn control_ping_is_answered_with_a_json_pong() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    send_text(&mut control.ws, r#"{"type":"ping"}"#).await;
    let text = next_text(&mut control.ws).await;
    let value: serde_json::Value = serde_json::from_str(&text).expect("pong is JSON");
    assert_eq!(value["type"], "pong");
    assert!(value["ts"].is_u64(), "pong carries ts: {text}");
    harness.cancel.cancel();
}

#[tokio::test]
async fn data_socket_handshake_hands_the_stream_to_the_daemon_with_its_connection_id() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    send_text(&mut control.ws, r#"{"type":"sync","connectionIds":[]}"#).await;
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_test"}"#,
    )
    .await;

    let data = harness.next_conn().await;
    assert_eq!(data.connection_id(), Some("clt_test"));
    assert_eq!(data.query.get("role").map(String::as_str), Some("server"));

    // The client side of the Noise handshake, over the socket the relay holds.
    let public_key = harness.key.public_key_b64();
    let mut client = stream::connect(data.ws, &public_key)
        .await
        .expect("client handshake against the daemon");

    let incoming = timeout(WAIT, harness.incoming.recv())
        .await
        .expect("daemon delivered the stream in time")
        .expect("incoming channel open");
    assert_eq!(incoming.connection_id, "clt_test");
    let mut daemon = incoming.stream;

    client
        .write_all(b"from client")
        .await
        .expect("client write");
    let mut buf = [0u8; 11];
    daemon.read_exact(&mut buf).await.expect("daemon read");
    assert_eq!(&buf, b"from client");

    daemon
        .write_all(b"from daemon")
        .await
        .expect("daemon write");
    let mut buf = [0u8; 11];
    client.read_exact(&mut buf).await.expect("client read");
    assert_eq!(&buf, b"from daemon");
    harness.cancel.cancel();
}

#[tokio::test]
async fn sync_and_connected_dial_each_connection_id_once() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    send_text(
        &mut control.ws,
        r#"{"type":"sync","connectionIds":["clt_a","  ","clt_b"]}"#,
    )
    .await;
    // A duplicate `connected` for a live id must not dial again.
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_a"}"#,
    )
    .await;
    control_barrier(&mut control.ws).await;

    let mut ids = vec![
        harness.next_conn().await.connection_id().map(str::to_owned),
        harness.next_conn().await.connection_id().map(str::to_owned),
    ];
    ids.sort();
    assert_eq!(
        ids,
        vec![Some("clt_a".to_owned()), Some("clt_b".to_owned())]
    );

    // Bounded absence check: no third dial shows up.
    assert!(
        timeout(ABSENCE_WINDOW, harness.relay.conns.recv())
            .await
            .is_err(),
        "a duplicate or blank id was dialed"
    );
    harness.cancel.cancel();
}

#[tokio::test]
async fn disconnected_closes_the_data_socket_with_1001() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_gone"}"#,
    )
    .await;
    let mut data = harness.next_conn().await;
    assert_eq!(data.connection_id(), Some("clt_gone"));

    send_text(
        &mut control.ws,
        r#"{"type":"disconnected","connectionId":"clt_gone"}"#,
    )
    .await;
    assert_eq!(
        read_close(&mut data.ws).await,
        Some(Some(CloseCode::Away)),
        "data socket closed with 1001"
    );
    harness.cancel.cancel();
}

#[tokio::test]
async fn a_failed_data_dial_is_forgotten_so_the_next_connected_dials_again() {
    let mut harness = Harness::start(fast_timings(), vec!["clt_flaky".to_owned()]).await;
    let mut control = harness.next_conn().await;
    // The control upgrade is an attempt too; the data dials come after it.
    let _control_attempt = harness.relay.attempts.recv().await;

    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_flaky"}"#,
    )
    .await;
    let first = timeout(WAIT, harness.relay.attempts.recv())
        .await
        .expect("first dial attempt")
        .expect("attempts open");
    assert_eq!(
        first.get("connectionId").map(String::as_str),
        Some("clt_flaky")
    );

    // The refused dial frees the id. A `connected` for a live id is ignored, so resend
    // until a second dial shows the refusal has been handled.
    let mut retry_wait = Duration::from_millis(20);
    let second = loop {
        send_text(
            &mut control.ws,
            r#"{"type":"connected","connectionId":"clt_flaky"}"#,
        )
        .await;
        if let Ok(Some(query)) = timeout(retry_wait, harness.relay.attempts.recv()).await {
            break query;
        }
        retry_wait = retry_wait.min(WAIT);
    };
    assert_eq!(
        second.get("connectionId").map(String::as_str),
        Some("clt_flaky")
    );
    harness.cancel.cancel();
}

#[tokio::test]
async fn a_full_handshake_queue_drops_new_connections_until_one_finishes() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;

    // Dials 32 connections whose handshakes never start, then one more.
    let ids: Vec<String> = (0..33).map(|n| format!("clt_{n:02}")).collect();
    for id in &ids[..33] {
        send_text(
            &mut control.ws,
            &format!(r#"{{"type":"connected","connectionId":"{id}"}}"#),
        )
        .await;
    }
    control_barrier(&mut control.ws).await;

    let mut pending = Vec::new();
    for _ in 0..paseo_relay::transport::MAX_PENDING_HANDSHAKES {
        pending.push(harness.next_conn().await);
    }
    assert!(
        timeout(ABSENCE_WINDOW, harness.relay.conns.recv())
            .await
            .is_err(),
        "the 33rd connection was dialed while 32 handshakes were pending"
    );

    // The control loop handles messages in order, so the first 32 ids were dialed and
    // clt_32 was dropped. Dial tasks run concurrently, so compare as sets.
    let mut dialed: Vec<String> = pending
        .iter()
        .map(|conn| conn.connection_id().unwrap_or_default().to_owned())
        .collect();
    dialed.sort();
    let expected: Vec<String> = ids[..32].to_vec();
    assert_eq!(dialed, expected);

    // One handshake finishes, which frees a slot. The next connection dials.
    let first = pending.remove(0);
    let public_key = harness.key.public_key_b64();
    stream::connect(first.ws, &public_key)
        .await
        .expect("first handshake completes");
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_33"}"#,
    )
    .await;
    let late = harness.next_conn().await;
    assert_eq!(late.connection_id(), Some("clt_33"));
    harness.cancel.cancel();
}

#[tokio::test]
async fn cancel_closes_every_socket_promptly_even_while_a_stream_is_held() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_live"}"#,
    )
    .await;
    let data = harness.next_conn().await;
    let public_key = harness.key.public_key_b64();
    let mut client = stream::connect(data.ws, &public_key)
        .await
        .expect("client handshake");
    let _daemon = harness
        .incoming
        .recv()
        .await
        .expect("stream delivered")
        .stream;

    // The daemon still holds `_daemon`, so only the transport's close can end the client.
    harness.cancel.cancel();
    timeout(PROMPT, &mut harness.run)
        .await
        .expect("run returned promptly after cancel")
        .expect("run task ok");
    assert!(
        timeout(PROMPT, read_close(&mut control.ws))
            .await
            .expect("control socket closed promptly")
            .is_some(),
        "control socket was closed by the daemon"
    );
    let mut buf = [0u8; 1];
    let read = timeout(PROMPT, client.read(&mut buf))
        .await
        .expect("client stream ended promptly");
    assert!(
        matches!(read, Ok(0) | Err(_)),
        "client stream ended after cancel: {read:?}"
    );
    assert!(matches!(
        *harness.status.borrow(),
        Status::Disconnected { error: None }
    ));
}

#[tokio::test]
async fn inbound_messages_are_capped_at_32_mib() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let mut control = harness.next_conn().await;

    // A binary first message is an invalid hello. Under the cap, a 1 MiB one reaches
    // the handshake, which refuses it with 1011 (DAEMON_FAILURE_CLOSE_CODE).
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_small"}"#,
    )
    .await;
    let mut small = harness.next_conn().await;
    small
        .ws
        .send(Message::Binary(vec![0u8; 1024 * 1024].into()))
        .await
        .expect("send 1 MiB");
    assert_eq!(
        read_close(&mut small.ws).await,
        Some(Some(CloseCode::Error)),
        "a 1 MiB message reaches the handshake"
    );

    // Over the cap, the read fails before the handshake sees the message, so the socket
    // ends without a close frame.
    send_text(
        &mut control.ws,
        r#"{"type":"connected","connectionId":"clt_huge"}"#,
    )
    .await;
    let mut huge = harness.next_conn().await;
    // The daemon can drop the socket while the 33 MiB is still in flight, so the send
    // may fail with a broken pipe. What counts is how the socket ends.
    let _ = huge
        .ws
        .send(Message::Binary(vec![0u8; 33 * 1024 * 1024].into()))
        .await;
    assert_eq!(
        read_close(&mut huge.ws).await,
        None,
        "a 33 MiB message ends the socket without a close frame"
    );
    harness.cancel.cancel();
}

#[tokio::test]
async fn cancel_while_connecting_returns_promptly() {
    let mut harness = Harness::start(fast_timings(), Vec::new()).await;
    let _control = harness.next_conn().await;
    harness.cancel.cancel();
    timeout(WAIT, &mut harness.run)
        .await
        .expect("run returned")
        .expect("run task ok");
}

#[test]
fn control_url_matches_the_ts_builder_for_tls_and_ports() {
    assert_eq!(
        build_relay_websocket_url("relay.paseo.sh:443", true, "srv_test", None).expect("url"),
        "wss://relay.paseo.sh/ws?serverId=srv_test&role=server&v=2"
    );
    assert_eq!(
        build_relay_websocket_url("[::1]:443", true, "srv_test", Some("clt_test")).expect("url"),
        "wss://[::1]/ws?serverId=srv_test&role=server&v=2&connectionId=clt_test"
    );
    assert_eq!(
        build_relay_websocket_url("Relay.Example:8080", false, "a b/c&d", Some("x+y"))
            .expect("url"),
        "ws://relay.example:8080/ws?serverId=a+b%2Fc%26d&role=server&v=2&connectionId=x%2By"
    );
    assert_eq!(
        build_relay_websocket_url("[::1]:80", false, "srv", None).expect("url"),
        "ws://[::1]/ws?serverId=srv&role=server&v=2"
    );
    assert_eq!(
        build_relay_websocket_url("  relay.paseo.sh:443  ", true, "srv", Some("")).expect("url"),
        "wss://relay.paseo.sh/ws?serverId=srv&role=server&v=2"
    );
}

/// Goldens from `buildRelayWebSocketUrl` in packages/protocol/src/daemon-endpoints.ts,
/// run with node, for hosts the WHATWG URL parser rewrites.
#[test]
fn host_forms_serialize_like_the_whatwg_url_parser() {
    let cases = [
        (
            "127.1:80",
            "ws://127.0.0.1/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "0x7f.1:80",
            "ws://127.0.0.1/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "1.2.3:80",
            "ws://1.2.0.3/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "010.0.0.1:80",
            "ws://8.0.0.1/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "0xffffffff:80",
            "ws://255.255.255.255/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "10.0.0.1.:443",
            "ws://10.0.0.1:443/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "[::ffff:1.2.3.4]:443",
            "ws://[::ffff:102:304]:443/ws?serverId=srv_test&role=server&v=2",
        ),
        (
            "[0:0::1]:9",
            "ws://[::1]:9/ws?serverId=srv_test&role=server&v=2",
        ),
    ];
    for (endpoint, want) in cases {
        let got = build_relay_websocket_url(endpoint, false, "srv_test", None)
            .expect("endpoint accepted");
        assert_eq!(got, want, "endpoint {endpoint:?}");
    }
    // TS throws `TypeError: Invalid URL` for these.
    for endpoint in [
        "1.2.3.999:80",
        "4294967296:80",
        "[zz]:443",
        "a b:443",
        "::1:443",
        "x\n:1",
    ] {
        assert!(
            build_relay_websocket_url(endpoint, false, "srv_test", None).is_err(),
            "endpoint {endpoint:?} should be refused"
        );
    }
}

#[test]
fn invalid_endpoints_are_rejected_like_parse_host_port() {
    for endpoint in [
        "relay.paseo.sh",
        "relay.paseo.sh:0",
        "relay.paseo.sh:65536",
        "relay.paseo.sh:",
        "[::1]",
        "::1:443",
        ":443",
        "",
    ] {
        assert!(
            build_relay_websocket_url(endpoint, true, "srv", None).is_err(),
            "endpoint {endpoint:?} should be refused"
        );
    }
}

#[test]
fn control_messages_parse_like_try_parse_control_message() {
    assert_eq!(
        parse_control_message(br#"{"type":"ping"}"#),
        Some(ControlMessage::Ping)
    );
    assert_eq!(
        parse_control_message(br#"{"type":"pong"}"#),
        Some(ControlMessage::Pong)
    );
    assert_eq!(
        parse_control_message(br#"{"type":"sync","connectionIds":["a"," ","",3,"  b "]}"#),
        Some(ControlMessage::Sync(vec![
            "a".to_owned(),
            "  b ".to_owned()
        ]))
    );
    assert_eq!(
        parse_control_message(br#"{"type":"sync","connectionIds":"nope"}"#),
        None
    );
    assert_eq!(
        parse_control_message(br#"{"type":"connected","connectionId":"  clt_x \n"}"#),
        Some(ControlMessage::Connected("clt_x".to_owned()))
    );
    assert_eq!(
        parse_control_message(br#"{"type":"connected","connectionId":"   "}"#),
        None
    );
    assert_eq!(
        parse_control_message(br#"{"type":"disconnected","connectionId":"clt_y"}"#),
        Some(ControlMessage::Disconnected("clt_y".to_owned()))
    );
    assert_eq!(parse_control_message(br#"{"type":"unknown"}"#), None);
    assert_eq!(parse_control_message(b"[]"), None);
    assert_eq!(parse_control_message(b"null"), None);
    assert_eq!(parse_control_message(b"not json"), None);
    assert_eq!(
        parse_control_message(b"\xef\xbb\xbf{\"type\":\"ping\"}"),
        None,
        "a BOM before the JSON is not whitespace to JSON.parse"
    );
}

#[test]
fn reconnect_delay_is_one_second_per_attempt_capped_at_thirty() {
    let timings = Timings::default();
    assert_eq!(reconnect_delay(1, &timings), Duration::from_secs(1));
    assert_eq!(reconnect_delay(2, &timings), Duration::from_secs(2));
    assert_eq!(reconnect_delay(30, &timings), Duration::from_secs(30));
    assert_eq!(reconnect_delay(31, &timings), Duration::from_secs(30));
    assert_eq!(reconnect_delay(u32::MAX, &timings), Duration::from_secs(30));
}

#[test]
fn default_timings_are_the_ts_constants() {
    let timings = Timings::default();
    assert_eq!(timings.handshake, Duration::from_secs(10));
    assert_eq!(timings.control_ready, Duration::from_secs(8));
    assert_eq!(timings.control_ping, Duration::from_secs(10));
    assert_eq!(timings.control_stale, Duration::from_secs(30));
    assert_eq!(timings.data_open, Duration::from_secs(15));
    assert_eq!(
        paseo_relay::transport::MAX_RELAY_WEBSOCKET_MESSAGE_BYTES,
        32 * 1024 * 1024
    );
}
