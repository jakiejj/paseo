//! One daemon per home: `daemon run` holds an exclusive lock on
//! `$PASEO_RS_HOME/daemon.pid` for its whole life and writes its pid there,
//! then its listen address on a second line so the CLI finds a daemon started
//! with `--listen`.
//!
//! The lock, not the pid, says whether a daemon runs: the OS drops it when the
//! process dies, so a stale file from a crash never blocks a start and a reused
//! pid never gets signalled. The file is left in place on exit; deleting it
//! would let a second daemon lock a fresh inode while a third still waits on
//! the old one.

use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PID_FILE: &str = "daemon.pid";

pub(crate) fn path(home: &Path) -> PathBuf {
    home.join(PID_FILE)
}

/// Held by the running daemon; the lock is released when this drops.
#[derive(Debug)]
pub struct PidLock {
    _file: File,
}

fn read_file(f: &mut File) -> Option<String> {
    let mut s = String::new();
    f.seek(SeekFrom::Start(0)).ok()?;
    f.read_to_string(&mut s).ok()?;
    Some(s)
}

fn read_pid(f: &mut File) -> Option<u32> {
    read_file(f)?.lines().next()?.trim().parse().ok()
}

/// Take the lock and record this process's pid and listen address, or fail
/// naming the daemon that holds it.
pub fn acquire(home: &Path, listen: &str) -> anyhow::Result<PidLock> {
    paseo_core::fsutil::private_dir(home)?;
    let mut f = paseo_core::fsutil::private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path(home))?;
    match f.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let pid = read_pid(&mut f).map_or_else(|| "unknown".into(), |p| p.to_string());
            anyhow::bail!(
                "a paseo daemon is already running for {} (pid {pid}, lock {}); \
                 stop it with `paseo daemon stop`",
                home.display(),
                path(home).display()
            );
        }
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    f.set_len(0)?;
    f.seek(SeekFrom::Start(0))?;
    writeln!(f, "{}\n{listen}", std::process::id())?;
    f.sync_all()?;
    Ok(PidLock { _file: f })
}

/// Pid of the daemon running for `home`, or `None` when nothing holds the lock.
pub fn running(home: &Path) -> anyhow::Result<Option<u32>> {
    let mut f = match File::open(path(home)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match f.try_lock_shared() {
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => match read_pid(&mut f) {
            Some(p) => Ok(Some(p)),
            None => anyhow::bail!("{} is locked but holds no pid", path(home).display()),
        },
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Listen address of the daemon running for `home`, or `None` when none runs
/// or it did not record one.
pub fn running_listen(home: &Path) -> Option<String> {
    let mut f = File::open(path(home)).ok()?;
    if !matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)) {
        return None;
    }
    let s = read_file(&mut f)?;
    let listen = s.lines().nth(1)?.trim();
    (!listen.is_empty()).then(|| listen.to_string())
}

/// Send SIGTERM to the running daemon and wait up to `timeout` for it to
/// release the lock. Returns the pid it stopped, or `None` if none ran.
#[cfg(unix)]
pub async fn stop(home: &Path, timeout: std::time::Duration) -> anyhow::Result<Option<u32>> {
    use rustix::process::{Pid, Signal, kill_process};
    let Some(pid) = running(home)? else {
        return Ok(None);
    };
    let p = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| anyhow::anyhow!("bad pid {pid} in {}", path(home).display()))?;
    kill_process(p, Signal::TERM).map_err(|e| anyhow::anyhow!("signal pid {pid}: {e}"))?;
    let deadline = tokio::time::Instant::now() + timeout;
    while running(home)?.is_some() {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "daemon (pid {pid}) did not stop within {}s",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(Some(pid))
}

/// Without signals there is no graceful stop: the daemon has no shutdown RPC.
/// Says so, naming the pid, when a daemon runs; `None` when none does.
#[cfg(not(unix))]
pub async fn stop(home: &Path, _timeout: std::time::Duration) -> anyhow::Result<Option<u32>> {
    match running(home)? {
        None => Ok(None),
        Some(pid) => anyhow::bail!(
            "`paseo daemon stop` is not supported on this platform; press Ctrl-C in the \
             daemon's console (pid {pid}), or `taskkill /F /PID {pid}` (skips the \
             graceful shutdown)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_fails_and_release_frees_it() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        assert_eq!(running(home)?, None);
        assert_eq!(running_listen(home), None);
        let lock = acquire(home, "127.0.0.1:7799")?;
        assert_eq!(running(home)?, Some(std::process::id()));
        assert_eq!(running_listen(home).as_deref(), Some("127.0.0.1:7799"));
        let err = acquire(home, "127.0.0.1:7799")
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains("already running"), "{err}");
        assert!(err.contains(&std::process::id().to_string()), "{err}");
        drop(lock);
        assert_eq!(running(home)?, None);
        assert_eq!(running_listen(home), None);
        // A stale file from a dead daemon does not block a start.
        let again = acquire(home, "127.0.0.1:7799")?;
        assert_eq!(running(home)?, Some(std::process::id()));
        drop(again);
        Ok(())
    }
}
