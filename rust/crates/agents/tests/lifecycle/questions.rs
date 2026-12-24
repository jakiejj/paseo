//! Questions and permission requests.

use super::*;

/// The `answer: <json>` the fake echoes once the agent's turn ends.
async fn echoed_answer(e: &Env, id: &str) -> anyhow::Result<Value> {
    for _ in 0..200 {
        let items = e.items(id).await?;
        if !of_kind(&items, TimelineKind::TurnEnd).is_empty() {
            let text = of_kind(&items, TimelineKind::AssistantMessage)
                .last()
                .and_then(|i| i.data["text"].as_str().map(String::from))
                .unwrap_or_default();
            let json = text.strip_prefix("answer: ").unwrap_or_default();
            return Ok(serde_json::from_str(json)?);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("turn did not end")
}

#[tokio::test]
async fn initialize_advertises_form_elicitation() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let init = e
        .log()
        .into_iter()
        .find(|m| m["method"] == "initialize")
        .ok_or_else(|| anyhow::anyhow!("no initialize"))?;
    assert_eq!(
        init["params"]["clientCapabilities"]["elicitation"],
        json!({"form": {}})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    assert!(!perm.done);
    assert_eq!(perm.data["question"], true);
    assert_eq!(perm.data["tool_call_id"], "q1");
    assert_eq!(
        perm.data["options"],
        json!([
            {"id": "submit", "name": "Submit", "kind": "allow_once"},
            {"id": "dismiss", "name": "Dismiss", "kind": "reject_once"},
        ])
    );
    assert!(perm.data.get("requested_schema").is_none());
    let qs = &perm.data["detail"]["questions"];
    assert_eq!(qs.as_array().map(Vec::len), Some(3), "{qs}");
    assert_eq!(qs[0]["question"], "Which path should we take?");
    assert_eq!(qs[0]["header"], "Path");
    assert_eq!(qs[0]["multi_select"], false);
    assert_eq!(qs[0]["allow_other"], true);
    assert_eq!(
        qs[0]["options"][1],
        json!({"label": "Wide", "description": "about Wide"})
    );
    assert_eq!(qs[1]["multi_select"], true);
    raised(&e.ctx, AttentionKind::PermissionPending, &a.id).await?;
    let request_id = perm.data["request_id"].as_str().unwrap_or_default();
    let listed = e.call("agent.permissions", json!({"id": a.id})).await?;
    assert_eq!(listed[0]["questions"], *qs);

    // Submit needs answers; answers must name a question; other items take none.
    for (params, why) in [
        (json!({"option_id": "submit"}), "no answers"),
        (
            json!({"option_id": "submit", "answers": {}}),
            "empty answers",
        ),
        (
            json!({"option_id": "submit", "answers": {"Who?": "me"}}),
            "unknown question",
        ),
        (
            json!({"option_id": "dismiss", "answers": {"Path": "Wide"}}),
            "dismiss with answers",
        ),
    ] {
        let mut p = params;
        p["id"] = json!(a.id);
        p["request_id"] = json!(request_id);
        let res = e.call("agent.permission.respond", p).await;
        assert_eq!(
            res.err().map(|e| e.code),
            Some("bad_request".into()),
            "{why}"
        );
    }

    // Single select by label, multi select with free text, custom text for a
    // single select (keyed by header, as the app's form does).
    let answered: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.decide",
            json!({"id": a.id, "request_id": request_id, "behavior":"allow", "answers": {
                "Path": "Wide",
                "Which languages?": "Rust, Zig, Haskell",
                "DB": "DuckDB",
            }}),
        )
        .await?,
    )?;
    assert!(answered.done);
    assert_eq!(answered.data["answer"], "submit");
    assert_eq!(answered.data["answers"]["question_2"], "DuckDB");
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "accept", "content": {
            "question_0": "Wide",
            "question_1": ["Rust", "Zig"],
            "question_1_custom": "Haskell",
            "question_2_custom": "DuckDB",
        }})
    );
    // The asking tool call shows what was answered.
    let items = e.items(&a.id).await?;
    let call = of_kind(&items, TimelineKind::ToolCall)
        .into_iter()
        .find(|i| i.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("no q1 tool call"))?;
    let shown = &call.data["detail"]["questions"];
    assert_eq!(shown[0]["answer"], "Wide", "{shown}");
    assert_eq!(shown[1]["answer"], "Rust, Zig, Haskell");
    assert_eq!(shown[2]["answer"], "DuckDB");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

/// The app's question form keys each answer by both its header and its
/// question text (headers may repeat); that is one answer per question.
#[tokio::test]
async fn question_form_decide_takes_header_and_question_keys() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    let answered: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.decide",
            json!({"id": a.id, "request_id": perm.data["request_id"], "behavior": "allow", "answers": {
                "Path": "Wide",
                "Which path should we take?": "Wide",
                "Langs": "Rust, Zig, Haskell",
                "Which languages?": "Rust, Zig, Haskell",
                "DB": "DuckDB",
                "Which database?": "DuckDB",
            }}),
        )
        .await?,
    )?;
    assert!(answered.done);
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "accept", "content": {
            "question_0": "Wide",
            "question_1": ["Rust", "Zig"],
            "question_1_custom": "Haskell",
            "question_2_custom": "DuckDB",
        }})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_dismiss_declines() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "ask a question").await?;
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "dismiss"}),
    )
    .await?;
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"action": "decline"})
    );
    Ok(())
}

#[tokio::test]
async fn question_form_cancelled_with_the_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "ask a question").await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    // The fake ends the turn on the reply; the reply is a cancel.
    let log = || {
        e.log()
            .into_iter()
            .any(|m| m["result"] == json!({"action": "cancel"}))
    };
    until("cancel reply", log).await?;
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn question_form_withdrawn_by_the_agent() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "ask a question, then withdraw").await?;
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"code": -32800, "message": "request cancelled"})
    );
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

#[tokio::test]
async fn question_form_after_the_turn_does_not_block() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("late form")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let mut perm = None;
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        if let Some(p) = of_kind(&items, TimelineKind::Permission).first() {
            perm = Some((*p).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let perm = perm.ok_or_else(|| anyhow::anyhow!("no question"))?;
    assert_eq!(perm.data["async"], true);
    assert_eq!(perm.data["detail"]["questions"][0]["field"], "question_0");
    let agent: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(agent.status, AgentStatus::Idle);
    raised(&e.ctx, AttentionKind::PermissionPending, &a.id).await?;
    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "submit",
               "answers": {"question_0": "Mo"}}),
    )
    .await?;
    let agent: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(agent.status, AgentStatus::Idle);
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

#[tokio::test]
async fn a_new_message_dismisses_an_unanswered_async_question() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("late form")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let mut perm = None;
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        if let Some(p) = of_kind(&items, TimelineKind::Permission).first() {
            perm = Some((*p).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let perm = perm.ok_or_else(|| anyhow::anyhow!("no question"))?;
    e.call(
        "agent.prompt",
        json!({"id": a.id, "text": "something else"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let same = items
        .iter()
        .find(|i| i.id == perm.id)
        .ok_or_else(|| anyhow::anyhow!("question item gone"))?;
    assert!(same.done);
    assert_eq!(same.data["answer"], "dismiss");
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

#[tokio::test]
async fn permission_withdrawn_by_the_agent() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, _) = ask(&e, "needs permission, then withdraw").await?;
    raised(&e.ctx, AttentionKind::PermissionPending, &a.id).await?;
    assert_eq!(
        echoed_answer(&e, &a.id).await?,
        json!({"code": -32800, "message": "request cancelled"})
    );
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    assert_eq!(
        e.call("agent.permissions", json!({"id": a.id})).await?,
        json!([])
    );
    assert!(
        !attention(&e.ctx)
            .await?
            .contains(&(AttentionKind::PermissionPending, a.id.clone()))
    );
    Ok(())
}

/// Answering a request the agent already withdrew fails, and nothing more
/// reaches the agent: one reply (the cancel), one answer on the item.
#[tokio::test]
async fn answering_a_withdrawn_permission_is_not_found() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission, then withdraw").await?;
    let cancelled = json!({"code": -32800, "message": "request cancelled"});
    assert_eq!(echoed_answer(&e, &a.id).await?, cancelled);
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert!(perms[0].done);
    assert_eq!(perms[0].data["answer"], "cancelled");
    assert!(perms[0].data.get("answered_by").is_none());
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["error"], cancelled);
    Ok(())
}

/// A withdrawal that arrives after the answer changes nothing: the agent
/// got the answer, once, and the item keeps it.
#[tokio::test]
async fn a_late_withdrawal_keeps_the_answer() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission, then withdraw late").await?;
    let item: TimelineItem = serde_json::from_value(
        e.call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await?,
    )?;
    assert_eq!(item.data["answer"], "allow");
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    assert_eq!(echoed_answer(&e, &a.id).await?, allow);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].data["answer"], "allow");
    assert_eq!(perms[0].data["answered_by"], "phone");
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["result"], allow);
    // Answering again: it is gone.
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "reject"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    Ok(())
}

/// Answering after the turn was cancelled fails; the agent got only the
/// cancel outcome and the item keeps `cancelled`.
#[tokio::test]
async fn answering_a_permission_cancelled_with_the_turn_is_not_found() -> anyhow::Result<()> {
    let e = env().await?;
    let (a, perm) = ask(&e, "needs permission").await?;
    e.call("agent.cancel", json!({"id": a.id})).await?;
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow"}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("not_found".into()));
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perms = of_kind(&items, TimelineKind::Permission);
    assert_eq!(perms.len(), 1);
    assert_eq!(perms[0].data["answer"], "cancelled");
    let log = e.log();
    let sent = replies(&log);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0]["result"],
        json!({"outcome": {"outcome": "cancelled"}})
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_forms_are_cancelled() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("a number form")).await?;
    assert_eq!(echoed_answer(&e, &a.id).await?, json!({"action": "cancel"}));
    let items = e.items(&a.id).await?;
    assert!(of_kind(&items, TimelineKind::Permission).is_empty());
    Ok(())
}

#[tokio::test]
async fn answers_are_only_for_questions() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    let res = e
        .call(
            "agent.permission.respond",
            json!({"id": a.id, "request_id": perm.data["request_id"], "option_id": "allow",
                   "answers": {"x": "y"}}),
        )
        .await;
    assert_eq!(res.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

#[tokio::test]
async fn overlapping_reviews_keep_the_agent_blocked_until_both_are_answered() -> anyhow::Result<()>
{
    let e = env().await?;
    let mut directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let a = e.create(Some("parallel permission")).await?;
    let rows = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = directory.events.next().await {
            if let SubEvent::Delta { delta, .. } = event
                && let Some(rows) = delta["item"]["pending_permissions"].as_array()
                && rows.len() == 2
            {
                return Ok(rows.clone());
            }
        }
        Err(anyhow::anyhow!("agents ended before both requests arrived"))
    })
    .await??;
    let request = |call: &str| {
        rows.iter()
            .find(|p| p["tool_call_id"] == call)
            .map(|p| p["request_id"].clone())
            .unwrap_or_default()
    };
    let first = json!({"id":a.id,"request_id":request("p1"),"behavior":"allow","selected_action_id":"allow"});
    e.call("agent.permission.decide", first.clone()).await?;
    assert!(e.call("agent.permission.decide", first).await.is_err());
    let second = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?
        .snapshot
        .unwrap_or_default();
    assert_eq!(second[0]["status"], "blocked");
    assert_eq!(
        second[0]["pending_permissions"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        second[0]["pending_permissions"][0]["request_id"],
        request("p2")
    );
    e.call(
        "agent.permission.decide",
        json!({"id":a.id,"request_id":request("p2"),"behavior":"deny"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

/// Ask from `agent`'s chat as the daemon does, and wait for the card.
async fn ask_host_approval(
    e: &Env,
    agent: &str,
) -> anyhow::Result<(tokio::task::JoinHandle<ApiResult<Value>>, TimelineItem)> {
    let (ctx, id) = (e.ctx.clone(), agent.to_string());
    let asked = tokio::spawn(async move {
        let params = json!({"id": id, "title": "Turn it on?", "text": "Why", "approve": "Turn on"});
        call_as(&ctx, &Caller::Internal, "agent.host_approval.ask", params).await
    });
    for _ in 0..200 {
        let items = e.items(agent).await?;
        if let Some(card) = of_kind(&items, TimelineKind::Permission)
            .into_iter()
            .find(|i| !i.done && i.data["host_approval"] == true)
        {
            return Ok((asked, card.clone()));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("no approval card")
}

/// A change to the host: only a person who may manage tunnels answers, and
/// only through the app's own method.
#[tokio::test]
async fn host_approval_is_answered_by_a_person_only() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let (asked, card) = ask_host_approval(&e, &a.id).await?;
    raised(&e.ctx, AttentionKind::PermissionPending, &a.id).await?;
    assert_eq!(card.data["title"], "Turn it on?");
    assert_eq!(card.data["detail"]["text"], "Why");
    assert_eq!(card.data["options"][0]["name"], "Turn on");
    let request_id = card.data["request_id"].clone();

    // One question at a time.
    let again = json!({"id": a.id, "title": "t", "text": "x", "approve": "y"});
    let again = call_as(&e.ctx, &Caller::Internal, "agent.host_approval.ask", again).await;
    assert_eq!(again.err().map(|e| e.code), Some("conflict".into()));

    // The method agents and outside MCP apps reach refuses it from everyone.
    let option = json!({"id": a.id, "request_id": request_id, "option_id": "approve"});
    for caller in [phone(), agent_caller(&e, "agt_x"), agent_caller(&e, &a.id)] {
        let r = call_as(&e.ctx, &caller, "agent.permission.respond", option.clone()).await;
        assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    }
    let allow = json!({"id": a.id, "request_id": request_id, "behavior": "allow"});
    let writer = Caller::Client {
        name: "tablet".into(),
        account_id: paseo_core::auth::OWNER_ACCOUNT.into(),
        grants: Some(paseo_core::permissions::AGENT_PERMISSIONS),
    };
    for caller in [writer, agent_caller(&e, "agt_x")] {
        let r = call_as(&e.ctx, &caller, "agent.permission.decide", allow.clone()).await;
        assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    }
    assert!(!asked.is_finished());

    let r = call_as(&e.ctx, &phone(), "agent.permission.decide", allow).await?;
    assert_eq!(r["data"]["answered_by"], "phone");
    assert_eq!(asked.await??, json!({"approved": true}));

    let (asked, card) = ask_host_approval(&e, &a.id).await?;
    let deny = json!({"id": a.id, "request_id": card.data["request_id"], "behavior": "deny"});
    call_as(&e.ctx, &phone(), "agent.permission.decide", deny).await?;
    assert_eq!(asked.await??, json!({"approved": false}));
    Ok(())
}

/// The asking call went away (the daemon restarted, the tool call ended).
#[tokio::test]
async fn host_approval_is_withdrawn_when_the_call_is_dropped() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let (asked, card) = ask_host_approval(&e, &a.id).await?;
    asked.abort();
    for _ in 0..200 {
        let items = e.items(&a.id).await?;
        let done = items.iter().find(|i| i.id == card.id && i.done);
        if let Some(item) = done {
            assert_eq!(item.data["answer"], "cancelled");
            let left = e.call("agent.permissions", json!({"id": a.id})).await?;
            assert_eq!(left, json!([]));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("the card stayed open")
}
