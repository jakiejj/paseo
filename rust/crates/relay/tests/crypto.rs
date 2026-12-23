//! The secure channel and the byte stream, against hostile and slow peers.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::{SinkExt, StreamExt};
use paseo_relay::keypair::DaemonKeypair;
use paseo_relay::records::{DecodedFrame, FrameKind, MAX_CHUNK_DATA_BYTES};
use paseo_relay::secure::{
    ChannelError, ClientHandshake, DaemonHandshake, Inbound, SecureChannel, Wire,
};
use paseo_relay::stream::{HandshakeError, RelayStream, accept, connect};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

type Socket = WebSocketStream<DuplexStream>;

struct Open {
    hello: String,
    client: SecureChannel,
    daemon: SecureChannel,
}

fn open_pair() -> Result<Open> {
    let key = DaemonKeypair::generate()?;
    let handshake = ClientHandshake::new(&key.public_key_b64())?;
    let hello = handshake.hello_text().to_owned();
    let (ready, daemon) = DaemonHandshake::new(&key).accept_hello(&hello)?;
    let client = handshake.accept_ready(&ready)?;
    Ok(Open {
        hello,
        client,
        daemon,
    })
}

fn sealed(channel: &mut SecureChannel, data: &[u8]) -> Result<Vec<u8>> {
    match channel.sealer.seal(FrameKind::Binary, data)? {
        Wire::Binary(record) => Ok(record),
        Wire::Text(_) => bail!("expected a binary record"),
    }
}

fn frame(data: &[u8]) -> Result<Inbound, ChannelError> {
    Ok(Inbound::Frame(DecodedFrame {
        kind: FrameKind::Binary,
        data: data.to_vec(),
    }))
}

fn close_code(result: Result<Inbound, ChannelError>) -> Option<u16> {
    result.err().map(|error| error.close_code)
}

#[test]
fn an_identical_hello_keeps_the_counters_and_a_different_one_closes() -> Result<()> {
    let mut open = open_pair()?;
    let first = sealed(&mut open.client, b"one")?;
    assert_eq!(open.daemon.opener.open_binary(&first), frame(b"one"));
    for _ in 0..2 {
        assert_eq!(
            open.daemon.opener.open_text(&open.hello),
            Ok(Inbound::RepeatReady)
        );
    }
    let second = sealed(&mut open.client, b"two")?;
    assert_eq!(open.daemon.opener.open_binary(&second), frame(b"two"));

    let changed = open.hello.replace("e2ee_hello\"", "e2ee_hello\" ");
    assert_ne!(changed, open.hello);
    assert_eq!(
        close_code(open.daemon.opener.open_text(&changed)),
        Some(1008)
    );
    let third = sealed(&mut open.client, b"three")?;
    assert!(open.daemon.opener.open_binary(&third).is_err());
    Ok(())
}

#[test]
fn a_bad_record_closes_the_channel_for_good() -> Result<()> {
    type Attack = fn(&mut Open) -> Result<Vec<u8>>;
    let attacks: [(&str, Attack); 7] = [
        ("tampered", |open| {
            let mut record = sealed(&mut open.client, b"x")?;
            record[5] ^= 1;
            Ok(record)
        }),
        ("duplicated", |open| {
            let record = sealed(&mut open.client, b"x")?;
            assert_eq!(open.daemon.opener.open_binary(&record), frame(b"x"));
            Ok(record)
        }),
        ("reordered", |open| {
            sealed(&mut open.client, b"skipped")?;
            sealed(&mut open.client, b"x")
        }),
        ("reflected", |open| sealed(&mut open.daemon, b"x")),
        ("truncated in its second chunk", |open| {
            let mut record = sealed(&mut open.client, &vec![1; MAX_CHUNK_DATA_BYTES + 1])?;
            record.pop();
            Ok(record)
        }),
        ("trailing bytes", |open| {
            let mut record = sealed(&mut open.client, b"x")?;
            record.push(0);
            Ok(record)
        }),
        ("empty", |_| Ok(Vec::new())),
    ];
    for (name, attack) in attacks {
        let mut open = open_pair()?;
        let record = attack(&mut open)?;
        let result = open.daemon.opener.open_binary(&record);
        assert_eq!(close_code(result), Some(1011), "{name}");
        let next = sealed(&mut open.client, b"next")?;
        assert_eq!(
            close_code(open.daemon.opener.open_binary(&next)),
            Some(1011),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn text_messages_carry_base64_records_but_no_plaintext() -> Result<()> {
    let mut open = open_pair()?;
    let record = STANDARD.encode(sealed(&mut open.client, b"padded")?);
    assert_eq!(open.daemon.opener.open_text(&record), frame(b"padded"));
    let record = STANDARD.encode(sealed(&mut open.client, b"url safe")?);
    let url_safe = record.replace('+', "-").replace('/', "_");
    let url_safe = format!(" {}\n", url_safe.trim_end_matches('='));
    assert_eq!(open.daemon.opener.open_text(&url_safe), frame(b"url safe"));
    let ready = r#"{"type":"e2ee_ready"}"#;
    assert_eq!(open.daemon.opener.open_text(ready), Ok(Inbound::Ignored));

    for plaintext in [r#"{"type":"ping"}"#, "{", "hello", ""] {
        let mut open = open_pair()?;
        let result = open.daemon.opener.open_text(plaintext);
        assert_eq!(close_code(result), Some(1011), "{plaintext:?}");
    }
    Ok(())
}

#[test]
fn refuses_a_hello_without_a_valid_protected_message() -> Result<()> {
    let key = DaemonKeypair::generate()?;
    let hello: Value =
        serde_json::from_str(ClientHandshake::new(&key.public_key_b64())?.hello_text())?;
    let with = |field: &str, value: Value| {
        let mut hello = hello.clone();
        hello[field] = value;
        hello
    };
    let mut legacy = hello.clone();
    legacy
        .as_object_mut()
        .context("object")?
        .remove("protected");
    let message = &hello["protected"]["message"];
    let wrong_key = ClientHandshake::new(&DaemonKeypair::generate()?.public_key_b64())?;
    let cases = [
        (legacy, 1008),
        (with("protected", Value::Null), 1008),
        (with("protected", json!({ "v": 1, "message": "" })), 1008),
        (
            with("protected", json!({ "v": 2, "message": message })),
            1008,
        ),
        (
            with("protected", json!({ "v": 1, "message": "AAAA" })),
            1011,
        ),
        (with("protected", json!({ "v": 1, "message": "!" })), 1011),
        (serde_json::from_str(wrong_key.hello_text())?, 1011),
        (with("type", json!("e2ee_ready")), 1011),
        (with("key", json!(" ")), 1011),
        (with("capabilities", Value::Null), 1011),
    ];
    for (hello, code) in cases {
        let error = DaemonHandshake::new(&key)
            .accept_hello(&hello.to_string())
            .err()
            .with_context(|| format!("accepted {hello}"))?;
        assert_eq!(error.close_code, code, "{hello}");
        if code == 1008 {
            assert_eq!(error.close_reason, "protected endpoint security required");
        }
    }
    Ok(())
}

/// Two ends of one WebSocket whose network holds `capacity` bytes each way.
async fn sockets(capacity: usize) -> (Socket, Socket) {
    let (client, daemon) = tokio::io::duplex(capacity);
    tokio::join!(
        WebSocketStream::from_raw_socket(client, Role::Client, None),
        WebSocketStream::from_raw_socket(daemon, Role::Server, None),
    )
}

async fn streams(capacity: usize) -> Result<(RelayStream, RelayStream)> {
    let key = Arc::new(DaemonKeypair::generate()?);
    let public = key.public_key_b64();
    let (client, daemon) = sockets(capacity).await;
    let (client, daemon) = tokio::join!(connect(client, &public), accept(daemon, key));
    Ok((client?, daemon?))
}

/// A daemon stream whose client is driven message by message.
struct RawClient {
    socket: Socket,
    channel: SecureChannel,
    hello: String,
    ready: String,
}

impl RawClient {
    async fn open() -> Result<(Self, RelayStream)> {
        let key = Arc::new(DaemonKeypair::generate()?);
        let handshake = ClientHandshake::new(&key.public_key_b64())?;
        let (mut socket, daemon) = sockets(1 << 20).await;
        let hello = handshake.hello_text().to_owned();
        socket.send(Message::text(&*hello)).await?;
        let daemon = accept(daemon, key).await?;
        let ready = next(&mut socket).await?.into_text()?.to_string();
        let channel = handshake.accept_ready(&ready)?;
        let client = Self {
            socket,
            channel,
            hello,
            ready,
        };
        Ok((client, daemon))
    }

    async fn close_code(&mut self) -> Result<u16> {
        loop {
            if let Message::Close(frame) = next(&mut self.socket).await? {
                return Ok(frame.context("close code")?.code.into());
            }
        }
    }
}

async fn next(socket: &mut Socket) -> Result<Message> {
    let message = timeout(Duration::from_secs(5), socket.next()).await?;
    Ok(message.context("socket ended")??)
}

fn random(bytes: usize) -> Vec<u8> {
    let mut data = vec![0; bytes];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut data);
    data
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn carries_both_directions_at_once_from_separate_tasks() -> Result<()> {
    const BYTES: usize = 3_000_001;
    // A tiny network makes both sides wait often.
    let (client, daemon) = streams(1000).await?;
    let mut tasks = Vec::new();
    let (to_daemon, to_client) = (random(BYTES), random(BYTES));
    for (stream, outgoing, incoming) in [
        (client, to_daemon.clone(), to_client.clone()),
        (daemon, to_client, to_daemon),
    ] {
        let (mut reader, mut writer) = tokio::io::split(stream);
        tasks.push(tokio::spawn(async move {
            for chunk in outgoing.chunks(70_001) {
                writer.write_all(chunk).await?;
                writer.flush().await?;
            }
            anyhow::Ok(())
        }));
        tasks.push(tokio::spawn(async move {
            let mut received = vec![0; BYTES];
            reader.read_exact(&mut received).await?;
            assert!(received == incoming);
            Ok(())
        }));
    }
    for task in tasks {
        timeout(Duration::from_secs(60), task).await???;
    }
    Ok(())
}

#[tokio::test]
async fn a_peer_that_does_not_read_stops_the_writer() -> Result<()> {
    let (mut client, mut daemon) = streams(64 * 1024).await?;
    let data = random(8 << 20);
    let mut accepted = 0;
    while let Ok(written) =
        timeout(Duration::from_millis(500), daemon.write(&data[accepted..])).await
    {
        accepted += written?;
    }
    // Two 256 KiB pipes, the network, and the records in flight.
    assert!(accepted < 1 << 20, "buffered {accepted} bytes");
    let stalled = timeout(Duration::from_millis(100), daemon.flush()).await;
    assert!(stalled.is_err(), "flush returned with data still queued");

    // Every accepted byte arrives, although the stream is dropped now.
    drop(daemon);
    let mut received = Vec::new();
    client.read_to_end(&mut received).await?;
    assert!(received == data[..accepted]);
    Ok(())
}

#[tokio::test]
async fn shutdown_sends_everything_then_closes() -> Result<()> {
    let (mut raw, mut daemon) = RawClient::open().await?;
    let data = random(200_000);
    daemon.write_all(&data).await?;
    daemon.shutdown().await?;
    let mut received = Vec::new();
    let code = loop {
        match next(&mut raw.socket).await? {
            Message::Binary(record) => match raw.channel.opener.open_binary(&record)? {
                Inbound::Frame(frame) => {
                    assert!((1..=MAX_CHUNK_DATA_BYTES).contains(&frame.data.len()));
                    received.extend(frame.data);
                }
                other => bail!("unexpected {other:?}"),
            },
            Message::Close(frame) => break frame.context("close code")?.code,
            other => bail!("unexpected {other:?}"),
        }
    };
    assert_eq!(u16::from(code), 1000);
    assert!(received == data);
    assert!(daemon.write_all(b"late").await.is_err());
    assert_eq!(daemon.read(&mut [0; 8]).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_peer_close_is_eof_after_the_data_before_it() -> Result<()> {
    let (mut raw, mut daemon) = RawClient::open().await?;
    let record = sealed(&mut raw.channel, b"last words")?;
    raw.socket.send(Message::binary(record)).await?;
    raw.socket.close(None).await?;
    let mut received = Vec::new();
    daemon.read_to_end(&mut received).await?;
    assert_eq!(received, b"last words");
    assert!(daemon.write_all(b"late").await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_lost_connection_is_not_eof() -> Result<()> {
    let (raw, mut daemon) = RawClient::open().await?;
    drop(raw);
    assert!(daemon.read(&mut [0; 8]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn an_idle_stream_answers_pings_and_hello_retries() -> Result<()> {
    let (mut raw, mut daemon) = RawClient::open().await?;
    raw.socket.send(Message::Ping("beat".into())).await?;
    assert_eq!(next(&mut raw.socket).await?, Message::Pong("beat".into()));
    raw.socket.send(Message::text(&*raw.hello)).await?;
    assert_eq!(
        next(&mut raw.socket).await?.into_text()?.as_str(),
        raw.ready
    );

    // An empty frame carries no bytes and is not EOF.
    for data in [&b""[..], b"still open"] {
        let record = sealed(&mut raw.channel, data)?;
        raw.socket.send(Message::binary(record)).await?;
    }
    let mut received = [0; 10];
    daemon.read_exact(&mut received).await?;
    assert_eq!(&received, b"still open");
    Ok(())
}

#[tokio::test]
async fn a_bad_message_closes_and_delivers_nothing() -> Result<()> {
    for (name, code) in [("tampered", 1011), ("text", 1011), ("hello", 1008)] {
        let (mut raw, mut daemon) = RawClient::open().await?;
        let good = sealed(&mut raw.channel, b"good")?;
        raw.socket.send(Message::binary(good)).await?;
        let bad = match name {
            "tampered" => {
                let mut record = sealed(&mut raw.channel, b"bad")?;
                record[3] ^= 1;
                Message::binary(record)
            }
            "text" => match raw.channel.sealer.seal(FrameKind::Text, b"bad")? {
                Wire::Binary(record) => Message::binary(record),
                Wire::Text(record) => Message::text(record),
            },
            _ => Message::text(format!("{} ", raw.hello)),
        };
        raw.socket.send(bad).await?;
        assert_eq!(raw.close_code().await?, code, "{name}");
        let mut received = Vec::new();
        assert!(daemon.read_to_end(&mut received).await.is_err(), "{name}");
        assert_eq!(received, b"good", "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn a_refused_handshake_sends_its_close_code() -> Result<()> {
    let key = Arc::new(DaemonKeypair::generate()?);
    for (first, code) in [
        (Message::text(r#"{"type":"e2ee_hello","key":"k"}"#), 1008),
        (Message::text("nonsense"), 1011),
        (Message::binary(vec![0; 64]), 1011),
    ] {
        let (mut socket, daemon) = sockets(1 << 16).await;
        socket.send(first).await?;
        let refused = accept(daemon, key.clone()).await;
        assert!(matches!(refused, Err(HandshakeError::Channel(_))));
        let Message::Close(Some(frame)) = next(&mut socket).await? else {
            bail!("expected a close frame");
        };
        assert_eq!(u16::from(frame.code), code);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "waits for the real 15 s timeout"]
async fn a_silent_peer_times_out() -> Result<()> {
    let key = Arc::new(DaemonKeypair::generate()?);
    let (_socket, daemon) = sockets(1 << 16).await;
    let started = tokio::time::Instant::now();
    let result = accept(daemon, key).await;
    assert!(matches!(result, Err(HandshakeError::Timeout)));
    assert_eq!(started.elapsed().as_secs(), 15);
    Ok(())
}
