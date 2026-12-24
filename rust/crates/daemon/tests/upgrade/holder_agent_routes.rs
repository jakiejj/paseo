//! The app's holder-owned agent routes across real marked daemon processes.

use anyhow::{Context, ensure};
use paseo_core::client::{Client, ClientEvent, SubHandle};
use paseo_core::grants::is_host_approval;
use paseo_core::{Ctx, config::Config, db::Db};
use serde_json::{Value, json};

use super::holder_boot::{TIMEOUT, WS_B, daemon, provider_pid, provider_requests, unix_client};
use super::holder_prompt::{Fixture, count, queue};

const HANG: &str = "hang until the client cancels";

async fn delta_matching(
    label: &str,
    sub: &mut SubHandle,
    mut predicate: impl FnMut(&Value) -> bool,
) -> anyhow::Result<Value> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let ClientEvent::Msg(msg) = sub.events.recv().await.context("subscription ended")?
            else {
                anyhow::bail!("unexpected binary message")
            };
            ensure!(msg.resync.is_none() && msg.closed.is_none(), "{msg:?}");
            if let Some(delta) = msg.delta
                && predicate(&delta)
            {
                return Ok(delta);
            }
        }
    })
    .await
    .with_context(|| format!("waiting for {label}"))?
}

pub(super) async fn reads_waits_and_cancels() -> anyhow::Result<()> {
    let mut fixture = Fixture::start("ar", "").await?;
    let agent_id = &fixture.initial.id;
    let id = json!({ "id": agent_id });
    let home = fixture.home.clone();
    let ws_url = format!("ws://127.0.0.1:{}/ws", fixture.port);
    // Agent tokens are the holder's to issue and verify.
    let outside_token = {
        let ctx = Ctx::with_db(Config::load(&home)?, Db::open(&fixture.store)?)?;
        ctx.auth
            .issue_agent("other-workspace", "agt_other", "wks_other")
            .await?
            .1
    };
    let mut first = daemon(&home, true)?;
    let local = unix_client(&home, &mut first).await?;
    let ws = Client::connect(&ws_url, &fixture.token).await?;
    // The holder's method table carries no capabilities: the front must
    // advertise every one the in-process runtime does.
    for (cap, _) in paseo_agents::METHOD_CAPABILITIES {
        ensure!(
            ws.welcome.capabilities.iter().any(|c| c == cap),
            "the app needs {cap} in the holder front's welcome"
        );
    }

    // The list and timeline snapshots come from the live holder, and page and
    // get results use the established shapes and ordering.
    let agents = ws.subscribe("agents", json!({}), None, None).await?;
    assert_eq!(
        agents.first.snapshot.context("agents snapshot")?[0]["id"],
        json!(agent_id)
    );
    let tail = ws
        .call(
            "agent.timeline.page",
            json!({"id": agent_id, "limit": 1}),
            None,
        )
        .await?;
    assert_eq!(tail["has_more"], true);
    let tail_item = &tail["items"][0];
    let older = ws
        .call(
            "agent.timeline.page",
            json!({
                "id": agent_id, "before": tail_item["index"], "limit": 1,
            }),
            None,
        )
        .await?;
    assert_ne!(older["items"][0]["id"], tail_item["id"]);
    let markdown = ws
        .call(
            "agent.timeline.get",
            json!({"id": agent_id, "format": "markdown"}),
            None,
        )
        .await?;
    assert!(
        markdown["markdown"]
            .as_str()
            .context("timeline markdown")?
            .contains("needs permission")
    );
    // Methods the front has no route of its own for run in the holder's
    // registry: a mutation, reads, and their results.
    let renamed = ws
        .call(
            "agent.rename",
            json!({"id": agent_id, "title": "holder renamed"}),
            None,
        )
        .await?;
    assert_eq!(renamed["title"], "holder renamed");
    assert_eq!(
        ws.call("agent.get", id.clone(), None).await?["title"],
        "holder renamed"
    );
    let found = ws
        .call("agent.search", json!({"query": "needs permission"}), None)
        .await?;
    assert!(
        found.to_string().contains(agent_id.as_str()),
        "search: {found}"
    );
    ws.call("agent.tasks", id.clone(), None).await?;
    let providers = ws.call("provider.list", json!({}), None).await?;
    assert!(providers.to_string().contains("codex"), "{providers}");
    let unknown = ws
        .call("agent.no_such_method", id.clone(), None)
        .await
        .expect_err("unknown method");
    // Fenced: neither this front nor the holder serves it.
    assert_eq!(unknown.code, "unavailable", "{unknown:?}");
    assert!(unknown.message.contains("not served while"), "{unknown:?}");

    let timeline = ws
        .subscribe("agent.timeline", id.clone(), None, None)
        .await?;
    let seq = timeline.first.seq.context("timeline seq")?;
    let snapshot = timeline.first.snapshot.context("timeline snapshot")?;
    assert!(
        snapshot
            .as_array()
            .context("timeline items")?
            .iter()
            .any(|item| item["id"] == tail_item["id"])
    );

    let outside = Client::connect(&ws_url, &outside_token).await?;
    // Reads are open to every agent; mutations stay in scope.
    for method in ["agent.get", "agent.timeline.get", "agent.timeline.page"] {
        outside
            .call(method, json!({"id": agent_id}), None)
            .await
            .with_context(|| format!("{method} from outside the workspace"))?;
    }
    outside
        .call("agent.wait", json!({"id": agent_id, "timeout_ms": 0}), None)
        .await
        .context("agent.wait from outside the workspace")?;
    // Answering a permission request needs the user's grant: the front
    // refuses before it looks for the request.
    let ungranted = outside
        .call(
            "agent.permission.respond",
            json!({"id": agent_id, "request_id": "req_none", "option_id": "allow"}),
            None,
        )
        .await
        .expect_err("no grant");
    assert_eq!(ungranted.code, "forbidden", "{ungranted:?}");
    assert!(
        ungranted
            .message
            .contains("may not answer permission requests"),
        "{ungranted:?}"
    );
    for method in ["agent.cancel", "agent.rename"] {
        let params = json!({"id": agent_id, "title": "outside"});
        let error = outside
            .call(method, params, None)
            .await
            .expect_err("outside workspace");
        assert_eq!(error.code, "forbidden", "{method}: {error:?}");
        assert!(
            error.message.contains("outside your scope"),
            "{method}: {error:?}"
        );
    }
    // The holder's permission level travels with a forwarded method.
    let client_only = outside
        .call("agent.tasks", id.clone(), None)
        .await
        .expect_err("client-only method");
    assert_eq!(client_only.code, "forbidden", "{client_only:?}");
    assert!(client_only.message.contains("may not call agent.tasks"));
    outside.shutdown().await;
    let self_client = Client::connect(&ws_url, &fixture.agent_token).await?;
    let error = self_client
        .call("agent.cancel", id.clone(), None)
        .await
        .expect_err("not a descendant");
    assert_eq!(error.code, "forbidden");
    assert!(error.message.contains("not one of your child agents"));
    self_client.shutdown().await;

    // Stop just the daemon. Keep the same cursor, provider thread and pending
    // permission into the replacement's subscriptions.
    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(&home, TIMEOUT).await?;
    ensure!(first.wait().await?.success());
    let mut second = daemon(&home, true)?;
    let local = unix_client(&home, &mut second).await?;
    let ws = Client::connect(&ws_url, &fixture.token).await?;
    let renewed = ws
        .subscribe("agent.timeline", id.clone(), None, None)
        .await?;
    assert_eq!(renewed.first.seq, Some(seq));
    assert_eq!(renewed.first.snapshot, Some(snapshot));
    let mut timeline = ws
        .subscribe("agent.timeline", id.clone(), Some(seq), None)
        .await?;
    assert_eq!(timeline.first.snapshot, None);
    let mut agents = ws.subscribe("agents", json!({}), None, None).await?;
    let mut prompts = ws.subscribe("agent.queue", id.clone(), None, None).await?;
    assert_eq!(
        prompts.first.snapshot.as_ref().context("queue snapshot")?[0]["text"],
        "queued while blocked"
    );

    // Stop the original turn and publish the actor on its pending permission.
    ws.call("agent.cancel", id.clone(), None).await?;
    delta_matching("delta 1", &mut prompts, |delta| delta == &json!([])).await?;
    // The answered permission and the turn end, in either order. The fake
    // provider finishes this turn on the cancelled answer before the
    // interrupt lands, so the turn ends normally; the running turn below
    // carries `cancelled_by`.
    let (mut answered, mut ended, mut seen) = (false, false, Vec::new());
    delta_matching(
        "cancelled permission and turn end",
        &mut timeline,
        |delta| {
            let data = &delta["item"]["data"];
            answered |= data["answer"] == "cancelled" && data["answered_by"] == "holder-prompt";
            ended |= delta["item"]["kind"] == "turn_end";
            seen.push(delta.clone());
            answered && ended
        },
    )
    .await
    .with_context(|| format!("timeline deltas: {seen:#?}"))?;
    delta_matching("delta 4", &mut agents, |delta| {
        delta["item"]["id"] == json!(agent_id) && delta["item"]["status"] == "idle"
    })
    .await?;
    assert!(queue(&ws, &id).await?.is_empty());

    // Wait on a new running turn. It must not occupy the mutation socket.
    ws.call(
        "agent.prompt",
        json!({
            "id": agent_id, "text": HANG, "op": "hang-for-cancel",
        }),
        None,
    )
    .await?;
    delta_matching("delta 5", &mut agents, |delta| {
        delta["item"]["id"] == json!(agent_id) && delta["item"]["status"] == "running"
    })
    .await?;
    let timed = ws
        .call("agent.wait", json!({"id": agent_id, "timeout_ms": 0}), None)
        .await?;
    assert_eq!(timed["status"], "running");
    let started = tokio::time::Instant::now();
    let (waited, cancelled) = tokio::try_join!(
        ws.call(
            "agent.wait",
            json!({"id": agent_id, "timeout_ms": 10_000}),
            None
        ),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ws.call("agent.cancel", id.clone(), None).await
        },
    )?;
    assert_eq!(cancelled["id"], json!(agent_id));
    assert_eq!(waited["status"], "idle");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    delta_matching("delta 6", &mut timeline, |delta| {
        delta["item"]["kind"] == "turn_end"
            && delta["item"]["data"]["cancelled_by"] == "holder-prompt"
    })
    .await?;
    assert_eq!(
        provider_pid(&fixture.store, &fixture.initial)?,
        fixture.initial_provider
    );
    let calls = provider_requests(&home)?;
    assert_eq!(count(&calls, "thread/start"), 1);
    assert_eq!(count(&calls, "turn/start"), 2);
    assert!(count(&calls, "turn/interrupt") >= 1);

    // An agent's scope covers another workspace that holds its child, on the
    // front's own routes and on forwarded ones, as in-process.
    let child = ws
        .call(
            "agent.create",
            json!({"workspace_id": WS_B, "provider": "codex", "parent": agent_id}),
            None,
        )
        .await?;
    let child_id = json!({ "id": child["id"] });
    let parent = Client::connect(&ws_url, &fixture.agent_token).await?;
    let outside = Client::connect(&ws_url, &outside_token).await?;
    for method in [
        "agent.get",
        "agent.queue",
        "agent.timeline.get",
        "agent.wait",
    ] {
        parent
            .call(method, child_id.clone(), None)
            .await
            .with_context(|| format!("parent {method}"))?;
        let error = outside
            .call(method, child_id.clone(), None)
            .await
            .expect_err("outside workspace");
        assert_eq!(error.code, "forbidden", "{method}: {error:?}");
    }
    parent
        .call(
            "agent.rename",
            json!({"id": child["id"], "title": "child renamed"}),
            None,
        )
        .await?;
    assert_eq!(
        ws.call("agent.get", child_id.clone(), None).await?["title"],
        "child renamed"
    );
    parent.shutdown().await;
    outside.shutdown().await;

    local.shutdown().await;
    ws.shutdown().await;
    paseo_daemon::pidfile::stop(&home, TIMEOUT).await?;
    ensure!(second.wait().await?.success());
    fixture.stop_owner().await
}

/// An agent asks for the relay through the real daemon and holder: the relay
/// stays off until a person approves, and a declined or refused answer leaves it off.
pub(super) async fn asks_before_the_relay() -> anyhow::Result<()> {
    // The relay dials a closed port: turning it on is what this proves.
    let relay = "\n[relay]\nendpoint = \"127.0.0.1:9\"\nuse_tls = false\n";
    let fixture = Fixture::start("rl", relay).await?;
    let id = fixture.initial.id.clone();
    let home = fixture.home.clone();
    let ws_url = format!("ws://127.0.0.1:{}/ws", fixture.port);
    let mut front = daemon(&home, true)?;
    let local = unix_client(&home, &mut front).await?;
    let phone = Client::connect(&ws_url, &fixture.token).await?;
    let agent = Client::connect(&ws_url, &fixture.agent_token).await?;

    let refused = agent
        .call("relay.enabled.set", json!({"enabled": true}), None)
        .await;
    ensure!(refused.is_err(), "an agent switched the relay itself");

    for (behavior, approved) in [("deny", false), ("allow", true)] {
        let ask = async { anyhow::Ok(agent.call("relay.enabled.request", json!({}), None).await?) };
        let answer = async {
            let request = tokio::time::timeout(TIMEOUT, async {
                loop {
                    let pending = phone
                        .call("agent.permissions", json!({"id": id}), None)
                        .await?;
                    // The fixture's agent also waits on a request of its own.
                    let ours = pending
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|p| p["request_id"].as_str().is_some_and(is_host_approval));
                    if let Some(p) = ours {
                        return anyhow::Ok(p["request_id"].clone());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await
            .context("no approval card")??;
            let status = phone.call("relay.status.get", json!({}), None).await?;
            ensure!(status["enabled"] == false, "on before the answer: {status}");
            // The front answers this one itself, so it must refuse it too.
            for client in [&phone, &agent] {
                let r = client
                    .call(
                        "agent.permission.respond",
                        json!({"id": id, "request_id": request, "option_id": "approve"}),
                        None,
                    )
                    .await;
                ensure!(r.is_err(), "agent.permission.respond approved it: {r:?}");
            }
            phone
                .call(
                    "agent.permission.decide",
                    json!({"id": id, "request_id": request, "behavior": behavior}),
                    None,
                )
                .await?;
            anyhow::Ok(())
        };
        let (result, ()) = tokio::try_join!(ask, answer)?;
        ensure!(result["approved"] == approved, "{behavior}: {result}");
        ensure!(result["enabled"] == approved, "{behavior}: {result}");
        let status = phone.call("relay.status.get", json!({}), None).await?;
        ensure!(status["enabled"] == approved, "{behavior}: {status}");
    }
    let config = std::fs::read_to_string(home.join("config.toml"))?;
    ensure!(config.contains("enabled = true"), "{config}");
    for client in [local, phone, agent] {
        client.shutdown().await;
    }
    Ok(())
}
