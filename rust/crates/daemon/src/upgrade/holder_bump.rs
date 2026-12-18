//! A holder protocol bump: the candidate speaks another agent session holder
//! protocol than the holder that runs the agents, so it cannot attach to it.
//! The upgrade replaces the holder along with the daemon:
//!
//! 1. Before the drain, [`detect`]: this daemon still attaches to the holder,
//!    and the candidate runs holder mode (`holder-capable`) with another
//!    protocol. Any other attach failure stays a preflight failure.
//! 2. In the standby, before the trial, holding the daemon lock as the
//!    cutover does, [`hand_over`]: stop the holder (`holder-stop`, waiting
//!    up to `drain_secs` for turns, retried while an approval is open; then
//!    SIGTERM, which interrupts what still runs), snapshot the agent store,
//!    and start the holder from the candidate on the same store. Its startup
//!    recovers the agents as after a restart.
//! 3. On a pass the candidate's holder stays. On a fail or a stop,
//!    [`hand_back`]: stop the candidate's holder the same way (its own
//!    `holder-stop`), restore the agent store snapshot if this build no
//!    longer reads the store, and start this build's holder.
//! 4. A daemon that starts after a standby died mid-bump ([`recover`]) stops
//!    a holder of another protocol and restores the store the same way; its
//!    start then starts this build's holder.
//!
//! SIGTERM is the fallback because a holder of any protocol stops cleanly on
//! it.
//!
//! A refresh replaces a holder the candidate could attach to but that runs
//! another build, so holder code ships without a protocol bump. Preflight
//! sets `holder_refresh` only while no agent is busy; [`hand_over`] then asks
//! the holder to stop once, without waiting. A holder that refuses (a turn
//! started meanwhile) keeps serving and the candidate attaches to it: a
//! refresh never interrupts a turn. The same rule applies on handback when
//! the candidate accepted work during its trial. After an interrupted
//! refresh [`recover`] leaves the compatible holder running.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use tokio::time::Instant;

use super::{HolderBump, HolderRefresh, dir};
use crate::holder_owner::{OWNER_LOCK, check_store, claimed};

/// How long a holder may take to exit after SIGTERM.
const TERM_WAIT: Duration = Duration::from_secs(60);
/// Between refused graceful stops (an open approval).
const RETRY: Duration = Duration::from_secs(1);

fn marker(home: &Path) -> PathBuf {
    home.join(crate::AGENT_STORE_OWNER_FILE)
}

fn store(home: &Path) -> anyhow::Result<PathBuf> {
    Ok(crate::holder_fixture::marked_store(home, &marker(home))?.1)
}

/// `upgrade/<attempt>.agents.db`: the agent store as the old holder left it.
fn snapshot_path(home: &Path, attempt: &str) -> PathBuf {
    dir(home).join(format!("{attempt}.agents.db"))
}

/// Before the drain, after the candidate's `holder-probe` failed: whether
/// the candidate runs holder mode with another protocol than the holder
/// this daemon attaches to.
pub(super) async fn detect(
    home: &Path,
    candidate: &Path,
    ours: u32,
) -> anyhow::Result<Option<HolderBump>> {
    let output = super::run_candidate(home, candidate, "holder-capable").await?;
    if !output.status.success() {
        return Ok(None);
    }
    let said = String::from_utf8_lossy(&output.stdout);
    let Some((protocol, enabled)) = parse_capable(said.trim()) else {
        return Ok(None);
    };
    Ok((enabled && protocol != ours).then_some(HolderBump {
        from: ours,
        to: protocol,
    }))
}

/// `holder-capable protocol <n> enabled <bool>` ([`super::holder_capable_line`]).
fn parse_capable(line: &str) -> Option<(u32, bool)> {
    let rest = line.strip_prefix("holder-capable protocol ")?;
    let (protocol, enabled) = rest.split_once(" enabled ")?;
    Some((protocol.parse().ok()?, enabled.parse().ok()?))
}

/// The standby's step before the trial; see the module docs. Returns the
/// note for the trial record. On an error this build's holder serves the
/// store again, or the error says why it does not.
pub(super) async fn hand_over(
    home: &Path,
    attempt: &str,
    why: &Replacement,
    candidate: &Path,
    cap: Duration,
    listen: &str,
    this: &Path,
) -> anyhow::Result<HandOver> {
    let store = store(home)?;
    // As for the cutover: no daemon starts on the home meanwhile. The lock
    // records the address the standby holds: the holder takes the agents'
    // MCP URL from it.
    let _daemon = crate::pidfile::acquire(home, listen)
        .context("hold the daemon lock while the holder is replaced")?;
    let how = match why {
        Replacement::Bump(_) => {
            stop_holder(home, cap, |wait| crate::holder_owner::stop(home, wait))
                .await
                .context("stop the running agent holder")?
        }
        // Only an idle holder: it refuses at once while a turn runs or an
        // approval waits, and then keeps serving.
        Replacement::Refresh(r) => match crate::holder_owner::stop(home, 0).await {
            Ok(()) => "stopped idle".to_string(),
            Err(e) => {
                return Ok(HandOver::Kept(format!(
                    "agent holder build {} kept, not {}: {e:#}",
                    r.from.as_deref().unwrap_or("unknown"),
                    r.to
                )));
            }
        },
    };
    let snapshot = snapshot_path(home, attempt);
    let started = async {
        let (s, d) = (store.clone(), snapshot.clone());
        tokio::task::spawn_blocking(move || snapshot_store(&s, &d))
            .await?
            .context("snapshot the agent store")?;
        crate::holder_fixture::ensure_started_candidate(home, &marker(home), candidate)
            .await
            .context("start the candidate's agent holder")
    }
    .await;
    if let Err(error) = started {
        let back = async {
            let h = home.to_path_buf();
            tokio::task::spawn_blocking(move || terminate(&h, None)).await??;
            restore(home, attempt)?;
            crate::holder_fixture::ensure_started(home, &marker(home), this).await
        }
        .await;
        let _ = std::fs::remove_file(&snapshot);
        return Err(match back {
            Ok(()) => error,
            Err(back) => error.context(format!("restarting this build's agent holder: {back:#}")),
        });
    }
    let change = match why {
        Replacement::Bump(b) => format!("protocol {} to {}", b.from, b.to),
        Replacement::Refresh(r) => format!(
            "build {} to {}",
            r.from.as_deref().unwrap_or("unknown"),
            r.to
        ),
    };
    Ok(HandOver::Replaced(format!(
        "agent holder {change}: the old holder {how}; the candidate's holder runs the agents"
    )))
}

/// Why the standby replaces the holder.
pub(super) enum Replacement {
    /// The candidate cannot attach: the holder is replaced, interrupting
    /// turns that outlast the wait.
    Bump(HolderBump),
    /// The candidate attaches but is another build: the holder is replaced
    /// only while idle.
    Refresh(HolderRefresh),
}

/// What [`hand_over`] did, with the note for the trial record.
pub(super) enum HandOver {
    Replaced(String),
    /// A refresh found the holder busy; it keeps serving.
    Kept(String),
}

/// After a pass: the snapshot is not needed.
pub(super) fn passed(home: &Path, attempt: &str) {
    let _ = std::fs::remove_file(snapshot_path(home, attempt));
}

/// What [`hand_back`] did.
pub(super) struct Handback {
    /// The snapshot replaced an agent store this build no longer reads.
    pub restored: bool,
    /// Why this build's holder does not run; serving again fails closed.
    pub error: Option<String>,
}

/// After a fail or a stop; see the module docs. `cap` bounds the wait for
/// the candidate holder's turns.
pub(super) async fn hand_back(
    home: &Path,
    record: &super::UpgradeRecord,
    candidate: &Path,
    cap: Duration,
    listen: &str,
    this: &Path,
) -> Handback {
    let mut restored = false;
    // A candidate that has not exited yet may still hold it. The address
    // as in [`hand_over`].
    let _daemon = crate::pidfile::acquire(home, listen)
        .inspect_err(|e| tracing::warn!("upgrade handback: {e:#}"))
        .ok();
    let result = async {
        if record.holder_bump.is_some() {
            stop_holder(home, cap, |wait| candidate_stop(home, candidate, wait))
                .await
                .context("stop the candidate's agent holder")?;
        } else if let Err(e) = crate::holder_owner::stop(home, 0).await
            && claimed(home)?
        {
            // A failed trial can leave work waiting for the standby to serve
            // again. Verify the live owner before discarding its backup.
            crate::holder_probe(home)
                .await
                .context("probe the refreshed agent holder")?;
            tracing::info!("upgrade handback: keeping the refreshed holder: {e:#}");
            passed(home, &record.attempt);
            return Ok(());
        }
        restored = restore(home, &record.attempt)?;
        crate::holder_fixture::ensure_started(home, &marker(home), this)
            .await
            .context("start this build's agent holder")
    }
    .await;
    if let Err(e) = &result {
        tracing::warn!("upgrade handback: {e:#}");
    }
    Handback {
        restored,
        error: result
            .err()
            .map(|e| format!("agent holder handback: {e:#}")),
    }
}

/// After a standby died mid-bump, before this daemon starts its holder:
/// stop a holder of another protocol and restore the agent store if this
/// build no longer reads it. Returns whether it restored.
pub(super) fn recover(home: &Path, attempt: &str) -> bool {
    let result = (|| {
        if std::fs::symlink_metadata(marker(home)).is_err() {
            return anyhow::Ok(false);
        }
        let ours = paseo_agents::holder::protocol();
        if let Some(theirs) = endpoint_protocol(home)
            && theirs != ours
            && claimed(home)?
        {
            tracing::warn!(
                theirs,
                ours,
                "upgrade recovery: stopping the agent holder the interrupted protocol bump left"
            );
            terminate(home, None)?;
        }
        if claimed(home)? {
            // This build's holder: it reads the store.
            let _ = std::fs::remove_file(snapshot_path(home, attempt));
            return Ok(false);
        }
        restore(home, attempt)
    })();
    result.unwrap_or_else(|e| {
        tracing::warn!("upgrade recovery: agent holder: {e:#}");
        false
    })
}

/// The protocol in the holder's endpoint record, when one is published.
fn endpoint_protocol(home: &Path) -> Option<u32> {
    let record = home
        .join(paseo_agents::holder::DIRECTORY)
        .join("endpoint.json");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(record).ok()?).ok()?;
    u32::try_from(v.get("protocol")?.as_u64()?).ok()
}

/// Stop the holder that owns the store: `graceful(wait_secs)` until it
/// succeeds or `cap` passes, then SIGTERM. Returns how it stopped.
async fn stop_holder<F, Fut>(home: &Path, cap: Duration, mut graceful: F) -> anyhow::Result<String>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let deadline = Instant::now() + cap;
    let refused = loop {
        if !claimed(home)? {
            return Ok("was not running".into());
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .as_secs()
            .min(paseo_agents::holder::MAX_STOP_WAIT_SECS);
        match graceful(wait).await {
            Ok(()) => return Ok("stopped with its turns finished".into()),
            Err(e) if Instant::now() + RETRY >= deadline => break e,
            Err(e) => {
                tracing::info!("upgrade: agent holder stop refused, retrying: {e:#}");
                tokio::time::sleep(RETRY).await;
            }
        }
    };
    tracing::warn!("upgrade: agent holder stop refused ({refused:#}); interrupting its turns");
    let h = home.to_path_buf();
    tokio::task::spawn_blocking(move || terminate(&h, None)).await??;
    Ok(format!(
        "was stopped with SIGTERM, interrupting its turns ({refused:#})"
    ))
}

/// The candidate's `daemon holder-stop`: it speaks the protocol of the
/// holder it started.
async fn candidate_stop(home: &Path, candidate: &Path, wait: u64) -> anyhow::Result<()> {
    let wait_arg = format!("--wait={wait}s");
    let output = super::run_candidate_with(
        home,
        candidate,
        &["holder-stop", &wait_arg],
        Duration::from_secs(wait) + Duration::from_secs(30),
    )
    .await?;
    ensure!(
        output.status.success(),
        "the candidate's holder-stop failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// SIGTERM the holder that owns the store, and wait until it has released
/// the store and removed its endpoint.
pub(super) fn terminate(home: &Path, expected_pid: Option<u32>) -> anyhow::Result<()> {
    if !claimed(home)? {
        return Ok(());
    }
    let pid = std::fs::read_to_string(home.join(OWNER_LOCK))
        .ok()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .and_then(rustix::process::Pid::from_raw)
        .context("the agent holder's owner lock names no pid")?;
    if let Some(expected) = expected_pid {
        ensure!(
            u32::try_from(pid.as_raw_nonzero().get()).ok() == Some(expected)
                && crate::holder_status::lock_owner(&home.join(OWNER_LOCK))? == Some(expected),
            "the agent holder changed; refusing to signal a different process"
        );
    }
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .with_context(|| format!("SIGTERM the agent holder (pid {})", pid.as_raw_nonzero()))?;
    let deadline = std::time::Instant::now() + TERM_WAIT;
    while claimed(home)? {
        ensure!(
            std::time::Instant::now() < deadline,
            "the agent holder (pid {}) still owns the store {}s after SIGTERM",
            pid.as_raw_nonzero(),
            TERM_WAIT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    // Its last database connections close as the process exits.
    let gone = std::time::Instant::now() + Duration::from_secs(5);
    while rustix::process::test_kill_process(pid).is_ok() && std::time::Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(25));
    }
    ensure!(
        !home.join(paseo_agents::holder::DIRECTORY).try_exists()?,
        "the agent holder exited without removing its endpoint"
    );
    Ok(())
}

/// `VACUUM INTO` a private copy of the stopped holder's store.
fn snapshot_store(store: &Path, dest: &Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(dest);
    let c = paseo_core::db::connect(store, rusqlite::OpenFlags::default())?;
    c.execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
    paseo_core::fsutil::restrict(dest, 0o600)?;
    Ok(())
}

/// With no holder running: keep the agent store when this build can own it,
/// else set it aside as `upgrade/<attempt>.failed.agents.db` and put the
/// snapshot back. Removes the snapshot. Returns whether it restored.
fn restore(home: &Path, attempt: &str) -> anyhow::Result<bool> {
    let snapshot = snapshot_path(home, attempt);
    let store = store(home)?;
    let restored = match check_store(&store, None) {
        Ok(()) => false,
        Err(e) => {
            ensure!(
                snapshot.exists(),
                "{e:#}; there is no snapshot of the agent store to restore"
            );
            tracing::warn!("upgrade handback: {e:#}; restoring the agent store snapshot");
            for suffix in ["", "-wal", "-shm"] {
                let from = super::sibling(&store, suffix);
                if from.exists() {
                    std::fs::rename(
                        &from,
                        dir(home).join(format!("{attempt}.failed.agents.db{suffix}")),
                    )?;
                }
            }
            std::fs::copy(&snapshot, &store)?;
            paseo_core::fsutil::restrict(&store, 0o600)?;
            true
        }
    };
    let _ = std::fs::remove_file(&snapshot);
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detects_bump_from_existing_probe_without_reopening_the_holder() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let candidate = dir.path().join("candidate");
        std::fs::write(
            &candidate,
            "#!/bin/sh\necho 'holder-capable protocol 9 enabled true'\n",
        )?;
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700))?;
        let bump = detect(dir.path(), &candidate, 8).await?.unwrap();
        assert_eq!((bump.from, bump.to), (8, 9));
        assert!(detect(dir.path(), &candidate, 9).await?.is_none());
        Ok(())
    }

    #[test]
    fn reads_the_capable_line() {
        assert_eq!(
            parse_capable(&super::super::holder_capable_line(true)),
            Some((paseo_agents::holder::protocol(), true))
        );
        assert_eq!(
            parse_capable("holder-capable protocol 9 enabled false"),
            Some((9, false))
        );
        assert_eq!(parse_capable("no holder support"), None);
    }
}
