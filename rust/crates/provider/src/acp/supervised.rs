use super::*;
use std::sync::OnceLock;
use std::time::Duration;

const DRAIN: Duration = Duration::from_millis(100);
const EXIT_WAIT: Duration = Duration::from_secs(2);
const FORCE_WAIT: Duration = Duration::from_secs(2);

pub(super) struct Supervised {
    grace: Duration,
    outbox: mpsc::UnboundedSender<String>,
    closing: CancellationToken,
    force: CancellationToken,
    stdout_closed: CancellationToken,
    reported: CancellationToken,
    status: OnceLock<Option<std::process::ExitStatus>>,
}

impl Supervised {
    pub(super) fn new(grace: Duration) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (outbox, lines) = mpsc::unbounded_channel();
        let this = Self {
            grace,
            outbox,
            closing: CancellationToken::new(),
            force: CancellationToken::new(),
            stdout_closed: CancellationToken::new(),
            reported: CancellationToken::new(),
            status: OnceLock::new(),
        };
        (this, lines)
    }

    pub(super) fn send(&self, line: String) -> Result<(), RpcError> {
        if self.closing.is_cancelled() || self.outbox.send(line).is_err() {
            return Err(RpcError::closed(""));
        }
        Ok(())
    }

    pub(super) fn start_writer(&self, mut lines: mpsc::UnboundedReceiver<String>, stdin: Writer) {
        let closing = self.closing.clone();
        tokio::spawn(async move {
            let mut stdin = stdin;
            let write = async {
                while let Some(line) = lines.recv().await {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await?;
                }
                std::io::Result::Ok(())
            };
            tokio::select! {
                () = closing.cancelled() => {}
                result = write => {
                    if let Err(e) = result {
                        tracing::debug!(target: "paseo_agents::acp::supervised", "acp write failed: {e}");
                    }
                }
            }
        });
    }

    pub(super) fn status(&self) -> Option<std::process::ExitStatus> {
        self.status.get().copied().flatten()
    }

    pub(super) async fn stdout_closed(&self, conn: &Conn) {
        self.stdout_closed.cancel();
        let exited = conn.process_exited.cancelled();
        if tokio::time::timeout(EXIT_WAIT, exited).await.is_err() {
            self.signal(conn, Signal::Kill).await;
        }
        self.reported.cancelled().await;
    }

    pub(super) async fn terminate(&self, conn: &Arc<Conn>) {
        self.closing.cancel();
        self.signal(conn, Signal::Term).await;
        let (conn, grace) = (conn.clone(), self.grace);
        tokio::spawn(async move {
            let exited = conn.process_exited.cancelled();
            if tokio::time::timeout(grace, exited).await.is_err()
                && let Some(this) = &conn.supervised
            {
                this.signal(&conn, Signal::Kill).await;
            }
        });
    }

    pub(super) async fn ended(&self, conn: &Conn) {
        let limit = self.grace + FORCE_WAIT;
        let exited = conn.process_exited.cancelled();
        if tokio::time::timeout(limit, exited).await.is_err() {
            tracing::warn!(target: "paseo_agents::acp::supervised", pid = conn.pid, "process did not exit after SIGKILL");
        }
    }

    async fn signal(&self, conn: &Conn, signal: Signal) {
        #[cfg(unix)]
        if let Some(pid) = conn.pid {
            tree::signal(pid, &conn.process_exited, signal).await;
        }
        if cfg!(not(unix)) || signal == Signal::Kill {
            self.force.cancel();
        }
    }
}

pub(super) fn watch(conn: Arc<Conn>, mut child: Child, handler: Arc<dyn Handler>) {
    tokio::spawn(async move {
        let Some(this) = &conn.supervised else { return };
        let forced = tokio::select! {
            status = child.wait() => Some(status),
            () = this.force.cancelled() => None,
        };
        let status = match forced {
            Some(status) => status,
            None => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        let status = status.ok();
        let _ = this.status.set(status);
        conn.process_exited.cancel();
        let _ = tokio::time::timeout(DRAIN, this.stdout_closed.cancelled()).await;
        handler.process_exited(&conn, status).await;
        this.reported.cancel();
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
mod tree {
    use super::Signal;
    use rustix::process::{Pid, kill_process, kill_process_group};
    use std::collections::{HashMap, HashSet};
    use tokio_util::sync::CancellationToken;

    pub(super) async fn signal(leader: u32, exited: &CancellationToken, signal: Signal) {
        if exited.is_cancelled() {
            return;
        }
        let signal = match signal {
            Signal::Term => rustix::process::Signal::TERM,
            Signal::Kill => rustix::process::Signal::KILL,
        };
        let Some(group) = i32::try_from(leader).ok().and_then(Pid::from_raw) else {
            return;
        };
        let targets = members(leader).await;
        if exited.is_cancelled() {
            return;
        }
        let Some(targets) = targets else {
            let _ = kill_process_group(group, signal);
            return;
        };
        for pid in targets.into_iter().filter_map(Pid::from_raw) {
            let _ = kill_process(pid, signal);
        }
    }

    async fn members(leader: u32) -> Option<Vec<i32>> {
        let out = tokio::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,pgid="])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(std::time::Duration::from_secs(2), out).await;
        let out = out.ok()?.ok().filter(|out| out.status.success())?;
        let leader = i32::try_from(leader).ok()?;
        Some(order(&String::from_utf8_lossy(&out.stdout), leader))
    }

    fn order(ps: &str, leader: i32) -> Vec<i32> {
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut group_members = vec![];
        for line in ps.lines() {
            let mut ids = line.split_whitespace().map_while(|id| id.parse().ok());
            let (Some(pid), Some(parent), Some(group)) = (ids.next(), ids.next(), ids.next())
            else {
                continue;
            };
            children.entry(parent).or_default().push(pid);
            if group == leader && pid != leader {
                group_members.push(pid);
            }
        }
        let mut found = vec![];
        let mut seen = HashSet::new();
        for root in std::iter::once(leader).chain(group_members) {
            let mut at = found.len();
            if seen.insert(root) {
                found.push(root);
            }
            while let Some(pid) = found.get(at) {
                for child in children.remove(pid).unwrap_or_default() {
                    if seen.insert(child) {
                        found.push(child);
                    }
                }
                at += 1;
            }
        }
        found.reverse();
        found
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_tree_and_the_group_come_before_the_leader() {
            let ps = " 1 0 1\n 10 1 10\n 11 10 10\n 12 11 12\n 13 12 12\n 14 1 10\n 20 1 20\n";
            assert_eq!(super::order(ps, 10), [14, 13, 12, 11, 10]);
        }
    }
}
