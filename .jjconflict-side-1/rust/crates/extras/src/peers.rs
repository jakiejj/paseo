//! Finding another cluster host that can serve a capability (a Groq key for
//! dictation or LLM calls). Peers are judged by their own key, read live with
//! `groq.key.own`, never by `capabilities`: a host without a key may
//! advertise `dictation` dynamically, and forwarding to it would go nowhere.
//! `host.info.own_capabilities` is fixed at startup, so it misses a key
//! stored or cleared with `groq.key.set` since.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_core::protocol::types::HostInfo;
use paseo_core::{Caller, Ctx, lock};
use serde_json::Value;
use tokio::sync::watch;

/// Per-peer `groq.key.own` budget, so one dead link cannot stall the search.
const PEER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a lookup answer (found or not) is reused.
const CACHE_TTL: Duration = Duration::from_secs(60);

/// The first reachable other host with its own key for `cap` (`dictation` or `llm`).
pub async fn find(ctx: &Ctx, cap: &str) -> Option<String> {
    let hosts: Vec<HostInfo> = ctx.call_internal("host.list", Value::Null).await.ok()?;
    for h in hosts
        .into_iter()
        .filter(|h| h.reachable && h.id != ctx.host_id)
    {
        let own = ctx.call(&Caller::Internal, Some(&h.id), "groq.key.own", Value::Null);
        let Ok(Ok(own)) = tokio::time::timeout(PEER_TIMEOUT, own).await else {
            continue;
        };
        if own[cap] == Value::Bool(true) {
            return Some(h.id);
        }
    }
    None
}

/// [`find`] with a short-lived cache, for lookups on hot paths (every
/// `hello`, every auto-naming call). Single-flight: concurrent callers share
/// one lookup, which runs in its own task so it fills the cache even when
/// the caller gives up first (the 2s capability budget).
pub struct PeerCache {
    cap: &'static str,
    state: Arc<Mutex<Slot>>,
}

struct Slot {
    state: State,
    /// Bumped per lookup; a lookup fills the slot only while it still owns it.
    generation: u64,
}

enum State {
    Empty,
    Pending(u64, watch::Receiver<Option<Option<String>>>),
    Done(Instant, Option<String>),
}

impl PeerCache {
    pub fn new(cap: &'static str) -> Self {
        Self {
            cap,
            state: Arc::new(Mutex::new(Slot {
                state: State::Empty,
                generation: 0,
            })),
        }
    }

    pub async fn get(&self, ctx: &Ctx) -> Option<String> {
        let (ctx, cap) = (ctx.clone(), self.cap);
        self.get_with(move || async move { find(&ctx, cap).await })
            .await
    }

    async fn get_with<F, Fut>(&self, lookup: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<String>> + Send + 'static,
    {
        let mut rx = {
            let mut slot = lock(&self.state);
            match &slot.state {
                State::Done(at, host) if at.elapsed() < CACHE_TTL => return host.clone(),
                // A lookup whose task died (panic, shutdown) never answers; start over.
                State::Pending(_, rx) if rx.has_changed().is_ok() => rx.clone(),
                _ => {
                    slot.generation += 1;
                    let generation = slot.generation;
                    let (tx, rx) = watch::channel(None);
                    slot.state = State::Pending(generation, rx.clone());
                    let (fut, state) = (lookup(), self.state.clone());
                    tokio::spawn(async move {
                        let host = fut.await;
                        {
                            let mut slot = lock(&state);
                            // A `reset` meanwhile dropped this lookup, and a newer one may own
                            // the slot; the answer still serves this lookup's waiters.
                            if matches!(&slot.state, State::Pending(g, _) if *g == generation) {
                                slot.state = State::Done(Instant::now(), host.clone());
                            }
                        }
                        let _ = tx.send(Some(host));
                    });
                    rx
                }
            }
        };
        let answer = rx.wait_for(Option::is_some).await.ok()?.clone();
        answer.flatten()
    }

    /// Forget the answer, e.g. after the cached host failed a call.
    pub fn reset(&self) {
        lock(&self.state).state = State::Empty;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    async fn answer(rx: oneshot::Receiver<&'static str>) -> Option<String> {
        rx.await.ok().map(str::to_string)
    }

    /// An older lookup finishing after a `reset` must not overwrite the newer
    /// lookup's slot with its stale host.
    #[tokio::test]
    async fn a_stale_lookup_does_not_fill_a_newer_slot() -> anyhow::Result<()> {
        let cache = Arc::new(PeerCache::new("llm"));
        let (old_tx, old_rx) = oneshot::channel();
        let c = cache.clone();
        let old = tokio::spawn(async move { c.get_with(|| answer(old_rx)).await });
        while !matches!(lock(&cache.state).state, State::Pending(..)) {
            tokio::task::yield_now().await;
        }
        cache.reset();

        let (new_tx, new_rx) = oneshot::channel();
        let c = cache.clone();
        let new = tokio::spawn(async move { c.get_with(|| answer(new_rx)).await });
        while !matches!(lock(&cache.state).state, State::Pending(2, _)) {
            tokio::task::yield_now().await;
        }
        old_tx
            .send("hst_stale")
            .map_err(|_| anyhow::anyhow!("old lookup gone"))?;
        assert_eq!(old.await?.as_deref(), Some("hst_stale"));

        new_tx
            .send("hst_fresh")
            .map_err(|_| anyhow::anyhow!("new lookup gone"))?;
        assert_eq!(new.await?.as_deref(), Some("hst_fresh"));
        assert_eq!(
            cache.get_with(|| async { None }).await.as_deref(),
            Some("hst_fresh")
        );
        Ok(())
    }

    /// A lookup whose task died leaves a Pending slot nobody will fill; the
    /// next caller starts a new lookup instead of waiting on it.
    #[tokio::test]
    async fn a_dead_lookup_is_retried() {
        let cache = PeerCache::new("llm");
        let died = cache.get_with(|| async { panic!("lookup died") }).await;
        assert_eq!(died, None);
        assert_eq!(
            cache
                .get_with(|| async { Some("hst_1".to_string()) })
                .await
                .as_deref(),
            Some("hst_1")
        );
    }
}
