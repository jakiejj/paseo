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
            locator_env_keys: Vec::new(),
            refresh: self.refresh,
            cache_ttl_ms: None,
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
                retry_at: None,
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

/// One account whose next report the test sets; counts fetches.
struct TimedSource {
    id: &'static str,
    cache_ttl_ms: Option<u64>,
    next: Mutex<UsageReport>,
    delay: Mutex<Duration>,
    fetches: AtomicUsize,
}

impl TimedSource {
    fn new(id: &'static str, cache_ttl_ms: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            id,
            cache_ttl_ms,
            next: Mutex::new(reading(20.0)),
            delay: Mutex::new(Duration::ZERO),
            fetches: AtomicUsize::new(0),
        })
    }

    fn answer(&self, report: UsageReport) {
        *self.next.lock().expect("next") = report;
    }

    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl UsageSource for TimedSource {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: self.id.into(),
            label: self.id.into(),
            icon: None,
            provider: None,
            providers: vec![],
            refresh: Refresh::Automatic,
            locator_env_keys: Vec::new(),
            cache_ttl_ms: self.cache_ttl_ms,
        }
    }

    async fn discover(&self, _scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        Ok(vec![UsageAccount {
            key: "acct".into(),
            label: None,
            harness: None,
            provider: None,
            input: json!({}),
        }])
    }

    async fn fetch(&self, _scope: &UsageScope, _input: &Value) -> UsageReport {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let delay = *self.delay.lock().expect("delay");
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.next.lock().expect("next").clone()
    }
}

fn reading(used_pct: f64) -> UsageReport {
    UsageReport::Available(AvailableReport {
        windows: vec![paseo_plugin::usage::window_from_used_pct(
            "five_hour",
            "Session",
            Some(used_pct),
            None,
        )],
        ..Default::default()
    })
}

fn used_pct(report: &UsageReport) -> Option<f64> {
    match report {
        UsageReport::Available(a) => a.windows.first().and_then(|w| w.used_pct),
        _ => None,
    }
}

const MIN: Duration = Duration::from_secs(60);

/// Tokio advances independently of the wall clock. Give each response its remaining wait.
fn rate_limited(t0: i64, minutes: i64) -> (UsageReport, String) {
    let retry_at = paseo_plugins::usage::iso_from_ms(t0 + minutes * 60_000);
    (
        UsageReport::Error {
            error: "Rate limited by Claude.".into(),
            retry_at: Some(retry_at.clone()),
        },
        retry_at,
    )
}

async fn advance_to(start: tokio::time::Instant, at: Duration) {
    let target = start + at;
    let now = tokio::time::Instant::now();
    if target > now {
        tokio::time::advance(target - now).await;
    }
}

async fn read_one(
    e: &Arc<UsageEngine>,
    ctx: &Ctx,
    force: bool,
) -> anyhow::Result<paseo_plugins::ReportEntry> {
    let mut list = e
        .list(
            ctx,
            ListOptions {
                force,
                ..Default::default()
            },
        )
        .await?;
    anyhow::ensure!(list.len() == 1, "one report");
    Ok(list.remove(0))
}

#[tokio::test(start_paused = true)]
async fn a_source_ttl_overrides_the_engine_ttl_for_that_source_only() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let fast = TimedSource::new("fast", None);
    let slow = TimedSource::new("slow", Some(900_000));
    let e = UsageEngine::new(
        Arc::new(StaticSources(vec![
            fast.clone() as Arc<dyn UsageSource>,
            slow.clone() as Arc<dyn UsageSource>,
        ])),
        "/home/test".into(),
        BTreeMap::new(),
        Timing::default(),
    );
    let start = tokio::time::Instant::now();
    let counts = || (fast.fetches(), slow.fetches());

    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(counts(), (1, 1));
    advance_to(start, Duration::from_secs(300)).await;
    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(counts(), (2, 1));
    advance_to(start, Duration::from_millis(899_999)).await;
    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(counts(), (3, 1));
    advance_to(start, Duration::from_secs(900)).await;
    e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(counts(), (3, 2));

    // A forced refresh still skips the longer TTL.
    e.list(
        &ctx,
        ListOptions {
            force: true,
            ids: Some(vec!["slow:acct".into()]),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(slow.fetches(), 3);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_vendor_backoff_stays_calm_for_30_minutes_then_shows_the_error_without_a_fetch()
-> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("claude", Some(15 * 60_000));
    let e = engine_of(src.clone());
    let start = tokio::time::Instant::now();
    let t0 = paseo_core::ids::now_ms();

    let initial = read_one(&e, &ctx, false).await?;
    assert!(matches!(initial.report, UsageReport::Available(_)));
    assert!(initial.refresh_deferred.is_none());
    let first_success = initial.successful_at.clone();
    assert!(first_success.is_some());
    assert_eq!(src.fetches(), 1);

    // 15m: the first 429 (wait until 20m). The reading stands, with when it arrived.
    advance_to(start, 15 * MIN).await;
    let (limited, retry1) = rate_limited(t0, 5);
    src.answer(limited);
    let deferred = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 2);
    assert_eq!(used_pct(&deferred.report), Some(20.0));
    assert_eq!(deferred.successful_at, first_success);
    let d = deferred.refresh_deferred.as_ref().expect("deferred");
    assert_eq!(
        (d.reason.as_str(), d.retry_at.as_str()),
        ("Rate limited by Claude.", retry1.as_str())
    );
    assert!(deferred.last_successful.is_none());
    assert!(deferred.login_errors.is_empty());

    // Before retry_at a list serves the cache.
    advance_to(start, 17 * MIN).await;
    read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 2);

    // Refresh during the wait reaches the source, which still answers 429: still deferred.
    advance_to(start, 18 * MIN).await;
    let (limited, retry1) = rate_limited(t0, 2);
    src.answer(limited);
    let forced = read_one(&e, &ctx, true).await?;
    assert_eq!(src.fetches(), 3);
    assert!(matches!(forced.report, UsageReport::Available(_)));
    assert_eq!(forced.successful_at, first_success);
    assert_eq!(
        forced
            .refresh_deferred
            .as_ref()
            .map(|d| d.retry_at.as_str()),
        Some(retry1.as_str())
    );

    // 20m: a second 429 (until 35m), 5m into the backoff.
    advance_to(start, 20 * MIN).await;
    let (limited, retry2) = rate_limited(t0, 15);
    src.answer(limited);
    let deferred = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 4);
    assert_eq!(deferred.refresh_deferred.map(|d| d.retry_at), Some(retry2));

    // 35m: a third 429 (until 65m), 20m into the backoff.
    advance_to(start, 35 * MIN).await;
    let (limited, retry3) = rate_limited(t0, 30);
    src.answer(limited);
    let deferred = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 5);
    assert_eq!(
        deferred.refresh_deferred.map(|d| d.retry_at),
        Some(retry3.clone())
    );

    // 44m59s: still calm, no fetch.
    advance_to(start, 45 * MIN - Duration::from_secs(1)).await;
    let still = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 5);
    assert!(still.refresh_deferred.is_some());

    // 45m, 30m into the backoff: the error shows, with no fetch.
    advance_to(start, 45 * MIN).await;
    let sustained = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 5);
    assert_eq!(
        sustained.report,
        UsageReport::Error {
            error: "Rate limited by Claude.".into(),
            retry_at: Some(retry3),
        }
    );
    assert!(sustained.refresh_deferred.is_none());
    let last = sustained.last_successful.expect("last successful");
    assert_eq!(Some(last.fetched_at), first_success);
    assert_eq!(used_pct(&last.report), Some(20.0));

    // It still waits for retry_at.
    advance_to(start, 65 * MIN - Duration::from_secs(1)).await;
    read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 5);

    // 65m: the vendor answers again.
    advance_to(start, 65 * MIN).await;
    src.answer(reading(45.0));
    let recovered = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 6);
    assert_eq!(used_pct(&recovered.report), Some(45.0));
    assert!(recovered.refresh_deferred.is_none());
    assert!(recovered.successful_at.is_some());
    assert!(recovered.last_successful.is_none());

    // 80m: a later 429 starts a new 30m grace.
    advance_to(start, 80 * MIN).await;
    let (limited, retry4) = rate_limited(t0, 5);
    src.answer(limited);
    let fresh = read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 7);
    assert_eq!(used_pct(&fresh.report), Some(45.0));
    assert_eq!(fresh.refresh_deferred.map(|d| d.retry_at), Some(retry4));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_error_without_retry_at_shows_at_once_even_with_a_reading() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("claude", None);
    let e = engine_of(src.clone());
    read_one(&e, &ctx, false).await?;
    tokio::time::advance(Duration::from_secs(300)).await;
    src.answer(UsageReport::Error {
        error: "Claude usage API returned 500".into(),
        retry_at: None,
    });
    let failed = read_one(&e, &ctx, false).await?;
    assert_eq!(
        failed.report,
        UsageReport::Error {
            error: "Claude usage API returned 500".into(),
            retry_at: None,
        }
    );
    assert!(failed.refresh_deferred.is_none());
    assert_eq!(
        failed
            .last_successful
            .as_ref()
            .and_then(|l| used_pct(&l.report)),
        Some(20.0)
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_error_is_not_fetched_again_before_its_retry_at() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("claude", None);
    let e = engine_of(src.clone());
    let start = tokio::time::Instant::now();
    let (limited, _) = rate_limited(paseo_core::ids::now_ms(), 10);
    src.answer(limited);
    // No earlier reading: the error shows at once, and waits for retry_at, not 30 s.
    let failed = read_one(&e, &ctx, false).await?;
    assert!(matches!(failed.report, UsageReport::Error { .. }));
    assert!(failed.refresh_deferred.is_none());
    advance_to(start, 10 * MIN - Duration::from_secs(1)).await;
    read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 1);
    advance_to(start, 10 * MIN).await;
    read_one(&e, &ctx, false).await?;
    assert_eq!(src.fetches(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_grace_timer_streams_the_error_with_no_poll() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("claude", Some(15 * 60_000));
    let e = engine_of(src.clone());
    let start = tokio::time::Instant::now();
    let t0 = paseo_core::ids::now_ms();
    read_one(&e, &ctx, false).await?;
    advance_to(start, 15 * MIN).await;
    // retry_at (20m) comes before the grace ends (45m): the timer still promotes at 45m.
    let (limited, retry_at) = rate_limited(t0, 5);
    src.answer(limited);
    assert!(read_one(&e, &ctx, false).await?.refresh_deferred.is_some());

    let (_, _, mut rx) = e.subscribe();
    advance_to(start, 45 * MIN - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err(), "nothing before the grace ends");
    advance_to(start, 45 * MIN).await;
    let (_, promoted) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await??;
    assert_eq!(
        promoted.report,
        UsageReport::Error {
            error: "Rate limited by Claude.".into(),
            retry_at: Some(retry_at),
        }
    );
    assert!(promoted.refresh_deferred.is_none());
    assert_eq!(src.fetches(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_grace_timer_leaves_a_refresh_in_flight_alone() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("claude", Some(15 * 60_000));
    let e = engine_of(src.clone());
    let start = tokio::time::Instant::now();
    let t0 = paseo_core::ids::now_ms();
    read_one(&e, &ctx, false).await?;
    advance_to(start, 15 * MIN).await;
    let (limited, _) = rate_limited(t0, 60);
    src.answer(limited);
    read_one(&e, &ctx, false).await?;

    // A slow Refresh is still running when the grace ends; it then succeeds.
    *src.delay.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = Duration::from_secs(10);
    src.answer(reading(50.0));
    advance_to(start, 45 * MIN - Duration::from_secs(5)).await;
    let (_, _, mut rx) = e.subscribe();
    let refresh = tokio::spawn({
        let (e, ctx) = (e.clone(), ctx.clone());
        async move { read_one(&e, &ctx, true).await }
    });
    while src.fetches() < 3 {
        tokio::task::yield_now().await;
    }
    advance_to(start, 45 * MIN + Duration::from_secs(1)).await;
    let done = refresh.await??;
    assert_eq!(used_pct(&done.report), Some(50.0));
    // The only report streamed is the success: the timer did not promote over it.
    let (_, streamed) = rx.recv().await?;
    assert_eq!(used_pct(&streamed.report), Some(50.0));
    assert!(rx.try_recv().is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observations_preserve_the_backoff_and_update_the_last_reading() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let src = TimedSource::new("meter", None);
    let e = engine_of(src.clone());
    read_one(&e, &ctx, false).await?;
    src.answer(rate_limited(paseo_core::ids::now_ms(), 50).0);
    read_one(&e, &ctx, true).await?;
    let observed = e.observe("meter", "acct", reading(40.0)).expect("known");
    assert!(observed.refresh_deferred.is_some());
    assert_eq!(used_pct(&observed.report), Some(40.0));
    tokio::time::advance(30 * MIN).await;
    let sustained = e.observe("meter", "acct", reading(60.0)).expect("known");
    assert!(matches!(sustained.report, UsageReport::Error { .. }));
    assert_eq!(
        used_pct(&sustained.last_successful.expect("reading").report),
        Some(60.0)
    );
    assert_eq!(read_one(&e, &ctx, false).await?.report, sustained.report);
    assert_eq!(src.fetches(), 2);
    Ok(())
}

fn engine_of(src: Arc<TimedSource>) -> Arc<UsageEngine> {
    UsageEngine::new(
        Arc::new(StaticSources(vec![src as Arc<dyn UsageSource>])),
        "/home/test".into(),
        BTreeMap::new(),
        Timing::default(),
    )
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
    let ctx = ctx()?;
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
    let reports = eng.reports_for_targets(&ctx, &targets).await;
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

// --- configured providers (TS #3589 / #13420) ---------------------------------------------------

use paseo_plugin::usage::{Launch, ScopeKind};
use paseo_plugins::provider_env::{
    ConfiguredProviders, HostProvider, ProviderEnvironment, ProviderEnvironments,
    ProviderInstanceRef, ProviderSnapshot, UsageProviders,
};

type Discover = Box<dyn Fn(&UsageScope) -> anyhow::Result<Vec<UsageAccount>> + Send + Sync>;
type Fetch = Box<dyn Fn(&Value) -> UsageReport + Send + Sync>;

/// A source scripted with closures that records every scope it is asked to discover.
struct ScriptedSource {
    meta: UsageSourceMeta,
    discover: Discover,
    fetch: Fetch,
    seen: Mutex<Vec<UsageScope>>,
    fetched: Mutex<Vec<Value>>,
}

impl ScriptedSource {
    fn new(
        id: &str,
        owner: Option<&str>,
        providers: &[&str],
        locators: &[&str],
        discover: impl Fn(&UsageScope) -> anyhow::Result<Vec<UsageAccount>> + Send + Sync + 'static,
        fetch: impl Fn(&Value) -> UsageReport + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            meta: UsageSourceMeta {
                id: id.into(),
                label: id.to_uppercase(),
                icon: None,
                provider: owner.map(Into::into),
                providers: providers.iter().map(|p| p.to_string()).collect(),
                locator_env_keys: locators.iter().map(|p| p.to_string()).collect(),
                cache_ttl_ms: None,
                refresh: Refresh::Automatic,
            },
            discover: Box::new(discover),
            fetch: Box::new(fetch),
            seen: Mutex::new(Vec::new()),
            fetched: Mutex::new(Vec::new()),
        })
    }

    fn seen(&self) -> Vec<UsageScope> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl UsageSource for ScriptedSource {
    fn meta(&self) -> UsageSourceMeta {
        self.meta.clone()
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(scope.clone());
        }
        (self.discover)(scope)
    }

    async fn fetch(&self, _scope: &UsageScope, input: &Value) -> UsageReport {
        if let Ok(mut fetched) = self.fetched.lock() {
            fetched.push(input.clone());
        }
        (self.fetch)(input)
    }
}

#[derive(Default)]
struct FixedProviders(Mutex<UsageProviders>);

impl FixedProviders {
    fn set(&self, providers: Vec<ProviderEnvironment>) {
        if let Ok(mut p) = self.0.lock() {
            p.environments = providers;
        }
    }

    fn set_host(&self, providers: &[(&str, &str)]) {
        if let Ok(mut p) = self.0.lock() {
            p.host_providers = providers
                .iter()
                .map(|(id, label)| host(id, label, id))
                .collect();
        }
    }
}

#[async_trait::async_trait]
impl ProviderEnvironments for FixedProviders {
    async fn usage_providers(
        &self,
        _snapshot: &ProviderSnapshot<'_>,
        _daemon_env: &BTreeMap<String, String>,
    ) -> UsageProviders {
        self.0.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn provider_env(provider: &str, label: &str, env: &[(&str, &str)]) -> ProviderEnvironment {
    ProviderEnvironment {
        id: provider.into(),
        provider: provider.into(),
        label: label.into(),
        env: vars(env),
        configured_env_keys: None,
        launch: None,
    }
}

fn host(id: &str, label: &str, provider: &str) -> HostProvider {
    HostProvider {
        instance: instance(id, label),
        provider: provider.into(),
    }
}

fn instance(id: &str, label: &str) -> ProviderInstanceRef {
    ProviderInstanceRef {
        id: id.into(),
        label: label.into(),
    }
}

fn account(key: &str, input: Value) -> UsageAccount {
    UsageAccount {
        key: key.into(),
        label: None,
        harness: None,
        provider: None,
        input,
    }
}

fn available() -> UsageReport {
    UsageReport::Available(AvailableReport::default())
}

fn scoped_engine(
    sources: Vec<Arc<ScriptedSource>>,
    providers: Arc<FixedProviders>,
) -> Arc<UsageEngine> {
    UsageEngine::with_providers(
        Arc::new(StaticSources(
            sources
                .into_iter()
                .map(|s| s as Arc<dyn UsageSource>)
                .collect(),
        )),
        providers,
        "/home/test".into(),
        BTreeMap::new(),
        Timing::default(),
    )
}

fn ids(entries: &[paseo_plugins::ReportEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.id.as_str()).collect()
}

fn session_env(scope: &UsageScope) -> Option<(&str, &BTreeMap<String, String>)> {
    match &scope.kind {
        ScopeKind::Session { provider, .. } => Some((provider.as_str(), &scope.env)),
        ScopeKind::Global => None,
    }
}

#[tokio::test]
async fn configured_providers_discover_their_own_logins_after_the_hosts() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    providers.set(vec![
        provider_env("claude", "Claude (work)", &[("CLAUDE_CONFIG_DIR", "/work")]),
        provider_env(
            "claude",
            "Claude (secure)",
            &[("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/secure")],
        ),
        provider_env(
            "claude",
            "Claude (copy)",
            &[("CLAUDE_CONFIG_DIR", "/default-copy")],
        ),
        provider_env("codex", "Codex (work)", &[("CODEX_HOME", "/codex-work")]),
    ]);
    let claude = ScriptedSource::new(
        "claude",
        None,
        &["claude", "pi", "omp"],
        &["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"],
        |scope| {
            let Some((_, env)) = session_env(scope) else {
                return Ok(vec![account("default", json!("/default"))]);
            };
            let dir = env
                .get("CLAUDE_SECURESTORAGE_CONFIG_DIR")
                .or(env.get("CLAUDE_CONFIG_DIR"))
                .cloned()
                .unwrap_or_default();
            let key = match dir.as_str() {
                "/work" => "work",
                "/secure" => "secure",
                _ => "default",
            };
            Ok(vec![account(key, json!(dir))])
        },
        |input| {
            if input == "/default" {
                UsageReport::Error {
                    retry_at: None,
                    error: "rejected".into(),
                }
            } else {
                available()
            }
        },
    );
    let codex = ScriptedSource::new(
        "codex",
        None,
        &["codex", "opencode", "pi", "omp"],
        &["CODEX_HOME"],
        |scope| {
            Ok(match session_env(scope) {
                Some((_, env)) => vec![account("work", json!(env.get("CODEX_HOME")))],
                None => vec![],
            })
        },
        |_| available(),
    );
    let e = scoped_engine(vec![claude.clone(), codex.clone()], providers.clone());

    let reports = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(
        ids(&reports),
        [
            "claude:default",
            "claude:work",
            "claude:secure",
            "codex:work"
        ]
    );
    assert!(
        reports
            .iter()
            .all(|r| matches!(r.report, UsageReport::Available(_))),
        "the host's rejected login falls back to the provider's copy"
    );

    providers.set(Vec::new());
    let reports = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(ids(&reports), ["claude:default"]);
    Ok(())
}

#[tokio::test]
async fn configured_scopes_go_only_to_matching_sources_with_only_locator_env() -> anyhow::Result<()>
{
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    let none = |_: &UsageScope| Ok(Vec::new());
    let mixed = ProviderEnvironment {
        configured_env_keys: Some(vec![
            "ACME_CONFIG_DIR".into(),
            "OTHER_LOCATOR".into(),
            "ACME_API_KEY".into(),
        ]),
        launch: Some(("/opt/acme/bin/acme-cli".into(), vec!["--acp".into()])),
        ..provider_env(
            "acme",
            "Acme (Work)",
            &[
                ("HOME", "/home/alice"),
                ("ACME_CONFIG_DIR", "/acme-work"),
                ("OTHER_LOCATOR", "/other-dir"),
                ("ACME_API_KEY", "secret-acme-key"),
                ("MY_SECRET", "arbitrary-secret"),
            ],
        )
    };
    let secret_only = ProviderEnvironment {
        configured_env_keys: Some(vec!["ACME_API_KEY".into()]),
        launch: Some(("/opt/acme/bin/acme-cli".into(), vec!["--acp".into()])),
        ..provider_env(
            "acme",
            "Acme (Secret Only)",
            &[("HOME", "/home/alice"), ("ACME_API_KEY", "secret-only")],
        )
    };
    providers.set(vec![
        mixed,
        secret_only,
        provider_env("claude", "Claude (work)", &[("CLAUDE_CONFIG_DIR", "/w")]),
    ]);
    let owner = ScriptedSource::new(
        "acme-owner",
        Some("acme"),
        &["acme"],
        &["ACME_CONFIG_DIR"],
        none,
        |_| available(),
    );
    let consumer = ScriptedSource::new(
        "acme-consumer",
        None,
        &["acme"],
        &["ACME_CONFIG_DIR"],
        none,
        |_| available(),
    );
    let other = ScriptedSource::new(
        "other-consumer",
        None,
        &["acme"],
        &["OTHER_LOCATOR"],
        none,
        |_| available(),
    );
    let unscoped = ScriptedSource::new("unscoped", None, &[], &[], none, |_| available());
    let unrelated = ScriptedSource::new(
        "unrelated",
        None,
        &["other"],
        &["CLAUDE_CONFIG_DIR"],
        none,
        |_| available(),
    );
    let e = scoped_engine(
        vec![
            owner.clone(),
            consumer.clone(),
            other.clone(),
            unscoped.clone(),
            unrelated.clone(),
        ],
        providers,
    );
    e.list(&ctx, ListOptions::default()).await?;

    let session = |provider: &str, env: &[(&str, &str)], launch: Option<Launch>| UsageScope {
        home: "/home/test".into(),
        env: vars(env),
        launch,
        kind: ScopeKind::Session {
            provider: provider.into(),
            model: None,
            offline: false,
        },
    };
    let global = UsageScope {
        home: "/home/test".into(),
        env: BTreeMap::new(),
        launch: None,
        kind: ScopeKind::Global,
    };
    let acme_launch = |env: &[(&str, &str)]| {
        Some(Launch {
            command: "/opt/acme/bin/acme-cli".into(),
            args: vec!["--acp".into()],
            env: vars(env),
        })
    };
    assert_eq!(
        owner.seen(),
        [
            global.clone(),
            session(
                "acme",
                &[("HOME", "/home/alice"), ("ACME_CONFIG_DIR", "/acme-work")],
                acme_launch(&[
                    ("HOME", "/home/alice"),
                    ("ACME_CONFIG_DIR", "/acme-work"),
                    ("OTHER_LOCATOR", "/other-dir"),
                    ("ACME_API_KEY", "secret-acme-key"),
                    ("MY_SECRET", "arbitrary-secret"),
                ]),
            ),
            session(
                "acme",
                &[],
                acme_launch(&[("HOME", "/home/alice"), ("ACME_API_KEY", "secret-only")]),
            ),
        ]
    );
    assert_eq!(
        consumer.seen(),
        [
            global.clone(),
            session(
                "acme",
                &[("HOME", "/home/alice"), ("ACME_CONFIG_DIR", "/acme-work")],
                None
            ),
        ]
    );
    assert_eq!(
        other.seen(),
        [
            global.clone(),
            session(
                "acme",
                &[("HOME", "/home/alice"), ("OTHER_LOCATOR", "/other-dir")],
                None
            ),
        ]
    );
    assert_eq!(unscoped.seen(), [global.clone()]);
    assert_eq!(unrelated.seen(), [global]);
    Ok(())
}

#[tokio::test]
async fn a_failed_provider_login_is_named_after_its_provider_unless_the_host_found_it_first()
-> anyhow::Result<()> {
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    providers.set(vec![
        provider_env(
            "claude",
            "Claude (home)",
            &[("CLAUDE_CONFIG_DIR", "/default")],
        ),
        provider_env("claude", "Claude (a)", &[("CLAUDE_CONFIG_DIR", "/a")]),
        provider_env("claude", "Claude (b)", &[("CLAUDE_CONFIG_DIR", "/b")]),
        provider_env("claude", "Claude (b again)", &[("CLAUDE_CONFIG_DIR", "/b")]),
    ]);
    let src = ScriptedSource::new(
        "claude",
        None,
        &["claude"],
        &["CLAUDE_CONFIG_DIR"],
        |scope| {
            let dir = match session_env(scope) {
                Some((_, env)) => env.get("CLAUDE_CONFIG_DIR").cloned().unwrap_or_default(),
                None => "/default".into(),
            };
            Ok(vec![UsageAccount {
                harness: Some("Claude".into()),
                ..account(&format!("dir-{}", &dir[1..]), json!(dir))
            }])
        },
        |_| UsageReport::Error {
            retry_at: None,
            error: "expired".into(),
        },
    );
    let e = scoped_engine(vec![src], providers);
    let reports = e.list(&ctx, ListOptions::default()).await?;
    let named: Vec<(&str, Vec<&str>)> = reports
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                r.login_errors.iter().map(|l| l.harness.as_str()).collect(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            ("claude:dir-default", vec!["Claude"]),
            ("claude:dir-a", vec!["Claude (a)"]),
            ("claude:dir-b", vec!["Claude (b)"]),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_providers_failed_discovery_keeps_only_that_providers_last_logins() -> anyhow::Result<()>
{
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    let work =
        |label: &str, dir: &str| vec![provider_env("claude", label, &[("CLAUDE_CONFIG_DIR", dir)])];
    providers.set(work("Claude (work)", "/work"));
    let failing: Arc<Mutex<Vec<String>>> = Arc::default();
    let f = failing.clone();
    let src = ScriptedSource::new(
        "claude",
        None,
        &["claude"],
        &["CLAUDE_CONFIG_DIR"],
        move |scope| {
            let dir = match session_env(scope) {
                Some((_, env)) => env.get("CLAUDE_CONFIG_DIR").cloned().unwrap_or_default(),
                None => "/default".into(),
            };
            if f.lock().map(|f| f.contains(&dir)).unwrap_or(false) {
                anyhow::bail!("Login store temporarily unavailable");
            }
            Ok(vec![account(&dir[1..], json!(dir))])
        },
        |_| available(),
    );
    let e = scoped_engine(vec![src], providers.clone());
    let list = || async {
        Ok::<_, anyhow::Error>(
            ids(&e.list(&ctx, ListOptions::default()).await?)
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    };
    let fail = |dir: &str| {
        if let Ok(mut f) = failing.lock() {
            f.push(dir.into());
        }
    };

    assert_eq!(list().await?, ["claude:default", "claude:work"]);
    fail("/work");
    assert_eq!(list().await?, ["claude:default", "claude:work"]);
    // Renaming a provider keeps its scope.
    providers.set(work("Claude (Work)", "/work"));
    assert_eq!(list().await?, ["claude:default", "claude:work"]);
    // A changed environment has no previous result to keep.
    providers.set(work("Claude (work)", "/other"));
    fail("/other");
    assert_eq!(list().await?, ["claude:default"]);
    if let Ok(mut f) = failing.lock() {
        f.clear();
    }
    providers.set(work("Claude (work)", "/work"));
    assert_eq!(list().await?, ["claude:default", "claude:work"]);
    // The host's own failed discovery keeps the host's logins, not a removed provider's.
    providers.set(Vec::new());
    fail("/default");
    assert_eq!(list().await?, ["claude:default"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn renaming_a_provider_keeps_its_cached_usage_and_relabels_errors() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    let named = |label: &str| {
        vec![provider_env(
            "claude",
            label,
            &[("CLAUDE_CONFIG_DIR", "/work")],
        )]
    };
    providers.set(named("Before"));
    let up = Arc::new(Mutex::new(true));
    let u = up.clone();
    let src = ScriptedSource::new(
        "claude",
        None,
        &["claude"],
        &["CLAUDE_CONFIG_DIR"],
        |scope| {
            Ok(match session_env(scope) {
                Some(_) => vec![account("work", json!({"path": "/work"}))],
                None => vec![],
            })
        },
        move |_| {
            if u.lock().map(|u| *u).unwrap_or(false) {
                available()
            } else {
                UsageReport::Error {
                    retry_at: None,
                    error: "offline".into(),
                }
            }
        },
    );
    let e = scoped_engine(vec![src.clone()], providers.clone());
    let polls = || src.fetched.lock().map(|f| f.len()).unwrap_or(0);

    let success = e.list(&ctx, ListOptions::default()).await?;
    *up.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = false;
    providers.set(named("After"));
    let cached = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(cached[0].report, success[0].report);
    assert_eq!(polls(), 1);
    let failed = e
        .list(
            &ctx,
            ListOptions {
                force: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        failed[0].last_successful.as_ref().map(|l| &l.report),
        Some(&success[0].report)
    );
    assert_eq!(
        failed[0]
            .login_errors
            .iter()
            .map(|l| l.harness.as_str())
            .collect::<Vec<_>>(),
        ["After"]
    );
    providers.set(named("Renamed again"));
    let relabeled = e.list(&ctx, ListOptions::default()).await?;
    assert_eq!(polls(), 2);
    assert_eq!(relabeled[0].last_successful, failed[0].last_successful);
    assert_eq!(relabeled[0].login_errors[0].harness, "Renamed again");
    Ok(())
}

#[tokio::test]
async fn configured_providers_come_from_the_config_for_enabled_providers() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("config.toml"),
        r#"
[agents.providers.claude]
env = { CLAUDE_CONFIG_DIR = "/work", ANTHROPIC_API_KEY = "sk" }

[agents.providers.codex]
env = { CODEX_HOME = "/codex-work" }

[agents.providers.wrapped]
command = "/opt/wrap"
args = ["--acp"]

[agents.providers.plain]
name = "Plain"
"#,
    )?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "provider.list",
        MethodOpts::internal("test"),
        |_req, _p: Value| async move {
            ApiResult::Ok(json!([
                {"id": "claude", "name": "Claude Work", "available": true, "enabled": true},
                {"id": "codex", "name": "Codex", "available": true, "enabled": false},
                {"id": "wrapped", "name": "wrapped", "available": false, "enabled": true},
                {"id": "plain", "name": "Plain", "available": true, "enabled": true},
            ]))
        },
    );
    ctx.install_registry(reg);

    let daemon = vars(&[("HOME", "/home/alice"), ("CLAUDE_CONFIG_DIR", "/daemon")]);
    let found = ConfiguredProviders
        .usage_providers(&ProviderSnapshot::new(&ctx), &daemon)
        .await;
    assert_eq!(
        found.host_providers,
        [host("plain", "Plain", "plain")],
        "only an enabled provider with nothing of its own runs on the host's logins"
    );
    assert_eq!(
        found.environments,
        [
            ProviderEnvironment {
                id: "claude".into(),
                provider: "claude".into(),
                label: "Claude Work".into(),
                env: vars(&[
                    ("HOME", "/home/alice"),
                    ("CLAUDE_CONFIG_DIR", "/work"),
                    ("ANTHROPIC_API_KEY", "sk"),
                ]),
                configured_env_keys: Some(vec![
                    "ANTHROPIC_API_KEY".into(),
                    "CLAUDE_CONFIG_DIR".into()
                ]),
                launch: Some(("claude".into(), vec![])),
            },
            ProviderEnvironment {
                id: "wrapped".into(),
                provider: "wrapped".into(),
                label: "wrapped".into(),
                env: daemon.clone(),
                configured_env_keys: Some(vec![]),
                launch: Some(("/opt/wrap".into(), vec!["--acp".into()])),
            },
        ],
        "disabled (codex) and unconfigured (plain) providers have no scope"
    );
    Ok(())
}

// provider-snapshot-manager.instances.test.ts: "usage discovery sees the instance's env, and skips
// an instance that cannot resolve" and "only providers that launch with nothing of their own run on
// the host's logins".
#[tokio::test]
async fn accounts_are_discovered_under_their_own_login() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("config.toml"),
        r#"
[agents.providers.codex]
env = { SHARED = "base" }

[agents.providers.team]
extends = "codex"
name = "Team"
env = { CODEX_HOME = "/team" }
"#,
    )?;
    let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "provider.list",
        MethodOpts::internal("test"),
        |_req, _p: Value| async move {
            let account = |id: &str, base: &str| {
                json!({"id": id, "name": id.to_uppercase(), "available": true, "enabled": true, "extends": base})
            };
            ApiResult::Ok(json!([
                {"id": "claude", "name": "Claude", "available": true, "enabled": true},
                account("preset", "claude"),
                account("work", "claude"),
                account("keyless", "claude"),
                account("team", "codex"),
            ]))
        },
    );
    reg.method(
        paseo_core::agent_api::PROVIDER_ACCOUNTS,
        MethodOpts::internal("test"),
        |_req, _p: Value| async move {
            ApiResult::Ok(json!([
                {"id": "preset", "ready": true},
                {"id": "work", "ready": true, "env": {"CLAUDE_CONFIG_DIR": "/work"},
                 "unset_env": ["ANTHROPIC_API_KEY"], "args": ["--x"]},
                {"id": "keyless", "ready": false},
                {"id": "team", "ready": true, "env": {"CODEX_HOME": "(set)"}},
            ]))
        },
    );
    ctx.install_registry(reg);

    let daemon = vars(&[("HOME", "/home/alice"), ("ANTHROPIC_API_KEY", "sk-daemon")]);
    let found = ConfiguredProviders
        .usage_providers(&ProviderSnapshot::new(&ctx), &daemon)
        .await;
    assert_eq!(
        found.host_providers,
        [
            host("claude", "Claude", "claude"),
            host("preset", "PRESET", "claude")
        ]
    );
    assert_eq!(found.unresolved, ["keyless".to_string()].into());
    let [team, work] = found.environments.as_slice() else {
        anyhow::bail!("{:?}", found.environments);
    };
    assert_eq!(
        (team.id.as_str(), team.provider.as_str()),
        ("team", "codex")
    );
    assert_eq!(team.env["CODEX_HOME"], "/team");
    assert_eq!(team.env["SHARED"], "base");
    assert_eq!(
        (work.id.as_str(), work.provider.as_str()),
        ("work", "claude")
    );
    assert_eq!(
        work.env,
        vars(&[("HOME", "/home/alice"), ("CLAUDE_CONFIG_DIR", "/work")])
    );
    assert_eq!(work.launch, Some(("claude".into(), vec!["--x".into()])));
    Ok(())
}

/// A session of an account is on that account's login, never on the host's.
#[tokio::test]
async fn an_accounts_session_reads_its_own_login() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let source = ScriptedSource::new(
        "acme",
        Some("acme"),
        &["acme"],
        &["ACME_CONFIG_DIR"],
        |scope| {
            let home = scope.env.get("ACME_CONFIG_DIR");
            let home = home.map_or("host", String::as_str);
            Ok(vec![account(home.trim_start_matches('/'), json!(home))])
        },
        |_| available(),
    );
    let providers = Arc::new(FixedProviders::default());
    if let Ok(mut p) = providers.0.lock() {
        *p = UsageProviders {
            environments: vec![ProviderEnvironment {
                id: "work".into(),
                ..provider_env("acme", "Work", &[("ACME_CONFIG_DIR", "/work")])
            }],
            host_providers: vec![host("preset", "Preset", "acme")],
            unresolved: ["keyless".to_string()].into(),
        };
    }
    let e = scoped_engine(vec![source], providers);
    let target = |provider: &str| paseo_plugin::usage::ProfileTarget {
        provider: provider.into(),
        model: None,
    };
    let targets = [target("work"), target("preset"), target("keyless")];
    let found = e.reports_for_targets(&ctx, &targets).await;
    let found: Vec<_> = found.iter().map(|reports| ids(reports)).collect();
    assert_eq!(found, [vec!["acme:work"], vec!["acme:host"], vec![]]);
    Ok(())
}

// --- providers named on reports (TS usage-sources/index.test.ts, #14531) ------------------------

/// A source with one login on the host and one per configured home, as CLI usage sources behave.
fn logins_by_home() -> Arc<ScriptedSource> {
    ScriptedSource::new(
        "acme",
        Some("acme"),
        &["acme", "other"],
        &["ACME_HOME"],
        |scope| {
            let home = session_env(scope).and_then(|(_, env)| env.get("ACME_HOME").cloned());
            let key = match home.as_deref() {
                Some("/work") => "work",
                _ => "personal",
            };
            Ok(vec![account(key, json!(key))])
        },
        |_| available(),
    )
}

fn bound(reports: &[paseo_plugins::ReportEntry]) -> Vec<(&str, Vec<(&str, &str)>)> {
    reports
        .iter()
        .map(|r| {
            let names = r.provider_instances.iter();
            (
                r.id.as_str(),
                names.map(|i| (i.id.as_str(), i.label.as_str())).collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn different_accounts_get_separate_reports_naming_their_own_provider() -> anyhow::Result<()> {
    let providers = Arc::new(FixedProviders::default());
    providers.set(vec![provider_env(
        "acme",
        "Acme (Work)",
        &[("ACME_HOME", "/work")],
    )]);
    providers.set_host(&[("other", "Other")]);
    let e = scoped_engine(vec![logins_by_home()], providers);
    let reports = e.list(&ctx()?, ListOptions::default()).await?;
    assert_eq!(
        bound(&reports),
        [
            ("acme:personal", vec![]),
            ("acme:work", vec![("acme", "Acme (Work)")]),
        ]
    );
    let wire = serde_json::to_value(&reports)?;
    assert!(wire[0].get("provider_instances").is_none());
    assert_eq!(
        wire[1]["provider_instances"],
        json!([{ "id": "acme", "label": "Acme (Work)" }])
    );
    Ok(())
}

#[tokio::test]
async fn providers_sharing_an_account_collapse_into_one_report_naming_each_once()
-> anyhow::Result<()> {
    let providers = Arc::new(FixedProviders::default());
    let home = [("ACME_HOME", "/personal")];
    providers.set(vec![provider_env("other", "Other", &home)]);
    providers.set_host(&[("acme", "Acme")]);
    let source = logins_by_home();
    let e = scoped_engine(vec![source.clone()], providers);
    let reports = e.list(&ctx()?, ListOptions::default()).await?;
    assert_eq!(
        bound(&reports),
        [("acme:personal", vec![("acme", "Acme"), ("other", "Other")])]
    );
    assert_eq!(source.fetched.lock().expect("lock").len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_host_login_is_named_after_the_provider_whose_store_holds_it() -> anyhow::Result<()> {
    let providers = Arc::new(FixedProviders::default());
    providers.set_host(&[("acme", "Acme"), ("other", "Other")]);
    let source = ScriptedSource::new(
        "acme",
        Some("acme"),
        &[],
        &[],
        |_| {
            let held_by = |key: &str, provider: &str| UsageAccount {
                provider: Some(provider.into()),
                ..account(key, json!(key))
            };
            Ok(vec![
                account("own", json!("own")),
                held_by("borrowed", "other"),
                held_by("unclaimed", "gone"),
            ])
        },
        |_| available(),
    );
    let e = scoped_engine(vec![source], providers);
    let reports = e.list(&ctx()?, ListOptions::default()).await?;
    assert_eq!(
        bound(&reports),
        [
            ("acme:own", vec![("acme", "Acme")]),
            ("acme:borrowed", vec![("other", "Other")]),
            ("acme:unclaimed", vec![]),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn renaming_a_provider_renames_its_report_without_refetching() -> anyhow::Result<()> {
    let ctx = ctx()?;
    let providers = Arc::new(FixedProviders::default());
    let named = |label: &str| vec![provider_env("acme", label, &[("ACME_HOME", "/work")])];
    providers.set(named("Acme (Work)"));
    let source = logins_by_home();
    let e = scoped_engine(vec![source.clone()], providers.clone());
    e.list(&ctx, ListOptions::default()).await?;

    providers.set(named("Acme (Client)"));
    let renamed = e.list(&ctx, ListOptions::default()).await?;
    let expected = [
        ("acme:personal", vec![]),
        ("acme:work", vec![("acme", "Acme (Client)")]),
    ];
    assert_eq!(bound(&renamed), expected);
    assert_eq!(source.fetched.lock().expect("lock").len(), 2);
    let (_, snapshot, _) = e.subscribe();
    assert_eq!(
        bound(&snapshot),
        expected,
        "a new subscriber sees the names"
    );
    Ok(())
}

#[tokio::test]
async fn usage_an_agent_observes_keeps_the_reports_providers() -> anyhow::Result<()> {
    let providers = Arc::new(FixedProviders::default());
    providers.set_host(&[("acme", "Acme")]);
    let e = scoped_engine(vec![logins_by_home()], providers);
    e.list(&ctx()?, ListOptions::default()).await?;
    let (_, _, mut pushed) = e.subscribe();
    let observed = e.observe("acme", "personal", available()).expect("known");
    let (_, entry) = pushed.recv().await?;
    assert_eq!(entry, observed);
    assert_eq!(bound(&[entry]), [("acme:personal", vec![("acme", "Acme")])]);
    Ok(())
}

/// As in the TypeScript daemon, an account that may only read the host sees its plugins.
#[tokio::test]
async fn an_operator_sees_the_plugins_but_cannot_change_them() -> anyhow::Result<()> {
    let toml = format!("[plugins.fake]\ncommand = {FAKE:?}\n");
    let (ctx, _client, _dir) = daemon(&toml).await?;
    let operator = paseo_core::Caller::Client {
        name: "phone".into(),
        account_id: paseo_core::auth::OWNER_ACCOUNT.into(),
        grants: paseo_core::permissions::preset("operator"),
    };
    let call =
        |method: &'static str, params| ctx.call_local(operator.clone(), method, params, None, None);
    let list = call("plugin.list", json!({})).await?;
    assert_eq!(list["plugins"][0]["id"], "fake");
    for method in ["plugin.enable", "plugin.disable"] {
        let refused = call(method, json!({"id": "fake"})).await;
        assert_eq!(refused.err().map(|e| e.code), Some("forbidden".into()));
    }
    Ok(())
}
