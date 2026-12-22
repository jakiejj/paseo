//! Idle collection follows server/agent/idle-runtime-cleanup. Force bypasses
//! provider vetoes and queued delivery protection, never a working descendant.
use super::*;
use crate::idle_cleanup::{IdleCleanup, load};

#[derive(Default)]
pub(super) struct Clock {
    protected: bool,
    since: Option<Instant>,
}

impl Clock {
    fn after_probe<T>(&mut self, outcome: Result<T, Block>) -> Option<T> {
        match outcome {
            Ok(value) => Some(value),
            Err(Block::Veto) => {
                self.protected = true;
                None
            }
            Err(Block::Failure(_)) => None,
        }
    }

    fn ready(&mut self, now: Instant, last_active: Instant, period: Duration) -> bool {
        if self.protected {
            self.since = Some(now);
            self.protected = false;
        }
        now.saturating_duration_since(self.since.unwrap_or(last_active).max(last_active)) >= period
    }
}

impl AgentRt {
    fn eligible(&self, st: &State, force: bool) -> bool {
        matches!(st.agent.status, AgentStatus::Idle | AgentStatus::Error)
            && !st.busy
            && !st.in_turn
            && !st.deferring
            && !st.unattended_paused
            && st.inflight.is_none()
            && st.provider_turn.is_none()
            && st.perm_items.is_empty()
            && st.live.as_ref().is_some_and(|live| {
                live.load_session
                    && live.worker().is_none_or(|worker| {
                        if force {
                            // A child can start between the asynchronous probe
                            // and close admission, even when vetoes are bypassed.
                            !worker
                                .subagents()
                                .iter()
                                .any(|s| s.status == crate::subagents::SubagentStatus::Running)
                        } else {
                            !worker.busy()
                        }
                    })
            })
            && (force || (st.queue.is_empty() && self.tasks_tx.borrow().is_empty()))
    }
}

/// Why a runtime cannot be released this sweep (TS `ProbeBlock`).
#[derive(Clone, Debug, PartialEq)]
enum Block {
    /// The runtime is in use or its provider said no: the family's idle
    /// period starts over.
    Veto,
    /// Safety could not be established. Skip this sweep and keep the idle
    /// clock, so a later successful sweep releases an already idle runtime.
    Failure(String),
}

/// One sweep's blocks by runtime. A runtime checked in one family keeps its
/// veto or failure in the later families of the same sweep, as TS does, so
/// a child that failed under its parent is not released as its own root.
#[derive(Default)]
struct SweepBlocks(HashMap<usize, Block>);

impl SweepBlocks {
    async fn check<C>(
        &mut self,
        key: usize,
        agent: &str,
        probe: impl Future<Output = Result<C, Block>>,
    ) -> Result<C, Block> {
        if let Some(block) = self.0.get(&key) {
            return Err(block.clone());
        }
        let result = tokio::time::timeout(Duration::from_secs(10), probe)
            .await
            .unwrap_or_else(|_| {
                Err(Block::Failure(format!(
                    "Runtime safety probe timed out for {agent}"
                )))
            });
        if let Err(block) = &result {
            if let Block::Failure(error) = block {
                tracing::warn!(agent, %error, "Idle runtime cleanup failed");
            }
            self.0.insert(key, block.clone());
        }
        result
    }
}

/// TS `checkProviders` over a family. A failure keeps checking, because a
/// later descendant may still veto and restart the family idle hour.
async fn check_family<T, C>(
    family: Vec<T>,
    mut probe: impl AsyncFnMut(T) -> Result<C, Block>,
) -> Result<Vec<C>, Block> {
    let mut checked = Vec::with_capacity(family.len());
    let mut failure = None;
    for member in family {
        match probe(member).await {
            Ok(candidate) => checked.push(candidate),
            Err(Block::Veto) => return Err(Block::Veto),
            Err(Block::Failure(error)) => {
                failure.get_or_insert(error);
            }
        }
    }
    failure.map_or(Ok(checked), |error| Err(Block::Failure(error)))
}

struct Candidate {
    rt: Arc<AgentRt>,
    conn: Arc<Conn>,
    last_active: Instant,
}

impl Agents {
    // After restart a working agent and its grandparent can resume without
    // the intervening session. Resolve only missing local links once per sweep.
    async fn dormant_parents(
        &self,
        agents: &[Arc<AgentRt>],
    ) -> ApiResult<HashMap<String, Option<String>>> {
        let mut missing = HashMap::new();
        for rt in agents {
            let mut next = rt.watch.borrow().parent.clone();
            while let Some(parent) = next {
                let Some((host, id)) = parent.split_once('/') else {
                    break;
                };
                if host != self.ctx.host_id || self.cached(id).is_some() || missing.contains_key(id)
                {
                    break;
                }
                next = store::load_agent(&self.ctx, id)
                    .await?
                    .and_then(|a| a.agent.parent);
                missing.insert(id.to_owned(), next.clone());
            }
        }
        Ok(missing)
    }

    fn family(
        &self,
        root: &Arc<AgentRt>,
        map: &HashMap<String, Arc<AgentRt>>,
        dormant: &HashMap<String, Option<String>>,
    ) -> Option<Vec<Arc<AgentRt>>> {
        let mut family = vec![root.clone()];
        let root_ref = agent_ref(&self.ctx.host_id, &root.watch.borrow().id);
        for child in map.values() {
            if Arc::ptr_eq(child, root) {
                continue;
            }
            let mut next = {
                let agent = child.watch.borrow();
                if !matches!(
                    agent.status,
                    AgentStatus::Starting | AgentStatus::Running | AgentStatus::Blocked
                ) && !child.adapter_running()
                {
                    continue;
                }
                agent.parent.clone()
            };
            // Dormant records connect the family but have no adapter to probe.
            let mut seen = HashSet::new();
            while let Some(parent) = next {
                if parent == root_ref {
                    family.push(child.clone());
                    break;
                }
                let Some((host, id)) = parent.split_once('/') else {
                    break;
                };
                if host != self.ctx.host_id || !seen.insert(id.to_owned()) {
                    break;
                }
                next = match map.get(id) {
                    Some(rt) => rt.watch.borrow().parent.clone(),
                    // A new unresolved link after the sweep began defers release.
                    None => dormant.get(id)?.clone(),
                };
            }
        }
        Some(family)
    }

    async fn probe_idle(&self, rt: Arc<AgentRt>, force: bool) -> Result<Candidate, Block> {
        let (conn, native, last_active) = {
            let st = rt.st.try_lock().map_err(|_| Block::Veto)?;
            if !rt.eligible(&st, force) {
                return Err(Block::Veto);
            }
            let live = st.live.as_ref().ok_or(Block::Veto)?;
            (live.conn.clone(), live.native_codex, st.last_active)
        };
        // Never hold the agent state lock across provider calls.
        if self.subagents_running(&rt).await {
            return Err(Block::Veto);
        }
        if !force && native {
            match conn.request(crate::codex::CAN_STOP, json!({})).await {
                Ok(Value::Bool(true)) => {}
                Ok(_) => return Err(Block::Veto),
                Err(error) => return Err(Block::Failure(error.to_string())),
            }
        }
        Ok(Candidate {
            rt,
            conn,
            last_active,
        })
    }

    async fn release_idle(
        &self,
        root: &Arc<AgentRt>,
        settings: &IdleCleanup,
        dormant: &HashMap<String, Option<String>>,
        period: Duration,
        blocks: &mut SweepBlocks,
    ) -> Option<Arc<Conn>> {
        let family = self.family(root, &paseo_core::lock(&self.map), dormant)?;
        let now = Instant::now();
        let mode = usize::from(settings.force);
        let checked = check_family(family, async |rt: Arc<AgentRt>| {
            let key = Arc::as_ptr(&rt) as usize;
            let id = rt.watch.borrow().id.clone();
            blocks
                .check(key, &id, self.probe_idle(rt, settings.force))
                .await
        })
        .await;
        let checked = {
            let mut clocks = paseo_core::lock(&root.idle_clocks);
            let clock = &mut clocks[mode];
            let checked = clock.after_probe(checked)?;
            if !clock.ready(now, checked[0].last_active, period) {
                return None;
            }
            checked
        };
        if load(&self.ctx).await.ok().as_ref() != Some(settings) || self.ctx.cancel.is_cancelled() {
            return None;
        }
        // Fence admission and verify every captured connection after the
        // probes. A new prompt waits for kill_conn before resuming.
        let mut states = Vec::with_capacity(checked.len());
        for c in &checked {
            let st = c.rt.st.try_lock().ok()?;
            if st.last_active != c.last_active
                || !c.rt.eligible(&st, settings.force)
                || !Arc::ptr_eq(&st.live.as_ref()?.conn, &c.conn)
            {
                paseo_core::lock(&root.idle_clocks)[mode].protected = true;
                return None;
            }
            states.push(st);
        }
        let mut st = states.remove(0);
        let live = {
            let map = paseo_core::lock(&self.map);
            let current = self.family(root, &map, dormant)?;
            if !Arc::ptr_eq(map.get(&st.agent.id)?, root)
                || current.len() != checked.len()
                || current
                    .iter()
                    .any(|rt| !checked.iter().any(|c| Arc::ptr_eq(rt, &c.rt)))
            {
                return None;
            }
            st.live.take()?
        };
        drop(states);
        tracing::info!(agent = %st.agent.id, provider = %st.agent.provider, force = settings.force, "agent adapter stopped while idle");
        root.kill_conn(&live.conn).await;
        Some(live.conn)
    }

    pub async fn stop_idle(&self) {
        let Ok(_sweep) = self.idle_sweep.try_lock() else {
            return;
        };
        let Ok(settings) = load(&self.ctx).await else {
            return;
        };
        if !settings.enabled {
            return;
        }
        let period = self.idle_stop();
        let mut released = Vec::new();
        let mut blocks = SweepBlocks::default();
        let agents = self.all();
        if !agents.iter().any(|rt| rt.adapter_running()) {
            return;
        }
        let Ok(dormant) = self.dormant_parents(&agents).await else {
            return;
        };
        for rt in agents {
            if self.ctx.cancel.is_cancelled() {
                return;
            }
            if rt.adapter_running()
                && let Some(conn) = self
                    .release_idle(&rt, &settings, &dormant, period, &mut blocks)
                    .await
            {
                released.push(conn);
            }
        }
        if released.is_empty() || settings.hook.trim().is_empty() {
            return;
        }
        let exited =
            futures::future::join_all(released.iter().map(|conn| conn.wait_for_process_exit()));
        if tokio::time::timeout(Duration::from_secs(3), exited)
            .await
            .is_ok()
        {
            self.launch_idle_release_hook(&settings).await;
        } else {
            tracing::warn!("Idle release hook skipped because an adapter did not exit in time");
        }
    }
}

/// Each second represents one minute in TS idle-runtime-cleanup.test.ts.
#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_secs(60);

    struct Scenario {
        clock: Clock,
        start: Instant,
    }

    impl Scenario {
        fn new() -> Self {
            Self {
                clock: Clock::default(),
                start: Instant::now(),
            }
        }

        /// One sweep at minute `at`: release when the check passes and the
        /// idle period has run, as `release_idle` does.
        fn sweep(&mut self, at: u64, outcome: Result<(), Block>) -> bool {
            self.clock.after_probe(outcome).is_some()
                && self
                    .clock
                    .ready(self.start + Duration::from_secs(at), self.start, PERIOD)
        }
    }

    fn failed() -> Result<(), Block> {
        Err(Block::Failure("Probe failed".into()))
    }

    #[test]
    fn a_provider_veto_retains_the_runtime_until_a_fresh_idle_hour_passes() {
        let mut s = Scenario::new();
        assert!(!s.sweep(61, Err(Block::Veto)));
        assert!(!s.sweep(119, Err(Block::Veto)));
        assert!(!s.sweep(120, Ok(())));
        assert!(!s.sweep(179, Ok(())));
        assert!(s.sweep(180, Ok(())));
    }

    #[test]
    fn repeated_provider_errors_retry_without_postponing_an_already_idle_runtime() {
        let mut s = Scenario::new();
        assert!(!s.sweep(61, failed()));
        assert!(!s.sweep(119, failed()));
        assert!(s.sweep(120, Ok(())));
    }

    #[test]
    fn a_failed_probe_does_not_clear_a_genuine_vetos_idle_clock() {
        let mut s = Scenario::new();
        assert!(!s.sweep(61, Err(Block::Veto)));
        assert!(!s.sweep(62, failed()));
        assert!(!s.sweep(63, Ok(())));
        assert!(!s.sweep(122, Ok(())));
        assert!(s.sweep(123, Ok(())));
    }

    #[test]
    fn a_failed_probe_does_not_bypass_the_original_idle_hour() {
        let mut s = Scenario::new();
        assert!(!s.sweep(1, failed()));
        assert!(!s.sweep(59, Ok(())));
        assert!(s.sweep(60, Ok(())));
    }

    #[test]
    fn provider_veto_starts_a_fresh_idle_period_only_in_normal_mode() {
        let mut clocks = [Clock::default(), Clock::default()];
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        clocks[0].protected = true;
        assert!(!clocks[0].ready(start + hour, start, hour));
        assert!(clocks[1].ready(start + hour, start, hour));
        assert!(clocks[0].ready(start + hour * 2, start, hour));
    }

    #[tokio::test]
    async fn a_child_veto_restarts_the_family_idle_hour_after_an_earlier_failure() {
        let mut sweep = SweepBlocks::default();
        let verdict = check_family(vec![1, 2], async |key| {
            sweep
                .check(key, "agent", async {
                    if key == 1 { failed() } else { Err(Block::Veto) }
                })
                .await
        })
        .await;
        let mut parent = Scenario::new();
        let mut child = Scenario::new();
        assert!(!parent.sweep(61, verdict.map(|_| ())));
        assert!(!child.sweep(61, sweep.check(2, "child", async { Ok(()) }).await));
        for runtime in [&mut parent, &mut child] {
            assert!(!runtime.sweep(62, Ok(())));
            assert!(!runtime.sweep(121, Ok(())));
            assert!(runtime.sweep(122, Ok(())));
        }
    }

    #[tokio::test]
    async fn a_childs_failed_probe_retains_its_family_only_until_safety_is_established() {
        let mut sweep = SweepBlocks::default();
        let verdict = check_family(vec![1, 2], async |key| {
            sweep
                .check(key, "agent", async {
                    if key == 1 { Ok(()) } else { failed() }
                })
                .await
        })
        .await;
        let mut parent = Scenario::new();
        let mut child = Scenario::new();
        assert!(!parent.sweep(61, verdict.map(|_| ())));
        assert!(!child.sweep(61, sweep.check(2, "child", async { Ok(()) }).await));
        let mut next = SweepBlocks::default();
        let retry = check_family(vec![1, 2], async |key| {
            next.check(key, "agent", async { Ok(()) }).await
        })
        .await;
        assert!(parent.sweep(62, retry.map(|_| ())));
        assert!(child.sweep(62, next.check(2, "child", async { Ok(()) }).await));
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_timeout_is_a_failure_until_a_fresh_probe_succeeds() {
        let mut sweep = SweepBlocks::default();
        let hung = sweep
            .check(1, "agent", std::future::pending::<Result<(), Block>>())
            .await;
        assert_eq!(
            hung,
            Err(Block::Failure(
                "Runtime safety probe timed out for agent".into()
            ))
        );
        let mut runtime = Scenario::new();
        assert!(!runtime.sweep(61, hung));
        assert!(!runtime.sweep(62, failed()));
        let mut next = SweepBlocks::default();
        assert!(runtime.sweep(63, next.check(1, "agent", async { Ok(()) }).await));
    }
}
