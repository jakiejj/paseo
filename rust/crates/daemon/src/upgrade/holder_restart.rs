//! Restart the holder and rebuild its front on the daemon's retained listeners.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, Ctx, MethodOpts, Registry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Upgrader, history, internal};

fn attached_holder_pid(ctx: &Ctx) -> ApiResult<u32> {
    ctx.services
        .get::<crate::holder_fixture::Front>()
        .and_then(|front| front.pid)
        .filter(|pid| Some(*pid) == crate::holder_owner::recorded_pid(&ctx.config.home))
        .ok_or_else(|| ApiError::unavailable("agent holder process is unavailable"))
}

#[derive(Serialize, JsonSchema)]
pub(super) struct RestartAccepted {
    previous_pid: u32,
}

pub(super) enum Stop {
    /// Wait up to this many seconds for active turns, then refuse.
    Idle(u64),
    /// Interrupt what runs.
    Force,
}

/// Stop the holder, then end this run so the daemon starts a new one.
pub(super) async fn restart(
    ctx: &Ctx,
    up: &Arc<Upgrader>,
    how: Stop,
    expected_pid: Option<u32>,
) -> ApiResult<RestartAccepted> {
    let (ctx, up) = (ctx.clone(), up.clone());
    // The stop owns the restart even if the client disconnects.
    tokio::spawn(async move {
        let home = &ctx.config.home;
        if history(home).last().is_some_and(|r| !r.outcome.finished())
            || up.busy.swap(true, Ordering::SeqCst)
        {
            return Err(ApiError::conflict(
                "a host upgrade or holder restart is already in progress",
            ));
        }
        let stop = async {
            let previous_pid = attached_holder_pid(&ctx)?;
            if expected_pid.is_some_and(|pid| pid != previous_pid) {
                return Err(ApiError::conflict(
                    "the agent holder changed; check its status before restarting",
                ));
            }
            let stopped = match how {
                Stop::Force => {
                    let home = home.clone();
                    tracing::warn!(pid = previous_pid, "force-restarting the agent holder");
                    tokio::task::spawn_blocking(move || {
                        super::holder_bump::terminate(&home, Some(previous_pid))
                    })
                    .await
                    .map_err(internal)?
                }
                Stop::Idle(wait_secs) => crate::holder_owner::stop(home, wait_secs).await,
            };
            stopped
                .map_err(|e| ApiError::conflict(format!("agent holder restart refused: {e:#}")))?;
            Ok(RestartAccepted { previous_pid })
        }
        .await;
        if stop.is_err() {
            up.busy.store(false, Ordering::SeqCst);
            return stop;
        }
        up.restart_holder.store(true, Ordering::SeqCst);
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            // Let the accepted reply reach the client before reconnecting.
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        });
        stop
    })
    .await
    .map_err(internal)?
}

pub(super) fn register(ctx: &Ctx, reg: &mut Registry, up: Arc<Upgrader>) {
    if !up.process.can_restart_holder || !crate::holder_attached(ctx) {
        return;
    }

    #[derive(Deserialize, JsonSchema)]
    struct StatusParams {
        #[serde(default)]
        include_busy: bool,
    }

    #[derive(Serialize, JsonSchema)]
    struct BusyAgent {
        id: String,
        title: String,
        status: paseo_protocol::types::AgentStatus,
    }

    #[derive(Serialize, JsonSchema)]
    struct HolderStatus {
        host_id: String,
        pid: u32,
        busy_agents: Vec<BusyAgent>,
        /// Absent until the daemon has compared the holder's build with its own.
        #[serde(skip_serializing_if = "Option::is_none")]
        update: Option<super::holder_stale::HolderUpdate>,
    }

    #[derive(Deserialize, JsonSchema)]
    struct RestartParams {
        #[serde(default)]
        wait_secs: u64,
        expected_pid: Option<u32>,
        #[serde(default)]
        force: bool,
    }

    reg.capability("daemon_holder_restart");
    let status_up = up.clone();
    reg.method(
        "daemon.holder.status",
        MethodOpts::client(
            "Read the agent holder's process ID, update state and optional busy agents",
        )
        .permission(Permission::DaemonRead),
        move |req, p: StatusParams| {
            let update = super::lock(&status_up.holder_update).clone();
            async move {
                let pid = attached_holder_pid(&req.ctx)?;
                let busy_agents = if p.include_busy {
                    crate::holder_fixture::Front::busy_agents(&req.ctx, &req.caller)
                        .await?
                        .into_iter()
                        .map(|agent| BusyAgent {
                            id: agent.id,
                            title: agent.title,
                            status: agent.status,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                Ok(HolderStatus {
                    host_id: req.ctx.host_id.clone(),
                    pid,
                    busy_agents,
                    update,
                })
            }
        },
    );

    reg.method(
        "daemon.holder.restart",
        MethodOpts::client(
            "Restart the host's agent holder after its active turns finish, or interrupt them with force",
        ).permission(Permission::DaemonManage),
        move |req, p: RestartParams| {
            let up = up.clone();
            async move {
                if p.wait_secs > 300 {
                    return Err(ApiError::bad_request("holder restart wait must be at most 300 seconds"));
                }
                if p.force && p.wait_secs != 0 {
                    return Err(ApiError::bad_request("holder restart force cannot be combined with a wait"));
                }
                let how = if p.force { Stop::Force } else { Stop::Idle(p.wait_secs) };
                restart(&req.ctx, &up, how, p.expected_pid).await
            }
        },
    );
}
