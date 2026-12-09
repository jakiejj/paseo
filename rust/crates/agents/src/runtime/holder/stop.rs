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

use super::{IO_TIMEOUT, MAX_RESPONSE, peer_pid, read_frame, read_record, say_hello, write_frame};
use crate::runtime::{Agents, DRAIN_HOLDER};

pub const MAX_STOP_WAIT_SECS: u64 = 300;
/// Separate from the requested turn deadline to allow orderly provider exit.
const STOP_REPLY_TIMEOUT: Duration = Duration::from_secs(15);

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
    let (mut stream, ack) = say_hello(home, &hello).await?;
    let pid = peer_pid(&stream)?;
    ensure!(
        ack.stop_supported,
        "this agent holder does not support holder-stop"
    );
    timeout(
        Duration::from_secs(wait_secs) + STOP_REPLY_TIMEOUT,
        read_frame::<Result<(), String>>(&mut stream, MAX_RESPONSE),
    )
    .await
    .context("the agent holder did not confirm its stop")?
    .context("the agent holder closed the stop connection before confirming its stop")?
    .map_err(anyhow::Error::msg)?;
    Ok(pid)
}

/// Confirm that the process groups the holder owned exited after shutdown.
pub async fn wait_for_provider_exit(groups: &[u32]) -> anyhow::Result<()> {
    timeout(Duration::from_secs(5), async {
        while groups.iter().copied().any(crate::procs::group_alive) {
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
            let busy = match try_quiesce(agents) {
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
        match try_quiesce(agents) {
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

fn try_quiesce(agents: &Agents) -> Readiness {
    let runtimes = agents.all();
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
        .filter(|(rt, st)| st.as_ref().is_none_or(|st| st.busy) || !rt.tasks_tx.borrow().is_empty())
        .map(|(rt, _)| id(rt))
        .collect();
    if !busy.is_empty() {
        return Readiness::Busy(busy);
    }
    // Hold the state locks until cancellation so a provider cannot open a
    // new approval in the gap between the check and shutting down.
    agents.ctx.cancel.cancel();
    Readiness::Ready
}
