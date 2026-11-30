//! Processes a terminal started that `killpg` misses: jobs an interactive
//! shell moved to their own process group, daemons that called `setsid`, and
//! anything still holding the pty. Linux reads `/proc`; elsewhere this finds
//! nothing and removal relies on the process group alone.

/// A process, identified by pid and start time so a reused pid is never signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    start: u64,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Proc;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    struct Stat {
        ppid: i32,
        session: i32,
        start: u64,
    }

    fn stat(pid: i32) -> Option<Stat> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may contain spaces and parens: fields follow the last ')'.
        let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
        // f[0] is field 3 (state); field N is f[N - 3].
        Some(Stat {
            ppid: f.get(1)?.parse().ok()?,
            session: f.get(3)?.parse().ok()?,
            start: f.get(19)?.parse().ok()?,
        })
    }

    fn holds(pid: i32, tty: &Path) -> bool {
        let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        dir.flatten()
            .any(|e| std::fs::read_link(e.path()).is_ok_and(|l| l == tty))
    }

    pub fn find(leader: Option<i32>, leader_alive: bool, tty: Option<&Path>) -> Vec<Proc> {
        let me = std::process::id() as i32;
        let mut all: HashMap<i32, Stat> = HashMap::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for e in dir.flatten() {
                if let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok())
                    && pid != me
                    && pid > 1
                    && let Some(s) = stat(pid)
                {
                    all.insert(pid, s);
                }
            }
        }
        let mut found: HashSet<i32> = HashSet::new();
        if let Some(leader) = leader {
            found.extend(
                all.iter()
                    .filter(|(_, s)| s.session == leader)
                    .map(|(p, _)| *p),
            );
            if leader_alive {
                let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
                for (pid, s) in &all {
                    children.entry(s.ppid).or_default().push(*pid);
                }
                let mut seen: HashSet<i32> = HashSet::from([leader]);
                let mut stack = vec![leader];
                while let Some(p) = stack.pop() {
                    for c in children.get(&p).into_iter().flatten() {
                        if seen.insert(*c) {
                            found.insert(*c);
                            stack.push(*c);
                        }
                    }
                }
            }
        }
        if let Some(tty) = tty {
            found.extend(all.keys().filter(|p| holds(**p, tty)));
        }
        found
            .into_iter()
            .filter(|p| *p != me)
            .filter_map(|pid| {
                all.get(&pid).map(|s| Proc {
                    pid,
                    start: s.start,
                })
            })
            .collect()
    }

    pub fn same(p: &Proc) -> bool {
        stat(p.pid).is_some_and(|s| s.start == p.start)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::Proc;
    use std::path::Path;

    pub fn find(_: Option<i32>, _: bool, _: Option<&Path>) -> Vec<Proc> {
        vec![]
    }

    pub fn same(_: &Proc) -> bool {
        false
    }
}

/// Processes tied to the terminal right now: in the session of `leader`
/// (the session leader, while its pid still names it; see `Term::signal`),
/// its descendants while `leader_alive` (not yet reaped: after that its pid
/// may name an unrelated process), and holders of `tty` (the pty slave path,
/// which stays ours while we hold the master).
pub use imp::find;

/// SIGKILL each process that is still the one found.
pub fn kill(procs: &[Proc]) {
    for p in procs {
        if imp::same(p)
            && let Err(e) = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(p.pid),
                nix::sys::signal::Signal::SIGKILL,
            )
        {
            tracing::debug!("kill {}: {e}", p.pid);
        }
    }
}
