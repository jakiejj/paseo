//! Parents, children and what callers may do to them.

use super::*;

#[tokio::test]
async fn archive_cascades_to_grandchildren() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let as_agent = |id: &str| Caller::Agent {
        name: "agent".into(),
        agent_id: id.into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let mut parent = a.id.clone();
    let mut kids = vec![];
    for _ in 0..2 {
        let kid: Agent = serde_json::from_value(
            e.ctx
                .call_local(
                    as_agent(&parent),
                    "agent.create",
                    json!({"workspace_id": WS, "provider": "fake"}),
                    None,
                    None,
                )
                .await?,
        )?;
        parent = kid.id.clone();
        kids.push(kid.id);
    }
    // An unrelated agent in the same workspace is left alone.
    let bystander = e.create(None).await?;
    e.call("agent.archive", json!({"id": a.id})).await?;
    for id in &kids {
        let k: Agent = serde_json::from_value(e.call("agent.get", json!({"id": id})).await?)?;
        assert!(k.archived, "{id}");
    }
    let b: Agent = serde_json::from_value(e.call("agent.get", json!({"id": bystander.id})).await?)?;
    assert!(!b.archived);
    Ok(())
}

/// `agent` owns `workspace`, as `created_by` in `paseo-workspaces` would say.
struct Grant(&'static str, &'static str);

#[async_trait]
impl paseo_core::scope::ScopeProvider for Grant {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        agent == self.0 && workspace_id == self.1
    }
}

/// Another cluster host that knows one agent, `hst_other/agt_far`.
struct FarHost;

#[async_trait]
impl paseo_core::Router for FarHost {
    async fn call(
        &self,
        host: &str,
        _caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if host != "hst_other" || method != "agent.get" || params["id"] != "agt_far" {
            return Err(ApiError::not_found("nothing there"));
        }
        Ok(
            json!({"id": "agt_far", "workspace_id": "wks_elsewhere", "provider": "fake",
            "title": "far", "status": "idle", "mode": "default", "capabilities": [],
            "archived": false, "created_at": 0, "updated_at": 0}),
        )
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        Err(ApiError::unsupported("not in tests"))
    }
    fn cluster_id(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn remote_agent_scope_follows_its_children() -> anyhow::Result<()> {
    let e = env().await?;
    let unknown = Caller::Agent {
        name: "remote".into(),
        agent_id: "agt_gone".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_other".into(),
        account_id: None,
        grants: None,
    };
    // Its mode cannot be checked without the host: refused.
    let r = e
        .ctx
        .call_local(
            unknown,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    e.ctx.set_router(Arc::new(FarHost));
    let remote = Caller::Agent {
        name: "remote".into(),
        agent_id: "agt_far".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_other".into(),
        account_id: None,
        grants: None,
    };
    // Into a workspace someone else made, which the child then brings into its scope.
    assert!(!e.ctx.allows_workspace(&remote, "wks_2").await);
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                remote.clone(),
                "agent.create",
                json!({"workspace_id": "wks_2", "provider": "fake"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.parent.as_deref(), Some("hst_other/agt_far"));
    assert!(e.ctx.allows_workspace(&remote, "wks_2").await);
    assert_eq!(
        kid.mode.as_deref(),
        Some("default"),
        "inherited over the cluster"
    );
    e.ctx
        .call_local(
            remote.clone(),
            "agent.get",
            json!({"id": kid.id}),
            None,
            None,
        )
        .await?;
    // A local agent with the same id is someone else.
    let local_namesake = Caller::Agent {
        name: "namesake".into(),
        agent_id: "agt_far".into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let r = e
        .ctx
        .call_local(
            local_namesake,
            "agent.rename",
            json!({"id": kid.id, "title": "x"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    // A remote caller may not pick a more permissive mode for the child, or one the provider
    // does not describe.
    let r = e
        .ctx
        .call_local(
            remote,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake", "mode": "plan"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// Another cluster host with one agent, `hst_mid/agt_mid`, whose parent is
/// `parent` (an agent on the host under test).
struct MidHost {
    parent: String,
    /// Its provider and mode.
    runs: Mutex<(&'static str, &'static str)>,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl paseo_core::Router for MidHost {
    async fn call(
        &self,
        host: &str,
        _caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ApiError::unavailable("host hst_mid is not reachable"));
        }
        if host != "hst_mid" || method != "agent.get" || params["id"] != "agt_mid" {
            return Err(ApiError::not_found("nothing there"));
        }
        let (provider, mode) = *paseo_core::lock(&self.runs);
        Ok(
            json!({"id": "agt_mid", "workspace_id": "wks_elsewhere", "provider": provider,
            "title": "mid", "status": "idle", "mode": mode, "capabilities": [],
            "archived": false, "created_at": 0, "updated_at": 0, "parent": self.parent}),
        )
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        Err(ApiError::unsupported("not in tests"))
    }
    fn cluster_id(&self) -> Option<String> {
        None
    }
}

/// A started B on another host and B started C back here: A may drive C and
/// sees C's workspace, a sibling of A may not.
#[tokio::test]
async fn descendants_count_through_a_remote_parent() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(None).await?;
    let sibling = e.create(None).await?;
    let router = Arc::new(MidHost {
        parent: format!("{}/{}", e.ctx.host_id, a.id),
        runs: Mutex::new(("fake", "default")),
        down: false.into(),
    });
    e.ctx.set_router(router.clone());
    e.ctx
        .scopes
        .add(Arc::new(Grant("hst_mid/agt_mid", "wks_2")));
    let mid = Caller::Agent {
        name: "mid".into(),
        agent_id: "agt_mid".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_mid".into(),
        account_id: None,
        grants: None,
    };
    let c: Agent = serde_json::from_value(
        call_as(
            &e.ctx,
            &mid,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "fake"}),
        )
        .await?,
    )?;
    assert_eq!(c.parent.as_deref(), Some("hst_mid/agt_mid"));
    let me = as_agent(&e.ctx, &a);
    // C's workspace is in A's scope through the remote hop.
    call_as(&e.ctx, &me, "agent.get", json!({"id": c.id})).await?;
    call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": c.id, "title": "grandkid"}),
    )
    .await?;
    let forbidden = Some("forbidden".to_string());
    let them = as_agent(&e.ctx, &sibling);
    // Reading is open to every agent; changing is not.
    call_as(&e.ctx, &them, "agent.get", json!({"id": c.id})).await?;
    let r = call_as(
        &e.ctx,
        &them,
        "agent.rename",
        json!({"id": c.id, "title": "x"}),
    )
    .await;
    assert_eq!(r.err().map(|e| e.code), forbidden);
    // An unreachable middle host ends the chain: refused, not an error.
    router.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": c.id, "title": "y"}),
    )
    .await;
    assert_eq!(r.err().map(|e| e.code), forbidden);
    Ok(())
}

/// TS `resolveAndValidateCreateAgentMode` and `checkModeCeiling`, for the children an agent
/// starts on any provider. TS leaves a child's mode to the harness; RS holds it to the caller's.
#[tokio::test]
async fn a_child_gets_no_more_than_its_parents_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let start = |caller: Caller, params: Value| {
        let ctx = ctx.clone();
        async move {
            let mut p = json!({"workspace_id": WS});
            for (key, value) in params.as_object().into_iter().flatten() {
                p[key] = value.clone();
            }
            call_as(&ctx, &caller, "agent.create", p).await
        }
    };
    let parent = |provider: &'static str, mode: Value| {
        let start = &start;
        let ctx = &ctx;
        async move {
            let p = json!({"provider": provider, "mode": mode});
            let agent: Agent = serde_json::from_value(start(phone(), p).await?)?;
            anyhow::Ok(as_agent(ctx, &agent))
        }
    };

    // Clients choose freely, from the modes there are. Without one it is the provider's
    // default, or its unattended mode where nobody watches.
    for (params, mode) in [
        (json!({"provider": "claude"}), Value::Null),
        (json!({"provider": "claude", "mode": " "}), Value::Null),
        (
            json!({"provider": "claude", "mode": "bypassPermissions"}),
            json!("bypassPermissions"),
        ),
        (
            json!({"provider": "claude", "unattended": true}),
            json!("bypassPermissions"),
        ),
        (
            json!({"provider": "antigravity", "unattended": true}),
            json!("full-access"),
        ),
        (
            json!({"provider": "claude", "unattended": true, "mode": "plan"}),
            json!("plan"),
        ),
        // Its plugin declares no unattended mode.
        (json!({"provider": "fake", "unattended": true}), Value::Null),
    ] {
        let made = start(phone(), params.clone()).await?;
        assert_eq!(made["mode"], mode, "{params}");
    }
    let bad = start(phone(), json!({"provider": "claude", "mode": "nope"})).await;
    assert!(bad.is_err_and(|e| e.code == "bad_request" && e.message.contains("Available modes")));

    let asks = parent("claude", json!("default")).await?;
    let plans = parent("claude", json!("plan")).await?;
    let edits = parent("claude", json!("acceptEdits")).await?;
    let never_asks = parent("antigravity", json!("full-access")).await?;
    let unclassified = parent("fake", json!("default")).await?;
    for (caller, params, mode) in [
        // The same provider: the caller's own mode, or a stricter one.
        (&asks, json!({"provider": "claude"}), "default"),
        (
            &asks,
            json!({"provider": "claude", "unattended": true}),
            "default",
        ),
        (&asks, json!({"provider": "claude", "mode": "plan"}), "plan"),
        (
            &unclassified,
            json!({"provider": "fake", "mode": "default"}),
            "default",
        ),
        // Another provider: up to the caller's tier.
        (
            &asks,
            json!({"provider": "antigravity", "mode": "default"}),
            "default",
        ),
        (
            &edits,
            json!({"provider": "antigravity", "mode": "accept-edits"}),
            "accept-edits",
        ),
        // An unattended caller's child is unattended too, unless it names a mode.
        (
            &never_asks,
            json!({"provider": "claude"}),
            "bypassPermissions",
        ),
        (
            &never_asks,
            json!({"provider": "claude", "mode": "plan"}),
            "plan",
        ),
        (
            &never_asks,
            json!({"provider": "fake", "mode": "plan"}),
            "plan",
        ),
    ] {
        let made = start(caller.clone(), params.clone()).await?;
        assert_eq!(made["mode"], mode, "{params}");
    }
    for (caller, params, code) in [
        // An unattended mode, by name or through `unattended`.
        (
            &asks,
            json!({"provider": "claude", "mode": "bypassPermissions"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "antigravity", "mode": "full-access"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "antigravity", "unattended": true}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "claude", "mode": "bypassPermissions", "detached": true}),
            "forbidden",
        ),
        // A more permissive tier.
        (
            &plans,
            json!({"provider": "claude", "mode": "default"}),
            "forbidden",
        ),
        (
            &asks,
            json!({"provider": "claude", "mode": "acceptEdits"}),
            "forbidden",
        ),
        (
            &edits,
            json!({"provider": "antigravity", "mode": "auto"}),
            "forbidden",
        ),
        // A mode the provider does not describe, on either side.
        (
            &asks,
            json!({"provider": "fake", "mode": "plan"}),
            "forbidden",
        ),
        (
            &unclassified,
            json!({"provider": "fake", "mode": "plan"}),
            "forbidden",
        ),
        (
            &unclassified,
            json!({"provider": "claude", "mode": "plan"}),
            "forbidden",
        ),
        // Nothing to inherit on another provider.
        (&asks, json!({"provider": "antigravity"}), "bad_request"),
        (&asks, json!({"provider": "fake"}), "bad_request"),
    ] {
        let refused = start(caller.clone(), params.clone()).await;
        assert_eq!(
            refused.err().map(|e| e.code).as_deref(),
            Some(code),
            "{params}"
        );
    }
    ctx.cancel.cancel();
    Ok(())
}

/// The same rules through a fork, and for a caller that lives on another host.
#[tokio::test]
async fn forks_and_remote_callers_keep_the_mode_ceiling() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with_tiers(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let made = call_as(
        &ctx,
        &phone(),
        "agent.create",
        json!({"workspace_id": WS, "provider": "claude", "mode": "default"}),
    )
    .await?;
    let agent: Agent = serde_json::from_value(made)?;
    let me = as_agent(&ctx, &agent);
    let fork = |mode: &'static str| {
        let p = json!({"id": agent.id, "provider": "antigravity", "agent_mode": mode});
        let (ctx, me) = (&ctx, &me);
        async move { call_as(ctx, me, "agent.fork", p).await }
    };
    assert_eq!(fork("plan").await?["mode"], "plan");
    let refused = fork("full-access").await;
    assert_eq!(refused.err().map(|e| e.code), Some("forbidden".into()));

    ctx.scopes.add(Arc::new(Grant("hst_mid/agt_mid", "wks_2")));
    let mid = Caller::Agent {
        name: "mid".into(),
        agent_id: "agt_mid".into(),
        workspace_id: "wks_elsewhere".into(),
        host: "hst_mid".into(),
        account_id: None,
        grants: None,
    };
    let router = Arc::new(MidHost {
        parent: String::new(),
        runs: Mutex::new(("claude", "default")),
        down: false.into(),
    });
    ctx.set_router(router.clone());
    for (runs, ok) in [
        (("claude", "default"), false),
        (("antigravity", "full-access"), true),
    ] {
        *paseo_core::lock(&router.runs) = runs;
        let child = call_as(
            &ctx,
            &mid,
            "agent.create",
            json!({"workspace_id": "wks_2", "provider": "claude", "mode": "bypassPermissions"}),
        )
        .await;
        assert_eq!(child.is_ok(), ok, "{runs:?} {child:?}");
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn agent_prompts_arrive_in_an_envelope() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: a.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                me,
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "do <this> & that"}),
                None,
                None,
            )
            .await?,
    )?;
    e.wait(&kid.id).await?;
    let texts: Vec<String> = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| m["params"]["prompt"][0]["text"].as_str().map(String::from))
        .collect();
    assert_eq!(texts[0], "hi");
    let wrapped = &texts[1];
    assert!(
        wrapped.starts_with("<paseo-system version=\"1\" kind=\"agent-message\""),
        "{wrapped}"
    );
    assert!(wrapped.contains(&format!("source-agent-id=\"{}\"", a.id)));
    assert!(wrapped.contains("do &lt;this&gt; &amp; that"), "{wrapped}");
    assert!(wrapped.ends_with("</paseo-system>"));
    // The timeline keeps what the agent wrote.
    let items = e.items(&kid.id).await?;
    assert_eq!(items[0].data["text"], "do <this> & that");
    Ok(())
}

#[tokio::test]
async fn agents_prompt_any_other_agent_and_cancel_only_descendants() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(Some("hi")).await?;
    e.wait(&parent.id).await?;
    let sibling = e.create(None).await?;
    let me = as_agent(&e.ctx, &parent);
    let new = json!({"workspace_id": WS, "provider": "fake"});
    let kid: Agent =
        serde_json::from_value(call_as(&e.ctx, &me, "agent.create", new.clone()).await?)?;
    let grandkid: Agent = serde_json::from_value(
        call_as(&e.ctx, &as_agent(&e.ctx, &kid), "agent.create", new).await?,
    )?;
    let forbidden = Some("forbidden".to_string());
    for method in ["agent.prompt", "agent.cancel"] {
        let p = |id: &str| json!({"id": id, "text": "go"});
        call_as(&e.ctx, &me, method, p(&kid.id)).await?;
        call_as(&e.ctx, &me, method, p(&grandkid.id)).await?;
        let r = call_as(&e.ctx, &me, method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} self");
        // Any agent may message any other, but only stop its own descendants.
        let expected = (method == "agent.cancel").then(|| "forbidden".to_string());
        let r = call_as(&e.ctx, &me, method, p(&sibling.id)).await;
        assert_eq!(r.err().map(|e| e.code), expected, "{method} sibling");
        let r = call_as(&e.ctx, &as_agent(&e.ctx, &kid), method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), expected, "{method} parent");
    }
    // Clients are not restricted.
    e.call("agent.prompt", json!({"id": sibling.id, "text": "hi"}))
        .await?;
    e.wait(&sibling.id).await?;
    e.wait(&kid.id).await?;
    e.wait(&grandkid.id).await?;
    Ok(())
}

#[tokio::test]
async fn child_inherits_the_parent_mode() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    e.call("agent.set_mode", json!({"id": a.id, "mode": "plan"}))
        .await?;
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                as_agent(&e.ctx, &a),
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.mode.as_deref(), Some("plan"));
    let done = e.wait(&kid.id).await?;
    assert_eq!(done.mode.as_deref(), Some("plan"));
    // The adapter was told, not just the record.
    assert!(e.log().iter().any(|m| m["method"] == "session/set_mode"
        && m["params"]["modeId"] == "plan"
        && m["params"]["sessionId"].as_str() == done.session_id.as_deref()));
    // Asking for the default the parent left is forbidden.
    let r = e
        .ctx
        .call_local(
            as_agent(&e.ctx, &a),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "mode": "default"}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

/// Next `agents` delta matching `f`, within 5s.
async fn next_delta(
    sub: &mut paseo_core::Subscription,
    f: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = sub.events.next().await {
            if let SubEvent::Delta { delta, .. } = ev
                && f(&delta)
            {
                return Ok(delta);
            }
        }
        anyhow::bail!("subscription ended")
    })
    .await?
}

async fn timeline_rows(ctx: &Ctx, agent_id: &str) -> anyhow::Result<i64> {
    let id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM timeline_items WHERE agent_id=?1",
                [id],
                |r| r.get(0),
            )?)
        })
        .await
}

#[tokio::test]
async fn rename_and_delete() -> anyhow::Result<()> {
    let e = env().await?;
    let mut sub = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let a = e.create(None).await?;
    assert_eq!(a.title, "New agent");

    let renamed: Agent = serde_json::from_value(
        e.call(
            "agent.rename",
            json!({"id": a.id, "title": "  Fix the build "}),
        )
        .await?,
    )?;
    assert_eq!(renamed.title, "Fix the build");
    let d = next_delta(&mut sub, |d| d["item"]["title"] == "Fix the build").await?;
    assert_eq!(d["op"], "upsert");
    let r = e
        .call("agent.rename", json!({"id": a.id, "title": " "}))
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    // A named agent is no longer titled after its first prompt.
    e.call("agent.prompt", json!({"id": a.id, "text": "hello"}))
        .await?;
    let done = e.wait(&a.id).await?;
    assert_eq!(done.title, "Fix the build");
    assert!(timeline_rows(&e.ctx, &a.id).await? > 0);

    // Only archived agents can be deleted.
    let r = e.call("agent.delete", json!({"id": a.id})).await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));
    e.call("agent.archive", json!({"id": a.id})).await?;
    e.call("agent.delete", json!({"id": a.id})).await?;
    let d = next_delta(&mut sub, |d| d["op"] == "remove").await?;
    assert_eq!(d["id"], json!(a.id));
    let r = e.call("agent.get", json!({"id": a.id})).await;
    assert_eq!(r.err().map(|e| e.code), Some("not_found".into()));
    assert_eq!(timeline_rows(&e.ctx, &a.id).await?, 0);
    let all: Vec<Agent> = serde_json::from_value(e.call("agent.list", json!({})).await?)?;
    assert!(all.iter().all(|x| x.id != a.id));
    Ok(())
}

#[tokio::test]
async fn agents_mutate_only_their_descendants() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.create(None).await?;
    let sibling = e.create(None).await?;
    let me = as_agent(&e.ctx, &parent);
    let new = json!({"workspace_id": WS, "provider": "fake"});
    let kid: Agent =
        serde_json::from_value(call_as(&e.ctx, &me, "agent.create", new.clone()).await?)?;
    let kid_caller = as_agent(&e.ctx, &kid);
    let forbidden = Some("forbidden".to_string());
    for (method, extra) in [
        ("agent.rename", json!({"title": "x"})),
        ("agent.archive", json!({})),
        ("agent.unarchive", json!({})),
        ("agent.delete", json!({})),
    ] {
        let p = |id: &str| {
            let mut p = extra.clone();
            p["id"] = json!(id);
            p
        };
        let r = call_as(&e.ctx, &me, method, p(&sibling.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} sibling");
        // Archiving itself is allowed: `an_agent_archives_itself_after_its_turn`.
        if method != "agent.archive" {
            let r = call_as(&e.ctx, &me, method, p(&parent.id)).await;
            assert_eq!(r.err().map(|e| e.code), forbidden, "{method} self");
        }
        let r = call_as(&e.ctx, &kid_caller, method, p(&parent.id)).await;
        assert_eq!(r.err().map(|e| e.code), forbidden, "{method} parent");
    }
    let sib: Agent = serde_json::from_value(e.call("agent.get", json!({"id": sibling.id})).await?)?;
    assert!(!sib.archived);
    assert_eq!(sib.title, "New agent");
    // Its own child: allowed.
    call_as(
        &e.ctx,
        &me,
        "agent.rename",
        json!({"id": kid.id, "title": "kid"}),
    )
    .await?;
    call_as(&e.ctx, &me, "agent.archive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.unarchive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.archive", json!({"id": kid.id})).await?;
    call_as(&e.ctx, &me, "agent.delete", json!({"id": kid.id})).await?;
    // Clients are not restricted.
    e.call("agent.archive", json!({"id": sibling.id})).await?;
    Ok(())
}

/// A daemon that died without shutting down leaves its adapter running; the
/// next start kills it (it is still the process the registry recorded).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn start_kills_adapters_left_by_a_crashed_daemon() -> anyhow::Result<()> {
    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rfind(')')
                    .and_then(|i| s[i + 1..].split_whitespace().next().map(String::from))
            })
            .is_some_and(|state| state != "Z")
    }
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let db_path = dir.path().join("paseo.db");
    let ctx1 = boot(dir.path(), Db::open(&db_path)?).await?;
    let a = serde_json::from_value::<Agent>(
        ctx1.call_local(
            phone(),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
            None,
            None,
        )
        .await?,
    )?;
    ctx1.call_local(phone(), "agent.wait", json!({"id": a.id}), None, None)
        .await?;
    let rows: Vec<(u32, String)> = ctx1
        .db
        .call(|c| {
            let mut s = c.prepare("SELECT pid, agent_id FROM agent_processes")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (pid, agent_id) = rows[0].clone();
    assert_eq!(agent_id, a.id);
    assert!(alive(pid));

    // "Crash": ctx1 never shuts down; a new daemon opens the same database.
    let ctx2 = boot(dir.path(), Db::open(&db_path)?).await?;
    until("old adapter killed", || !alive(pid)).await?;
    let left: i64 = ctx2
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM agent_processes WHERE pid=?1",
                [pid],
                |r| r.get(0),
            )?)
        })
        .await?;
    assert_eq!(left, 0);
    ctx2.cancel.cancel();
    ctx1.cancel.cancel();
    Ok(())
}

/// Cancelling answers the waiting permission request as the caller.
#[tokio::test]
async fn cancel_answers_pending_permissions_as_the_caller() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("needs permission")).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    e.call("agent.cancel", json!({"id": a.id})).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Idle);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0];
    assert!(perm.done);
    assert_eq!(perm.data["answer"], "cancelled");
    assert_eq!(perm.data["answered_by"], "phone");
    let end = of_kind(&items, TimelineKind::TurnEnd)[0];
    assert_eq!(end.data["reason"], "cancelled");
    assert_eq!(end.data["cancelled_by"], "phone");
    Ok(())
}

#[tokio::test]
async fn force_cleanup_protects_a_working_grandchild_through_a_dormant_parent() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let cfg = dir.path().join("config.toml");
    std::fs::write(
        &cfg,
        std::fs::read_to_string(&cfg)?.replacen(
            "[agents]\n",
            "[agents]\nidle_stop_secs = 1\nidle_runtime_cleanup = false\n",
            1,
        ),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let root = e.create(Some("hi")).await?;
    e.wait(&root.id).await?;
    let middle = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider":"fake", "parent":root.id}),
        )
        .await?;
    let busy = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider":"fake", "parent":middle["id"], "prompt":"hang"}),
        )
        .await?;
    until("grandchild working", || {
        e.log()
            .iter()
            .any(|m| m["params"]["prompt"][0]["text"] == "hang")
    })
    .await?;
    let agents = e
        .ctx
        .services
        .get::<paseo_agents::Agents>()
        .expect("agents");
    let count = || {
        e.ctx
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT count(*) FROM agent_processes", [], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })
            .unwrap()
    };
    assert_eq!(count(), 2);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    e.call(
        "agent.idle_cleanup.patch",
        json!({"enabled": true, "force": true}),
    )
    .await?;
    agents.stop_idle().await;
    // The process row can outlive its connection. A prompt must reuse the
    // original adapter without loading the session again.
    e.call("agent.prompt", json!({"id":root.id,"text":"again"}))
        .await?;
    e.wait(&root.id).await?;
    assert!(!e.log().iter().any(|m| m["method"] == "session/load"));
    e.call("agent.cancel", json!({"id": busy["id"]})).await?;
    until("family released", || count() == 0).await?;
    Ok(())
}

#[tokio::test]
async fn directory_counts_subscriptions_and_watches_until_the_last_watch_clears()
-> anyhow::Result<()> {
    struct Watches(HashMap<String, usize>);
    #[async_trait]
    impl paseo_core::agent_api::ChangeRequestWaits for Watches {
        async fn counts(&self) -> anyhow::Result<HashMap<String, usize>> {
            Ok(self.0.clone())
        }
    }
    let e = env().await?;
    let lead = e.create(None).await?;
    let worker = e.create(None).await?;
    let watches = |n| {
        let mut counts = HashMap::new();
        if n > 0 {
            counts.insert(worker.id.clone(), n);
        }
        e.ctx
            .services
            .put::<dyn paseo_core::agent_api::ChangeRequestWaits>(Arc::new(Watches(counts)));
    };
    watches(2);
    let caller = agent_caller(&e, &lead.id);
    let target = call_as(
        &e.ctx,
        &caller,
        "agent.subscription.add",
        json!({"id":worker.id}),
    )
    .await?;
    assert_eq!(target["target_waiting_on"], 2);
    let directory = async |active: bool| -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snapshot = e
                    .ctx
                    .subscribe_local(phone(), "agents", Value::Null, None)
                    .await?
                    .snapshot
                    .unwrap_or_default();
                let count = |id: &str| {
                    snapshot
                        .as_array()?
                        .iter()
                        .find(|row| row["id"] == id)
                        .map(|row| row["awaited_agents"].as_u64().unwrap_or(0))
                };
                if count(&lead.id) == Some(u64::from(active))
                    && count(&worker.id) == Some(if active { 2 } else { 0 })
                {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    };
    e.call("agent.prompt", json!({"id":worker.id,"text":"review"}))
        .await?;
    e.wait(&worker.id).await?;
    directory(true).await?;
    assert!(
        subscriptions::wait_notices(&e.ctx, &lead.id, 0)
            .await?
            .is_empty()
    );
    watches(0);
    directory(false).await?;
    let notices = subscriptions::wait_notices(&e.ctx, &lead.id, 1).await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, "finished");
    e.ctx.cancel.cancel();
    paseo_agents::shutdown(&e.ctx).await;
    Ok(())
}

#[tokio::test]
async fn directory_counts_workers_only_while_the_lead_waits() -> anyhow::Result<()> {
    let e = env().await?;
    let lead = e.create(None).await?;
    let worker = e.create(Some("hang")).await?;
    until("worker running", || {
        e.log().iter().any(|m| m["method"] == "session/prompt")
    })
    .await?;
    let mut directory = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?;
    let mut next = async || -> anyhow::Result<Value> {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), directory.events.next()).await? {
                Some(SubEvent::Delta { delta, .. }) if delta["item"]["id"] == lead.id => {
                    return Ok(delta["item"]["awaited_agents"].clone());
                }
                Some(_) => continue,
                None => anyhow::bail!("directory closed"),
            }
        }
    };
    // The change log broadcasts before the publishing RPC releases
    // the lead's lock. Keep polling that RPC while reading the snapshot.
    let ctx = e.ctx.clone();
    let caller = agent_caller(&e, &lead.id);
    let params = json!({"id":worker.id, "timeout_ms": 10_000});
    let wait = tokio::spawn(async move {
        ctx.call_local(caller, "agent.wait", params, None, None)
            .await
    });
    assert_eq!(next().await?, 1);
    let snapshot = e
        .ctx
        .subscribe_local(phone(), "agents", Value::Null, None)
        .await?
        .snapshot
        .unwrap_or_default();
    assert!(snapshot.as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["id"] == lead.id && row["awaited_agents"] == 1)
    }));
    e.call("agent.cancel", json!({"id":worker.id})).await?;
    wait.await??;
    assert!(next().await?.is_null());
    Ok(())
}

#[tokio::test]
async fn agents_start_children_in_any_workspace() -> anyhow::Result<()> {
    let e = env().await?;
    let a = e.create(Some("hi")).await?;
    e.wait(&a.id).await?;
    let me = agent_caller(&e, &a.id);
    let create = |ws: &str| {
        e.ctx.call_local(
            me.clone(),
            "agent.create",
            json!({"workspace_id": ws, "provider": "fake"}),
            None,
            None,
        )
    };
    // Its own project, then another one, as in TS `create_agent`.
    create("wks_2").await?;
    create("wks_3").await?;
    e.call(
        "agent.create",
        json!({"workspace_id": "wks_3", "provider": "fake"}),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn options_never_set_the_mode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_config_with(
        dir.path(),
        ", FAKE_ACP_CONFIG_MODELS = \"1\", FAKE_ACP_MODE_OPTION = \"1\"",
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a = e.create(Some("hi")).await?;
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("default"));
    let r = e
        .ctx
        .call_local(
            agent_caller(&e, &a.id),
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "options": {"mode": "plan"}}),
            None,
            None,
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    // Not through a client's options either: the mode has its own field.
    let b: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi",
                   "options": {"mode": "plan"}}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&b.id).await?.mode.as_deref(), Some("default"));
    assert!(
        !e.log().iter().any(
            |m| m["method"] == "session/set_config_option" && m["params"]["configId"] == "mode"
        ),
        "mode set through an option"
    );
    let items = e.items(&b.id).await?;
    assert!(
        of_kind(&items, TimelineKind::System)
            .iter()
            .any(|i| i.data["text"]
                .as_str()
                .is_some_and(|t| t.contains("sets the mode"))),
        "{items:?}"
    );
    Ok(())
}

#[tokio::test]
async fn child_runs_in_its_mode_or_not_at_all() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let flag = dir.path().join("fail-set-mode");
    write_config_with(
        dir.path(),
        &format!(", FAKE_ACP_FAIL_SET_MODE = {:?}", flag.to_string_lossy()),
    )?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    let e = Env { dir, ctx };
    let a: Agent = serde_json::from_value(
        e.call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi", "mode": "plan"}),
        )
        .await?,
    )?;
    assert_eq!(e.wait(&a.id).await?.mode.as_deref(), Some("plan"));
    // The child inherits `plan`, but the adapter will not switch to it.
    std::fs::write(&flag, "")?;
    let kid: Agent = serde_json::from_value(
        e.ctx
            .call_local(
                agent_caller(&e, &a.id),
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "hi"}),
                None,
                None,
            )
            .await?,
    )?;
    assert_eq!(kid.mode.as_deref(), Some("plan"));
    e.wait(&kid.id).await?;
    let prompts = e
        .log()
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .count();
    assert_eq!(prompts, 1, "the child's prompt ran");
    let items = e.items(&kid.id).await?;
    assert!(
        of_kind(&items, TimelineKind::System)
            .iter()
            .any(|i| i.data["text"]
                .as_str()
                .is_some_and(|t| t.contains("must run in mode plan"))),
        "{items:?}"
    );
    Ok(())
}

/// An agent an agent creates is hidden unless it says otherwise; it does not inherit the flag,
/// and user agents are not hidden. `agent.hidden.set` changes it, and the change is stored.
#[tokio::test]
async fn an_agent_an_agent_creates_is_hidden_until_shown() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "hidden": true}),
        )
        .await?;
    assert_eq!(parent["hidden"], json!(true), "{parent}");
    let user = e.create(None).await?;
    assert!(
        serde_json::to_value(&user)?.get("hidden").is_none(),
        "a user's agent is shown"
    );
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: user.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let as_agent = |params: Value| {
        e.ctx
            .call_local(me.clone(), "agent.create", params, None, None)
    };
    let child = as_agent(json!({"workspace_id": WS, "provider": "fake"})).await?;
    assert_eq!(child["hidden"], json!(true), "{child}");
    let asked = as_agent(json!({"workspace_id": WS, "provider": "fake", "hidden": false})).await?;
    assert!(asked.get("hidden").is_none(), "{asked}");

    let child_id = child["id"].as_str().unwrap().to_string();
    let listed = e.call("agent.list", json!({})).await?;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == child_id && a["hidden"] == json!(true)),
        "lists keep hidden agents: {listed}"
    );

    let shown = e
        .call("agent.hidden.set", json!({"id": child_id, "hidden": false}))
        .await?;
    assert!(shown.get("hidden").is_none(), "{shown}");
    let got = e.call("agent.get", json!({"id": child_id})).await?;
    assert!(got.get("hidden").is_none(), "{got}");
    let saved: String = e
        .ctx
        .db
        .call({
            let id = child_id.clone();
            move |c| Ok(c.query_row("SELECT json FROM agents WHERE id=?1", [id], |r| r.get(0))?)
        })
        .await?;
    assert!(!saved.contains("\"hidden\""), "{saved}");
    for id in [&parent["id"], &child["id"], &asked["id"]] {
        e.wait(id.as_str().unwrap()).await?;
    }
    e.wait(&user.id).await?;
    Ok(())
}

#[tokio::test]
async fn background_agents_are_listed_only_on_request() -> anyhow::Result<()> {
    let e = env().await?;
    let background = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "background": true}),
        )
        .await?;
    assert_eq!(background["background"], json!(true));
    let visible = e.create(None).await?;
    assert!(
        serde_json::to_value(&visible)?.get("background").is_none(),
        "a foreground agent omits the flag"
    );
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap().to_string())
            .collect()
    };
    let background_id = background["id"].as_str().unwrap().to_string();

    let default = e.call("agent.list", json!({})).await?;
    assert!(!ids(&default).contains(&background_id), "{default}");
    assert!(ids(&default).contains(&visible.id), "{default}");

    let all = e
        .call("agent.list", json!({"include_background": true}))
        .await?;
    assert!(ids(&all).contains(&background_id), "{all}");
    assert!(ids(&all).contains(&visible.id), "{all}");
    e.wait(&visible.id).await?;
    Ok(())
}
