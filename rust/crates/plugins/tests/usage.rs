//! The usage engine with an in-process source, and `usage.list` / `plugin.*` over a real
//! WebSocket connection with the fake external plugin.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paseo_core::client::{Client, ClientEvent};
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiResult, Ctx, Done, Empty, MethodOpts};
use paseo_plugin::usage::{
    AvailableReport, Refresh, UsageAccount, UsageReport, UsageScope, UsageSourceMeta,
};
use paseo_plugin::{ProviderPluginSource, UsageSource};
use paseo_plugins::usage::{ListOptions, StaticSources, Timing, UsageEngine};
use serde_json::{Value, json};

/// Accounts and reports scripted per test; counts fetches per key.
struct TestSource {
    id: &'static str,
    /// (key, harness) per scope kind; "global" or the session provider.
    accounts: Mutex<BTreeMap<String, Vec<&'static str>>>,
    delay: Duration,
    fail: Mutex<bool>,
    fetches: AtomicUsize,
    refresh: Refresh,
}

impl TestSource {
    fn new(id: &'static str, delay: Duration, global: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            id,
            accounts: Mutex::new([("global".to_string(), global)].into_iter().collect()),
            delay,
            fail: Mutex::new(false),
            fetches: AtomicUsize::new(0),
            refresh: Refresh::Automatic,
        })
    }

    fn manual(id: &'static str, global: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            refresh: Refresh::Manual,
            ..Arc::into_inner(Self::new(id, Duration::ZERO, global)).expect("sole owner")
        })
    }
}

#[async_trait::async_trait]
impl UsageSource for TestSource {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: self.id.into(),
            label: self.id.to_uppercase(),
            icon: None,
            provider: None,
            providers: vec!["claude".into()],
            refresh: self.refresh,
        }
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        let kind = match &scope.kind {
            paseo_plugin::usage::ScopeKind::Global => "global".to_string(),
            paseo_plugin::usage::ScopeKind::Session { provider, .. } => provider.clone(),
        };
        let keys = self
            .accounts
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .get(&kind)
            .cloned()
            .unwrap_or_default();
        Ok(keys
            .into_iter()
            .map(|k| UsageAccount {
                key: k.split('@').next().unwrap_or(k).into(),
                label: None,
                harness: None,
                provider: None,
                input: json!({ "login": k, "scope": kind }),
            })
            .collect())
    }

    async fn fetch(&self, _scope: &UsageScope, input: &Value) -> UsageReport {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        if self.fail.lock().map(|f| *f).unwrap_or(true) {
            return UsageReport::Error {
                error: "boom".into(),
            };
        }
        UsageReport::Available(AvailableReport {
            plan_label: input["login"].as_str().map(String::from),
            ..Default::default()
        })
    }
}

fn ctx() -> anyhow::Result<Ctx> {
    let dir = tempfile::tempdir()?;
    let config = Config::load(dir.path())?;
    // The engine only needs the ctx to call other methods; keep the home alive for the test.
    std::mem::forget(dir);
    Ctx::with_db(config, Db::open_in_memory()?)
}

fn engine(sources: Vec<Arc<TestSource>>, timing: Timing) -> Arc<UsageEngine> {
    let sources = sources
        .into_iter()
        .map(|s| s as Arc<dyn UsageSource>)
        .collect();
    UsageEngine::new(
        Arc::new(StaticSources(sources)),
        "/home/test".into(),
        BTreeMap::new(),
        timing,
    )
}

fn plan(e: &paseo_plugins::ReportEntry) -> Option<&str> {
    match &e.report {
        UsageReport::Available(r) => r.plan_label.as_deref(),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn a_manual_source_fetches_only_when_forced_and_keeps_its_report() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TestSource::manual("agy", vec!["a"]);
    let e = engine(vec![src.clone()], Timing::default());

    let first = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].report, UsageReport::NotFetched);
    assert_eq!(first[0].refresh, Refresh::Manual);
    assert_eq!(
        src.fetches.load(Ordering::SeqCst),
        0,
        "a list never fetches"
    );

    let forced = e
        .list(
            &ctx,
            ListOptions {
                force: true,
                ids: Some(vec!["agy:a".into()]),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(plan(&forced[0]), Some("a"));
    assert_eq!(src.fetches.load(Ordering::SeqCst), 1);

    // Well past the TTL, a list still answers with the refreshed report and does not fetch.
    tokio::time::advance(Duration::from_secs(3600)).await;
    let later = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(plan(&later[0]), Some("a"));
    assert_eq!(src.fetches.load(Ordering::SeqCst), 1);

    // A failed refresh is not retried by later lists.
    *src.fail.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = true;
    e.list(
        &ctx,
        ListOptions {
            force: true,
            ..Default::default()
        },
    )
    .await?;
    tokio::time::advance(Duration::from_secs(60)).await;
    let after = e.list(&ctx, ListOptions::default()).await?;
    assert!(matches!(after[0].report, UsageReport::Error { .. }));
    assert_eq!(src.fetches.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn caches_until_ttl_force_refetches_and_keeps_last_successful() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TestSource::new("one", Duration::ZERO, vec!["a"]);
    let e = engine(vec![src.clone()], Timing::default());

    let first = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, "one:a");
    assert_eq!(first[0].source_label, "ONE");
    assert!(first[0].successful_at.is_some());
    assert_eq!(src.fetches.load(Ordering::SeqCst), 1);

    // Cached within the TTL.
    tokio::time::advance(Duration::from_secs(299)).await;
    let again = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(again, first);
    assert_eq!(src.fetches.load(Ordering::SeqCst), 1);

    // `force` skips the cache.
    e.list(
        &ctx,
        ListOptions {
            force: true,
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(src.fetches.load(Ordering::SeqCst), 2);

    // Past the TTL it fetches again; a failure keeps the last good report.
    *src.fail.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = true;
    tokio::time::advance(Duration::from_secs(301)).await;
    let failed = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(src.fetches.load(Ordering::SeqCst), 3);
    assert!(matches!(failed[0].report, UsageReport::Error { .. }));
    assert_eq!(failed[0].login_errors.len(), 1);
    assert_eq!(failed[0].login_errors[0].harness, "ONE");
    let last = failed[0].last_successful.as_ref().map(|l| &l.report);
    assert!(matches!(last, Some(UsageReport::Available(_))));

    // An error is retried after 30 s, not 5 min.
    tokio::time::advance(Duration::from_secs(29)).await;
    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(src.fetches.load(Ordering::SeqCst), 3);
    tokio::time::advance(Duration::from_secs(2)).await;
    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(src.fetches.load(Ordering::SeqCst), 4);

    // `ids` uses what was discovered; unknown ids are skipped.
    let only = e
        .list(
            &ctx,
            ListOptions {
                ids: Some(vec!["one:a".into(), "one:zz".into()]),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(only.len(), 1);
    // `observe` writes the cache and streams.
    let (_, _, mut rx) = e.subscribe();
    let observed = e.observe(
        "one",
        "a",
        UsageReport::Available(AvailableReport::default()),
    );
    assert!(observed.is_some());
    assert_eq!(rx.recv().await?.1.id, "one:a");
    assert!(
        e.observe(
            "one",
            "nobody",
            UsageReport::Available(AvailableReport::default())
        )
        .is_none()
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn concurrent_lists_share_one_fetch_and_accounts_dedupe() -> anyhow::Result<()> {
    let ctx = ctx()?;
    // The same key twice in one scope is one report with one login.
    let src = TestSource::new("one", Duration::from_secs(1), vec!["a", "a", "b"]);
    let e = engine(vec![src.clone()], Timing::default());
    let (a, b) = tokio::join!(
        e.list(&ctx, ListOptions::default()),
        e.list(
            &ctx,
            ListOptions {
                force: true,
                ..Default::default()
            }
        )
    );
    let (a, b) = (a?, b?);
    assert_eq!(
        a.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["one:a", "one:b"]
    );
    assert_eq!(a, b);
    // Two lists, two accounts: two fetches, the forced list joined the running ones.
    assert_eq!(src.fetches.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn sources_stream_independently() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let fast = TestSource::new("fast", Duration::from_millis(10), vec!["a"]);
    let slow = TestSource::new("slow", Duration::from_millis(800), vec!["a"]);
    let e = engine(vec![slow, fast], Timing::default());
    let (_, snapshot, mut rx) = e.subscribe();
    assert!(snapshot.is_empty());
    let list = tokio::spawn({
        let (e, ctx) = (e.clone(), ctx.clone());
        async move { e.list(&ctx, ListOptions::default()).await }
    });
    let (_, first) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await??;
    assert_eq!(
        first.id, "fast:a",
        "the fast source streams before the slow one finishes"
    );
    assert!(!list.is_finished());
    let (_, second) = rx.recv().await?;
    assert_eq!(second.id, "slow:a");
    let all = list.await??;
    // The final answer keeps source order.
    assert_eq!(
        all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["slow:a", "fast:a"]
    );
    let (_, snapshot, _) = e.subscribe();
    assert_eq!(snapshot.len(), 2);
    Ok(())
}

#[tokio::test]
async fn session_scope_merges_logins_and_falls_back() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let mut reg = ctx.new_registry();
    reg.method(
        "agent.get",
        MethodOpts::internal("test"),
        |_req, p: paseo_core::Empty| async move {
            let _ = p;
            ApiResult::Ok(json!({"id": "ag1", "provider": "claude", "model": "opus"}))
        },
    );
    ctx.install_registry(reg);

    let src = TestSource::new("one", Duration::ZERO, vec!["a"]);
    src.accounts
        .lock()
        .map_err(|_| anyhow::anyhow!("poisoned"))?
        .insert("claude".into(), vec!["a@session", "c"]);
    let e = engine(vec![src.clone()], Timing::default());

    let agent = e
        .list(
            &ctx,
            ListOptions {
                agent_id: Some("ag1".into()),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        agent.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["one:a", "one:c"]
    );
    assert_eq!(plan(&agent[0]), Some("a@session"));
    assert!(
        e.list(
            &ctx,
            ListOptions {
                agent_id: Some("ag1".into()),
                ids: Some(vec![]),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    // A full list covers the host scope and the agent's: `one:a` has two logins now, global
    // first, so the global login answers.
    let all = e
        .list(
            &ctx,
            ListOptions {
                force: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["one:a", "one:c"]
    );
    assert_eq!(plan(&all[0]), Some("a"));
    Ok(())
}

// --- over the wire ---------------------------------------------------------------------------

const FAKE: &str = env!("CARGO_BIN_EXE_paseo-fake-plugin");

/// How often the agent runtime was told to read the plugin settings again.
#[derive(Default)]
struct Reloads(AtomicUsize);

fn reloads(ctx: &Ctx) -> usize {
    ctx.services
        .get::<Reloads>()
        .map_or(0, |r| r.0.load(Ordering::SeqCst))
}

async fn daemon(config_toml: &str) -> anyhow::Result<(Ctx, Client, tempfile::TempDir)> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("config.toml"), config_toml)?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_plugins::init_with(
        &ctx,
        &mut reg,
        Vec::new(),
        paseo_plugins::external::Timeouts::default(),
    )?;
    // The agent runtime's side: read the settings again through the source.
    ctx.services.put(Arc::new(Reloads::default()));
    reg.method(
        paseo_core::agent_api::PROVIDER_PLUGINS_RELOAD,
        MethodOpts::internal("test double"),
        |req, _: Empty| async move {
            if let Some(source) = req.ctx.services.get::<dyn ProviderPluginSource>() {
                source
                    .enabled()
                    .await
                    .map_err(paseo_core::ApiError::bad_request)?;
            }
            if let Some(r) = req.ctx.services.get::<Reloads>() {
                r.0.fetch_add(1, Ordering::SeqCst);
            }
            ApiResult::Ok(Done::ok())
        },
    );
    ctx.install_registry(reg);
    paseo_plugins::start(&ctx).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let (_, token) = ctx.auth.issue_client("test").await?;
    let client = Client::connect(&url, &token).await?;
    Ok((ctx, client, dir))
}

#[tokio::test]
async fn usage_list_streams_reports_from_an_external_plugin() -> anyhow::Result<()> {
    let toml = format!(
        "[plugins.fake]\ncommand = {:?}\nenv = {{ FAKE_ACCOUNTS = \"a,b\" }}\n",
        FAKE
    );
    let (ctx, client, dir) = daemon(&toml).await?;

    let list = client.call("plugin.list", json!({}), None).await?;
    assert_eq!(list["plugins"][0]["id"], "fake");
    assert_eq!(list["plugins"][0]["status"], "stopped");

    assert!(
        client.welcome.capabilities.iter().any(|c| c == "usage"),
        "{:?}",
        client.welcome.capabilities
    );
    let mut sub = client
        .subscribe("usage.report", json!({}), None, None)
        .await?;
    assert_eq!(sub.first.snapshot, Some(json!([])));
    let (etx, mut erx) = tokio::sync::mpsc::unbounded_channel();
    let res = client
        .call_with_events("usage.list", json!({}), None, etx)
        .await?;
    let reports = res["reports"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        reports
            .iter()
            .map(|r| r["id"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["fake-usage:a", "fake-usage:b"]
    );
    assert_eq!(reports[0]["report"]["status"], "available");
    assert_eq!(reports[0]["report"]["plan_label"], "plan a");
    assert_eq!(reports[0]["account"]["label"], "Account a");
    assert!(
        reports[0]["successful_at"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );
    // One call event per report, all before the reply.
    let mut events = Vec::new();
    while let Ok(ev) = erx.try_recv() {
        assert_eq!(ev.event, "usage.report");
        events.push(ev.data);
    }
    events.sort_by_key(|d| d["id"].as_str().unwrap_or_default().to_string());
    assert_eq!(events, reports);
    // The topic sees the same reports.
    let mut streamed = Vec::new();
    while streamed.len() < 2 {
        let ev = tokio::time::timeout(Duration::from_secs(5), sub.events.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("subscription ended"))?;
        if let ClientEvent::Msg(m) = ev
            && let Some(d) = m.delta
        {
            assert_eq!(d["op"], "upsert");
            streamed.push(d["item"]["id"].as_str().unwrap_or_default().to_string());
        }
    }
    streamed.sort();
    assert_eq!(streamed, ["fake-usage:a", "fake-usage:b"]);
    // A plain call ignores the event frames and still gets its reply.
    let res = client.call("usage.list", json!({}), None).await?;
    assert_eq!(res["reports"].as_array().map(Vec::len), Some(2));

    let list = client.call("plugin.list", json!({}), None).await?;
    let p = &list["plugins"][0];
    assert_eq!(p["status"], "ok");
    assert_eq!(p["name"], "Fake plugin");
    assert_eq!(p["contributes"]["usage_sources"], json!(["fake-usage"]));
    let logs = client
        .call("plugin.logs", json!({"id": "fake"}), None)
        .await?;
    let lines = logs["lines"].as_array().cloned().unwrap_or_default();
    assert!(lines.iter().any(|l| {
        l.as_str()
            .is_some_and(|l| l.contains("fake plugin started"))
    }));

    // Disable: no reports, the process stops, the choice survives in the db,
    // and the agent runtime reads the settings again.
    client
        .call("plugin.disable", json!({"id": "fake"}), None)
        .await?;
    assert_eq!(reloads(&ctx), 1);
    let res = client
        .call("usage.list", json!({"force": true}), None)
        .await?;
    assert_eq!(res["reports"], json!([]));
    let list = client.call("plugin.list", json!({}), None).await?;
    assert_eq!(list["plugins"][0]["enabled"], false);
    assert!(
        ctx.db
            .kv_get("plugins.enabled")
            .await?
            .is_some_and(|v| v.contains("false"))
    );
    client
        .call("plugin.enable", json!({"id": "fake"}), None)
        .await?;
    assert_eq!(reloads(&ctx), 2);
    assert!(
        client
            .call("plugin.enable", json!({"id": "nope"}), None)
            .await
            .is_err()
    );

    // Reload picks up a config change.
    std::fs::write(
        dir.path().join("config.toml"),
        format!("[plugins.fake]\ncommand = {FAKE:?}\nenv = {{ FAKE_ACCOUNTS = \"c\" }}\n"),
    )?;
    client.call("plugin.reload", json!({}), None).await?;
    assert_eq!(reloads(&ctx), 3);
    let res = client.call("usage.list", json!({}), None).await?;
    assert_eq!(res["reports"][0]["id"], "fake-usage:c");

    assert!(
        client
            .call("usage.list", json!({"agent_id": "x", "ids": []}), None)
            .await
            .is_err()
    );
    ctx.cancel.cancel();
    Ok(())
}

/// A profile's usage is the reports of its provider's session scope, one list per target.
#[tokio::test]
async fn profile_targets_get_their_providers_session_reports() -> anyhow::Result<()> {
    let _ctx = ctx()?;
    let source = TestSource::new("claude-usage", Duration::ZERO, vec![]);
    source
        .accounts
        .lock()
        .unwrap()
        .insert("claude".into(), vec!["work@example"]);
    let eng = engine(vec![source.clone()], Timing::default());
    let targets = [
        paseo_plugin::usage::ProfileTarget {
            provider: "claude".into(),
            model: Some("opus".into()),
        },
        paseo_plugin::usage::ProfileTarget {
            provider: "codex".into(),
            model: None,
        },
    ];
    let reports = eng.reports_for_targets(&targets).await;
    assert_eq!(reports.len(), 2, "one list per target, in target order");
    assert_eq!(
        reports[0].len(),
        1,
        "claude's login is listed for the claude target"
    );
    assert_eq!(
        reports[0][0].report,
        UsageReport::Available(AvailableReport {
            plan_label: Some("work@example".into()),
            ..Default::default()
        })
    );
    assert!(reports[1].is_empty(), "codex has no login here");
    Ok(())
}
