//! `serve_streams`: a connection the relay hands over is a byte stream, not a
//! socket of this machine. It authenticates the way a TCP connection does and
//! never counts as loopback or local.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use paseo_core::Ctx;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::{ClientMsg, Hello, PROTOCOL_VERSION, ServerMsg};
use paseo_core::server::{BoxedStream, Peer, serve_on, serve_streams};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

type Handoff = mpsc::Sender<(BoxedStream, String)>;
type Ws = tokio_tungstenite::WebSocketStream<DuplexStream>;

/// A context with the client methods and a `/peer` route that reports what
/// the server knows about the connection's peer.
async fn start() -> anyhow::Result<(Ctx, Handoff)> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_core::clients::register_list(&mut reg);
    ctx.services
        .put(Arc::new(paseo_core::clients::ClientRegistry::default()));
    reg.http(axum::Router::new().route("/peer", get(peer)));
    ctx.install_registry(reg);
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(serve_streams(ctx.clone(), rx));
    Ok((ctx, tx))
}

async fn peer(ConnectInfo(p): ConnectInfo<Peer>) -> String {
    format!("{} {} {}", p.addr, p.is_loopback(), p.local)
}

/// Hand the server one end of a fresh pipe and keep the other.
async fn connect(handoff: &Handoff, label: &str) -> anyhow::Result<DuplexStream> {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let server: BoxedStream = Box::new(server);
    handoff
        .send((server, label.into()))
        .await
        .map_err(|_| anyhow::anyhow!("the server stopped taking streams"))?;
    Ok(client)
}

/// A WebSocket upgrade over a relay stream, with `token` as the bearer token.
async fn upgrade(
    handoff: &Handoff,
    label: &str,
    token: Option<&str>,
) -> anyhow::Result<Result<Ws, tungstenite::Error>> {
    let io = connect(handoff, label).await?;
    let mut req = "ws://127.0.0.1/ws".into_client_request()?;
    if let Some(t) = token {
        req.headers_mut()
            .insert("Authorization", format!("Bearer {t}").parse()?);
    }
    Ok(tokio_tungstenite::client_async(req, io)
        .await
        .map(|(ws, _)| ws))
}

async fn hello(ws: &mut Ws) -> anyhow::Result<ServerMsg> {
    let msg = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            codecs: vec![],
            client: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&msg)?.into()))
        .await?;
    let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("closed before the reply"))??;
    let Message::Text(t) = reply else {
        anyhow::bail!("expected a text reply, got {reply:?}");
    };
    Ok(serde_json::from_str(&t)?)
}

/// The code and reason of the first close frame.
async fn close_of<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
) -> anyhow::Result<(u16, String)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("closed without a close frame"))??;
        if let Message::Close(Some(frame)) = msg {
            return Ok((u16::from(frame.code), frame.reason.to_string()));
        }
    }
}

#[tokio::test]
async fn a_good_token_upgrades_and_gets_a_welcome() -> anyhow::Result<()> {
    let (ctx, handoff) = start().await?;
    let (_, token) = ctx.auth.issue_client("phone").await?;
    let mut ws = upgrade(&handoff, "conn-good", Some(&token))
        .await?
        .map_err(|e| anyhow::anyhow!("upgrade refused: {e}"))?;
    let reply = hello(&mut ws).await?;
    assert!(reply.welcome.is_some(), "expected welcome");
    Ok(())
}

#[tokio::test]
async fn a_bad_token_is_closed_as_it_is_over_tcp() -> anyhow::Result<()> {
    let (ctx, handoff) = start().await?;
    let mut relayed = upgrade(&handoff, "conn-bad", Some("not-a-token"))
        .await?
        .map_err(|e| anyhow::anyhow!("upgrade refused: {e}"))?;
    let over_relay = close_of(&mut relayed).await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(serve_on(ctx.clone(), listener));
    let mut req = format!("ws://{addr}/ws").into_client_request()?;
    req.headers_mut()
        .insert("Authorization", "Bearer not-a-token".parse()?);
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let (mut over_tcp_ws, _) = tokio_tungstenite::client_async(req, tcp).await?;
    let over_tcp = close_of(&mut over_tcp_ws).await?;

    assert_eq!(over_relay.0, 4003, "bad token closes 4003");
    assert_eq!(over_relay, over_tcp);
    Ok(())
}

#[tokio::test]
async fn no_token_is_refused_with_401() -> anyhow::Result<()> {
    let (_ctx, handoff) = start().await?;
    let refused = upgrade(&handoff, "conn-none", None)
        .await?
        .err()
        .ok_or_else(|| anyhow::anyhow!("an upgrade without a token succeeded"))?;
    match refused {
        tungstenite::Error::Http(resp) => assert_eq!(resp.status().as_u16(), 401),
        other => anyhow::bail!("expected a refused handshake, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_relay_peer_is_neither_loopback_nor_local() -> anyhow::Result<()> {
    let (_ctx, handoff) = start().await?;
    let mut io = connect(&handoff, "conn-peer").await?;
    io.write_all(b"GET /peer HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await?;
    let mut raw = Vec::new();
    io.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no HTTP body in {text:?}"))?;
    assert_eq!(body, "relay:conn-peer false false");
    Ok(())
}
