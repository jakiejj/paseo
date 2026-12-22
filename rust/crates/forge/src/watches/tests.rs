//! The watch service against a scripted forge, an in-memory store and a fake
//! agent queue with `op` receipts, on paused time. Mirrors TS
//! `change-request-watches/watches.test.ts`.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use paseo_core::lock;

use super::describe::tests::{check, initial};
use super::source::{Activity, ActivityKind, ChangeRequestSource};
use super::*;

const URL: &str = "https://github.com/owner/repo/pull/42";
const GITLAB: &str = "https://gitlab.com/org/sub/app/-/merge_requests/9";
const EVERY: Duration = Duration::from_secs(3600);

struct FakeSource {
    reads: Arc<AtomicUsize>,
    describe: &'static str,
    accepts: &'static str,
    fail: Arc<AtomicBool>,
}

#[async_trait]
impl ChangeRequestSource for FakeSource {
    fn resolve(&self, url: &str) -> Option<String> {
        url.contains(self.accepts)
            .then(|| url.trim().trim_end_matches('/').to_string())
    }
    fn describe(&self, _url: &str) -> String {
        self.describe.into()
    }
    async fn read(&self, _url: &str, _known: &Revisions) -> ApiResult<ChangeRequestSnapshot> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        if self.fail.load(Ordering::SeqCst) {
            return Err(ApiError::unavailable("Forge unavailable"));
        }
        Ok(snap(initial()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Msg {
    agent: String,
    url: String,
    text: String,
}

/// The agents' queues. Receipts outlive the queued message (TS
/// `MessageReceipts`, RS prompt ops).
#[derive(Default)]
struct FakeAgents {
    queued: StdMutex<Vec<Msg>>,
    receipts: StdMutex<HashSet<String>>,
    inactive: StdMutex<HashSet<String>>,
    fail_enqueues: AtomicUsize,
    closed: AtomicBool,
}

impl FakeAgents {
    /// Take what is queued: the agents' turns ran.
    fn dispatch(&self) -> Vec<Msg> {
        std::mem::take(&mut *lock(&self.queued))
    }
    fn queued(&self) -> Vec<Msg> {
        lock(&self.queued).clone()
    }
}

#[async_trait]
impl WatchHost for FakeAgents {
    async fn is_active(&self, agent_id: &str) -> bool {
        !lock(&self.inactive).contains(agent_id)
    }
    async fn enqueue(&self, agent_id: &str, url: &str, op: &str, text: &str) -> ApiResult<()> {
        if self.closed.load(Ordering::SeqCst) || lock(&self.inactive).contains(agent_id) {
            return Err(ApiError::unavailable("queue closed"));
        }
        if self
            .fail_enqueues
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(ApiError::unavailable("Transient queue full"));
        }
        if !lock(&self.receipts).insert(op.to_string()) {
            return Ok(());
        }
        lock(&self.queued).push(Msg {
            agent: agent_id.into(),
            url: url.into(),
            text: text.into(),
        });
        Ok(())
    }
    async fn withdraw(
        &self,
        agent_id: &str,
        matches: &(dyn for<'a> Fn(&'a str) -> bool + Sync),
    ) -> Option<String> {
        let mut q = lock(&self.queued);
        let first = q
            .iter()
            .find(|m| m.agent == agent_id && matches(&m.url))
            .map(|m| m.url.clone());
        q.retain(|m| !(m.agent == agent_id && matches(&m.url)));
        first
    }
}

#[derive(Default)]
struct MemStore {
    records: StdMutex<Vec<Record>>,
    fail: AtomicBool,
}

#[async_trait]
impl WatchStore for MemStore {
    async fn load(&self) -> ApiResult<Vec<Record>> {
        Ok(lock(&self.records).clone())
    }
    async fn save(&self, records: &[Record]) -> ApiResult<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(ApiError::internal("disk full"));
        }
        *lock(&self.records) = records.to_vec();
        Ok(())
    }
}

fn snap(status: ChangeRequestStatus) -> ChangeRequestSnapshot {
    ChangeRequestSnapshot {
        status,
        activity: vec![],
    }
}

fn status(f: impl FnOnce(&mut ChangeRequestStatus)) -> ChangeRequestStatus {
    let mut s = initial();
    f(&mut s);
    s
}

struct H {
    reads: Arc<AtomicUsize>,
    w: Arc<Watches>,
    agents: Arc<FakeAgents>,
    store: Arc<MemStore>,
    fail: Arc<AtomicBool>,
}

fn harness(agents: &Arc<FakeAgents>, store: &Arc<MemStore>) -> H {
    let fail = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .with(
            "github",
            Arc::new(FakeSource {
                reads: reads.clone(),
                describe: "owner/repo #42",
                accepts: "/pull/",
                fail: fail.clone(),
            }),
        )
        .with(
            "gitlab",
            Arc::new(FakeSource {
                reads: reads.clone(),
                describe: "org/sub/app !9",
                accepts: "/merge_requests/",
                fail: fail.clone(),
            }),
        );
    H {
        reads,
        w: Watches::new(
            router,
            agents.clone(),
            store.clone(),
            EVERY,
            CancellationToken::new(),
        ),
        agents: agents.clone(),
        store: store.clone(),
        fail,
    }
}

fn fresh() -> H {
    harness(&Arc::default(), &Arc::default())
}

impl H {
    async fn update(&self, url: &str, s: ChangeRequestSnapshot) {
        self.w.apply(url, None, s).await;
    }
    /// A crash: the old service is gone without `close`, and its timers with it.
    fn crash(self) -> (Arc<FakeAgents>, Arc<MemStore>) {
        self.w.cancel.cancel();
        (self.agents, self.store)
    }
}

async fn advance(d: Duration) {
    tokio::time::sleep(d).await;
    // Let woken timers finish their handoff.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

fn texts_for(msgs: &[Msg], agent: &str) -> Vec<String> {
    msgs.iter()
        .filter(|m| m.agent == agent)
        .map(|m| m.text.clone())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn shares_one_observation_and_keeps_the_digest_window_for_a_later_subscriber()
-> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.w.subscribe("first", URL).await?;
    let check_url = "https://github.com/owner/repo/actions/runs/1";
    let failing = status(|s| {
        s.checks_state = CheckState::Failed;
        s.checks = vec![CheckItem {
            url: Some(check_url.into()),
            ..check("1", "build", CheckState::Failed)
        }];
    });
    h.update(URL, snap(failing.clone())).await;
    advance(Duration::from_secs(15)).await;
    let joined = h.w.subscribe("second", URL).await?;
    assert_eq!(joined.checks, failing.checks);
    assert!(joined.subscribed);
    h.update(
        URL,
        ChangeRequestSnapshot {
            status: failing.clone(),
            activity: vec![Activity {
                id: "101".into(),
                kind: ActivityKind::Comment,
                url: format!("{URL}#issuecomment-101"),
                updated_at: None,
                message: None,
            }],
        },
    )
    .await;
    advance(Duration::from_millis(14_999)).await;
    assert!(h.agents.queued().is_empty());
    advance(Duration::from_millis(2_001)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert!(texts_for(&turns, "first")[0].contains(check_url));
    assert!(!texts_for(&turns, "second")[0].contains(check_url));
    assert!(turns.iter().all(|m| m.text.contains("#issuecomment-101")));
    assert!(
        turns[0]
            .text
            .starts_with(&format!("Paseo change request update for {URL}\n"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_terminal_digest_can_be_withdrawn_after_polling_stopped() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.w.subscribe("second", URL).await?;
    h.update(URL, snap(status(|s| s.state = ChangeRequestState::Merged)))
        .await;
    assert!(!h.w.observing(URL).await);
    assert!(h.w.list().await.is_empty());
    advance(Duration::from_secs(32)).await;
    // Queued while `first` was busy; withdrawn before its turn.
    let r = h.w.unsubscribe("first", URL).await?;
    assert!(r.removed);
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].agent, "second");
    assert!(turns[0].text.contains("Change request merged."));
    assert!(!h.w.unsubscribe("second", URL).await?.removed);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_restored_terminal_update_is_withdrawn_by_any_form_of_its_url() -> anyhow::Result<()> {
    for elapsed in [0, 32] {
        let enterprise = "https://github.example.com/owner/repo/pull/42";
        let store = Arc::new(MemStore::default());
        *lock(&store.records) = vec![Record {
            group: Group {
                forge: "github".into(),
                url: enterprise.into(),
                snapshot: initial(),
                seen_activity: vec![],
                activity_updated_at: Revisions::new(),
                watchers: vec![Watcher {
                    agent_id: "first".into(),
                    started_at: None,
                }],
            },
            pending_digest: None,
        }];
        let h = harness(&Arc::default(), &store);
        h.w.start().await;
        h.update(
            enterprise,
            snap(status(|s| s.state = ChangeRequestState::Merged)),
        )
        .await;
        assert!(!h.w.observing(enterprise).await);
        advance(Duration::from_secs(elapsed)).await;
        let r = h.w.unsubscribe("first", &format!("{enterprise}/")).await?;
        assert_eq!(
            r,
            Unsubscribed {
                url: enterprise.into(),
                removed: true
            },
            "after {elapsed}s"
        );
        advance(Duration::from_secs(32)).await;
        assert!(h.agents.dispatch().is_empty(), "after {elapsed}s");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn close_queues_buffered_digests_and_a_restart_neither_loses_nor_repeats_them()
-> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.w.subscribe("second", GITLAB).await?;
    h.update(
        URL,
        snap(status(|s| {
            s.head_sha = "new-head".into();
            s.checks_state = CheckState::Passed;
        })),
    )
    .await;
    h.update(
        GITLAB,
        snap(status(|s| s.state = ChangeRequestState::Merged)),
    )
    .await;
    advance(Duration::from_secs(29)).await;
    assert!(h.agents.queued().is_empty());
    h.w.close().await;
    let queued = h.agents.queued();
    assert_eq!(texts_for(&queued, "first").len(), 1);
    assert!(texts_for(&queued, "first")[0].contains("Checks passed on new-head."));
    assert!(texts_for(&queued, "second")[0].contains("Change request merged."));
    // The open watch stays saved, without a digest; the merged one is gone.
    let saved = lock(&h.store.records).clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].group.url, URL);
    assert_eq!(saved[0].pending_digest, None);

    let (agents, store) = (h.agents.clone(), h.store.clone());
    agents.dispatch();
    let h = harness(&agents, &store);
    h.fail.store(true, Ordering::SeqCst);
    h.w.start().await;
    let r = h.w.subscribe("first", URL).await?;
    assert_eq!(
        (r.head_sha.as_str(), r.subscribed, r.stale),
        ("new-head", true, true)
    );
    advance(Duration::from_secs(32)).await;
    assert!(h.agents.queued().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_crash_mid_window_recovers_the_digests_once() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.w.subscribe("second", GITLAB).await?;
    let check_url = "https://github.com/owner/repo/actions/runs/99";
    let review = format!("{URL}#pullrequestreview-1");
    h.update(
        URL,
        ChangeRequestSnapshot {
            status: status(|s| {
                s.checks_state = CheckState::Failed;
                s.checks = vec![CheckItem {
                    url: Some(check_url.into()),
                    ..check("99", "ci", CheckState::Failed)
                }];
            }),
            activity: vec![Activity {
                id: "review-1".into(),
                kind: ActivityKind::Review,
                url: review.clone(),
                updated_at: None,
                message: None,
            }],
        },
    )
    .await;
    h.update(
        GITLAB,
        snap(status(|s| s.state = ChangeRequestState::Merged)),
    )
    .await;
    advance(Duration::from_secs(10)).await;
    assert!(h.agents.queued().is_empty());

    let (agents, store) = h.crash();
    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(3)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert!(texts_for(&turns, "first")[0].contains(check_url));
    assert!(texts_for(&turns, "first")[0].contains(&review));
    assert!(texts_for(&turns, "second")[0].contains("Change request merged."));
    let saved = lock(&store.records).clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].group.url, URL);
    assert_eq!(saved[0].pending_digest, None);

    // A later restart does not repeat them.
    h.w.close().await;
    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(32)).await;
    assert!(h.agents.dispatch().is_empty());
    Ok(())
}

/// TS: "deduplicates a recovered digest when a crash happened after enqueue
/// and before clearing disk" and "does not repeat a digest after restart when
/// dispatch completed before clearing pendingDigest on disk".
#[tokio::test(start_paused = true)]
async fn a_digest_queued_before_a_crash_is_not_queued_again() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.update(URL, snap(status(|s| s.checks_state = CheckState::Passed)))
        .await;
    let before_handoff = lock(&h.store.records).clone();
    assert!(before_handoff[0].pending_digest.is_some());
    advance(Duration::from_secs(32)).await;
    assert_eq!(h.agents.dispatch().len(), 1);
    let (agents, store) = h.crash();
    // The write that cleared the digest was lost.
    *lock(&store.records) = before_handoff;

    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(32)).await;
    assert!(h.agents.dispatch().is_empty());
    assert_eq!(lock(&store.records)[0].pending_digest, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn withdrawn_and_archived_digests_are_not_recovered() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    for a in ["withdrawn", "archived-offline", "active"] {
        h.w.subscribe(a, URL).await?;
    }
    h.update(URL, snap(status(|s| s.state = ChangeRequestState::Merged)))
        .await;
    h.w.unsubscribe("withdrawn", URL).await?;
    let (agents, store) = h.crash();
    lock(&agents.inactive).insert("archived-offline".into());
    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(3)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].agent, "active");
    assert!(turns[0].text.contains("Change request merged."));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_reopened_change_request_keeps_the_earlier_close_update() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("agent-a", URL).await?;
    h.update(URL, snap(status(|s| s.state = ChangeRequestState::Closed)))
        .await;
    assert!(!h.w.observing(URL).await);
    h.w.subscribe("agent-b", URL).await?;
    h.update(URL, snap(status(|s| s.checks_state = CheckState::Passed)))
        .await;
    h.w.unsubscribe("agent-b", URL).await?;
    let (agents, store) = h.crash();
    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(3)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].agent, "agent-a");
    assert!(turns[0].text.contains("Change request closed."));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn digests_that_cannot_be_queued_at_close_stay_saved() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("first", URL).await?;
    h.update(URL, snap(status(|s| s.checks_state = CheckState::Passed)))
        .await;
    h.agents.closed.store(true, Ordering::SeqCst);
    h.w.close().await;
    assert!(h.agents.queued().is_empty());
    let (agents, store) = (h.agents.clone(), h.store.clone());
    agents.closed.store(false, Ordering::SeqCst);
    let h = harness(&agents, &store);
    h.w.start().await;
    advance(Duration::from_secs(3)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].text.contains("Checks passed on aaa."));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_recovered_digest_for_an_unknown_forge_is_retried() -> anyhow::Result<()> {
    let unknown = "https://future.example.com/team/repo/cr/5";
    let store = Arc::new(MemStore::default());
    *lock(&store.records) = vec![Record {
        group: Group {
            forge: "futureforge".into(),
            url: unknown.into(),
            snapshot: initial(),
            seen_activity: vec![],
            activity_updated_at: Revisions::new(),
            watchers: vec![Watcher {
                agent_id: "future-agent".into(),
                started_at: None,
            }],
        },
        pending_digest: Some(PendingDigest {
            id: "future-digest-1".into(),
            recipients: vec![Recipient {
                agent_id: "future-agent".into(),
                events: vec!["Checks passed on aaa.".into()],
            }],
        }),
    }];
    let agents = Arc::new(FakeAgents::default());
    agents.fail_enqueues.store(1, Ordering::SeqCst);
    let h = harness(&agents, &store);
    h.w.start().await;
    assert!(h.agents.queued().is_empty());
    advance(Duration::from_secs(31)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].text.contains("Checks passed on aaa."));
    let saved = lock(&store.records).clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].group.forge, "futureforge");
    assert_eq!(saved[0].pending_digest, None);
    Ok(())
}

/// TS 229e1bd7f: "wakes the owner once for an edited summary and preserves
/// revisions across restart".
#[tokio::test(start_paused = true)]
async fn an_edited_comment_wakes_once_and_its_revision_survives_a_restart() -> anyhow::Result<()> {
    let comment = |at: &str| ChangeRequestSnapshot {
        status: initial(),
        activity: vec![Activity {
            id: "summary".into(),
            kind: ActivityKind::Comment,
            url: format!("{URL}#issuecomment-1"),
            updated_at: Some(at.into()),
            message: None,
        }],
    };
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("owner", URL).await?;
    h.update(URL, comment("2026-11-27T10:00:00Z")).await;
    advance(Duration::from_secs(32)).await;
    h.agents.dispatch();
    h.update(URL, comment("2026-11-27T11:00:00Z")).await;
    h.update(URL, comment("2026-11-27T11:00:00Z")).await;
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].text.matches("Updated comment:").count(), 1);
    assert!(
        turns[0]
            .text
            .contains(&format!("Updated comment: {URL}#issuecomment-1"))
    );
    h.w.close().await;

    let h = harness(&h.agents, &h.store);
    h.w.start().await;
    for at in [
        "2026-11-27T11:00:00Z",
        "2026-11-27T10:00:00Z",
        "2026-11-27T11:00:00Z",
    ] {
        h.update(URL, comment(at)).await;
    }
    advance(Duration::from_secs(32)).await;
    assert!(h.agents.dispatch().is_empty());
    h.update(URL, comment("2026-11-27T12:00:00Z")).await;
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].text.contains("Updated comment:"));
    Ok(())
}

/// TS c598ffd59, through the service: one wake for the failure, one when the
/// rest settle, none for a repeat.
#[tokio::test(start_paused = true)]
async fn settling_with_failures_wakes_the_watcher_once() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("agent-1", URL).await?;
    let partial = status(|s| {
        s.checks_state = CheckState::Failed;
        s.checks = vec![
            check("1", "lint", CheckState::Failed),
            check("2", "build", CheckState::Pending),
        ];
    });
    let settled = status(|s| {
        s.checks_state = CheckState::Failed;
        s.checks = vec![
            check("1", "lint", CheckState::Failed),
            check("2", "build", CheckState::Passed),
        ];
    });
    h.update(URL, snap(partial)).await;
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert!(turns[0].text.contains("Check failed on aaa: \"lint\""));
    h.update(URL, snap(settled.clone())).await;
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert!(
        turns[0]
            .text
            .contains("Checks settled with failures on aaa.")
    );
    assert!(!turns[0].text.contains("Check failed"));
    h.update(URL, snap(settled)).await;
    advance(Duration::from_secs(32)).await;
    assert!(h.agents.dispatch().is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn watches_recover_even_when_pruning_cannot_be_written() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("archived", URL).await?;
    h.w.subscribe("active", URL).await?;
    h.w.close().await;
    let stored = lock(&h.store.records).clone();
    lock(&h.agents.inactive).insert("archived".into());
    h.store.fail.store(true, Ordering::SeqCst);
    let h = harness(&h.agents, &h.store);
    h.w.start().await;
    assert_eq!(h.w.list().await, [("active".to_string(), URL.to_string())]);
    assert!(!h.w.unsubscribe("archived", URL).await?.removed);
    // A write still fails, but the watch the agent already has answers.
    assert!(h.w.subscribe("active", URL).await?.subscribed);
    assert_eq!(*lock(&h.store.records), stored);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn unknown_forges_are_kept_and_watches_are_saved_with_their_forge() -> anyhow::Result<()> {
    let future = Record {
        group: Group {
            forge: "futureforge".into(),
            url: "https://future.example.com/team/repo/cr/5".into(),
            snapshot: initial(),
            seen_activity: vec![],
            activity_updated_at: Revisions::new(),
            watchers: vec![Watcher {
                agent_id: "future-agent".into(),
                started_at: Some(1),
            }],
        },
        pending_digest: None,
    };
    let store = Arc::new(MemStore::default());
    *lock(&store.records) = vec![future.clone()];
    let h = harness(&Arc::default(), &store);
    h.w.start().await;
    h.w.subscribe("agent-1", URL).await?;
    h.w.subscribe("agent-1", GITLAB).await?;
    assert!(h.w.observing(URL).await && h.w.observing(GITLAB).await);
    let forges: Vec<(String, String)> = lock(&store.records)
        .iter()
        .map(|r| (r.group.forge.clone(), r.group.url.clone()))
        .collect();
    assert_eq!(
        forges,
        [
            ("github".to_string(), URL.to_string()),
            ("gitlab".into(), GITLAB.into()),
            ("futureforge".into(), future.group.url.clone()),
        ]
    );
    assert_eq!(
        h.w.unsubscribe("agent-1", &format!("{URL}/")).await?,
        Unsubscribed {
            url: URL.into(),
            removed: true
        }
    );
    assert!(lock(&store.records).contains(&future));
    // A forge's own approval line is sent as is.
    let note = format!("Merge request approved by @alice (1/1 approvals): {GITLAB}#note_77");
    h.update(
        GITLAB,
        ChangeRequestSnapshot {
            status: initial(),
            activity: vec![Activity {
                id: "approval-note:77".into(),
                kind: ActivityKind::Approval,
                url: format!("{GITLAB}#note_77"),
                updated_at: None,
                message: Some(note.clone()),
            }],
        },
    )
    .await;
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].text.contains(&note));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn archiving_an_agent_ends_its_watches_and_drops_its_updates() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    h.w.subscribe("gone", URL).await?;
    h.w.subscribe("stays", URL).await?;
    h.update(URL, snap(status(|s| s.checks_state = CheckState::Passed)))
        .await;
    h.w.archive("gone").await?;
    assert_eq!(h.w.list().await, [("stays".to_string(), URL.to_string())]);
    advance(Duration::from_secs(32)).await;
    let turns = h.agents.dispatch();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].agent, "stays");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn subscribe_refuses_unsupported_urls_and_a_closed_service() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    // An unsupported URL is refused before any read.
    let bad = h.w.subscribe("a", "https://example.com/o/r/issues/1").await;
    assert_eq!(bad.err().map(|e| e.code), Some("bad_request".to_string()));
    let r = h.w.subscribe("a", &format!("{URL}/")).await?;
    assert_eq!(r.url, URL);
    assert!(r.subscribed && !r.stale);
    h.w.close().await;
    let refused = h.w.subscribe("b", URL).await;
    assert_eq!(
        refused.err().map(|e| e.code),
        Some("unavailable".to_string())
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn concurrent_subscribers_share_the_first_read_and_poller() -> anyhow::Result<()> {
    let h = fresh();
    h.w.start().await;
    let (a, b) = tokio::join!(h.w.subscribe("first", URL), h.w.subscribe("second", URL));
    assert!(a?.subscribed && b?.subscribed);
    assert_eq!(h.reads.load(Ordering::SeqCst), 1);
    advance(EVERY + Duration::from_secs(1)).await;
    assert_eq!(h.reads.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn withdrawing_after_a_failed_rewrite_clears_the_saved_terminal_digest() -> anyhow::Result<()>
{
    for at_start in [false, true] {
        let h = fresh();
        h.w.start().await;
        h.w.subscribe("first", URL).await?;
        h.update(URL, snap(status(|s| s.state = ChangeRequestState::Closed)))
            .await;
        h.store.fail.store(true, Ordering::SeqCst);
        let h = if at_start {
            let (agents, store) = h.crash();
            let restored = harness(&agents, &store);
            restored.w.start().await;
            restored
        } else {
            advance(Duration::from_secs(32)).await;
            h
        };
        assert_eq!(h.agents.queued().len(), 1);
        assert_eq!(lock(&h.store.records).len(), 1);
        h.store.fail.store(false, Ordering::SeqCst);
        assert!(h.w.unsubscribe("first", URL).await?.removed);
        assert!(lock(&h.store.records).is_empty());
        assert!(h.agents.queued().is_empty());
    }
    Ok(())
}
