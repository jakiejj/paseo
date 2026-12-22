//! Change-request watches: an agent subscribes to a pull request (or another
//! forge's change request) and gets its check failures, passing checks,
//! comments, reviews and closure as queued messages (TS
//! `change-request-watches`).
//!
//! One poller per change request serves every agent watching it. Updates
//! for each agent coalesce for [`DIGEST_WINDOW`] into one message, queued
//! through the agent's normal queue (sent once its turn ends). The watches
//! and every buffered digest are saved on each change, so a restart, or a
//! crash mid-window, resumes them: a recovered digest is queued at start.
//! Each digest is queued with an `op` key, so one queued before a crash is
//! not queued again after it.

pub mod describe;
pub mod github;
pub mod source;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use paseo_core::agent_api::AgentApi;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Permission, Registry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use describe::{collect_revisions, describe};
use source::{
    ChangeRequestSnapshot, ChangeRequestState, ChangeRequestStatus, CheckItem, CheckState,
    Revisions, Router,
};
pub use store::{SqliteStore, WaitSource};

/// How long updates for one change request coalesce before they are queued.
pub const DIGEST_WINDOW: Duration = Duration::from_secs(30);
/// Longest wait between polls after repeated read failures.
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(300);
/// The `sender` of a queued update: `change-request:<url>`.
const SENDER_PREFIX: &str = "change-request:";

// ---------------------------------------------------------------- records

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watcher {
    pub agent_id: String,
    /// Unix ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
}

/// One watched change request: the baseline its updates are measured from
/// and the agents watching it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub forge: String,
    pub url: String,
    pub snapshot: ChangeRequestStatus,
    pub seen_activity: Vec<String>,
    #[serde(default)]
    pub activity_updated_at: Revisions,
    pub watchers: Vec<Watcher>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipient {
    pub agent_id: String,
    pub events: Vec<String>,
}

/// A digest buffered but not queued yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDigest {
    pub id: String,
    pub recipients: Vec<Recipient>,
}

/// What the store keeps per change request: a watched group, a group whose
/// watchers all left while its digest waits (`watchers` empty), or both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub group: Group,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_digest: Option<PendingDigest>,
}

/// Where the records live: rewritten whole on each change, as TS rewrites
/// its file.
#[async_trait]
pub trait WatchStore: Send + Sync {
    async fn load(&self) -> ApiResult<Vec<Record>>;
    async fn save(&self, records: &[Record]) -> ApiResult<()>;
}

/// The agents a watch talks to.
#[async_trait]
pub trait WatchHost: Send + Sync {
    /// Not archived (and known).
    async fn is_active(&self, agent_id: &str) -> bool;
    /// Queue `text` for the agent through its normal queue. A retry with the
    /// same `op` returns without queueing again.
    async fn enqueue(&self, agent_id: &str, url: &str, op: &str, text: &str) -> ApiResult<()>;
    /// Drop the agent's queued updates whose URL `matches`; the first such URL.
    async fn withdraw(
        &self,
        agent_id: &str,
        matches: &(dyn for<'a> Fn(&'a str) -> bool + Sync),
    ) -> Option<String>;
}

/// `change_request.subscribe`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Subscribed {
    pub url: String,
    pub state: ChangeRequestState,
    pub head_sha: String,
    pub checks_state: CheckState,
    pub checks: Vec<CheckItem>,
    pub review_decision: Option<String>,
    /// `false` when the change request is already merged or closed.
    pub subscribed: bool,
    /// The last stored status is shown because a fresh read is pending or failed.
    pub stale: bool,
}

/// `change_request.unsubscribe`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Unsubscribed {
    pub url: String,
    /// A watch or unsent updates were removed.
    pub removed: bool,
}

// ---------------------------------------------------------------- state

#[derive(Clone)]
struct Window {
    id: String,
    due: Instant,
    recipients: Vec<(String, Vec<String>)>,
    /// The watch baseline, so the digest stays durable after every watcher left.
    group: Group,
    /// Which timer may hand it off.
    generation: u64,
}

struct Observation {
    id: u64,
    cancel: CancellationToken,
    /// The initial read is pending or the latest read failed.
    stale: bool,
}

type InitialRead = tokio::sync::OnceCell<ApiResult<ChangeRequestSnapshot>>;

#[derive(Default)]
struct State {
    groups: Vec<Group>,
    /// Restored watches whose forge this host has no source for: kept as is.
    unrestored: Vec<Group>,
    windows: Vec<(String, Window)>,
    observations: HashMap<String, Observation>,
    // Concurrent first subscriptions share the same read without blocking other URLs.
    starting: HashMap<String, Weak<InitialRead>>,
    /// Handed-off digests still on disk because clearing them failed; the
    /// next write rewrites them.
    stale_digest_urls: HashSet<String>,
    closed: bool,
    recovery_error: Option<String>,
    next_id: u64,
}

impl State {
    fn group(&self, url: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.url == url)
    }
    fn window(&self, url: &str) -> Option<&Window> {
        self.windows.iter().find(|(u, _)| u == url).map(|(_, w)| w)
    }
    fn next(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

fn upsert<T>(items: &mut Vec<T>, item: T, same: impl Fn(&T) -> bool) {
    match items.iter_mut().find(|i| same(i)) {
        Some(slot) => *slot = item,
        None => items.push(item),
    }
}

fn digest_op(digest_id: &str, agent_id: &str) -> String {
    format!("change-request-digest:{digest_id}:{agent_id}")
}

fn digest_text(url: &str, events: &[String]) -> String {
    let mut lines = vec![format!("Paseo change request update for {url}")];
    lines.extend(events.iter().cloned());
    lines.join("\n")
}

fn build_records(
    groups: &[Group],
    unrestored: &[Group],
    windows: &[(String, Window)],
) -> Vec<Record> {
    let digest = |url: &str| {
        windows
            .iter()
            .find(|(u, w)| u == url && !w.recipients.is_empty())
            .map(|(_, w)| PendingDigest {
                id: w.id.clone(),
                recipients: w
                    .recipients
                    .iter()
                    .map(|(agent_id, events)| Recipient {
                        agent_id: agent_id.clone(),
                        events: events.clone(),
                    })
                    .collect(),
            })
    };
    let mut records = Vec::new();
    let mut persisted = HashSet::new();
    for g in groups
        .iter()
        .filter(|g| !g.watchers.is_empty())
        .chain(unrestored)
    {
        persisted.insert(g.url.clone());
        records.push(Record {
            group: g.clone(),
            pending_digest: digest(&g.url),
        });
    }
    for (url, w) in windows {
        if w.recipients.is_empty() || persisted.contains(url) {
            continue;
        }
        records.push(Record {
            group: Group {
                watchers: Vec::new(),
                ..w.group.clone()
            },
            pending_digest: digest(url),
        });
    }
    records
}

/// Add `changes` for each watcher to the digest open for the change request,
/// or start a new one.
fn next_window(
    active: Option<&Window>,
    reuse: bool,
    group: &Group,
    watchers: &[Watcher],
    changes: &[String],
) -> Window {
    let mut recipients = active.map(|w| w.recipients.clone()).unwrap_or_default();
    for w in watchers {
        match recipients.iter_mut().find(|(a, _)| *a == w.agent_id) {
            Some((_, events)) => events.extend(changes.iter().cloned()),
            None => recipients.push((w.agent_id.clone(), changes.to_vec())),
        }
    }
    let (id, due) = match active {
        Some(w) if reuse => (w.id.clone(), w.due),
        _ => (new_id("crd"), Instant::now() + DIGEST_WINDOW),
    };
    Window {
        id,
        due,
        recipients,
        group: Group {
            watchers: Vec::new(),
            ..group.clone()
        },
        generation: 0,
    }
}

// ---------------------------------------------------------------- service

pub struct Watches {
    router: Router,
    host: Arc<dyn WatchHost>,
    store: Arc<dyn WatchStore>,
    poll_every: Duration,
    cancel: CancellationToken,
    st: Mutex<State>,
    me: Weak<Watches>,
}

impl Watches {
    pub fn new(
        router: Router,
        host: Arc<dyn WatchHost>,
        store: Arc<dyn WatchStore>,
        poll_every: Duration,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            router,
            host,
            store,
            poll_every,
            cancel,
            st: Mutex::default(),
            me: me.clone(),
        })
    }

    /// Commit group and window changes: write them, then apply them. A
    /// failed write changes nothing.
    async fn commit(
        &self,
        st: &mut State,
        updates: Vec<Group>,
        window_updates: Vec<(String, Option<Window>)>,
    ) -> ApiResult<()> {
        let mut groups = st.groups.clone();
        for g in &updates {
            upsert(&mut groups, g.clone(), |x| x.url == g.url);
        }
        let mut windows = st.windows.clone();
        for (url, w) in &window_updates {
            match w {
                Some(w) if !w.recipients.is_empty() => {
                    upsert(&mut windows, (url.clone(), w.clone()), |(u, _)| u == url)
                }
                _ => windows.retain(|(u, _)| u != url),
            }
        }
        self.store
            .save(&build_records(&groups, &st.unrestored, &windows))
            .await?;
        st.stale_digest_urls.clear();
        for g in updates {
            if g.watchers.is_empty() {
                let url = g.url.clone();
                st.groups.retain(|x| x.url != url);
                stop_observing(st, &url);
            } else {
                let url = g.url.clone();
                upsert(&mut st.groups, g, |x| x.url == url);
            }
        }
        for (url, w) in window_updates {
            match w {
                Some(mut w) if !w.recipients.is_empty() => {
                    w.generation = st.next();
                    let (due, generation) = (w.due, w.generation);
                    upsert(&mut st.windows, (url.clone(), w), |(u, _)| *u == url);
                    self.schedule(&url, due, generation);
                }
                _ => st.windows.retain(|(u, _)| *u != url),
            }
        }
        Ok(())
    }

    /// Hand the window off when it is due, unless it changed since.
    fn schedule(&self, url: &str, due: Instant, generation: u64) {
        let me = self.me.clone();
        let url = url.to_string();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep_until(due) => {}
            }
            let Some(me) = me.upgrade() else { return };
            let mut st = me.st.lock().await;
            if st.closed || st.window(&url).is_none_or(|w| w.generation != generation) {
                return;
            }
            me.hand_off(&mut st, &url).await;
        });
    }

    /// Queue each recipient's events; `(handled, failed)`. An agent that is
    /// no longer active is dropped instead of retried.
    async fn enqueue_recipients(
        &self,
        url: &str,
        digest_id: &str,
        recipients: &[(String, Vec<String>)],
    ) -> (usize, Vec<(String, Vec<String>)>) {
        let mut handled = 0;
        let mut failed = Vec::new();
        for (agent_id, events) in recipients {
            if events.is_empty() {
                continue;
            }
            let op = digest_op(digest_id, agent_id);
            match self
                .host
                .enqueue(agent_id, url, &op, &digest_text(url, events))
                .await
            {
                Ok(()) => handled += 1,
                Err(_) if !self.host.is_active(agent_id).await => {
                    tracing::debug!(
                        agent_id,
                        url,
                        "change request update for an inactive agent dropped"
                    );
                    handled += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        agent_id,
                        url,
                        "could not queue change request update: {}",
                        e.message
                    );
                    failed.push((agent_id.clone(), events.clone()));
                }
            }
        }
        (handled, failed)
    }

    /// Queue a window's digests; keeps the failed ones for a retry. Whether
    /// anything changed.
    async fn flush_window(&self, st: &mut State, url: &str, reschedule: bool) -> bool {
        let Some(w) = st.window(url).cloned() else {
            return false;
        };
        let (handled, failed) = self.enqueue_recipients(url, &w.id, &w.recipients).await;
        if failed.is_empty() {
            st.windows.retain(|(u, _)| u != url);
            return true;
        }
        let generation = st.next();
        let closed = st.closed;
        if let Some((_, slot)) = st.windows.iter_mut().find(|(u, _)| u == url) {
            slot.recipients = failed;
            if handled > 0 {
                // Rotate the digest id so the recipients already queued do not
                // collide with a retry that more events joined.
                slot.id = new_id("crd");
            }
            if reschedule && !closed {
                slot.due = Instant::now() + DIGEST_WINDOW;
                slot.generation = generation;
                let due = slot.due;
                self.schedule(url, due, generation);
            }
        }
        handled > 0
    }

    async fn persist_flushed(&self, st: &mut State, urls: &[String], what: &str) {
        let records = build_records(&st.groups, &st.unrestored, &st.windows);
        match self.store.save(&records).await {
            Ok(()) => st.stale_digest_urls.clear(),
            Err(e) => {
                st.stale_digest_urls.extend(urls.iter().cloned());
                tracing::warn!("{what}: {}", e.message);
            }
        }
    }

    async fn hand_off(&self, st: &mut State, url: &str) {
        if self.flush_window(st, url, true).await {
            self.persist_flushed(
                st,
                &[url.to_string()],
                "could not save a change request digest handoff",
            )
            .await;
        }
    }

    async fn flush_all(&self, st: &mut State) {
        if st.windows.is_empty() && st.stale_digest_urls.is_empty() {
            return;
        }
        let mut flushed = Vec::new();
        let urls: Vec<String> = st.windows.iter().map(|(u, _)| u.clone()).collect();
        for url in urls {
            if self.flush_window(st, &url, false).await {
                flushed.push(url);
            }
        }
        if !flushed.is_empty() || !st.stale_digest_urls.is_empty() {
            self.persist_flushed(
                st,
                &flushed,
                "could not save the change request digest flush",
            )
            .await;
        }
    }

    /// The agent's buffered events for matching URLs, removed: the window
    /// updates and the first URL.
    fn window_withdrawals(
        st: &State,
        agent_id: &str,
        matches: &dyn Fn(&str) -> bool,
    ) -> (Vec<(String, Option<Window>)>, Option<String>) {
        let mut updates = Vec::new();
        let mut first = None;
        for (url, w) in &st.windows {
            if !matches(url) || !w.recipients.iter().any(|(a, _)| a == agent_id) {
                continue;
            }
            first.get_or_insert_with(|| url.clone());
            let mut next = w.clone();
            next.recipients.retain(|(a, _)| a != agent_id);
            updates.push((url.clone(), (!next.recipients.is_empty()).then_some(next)));
        }
        (updates, first)
    }

    // ------------------------------------------------------------ polling

    fn observe(&self, st: &mut State, forge: &str, url: &str, first_delay: Duration) {
        if st.observations.contains_key(url) {
            return;
        }
        let Some(source) = self.router.source(forge).cloned() else {
            tracing::warn!(
                forge,
                url,
                "change request watches are not supported for this forge"
            );
            return;
        };
        let id = st.next();
        let cancel = self.cancel.child_token();
        st.observations.insert(
            url.to_string(),
            Observation {
                id,
                cancel: cancel.clone(),
                stale: true,
            },
        );
        let me = self.me.clone();
        let url = url.to_string();
        let every = self.poll_every;
        tokio::spawn(async move {
            let mut delay = first_delay;
            let mut errors = 0u32;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                let Some(watches) = me.upgrade() else { return };
                let known = {
                    let st = watches.st.lock().await;
                    st.group(&url)
                        .map(|g| g.activity_updated_at.clone())
                        .unwrap_or_default()
                };
                let read = tokio::select! {
                    _ = cancel.cancelled() => return,
                    r = source.read(&url, &known) => r,
                };
                match read {
                    Ok(snapshot) => {
                        errors = 0;
                        delay = every;
                        watches.apply(&url, Some(id), snapshot).await;
                    }
                    Err(e) => {
                        errors = errors.saturating_add(1);
                        delay = every
                            .saturating_mul(2u32.saturating_pow(errors - 1))
                            .min(MAX_ERROR_BACKOFF.max(every));
                        let mut st = watches.st.lock().await;
                        if let Some(o) = st.observations.get_mut(&url).filter(|o| o.id == id) {
                            if !o.stale {
                                tracing::warn!(
                                    url,
                                    "change request observation became stale: {}",
                                    e.message
                                );
                            }
                            o.stale = true;
                        }
                        tracing::debug!(url, "change request read failed: {}", e.message);
                    }
                }
            }
        });
    }

    /// A new read of a watched change request (from its poller; tests call
    /// it directly with `observation: None`).
    pub(crate) async fn apply(
        &self,
        url: &str,
        observation: Option<u64>,
        snapshot: ChangeRequestSnapshot,
    ) {
        let mut st = self.st.lock().await;
        if st.closed
            || !st
                .observations
                .get(url)
                .is_some_and(|o| observation.is_none_or(|id| o.id == id))
        {
            return;
        }
        let mark_fresh = |st: &mut State| {
            if let Some(o) = st.observations.get_mut(url) {
                o.stale = false;
            }
        };
        let Some(group) = st.group(url).cloned() else {
            mark_fresh(&mut st);
            return;
        };
        let update = describe(
            url,
            &group.snapshot,
            &group.seen_activity,
            &group.activity_updated_at,
            &snapshot,
        );
        let status = snapshot.status;
        if update.changes.is_empty() {
            if status != group.snapshot {
                let next = Group {
                    snapshot: status,
                    ..group
                };
                if let Err(e) = self.commit(&mut st, vec![next], vec![]).await {
                    tracing::warn!(url, "could not save a change request status: {}", e.message);
                    return;
                }
            }
            mark_fresh(&mut st);
            return;
        }
        let now = Instant::now();
        let overdue = st.window(url).is_some_and(|w| now >= w.due);
        if overdue {
            self.hand_off(&mut st, url).await;
        }
        let open = status.state == ChangeRequestState::Open;
        let next = Group {
            snapshot: status,
            seen_activity: update.seen_activity,
            activity_updated_at: update.activity_updated_at,
            watchers: if open {
                group.watchers.clone()
            } else {
                Vec::new()
            },
            ..group.clone()
        };
        let active = st.window(url).cloned();
        let window = next_window(
            active.as_ref(),
            active.is_some() && !overdue,
            &next,
            &group.watchers,
            &update.changes,
        );
        if let Err(e) = self
            .commit(&mut st, vec![next], vec![(url.to_string(), Some(window))])
            .await
        {
            tracing::warn!(url, "could not save change request updates: {}", e.message);
            return;
        }
        mark_fresh(&mut st);
    }

    // ------------------------------------------------------------ API

    /// The watched change request `input` names, by its URL or any form its
    /// forge resolves to it.
    fn match_active(&self, st: &State, input: &str) -> Option<String> {
        let trimmed = input.trim();
        if st.group(trimmed).is_some() {
            return Some(trimmed.to_string());
        }
        let mut tried = HashSet::new();
        for g in &st.groups {
            if !tried.insert(g.forge.as_str()) {
                continue;
            }
            let canonical = self
                .router
                .source(&g.forge)
                .and_then(|s| s.resolve(trimmed));
            if let Some(found) = canonical.as_deref().and_then(|c| st.group(c)) {
                if found.forge == g.forge {
                    return Some(found.url.clone());
                }
            }
        }
        None
    }

    fn check_open(st: &State) -> ApiResult<()> {
        if st.closed {
            return Err(ApiError::unavailable("Change request watches are closed"));
        }
        if let Some(e) = &st.recovery_error {
            return Err(ApiError::unavailable(format!(
                "Change request watches could not recover: {e}"
            )));
        }
        Ok(())
    }

    /// Watch `input` for `agent_id`: the current status, and future updates
    /// queued after the agent's turn.
    pub async fn subscribe(&self, agent_id: &str, input: &str) -> ApiResult<Subscribed> {
        {
            let mut st = self.st.lock().await;
            Self::check_open(&st)?;
            if let Some(url) = self.match_active(&st, input) {
                return self.subscribe_existing(&mut st, agent_id, &url).await;
            }
        }
        let (forge, url) = self.router.resolve(input)?;
        let source = self.router.source(&forge).cloned().ok_or_else(|| {
            ApiError::bad_request(format!(
                "Change request watches are not supported for {forge}."
            ))
        })?;
        let initial = {
            let mut st = self.st.lock().await;
            Self::check_open(&st)?;
            if st.group(&url).is_some() {
                return self.subscribe_existing(&mut st, agent_id, &url).await;
            }
            st.starting.retain(|_, cell| cell.strong_count() > 0);
            let entry = st.starting.entry(url.clone()).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let cell = Arc::new(tokio::sync::OnceCell::new());
                *entry = Arc::downgrade(&cell);
                cell
            })
        };
        let read = initial
            .get_or_init(|| async { source.read(&url, &Revisions::new()).await })
            .await
            .clone()?;
        let mut st = self.st.lock().await;
        Self::check_open(&st)?;
        if st.group(&url).is_some() {
            return self.subscribe_existing(&mut st, agent_id, &url).await;
        }
        self.subscribe_new(&mut st, agent_id, &forge, &url, read)
            .await
    }

    async fn subscribe_existing(
        &self,
        st: &mut State,
        agent_id: &str,
        url: &str,
    ) -> ApiResult<Subscribed> {
        if !self.host.is_active(agent_id).await {
            return Err(ApiError::failed_precondition("Agent is no longer active"));
        }
        let Some(group) = st.group(url).cloned() else {
            return Err(ApiError::unavailable("The watch ended; try again"));
        };
        if !group.watchers.iter().any(|w| w.agent_id == agent_id) {
            let mut next = group.clone();
            next.watchers.push(Watcher {
                agent_id: agent_id.to_string(),
                started_at: Some(now_ms()),
            });
            self.commit(st, vec![next], vec![]).await?;
        }
        let stale = st.observations.get(url).is_none_or(|o| o.stale);
        Ok(answer(url, &group.snapshot, true, stale))
    }

    async fn subscribe_new(
        &self,
        st: &mut State,
        agent_id: &str,
        forge: &str,
        url: &str,
        read: ChangeRequestSnapshot,
    ) -> ApiResult<Subscribed> {
        if !self.host.is_active(agent_id).await {
            return Err(ApiError::failed_precondition("Agent is no longer active"));
        }
        let open = read.status.state == ChangeRequestState::Open;
        if open {
            let group = Group {
                forge: forge.to_string(),
                url: url.to_string(),
                snapshot: read.status.clone(),
                seen_activity: read.activity.iter().map(|a| a.id.clone()).collect(),
                activity_updated_at: collect_revisions(&read.activity),
                watchers: vec![Watcher {
                    agent_id: agent_id.to_string(),
                    started_at: Some(now_ms()),
                }],
            };
            self.commit(st, vec![group], vec![]).await?;
            self.observe(st, forge, url, self.poll_every);
            if let Some(o) = st.observations.get_mut(url) {
                o.stale = false;
            }
        }
        Ok(answer(url, &read.status, open, false))
    }

    /// Stop `agent_id`'s watch of `input` and drop its unsent updates.
    pub async fn unsubscribe(&self, agent_id: &str, input: &str) -> ApiResult<Unsubscribed> {
        {
            let mut st = self.st.lock().await;
            if let Some(url) = self.match_active(&st, input) {
                return self.unsubscribe_url(&mut st, agent_id, &url).await;
            }
            if let Some(url) = self.withdraw_by_input(&mut st, agent_id, input).await? {
                return Ok(Unsubscribed { url, removed: true });
            }
        }
        let (_, url) = self.router.resolve(input)?;
        let mut st = self.st.lock().await;
        self.unsubscribe_url(&mut st, agent_id, &url).await
    }

    /// Unsent updates for a change request no longer watched (it closed, or
    /// the agent's watch ended), matched by the URL as given or as any
    /// source resolves it, without a network probe.
    async fn withdraw_by_input(
        &self,
        st: &mut State,
        agent_id: &str,
        input: &str,
    ) -> ApiResult<Option<String>> {
        let trimmed = input.trim().to_string();
        let mut candidates: HashSet<String> = HashSet::from([trimmed.clone()]);
        for (_, s) in self.router.sources() {
            if let Some(c) = s.resolve(&trimmed) {
                candidates.insert(c);
            }
        }
        let matches = |u: &str| candidates.contains(u);
        let (updates, withdrawn) = Self::window_withdrawals(st, agent_id, &matches);
        if !updates.is_empty() || st.stale_digest_urls.iter().any(|u| matches(u)) {
            self.commit(st, vec![], updates).await?;
        }
        let queued = self.host.withdraw(agent_id, &matches).await;
        Ok(withdrawn.or(queued))
    }

    async fn unsubscribe_url(
        &self,
        st: &mut State,
        agent_id: &str,
        url: &str,
    ) -> ApiResult<Unsubscribed> {
        let group = st.group(url).cloned();
        let watching = group
            .as_ref()
            .is_some_and(|g| g.watchers.iter().any(|w| w.agent_id == agent_id));
        let group_updates: Vec<Group> = group
            .filter(|_| watching)
            .map(|mut g| {
                g.watchers.retain(|w| w.agent_id != agent_id);
                g
            })
            .into_iter()
            .collect();
        let same = |u: &str| u == url;
        let (window_updates, withdrawn) = Self::window_withdrawals(st, agent_id, &same);
        if !group_updates.is_empty()
            || !window_updates.is_empty()
            || st.stale_digest_urls.contains(url)
        {
            self.commit(st, group_updates, window_updates).await?;
        }
        let queued = self.host.withdraw(agent_id, &same).await;
        Ok(Unsubscribed {
            url: url.to_string(),
            removed: watching || withdrawn.is_some() || queued.is_some(),
        })
    }

    /// The agent was archived: end its watches and drop its unsent updates.
    pub async fn archive(&self, agent_id: &str) -> ApiResult<()> {
        let mut st = self.st.lock().await;
        if st.closed {
            return Ok(());
        }
        let updates: Vec<Group> = st
            .groups
            .iter()
            .filter(|g| g.watchers.iter().any(|w| w.agent_id == agent_id))
            .map(|g| {
                let mut g = g.clone();
                g.watchers.retain(|w| w.agent_id != agent_id);
                g
            })
            .collect();
        let (window_updates, _) = Self::window_withdrawals(&st, agent_id, &|_| true);
        if !updates.is_empty() || !window_updates.is_empty() || !st.stale_digest_urls.is_empty() {
            self.commit(&mut st, updates, window_updates).await?;
        }
        self.host.withdraw(agent_id, &|_| true).await;
        Ok(())
    }

    /// Restore the saved watches: queue the digests a restart interrupted,
    /// drop archived agents, and start polling.
    pub async fn start(&self) {
        let mut st = self.st.lock().await;
        let records = match self.store.load().await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("could not recover change request watches: {}", e.message);
                st.recovery_error = Some(e.message);
                return;
            }
        };
        let mut active_cache: HashMap<String, bool> = HashMap::new();
        let mut dirty = false;
        let mut active = Vec::new();
        let mut recovered: Vec<(String, Window)> = Vec::new();
        let mut flushed = Vec::new();
        for Record {
            group,
            pending_digest,
        } in records
        {
            let mut watchers = Vec::new();
            if group.snapshot.state == ChangeRequestState::Open {
                for w in &group.watchers {
                    if self.cached_active(&mut active_cache, &w.agent_id).await {
                        watchers.push(w.clone());
                    }
                }
            }
            dirty |= group.snapshot.state != ChangeRequestState::Open
                || watchers.len() != group.watchers.len();
            if let Some(digest) = pending_digest {
                let mut recipients = Vec::new();
                let mut changed = false;
                for r in digest.recipients {
                    if r.events.is_empty()
                        || !self.cached_active(&mut active_cache, &r.agent_id).await
                    {
                        changed = true;
                        continue;
                    }
                    recipients.push((r.agent_id, r.events));
                }
                let (handled, failed) = if recipients.is_empty() {
                    (0, Vec::new())
                } else {
                    self.enqueue_recipients(&group.url, &digest.id, &recipients)
                        .await
                };
                if changed || recipients.is_empty() || handled > 0 || failed.is_empty() {
                    dirty = true;
                    flushed.push(group.url.clone());
                }
                if !failed.is_empty() {
                    let generation = st.next();
                    recovered.push((
                        group.url.clone(),
                        Window {
                            id: if handled > 0 {
                                new_id("crd")
                            } else {
                                digest.id
                            },
                            due: Instant::now() + DIGEST_WINDOW,
                            recipients: failed,
                            group: Group {
                                watchers: Vec::new(),
                                ..group.clone()
                            },
                            generation,
                        },
                    ));
                }
            }
            if watchers.is_empty() {
                continue;
            }
            let group = Group { watchers, ..group };
            if self.router.source(&group.forge).is_none() {
                tracing::warn!(forge = %group.forge, url = %group.url, "keeping a saved change request watch for an unsupported forge");
                st.unrestored.push(group);
            } else {
                active.push(group);
            }
        }
        st.groups = active.clone();
        for (url, w) in recovered {
            self.schedule(&url, w.due, w.generation);
            st.windows.push((url, w));
        }
        if dirty {
            self.persist_flushed(
                &mut st,
                &flushed,
                "could not prune saved change request watches",
            )
            .await;
        }
        if st.closed {
            return;
        }
        for g in &active {
            self.observe(&mut st, &g.forge, &g.url, Duration::ZERO);
        }
    }

    async fn cached_active(&self, cache: &mut HashMap<String, bool>, agent_id: &str) -> bool {
        if let Some(a) = cache.get(agent_id) {
            return *a;
        }
        let a = self.host.is_active(agent_id).await;
        cache.insert(agent_id.to_string(), a);
        a
    }

    /// Stop polling and queue every buffered digest now (daemon shutdown).
    pub async fn close(&self) {
        let mut st = self.st.lock().await;
        st.closed = true;
        let urls: Vec<String> = st.observations.keys().cloned().collect();
        for url in urls {
            stop_observing(&mut st, &url);
        }
        self.flush_all(&mut st).await;
    }

    #[cfg(test)]
    pub(crate) async fn observing(&self, url: &str) -> bool {
        self.st.lock().await.observations.contains_key(url)
    }

    /// `(agent, url)` of every watch.
    pub async fn list(&self) -> Vec<(String, String)> {
        let st = self.st.lock().await;
        st.groups
            .iter()
            .flat_map(|g| {
                g.watchers
                    .iter()
                    .map(|w| (w.agent_id.clone(), g.url.clone()))
            })
            .collect()
    }
}

fn stop_observing(st: &mut State, url: &str) {
    if let Some(o) = st.observations.remove(url) {
        o.cancel.cancel();
    }
}

fn answer(url: &str, s: &ChangeRequestStatus, subscribed: bool, stale: bool) -> Subscribed {
    Subscribed {
        url: url.to_string(),
        state: s.state,
        head_sha: s.head_sha.clone(),
        checks_state: s.checks_state,
        checks: s.checks.clone(),
        review_decision: s.review_decision.clone(),
        subscribed,
        stale,
    }
}

// ---------------------------------------------------------------- the daemon's agents

/// [`WatchHost`] over this host's agent runtime (in process or in the agent
/// session holder): updates go through `agent.queue_prompt` as
/// `change-request:<url>`.
pub struct AgentsHost {
    pub ctx: Ctx,
}

#[derive(Deserialize)]
struct QueuedPrompt {
    id: String,
    sender: String,
}

#[async_trait]
impl WatchHost for AgentsHost {
    async fn is_active(&self, agent_id: &str) -> bool {
        match self.ctx.agent_get(&Caller::Internal, agent_id).await {
            Ok(a) => !a.archived,
            Err(e) if e.code == "not_found" => false,
            // Unknown for now: keep the watch.
            Err(_) => true,
        }
    }

    async fn enqueue(&self, agent_id: &str, url: &str, op: &str, text: &str) -> ApiResult<()> {
        let _: serde_json::Value = self
            .ctx
            .call_internal(
                "agent.queue_prompt",
                json!({
                    "id": agent_id,
                    "text": text,
                    "sender": format!("{SENDER_PREFIX}{url}"),
                    "op": op,
                }),
            )
            .await?;
        Ok(())
    }

    async fn withdraw(
        &self,
        agent_id: &str,
        matches: &(dyn for<'a> Fn(&'a str) -> bool + Sync),
    ) -> Option<String> {
        let queue: Vec<QueuedPrompt> = match self
            .ctx
            .call_internal("agent.queue", json!({ "id": agent_id }))
            .await
        {
            Ok(q) => q,
            Err(e) => {
                tracing::debug!(agent_id, "change request withdraw: {}", e.message);
                return None;
            }
        };
        let mut first = None;
        for q in queue {
            let Some(url) = q.sender.strip_prefix(SENDER_PREFIX) else {
                continue;
            };
            if !matches(url) {
                continue;
            }
            let removed: ApiResult<serde_json::Value> = self
                .ctx
                .call_internal(
                    "agent.queue.remove",
                    json!({ "id": agent_id, "prompt": q.id }),
                )
                .await;
            match removed {
                Ok(_) => {
                    first.get_or_insert_with(|| url.to_string());
                }
                Err(e) => tracing::debug!(agent_id, "change request withdraw: {}", e.message),
            }
        }
        first
    }
}

// ---------------------------------------------------------------- methods

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UrlParams {
    /// URL of a pull request or merge request on a supported forge.
    pub url: String,
}

/// The calling agent, on this host.
fn own_agent(ctx: &Ctx, caller: &Caller) -> ApiResult<String> {
    match caller {
        Caller::Agent { agent_id, host, .. } if *host == ctx.host_id => Ok(agent_id.clone()),
        _ => Err(ApiError::forbidden(
            "change request watches need an agent-scoped session",
        )),
    }
}

/// `change_request.subscribe` and `change_request.unsubscribe`, for agents.
pub fn register(reg: &mut Registry, watches: &Arc<Watches>) {
    let w = watches.clone();
    reg.method(
        "change_request.subscribe",
        MethodOpts::agent(
            "Watch a pull request or merge request for check failures, passing checks, new and edited comments, reviews, approvals, merge queue removals, and closure. Returns the current state and sends future updates after your current turn; call unsubscribe_change_request to stop",
        )
        .permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: UrlParams| {
            let w = w.clone();
            async move {
                let agent = own_agent(&req.ctx, &req.caller)?;
                w.subscribe(&agent, &p.url).await
            }
        },
    );
    let w = watches.clone();
    reg.method(
        "change_request.unsubscribe",
        MethodOpts::agent("Stop your change request watch and discard its unsent updates")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: UrlParams| {
            let w = w.clone();
            async move {
                let agent = own_agent(&req.ctx, &req.caller)?;
                w.unsubscribe(&agent, &p.url).await
            }
        },
    );
}
