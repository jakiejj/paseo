use super::*;

#[tokio::test]
async fn timeline_get_without_after_is_the_tail() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let all = e.items(&a.id).await?;
    let tail: Vec<TimelineItem> = serde_json::from_value(
        e.call("agent.timeline.get", json!({"id": a.id, "limit": 2}))
            .await?,
    )?;
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[1].index, all[all.len() - 1].index);
    assert_eq!(tail[0].index, all[all.len() - 2].index);
    Ok(())
}

#[tokio::test]
async fn status_is_starting_until_the_adapter_is_up() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"400\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let call = |m: &'static str, p: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(phone(), m, p, None, None).await }
    };
    let a: Agent = serde_json::from_value(
        call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hello"}),
        )
        .await?,
    )?;
    let home = dir.path().to_path_buf();
    until("initialize sent", || {
        read_log(&home).iter().any(|m| m["method"] == "initialize")
    })
    .await?;
    let got: Agent = serde_json::from_value(call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(got.status, AgentStatus::Starting);
    let done: Agent = serde_json::from_value(call("agent.wait", json!({"id": a.id})).await?)?;
    assert_eq!(done.status, AgentStatus::Idle);

    call("agent.prompt", json!({"id": a.id, "text": "hang"})).await?;
    let got: Agent = serde_json::from_value(call("agent.get", json!({"id": a.id})).await?)?;
    assert_eq!(got.status, AgentStatus::Running);
    call("agent.cancel", json!({"id": a.id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn archive_during_start_wins() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(dir.path(), ", FAKE_ACP_INIT_DELAY_MS = \"400\"")?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let a: Agent = serde_json::from_value(
        ctx.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hello"}),
            None,
            None,
        )
        .await?,
    )?;
    let home = dir.path().to_path_buf();
    until("initialize sent", || {
        read_log(&home).iter().any(|m| m["method"] == "initialize")
    })
    .await?;
    ctx.call_local(phone(), "agent.archive", json!({"id": a.id}), None, None)
        .await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let back: Agent = serde_json::from_value(
        ctx.call_local(phone(), "agent.get", json!({"id": a.id}), None, None)
            .await?,
    )?;
    assert!(back.archived);
    assert_eq!(back.status, AgentStatus::Closed);
    assert!(
        !read_log(&home)
            .iter()
            .any(|m| m["method"] == "session/prompt")
    );
    let tokens = ctx.auth.list().await?;
    assert!(
        tokens
            .iter()
            .filter(|t| t.agent_id.as_deref() == Some(a.id.as_str()))
            .all(|t| t.revoked_at.is_some())
    );
    ctx.cancel.cancel();
    Ok(())
}

async fn change_log_size(ctx: &Ctx, agent_id: &str) -> anyhow::Result<(i64, i64)> {
    let id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(delta)), 0) FROM changes WHERE topic='agent.timeline' AND key=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
}

fn assert_cut_at_the_item_budget(text: &str) {
    assert!(text.ends_with("…[truncated]"));
    assert!(
        (250_000..256 * 1024).contains(&text.len()),
        "{}",
        text.len()
    );
}

#[tokio::test]
async fn long_stream_keeps_the_change_log_linear() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("long")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let msg = of_kind(&items, TimelineKind::AssistantMessage);
    assert_eq!(msg.len(), 1);
    let text = msg[0].data["text"].as_str().unwrap_or_default();
    assert_cut_at_the_item_budget(text);
    let text_len = text.len() as i64;
    let (rows, bytes) = change_log_size(&e.ctx, &a.id).await?;
    eprintln!("long stream: {rows} change rows, {bytes} bytes for {text_len} bytes of text");
    assert_eq!(rows as usize, items.len(), "one change row per item");
    assert!(
        bytes < text_len * 12 / 10,
        "{bytes} bytes logged for {text_len} bytes of text"
    );
    Ok(())
}

#[tokio::test]
async fn long_stream_sends_appends_linear_in_the_text() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agent.timeline", json!({"id": a.id}), None)
        .await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "long"}))
        .await?;
    let mut texts: HashMap<String, String> = HashMap::new();
    let (mut bytes, mut appends, mut upserts) = (0usize, 0usize, 0usize);
    let mut done = false;
    while !done {
        let ev = tokio::time::timeout(Duration::from_secs(20), sub.events.next()).await?;
        let Some(SubEvent::Delta { delta, .. }) = ev else {
            anyhow::bail!("stream ended before the turn end");
        };
        bytes += serde_json::to_string(&delta)?.len();
        match delta["op"].as_str() {
            Some("append") => {
                appends += 1;
                let id = delta["id"].as_str().unwrap_or_default();
                let cur = texts.get_mut(id).expect("append before upsert");
                assert_eq!(
                    cur.encode_utf16().count() as u64,
                    delta["offset"].as_u64().unwrap_or(u64::MAX),
                    "append offset"
                );
                cur.push_str(delta["text"].as_str().unwrap_or_default());
            }
            Some("upsert") => {
                upserts += 1;
                let item = &delta["item"];
                if let Some(t) = item["data"]["text"].as_str() {
                    let id = item["id"].as_str().unwrap_or_default();
                    texts.insert(id.to_string(), t.to_string());
                }
                done = item["kind"] == "turn_end";
            }
            other => anyhow::bail!("unexpected op {other:?}"),
        }
    }
    let items = e.items(&a.id).await?;
    let msg = &of_kind(&items, TimelineKind::AssistantMessage)[0];
    let text = msg.data["text"].as_str().unwrap_or_default();
    assert_cut_at_the_item_budget(text);
    assert_eq!(texts.get(&msg.id).map(String::as_str), Some(text));
    eprintln!("long stream: {bytes} bytes in {appends} appends and {upserts} upserts");
    assert!(appends > 10, "{appends} appends");
    assert!(
        bytes < text.len() * 25 / 10,
        "{bytes} bytes sent for {} bytes of text",
        text.len()
    );
    Ok(())
}

fn apply_delta(rows: &mut HashMap<String, Value>, delta: &Value) {
    let id = delta["id"]
        .as_str()
        .or(delta["item"]["id"].as_str())
        .unwrap_or_default();
    if delta["op"] == "upsert" {
        rows.insert(id.into(), delta["item"].clone());
        return;
    }
    let row = rows.get_mut(id).expect("append before upsert");
    if delta["rev"].as_u64() < row["rev"].as_u64() {
        return;
    }
    let held: Vec<u16> = row["data"]["text"]
        .as_str()
        .unwrap_or_default()
        .encode_utf16()
        .collect();
    let offset = delta["offset"].as_u64().unwrap_or(u64::MAX) as usize;
    assert!(offset <= held.len(), "gap: {offset} > {}", held.len());
    let text = String::from_utf16_lossy(&held[..offset]);
    row["data"]["text"] = json!(text + delta["text"].as_str().unwrap_or_default());
    row["rev"] = delta["rev"].clone();
}

async fn follow_to_the_end(
    sub: &mut paseo_core::Subscription,
    rows: &mut HashMap<String, Value>,
    appends: usize,
) -> anyhow::Result<u64> {
    let (mut seen, mut last) = (0, 0);
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), sub.events.next()).await?;
        let Some(SubEvent::Delta { seq, delta }) = ev else {
            anyhow::bail!("stream ended before the turn end");
        };
        assert!(seq > last, "a live delta repeats seq {seq}");
        last = seq;
        apply_delta(rows, &delta);
        seen += usize::from(delta["op"] == "append");
        if delta["item"]["kind"] == "turn_end" || seen == appends {
            return Ok(seq);
        }
    }
}

#[tokio::test]
async fn a_reply_read_or_resumed_halfway_ends_up_whole() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let subscribe = |params: Value, from: Option<u64>| {
        e.ctx
            .subscribe_local(phone(), "agent.timeline", params, from)
    };
    let mut sub = subscribe(json!({"id": a.id}), None).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "long"}))
        .await?;
    let mut resumed = HashMap::new();
    let seq = follow_to_the_end(&mut sub, &mut resumed, 3).await?;
    drop(sub);

    let mut late = subscribe(json!({"id": a.id}), None).await?;
    let mut read: HashMap<String, Value> = HashMap::new();
    for row in late
        .snapshot
        .take()
        .unwrap_or_default()
        .as_array()
        .into_iter()
        .flatten()
    {
        read.insert(row["id"].as_str().unwrap_or_default().into(), row.clone());
    }
    let open = read.values().find(|r| r["done"] == false);
    assert!(open.is_some(), "the reply is still streaming: {read:?}");

    let mut again = subscribe(json!({"id": a.id}), Some(seq)).await?;
    assert!(again.snapshot.is_none());
    follow_to_the_end(&mut late, &mut read, usize::MAX).await?;
    follow_to_the_end(&mut again, &mut resumed, usize::MAX).await?;
    let items = e.items(&a.id).await?;
    let msg = &of_kind(&items, TimelineKind::AssistantMessage)[0];
    for rows in [&read, &resumed] {
        assert_eq!(rows[&msg.id]["data"], msg.data);
        assert_eq!(rows[&msg.id]["done"], true);
    }
    Ok(())
}

fn revs(rows: &Value) -> Vec<u64> {
    rows.as_array()
        .into_iter()
        .flatten()
        .map(|r| r["rev"].as_u64().unwrap_or(0))
        .collect()
}

#[tokio::test]
async fn timeline_page_does_not_decode_the_older_probe() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let id = a.id.clone();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE timeline_items SET kind='unknown_future_kind' WHERE agent_id=?1 AND idx=0",
                [id],
            )?;
            Ok(())
        })
        .await?;
    let page = e
        .call(
            "agent.timeline.page",
            json!({"id": a.id, "before": 2, "limit": 1}),
        )
        .await?;
    assert_eq!(page["items"][0]["index"], 1);
    assert_eq!(page["has_more"], true);
    assert!(
        e.call(
            "agent.timeline.page",
            json!({"id": a.id, "before": 1, "limit": 1})
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn timeline_pages_back_in_order() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "again"}))
        .await?;
    e.wait(&a.id).await?;
    let all = e.call("agent.timeline.get", json!({"id": a.id})).await?;
    let all_ids: Vec<Value> = all
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["id"].clone())
        .collect();
    assert!(all_ids.len() > 6, "{all}");
    let mut r = revs(&all);
    assert!(r.iter().all(|&r| r > 0), "{all}");
    r.sort();
    r.dedup();
    assert_eq!(r.len(), all_ids.len());

    let mut before: Option<u64> = None;
    let mut paged: Vec<Value> = vec![];
    loop {
        let mut p = json!({"id": a.id, "limit": 3});
        if let Some(b) = before {
            p["before"] = json!(b);
        }
        let page = e.call("agent.timeline.page", p).await?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        assert!(!items.is_empty() && items.len() <= 3, "{page}");
        before = items[0]["index"].as_u64();
        let mut ids: Vec<Value> = items.iter().map(|i| i["id"].clone()).collect();
        ids.append(&mut paged);
        paged = ids;
        if page["has_more"] != true {
            break;
        }
    }
    assert_eq!(paged, all_ids);
    Ok(())
}

#[tokio::test]
async fn timeline_resumes_from_a_rev_across_restarts() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a: Agent = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
        )
        .await?,
    )?;
    call_as(&ctx1, &phone(), "agent.wait", json!({"id": a.id})).await?;
    let first = call_as(&ctx1, &phone(), "agent.timeline.get", json!({"id": a.id})).await?;
    let seen = revs(&first).into_iter().max().unwrap_or(0);
    assert!(seen > 0);
    ctx1.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let sub = ctx2
        .subscribe_local(
            phone(),
            "agent.timeline",
            json!({"id": a.id, "since_rev": seen}),
            None,
        )
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));
    drop(sub);

    call_as(
        &ctx2,
        &phone(),
        "agent.prompt",
        json!({"id": a.id, "text": "again"}),
    )
    .await?;
    call_as(&ctx2, &phone(), "agent.wait", json!({"id": a.id})).await?;
    let sub = ctx2
        .subscribe_local(
            phone(),
            "agent.timeline",
            json!({"id": a.id, "since_rev": seen}),
            None,
        )
        .await?;
    let snap = sub.snapshot.unwrap_or_default();
    let fresh = revs(&snap);
    assert!(
        !fresh.is_empty() && fresh.iter().all(|&r| r > seen),
        "{snap}"
    );
    let first_ids: Vec<&Value> = first
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| &i["id"])
        .collect();
    assert!(
        snap.as_array()
            .into_iter()
            .flatten()
            .all(|i| !first_ids.contains(&&i["id"])),
        "{snap}"
    );
    assert!(
        snap.as_array()
            .into_iter()
            .flatten()
            .any(|i| i["kind"] == "user_message" && i["data"]["text"] == "again"),
        "{snap}"
    );
    Ok(())
}

#[tokio::test]
async fn answered_question_stays_on_the_saved_tool_call_after_reopen() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let agent: Agent = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.create",
            json!({
                "workspace_id": WS, "provider": "fake", "prompt": "ask a question"
            }),
        )
        .await?,
    )?;
    let mut pending = None;
    for _ in 0..200 {
        let rows: Vec<TimelineItem> = serde_json::from_value(
            call_as(
                &ctx1,
                &phone(),
                "agent.timeline.get",
                json!({"id": agent.id}),
            )
            .await?,
        )?;
        if let Some(permission) = of_kind(&rows, TimelineKind::Permission).first() {
            pending = Some((*permission).clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let permission = pending.ok_or_else(|| anyhow::anyhow!("fake question did not arrive"))?;
    let request_id = permission.data["request_id"].as_str().unwrap_or_default();
    call_as(
        &ctx1,
        &phone(),
        "agent.permission.respond",
        json!({"id": agent.id, "request_id": request_id, "option_id": "submit", "answers": {
            "Which path should we take?": "Wide",
            "Which languages?": "Rust",
            "DB": "DuckDB",
        }}),
    )
    .await?;
    call_as(&ctx1, &phone(), "agent.wait", json!({"id": agent.id})).await?;
    let saved: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx1,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let call = of_kind(&saved, TimelineKind::ToolCall)
        .into_iter()
        .find(|item| item.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("missing answered question tool call before reopen"))?;
    assert_eq!(call.data["detail"]["questions"][0]["answer"], "Wide");
    assert_eq!(call.data["detail"]["questions"][2]["answer"], "DuckDB");

    ctx1.cancel.cancel();
    paseo_agents::shutdown(&ctx1).await;
    drop(ctx1);

    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    let reopened: Vec<TimelineItem> = serde_json::from_value(
        call_as(
            &ctx2,
            &phone(),
            "agent.timeline.get",
            json!({"id": agent.id}),
        )
        .await?,
    )?;
    let call = of_kind(&reopened, TimelineKind::ToolCall)
        .into_iter()
        .find(|item| item.data["tool_call_id"] == "q1")
        .ok_or_else(|| anyhow::anyhow!("missing answered question tool call after reopen"))?;
    assert_eq!(call.data["detail"]["questions"][0]["answer"], "Wide");
    assert_eq!(call.data["detail"]["questions"][2]["answer"], "DuckDB");
    ctx2.cancel.cancel();
    paseo_agents::shutdown(&ctx2).await;
    Ok(())
}

#[tokio::test]
async fn timeline_get_caps_the_limit() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let all = e.items(&a.id).await?;
    assert!(all.len() > 1);
    let get = |p: Value| async {
        let v = e.call("agent.timeline.get", p).await?;
        anyhow::Ok(serde_json::from_value::<Vec<TimelineItem>>(v)?)
    };
    assert_eq!(
        get(json!({"id": a.id, "limit": u64::MAX})).await?.len(),
        all.len()
    );
    assert_eq!(get(json!({"id": a.id, "limit": 0})).await?.len(), 1);
    assert!(
        get(json!({"id": a.id, "after": u64::MAX}))
            .await?
            .is_empty()
    );
    let after_all = get(json!({"id": a.id, "after": 0, "limit": u64::MAX})).await?;
    assert_eq!(after_all.len(), all.len() - 1);
    Ok(())
}

#[tokio::test]
async fn subagent_updates_stay_out_of_the_parent_timeline() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("run a subagent")).await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TimelineKind::UserMessage,
            TimelineKind::ToolCall,
            TimelineKind::AssistantMessage,
            TimelineKind::TurnEnd,
        ],
        "{items:?}"
    );
    assert_eq!(items[1].data["tool_call_id"], "agent-1");
    assert_eq!(items[1].data["status"], "completed");
    assert_eq!(
        items[2].data["text"],
        "Started the explorer. Meanwhile I keep working."
    );
    Ok(())
}
