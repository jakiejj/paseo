//! `$PASEO_RS_HOME/daemon.log`, rotated by size: when a write would push it
//! past `max_bytes`, `daemon.log` becomes `daemon.log.1`, `.1` becomes `.2`,
//! and so on up to `keep` old files; the oldest is dropped.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const LOG_FILE: &str = "daemon.log";
/// Size at which the log rotates.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Rotated files kept next to the live one.
pub const KEEP: usize = 3;

struct Inner {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    file: File,
    size: u64,
}

fn open_append(path: &Path) -> std::io::Result<File> {
    paseo_core::fsutil::private_options()
        .create(true)
        .append(true)
        .open(path)
}

/// `daemon.log.<n>`: the `n`th newest rotated file.
pub fn rotated_path(path: &Path, n: usize) -> PathBuf {
    rotated(path, n)
}

fn rotated(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

impl Inner {
    fn rotate(&mut self) -> std::io::Result<()> {
        let _ = std::fs::remove_file(rotated(&self.path, self.keep));
        for n in (1..self.keep).rev() {
            let from = rotated(&self.path, n);
            if from.exists() {
                std::fs::rename(&from, rotated(&self.path, n + 1))?;
            }
        }
        std::fs::rename(&self.path, rotated(&self.path, 1))?;
        self.file = open_append(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

/// A cloneable, thread-safe writer for `tracing_subscriber::fmt`. The fmt
/// layer writes each event with one `write_all`, so events are never split
/// across files.
#[derive(Clone)]
pub struct RotatingLog(Arc<Mutex<Inner>>);

impl RotatingLog {
    pub fn open(path: PathBuf, max_bytes: u64, keep: usize) -> std::io::Result<Self> {
        let file = open_append(&path)?;
        let size = file.metadata()?.len();
        Ok(Self(Arc::new(Mutex::new(Inner {
            path,
            max_bytes,
            keep,
            file,
            size,
        }))))
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("log writer poisoned"))?;
        if g.size > 0 && g.size + buf.len() as u64 > g.max_bytes {
            g.rotate()?;
        }
        let n = g.file.write(buf)?;
        g.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.0.lock() {
            Ok(mut g) => g.file.flush(),
            Err(_) => Ok(()),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RotatingLog {
    type Writer = RotatingLog;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// ERROR events and panics this process logged; the upgrade trial fails on
/// any ([`crate::upgrade`]).
pub static ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts ERROR events into [`ERRORS`].
struct CountErrors;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountErrors {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::ERROR {
            ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Count panics into [`ERRORS`] and log them (a panicking task otherwise
/// leaves only stderr), then run the default hook.
fn count_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!("panicked: {info}");
        default(info);
    }));
}

/// Log to `$home/daemon.log` (rotated), and to stderr when someone reads it:
/// a terminal, or systemd's journal (`JOURNAL_STREAM`). Under launchd stderr
/// goes to a file that never rotates, so it gets nothing.
pub fn init(home: &Path) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let file = RotatingLog::open(home.join(LOG_FILE), MAX_BYTES, KEEP)?;
    let tty = std::io::stderr().is_terminal();
    let to_stderr = tty || std::env::var_os("JOURNAL_STREAM").is_some();
    // Colors only on a terminal; the journal would store the escape codes.
    let stderr = to_stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .with_ansi(tty)
            .with_writer(std::io::stderr)
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(file),
        )
        .with(stderr)
        .with(CountErrors)
        .try_init()?;
    count_panics();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_by_size_and_keeps_a_few() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(LOG_FILE);
        let mut log = RotatingLog::open(path.clone(), 100, 2)?;
        for i in 0..10 {
            log.write_all(format!("line {i:02} {}\n", "x".repeat(30)).as_bytes())?;
        }
        log.flush()?;
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        // 39-byte lines: two per file, the third would cross 100.
        assert_eq!(read(&path).lines().count(), 2);
        assert!(read(&path).contains("line 09"));
        assert!(read(&rotated(&path, 1)).contains("line 07"));
        assert!(read(&rotated(&path, 2)).contains("line 05"));
        assert!(!rotated(&path, 3).exists());
        for p in [path.clone(), rotated(&path, 1), rotated(&path, 2)] {
            assert!(std::fs::metadata(&p)?.len() <= 100);
        }
        // Reopening appends and keeps counting from the existing size.
        let mut again = RotatingLog::open(path.clone(), 100, 2)?;
        again.write_all(b"next\n")?;
        assert!(read(&path).contains("line 08"));
        again.write_all(&[b'y'; 60])?;
        assert_eq!(read(&path), "y".repeat(60));
        Ok(())
    }
}
