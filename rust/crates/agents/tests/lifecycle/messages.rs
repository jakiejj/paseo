//! Who sent a message and when.

use super::*;

/// Record changes move `updated_at` but never `last_turn_at`; a prompt and its turn do.
#[tokio::test]
async fn only_turns_move_last_turn_at() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    assert_eq!(a.last_turn_at, None, "a new agent has run no turn");

    e.call("agent.set_model", json!({"id": a.id, "model": "m2"}))
        .await?;
    e.call("agent.set_mode", json!({"id": a.id, "mode": "plan"}))
        .await?;
    e.call("agent.rename", json!({"id": a.id, "title": "renamed"}))
        .await?;
    e.call(
        "agent.tab.set",
        json!({"id": a.id, "client": "c1", "open": true}),
    )
    .await?;
    let edited: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(edited.last_turn_at, None, "record edits are not turns");

    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    let done = e.wait(&a.id).await?;
    let turned = done.last_turn_at.expect("a turn sets last_turn_at");
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage)[0].created_at;
    let end = of_kind(&items, TimelineKind::TurnEnd)
        .last()
        .map(|i| i.created_at)
        .expect("the turn ends");
    assert!(turned >= user, "stamped no earlier than the prompt");
    assert!(turned >= end, "the turn end stamps it too");

    // A rename after the turn keeps the turn's stamp.
    e.call("agent.rename", json!({"id": a.id, "title": "again"}))
        .await?;
    let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(after.last_turn_at, Some(turned));
    Ok(())
}

/// A prompt sets `last_user_message_at`, the time the workspace's "last prompt" sort reads; the
/// turn it starts sets `last_turn_at` only, and record edits never touch either.
#[tokio::test]
async fn a_prompt_sets_last_user_message_at() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    assert_eq!(a.last_user_message_at, None, "a new agent has no prompt");

    e.call("agent.prompt", json!({"id": a.id, "text": "hi"}))
        .await?;
    let done = e.wait(&a.id).await?;
    let prompted = done
        .last_user_message_at
        .expect("a prompt sets last_user_message_at");
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage)[0].created_at;
    assert!(prompted >= user, "stamped no earlier than the prompt row");

    e.call("agent.rename", json!({"id": a.id, "title": "again"}))
        .await?;
    let after: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(
        after.last_user_message_at,
        Some(prompted),
        "a rename keeps the prompt's stamp"
    );
    Ok(())
}

/// A device prompt as the daemon's connection records it.
fn phone_origin(via_host: Option<&str>) -> paseo_core::origin::MessageOrigin {
    paseo_core::origin::MessageOrigin {
        kind: "device".into(),
        device: Some(paseo_core::origin::OriginDevice {
            name: Some("Mo's iPhone".into()),
            kind: "ios".into(),
            platform: Some("ios".into()),
            app_version: Some("0.20.0".into()),
        }),
        client_id: Some("cid_phone".into()),
        via_host: via_host.map(str::to_owned),
        account_id: Some("owner".into()),
        ..Default::default()
    }
}

/// Every user message keeps who sent it on its timeline item, and `agent.origin` reads it
/// back: a device (routed through another host), a schedule, another agent, and a client
/// that did not describe itself. The provider is never told.
#[tokio::test]
async fn user_messages_record_their_origin() -> anyhow::Result<()> {
    use paseo_core::origin::{self, MessageOrigin};

    let e = env().await?;
    let a = e.create(None).await?;
    let origin_of = |params: Value| e.call("agent.origin", params);

    // A device, forwarded here by another cluster host.
    let prompt = e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "from the phone"}),
    );
    origin::scope(Some(phone_origin(Some("hst_m2"))), prompt).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(got["kind"], "device", "{got}");
    assert_eq!(
        got["device"],
        json!({"name": "Mo's iPhone", "kind": "ios", "platform": "ios", "app_version": "0.20.0"})
    );
    assert_eq!(got["via_host"], "hst_m2");
    assert_eq!(got["client_id"], "cid_phone");
    assert_eq!(got["account_id"], "owner");
    assert!(got["sent_at"].as_i64().is_some_and(|t| t > 0), "{got}");
    let phone_msg = got["message_id"].as_str().unwrap_or_default().to_string();
    let items = e.items(&a.id).await?;
    let user = of_kind(&items, TimelineKind::UserMessage);
    assert_eq!(user[0].id, phone_msg);
    assert_eq!(user[0].data["text"], "from the phone", "not in the text");
    let log = std::fs::read_to_string(e.dir.path().join("acp.log"))?;
    assert!(
        log.contains("from the phone") && !log.contains("iPhone") && !log.contains("cid_phone"),
        "the provider must not see the origin"
    );

    // A schedule's firing (heartbeats too) queues as the daemon itself.
    let queued = e.ctx.call_local(
        Caller::Internal,
        "agent.queue_prompt",
        json!({"id": a.id, "text": "nightly", "sender": "schedule:nightly"}),
        None,
        None,
    );
    origin::scope(Some(MessageOrigin::source("schedule", "sch_1")), queued).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(
        (&got["kind"], &got["source_id"]),
        (&json!("schedule"), &json!("sch_1"))
    );
    assert!(got.get("device").is_none(), "{got}");

    // A client that sent no device kind (an older app).
    let old = e.call("agent.prompt", json!({"id": a.id, "text": "old app"}));
    let unknown = MessageOrigin {
        kind: "device".into(),
        client_id: Some("cid_old".into()),
        ..Default::default()
    };
    origin::scope(Some(unknown), old).await?;
    e.wait(&a.id).await?;
    let got = origin_of(json!({"agent_id": a.id})).await?;
    assert_eq!(got["device"], Value::Null, "{got}");
    assert_eq!(got["reason"], "unknown device");

    // An earlier message by its id.
    let got = origin_of(json!({"agent_id": a.id, "message_id": phone_msg})).await?;
    assert_eq!(got["device"]["name"], "Mo's iPhone");
    let missing = origin_of(json!({"agent_id": a.id, "message_id": "itm_missing"})).await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

    // Another agent prompts its child; the child asks with no arguments.
    let parent = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let child = call_as(
        &e.ctx,
        &parent,
        "agent.create",
        json!({"workspace_id": WS, "provider": "fake"}),
    )
    .await?;
    let child_id = child["id"].as_str().unwrap_or_default().to_string();
    call_as(
        &e.ctx,
        &parent,
        "agent.prompt",
        json!({"id": child_id, "text": "do the thing"}),
    )
    .await?;
    e.wait(&child_id).await?;
    let me = Caller::Agent {
        name: "child".into(),
        agent_id: child_id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let got = call_as(&e.ctx, &me, "agent.origin", json!({})).await?;
    assert_eq!(got["kind"], "agent", "{got}");
    assert_eq!(
        got["source_id"],
        json!(paseo_core::agent_ref(&e.ctx.host_id, &a.id))
    );
    // A client names the agent; an agent out of scope may not look.
    let stranger = Caller::Agent {
        name: "y".into(),
        agent_id: "agt_y".into(),
        workspace_id: "wsp_other".into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = call_as(&e.ctx, &stranger, "agent.origin", json!({"agent_id": a.id})).await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    let need_id = origin_of(json!({})).await;
    assert_eq!(need_id.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

/// The origin crosses the holder connection with the prompt it belongs to.
#[cfg(unix)]
#[tokio::test]
async fn a_prompt_through_the_holder_keeps_its_origin() -> anyhow::Result<()> {
    use paseo_agents::{Agents, holder};

    let env = env().await?;
    let agent = env.create(None).await?;
    let agents = env.ctx.services.get::<Agents>().expect("agent runtime");
    let serving = tokio::spawn(holder::Listener::bind(agents)?.serve());
    let mut controller = holder::Controller::connect(env.dir.path()).await?;
    let caller = phone();
    let prompt = controller.prompt(&agent.id, "via the holder".into(), vec![], None, &caller);
    paseo_core::origin::scope(Some(phone_origin(None)), prompt).await?;
    env.wait(&agent.id).await?;
    let got = env
        .call("agent.origin", json!({"agent_id": agent.id}))
        .await?;
    assert_eq!(got["device"]["kind"], "ios", "{got}");
    assert_eq!(got["client_id"], "cid_phone");
    assert_eq!(got["account_id"], "owner");
    assert!(got.get("via_host").is_none(), "{got}");
    serving.abort();
    Ok(())
}
