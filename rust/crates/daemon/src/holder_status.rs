//! `paseo daemon holder-status`: the state of a marked home's agent holder,
//! and whether starting the daemon again is safe.
//!
//! It reads; it never removes an endpoint, starts or signals a holder,
//! touches the marker, or takes the controller lease. Lock owners come from
//! `/proc/locks` on Linux, so a starting holder or daemon never finds the
//! lock taken by this check. The endpoint gets a passive probe hello.
//!
//! Every fail-closed holder start in the daemon carries the same diagnosis
//! ([`unavailable`]).

use std::path::Path;
use std::time::Duration;

use serde::Serialize;

use crate::holder_owner::OWNER_LOCK;
use crate::upgrade::UpgradeOutcome;

/// What owns the marked store, as far as the home shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// No ownership marker: the legacy daemon owns the agents.
    NotMarked,
    /// The marker does not name the private store.
    MarkerInvalid,
    /// The marked store fails its checks.
    StoreUnusable,
    /// A holder owns the store and answers on its endpoint.
    Serving,
    /// A holder owns the store and has not published its endpoint yet.
    Starting,
    /// A holder owns the store and does not answer.
    Unreachable,
    /// No holder owns the store, and the last one left its endpoint: it
    /// exited without a clean stop.
    Died,
    /// No holder owns the store and no endpoint is left.
    Stopped,
    /// The lock owner, the recorded holder and the endpoint disagree.
    Conflict,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotMarked => "not_marked",
            Self::MarkerInvalid => "marker_invalid",
            Self::StoreUnusable => "store_unusable",
            Self::Serving => "serving",
            Self::Starting => "starting",
            Self::Unreachable => "unreachable",
            Self::Died => "died",
            Self::Stopped => "stopped",
            Self::Conflict => "conflict",
        }
    }
}

/// Whether starting the daemon (`paseo daemon run` with `[holder] enabled`)
/// can be tried again now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    /// It attaches to the serving holder, or starts one on the same store.
    Safe,
    /// Something is in progress; check again shortly.
    Wait,
    /// No start succeeds until an operator acts; `next` says what.
    Manual,
}

/// What the home shows, gathered read-only.
#[derive(Debug, Default, Serialize)]
pub struct Facts {
    pub marked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_error: Option<String>,
    /// The process holding the store's owner lock exclusively.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_pid: Option<u32>,
    /// The pid the owner lock file records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_process: Option<ProcessFacts>,
    /// The `agent-holder` endpoint directory exists.
    pub endpoint: bool,
    /// It has its private record.
    pub endpoint_record: bool,
    /// The protocol of the holder that answered the passive probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    /// The process that answered it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_pid: Option<u32>,
    /// The holder's last granted controller lease; a probe never takes one,
    /// and each controller attach or reattach adds one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_error: Option<String>,
    /// Adapter process groups the store records that still run.
    pub live_adapters: Vec<u32>,
    /// The daemon holding the home's pid lock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<UpgradeFacts>,
}

#[derive(Debug, Serialize)]
pub struct ProcessFacts {
    /// Runs `paseo daemon holder-run`.
    pub holder_run: bool,
    /// Stopped by a signal or a debugger.
    pub stopped: bool,
}

#[derive(Debug, Serialize)]
pub struct UpgradeFacts {
    pub attempt: String,
    pub outcome: UpgradeOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub home: String,
    pub state: State,
    pub retry: Retry,
    pub summary: String,
    pub next: String,
    pub facts: Facts,
}

/// Every marked state names the authority: the holder may have written
/// agent state that the legacy rows never saw.
const KEEP_MARKER: &str = "Keep the marker: the marked store is the only current copy of the \
     agents, and the legacy rows in paseo.db may be stale.";

/// How long the passive probe may take, on top of its own I/O timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn status(home: &Path) -> anyhow::Result<Status> {
    let home = home.canonicalize()?;
    let facts = gather(&home).await?;
    let (state, retry, summary, next) = classify(&facts);
    Ok(Status {
        home: home.display().to_string(),
        state,
        retry,
        summary,
        next,
        facts,
    })
}

/// `error` from a fail-closed holder start or attach, with the diagnosis.
pub(crate) async fn unavailable(home: &Path, error: anyhow::Error) -> anyhow::Error {
    let error = match status(home).await {
        Ok(s) => error.context(format!(
            "agent holder {}: {} {} (details: paseo daemon holder-status)",
            s.state.label(),
            s.summary,
            s.next
        )),
        Err(e) => error.context(format!(
            "the agent holder is unavailable and its status could not be read: {e:#}"
        )),
    };
    tracing::error!("{error:#}");
    error
}

async fn gather(home: &Path) -> anyhow::Result<Facts> {
    let mut f = Facts {
        marked: crate::agent_store_marked(home)?,
        daemon_pid: lock_owner(&crate::pidfile::path(home))?,
        upgrade: crate::upgrade::history(home).pop().map(|r| UpgradeFacts {
            attempt: r.attempt,
            outcome: r.outcome,
            reason: r.reason,
        }),
        ..Facts::default()
    };
    if !f.marked {
        return Ok(f);
    }
    let marker = home.join(crate::AGENT_STORE_OWNER_FILE);
    let store = match crate::holder_fixture::marked_store(home, &marker) {
        Ok((_, store)) => store,
        Err(e) => {
            f.marker_error = Some(format!("{e:#}"));
            return Ok(f);
        }
    };
    f.store = Some(store.display().to_string());
    let host = crate::holder_owner::host_id(home).ok();
    match crate::holder_owner::check_store(&store, host.as_deref()) {
        Ok(()) => match paseo_provider::procs::live_recorded(&store) {
            Ok(groups) => f.live_adapters = groups,
            Err(e) => f.store_error = Some(format!("read its adapter processes: {e:#}")),
        },
        Err(e) => f.store_error = Some(format!("{e:#}")),
    }
    let lock = home.join(OWNER_LOCK);
    f.recorded_pid = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|s| s.trim().parse().ok());
    f.lock_pid = lock_owner(&lock)?;
    f.lock_process = f.lock_pid.map(process_facts);
    let endpoint = home.join(paseo_agents::holder::DIRECTORY);
    f.endpoint = std::fs::symlink_metadata(&endpoint).is_ok();
    f.endpoint_record = endpoint.join("endpoint.json").exists();
    if f.endpoint_record {
        let probe = tokio::time::timeout(
            PROBE_TIMEOUT,
            paseo_agents::holder::Controller::probe(home, &store),
        )
        .await;
        match probe {
            Ok(Ok(probe)) => {
                f.protocol = Some(probe.protocol);
                f.peer_pid = probe.pid;
                f.lease = Some(probe.lease);
            }
            Ok(Err(e)) => f.probe_error = Some(format!("{e:#}")),
            Err(_) => f.probe_error = Some("the probe timed out".into()),
        }
    }
    Ok(f)
}

/// The state, retry verdict, what it means and what to do, from the facts.
pub fn classify(f: &Facts) -> (State, Retry, String, String) {
    use Retry::{Manual, Safe, Wait};
    if !f.marked {
        return (
            State::NotMarked,
            Safe,
            "this home is not cut over to an agent holder; the legacy daemon owns its agents."
                .into(),
            "Start the daemon; with `[holder] enabled = true`, its next upgrade cuts the home over."
                .into(),
        );
    }
    if let Some(e) = &f.marker_error {
        return (
            State::MarkerInvalid,
            Manual,
            format!("the agent store ownership marker is not valid: {e}."),
            format!(
                "No daemon starts until it names the private store agent-runtime/paseo.db \
                 again. {KEEP_MARKER}"
            ),
        );
    }
    if let Some(e) = &f.store_error {
        return (
            State::StoreUnusable,
            Manual,
            format!("the marked agent store fails its checks: {e}."),
            format!(
                "No holder opens it and no daemon starts until agent-runtime/paseo.db itself \
                 is recovered. {KEEP_MARKER}"
            ),
        );
    }
    let adapters = if f.live_adapters.is_empty() {
        "No adapter process it recorded still runs.".to_string()
    } else {
        format!(
            "Adapter process groups it recorded still run: {:?}.",
            f.live_adapters
        )
    };
    let Some(pid) = f.lock_pid else {
        if f.protocol.is_some() {
            let peer = f
                .peer_pid
                .map(|p| format!(" (pid {p})"))
                .unwrap_or_default();
            return (
                State::Conflict,
                Manual,
                format!(
                    "a process{peer} answers on agent-holder/ but no process holds the store's \
                     owner lock."
                ),
                format!(
                    "Find out what answers before anything else; no daemon starts a holder \
                     beside it. {KEEP_MARKER}"
                ),
            );
        }
        if f.endpoint {
            return (
                State::Died,
                Safe,
                format!(
                    "no holder owns the store, and the last one exited without a clean stop: \
                     its endpoint agent-holder/ is left behind. {adapters}"
                ),
                format!(
                    "The next daemon start recovers it: a new holder takes the owner lock, \
                     clears the stale endpoint, stops the adapters the dead one left and \
                     reopens the same store. {KEEP_MARKER}"
                ),
            );
        }
        if let Some(u) = f.upgrade.as_ref().filter(|u| !u.outcome.finished()) {
            return (
                State::Stopped,
                Wait,
                format!(
                    "no holder runs, and upgrade {} is {:?}.",
                    u.attempt, u.outcome
                ),
                "Let the upgrade finish (paseo daemon upgrades) and check again.".into(),
            );
        }
        return (
            State::Stopped,
            Safe,
            format!("no holder owns the store and none left an endpoint. {adapters}"),
            "Start the daemon with `[holder] enabled = true`: it starts a holder on the same \
             store, which first stops recorded adapters that are left."
                .into(),
        );
    };
    let holder = f.lock_process.as_ref().is_some_and(|p| p.holder_run);
    if !holder || f.recorded_pid.is_some_and(|r| r != pid) {
        let recorded = f.recorded_pid.map_or("none".to_string(), |r| r.to_string());
        return (
            State::Conflict,
            Manual,
            format!(
                "pid {pid} holds the store's owner lock but is not the holder it records \
                 (recorded {recorded}{}).",
                if holder {
                    ""
                } else {
                    ", not paseo daemon holder-run"
                }
            ),
            format!(
                "Find out what pid {pid} is before anything else; no daemon attaches to or \
                 starts a holder while it holds the lock. {KEEP_MARKER}"
            ),
        );
    }
    if f.protocol.is_some() {
        if let Some(peer) = f.peer_pid.filter(|&p| p != pid) {
            return (
                State::Conflict,
                Manual,
                format!("pid {peer} answers on agent-holder/ but pid {pid} owns the store."),
                format!(
                    "Find out what pid {peer} is before anything else; no daemon attaches. \
                     {KEEP_MARKER}"
                ),
            );
        }
        return (
            State::Serving,
            Safe,
            format!("holder pid {pid} owns the store and answers."),
            "Starting the daemon with `[holder] enabled = true` attaches to it.".into(),
        );
    }
    if !f.endpoint {
        return (
            State::Starting,
            Wait,
            format!("holder pid {pid} owns the store and has not published its endpoint yet."),
            format!(
                "Check again in a few seconds. If it stays like this, stop pid {pid} with \
                 SIGTERM (a clean stop ends its adapters), wait for it to exit and check again."
            ),
        );
    }
    let why = f
        .probe_error
        .as_deref()
        .unwrap_or("its endpoint has no record");
    let stopped = f.lock_process.as_ref().is_some_and(|p| p.stopped);
    let next = if stopped {
        format!(
            "Pid {pid} is stopped by a signal or a debugger: resume it (SIGCONT) and check \
             again. Meanwhile no daemon attaches or starts another holder: it may still run \
             adapters."
        )
    } else {
        format!(
            "It may still run adapters, so no daemon attaches or starts another holder. Check \
             again; if it still does not answer, stop pid {pid} with SIGTERM, wait for it to \
             exit and check again."
        )
    };
    (
        State::Unreachable,
        Manual,
        format!("holder pid {pid} owns the store but does not answer: {why}."),
        next,
    )
}

/// The process holding `path`'s exclusive flock, read from `/proc/locks`:
/// a `FLOCK WRITE` entry on the file's inode whose process has the file
/// open. (`/proc/locks` names the superblock's device, which on btrfs is not
/// the one `stat` reports, so the open file decides.)
#[cfg(target_os = "linux")]
pub(crate) fn lock_owner(path: &Path) -> anyhow::Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    let inode = match std::fs::metadata(path) {
        Ok(m) => m.ino(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let path = path.canonicalize()?;
    let locks = std::fs::read_to_string("/proc/locks")?;
    Ok(flock_writers(&locks, inode).into_iter().find(|&pid| {
        std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == path))
        })
    }))
}

/// Without `/proc/locks`: a shared try-lock, released at once, and the pid
/// the file records.
#[cfg(not(target_os = "linux"))]
pub(crate) fn lock_owner(path: &Path) -> anyhow::Result<Option<u32>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(None),
        Err(std::fs::TryLockError::WouldBlock) => Ok(std::fs::read_to_string(path)?
            .lines()
            .next()
            .and_then(|l| l.trim().parse().ok())),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Pids with an exclusive flock on `inode`, from `/proc/locks` text such as
/// `3: FLOCK  ADVISORY  WRITE 1234 00:18:5678 0 EOF`. Blocked waiters
/// (`3: -> FLOCK …`) hold nothing.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn flock_writers(locks: &str, inode: u64) -> Vec<u32> {
    locks
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let on_inode = f
                .get(5)
                .and_then(|id| id.rsplit(':').next())
                .is_some_and(|ino| ino.parse() == Ok(inode));
            (f.get(1) == Some(&"FLOCK") && f.get(3) == Some(&"WRITE") && on_inode)
                .then(|| f.get(4)?.parse().ok())
                .flatten()
        })
        .collect()
}

fn process_facts(pid: u32) -> ProcessFacts {
    let (state, args) = process(pid).unwrap_or_default();
    ProcessFacts {
        holder_run: args.windows(2).any(|w| w == ["daemon", "holder-run"]),
        stopped: matches!(state, 'T' | 't'),
    }
}

/// State letter and arguments of a live process.
#[cfg(target_os = "linux")]
fn process(pid: u32) -> Option<(char, Vec<String>)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let state = stat[stat.rfind(')')? + 1..].trim_start().chars().next()?;
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args = args
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    Some((state, args))
}

#[cfg(not(target_os = "linux"))]
fn process(pid: u32) -> Option<(char, Vec<String>)> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat=,args="])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut words = text.split_whitespace();
    let state = words.next()?.chars().next()?;
    Some((state, words.map(str::to_owned).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holder(pid: u32) -> Facts {
        Facts {
            marked: true,
            store: Some("/h/agent-runtime/paseo.db".into()),
            lock_pid: Some(pid),
            recorded_pid: Some(pid),
            lock_process: Some(ProcessFacts {
                holder_run: true,
                stopped: false,
            }),
            endpoint: true,
            endpoint_record: true,
            protocol: Some(6),
            peer_pid: Some(pid),
            ..Facts::default()
        }
    }

    fn free() -> Facts {
        Facts {
            marked: true,
            store: Some("/h/agent-runtime/paseo.db".into()),
            recorded_pid: Some(7),
            ..Facts::default()
        }
    }

    #[test]
    fn classifies_every_state() {
        let state = |f: &Facts| {
            let (s, r, _, _) = classify(f);
            (s, r)
        };
        assert_eq!(state(&Facts::default()), (State::NotMarked, Retry::Safe));
        assert_eq!(
            state(&Facts {
                marker_error: Some("x".into()),
                ..free()
            }),
            (State::MarkerInvalid, Retry::Manual)
        );
        assert_eq!(
            state(&Facts {
                store_error: Some("x".into()),
                ..holder(7)
            }),
            (State::StoreUnusable, Retry::Manual)
        );
        assert_eq!(state(&holder(7)), (State::Serving, Retry::Safe));
        assert_eq!(
            state(&Facts {
                endpoint: false,
                endpoint_record: false,
                protocol: None,
                peer_pid: None,
                ..holder(7)
            }),
            (State::Starting, Retry::Wait)
        );
        let unreachable = Facts {
            protocol: None,
            peer_pid: None,
            probe_error: Some("timed out".into()),
            ..holder(7)
        };
        assert_eq!(state(&unreachable), (State::Unreachable, Retry::Manual));
        let stopped = Facts {
            lock_process: Some(ProcessFacts {
                holder_run: true,
                stopped: true,
            }),
            ..unreachable
        };
        assert!(classify(&stopped).3.contains("SIGCONT"));
        assert_eq!(
            state(&Facts {
                endpoint: true,
                endpoint_record: true,
                probe_error: Some("refused".into()),
                ..free()
            }),
            (State::Died, Retry::Safe)
        );
        assert_eq!(state(&free()), (State::Stopped, Retry::Safe));
        assert_eq!(
            state(&Facts {
                upgrade: Some(UpgradeFacts {
                    attempt: "a".into(),
                    outcome: UpgradeOutcome::Trial,
                    reason: None,
                }),
                ..free()
            }),
            (State::Stopped, Retry::Wait)
        );
        // Lock owner, recorded holder and endpoint must agree.
        assert_eq!(
            state(&Facts {
                recorded_pid: Some(8),
                ..holder(7)
            }),
            (State::Conflict, Retry::Manual)
        );
        assert_eq!(
            state(&Facts {
                lock_process: Some(ProcessFacts {
                    holder_run: false,
                    stopped: false,
                }),
                ..holder(7)
            }),
            (State::Conflict, Retry::Manual)
        );
        assert_eq!(
            state(&Facts {
                peer_pid: Some(9),
                ..holder(7)
            }),
            (State::Conflict, Retry::Manual)
        );
        assert_eq!(
            state(&Facts {
                endpoint: true,
                endpoint_record: true,
                protocol: Some(6),
                ..free()
            }),
            (State::Conflict, Retry::Manual)
        );
    }

    #[test]
    fn never_advises_dropping_the_marker() {
        let cases = [
            Facts {
                marker_error: Some("x".into()),
                ..free()
            },
            Facts {
                store_error: Some("x".into()),
                ..free()
            },
            Facts {
                endpoint: true,
                ..free()
            },
            Facts {
                recorded_pid: Some(8),
                ..holder(7)
            },
        ];
        for facts in cases {
            let (state, retry, summary, next) = classify(&facts);
            // A died holder is the one a start recovers on its own.
            let expected = if state == State::Died {
                Retry::Safe
            } else {
                Retry::Manual
            };
            assert_eq!(retry, expected, "{state:?}");
            assert!(next.contains(KEEP_MARKER), "{state:?}: {next}");
            let text = format!("{summary} {next}").to_lowercase();
            for bad in ["remove the marker", "delete the marker", "unmark"] {
                assert!(!text.contains(bad), "{state:?}: {text}");
            }
        }
    }

    #[test]
    fn reads_flock_writers() {
        let locks = "1: POSIX  ADVISORY  READ 10 00:18:99 128 128\n\
                     2: FLOCK  ADVISORY  WRITE 11 00:18:99 0 EOF\n\
                     2: -> FLOCK  ADVISORY  WRITE 12 00:18:99 0 EOF\n\
                     3: FLOCK  ADVISORY  READ 13 00:18:99 0 EOF\n\
                     4: FLOCK  ADVISORY  WRITE 14 00:19:98 0 EOF\n";
        assert_eq!(flock_writers(locks, 99), [11]);
        assert_eq!(flock_writers(locks, 98), [14]);
        assert!(flock_writers(locks, 1).is_empty());
    }
}
