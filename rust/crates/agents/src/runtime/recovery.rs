//! Which sessions restart recovery may open at once, as TS restart-recovery/index.ts. A host with
//! many interrupted agents opens a few at a time. An agent waiting here is `starting` and `busy`,
//! so prompts sent to it queue; a prompt or Stop ends the wait ([`State::take_over`]).
use super::*;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::DropGuard;

const CONCURRENCY: usize = 4;
/// How long one agent may hold the next one back. It carries on after losing its slot.
const SLOT_LEASE: Duration = Duration::from_secs(30);
/// How often an agent that got its slot during an upgrade drain looks for the drain's end.
const DRAIN_POLL: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(super) struct Slots(Arc<Semaphore>);

/// Held until dropped or until its lease runs out, whichever is first.
pub(super) struct Slot {
    _done: DropGuard,
}

impl Slots {
    pub(super) fn new() -> Self {
        Self(Arc::new(Semaphore::new(CONCURRENCY)))
    }

    /// Wait for a free slot, first come first served.
    async fn acquire(&self) -> Option<Slot> {
        let permit = self.0.clone().acquire_owned().await.ok()?;
        Some(Self::lease(permit))
    }

    fn lease(permit: OwnedSemaphorePermit) -> Slot {
        let done = CancellationToken::new();
        let slot = Slot {
            _done: done.clone().drop_guard(),
        };
        tokio::spawn(async move {
            let _ = tokio::time::timeout(SLOT_LEASE, done.cancelled()).await;
            drop(permit);
        });
        slot
    }
}

impl State {
    /// A prompt, Stop or archive reached an agent waiting for its slot: it goes on without one.
    pub(super) fn take_over(&self) {
        if let Some(waiting) = &self.recovery_wait {
            waiting.cancel();
        }
    }
}

impl AgentRt {
    /// Reserve the runtime before returning from startup so incoming calls
    /// see that recovery owns the next turn.
    pub(super) async fn start_recovery(self: &Arc<Self>, resume: Option<Prompt>, slots: &Slots) {
        let mut st = self.st.lock().await;
        if st.busy || st.agent.archived || (st.agent.session_id.is_none() && st.queue.is_empty()) {
            return;
        }
        st.busy = true;
        st.resume = resume;
        let waiting = CancellationToken::new();
        st.recovery_wait = Some(waiting.clone());
        // Saved now, so a daemon that stops before the slot comes recovers the agent again.
        self.update(&mut st, |a| a.status = AgentStatus::Starting)
            .await;
        let (rt, slots) = (self.clone(), slots.clone());
        tokio::spawn(async move {
            if rt.wait_for_slot(&slots, waiting).await {
                rt.resume_session().await;
            }
        });
    }

    /// Wait for a slot or a takeover. False when no session is to be opened: the daemon stops, or
    /// the agent was archived or stopped with nothing left to send.
    async fn wait_for_slot(&self, slots: &Slots, waiting: CancellationToken) -> bool {
        let mut slot = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return false,
            () = waiting.cancelled() => None,
            slot = slots.acquire() => slot,
        };
        loop {
            {
                let mut st = self.st.lock().await;
                if self.ctx.cancel.is_cancelled() {
                    return false;
                }
                let gone = st.agent.archived || st.deleted;
                let stopped = st.cancelled && (st.queue.is_empty() || queue_held(&st.queue));
                if gone || stopped {
                    st.recovery_wait = None;
                    st.busy = false;
                    if !gone {
                        st.last_active = Instant::now();
                        self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
                    }
                    return false;
                }
                // A drain does not wait for this agent (`Agents::busy`): the next daemon
                // recovers it, or it goes on here once the drain is called off.
                if !self.draining() {
                    st.recovery_wait = None;
                    st.recovery_slot = slot.take();
                    let a = &st.agent;
                    tracing::info!(agent = %a.id, provider = %a.provider, reprompt = st.resume.is_some(), "agent resuming after restart");
                    return true;
                }
            }
            tokio::time::sleep(DRAIN_POLL).await;
        }
    }

    async fn resume_session(self: Arc<Self>) {
        let has_session = self.agent().session_id.is_some();
        let res = if has_session {
            self.ensure_live(SessionStart::Recover).await.map(|_| ())
        } else {
            Ok(())
        };
        if self.ctx.cancel.is_cancelled() {
            return;
        }
        let mut st = self.st.lock().await;
        if let Err(e) = &res {
            let msg = format!(
                "Could not resume the session after the restart: {}",
                e.message
            );
            self.push(&mut st, TimelineKind::System, text(&msg)).await;
            if (st.resume.take().is_some() || !st.queue.is_empty())
                && !st.agent.archived
                && !st.deleted
            {
                self.notify_recovery_error(&st.agent, &msg).await;
            }
        }
        if st.agent.archived || st.deleted {
            st.recovery_slot = None;
            st.busy = false;
            return;
        }
        // Stop dropped the resume and paused the queue; what was sent after it still goes out.
        let next = match &res {
            Ok(()) => self.pop_queue(&mut st).await,
            Err(_) => None,
        };
        match next {
            Some(p) if p.switch.is_some() => {
                drop(st);
                self.switch_then_turn(p).await;
            }
            Some(p) => {
                self.begin_turn(&mut st, &p).await;
                let turn = st.turn;
                drop(st);
                self.turn_loop(p, turn).await;
            }
            None => {
                st.recovery_slot = None;
                st.busy = false;
                st.last_active = Instant::now();
                self.update(&mut st, |a| a.status = AgentStatus::Idle).await;
            }
        }
    }
}

/// The limit and the lease of TS restart-recovery/index.test.ts, on a paused clock.
#[cfg(test)]
mod tests {
    use super::*;

    /// Agents that ask for a slot in order and hold it until finished.
    #[derive(Default)]
    struct Held {
        started: Vec<usize>,
        slots: HashMap<usize, Slot>,
    }

    fn resume(count: usize) -> Arc<Mutex<Held>> {
        let held = Arc::new(Mutex::new(Held::default()));
        let slots = Slots::new();
        for id in 0..count {
            let (held, slots) = (held.clone(), slots.clone());
            tokio::spawn(async move {
                let slot = slots.acquire().await.expect("a slot");
                let mut held = paseo_core::lock(&held);
                held.started.push(id);
                held.slots.insert(id, slot);
            });
        }
        held
    }

    /// Let every task that can run do so. The clock moves by a millisecond.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    fn started(held: &Mutex<Held>) -> usize {
        paseo_core::lock(held).started.len()
    }

    fn finish(held: &Mutex<Held>, id: usize) {
        assert!(paseo_core::lock(held).slots.remove(&id).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_agents_resume_at_most_four_at_a_time() {
        let held = resume(145);
        let mut finished = 0;
        while finished < 145 {
            settle().await;
            let wave = 4.min(145 - finished);
            assert_eq!(started(&held), finished + wave);
            for id in finished..finished + wave {
                finish(&held, id);
            }
            finished += wave;
        }
        let ids: Vec<usize> = (0..145).collect();
        assert_eq!(paseo_core::lock(&held).started, ids);
    }

    #[tokio::test(start_paused = true)]
    async fn stuck_providers_give_up_their_slots_without_giving_them_up_twice() {
        let held = resume(12);
        settle().await;
        assert_eq!(started(&held), 4);
        tokio::time::sleep(SLOT_LEASE - Duration::from_millis(10)).await;
        assert_eq!(started(&held), 4, "before the lease ends");
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(started(&held), 8);

        // The four stuck agents finish at last. Their slots are already in use.
        for id in 0..4 {
            finish(&held, id);
        }
        settle().await;
        assert_eq!(started(&held), 8);
        for id in 4..8 {
            finish(&held, id);
            settle().await;
            assert_eq!(started(&held), id + 5);
        }
    }
}
