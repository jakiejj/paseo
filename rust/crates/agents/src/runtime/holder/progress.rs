//! Waiting on a process that is alive but slow, without a fixed timeout.
//!
//! A loaded host stalls fsync and page faults for minutes (Bakery saw a
//! 100 s stall), so a fixed deadline on a holder's start, stop or reply
//! fails work that would have finished. A [`Progress`] lets a wait go on
//! while the process lives and shows signs of work, up to a generous
//! `limit`, and ends it after `stall` with no sign at all: a deadlocked
//! process uses no CPU and waits on no disk.

use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long a wait may last, and how long it may see no progress.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    pub limit: Duration,
    pub stall: Duration,
}

impl Patience {
    /// A holder starting, stopping or answering one request.
    pub const HOLDER: Self = Self::PROCESS;
    /// Any daemon process doing one step: starting, staging an upgrade,
    /// answering a call.
    pub const PROCESS: Self = Self {
        limit: Duration::from_secs(600),
        stall: Duration::from_secs(180),
    };
}

/// The signs of work a process shows at one moment.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Sign {
    /// User plus system CPU time, in clock ticks, of all its threads.
    cpu: u64,
    /// Length of the log it writes.
    log: u64,
}

/// What one look at the process found.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    /// It is gone (or a zombie): stop waiting on it.
    Gone,
    /// It runs; the wait may go on.
    Working,
}

/// One wait on `pid` (when known), with `log` (when it writes one).
pub struct Progress {
    what: String,
    pid: Option<u32>,
    log: Option<PathBuf>,
    patience: Patience,
    started: Instant,
    moved: Instant,
    last: Option<Sign>,
}

impl Progress {
    pub fn new(
        what: impl Into<String>,
        pid: Option<u32>,
        log: Option<PathBuf>,
        patience: Patience,
    ) -> Self {
        let now = Instant::now();
        Self {
            what: what.into(),
            pid,
            log,
            patience,
            started: now,
            moved: now,
            last: None,
        }
    }

    /// Follow another process from now on (the pid that took over).
    pub fn follow(&mut self, pid: Option<u32>) {
        if pid != self.pid {
            self.pid = pid;
            self.last = None;
            self.moved = Instant::now();
        }
    }

    /// Look once. `Err` when the wait should end: past the limit, or no
    /// sign of progress for the stall time.
    pub fn check(&mut self) -> anyhow::Result<Seen> {
        let now = Instant::now();
        let seen = match self.pid {
            Some(pid) => match look(pid) {
                None => return Ok(Seen::Gone),
                // Nothing it does moves until someone resumes it.
                Some(Look::Stopped) => anyhow::bail!(
                    "{} is stopped by a signal or a debugger (pid {pid})",
                    self.what
                ),
                Some(Look::Running(sign, waiting_on_disk)) => {
                    let sign = Sign {
                        log: self.log_len(),
                        ..sign
                    };
                    if waiting_on_disk || self.last != Some(sign) {
                        self.moved = now;
                    }
                    self.last = Some(sign);
                    Seen::Working
                }
            },
            // Nothing to look at: only the limit applies.
            None => {
                self.moved = now;
                Seen::Working
            }
        };
        let waited = now - self.started;
        anyhow::ensure!(
            waited < self.patience.limit,
            "{} still not done after {}s",
            self.what,
            waited.as_secs()
        );
        let idle = now - self.moved;
        anyhow::ensure!(
            idle < self.patience.stall,
            "{} made no progress for {}s (no CPU time, disk wait or output)",
            self.what,
            idle.as_secs()
        );
        Ok(seen)
    }

    fn log_len(&self) -> u64 {
        self.log
            .as_ref()
            .and_then(|log| std::fs::metadata(log).ok())
            .map_or(0, |m| m.len())
    }
}

/// Await `work`, which process `pid` does (a holder answering on its
/// socket), for as long as that process runs and makes progress within
/// `patience`. Fails when it is gone, stalls or runs past the limit.
pub async fn patiently<T>(
    what: &str,
    pid: Option<u32>,
    patience: Patience,
    work: impl std::future::Future<Output = T>,
) -> anyhow::Result<T> {
    let mut work = std::pin::pin!(work);
    let mut progress = Progress::new(what, pid, None, patience);
    let mut look = tokio::time::interval(Duration::from_millis(250));
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            done = &mut work => return Ok(done),
            _ = look.tick() => {
                if progress.check()? == Seen::Gone {
                    // Its socket closes too; give the work a moment to see it.
                    return tokio::time::timeout(Duration::from_secs(1), work)
                        .await
                        .map_err(|_| anyhow::anyhow!("{what}: the process exited"));
                }
            }
        }
    }
}

/// What one look at a live process saw.
enum Look {
    /// Its CPU time, and whether a thread of it waits on the disk.
    Running(Sign, bool),
    /// Stopped by a signal (SIGSTOP) or a debugger.
    Stopped,
}

/// The process as it is now; `None` when it is gone or a zombie.
#[cfg(target_os = "linux")]
fn look(pid: u32) -> Option<Look> {
    // After the command name, which may hold spaces: state, ppid, ...;
    // utime and stime are fields 14 and 15 of the whole line.
    fn fields(stat: &str) -> Option<Vec<&str>> {
        Some(stat.rsplit_once(") ")?.1.split_whitespace().collect())
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f = fields(&stat)?;
    match f.first() {
        Some(&"Z" | &"X" | &"x") => return None,
        Some(&"T" | &"t") => return Some(Look::Stopped),
        _ => {}
    }
    let cpu = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    let waiting_on_disk = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|task| {
            std::fs::read_to_string(task.path().join("stat"))
                .ok()
                .and_then(|s| fields(&s).and_then(|f| f.first().map(|s| *s == "D")))
                .unwrap_or(false)
        });
    Some(Look::Running(Sign { cpu, log: 0 }, waiting_on_disk))
}

/// Without `/proc`: alive counts as progress, so only the limit applies.
#[cfg(not(target_os = "linux"))]
fn look(pid: u32) -> Option<Look> {
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)?;
    rustix::process::test_kill_process(pid).ok()?;
    Some(Look::Running(Sign::default(), true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_working_process_is_waited_on_and_a_gone_one_ends_the_wait() -> anyhow::Result<()> {
        let patience = Patience {
            limit: Duration::from_secs(60),
            stall: Duration::from_secs(30),
        };
        let mut me = Progress::new("this test", Some(std::process::id()), None, patience);
        assert_eq!(me.check()?, Seen::Working);
        let mut child = std::process::Command::new("true").spawn()?;
        let pid = child.id();
        child.wait()?;
        let mut gone = Progress::new("an exited child", Some(pid), None, patience);
        assert_eq!(gone.check()?, Seen::Gone);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_does_nothing_stalls_and_the_limit_holds() -> anyhow::Result<()> {
        let mut sleeper = std::process::Command::new("sleep").arg("30").spawn()?;
        let patience = Patience {
            limit: Duration::from_secs(60),
            stall: Duration::from_millis(300),
        };
        let mut wait = Progress::new("a sleeper", Some(sleeper.id()), None, patience);
        let mut stalled = None;
        for _ in 0..40 {
            if let Err(e) = wait.check() {
                stalled = Some(e);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let stalled = stalled.expect("a sleeping process never stalled");
        // A stopped one ends the wait at once.
        let pid = sleeper.id().to_string();
        std::process::Command::new("kill")
            .args(["-STOP", &pid])
            .status()?;
        let mut wait = Progress::new("a stopped sleeper", Some(sleeper.id()), None, patience);
        let stopped = (0..40)
            .find_map(|_| {
                let e = wait.check().err();
                if e.is_none() {
                    std::thread::sleep(Duration::from_millis(25));
                }
                e
            })
            .expect("a stopped process was waited on");
        assert!(
            format!("{stopped:#}").contains("stopped by a signal"),
            "{stopped:#}"
        );
        std::process::Command::new("kill")
            .args(["-CONT", &pid])
            .status()?;
        assert!(
            format!("{stalled:#}").contains("made no progress"),
            "{stalled:#}"
        );
        // A process that writes its log is making progress.
        let log = tempfile::NamedTempFile::new()?;
        let mut wait = Progress::new(
            "a sleeper with a log",
            Some(sleeper.id()),
            Some(log.path().to_path_buf()),
            patience,
        );
        for i in 0..12 {
            std::fs::write(log.path(), "x".repeat(i + 1))?;
            assert_eq!(wait.check()?, Seen::Working);
            std::thread::sleep(Duration::from_millis(50));
        }
        let limited = Patience {
            limit: Duration::from_millis(200),
            stall: Duration::from_secs(60),
        };
        let mut wait = Progress::new("a bounded wait", Some(std::process::id()), None, limited);
        std::thread::sleep(Duration::from_millis(250));
        let past = wait.check().expect_err("the limit did not hold");
        assert!(format!("{past:#}").contains("still not done"), "{past:#}");
        sleeper.kill()?;
        sleeper.wait()?;
        Ok(())
    }
}
