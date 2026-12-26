use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use tokio::time::Instant;

use super::{HolderBump, HolderRefresh, dir};
use crate::holder_owner::{OWNER_LOCK, check_store, claimed};

const TERM_WAIT: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(1);

fn marker(home: &Path) -> PathBuf {
    home.join(crate::AGENT_STORE_OWNER_FILE)
}

fn store(home: &Path) -> anyhow::Result<PathBuf> {
    Ok(crate::holder_fixture::marked_store(home, &marker(home))?.1)
}

fn snapshot_path(home: &Path, attempt: &str) -> PathBuf {
    dir(home).join(format!("{attempt}.agents.db"))
}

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

fn parse_capable(line: &str) -> Option<(u32, bool)> {
    let rest = line.strip_prefix("holder-capable protocol ")?;
    let (protocol, enabled) = rest.split_once(" enabled ")?;
    Some((protocol.parse().ok()?, enabled.parse().ok()?))
}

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
    let _daemon = crate::pidfile::acquire(home, listen)
        .context("hold the daemon lock while the holder is replaced")?;
    let how = match why {
        Replacement::Bump(_) => {
            stop_holder(home, cap, |wait| crate::holder_owner::stop(home, wait))
                .await
                .context("stop the running agent holder")?
        }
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

pub(super) enum Replacement {
    Bump(HolderBump),
    Refresh(HolderRefresh),
}

pub(super) enum HandOver {
    Replaced(String),
    Kept(String),
}

pub(super) fn passed(home: &Path, attempt: &str) {
    let _ = std::fs::remove_file(snapshot_path(home, attempt));
}

pub(super) struct Handback {
    pub restored: bool,
    pub error: Option<String>,
}

pub(super) async fn hand_back(
    home: &Path,
    record: &super::UpgradeRecord,
    candidate: &Path,
    cap: Duration,
    listen: &str,
    this: &Path,
) -> Handback {
    let mut restored = false;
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

fn endpoint_protocol(home: &Path) -> Option<u32> {
    let record = home
        .join(paseo_agents::holder::DIRECTORY)
        .join("endpoint.json");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(record).ok()?).ok()?;
    u32::try_from(v.get("protocol")?.as_u64()?).ok()
}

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

fn snapshot_store(store: &Path, dest: &Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(dest);
    let c = paseo_core::db::connect(store, rusqlite::OpenFlags::default())?;
    c.execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
    paseo_core::fsutil::restrict(dest, 0o600)?;
    Ok(())
}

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
