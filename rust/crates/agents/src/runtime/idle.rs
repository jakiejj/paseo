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

    async fn probe_idle(&self, rt: Arc<AgentRt>, force: bool) -> Option<Candidate> {
        let (conn, native, last_active) = {
            let st = rt.st.try_lock().ok()?;
            if !rt.eligible(&st, force) {
                return None;
            }
            let live = st.live.as_ref()?;
            (live.conn.clone(), live.native_codex, st.last_active)
        };
        // Never hold the agent state lock across provider calls.
        if self.subagents_running(&rt).await {
            return None;
        }
        if !force
            && native
            && conn.request(crate::codex::CAN_STOP, json!({})).await.ok() != Some(Value::Bool(true))
        {
            return None;
        }
        Some(Candidate {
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
    ) -> Option<Arc<Conn>> {
        let family = self.family(root, &paseo_core::lock(&self.map), dormant)?;
        let now = Instant::now();
        let mode = usize::from(settings.force);
        let mut checked = Vec::with_capacity(family.len());
        for rt in family {
            let probe = self.probe_idle(rt, settings.force);
            let Ok(Some(candidate)) = tokio::time::timeout(Duration::from_secs(10), probe).await
            else {
                paseo_core::lock(&root.idle_clocks)[mode].protected = true;
                return None;
            };
            checked.push(candidate);
        }
        if !paseo_core::lock(&root.idle_clocks)[mode].ready(now, checked[0].last_active, period) {
            return None;
        }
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
                && let Some(conn) = self.release_idle(&rt, &settings, &dormant, period).await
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
