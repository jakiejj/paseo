use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use paseo_protocol::ApiError;

use crate::runner::ApiResult;

pub const LOCK_FILE: &str = "paseo.lock";

const POLL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub struct WcLock {
    _file: File,
}

pub fn lock_path(root: &Path) -> PathBuf {
    root.join(".jj").join(LOCK_FILE)
}

impl WcLock {
    pub async fn acquire(root: &Path, timeout: Duration) -> ApiResult<WcLock> {
        let file = open(root)?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(WcLock { _file: file }),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(ApiError::from_io(&e)),
            }
            if Instant::now() >= deadline {
                return Err(busy(root));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    pub fn acquire_blocking(
        root: &Path,
        timeout: Duration,
        notice: Duration,
        on_wait: impl FnOnce(),
    ) -> ApiResult<WcLock> {
        let file = open(root)?;
        let start = Instant::now();
        let mut on_wait = Some(on_wait);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(WcLock { _file: file }),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(ApiError::from_io(&e)),
            }
            let waited = start.elapsed();
            if waited >= timeout {
                return Err(busy(root));
            }
            if waited >= notice
                && let Some(f) = on_wait.take()
            {
                f();
            }
            std::thread::sleep(POLL);
        }
    }

    #[cfg(unix)]
    pub fn keep_across_exec(&self) -> std::io::Result<()> {
        use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
        let flags = fcntl_getfd(&self._file)?;
        fcntl_setfd(&self._file, flags - FdFlags::CLOEXEC)?;
        Ok(())
    }

    pub fn try_acquire(root: &Path) -> ApiResult<Option<WcLock>> {
        let file = open(root)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(WcLock { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(ApiError::from_io(&e)),
        }
    }
}

fn open(root: &Path) -> ApiResult<File> {
    let dot_jj = root.join(".jj");
    if !dot_jj.is_dir() {
        return Err(ApiError::not_found(format!(
            "{} is not a jj workspace",
            root.display()
        )));
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dot_jj.join(LOCK_FILE))
        .map_err(|e| ApiError::from_io(&e))
}

fn busy(root: &Path) -> ApiError {
    ApiError::unavailable(format!(
        "another jj command is still running in {}",
        root.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> anyhow::Result<tempfile::TempDir> {
        let d = tempfile::tempdir()?;
        std::fs::create_dir(d.path().join(".jj"))?;
        Ok(d)
    }

    #[tokio::test]
    async fn a_second_holder_waits_until_the_first_lets_go() -> anyhow::Result<()> {
        let ws = workspace()?;
        let first = WcLock::acquire(ws.path(), Duration::from_secs(5)).await?;
        assert!(WcLock::try_acquire(ws.path())?.is_none());
        let err = WcLock::acquire(ws.path(), Duration::from_millis(50))
            .await
            .err();
        assert_eq!(err.map(|e| e.code), Some("unavailable".to_string()));

        let root = ws.path().to_path_buf();
        let waiter =
            tokio::spawn(async move { WcLock::acquire(&root, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        drop(first);
        let second = waiter.await??;
        drop(second);
        assert!(WcLock::try_acquire(ws.path())?.is_some());
        Ok(())
    }

    #[test]
    fn the_blocking_form_says_once_that_it_waits() -> anyhow::Result<()> {
        let ws = workspace()?;
        let held = WcLock::try_acquire(ws.path())?;
        assert!(held.is_some());
        let mut said = 0;
        let r = WcLock::acquire_blocking(
            ws.path(),
            Duration::from_millis(100),
            Duration::from_millis(20),
            || said += 1,
        );
        assert_eq!(r.err().map(|e| e.code), Some("unavailable".to_string()));
        assert_eq!(said, 1);
        drop(held);
        let got =
            WcLock::acquire_blocking(ws.path(), Duration::from_secs(1), Duration::ZERO, || {});
        assert!(got.is_ok());
        Ok(())
    }

    #[test]
    fn a_directory_without_jj_is_not_found() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let err = WcLock::try_acquire(d.path()).err();
        assert_eq!(err.map(|e| e.code), Some("not_found".to_string()));
        Ok(())
    }
}
