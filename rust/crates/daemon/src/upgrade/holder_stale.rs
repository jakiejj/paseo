//! After a deploy kept the holder because agents were busy, move it to this
//! build once they go idle, and alert when that takes hours.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use paseo_core::ids::now_ms;
use paseo_core::{Caller, Ctx};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::holder_restart::{Stop, restart};
use super::{UpgradeConfig, Upgrader, history};
use crate::holder_fixture::Front;

/// In `kv`, so the age of an old holder survives deploys.
const KEY: &str = "upgrade.stale_holder";
/// The alert when this daemon's own notifications are off: the next run of `scripts/rs-ci.sh`
/// posts and deletes it.
#[cfg(feature = "extras")]
const CI_ALERT: &str = "old-holder-alert";
const POLL: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
struct Stale {
    pid: u32,
    since: i64,
    #[serde(default)]
    alerted: bool,
    /// The build a restart was already tried for. The binary on disk can differ from the running
    /// daemon, and then every new holder is stale too: try once per build.
    #[serde(default)]
    tried: Option<String>,
}

/// Whether the agent holder runs the daemon's build, for `daemon.holder.status`.
#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct HolderUpdate {
    state: HolderUpdateState,
    /// When this daemon first found the old holder, in Unix milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<i64>,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum HolderUpdateState {
    /// The holder runs the daemon's build.
    Current,
    /// The holder runs another build. The daemon replaces it once agents are idle.
    Pending,
    /// The holder runs another build and the daemon does not replace it on its own.
    Kept,
}

fn report(up: &Upgrader, state: HolderUpdateState, since: Option<i64>) {
    *super::lock(&up.holder_update) = Some(HolderUpdate { state, since });
}

pub(super) fn watch(ctx: &Ctx, up: Arc<Upgrader>) {
    if !up.process.can_restart_holder || !crate::holder_attached(ctx) {
        return;
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let cancel = ctx.cancel.clone();
        tokio::select! {
            () = cancel.cancelled() => {}
            result = follow(&ctx, &up) => if let Err(e) = result {
                tracing::warn!("old agent holder check stopped: {e:#}");
            }
        }
    });
}

async fn follow(ctx: &Ctx, up: &Arc<Upgrader>) -> anyhow::Result<()> {
    let home = &ctx.config.home;
    let own = paseo_agents::holder::build(Some(crate::HOLDER_CODE));
    // Say what runs before the trial's verdict, which can take minutes.
    if let Ok(probe) = crate::holder_fixture::probe_holder(home).await {
        let state = if probe.build.as_deref() == Some(own.as_str()) {
            HolderUpdateState::Current
        } else {
            HolderUpdateState::Pending
        };
        report(up, state, None);
    }
    // A trial can still end in a hand-back.
    while unfinished(ctx, up) {
        tokio::time::sleep(POLL).await;
    }
    let running = crate::holder_fixture::probe_holder(home).await?.build;
    let saved: Option<Stale> = ctx
        .db
        .kv_get(KEY)
        .await?
        .and_then(|v| serde_json::from_str(&v).ok());
    if running.as_deref() == Some(own.as_str()) {
        report(up, HolderUpdateState::Current, None);
        if saved.is_some() {
            ctx.db.kv_delete(KEY).await?;
        }
        return Ok(());
    }
    let from = running.unwrap_or_else(|| "unknown".into());
    let pid = crate::holder_owner::recorded_pid(home).context("no agent holder process")?;
    let tried = saved.as_ref().and_then(|s| s.tried.clone());
    let mut stale = saved.filter(|s| s.pid == pid).unwrap_or(Stale {
        pid,
        since: now_ms(),
        alerted: false,
        tried: None,
    });
    stale.tried = tried;
    save(ctx, &stale).await?;

    // After a hand-back the holder can be newer than this daemon. An older build must not open a
    // store it cannot read.
    let store = home.join(crate::holder_fixture::STORE);
    let path = store.clone();
    let readable =
        tokio::task::spawn_blocking(move || crate::holder_owner::readable(&path)).await?;
    if let Err(e) = readable {
        report(up, HolderUpdateState::Kept, Some(stale.since));
        tracing::info!(from, to = own, "agent holder kept: newer store: {e:#}");
        return Ok(());
    }
    let may_restart = stale.tried.as_deref() != Some(own.as_str());
    let state = if may_restart {
        HolderUpdateState::Pending
    } else {
        HolderUpdateState::Kept
    };
    report(up, state, Some(stale.since));
    if !may_restart {
        tracing::warn!(
            from,
            to = own,
            "agent holder still runs another build after a restart"
        );
    }

    let cfg = UpgradeConfig::load(ctx).map_err(|e| anyhow::anyhow!(e.message))?;
    let idle_for = Duration::from_secs(cfg.refresh_idle_secs);
    let alert_after = i64::try_from(cfg.refresh_alert_secs.saturating_mul(1000))?;
    tracing::info!(
        from,
        to = own,
        "agent holder runs another build; replacing it once agents are idle"
    );
    let mut idle_since = None;
    loop {
        tokio::time::sleep(POLL).await;
        if unfinished(ctx, up) {
            idle_since = None;
            continue;
        }
        // The holder may be reconnecting: look again.
        let Ok(busy) = Front::busy_agents(ctx, &Caller::Internal).await else {
            idle_since = None;
            continue;
        };
        if !stale.alerted && now_ms().saturating_sub(stale.since) >= alert_after {
            let names: Vec<&str> = busy.iter().map(|a| a.id.as_str()).collect();
            tracing::warn!(
                from,
                to = own,
                busy = names.join(", "),
                "agent holder still runs an old build"
            );
            #[cfg(feature = "extras")]
            {
                let busy: Vec<_> = busy
                    .iter()
                    .map(|a| (a.provider.clone(), a.workspace_id.clone()))
                    .collect();
                if let Some(text) = paseo_extras::notify_old_holder(ctx, &busy).await {
                    let file = super::dir(home).join(CI_ALERT);
                    if let Err(e) = std::fs::write(&file, text) {
                        tracing::warn!("write {}: {e}", file.display());
                    }
                }
            }
            stale.alerted = true;
            save(ctx, &stale).await?;
        }
        if !busy.is_empty() || !may_restart {
            idle_since = None;
            continue;
        }
        let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() < idle_for {
            continue;
        }
        idle_since = None;
        if let Err(e) = crate::holder_owner::warm_store(&store, &ctx.cancel).await {
            report(up, HolderUpdateState::Kept, Some(stale.since));
            tracing::warn!(from, to = own, "agent holder kept: check its store: {e:#}");
            return Ok(());
        }
        stale.tried = Some(own.clone());
        save(ctx, &stale).await?;
        tracing::info!(
            from,
            to = own,
            "agents are idle: replacing the agent holder"
        );
        // Refused when a turn started since the last look; that agent is never interrupted.
        match restart(ctx, up, Stop::Idle(0), Some(pid)).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                tracing::info!("agent holder not replaced yet: {}", e.message);
                stale.tried = None;
                save(ctx, &stale).await?;
            }
        }
    }
}

fn unfinished(ctx: &Ctx, up: &Upgrader) -> bool {
    up.busy.load(Ordering::SeqCst)
        || history(&ctx.config.home)
            .last()
            .is_some_and(|r| !r.outcome.finished())
}

async fn save(ctx: &Ctx, stale: &Stale) -> anyhow::Result<()> {
    ctx.db.kv_set(KEY, serde_json::to_string(stale)?).await
}
