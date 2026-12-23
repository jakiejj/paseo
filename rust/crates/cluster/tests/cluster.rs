//! In-process hosts on random ports: chain A - B - C.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use paseo_cluster::runtime::LinkReport;
use paseo_cluster::state::Entry;
use paseo_cluster::{Cluster, ClusterCmd};
use paseo_core::Permission;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiResult, Caller, Ctx, MethodOpts, Registry, ScopeProvider, SubEvent};
use paseo_protocol::BUILD_VERSION;
use serde_json::{Value, json};

struct Host {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    url: String,
}

impl Host {
    fn id(&self) -> String {
        self.ctx.host_id.clone()
    }

    fn cluster(&self) -> anyhow::Result<Arc<Cluster>> {
        self.ctx
            .services
            .get::<Cluster>()
            .ok_or_else(|| anyhow::anyhow!("no cluster service"))
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.ctx.cancel.cancel();
    }
}

async fn host(name: &str) -> anyhow::Result<Host> {
    host_with(name, |_, _| {}).await
}

async fn host_with(name: &str, extra: impl FnOnce(&Ctx, &mut Registry)) -> anyhow::Result<Host> {
    host_cfg(name, |_| {}, extra).await
}

async fn host_cfg(
    name: &str,
    cfg: impl FnOnce(&mut Config),
    extra: impl FnOnce(&Ctx, &mut Registry),
) -> anyhow::Result<Host> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::load(dir.path())?;
    config.host_name = Some(name.into());
    config.server.listen = "127.0.0.1:0".into();
    cfg(&mut config);
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_cluster::init(&ctx, &mut reg).await?;
    extra(&ctx, &mut reg);
    ctx.install_registry(reg);
    paseo_cluster::start(&ctx).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(Host {
        _dir: dir,
        ctx,
        url,
    })
}

fn client() -> Caller {
    Caller::client("test")
}

async fn call(h: &Host, method: &str, params: Value) -> ApiResult<Value> {
    h.ctx.call_local(client(), method, params, None, None).await
}

/// Poll `check` until it holds, failing after `limit`.
async fn within<F, Fut>(limit: Duration, what: &str, mut check: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if check().await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("timed out waiting for {what}")
}

async fn eventually<F, Fut>(what: &str, check: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    within(Duration::from_secs(20), what, check).await
}

async fn create(h: &Host) -> ApiResult<Value> {
    call(
        h,
        "cluster.create",
        json!({"name": "home", "address": h.url}),
    )
    .await
}

async fn invite(h: &Host) -> anyhow::Result<String> {
    Ok(call(h, "cluster.invite", Value::Null).await?["code"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

async fn join_with(joiner: &Host, code: &str) -> ApiResult<Value> {
    call(
        joiner,
        "cluster.join",
        json!({"code": code, "self_address": joiner.url}),
    )
    .await
}

/// `joiner` joins the cluster through `member`.
async fn join(joiner: &Host, member: &Host) -> anyhow::Result<()> {
    join_with(joiner, &invite(member).await?).await?;
    Ok(())
}

/// `POST /cluster/accept` on `h` by hand: `(status, body)`.
async fn post_accept(h: &Host, body: Value) -> anyhow::Result<(u16, Value)> {
    let url = paseo_cluster::code::accept_url(&h.url);
    let res = reqwest::Client::new().post(url).json(&body).send().await?;
    let status = res.status().as_u16();
    Ok((status, res.json().await.unwrap_or(Value::Null)))
}

fn secret_of(code: &str) -> String {
    paseo_cluster::code::JoinCode::decode(code)
        .map(|c| c.secret)
        .unwrap_or_default()
}

async fn hosts_of(h: &Host) -> Vec<Value> {
    call(h, "host.list", Value::Null)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// `h`'s `host.list` entry for `id`.
async fn host_entry(h: &Host, id: &str) -> Value {
    hosts_of(h)
        .await
        .into_iter()
        .find(|e| e["id"] == json!(id))
        .unwrap_or_default()
}

async fn all_reachable(h: &Host, count: usize) -> bool {
    let hosts = hosts_of(h).await;
    hosts.len() == count && hosts.iter().all(|h| h["reachable"] == json!(true))
}

async fn member_removed(h: &Host, id: &str) -> bool {
    call(h, "cluster.get", Value::Null)
        .await
        .ok()
        .and_then(|r| r["members"].as_array().cloned())
        .is_some_and(|m| {
            m.iter()
                .any(|m| m["host_id"] == json!(id) && m["removed"] == json!(true))
        })
}

/// `id` is tombstoned on `h` and gone from its `host.list`.
async fn gone(h: &Host, id: &str) -> bool {
    member_removed(h, id).await && hosts_of(h).await.len() == 2
}

/// A host with `[cluster]` set to `section` (TOML).
async fn host_section(name: &str, section: &str) -> anyhow::Result<Host> {
    let section: toml::Value = toml::from_str(section)?;
    host_cfg(
        name,
        |cfg| {
            cfg.sections.insert("cluster".into(), section);
        },
        |_, _| {},
    )
    .await
}

async fn chain() -> anyhow::Result<(Host, Host, Host)> {
    chain_cfg("").await
}

/// [`chain`] with `[cluster]` set to `section` on every host.
async fn chain_cfg(section: &str) -> anyhow::Result<(Host, Host, Host)> {
    let (a, b, c) = (
        host_section("alpha", section).await?,
        host_section("beta", section).await?,
        host_section("gamma", section).await?,
    );
    let rec = create(&a).await?;
    assert_eq!(rec["members"].as_array().map(Vec::len), Some(1));
    assert!(rec["ntfy_topic"].as_str().is_some_and(|t| t.len() >= 32));

    let code = invite(&a).await?;
    join_with(&b, &code).await?;
    // The invite is one-time.
    assert!(
        join_with(&c, &code).await.is_err(),
        "a used invite must not work twice"
    );
    join(&c, &b).await?;

    let c_id = c.id();
    eventually("A sees C two hops away", || async {
        all_reachable(&a, 3).await && host_entry(&a, &c_id).await["hops"] == json!(2)
    })
    .await?;
    // Each host counts only its own outgoing half of a link, so wait for B
    // and C too: B forwards A's calls to C.
    for h in [&b, &c] {
        eventually("every host reaches the others", || all_reachable(h, 3)).await?;
    }
    Ok((a, b, c))
}

#[tokio::test]
async fn chain_routes_replicates_and_tombstones() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let (b_id, c_id) = (b.id(), c.id());

    // Every host shares one cluster id, reported by the router.
    let cid = a.ctx.router().and_then(|r| r.cluster_id());
    assert!(cid.is_some());
    assert_eq!(c.ctx.router().and_then(|r| r.cluster_id()), cid);

    // A call from A to C crosses two links.
    let info = a
        .ctx
        .call(&client(), Some(&c_id), "host.info", Value::Null)
        .await?;
    assert_eq!(info["id"], json!(c_id));
    assert_eq!(info["cluster"], json!(cid));
    // By name too.
    let info = a
        .ctx
        .call(&client(), Some("gamma"), "host.info", Value::Null)
        .await?;
    assert_eq!(info["id"], json!(c_id));

    // The original caller survives the hops: an agent may read host.info but not list tokens.
    let agent = Caller::Agent {
        name: "agent:x".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: a.id(),
        account_id: None,
        grants: None,
    };
    assert!(
        a.ctx
            .call(&agent, Some(&c_id), "host.info", Value::Null)
            .await
            .is_ok()
    );
    let err = a
        .ctx
        .call(&agent, Some(&c_id), "token.list", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));

    // Unknown hosts are unavailable.
    let err = a
        .ctx
        .call(&client(), Some("hst_nope"), "host.info", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));

    // A subscription on C opened from A: snapshot, then live deltas.
    let mut sub = a
        .ctx
        .subscribe(&client(), Some(&c_id), "attention", Value::Null, None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));
    paseo_core::attention::raise(
        &c.ctx,
        paseo_protocol::types::AttentionKind::AgentFinished,
        "agt_x",
        "wks_x",
        "hi",
    )
    .await?;
    let ev = tokio::time::timeout(Duration::from_secs(10), sub.events.next()).await?;
    assert!(matches!(ev, Some(SubEvent::Delta { .. })));
    drop(sub);

    // A client token issued on C works on A after replication, end to end over WebSocket.
    let issued = call(&c, "token.issue", json!({"name": "phone"})).await?;
    let token = issued["token"].as_str().unwrap_or_default().to_string();
    eventually("token replicated to A", || async {
        matches!(a.ctx.auth.verify(&token).await, Ok(Some(_)))
    })
    .await?;
    let phone = Client::connect(&a.url, &token).await?;
    assert_eq!(phone.welcome.cluster, cid);
    let info = phone
        .call("host.info", Value::Null, Some(c_id.clone()))
        .await?;
    assert_eq!(info["id"], json!(c_id));
    let mut hosts = phone
        .subscribe("hosts", Value::Null, None, Some(c_id.clone()))
        .await?;
    assert_eq!(
        hosts
            .first
            .snapshot
            .as_ref()
            .and_then(|s| s.as_array())
            .map(Vec::len),
        Some(3)
    );
    let _ = phone.unsubscribe(hosts.id).await;
    hosts.events.close();

    // Revocation replicates too.
    call(&c, "token.revoke", json!({"token": "phone"})).await?;
    eventually("revocation replicated to A", || async {
        matches!(a.ctx.auth.verify(&token).await, Ok(None))
    })
    .await?;

    // Remove C on A while B concurrently re-adds it: the tombstone wins everywhere.
    let readd = |address| ClusterCmd::AddMember {
        host_id: c_id.clone(),
        name: "gamma".into(),
        address,
    };
    let b_log = b.cluster()?.log.clone();
    let (removed, readded) = tokio::join!(
        call(&a, "cluster.remove_host", json!({"host": c_id})),
        b_log.propose(readd(Some(c.url.clone())))
    );
    removed?;
    readded?;
    for h in [&a, &b] {
        eventually("C tombstoned", || gone(h, &c_id)).await?;
    }
    assert!(!b_log.propose(readd(None)).await?.changed);
    let err = a
        .ctx
        .call(&client(), Some(&c_id), "host.info", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    // B is still there.
    let info = a
        .ctx
        .call(&client(), Some(&b_id), "host.info", Value::Null)
        .await?;
    assert_eq!(info["id"], json!(b_id));
    Ok(())
}

#[tokio::test]
async fn link_remembers_the_verified_local_address_across_restart() -> anyhow::Result<()> {
    let hub = host("hub").await?;
    create(&hub).await?;
    let db = Db::open_in_memory()?;
    let a = host_db("alpha", db.clone()).await?;
    let b = host("beta").await?;
    for h in [&a, &b] {
        let code = invite(&hub).await?;
        call(
            h,
            "cluster.join",
            json!({"code": code, "self_address": "none"}),
        )
        .await?;
    }
    eventually("members learned through hub", || all_reachable(&a, 3)).await?;
    let (a_id, b_id) = (a.id(), b.id());
    drop(hub);
    call(&a, "cluster.link", json!({"address": b.url})).await?;
    eventually("direct path without hub", || reaches(&a, &b_id)).await?;
    eventually("reverse path without hub", || reaches(&b, &a_id)).await?;
    assert!(
        b.cluster()?
            .log
            .state()
            .member(&b_id)
            .unwrap()
            .address
            .is_none()
    );
    drop(a);
    let restarted = host_db("alpha", db).await?;
    eventually("direct path after restart", || reaches(&restarted, &b_id)).await?;
    call(&restarted, "cluster.unlink", json!({"host": b_id})).await?;
    eventually("direct path removed", || async {
        !reaches(&restarted, &b_id).await
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn host_list_reports_the_whole_route_cost() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let (a_id, b_id, c_id) = (a.id(), b.id(), c.id());
    assert_eq!(host_entry(&a, &a_id).await["cost_ms"], json!(0));
    let cost = |id: String| {
        let a = &a;
        async move { host_entry(a, &id).await["cost_ms"].as_u64() }
    };
    // Both links need a ping sample first.
    eventually("A knows what C costs beyond B", || async {
        matches!((cost(b_id.clone()).await, cost(c_id.clone()).await), (Some(b), Some(c)) if c > b)
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn link_adds_a_direct_path() -> anyhow::Result<()> {
    let (a, _b, c) = chain().await?;
    let c_id = c.id();
    let hops_to_c = |n: u64| {
        let (a, c_id) = (&a, &c_id);
        move || async move { host_entry(a, c_id).await["hops"] == json!(n) }
    };
    // A pair that was never linked has nothing to unlink.
    let err = call(&a, "cluster.unlink", json!({"host": c_id}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("not_found".into()));
    let rec = call(&a, "cluster.link", json!({"address": c.url})).await?;
    assert_eq!(rec["links"].as_array().map(Vec::len), Some(3));
    eventually("C one hop from A", hops_to_c(1)).await?;
    // By member name, like `--host`.
    call(&a, "cluster.unlink", json!({"host": "gamma"})).await?;
    eventually("C back to two hops", hops_to_c(2)).await?;
    // An unlinked pair can be linked again.
    call(&a, "cluster.link", json!({"address": c.url})).await?;
    eventually("C one hop from A again", hops_to_c(1)).await?;
    Ok(())
}

/// C joined through B, so B minted C's link token. Removing B must not
/// revoke it: C keeps its direct link to A in both directions.
#[tokio::test]
async fn removing_the_inviter_keeps_its_joiners_linked() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let (a_id, b_id, c_id) = (a.id(), b.id(), c.id());
    call(&a, "cluster.link", json!({"address": c.url})).await?;
    eventually("C one hop from A", || async {
        host_entry(&a, &c_id).await["hops"] == json!(1)
    })
    .await?;
    // By member name, like `--host`.
    call(&a, "cluster.remove_host", json!({"host": "beta"})).await?;
    for (h, other) in [(&a, &c_id), (&c, &a_id)] {
        eventually("A and C reach each other without B", || async {
            let e = host_entry(h, other).await;
            e["reachable"] == json!(true) && e["hops"] == json!(1) && gone(h, &b_id).await
        })
        .await?;
    }
    let info = c
        .ctx
        .call(&client(), Some(&a_id), "host.info", Value::Null)
        .await?;
    assert_eq!(info["id"], json!(a_id));
    drop(b);
    Ok(())
}

/// Two daemons on one machine both default to its hostname: the joiner's
/// name gets a `-2` so `--host <name>` tells them apart.
#[tokio::test]
async fn a_joiner_with_a_taken_name_gets_a_suffix() -> anyhow::Result<()> {
    let (a, b) = (host("box").await?, host("box").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let members = call(&a, "cluster.get", Value::Null).await?["members"].clone();
    let name_of = |id: &str| {
        members
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["host_id"] == json!(id))
            .map(|m| m["name"].clone())
            .unwrap_or_default()
    };
    assert_eq!(name_of(&a.id()), json!("box"), "{members}");
    assert_eq!(name_of(&b.id()), json!("box-2"), "{members}");
    // The joiner lists itself under its cluster name.
    assert_eq!(host_entry(&b, &b.id()).await["name"], json!("box-2"));
    // Each name routes to its own host, from either side.
    for h in [&a, &b] {
        assert_eq!(h.ctx.resolve_host("box"), a.id());
        assert_eq!(h.ctx.resolve_host("box-2"), b.id());
    }
    Ok(())
}

#[tokio::test]
async fn one_invite_admits_one_host_even_concurrently() -> anyhow::Result<()> {
    let (a, b, c) = (
        host("alpha").await?,
        host("beta").await?,
        host("gamma").await?,
    );
    create(&a).await?;
    let code = invite(&a).await?;
    let (rb, rc) = tokio::join!(join_with(&b, &code), join_with(&c, &code));
    assert_eq!([rb.is_ok(), rc.is_ok()].iter().filter(|ok| **ok).count(), 1);
    let members = call(&a, "cluster.get", Value::Null).await?["members"].clone();
    assert_eq!(members.as_array().map(Vec::len), Some(2));
    Ok(())
}

#[tokio::test]
async fn leave_removes_and_resets() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let c_id = c.id();
    assert_eq!(
        call(&c, "cluster.leave", json!({})).await?,
        json!({"ok": true})
    );
    assert_eq!(
        call(&c, "cluster.get", Value::Null)
            .await
            .err()
            .map(|e| e.code),
        Some("not_found".into())
    );
    for h in [&a, &b] {
        eventually("C tombstoned", || gone(h, &c_id)).await?;
    }
    // C is a standalone host again and may start over.
    assert_eq!(hosts_of(&c).await.len(), 1);
    create(&c).await?;
    // The last member leaves without `force`: there is no one to tell.
    call(&c, "cluster.leave", json!({})).await?;
    assert_eq!(hosts_of(&c).await.len(), 1);
    Ok(())
}

/// Regression: the neighbour that drops a link used to close it before the
/// change reached the other end, so C kept its own half of the link up and
/// went on routing through B.
#[tokio::test]
async fn unlinked_peer_hears_about_it() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let (b_id, c_id) = (b.id(), c.id());
    call(&a, "cluster.unlink", json!({"host": c_id, "peer": b_id})).await?;
    eventually("C drops its link to B", || async {
        let hosts = hosts_of(&c).await;
        hosts.len() == 3
            && hosts
                .iter()
                .filter(|h| h["reachable"] == json!(false))
                .count()
                == 2
    })
    .await?;
    // And relinking from the isolated side heals it.
    call(&c, "cluster.link", json!({"address": b.url})).await?;
    eventually("A reaches C again", || async {
        host_entry(&a, &c_id).await["hops"] == json!(2)
    })
    .await?;
    Ok(())
}

/// Regression: a removed member used to miss its own removal, and once it
/// heard about it, it kept the record: it listed the others, answered
/// `cluster.get` and handed out working invites. It now forgets the cluster
/// the way `cluster.leave` does.
#[tokio::test]
async fn removed_member_forgets_the_cluster() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let c_id = c.id();
    call(&a, "cluster.remove_host", json!({"host": c_id})).await?;
    eventually("C forgets the cluster", || async {
        call(&c, "cluster.get", Value::Null)
            .await
            .err()
            .is_some_and(|e| e.code == "not_found")
            && hosts_of(&c).await.len() == 1
    })
    .await?;
    // Forgotten, so `not_found`; `conflict` only while it still held the record.
    let err = call(&c, "cluster.invite", Value::Null)
        .await
        .expect_err("invite on a removed host");
    assert_eq!(err.code, "not_found", "{err:?}");
    for h in [&a, &b] {
        eventually("C tombstoned", || gone(h, &c_id)).await?;
    }
    // C is a standalone host and may start over.
    create(&c).await?;
    Ok(())
}

/// Between committing its own removal and forgetting the cluster, a host
/// still holds the record: `cluster.invite` is `conflict` there, then
/// `not_found` once it forgot. The commit runs on the blocking pool; holding
/// this test's only async thread until it is published keeps the watcher that
/// forgets the cluster from running before the invite call.
#[tokio::test(flavor = "current_thread")]
async fn removed_host_refuses_to_invite_until_it_forgets() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let b_id = b.id();
    let log = b.cluster()?.log.clone();
    // The removal reaches B (as a flood from A would).
    let mut commit = Box::pin(log.propose(ClusterCmd::RemoveMember {
        host_id: b_id.clone(),
    }));
    let polled = futures::poll!(&mut commit);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while log.state().is_live_member(&b_id) {
        assert!(
            std::time::Instant::now() < deadline,
            "removal never published"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(log.state().cluster().is_some());
    let err = call(&b, "cluster.invite", Value::Null)
        .await
        .expect_err("invite while removed");
    assert_eq!(err.code, "conflict", "{err:?}");
    if polled.is_pending() {
        commit.await?;
    }
    eventually("B forgets the cluster", || async {
        log.state().cluster().is_none()
    })
    .await?;
    let err = call(&b, "cluster.invite", Value::Null)
        .await
        .expect_err("invite after forgetting");
    assert_eq!(err.code, "not_found", "{err:?}");
    Ok(())
}

/// `true` when `h` reports `id` unreachable, and no entry claims to be
/// reachable while carrying a link error.
async fn unreachable_and_consistent(h: &Host, id: &str) -> bool {
    let hosts = hosts_of(h).await;
    let consistent = hosts
        .iter()
        .all(|e| !(e["reachable"] == json!(true) && e["error"].is_string()));
    consistent
        && hosts
            .iter()
            .any(|e| e["id"] == json!(id) && e["reachable"] == json!(false))
}

/// Regression: a host only knew the liveness of its own links and counted
/// every other link as up. With B dead in a triangle, A and C both showed B
/// reachable through each other, and a call to B bounced between them until
/// the hop limit.
#[tokio::test]
async fn dead_host_in_a_triangle_is_unreachable() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    call(&a, "cluster.link", json!({"address": c.url})).await?;
    let (b_id, c_id) = (b.id(), c.id());
    eventually("triangle up", || async {
        host_entry(&a, &c_id).await["hops"] == json!(1)
            && host_entry(&c, &a.id()).await["hops"] == json!(1)
    })
    .await?;
    drop(b);
    for h in [&a, &c] {
        within(Duration::from_secs(3), "B unreachable", || {
            unreachable_and_consistent(h, &b_id)
        })
        .await?;
    }
    let started = tokio::time::Instant::now();
    let err = a
        .ctx
        .call(&client(), Some(&b_id), "host.info", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    assert!(started.elapsed() < Duration::from_secs(1));
    // And it stays that way.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(unreachable_and_consistent(&a, &b_id).await);
    assert!(unreachable_and_consistent(&c, &b_id).await);
    Ok(())
}

/// Regression: with the far end of a chain dead, the near end kept showing
/// it reachable through the middle host.
#[tokio::test]
async fn dead_end_of_a_chain_is_unreachable() -> anyhow::Result<()> {
    let (a, b, c) = chain().await?;
    let c_id = c.id();
    drop(c);
    within(Duration::from_secs(3), "A sees C down", || {
        unreachable_and_consistent(&a, &c_id)
    })
    .await?;
    assert_eq!(host_entry(&a, &b.id()).await["reachable"], json!(true));
    Ok(())
}

/// A neighbour that accepts the connection but never answers `cluster.sync`
/// must not hang the link: the exchange times out and the link reports it.
#[tokio::test]
async fn stalled_peer_times_out() -> anyhow::Result<()> {
    let section: toml::Value = toml::from_str("sync_timeout_ms = 300")?;
    let a = host_cfg(
        "alpha",
        |cfg| {
            cfg.sections.insert("cluster".into(), section);
        },
        |_, _| {},
    )
    .await?;
    let b = host_with("beta", |_, reg| {
        reg.method(
            "cluster.sync",
            MethodOpts::internal("stalls"),
            |_req, _: Value| std::future::pending::<ApiResult<Value>>(),
        );
    })
    .await?;
    create(&a).await?;
    join(&b, &a).await?;
    let b_id = b.id();
    eventually("A reports the stalled sync", || async {
        let e = host_entry(&a, &b_id).await;
        e["reachable"] == json!(false)
            && e["error"].as_str().is_some_and(|m| m.contains("no reply"))
    })
    .await?;
    Ok(())
}

/// Regression: the inviter links to the joiner as soon as it accepts it, and
/// those dials fail until the joiner has the record. The inviter used to wait
/// out its backoff (up to 30s) before its half of the link came up, so routes
/// through it stayed unusable meanwhile.
#[tokio::test]
async fn inviter_redials_once_the_joiner_links() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    let b_id = b.id();
    create(&a).await?;
    // B's half of the join, by hand, so A's backoff can grow first.
    let accept = json!({
        "secret": secret_of(&invite(&a).await?),
        "host_id": b_id,
        "name": "beta",
        "address": b.url,
        "version": BUILD_VERSION,
    });
    let (status, res) = post_accept(&a, accept).await?;
    assert_eq!(status, 200, "{res}");
    eventually("A fails to dial B", || async {
        host_entry(&a, &b_id).await["error"].is_string()
    })
    .await?;
    // A dials at about 0, 0.25, 0.75, 1.75 and 3.75s; the next one is due
    // at 7.75s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let cb = b.cluster()?;
    cb.set_link_secret(res["token"].as_str().unwrap_or_default().into())
        .await?;
    let entries: Vec<Entry> = serde_json::from_value(res["entries"].clone())?;
    cb.log
        .merge_remote(entries, res["host"].as_str().map(String::from))
        .await?;
    eventually("B reaches A", || all_reachable(&b, 2)).await?;
    within(Duration::from_secs(3), "A reaches B", || {
        all_reachable(&a, 2)
    })
    .await?;
    Ok(())
}

/// Grants `<agent>` the workspace `wks_b` on the host it is installed on.
struct Grant(Arc<Mutex<String>>);

#[async_trait::async_trait]
impl ScopeProvider for Grant {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        workspace_id == "wks_b" && self.0.lock().is_ok_and(|a| *a == agent)
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ScopeParams {
    workspace: String,
}

#[tokio::test]
async fn agent_scope_applies_across_hosts() -> anyhow::Result<()> {
    let granted = Arc::new(Mutex::new(String::new()));
    let a = host("alpha").await?;
    let g = granted.clone();
    let b = host_with("beta", move |ctx, reg| {
        ctx.scopes.add(Arc::new(Grant(g)));
        reg.method(
            "test.scope",
            MethodOpts::agent("check a workspace").permission(Permission::WorkspaceRead),
            |req, p: ScopeParams| async move {
                req.ctx.check_workspace(&req.caller, &p.workspace).await?;
                Ok(true)
            },
        );
    })
    .await?;
    create(&a).await?;
    join(&b, &a).await?;
    let b_id = b.id();
    eventually("B reachable from A", || async {
        a.ctx
            .call(&client(), Some(&b_id), "host.info", Value::Null)
            .await
            .is_ok()
    })
    .await?;
    let agent = Caller::Agent {
        name: "agent:x".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_a".into(),
        host: a.id(),
        account_id: None,
        grants: None,
    };
    if let (Ok(mut g), Some(r)) = (granted.lock(), agent.agent_ref()) {
        *g = r;
    }
    let scope = |workspace: &str| {
        a.ctx.call(
            &agent,
            Some(&b_id),
            "test.scope",
            json!({"workspace": workspace}),
        )
    };
    assert_eq!(scope("wks_b").await?, json!(true));
    let err = scope("wks_other").await.err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    Ok(())
}

#[tokio::test]
async fn guards() -> anyhow::Result<()> {
    let a = host("alpha").await?;
    // Not in a cluster: just this host, and no routing.
    assert_eq!(hosts_of(&a).await.len(), 1);
    assert_eq!(
        call(&a, "cluster.get", Value::Null)
            .await
            .err()
            .map(|e| e.code),
        Some("not_found".into())
    );
    let err = a
        .ctx
        .call(&client(), Some("hst_x"), "host.info", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));

    create(&a).await?;
    let twice = call(&a, "cluster.create", json!({"name": "again"}))
        .await
        .err();
    assert_eq!(twice.map(|e| e.code), Some("conflict".into()));

    // The invite is no token: it does not open a connection.
    let code = invite(&a).await?;
    let secret = secret_of(&code);
    assert!(Client::connect(&a.url, &secret).await.is_err());
    assert!(matches!(a.ctx.auth.verify(&secret).await, Ok(None)));

    // A wrong secret is refused before anything else.
    const OTHER: &str = "hst_00000000000000a1";
    const THIRD: &str = "hst_00000000000000a2";
    let accept = |secret: &str, host_id: &str, version: &str| json!({"secret": secret, "host_id": host_id, "name": "other", "version": version});
    let (status, body) = post_accept(&a, accept("inv_nope", OTHER, "0.0.0-other")).await?;
    assert_eq!((status, body["code"].clone()), (403, json!("forbidden")));
    // Joiner ids must look like `hst_<16 lowercase hex>`, or they could pass
    // for `local` or break `<host>/<agent>` refs. The invite is not spent.
    for bad in [
        "local",
        "",
        "hst_other",
        "hst_00000000000000A1",
        "hst_00000000000000a1x",
        "hst_0000000000000a/1",
    ] {
        let (status, body) = post_accept(&a, accept(&secret, bad, BUILD_VERSION)).await?;
        assert_eq!(
            (status, body["code"].clone()),
            (400, json!("bad_request")),
            "{bad:?}"
        );
    }
    // A joiner claiming this host's id is refused, and the invite is not spent by it.
    let (status, body) = post_accept(&a, accept(&secret, &a.id(), BUILD_VERSION)).await?;
    assert_eq!((status, body["code"].clone()), (409, json!("conflict")));
    let members = call(&a, "cluster.get", Value::Null).await?["members"].clone();
    assert_eq!(members.as_array().map(Vec::len), Some(1));
    assert_eq!(members[0]["name"], json!("alpha"));
    let (status, body) = post_accept(&a, accept(&secret, OTHER, BUILD_VERSION)).await?;
    assert_eq!(status, 200, "{body}");
    // Spent now; and a live member's id cannot be claimed again.
    let (status, _) = post_accept(&a, accept(&secret, THIRD, BUILD_VERSION)).await?;
    assert_eq!(status, 403);
    let secret = secret_of(&invite(&a).await?);
    let (status, body) = post_accept(&a, accept(&secret, OTHER, BUILD_VERSION)).await?;
    assert_eq!((status, body["code"].clone()), (409, json!("conflict")));
    let (status, body) = post_accept(&a, accept(&secret, THIRD, BUILD_VERSION)).await?;
    assert_eq!(status, 200, "{body}");

    // Link plumbing refuses ordinary clients.
    let p = json!({"target": "hst_x", "caller": {"kind": "client", "name": "x"}, "method": "host.info"});
    let err = call(&a, "cluster.forward", p).await.err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    let err = call(&a, "cluster.sync", json!({"entries": []})).await.err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    // A link never runs a forwarded envelope as the daemon itself.
    let peer = Caller::Peer { host: OTHER.into() };
    let forward_as = |caller: Value, hops: u32| {
        let p = json!({"target": a.id(), "caller": caller, "method": "host.info", "hops": hops});
        a.ctx
            .call_local(peer.clone(), "cluster.forward", p, None, None)
    };
    let code_of = |r: ApiResult<Value>| r.err().map(|e| e.code);
    let forbidden = Some("forbidden".to_string());
    assert_eq!(
        code_of(forward_as(json!({"kind": "internal"}), 1).await),
        forbidden
    );
    // Nor for a caller claiming a host outside the cluster.
    let stranger = json!({"kind": "peer", "host": "hst_stranger"});
    assert_eq!(code_of(forward_as(stranger, 1).await), forbidden);
    // A link that starts a call speaks only for its own host's agents and
    // daemon; over more hops the origin is unverifiable, but never this host.
    let agent = |host: &str| json!({"kind": "agent", "name": "agent:x", "agent_id": "agt_1", "workspace_id": "wks_1", "host": host});
    assert!(forward_as(agent(OTHER), 1).await.is_ok());
    assert_eq!(code_of(forward_as(agent(THIRD), 1).await), forbidden);
    assert_eq!(code_of(forward_as(agent(THIRD), 0).await), forbidden);
    assert_eq!(
        code_of(forward_as(json!({"kind": "peer", "host": THIRD}), 1).await),
        forbidden
    );
    assert!(forward_as(agent(THIRD), 2).await.is_ok());
    assert_eq!(code_of(forward_as(agent(&a.id()), 2).await), forbidden);
    assert_eq!(
        code_of(forward_as(json!({"kind": "peer", "host": a.id()}), 3).await),
        forbidden
    );

    // A client token OTHER issued reaches A by replication; removing OTHER
    // revokes it, while A's own tokens stay.
    let rec = paseo_core::auth::ClientTokenRecord {
        id: "tok_from_other".into(),
        name: "phone".into(),
        hash: paseo_core::auth::hash("psk_from_other"),
        created_at: 1,
        revoked_at: None,
        issuer: Some(OTHER.into()),
        account_id: None,
    };
    let base = a.cluster()?.log.state();
    let entry = ClusterCmd::PutToken(rec)
        .into_entry(&base, paseo_core::ids::now_ms(), OTHER)
        .map_err(|e| anyhow::anyhow!(e))?;
    a.ctx
        .call_local(
            peer.clone(),
            "cluster.sync",
            json!({"entries": [entry]}),
            None,
            None,
        )
        .await?;
    eventually("OTHER's token imported", || async {
        matches!(a.ctx.auth.verify("psk_from_other").await, Ok(Some(_)))
    })
    .await?;
    let (_, own) = a.ctx.auth.issue_client("laptop").await?;
    // A removed member's link may not sync any more.
    call(&a, "cluster.remove_host", json!({"host": OTHER})).await?;
    assert!(matches!(
        a.ctx.auth.verify("psk_from_other").await,
        Ok(None)
    ));
    assert!(matches!(a.ctx.auth.verify(&own).await, Ok(Some(_))));
    let err = a
        .ctx
        .call_local(peer, "cluster.sync", json!({"entries": []}), None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));

    // The hosts topic lists this host and THIRD, which is still a member.
    let sub = a
        .ctx
        .subscribe_local(client(), "hosts", Value::Null, None)
        .await?;
    assert_eq!(
        sub.snapshot.and_then(|s| s.as_array().map(Vec::len)),
        Some(2)
    );
    Ok(())
}

/// Regression: the removal floods back to the leaving host, which drops the
/// link its `cluster.remove_host` reply was coming over, so `cluster.leave`
/// failed now and then with "connection closed" although the cluster had
/// recorded the removal.
#[tokio::test]
async fn leave_succeeds_when_its_link_drops_first() -> anyhow::Result<()> {
    for _ in 0..8 {
        let (a, b) = (host("alpha").await?, host("beta").await?);
        create(&a).await?;
        join(&b, &a).await?;
        eventually("B reaches A", || all_reachable(&b, 2)).await?;
        call(&b, "cluster.leave", json!({})).await?;
        let b_id = b.id();
        eventually("A records B's removal", || member_removed(&a, &b_id)).await?;
    }
    Ok(())
}

/// A report about `host` an hour in the future that says it has no links:
/// what the others hold after `host`'s clock stepped back.
fn stale_report(host: &str) -> LinkReport {
    LinkReport {
        host: host.into(),
        at: paseo_core::ids::now_ms() + 3_600_000,
        up: vec![],
        version: None,
        revision: None,
        version_label: None,
        upgrade_marker: None,
        capabilities: Vec::new(),
        rtt_ms: Default::default(),
    }
}

/// `h` holds a report from `host`, newer than `after`, that lists a link.
fn has_fresh_report(h: &Host, host: &str, after: i64) -> bool {
    h.cluster().is_ok_and(|c| {
        c.reports()
            .iter()
            .any(|r| r.host == host && r.at > after && !r.up.is_empty())
    })
}

/// A host whose clock stepped back refutes the newer report the others
/// hold about it, so third parties route through its links again.
#[tokio::test]
async fn stale_own_report_is_refuted() -> anyhow::Result<()> {
    let (a, _b, c) = chain().await?;
    let (a_id, stale) = (a.id(), stale_report(&a.id()));
    let at = stale.at;
    // C takes it and gossips it on to B, which passes it to A.
    c.cluster()?
        .merge_reports(vec![stale], "hst_0000000000000000");
    eventually("A's refutation reaches C", || async {
        has_fresh_report(&c, &a_id, at) && host_entry(&c, &a_id).await["reachable"] == json!(true)
    })
    .await?;
    Ok(())
}

/// The periodic full exchange carries reports, so one that was never
/// passed on (a failed gossip call) still spreads; and a report from a host
/// that is not a member yet is kept for when its membership arrives.
#[tokio::test]
async fn anti_entropy_swaps_reports() -> anyhow::Result<()> {
    let (a, b, c) = chain_cfg("anti_entropy_ms = 300").await?;
    let newcomer = "hst_00000000000000ff";
    b.cluster()?.merge_reports(
        vec![LinkReport {
            host: newcomer.into(),
            at: paseo_core::ids::now_ms(),
            up: vec![c.id()],
            version: None,
            revision: None,
            version_label: None,
            upgrade_marker: None,
            capabilities: Vec::new(),
            rtt_ms: Default::default(),
        }],
        &c.id(),
    );
    assert!(b.cluster()?.reports().iter().any(|r| r.host == newcomer));
    assert!(host_entry(&b, newcomer).await.is_null(), "not routed to");

    // C got the stale report from B, so it does not gossip it anywhere.
    let (a_id, stale) = (a.id(), stale_report(&a.id()));
    let at = stale.at;
    c.cluster()?.merge_reports(vec![stale], &b.id());
    eventually("the full exchange spreads it and A refutes it", || async {
        has_fresh_report(&c, &a_id, at) && host_entry(&c, &a_id).await["reachable"] == json!(true)
    })
    .await?;
    Ok(())
}

/// Unrevoked `link:` tokens in `db`. Synchronous, so a watcher can look at
/// the very moment the record changes.
fn live_link_tokens(db: &Db) -> anyhow::Result<i64> {
    db.with(|c| {
        Ok(c.query_row(
            "SELECT count(*) FROM tokens WHERE name LIKE 'link:%' AND revoked_at IS NULL",
            [],
            |r| r.get(0),
        )?)
    })
}

/// Forgetting the cluster revokes the `link:` tokens before the record
/// goes, and a start with no record sweeps any that a crash left behind:
/// each one is a fully trusted peer.
#[tokio::test(flavor = "current_thread")]
async fn forgetting_never_leaves_link_tokens_without_a_record() -> anyhow::Result<()> {
    let a = host("alpha").await?;
    create(&a).await?;
    assert_eq!(live_link_tokens(&a.ctx.db)?, 1);
    let cl = a.cluster()?;
    let mut rx = cl.log.watch();
    let db = a.ctx.db.clone();
    let watcher = tokio::spawn(async move {
        loop {
            if rx.borrow_and_update().cluster().is_none() {
                return live_link_tokens(&db);
            }
            if rx.changed().await.is_err() {
                return Ok(-1);
            }
        }
    });
    cl.reset().await?;
    assert_eq!(watcher.await??, 0, "link tokens outlived the record");

    // A crash in between, as an older build ordered it: the record is gone,
    // the link token is not.
    let db = Db::open_in_memory()?;
    let b = host_db("beta", db.clone()).await?;
    create(&b).await?;
    let secret = b
        .cluster()?
        .link_secret()
        .ok_or_else(|| anyhow::anyhow!("no secret"))?;
    b.cluster()?.log.reset().await?;
    assert!(matches!(b.ctx.auth.verify(&secret).await, Ok(Some(_))));
    drop(b);
    let restarted = host_db("beta", db).await?;
    assert!(matches!(restarted.ctx.auth.verify(&secret).await, Ok(None)));
    Ok(())
}

/// A host on an existing database, as after a restart.
async fn host_db(name: &str, db: Db) -> anyhow::Result<Host> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::load(dir.path())?;
    config.host_name = Some(name.into());
    config.server.listen = "127.0.0.1:0".into();
    let ctx = Ctx::with_db(config, db)?;
    let mut reg = ctx.new_registry();
    paseo_cluster::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_cluster::start(&ctx).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(Host {
        _dir: dir,
        ctx,
        url,
    })
}

/// `cluster.create` and `cluster.join` commit their commands together: no
/// state ever shows a cluster without this host, or a member without a link.
#[tokio::test(flavor = "current_thread")]
async fn create_and_accept_commit_as_one() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    let me = a.id();
    let mut rx = a.cluster()?.log.watch();
    let watcher = tokio::spawn(async move {
        let mut torn = Vec::new();
        loop {
            let s = rx.borrow_and_update().clone();
            if s.cluster().is_some() && !s.is_live_member(&me) {
                torn.push("a cluster without its creator".to_string());
            }
            let live: Vec<_> = s.members().into_iter().filter(|m| !m.removed).collect();
            for m in live.iter().filter(|m| m.host_id != me) {
                if s.neighbours(&m.host_id).is_empty() {
                    torn.push(format!("member {} without a link", m.host_id));
                }
            }
            // The last state may have no change after it.
            if live.len() >= 2 || rx.changed().await.is_err() {
                break;
            }
        }
        torn
    });
    create(&a).await?;
    join(&b, &a).await?;
    let torn = tokio::time::timeout(Duration::from_secs(20), watcher).await??;
    assert!(torn.is_empty(), "{torn:?}");
    Ok(())
}

/// Revoked `link:` tokens in `h`'s cluster record.
fn revoked_links_in_record(h: &Host) -> anyhow::Result<Vec<String>> {
    Ok(h.cluster()?
        .log
        .state()
        .tokens()
        .into_values()
        .filter(|t| t.revoked_at.is_some() && t.name.starts_with("link:"))
        .map(|t| t.name)
        .collect())
}

/// Regression: a reset revokes every member's `link:` token locally, and
/// the token sync used to propose those revocations to the cluster while
/// the record was still there, cutting every link for good.
#[tokio::test]
async fn token_sync_keeps_local_link_revocations_local() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let (a_id, b_id) = (a.id(), b.id());
    eventually("B holds both link tokens", || async {
        live_link_tokens(&b.ctx.db).is_ok_and(|n| n == 2)
    })
    .await?;
    // What a reset on B does first.
    for id in [&a_id, &b_id] {
        b.ctx.auth.revoke(&format!("link:{id}")).await?;
    }
    b.cluster()?.sync_tokens().await?;
    assert_eq!(revoked_links_in_record(&b)?, Vec::<String>::new());
    Ok(())
}

/// Regression: a removed host imported the revocations of the tokens it
/// issued (its own CLI and phones) before it noticed the removal.
#[tokio::test]
async fn removed_host_keeps_its_own_client_tokens() -> anyhow::Result<()> {
    let (a, _b, c) = chain().await?;
    let (info, cli) = c.ctx.auth.issue_client("cli").await?;
    eventually("A holds C's token", || async {
        a.cluster()
            .is_ok_and(|cl| cl.log.state().tokens().contains_key(&info.id))
    })
    .await?;
    let c_id = c.id();
    call(&a, "cluster.remove_host", json!({"host": c_id})).await?;
    eventually("C forgets the cluster", || async {
        call(&c, "cluster.get", Value::Null).await.is_err()
    })
    .await?;
    assert!(matches!(a.ctx.auth.verify(&cli).await, Ok(None)));
    assert!(matches!(c.ctx.auth.verify(&cli).await, Ok(Some(_))));
    // Only C's own link token was revoked for the cluster.
    assert_eq!(revoked_links_in_record(&a)?, vec![format!("link:{c_id}")]);
    Ok(())
}

/// A joiner that never got the accept reply retries with the same code: it
/// gets a new link token, the lost one stops working, and the join completes.
#[tokio::test]
async fn lost_accept_reply_can_be_retried() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    let code = invite(&a).await?;
    let body = json!({"secret": secret_of(&code), "host_id": b.id(), "name": "beta", "address": b.url, "version": BUILD_VERSION});
    let (status, lost) = post_accept(&a, body).await?;
    assert_eq!(status, 200, "{lost}");
    let lost = lost["token"].as_str().unwrap_or_default().to_string();
    // Another host still cannot use the spent invite.
    let other = json!({"secret": secret_of(&code), "host_id": "hst_00000000000000a3", "name": "x", "version": BUILD_VERSION});
    assert_eq!(post_accept(&a, other).await?.0, 403);

    join_with(&b, &code).await?;
    assert!(matches!(a.ctx.auth.verify(&lost).await, Ok(None)));
    let members = call(&a, "cluster.get", Value::Null).await?["members"].clone();
    assert_eq!(members.as_array().map(Vec::len), Some(2));
    eventually("both reach each other", || async {
        all_reachable(&a, 2).await && all_reachable(&b, 2).await
    })
    .await?;
    Ok(())
}

/// Link reports stamped absurdly far ahead are dropped, so they cannot
/// outrank every later report from that host.
#[tokio::test]
async fn far_future_reports_are_dropped() -> anyhow::Result<()> {
    let a = host("alpha").await?;
    let far = "hst_00000000000000fe";
    let cl = a.cluster()?;
    cl.merge_reports(
        vec![LinkReport {
            host: far.into(),
            at: i64::MAX,
            up: vec![],
            version: None,
            revision: None,
            version_label: None,
            upgrade_marker: None,
            capabilities: Vec::new(),
            rtt_ms: Default::default(),
        }],
        "hst_0000000000000000",
    );
    assert!(cl.reports().iter().all(|r| r.host != far));
    // One about this host is not refuted into an overflow either.
    cl.merge_reports(
        vec![LinkReport {
            host: a.id(),
            at: i64::MAX,
            up: vec!["x".into()],
            version: None,
            revision: None,
            version_label: None,
            upgrade_marker: None,
            capabilities: Vec::new(),
            rtt_ms: Default::default(),
        }],
        "hst_0000000000000000",
    );
    assert!(cl.reports().iter().all(|r| r.at < i64::MAX));
    Ok(())
}

/// `POST /cluster/removed` on `h` with `token`: the `removed` flag.
async fn post_removed(h: &Host, token: &str) -> anyhow::Result<bool> {
    let url = paseo_cluster::code::removed_url(&h.url);
    let res = reqwest::Client::new()
        .post(url)
        .json(&json!({"token": token}))
        .send()
        .await?;
    anyhow::ensure!(res.status().is_success(), "status {}", res.status());
    Ok(res.json::<Value>().await?["removed"] == json!(true))
}

/// Regression: a host removed while offline never heard of it. Its revoked
/// link token opened no link to sync the tombstone over, so it kept the
/// record, redialed forever and still handed out invites. Now a neighbour
/// that refuses its token tells it, and only it, that it was removed.
#[tokio::test]
async fn host_removed_while_offline_forgets_the_cluster_on_restart() -> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let c_db = Db::open_in_memory()?;
    let c = host_db("gamma", c_db.clone()).await?;
    join(&c, &b).await?;
    for h in [&a, &b, &c] {
        eventually("every host reaches the others", || all_reachable(h, 3)).await?;
    }
    let c_id = c.id();
    let c_secret = c
        .cluster()?
        .link_secret()
        .ok_or_else(|| anyhow::anyhow!("C has no link secret"))?;
    let b_secret = b
        .cluster()?
        .link_secret()
        .ok_or_else(|| anyhow::anyhow!("B has no link secret"))?;
    drop(c);

    call(&a, "cluster.remove_host", json!({"host": c_id})).await?;
    eventually("B tombstones C", || gone(&b, &c_id)).await?;
    // Nobody else learns anything: not a stranger, not a live member.
    assert!(!post_removed(&b, "psk_forged").await?);
    assert!(!post_removed(&b, &b_secret).await?);
    assert!(post_removed(&b, &c_secret).await?);

    let c = host_db("gamma", c_db).await?;
    assert_eq!(c.id(), c_id);
    eventually("C forgets the cluster", || async {
        call(&c, "cluster.get", Value::Null).await.is_err()
    })
    .await?;
    let cl = c.cluster()?;
    // No link secret: no link task dials again.
    assert!(cl.link_secret().is_none());
    assert_eq!(hosts_of(&c).await.len(), 1);
    // Forgotten, so `not_found`; `conflict` only while it still held the record.
    let err = call(&c, "cluster.invite", Value::Null)
        .await
        .expect_err("invite on a removed host");
    assert_eq!(err.code, "not_found", "{err:?}");
    // C's revoked token never opens a link again, and a fresh cluster works.
    create(&c).await?;
    assert!(cl.log.state().is_live_member(&c_id));

    for h in [&a, &b] {
        eventually("A and B still reach each other", || all_reachable(h, 2)).await?;
        assert!(member_removed(h, &c_id).await);
    }
    Ok(())
}

/// `cluster.link_state` itself: only a live member's link may call it; it
/// merges the reports sent, and answers every known report only with `full`.
#[tokio::test]
async fn link_state_rpc_merges_and_answers() -> anyhow::Result<()> {
    let a = host("alpha").await?;
    let b = host("beta").await?;
    create(&a).await?;
    join(&b, &a).await?;
    let report = LinkReport {
        host: "hst_00000000000000fd".into(),
        at: paseo_core::ids::now_ms(),
        up: vec![b.id()],
        version: None,
        revision: None,
        version_label: None,
        upgrade_marker: None,
        capabilities: Vec::new(),
        rtt_ms: Default::default(),
    };
    let params = json!({"reports": [report], "full": false});
    let as_caller = |caller: Caller, p: Value| {
        a.ctx
            .call_local(caller, "cluster.link_state", p, None, None)
    };

    assert!(as_caller(client(), params.clone()).await.is_err(), "client");
    let stranger = Caller::Peer {
        host: "hst_00000000000000fc".into(),
    };
    assert!(
        as_caller(stranger, params.clone()).await.is_err(),
        "non-member peer"
    );
    assert!(a.cluster()?.reports().iter().all(|r| r != &report));

    let peer = || Caller::Peer { host: b.id() };
    let r = as_caller(peer(), params).await?;
    assert_eq!(r["reports"], json!([]), "no reports back without full");
    assert!(a.cluster()?.reports().contains(&report));

    let r = as_caller(peer(), json!({"reports": []})).await?;
    assert_eq!(r["reports"], json!([]), "full defaults to false");
    let r = as_caller(peer(), json!({"reports": [], "full": true})).await?;
    let back: Vec<LinkReport> = serde_json::from_value(r["reports"].clone())?;
    assert!(back.contains(&report), "{back:?}");
    Ok(())
}

/// A forwarded call that has crossed `MAX_HOPS` links stops with
/// `unavailable` instead of looping between hosts with stale views; one
/// hop fewer still arrives.
#[tokio::test]
async fn forward_stops_at_the_hop_limit() -> anyhow::Result<()> {
    use paseo_cluster::runtime::MAX_HOPS;
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let b_id = b.id();
    eventually("A reaches B", || all_reachable(&a, 2)).await?;
    // B relays to A an envelope for B itself: A forwards it back over its
    // link, as a host with a stale view of the graph would.
    let peer = Caller::Peer { host: b_id.clone() };
    let forward = |hops: u32| {
        let p = json!({"target": b_id, "caller": {"kind": "client", "name": "x"}, "method": "host.info", "hops": hops});
        a.ctx
            .call_local(peer.clone(), "cluster.forward", p, None, None)
    };
    let info = forward(MAX_HOPS - 1).await?;
    assert_eq!(info["id"], json!(b_id));
    let err = forward(MAX_HOPS).await.err();
    assert_eq!(err.as_ref().map(|e| e.code.as_str()), Some("unavailable"));
    assert!(
        err.as_ref()
            .is_some_and(|e| e.message.contains(&format!("hop limit {MAX_HOPS}"))),
        "{err:?}"
    );
    assert!(forward(MAX_HOPS + 5).await.is_err());

    // Subscriptions count hops the same way.
    let sub = |hops: u32| {
        let p = json!({"target": b_id, "caller": {"kind": "client", "name": "x"}, "topic": "hosts", "params": null, "hops": hops});
        a.ctx
            .subscribe_local(peer.clone(), "cluster.forward", p, None)
    };
    assert!(sub(MAX_HOPS - 1).await.is_ok());
    let err = sub(MAX_HOPS).await.err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    Ok(())
}

/// A host on another version joins and links (V3 W3): every member learns
/// each host's version from the gossiped link reports, and the one behind
/// the newest shows `update_required` in `host.list` while calls still reach it.
#[tokio::test]
async fn another_version_links_and_shows_update_required() -> anyhow::Result<()> {
    let old = host_cfg(
        "old",
        |cfg| {
            if let Ok(v) = toml::from_str::<toml::Value>("report_version = \"0.0.1\"") {
                cfg.sections.insert("update".into(), v);
            }
        },
        |_, _| {},
    )
    .await?;
    assert_eq!(old.ctx.version, "0.0.1");
    let mut sub = old
        .ctx
        .subscribe_local(client(), "hosts", Value::Null, None)
        .await?;
    let journal = old.ctx.config.home.join("upgrade/history.jsonl");
    std::fs::create_dir_all(old.ctx.config.home.join("upgrade"))?;
    std::fs::write(&journal, "start")?;
    tokio::time::timeout(Duration::from_secs(12), async {
        while let Some(event) = sub.events.next().await {
            if let SubEvent::Delta { delta, .. } = event
                && delta["item"]["upgrade_marker"] == json!("5")
            {
                return Ok(());
            }
        }
        anyhow::bail!("standalone host feed closed")
    })
    .await??;
    drop(sub);
    let (a, b, c) = chain().await?;
    let _ = &b;
    join(&old, &c).await?;
    let old_id = old.id();
    for h in [&a, &b, &c, &old] {
        eventually("every host sees the old one behind", || async {
            let e = host_entry(h, &old_id).await;
            all_reachable(h, 4).await
                && e["version"] == json!("0.0.1")
                && e["update_required"] == json!(true)
        })
        .await?;
    }
    let a_entry = host_entry(&old, &a.id()).await;
    assert_eq!(a_entry["version"], json!(BUILD_VERSION));
    assert_eq!(a_entry["update_required"], json!(false));
    let journal = old.ctx.config.home.join("upgrade/history.jsonl");
    std::fs::create_dir_all(old.ctx.config.home.join("upgrade"))?;
    for state in ["start\ntrial", "start\ntrial\npass"] {
        std::fs::write(&journal, state)?;
        eventually(
            "same build, new upgrade state reaches the entry",
            || async {
                host_entry(&a, &old_id).await["upgrade_marker"] == json!(state.len().to_string())
            },
        )
        .await?;
    }
    // Three hops from A, still routable.
    let info = a
        .ctx
        .call(&client(), Some(&old_id), "host.info", Value::Null)
        .await?;
    assert_eq!(info["version"], json!("0.0.1"));
    Ok(())
}

/// The build revision is display-only and gossiped like the version: a host lists its own
/// revision and every member's, learned from that member's link report.
#[tokio::test]
async fn host_list_carries_each_members_revision() -> anyhow::Result<()> {
    let expected = paseo_protocol::build_revision().map(String::from);
    let (a, b, c) = chain().await?;
    let _ = &b;
    for h in [&a, &b, &c] {
        eventually("every host reaches every other", || all_reachable(h, 3)).await?;
    }
    let own = host_entry(&a, &a.id()).await;
    assert_eq!(own["revision"].as_str().map(String::from), expected);
    // C is not a direct neighbour of A: its revision arrives through a gossiped report.
    let gossiped = host_entry(&a, &c.id()).await;
    assert_eq!(gossiped["revision"].as_str().map(String::from), expected);
    assert_eq!(
        gossiped["version_label"],
        json!(paseo_protocol::build_label())
    );
    assert_eq!(gossiped["version"], json!(BUILD_VERSION));
    Ok(())
}

/// Calls and subscriptions routed to a host that went down fail with
/// `unavailable`, the code the record's `ProposeError::Unavailable` maps to
/// as well, so callers handle one code for "that host cannot be reached".
#[tokio::test]
async fn calls_to_a_down_host_are_unavailable() -> anyhow::Result<()> {
    let refused: paseo_core::ApiError =
        paseo_cluster::ProposeError::Unavailable("no quorum".into()).into();
    assert_eq!(refused.code, "unavailable");
    let rejected: paseo_core::ApiError =
        paseo_cluster::ProposeError::Rejected("clash".into()).into();
    assert_eq!(rejected.code, "conflict");

    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let b_id = b.id();
    eventually("A reaches B", || all_reachable(&a, 2)).await?;
    assert!(
        a.ctx
            .call(&client(), Some(&b_id), "host.info", Value::Null)
            .await
            .is_ok()
    );
    drop(b);
    within(Duration::from_secs(3), "A sees B down", || async {
        host_entry(&a, &b_id).await["reachable"] == json!(false)
    })
    .await?;
    let err = a
        .ctx
        .call(&client(), Some(&b_id), "host.info", Value::Null)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    let err = a
        .ctx
        .subscribe(&client(), Some(&b_id), "hosts", Value::Null, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    // A host that never was a member is no different to the caller.
    let err = a
        .ctx
        .call(
            &client(),
            Some("hst_00000000000000c1"),
            "host.info",
            Value::Null,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("unavailable".into()));
    Ok(())
}

/// `(expires_at - now)` of every stored invite on `h`, in millis.
fn invite_ttls(h: &Host) -> anyhow::Result<Vec<i64>> {
    let now = paseo_core::ids::now_ms();
    h.ctx.db.with(|c| {
        let mut st = c.prepare("SELECT expires_at FROM cluster_invites")?;
        let rows = st.query_map([], |r| r.get::<_, i64>(0))?;
        Ok(rows.map(|r| r.map(|t| t - now)).collect::<Result<_, _>>()?)
    })
}

/// Move every stored invite's expiry to `now + offset_ms`.
fn age_invites(h: &Host, offset_ms: i64) -> anyhow::Result<()> {
    let at = paseo_core::ids::now_ms() + offset_ms;
    h.ctx.db.with(|c| {
        c.execute("UPDATE cluster_invites SET expires_at = ?1", [at])?;
        Ok(())
    })
}

/// Invites last 24 hours: one past its expiry is refused like a wrong
/// secret, while one about to expire still admits a host.
#[tokio::test]
async fn invites_expire_after_a_day() -> anyhow::Result<()> {
    use paseo_cluster::runtime::INVITE_TTL_MS;
    assert_eq!(INVITE_TTL_MS, 24 * 60 * 60 * 1000);
    let a = host("alpha").await?;
    create(&a).await?;
    let secret = secret_of(&invite(&a).await?);
    let ttls = invite_ttls(&a)?;
    assert!(
        ttls.len() == 1 && (INVITE_TTL_MS - 60_000..=INVITE_TTL_MS).contains(&ttls[0]),
        "{ttls:?}"
    );
    let accept = |host_id: &str| json!({"secret": secret, "host_id": host_id, "name": "other", "version": BUILD_VERSION});

    age_invites(&a, -1)?;
    let (status, body) = post_accept(&a, accept("hst_00000000000000d1")).await?;
    assert_eq!((status, body["code"].clone()), (403, json!("forbidden")));
    // A new invite sweeps the expired one.
    invite(&a).await?;
    assert_eq!(invite_ttls(&a)?.len(), 1);

    let secret = secret_of(&invite(&a).await?);
    age_invites(&a, 60_000)?;
    let accept = json!({"secret": secret, "host_id": "hst_00000000000000d2", "name": "other", "version": BUILD_VERSION});
    let (status, body) = post_accept(&a, accept).await?;
    assert_eq!(status, 200, "{body}");
    Ok(())
}

/// `POST /cluster/accept` on a host that left its cluster. Leaving forgets
/// the invites with the record, so an old secret is refused like a wrong one;
/// an invite stored after the reset (a `cluster.invite` racing the leave
/// inserts its secret once the record is gone) gets 404 `not_found`.
#[tokio::test]
async fn accept_after_leaving_is_refused() -> anyhow::Result<()> {
    let a = host("alpha").await?;
    create(&a).await?;
    let secret = secret_of(&invite(&a).await?);
    call(&a, "cluster.leave", json!({})).await?;
    let accept = |secret: &str| json!({"secret": secret, "host_id": "hst_00000000000000e1", "name": "other", "version": BUILD_VERSION});
    let (status, body) = post_accept(&a, accept(&secret)).await?;
    assert_eq!((status, body["code"].clone()), (403, json!("forbidden")));

    let orphan = a.cluster()?.new_invite().await?;
    let (status, body) = post_accept(&a, accept(&orphan)).await?;
    assert_eq!(
        (status, body["code"].clone()),
        (404, json!("not_found")),
        "{body}"
    );
    // Nothing was spent or written: still no cluster here.
    assert_eq!(
        call(&a, "cluster.get", Value::Null)
            .await
            .err()
            .map(|e| e.code),
        Some("not_found".into())
    );
    Ok(())
}

/// Members admitted through `POST /cluster/accept` without a link.
const MEMBER: &str = "hst_00000000000000f1";
const FAR: &str = "hst_00000000000000f2";

/// A host running the real agents service, in a cluster with `MEMBER` and
/// `FAR`.
async fn host_with_members() -> anyhow::Result<Host> {
    let mut agents = Ok(());
    let a = host_with("alpha", |ctx, reg| {
        agents = futures::executor::block_on(paseo_agents::init(ctx, reg));
    })
    .await?;
    agents?;
    create(&a).await?;
    for id in [MEMBER, FAR] {
        let secret = secret_of(&invite(&a).await?);
        let body =
            json!({"secret": secret, "host_id": id, "name": "other", "version": BUILD_VERSION});
        let (status, body) = post_accept(&a, body).await?;
        assert_eq!(status, 200, "{body}");
    }
    Ok(a)
}

fn agent_of(host: &str) -> Value {
    json!({"kind": "agent", "name": "agent:x", "agent_id": "agt_1", "workspace_id": "wks_1", "host": host})
}

/// The `cluster.forward` topic refuses what the call refuses: a caller that
/// is no live member's link, an `internal` envelope, and an origin the link
/// cannot speak for.
#[tokio::test]
async fn forward_topic_guards() -> anyhow::Result<()> {
    let a = host_with_members().await?;
    let sub_as = |from: Caller, caller: Value, hops: u32| {
        let p = json!({"target": a.id(), "caller": caller, "topic": "hosts", "hops": hops});
        a.ctx.subscribe_local(from, "cluster.forward", p, None)
    };
    let peer = || Caller::Peer {
        host: MEMBER.into(),
    };
    let forbidden = Some("forbidden".to_string());
    let client_json = json!({"kind": "client", "name": "x"});

    // Plumbing: an ordinary client, an agent, a stranger's link.
    let code = sub_as(client(), client_json.clone(), 1).await.err();
    assert_eq!(code.map(|e| e.code), forbidden);
    let agent = Caller::Agent {
        name: "agent:x".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: a.id(),
        account_id: None,
        grants: None,
    };
    let code = sub_as(agent, client_json.clone(), 1).await.err();
    assert_eq!(code.map(|e| e.code), forbidden);
    let stranger = Caller::Peer {
        host: "hst_00000000000000ff".into(),
    };
    let code = sub_as(stranger, client_json.clone(), 1).await.err();
    assert_eq!(code.map(|e| e.code), forbidden);

    // Origins: never the daemon itself, never this host, and at one hop
    // only the forwarding host.
    for (caller, hops) in [
        (json!({"kind": "internal"}), 1),
        (json!({"kind": "peer", "host": "hst_stranger"}), 1),
        (agent_of(FAR), 1),
        (agent_of(FAR), 0),
        (json!({"kind": "peer", "host": FAR}), 1),
        (agent_of(&a.id()), 2),
        (json!({"kind": "peer", "host": a.id()}), 3),
    ] {
        let code = sub_as(peer(), caller.clone(), hops).await.err();
        assert_eq!(code.map(|e| e.code), forbidden, "{caller} at {hops}");
    }
    // The member's own link subscribes for itself, its clients and, over
    // more hops, for hosts beyond it.
    for (caller, hops) in [
        (client_json, 1),
        (json!({"kind": "peer", "host": MEMBER}), 1),
        (json!({"kind": "peer", "host": FAR}), 2),
    ] {
        let sub = sub_as(peer(), caller.clone(), hops).await;
        assert!(sub.is_ok(), "{caller} at {hops}");
    }
    Ok(())
}

/// `agent.archive_workspace` is internal: a client or agent may not call it,
/// directly or forwarded by a link, and a link cannot reach it by forging the
/// daemon or another host as its origin.
#[tokio::test]
async fn archive_workspace_is_internal_only() -> anyhow::Result<()> {
    let a = host_with_members().await?;
    let params = json!({"workspace_id": "wks_1"});
    let forbidden = Some("forbidden".to_string());
    let local = |caller: Caller| {
        a.ctx.call_local(
            caller,
            "agent.archive_workspace",
            params.clone(),
            None,
            None,
        )
    };
    let code = local(client()).await.err();
    assert_eq!(code.map(|e| e.code), forbidden);
    let agent = Caller::Agent {
        name: "agent:x".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: a.id(),
        account_id: None,
        grants: None,
    };
    let code = local(agent).await.err();
    assert_eq!(code.map(|e| e.code), forbidden);
    assert_eq!(local(Caller::Internal).await?, json!({"archived": 0}));

    let forward_as = |caller: Value, hops: u32| {
        let p = json!({"target": a.id(), "caller": caller, "method": "agent.archive_workspace", "params": params, "hops": hops});
        a.ctx.call_local(
            Caller::Peer {
                host: MEMBER.into(),
            },
            "cluster.forward",
            p,
            None,
            None,
        )
    };
    for (caller, hops) in [
        (json!({"kind": "client", "name": "x"}), 1),
        (agent_of(MEMBER), 1),
        (agent_of(FAR), 2),
        (json!({"kind": "internal"}), 1),
        (json!({"kind": "peer", "host": FAR}), 1),
        (json!({"kind": "peer", "host": a.id()}), 2),
    ] {
        let code = forward_as(caller.clone(), hops).await.err();
        assert_eq!(code.map(|e| e.code), forbidden, "{caller} at {hops}");
    }
    // The member's daemon itself may: a peer is trusted with internal calls.
    assert_eq!(
        forward_as(json!({"kind": "peer", "host": MEMBER}), 1).await?,
        json!({"archived": 0})
    );
    Ok(())
}

/// Chain A - B - C where C has no address (`--self-address none`, a host
/// behind NAT): only C dials B, and B uses C's dial for its half of the link.
async fn chain_behind_nat(c_db: Db) -> anyhow::Result<(Host, Host, Host)> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    let c = host_db("gamma", c_db).await?;
    let code = invite(&b).await?;
    call(
        &c,
        "cluster.join",
        json!({"code": code, "self_address": "none"}),
    )
    .await?;
    for h in [&a, &b, &c] {
        eventually("every host reaches the others", || all_reachable(h, 3)).await?;
    }
    Ok((a, b, c))
}

/// Can `from` run `host.info` on `to`?
async fn reaches(from: &Host, to: &str) -> bool {
    from.ctx
        .call(&client(), Some(to), "host.info", Value::Null)
        .await
        .is_ok_and(|i| i["id"] == json!(to))
}

/// Wait for an `attention` delta on `sub` after raising one on `on`.
async fn attention_crosses(sub: &mut paseo_core::Subscription, on: &Host) -> anyhow::Result<()> {
    paseo_core::attention::raise(
        &on.ctx,
        paseo_protocol::types::AttentionKind::AgentFinished,
        "agt_x",
        "wks_x",
        "hi",
    )
    .await?;
    let ev = tokio::time::timeout(Duration::from_secs(10), sub.events.next()).await?;
    anyhow::ensure!(
        matches!(ev, Some(SubEvent::Delta { .. })),
        "expected a delta"
    );
    Ok(())
}

/// A host nobody can dial still links both ways over its own dial: B's
/// half rides C's connection, so calls, routed calls, subscriptions and the
/// record flow from either side, and C stays linked across a restart.
#[tokio::test]
async fn undialable_host_links_over_its_own_dial() -> anyhow::Result<()> {
    let c_db = Db::open_in_memory()?;
    let (a, b, c) = chain_behind_nat(c_db.clone()).await?;
    let (a_id, b_id, c_id) = (a.id(), b.id(), c.id());
    let state = b.cluster()?.log.state();
    assert_eq!(state.member(&c_id).and_then(|m| m.address), None);

    // Calls both ways: B to C on the reverse half, A to C over B.
    assert!(reaches(&b, &c_id).await);
    assert!(reaches(&a, &c_id).await);
    assert!(reaches(&c, &a_id).await);
    assert_eq!(host_entry(&a, &c_id).await["hops"], json!(2));

    // Subscriptions both ways.
    let mut on_c = a
        .ctx
        .subscribe(&client(), Some(&c_id), "attention", Value::Null, None)
        .await?;
    attention_crosses(&mut on_c, &c).await?;
    drop(on_c);
    let mut on_a = c
        .ctx
        .subscribe(&client(), Some(&a_id), "attention", Value::Null, None)
        .await?;
    attention_crosses(&mut on_a, &a).await?;
    drop(on_a);

    // The record replicates both ways: tokens issued on A and on C.
    for (from, to) in [(&a, &c), (&c, &a)] {
        let issued = call(from, "token.issue", json!({"name": "phone"})).await?;
        let token = issued["token"].as_str().unwrap_or_default().to_string();
        eventually("token replicated", || async {
            matches!(to.ctx.auth.verify(&token).await, Ok(Some(_)))
        })
        .await?;
    }

    // C restarts: it redials B and B gets its half back.
    drop(c);
    eventually("B sees C down", || async {
        host_entry(&b, &c_id).await["reachable"] == json!(false)
    })
    .await?;
    let c = host_db("gamma", c_db).await?;
    for h in [&a, &b, &c] {
        eventually("every host reaches the others again", || {
            all_reachable(h, 3)
        })
        .await?;
    }
    assert!(reaches(&a, &c_id).await);
    assert!(reaches(&c, &b_id).await);
    Ok(())
}

/// A peer whose advertised loopback is not reachable from this daemon still links by dialing
/// this daemon. Once that reverse half is up, this daemon must not keep dialing the peer's local
/// loopback address.
#[tokio::test]
async fn reverse_connected_peer_is_not_redialed_at_advertised_loopback_address()
-> anyhow::Result<()> {
    let (a, b) = (host("alpha").await?, host("beta").await?);
    create(&a).await?;

    // This listener stands in for B's 127.0.0.1, which is a different machine's loopback. It
    // accepts and immediately closes any mistaken forward dial from A.
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = sink.local_addr()?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let sink_task = tokio::spawn(async move {
        while let Ok((stream, _)) = sink.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let code = invite(&a).await?;
    call(
        &b,
        "cluster.join",
        json!({"code": code, "self_address": format!("ws://{address}")}),
    )
    .await?;
    let b_id = b.id();
    for h in [&a, &b] {
        eventually("the reverse link makes both hosts reachable", || {
            all_reachable(h, 2)
        })
        .await?;
    }

    let before = attempts.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = attempts.load(Ordering::SeqCst);
    assert_eq!(
        after, before,
        "A kept dialing B's advertised loopback address"
    );
    assert!(
        reaches(&a, &b_id).await,
        "routing must keep using the reverse link"
    );

    // The peer owns reconnect while the reverse half is up. Once it closes,
    // A resumes its configured outbound retries.
    drop(b);
    let resumed = within(
        Duration::from_secs(3),
        "outbound retry after reverse close",
        || async { attempts.load(Ordering::SeqCst) > after },
    )
    .await;
    sink_task.abort();
    resumed?;
    Ok(())
}

/// Unlinking or removing a host that has no address drops B's reverse half
/// too, and B refuses a new one while the link is gone.
#[tokio::test]
async fn undialable_host_unlink_and_removal() -> anyhow::Result<()> {
    let (a, b, c) = chain_behind_nat(Db::open_in_memory()?).await?;
    let (b_id, c_id) = (b.id(), c.id());

    call(&a, "cluster.unlink", json!({"host": c_id, "peer": b_id})).await?;
    for (h, other) in [(&a, &c_id), (&b, &c_id), (&c, &b_id)] {
        eventually("the link is down at both ends", || async {
            host_entry(h, other).await["reachable"] == json!(false)
        })
        .await?;
    }
    // It stays down: C no longer dials, and B refuses a reverse half.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!reaches(&b, &c_id).await);
    assert!(!reaches(&c, &b_id).await);

    // C relinks by dialing B, and B uses that connection again.
    call(&c, "cluster.link", json!({"address": b.url})).await?;
    for h in [&a, &b, &c] {
        eventually("relinked", || all_reachable(h, 3)).await?;
    }
    assert!(reaches(&b, &c_id).await);

    // Removal: C hears about it over its own dial and forgets the cluster.
    call(&a, "cluster.remove_host", json!({"host": c_id})).await?;
    eventually("C forgets the cluster", || async {
        call(&c, "cluster.get", Value::Null)
            .await
            .err()
            .is_some_and(|e| e.code == "not_found")
    })
    .await?;
    for h in [&a, &b] {
        eventually("C tombstoned", || gone(h, &c_id)).await?;
    }
    assert!(!reaches(&b, &c_id).await);
    Ok(())
}

/// A call a client sends to another host through its entry host carries the client's device
/// and account as its origin, with the entry host as `via_host` (the M2 -> Bakery path).
#[tokio::test]
async fn a_routed_call_keeps_its_device_and_names_the_entry_host() -> anyhow::Result<()> {
    let record = |_: &Ctx, reg: &mut Registry| {
        reg.method(
            "test.origin",
            MethodOpts::client("the call's origin"),
            |_req, _: paseo_core::Empty| async move {
                ApiResult::<Value>::Ok(json!(paseo_core::origin::current()))
            },
        );
    };
    let (a, b) = (
        host_with("alpha", record).await?,
        host_with("beta", record).await?,
    );
    create(&a).await?;
    join(&b, &a).await?;
    for h in [&a, &b] {
        eventually("both hosts reach each other", || all_reachable(h, 2)).await?;
    }
    paseo_core::client::set_identity(
        Some("0.20.0".into()),
        paseo_protocol::ClientInfo {
            name: Some("Mo's MacBook".into()),
            kind: Some("desktop".into()),
            platform: Some("macos".into()),
            ..Default::default()
        },
    );
    let (_, token) = a.ctx.auth.issue_client("phone").await?;
    let client = Client::connect(&a.url, &token).await?;
    let device = json!({"name": "Mo's MacBook", "kind": "desktop", "platform": "macos", "app_version": "0.20.0"});

    let here = client.call("test.origin", Value::Null, None).await?;
    assert_eq!(
        here,
        json!({"kind": "device", "device": device, "account_id": "owner"})
    );
    let b_id = b.id();
    let routed = client.call("test.origin", Value::Null, Some(b_id)).await?;
    assert_eq!(
        routed,
        json!({"kind": "device", "device": device, "via_host": a.id(), "account_id": "owner"})
    );
    client.close();
    Ok(())
}

async fn lan_receiver() -> anyhow::Result<(Host, String, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let dir = tempfile::tempdir()?;
    let mut config = Config::load(dir.path())?;
    config.host_name = Some("receiver".into());
    config.server.listen = addr.to_string().as_str().into();
    config
        .sections
        .insert("cluster".into(), toml::from_str("lan_port = 0")?);
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_cluster::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_cluster::start(&ctx).await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let receiver = Host {
        _dir: dir,
        ctx,
        url: format!("ws://{addr}/ws"),
    };
    let lan = receiver.ctx.config.home.join("lan");
    let pin = std::fs::read_to_string(lan.join("peer-address"))?;
    let port = std::fs::read_to_string(lan.join("peer-port"))?;
    let endpoint = format!(
        "lan://127.0.0.1:{port}/{}",
        pin.trim().trim_start_matches("lan://")
    );
    Ok((receiver, endpoint, port))
}

#[tokio::test]
async fn lan_link_reports_rtt_and_reroutes_across_an_outage() -> anyhow::Result<()> {
    let (receiver, endpoint, port) = lan_receiver().await?;
    let hub = host("hub").await?;
    let peer = host("peer").await?;
    create(&hub).await?;
    for member in [&receiver, &peer] {
        let code = invite(&hub).await?;
        call(
            member,
            "cluster.join",
            json!({"code":code, "self_address":"none"}),
        )
        .await?;
    }
    let id = receiver.id();
    eventually("hub route", || reaches(&peer, &id)).await?;
    // Pause forwarding to simulate a LAN outage without changing the saved pin or address.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let pin = endpoint.rsplit_once('/').unwrap().1;
    let address = format!("lan://{}/{pin}", listener.local_addr()?);
    peer.cluster()?
        .log
        .propose(ClusterCmd::AddLink {
            a: peer.id(),
            b: id.clone(),
            dial_address: Some(address),
        })
        .await?;
    let forward = || async {
        let (mut incoming, _) = listener.accept().await?;
        let mut outgoing = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await?;
        Ok::<_, std::io::Error>(tokio::spawn(async move {
            tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await
        }))
    };
    let direct =
        || async { host_entry(&peer, &id).await["hops"] == 1 && reaches(&peer, &id).await };
    let link = tokio::time::timeout(Duration::from_secs(10), forward()).await??;
    eventually("direct LAN route", direct).await?;
    eventually("LAN RTT shared with hub", || async {
        hub.cluster().is_ok_and(|cluster| {
            cluster
                .reports()
                .iter()
                .any(|r| r.host == peer.id() && r.rtt_ms.get(&id).is_some_and(|ms| *ms > 0))
        })
    })
    .await?;
    link.abort();
    eventually("fallback through hub", || async {
        host_entry(&peer, &id).await["hops"] == 2 && reaches(&peer, &id).await
    })
    .await?;
    let _restored = tokio::time::timeout(Duration::from_secs(10), forward()).await??;
    eventually("direct LAN route restored", direct).await
}

#[tokio::test]
async fn lan_pinned_peer_and_paired_phone_share_the_listener() -> anyhow::Result<()> {
    let (receiver, endpoint, port) = lan_receiver().await?;
    let lan = receiver.ctx.config.home.join("lan");
    let peer = host("peer").await?;
    create(&receiver).await?;
    join(&peer, &receiver).await?;
    eventually("link credentials replicated", || async {
        all_reachable(&receiver, 2).await
    })
    .await?;
    let wrong = format!("lan://127.0.0.1:{port}/{}", "0".repeat(64));
    assert!(
        call(&peer, "cluster.link", json!({"address":wrong}))
            .await
            .is_err()
    );
    call(&peer, "cluster.link", json!({"address":endpoint})).await?;
    eventually("LAN link", || async {
        host_entry(&peer, &receiver.id()).await["hops"] == 1
    })
    .await?;
    let name = "lan-iphone-test";
    let (_, token) = receiver.ctx.auth.issue_client(name).await?;
    let open = || {
        paseo_cluster::et::connect(
            &receiver.ctx.config.home,
            &endpoint,
            &token,
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
    };
    assert!(open().await.is_err());
    let devices =
        json!({"enabled":true,"devices":[{"name":name,"hash":paseo_core::auth::hash(&token)}]});
    std::fs::write(lan.join("devices.json"), devices.to_string())?;
    let phone = open().await?;
    assert_eq!(phone.welcome.host, receiver.id());
    std::fs::write(
        lan.join("devices.json"),
        r#"{"enabled":false,"devices":[]}"#,
    )?;
    tokio::time::timeout(Duration::from_secs(4), phone.closed()).await?;
    assert!(open().await.is_err());
    Ok(())
}

#[tokio::test]
async fn lan_only_peer_does_not_route_through_a_third_host() -> anyhow::Result<()> {
    let c = host("gamma").await?;
    let section = format!("[lan_peers]\n{} = 'lan://{}'", c.id(), "a".repeat(64));
    let a = host_section("alpha", &section).await?;
    let b = host("beta").await?;
    create(&a).await?;
    join(&b, &a).await?;
    join(&c, &b).await?;
    eventually(
        "only the unrestricted direction uses the intermediate host",
        || async {
            host_entry(&c, &a.id()).await["hops"] == 2
                && host_entry(&a, &c.id()).await["reachable"] == false
                && host_entry(&a, &b.id()).await["hops"] == 1
        },
    )
    .await
}

// ---------------------------------------------------------------- routed authority
// docs/rs-accounts.md, "Routed authority": the host that runs a call checks
// the grants the caller arrived with against its own copy of the account.

/// A host with `access.*` and two stand-ins classified as the real methods
/// are: `workspace.list` (workspace.read) and `agent.prompt`
/// (workspace.write), plus a `test.feed` topic (workspace.read) that stays
/// open until something closes it.
async fn accounts_host(name: &str) -> anyhow::Result<Host> {
    host_with(name, |_, reg| {
        paseo_core::access::register(reg);
        reg.method(
            "workspace.list",
            MethodOpts::agent("stand-in").permission(Permission::WorkspaceRead),
            |_, _: paseo_core::Empty| async move { Ok(json!([])) },
        );
        reg.method(
            "agent.prompt",
            MethodOpts::agent("stand-in").permission(Permission::WorkspaceWrite),
            |_, _: paseo_core::Empty| async move { Ok(json!({"accepted": true})) },
        );
        reg.topic::<paseo_core::Empty, _, _>(
            "test.feed",
            MethodOpts::agent("stand-in").permission(Permission::WorkspaceRead),
            |_| async move {
                Ok(paseo_core::Subscription {
                    snapshot: Some(json!([])),
                    seq: 0,
                    binary: false,
                    watch: None,
                    events: futures::stream::pending().boxed(),
                })
            },
        );
    })
    .await
}

/// A and B in one cluster, each reaching the other.
async fn accounts_pair() -> anyhow::Result<(Host, Host)> {
    let (a, b) = (accounts_host("alpha").await?, accounts_host("beta").await?);
    create(&a).await?;
    join(&b, &a).await?;
    for h in [&a, &b] {
        eventually("both hosts reach each other", || all_reachable(h, 2)).await?;
        accounts_ready(h).await?;
    }
    Ok((a, b))
}

/// Wait until `h` has heard every member report that it replicates accounts.
async fn accounts_ready(h: &Host) -> anyhow::Result<()> {
    let c = h.cluster()?;
    eventually("every member reports cluster_accounts", || async {
        c.members_without_accounts().is_empty()
    })
    .await
}

fn viewer_set() -> paseo_core::PermissionSet {
    paseo_core::PermissionSet::of(&[Permission::DaemonRead, Permission::WorkspaceRead])
}

fn operator_set() -> paseo_core::PermissionSet {
    viewer_set().union(paseo_core::PermissionSet::of(&[Permission::WorkspaceWrite]))
}

/// `account` holds `grants` on `h`.
async fn holds(h: &Host, account: &str, grants: Option<paseo_core::PermissionSet>) -> bool {
    h.ctx.auth.account_permissions(account).await.ok() == Some(grants)
}

fn code(r: &ApiResult<Value>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => e.code.clone(),
    }
}

/// A client caller of `account` that arrived carrying `grants`.
fn device(account: &str, grants: Option<paseo_core::PermissionSet>) -> Caller {
    Caller::Client {
        name: "device".into(),
        account_id: account.into(),
        grants,
    }
}

#[tokio::test]
async fn a_viewer_reads_on_another_host_but_cannot_prompt_there() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let viewer = a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    eventually("the account replicates to B", || {
        holds(&b, &viewer, Some(viewer_set()))
    })
    .await?;
    let (_, token) = a.ctx.auth.issue_client_for("viewer-phone", &viewer).await?;
    let phone = Client::connect(&a.url, &token).await?;
    let on_b = Some(b.id());
    phone
        .call("workspace.list", json!({}), on_b.clone())
        .await?;
    let denied = phone.call("agent.prompt", json!({}), on_b.clone()).await;
    assert_eq!(code(&denied), "forbidden", "{denied:?}");
    assert!(
        denied
            .err()
            .and_then(|e| e.data)
            .is_some_and(|d| d["permission"] == "workspace.write"),
        "the denial names the missing permission"
    );
    // B's own copy decides: a viewer is a viewer there too.
    eventually("the token replicates to B", || async {
        Client::connect(&b.url, &token).await.is_ok()
    })
    .await?;
    let direct = Client::connect(&b.url, &token).await?;
    direct.call("workspace.list", json!({}), None).await?;
    assert_eq!(
        code(&direct.call("agent.prompt", json!({}), None).await),
        "forbidden"
    );
    phone.close();
    direct.close();
    Ok(())
}

#[tokio::test]
async fn forged_grants_are_narrowed_to_the_targets_account() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let viewer = a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    eventually("the account replicates to B", || {
        holds(&b, &viewer, Some(viewer_set()))
    })
    .await?;
    let forged = device(&viewer, Some(paseo_core::PermissionSet::ALL));
    let b_id = b.id();
    assert_eq!(
        code(
            &a.ctx
                .call(&forged, Some(&b_id), "agent.prompt", json!({}))
                .await
        ),
        "forbidden",
        "grants wider than the account on B are narrowed there"
    );
    a.ctx
        .call(&forged, Some(&b_id), "workspace.list", json!({}))
        .await?;
    // An account B does not know grants nothing, whatever arrives with it.
    let stranger = device("acc_unknown", Some(paseo_core::PermissionSet::ALL));
    assert_eq!(
        code(
            &a.ctx
                .call(&stranger, Some(&b_id), "workspace.list", json!({}))
                .await
        ),
        "forbidden"
    );
    Ok(())
}

#[tokio::test]
async fn a_downgrade_elsewhere_applies_on_the_target_and_closes_subscriptions() -> anyhow::Result<()>
{
    let (a, b, c) = (
        accounts_host("alpha").await?,
        accounts_host("beta").await?,
        accounts_host("gamma").await?,
    );
    // A - B - C: A has no link to C, so C's change reaches A only through B.
    create(&a).await?;
    join(&b, &a).await?;
    join(&c, &b).await?;
    for h in [&a, &b, &c] {
        eventually("every host reaches the others", || all_reachable(h, 3)).await?;
        accounts_ready(h).await?;
    }
    let operator = a
        .ctx
        .auth
        .create_account("Operator", operator_set())
        .await?;
    for h in [&b, &c] {
        eventually("the account replicates", || {
            holds(h, &operator, Some(operator_set()))
        })
        .await?;
    }
    // A session that verified while the account was an operator.
    let stale = device(&operator, Some(operator_set()));
    let b_id = b.id();
    a.ctx
        .call(&stale, Some(&b_id), "agent.prompt", json!({}))
        .await?;
    let mut feed = a
        .ctx
        .subscribe(&stale, Some(&b_id), "test.feed", json!({}), None)
        .await?;
    let downgrade = call(
        &c,
        "access.account.update",
        json!({"accountId": operator, "permissions": ["daemon.read", "workspace.read"]}),
    )
    .await?;
    assert_eq!(
        downgrade["account"]["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    eventually("B holds the downgrade", || {
        holds(&b, &operator, Some(viewer_set()))
    })
    .await?;
    assert_eq!(
        code(
            &a.ctx
                .call(&stale, Some(&b_id), "agent.prompt", json!({}))
                .await
        ),
        "forbidden",
        "B checks its own copy, whatever the session still carries"
    );
    let closed = tokio::time::timeout(Duration::from_secs(10), feed.events.next()).await?;
    assert!(
        matches!(closed, Some(SubEvent::Closed(_)) | None),
        "the forwarded subscription closes: {:?}",
        closed.map(|e| matches!(e, SubEvent::Closed(_)))
    );
    // Reopened, it runs under the new grants, which still read.
    a.ctx
        .subscribe(&stale, Some(&b_id), "test.feed", json!({}), None)
        .await?;
    Ok(())
}

#[tokio::test]
async fn an_agent_acts_within_the_account_that_started_it() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let operator = a
        .ctx
        .auth
        .create_account("Operator", operator_set())
        .await?;
    eventually("the account replicates to B", || {
        holds(&b, &operator, Some(operator_set()))
    })
    .await?;
    let (_, token) = a
        .ctx
        .auth
        .issue_agent_for("agent:x", "agt_x", "wks_a", Some(&operator))
        .await?;
    let agent = a
        .ctx
        .auth
        .verify(&token)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the agent token verifies"))?;
    let b_id = b.id();
    a.ctx
        .call(&agent, Some(&b_id), "agent.prompt", json!({}))
        .await?;
    call(
        &a,
        "access.account.update",
        json!({"accountId": operator, "permissions": ["daemon.read", "workspace.read"]}),
    )
    .await?;
    eventually("B denies the agent once it has the downgrade", || async {
        code(
            &a.ctx
                .call(&agent, Some(&b_id), "agent.prompt", json!({}))
                .await,
        ) == "forbidden"
    })
    .await?;
    a.ctx
        .call(&agent, Some(&b_id), "workspace.list", json!({}))
        .await?;
    Ok(())
}

#[tokio::test]
async fn revoking_an_account_cuts_its_sessions_on_other_hosts() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let viewer = a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    let (_, token) = a.ctx.auth.issue_client_for("viewer-phone", &viewer).await?;
    eventually("the account and token replicate to B", || async {
        holds(&b, &viewer, Some(viewer_set())).await
            && Client::connect(&b.url, &token).await.is_ok()
    })
    .await?;
    let on_b = Client::connect(&b.url, &token).await?;
    on_b.call("workspace.list", json!({}), None).await?;
    let b_id = b.id();
    let mut forwarded = a
        .ctx
        .subscribe(
            &device(&viewer, Some(viewer_set())),
            Some(&b_id),
            "test.feed",
            json!({}),
            None,
        )
        .await?;
    call(&a, "access.account.revoke", json!({"accountId": viewer})).await?;
    tokio::time::timeout(Duration::from_secs(10), on_b.closed()).await?;
    let closed = tokio::time::timeout(Duration::from_secs(10), forwarded.events.next()).await?;
    assert!(matches!(closed, Some(SubEvent::Closed(_)) | None));
    assert!(Client::connect(&b.url, &token).await.is_err());
    assert_eq!(
        code(
            &a.ctx
                .call(
                    &device(&viewer, Some(viewer_set())),
                    Some(&b_id),
                    "workspace.list",
                    json!({})
                )
                .await
        ),
        "forbidden"
    );
    Ok(())
}

#[tokio::test]
async fn callers_without_grants_are_the_owner_only_while_no_other_account_exists()
-> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let b_id = b.id();
    // What an older build forwards: no grants, the Phase 1 owner default.
    let older: Caller = serde_json::from_value(json!({"kind": "client", "name": "old-phone"}))?;
    assert_eq!(older.grants(), None);
    let older_agent: Caller = serde_json::from_value(json!({
        "kind": "agent", "name": "agent:o", "agent_id": "agt_o",
        "workspace_id": "wks_o", "host": a.id(),
    }))?;
    a.ctx
        .call(&older, Some(&b_id), "agent.prompt", json!({}))
        .await?;
    a.ctx
        .call(&older_agent, Some(&b_id), "agent.prompt", json!({}))
        .await?;
    let viewer = a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    eventually("the account replicates to B", || {
        holds(&b, &viewer, Some(viewer_set()))
    })
    .await?;
    for caller in [&older, &older_agent] {
        let refused = a
            .ctx
            .call(caller, Some(&b_id), "workspace.list", json!({}))
            .await;
        assert_eq!(code(&refused), "forbidden", "{refused:?}");
        assert!(
            refused.err().is_some_and(|e| e.message.contains("update")),
            "the refusal says to update"
        );
    }
    Ok(())
}

#[tokio::test]
async fn accounts_wait_for_every_member_to_understand_them() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    // A member that never reported the capability: an older build.
    a.cluster()?
        .log
        .propose(ClusterCmd::AddMember {
            host_id: "hst_00000000000000aa".into(),
            name: "old".into(),
            address: None,
        })
        .await?;
    eventually("B sees the older member", || async {
        b.cluster()
            .is_ok_and(|c| c.members_without_accounts() == vec!["old".to_string()])
    })
    .await?;
    for h in [&a, &b] {
        let refused = h.ctx.auth.create_account("Viewer", viewer_set()).await;
        let why = refused.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(why.contains("old"), "names the member to update: {why}");
    }
    a.cluster()?
        .log
        .propose(ClusterCmd::RemoveMember {
            host_id: "hst_00000000000000aa".into(),
        })
        .await?;
    eventually("the older member is gone", || async {
        a.cluster()
            .is_ok_and(|c| c.members_without_accounts().is_empty())
    })
    .await?;
    a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    // With accounts in the record, an older joiner is refused before its
    // invite is spent.
    let secret = secret_of(&invite(&a).await?);
    let mut joiner = json!({
        "secret": secret, "host_id": "hst_00000000000000bb", "name": "older",
        "version": BUILD_VERSION,
    });
    eventually("the account is in the record", || async {
        a.cluster()
            .is_ok_and(|c| !c.log.state().accounts().is_empty())
    })
    .await?;
    let (status, body) = post_accept(&a, joiner.clone()).await?;
    assert_eq!(status, 409, "{body}");
    joiner["capabilities"] = json!(["cluster_accounts"]);
    let (status, body) = post_accept(&a, joiner).await?;
    assert_eq!(status, 200, "{body}");
    Ok(())
}

/// `h`'s cluster record holds a live token named `name`.
fn record_has_token(h: &Host, name: &str) -> bool {
    h.cluster().is_ok_and(|c| {
        c.log
            .state()
            .tokens()
            .values()
            .any(|t| t.name == name && t.revoked_at.is_none())
    })
}

const OLDER: &str = "hst_00000000000000aa";

/// A member that never reports `cluster_accounts`: an older build, which
/// takes any client token for full access.
async fn add_older_member(h: &Host) -> anyhow::Result<()> {
    h.cluster()?
        .log
        .propose(ClusterCmd::AddMember {
            host_id: OLDER.into(),
            name: "old".into(),
            address: None,
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_host_with_accounts_cannot_join_past_an_older_member() -> anyhow::Result<()> {
    let a = accounts_host("alpha").await?;
    create(&a).await?;
    add_older_member(&a).await?;
    // Standalone, nothing stops it adding accounts.
    let j = accounts_host("joiner").await?;
    let viewer = j.ctx.auth.create_account("Viewer", viewer_set()).await?;
    j.ctx.auth.issue_client_for("viewer-phone", &viewer).await?;
    let refused = join_with(&j, &invite(&a).await?).await;
    assert_eq!(code(&refused), "conflict", "{refused:?}");
    assert!(
        refused.err().is_some_and(|e| e.message.contains("old")),
        "the refusal names the member to update"
    );
    assert!(j.cluster()?.log.state().cluster().is_none());
    assert!(!record_has_token(&a, "viewer-phone"));
    Ok(())
}

#[tokio::test]
async fn non_owner_tokens_never_reach_an_older_member() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let viewer = a.ctx.auth.create_account("Viewer", viewer_set()).await?;
    a.ctx.auth.issue_client_for("viewer-phone", &viewer).await?;
    eventually("the viewer's token is in the record", || async {
        record_has_token(&a, "viewer-phone")
    })
    .await?;
    // An older member that got in anyway: admitted on A while the account
    // was still on its way there.
    add_older_member(&a).await?;
    eventually("B sees the older member", || async {
        b.cluster()
            .is_ok_and(|c| c.members_without_accounts() == vec!["old".to_string()])
    })
    .await?;
    // What it receives from a member: no accounts, no live non-owner token.
    let back = a
        .ctx
        .call_local(
            Caller::Peer { host: OLDER.into() },
            "cluster.sync",
            json!({"entries": [], "full": true}),
            None,
            None,
        )
        .await?;
    let entries: Vec<Entry> = serde_json::from_value(back["entries"].clone())?;
    let leaked: Vec<&Entry> = entries
        .iter()
        .filter(|e| match &e.value {
            paseo_cluster::state::EntryValue::Account(_) => true,
            paseo_cluster::state::EntryValue::Token { account_id, .. } => {
                !e.removed && account_id.as_deref().is_some_and(|a| a != "owner")
            }
            _ => false,
        })
        .collect();
    assert!(leaked.is_empty(), "the older member got {leaked:?}");
    assert!(
        entries.iter().any(|e| e.key.starts_with("token/")),
        "owner tokens still reach it"
    );
    // A viewer token issued now stays out of the record; an owner token does not.
    a.ctx
        .auth
        .issue_client_for("viewer-tablet", &viewer)
        .await?;
    a.ctx.auth.issue_client("owner-cli").await?;
    a.cluster()?.sync_tokens().await?;
    assert!(record_has_token(&a, "owner-cli"));
    assert!(!record_has_token(&a, "viewer-tablet"));
    // Once the older member is gone, the withheld token replicates.
    a.cluster()?
        .log
        .propose(ClusterCmd::RemoveMember {
            host_id: OLDER.into(),
        })
        .await?;
    eventually("the withheld token reaches B's record", || async {
        record_has_token(&b, "viewer-tablet")
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_downgrade_beats_an_earlier_grant_stamped_in_the_future() -> anyhow::Result<()> {
    let (a, b) = accounts_pair().await?;
    let operator = a
        .ctx
        .auth
        .create_account("Operator", operator_set())
        .await?;
    eventually("the account replicates to B", || {
        holds(&b, &operator, Some(operator_set()))
    })
    .await?;
    // B's clock runs a day ahead when it writes the account (a relabel).
    let b_log = &b.cluster()?.log;
    let state = b_log.state();
    let mut rec = state
        .accounts()
        .get(&operator)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("B's record has the account"))?;
    rec.label = "Ops".into();
    let day = 24 * 60 * 60 * 1000;
    let skewed = ClusterCmd::PutAccount(rec)
        .into_entry(&state, paseo_core::ids::now_ms() + day, &b.id())
        .map_err(anyhow::Error::msg)?;
    b_log.merge_remote(vec![skewed], None).await?;
    eventually("A has B's write", || async {
        a.cluster().is_ok_and(|c| {
            c.log
                .state()
                .accounts()
                .get(&operator)
                .is_some_and(|r| r.label == "Ops")
        })
    })
    .await?;
    // A later downgrade on A, with a correct clock.
    call(
        &a,
        "access.account.update",
        json!({"accountId": operator, "permissions": ["daemon.read", "workspace.read"]}),
    )
    .await?;
    for h in [&a, &b] {
        eventually("every host holds the downgrade", || {
            holds(h, &operator, Some(viewer_set()))
        })
        .await?;
        eventually("every record holds the downgrade", || async {
            h.cluster().is_ok_and(|c| {
                c.log
                    .state()
                    .accounts()
                    .get(&operator)
                    .is_some_and(|r| r.permissions == viewer_set())
            })
        })
        .await?;
    }
    Ok(())
}
