//! Archive, unarchive and delete.

use super::*;

#[tokio::test]
async fn deleted_agent_stays_deleted_under_concurrent_get() -> anyhow::Result<()> {
    let e = env().await?;
    for _ in 0..20 {
        let a = e.create(None).await?;
        e.call("agent.archive", json!({"id": a.id})).await?;
        let id = a.id.clone();
        let poke = async {
            for _ in 0..50 {
                if e.call("agent.get", json!({"id": id})).await.is_ok() {
                    let _ = e
                        .call("agent.rename", json!({"id": id, "title": "back"}))
                        .await;
                }
                tokio::task::yield_now().await;
            }
        };
        let (del, ()) = tokio::join!(e.call("agent.delete", json!({"id": a.id})), poke);
        del?;
        let gone = e.call("agent.get", json!({"id": a.id})).await;
        assert_eq!(gone.err().map(|e| e.code), Some("not_found".into()));
        let list = e.call("agent.list", json!({"archived": true})).await?;
        assert!(!list.to_string().contains(&a.id), "{list}");
    }
    Ok(())
}

#[tokio::test]
async fn archive_scoping_and_unsupported() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;

    // The fake advertises no steering without `FAKE_ACP_STEERING`, and no
    // background tasks.
    for m in ["agent.steer", "agent.tasks", "agent.task.stop"] {
        let r = e.call(m, json!({"id": a.id, "text": "x"})).await;
        assert_eq!(r.err().map(|e| e.code), Some("unsupported".into()), "{m}");
    }
    // This adapter reports no config options.
    let r = e
        .call(
            "agent.set_option",
            json!({"id": a.id, "key": "thought_level", "value": "high"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("unsupported".into()));
    let r = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "nope"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    let r = e
        .call(
            "agent.create",
            json!({"workspace_id": "wks_missing", "provider": "fake"}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("not_found".into()));

    // Agents are scoped to their workspace plus their children's; children
    // get the caller, host-qualified, as parent.
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let child: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me.clone(),
                "agent.create",
                json!({"provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(child.workspace_id, a.workspace_id);
    let a_ref = format!("{}/{}", e.ctx.host_id, a.id);
    assert_eq!(child.parent.as_deref(), Some(a_ref.as_str()));
    // Neither a client nor a caller on a different host has a local workspace to inherit.
    let remote = Caller::Agent {
        name: "remote".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: "another-host".into(),
        account_id: None,
        grants: None,
    };
    for result in [
        e.call("agent.create", json!({"provider": "fake"})).await,
        e.ctx
            .call_local(
                remote,
                "agent.create",
                json!({"provider": "fake"}),
                None,
                None,
            )
            .await,
    ] {
        assert_eq!(
            result.expect_err("invalid workspace request").code,
            "bad_request"
        );
    }
    // Any workspace: the child brings it into the caller's scope.
    let far: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me.clone(),
                "agent.create",
                json!({"workspace_id": "wks_2", "provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(far.workspace_id, "wks_2");
    assert_eq!(far.parent.as_deref(), Some(a_ref.as_str()));
    e.ctx
        .call_local(me.clone(), "agent.get", json!({"id": far.id}), None, None)
        .await?;
    let other = Caller::Agent {
        name: "o".into(),
        agent_id: "agt_o".into(),
        workspace_id: "wks_2".into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    // Agents see every agent on the host, as in TS `list_agents`.
    e.ctx
        .call_local(other.clone(), "agent.get", json!({"id": a.id}), None, None)
        .await?;
    let listed = e
        .ctx
        .call_local(
            other.clone(),
            "agent.list",
            json!({"workspace_id": WS}),
            None,
            None,
        )
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(2));
    let listed = e
        .ctx
        .call_local(other, "agent.list", json!({}), None, None)
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(3));
    let listed = e
        .ctx
        .call_local(me.clone(), "agent.list", json!({}), None, None)
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(3));
    let listed = e
        .ctx
        .call_local(
            me,
            "agent.list",
            json!({"workspace_id": "wks_2"}),
            None,
            None,
        )
        .await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(1));

    let archived: Agent =
        serde_json::from_value(e.call("agent.archive", json!({"id": a.id})).await?)?;
    assert!(archived.archived);
    let time = serde_json::to_value(&archived)?["archived_at"].clone();
    assert!(time.is_number());
    let renamed = e
        .call("agent.rename", json!({"id":a.id,"title":"After archive"}))
        .await?;
    assert_eq!(renamed["archived_at"], time);
    assert_eq!(archived.status, AgentStatus::Closed);
    let r = e
        .call("agent.prompt", json!({"id": a.id, "text": "more"}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    let tokens = e.ctx.auth.list().await?;
    assert!(
        tokens
            .iter()
            .filter(|t| t.agent_id.as_deref() == Some(a.id.as_str()))
            .all(|t| t.revoked_at.is_some())
    );
    // The same-workspace child went with it; the one in wks_2 did not.
    let live = e.call("agent.list", json!({"archived": false})).await?;
    assert_eq!(live.as_array().map(Vec::len), Some(1));
    assert_eq!(live[0]["id"], json!(far.id));
    assert!(
        live[0]["parent"].is_null(),
        "a cross-workspace child must become a root"
    );
    let child: Agent = serde_json::from_value(e.call("agent.get", json!({"id": child.id})).await?)?;
    assert!(child.archived);

    let back: Agent =
        serde_json::from_value(e.call("agent.unarchive", json!({"id": a.id})).await?)?;
    assert!(serde_json::to_value(&back)?["archived_at"].is_null());
    assert_eq!(back.status, AgentStatus::Idle);
    e.call("agent.prompt", json!({"id": a.id, "text": "more"}))
        .await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    Ok(())
}

/// The user may prompt any agent, children included, and a child the user
/// has open in a tab is detached, not archived, with its parent.
#[tokio::test]
async fn children_take_user_prompts_and_open_tabs_survive_parent_archive() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let mut kids = vec![];
    for _ in 0..2 {
        let kid: Agent = serde_json::from_value(
            e.ctx
                .call_local(
                    me.clone(),
                    "agent.create",
                    json!({"workspace_id": WS, "provider": "fake"}),
                    None,
                    None,
                )
                .await?,
        )?;
        kids.push(kid);
    }
    let (open, closed) = (&kids[0], &kids[1]);

    // A client prompts a child it did not create.
    e.call(
        "agent.prompt",
        json!({"id": open.id, "text": "hi from the user"}),
    )
    .await?;
    assert_eq!(e.wait(&open.id).await?.status, AgentStatus::Idle);

    // Open-tab marks are per client and idempotent; closing one clears it.
    for client in ["c1", "c1", "c2"] {
        e.call(
            "agent.tab.set",
            json!({"id": open.id, "client": client, "open": true}),
        )
        .await?;
    }
    let got: Agent = serde_json::from_value(
        e.call(
            "agent.tab.set",
            json!({"id": open.id, "client": "c2", "open": false}),
        )
        .await?,
    )?;
    assert_eq!(got.open_tabs, vec!["c1".to_string()]);
    e.call(
        "agent.tab.set",
        json!({"id": closed.id, "client": "c1", "open": true}),
    )
    .await?;
    e.call(
        "agent.tab.set",
        json!({"id": closed.id, "client": "c1", "open": false}),
    )
    .await?;
    // Agents do not mark tabs.
    let r = e
        .ctx
        .call_local(
            me,
            "agent.tab.set",
            json!({"id": open.id, "client": "x", "open": true}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));

    e.call("agent.archive", json!({"id": a.id})).await?;
    let kept: Agent = serde_json::from_value(e.call("agent.get", json!({"id": open.id})).await?)?;
    assert!(!kept.archived);
    assert_eq!(kept.parent, None);
    assert!(kept.open_tabs.is_empty());
    let gone: Agent = serde_json::from_value(e.call("agent.get", json!({"id": closed.id})).await?)?;
    assert!(gone.archived);
    Ok(())
}

/// `agent.unarchive` refuses while the agent's workspace is archived or its
/// directory is gone, and works again once both are back.
#[tokio::test]
async fn unarchive_needs_a_live_workspace_directory() -> anyhow::Result<()> {
    let e = env().await?;
    let home = e.dir.path().to_path_buf();
    let repo4 = home.join("repo4");
    let marker = home.join("repo4.archived");
    std::fs::create_dir_all(&repo4)?;
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": "wks_4", "provider": "fake"}),
        )
        .await?,
    )?;
    e.wait(&a.id).await?;
    e.call("agent.archive", json!({"id": a.id})).await?;

    std::fs::write(&marker, "")?;
    let r = e.call("agent.unarchive", json!({"id": a.id})).await;
    let err = r.expect_err("unarchive into an archived workspace");
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("archived"), "{}", err.message);

    std::fs::remove_file(&marker)?;
    std::fs::remove_dir_all(&repo4)?;
    let r = e.call("agent.unarchive", json!({"id": a.id})).await;
    let err = r.expect_err("unarchive into a removed directory");
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("no longer exists"), "{}", err.message);
    let still: Agent = serde_json::from_value(e.call("agent.get", json!({"id": a.id})).await?)?;
    assert!(still.archived);

    std::fs::create_dir_all(&repo4)?;
    let back: Agent =
        serde_json::from_value(e.call("agent.unarchive", json!({"id": a.id})).await?)?;
    assert!(!back.archived);
    Ok(())
}

#[tokio::test]
async fn archiving_an_agent_closes_its_side_chats() -> anyhow::Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let sides = Arc::new(FakeSides::default());
    let (ctx, _) = boot_with(
        dir.path(),
        Db::open_in_memory()?,
        vec![Arc::new(SidePlugin(sides.clone()))],
    )
    .await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hello")).await?;
    let done = e.wait(&a.id).await?;
    assert!(done.capabilities.contains(&"btw".to_string()), "{done:?}");

    for q in ["one", "two"] {
        e.call("agent.btw.open", json!({"id": a.id, "text": q}))
            .await?;
    }
    let ctx = e.ctx.clone();
    let id = a.id.clone();
    let answered = || {
        let (ctx, id) = (ctx.clone(), id.clone());
        async move {
            let list = ctx
                .call_local(phone(), "agent.btw.list", json!({"id": id}), None, None)
                .await?;
            anyhow::Ok(
                list.as_array()
                    .is_some_and(|l| l.len() == 2 && l.iter().all(|c| c["busy"] == false)),
            )
        }
    };
    for _ in 0..200 {
        if answered().await? {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(answered().await?, "the side chats never answered");
    assert_eq!(sides.opened.load(SeqCst), 2);
    assert_eq!(sides.closed.load(SeqCst), 0);

    // Archiving stops both forks at once, not after the idle timeout.
    e.call("agent.archive", json!({"id": a.id})).await?;
    let closed = sides.closed.clone();
    until("side chats closed", || closed.load(SeqCst) == 2).await?;
    let list = e.call("agent.btw.list", json!({"id": a.id})).await?;
    assert_eq!(list, json!([]));
    // An archived agent opens none.
    let r = e
        .call("agent.btw.open", json!({"id": a.id, "text": "three"}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    assert_eq!(sides.opened.load(SeqCst), 2);
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}
