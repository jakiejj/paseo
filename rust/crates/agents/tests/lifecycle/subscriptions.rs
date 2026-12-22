//! Agent subscriptions (TS agent-subscriptions.test.ts and
//! agent-subscriptions/integration.test.ts, #13335): notices about another
//! agent's turns reach the subscriber through its prompt queue.

use std::time::Duration;

use paseo_core::db::Db;
use paseo_core::{Caller, Ctx};
use paseo_protocol::types::{Agent, TimelineItem, TimelineKind};
use serde_json::{Value, json};

use super::{Env, WS, as_agent, boot, call_as, env, phone, read_log, write_config};

/// The notices in `id`'s timeline, oldest first: `(event, from_agent, text)`.
async fn notices(ctx: &Ctx, id: &str) -> anyhow::Result<Vec<(String, String, String)>> {
    let items: Vec<TimelineItem> = serde_json::from_value(
        call_as(ctx, &phone(), "agent.timeline.get", json!({"id": id})).await?,
    )?;
    Ok(items
        .into_iter()
        .filter(|i| i.kind == TimelineKind::UserMessage)
        .filter_map(|i| {
            Some((
                i.data["notice"].as_str()?.to_owned(),
                i.data["from_agent"].as_str()?.to_owned(),
                i.data["text"].as_str()?.to_owned(),
            ))
        })
        .collect())
}

/// Until the subscription listener has handled every event so far and
/// `id` has `n` notices; then a quiet moment for any that should not come.
pub(super) async fn wait_notices(
    ctx: &Ctx,
    id: &str,
    n: usize,
) -> anyhow::Result<Vec<(String, String, String)>> {
    for _ in 0..400 {
        paseo_core::agent_api::settled(ctx, paseo_agents::SUBSCRIPTIONS_LISTENER).await?;
        let got = notices(ctx, id).await?;
        if got.len() >= n {
            tokio::time::sleep(Duration::from_millis(300)).await;
            paseo_core::agent_api::settled(ctx, paseo_agents::SUBSCRIPTIONS_LISTENER).await?;
            return notices(ctx, id).await;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("timed out waiting for {n} notices on {id}")
}

async fn create(e: &Env, by: &Caller, params: Value) -> anyhow::Result<Agent> {
    let mut p = json!({"workspace_id": WS, "provider": "fake"});
    if let (Some(p), Some(extra)) = (p.as_object_mut(), params.as_object()) {
        p.extend(extra.clone());
    }
    Ok(serde_json::from_value(
        call_as(&e.ctx, by, "agent.create", p).await?,
    )?)
}

async fn wait(e: &Env, id: &str) -> anyhow::Result<Agent> {
    Ok(serde_json::from_value(
        call_as(
            &e.ctx,
            &phone(),
            "agent.wait",
            json!({"id": id, "timeout_ms": 10_000}),
        )
        .await?,
    )?)
}

async fn prompt(e: &Env, id: &str, text: &str) -> anyhow::Result<()> {
    call_as(
        &e.ctx,
        &phone(),
        "agent.prompt",
        json!({"id": id, "text": text}),
    )
    .await?;
    Ok(())
}

async fn subscribe(e: &Env, who: &Agent, target: &Agent) -> anyhow::Result<Value> {
    Ok(call_as(
        &e.ctx,
        &as_agent(&e.ctx, who),
        "agent.subscription.add",
        json!({"id": target.id}),
    )
    .await?)
}

fn agent_ref(ctx: &Ctx, a: &Agent) -> String {
    format!("{}/{}", ctx.host_id, a.id)
}

/// create_agent subscribes an agent caller by default; the parent hears its
/// child finish with the child's reply, in a notification envelope.
#[tokio::test]
async fn a_child_created_by_an_agent_reports_its_finish_to_the_parent() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = create(&e, &phone(), json!({})).await?;
    let child = create(
        &e,
        &as_agent(&e.ctx, &parent),
        json!({"prompt": "build it", "title": "Builder"}),
    )
    .await?;
    assert_eq!(child.parent, Some(agent_ref(&e.ctx, &parent)));
    wait(&e, &child.id).await?;

    let got = wait_notices(&e.ctx, &parent.id, 1).await?;
    assert_eq!(got.len(), 1, "{got:?}");
    let (event, from, text) = &got[0];
    assert_eq!(event, "finished");
    assert_eq!(from, &agent_ref(&e.ctx, &child));
    assert_eq!(
        text,
        &format!(
            "Agent {} (Builder) finished.\n\nServer: {}\n\n<agent-response>\nDone.\n</agent-response>",
            child.id, e.ctx.host_id
        )
    );
    // The adapter gets it as a notification from the child.
    wait(&e, &parent.id).await?;
    let sent = read_log(e.dir.path())
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| {
            m["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .find(|t| t.contains("kind=\"agent-notification\""))
        .expect("the parent's adapter got the notice");
    assert!(
        sent.contains(&format!("source-agent-id=\"{}\"", child.id)),
        "{sent}"
    );
    assert!(sent.contains("event=\"finished\""), "{sent}");

    let list = call_as(
        &e.ctx,
        &as_agent(&e.ctx, &parent),
        "agent.subscription.list",
        json!({}),
    )
    .await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    assert_eq!(list[0]["agent"], json!(child.id));
    assert_eq!(list[0]["bound_to_parent"], json!(true));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// `detached` makes no parent and no subscription unless asked; `subscribe:
/// false` keeps an attached child silent.
#[tokio::test]
async fn detached_and_unsubscribed_children_send_no_notice() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = create(&e, &phone(), json!({})).await?;
    let me = as_agent(&e.ctx, &parent);
    let detached = create(&e, &me, json!({"prompt": "one", "detached": true})).await?;
    assert_eq!(detached.parent, None);
    let quiet = create(&e, &me, json!({"prompt": "two", "subscribe": false})).await?;
    assert_eq!(quiet.parent, Some(agent_ref(&e.ctx, &parent)));
    let peer = create(
        &e,
        &me,
        json!({"prompt": "three", "detached": true, "subscribe": true}),
    )
    .await?;
    for a in [&detached, &quiet, &peer] {
        wait(&e, &a.id).await?;
    }
    let got = wait_notices(&e.ctx, &parent.id, 1).await?;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, agent_ref(&e.ctx, &peer));
    let list = call_as(&e.ctx, &me, "agent.subscription.list", json!({})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    assert_eq!(list[0]["bound_to_parent"], json!(false));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// subscribe_agent / unsubscribe_agent / list_agent_subscriptions: an agent
/// subscribes to a peer, hears its next turn, and stops hearing after
/// unsubscribing. Only agents subscribe, never to themselves.
#[tokio::test]
async fn an_agent_subscribes_to_and_unsubscribes_from_a_peer() -> anyhow::Result<()> {
    let e = env().await?;
    let watcher = create(&e, &phone(), json!({})).await?;
    let worker = create(&e, &phone(), json!({"prompt": "earlier"})).await?;
    wait(&e, &worker.id).await?;

    let added = subscribe(&e, &watcher, &worker).await?;
    assert_eq!(added["agent"], json!(worker.id));
    assert_eq!(added["bound_to_parent"], json!(false));
    // Subscribing again keeps the one subscription.
    subscribe(&e, &watcher, &worker).await?;
    // The turn before the subscription is not reported.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(notices(&e.ctx, &watcher.id).await?.is_empty());

    prompt(&e, &worker.id, "now").await?;
    wait(&e, &worker.id).await?;
    let got = wait_notices(&e.ctx, &watcher.id, 1).await?;
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].2.contains("<agent-response>\nDone.\n"), "{got:?}");

    let me = as_agent(&e.ctx, &watcher);
    let removed = call_as(
        &e.ctx,
        &me,
        "agent.subscription.remove",
        json!({"id": worker.id}),
    )
    .await?;
    assert_eq!(removed, json!({"removed": true}));
    let again = call_as(
        &e.ctx,
        &me,
        "agent.subscription.remove",
        json!({"id": worker.id}),
    )
    .await?;
    assert_eq!(again, json!({"removed": false}));
    wait(&e, &watcher.id).await?;
    prompt(&e, &worker.id, "later").await?;
    wait(&e, &worker.id).await?;
    assert_eq!(wait_notices(&e.ctx, &watcher.id, 1).await?.len(), 1);

    let to_self = call_as(
        &e.ctx,
        &me,
        "agent.subscription.add",
        json!({"id": watcher.id}),
    )
    .await;
    assert_eq!(to_self.err().map(|e| e.code), Some("bad_request".into()));
    let by_client = call_as(
        &e.ctx,
        &phone(),
        "agent.subscription.add",
        json!({"id": worker.id}),
    )
    .await;
    assert_eq!(by_client.err().map(|e| e.code), Some("bad_request".into()));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// #13128 / waitingOn: a lead that ends its turn while a child it subscribes
/// to still runs has not settled. Its own subscriber hears once, after the
/// lead handled the child's notice.
#[tokio::test]
async fn a_lead_settles_only_after_the_children_it_awaits() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    super::write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let root = create(&e, &phone(), json!({})).await?;
    let lead = create(&e, &as_agent(&e.ctx, &root), json!({})).await?;
    let child = create(&e, &as_agent(&e.ctx, &lead), json!({"title":"Worker"})).await?;

    prompt(&e, &child.id, "hang").await?;
    super::until("child started", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    prompt(&e, &lead.id, "plan").await?;
    // The lead's own turn ends first: the root hears nothing yet.
    wait(&e, &lead.id).await?;
    paseo_core::agent_api::settled(&e.ctx, paseo_agents::SUBSCRIPTIONS_LISTENER).await?;
    assert!(notices(&e.ctx, &root.id).await?.is_empty());
    assert!(
        !super::attention(&e.ctx)
            .await?
            .contains(&(super::AttentionKind::AgentFinished, lead.id.clone()))
    );

    let waiting = call_as(
        &e.ctx,
        &as_agent(&e.ctx, &root),
        "agent.subscription.list",
        json!({}),
    )
    .await?;
    assert_eq!(waiting[0]["target_waiting_on"], 1);
    e.call("agent.steer", json!({"id":child.id,"text":"finish"}))
        .await?;
    wait(&e, &child.id).await?;
    let to_lead = wait_notices(&e.ctx, &lead.id, 1).await?;
    assert_eq!(to_lead.len(), 1, "{to_lead:?}");
    let to_root = wait_notices(&e.ctx, &root.id, 1).await?;
    assert_eq!(to_root.len(), 1, "{to_root:?}");
    assert_eq!(to_root[0].1, agent_ref(&e.ctx, &lead));
    let settled = call_as(
        &e.ctx,
        &as_agent(&e.ctx, &root),
        "agent.subscription.list",
        json!({}),
    )
    .await?;
    assert_eq!(settled[0]["target_waiting_on"], 0);
    // The lead's last turn answered the child's notice.
    assert!(
        to_root[0].2.contains("<agent-response>\nDone."),
        "{to_root:?}"
    );
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// Archive rules (TS `onAgentClosed`): a working target archived by someone
/// else sends `closed`; the subscriber's own archive and an idle target's
/// archive are silent. Either way the subscription ends.
#[tokio::test]
async fn archiving_a_working_target_tells_its_other_subscribers() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = create(&e, &phone(), json!({})).await?;
    let watcher = create(&e, &phone(), json!({})).await?;
    let me = as_agent(&e.ctx, &parent);

    let busy = create(&e, &me, json!({"prompt": "hang", "title": "Busy"})).await?;
    subscribe(&e, &watcher, &busy).await?;
    call_as(&e.ctx, &me, "agent.archive", json!({"id": busy.id})).await?;
    let got = wait_notices(&e.ctx, &watcher.id, 1).await?;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "closed");
    assert_eq!(
        got[0].2,
        format!(
            "Agent {} (Busy) was archived.\n\nServer: {}\n\nYour subscription to this agent has been removed.",
            busy.id, e.ctx.host_id
        )
    );
    // The parent archived it itself: no notice to it.
    assert!(notices(&e.ctx, &parent.id).await?.is_empty());

    let idle = create(&e, &me, json!({"prompt": "done soon"})).await?;
    wait(&e, &idle.id).await?;
    wait_notices(&e.ctx, &parent.id, 1).await?;
    wait(&e, &parent.id).await?;
    subscribe(&e, &watcher, &idle).await?;
    call_as(&e.ctx, &phone(), "agent.archive", json!({"id": idle.id})).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(notices(&e.ctx, &watcher.id).await?.len(), 1);
    let list = call_as(
        &e.ctx,
        &as_agent(&e.ctx, &watcher),
        "agent.subscription.list",
        json!({}),
    )
    .await?;
    assert_eq!(list, json!([]));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// A permission request reaches the subscriber with its request id.
#[tokio::test]
async fn a_permission_request_is_reported_to_subscribers() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = create(&e, &phone(), json!({})).await?;
    let child = create(
        &e,
        &as_agent(&e.ctx, &parent),
        json!({"prompt": "needs permission","title":"Worker"}),
    )
    .await?;
    let got = wait_notices(&e.ctx, &parent.id, 1).await?;
    assert_eq!(got[0].0, "permission-required", "{got:?}");
    let pending = call_as(
        &e.ctx,
        &phone(),
        "agent.permissions",
        json!({"id": child.id}),
    )
    .await?;
    let request_id = pending[0]["request_id"].as_str().unwrap_or_default();
    assert!(
        got[0]
            .2
            .contains(&format!("\"request_id\": \"{request_id}\"")),
        "{got:?}"
    );
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// Subscriptions are durable (SQLite): after a restart the subscriber still
/// hears its target's next turn.
#[tokio::test]
async fn a_subscription_survives_a_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let e1 = Env {
        dir,
        ctx: ctx1.clone(),
    };
    let watcher = create(&e1, &phone(), json!({})).await?;
    let worker = create(&e1, &phone(), json!({})).await?;
    subscribe(&e1, &watcher, &worker).await?;
    prompt(&e1, &worker.id, "before restart").await?;
    wait(&e1, &worker.id).await?;
    wait_notices(&ctx1, &watcher.id, 1).await?;
    wait(&e1, &watcher.id).await?;
    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);
    drop(e1.ctx);

    let ctx2 = boot(e1.dir.path(), Db::open(&db_path)?).await?;
    let e = Env {
        dir: e1.dir,
        ctx: ctx2,
    };
    assert_eq!(wait_notices(&e.ctx, &watcher.id, 1).await?.len(), 1);
    prompt(&e, &worker.id, "after restart").await?;
    wait(&e, &worker.id).await?;
    let got = wait_notices(&e.ctx, &watcher.id, 2).await?;
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[1].2.contains("Done."), "{got:?}");
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

#[tokio::test]
async fn a_busy_subscriber_gets_a_queued_notice_and_create_retry_respects_unsubscribe()
-> anyhow::Result<()> {
    let e = env().await?;
    // The fake checks the entire envelope for "hang", including the sender's title.
    let parent = create(&e, &phone(), json!({"title":"Lead","prompt":"hang"})).await?;
    let me = as_agent(&e.ctx, &parent);
    let params = json!({"title":"Worker","prompt":"first","op":"spawn"});
    let child = create(&e, &me, params.clone()).await?;
    e.wait(&child.id).await?;
    let queue = async {
        loop {
            let q = e.call("agent.queue", json!({"id":parent.id})).await?;
            if q[0]["from_agent"] == agent_ref(&e.ctx, &child) {
                return anyhow::Ok(q);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let queued = tokio::time::timeout(Duration::from_secs(5), queue).await??;
    assert_eq!(queued.as_array().map(Vec::len), Some(1));
    assert!(notices(&e.ctx, &parent.id).await?.is_empty());
    e.call(
        "agent.queue.promote",
        json!({"id":parent.id,"prompt":queued[0]["id"],"behavior":"interrupt"}),
    )
    .await?;
    wait_notices(&e.ctx, &parent.id, 1).await?;
    call_as(
        &e.ctx,
        &me,
        "agent.subscription.remove",
        json!({"id":child.id}),
    )
    .await?;
    assert_eq!(create(&e, &me, params).await?.id, child.id);
    assert_eq!(
        call_as(&e.ctx, &me, "agent.subscription.list", json!({})).await?,
        json!([])
    );
    let receipt = call_as(
        &e.ctx,
        &me,
        "agent.prompt",
        json!({"id":child.id,"text":"again"}),
    )
    .await?;
    assert_eq!(receipt["subscribed"], false);
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}
/// Two agents subscribed to each other: a turn made only of one's notice is
/// not reported back to it, so they do not wake each other forever.
#[tokio::test]
async fn mutual_subscribers_do_not_loop_on_each_others_notices() -> anyhow::Result<()> {
    let e = env().await?;
    let a = create(&e, &phone(), json!({})).await?;
    let b = create(&e, &phone(), json!({})).await?;
    subscribe(&e, &a, &b).await?;
    subscribe(&e, &b, &a).await?;

    prompt(&e, &a.id, "start").await?;
    wait(&e, &a.id).await?;
    let to_b = wait_notices(&e.ctx, &b.id, 1).await?;
    assert_eq!(to_b.len(), 1, "{to_b:?}");
    wait(&e, &b.id).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    paseo_core::agent_api::settled(&e.ctx, "agent_subscriptions").await?;
    assert!(
        notices(&e.ctx, &a.id).await?.is_empty(),
        "b's notice-only turn reported back to a"
    );
    // A real prompt to b still reaches a.
    prompt(&e, &b.id, "real work").await?;
    wait(&e, &b.id).await?;
    let to_a = wait_notices(&e.ctx, &a.id, 1).await?;
    assert_eq!(to_a.len(), 1, "{to_a:?}");
    assert!(to_a[0].2.contains("Done."), "{to_a:?}");
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}
#[tokio::test]
async fn a_tool_only_turn_never_repeats_an_old_reply() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(None).await?;
    let child = create(
        &e,
        &as_agent(&e.ctx, &parent),
        json!({"title":"Worker","prompt":"first"}),
    )
    .await?;
    e.wait(&child.id).await?;
    wait_notices(&e.ctx, &parent.id, 1).await?;
    prompt(&e, &child.id, "background daemon").await?;
    e.wait(&child.id).await?;
    let got = wait_notices(&e.ctx, &parent.id, 2).await?;
    assert!(got[0].2.contains("<agent-response>"));
    assert_eq!(
        got[1].2,
        format!(
            "Agent {} (Worker) finished.\n\nServer: {}",
            child.id, e.ctx.host_id
        )
    );
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// TS #13284: local senders get a receipt even without a subscription.
/// A subscribed sender gets only the receipt, never a second closed notice.
#[tokio::test]
async fn archive_reports_dropped_messages_once_to_each_local_sender() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(None).await?;
    let peer = e.create(None).await?;
    let child = create(
        &e,
        &as_agent(&e.ctx, &parent),
        json!({"title":"Worker", "prompt":"hang"}),
    )
    .await?;
    let mut receipts = Vec::new();
    for sender in [&parent, &peer] {
        let sent = call_as(
            &e.ctx,
            &as_agent(&e.ctx, sender),
            "agent.prompt",
            json!({"id":child.id, "text":"follow up"}),
        )
        .await?;
        assert_eq!(sent["queued"], true);
        assert_eq!(sent["subscribed"], sender.id == parent.id);
        receipts.push((
            &sender.id,
            sent["prompt"].as_str().unwrap_or_default().to_owned(),
        ));
    }
    e.call("agent.archive", json!({"id":child.id})).await?;
    for (sender, message) in receipts {
        assert_eq!(
            wait_notices(&e.ctx, sender, 1).await?,
            vec![(
                "closed".to_owned(),
                agent_ref(&e.ctx, &child),
                format!(
                    "Agent {} (Worker) was archived before your queued message ({message}) was delivered.\n\nServer: {}",
                    child.id, e.ctx.host_id
                )
            )]
        );
    }
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

/// A final direct message replaces the finish notice for that recipient
/// only, and does not unsubscribe it from the next turn.
#[tokio::test]
async fn direct_report_suppresses_only_the_matching_finish() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    super::write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let parent = e.create(None).await?;
    let peer = e.create(None).await?;
    let child = create(
        &e,
        &as_agent(&e.ctx, &parent),
        json!({"title":"Worker","prompt":"hang"}),
    )
    .await?;
    subscribe(&e, &peer, &child).await?;
    super::until("worker started", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    call_as(
        &e.ctx,
        &as_agent(&e.ctx, &child),
        "agent.prompt",
        json!({"id":parent.id,"text":"here is my answer"}),
    )
    .await?;
    e.call("agent.steer", json!({"id":child.id,"text":"finish"}))
        .await?;
    e.wait(&child.id).await?;
    wait_notices(&e.ctx, &peer.id, 1).await?;
    assert!(notices(&e.ctx, &parent.id).await?.is_empty());
    prompt(&e, &child.id, "next").await?;
    e.wait(&child.id).await?;
    assert_eq!(wait_notices(&e.ctx, &parent.id, 1).await?.len(), 1);
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

#[tokio::test]
async fn detach_drops_only_parent_bound_subscriptions() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(None).await?;
    let peer = e.create(None).await?;
    let child = create(&e, &as_agent(&e.ctx, &parent), json!({})).await?;
    assert_eq!(
        subscribe(&e, &parent, &child).await?["bound_to_parent"],
        true
    );
    subscribe(&e, &peer, &child).await?;
    e.call(
        "agent.tab.set",
        json!({"id":child.id,"client":"phone","open":true}),
    )
    .await?;
    let detached: Agent =
        serde_json::from_value(e.call("agent.detach", json!({"id":child.id})).await?)?;
    assert!(detached.parent.is_none());
    assert!(detached.open_tabs.is_empty());
    let mine = call_as(
        &e.ctx,
        &as_agent(&e.ctx, &parent),
        "agent.subscription.list",
        json!({}),
    )
    .await?;
    assert_eq!(mine, json!([]));
    prompt(&e, &child.id, "next").await?;
    e.wait(&child.id).await?;
    assert_eq!(wait_notices(&e.ctx, &peer.id, 1).await?.len(), 1);
    assert!(notices(&e.ctx, &parent.id).await?.is_empty());
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

// Real registries on both ends. Only the link (including losing the reply
// *after* queue admission) is controlled by the test.
struct Peer {
    source: String,
    destination: std::sync::Mutex<paseo_core::WeakCtx>,
    lose_ack: std::sync::atomic::AtomicBool,
}

impl Peer {
    fn link(from: &Ctx, to: &Ctx) -> std::sync::Arc<Self> {
        let link = std::sync::Arc::new(Self {
            source: from.host_id.clone(),
            destination: std::sync::Mutex::new(to.downgrade()),
            lose_ack: std::sync::atomic::AtomicBool::new(false),
        });
        from.set_router(link.clone());
        link
    }
}

#[async_trait::async_trait]
impl paseo_core::Router for Peer {
    async fn call(
        &self,
        host: &str,
        caller: &Caller,
        method: &str,
        params: Value,
    ) -> paseo_core::ApiResult<Value> {
        let dest = paseo_core::lock(&self.destination)
            .upgrade()
            .filter(|ctx| ctx.host_id == host && !ctx.cancel.is_cancelled())
            .ok_or_else(|| paseo_core::ApiError::unavailable("offline"))?;
        let peer = Caller::Peer {
            host: self.source.clone(),
        };
        let who = if matches!(caller, Caller::Internal) {
            &peer
        } else {
            caller
        };
        let result = call_as(&dest, who, method, params).await?;
        if method == "agent.notice" && self.lose_ack.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(paseo_core::ApiError::unavailable("lost reply"));
        }
        Ok(result)
    }
    async fn subscribe(
        &self,
        _: &str,
        _: &Caller,
        _: &str,
        _: Value,
        _: Option<u64>,
    ) -> paseo_core::ApiResult<paseo_core::Subscription> {
        Err(paseo_core::ApiError::unsupported("no topics"))
    }
    fn cluster_id(&self) -> Option<String> {
        Some("test".into())
    }
}

async fn list(e: &Env, who: &Agent) -> anyhow::Result<Value> {
    Ok(call_as(
        &e.ctx,
        &as_agent(&e.ctx, who),
        "agent.subscription.list",
        json!({}),
    )
    .await?)
}

async fn add_remote(e: &Env, who: &Agent, dest: &Env, target: &Agent) -> anyhow::Result<()> {
    e.ctx
        .call(
            &as_agent(&e.ctx, who),
            Some(&dest.ctx.host_id),
            "agent.subscription.add",
            json!({"id":target.id}),
        )
        .await?;
    Ok(())
}

async fn wait_outbox(ctx: &Ctx, count: i64) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let n: i64 = ctx
                .db
                .call(|c| {
                    Ok(
                        c.query_row("SELECT COUNT(*) FROM agent_subscription_outbox", [], |r| {
                            r.get(0)
                        })?,
                    )
                })
                .await?;
            if n == count {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn remote_waits_follow_local_children_without_recirculating() -> anyhow::Result<()> {
    let a = env().await?;
    let b = env().await?;
    Peer::link(&a.ctx, &b.ctx);
    Peer::link(&b.ctx, &a.ctx);
    let root = a.create(None).await?;
    let lead = a.create(None).await?;
    let other = b.create(None).await?;
    let child = b.create(Some("hang")).await?;
    subscribe(&a, &root, &lead).await?;
    subscribe(&b, &other, &child).await?;
    add_remote(&a, &lead, &b, &other).await?;
    add_remote(&a, &lead, &b, &other).await?;
    let mirror = list(&a, &lead).await?;
    assert_eq!(mirror.as_array().map(Vec::len), Some(1));
    assert_eq!(mirror[0]["host"], b.ctx.host_id);
    assert_eq!(mirror[0]["target_waiting_on"], 1);
    assert_eq!(list(&a, &root).await?[0]["target_waiting_on"], 1);
    // The reverse edge must not include the remote wait on B in A's count.
    add_remote(&b, &other, &a, &lead).await?;
    let reverse = list(&b, &other).await?;
    let back = reverse
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["host"] == a.ctx.host_id)
        .ok_or_else(|| anyhow::anyhow!("missing reverse edge"))?;
    assert_eq!(back["target_waiting_on"], 0);
    call_as(
        &b.ctx,
        &as_agent(&b.ctx, &other),
        "agent.subscription.remove",
        json!({"id":child.id}),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(6), async {
        while list(&a, &root).await?[0]["target_waiting_on"] != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    prompt(&a, &lead.id, "go").await?;
    wait_notices(&b.ctx, &other.id, 1).await?;
    wait(&b, &other.id).await?;
    paseo_core::agent_api::settled(&b.ctx, paseo_agents::SUBSCRIPTIONS_LISTENER).await?;
    assert!(notices(&a.ctx, &lead.id).await?.is_empty());
    a.ctx
        .call(
            &as_agent(&a.ctx, &lead),
            Some(&b.ctx.host_id),
            "agent.subscription.remove",
            json!({"id":other.id}),
        )
        .await?;
    assert_eq!(list(&a, &lead).await?, json!([]));
    for e in [&a, &b] {
        e.ctx.cancel.cancel();
        paseo_agents::shutdown(&e.ctx).await;
    }
    Ok(())
}

#[tokio::test]
async fn lost_remote_ack_retries_once_across_restart() -> anyhow::Result<()> {
    let a = env().await?;
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&path)?).await?;
    let b = Env { dir, ctx };
    let link = Peer::link(&a.ctx, &b.ctx);
    let back = Peer::link(&b.ctx, &a.ctx);
    let parent = a.create(None).await?;
    struct OwnedWorkspace(String);
    #[async_trait::async_trait]
    impl paseo_core::scope::ScopeProvider for OwnedWorkspace {
        async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
            agent == self.0 && workspace_id == WS
        }
    }
    b.ctx
        .scopes
        .add(std::sync::Arc::new(OwnedWorkspace(agent_ref(
            &a.ctx, &parent,
        ))));
    let caller = as_agent(&a.ctx, &parent);
    let params = json!({"workspace_id":WS,"provider":"fake","op":"remote-create"});
    let child: Agent = serde_json::from_value(
        a.ctx
            .call(
                &caller,
                Some(&b.ctx.host_id),
                "agent.create",
                params.clone(),
            )
            .await?,
    )?;
    assert_eq!(list(&a, &parent).await?[0]["bound_to_parent"], true);
    back.lose_ack
        .store(true, std::sync::atomic::Ordering::SeqCst);
    prompt(&b, &child.id, "first").await?;
    wait_notices(&a.ctx, &parent.id, 1).await?;
    wait(&a, &parent.id).await?;
    paseo_core::agent_api::settled(&b.ctx, paseo_agents::SUBSCRIPTIONS_LISTENER).await?;
    wait_outbox(&b.ctx, 1).await?;
    b.ctx.cancel.cancel();
    paseo_agents::shutdown(&b.ctx).await;
    drop(b.ctx);
    let ctx = boot(b.dir.path(), Db::open(&path)?).await?;
    let b = Env { dir: b.dir, ctx };
    Peer::link(&b.ctx, &a.ctx);
    *paseo_core::lock(&link.destination) = b.ctx.downgrade();
    wait_outbox(&b.ctx, 0).await?;
    assert_eq!(notices(&a.ctx, &parent.id).await?.len(), 1);
    prompt(&b, &child.id, "next").await?;
    let got = wait_notices(&a.ctx, &parent.id, 2).await?;
    assert_eq!(got.len(), 2);
    assert!(
        got.iter()
            .all(|(_, from, _)| from == &agent_ref(&b.ctx, &child))
    );
    a.ctx
        .call(
            &caller,
            Some(&b.ctx.host_id),
            "agent.subscription.remove",
            json!({"id":child.id}),
        )
        .await?;
    let replay = a
        .ctx
        .call(&caller, Some(&b.ctx.host_id), "agent.create", params)
        .await?;
    assert_eq!(replay["id"], child.id);
    assert_eq!(list(&a, &parent).await?, json!([]));
    for e in [&a, &b] {
        e.ctx.cancel.cancel();
        paseo_agents::shutdown(&e.ctx).await;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_local_queue_write_retries_a_closed_notice() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(Some("hang")).await?;
    let worker = e.create(Some("hang")).await?;
    subscribe(&e, &parent, &worker).await?;
    e.ctx
        .db
        .call(|c| {
            Ok(c.execute_batch(
                "CREATE TRIGGER fail_notice BEFORE INSERT ON prompt_ops
         BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END;",
            )?)
        })
        .await?;
    e.call("agent.archive", json!({"id":worker.id})).await?;
    assert_eq!(list(&e, &parent).await?, json!([]));
    wait_outbox(&e.ctx, 1).await?;
    e.ctx
        .db
        .call(|c| Ok(c.execute_batch("DROP TRIGGER fail_notice")?))
        .await?;
    wait_outbox(&e.ctx, 0).await?;
    let queue = e.call("agent.queue", json!({"id":parent.id})).await?;
    assert_eq!(queue.as_array().map(Vec::len), Some(1), "{queue}");
    assert_eq!(queue[0]["from_agent"], agent_ref(&e.ctx, &worker));
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

#[tokio::test]
async fn archived_subscriber_retires_remote_delivery_after_reconnect() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let path = dir.path().join("paseo.db");
    let ctx = boot(dir.path(), Db::open(&path)?).await?;
    let a = Env { dir, ctx };
    let b = env().await?;
    Peer::link(&a.ctx, &b.ctx);
    let lead = a.create(None).await?;
    let target = b.create(None).await?;
    let caller = as_agent(&a.ctx, &lead);
    add_remote(&a, &lead, &b, &target).await?;
    a.call("agent.archive", json!({"id":lead.id})).await?;
    assert_eq!(list(&a, &lead).await?, json!([]));
    a.ctx.cancel.cancel();
    paseo_agents::shutdown(&a.ctx).await;
    drop(a.ctx);
    let ctx = boot(a.dir.path(), Db::open(&path)?).await?;
    Peer::link(&ctx, &b.ctx);
    tokio::time::timeout(Duration::from_secs(8), async {
        while call_as(&b.ctx, &caller, "agent.subscription.list", json!({})).await? != json!([]) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    for host in [&ctx, &b.ctx] {
        host.cancel.cancel();
        paseo_agents::shutdown(host).await;
    }
    Ok(())
}
