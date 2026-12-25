//! Drives the extras methods on a real Ctx against mock Groq and ntfy servers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::types::AttentionKind;
use paseo_core::{Caller, Ctx, MethodOpts, Subscription};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
struct Hit {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

type Hits = Arc<Mutex<Vec<Hit>>>;

/// One mock for every upstream: answers by path and records each request.
async fn mock() -> anyhow::Result<(String, Hits)> {
    let hits: Hits = Arc::default();
    let h = hits.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let h = h.clone();
        async move {
            let path = uri.path().to_string();
            paseo_core::lock(&h).push(Hit { path: path.clone(), headers, body });
            if path.ends_with("/audio/transcriptions") {
                json!({"text": " hello world "}).to_string()
            } else if path.ends_with("/chat/completions") {
                json!({"choices": [{"message": {"role": "assistant", "content": "```json\n{\"name\":\"fix-login\"}\n```"}}]})
                    .to_string()
            } else {
                "{}".to_string()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{addr}"), hits))
}

fn hits_of(h: &Hits) -> Vec<Hit> {
    paseo_core::lock(h).clone()
}

/// Polls until `done` holds for the requests so far (5s budget).
async fn wait_until(h: &Hits, done: impl Fn(&[Hit]) -> bool) -> anyhow::Result<Vec<Hit>> {
    for _ in 0..100 {
        let v = hits_of(h);
        if done(&v) {
            return Ok(v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("condition not met; requests: {:?}", hits_of(h))
}

async fn wait_hits(h: &Hits, n: usize) -> anyhow::Result<Vec<Hit>> {
    wait_until(h, |v| v.len() >= n).await
}

/// Waits for the post of a sentinel emitted after the events under test,
/// and for `n` posts in all. The notifier filters events in order, so by then
/// every earlier event was already dropped or posted.
async fn wait_sentinel(h: &Hits, n: usize) -> anyhow::Result<Vec<Hit>> {
    wait_until(h, |v| {
        v.len() >= n
            && v.iter().any(|x| {
                click_of(x)
                    .is_some_and(|c| c.ends_with("/agt_s") || c.ends_with("terminal%3Atrm_s"))
            })
    })
    .await
}

fn click_of(h: &Hit) -> Option<&str> {
    h.headers.get("click").and_then(|v| v.to_str().ok())
}

/// The post whose `Click` link opens `agent_id`.
fn find_agent<'a>(hits: &'a [Hit], agent_id: &str) -> anyhow::Result<&'a Hit> {
    let suffix = format!("/agent/{agent_id}");
    hits.iter()
        .find(|h| click_of(h).is_some_and(|c| c.ends_with(&suffix)))
        .ok_or_else(|| anyhow::anyhow!("no post for {agent_id}"))
}

/// What the agents crate does when a turn ends: the event, then the
/// attention item the push waits for.
async fn emit_finished(ctx: &Ctx, agent_id: &str, title: &str) -> anyhow::Result<()> {
    paseo_core::agent_api::record(
        ctx,
        agent_id,
        "agent.finished",
        json!({"agent_id": agent_id, "workspace_id": "wks_1", "title": title}),
    )
    .await;
    paseo_core::attention::raise(ctx, AttentionKind::AgentFinished, agent_id, "wks_1", title)
        .await?;
    Ok(())
}

/// What the agents crate does when an adapter asks for permission: the
/// attention item, then the event. `title` is the tool call.
async fn emit_permission(ctx: &Ctx, agent_id: &str, title: &str) -> anyhow::Result<()> {
    paseo_core::attention::raise(
        ctx,
        AttentionKind::PermissionPending,
        agent_id,
        "wks_1",
        title,
    )
    .await?;
    paseo_core::agent_api::record(
        ctx,
        agent_id,
        "agent.permission",
        json!({"agent_id": agent_id, "workspace_id": "wks_1", "title": title}),
    )
    .await;
    Ok(())
}

/// A daemon with extras installed; `extra` registers test-only methods/topics.
async fn daemon(
    toml: &str,
    extra: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
    paseo_core::secrets::use_sqlite(&ctx);
    let mut reg = ctx.new_registry();
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx, &mut reg).await?;
    assert!(
        reg.scalar_results().is_empty(),
        "{:?}",
        reg.scalar_results()
    );
    extra(&mut reg);
    ctx.install_registry(reg);
    paseo_extras::start(&ctx).await?;
    Ok((dir, ctx))
}

const NO_KEYS: &str = "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n";

#[tokio::test]
async fn dictation_over_websocket() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!(
        "[dictation]\nurl = \"{url}/openai/v1/audio/transcriptions\"\napi_key = \"gsk_test\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Client::connect(&format!("ws://{addr}/ws"), &token).await?;
    assert!(client.welcome.capabilities.iter().any(|c| c == "dictation"));

    let s = client
        .call("dictation.start", json!({"mime": "audio/ogg"}), None)
        .await?;
    let channel = s["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    client
        .upload(channel, Bytes::from_static(b"OggS-first-"), false)
        .await?;
    client
        .upload(channel, Bytes::from_static(b"second"), false)
        .await?;
    client.upload(channel, Bytes::new(), true).await?;
    let r = client
        .call("dictation.finish", json!({"session": s["session"]}), None)
        .await?;
    assert_eq!(r, json!({"text": "hello world"}));

    let hit = hits_of(&hits)
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no transcription request"))?;
    assert_eq!(hit.path, "/openai/v1/audio/transcriptions");
    assert_eq!(
        hit.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer gsk_test")
    );
    let body = String::from_utf8_lossy(&hit.body);
    assert!(body.contains("filename=\"audio.ogg\""), "{body}");
    assert!(body.contains("OggS-first-second"));
    assert!(body.contains("whisper-large-v3-turbo"));
    assert!(body.contains("name=\"response_format\"\r\n\r\njson"));

    // Cancel drops the session.
    let s = client.call("dictation.start", Value::Null, None).await?;
    client
        .call("dictation.cancel", json!({"session": s["session"]}), None)
        .await?;
    let err = client
        .call("dictation.finish", json!({"session": s["session"]}), None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("not_found".into()));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn dictation_without_key_or_connection() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |_| {}).await?;
    assert!(!ctx.registry().capabilities.iter().any(|c| c == "dictation"));
    let err = ctx
        .call_local(client(), "dictation.start", Value::Null, None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("bad_request".into()));
    // No key and no cluster: the forwarded path reports unavailable.
    let err = ctx
        .call_local(
            Caller::Internal,
            "dictation.transcribe",
            json!({"audio_base64": "AAAA"}),
            None,
            None,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    Ok(())
}

#[tokio::test]
async fn dictation_preview_keeps_the_upload_open_and_final_uses_the_whole_clip()
-> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg =
        format!("[dictation]\nurl = \"{url}/audio/transcriptions\"\napi_key = \"gsk_test\"\n");
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let url = format!("ws://{addr}/ws");
    let client = Client::connect(&url, &token).await?;
    let other = Client::connect(&url, &token).await?;
    let started = client
        .call(
            "dictation.start",
            json!({"mime": "audio/pcm;rate=16000;bits=16", "preview": true}),
            None,
        )
        .await?;
    assert_eq!(started["preview"], true);
    let channel = serde_json::from_value(started["channel"].clone())?;
    let params = json!({"session": started["session"]});

    let idle = client
        .call("dictation.preview", params.clone(), None)
        .await?;
    assert_eq!(idle, json!({"text": null}));
    let err = other
        .call("dictation.preview", params.clone(), None)
        .await
        .expect_err("preview from another client");
    assert_eq!(err.code, "not_found");
    assert!(hits_of(&hits).is_empty());

    client
        .upload(channel, Bytes::from(vec![42; 2 * 32_000]), false)
        .await?;
    let preview = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let preview = client
                .call("dictation.preview", params.clone(), None)
                .await?;
            if !preview["text"].is_null() {
                break Ok::<_, paseo_core::ApiError>(preview);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!(preview, json!({"text": "hello world"}));
    let throttled = client
        .call("dictation.preview", params.clone(), None)
        .await?;
    assert_eq!(throttled, json!({"text": null}));
    assert_eq!(hits_of(&hits).len(), 1);

    let tail = b"audio uploaded after the preview";
    client
        .upload(channel, Bytes::from_static(tail), true)
        .await?;
    let final_text = client
        .call("dictation.finish", params.clone(), None)
        .await?;
    assert_eq!(final_text, json!({"text": "hello world"}));
    let hits = hits_of(&hits);
    assert_eq!(hits.len(), 2);
    assert!(!hits[0].body.windows(tail.len()).any(|bytes| bytes == tail));
    assert!(hits[1].body.windows(tail.len()).any(|bytes| bytes == tail));
    assert_eq!(
        client
            .call("dictation.preview", params, None)
            .await
            .expect_err("preview after finish")
            .code,
        "not_found"
    );
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn llm_generate_json() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!(
        "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\nurl = \"{url}/openai/v1/chat/completions\"\napi_key = \"gsk_llm\"\n"
    );
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    assert!(
        ctx.services
            .get::<dyn paseo_core::services::LlmService>()
            .is_some()
    );
    let schema =
        json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]});
    let params =
        json!({"instructions": "Name the branch", "input": "fix the login bug", "schema": schema});
    let out = ctx
        .call_local(Caller::Internal, "llm.generate", params.clone(), None, None)
        .await?;
    assert_eq!(out, json!({"name": "fix-login"}));

    let hit = hits_of(&hits)
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no chat request"))?;
    let req: Value = serde_json::from_slice(&hit.body)?;
    assert_eq!(req["model"], "openai/gpt-oss-20b");
    assert_eq!(req["response_format"]["type"], "json_schema");
    assert_eq!(req["response_format"]["json_schema"]["schema"], schema);
    assert_eq!(req["messages"][1]["content"], "fix the login bug");

    // Internal only.
    let err = ctx
        .call_local(client(), "llm.generate", params, None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// `[llm] base_url`: any OpenAI-compatible server (V3 W7). It needs no key, and
/// a stored Groq key is never sent to it.
#[tokio::test]
async fn llm_base_url_is_any_openai_compatible_server() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!(
        "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\nbase_url = \"{url}/v1/\"\nmodel = \"llama3.2\"\n"
    );
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    assert!(ctx.registry().capabilities.iter().any(|c| c == "llm"));
    ctx.call_local(
        client(),
        "groq.key.set",
        json!({"key": "gsk_GROQ_ONLY"}),
        None,
        None,
    )
    .await?;
    let schema = json!({"type": "object", "properties": {"name": {"type": "string"}}});
    let out = ctx
        .generate_json(None, "Name the branch", "fix the login bug", schema)
        .await?;
    assert_eq!(out, json!({"name": "fix-login"}));
    let hit = hits_of(&hits)
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no chat request"))?;
    assert_eq!(hit.path, "/v1/chat/completions");
    assert!(
        hit.headers.get("authorization").is_none(),
        "{:?}",
        hit.headers
    );
    let req: Value = serde_json::from_slice(&hit.body)?;
    assert_eq!(req["model"], "llama3.2");

    // With its own key, that key goes on the wire.
    let cfg = format!(
        "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\nbase_url = \"{url}/v1\"\nmodel = \"m\"\napi_key = \"sk_own\"\n"
    );
    let (_dir2, ctx) = daemon(&cfg, |_| {}).await?;
    let params = json!({"instructions": "x", "input": "y", "schema": {}});
    ctx.call_local(Caller::Internal, "llm.generate", params, None, None)
        .await?;
    let hit = hits_of(&hits)
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no chat request"))?;
    assert_eq!(
        hit.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer sk_own")
    );

    // A base_url without a model fails init.
    let cfg = format!("[llm]\nbase_url = \"{url}/v1\"\n");
    assert!(daemon(&cfg, |_| {}).await.is_err());
    Ok(())
}

#[tokio::test]
async fn llm_absent_without_key() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |_| {}).await?;
    assert!(!ctx.registry().capabilities.iter().any(|c| c == "llm"));
    // The service forwards to a cluster host with a key; with no cluster there is none.
    let svc = ctx
        .services
        .get::<dyn paseo_core::services::LlmService>()
        .ok_or_else(|| anyhow::anyhow!("no LlmService"))?;
    let err = svc.generate_json("x", "y", json!({})).await.err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    // The method never forwards.
    let params = json!({"instructions": "x", "input": "y", "schema": {}});
    let err = ctx
        .call_local(Caller::Internal, "llm.generate", params, None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    Ok(())
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WatchParams {
    id: String,
}

fn client() -> Caller {
    Caller::client("t")
}

#[tokio::test]
async fn schedules_and_heartbeats_dispatch_and_record_runs() -> anyhow::Result<()> {
    let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
        reg.method("agent.wait", MethodOpts::agent("Wait for agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
        reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), |_, _: Value| async move {
            Ok(turn_page(Some("prm_1"), true))
        });
        reg.method("agent.queue_prompt", MethodOpts::internal("Queue test prompt"), move |_, mut p: Value| {
            let sent = sent.clone();
            async move {
                // The origin the user message would record.
                p["origin"] = json!(paseo_core::origin::current());
                sent.send(p).map_err(paseo_core::internal)?;
                Ok(json!({"prompt": "prm_1"}))
            }
        });
    }).await?;
    let call = |caller, method, params| {
        let ctx = ctx.clone();
        async move { ctx.call_local(caller, method, params, None, None).await }
    };

    let schedule = call(
        client(),
        "schedule.create",
        json!({
            "name": "Review", "prompt": "Check the queue",
            "cadence": {"type": "every", "every_ms": 1000},
            "target": {"kind": "agent", "agent_id": "agt_1"}, "max_runs": 1
        }),
    )
    .await?;
    assert_eq!(schedule["runs"], 0);
    let owner = |agent_id: &str| Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: agent_id.into(),
        workspace_id: "wks_1".into(),
        name: agent_id.into(),
        account_id: None,
        grants: None,
    };
    let heartbeat = call(
        owner("agt_1"),
        "heartbeat.create",
        json!({"name": "Check in", "prompt": "Send your status", "every_ms": 1000}),
    )
    .await?;
    let err = call(
        owner("agt_2"),
        "heartbeat.delete",
        json!({"id": heartbeat["id"]}),
    )
    .await
    .expect_err("other agents cannot delete this heartbeat");
    assert_eq!(err.code, "not_found");

    let first = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
        .await?
        .expect("a prompt arrives");
    let second = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
        .await?
        .expect("a prompt arrives");
    let mut senders = [first["sender"].as_str(), second["sender"].as_str()];
    senders.sort();
    assert_eq!(
        senders,
        [Some("heartbeat:Check in"), Some("schedule:Review")]
    );
    assert_eq!(first["id"], "agt_1");
    assert_eq!(second["id"], "agt_1");
    // Each firing records its schedule (a heartbeat is one) as the message's origin.
    let mut origins = [&first["origin"], &second["origin"]].map(|o| o["source_id"].clone());
    origins.sort_by_key(|o| o.to_string());
    let mut ids = [&heartbeat["id"], &schedule["id"]].map(Clone::clone);
    ids.sort_by_key(|o| o.to_string());
    assert_eq!(origins, ids);
    assert!(
        [&first, &second]
            .iter()
            .all(|p| p["origin"]["kind"] == "schedule")
    );
    call(
        owner("agt_1"),
        "heartbeat.delete",
        json!({"id": heartbeat["id"]}),
    )
    .await?;
    let mut runs = Value::Null;
    for _ in 0..100 {
        runs = call(client(), "schedule.logs", json!({"id": schedule["id"]})).await?;
        if runs["runs"][0]["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runs["runs"][0]["status"], "succeeded");
    assert_eq!(runs["runs"][0]["detail"], "prm_1");
    let schedules = call(client(), "schedule.list", json!({})).await?["schedules"].take();
    assert_eq!(schedules.as_array().map(Vec::len), Some(1));
    assert_eq!(schedules[0]["runs"], 1);
    assert_eq!(schedules[0]["next_at"], Value::Null);
    // A completed schedule cannot be paused or resumed, as on TS.
    for paused in [true, false] {
        let err = call(
            client(),
            "schedule.pause",
            json!({"id": schedule["id"], "paused": paused}),
        )
        .await
        .expect_err("completed");
        assert_eq!(err.code, "conflict");
        assert_eq!(err.message, "schedule is already completed");
    }
    ctx.cancel.cancel();
    Ok(())
}

/// As TS's background work summary `heartbeatCount`: the `heartbeats` topic counts each agent's
/// active schedules that prompt it (heartbeats and agent-target schedules). A paused, deleted or
/// completed one leaves the count, and a workspace-target schedule never adds to it.
#[tokio::test]
async fn heartbeats_topic_counts_each_agents_active_heartbeats() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let call = |caller, method, params| {
        let ctx = ctx.clone();
        async move { ctx.call_local(caller, method, params, None, None).await }
    };
    let owner = |agent_id: &str| Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: agent_id.into(),
        workspace_id: "wks_1".into(),
        name: agent_id.into(),
        account_id: None,
        grants: None,
    };
    let hourly = json!({"type": "every", "every_ms": 3_600_000});
    call(
        client(),
        "schedule.create",
        json!({"name": "Before", "prompt": "p", "cadence": hourly, "target": {"kind": "agent", "agent_id": "agt_2"}}),
    )
    .await?;

    let mut sub = ctx
        .subscribe_local(client(), "heartbeats", json!({}), None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([{"id": "agt_2", "count": 1}])));
    let mut next = async || -> anyhow::Result<Value> {
        match tokio::time::timeout(Duration::from_secs(5), sub.events.next()).await? {
            Some(paseo_core::SubEvent::Delta { delta, .. }) => Ok(delta),
            _ => anyhow::bail!("expected a delta"),
        }
    };

    let heartbeat = call(
        owner("agt_1"),
        "heartbeat.create",
        json!({"name": "Check in", "prompt": "Send your status", "every_ms": 3_600_000}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_1", "count": 1}})
    );
    let schedule = call(
        client(),
        "schedule.create",
        json!({"name": "Nudge", "prompt": "p", "cadence": hourly, "target": {"kind": "agent", "agent_id": "agt_1"}}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_1", "count": 2}})
    );
    // A schedule that starts a new agent in a workspace is not a heartbeat.
    call(
        client(),
        "schedule.create",
        json!({"name": "Review", "prompt": "p", "cadence": hourly,
               "target": {"kind": "workspace", "workspace_id": "wks_1", "provider": "fake"}}),
    )
    .await?;
    call(
        client(),
        "schedule.pause",
        json!({"id": schedule["id"], "paused": true}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_1", "count": 1}})
    );
    call(
        client(),
        "schedule.pause",
        json!({"id": schedule["id"], "paused": false}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_1", "count": 2}})
    );
    call(
        owner("agt_1"),
        "heartbeat.delete",
        json!({"id": heartbeat["id"]}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_1", "count": 1}})
    );
    call(client(), "schedule.delete", json!({"id": schedule["id"]})).await?;
    assert_eq!(next().await?, json!({"op": "remove", "id": "agt_1"}));

    // A schedule that completes (its last run claimed) leaves the count.
    call(
        client(),
        "schedule.create",
        json!({"name": "Once", "prompt": "p", "cadence": {"type": "every", "every_ms": 1000},
               "target": {"kind": "agent", "agent_id": "agt_3"}, "max_runs": 1}),
    )
    .await?;
    assert_eq!(
        next().await?,
        json!({"op": "upsert", "item": {"id": "agt_3", "count": 1}})
    );
    assert_eq!(next().await?, json!({"op": "remove", "id": "agt_3"}));
    ctx.cancel.cancel();
    Ok(())
}

/// Agents reach schedules over MCP as on TS: only schedules that start a new
/// agent in a workspace (heartbeats and agent-target schedules stay hidden).
/// Any agent reads them; changing one needs its workspace in the agent's scope.
#[tokio::test]
async fn agents_see_workspace_schedules_and_change_those_in_scope() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let agent = Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        name: "agt_1".into(),
        account_id: None,
        grants: None,
    };
    let call = |caller: Caller, method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(caller, method, params, None, None).await }
    };
    let def = |name: &str, target: Value| {
        json!({
            "name": name, "prompt": "Check the queue",
            "cadence": {"type": "every", "every_ms": 3_600_000}, "target": target,
        })
    };
    let in_wks = |id: &str| json!({"kind": "workspace", "workspace_id": id, "provider": "fake"});
    let on_agent = json!({"kind": "agent", "agent_id": "agt_1"});

    let review = call(client(), "schedule.create", def("Review", on_agent.clone())).await?;
    let other = call(client(), "schedule.create", def("Other", in_wks("wks_2"))).await?;
    let beat = call(
        agent.clone(),
        "heartbeat.create",
        json!({"name": "Check in", "prompt": "Send your status", "every_ms": 3_600_000}),
    )
    .await?;
    let own = call(
        agent.clone(),
        "schedule.create",
        def("Own", in_wks("wks_1")),
    )
    .await?;
    // Without a provider, an agent's schedule uses the agent's own provider, as on
    // TS's agent scope; a client must name one.
    let no_provider = json!({"kind": "workspace", "workspace_id": "wks_1"});
    let defaulted = call(
        agent.clone(),
        "schedule.create",
        def("Defaulted", no_provider.clone()),
    )
    .await?;
    assert_eq!(defaulted["definition"]["target"]["provider"], "fake");
    let err = call(client(), "schedule.create", def("No provider", no_provider))
        .await
        .expect_err("clients pass a provider");
    assert_eq!(err.code, "bad_request");
    call(
        agent.clone(),
        "schedule.delete",
        json!({"id": defaulted["id"]}),
    )
    .await?;
    for target in [in_wks("wks_2"), on_agent] {
        let err = call(agent.clone(), "schedule.create", def("Nope", target))
            .await
            .expect_err("out of scope or not a new-agent schedule");
        assert_eq!(err.code, "forbidden");
    }

    let listed = call(agent.clone(), "schedule.list", json!({})).await?;
    let mut names: Vec<_> = listed["schedules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["definition"]["name"].as_str())
        .collect();
    names.sort();
    assert_eq!(names, ["Other", "Own"]);
    let inspected = call(
        agent.clone(),
        "schedule.inspect",
        json!({"id": other["id"]}),
    )
    .await?;
    assert_eq!(inspected["schedule"]["id"], other["id"]);
    assert_eq!(inspected["runs"], json!([]));
    assert_eq!(
        call(agent.clone(), "schedule.logs", json!({"id": other["id"]})).await?,
        json!({"runs": []})
    );
    for hidden in [&review["id"], &beat["id"]] {
        for method in [
            "schedule.inspect",
            "schedule.logs",
            "schedule.run_once",
            "schedule.delete",
        ] {
            let err = call(agent.clone(), method, json!({"id": hidden}))
                .await
                .expect_err("hidden from agents");
            assert_eq!(err.code, "not_found", "{method}");
        }
    }

    // Out of scope: readable, not changeable.
    let err = call(
        agent.clone(),
        "schedule.pause",
        json!({"id": other["id"], "paused": true}),
    )
    .await
    .expect_err("another workspace");
    assert_eq!(err.code, "forbidden");
    let err = call(agent.clone(), "schedule.delete", json!({"id": other["id"]}))
        .await
        .expect_err("another workspace");
    assert_eq!(err.code, "forbidden");

    // In scope: pause, resume (the same method), update and delete.
    call(
        agent.clone(),
        "schedule.pause",
        json!({"id": own["id"], "paused": true}),
    )
    .await?;
    let paused = call(agent.clone(), "schedule.inspect", json!({"id": own["id"]})).await?;
    assert_eq!(paused["schedule"]["paused"], true);
    call(
        agent.clone(),
        "schedule.pause",
        json!({"id": own["id"], "paused": false}),
    )
    .await?;
    let renamed = call(
        agent.clone(),
        "schedule.update",
        json!({"id": own["id"], "name": "Own nightly"}),
    )
    .await?;
    assert_eq!(renamed["paused"], false);
    assert_eq!(renamed["definition"]["name"], "Own nightly");
    call(agent.clone(), "schedule.delete", json!({"id": own["id"]})).await?;

    // A client still sees everything.
    let all = call(client(), "schedule.list", json!({})).await?;
    assert_eq!(all["schedules"].as_array().map(Vec::len), Some(3));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn notifications_skip_watched_and_debounce() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\n");
    let (_dir, ctx) = daemon(&cfg, watch_topic).await?;
    let _watching = ctx
        .subscribe_local(client(), "test.watch", json!({"id": "agt_w"}), None)
        .await?;
    assert!(ctx.is_watched("agt_w"));

    // Off until the user opts in with notify.test. notify.test awaits I/O
    // before opting in, which lets the notifier drop `early` first.
    emit_finished(&ctx, "agt_early", "early").await?;
    paseo_core::agent_api::settled(&ctx, "notify").await?;
    let r = ctx
        .call_local(client(), "notify.test", Value::Null, None, None)
        .await?;
    assert_eq!(r["topic"], "t1");
    assert_eq!(r["enabled"], true);
    assert_eq!(r["subscribe_url"], format!("{url}/t1"));

    // The app clears the attention of the agent the user is looking at;
    // being subscribed (watched) alone does not stop the push.
    emit_finished(&ctx, "agt_w", "watched").await?;
    paseo_core::attention::clear(
        &ctx,
        None,
        Some("agt_w".into()),
        Some(AttentionKind::AgentFinished),
    )
    .await?;
    emit_finished(&ctx, "agt_u", "fix login").await?;
    emit_finished(&ctx, "agt_u", "fix login").await?;
    ctx.events
        .emit("agent.status", json!({"agent_id": "agt_u"}));
    // A permission event's title is the tool call: it must never be posted.
    emit_permission(&ctx, "agt_p", "cat /home/secret.txt").await?;
    // A pending permission is pushed even while the agent is watched (a
    // stale subscription says nothing), unless it is answered in the grace.
    emit_permission(&ctx, "agt_w", "ls").await?;
    emit_permission(&ctx, "agt_q", "ls").await?;
    paseo_core::attention::clear(
        &ctx,
        None,
        Some("agt_q".into()),
        Some(AttentionKind::PermissionPending),
    )
    .await?;
    emit_finished(&ctx, "agt_s", "sentinel").await?;
    let got = wait_sentinel(&hits, 5).await?;
    // The test notification, `fix login`, two permissions and the sentinel.
    assert_eq!(
        got.len(),
        5,
        "early, watched finished agent, answered permission or duplicate notified"
    );
    let watched = find_agent(&got, "agt_w")?;
    assert_eq!(&watched.body[..], b"Agent needs permission");
    assert!(
        find_agent(&got, "agt_q").is_err(),
        "answered permission pushed"
    );
    assert!(
        got.iter()
            .all(|h| !String::from_utf8_lossy(&h.body).contains("secret")),
        "tool call title leaked into a notification"
    );
    let hit = find_agent(&got, "agt_u")?;
    assert_eq!(hit.path, "/t1");
    // No agent record or workspace service here: the generic provider label.
    assert_eq!(&hit.body[..], b"Agent finished");
    let header = |k: &str| {
        hit.headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    assert_eq!(header("title").as_deref(), Some("Agent finished"));
    assert_eq!(
        header("click"),
        Some(format!("paseo-rs://h/{}/agent/agt_u", ctx.host_id))
    );
    ctx.cancel.cancel();
    Ok(())
}

/// A finished command and one waiting on input get different titles.
#[tokio::test]
async fn terminal_titles_tell_finished_from_needs_input() -> anyhow::Result<()> {
    use paseo_core::protocol::types::{AttentionKind, AttentionReason};
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n");
    let (_dir, ctx) = daemon(&cfg, watch_topic).await?;
    for (terminal, reason) in [
        ("trm_f", Some(AttentionReason::Finished)),
        ("trm_n", Some(AttentionReason::NeedsInput)),
        ("trm_s", None),
    ] {
        paseo_core::attention::raise_with_reason(
            &ctx,
            AttentionKind::TerminalWaiting,
            terminal,
            "wks_1",
            "",
            reason,
        )
        .await?;
    }
    let got = wait_sentinel(&hits, 3).await?;
    let title = |terminal: &str| {
        got.iter()
            .find(|h| click_of(h).is_some_and(|c| c.ends_with(&format!("terminal%3A{terminal}"))))
            .and_then(|h| h.headers.get("title"))
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    assert_eq!(title("trm_f").as_deref(), Some("Terminal finished"));
    assert_eq!(title("trm_n").as_deref(), Some("Terminal needs input"));
    assert_eq!(title("trm_s").as_deref(), Some("Terminal waiting"));
    ctx.cancel.cancel();
    Ok(())
}

/// A terminal keeps one attention item while unread and reuses it when the
/// reason changes: a new reason is a new push, the same reason again is not.
#[tokio::test]
async fn terminal_reason_change_notifies_again() -> anyhow::Result<()> {
    use paseo_core::protocol::types::{AttentionKind, AttentionReason};
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n");
    let (_dir, ctx) = daemon(&cfg, watch_topic).await?;
    for (terminal, reason) in [
        ("trm_a", AttentionReason::Finished),
        ("trm_a", AttentionReason::NeedsInput),
        ("trm_b", AttentionReason::NeedsInput),
        ("trm_b", AttentionReason::NeedsInput),
        ("trm_s", AttentionReason::Finished),
    ] {
        paseo_core::attention::raise_with_reason(
            &ctx,
            AttentionKind::TerminalWaiting,
            terminal,
            "wks_1",
            "",
            Some(reason),
        )
        .await?;
    }
    let got = wait_sentinel(&hits, 4).await?;
    let titles = |terminal: &str| -> Vec<String> {
        got.iter()
            .filter(|h| click_of(h).is_some_and(|c| c.ends_with(&format!("terminal%3A{terminal}"))))
            .filter_map(|h| h.headers.get("title")?.to_str().ok().map(String::from))
            .collect()
    };
    let mut a = titles("trm_a");
    a.sort();
    assert_eq!(a, ["Terminal finished", "Terminal needs input"]);
    assert_eq!(titles("trm_b"), ["Terminal needs input"]);
    assert_eq!(got.len(), 4, "{got:?}");
    ctx.cancel.cancel();
    Ok(())
}

/// A topic that sets `watch = id`, standing in for `terminal.output` / `agent.timeline`.
fn watch_topic(reg: &mut paseo_core::Registry) {
    reg.topic::<WatchParams, _, _>("test.watch", MethodOpts::client("test"), |req| async move {
        let p: WatchParams = serde_json::from_value(req.params)
            .map_err(|e| paseo_core::ApiError::bad_request(e.to_string()))?;
        Ok(Subscription {
            snapshot: None,
            seq: 0,
            binary: false,
            watch: Some(p.id),
            events: futures::stream::pending().boxed(),
        })
    });
}

#[tokio::test]
async fn terminal_waiting_notifies_with_a_workspace_link() -> anyhow::Result<()> {
    use paseo_core::protocol::types::AttentionKind;
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n");
    let (_dir, ctx) = daemon(&cfg, watch_topic).await?;
    let _watching = ctx
        .subscribe_local(client(), "test.watch", json!({"id": "trm_w"}), None)
        .await?;

    // Watched: nothing. Unwatched: one, then a re-raise inside the window is dropped.
    paseo_core::attention::raise(&ctx, AttentionKind::TerminalWaiting, "trm_w", "wks_1", "w")
        .await?;
    paseo_core::attention::raise(
        &ctx,
        AttentionKind::TerminalWaiting,
        "trm_1",
        "wks_1",
        "dev",
    )
    .await?;
    paseo_core::attention::raise(
        &ctx,
        AttentionKind::TerminalWaiting,
        "trm_1",
        "wks_1",
        "dev",
    )
    .await?;
    // Other attention kinds come through their agent events, not this path.
    paseo_core::attention::raise(&ctx, AttentionKind::AgentFinished, "agt_9", "wks_1", "a").await?;
    paseo_core::attention::raise(
        &ctx,
        AttentionKind::TerminalWaiting,
        "trm_s",
        "",
        "sentinel",
    )
    .await?;
    let got = wait_sentinel(&hits, 2).await?;
    assert_eq!(got.len(), 2, "watched, duplicate or non-terminal notified");
    let hit = got
        .iter()
        .find(|h| click_of(h).is_some_and(|c| c.ends_with("terminal%3Atrm_1")))
        .ok_or_else(|| anyhow::anyhow!("no post for trm_1: {got:?}"))?;
    // No terminal or workspace service here: the generic label, never the title.
    assert_eq!(&hit.body[..], b"Terminal");
    assert_eq!(hit.path, "/t1");
    let header = |k: &str| {
        hit.headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    assert_eq!(header("title").as_deref(), Some("Terminal waiting"));
    assert_eq!(
        header("click"),
        Some(format!(
            "paseo-rs://h/{}/workspace/wks_1?open=terminal%3Atrm_1",
            ctx.host_id
        ))
    );
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn notify_config_set_turns_on_and_persists() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"http://127.0.0.1:9/\"\ntopic = \"t1\"\n");
    let (dir, ctx) = daemon(&cfg, |_| {}).await?;
    let get = || ctx.call_local(client(), "notify.config.get", json!({}), None, None);
    let r = get().await?;
    assert_eq!(r["enabled"], false);
    assert_eq!(r["topic"], "t1");
    assert_eq!(r["server"], "http://127.0.0.1:9");
    assert_eq!(r["subscribe_url"], "http://127.0.0.1:9/t1");

    // Bad input changes nothing.
    for bad in [
        json!({"enabled": true, "topic": "has space"}),
        json!({"enabled": true, "server": "ntfy.sh"}),
        json!({"topic": "t2"}),
    ] {
        let e = ctx
            .call_local(client(), "notify.config.set", bad.clone(), None, None)
            .await;
        assert!(e.is_err(), "{bad} accepted");
    }
    assert_eq!(get().await?["enabled"], false);

    let r = ctx
        .call_local(
            client(),
            "notify.config.set",
            json!({"enabled": true, "topic": "mine_2", "server": format!("{url}/")}),
            None,
            None,
        )
        .await?;
    assert_eq!(r["enabled"], true);
    assert_eq!(r["topic"], "mine_2");
    assert_eq!(r["server"], url);
    assert!(r.get("unreached").is_none());

    let s = ctx
        .call_local(client(), "notify.subscribe_url", json!({}), None, None)
        .await?;
    assert_eq!(s["url"], format!("{url}/mine_2"));
    let host = url.trim_start_matches("http://");
    assert_eq!(
        s["app_url"],
        format!("ntfy://{host}/mine_2?display=Paseo&secure=false")
    );

    // On without notify.test, posting to the new topic on the new server.
    emit_finished(&ctx, "agt_u", "x").await?;
    assert_eq!(wait_hits(&hits, 1).await?[0].path, "/mine_2");
    ctx.cancel.cancel();

    // Survives a restart; "" clears an override, absent leaves it.
    let ctx2 = {
        let db = ctx.db.clone();
        let ctx2 = Ctx::with_db(Config::load(dir.path())?, db)?;
        paseo_core::secrets::use_sqlite(&ctx2);
        let mut reg = ctx2.new_registry();
        paseo_core::agent_api::register_events(&mut reg);
        paseo_extras::init(&ctx2, &mut reg).await?;
        ctx2.install_registry(reg);
        ctx2
    };
    let r = ctx2
        .call_local(client(), "notify.config.get", json!({}), None, None)
        .await?;
    assert_eq!(
        (r["enabled"].clone(), r["topic"].clone()),
        (json!(true), json!("mine_2"))
    );
    let r = ctx2
        .call_local(
            client(),
            "notify.config.set",
            json!({"enabled": false, "topic": ""}),
            None,
            None,
        )
        .await?;
    assert_eq!(r["enabled"], false);
    assert_eq!(r["topic"], "t1");
    assert_eq!(r["server"], url);
    Ok(())
}

#[tokio::test]
async fn notifications_forced_off_by_config() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = false\n");
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    // notify.test posts over HTTP, which lets the notifier drop `x` first.
    emit_finished(&ctx, "agt_u", "x").await?;
    paseo_core::agent_api::settled(&ctx, "notify").await?;
    let r = ctx
        .call_local(client(), "notify.test", Value::Null, None, None)
        .await?;
    assert_eq!(r["enabled"], false);
    // On through notify.config.set, then a sentinel proves `x` was dropped.
    ctx.call_local(
        client(),
        "notify.config.set",
        json!({"enabled": true}),
        None,
        None,
    )
    .await?;
    emit_finished(&ctx, "agt_s", "sentinel").await?;
    let got = wait_sentinel(&hits, 2).await?;
    assert_eq!(got.len(), 2, "only the test notification and the sentinel");
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn dictation_connection_drop_is_an_error() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!(
        "[dictation]\nurl = \"{url}/openai/v1/audio/transcriptions\"\napi_key = \"gsk_test\"\n{}",
        "[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let ws = Client::connect(&format!("ws://{addr}/ws"), &token).await?;
    let s = ws.call("dictation.start", Value::Null, None).await?;
    let channel = s["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    ws.upload(channel, Bytes::from_static(b"OggS-half"), false)
        .await?;
    // A later call on the same connection proves the frame was read.
    ws.call("host.info", Value::Null, None).await?;
    ws.close();
    ws.closed().await;

    // The app reconnects and finishes on a new connection: an error, not half a clip.
    let err = ctx
        .call_local(
            client(),
            "dictation.finish",
            json!({"session": s["session"]}),
            None,
            None,
        )
        .await
        .err();
    let err = err.ok_or_else(|| anyhow::anyhow!("finish succeeded"))?;
    assert_eq!(err.code, "bad_request");
    assert!(err.message.contains("interrupted"), "{}", err.message);
    assert!(hits_of(&hits).is_empty(), "partial clip was transcribed");
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn dictation_capability_follows_the_cluster() -> anyhow::Result<()> {
    // No key and no cluster: not advertised.
    let (_dir, ctx) = daemon(NO_KEYS, |_| {}).await?;
    assert!(!ctx.capabilities().await.iter().any(|c| c == "dictation"));
    // No key but a host to forward to: advertised (spec 7.1).
    let cfg = "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\nvia_host = \"hst_b\"\n";
    let (_dir2, ctx2) = daemon(cfg, |_| {}).await?;
    assert!(
        !ctx2
            .registry()
            .capabilities
            .iter()
            .any(|c| c == "dictation")
    );
    assert!(ctx2.capabilities().await.iter().any(|c| c == "dictation"));
    Ok(())
}

/// Routes calls for `hst_peer` straight into a second daemon.
struct PeerRouter(Ctx);

#[async_trait::async_trait]
impl paseo_core::Router for PeerRouter {
    async fn call(
        &self,
        host: &str,
        caller: &Caller,
        method: &str,
        params: Value,
    ) -> paseo_core::ApiResult<Value> {
        if host != "hst_peer" {
            return Err(paseo_core::ApiError::unavailable("unreachable"));
        }
        self.0
            .call_local(caller.clone(), method, params, None, None)
            .await
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> paseo_core::ApiResult<Subscription> {
        Err(paseo_core::ApiError::unavailable("no"))
    }
    fn cluster_id(&self) -> Option<String> {
        Some("cl_test".into())
    }
}

#[tokio::test]
async fn notify_config_set_reaches_cluster_peers() -> anyhow::Result<()> {
    let (_d1, peer) = daemon(NO_KEYS, |_| {}).await?;
    let (_d2, ctx) = daemon(NO_KEYS, |reg| {
        reg.method(
            "host.list",
            MethodOpts::agent("test").permission(Permission::DaemonRead),
            |_req, _: serde_json::Map<String, Value>| async move {
                Ok(json!([
                    {"id": "hst_peer", "name": "peer", "reachable": true},
                    {"id": "hst_gone", "name": "gone", "reachable": false},
                ]))
            },
        );
    })
    .await?;
    ctx.set_router(Arc::new(PeerRouter(peer.clone())));
    let r = ctx
        .call_local(
            client(),
            "notify.config.set",
            json!({"enabled": true, "topic": "shared_1"}),
            None,
            None,
        )
        .await?;
    assert_eq!(r["unreached"], json!(["hst_gone"]));
    let p = peer
        .call_local(client(), "notify.config.get", json!({}), None, None)
        .await?;
    assert_eq!(
        (p["enabled"].clone(), p["topic"].clone()),
        (json!(true), json!("shared_1"))
    );
    Ok(())
}

/// The two peer-only methods: `notify.config.apply` and `notify.opt_in` act on
/// this host alone (no fan-out back into the cluster), refuse clients, and
/// what they store survives a restart.
#[tokio::test]
async fn notify_peer_methods_act_locally() -> anyhow::Result<()> {
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"http://127.0.0.1:9/\"\ntopic = \"t1\"\n");
    let (peer_dir, peer) = daemon(NO_KEYS, |_| {}).await?;
    let (dir, ctx) = daemon(&cfg, |reg| {
        reg.method(
            "host.list",
            MethodOpts::agent("test").permission(Permission::DaemonRead),
            |_req, _: serde_json::Map<String, Value>| async move {
                Ok(json!([{"id": "hst_peer", "name": "peer", "reachable": true}]))
            },
        );
    })
    .await?;
    ctx.set_router(Arc::new(PeerRouter(peer.clone())));
    let internal = |m: &'static str, p: Value| ctx.call_local(Caller::Internal, m, p, None, None);
    let get = |c: &Ctx| {
        let c = c.clone();
        async move {
            c.call_local(client(), "notify.config.get", json!({}), None, None)
                .await
        }
    };

    for m in ["notify.opt_in", "notify.config.apply"] {
        let e = ctx
            .call_local(client(), m, json!({"enabled": true}), None, None)
            .await;
        assert!(e.is_err(), "{m} open to clients");
    }
    assert!(
        internal(
            "notify.config.apply",
            json!({"enabled": true, "topic": "a b"})
        )
        .await
        .is_err()
    );
    assert_eq!(get(&ctx).await?["enabled"], false);

    internal(
        "notify.config.apply",
        json!({"enabled": true, "topic": "mine_3"}),
    )
    .await?;
    let r = get(&ctx).await?;
    assert_eq!(
        (r["enabled"].clone(), r["topic"].clone()),
        (json!(true), json!("mine_3"))
    );
    let p = get(&peer).await?;
    assert_eq!(p["enabled"], false, "apply does not fan out");

    // opt_in turns a host on that has no settings of its own, and only that host.
    assert_eq!(get(&peer).await?["enabled"], false);
    peer.call_local(Caller::Internal, "notify.opt_in", json!({}), None, None)
        .await?;
    assert_eq!(get(&peer).await?["enabled"], true);

    // Both survive a restart on the same database.
    let reopen = |c: &Ctx, dir: &std::path::Path| -> anyhow::Result<Ctx> {
        let c2 = Ctx::with_db(Config::load(dir)?, c.db.clone())?;
        paseo_core::secrets::use_sqlite(&c2);
        Ok(c2)
    };
    let ctx2 = reopen(&ctx, dir.path())?;
    let mut reg = ctx2.new_registry();
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx2, &mut reg).await?;
    ctx2.install_registry(reg);
    let r = get(&ctx2).await?;
    assert_eq!(
        (r["enabled"].clone(), r["topic"].clone()),
        (json!(true), json!("mine_3"))
    );
    let peer2 = reopen(&peer, peer_dir.path())?;
    let mut reg = peer2.new_registry();
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&peer2, &mut reg).await?;
    peer2.install_registry(reg);
    assert_eq!(get(&peer2).await?["enabled"], true);
    Ok(())
}

#[tokio::test]
async fn concurrent_notify_config_sets_keep_both_changes() -> anyhow::Result<()> {
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"http://127.0.0.1:9/\"\ntopic = \"t1\"\n");
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    for i in 0..20 {
        let topic = format!("topic_{i}");
        let server = format!("http://127.0.0.{}:9", i + 2);
        let set =
            |p: serde_json::Value| ctx.call_local(client(), "notify.config.set", p, None, None);
        let (a, b) = tokio::join!(
            set(json!({"enabled": true, "topic": topic})),
            set(json!({"enabled": true, "server": server})),
        );
        a?;
        b?;
        let r = ctx
            .call_local(client(), "notify.config.get", json!({}), None, None)
            .await?;
        assert_eq!(
            (r["topic"].as_str(), r["server"].as_str()),
            (Some(topic.as_str()), Some(server.as_str())),
            "round {i}"
        );
    }
    Ok(())
}

/// A real cluster host (paseo-cluster) with extras, listening on a random port.
struct ClusterHost {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    url: String,
}

impl Drop for ClusterHost {
    fn drop(&mut self) {
        self.ctx.cancel.cancel();
    }
}

async fn cluster_host(name: &str, toml: &str) -> anyhow::Result<ClusterHost> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let mut config = Config::load(dir.path())?;
    config.host_name = Some(name.into());
    config.server.listen = "127.0.0.1:0".into();
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    paseo_core::secrets::use_sqlite(&ctx);
    let mut reg = ctx.new_registry();
    paseo_cluster::init(&ctx, &mut reg).await?;
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_cluster::start(&ctx).await?;
    paseo_extras::start(&ctx).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(ClusterHost {
        _dir: dir,
        ctx,
        url,
    })
}

async fn call(h: &ClusterHost, method: &str, params: Value) -> anyhow::Result<Value> {
    Ok(h.ctx
        .call_local(client(), method, params, None, None)
        .await?)
}

/// `a` creates a cluster, `b` joins it, and both see each other reachable.
async fn two_host_cluster(toml: &str) -> anyhow::Result<(ClusterHost, ClusterHost)> {
    let (a, b) = (
        cluster_host("alpha", toml).await?,
        cluster_host("beta", toml).await?,
    );
    call(
        &a,
        "cluster.create",
        json!({"name": "home", "address": a.url}),
    )
    .await?;
    let code = call(&a, "cluster.invite", Value::Null).await?["code"].clone();
    call(
        &b,
        "cluster.join",
        json!({"code": code, "self_address": b.url}),
    )
    .await?;
    for _ in 0..400 {
        let mut ok = true;
        for h in [&a, &b] {
            let hosts = call(h, "host.list", Value::Null).await?;
            let hosts = hosts.as_array().cloned().unwrap_or_default();
            ok &= hosts.len() == 2 && hosts.iter().all(|x| x["reachable"] == json!(true));
        }
        if ok {
            return Ok((a, b));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("cluster never became reachable")
}

/// Spec 5.5: `notify.test` on one host opts every cluster host in, and the
/// peers then post their attention to the cluster topic this host's phone
/// follows. Before the opt-in the peer posts nothing.
#[tokio::test]
async fn notify_test_opts_cluster_peers_in() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\n");
    let (a, b) = two_host_cluster(&cfg).await?;
    let topic = call(&a, "cluster.get", Value::Null).await?["ntfy_topic"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!topic.is_empty());
    for h in [&a, &b] {
        let r = call(h, "notify.config.get", json!({})).await?;
        assert_eq!(
            (r["enabled"].clone(), r["topic"].as_str()),
            (json!(false), Some(topic.as_str()))
        );
    }

    // Off on the peer until the opt-in: `early` is dropped (the sentinel
    // after the opt-in proves the notifier already handled it).
    emit_finished(&b.ctx, "agt_early", "early").await?;
    paseo_core::agent_api::settled(&b.ctx, "notify").await?;
    let r = call(&a, "notify.test", Value::Null).await?;
    assert_eq!(r["topic"], topic.as_str());
    assert_eq!(r["enabled"], true);
    assert_eq!(r["subscribe_url"], format!("{url}/{topic}"));

    // The peer is on now, and says so, without any config of its own.
    let p = call(&b, "notify.config.get", json!({})).await?;
    assert_eq!(p["enabled"], true);
    assert_eq!(p["subscribe_url"], r["subscribe_url"]);

    emit_finished(&b.ctx, "agt_b", "fix login").await?;
    emit_finished(&b.ctx, "agt_s", "sentinel").await?;
    let got = wait_sentinel(&hits, 3).await?;
    assert_eq!(
        got.len(),
        3,
        "the test post, the peer's agent and the sentinel"
    );
    assert!(got.iter().all(|h| h.path == format!("/{topic}")), "{got:?}");
    let hit = find_agent(&got, "agt_b")?;
    assert_eq!(
        click_of(hit),
        Some(format!("paseo-rs://h/{}/agent/agt_b", b.ctx.host_id).as_str()),
        "the peer's notification opens the peer's agent"
    );
    assert!(find_agent(&got, "agt_early").is_err());
    Ok(())
}

/// Whoever knows the ntfy topic reads every notification and can post fake
/// ones: reading it takes `workspace.read`, and revoking an account that
/// could read it moves the host to a new topic, after one last notice on the
/// old one.
#[tokio::test]
async fn revoking_a_reader_rotates_the_ntfy_topic() -> anyhow::Result<()> {
    use paseo_core::permissions::{PermissionSet, preset};
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\nenabled = true\n");
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let as_account = |account: &str, grants| Caller::Client {
        name: "phone".into(),
        account_id: account.into(),
        grants: Some(grants),
    };
    let status = ctx
        .auth
        .create_account("Status", PermissionSet::of(&[Permission::DaemonRead]))
        .await?;
    for method in ["notify.subscribe_url", "notify.config.get"] {
        let denied = ctx
            .call_local(
                as_account(&status, PermissionSet::of(&[Permission::DaemonRead])),
                method,
                json!({}),
                None,
                None,
            )
            .await
            .expect_err("daemon.read alone does not read the topic");
        assert_eq!(denied.code, "forbidden", "{method}: {denied:?}");
    }
    let viewer_grants = preset("viewer").unwrap_or_default();
    let viewer = ctx.auth.create_account("Viewer", viewer_grants).await?;
    let topic = |caller| {
        let ctx = ctx.clone();
        async move {
            let r = ctx
                .call_local(caller, "notify.subscribe_url", json!({}), None, None)
                .await?;
            anyhow::Ok(r["topic"].as_str().unwrap_or_default().to_string())
        }
    };
    let known = topic(as_account(&viewer, viewer_grants)).await?;
    // Revoking an account that could not read it changes nothing.
    ctx.auth.revoke_account(&status).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(topic(client()).await?, known);

    ctx.auth.revoke_account(&viewer).await?;
    let mut rotated = known.clone();
    for _ in 0..100 {
        rotated = topic(client()).await?;
        if rotated != known {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        rotated != known && rotated.starts_with("paseo-"),
        "{rotated}"
    );
    let posted = wait_until(&hits, |h| h.iter().any(|h| h.path == format!("/{known}"))).await?;
    let notice = posted
        .iter()
        .find(|h| h.path == format!("/{known}"))
        .expect("notice");
    assert!(String::from_utf8_lossy(&notice.body).contains("Subscribe again"));
    ctx.cancel.cancel();
    Ok(())
}

/// Spec 5.5: the subscribe URL the app turns into a QR code (`url`) and the
/// ntfy app deep link, for the default https server and per cluster host.
#[tokio::test]
async fn notify_subscribe_url_is_the_topic_the_hosts_post_to() -> anyhow::Result<()> {
    // Default server: nothing is posted, so ntfy.sh is never contacted.
    let cfg = format!("{NO_KEYS}[notify]\ntopic = \"t_qr\"\n");
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let s = ctx
        .call_local(client(), "notify.subscribe_url", json!({}), None, None)
        .await?;
    assert_eq!(
        s,
        json!({
            "url": "https://ntfy.sh/t_qr",
            "app_url": "ntfy://ntfy.sh/t_qr?display=Paseo",
            "topic": "t_qr",
            "server": "https://ntfy.sh",
        })
    );
    // Same URL as notify.config.get shows.
    let c = ctx
        .call_local(client(), "notify.config.get", json!({}), None, None)
        .await?;
    assert_eq!(c["subscribe_url"], s["url"]);
    ctx.cancel.cancel();

    // A random topic is stable across calls.
    let (_dir, ctx) = daemon(NO_KEYS, |_| {}).await?;
    let get = || ctx.call_local(client(), "notify.subscribe_url", json!({}), None, None);
    let first = get().await?;
    let topic = first["topic"].as_str().unwrap_or_default().to_string();
    assert!(topic.starts_with("paseo-") && topic.len() > 30, "{topic}");
    assert_eq!(get().await?, first);
    assert_eq!(first["url"], format!("https://ntfy.sh/{topic}"));
    ctx.cancel.cancel();

    // In a cluster every host shows the one cluster topic, which is where
    // posts land.
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}/\"\nenabled = true\n");
    let (a, b) = two_host_cluster(&cfg).await?;
    let sa = call(&a, "notify.subscribe_url", json!({})).await?;
    let sb = call(&b, "notify.subscribe_url", json!({})).await?;
    assert_eq!(sa, sb);
    let topic = call(&a, "cluster.get", Value::Null).await?["ntfy_topic"].clone();
    assert_eq!(sa["topic"], topic);
    let host = url.trim_start_matches("http://");
    assert_eq!(
        sa["app_url"],
        format!(
            "ntfy://{host}/{}?display=Paseo&secure=false",
            topic.as_str().unwrap_or_default()
        )
    );
    emit_finished(&b.ctx, "agt_b", "x").await?;
    let posted = wait_hits(&hits, 1).await?;
    assert_eq!(
        format!("{url}{}", posted[0].path),
        sa["url"].as_str().unwrap_or_default()
    );
    Ok(())
}

struct FakeWorkspaces;

#[async_trait::async_trait]
impl paseo_core::services::WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> paseo_core::ApiResult<paseo_core::protocol::types::Workspace> {
        serde_json::from_value(json!({
            "id": id, "project_id": "prj_1", "kind": "main", "path": "/tmp/w",
            "title": "Login page", "archived": false, "created_by_daemon": false, "created_at": 0,
        }))
        .map_err(paseo_core::internal)
    }
    async fn ensure_for_dir(
        &self,
        _dir: &str,
    ) -> paseo_core::ApiResult<paseo_core::protocol::types::Workspace> {
        Err(paseo_core::ApiError::unavailable("no"))
    }
}

/// Notifications go to a topic anyone can read: the body carries the provider
/// name and workspace title only, never the agent's title (the prompt's first
/// line until renamed), output, prompts, tool input or error text.
#[tokio::test]
async fn notification_bodies_carry_no_agent_content() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let cfg = format!("{NO_KEYS}[notify]\nserver = \"{url}\"\ntopic = \"t1\"\nenabled = true\n");
    let (_dir, ctx) = daemon(&cfg, |reg| {
        // As the agents crate records it without an LLM key: the title is the prompt's first line.
        reg.method(
            "agent.get",
            MethodOpts::agent("test").permission(Permission::WorkspaceRead),
            |_req, p: serde_json::Map<String, Value>| async move {
                Ok(
                    json!({"id": p.get("id"), "provider": "claude", "workspace_id": "wks_1",
                    "title": "LEAK_prompt_first_line"}),
                )
            },
        );
        reg.method(
            "provider.list",
            MethodOpts::agent("test").permission(Permission::DaemonRead),
            |_req, _: serde_json::Map<String, Value>| async move {
                Ok(json!([{"id": "claude", "name": "Claude Code"}]))
            },
        );
        // Terminal titles are set by programs: a prompt's `user@host: path`, an editor's file.
        reg.method(
            "terminal.list",
            MethodOpts::agent("test").permission(Permission::WorkspaceRead),
            |_req, _: serde_json::Map<String, Value>| async move {
                Ok(json!([
                    {"id": "trm_1", "workspace_id": "wks_1", "title": "LEAK me@box: ~/src/secret", "script": "dev"},
                    {"id": "trm_2", "workspace_id": "wks_1", "title": "LEAK vim secret.rs"},
                ]))
            },
        );
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let leak = json!({
        "message": "LEAK_error_text",
        "output": "LEAK_output",
        "text": "LEAK_text",
        "prompt": "LEAK_prompt",
        "input": {"command": "LEAK_tool_input"},
        "tool_input": "LEAK_tool_input2",
        "last_message": "LEAK_last_message",
    });
    let with = |extra: Value| {
        let mut v = leak.clone();
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        v
    };
    let rec = |agent: &'static str, kind: &'static str, data: Value| {
        let ctx = ctx.clone();
        async move { paseo_core::agent_api::record(&ctx, agent, kind, data).await }
    };
    rec(
        "agt_1",
        "agent.finished",
        with(json!({"agent_id": "agt_1", "workspace_id": "wks_1", "title": "LEAK_prompt_first_line"})),
    )
    .await;
    // As the runtime emits it: no title, the error text in `message`.
    rec("agt_2", "agent.error", with(json!({"agent_id": "agt_2"}))).await;
    // The runtime raises these with the events; a push waits for them.
    for (kind, agent) in [
        (AttentionKind::AgentFinished, "agt_1"),
        (AttentionKind::AgentError, "agt_2"),
    ] {
        paseo_core::attention::raise(&ctx, kind, agent, "wks_1", "").await?;
    }
    // `title` here is the tool call.
    paseo_core::attention::raise(
        &ctx,
        AttentionKind::PermissionPending,
        "agt_3",
        "wks_1",
        "LEAK_tool_call",
    )
    .await?;
    rec(
        "agt_3",
        "agent.permission",
        with(json!({"agent_id": "agt_3", "title": "LEAK_tool_call", "request_id": "r1"})),
    )
    .await;
    for (terminal, title) in [
        ("trm_1", "LEAK me@box: ~/src/secret"),
        ("trm_2", "LEAK vim secret.rs"),
    ] {
        paseo_core::attention::raise(
            &ctx,
            AttentionKind::TerminalWaiting,
            terminal,
            "wks_1",
            title,
        )
        .await?;
    }
    paseo_core::attention::raise(
        &ctx,
        AttentionKind::TerminalWaiting,
        "trm_s",
        "",
        "LEAK sentinel title",
    )
    .await?;
    let got = wait_sentinel(&hits, 6).await?;
    assert_eq!(got.len(), 6);
    for h in &got {
        let mut all = String::from_utf8_lossy(&h.body).to_string();
        for (k, v) in &h.headers {
            all.push_str(&format!("\n{k}: {}", v.to_str().unwrap_or_default()));
        }
        assert!(
            !all.contains("LEAK"),
            "agent content in a notification: {all}"
        );
    }
    for (agent, body) in [
        ("agt_1", &b"Claude Code finished in Login page"[..]),
        ("agt_2", b"Claude Code hit an error in Login page"),
        ("agt_3", b"Claude Code needs permission in Login page"),
    ] {
        assert_eq!(&find_agent(&got, agent)?.body[..], body, "{got:?}");
    }
    for (terminal, body) in [
        ("trm_1", &b"dev in Login page"[..]),
        ("trm_2", b"Terminal in Login page"),
        ("trm_s", b"Terminal"),
    ] {
        let suffix = format!("terminal%3A{terminal}");
        let hit = got
            .iter()
            .find(|h| click_of(h).is_some_and(|c| c.ends_with(&suffix)))
            .ok_or_else(|| anyhow::anyhow!("no post for {terminal}: {got:?}"))?;
        assert_eq!(&hit.body[..], body, "{got:?}");
    }
    ctx.cancel.cancel();
    Ok(())
}

/// Collects every log line (all levels) written while the guard lives.
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        paseo_core::lock(&self.0).extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    let buf = LogBuf::default();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(buf.clone())
        .finish();
    let guard = tracing::subscriber::set_default(sub);
    (buf, guard)
}

/// A daemon on a given database, so a test can restart it on the same data.
async fn daemon_on(toml: &str, db: Db) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, db)?;
    paseo_core::secrets::use_sqlite(&ctx);
    let mut reg = ctx.new_registry();
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    Ok((dir, ctx))
}

const SECRET: &str = "gsk_SECRET_do_not_leak_42";

fn agent_caller() -> Caller {
    Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: "hst_x".into(),
        account_id: None,
        grants: None,
    }
}

/// `groq.key.set` stores a key that dictation and the LLM use at once and
/// that survives a restart; `""` clears it. The key never comes back in a
/// response or a log line, and agents cannot reach either method.
#[tokio::test(flavor = "current_thread")]
async fn groq_key_set_status_clear_and_no_leak() -> anyhow::Result<()> {
    let (logs, _guard) = capture_logs();
    let (url, hits) = mock().await?;
    let cfg = format!(
        "[dictation]\nurl = \"{url}/openai/v1/audio/transcriptions\"\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\nurl = \"{url}/openai/v1/chat/completions\"\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let db = Db::open_in_memory()?;
    let (_dir, ctx) = daemon_on(&cfg, db.clone()).await?;
    let mut responses = Vec::new();
    let status = |ctx: &Ctx| {
        let ctx = ctx.clone();
        async move {
            ctx.call_local(client(), "groq.key.status", json!({}), None, None)
                .await
        }
    };
    let r = status(&ctx).await?;
    assert_eq!(r, json!({"set": false, "source": "none"}));
    assert!(!ctx.capabilities().await.iter().any(|c| c == "llm"));

    // Client-only, never an MCP tool.
    for m in ["groq.key.status", "groq.key.set"] {
        let info = ctx
            .registry()
            .describe()
            .into_iter()
            .find(|i| i.name == m)
            .ok_or_else(|| anyhow::anyhow!("{m} not registered"))?;
        assert_eq!((info.perm.as_str(), info.mcp), ("client", false), "{m}");
        let err = ctx
            .call_local(agent_caller(), m, json!({"key": SECRET}), None, None)
            .await
            .err();
        assert_eq!(err.map(|e| e.code), Some("forbidden".into()), "{m}");
    }

    let r = ctx
        .call_local(
            client(),
            "groq.key.set",
            json!({"key": format!("  {SECRET}\n")}),
            None,
            None,
        )
        .await?;
    assert_eq!(r, json!({"set": true, "source": "stored"}));
    responses.push(r);
    responses.push(status(&ctx).await?);

    // Used at once, without a restart.
    let caps = ctx.capabilities().await;
    assert!(caps.iter().any(|c| c == "llm") && caps.iter().any(|c| c == "dictation"));
    let params = json!({"instructions": "x", "input": "y", "schema": {}});
    let out = ctx
        .call_local(Caller::Internal, "llm.generate", params.clone(), None, None)
        .await?;
    assert_eq!(out, json!({"name": "fix-login"}));
    let own = ctx
        .call_local(Caller::Internal, "groq.key.own", json!({}), None, None)
        .await?;
    assert_eq!(own, json!({"dictation": true, "llm": true}));
    responses.push(own);
    let text = ctx
        .call_local(
            Caller::Internal,
            "dictation.transcribe",
            json!({"audio_base64": "T2dnUw=="}),
            None,
            None,
        )
        .await?;
    assert_eq!(text, json!({"text": "hello world"}));
    let auth: Vec<_> = hits_of(&hits)
        .iter()
        .map(|h| {
            h.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        })
        .collect();
    let bearer = format!("Bearer {SECRET}");
    assert_eq!(auth, vec![Some(bearer.clone()), Some(bearer)]);

    // Kept across a restart.
    let (_dir2, ctx2) = daemon_on(&cfg, db.clone()).await?;
    let r = status(&ctx2).await?;
    assert_eq!(r, json!({"set": true, "source": "stored"}));
    responses.push(r);

    // `""` clears it, here and after a restart.
    let r = ctx
        .call_local(client(), "groq.key.set", json!({"key": ""}), None, None)
        .await?;
    assert_eq!(r, json!({"set": false, "source": "none"}));
    let err = ctx
        .call_local(Caller::Internal, "llm.generate", params, None, None)
        .await
        .err();
    assert_eq!(err.as_ref().map(|e| e.code.as_str()), Some("unavailable"));
    responses.push(json!(err.map(|e| e.message)));
    assert!(!ctx.capabilities().await.iter().any(|c| c == "llm"));
    let (_dir3, ctx3) = daemon_on(&cfg, db).await?;
    assert_eq!(
        status(&ctx3).await?,
        json!({"set": false, "source": "none"})
    );

    for r in &responses {
        assert!(!r.to_string().contains(SECRET), "key in a response: {r}");
    }
    let logged = String::from_utf8_lossy(&paseo_core::lock(&logs.0)).to_string();
    assert!(logged.contains("groq key stored"), "{logged}");
    assert!(!logged.contains(SECRET), "key in the log: {logged}");
    ctx.cancel.cancel();
    ctx2.cancel.cancel();
    ctx3.cancel.cancel();
    Ok(())
}

/// A key in config.toml for both capabilities wins: `groq.key.set` is a
/// conflict and leaves both the config and the status alone.
#[tokio::test]
async fn groq_key_set_conflicts_with_a_config_key() -> anyhow::Result<()> {
    let cfg = format!("[dictation]\napi_key = \"{SECRET}\"\n[llm]\napi_key = \"{SECRET}\"\n");
    let (dir, ctx) = daemon(&cfg, |_| {}).await?;
    let r = ctx
        .call_local(client(), "groq.key.status", json!({}), None, None)
        .await?;
    assert_eq!(r, json!({"set": true, "source": "config"}));
    let err = ctx
        .call_local(
            client(),
            "groq.key.set",
            json!({"key": "gsk_other_key"}),
            None,
            None,
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("set over a config key succeeded"))?;
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("config"), "{}", err.message);
    let shown = format!("{err:?} {}", err.message);
    assert!(!shown.contains(SECRET) && !shown.contains("gsk_other_key"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.toml"))?,
        cfg
    );
    let r = ctx
        .call_local(client(), "groq.key.status", json!({}), None, None)
        .await?;
    assert_eq!(r, json!({"set": true, "source": "config"}));
    Ok(())
}

/// A config key for dictation alone leaves the LLM on the stored key, so
/// `groq.key.set` works and status reports the stored key.
#[tokio::test(flavor = "current_thread")]
async fn groq_key_set_with_a_config_key_for_one_capability() -> anyhow::Result<()> {
    // A subscriber on this thread keeps the `groq key stored` callsite enabled
    // for `groq_key_set_status_clear_and_no_leak`, which captures it.
    let (_logs, _guard) = capture_logs();
    let cfg = format!(
        "[dictation]\napi_key = \"{SECRET}\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let (_dir, ctx) = daemon(&cfg, |_| {}).await?;
    let own = |ctx: Ctx| async move {
        ctx.call_local(Caller::Internal, "groq.key.own", json!({}), None, None)
            .await
    };
    let r = ctx
        .call_local(client(), "groq.key.status", json!({}), None, None)
        .await?;
    assert_eq!(r, json!({"set": false, "source": "none"}));
    assert_eq!(
        own(ctx.clone()).await?,
        json!({"dictation": true, "llm": false})
    );
    let r = ctx
        .call_local(
            client(),
            "groq.key.set",
            json!({"key": "gsk_stored_key"}),
            None,
            None,
        )
        .await?;
    assert_eq!(r, json!({"set": true, "source": "stored"}));
    assert_eq!(
        own(ctx.clone()).await?,
        json!({"dictation": true, "llm": true})
    );
    Ok(())
}

/// A key that cannot go in an `Authorization` header is refused up front.
#[tokio::test]
async fn groq_key_set_rejects_a_key_unfit_for_a_header() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |_| {}).await?;
    for bad in ["gsk_bad\nkey", "gsk_bad\u{7f}key", "gsk_bad\u{0}key"] {
        let err = ctx
            .call_local(client(), "groq.key.set", json!({"key": bad}), None, None)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("stored {bad:?}"))?;
        assert_eq!(err.code, "bad_request");
        assert!(!err.message.contains("gsk_bad"), "{}", err.message);
    }
    let r = ctx
        .call_local(client(), "groq.key.status", json!({}), None, None)
        .await?;
    assert_eq!(r, json!({"set": false, "source": "none"}));
    Ok(())
}

/// `Config`'s `Debug` leaves out the raw sections, where `api_key` lives.
#[test]
fn config_debug_hides_section_values() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("config.toml"),
        format!("[dictation]\napi_key = \"{SECRET}\"\n[llm]\napi_key = \"{SECRET}\"\n"),
    )?;
    let shown = format!("{:?}", Config::load(dir.path())?);
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(shown.contains("dictation"), "{shown}");
    Ok(())
}

/// A key stored on a peer after startup serves this host's LLM calls and
/// dictation capability: peers are judged live, not by `own_capabilities`.
#[tokio::test]
async fn stored_key_on_a_peer_serves_the_cluster() -> anyhow::Result<()> {
    // Keeps the `groq key stored` callsite enabled for tests that capture it.
    let (_logs, _guard) = capture_logs();
    let (url, hits) = mock().await?;
    let peer_cfg = format!(
        "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\nurl = \"{url}/openai/v1/chat/completions\"\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let (_d1, peer) = daemon(&peer_cfg, |_| {}).await?;
    let (_d2, ctx) = daemon(NO_KEYS, |reg| {
        reg.method(
            "host.list",
            MethodOpts::agent("test").permission(Permission::DaemonRead),
            |_req, _: serde_json::Map<String, Value>| async move {
                Ok(json!([{"id": "hst_peer", "name": "peer", "reachable": true}]))
            },
        );
    })
    .await?;
    ctx.set_router(Arc::new(PeerRouter(peer.clone())));
    peer.call_local(client(), "groq.key.set", json!({"key": SECRET}), None, None)
        .await?;
    // The peer's `own_capabilities` predate the key.
    assert!(!peer.registry().capabilities.iter().any(|c| c == "llm"));
    assert!(ctx.capabilities().await.iter().any(|c| c == "dictation"));
    let svc = ctx
        .services
        .get::<dyn paseo_core::services::LlmService>()
        .ok_or_else(|| anyhow::anyhow!("no LlmService"))?;
    assert_eq!(
        svc.generate_json("x", "y", json!({})).await?,
        json!({"name": "fix-login"})
    );
    let hit = hits_of(&hits)
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no chat request"))?;
    assert_eq!(
        hit.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {SECRET}").as_str())
    );
    // Per host: the key was not copied here.
    let r = ctx
        .call_local(client(), "groq.key.status", json!({}), None, None)
        .await?;
    assert_eq!(r, json!({"set": false, "source": "none"}));
    Ok(())
}

/// Routes calls between in-process daemons by host id and counts them.
struct MeshRouter {
    hosts: Vec<Ctx>,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl paseo_core::Router for MeshRouter {
    async fn call(
        &self,
        host: &str,
        caller: &Caller,
        method: &str,
        params: Value,
    ) -> paseo_core::ApiResult<Value> {
        paseo_core::lock(&self.calls).push(format!("{host} {method}"));
        let ctx = self
            .hosts
            .iter()
            .find(|c| c.host_id == host)
            .ok_or_else(|| paseo_core::ApiError::unavailable("unreachable"))?;
        ctx.call_local(caller.clone(), method, params, None, None)
            .await
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> paseo_core::ApiResult<Subscription> {
        Err(paseo_core::ApiError::unavailable("no"))
    }
    fn cluster_id(&self) -> Option<String> {
        Some("cl_test".into())
    }
}

/// Three hosts without a key: `host.info` computes the dynamic `dictation`
/// capability by asking each peer for its own key, which never recurses into
/// the peer's own capability lookup. Concurrent lookups share one search.
#[tokio::test]
async fn host_info_peer_lookup_is_bounded() -> anyhow::Result<()> {
    let ids: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut hosts = Vec::new();
    for _ in 0..3 {
        let shared = ids.clone();
        let (dir, ctx) = daemon(NO_KEYS, move |reg| {
            reg.method(
                "host.list",
                MethodOpts::agent("test").permission(Permission::DaemonRead),
                move |_req, _: serde_json::Map<String, Value>| {
                    let ids = paseo_core::lock(&shared).clone();
                    async move {
                        let list: Vec<Value> = ids
                            .iter()
                            .map(|id| json!({"id": id, "name": id, "reachable": true}))
                            .collect();
                        Ok(json!(list))
                    }
                },
            );
        })
        .await?;
        paseo_core::lock(&ids).push(ctx.host_id.clone());
        hosts.push((dir, ctx));
    }
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let all: Vec<Ctx> = hosts.iter().map(|(_, c)| c.clone()).collect();
    for c in &all {
        c.set_router(Arc::new(MeshRouter {
            hosts: all.clone(),
            calls: calls.clone(),
        }));
    }
    let a = &all[0];
    let infos = futures::future::join_all(
        (0..5).map(|_| a.call_local(client(), "host.info", json!({}), None, None)),
    )
    .await;
    for i in infos {
        assert!(
            !i?["capabilities"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .contains(&json!("dictation"))
        );
    }
    let made = paseo_core::lock(&calls).clone();
    assert!(
        made.iter().all(|c| c.ends_with(" groq.key.own")),
        "{made:?}"
    );
    assert_eq!(
        made.len(),
        2,
        "one shared lookup, one call per peer: {made:?}"
    );

    // A peer stores a key: a host with no cached answer finds it.
    all[2]
        .call_local(client(), "groq.key.set", json!({"key": SECRET}), None, None)
        .await?;
    assert!(all[1].capabilities().await.iter().any(|c| c == "dictation"));
    Ok(())
}

/// `hosts[0]` creates a cluster, the rest join it, and every host sees all
/// of them reachable.
async fn form_cluster(hosts: &[&ClusterHost]) -> anyhow::Result<()> {
    let first = hosts.first().ok_or_else(|| anyhow::anyhow!("no hosts"))?;
    call(
        first,
        "cluster.create",
        json!({"name": "home", "address": first.url}),
    )
    .await?;
    for h in &hosts[1..] {
        let code = call(first, "cluster.invite", Value::Null).await?["code"].clone();
        call(
            h,
            "cluster.join",
            json!({"code": code, "self_address": h.url}),
        )
        .await?;
    }
    for _ in 0..400 {
        let mut ok = true;
        for h in hosts {
            let list = call(h, "host.list", Value::Null).await?;
            let list = list.as_array().cloned().unwrap_or_default();
            ok &= list.len() == hosts.len() && list.iter().all(|x| x["reachable"] == json!(true));
        }
        if ok {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("cluster never became reachable")
}

/// Spec 7.1 over a real three-host cluster: a host without a key and with
/// `[dictation] via_host` set forwards the finished clip to that host, which
/// transcribes it with its own key. Another keyed host, the one a peer search
/// would pick first, is passed over. The client only talks to the keyless host.
#[tokio::test]
async fn dictation_forwards_through_via_host() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let keyed = |key: &str| {
        format!(
            "[dictation]\nurl = \"{url}/openai/v1/audio/transcriptions\"\napi_key = \"{key}\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
        )
    };
    let one = (cluster_host("one", &keyed("gsk_one")).await?, "gsk_one");
    let two = (cluster_host("two", &keyed("gsk_two")).await?, "gsk_two");
    // Peers are searched in host id order: forward to the later one.
    let ((decoy, _), (target, target_key)) = if one.0.ctx.host_id < two.0.ctx.host_id {
        (one, two)
    } else {
        (two, one)
    };
    let keyless = cluster_host(
        "keyless",
        &format!(
            "[dictation]\nurl = \"{url}/must-not-be-called\"\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\nvia_host = \"{}\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n",
            target.ctx.host_id
        ),
    )
    .await?;
    form_cluster(&[&decoy, &target, &keyless]).await?;
    // The decoy comes first in a peer search, so only `via_host` reaches the target.
    let listed = call(&keyless, "host.list", Value::Null).await?;
    let peers: Vec<&str> = listed
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h["id"].as_str())
                .filter(|id| *id != keyless.ctx.host_id)
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        peers,
        vec![decoy.ctx.host_id.as_str(), target.ctx.host_id.as_str()],
        "peer search order"
    );

    let (_, token) = keyless.ctx.auth.issue_client("test").await?;
    let ws = Client::connect(&keyless.url, &token).await?;
    assert!(
        ws.welcome.capabilities.iter().any(|c| c == "dictation"),
        "{:?}",
        ws.welcome.capabilities
    );
    let s = ws
        .call("dictation.start", json!({"mime": "audio/ogg"}), None)
        .await?;
    let channel = s["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    ws.upload(channel, Bytes::from_static(b"OggS-via-"), false)
        .await?;
    ws.upload(channel, Bytes::from_static(b"host"), true)
        .await?;
    let r = ws
        .call("dictation.finish", json!({"session": s["session"]}), None)
        .await?;
    assert_eq!(r, json!({"text": "hello world"}));

    let all = hits_of(&hits);
    assert_eq!(all.len(), 1, "one upstream request: {all:?}");
    let hit = &all[0];
    assert_eq!(hit.path, "/openai/v1/audio/transcriptions", "peer's url");
    let expected = format!("Bearer {target_key}");
    assert_eq!(
        hit.headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(expected.as_str()),
        "the via_host target's key"
    );
    let body = String::from_utf8_lossy(&hit.body);
    assert!(
        body.contains("OggS-via-host"),
        "whole clip forwarded: {body}"
    );
    assert!(body.contains("filename=\"audio.ogg\""), "mime kept: {body}");
    ws.close();
    Ok(())
}

#[tokio::test]
async fn a_firing_while_the_agent_has_a_turn_in_flight_is_skipped_and_recorded()
-> anyhow::Result<()> {
    let status = std::sync::Arc::new(std::sync::Mutex::new("running"));
    let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        let status = status.clone();
        reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), move |_, p: WatchParams| {
            let status = status.clone();
            async move {
                let now = *paseo_core::lock(&status);
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Busy target",
                    "status": now, "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                }))
            }
        });
        reg.method("agent.wait", MethodOpts::agent("Wait for agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Busy target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
        reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), |_, _: Value| async move {
            Ok(turn_page(Some("prm_1"), true))
        });
        reg.method("agent.queue_prompt", MethodOpts::internal("Queue test prompt"), move |_, p: Value| {
            let sent = sent.clone();
            async move {
                sent.send(p).map_err(paseo_core::internal)?;
                Ok(json!({"prompt": "prm_1"}))
            }
        });
    })
    .await?;
    let call = |method, params| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let schedule = call(
        "schedule.create",
        json!({
            "name": "Review", "prompt": "Check the queue",
            "cadence": {"type": "every", "every_ms": 1000},
            "target": {"kind": "agent", "agent_id": "agt_1"}, "max_runs": 2
        }),
    )
    .await?;

    // The first firing lands while the turn runs (say, held open by a question): nothing is queued.
    let logs = wait_for_runs(&call, &schedule["id"], 1).await?;
    assert_eq!(logs[0]["status"], "failed");
    assert_eq!(logs[0]["detail"], "Agent agt_1 already has an active run");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), prompts.recv())
            .await
            .is_err(),
        "a firing during a turn queues no prompt"
    );

    // Once the turn ends, the next firing queues its prompt.
    *paseo_core::lock(&status) = "idle";
    let queued = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
        .await?
        .expect("a prompt arrives after the turn ends");
    assert_eq!(queued["sender"], "schedule:Review");
    Ok(())
}

/// A run still `running` when the daemon starts was cut short by the
/// restart: it is `interrupted`, in TS's words, and stays one row with that
/// status across later restarts.
#[tokio::test(flavor = "current_thread")]
async fn startup_marks_a_running_run_interrupted_once() -> anyhow::Result<()> {
    let db = Db::open_in_memory()?;
    let (_dir, _ctx) = daemon_on(NO_KEYS, db.clone()).await?;
    db.call(|c| {
        c.execute(
            r#"INSERT INTO schedules(id, name, target, heartbeat, definition, next_at)
             VALUES ('sch_1', 'Cut', '{"kind":"agent","agent_id":"agt_1"}', 0, ?1, ?2)"#,
            rusqlite::params![
                json!({
                    "name": "Cut", "prompt": "Check in",
                    "cadence": {"type": "every", "every_ms": 3_600_000},
                    "target": {"kind": "agent", "agent_id": "agt_1"},
                })
                .to_string(),
                i64::MAX,
            ],
        )?;
        c.execute(
            "INSERT INTO schedule_runs(id, schedule_id, started_at, status) VALUES ('run_1', 'sch_1', 1, 'running')",
            [],
        )?;
        Ok(())
    })
    .await?;
    for _ in 0..2 {
        let (_dir, ctx) = daemon_on(NO_KEYS, db.clone()).await?;
        paseo_extras::start(&ctx).await?;
        let logs = ctx
            .call_local(
                client(),
                "schedule.logs",
                json!({"id": "sch_1"}),
                None,
                None,
            )
            .await?;
        let runs = logs["runs"].as_array().cloned().unwrap_or_default();
        assert_eq!(runs.len(), 1, "{logs}");
        assert_eq!(runs[0]["id"], "run_1");
        assert_eq!(runs[0]["status"], "interrupted");
        assert_eq!(
            runs[0]["detail"],
            "Daemon restarted before the scheduled run completed"
        );
    }
    Ok(())
}

/// A heartbeat due while the daemon was off runs once at startup, however many
/// times it was due. A schedule skips those runs, as in TS.
#[tokio::test]
async fn startup_runs_a_missed_heartbeat_once_and_skips_missed_schedules() -> anyhow::Result<()> {
    const HOUR: i64 = 3_600_000;
    let db = Db::open_in_memory()?;
    let (_dir, _ctx) = daemon_on(NO_KEYS, db.clone()).await?;
    let now = paseo_core::ids::now_ms();
    db.call(move |c| {
        for (id, heartbeat, paused, expires_at) in [
            ("beat", 1, 0, None),
            ("paused", 1, 1, None),
            ("expired", 1, 0, Some(now - HOUR)),
            ("plain", 0, 0, None),
        ] {
            c.execute(
                r#"INSERT INTO schedules(id, name, target, heartbeat, paused, definition, next_at)
                 VALUES (?1, ?1, '{"kind":"agent","agent_id":"agt_1"}', ?2, ?3, ?4, ?5)"#,
                rusqlite::params![
                    id,
                    heartbeat,
                    paused,
                    json!({
                        "name": id, "prompt": "Check in", "expires_at": expires_at,
                        "cadence": {"type": "every", "every_ms": HOUR},
                        "target": {"kind": "agent", "agent_id": "agt_1"},
                    })
                    .to_string(),
                    now - 5 * HOUR,
                ],
            )?;
        }
        Ok(())
    })
    .await?;
    let (_dir, ctx) = daemon_on(NO_KEYS, db.clone()).await?;
    paseo_extras::start(&ctx).await?;
    let row = |id: &'static str| {
        db.call(move |c| {
            Ok(c.query_row(
                "SELECT runs, next_at FROM schedules WHERE id=?1",
                [id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
            )?)
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while row("beat").await?.0 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    // Long enough for a second firing, had one been left over.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (runs, next) = row("beat").await?;
    assert_eq!(runs, 1);
    assert!(next.is_some_and(|at| at >= now + HOUR), "{next:?}");
    assert_eq!(row("paused").await?.0, 0);
    assert_eq!(row("expired").await?, (0, None));
    let (runs, next) = row("plain").await?;
    assert_eq!(runs, 0);
    assert!(next.is_some_and(|at| at > now), "{next:?}");
    Ok(())
}

/// As TS, an agent-target run (a heartbeat too) lasts the agent's turn: it
/// succeeds when the turn ends cleanly and fails when the agent stops on a
/// permission or ends in error. A run waiting on its turn holds up no other
/// schedule.
#[tokio::test]
async fn agent_target_runs_wait_for_the_turn_and_fail_like_workspace_runs() -> anyhow::Result<()> {
    // What `agent.wait` answers for each agent; `agt_slow` waits for the gate.
    let ends: Arc<Mutex<std::collections::HashMap<String, &'static str>>> = Arc::default();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (_dir, ctx) = daemon(NO_KEYS, {
        let (ends, gate) = (ends.clone(), gate.clone());
        move |reg| {
            reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Target",
                    "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                }))
            });
            reg.method("agent.queue_prompt", MethodOpts::internal("Queue test prompt"), |_, _: Value| async move {
                Ok(json!({"prompt": "prm_1"}))
            });
            reg.method("agent.timeline.get", MethodOpts::internal("Fake timeline"), |_, _: Value| async move {
                Ok(json!([{"kind": "assistant_message", "data": {"text": "Out of credits"}}]))
            });
            reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
                Ok(match p.id.as_str() {
                    // A paused queue: only an earlier prompt's turn is in the timeline.
                    "agt_queued" => turn_page(Some("prm_earlier"), true),
                    // `agent.wait` gave up while the run's turn still runs.
                    "agt_long" => turn_page(Some("prm_1"), false),
                    "agt_cancelled" => turn_page_ending(Some("prm_1"), "cancelled"),
                    "agt_interrupted" => turn_page_ending(Some("prm_1"), "interrupted"),
                    _ => turn_page(Some("prm_1"), true),
                })
            });
            reg.method("agent.wait", MethodOpts::agent("Wait for agent").permission(Permission::WorkspaceRead), move |_, p: WatchParams| {
                let (ends, gate) = (ends.clone(), gate.clone());
                async move {
                    if p.id == "agt_slow" {
                        gate.acquire().await.map_err(paseo_core::internal)?.forget();
                    }
                    let status = paseo_core::lock(&ends).get(&p.id).copied().unwrap_or("idle");
                    Ok(json!({
                        "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Target",
                        "status": status, "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                    }))
                }
            });
        }
    })
    .await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let make = |name: &'static str, agent: &'static str, every_ms: u64| async move {
        call(
            "schedule.create",
            json!({
                "name": name, "prompt": "Check in",
                "cadence": {"type": "every", "every_ms": every_ms},
                "target": {"kind": "agent", "agent_id": agent},
            }),
        )
        .await
    };
    let latest = |id: Value| async move {
        anyhow::Ok(call("schedule.logs", json!({ "id": id })).await?["runs"][0].clone())
    };

    let clean = make("Clean", "agt_ok", 3_600_000).await?;
    let ran = call("schedule.run_once", json!({"id": clean["id"]})).await?;
    let run = latest(clean["id"].clone()).await?;
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["detail"], "prm_1");
    assert_eq!(ran["runs"], 1);

    paseo_core::lock(&ends).insert("agt_ask".into(), "blocked");
    let asks = make("Asks", "agt_ask", 3_600_000).await?;
    let ran = call("schedule.run_once", json!({"id": asks["id"]})).await?;
    let run = latest(asks["id"].clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(
        run["detail"],
        "Scheduled agent agt_ask is waiting for permission"
    );
    assert!(
        ran["next_at"].is_i64(),
        "a failed run does not end the schedule"
    );

    paseo_core::lock(&ends).insert("agt_err".into(), "error");
    let broke = make("Broke", "agt_err", 3_600_000).await?;
    call("schedule.run_once", json!({"id": broke["id"]})).await?;
    let run = latest(broke["id"].clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["detail"], "Out of credits");

    // Succeeded needs the run's turn_end. A prompt still queued (a paused
    // queue) or a turn still running when `agent.wait` gives up is `sent`.
    let queued = make("Queued", "agt_queued", 3_600_000).await?;
    call("schedule.run_once", json!({"id": queued["id"]})).await?;
    let run = latest(queued["id"].clone()).await?;
    assert_eq!(run["status"], "sent");
    assert_eq!(run["detail"], "prm_1");
    paseo_core::lock(&ends).insert("agt_long".into(), "running");
    let long = make("Long", "agt_long", 3_600_000).await?;
    call("schedule.run_once", json!({"id": long["id"]})).await?;
    assert_eq!(latest(long["id"].clone()).await?["status"], "sent");
    // TS checks cancellation only for new-agent runs: an agent-target run
    // whose turn was cancelled still succeeded.
    let stopped = make("Stopped", "agt_cancelled", 3_600_000).await?;
    call("schedule.run_once", json!({"id": stopped["id"]})).await?;
    assert_eq!(latest(stopped["id"].clone()).await?["status"], "succeeded");
    // A turn the agent runtime's restart interrupted makes the run
    // `interrupted` for this target too; the schedule goes on.
    let cut = make("Cut", "agt_interrupted", 3_600_000).await?;
    let ran = call("schedule.run_once", json!({"id": cut["id"]})).await?;
    let run = latest(cut["id"].clone()).await?;
    assert_eq!(run["status"], "interrupted");
    assert_eq!(
        run["detail"],
        "Daemon restarted before the scheduled run completed"
    );
    assert!(ran["next_at"].is_i64());

    // A heartbeat whose turn is still running holds up neither the tick nor other schedules.
    let owner = Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: "agt_slow".into(),
        workspace_id: "wks_1".into(),
        name: "agt_slow".into(),
        account_id: None,
        grants: None,
    };
    let slow = ctx
        .call_local(
            owner,
            "heartbeat.create",
            json!({"name": "Slow", "prompt": "Check in", "every_ms": 1000}),
            None,
            None,
        )
        .await?;
    let quick = make("Quick", "agt_quick", 1000).await?;
    let quick_runs = wait_for_runs(&call, &quick["id"], 2).await?;
    assert!(quick_runs.iter().all(|r| r["status"] == "succeeded"));
    let slow_runs = wait_for_runs(&call, &slow["id"], 1).await?;
    assert_eq!(slow_runs.len(), 1, "one run at a time per schedule");
    assert_eq!(slow_runs[0]["status"], "running");
    let first = slow_runs[0]["id"].clone();
    gate.add_permits(1);
    let mut status = Value::Null;
    for _ in 0..100 {
        let runs = call("schedule.logs", json!({ "id": slow["id"] })).await?;
        status = runs["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|r| r["id"] == first))
            .map_or(Value::Null, |r| r["status"].clone());
        if status != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, "succeeded");
    gate.add_permits(100);
    ctx.cancel.cancel();
    Ok(())
}

/// An `agent.timeline.page` answer: the run's user message (carrying
/// `prompt`, when given), then its `turn_end` when `ended`.
fn turn_page(prompt: Option<&str>, ended: bool) -> Value {
    if ended {
        return turn_page_ending(prompt, "end_turn");
    }
    json!({
        "items": [{
            "index": 0, "kind": "user_message",
            "data": {"text": "Check in", "prompt": prompt},
        }],
        "has_more": false,
    })
}

/// [`turn_page`] for a turn that ended with `reason`.
fn turn_page_ending(prompt: Option<&str>, reason: &str) -> Value {
    json!({
        "items": [
            {"index": 0, "kind": "user_message", "data": {"text": "Check in", "prompt": prompt}},
            {"index": 1, "kind": "turn_end", "data": {"reason": reason}},
        ],
        "has_more": false,
    })
}

/// Polls `schedule.logs` until it holds `n` runs; returns them.
async fn wait_for_runs<F, Fut>(call: &F, id: &Value, n: usize) -> anyhow::Result<Vec<Value>>
where
    F: Fn(&'static str, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, paseo_core::ApiError>>,
{
    for _ in 0..100 {
        let logs = call("schedule.logs", json!({ "id": id })).await?;
        if logs["runs"].as_array().map_or(0, Vec::len) >= n {
            return Ok(logs["runs"].as_array().cloned().unwrap_or_default());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("no run recorded")
}

#[tokio::test]
async fn run_once_dispatches_now_and_keeps_the_cadence() -> anyhow::Result<()> {
    let (sent, mut prompts) = tokio::sync::mpsc::unbounded_channel();
    let (started, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (_dir, ctx) = daemon(NO_KEYS, {
        let gate = gate.clone();
        move |reg| {
            reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                    "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                }))
            });
            reg.method("agent.wait", MethodOpts::agent("Wait for agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                    "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                }))
            });
            reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), |_, _: Value| async move {
                Ok(turn_page(Some("prm_1"), true))
            });
            reg.method("agent.queue_prompt", MethodOpts::internal("Queue test prompt"), move |_, p: Value| {
                let (sent, gate, started) = (sent.clone(), gate.clone(), started.clone());
                async move {
                    started.send(()).map_err(paseo_core::internal)?;
                    gate.acquire().await.map_err(paseo_core::internal)?.forget();
                    sent.send(p).map_err(paseo_core::internal)?;
                    Ok(json!({"prompt": "prm_1"}))
                }
            });
        }
    })
    .await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let schedule = call(
        "schedule.create",
        json!({
            "name": "Nightly", "prompt": "Check the queue",
            "cadence": {"type": "every", "every_ms": 3_600_000},
            "target": {"kind": "agent", "agent_id": "agt_1"}, "max_runs": 5
        }),
    )
    .await?;
    let id = schedule["id"].clone();
    let next_at = schedule["next_at"].clone();
    call("schedule.pause", json!({"id": id, "paused": true})).await?;

    let running = tokio::spawn({
        let ctx = ctx.clone();
        let id = id.clone();
        async move {
            ctx.call_local(client(), "schedule.run_once", json!({"id": id}), None, None)
                .await
        }
    });
    started_rx.recv().await.expect("the manual run dispatches");
    let conflict = call("schedule.run_once", json!({"id": id}))
        .await
        .expect_err("a second run waits for the first");
    assert_eq!(conflict.code, "conflict");

    gate.add_permits(1);
    let ran = running.await??;
    assert_eq!(ran["runs"], 1);
    assert_eq!(
        ran["paused"], true,
        "a manual run does not resume a paused schedule"
    );
    assert_eq!(
        ran["next_at"], next_at,
        "a manual run does not move the cadence"
    );
    let prompt = tokio::time::timeout(Duration::from_secs(5), prompts.recv())
        .await?
        .expect("a prompt arrives");
    assert_eq!(prompt["sender"], "schedule:Nightly");
    let runs = call("schedule.logs", json!({"id": id})).await?;
    assert_eq!(runs["runs"][0]["status"], "succeeded");

    let missing = call("schedule.run_once", json!({"id": "sch_missing"}))
        .await
        .expect_err("unknown schedules are reported");
    assert_eq!(missing.code, "not_found");
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn update_changes_the_definition_and_keeps_runs_and_pause() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
            Ok(json!({
                "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Scheduled target",
                "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
            }))
        });
    })
    .await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let make = |name: &'static str| async move {
        call(
            "schedule.create",
            json!({
                "name": name, "prompt": "Check",
                "cadence": {"type": "every", "every_ms": 3_600_000},
                "target": {"kind": "agent", "agent_id": "agt_1"}
            }),
        )
        .await
    };
    let first = make("Daily").await?;
    make("Other").await?;
    call("schedule.pause", json!({"id": first["id"], "paused": true})).await?;

    let updated = call(
        "schedule.update",
        json!({
            "id": first["id"], "name": "Hourly", "prompt": "Check again",
            "cadence": {"type": "every", "every_ms": 60_000}, "max_runs": 3
        }),
    )
    .await?;
    assert_eq!(updated["definition"]["name"], "Hourly");
    assert_eq!(updated["definition"]["prompt"], "Check again");
    assert_eq!(updated["definition"]["max_runs"], 3);
    assert_eq!(updated["paused"], true, "an update keeps the pause");
    let clear = call(
        "schedule.update",
        json!({"id": first["id"], "max_runs": null}),
    )
    .await?;
    assert_eq!(clear["definition"]["max_runs"], Value::Null);

    let clash = call(
        "schedule.update",
        json!({"id": first["id"], "name": "Other"}),
    )
    .await
    .expect_err("names stay unique per target");
    assert_eq!(clash.code, "conflict");
    let missing = call("schedule.update", json!({"id": "sch_missing", "name": "x"}))
        .await
        .expect_err("unknown schedules are reported");
    assert_eq!(missing.code, "not_found");
    ctx.cancel.cancel();
    Ok(())
}

/// What the fake agent and workspace methods saw, and how they answer.
#[derive(Default)]
struct RunWorld {
    calls: Vec<(String, Value)>,
    /// `agent.get` status for every agent.
    status: &'static str,
    fail_create: bool,
    refuse_archive: bool,
    /// `agent.timeline.get` answers with this assistant message, or fails.
    reply: Option<&'static str>,
    /// The run's turn has no `turn_end` yet (`agent.wait` gave up).
    open_turn: bool,
    /// The run's `turn_end` reason, when not `end_turn`.
    end_reason: Option<&'static str>,
    workspaces_made: usize,
    agents_made: usize,
}

/// TS's per-run isolation: a `jj` target gets a new workspace per run from
/// the target's project, `archive_on_finish` (default true) archives it with
/// its agent, a refused archive goes in the run log, and a local run archives
/// only its agent.
#[tokio::test]
async fn isolated_runs_get_their_own_workspace_and_archive_it_when_they_end() -> anyhow::Result<()>
{
    let world = Arc::new(Mutex::new(RunWorld {
        status: "idle",
        ..Default::default()
    }));
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        let w = world.clone();
        reg.method("workspace.create", MethodOpts::agent("Fake create").permission(Permission::WorkspaceManage), move |_, p: Value| {
            let w = w.clone();
            async move {
                let mut w = paseo_core::lock(&w);
                w.calls.push(("workspace.create".into(), p.clone()));
                w.workspaces_made += 1;
                let n = w.workspaces_made;
                Ok(json!({
                    "id": format!("wks_run{n}"), "project_id": p["project_id"], "kind": "added",
                    "path": format!("/tmp/run{n}"), "title": p["title"], "archived": false,
                    "created_by_daemon": true, "created_at": 0,
                }))
            }
        });
        let w = world.clone();
        reg.method("workspace.archive", MethodOpts::internal("Fake archive"), move |_, p: Value| {
            let w = w.clone();
            async move {
                let mut w = paseo_core::lock(&w);
                w.calls.push(("workspace.archive".into(), p.clone()));
                if w.refuse_archive {
                    return Err(paseo_core::ApiError::conflict("nested checkout would be lost"));
                }
                Ok(json!({}))
            }
        });
        let w = world.clone();
        reg.method("agent.create", MethodOpts::agent("Fake agent").permission(Permission::WorkspaceWrite), move |_, p: Value| {
            let w = w.clone();
            async move {
                let mut w = paseo_core::lock(&w);
                w.calls.push(("agent.create".into(), p.clone()));
                if w.fail_create {
                    return Err(paseo_core::ApiError::bad_request("provider misconfigured"));
                }
                w.agents_made += 1;
                let n = w.agents_made;
                Ok(json!({
                    "id": format!("agt_run{n}"), "workspace_id": p["workspace_id"], "provider": "fake",
                    "title": p["title"], "status": "running", "created_at": 0, "updated_at": 0, "archived": false
                }))
            }
        });
        let w = world.clone();
        reg.method("agent.timeline.get", MethodOpts::internal("Fake timeline"), move |_, p: Value| {
            let w = w.clone();
            async move {
                let mut w = paseo_core::lock(&w);
                w.calls.push(("agent.timeline.get".into(), p.clone()));
                let Some(text) = w.reply else {
                    return Err(paseo_core::ApiError::not_found("no timeline"));
                };
                Ok(json!([
                    {"kind": "assistant_message", "data": {"text": text}},
                    {"kind": "error", "data": {"message": "boom"}},
                ]))
            }
        });
        let w = world.clone();
        reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), move |_, _: Value| {
            let w = w.clone();
            async move {
                let w = paseo_core::lock(&w);
                Ok(if w.open_turn {
                    turn_page(None, false)
                } else {
                    turn_page_ending(None, w.end_reason.unwrap_or("end_turn"))
                })
            }
        });
        for method in ["agent.get", "agent.wait", "agent.archive"] {
            let w = world.clone();
            reg.method(method, MethodOpts::internal("Fake agent"), move |_, p: Value| {
                let w = w.clone();
                async move {
                    let mut w = paseo_core::lock(&w);
                    w.calls.push((method.into(), p.clone()));
                    Ok(json!({
                        "id": p["id"], "workspace_id": "wks_1", "provider": "fake", "title": "Run",
                        "status": w.status, "created_at": 0, "updated_at": 0, "archived": false
                    }))
                }
            });
        }
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let take = || std::mem::take(&mut paseo_core::lock(&world).calls);
    let methods =
        |calls: &[(String, Value)]| calls.iter().map(|(m, _)| m.clone()).collect::<Vec<_>>();
    let def = |name: &str, target: Value| {
        json!({
            "name": name, "prompt": "Tidy up",
            "cadence": {"type": "every", "every_ms": 3_600_000}, "target": target,
        })
    };
    let latest = |id: Value| async move {
        let logs = call("schedule.logs", json!({ "id": id })).await?;
        anyhow::Ok(logs["runs"][0].clone())
    };

    // TS's `worktree` is accepted and stored as `jj`; archive_on_finish is left unset.
    let nightly = call(
        "schedule.create",
        def(
            "Nightly",
            json!({"kind": "workspace", "workspace_id": "wks_1", "provider": "fake", "isolation": "worktree"}),
        ),
    )
    .await?;
    assert_eq!(nightly["definition"]["target"]["isolation"], "jj");
    assert_eq!(
        nightly["definition"]["target"].get("archive_on_finish"),
        None
    );
    let id = nightly["id"].clone();

    call("schedule.run_once", json!({ "id": id })).await?;
    let calls = take();
    assert_eq!(
        methods(&calls),
        [
            "workspace.create",
            "agent.create",
            "agent.wait",
            "agent.get",
            "workspace.archive"
        ]
    );
    let run = latest(id.clone()).await?;
    assert_eq!(
        calls[0].1["project_id"], "prj_1",
        "from the target's project"
    );
    assert_eq!(calls[0].1["title"], "Nightly");
    assert_eq!(
        calls[0].1["op"], run["id"],
        "a retried create returns the same workspace"
    );
    assert_eq!(
        calls[0].1.get("on"),
        None,
        "workspace.create starts on trunk()"
    );
    assert_eq!(calls[1].1["workspace_id"], "wks_run1");
    assert_eq!(
        calls[0].1["background"], true,
        "an unattended run's workspace is background by default"
    );
    assert_eq!(calls[1].1["background"], true, "and so is the run's agent");
    assert_eq!(calls[4].1["id"], "wks_run1");
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["workspace_id"], "wks_run1");
    assert_eq!(run["agent_id"], "agt_run1");
    assert_eq!(run["detail"], Value::Null);

    // A refused workspace archive is recorded, not forced.
    paseo_core::lock(&world).refuse_archive = true;
    call("schedule.run_once", json!({ "id": id })).await?;
    take();
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "succeeded");
    assert_eq!(
        run["detail"],
        "Workspace wks_run2 stayed active: nested checkout would be lost"
    );
    paseo_core::lock(&world).refuse_archive = false;

    // An agent still waiting on a question keeps its agent and workspace, and
    // the run failed, as on TS.
    paseo_core::lock(&world).status = "blocked";
    call("schedule.run_once", json!({ "id": id })).await?;
    assert!(!methods(&take()).contains(&"workspace.archive".to_string()));
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(
        run["detail"],
        "Scheduled agent agt_run3 is waiting for permission. \
         Kept agent agt_run3 and workspace wks_run3: the agent is still blocked"
    );
    paseo_core::lock(&world).status = "idle";

    // An agent that ended in error failed the run with its last reply; its
    // workspace is archived as after any finished run.
    paseo_core::lock(&world).status = "error";
    paseo_core::lock(&world).reply = Some("The build broke");
    call("schedule.run_once", json!({ "id": id })).await?;
    let calls = take();
    assert_eq!(
        methods(&calls),
        [
            "workspace.create",
            "agent.create",
            "agent.wait",
            "agent.timeline.get",
            "agent.get",
            "workspace.archive"
        ]
    );
    assert_eq!(calls[3].1["id"], "agt_run4");
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["detail"], "The build broke");
    assert_eq!(run["agent_id"], "agt_run4");
    // Without a reply the error is TS's generic one.
    paseo_core::lock(&world).reply = None;
    let after = call("schedule.run_once", json!({ "id": id })).await?;
    take();
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["detail"], "Scheduled agent agt_run5 failed");
    // Failed runs count toward max_runs and leave the schedule active.
    assert_eq!(after["runs"], 5);
    assert!(after["next_at"].is_i64(), "a failed run does not end it");

    // `agent.wait` gave up while the turn still runs: handed off, outcome
    // unknown, and the busy agent keeps its workspace.
    paseo_core::lock(&world).status = "running";
    paseo_core::lock(&world).open_turn = true;
    call("schedule.run_once", json!({ "id": id })).await?;
    take();
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "sent");
    assert_eq!(
        run["detail"],
        "Kept agent agt_run6 and workspace wks_run6: the agent is still running"
    );
    paseo_core::lock(&world).open_turn = false;
    paseo_core::lock(&world).status = "idle";

    // Turned off, each run keeps its own workspace and agent.
    let updated = call(
        "schedule.update",
        json!({"id": id, "archive_on_finish": false}),
    )
    .await?;
    assert_eq!(updated["definition"]["target"]["archive_on_finish"], false);
    call("schedule.run_once", json!({ "id": id })).await?;
    assert_eq!(
        methods(&take()),
        ["workspace.create", "agent.create", "agent.wait"]
    );
    assert_eq!(latest(id.clone()).await?["workspace_id"], "wks_run7");

    // A repeated create that leaves archive_on_finish out keeps the stored choice, as on TS.
    let again = call(
        "schedule.create",
        def(
            "Nightly",
            json!({"kind": "workspace", "workspace_id": "wks_1", "provider": "fake", "isolation": "jj"}),
        ),
    )
    .await?;
    assert_eq!(again["id"], id);
    assert_eq!(again["definition"]["target"]["archive_on_finish"], false);

    // A run whose agent never started archives its workspace anyway.
    paseo_core::lock(&world).fail_create = true;
    let err = call("schedule.run_once", json!({ "id": id })).await;
    assert!(err.is_ok(), "run_once reports the run in the log");
    let calls = take();
    assert_eq!(
        methods(&calls),
        ["workspace.create", "agent.create", "workspace.archive"]
    );
    let run = latest(id.clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["detail"], "provider misconfigured");
    assert_eq!(run["workspace_id"], "wks_run8");
    assert_eq!(run.get("agent_id"), None);
    paseo_core::lock(&world).fail_create = false;

    // Local runs share the target workspace, which is never archived; the agent is.
    let local = call(
        "schedule.create",
        def(
            "Shared",
            json!({"kind": "workspace", "workspace_id": "wks_1", "provider": "fake"}),
        ),
    )
    .await?;
    assert_eq!(local["definition"]["target"]["isolation"], "local");
    call("schedule.run_once", json!({ "id": local["id"] })).await?;
    let calls = take();
    assert_eq!(
        methods(&calls),
        ["agent.create", "agent.wait", "agent.get", "agent.archive"]
    );
    assert_eq!(calls[0].1["workspace_id"], "wks_1");
    let run = latest(local["id"].clone()).await?;
    assert_eq!(run["workspace_id"], "wks_1");

    // A run whose agent's turn was cancelled failed, as TS fails a canceled
    // new-agent run, and its agent is archived as after any finished run.
    paseo_core::lock(&world).end_reason = Some("cancelled");
    call("schedule.run_once", json!({ "id": local["id"] })).await?;
    assert_eq!(
        methods(&take()),
        ["agent.create", "agent.wait", "agent.get", "agent.archive"]
    );
    let run = latest(local["id"].clone()).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(run["detail"], "Scheduled agent agt_run9 was canceled");
    // A turn the agent runtime's restart interrupted is `interrupted`, in
    // TS's words for a run a restart cut short, and its agent is archived.
    paseo_core::lock(&world).end_reason = Some("interrupted");
    call("schedule.run_once", json!({ "id": local["id"] })).await?;
    assert_eq!(
        methods(&take()),
        ["agent.create", "agent.wait", "agent.get", "agent.archive"]
    );
    let run = latest(local["id"].clone()).await?;
    assert_eq!(run["status"], "interrupted");
    assert_eq!(
        run["detail"],
        "Daemon restarted before the scheduled run completed"
    );
    paseo_core::lock(&world).end_reason = None;

    let updated = call(
        "schedule.update",
        json!({"id": local["id"], "isolation": "jj"}),
    )
    .await?;
    assert_eq!(updated["definition"]["target"]["isolation"], "jj");

    // Isolation belongs to workspace targets.
    let on_agent = call(
        "schedule.create",
        def("Ping", json!({"kind": "agent", "agent_id": "agt_1"})),
    )
    .await?;
    let err = call(
        "schedule.update",
        json!({"id": on_agent["id"], "isolation": "jj"}),
    )
    .await
    .expect_err("agent targets have no workspace");
    assert_eq!(err.code, "bad_request");
    ctx.cancel.cancel();
    Ok(())
}

/// An unattended run's workspace and agent are background; a schedule that says `background:
/// false` makes them visible. Both creates carry the value.
#[tokio::test]
async fn unattended_runs_are_background_unless_the_schedule_says_otherwise() -> anyhow::Result<()> {
    let made = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        let m = made.clone();
        reg.method(
            "workspace.create",
            MethodOpts::agent("Fake create").permission(Permission::WorkspaceManage),
            move |_, p: Value| {
                let m = m.clone();
                async move {
                    paseo_core::lock(&m).push(("workspace.create".into(), p.clone()));
                    Ok(json!({
                        "id": "wks_bg", "project_id": p["project_id"], "kind": "added",
                        "path": "/tmp/bg", "title": p["title"], "archived": false,
                        "created_by_daemon": true, "created_at": 0,
                    }))
                }
            },
        );
        let m = made.clone();
        reg.method(
            "agent.create",
            MethodOpts::agent("Fake agent").permission(Permission::WorkspaceWrite),
            move |_, p: Value| {
                let m = m.clone();
                async move {
                    paseo_core::lock(&m).push(("agent.create".into(), p.clone()));
                    Ok(json!({
                        "id": "agt_bg", "workspace_id": p["workspace_id"], "provider": "fake",
                        "title": "Run", "status": "idle", "created_at": 0, "updated_at": 0,
                        "archived": false,
                    }))
                }
            },
        );
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let take = || std::mem::take(&mut *paseo_core::lock(&made));
    let def = |name: &str, background: Option<bool>| {
        let mut target = json!({
            "kind": "workspace", "workspace_id": "wks_1", "provider": "fake", "isolation": "jj",
        });
        if let Some(bg) = background {
            target["background"] = json!(bg);
        }
        json!({
            "name": name, "prompt": "Tidy up",
            "cadence": {"type": "every", "every_ms": 3_600_000}, "target": target,
        })
    };

    let nightly = call("schedule.create", def("Nightly", None)).await?;
    call("schedule.run_once", json!({ "id": nightly["id"].clone() })).await?;
    let unattended = take();
    assert_eq!(unattended[0].0, "workspace.create");
    assert_eq!(unattended[0].1["background"], true);
    assert_eq!(unattended[1].0, "agent.create");
    assert_eq!(unattended[1].1["background"], true);
    // TS `unattended: true`: the provider's unattended mode, as the schedule names none.
    assert_eq!(unattended[1].1["unattended"], true);
    assert_eq!(unattended[1].1.get("mode"), None);

    // A named mode wins until it is cleared.
    let mut named = def("Named", None);
    named["target"]["mode"] = json!("plan");
    let named = call("schedule.create", named).await?;
    assert_eq!(named["definition"]["target"]["mode"], "plan");
    let id = named["id"].clone();
    call("schedule.run_once", json!({ "id": id })).await?;
    assert_eq!(take()[1].1["mode"], "plan");
    call("schedule.update", json!({"id": id, "mode": null})).await?;
    call("schedule.run_once", json!({ "id": id })).await?;
    assert_eq!(take()[1].1.get("mode"), None);

    let visible = call("schedule.create", def("Visible", Some(false))).await?;
    call("schedule.run_once", json!({ "id": visible["id"].clone() })).await?;
    let explicit = take();
    assert_eq!(explicit[0].1["background"], false, "explicit override");
    assert_eq!(explicit[1].1["background"], false, "explicit override");
    ctx.cancel.cancel();
    Ok(())
}

/// TS `buildCallerAgentScheduleConfig`, and "leaves schedules a constrained caller creates or
/// updates to its harness": an agent's schedule for its own provider keeps its mode, one for
/// another provider names none and so runs unattended, and any mode it names is stored.
#[tokio::test]
async fn an_agents_schedule_takes_its_mode_on_its_own_provider_only() -> anyhow::Result<()> {
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        // Agent ids are `<provider>:<mode>`.
        reg.method(
            "agent.get",
            MethodOpts::agent("Fake agent").permission(Permission::WorkspaceRead),
            |_, p: WatchParams| async move {
                let (provider, mode) = p.id.split_once(':').unwrap_or((&p.id, ""));
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": provider, "title": "A",
                    "status": "idle", "mode": mode, "archived": false,
                }))
            },
        );
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let call = |caller: Caller, method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(caller, method, params, None, None).await }
    };
    let agent = |id: &str| Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: id.into(),
        workspace_id: "wks_1".into(),
        name: id.into(),
        account_id: None,
        grants: None,
    };
    let def = |provider: &str, mode: Option<&str>| {
        json!({
            "name": format!("{provider} {mode:?}"), "prompt": "Tidy up",
            "cadence": {"type": "every", "every_ms": 3_600_000},
            "target": {"kind": "workspace", "workspace_id": "wks_1", "provider": provider, "mode": mode},
        })
    };
    let stored = |made: &Value| {
        let mode = made["definition"]["target"].get("mode");
        mode.and_then(Value::as_str).map(String::from)
    };
    for (caller, provider, mode, expected) in [
        ("claude:plan", "claude", None, Some("plan")),
        ("claude:plan", "", None, Some("plan")),
        ("claude:plan", "claude", Some(" "), Some("plan")),
        ("claude:", "claude", None, None),
        ("claude:plan", "codex", None, None),
        (
            "claude:plan",
            "codex",
            Some("full-access"),
            Some("full-access"),
        ),
        (
            "claude:plan",
            "claude",
            Some("bypassPermissions"),
            Some("bypassPermissions"),
        ),
    ] {
        let made = call(agent(caller), "schedule.create", def(provider, mode)).await?;
        let got = stored(&made);
        assert_eq!(got.as_deref(), expected, "{caller} {provider} {mode:?}");
    }

    let plan = call(agent("claude:plan"), "schedule.create", def("claude", None)).await?;
    for mode in [Some("bypassPermissions"), None] {
        let changed = call(
            agent("claude:plan"),
            "schedule.update",
            json!({"id": plan["id"], "mode": mode, "prompt": "Do this"}),
        )
        .await?;
        assert_eq!(stored(&changed).as_deref(), mode);
    }
    ctx.cancel.cancel();
    Ok(())
}

/// Upstream #14108: raising `max_runs` while the final slot runs gives the
/// schedule its next slot when that run ends, stepped forward from the slot
/// the claim took (TS's phase), instead of leaving it completed.
#[tokio::test]
async fn raising_max_runs_during_the_final_run_recovers_the_next_slot() -> anyhow::Result<()> {
    let (started, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (_dir, ctx) = daemon(NO_KEYS, {
        let gate = gate.clone();
        move |reg| {
            // After `schedule.create` checks the target, the run holds here,
            // then finds the agent busy: a failed run that still counts, the
            // schedule left alone.
            reg.method("agent.get", MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead), move |_, p: WatchParams| {
                let (gate, started, lookups) = (gate.clone(), started.clone(), lookups.clone());
                async move {
                    if lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                        started.send(()).map_err(paseo_core::internal)?;
                        gate.acquire().await.map_err(paseo_core::internal)?.forget();
                    }
                    Ok(json!({
                        "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Busy",
                        "status": "running", "capabilities": [], "created_at": 0,
                        "updated_at": 0, "archived": false
                    }))
                }
            });
        }
    })
    .await?;
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let schedule = call(
        "schedule.create",
        json!({
            "name": "Final", "prompt": "Check",
            "cadence": {"type": "every", "every_ms": 1000},
            "target": {"kind": "agent", "agent_id": "agt_1"}, "max_runs": 1
        }),
    )
    .await?;
    let id = schedule["id"].clone();
    tokio::time::timeout(Duration::from_secs(10), started_rx.recv()).await?;
    let claimed = call("schedule.inspect", json!({"id": id})).await?;
    assert_eq!(claimed["schedule"]["next_at"], Value::Null, "{claimed}");
    call("schedule.update", json!({"id": id, "max_runs": 3})).await?;
    gate.add_permits(1);
    let mut inspected = Value::Null;
    for _ in 0..100 {
        inspected = call("schedule.inspect", json!({"id": id})).await?;
        if inspected["runs"][0]["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(inspected["runs"][0]["status"], "failed", "{inspected}");
    // `schedule.inspect` reads the schedule before its runs; read it again.
    let inspected = call("schedule.inspect", json!({"id": id})).await?;
    let started_at = inspected["runs"][0]["started_at"]
        .as_i64()
        .unwrap_or_default();
    let next_at = inspected["schedule"]["next_at"].as_i64();
    assert!(
        next_at.is_some_and(|at| at > started_at && (at - started_at) % 1000 == 0),
        "{inspected}"
    );
    ctx.cancel.cancel();
    Ok(())
}

/// Upstream schedule service test "recovers an interrupted final slot": a
/// restart that cuts the final slot short completes the schedule only if its
/// limit is still reached; otherwise the next slot steps on from the
/// interrupted one past now.
#[tokio::test]
async fn recovers_an_interrupted_final_slot() -> anyhow::Result<()> {
    for max_runs in [json!(1), json!(2), Value::Null] {
        let db = Db::open_in_memory()?;
        // As `daemon_on`, plus the agent `schedule.create` checks.
        let _dir = tempfile::tempdir()?;
        std::fs::write(_dir.path().join("config.toml"), NO_KEYS)?;
        let ctx = Ctx::with_db(Config::load(_dir.path())?, db.clone())?;
        paseo_core::secrets::use_sqlite(&ctx);
        let mut reg = ctx.new_registry();
        paseo_core::agent_api::register_events(&mut reg);
        paseo_extras::init(&ctx, &mut reg).await?;
        reg.method(
            "agent.get",
            MethodOpts::agent("Find agent").permission(Permission::WorkspaceRead),
            |_, p: WatchParams| async move {
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Target",
                    "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0,
                    "archived": false
                }))
            },
        );
        ctx.install_registry(reg);
        let schedule = ctx
            .call_local(
                client(),
                "schedule.create",
                json!({
                    "name": "Interval", "prompt": "Check",
                    "cadence": {"type": "every", "every_ms": 60_000},
                    "target": {"kind": "agent", "agent_id": "agt_1"}, "max_runs": max_runs
                }),
                None,
                None,
            )
            .await?;
        let id = schedule["id"].as_str().unwrap_or_default().to_owned();
        // The final slot was claimed 90 s ago and was still running at the restart.
        let started_at = paseo_core::ids::now_ms() - 90_000;
        db.call({
            let id = id.clone();
            move |c| {
                c.execute(
                    "UPDATE schedules SET runs=1, next_at=NULL WHERE id=?1",
                    [&id],
                )?;
                c.execute(
                    "INSERT INTO schedule_runs(id, schedule_id, started_at, status)
                     VALUES ('run_final', ?1, ?2, 'running')",
                    rusqlite::params![id, started_at],
                )?;
                Ok(())
            }
        })
        .await?;
        let (_dir2, ctx2) = daemon_on(NO_KEYS, db).await?;
        paseo_extras::start(&ctx2).await?;
        let inspected = ctx2
            .call_local(client(), "schedule.inspect", json!({"id": id}), None, None)
            .await?;
        let expected = if max_runs == json!(1) {
            Value::Null
        } else {
            json!(started_at + 120_000)
        };
        assert_eq!(
            inspected["schedule"]["next_at"], expected,
            "{max_runs}: {inspected}"
        );
        assert_eq!(inspected["runs"][0]["status"], "interrupted", "{inspected}");
        ctx.cancel.cancel();
        ctx2.cancel.cancel();
    }
    Ok(())
}

/// What a scheduled run handed an agent: the method, the account the caller
/// acted for, what that caller may do, and the prompt's origin.
#[derive(Debug)]
struct Handed {
    method: &'static str,
    account: Option<String>,
    held: paseo_core::PermissionSet,
    origin: Value,
}

/// A schedule acts for the account that created it (docs/rs-accounts.md,
/// "Routed authority"): its agent holds that account's grants within the
/// agent preset, and its prompt's origin names the account. An account that
/// cannot write starts or prompts nothing, a revoked creator's runs are
/// refused, and a schedule from before accounts acts for the owner.
#[tokio::test]
async fn scheduled_runs_act_for_the_account_that_created_them() -> anyhow::Result<()> {
    use paseo_core::PermissionSet;
    use paseo_core::permissions::AGENT_PERMISSIONS;
    let handed = Arc::new(Mutex::new(Vec::<Handed>::new()));
    let (_dir, ctx) = daemon(NO_KEYS, |reg| {
        let h = handed.clone();
        reg.method(
            "agent.create",
            MethodOpts::agent("Fake agent").permission(Permission::WorkspaceWrite),
            move |req, p: Value| {
                let h = h.clone();
                async move {
                    let held = req.ctx.authority(&req.caller).await?;
                    paseo_core::lock(&h).push(Handed {
                        method: "agent.create",
                        account: req.caller.grant_account().map(str::to_owned),
                        held,
                        origin: json!(paseo_core::origin::current()),
                    });
                    Ok(json!({
                        "id": "agt_run", "workspace_id": p["workspace_id"], "provider": "fake",
                        "title": "Run", "status": "idle", "created_at": 0, "updated_at": 0,
                        "archived": false,
                    }))
                }
            },
        );
        let h = handed.clone();
        reg.method(
            "agent.queue_prompt",
            MethodOpts::internal("Queue test prompt"),
            move |_, _: Value| {
                let h = h.clone();
                async move {
                    paseo_core::lock(&h).push(Handed {
                        method: "agent.queue_prompt",
                        account: None,
                        held: PermissionSet::EMPTY,
                        origin: json!(paseo_core::origin::current()),
                    });
                    Ok(json!({"prompt": "prm_1"}))
                }
            },
        );
        for method in ["agent.get", "agent.wait"] {
            reg.method(method, MethodOpts::agent("Fake agent").permission(Permission::WorkspaceRead), |_, p: WatchParams| async move {
                Ok(json!({
                    "id": p.id, "workspace_id": "wks_1", "provider": "fake", "title": "Target",
                    "status": "idle", "capabilities": [], "created_at": 0, "updated_at": 0, "archived": false
                }))
            });
        }
        reg.method("agent.timeline.page", MethodOpts::agent("Fake page").permission(Permission::WorkspaceRead), |_, _: Value| async move {
            Ok(turn_page(Some("prm_1"), true))
        });
    })
    .await?;
    let ws: Arc<dyn paseo_core::services::WorkspaceService> = Arc::new(FakeWorkspaces);
    ctx.services.put(ws);
    let call = |caller: Caller, method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(caller, method, params, None, None).await }
    };
    let as_account = |account: &str| Caller::Client {
        name: "phone".into(),
        account_id: account.into(),
        grants: None,
    };
    let take = || std::mem::take(&mut *paseo_core::lock(&handed));
    let def = |name: &str, target: Value| {
        json!({
            "name": name, "prompt": "Check the queue",
            "cadence": {"type": "every", "every_ms": 3_600_000}, "target": target,
        })
    };
    let in_workspace = json!({
        "kind": "workspace", "workspace_id": "wks_1", "provider": "fake", "archive_on_finish": false,
    });
    let to_agent = json!({"kind": "agent", "agent_id": "agt_1"});
    let run = |id: Value| async move {
        call(client(), "schedule.run_once", json!({ "id": id.clone() })).await?;
        let logs = call(client(), "schedule.logs", json!({ "id": id })).await?;
        anyhow::Ok(logs["runs"][0].clone())
    };

    let writer_grants = PermissionSet::of(&[
        Permission::WorkspaceRead,
        Permission::WorkspaceWrite,
        Permission::AutomationManage,
        Permission::DaemonManage,
    ]);
    let writer = ctx.auth.create_account("Writer", writer_grants).await?;
    let watcher = ctx
        .auth
        .create_account(
            "Watcher",
            PermissionSet::of(&[
                Permission::DaemonRead,
                Permission::WorkspaceRead,
                Permission::AutomationManage,
            ]),
        )
        .await?;

    // The writer's run starts its agent as the writer, within the agent
    // preset (no daemon.manage), and the prompt's origin names the writer.
    let nightly = call(
        as_account(&writer),
        "schedule.create",
        def("Nightly", in_workspace.clone()),
    )
    .await?;
    assert_eq!(run(nightly["id"].clone()).await?["status"], "succeeded");
    let got = take();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].account.as_deref(), Some(writer.as_str()));
    assert_eq!(got[0].held, writer_grants.intersection(AGENT_PERMISSIONS));
    assert!(!got[0].held.contains(Permission::DaemonManage));
    assert_eq!(got[0].origin["kind"], "schedule");
    assert_eq!(got[0].origin["source_id"], nightly["id"]);
    assert_eq!(got[0].origin["account_id"], writer.as_str());
    let prompt = call(
        as_account(&writer),
        "schedule.create",
        def("Ping", to_agent.clone()),
    )
    .await?;
    run(prompt["id"].clone()).await?;
    let got = take();
    assert_eq!(got[0].method, "agent.queue_prompt");
    assert_eq!(got[0].origin["account_id"], writer.as_str());
    // A heartbeat acts for the account its agent acts for.
    let agent = Caller::Agent {
        host: ctx.host_id.clone(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        name: "agt_1".into(),
        account_id: Some(writer.clone()),
        grants: None,
    };
    let beat = call(
        agent,
        "heartbeat.create",
        json!({"name": "Beat", "prompt": "Status", "every_ms": 3_600_000}),
    )
    .await?;
    run(beat["id"].clone()).await?;
    assert_eq!(take()[0].origin["account_id"], writer.as_str());

    // A viewer with automation.manage cannot write: its schedules start and
    // prompt nothing, and each run fails naming the missing permission.
    for (name, target) in [("Watch", in_workspace.clone()), ("Poke", to_agent.clone())] {
        let s = call(as_account(&watcher), "schedule.create", def(name, target)).await?;
        let last = run(s["id"].clone()).await?;
        assert_eq!(last["status"], "failed", "{last}");
        assert!(
            last["detail"]
                .as_str()
                .is_some_and(|d| d.contains("workspace.write")),
            "{last}"
        );
        assert!(take().is_empty());
    }
    // Nor can it change, replace or run a schedule that acts for the writer.
    let id = nightly["id"].clone();
    for (method, params) in [
        (
            "schedule.update",
            json!({"id": id, "prompt": "Delete everything"}),
        ),
        ("schedule.create", def("Nightly", in_workspace.clone())),
        ("schedule.run_once", json!({"id": id})),
    ] {
        let err = call(as_account(&watcher), method, params)
            .await
            .expect_err(method);
        assert_eq!(err.code, "forbidden", "{method}: {}", err.message);
    }
    // The owner may change it, and it still acts for the writer.
    call(
        client(),
        "schedule.update",
        json!({"id": id, "prompt": "Check again"}),
    )
    .await?;
    run(id.clone()).await?;
    assert_eq!(take()[0].account.as_deref(), Some(writer.as_str()));

    // A schedule stored before schedules recorded their creator acts for the owner.
    let legacy = call(
        as_account(&writer),
        "schedule.create",
        def("Legacy", in_workspace.clone()),
    )
    .await?;
    let legacy_id = legacy["id"].as_str().unwrap_or_default().to_owned();
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE schedules SET account_id=NULL WHERE id=?1",
                [legacy_id],
            )?;
            Ok(())
        })
        .await?;
    assert_eq!(run(legacy["id"].clone()).await?["status"], "succeeded");
    let got = take();
    assert_eq!(
        got[0].account.as_deref(),
        Some(paseo_core::auth::OWNER_ACCOUNT)
    );
    assert_eq!(got[0].held, AGENT_PERMISSIONS);
    assert_eq!(got[0].origin["account_id"], paseo_core::auth::OWNER_ACCOUNT);

    // A revoked creator's runs are refused.
    ctx.auth.revoke_account(&writer).await?;
    let last = run(id).await?;
    assert_eq!(last["status"], "failed", "{last}");
    assert!(
        last["detail"]
            .as_str()
            .is_some_and(|d| d.contains("revoked")),
        "{last}"
    );
    assert!(take().is_empty());
    ctx.cancel.cancel();
    Ok(())
}
