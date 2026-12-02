//! Processes a terminal started that `killpg` misses: jobs an interactive
//! shell moved to their own process group, daemons that called `setsid`, and
//! anything still holding the pty. Linux reads `/proc`. macOS asks `ps` for
//! processes, `getsid` for their session and `lsof` for holders of the pty,
//! and the manager records what is left of the session when the leader is
//! reaped (see [`session`]). Elsewhere this finds nothing and removal relies
//! on the process group alone.

/// A process, identified by pid and start time so a reused pid is never signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    pub fn current(procs: &[Proc]) -> Vec<Proc> {
        procs
            .iter()
            .filter(|p| stat(p.pid).is_some_and(|s| s.start == p.start))
            .copied()
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Proc;
    use nix::unistd::{Pid, getsid};
    use std::collections::{HashMap, HashSet};
    use std::hash::{Hash, Hasher};
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// `lstart` (a date to the second) as a number: equal only for equal dates.
    fn start<'a>(lstart: impl Iterator<Item = &'a str>) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        lstart.for_each(|word| word.hash(&mut h));
        h.finish()
    }

    fn run(cmd: &mut Command) -> String {
        cmd.env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    /// `ps -o pid=,ppid=,lstart=` for `pids`, or every process: pid to (ppid, start).
    fn ps(pids: Option<&[Proc]>) -> HashMap<i32, (i32, u64)> {
        let mut cmd = Command::new("/bin/ps");
        cmd.args(["-o", "pid=,ppid=,lstart="]);
        match pids {
            Some(ps) => cmd.arg("-p").arg(
                ps.iter()
                    .map(|p| p.pid.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            None => cmd.arg("-A"),
        };
        run(&mut cmd)
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let pid = f.next()?.parse().ok()?;
                let ppid = f.next()?.parse().ok()?;
                Some((pid, (ppid, start(f))))
            })
            .collect()
    }

    fn in_session(pid: i32, leader: i32) -> bool {
        getsid(Some(Pid::from_raw(pid))).is_ok_and(|s| s.as_raw() == leader)
    }

    fn procs(all: &HashMap<i32, (i32, u64)>, pids: impl IntoIterator<Item = i32>) -> Vec<Proc> {
        let me = std::process::id() as i32;
        pids.into_iter()
            .filter(|p| *p != me && *p > 1)
            .filter_map(|pid| all.get(&pid).map(|&(_, start)| Proc { pid, start }))
            .collect()
    }

    /// When a session leader exits, macOS revokes its pty from every process
    /// that holds it and its descendants are reparented: with the leader
    /// gone there is nothing left to find here (see [`session`]).
    pub fn find(leader: Option<i32>, leader_alive: bool, tty: Option<&Path>) -> Vec<Proc> {
        let Some(leader) = leader.filter(|_| leader_alive) else {
            return vec![];
        };
        let all = ps(None);
        let mut found: HashSet<i32> = all
            .keys()
            .copied()
            .filter(|p| in_session(*p, leader))
            .collect();
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        for (pid, (ppid, _)) in &all {
            children.entry(*ppid).or_default().push(*pid);
        }
        let mut stack = vec![leader];
        while let Some(p) = stack.pop() {
            for c in children.get(&p).into_iter().flatten() {
                if found.insert(*c) {
                    stack.push(*c);
                }
            }
        }
        if let Some(tty) = tty {
            let out = run(Command::new("/usr/sbin/lsof").arg("-wt").arg(tty));
            found.extend(out.lines().filter_map(|l| l.trim().parse::<i32>().ok()));
        }
        procs(&all, found)
    }

    pub fn session(leader: i32) -> Vec<Proc> {
        let all = ps(None);
        let members: Vec<i32> = all
            .keys()
            .copied()
            .filter(|p| in_session(*p, leader))
            .collect();
        procs(&all, members)
    }

    pub fn current(procs: &[Proc]) -> Vec<Proc> {
        if procs.is_empty() {
            return vec![];
        }
        let now = ps(Some(procs));
        procs
            .iter()
            .filter(|p| now.get(&p.pid).is_some_and(|&(_, start)| start == p.start))
            .copied()
            .collect()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::Proc;
    use std::path::Path;

    pub fn find(_: Option<i32>, _: bool, _: Option<&Path>) -> Vec<Proc> {
        vec![]
    }

    pub fn current(_: &[Proc]) -> Vec<Proc> {
        vec![]
    }
}

/// Processes tied to the terminal right now: in the session of `leader`
/// (the session leader, while its pid still names it; see `Term::signal`),
/// its descendants while `leader_alive` (not yet reaped: after that its pid
/// may name an unrelated process), and holders of `tty` (the pty slave path,
/// which stays ours while we hold the master).
pub use imp::find;

/// The processes in the session `leader` led, which outlive it. macOS only:
/// there the leader's exit revokes the pty, so jobs it left behind hold
/// nothing `find` can see. Call it once the leader is reaped, before its pid
/// can name anything else; the session's id stays reserved while it has
/// members.
#[cfg(target_os = "macos")]
pub use imp::session;

/// SIGKILL each process that is still the one found.
pub fn kill(procs: &[Proc]) {
    for p in imp::current(procs) {
        if let Err(e) = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(p.pid),
            nix::sys::signal::Signal::SIGKILL,
        ) {
            tracing::debug!("kill {}: {e}", p.pid);
        }
    }
}
