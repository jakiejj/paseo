//! Stop the owner over a passive, authenticated connection.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::ApiError;
use tokio::net::UnixStream;
use tokio::sync::RwLock;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use super::{
    IO_TIMEOUT, MAX_RESPONSE, Patience, patiently, read_frame, read_record, say_hello, write_frame,
};
use crate::runtime::{AgentRt, Agents, DRAIN_HOLDER, State};
use paseo_protocol::types::Agent;

pub const MAX_STOP_WAIT_SECS: u64 = 300;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Open,
    Draining,
    Stopping,
}

pub(super) fn admission_closed() -> ApiError {
    ApiError::conflict("the agent holder is draining for a stop")
}

/// Return success only after the owner reports that shutdown is complete.
pub async fn stop_store(home: &Path, store: &Path, wait_secs: u64) -> anyhow::Result<Option<u32>> {
    ensure!(
        wait_secs <= MAX_STOP_WAIT_SECS,
        "holder stop wait exceeds {MAX_STOP_WAIT_SECS} seconds"
    );
    let mut hello = read_record(home, Some(store))?;
    hello.probe = true;
    hello.stop_wait_secs = Some(wait_secs);
    let (mut stream, ack, pid) = say_hello(home, &hello).await?;
    ensure!(
        ack.stop_supported,
        "this agent holder does not support holder-stop"
    );
    let mut reply = std::pin::pin!(read_frame::<Result<(), String>>(&mut stream, MAX_RESPONSE));
    // The requested wait for turns, then the providers' exit and the store's
    // close, for as long as the holder runs and makes progress: a loaded
    // host can take minutes.
    let reply = match timeout(Duration::from_secs(wait_secs), &mut reply).await {
        Ok(reply) => reply,
        Err(_) => patiently("the stopping agent holder", pid, Patience::HOLDER, reply)
            .await
            .context("the agent holder did not confirm its stop")?,
    };
    reply
        .context("the agent holder closed the stop connection before confirming its stop")?
        .map_err(anyhow::Error::msg)?;
    Ok(pid)
}

/// Confirm that the process groups the holder owned exited after shutdown.
/// Bounded by the holder's stall time: on a loaded host an exit that was
/// already signalled can take that long to be reaped.
pub async fn wait_for_provider_exit(groups: &[u32]) -> anyhow::Result<()> {
    timeout(Patience::HOLDER.stall, async {
        while groups
            .iter()
            .copied()
            .any(paseo_provider::procs::group_alive)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("an adapter process group remained alive after holder shutdown")
}

pub struct StopReply(UnixStream);

impl StopReply {
    pub async fn finish(mut self, result: Result<(), String>) -> anyhow::Result<()> {
        timeout(IO_TIMEOUT, write_frame(&mut self.0, &result, MAX_RESPONSE)).await??;
        Ok(())
    }
}

pub(super) async fn serve(
    agents: Arc<Agents>,
    stream: UnixStream,
    admission: Arc<RwLock<Admission>>,
    wait_secs: u64,
) -> Option<StopReply> {
    let reply = StopReply(stream);
    match drain(&agents, &admission, wait_secs).await {
        Ok(()) => Some(reply),
        Err(error) => {
            let _ = reply.finish(Err(error.to_string())).await;
            None
        }
    }
}

async fn drain(
    agents: &Agents,
    admission: &RwLock<Admission>,
    wait_secs: u64,
) -> anyhow::Result<()> {
    ensure!(
        wait_secs <= MAX_STOP_WAIT_SECS,
        "holder stop wait exceeds {MAX_STOP_WAIT_SECS} seconds"
    );
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let mut state = match admission.try_write() {
        Ok(state) => state,
        Err(_) if wait_secs > 0 => timeout_at(deadline, admission.write())
            .await
            .context("timed out waiting for an agent request to finish")?,
        Err(_) => anyhow::bail!("an agent request is running; retry with --wait"),
    };
    ensure!(
        *state == Admission::Open,
        "another holder stop is already in progress"
    );
    *state = Admission::Draining;
    agents.draining.store(DRAIN_HOLDER, Ordering::SeqCst);
    tracing::info!(wait_secs, "agent holder draining for stop");
    let result = loop {
        if wait_secs > 0 && Instant::now() >= deadline {
            let busy = match try_quiesce(agents).await {
                Readiness::Busy(ids) | Readiness::Approval(ids) => ids.join(", "),
                Readiness::Ready => {
                    *state = Admission::Stopping;
                    return Ok(());
                }
            };
            break format!(
                "timed out waiting for active agent work ({busy}); the holder is still serving"
            );
        }
        match try_quiesce(agents).await {
            Readiness::Ready => {
                *state = Admission::Stopping;
                return Ok(());
            }
            Readiness::Approval(ids) => {
                break format!(
                    "waiting for approval: {}; answer it before stopping the holder",
                    ids.join(", ")
                );
            }
            Readiness::Busy(ids) if wait_secs == 0 => {
                break format!("agent busy: {}; retry with --wait", ids.join(", "));
            }
            Readiness::Busy(_) => {
                drop(state);
                sleep_until(deadline.min(Instant::now() + Duration::from_millis(25))).await;
                state = admission.write().await;
            }
        }
    };
    agents.end_drain();
    for rt in agents.all() {
        tokio::spawn(async move {
            let mut st = rt.st.lock().await;
            rt.resume_holder_queue(&mut st).await;
        });
    }
    *state = Admission::Open;
    anyhow::bail!("{result}")
}

enum Readiness {
    Ready,
    /// The agents with a running turn or background task, by id.
    Busy(Vec<String>),
    /// The agents with a pending approval, by id.
    Approval(Vec<String>),
}

fn in_flight(rt: &AgentRt, state: Option<&State>) -> bool {
    state.is_none_or(|st| {
        (st.busy && st.recovery_wait.is_none())
            || st.provider_turn.is_some()
            || st
                .live
                .as_ref()
                .and_then(|l| l.worker())
                .is_some_and(|worker| worker.busy())
    }) || !rt.tasks_tx.borrow().is_empty()
}

/// Advisory only. Never use a previous snapshot to authorize a stop.
pub(super) async fn busy_agents(agents: &Agents) -> Vec<Agent> {
    let mut busy = Vec::new();
    for rt in agents.all() {
        let active = {
            let state = rt.st.try_lock().ok();
            in_flight(&rt, state.as_deref())
                || state.is_some_and(|st| !st.perm_items.is_empty())
                || !paseo_core::lock(&rt.perms).is_empty()
        };
        if active || agents.subagents_running(&rt).await || rt.codex_busy().await {
            busy.push(rt.agent());
        }
    }
    busy
}

async fn try_quiesce(agents: &Agents) -> Readiness {
    let runtimes = agents.all();
    // Admission is closed. Do file I/O without the state locks, then
    // reject the stop if a provider sent an update while we looked.
    let checked_at = std::time::Instant::now();
    let mut background = Vec::new();
    for rt in &runtimes {
        let active = in_flight(rt, rt.st.try_lock().ok().as_deref());
        background.push(active || agents.subagents_running(rt).await);
    }
    // Avoid an app-server round trip on every drain tick while a turn
    // is still in flight. Recheck state after the probes as for transcripts.
    if !background.contains(&true) {
        background = futures::future::join_all(runtimes.iter().map(|rt| rt.codex_busy())).await;
    }
    let states: Vec<_> = runtimes.iter().map(|rt| rt.st.try_lock().ok()).collect();
    let id = |rt: &crate::runtime::AgentRt| rt.watch.borrow().id.clone();
    let approvals: Vec<_> = runtimes
        .iter()
        .zip(&states)
        .filter(|(rt, st)| {
            st.as_ref().is_some_and(|st| !st.perm_items.is_empty())
                || !paseo_core::lock(&rt.perms).is_empty()
        })
        .map(|(rt, _)| id(rt))
        .collect();
    if !approvals.is_empty() {
        return Readiness::Approval(approvals);
    }
    let busy: Vec<_> = runtimes
        .iter()
        .zip(&states)
        .zip(background)
        .filter(|((rt, st), active)| {
            *active
                || in_flight(rt, st.as_deref())
                || st.as_ref().is_some_and(|st| st.last_active >= checked_at)
        })
        .map(|((rt, _), _)| id(rt))
        .collect();
    if !busy.is_empty() {
        return Readiness::Busy(busy);
    }
    // Hold the state locks until cancellation so a provider cannot open a
    // new approval in the gap between the check and shutting down.
    agents.ctx.cancel.cancel();
    Readiness::Ready
}
