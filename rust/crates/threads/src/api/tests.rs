//! Thread methods against a real database and registry. `agent.get` and
//! `agent.queue_prompt` are stand-ins for `paseo-agents`: a fixed set of agents,
//! and a log of the prompts that would be queued.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::types::AttentionKind;
use serde_json::{Value, json};

use super::*;

struct Fixture {
    ctx: Ctx,
    prompts: Arc<Mutex<Vec<(String, String, String)>>>,
}

/// Agents `agt_a` (title "Builder"), its child `agt_c` ("Tester") and the
/// unrelated `agt_b` ("Reviewer"), all on this host.
fn fixture() -> anyhow::Result<Fixture> {
    let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
    crate::store::init_schema(&ctx)?;
    let host = ctx.host_id.clone();
    let agents: HashMap<&'static str, (&'static str, Option<String>)> = HashMap::from([
        ("agt_a", ("Builder", None)),
        ("agt_b", ("Reviewer", None)),
        ("agt_c", ("Tester", Some(format!("{host}/agt_a")))),
    ]);
    let prompts = Arc::new(Mutex::new(vec![]));
    let mut reg = ctx.new_registry();
    reg.method(
        "agent.get",
        MethodOpts::agent("test"),
        move |_req, p: IdParams| {
            let found = agents.get(p.id.as_str()).cloned();
            async move {
                let (title, parent) =
                    found.ok_or_else(|| ApiError::not_found(format!("no agent {}", p.id)))?;
                Ok(json!({"id": p.id, "title": title, "parent": parent}))
            }
        },
    );
    register(&mut reg);
    let log = prompts.clone();
    reg.method(
        "agent.queue_prompt",
        MethodOpts::internal("test"),
        move |_req, p: QueueParams| {
            paseo_core::lock(&log).push((p.id, p.text, p.sender));
            async move { Ok(json!({"prompt": "prm_1"})) }
        },
    );
    ctx.install_registry(reg);
    Ok(Fixture { ctx, prompts })
}

/// `agent.queue_prompt`'s parameters, as the agent interface sends them.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct QueueParams {
    id: String,
    text: String,
    sender: String,
}

fn client() -> Caller {
    Caller::Client {
        name: "phone".into(),
    }
}

fn agent(ctx: &Ctx, id: &str) -> Caller {
    Caller::Agent {
        name: format!("agent:{id}"),
        agent_id: id.into(),
        workspace_id: "wks_1".into(),
        host: ctx.host_id.clone(),
    }
}

async fn call(f: &Fixture, caller: &Caller, method: &str, params: Value) -> ApiResult<Value> {
    f.ctx
        .call_local(caller.clone(), method, params, None, None)
        .await
}

fn prompts(f: &Fixture) -> Vec<(String, String, String)> {
    std::mem::take(&mut *paseo_core::lock(&f.prompts))
}

#[tokio::test]
async fn create_post_get_wait() -> anyhow::Result<()> {
    let f = fixture()?;
    let t = call(&f, &client(), "thread.create", json!({"title": " Plan "})).await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(
        id,
        format!(
            "{}/{}",
            f.ctx.host_id,
            id.rsplit('/').next().unwrap_or_default()
        )
    );
    assert_eq!(t["title"], "Plan");
    assert_eq!(t["created_by"], "user");

    let r = call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "first"}),
    )
    .await?;
    assert_eq!(r["post"]["seq"], 1);
    assert_eq!(r["post"]["author_kind"], "user");
    assert_eq!(r["post"]["author_name"], "phone");
    call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "second"}),
    )
    .await?;

    // The bare local id works as well as the qualified one.
    let local = id.rsplit('/').next().unwrap_or_default();
    let got = call(
        &f,
        &client(),
        "thread.get",
        json!({"id": local, "after_seq": 1}),
    )
    .await?;
    let texts: Vec<&str> = got["posts"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["text"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(texts, ["second"]);
    assert_eq!(got["thread"]["last_seq"], 2);
    let latest = call(&f, &client(), "thread.get", json!({"id": id, "limit": 1})).await?;
    assert_eq!(latest["posts"][0]["text"], "second");

    // Nothing new: times out.
    let w = call(
        &f,
        &client(),
        "thread.wait",
        json!({"id": id, "after_seq": 2, "timeout_ms": 50}),
    )
    .await?;
    assert_eq!(w["timed_out"], true);
    // A post while waiting ends the wait.
    let waiter = {
        let ctx = f.ctx.clone();
        let id = id.clone();
        tokio::spawn(async move {
            ctx.call_local(
                client(),
                "thread.wait",
                json!({"id": id, "after_seq": 2, "timeout_ms": 10_000}),
                None,
                None,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "third"}),
    )
    .await?;
    let w = waiter.await??;
    assert_eq!(w["timed_out"], false);
    assert_eq!(w["posts"][0]["text"], "third");
    assert_eq!(w["posts"][0]["seq"], 3);

    // Another host's thread goes along the cluster route (none here).
    let err = call(
        &f,
        &client(),
        "thread.get",
        json!({"id": "hst_0000000000000001/thr_x"}),
    )
    .await
    .err()
    .map(|e| e.code);
    assert_eq!(err.as_deref(), Some(code::UNAVAILABLE));

    call(&f, &client(), "thread.archive", json!({"id": id})).await?;
    let err = call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "late"}),
    )
    .await
    .err()
    .map(|e| e.code);
    assert_eq!(err.as_deref(), Some(code::CONFLICT));
    let live = call(&f, &client(), "thread.list", json!({})).await?;
    assert_eq!(live.as_array().map(Vec::len), Some(0));
    Ok(())
}

#[tokio::test]
async fn mentions_queue_prompts_and_raise_attention() -> anyhow::Result<()> {
    let f = fixture()?;
    let host = f.ctx.host_id.clone();
    let t = call(
        &f,
        &client(),
        "thread.create",
        json!({"title": "Release", "members": ["agt_a", format!("{host}/agt_b")]}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let local = id.rsplit('/').next().unwrap_or_default().to_string();
    assert_eq!(t["members"].as_array().map(Vec::len), Some(2));

    // No mention: nobody is prompted.
    let r = call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "hello all"}),
    )
    .await?;
    assert_eq!(r["delivered"], json!([]));
    assert!(prompts(&f).is_empty());

    // By id and by member name.
    let r = call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "@agt_a build it, then @reviewer check"}),
    )
    .await?;
    assert_eq!(
        r["post"]["mentions"],
        json!([format!("{host}/agt_a"), format!("{host}/agt_b")])
    );
    let sent = prompts(&f);
    assert_eq!(
        sent.iter().map(|(a, _, _)| a.as_str()).collect::<Vec<_>>(),
        ["agt_a", "agt_b"]
    );
    assert!(
        sent[0]
            .1
            .starts_with("New post in thread \"Release\" from phone:")
    );
    assert!(sent[0].1.contains("thread.post"));
    assert!(sent[0].1.contains(&id));
    assert_eq!(sent[0].2, format!("thread:{local}"));

    // An agent's post reaches the others it mentions, not itself; it raises
    // attention in the user's unwatched thread.
    let a = agent(&f.ctx, "agt_a");
    call(
        &f,
        &a,
        "thread.post",
        json!({"id": id, "text": "done @Builder", "mentions": ["Reviewer"]}),
    )
    .await?;
    let sent = prompts(&f);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "agt_b");
    assert!(sent[0].1.contains("from Builder:"));
    let att = attention::list(&f.ctx).await?;
    assert_eq!(att.len(), 1);
    assert_eq!(att[0].kind, AttentionKind::ThreadPost);
    assert_eq!(att[0].target, local);

    // The user posting clears it.
    call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id, "text": "thanks"}),
    )
    .await?;
    assert!(attention::list(&f.ctx).await?.is_empty());

    // In an agent's thread, only `@user` raises attention.
    let t2 = call(&f, &a, "thread.create", json!({"title": "Notes"})).await?;
    let id2 = t2["id"].as_str().unwrap_or_default().to_string();
    call(&f, &a, "thread.post", json!({"id": id2, "text": "quiet"})).await?;
    assert!(attention::list(&f.ctx).await?.is_empty());
    call(
        &f,
        &a,
        "thread.post",
        json!({"id": id2, "text": "@user need a decision"}),
    )
    .await?;
    assert_eq!(attention::list(&f.ctx).await?.len(), 1);

    // A client mentioning a non-member adds it, so it can reply.
    let r = call(
        &f,
        &client(),
        "thread.post",
        json!({"id": id2, "text": "@agt_b have a look"}),
    )
    .await?;
    assert_eq!(r["delivered"], json!([format!("{host}/agt_b")]));
    let got = call(
        &f,
        &agent(&f.ctx, "agt_b"),
        "thread.get",
        json!({"id": id2}),
    )
    .await?;
    assert_eq!(got["posts"].as_array().map(Vec::len), Some(3));
    Ok(())
}

#[tokio::test]
async fn agent_tokens_stay_in_scope() -> anyhow::Result<()> {
    let f = fixture()?;
    let host = f.ctx.host_id.clone();
    let a = agent(&f.ctx, "agt_a");
    let b = agent(&f.ctx, "agt_b");
    let forbidden = |r: ApiResult<Value>| r.err().map(|e| e.code) == Some(code::FORBIDDEN.into());

    // Members must be the agent itself or its descendants.
    assert!(forbidden(
        call(
            &f,
            &a,
            "thread.create",
            json!({"title": "x", "members": ["agt_b"]})
        )
        .await
    ));
    let t = call(
        &f,
        &a,
        "thread.create",
        json!({"title": "Team", "members": ["agt_c"]}),
    )
    .await?;
    let members: Vec<&str> = t["members"]
        .as_array()
        .map(|m| m.iter().filter_map(|m| m["agent"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(members, [format!("{host}/agt_a"), format!("{host}/agt_c")]);
    assert_eq!(t["created_by"], format!("{host}/agt_a"));
    let id = t["id"].as_str().unwrap_or_default().to_string();

    // A non-member agent cannot read, post, wait or join others in.
    assert!(forbidden(
        call(&f, &b, "thread.get", json!({"id": id})).await
    ));
    assert!(forbidden(
        call(&f, &b, "thread.post", json!({"id": id, "text": "hi"})).await
    ));
    assert!(forbidden(
        call(
            &f,
            &b,
            "thread.wait",
            json!({"id": id, "after_seq": 0, "timeout_ms": 10})
        )
        .await
    ));
    assert!(forbidden(
        call(&f, &b, "thread.join", json!({"id": id, "agent": "agt_b"})).await
    ));
    assert_eq!(call(&f, &b, "thread.list", json!({})).await?, json!([]));
    assert_eq!(
        call(&f, &a, "thread.list", json!({}))
            .await?
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // A member cannot pull in an agent outside its scope, explicitly or not.
    let c = agent(&f.ctx, "agt_c");
    assert!(forbidden(
        call(&f, &c, "thread.join", json!({"id": id, "agent": "agt_b"})).await
    ));
    assert!(forbidden(
        call(
            &f,
            &c,
            "thread.post",
            json!({"id": id, "text": "x", "mentions": ["agt_b"]})
        )
        .await
    ));
    let r = call(
        &f,
        &c,
        "thread.post",
        json!({"id": id, "text": "ping @agt_b"}),
    )
    .await?;
    assert_eq!(r["delivered"], json!([]));
    assert!(prompts(&f).is_empty());
    assert!(forbidden(
        call(&f, &c, "thread.archive", json!({"id": id})).await
    ));

    // The user can add anyone; then that agent may read and post.
    call(
        &f,
        &client(),
        "thread.join",
        json!({"id": id, "agent": "agt_b"}),
    )
    .await?;
    call(&f, &b, "thread.post", json!({"id": id, "text": "joined"})).await?;
    // It may leave by itself, but not remove others.
    assert!(forbidden(
        call(&f, &b, "thread.leave", json!({"id": id, "agent": "agt_c"})).await
    ));
    call(&f, &b, "thread.leave", json!({"id": id, "agent": "agt_b"})).await?;
    assert!(forbidden(
        call(&f, &b, "thread.get", json!({"id": id})).await
    ));
    call(&f, &a, "thread.archive", json!({"id": id})).await?;
    Ok(())
}
