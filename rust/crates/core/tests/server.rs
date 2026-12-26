//! Server and client behavior over a real socket.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use paseo_core::client::{Client, ClientEvent};
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::types::{Attention, AttentionKind};
use paseo_core::protocol::{ClientMsg, Hello, PROTOCOL_VERSION, ServerMsg, code};
use paseo_core::{Caller, Ctx, ScopeProvider, attention};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn start() -> anyhow::Result<(Ctx, String)> {
    start_with(Config::default()).await
}

async fn start_with(config: Config) -> anyhow::Result<(Ctx, String)> {
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_core::clients::register_list(&mut reg);
    ctx.services.put(std::sync::Arc::new(
        paseo_core::clients::ClientRegistry::default(),
    ));
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok((ctx, url))
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A raw socket past hello, for sending hand-made messages.
async fn raw(url: &str, token: &str) -> anyhow::Result<Ws> {
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            codecs: vec![],
            client: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let welcome = next_msg(&mut ws).await?;
    assert!(welcome.welcome.is_some());
    Ok(ws)
}

async fn next_msg(ws: &mut Ws) -> anyhow::Result<ServerMsg> {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("closed"))??;
        if let Message::Text(t) = m {
            return Ok(serde_json::from_str(&t)?);
        }
    }
}

#[tokio::test]
async fn revoking_a_token_closes_its_connections() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("phone").await?;
    let client = Client::connect(&url, &token).await?;
    client.call("host.info", Value::Null, None).await?;
    ctx.auth.revoke("phone").await?;
    tokio::time::timeout(Duration::from_secs(5), client.closed()).await?;
    assert_eq!(
        client.close_reason(),
        Some((
            paseo_core::server::CLOSE_TOKEN_REVOKED,
            "token revoked".into()
        ))
    );
    assert!(client.call("host.info", Value::Null, None).await.is_err());
    Ok(())
}

#[tokio::test]
async fn duplicate_ids_and_malformed_messages_get_replies() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let mut ws = raw(&url, &token).await?;

    let sub = ClientMsg::sub(7, "attention", Value::Null, None);
    ws.send(Message::Text(serde_json::to_string(&sub)?.into()))
        .await?;
    let first = next_msg(&mut ws).await?;
    assert_eq!(first.id, Some(7));
    assert!(first.err.is_none());
    ws.send(Message::Text(serde_json::to_string(&sub)?.into()))
        .await?;
    let dup = next_msg(&mut ws).await?;
    assert_eq!(dup.id, Some(7));
    assert_eq!(dup.err.map(|e| e.code), Some(code::CONFLICT.to_string()));

    // A negative `from` fails to parse, but the reply still carries the id.
    ws.send(Message::Text(
        r#"{"id":5,"call":"host.info","params":{},"from":-1}"#.into(),
    ))
    .await?;
    let bad = next_msg(&mut ws).await?;
    assert_eq!(bad.id, Some(5));
    assert_eq!(bad.err.map(|e| e.code), Some(code::BAD_REQUEST.to_string()));
    Ok(())
}

/// A subscribe abandoned before its snapshot arrives (the caller timed out or
/// its own client went away) must not leave the subscription running on the
/// server: routed subscriptions share one long-lived link client, so every
/// abandoned one would stay forever.
#[tokio::test]
async fn abandoned_subscribe_is_unsubscribed() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.topic::<paseo_core::Empty, _, _>(
        "slow",
        paseo_core::MethodOpts::client("snapshot after 300 ms"),
        |req| async move {
            let snap = Box::pin(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(json!([]))
            });
            req.ctx.changes.subscribe("slow", None, None, snap).await
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let idle = ctx.changes.listener_count();

    for _ in 0..3 {
        let abandoned = tokio::time::timeout(
            Duration::from_millis(50),
            client.subscribe("slow", Value::Null, None, None),
        )
        .await;
        assert!(abandoned.is_err(), "the snapshot should still be pending");
    }
    // The server listened before taking the snapshot; the unsubscribes end those listeners.
    tokio::time::timeout(Duration::from_secs(5), async {
        while ctx.changes.listener_count() > idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("abandoned subscriptions still run on the server"))?;
    // The connection still works.
    client.call("host.info", Value::Null, None).await?;
    Ok(())
}

#[tokio::test]
async fn slow_subscriber_is_dropped_without_stalling_calls() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let idle = ctx.changes.listener_count();
    let mut sub = client
        .subscribe("attention", Value::Null, None, None)
        .await?;
    assert_eq!(ctx.changes.listener_count(), idle + 1);
    // Never read `sub` while the server pushes more than its buffer.
    for i in 0..1100 {
        attention::raise(
            &ctx,
            AttentionKind::AgentFinished,
            &format!("agt_{i}"),
            "wks_1",
            "done",
        )
        .await?;
    }
    // `raise` returns once the change is broadcast, not once the client got
    // it, so wait for the overflow itself: the client unsubscribes and the
    // server drops the subscription's listener. Draining earlier could make
    // room before the overflow and the subscription would never end.
    tokio::time::timeout(Duration::from_secs(30), async {
        while ctx.changes.listener_count() > idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // Calls on the same connection still answer.
    tokio::time::timeout(
        Duration::from_secs(5),
        client.call("host.info", Value::Null, None),
    )
    .await??;
    // The subscription ends with a resync after its buffered events.
    let mut last = None;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), sub.events.recv()).await? {
        last = Some(ev);
    }
    match last {
        Some(ClientEvent::Msg(m)) => assert_eq!(m.resync, Some(true)),
        other => panic!("expected a final resync, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn resume_ahead_of_the_log_returns_a_snapshot() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let sub = client
        .subscribe("attention", Value::Null, Some(50_000), None)
        .await?;
    assert_eq!(sub.first.snapshot, Some(json!([])));
    Ok(())
}

struct Grants(&'static str, &'static str);

#[async_trait]
impl ScopeProvider for Grants {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        agent == self.0 && workspace_id == self.1
    }
}

#[tokio::test]
async fn agent_scope_covers_own_and_owned_workspaces() -> anyhow::Result<()> {
    let (ctx, _) = start().await?;
    let agent = Caller::Agent {
        name: "agent:a".into(),
        agent_id: "agt_a".into(),
        workspace_id: "wks_own".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    for (t, w) in [
        ("agt_1", "wks_own"),
        ("agt_2", "wks_child"),
        ("agt_3", "wks_other"),
    ] {
        attention::raise(&ctx, AttentionKind::AgentFinished, t, w, "done").await?;
    }
    let list = |c: Caller| {
        let ctx = ctx.clone();
        async move {
            let v = ctx
                .call_local(c, "attention.list", Value::Null, None, None)
                .await?;
            let items: Vec<Attention> = serde_json::from_value(v)?;
            let mut ws: Vec<String> = items.into_iter().map(|a| a.workspace_id).collect();
            ws.sort();
            anyhow::Ok(ws)
        }
    };
    assert_eq!(list(agent.clone()).await?, vec!["wks_own"]);

    let me: &'static str = Box::leak(format!("{}/agt_a", ctx.host_id).into_boxed_str());
    ctx.scopes.add(Arc::new(Grants(me, "wks_child")));
    assert_eq!(list(agent.clone()).await?, vec!["wks_child", "wks_own"]);
    assert!(ctx.allows_workspace(&agent, "wks_child").await);
    assert!(ctx.check_workspace(&agent, "wks_other").await.is_err());

    // The same agent id from another host owns nothing here but what a provider grants.
    let remote = Caller::Agent {
        name: "agent:a".into(),
        agent_id: "agt_a".into(),
        workspace_id: "wks_own".into(),
        host: "hst_elsewhere".into(),
        account_id: None,
        grants: None,
    };
    assert!(!ctx.allows_workspace(&remote, "wks_own").await);
    assert_eq!(list(Caller::client("c")).await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn peers_satisfy_internal_permission() -> anyhow::Result<()> {
    let (ctx, _) = start().await?;
    let peer = Caller::Peer {
        host: "hst_b".into(),
    };
    assert!(paseo_core::registry::permitted(
        &peer,
        paseo_core::Perm::Internal
    ));
    assert!(
        ctx.call_local(peer, "token.list", Value::Null, None, None)
            .await
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn dropping_the_client_closes_its_socket() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let mut sub = client
        .subscribe("attention", Value::Null, None, None)
        .await?;
    let clone = client.clone();
    drop(client);
    // A clone keeps it open.
    clone.call("host.info", Value::Null, None).await?;
    drop(clone);
    // The last drop ends the connection, so the subscription ends too.
    let end = tokio::time::timeout(Duration::from_secs(5), sub.events.recv()).await?;
    assert!(end.is_none());
    Ok(())
}

/// The CLI exits right after its last call; `shutdown` must have the close
/// frame on the wire by then. The client runs on a runtime dropped right after
/// `shutdown`, which kills any task still pending.
#[test]
fn shutdown_sends_a_close_frame_before_returning() -> anyhow::Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    listener.set_nonblocking(true)?;
    let server = std::thread::spawn(move || -> anyhow::Result<bool> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            let (tcp, _) = listener.accept().await?;
            let mut ws = tokio_tungstenite::accept_async(tcp).await?;
            ws.next().await; // hello
            let welcome = json!({ "welcome": {
                "protocol": PROTOCOL_VERSION, "version": "test", "host": "h" } });
            ws.send(Message::Text(welcome.to_string().into())).await?;
            loop {
                match tokio::time::timeout(Duration::from_secs(5), ws.next()).await? {
                    Some(Ok(Message::Close(_))) => return Ok(true),
                    Some(Ok(_)) => continue,
                    _ => return Ok(false),
                }
            }
        })
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = Client::connect(&url, "t").await?;
        client.shutdown().await;
        anyhow::Ok(())
    })?;
    drop(rt);
    let got_close = server
        .join()
        .map_err(|_| anyhow::anyhow!("server panicked"))??;
    assert!(
        got_close,
        "the server saw the socket drop without a close frame"
    );
    Ok(())
}

#[tokio::test]
async fn host_ping_returns_the_clock() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let v = client.call("host.ping", Value::Null, None).await?;
    let now = v["now"].as_i64().unwrap_or_default();
    assert!(now > 1_700_000_000_000, "{v}");
    let agent = Caller::Agent {
        name: "agent:a".into(),
        agent_id: "agt_a".into(),
        workspace_id: "wks_own".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    ctx.call_local(agent, "host.ping", Value::Null, None, None)
        .await?;
    Ok(())
}

#[tokio::test]
async fn per_connection_call_and_subscription_limits() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "test.slow",
        paseo_core::MethodOpts::client("Sleeps"),
        |_req, _p: Value| async move {
            std::future::pending::<()>().await;
            paseo_core::ApiResult::Ok(paseo_core::Done::ok())
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let mut ws = raw(&url, &token).await?;

    let calls = paseo_core::server::MAX_CALLS_IN_FLIGHT as u64;
    for id in 1..=calls + 1 {
        let m = ClientMsg::call(id, "test.slow", Value::Null);
        ws.send(Message::Text(serde_json::to_string(&m)?.into()))
            .await?;
    }
    let over = next_msg(&mut ws).await?;
    assert_eq!(over.id, Some(calls + 1));
    assert_eq!(
        over.err.map(|e| e.code),
        Some(code::LIMIT_EXCEEDED.to_string())
    );

    let subs = paseo_core::server::MAX_SUBSCRIPTIONS as u64;
    let base = 1000;
    for id in base..base + subs + 1 {
        let m = ClientMsg::sub(id, "attention", Value::Null, None);
        ws.send(Message::Text(serde_json::to_string(&m)?.into()))
            .await?;
    }
    let mut limited = None;
    for _ in 0..=subs {
        let m = next_msg(&mut ws).await?;
        if m.err.is_some() {
            limited = Some(m);
            break;
        }
    }
    let limited = limited.ok_or_else(|| anyhow::anyhow!("no limit error"))?;
    assert_eq!(limited.id, Some(base + subs));
    assert_eq!(
        limited.err.map(|e| e.code),
        Some(code::LIMIT_EXCEEDED.to_string())
    );
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn compressed_frame_without_zstd_closes_the_connection() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let mut ws = raw(&url, &token).await?;
    let mut enc = paseo_core::protocol::codec::ChannelCodecs::default();
    let f = paseo_core::protocol::Frame {
        flags: paseo_core::protocol::flags::COMPRESSED,
        channel: 0,
        payload: enc.compress(0, b"{}")?.into(),
    };
    ws.send(Message::Binary(f.encode())).await?;
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(end.is_ok(), "connection stayed open");
    Ok(())
}

/// Hello with `codecs`; returns the socket and the negotiated codec.
async fn raw_with_codecs(
    url: &str,
    token: &str,
    codecs: &[&str],
) -> anyhow::Result<(Ws, Option<String>)> {
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            codecs: codecs.iter().map(|c| c.to_string()).collect(),
            client: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let welcome = next_msg(&mut ws)
        .await?
        .welcome
        .ok_or_else(|| anyhow::anyhow!("no welcome"))?;
    Ok((ws, welcome.codec))
}

#[tokio::test]
async fn hello_negotiates_zstd_over_deflate() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    for (offer, want) in [
        (&["deflate", "zstd"][..], Some("zstd")),
        (&["deflate"][..], Some("deflate")),
        (&["gzip"][..], None),
    ] {
        let (_, codec) = raw_with_codecs(&url, &token, offer).await?;
        assert_eq!(codec.as_deref(), want, "offer {offer:?}");
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn deflate_connection_carries_compressed_control_frames() -> anyhow::Result<()> {
    use paseo_core::protocol::Frame;
    use paseo_core::protocol::codec::{ChannelCodecs, Codec};
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let (mut ws, _) = raw_with_codecs(&url, &token, &["deflate"]).await?;
    let mut enc = ChannelCodecs::new(Codec::Deflate);
    let mut dec = ChannelCodecs::new(Codec::Deflate);
    for id in 1..=3u64 {
        let call = serde_json::to_vec(&ClientMsg::call(id, "host.info", Value::Null))?;
        ws.send(Message::Binary(enc.encode_frame(0, &call, true, 0)?))
            .await?;
        let reply = loop {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("closed"))??;
            if let Message::Binary(b) = m {
                let f = Frame::decode(&b).ok_or_else(|| anyhow::anyhow!("bad frame"))?;
                assert!(f.is_compressed());
                let msg: ServerMsg = serde_json::from_slice(&dec.decode_payload(&f)?)?;
                if msg.id == Some(id) {
                    break msg;
                }
            }
        };
        assert!(reply.err.is_none(), "{:?}", reply.err);
    }
    ctx.cancel.cancel();
    Ok(())
}

/// V5: the mobile apps advertise zstd (native decoder) and get it; the web
/// app advertises only deflate and keeps it. zstd frames round-trip.
#[tokio::test]
async fn mobile_gets_zstd_and_web_keeps_deflate() -> anyhow::Result<()> {
    use paseo_core::protocol::Frame;
    use paseo_core::protocol::codec::{ChannelCodecs, Codec};
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("app").await?;
    for (client, offer, want) in [
        ("app-ios", &["zstd", "deflate"][..], "zstd"),
        ("app-android", &["deflate", "zstd"][..], "zstd"),
        ("app-web", &["deflate"][..], "deflate"),
    ] {
        let mut req = url.as_str().into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
        let hello = ClientMsg {
            hello: Some(Hello {
                protocol: PROTOCOL_VERSION,
                codecs: offer.iter().map(|c| c.to_string()).collect(),
                client: Some(client.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        let welcome = next_msg(&mut ws)
            .await?
            .welcome
            .ok_or_else(|| anyhow::anyhow!("no welcome"))?;
        assert_eq!(welcome.codec.as_deref(), Some(want), "{client}");
        let codec = if want == "zstd" {
            Codec::Zstd
        } else {
            Codec::Deflate
        };
        let mut enc = ChannelCodecs::new(codec);
        let mut dec = ChannelCodecs::new(codec);
        let call = serde_json::to_vec(&ClientMsg::call(7, "host.info", Value::Null))?;
        ws.send(Message::Binary(enc.encode_frame(0, &call, true, 0)?))
            .await?;
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await?
                .ok_or_else(|| anyhow::anyhow!("closed"))??;
            if let Message::Binary(b) = m {
                let f = Frame::decode(&b).ok_or_else(|| anyhow::anyhow!("bad frame"))?;
                assert!(f.is_compressed(), "{client}");
                let msg: ServerMsg = serde_json::from_slice(&dec.decode_payload(&f)?)?;
                if msg.id == Some(7) {
                    assert!(msg.err.is_none(), "{client}: {:?}", msg.err);
                    break;
                }
            }
        }
    }
    ctx.cancel.cancel();
    Ok(())
}

/// A raw `GET`, so the path reaches the server exactly as written (`..` too).
async fn http_get(addr: std::net::SocketAddr, path: &str) -> anyhow::Result<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await?;
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut out = String::new();
    s.read_to_string(&mut out).await?;
    let status = out.split(' ').nth(1).unwrap_or_default().parse()?;
    Ok((status, out.to_ascii_lowercase()))
}

#[tokio::test]
async fn web_root_serves_the_spa_and_nothing_outside_it() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("dist");
    std::fs::create_dir_all(root.join("_expo/static/js/web"))?;
    std::fs::write(root.join("index.html"), "<html>spa</html>")?;
    std::fs::write(root.join("_expo/static/js/web/entry-abc.js"), "let a=1")?;
    std::fs::write(root.join("favicon.ico"), "ico")?;
    std::fs::create_dir_all(root.join("assets/images"))?;
    std::fs::write(
        root.join("assets/images/icon.8005ed36ac07a5a7c60de25780897bd4.png"),
        "png",
    )?;
    std::fs::write(
        root.join("assets/images/x.c94f6478e7ae0cdd9f15de1fcb9e5e55@2x.png"),
        "png",
    )?;
    std::fs::write(dir.path().join("secret.txt"), "top secret")?;

    let mut config = Config::default();
    config.server.web_root = Some(root);
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    ctx.install_registry(ctx.new_registry());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(paseo_core::server::serve_on(ctx, listener));

    let (st, res) = http_get(addr, "/").await?;
    assert!(st == 200 && res.contains("<html>spa</html>"), "{res}");
    assert!(res.contains("cache-control: no-cache"), "{res}");

    let (st, res) = http_get(addr, "/_expo/static/js/web/entry-abc.js").await?;
    assert_eq!(st, 200, "{res}");
    assert!(res.contains("content-type: text/javascript"), "{res}");
    assert!(res.contains("immutable"), "{res}");

    // SPA routes get index.html; a missing hashed bundle does not.
    let (st, res) = http_get(addr, "/h/local/agent/a_1").await?;
    assert!(st == 200 && res.contains("<html>spa</html>"), "{res}");
    let (st, res) = http_get(addr, "/_expo/static/js/web/entry-old.js").await?;
    assert!(
        st == 404 && !res.contains("spa") && !res.contains("immutable"),
        "{res}"
    );
    let icon = "/assets/images/icon.8005ed36ac07a5a7c60de25780897bd4.png";
    let (st, res) = http_get(addr, icon).await?;
    assert!(
        st == 200 && res.contains("content-type: image/png"),
        "{res}"
    );
    assert!(res.contains("immutable"), "{res}");
    let gone = "/assets/images/gone.8005ed36ac07a5a7c60de25780897bd4.png";
    let (st, res) = http_get(addr, gone).await?;
    assert!(st == 404 && !res.contains("immutable"), "{res}");
    let (_, res) = http_get(
        addr,
        "/assets/images/x.c94f6478e7ae0cdd9f15de1fcb9e5e55@2x.png",
    )
    .await?;
    assert!(res.contains("immutable"), "{res}");
    let (st, res) = http_get(addr, "/favicon.ico").await?;
    assert!(
        st == 200 && res.contains("cache-control: no-cache"),
        "{res}"
    );

    // The daemon's own routes win over the SPA.
    let (st, res) = http_get(addr, "/health").await?;
    assert!(st == 200 && res.ends_with("ok"), "{res}");
    // Unknown API paths are 404s, not the SPA page.
    for path in [
        "/api",
        "/api/nope",
        "/mcp",
        "/mcp/x",
        "/.well-known/oauth-authorization-server",
    ] {
        let (st, res) = http_get(addr, path).await?;
        assert!(st == 404 && !res.contains("spa"), "{path}: {res}");
    }
    let (st, res) = http_get(addr, "/apiary").await?;
    assert!(st == 200 && res.contains("<html>spa</html>"), "{res}");

    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/_expo/static/../../../secret.txt",
        "/_expo/static/%2e%2e/%2e%2e/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/%2e%2e%2fsecret.txt",
    ] {
        let (_, res) = http_get(addr, path).await?;
        assert!(!res.contains("top secret"), "{path}: {res}");
    }
    Ok(())
}

/// A call whose handler also pushes a delta makes the server write twice in a
/// row; without TCP_NODELAY on both ends the second write waits ~40ms for a
/// delayed ACK. Round trips on loopback must stay well under that.
#[tokio::test]
async fn small_messages_are_not_delayed_by_nagle() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "test.raise",
        paseo_core::MethodOpts::client("Raises an attention item"),
        |req, _p: Value| async move {
            attention::raise(
                &req.ctx,
                AttentionKind::AgentFinished,
                "agt_1",
                "wks_1",
                "done",
            )
            .await?;
            Ok(paseo_core::Done::ok())
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let client = Client::connect(&url, &token).await?;
    let mut sub = client
        .subscribe("attention", Value::Null, None, None)
        .await?;

    let mut times = Vec::new();
    for _ in 0..30 {
        let t = std::time::Instant::now();
        client.call("test.raise", Value::Null, None).await?;
        tokio::time::timeout(Duration::from_secs(5), sub.events.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("subscription ended"))?;
        times.push(t.elapsed());
    }
    times.sort();
    let p50 = times[times.len() / 2];
    assert!(p50 < Duration::from_millis(5), "p50 {p50:?}");
    Ok(())
}

#[tokio::test]
async fn web_files_are_gzipped_when_asked() -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir()?;
    let js = "let a = 1;\n".repeat(1000);
    std::fs::create_dir_all(dir.path().join("_expo/static/js/web"))?;
    std::fs::write(dir.path().join("_expo/static/js/web/entry-abc.js"), &js)?;
    std::fs::write(dir.path().join("index.html"), "<html>spa</html>")?;
    let mut config = Config::default();
    config.server.web_root = Some(dir.path().to_path_buf());
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    ctx.install_registry(ctx.new_registry());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(paseo_core::server::serve_on(ctx, listener));

    let mut s = tokio::net::TcpStream::connect(addr).await?;
    s.write_all(
        b"GET /_expo/static/js/web/entry-abc.js HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
    )
    .await?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("no header end"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    assert!(head.contains("content-encoding: gzip"), "{head}");
    assert!(head.contains("immutable"), "{head}");
    let body = &raw[split + 4..];
    assert!(body.windows(2).any(|w| w == [0x1f, 0x8b]), "gzip magic");
    assert!(body.len() < js.len() / 4, "{} bytes", body.len());
    Ok(())
}

/// The bundle is gzipped once: a second request for a content-hashed file
/// with the same length and modification time gets the cached bytes.
#[tokio::test]
async fn hashed_web_files_are_compressed_once() -> anyhow::Result<()> {
    use std::io::Read;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("_expo/static/js/web/entry-abc.js");
    std::fs::create_dir_all(file.parent().ok_or_else(|| anyhow::anyhow!("no parent"))?)?;
    let first = "let a = 1;\n".repeat(1000);
    std::fs::write(&file, &first)?;
    let mtime = std::fs::metadata(&file)?.modified()?;
    std::fs::write(dir.path().join("index.html"), "<html>spa</html>")?;
    let mut config = Config::default();
    config.server.web_root = Some(dir.path().to_path_buf());
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    ctx.install_registry(ctx.new_registry());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(paseo_core::server::serve_on(ctx, listener));
    let fetch = || async move {
        let mut s = tokio::net::TcpStream::connect(addr).await?;
        s.write_all(
            b"GET /_expo/static/js/web/entry-abc.js HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip, deflate, br\r\nConnection: close\r\n\r\n",
        )
        .await?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("no header end"))?;
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        assert!(head.contains("content-encoding: gzip"), "{head}");
        assert!(head.contains("immutable"), "{head}");
        let mut text = String::new();
        flate2::read::GzDecoder::new(&raw[split + 4..]).read_to_string(&mut text)?;
        anyhow::Ok(text)
    };
    assert_eq!(fetch().await?, first);
    // Same name, length and modification time: the cached bytes.
    std::fs::write(&file, "let b = 2;\n".repeat(1000))?;
    std::fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(mtime)?;
    assert_eq!(fetch().await?, first);
    Ok(())
}

/// Requests are unauthenticated: other spellings of a file's path (empty or
/// dot segments, percent escapes) are served uncompressed, so they cannot
/// force a fresh compression each.
#[tokio::test]
async fn only_plain_web_paths_are_gzipped() -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("_expo/static/js/web"))?;
    std::fs::write(
        dir.path().join("_expo/static/js/web/entry-abc.js"),
        "let a = 1;\n".repeat(1000),
    )?;
    std::fs::write(dir.path().join("index.html"), "<html>spa</html>")?;
    let mut config = Config::default();
    config.server.web_root = Some(dir.path().to_path_buf());
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    ctx.install_registry(ctx.new_registry());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(paseo_core::server::serve_on(ctx, listener));
    let head = |path: &'static str| async move {
        let mut s = tokio::net::TcpStream::connect(addr).await?;
        s.write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await?;
        anyhow::Ok(String::from_utf8_lossy(&raw).to_ascii_lowercase())
    };
    assert!(
        head("/_expo/static/js/web/entry-abc.js")
            .await?
            .contains("content-encoding: gzip")
    );
    for path in [
        "/_expo/static//js/web/entry-abc.js",
        "/_expo/static/js/web/%65ntry-abc.js",
        "/_expo/static/js/./web/entry-abc.js",
    ] {
        let head = head(path).await?;
        assert!(head.starts_with("http/1.1 200"), "{path}: {head}");
        assert!(!head.contains("content-encoding"), "{path}: {head}");
    }
    Ok(())
}

/// `token.web_code` → `GET /login?code=` (a confirm page) → `POST /login` →
/// cookie → a WebSocket that authenticates with only that cookie, as a
/// browser on the same origin. The browser's token belongs to the account
/// that asked for the code, never the owner.
#[tokio::test]
async fn browser_login_code_gives_a_cookie_that_opens_a_socket() -> anyhow::Result<()> {
    use paseo_core::permissions::{Permission, PermissionSet};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (ctx, url) = start().await?;
    let addr = url
        .trim_start_matches("ws://")
        .trim_end_matches("/ws")
        .to_string();
    let admin = ctx
        .auth
        .create_account(
            "Admin",
            PermissionSet::of(&[Permission::AccessManage, Permission::WorkspaceRead]),
        )
        .await?;
    let (_, token) = ctx.auth.issue_client_for("cli", &admin).await?;
    let client = Client::connect(&url, &token).await?;
    let code = client
        .call("token.web_code", json!({ "name": "laptop-browser" }), None)
        .await?;
    let path = code["path"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no path"))?
        .to_string();
    let named = |name: &'static str| {
        let ctx = ctx.clone();
        async move {
            anyhow::Ok(
                ctx.auth
                    .list()
                    .await?
                    .into_iter()
                    .filter(|t| t.name == name)
                    .count(),
            )
        }
    };
    assert_eq!(
        named("laptop-browser").await?,
        0,
        "minted only on redemption"
    );

    let port = addr.rsplit(':').next().unwrap_or_default().to_string();
    let send = |req: String| {
        let addr = addr.clone();
        async move {
            let mut s = tokio::net::TcpStream::connect(&addr).await?;
            s.write_all(req.as_bytes()).await?;
            let mut out = String::new();
            s.read_to_string(&mut out).await?;
            anyhow::Ok(out)
        }
    };
    let get = |path: String| {
        send(format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        ))
    };
    let post_with = |origin: String, code: String, extra: String| {
        let body = format!("code={code}");
        send(format!(
            "POST /login HTTP/1.1\r\nHost: localhost:{port}\r\nOrigin: {origin}\r\n{extra}\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        ))
    };
    let post = |origin: String, code: String| post_with(origin, code, String::new());
    let code_value = code["code"].as_str().unwrap_or_default().to_string();

    // A GET (a link unfurler, a mail scanner, prefetch) only gets the
    // confirm page: no cookie, and the code stays valid.
    for _ in 0..2 {
        let res = get(path.clone()).await?;
        assert!(res.starts_with("HTTP/1.1 200"), "{res}");
        assert!(!res.to_ascii_lowercase().contains("set-cookie"), "{res}");
        assert!(
            res.contains("method=post") && res.contains(&code_value),
            "{res}"
        );
        // With `no-referrer` a browser posts the form with `Origin: null`,
        // which the origin check refuses: sign-in could never succeed.
        assert!(
            res.to_ascii_lowercase()
                .contains("referrer-policy: same-origin"),
            "{res}"
        );
    }
    assert_eq!(named("laptop-browser").await?, 0, "GET mints nothing");

    // A POST from a foreign origin is refused and does not spend the code.
    let res = post("http://evil.example".into(), code_value.clone()).await?;
    assert!(res.starts_with("HTTP/1.1 403"), "{res}");

    let res = post("null".into(), code_value.clone()).await?;
    assert!(res.starts_with("HTTP/1.1 403"), "{res}");

    // What a browser sends when the confirm page's form is submitted.
    let browser = format!(
        "Referer: http://localhost:{port}{path}\r\nSec-Fetch-Site: same-origin\r\n\
         Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\nSec-Fetch-User: ?1\r\n\
         User-Agent: Mozilla/5.0\r\nAccept: text/html\r\n"
    );
    let res = post_with(
        format!("http://localhost:{port}"),
        code_value.clone(),
        browser,
    )
    .await?;
    assert!(res.starts_with("HTTP/1.1 303"), "{res}");
    let cookie = res
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("set-cookie")
                .then(|| v.trim().to_string())
        })
        .ok_or_else(|| anyhow::anyhow!("no cookie: {res}"))?;
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let pair = cookie.split(';').next().unwrap_or_default().to_string();
    assert!(pair.starts_with("paseo_token="), "{pair}");
    let browser_token = pair.trim_start_matches("paseo_token=");
    assert_eq!(
        ctx.auth
            .verify(browser_token)
            .await?
            .and_then(|c| c.account_id().map(str::to_owned)),
        Some(admin.clone()),
        "the browser signs in as the account that asked for the code"
    );

    // The code works once.
    let again = post(format!("http://localhost:{port}"), code_value).await?;
    assert!(again.starts_with("HTTP/1.1 401"), "{again}");
    assert!(get(path).await?.starts_with("HTTP/1.1 401"));
    assert_eq!(named("laptop-browser").await?, 1);

    // A browser socket: cookie only, same-origin `Origin`.
    let mut req = format!(
        "ws://localhost:{}/ws",
        addr.rsplit(':').next().unwrap_or_default()
    )
    .into_client_request()?;
    req.headers_mut().insert("Cookie", pair.parse()?);
    req.headers_mut().insert(
        "Origin",
        format!(
            "http://localhost:{}",
            addr.rsplit(':').next().unwrap_or_default()
        )
        .parse()?,
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            codecs: vec![],
            client: Some("browser".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let welcome = next_msg(&mut ws)
        .await?
        .welcome
        .ok_or_else(|| anyhow::anyhow!("no welcome"))?;
    assert_eq!(welcome.caller, "laptop-browser");
    Ok(())
}

#[tokio::test]
async fn attention_clear_by_id_target_and_kind() -> anyhow::Result<()> {
    let (ctx, _url) = start().await?;
    let client = || Caller::client("c");
    let a1 = attention::raise(&ctx, AttentionKind::AgentFinished, "agt_1", "wks_1", "done").await?;
    attention::raise(&ctx, AttentionKind::AgentFinished, "agt_2", "wks_1", "done").await?;
    attention::raise(
        &ctx,
        AttentionKind::ProjectUntrusted,
        "agt_2",
        "wks_1",
        "trust",
    )
    .await?;
    let clear = |p: Value| {
        let ctx = ctx.clone();
        async move {
            ctx.call_local(client(), "attention.clear", p, None, None)
                .await
        }
    };

    let err = clear(json!({})).await.err().map(|e| e.code);
    assert_eq!(err.as_deref(), Some(code::BAD_REQUEST));
    assert_eq!(
        clear(json!({ "id": a1.id })).await?,
        json!({ "cleared": 1 })
    );
    assert_eq!(
        clear(json!({ "id": a1.id })).await?,
        json!({ "cleared": 0 })
    );
    let by_kind = json!({ "target": "agt_2", "kind": "project_untrusted" });
    assert_eq!(clear(by_kind).await?, json!({ "cleared": 1 }));
    let left = attention::list(&ctx).await?;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].kind, AttentionKind::AgentFinished);
    assert_eq!(
        clear(json!({ "target": "agt_2" })).await?,
        json!({ "cleared": 1 })
    );
    assert!(attention::list(&ctx).await?.is_empty());

    // Agents may not clear.
    let agent = Caller::Agent {
        name: "agent:a".into(),
        agent_id: "agt_a".into(),
        workspace_id: "wks_1".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let p = json!({ "target": "agt_1" });
    assert!(
        ctx.call_local(agent, "attention.clear", p, None, None)
            .await
            .is_err()
    );
    Ok(())
}

/// Open `/ws` with a token and browser `Host`/`Origin`; the response status.
async fn browser_ws_status(
    url: &str,
    token: &str,
    host: &str,
    origin: &str,
) -> anyhow::Result<u16> {
    let mut req = url.into_client_request()?;
    let h = req.headers_mut();
    h.insert("Authorization", format!("Bearer {token}").parse()?);
    h.insert("Host", host.parse()?);
    h.insert("Origin", origin.parse()?);
    match tokio_tungstenite::connect_async(req).await {
        Ok((_, res)) => Ok(res.status().as_u16()),
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => Ok(res.status().as_u16()),
        Err(e) => Err(e.into()),
    }
}

/// A daemon on loopback is one server under `localhost`, `127.0.0.1` and
/// `[::1]`: a page from one may open the socket under another, on the same
/// port. Other names and other ports are still foreign.
#[tokio::test]
async fn loopback_names_are_one_origin_on_a_loopback_daemon() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("browser").await?;
    let port = url
        .trim_end_matches("/ws")
        .rsplit(':')
        .next()
        .unwrap_or_default()
        .to_string();
    let st = |host: String, origin: String| {
        let (url, token) = (url.clone(), token.clone());
        async move { browser_ws_status(&url, &token, &host, &origin).await }
    };
    for (host, origin) in [
        (
            format!("localhost:{port}"),
            format!("http://127.0.0.1:{port}"),
        ),
        (
            format!("127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
        ),
        (format!("localhost:{port}"), format!("http://[::1]:{port}")),
        (format!("[::1]:{port}"), format!("http://127.0.0.1:{port}")),
    ] {
        assert_eq!(
            st(host.clone(), origin.clone()).await?,
            101,
            "{host} from {origin}"
        );
    }
    for (host, origin) in [
        // Another port on loopback is another server.
        (
            format!("localhost:{port}"),
            "http://127.0.0.1:1".to_string(),
        ),
        // Rebound or foreign names never alias loopback.
        (
            format!("localhost:{port}"),
            format!("http://evil.com:{port}"),
        ),
        (
            format!("evil.com:{port}"),
            format!("http://127.0.0.1:{port}"),
        ),
        (
            format!("evil.com:{port}"),
            format!("http://evil.com:{port}"),
        ),
    ] {
        assert_eq!(
            st(host.clone(), origin.clone()).await?,
            403,
            "{host} from {origin}"
        );
    }
    Ok(())
}

/// The header wins over `?token=`, and a stale cookie does not shadow a
/// valid `?token=` (browsers cannot set WebSocket headers).
#[tokio::test]
async fn ws_token_sources_first_valid_wins() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, header_tok) = ctx.auth.issue_client("by-header").await?;
    let (_, query_tok) = ctx.auth.issue_client("by-query").await?;
    let caller = |req: tokio_tungstenite::tungstenite::handshake::client::Request| async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
        let hello = ClientMsg {
            hello: Some(Hello {
                protocol: PROTOCOL_VERSION,
                codecs: vec![],
                client: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        let w = next_msg(&mut ws)
            .await?
            .welcome
            .ok_or_else(|| anyhow::anyhow!("no welcome"))?;
        anyhow::Ok(w.caller)
    };

    let mut req = format!("{url}?token={query_tok}").into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {header_tok}").parse()?);
    assert_eq!(caller(req).await?, "by-header");

    let mut req = format!("{url}?token={query_tok}").into_client_request()?;
    req.headers_mut()
        .insert("Cookie", "paseo_token=psk_stale".parse()?);
    assert_eq!(caller(req).await?, "by-query");

    let mut req = format!("{url}?token=psk_bad").into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {header_tok}").parse()?);
    assert_eq!(caller(req).await?, "by-header");
    Ok(())
}

/// A hello with another protocol version gets `version_mismatch` naming the
/// daemon's version, then the connection ends without a welcome.
#[tokio::test]
async fn hello_with_another_protocol_is_refused() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("old-app").await?;
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION + 1,
            codecs: vec![],
            client: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let reply = next_msg(&mut ws).await?;
    assert!(reply.welcome.is_none());
    let err = reply.err.ok_or_else(|| anyhow::anyhow!("no error"))?;
    assert_eq!(err.code, code::VERSION_MISMATCH);
    assert!(
        err.message.contains(&PROTOCOL_VERSION.to_string()),
        "{}",
        err.message
    );
    // Nothing else arrives: the socket closes or errors out.
    let rest = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Text(t) = m {
                return Some(t);
            }
        }
        None
    })
    .await?;
    assert_eq!(rest, None, "message after a refused hello");
    Ok(())
}

/// A socket that never says hello is closed with `CLOSE_NO_HELLO`.
#[tokio::test]
async fn missing_hello_closes_with_4001() -> anyhow::Result<()> {
    let mut config = Config::default();
    config.server.hello_timeout_ms = Some(200);
    let (ctx, url) = start_with(config).await?;
    let (_, token) = ctx.auth.issue_client("slow").await?;
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let close = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(m) = ws.next().await {
            if let Message::Close(f) = m? {
                return anyhow::Ok(f);
            }
        }
        anyhow::bail!("ended without a close frame")
    })
    .await??
    .ok_or_else(|| anyhow::anyhow!("close frame without a code"))?;
    assert_eq!(u16::from(close.code), paseo_core::server::CLOSE_NO_HELLO);
    Ok(())
}

/// No token at all is refused, from loopback too.
#[tokio::test]
async fn a_connection_without_a_token_is_refused() -> anyhow::Result<()> {
    let (_ctx, url) = start().await?;
    match tokio_tungstenite::connect_async(url.as_str()).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => {
            assert_eq!(res.status().as_u16(), 401);
        }
        other => anyhow::bail!("expected 401, got {:?}", other.map(|(_, r)| r.status())),
    }
    Ok(())
}

/// Loopback is not trusted: a connection from 127.0.0.1 with no token (no
/// header, query or cookie) is refused with 401 before the upgrade.
#[tokio::test]
async fn loopback_without_a_token_is_unauthorized() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let status = |req: tokio_tungstenite::tungstenite::handshake::client::Request| async move {
        match tokio_tungstenite::connect_async(req).await {
            Ok((_, res)) => Ok::<u16, anyhow::Error>(res.status().as_u16()),
            Err(tokio_tungstenite::tungstenite::Error::Http(res)) => Ok(res.status().as_u16()),
            Err(e) => Err(e.into()),
        }
    };
    assert!(url.starts_with("ws://127.0.0.1:"), "{url}");
    assert_eq!(status(url.as_str().into_client_request()?).await?, 401);
    assert_eq!(
        status(format!("{url}?token=").into_client_request()?).await?,
        401
    );
    // The same socket opens with a token.
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    assert_eq!(status(req).await?, 101);
    Ok(())
}

/// Calls run concurrently, but an ordered method (terminal keys) runs in the
/// order its calls arrived on the connection, even when earlier calls are slower.
#[tokio::test]
async fn ordered_methods_run_in_arrival_order() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    reg.method(
        "test.keys",
        paseo_core::MethodOpts::client("Records keys").ordered(),
        move |_req, p: Value| {
            let log = log.clone();
            async move {
                let n = p["n"].as_u64().unwrap_or(0);
                // Earlier calls sleep longer, so unordered calls would finish reversed.
                tokio::time::sleep(Duration::from_millis(40 - 2 * n)).await;
                log.lock()
                    .map_err(|_| paseo_core::ApiError::internal("poisoned"))?
                    .push(n);
                paseo_core::ApiResult::Ok(paseo_core::Done::ok())
            }
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("cli").await?;
    let mut ws = raw(&url, &token).await?;

    for n in 0..15u64 {
        let m = ClientMsg::call(n + 1, "test.keys", json!({ "n": n }));
        ws.send(Message::Text(serde_json::to_string(&m)?.into()))
            .await?;
    }
    for _ in 0..15 {
        assert!(next_msg(&mut ws).await?.err.is_none());
    }
    let got = seen
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned"))?
        .clone();
    assert_eq!(got, (0..15).collect::<Vec<u64>>());
    ctx.cancel.cancel();
    Ok(())
}

/// A wrong or revoked token opens the socket and gets a 4003 close, which a
/// browser can see (a refused handshake's status it cannot). The Rust client
/// reports it as unauthorized.
#[tokio::test]
async fn a_wrong_token_gets_a_4003_close() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (ws, _) = tokio_tungstenite::connect_async(format!("{url}?token=wrong")).await?;
    let (_, mut stream) = ws.split();
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await? {
            Some(Ok(Message::Close(f))) => break f,
            Some(Ok(_)) => continue,
            other => anyhow::bail!("expected a close, got {other:?}"),
        }
    };
    let close = close.ok_or_else(|| anyhow::anyhow!("close frame without a code"))?;
    assert_eq!(
        u16::from(close.code),
        paseo_core::server::CLOSE_TOKEN_REVOKED
    );

    let err = Client::connect(&url, "wrong").await.err();
    let err = err.ok_or_else(|| anyhow::anyhow!("a wrong token connected"))?;
    assert!(paseo_core::client::is_unauthorized(&err), "{err:#}");

    let (_, token) = ctx.auth.issue_client("phone").await?;
    ctx.auth.revoke("phone").await?;
    let err = Client::connect(&url, &token).await.err();
    let err = err.ok_or_else(|| anyhow::anyhow!("a revoked token connected"))?;
    assert!(paseo_core::client::is_unauthorized(&err), "{err:#}");
    Ok(())
}

/// The local socket serves the same protocol without a token, as a client,
/// and only to this user (0600).
#[cfg(unix)]
#[tokio::test]
async fn local_socket_needs_no_token() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let (ctx, url) = start().await?;
    let path = dir.path().join(paseo_core::server::SOCKET_FILE);
    // A stale socket file (a crashed daemon) is replaced.
    drop(std::os::unix::net::UnixListener::bind(&path)?);
    tokio::spawn({
        let (ctx, path) = (ctx.clone(), path.clone());
        async move { paseo_core::server::serve_unix(ctx, &path).await }
    });
    let mut tries = 0;
    let client = loop {
        match Client::connect_unix(&path).await {
            Ok(c) => break c,
            Err(_) if tries < 100 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    };
    let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // A client-only method answers; the caller is a client named `local`.
    let tokens = client.call("token.list", Value::Null, None).await?;
    assert!(tokens.is_array(), "{tokens}");
    let issued = client
        .call("token.issue", json!({"name": "phone"}), None)
        .await?;
    assert!(issued["token"].is_string());

    // TCP still needs a token.
    assert!(Client::connect(&url, "nope").await.is_err());

    // A second daemon on the same home refuses the live socket.
    let second = paseo_core::server::serve_unix(ctx.clone(), &path).await;
    assert!(second.is_err());

    // Shutdown removes the socket.
    client.shutdown().await;
    ctx.cancel.cancel();
    for _ in 0..100 {
        if !path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!path.exists());
    Ok(())
}

/// A call the client has stopped waiting for still runs to completion; only its reply is dropped.
/// A dropped connection ends its subscriptions, as the TypeScript daemon does.
#[tokio::test]
async fn calls_outlive_a_dropped_connection_but_its_subscriptions_end() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = done.clone();
    reg.method(
        "slow.write",
        paseo_core::MethodOpts::client("writes after 300 ms"),
        move |_req, _: Value| {
            let flag = flag.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(json!({}))
            }
        },
    );
    reg.topic::<paseo_core::Empty, _, _>(
        "slow",
        paseo_core::MethodOpts::client("snapshot after 300 ms"),
        |req| async move {
            let snap = Box::pin(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(json!([]))
            });
            req.ctx.changes.subscribe("slow", None, None, snap).await
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("cli").await?;

    let idle = ctx.changes.listener_count();
    let mut ws = raw(&url, &token).await?;
    ws.send(Message::Text(
        json!({"id": 1, "call": "slow.write", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    ws.send(Message::Text(
        json!({"id": 2, "sub": "slow", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    // Let the server take the call and the subscription, then drop the socket before either answers.
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(ws);

    tokio::time::timeout(Duration::from_secs(5), async {
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the call was aborted with the connection"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while ctx.changes.listener_count() > idle {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the subscription outlived its connection"))?;
    Ok(())
}

/// `daemon.clients.list` shows a connected client's own identity, cleaned, with the address the
/// daemon observed, and drops it when the connection closes.
#[tokio::test]
async fn clients_list_shows_each_connection_with_its_identity() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("owner").await?;
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            client_id: Some("cid_phone".into()),
            client_type: Some("mobile".into()),
            app_version: Some("0.19.0".into()),
            client_info: Some(paseo_protocol::ClientInfo {
                name: Some("Mo\u{7}'s iPhone".into()),
                app_kind: Some("mobile".into()),
                platform: Some("ios".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    assert!(next_msg(&mut ws).await?.welcome.is_some());

    ws.send(Message::Text(
        json!({"id": 7, "call": "daemon.clients.list", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    let reply = next_msg(&mut ws).await?;
    let sessions = reply
        .ok
        .clone()
        .unwrap_or_else(|| panic!("no list: {reply:?}"))["sessions"]
        .clone();
    let phone = sessions
        .as_array()
        .and_then(|list| list.iter().find(|s| s["name"] == "Mo's iPhone"))
        .expect("the phone is listed")
        .clone();
    assert_eq!(phone["deviceKey"], "client:owner:cid_phone");
    assert_eq!(phone["appVersion"], "0.19.0");
    assert_eq!(phone["transport"], "direct");
    assert_eq!(phone["remoteIp"], "127.0.0.1");

    drop(ws);
    Ok(())
}

/// `daemon.clients` is live: a subscriber gets the list, then each change as a fresh list.
#[tokio::test]
async fn clients_topic_sends_the_list_then_each_change() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("owner").await?;
    let mut watcher = raw(&url, &token).await?;
    watcher
        .send(Message::Text(
            json!({"id": 3, "sub": "daemon.clients", "params": {}})
                .to_string()
                .into(),
        ))
        .await?;
    let first = loop {
        if let Some(snapshot) = next_msg(&mut watcher).await?.snapshot {
            break snapshot;
        }
    };
    assert_eq!(first["sessions"].as_array().map(Vec::len), Some(1));

    let _second = raw(&url, &token).await?;
    let change = loop {
        if let Some(delta) = next_msg(&mut watcher).await?.delta {
            break delta;
        }
    };
    assert_eq!(change["sessions"].as_array().map(Vec::len), Some(2));
    Ok(())
}

/// The welcome names the connection's own entry in `daemon.clients`, so a client can mark it.
#[tokio::test]
async fn welcome_names_the_connections_own_entry_in_clients() -> anyhow::Result<()> {
    let (ctx, url) = start().await?;
    let (_, token) = ctx.auth.issue_client("owner").await?;
    let mut req = url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    let hello = ClientMsg {
        hello: Some(Hello {
            protocol: PROTOCOL_VERSION,
            ..Default::default()
        }),
        ..Default::default()
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;
    let welcome = next_msg(&mut ws).await?.welcome.expect("a welcome");
    let session_id = welcome
        .session_id
        .clone()
        .expect("the welcome names its session");

    ws.send(Message::Text(
        json!({"id": 9, "call": "daemon.clients.list", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    let sessions = next_msg(&mut ws).await?.ok.expect("a list")["sessions"].clone();
    assert!(
        sessions
            .as_array()
            .is_some_and(|list| list.iter().any(|s| s["sessionId"] == session_id.as_str())),
        "the welcome's session is listed"
    );
    Ok(())
}

/// A fenced prefix answers what nothing registered there with `unavailable`
/// and the reason, for methods and topics; registered names and other
/// prefixes are unchanged.
#[tokio::test]
async fn fenced_prefixes_answer_unavailable() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "agent.get",
        paseo_core::MethodOpts::client("served here"),
        |_req, _p: paseo_core::Empty| async { Ok::<_, paseo_core::ApiError>(json!("served")) },
    );
    reg.fence("agent.", "served elsewhere");
    ctx.install_registry(reg);
    let call =
        |method: &'static str| ctx.call_local(Caller::Internal, method, json!({}), None, None);
    assert_eq!(call("agent.get").await?, json!("served"));
    let fenced = call("agent.wait").await.expect_err("fenced");
    assert_eq!(fenced.code, "unavailable");
    assert_eq!(fenced.message, "agent.wait: served elsewhere");
    let unknown = call("thread.list").await.expect_err("unknown");
    assert_eq!(unknown.code, code::UNKNOWN_METHOD);
    match ctx
        .subscribe_local(Caller::Internal, "agent.timeline", json!({}), None)
        .await
    {
        Err(e) => assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("unavailable", "agent.timeline: served elsewhere")
        ),
        Ok(_) => anyhow::bail!("a fenced topic subscribed"),
    }
    Ok(())
}

#[cfg(any(target_os = "macos", debug_assertions))]
#[tokio::test]
async fn agent_input_cancels_the_local_update_countdown_before_dispatch() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = Config {
        home: home.path().to_owned(),
        ..Config::default()
    };
    let marker = home.path().join("update-countdown");
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    let inputs = [
        "agent.create",
        "agent.prompt",
        "agent.steer",
        "agent.queue_prompt",
    ];
    for name in inputs {
        reg.method(
            name,
            paseo_core::MethodOpts::internal("input"),
            |req, _: paseo_core::Empty| async move {
                assert!(!req.ctx.config.home.join("update-countdown").exists());
                Ok(Value::Null)
            },
        );
    }
    ctx.install_registry(reg);
    for name in inputs {
        std::fs::write(&marker, "")?;
        ctx.call_internal::<Value>("host.ping", json!({})).await?;
        assert!(marker.exists());
        ctx.call_internal::<Value>(name, json!({})).await?;
    }
    Ok(())
}

/// A connection's hello names the device its calls carry as their origin
/// (`paseo_core::origin`), with the account of the token it signed in with; a hello without a
/// device kind, from an older client, carries an unknown device.
#[tokio::test]
async fn a_connection_gives_its_calls_the_hello_device_as_origin() -> anyhow::Result<()> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "test.origin",
        paseo_core::MethodOpts::client("the call's origin"),
        |_req, _: paseo_core::Empty| async move {
            paseo_core::ApiResult::<Value>::Ok(json!(paseo_core::origin::current()))
        },
    );
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("phone").await?;

    let origin_over = |hello: Hello| {
        let (url, token) = (url.clone(), token.clone());
        async move {
            let mut req = url.into_client_request()?;
            req.headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse()?);
            let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
            let hello = ClientMsg {
                hello: Some(hello),
                ..Default::default()
            };
            ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
                .await?;
            assert!(next_msg(&mut ws).await?.welcome.is_some());
            let call = ClientMsg::call(1, "test.origin", Value::Null);
            ws.send(Message::Text(serde_json::to_string(&call)?.into()))
                .await?;
            anyhow::Ok(next_msg(&mut ws).await?.ok.unwrap_or_default())
        }
    };
    let phone = origin_over(Hello {
        protocol: PROTOCOL_VERSION,
        client_id: Some("cid_phone".into()),
        app_version: Some("0.20.0".into()),
        client_info: Some(paseo_core::protocol::ClientInfo {
            name: Some("Mo's iPhone".into()),
            platform: Some("ios".into()),
            kind: Some("ios".into()),
            ..Default::default()
        }),
        ..Default::default()
    })
    .await?;
    assert_eq!(
        phone,
        json!({"kind": "device", "client_id": "cid_phone", "account_id": "owner", "device": {
            "name": "Mo's iPhone", "kind": "ios", "platform": "ios", "app_version": "0.20.0",
        }})
    );
    let old = origin_over(Hello {
        protocol: PROTOCOL_VERSION,
        client: Some("app".into()),
        ..Default::default()
    })
    .await?;
    assert_eq!(old, json!({"kind": "device", "account_id": "owner"}));
    // Internal calls carry none.
    let internal = ctx
        .call_local(Caller::Internal, "test.origin", Value::Null, None, None)
        .await?;
    assert_eq!(internal, Value::Null);
    Ok(())
}

// ---------------------------------------------------------------- access.*

/// A daemon with `access.*` and the connected-clients registry, its home in a temp dir.
async fn start_access() -> anyhow::Result<(tempfile::TempDir, Ctx, String)> {
    start_access_with(|_| {}).await
}

/// [`start_access`] with more methods.
async fn start_access_with(
    more: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<(tempfile::TempDir, Ctx, String)> {
    let dir = tempfile::tempdir()?;
    let ctx = Ctx::with_db(
        Config {
            home: dir.path().into(),
            ..Config::default()
        },
        Db::open_in_memory()?,
    )?;
    let mut reg = ctx.new_registry();
    paseo_core::clients::register_list(&mut reg);
    paseo_core::access::register(&mut reg);
    more(&mut reg);
    ctx.services
        .put(Arc::new(paseo_core::clients::ClientRegistry::default()));
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok((dir, ctx, url))
}

fn grants(names: &[paseo_core::Permission]) -> paseo_core::PermissionSet {
    paseo_core::PermissionSet::of(names)
}

const VIEWER: &[paseo_core::Permission] = &[
    paseo_core::Permission::DaemonRead,
    paseo_core::Permission::WorkspaceRead,
];

/// A client on a new account holding `permissions`: `(account id, token id, client)`.
async fn account_client(
    ctx: &Ctx,
    url: &str,
    label: &str,
    permissions: &[paseo_core::Permission],
) -> anyhow::Result<(String, String, Client)> {
    let account = ctx.auth.create_account(label, grants(permissions)).await?;
    let (info, token) = ctx.auth.issue_client_for(label, &account).await?;
    Ok((account, info.id, Client::connect(url, &token).await?))
}

fn forbidden(r: paseo_core::ApiResult<Value>) -> anyhow::Result<paseo_core::ApiError> {
    match r {
        Err(e) if e.code == code::FORBIDDEN => Ok(e),
        other => anyhow::bail!("expected forbidden, got {other:?}"),
    }
}

fn account_ids(list: &Value) -> Vec<String> {
    list["accounts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| e["id"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn find<'a>(list: &'a Value, id: &str) -> &'a Value {
    list["accounts"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["id"] == id))
        .unwrap_or(&Value::Null)
}

#[tokio::test]
async fn the_owner_lists_accounts_and_a_viewer_is_refused_management() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (viewer_id, _, viewer) = account_client(&ctx, &url, "Viewer", VIEWER).await?;
    let (other_id, _, _other) = account_client(&ctx, &url, "Other", VIEWER).await?;

    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(
        account_ids(&list),
        ["owner", viewer_id.as_str(), other_id.as_str()]
    );
    let seen = find(&list, &viewer_id);
    assert_eq!(
        seen["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    assert_eq!(seen["credentials"][0]["label"], "Viewer");
    assert_eq!(seen["avatarRevision"], Value::Null);
    assert_eq!(list["invitations"], json!([]));

    let status = owner.call("access.status.get", json!({}), None).await?;
    assert_eq!(status["currentAccount"]["id"], "owner");
    assert_eq!(status["policy"]["mode"], "protected");

    // A viewer sees the directory without grants, and devices only on its own account.
    let list = viewer.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(find(&list, &viewer_id)["permissions"], Value::Null);
    assert!(find(&list, &viewer_id)["credentials"].is_array());
    assert_eq!(find(&list, &other_id)["credentials"], Value::Null);
    assert_eq!(list.get("invitations"), None);

    let refused = [
        (
            "access.account.update",
            json!({"accountId": other_id, "label": "x"}),
        ),
        ("access.account.revoke", json!({"accountId": other_id})),
        ("access.session.evict", json!({"accountId": other_id})),
        ("daemon.clients.list", json!({})),
    ];
    for (method, params) in refused {
        let err = forbidden(viewer.call(method, params, None).await)?;
        assert_eq!(
            err.data,
            Some(json!({"permission": "access.manage"})),
            "{method}"
        );
    }
    // Its own label is self-service; its own permissions are not.
    viewer
        .call(
            "access.account.update",
            json!({"label": "Mo's viewer"}),
            None,
        )
        .await?;
    forbidden(
        viewer
            .call(
                "access.account.update",
                json!({"permissions": ["daemon.read"]}),
                None,
            )
            .await,
    )?;
    Ok(())
}

#[tokio::test]
async fn an_account_cannot_grant_permissions_it_lacks() -> anyhow::Result<()> {
    use paseo_core::Permission::*;
    let (_dir, ctx, url) = start_access().await?;
    let (_, _, manager) = account_client(
        &ctx,
        &url,
        "Manager",
        &[AccessManage, DaemonRead, WorkspaceRead],
    )
    .await?;
    let (target, _, _target) = account_client(&ctx, &url, "Target", VIEWER).await?;

    let err = forbidden(
        manager
            .call(
                "access.account.update",
                json!({"accountId": target, "permissions": ["daemon.manage", "workspace.read"]}),
                None,
            )
            .await,
    )?;
    assert_eq!(err.data, Some(json!({"permission": "daemon.manage"})));

    let updated = manager
        .call(
            "access.account.update",
            json!({"accountId": target, "permissions": ["workspace.read"], "label": "Narrowed"}),
            None,
        )
        .await?;
    assert_eq!(updated["account"]["permissions"], json!(["workspace.read"]));
    assert_eq!(updated["account"]["label"], "Narrowed");
    assert_eq!(
        ctx.auth.account_permissions(&target).await?,
        Some(grants(&[WorkspaceRead]))
    );

    // Only the owner touches the owner, and the owner's grants are fixed.
    forbidden(
        manager
            .call(
                "access.account.update",
                json!({"accountId": "owner", "label": "x"}),
                None,
            )
            .await,
    )?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let err = owner
        .call(
            "access.account.update",
            json!({"permissions": ["daemon.read"]}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("the owner's grants changed"))?;
    assert_eq!(err.code, code::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
async fn revoking_an_account_or_credential_cuts_its_open_session() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;

    let (doomed, _, session) = account_client(&ctx, &url, "Doomed", VIEWER).await?;
    let revoked = owner
        .call("access.account.revoke", json!({"accountId": doomed}), None)
        .await?;
    assert_eq!(revoked, json!({"accountId": doomed, "revoked": true}));
    tokio::time::timeout(Duration::from_secs(5), session.closed()).await?;
    assert_eq!(
        session.close_reason().map(|(code, _)| code),
        Some(paseo_core::server::CLOSE_TOKEN_REVOKED)
    );
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert!(!account_ids(&list).contains(&doomed));
    let err = owner
        .call("access.account.revoke", json!({"accountId": "owner"}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("the owner was revoked"))?;
    assert_eq!(err.code, code::BAD_REQUEST);

    // A device revokes its own credential without access.manage, never another's.
    let (_, phone, viewer) = account_client(&ctx, &url, "Viewer", VIEWER).await?;
    let owner_credential = ctx
        .auth
        .list()
        .await?
        .into_iter()
        .find(|t| t.name == "laptop")
        .map(|t| t.id)
        .ok_or_else(|| anyhow::anyhow!("no owner token"))?;
    forbidden(
        viewer
            .call(
                "access.credential.revoke",
                json!({"credentialId": owner_credential}),
                None,
            )
            .await,
    )?;
    let r = viewer
        .call(
            "access.credential.revoke",
            json!({"credentialId": phone}),
            None,
        )
        .await?;
    assert_eq!(r["revoked"], true);
    tokio::time::timeout(Duration::from_secs(5), viewer.closed()).await?;
    assert_eq!(
        viewer.close_reason().map(|(code, _)| code),
        Some(paseo_core::server::CLOSE_TOKEN_REVOKED)
    );
    Ok(())
}

#[tokio::test]
async fn evicting_closes_with_4401_and_the_device_reconnects() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let account = ctx.auth.create_account("Phone", grants(VIEWER)).await?;
    let (_, token) = ctx.auth.issue_client_for("phone", &account).await?;
    let phone = Client::connect(&url, &token).await?;

    let sessions = owner.call("daemon.clients.list", json!({}), None).await?;
    let listed = sessions["sessions"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["accountId"] == account.as_str()))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the phone is not listed with its account"))?;
    assert!(listed["credentialId"].is_string());

    let r = owner
        .call("access.session.evict", json!({"accountId": account}), None)
        .await?;
    assert_eq!(r, json!({"evicted": 1}));
    tokio::time::timeout(Duration::from_secs(5), phone.closed()).await?;
    assert_eq!(
        phone.close_reason().map(|(code, _)| code),
        Some(paseo_core::server::CLOSE_EVICTED)
    );
    // Nothing was revoked: the same token connects again.
    let again = Client::connect(&url, &token).await?;
    again.call("access.status.get", json!({}), None).await?;

    let err = owner
        .call("access.session.evict", json!({}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("evict without a target"))?;
    assert_eq!(err.code, code::BAD_REQUEST);
    Ok(())
}

/// A delegated manager evicts accounts' sessions but not those without an
/// account (cluster peer links, agents): those are the owner's to cut.
#[tokio::test]
async fn only_the_owner_evicts_a_session_without_an_account() -> anyhow::Result<()> {
    use paseo_core::Permission::*;
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (_, _, manager) =
        account_client(&ctx, &url, "Manager", &[DaemonRead, AccessManage]).await?;
    let (link_info, link) = ctx.auth.issue_link("hst_b").await?;
    let peer = Client::connect(&url, &link).await?;

    let sessions = owner.call("daemon.clients.list", json!({}), None).await?;
    let session = sessions["sessions"]
        .as_array()
        .and_then(|s| {
            s.iter()
                .find(|s| s["credentialId"] == link_info.id.as_str())
        })
        .and_then(|s| s["sessionId"].as_str().map(String::from))
        .ok_or_else(|| anyhow::anyhow!("the peer link is not listed: {sessions}"))?;
    let evict = json!({"sessionId": session});
    forbidden(
        manager
            .call("access.session.evict", evict.clone(), None)
            .await,
    )?;
    let r = owner.call("access.session.evict", evict, None).await?;
    assert_eq!(r, json!({"evicted": 1}));
    tokio::time::timeout(Duration::from_secs(5), peer.closed()).await?;
    Ok(())
}

/// `token.list` and `token.revoke` give a delegated manager only other
/// accounts' devices: never the owner's, a cluster `link:` token or an agent's.
#[tokio::test]
async fn a_manager_lists_and_revokes_only_other_accounts_tokens() -> anyhow::Result<()> {
    use paseo_core::Permission::*;
    let (_dir, ctx, url) = start_access().await?;
    let (owner_dev, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (link, _) = ctx.auth.issue_link("hst_b").await?;
    let (agent, _) = ctx
        .auth
        .issue_agent("agent:agt_a", "agt_a", "wks_a")
        .await?;
    let (_, manager_dev, manager) =
        account_client(&ctx, &url, "Manager", &[DaemonRead, AccessManage]).await?;
    let (_, viewer_dev, _viewer) = account_client(&ctx, &url, "Viewer", VIEWER).await?;

    let names = |list: &Value| -> Vec<String> {
        list.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let seen = names(&manager.call("token.list", Value::Null, None).await?);
    assert_eq!(seen, [manager_dev.clone(), viewer_dev.clone()]);
    let all = names(&owner.call("token.list", Value::Null, None).await?);
    for id in [
        &owner_dev.id,
        &link.id,
        &agent.id,
        &manager_dev,
        &viewer_dev,
    ] {
        assert!(all.contains(id), "the owner misses {id}");
    }

    for target in [
        owner_dev.id.as_str(),
        "laptop",
        link.id.as_str(),
        "link:hst_b",
        agent.id.as_str(),
        "agent:agt_a",
    ] {
        let err = manager
            .call("token.revoke", json!({"token": target}), None)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("a manager revoked {target}"))?;
        assert_eq!(err.code, code::NOT_FOUND, "{target}");
    }
    owner.call("access.status.get", json!({}), None).await?;
    let r = manager
        .call("token.revoke", json!({"token": viewer_dev}), None)
        .await?;
    assert_eq!(r["revoked"], 1);
    let r = owner
        .call("token.revoke", json!({"token": "link:hst_b"}), None)
        .await?;
    assert_eq!(r["revoked"], 1);
    Ok(())
}

fn square_png(side: u32) -> String {
    use base64::Engine;
    let mut b = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
    b.extend_from_slice(b"IHDR");
    b.extend_from_slice(&side.to_be_bytes());
    b.extend_from_slice(&side.to_be_bytes());
    b.extend_from_slice(&[8, 6, 0, 0, 0]);
    base64::engine::general_purpose::STANDARD.encode(b)
}

#[tokio::test]
async fn an_account_sets_its_own_avatar_and_needs_access_manage_for_another() -> anyhow::Result<()>
{
    let (_dir, ctx, url) = start_access().await?;
    let (me, _, viewer) = account_client(&ctx, &url, "Viewer", VIEWER).await?;
    let (other, _, _other) = account_client(&ctx, &url, "Other", VIEWER).await?;
    let upload = json!({"type": "upload", "data": square_png(16)});

    let set = viewer
        .call("access.account.avatar.set", json!({"source": upload}), None)
        .await?;
    assert_eq!(set["accountId"], me.as_str());
    let revision = set["avatarRevision"].clone();
    assert!(revision.as_str().is_some_and(|r| r.starts_with("custom:")));

    let got = viewer
        .call("access.account.avatar.get", json!({"accountId": me}), None)
        .await?;
    assert_eq!(got["avatarRevision"], revision);
    assert_eq!(got["avatar"]["mimeType"], "image/png");
    assert_eq!(got["avatar"]["data"], upload["data"]);
    let list = viewer.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(find(&list, &me)["avatarRevision"], revision);

    let err = forbidden(
        viewer
            .call(
                "access.account.avatar.set",
                json!({"accountId": other, "source": upload}),
                None,
            )
            .await,
    )?;
    assert_eq!(err.data, Some(json!({"permission": "access.manage"})));
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    owner
        .call(
            "access.account.avatar.set",
            json!({"accountId": other, "source": upload}),
            None,
        )
        .await?;

    let bad = viewer
        .call(
            "access.account.avatar.set",
            json!({"source": {"type": "upload", "data": "bm90IGFuIGltYWdl"}}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a non-image was stored"))?;
    assert_eq!(bad.code, code::BAD_REQUEST);
    let cleared = viewer
        .call(
            "access.account.avatar.set",
            json!({"source": {"type": "default"}}),
            None,
        )
        .await?;
    assert_eq!(cleared["avatarRevision"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn the_accounts_topic_sends_the_directory_after_each_change() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let mut ws = raw(&url, &owner_token).await?;
    ws.send(Message::Text(
        json!({"id": 3, "sub": "access.accounts", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    let first = loop {
        if let Some(snapshot) = next_msg(&mut ws).await?.snapshot {
            break snapshot;
        }
    };
    assert_eq!(account_ids(&first), ["owner"]);
    let owner = Client::connect(&url, &owner_token).await?;
    owner
        .call("access.account.update", json!({"label": "Mo"}), None)
        .await?;
    let change = loop {
        if let Some(delta) = next_msg(&mut ws).await?.delta {
            break delta;
        }
    };
    assert_eq!(find(&change, "owner")["label"], "Mo");
    Ok(())
}

// ---------------------------------------------------------------- invitations

/// A fresh client token in the standard format, as a redeeming client makes one.
fn new_token() -> String {
    format!("psk_{}", paseo_core::ids::secret(24))
}

/// A `new_account` invitation from `issuer`: the secret.
async fn invite(
    issuer: &Client,
    label: &str,
    permissions: &[paseo_core::Permission],
) -> paseo_core::ApiResult<String> {
    let r = issuer
        .call(
            "access.invitation.create",
            json!({"targetKind": "new_account", "targetLabel": label, "targetPermissions": permissions}),
            None,
        )
        .await?;
    Ok(r["token"].as_str().unwrap_or_default().to_string())
}

/// The TS hello rejection reason a refused redemption names.
fn refused_reason(r: anyhow::Result<Client>) -> anyhow::Result<String> {
    let err = r
        .err()
        .ok_or_else(|| anyhow::anyhow!("the redemption connected"))?;
    assert!(paseo_core::client::is_unauthorized(&err), "{err:#}");
    let text = err.to_string();
    let reason = text
        .trim_start_matches("unauthorized: ")
        .split(':')
        .next()
        .unwrap_or_default();
    Ok(reason.to_string())
}

#[tokio::test]
async fn a_viewer_invitation_redeems_once_into_a_new_account() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let secret = invite(&owner, "Guest", VIEWER).await?;
    assert!(secret.starts_with("paseo_inv_"));
    let pending = owner
        .call("access.invitation.list", json!({}), None)
        .await?;
    assert_eq!(pending["invitations"][0]["targetLabel"], "Guest");
    assert_eq!(
        pending["invitations"][0]["targetPermissions"],
        json!(["daemon.read", "workspace.read"])
    );

    let token = new_token();
    let guest = Client::redeem(&url, &secret, &token).await?;
    let status = guest.call("access.status.get", json!({}), None).await?;
    let account = status["currentAccount"]["id"].as_str().unwrap_or_default();
    assert_ne!(account, "owner");
    assert_eq!(status["currentAccount"]["label"], "Guest");
    assert_eq!(
        status["currentAccount"]["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    // The viewer cannot manage, so it cannot invite.
    forbidden(
        guest
            .call(
                "access.invitation.create",
                json!({"targetKind": "new_account", "targetLabel": "x", "targetPermissions": ["daemon.read"]}),
                None,
            )
            .await,
    )?;
    let pending = owner
        .call("access.invitation.list", json!({}), None)
        .await?;
    assert_eq!(pending["invitations"], json!([]));

    // A second redemption, with another token, is refused and creates nothing.
    assert_eq!(
        refused_reason(Client::redeem(&url, &secret, &new_token()).await)?,
        "invite_used"
    );
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list).len(), 2);

    // The redeemed token connects on its own, and a retried hello with the same pair
    // (a lost welcome) connects as it again.
    let again = Client::connect(&url, &token).await?;
    let status = again.call("access.status.get", json!({}), None).await?;
    assert_eq!(status["currentAccount"]["id"], account);
    let retried = Client::redeem(&url, &secret, &token).await?;
    let status = retried.call("access.status.get", json!({}), None).await?;
    assert_eq!(status["currentAccount"]["id"], account);
    Ok(())
}

/// A socket opened with `token` and one hello sent, with no reply read yet.
async fn send_hello(url: &str, token: &str, hello: Value) -> anyhow::Result<Ws> {
    let mut req = url.into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    ws.send(Message::Text(json!({ "hello": hello }).to_string().into()))
        .await?;
    Ok(ws)
}

/// The next text message, as raw JSON.
async fn next_json(ws: &mut Ws) -> anyhow::Result<Value> {
    Ok(serde_json::to_value(next_msg(ws).await?)?)
}

#[tokio::test]
async fn an_identify_hello_names_the_host_and_spends_nothing() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let secret = invite(&owner, "Guest", VIEWER).await?;
    let token = new_token();
    let redeem = json!({"protocol": PROTOCOL_VERSION, "invite": secret, "token": token});
    let mut identify = redeem.clone();
    identify["identify"] = json!(true);
    let identity = json!({"identity": {"host": ctx.host_id}});

    // Hanging up after the answer leaves the invitation pending and the token unknown.
    let mut ws = send_hello(&url, &token, identify.clone()).await?;
    assert_eq!(next_json(&mut ws).await?, identity);
    ws.close(None).await?;
    let pending = owner
        .call("access.invitation.list", json!({}), None)
        .await?;
    assert_eq!(pending["invitations"][0]["targetLabel"], "Guest");
    assert!(Client::connect(&url, &token).await.is_err());

    // The answer is the same for an unknown invitation and a known token, so it checks neither.
    let mut bogus = identify.clone();
    bogus["invite"] = json!("paseo_inv_unknown");
    let mut ws = send_hello(&url, &token, bogus).await?;
    assert_eq!(next_json(&mut ws).await?, identity);
    let mut ws = send_hello(&url, &owner_token, identify.clone()).await?;
    assert_eq!(next_json(&mut ws).await?, identity);

    // It admits nobody: only a hello may follow, and one identify per connection.
    let mut ws = send_hello(&url, &token, identify.clone()).await?;
    assert_eq!(next_json(&mut ws).await?, identity);
    ws.send(Message::Text(
        json!({"id": 1, "call": "access.status.get", "params": {}})
            .to_string()
            .into(),
    ))
    .await?;
    assert_eq!(next_json(&mut ws).await?["err"]["code"], code::BAD_REQUEST);
    let mut ws = send_hello(&url, &token, identify.clone()).await?;
    assert_eq!(next_json(&mut ws).await?, identity);
    ws.send(Message::Text(
        json!({ "hello": identify }).to_string().into(),
    ))
    .await?;
    assert_eq!(next_json(&mut ws).await?["err"]["code"], code::BAD_REQUEST);

    // A normal hello on the same connection redeems.
    let mut ws = send_hello(&url, &token, identify).await?;
    assert_eq!(next_json(&mut ws).await?, identity);
    ws.send(Message::Text(json!({ "hello": redeem }).to_string().into()))
        .await?;
    assert_eq!(next_json(&mut ws).await?["welcome"]["host"], ctx.host_id);
    Client::connect(&url, &token).await?;
    Ok(())
}

#[tokio::test]
async fn racing_redemptions_of_one_invitation_admit_one() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let secret = invite(&owner, "Guest", VIEWER).await?;
    let attempts = (0..8).map(|_| {
        let (url, secret) = (url.clone(), secret.clone());
        tokio::spawn(async move { Client::redeem(&url, &secret, &new_token()).await })
    });
    let results = futures::future::join_all(attempts).await;
    let mut admitted = 0;
    for r in results {
        match r? {
            Ok(_) => admitted += 1,
            Err(e) => assert!(format!("{e:#}").contains("invite_used"), "{e:#}"),
        }
    }
    assert_eq!(admitted, 1);
    // A secret the host never issued is another refusal.
    assert_eq!(
        refused_reason(Client::redeem(&url, "paseo_inv_unknown", &new_token()).await)?,
        "invalid_invite"
    );
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list).len(), 2);
    Ok(())
}

#[tokio::test]
async fn an_expired_or_revoked_invitation_is_refused() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let r = owner
        .call(
            "access.invitation.create",
            json!({"targetKind": "new_account", "targetLabel": "Late", "targetPermissions": VIEWER, "expiresInMs": 1}),
            None,
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let secret = r["token"].as_str().unwrap_or_default();
    assert_eq!(
        refused_reason(Client::redeem(&url, secret, &new_token()).await)?,
        "invite_expired"
    );

    for ttl in [0, 31 * 24 * 60 * 60 * 1000_i64] {
        let err = owner
            .call(
                "access.invitation.create",
                json!({"targetKind": "new_account", "targetLabel": "x", "targetPermissions": VIEWER, "expiresInMs": ttl}),
                None,
            )
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("ttl {ttl} accepted"))?;
        assert_eq!(err.code, code::BAD_REQUEST);
    }

    let secret = invite(&owner, "Revoked", VIEWER).await?;
    let pending = owner
        .call("access.invitation.list", json!({}), None)
        .await?;
    let id = pending["invitations"][0]["id"].clone();
    let r = owner
        .call(
            "access.invitation.revoke",
            json!({"invitationId": id}),
            None,
        )
        .await?;
    assert_eq!(r["revoked"], true);
    assert_eq!(
        refused_reason(Client::redeem(&url, &secret, &new_token()).await)?,
        "invite_used"
    );
    Ok(())
}

#[tokio::test]
async fn a_malformed_client_token_is_refused_and_leaves_the_invitation() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let secret = invite(&owner, "Guest", VIEWER).await?;
    let upper = new_token().to_uppercase().replacen("PSK_", "psk_", 1);
    let short = format!("psk_{}", paseo_core::ids::secret(16));
    for bad in [upper, short, "hunter2".to_string()] {
        // An off-format token never reaches redemption: it is an invalid token.
        assert!(
            Client::redeem(&url, &secret, &bad)
                .await
                .is_err_and(|e| paseo_core::client::is_unauthorized(&e)),
            "{bad}"
        );
    }
    // The client's token must be a fresh one: an existing token is not re-assigned.
    let (_, existing) = ctx.auth.issue_client("other").await?;
    ctx.auth.revoke("other").await?;
    assert_eq!(
        refused_reason(Client::redeem(&url, &secret, &existing).await)?,
        "invalid_credential"
    );
    // Nothing was consumed.
    Client::redeem(&url, &secret, &new_token()).await?;
    Ok(())
}

#[tokio::test]
async fn an_issuer_grants_only_what_it_holds_and_dies_with_its_authority() -> anyhow::Result<()> {
    use paseo_core::Permission::*;
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let manager_grants = &[DaemonRead, AccessManage, WorkspaceRead, WorkspaceWrite];
    let (manager_id, _, manager) = account_client(&ctx, &url, "Manager", manager_grants).await?;

    let err = forbidden(
        invite(&manager, "Admin", &[DaemonRead, DaemonManage])
            .await
            .map(Value::from),
    )?;
    assert_eq!(err.data, Some(json!({"permission": "daemon.manage"})));
    let err = manager
        .call(
            "access.invitation.create",
            json!({"targetKind": "existing_account", "targetAccountId": "owner"}),
            None,
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a manager invited to the owner account"))?;
    assert_eq!(err.code, code::FORBIDDEN);

    // Narrowing the issuer kills its pending invitation.
    let narrowed = invite(&manager, "Guest", VIEWER).await?;
    owner
        .call(
            "access.account.update",
            json!({"accountId": manager_id, "permissions": ["daemon.read", "workspace.read"]}),
            None,
        )
        .await?;
    assert_eq!(
        refused_reason(Client::redeem(&url, &narrowed, &new_token()).await)?,
        "invalid_invite"
    );

    // So does revoking it.
    let (other_id, _, other) = account_client(&ctx, &url, "Other", manager_grants).await?;
    let orphan = invite(&other, "Guest", VIEWER).await?;
    owner
        .call(
            "access.account.revoke",
            json!({"accountId": other_id}),
            None,
        )
        .await?;
    assert_eq!(
        refused_reason(Client::redeem(&url, &orphan, &new_token()).await)?,
        "invite_used"
    );

    // The owner invites another device onto its own account.
    let r = owner
        .call(
            "access.invitation.create",
            json!({"targetKind": "existing_account", "targetAccountId": "owner"}),
            None,
        )
        .await?;
    let phone = Client::redeem(&url, r["token"].as_str().unwrap_or_default(), &new_token()).await?;
    let status = phone.call("access.status.get", json!({}), None).await?;
    assert_eq!(status["currentAccount"]["id"], "owner");
    Ok(())
}

#[tokio::test]
async fn revoking_a_redeemed_account_cuts_its_session_and_refuses_reconnects() -> anyhow::Result<()>
{
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let operator = &[
        paseo_core::Permission::DaemonRead,
        paseo_core::Permission::WorkspaceRead,
        paseo_core::Permission::WorkspaceWrite,
    ];
    let secret = invite(&owner, "Operator", operator).await?;
    let token = new_token();
    let session = Client::redeem(&url, &secret, &token).await?;
    let status = session.call("access.status.get", json!({}), None).await?;
    let account = status["currentAccount"]["id"].clone();

    // Narrowing cuts the open session; it reconnects under the new grants.
    owner
        .call(
            "access.account.update",
            json!({"accountId": account, "permissions": ["daemon.read"]}),
            None,
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), session.closed()).await?;
    let session = Client::connect(&url, &token).await?;
    let status = session.call("access.status.get", json!({}), None).await?;
    assert_eq!(
        status["currentAccount"]["permissions"],
        json!(["daemon.read"])
    );

    owner
        .call("access.account.revoke", json!({"accountId": account}), None)
        .await?;
    tokio::time::timeout(Duration::from_secs(5), session.closed()).await?;
    assert_eq!(
        session.close_reason().map(|(code, _)| code),
        Some(paseo_core::server::CLOSE_TOKEN_REVOKED)
    );
    let err = Client::connect(&url, &token).await.err();
    let err = err.ok_or_else(|| anyhow::anyhow!("a revoked account reconnected"))?;
    assert!(paseo_core::client::is_unauthorized(&err), "{err:#}");
    // Nor does its old invitation pair bring it back.
    assert!(Client::redeem(&url, &secret, &token).await.is_err());
    Ok(())
}

/// Refuses every new account, as a cluster with an older member live does.
struct OlderMemberLive;

impl paseo_core::auth::AccountGate for OlderMemberLive {
    fn may_add_accounts(&self) -> Result<(), String> {
        Err("update hst_old first".into())
    }
}

#[tokio::test]
async fn a_redemption_the_cluster_gate_refuses_leaves_the_invitation_pending() -> anyhow::Result<()>
{
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let secret = invite(&owner, "Guest", VIEWER).await?;
    ctx.auth.gate_accounts(Arc::new(OlderMemberLive));
    assert_eq!(
        refused_reason(Client::redeem(&url, &secret, &new_token()).await)?,
        "update_required"
    );
    let pending = owner
        .call("access.invitation.list", json!({}), None)
        .await?;
    assert_eq!(pending["invitations"].as_array().map(Vec::len), Some(1));
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list), ["owner"]);
    Ok(())
}

// ---------------------------------------------------------------- Hub external accounts

const HUB: &[paseo_core::Permission] = &[
    paseo_core::Permission::AccessManage,
    paseo_core::Permission::DaemonRead,
    paseo_core::Permission::WorkspaceRead,
    paseo_core::Permission::HubExecute,
];

/// `access.account.upsert_external` from `by` for `subject` at the Hub.
async fn upsert(
    by: &Client,
    subject: &str,
    label: &str,
    extra: Value,
) -> paseo_core::ApiResult<Value> {
    let mut params = json!({"provider": "paseo-hub", "subject": subject, "label": label});
    if let (Some(p), Some(e)) = (params.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    let r = by
        .call("access.account.upsert_external", params, None)
        .await?;
    Ok(r["account"].clone())
}

/// The owner links the Hub as a service account holding `permissions` and
/// connects it: `(account id, client)`.
async fn hub_client(
    ctx: &Ctx,
    url: &str,
    owner: &Client,
    permissions: &[paseo_core::Permission],
) -> anyhow::Result<(String, Client)> {
    let hub = upsert(
        owner,
        "hub_org_1",
        "Paseo Hub",
        json!({"service": true, "permissions": permissions}),
    )
    .await?;
    assert_eq!(hub["service"], true);
    let id = hub["id"].as_str().unwrap_or_default().to_string();
    let (_, token) = ctx.auth.issue_client_for("hub", &id).await?;
    Ok((id, Client::connect(url, &token).await?))
}

/// TS `requireManagePermission`: the Hub creates linked accounts only with
/// `access.manage`, whatever else it holds.
#[tokio::test]
async fn a_hub_without_access_manage_cannot_link_accounts() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let executor = [
        paseo_core::Permission::HubExecute,
        paseo_core::Permission::DaemonRead,
        paseo_core::Permission::WorkspaceRead,
    ];
    let (_, hub) = hub_client(&ctx, &url, &owner, &executor).await?;
    let err = forbidden(
        upsert(
            &hub,
            "usr_ada",
            "Ada",
            json!({"permissions": ["workspace.read"]}),
        )
        .await,
    )?;
    assert_eq!(err.data, Some(json!({"permission": "access.manage"})));
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list).len(), 2, "only the owner and the Hub");
    Ok(())
}

/// TS `enforcePermissionCeiling`: a delegating principal grants only what it holds.
#[tokio::test]
async fn a_hub_links_accounts_only_within_its_own_grants() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (_, hub) = hub_client(&ctx, &url, &owner, HUB).await?;
    for permissions in [
        json!(["workspace.write"]),
        json!(["workspace.read", "daemon.manage"]),
    ] {
        let err =
            forbidden(upsert(&hub, "usr_ada", "Ada", json!({"permissions": permissions})).await)?;
        assert!(
            err.message.contains("only grant permissions you hold"),
            "{err:?}"
        );
    }
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list).len(), 2, "nothing was linked");
    // Nor may it widen an account it linked earlier.
    let ada = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"permissions": ["workspace.read"]}),
    )
    .await?;
    forbidden(
        upsert(
            &hub,
            "usr_ada",
            "Ada",
            json!({"permissions": ["daemon.manage"]}),
        )
        .await,
    )?;
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(
        find(&list, ada["id"].as_str().unwrap_or_default())["permissions"],
        json!(["workspace.read"])
    );
    // Empty or unknown permissions are refused as TS's schema refuses them.
    let err = upsert(&hub, "usr_bob", "Bob", json!({"permissions": []}))
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("linked with no permissions"))?;
    assert_eq!(err.code, code::BAD_REQUEST);
    Ok(())
}

/// TS `upsertExternalAccount`: one account per `(provider, subject)`; a repeat
/// updates it in place, and a revoked one comes back only on request.
#[tokio::test]
async fn upserting_is_idempotent_on_the_external_subject() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (_, hub) = hub_client(&ctx, &url, &owner, HUB).await?;

    let created = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"permissions": ["workspace.read"], "metadata": {"team": "core"}}),
    )
    .await?;
    let id = created["id"].as_str().unwrap_or_default().to_string();
    assert!(id.starts_with("acc_"), "{created}");
    assert_eq!(created["service"], false);
    assert_eq!(created["permissions"], json!(["workspace.read"]));
    assert_eq!(created["metadata"], json!({"team": "core"}));

    // The same subject, trimmed, is the same account: label, grants and
    // metadata update in place.
    let (_, token) = ctx.auth.issue_client_for("ada", &id).await?;
    let ada = Client::connect(&url, &token).await?;
    let again = upsert(
        &hub,
        "  usr_ada ",
        "Ada Lovelace",
        json!({"permissions": ["daemon.read", "workspace.read"], "metadata": {"team": null, "unix": "ada"}}),
    )
    .await?;
    assert_eq!(again["id"], id.as_str());
    assert_eq!(again["label"], "Ada Lovelace");
    assert_eq!(
        again["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    assert_eq!(again["metadata"], json!({"unix": "ada"}));
    // A change of grants reconnects her open session under the new ones, as
    // `access.account.update` does on RS.
    tokio::time::timeout(Duration::from_secs(5), ada.closed()).await?;
    let ada = Client::connect(&url, &token).await?;
    let same = upsert(
        &hub,
        "usr_ada",
        "Ada Lovelace",
        json!({"permissions": ["workspace.read", "daemon.read"]}),
    )
    .await?;
    assert_eq!(same["id"], id.as_str());
    assert!(
        tokio::time::timeout(Duration::from_millis(300), ada.closed())
            .await
            .is_err(),
        "an unchanged upsert cut the session"
    );

    // Another provider's subject is another account.
    let other = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"provider": "okta", "permissions": ["workspace.read"]}),
    )
    .await?;
    assert_ne!(other["id"], id.as_str());
    let list = owner.call("access.accounts.list", json!({}), None).await?;
    assert_eq!(account_ids(&list).len(), 4, "owner, Hub, Ada and Okta Ada");

    // Revoked: refused unless the caller asks to reactivate.
    owner
        .call("access.account.revoke", json!({"accountId": id}), None)
        .await?;
    let err = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"permissions": ["workspace.read"]}),
    )
    .await
    .err()
    .ok_or_else(|| anyhow::anyhow!("a revoked account came back"))?;
    assert_eq!(err.code, code::FAILED_PRECONDITION);
    let back = upsert(
        &hub,
        "usr_ada",
        "Ada Back",
        json!({"permissions": ["workspace.read"], "allowReactivate": true}),
    )
    .await?;
    assert_eq!(back["label"], "Ada Back");
    assert_eq!(back["metadata"], json!({"unix": "ada"}));
    // Revocation is final on RS (a cluster tombstone): the subject moves to a
    // new account, and the revoked token stays dead.
    assert_ne!(back["id"], id.as_str());
    assert!(Client::connect(&url, &token).await.is_err());
    let again = upsert(
        &hub,
        "usr_ada",
        "Ada Back",
        json!({"permissions": ["workspace.read"]}),
    )
    .await?;
    assert_eq!(again["id"], back["id"]);
    Ok(())
}

/// TS `revokeAccount` revokes one principal. Revoking the Hub cuts the Hub's
/// sessions and kills the invitations it issued; the accounts it linked are
/// their own principals and stay until the Hub or a manager revokes them.
#[tokio::test]
async fn revoking_the_hub_cuts_its_sessions_and_leaves_linked_accounts() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (hub_id, hub) = hub_client(&ctx, &url, &owner, HUB).await?;
    let ada = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"permissions": ["workspace.read", "daemon.read"]}),
    )
    .await?;
    let ada_id = ada["id"].as_str().unwrap_or_default().to_string();
    let (_, ada_token) = ctx.auth.issue_client_for("ada", &ada_id).await?;
    let ada = Client::connect(&url, &ada_token).await?;
    let pending = hub
        .call(
            "access.invitation.create",
            json!({"targetKind": "existing_account", "targetAccountId": ada_id}),
            None,
        )
        .await?;
    let secret = pending["token"].as_str().unwrap_or_default().to_string();

    owner
        .call("access.account.revoke", json!({"accountId": hub_id}), None)
        .await?;
    tokio::time::timeout(Duration::from_secs(5), hub.closed()).await?;
    assert_eq!(
        hub.close_reason().map(|(code, _)| code),
        Some(paseo_core::server::CLOSE_TOKEN_REVOKED)
    );
    assert_eq!(
        refused_reason(Client::redeem(&url, &secret, &new_token()).await)?,
        "invite_used"
    );
    let status = ada.call("access.status.get", json!({}), None).await?;
    assert_eq!(status["currentAccount"]["id"], ada_id.as_str());

    // A Hub with access.manage revokes the accounts it linked, which cuts them.
    let (_, hub) = {
        let next = upsert(
            &owner,
            "hub_org_2",
            "Hub 2",
            json!({"service": true, "permissions": HUB}),
        )
        .await?;
        let id = next["id"].as_str().unwrap_or_default().to_string();
        let (_, token) = ctx.auth.issue_client_for("hub2", &id).await?;
        (id, Client::connect(&url, &token).await?)
    };
    hub.call("access.account.revoke", json!({"accountId": ada_id}), None)
        .await?;
    tokio::time::timeout(Duration::from_secs(5), ada.closed()).await?;
    Ok(())
}

/// TS `AccessSession.promptAuthor` skips service accounts: a prompt the Hub
/// sends records no account, a person's prompt records theirs.
#[tokio::test]
async fn a_service_account_is_not_a_prompt_author() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access_with(|reg| {
        reg.method(
            "test.origin",
            paseo_core::MethodOpts::client("the call's origin")
                .permission(paseo_core::Permission::DaemonRead),
            |_req, _: paseo_core::Empty| async move {
                paseo_core::ApiResult::<Value>::Ok(json!(paseo_core::origin::current()))
            },
        );
    })
    .await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (_, hub) = hub_client(&ctx, &url, &owner, HUB).await?;
    let origin = hub.call("test.origin", json!({}), None).await?;
    assert_eq!(origin["kind"], "device");
    assert!(origin.get("account_id").is_none(), "{origin}");
    let ada = upsert(
        &hub,
        "usr_ada",
        "Ada",
        json!({"permissions": ["daemon.read"]}),
    )
    .await?;
    let ada_id = ada["id"].as_str().unwrap_or_default().to_string();
    let (_, token) = ctx.auth.issue_client_for("ada", &ada_id).await?;
    let ada = Client::connect(&url, &token).await?;
    let origin = ada.call("test.origin", json!({}), None).await?;
    assert_eq!(origin["account_id"], ada_id.as_str());
    Ok(())
}

/// TS `access.policy.set`: `access.manage`, and no change may turn access
/// control off. RS always requires a token, as a TS daemon with
/// `PASEO_PASSWORD` set does, and its relay latch is always on.
#[tokio::test]
async fn the_access_policy_needs_access_manage_and_stays_protected() -> anyhow::Result<()> {
    let (_dir, ctx, url) = start_access().await?;
    let (_, owner_token) = ctx.auth.issue_client("laptop").await?;
    let owner = Client::connect(&url, &owner_token).await?;
    let (_, _, viewer) = account_client(&ctx, &url, "Viewer", VIEWER).await?;
    let err = forbidden(
        viewer
            .call("access.policy.set", json!({"mode": "protected"}), None)
            .await,
    )?;
    assert_eq!(err.data, Some(json!({"permission": "access.manage"})));

    let (_, hub) = hub_client(&ctx, &url, &owner, HUB).await?;
    let status = owner.call("access.status.get", json!({}), None).await?;
    for set in [
        json!({"mode": "protected"}),
        json!({"relayRequiresAuth": true}),
        json!({}),
    ] {
        let r = hub.call("access.policy.set", set, None).await?;
        assert_eq!(
            r,
            json!({
                "policy": status["policy"],
                "enrolledCredentialId": null,
                "disconnectedSessionCount": 0,
            })
        );
    }
    for by in [&hub, &owner] {
        for set in [json!({"mode": "open"}), json!({"relayRequiresAuth": false})] {
            let err = by
                .call("access.policy.set", set.clone(), None)
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("{set} was applied"))?;
            assert_eq!(err.code, code::BAD_REQUEST, "{set}");
        }
    }
    let err = owner
        .call("access.policy.set", json!({"mode": "closed"}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("an unknown mode was applied"))?;
    assert_eq!(err.code, code::BAD_REQUEST);
    Ok(())
}

struct ScopeSession {
    ctx: Ctx,
    caller: Caller,
    id: String,
    _guard: paseo_core::clients::ConnectionGuard,
}

impl ScopeSession {
    fn new(ctx: &Ctx, caller: Caller) -> anyhow::Result<Self> {
        use paseo_core::clients::{ClientRegistry, Identity};
        let registry = ctx
            .services
            .get::<ClientRegistry>()
            .ok_or_else(|| anyhow::anyhow!("missing registry"))?;
        let id = registry.allocate();
        let guard = registry.register_as(
            id,
            Identity {
                principal: caller.name(),
                account_id: caller.account_id(),
                credential_id: None,
            },
            &Hello::default(),
            "local socket",
        );
        Ok(Self {
            ctx: ctx.for_connection(&guard),
            caller,
            id: id.to_string(),
            _guard: guard,
        })
    }

    async fn call(&self, method: &str, params: Value) -> paseo_core::ApiResult<Value> {
        self.ctx.call(&self.caller, None, method, params).await
    }
}

fn scope_context() -> anyhow::Result<Ctx> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_core::access::register(&mut reg);
    ctx.services
        .put(Arc::new(paseo_core::clients::ClientRegistry::default()));
    reg.method(
        "workspace.get",
        paseo_core::MethodOpts::client("test workspace")
            .permission(paseo_core::Permission::WorkspaceRead),
        |_req, p: Value| async move { Ok(p) },
    );
    reg.method(
        "agent.get",
        paseo_core::MethodOpts::client("test agent")
            .permission(paseo_core::Permission::WorkspaceRead),
        |_req, p: Value| async move { Ok(json!({"workspace_id":p["id"]})) },
    );
    reg.method(
        "agent.prompt",
        paseo_core::MethodOpts::client("test prompt")
            .permission(paseo_core::Permission::WorkspaceWrite),
        |_req, p: Value| async move { Ok(p) },
    );
    reg.method(
        "agent.list",
        paseo_core::MethodOpts::client("test agent list")
            .permission(paseo_core::Permission::WorkspaceRead),
        |_req, _: Value| async move { Ok(json!([{"workspace_id":"w1"},{"workspace_id":"w2"}])) },
    );
    reg.method(
        "usage.list",
        paseo_core::MethodOpts::client("test usage").permission(paseo_core::Permission::DaemonRead),
        |_req, p: Value| async move { Ok(p) },
    );
    ctx.install_registry(reg);
    Ok(ctx)
}

#[tokio::test]
async fn session_scope_narrows_only_this_connection_and_cannot_widen() -> anyhow::Result<()> {
    let ctx = scope_context()?;
    let owner = ScopeSession::new(&ctx, Caller::client("owner"))?;
    let other = ScopeSession::new(&ctx, owner.caller.clone())?;
    let id = &owner.id;
    let set = |scope: Value| json!({"sessionId":id,"scope":scope});
    let get = json!({"id":"w2"});
    owner.call("workspace.get", get.clone()).await?;
    let result = owner
        .call(
            "access.session.set_scope",
            set(json!({"workspaceIds":["w1","w1"]})),
        )
        .await?;
    assert_eq!(
        result,
        json!({"updated":true,"sessionId":id,"scope":{"workspaceIds":["w1"]}})
    );
    forbidden(owner.call("workspace.get", get.clone()).await)?;
    owner.call("workspace.get", json!({"id":"w1"})).await?;
    other.call("workspace.get", get).await?;
    for scope in [Value::Null, json!({}), json!({"workspaceIds":["w1","w2"]})] {
        forbidden(owner.call("access.session.set_scope", set(scope)).await)?;
    }
    owner
        .call("access.session.set_scope", set(json!({"workspaceIds":[]})))
        .await?;
    forbidden(owner.call("workspace.get", json!({"id":"w1"})).await)?;
    owner.call("access.status.get", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn session_scope_uses_eviction_authority() -> anyhow::Result<()> {
    use paseo_core::Permission::*;
    let ctx = scope_context()?;
    let owner = ScopeSession::new(&ctx, Caller::client("owner"))?;
    let account = |account_id: String, permissions: &[paseo_core::Permission]| {
        ScopeSession::new(
            &ctx,
            Caller::Client {
                name: account_id.clone(),
                account_id,
                grants: Some(grants(permissions)),
            },
        )
    };
    let perms = &[DaemonRead, AccessManage];
    let manager = account(
        ctx.auth.create_account("Manager", grants(perms)).await?,
        perms,
    )?;
    let viewer = account(
        ctx.auth.create_account("Viewer", grants(VIEWER)).await?,
        VIEWER,
    )?;
    let method = "access.session.set_scope";
    let set = |c: &ScopeSession| json!({"sessionId":c.id,"scope":{"projectIds":[]}});
    forbidden(viewer.call(method, set(&viewer)).await)?;
    forbidden(manager.call(method, set(&owner)).await)?;
    assert_eq!(manager.call(method, set(&viewer)).await?["updated"], true);
    forbidden(viewer.call("workspace.get", json!({"id":"w1"})).await)?;
    assert_eq!(owner.call(method, set(&manager)).await?["updated"], true);
    assert_eq!(
        owner
            .call(method, json!({"sessionId":"gone","scope":null}))
            .await?["updated"],
        false
    );
    Ok(())
}

#[tokio::test]
async fn session_scope_checks_agent_workspace_before_dispatch_and_filters_lists()
-> anyhow::Result<()> {
    let ctx = scope_context()?;
    let owner = ScopeSession::new(&ctx, Caller::client("owner"))?;
    owner
        .call(
            "access.session.set_scope",
            json!({"sessionId":owner.id,"scope":{"workspaceIds":["w1"]}}),
        )
        .await?;
    for name in ["agent.get", "agent.prompt"] {
        owner.call(name, json!({"id":"w1"})).await?;
        forbidden(
            owner
                .call(name, json!({"id":"w2","workspace_id":"w1"}))
                .await,
        )?;
    }
    // An agent's usage is as private as the agent; the host's own reports are not scoped.
    for params in [
        json!({}),
        json!({"agent_id":null}),
        json!({"agent_id":"w1"}),
    ] {
        owner.call("usage.list", params).await?;
    }
    forbidden(owner.call("usage.list", json!({"agent_id":"w2"})).await)?;
    assert_eq!(
        owner.call("agent.list", json!({})).await?,
        json!([{"workspace_id":"w1"}])
    );
    Ok(())
}

#[tokio::test]
async fn session_scope_requires_explicit_nullable_scope_and_checks_prefix_boundaries()
-> anyhow::Result<()> {
    let ctx = scope_context()?;
    let owner = ScopeSession::new(&ctx, Caller::client("owner"))?;
    let method = "access.session.set_scope";
    for params in [
        json!({"sessionId":owner.id}),
        json!({"sessionId":owner.id,"scope":{"projectIds":null}}),
        json!({"sessionId":owner.id,"scope":{"pathPrefixes":[""]}}),
    ] {
        assert!(matches!(owner.call(method,params).await,Err(e) if e.code==code::BAD_REQUEST));
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?;
    let set = |part: &str| json!({"sessionId":owner.id,"scope":{"pathPrefixes":[path.join(part)],"projectIds":["prj"]}});
    owner.call(method, set("repo")).await?;
    forbidden(owner.call(method, set("repo-other")).await)?;
    owner.call(method, set("repo/src")).await?;
    forbidden(owner.call(method, set("repo")).await)?;
    Ok(())
}
