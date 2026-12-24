//! Queued prompts, steering and promotion.

use super::*;

#[tokio::test]
async fn prompts_queue_behind_a_running_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    assert_eq!(r["queued"], true);
    assert_eq!(r["position"], 1);
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(users, vec![json!("slow please"), json!("second")]);
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 2);
    // The second prompt went out only after the first turn ended.
    let prompts: Vec<_> = e
        .log()
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        of_kind(&items, TimelineKind::AssistantMessage)[0].data["text"],
        "part0 part1 part2 part3 part4 "
    );
    Ok(())
}

/// TS #12571: a queued prompt that starts its turn shows in the timeline before it leaves
/// the queue, so the composer's queue row and the new user message swap in one frame
/// instead of the row vanishing first.
#[tokio::test]
async fn queued_prompt_shows_in_the_timeline_before_it_leaves_the_queue() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut changes = e.ctx.changes.listen();
    let mut events = e.ctx.events.subscribe();
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    assert_eq!(r["queued"], true);
    let drained = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = events.recv().await?;
            if ev.kind == "agent.queue"
                && ev.data["agent_id"] == a.id.as_str()
                && ev.data["prompts"] == json!([])
            {
                return anyhow::Ok(());
            }
        }
    })
    .await;
    assert!(matches!(drained, Ok(Ok(()))), "queue never drained");
    // Everything broadcast before the queue event is already buffered.
    let mut shown = false;
    while let Ok(c) = changes.try_recv() {
        let item = &c.delta["item"];
        shown |=
            c.key == a.id && item["kind"] == "user_message" && item["data"]["text"] == "second";
    }
    assert!(
        shown,
        "the queue dropped the row before its user message was written"
    );
    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    Ok(())
}

/// An adapter that advertises the ACP steering extension gets `steer`:
/// `agent.steer` and `agent.queue.promote` inject into the running turn
/// instead of cancelling it; with no turn running, steering sends a prompt.
#[tokio::test]
async fn steering_injects_into_the_running_turn() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hang first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;

    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "nudge"}))
        .await?;
    assert_eq!(r, json!({"steered": true}));
    e.call("agent.prompt", json!({"id": a.id, "text": "second"}))
        .await?;
    let finish = e
        .call("agent.prompt", json!({"id": a.id, "text": "please finish"}))
        .await?;
    let tail = e
        .call("agent.prompt", json!({"id": a.id, "text": "tail"}))
        .await?;
    let r = e
        .call(
            "agent.queue.promote",
            json!({"id": a.id, "prompt": finish["prompt"]}),
        )
        .await?;
    assert_eq!(r["steered"], true);
    assert_eq!(r["cancelled"], false);
    assert_eq!(queue_texts(&r["queue"]), ["tail"]);
    assert_eq!(r["queue"][0]["id"], tail["prompt"]);

    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    assert!(done.capabilities.contains(&"steer".to_string()));
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| (i.data["text"].clone(), i.data["steered"] == true))
        .collect();
    assert_eq!(
        users,
        [
            (json!("hang first"), false),
            (json!("nudge"), true),
            (json!("second"), true),
            (json!("please finish"), true),
            (json!("tail"), false),
        ]
    );
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert!(
        ends.iter().all(|i| i.data["reason"] == "end_turn"),
        "{ends:?}"
    );
    let log = e.log();
    assert!(!log.iter().any(|m| m["method"] == "session/cancel"));
    let steers: Vec<_> = log
        .iter()
        .filter(|m| m["method"] == "_session/steering")
        .collect();
    assert_eq!(steers.len(), 2);
    assert_eq!(
        steers[1]["params"]["prompt"][0]["text"],
        "second\n\nplease finish"
    );
    assert_eq!(
        steers[0]["params"]["_meta"]["steering"]["idleBehavior"],
        "promptRequired"
    );
    assert_eq!(steers[0]["params"]["prompt"][0]["text"], "nudge");

    // Nothing runs: the text goes out as a prompt.
    let r = e
        .call("agent.steer", json!({"id": a.id, "text": "later"}))
        .await?;
    assert_eq!(r["steered"], false);
    assert_eq!(r["prompt"]["queued"], false);
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let last = of_kind(&items, TimelineKind::UserMessage)
        .last()
        .map(|i| i.data["text"].clone());
    assert_eq!(last, Some(json!("later")));
    Ok(())
}

/// Explicit interrupt skips steering even when available. Attachments
/// keep their place in the promoted group, and a command travels alone.
#[tokio::test]
async fn interrupt_promotes_fifo_through_the_first_command_boundary() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_STEERING = \"1\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hang first")).await?;
    until("prompt sent", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut ids = Vec::new();
    for text in ["diagram", "describe it", "/help", "last"] {
        let mut params = json!({"id":a.id, "text":text});
        if text == "diagram" {
            params["images"] = json!([{"mime":"image/png", "base64":RED_PNG}]);
        }
        let receipt = e.call("agent.prompt", params).await?;
        ids.push(receipt["prompt"].clone());
    }
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("uploads"))?.count(),
        1
    );
    let result = e
        .call(
            "agent.queue.promote",
            json!({"id":a.id, "prompt":ids[3], "behavior":"interrupt"}),
        )
        .await?;
    assert_eq!(result["cancelled"], true);
    assert_eq!(result["steered"], false);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let log = e.log();
    assert!(!log.iter().any(|m| m["method"] == "_session/steering"));
    let prompts: Vec<_> = log
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| &m["params"]["prompt"])
        .collect();
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[1][0]["text"], "diagram");
    assert_eq!(prompts[1][1]["data"], RED_PNG);
    assert_eq!(prompts[1][2]["text"], "describe it");
    assert_eq!(prompts[2][0]["text"], "/help");
    assert_eq!(prompts[3][0]["text"], "last");
    let items = e.items(&a.id).await?;
    let users = of_kind(&items, TimelineKind::UserMessage);
    assert_recorded_image(&e, &users[1].data);
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("uploads"))?.count(),
        1
    );
    assert!(users[2].data.get("images").is_none());
    let delivered: Vec<_> = users
        .iter()
        .skip(1)
        .map(|item| item.data["prompt"].clone())
        .collect();
    assert_eq!(delivered, ids);
    Ok(())
}

#[tokio::test]
async fn queue_draft_reads_the_whole_user_prompt_without_withdrawing_it() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    let text = "🐾".repeat(250);
    let images = json!([{"mime": "image/png", "base64": RED_PNG}]);
    let row = e
        .call(
            "agent.prompt",
            json!({"id":a.id, "text":text, "images":images}),
        )
        .await?;
    let params = json!({"id":a.id, "prompt":row["prompt"]});
    let queue = e.call("agent.queue", json!({"id":a.id})).await?;
    assert_eq!(queue[0]["editable"], true);
    assert_ne!(queue[0]["text"], text);
    let draft = e.call("agent.queue.draft", params.clone()).await?;
    assert_eq!(draft["text"], text);
    assert_eq!(draft["images"], images);
    assert_eq!(e.call("agent.queue", json!({"id":a.id})).await?, queue);
    e.call("agent.queue.remove", params.clone()).await?;
    let stale = e.call("agent.queue.draft", params).await;
    assert_eq!(stale.err().map(|e| e.code), Some("not_found".into()));
    e.call("agent.cancel", json!({"id":a.id})).await?;
    Ok(())
}

/// Queued prompts are addressable: listed in order, removed, and promoted
/// (which cancels the running turn and keeps the rest of the queue).
#[tokio::test]
async fn queued_prompts_can_be_listed_removed_and_promoted() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    let home = e.dir.path().to_path_buf();
    until("prompt sent", || {
        read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.queue", json!({"id": a.id}), None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));

    let mut ids = vec![];
    for (n, t) in ["second", "third", "fourth"].iter().enumerate() {
        let r = e
            .call("agent.prompt", json!({"id": a.id, "text": t}))
            .await?;
        assert_eq!(r["queued"], true);
        assert_eq!(r["position"], n + 1);
        ids.push(r["prompt"].as_str().unwrap_or_default().to_string());
    }
    assert!(ids.iter().all(|i| i.starts_with("prm_")), "{ids:?}");
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue_texts(&q), ["second", "third", "fourth"]);
    assert_eq!(q[0]["id"], ids[0].as_str());
    assert_eq!(q[0]["sender"], "phone");
    assert_eq!(q[2]["position"], 3);

    // Agent tokens may read the queue but not reorder or drop it.
    let agent_caller = Caller::Agent {
        name: "x".into(),
        agent_id: "agt_x".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    for method in [
        "agent.queue.promote",
        "agent.queue.remove",
        "agent.queue.draft",
    ] {
        let denied = e
            .ctx
            .call_local(
                agent_caller.clone(),
                method,
                json!({"id": a.id, "prompt": ids[2]}),
                None,
                None,
            )
            .await;
        assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    }

    let r = e
        .call("agent.queue.remove", json!({"id": a.id, "prompt": ids[1]}))
        .await?;
    assert_eq!(queue_texts(&r["queue"]), ["second", "fourth"]);
    let missing = e
        .call("agent.queue.remove", json!({"id": a.id, "prompt": ids[1]}))
        .await;
    assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

    let r = e
        .call("agent.queue.promote", json!({"id": a.id, "prompt": ids[2]}))
        .await?;
    assert_eq!(r["cancelled"], true);
    assert_eq!(queue_texts(&r["queue"]), ["second", "fourth"]);

    let done = e.wait(&a.id).await?;
    assert_eq!(done.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .iter()
        .map(|i| i.data["text"].clone())
        .collect();
    assert_eq!(
        users,
        [json!("hang first"), json!("second"), json!("fourth")]
    );
    let ends = of_kind(&items, TimelineKind::TurnEnd);
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].data["reason"], "cancelled");
    assert_eq!(ends[0].data["cancelled_by"], "phone");
    assert_eq!(ends[0].data["promoted"], ids[2].as_str());
    // Only the first turn was cancelled.
    assert_ne!(ends[1].data["reason"], "cancelled");
    let log = e.log();
    let last = log
        .iter()
        .rev()
        .find(|m| m["method"] == "session/prompt")
        .expect("promoted prompt sent");
    assert_eq!(last["params"]["prompt"][0]["text"], "second\n\nfourth");
    let cancels = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/cancel")
        .count();
    assert_eq!(cancels, 1);
    assert_eq!(e.call("agent.queue", json!({"id": a.id})).await?, json!([]));

    // The topic saw each change and ends empty.
    let mut last = Value::Null;
    while let Ok(Some(SubEvent::Delta { delta, .. })) =
        tokio::time::timeout(Duration::from_millis(200), sub.events.next()).await
    {
        last = delta;
    }
    assert_eq!(last, json!([]));
    Ok(())
}

/// Other crates queue prompts with a source label (thread mentions) through
/// the internal `agent.queue_prompt`; clients may not call it.
#[tokio::test]
async fn queue_prompt_labels_the_sender() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let params = json!({"id": a.id, "text": "from a thread", "sender": "thread:thr_1"});
    let denied = e.call("agent.queue_prompt", params.clone()).await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".to_string()));
    let r = e
        .ctx
        .call_local(Caller::Internal, "agent.queue_prompt", params, None, None)
        .await?;
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(q[0]["id"], r["prompt"]);
    assert_eq!(q[0]["sender"], "thread:thr_1");
    assert_ne!(q[0]["editable"], true);
    let denied = e
        .call(
            "agent.queue.draft",
            json!({"id":a.id, "prompt":r["prompt"]}),
        )
        .await;
    assert_eq!(denied.err().map(|err| err.code), Some("forbidden".into()));
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let last = of_kind(&items, TimelineKind::UserMessage)
        .last()
        .map(|i| i.data.clone())
        .unwrap_or_default();
    assert_eq!(last["text"], "from a thread");
    assert_eq!(last["sender"], "thread:thr_1");
    Ok(())
}

/// A change-request watch retries a digest with the same `op` after a
/// restart: the retry returns the first prompt id and queues nothing more.
#[tokio::test]
async fn queue_prompt_with_an_op_queues_once() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("slow please")).await?;
    let queue = |op: &str| {
        e.ctx.call_local(
            Caller::Internal,
            "agent.queue_prompt",
            json!({
                "id": a.id,
                "text": "Checks passed on aaa.",
                "sender": "change-request:https://github.com/o/r/pull/1",
                "op": op,
            }),
            None,
            None,
        )
    };
    let first = queue("change-request-digest:d1:a").await?;
    let again = queue("change-request-digest:d1:a").await?;
    assert_eq!(first["prompt"], again["prompt"]);
    let q = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(q.as_array().map(Vec::len), Some(1), "{q}");
    assert_ne!(q[0]["editable"], true);
    Ok(())
}

#[tokio::test]
async fn consecutive_thread_notifications_share_one_turn() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let permissions = e.call("agent.permissions", json!({"id": a.id})).await?;

    for (sender, text) in [
        ("thread:thr_1", "first update"),
        ("thread:thr_1", "second update"),
        ("phone", "direct prompt"),
        ("thread:thr_1", "third update"),
        ("thread:thr_2", "another thread"),
    ] {
        if sender == "phone" {
            let result = e
                .call("agent.prompt", json!({"id": a.id, "text": text}))
                .await?;
            assert_eq!(result["queued"], true);
        } else {
            let thread_id = sender.strip_prefix("thread:").expect("thread sender");
            let origin = paseo_core::origin::MessageOrigin::source("thread", thread_id);
            paseo_core::origin::scope(
                Some(origin),
                e.ctx.call_local(
                    Caller::Internal,
                    "agent.queue_prompt",
                    json!({"id": a.id, "text": text, "sender": sender}),
                    None,
                    None,
                ),
            )
            .await?;
        }
    }
    assert_eq!(
        queue_texts(&e.call("agent.queue", json!({"id": a.id})).await?),
        [
            "first update",
            "second update",
            "direct prompt",
            "third update",
            "another thread"
        ]
    );

    e.call(
        "agent.permission.respond",
        json!({"id": a.id, "request_id": permissions[0]["request_id"], "option_id": "allow"}),
    )
    .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);

    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .into_iter()
        .map(|i| (&i.data["sender"], &i.data["text"]))
        .collect();
    assert_eq!(
        users,
        [
            (&json!("phone"), &json!("needs permission")),
            (
                &json!("thread:thr_1"),
                &json!("first update\n\nsecond update")
            ),
            (&json!("phone"), &json!("direct prompt")),
            (&json!("thread:thr_1"), &json!("third update")),
            (&json!("thread:thr_2"), &json!("another thread")),
        ]
    );
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 5);
    assert_eq!(e.call("agent.queue", json!({"id": a.id})).await?, json!([]));
    Ok(())
}

#[tokio::test]
async fn promoting_one_thread_notification_keeps_the_next_separate() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hang first")).await?;
    until("prompt sent", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;

    let mut prompts = Vec::new();
    for text in ["first update", "second update"] {
        let result = e
            .ctx
            .call_local(
                Caller::Internal,
                "agent.queue_prompt",
                json!({"id": a.id, "text": text, "sender": "thread:thr_1"}),
                None,
                None,
            )
            .await?;
        prompts.push(result["prompt"].clone());
    }

    let promoted = e
        .call(
            "agent.queue.promote",
            json!({"id": a.id, "prompt": prompts[0]}),
        )
        .await?;
    assert_eq!(promoted["cancelled"], true);
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);

    let items = e.items(&a.id).await?;
    let users: Vec<_> = of_kind(&items, TimelineKind::UserMessage)
        .into_iter()
        .map(|i| &i.data["text"])
        .collect();
    assert_eq!(
        users,
        [
            &json!("hang first"),
            &json!("first update"),
            &json!("second update")
        ]
    );
    assert_eq!(of_kind(&items, TimelineKind::TurnEnd).len(), 3);
    Ok(())
}
