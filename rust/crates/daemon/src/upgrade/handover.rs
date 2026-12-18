//! The process side of an upgrade: the standby (the old daemon after its
//! run ended), the candidate's link to it, and the anchor.
//!
//! **Control socket.** The standby starts the candidate with one end of a
//! socket pair as its stdin. The first message carries the listening sockets
//! (`SCM_RIGHTS`) and the trial's parameters; after that both sides write
//! one JSON [`Msg`] per line.
//!
//! **Anchor.** systemd and launchd watch the pid they started. On a pass that
//! process (the standby, when the service started it) cannot just exit: the
//! service would count the daemon as stopped (systemd) or start a second one
//! (launchd). It execs `paseo daemon anchor` from the newly installed binary
//! instead, keeping its pid: the anchor follows whichever process holds the
//! pid file, forwards SIGTERM to it, and exits when it does, with status 0
//! after a clean stop (it wrote [`EXIT_FILE`]) and 1 otherwise, so
//! `Restart=on-failure` and `KeepAlive` behave as before.

use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::{Plan, SkippedPeer, UpgradeOutcome, UpgradeRecord, append, dir};
use crate::listeners::{Listeners, Received};
pub use crate::pidfile::{EXIT_FILE, record_clean_exit};

/// Extra time after the trial for the canary's last answer and the verdict.
const VERDICT_SLACK: Duration = Duration::from_secs(180);
/// How long a failed candidate may take to drain and exit, past the drain cap.
const EXIT_SLACK: Duration = Duration::from_secs(60);
/// How long the anchor waits for a new pid file owner before it exits.
const ANCHOR_GRACE: Duration = Duration::from_secs(60);
const MAX_FDS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Msg {
    /// Standby to candidate, first, with the sockets attached: the TCP
    /// listeners in `tcp` order, then the local socket when `unix`.
    Hello {
        attempt: String,
        trial_secs: u64,
        drain_secs: u64,
        tcp: Vec<String>,
        unix: bool,
        peers: Vec<String>,
        #[serde(default)]
        skipped_peers: Vec<SkippedPeer>,
    },
    /// Candidate: it owns the home and serves.
    Ready,
    /// Candidate: the trial passed.
    Pass,
    /// Candidate: the trial failed; it has drained and is exiting.
    /// `inconclusive`: the canary found no provider that could run a turn,
    /// which says nothing about the build ([`super::UpgradeRecord::inconclusive`]).
    Fail {
        reason: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inconclusive: bool,
    },
    /// Candidate: stopped (SIGTERM) during the trial; the standby stops too.
    Stop,
    /// Standby: the candidate is installed at the stable path.
    Installed,
    /// Standby: installing failed; the candidate hands back.
    InstallFailed { reason: String },
}

pub enum Verdict {
    /// Installed; the standby goes away.
    Pass,
    /// Serve again.
    Fail,
    /// Stopped during the trial; exit.
    Stop,
}

fn encode(m: &Msg) -> Vec<u8> {
    let mut v = serde_json::to_vec(m).unwrap_or_default();
    v.push(b'\n');
    v
}

/// Snapshot `paseo.db` before the candidate opens it.
fn snapshot(home: &Path, attempt: &str) -> anyhow::Result<PathBuf> {
    let dest = dir(home).join(format!("{attempt}.db"));
    let _ = std::fs::remove_file(&dest);
    let db = home.join("paseo.db");
    if db.exists() {
        let c = paseo_core::db::connect(&db, rusqlite::OpenFlags::default())?;
        c.execute("VACUUM INTO ?1", [dest.to_string_lossy()])?;
        paseo_core::fsutil::restrict(&dest, 0o600)?;
    }
    Ok(dest)
}

/// After a fail: keep the database when this build still reads it, else
/// set it aside and restore the snapshot. Returns whether it restored.
fn hand_back_db(home: &Path, attempt: &str, snap: &Path) -> anyhow::Result<bool> {
    let db = home.join("paseo.db");
    let readable = paseo_core::db::Db::check_readable(&db, &crate::migrations());
    let restored = match readable {
        Ok(()) => false,
        Err(e) => {
            tracing::warn!("upgrade handback: {e:#}; restoring the pre-handover database");
            for suffix in ["", "-wal", "-shm"] {
                let from = super::sibling(&db, suffix);
                if from.exists() {
                    std::fs::rename(
                        &from,
                        dir(home).join(format!("{attempt}.failed.db{suffix}")),
                    )?;
                }
            }
            if snap.exists() {
                std::fs::copy(snap, &db)?;
                paseo_core::fsutil::restrict(&db, 0o600)?;
            }
            true
        }
    };
    let _ = std::fs::remove_file(snap);
    Ok(restored)
}

/// Run the trial from the standby's side; see the module docs. `args` are
/// the `daemon run` arguments the candidate gets besides the handover ones.
pub async fn standby(home: &Path, plan: Plan, listeners: &Listeners, args: &[String]) -> Verdict {
    // First, so a stop that comes during the snapshot is not lost.
    let mut term = signal(tokio::signal::unix::SignalKind::terminate());
    let mut int = signal(tokio::signal::unix::SignalKind::interrupt());
    let mut rec = plan.record.clone();
    let snap = {
        let (h, a) = (home.to_path_buf(), rec.attempt.clone());
        match tokio::task::spawn_blocking(move || snapshot(&h, &a)).await {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return fail_early(home, &plan, format!("database snapshot: {e:#}")),
            Err(e) => return fail_early(home, &plan, format!("database snapshot: {e}")),
        }
    };
    // While this standby holds them: a holder it starts hands its agents
    // this MCP address (`holder-run` reads it from the pidfile).
    let listen = listeners.listen();
    let mut cut_over = None;
    if plan.cutover {
        match cutover(home, &rec.attempt, &plan.exe).await {
            Ok(note) => cut_over = Some(note),
            Err(e) => {
                // Before the marker nothing changed and this daemon serves
                // the home as before. After it, serving again attaches to the
                // holder or fails closed with its diagnosis.
                let _ = hand_back_db(home, &rec.attempt, &snap);
                return finish_fail(
                    home,
                    &plan,
                    &rec,
                    format!("agent holder cutover: {e:#}"),
                    false,
                );
            }
        }
    }
    use super::holder_bump::{HandOver, Replacement};
    let replacement = match (rec.holder_bump, rec.holder_refresh.clone()) {
        (Some(bump), _) => Some(Replacement::Bump(bump)),
        (None, Some(refresh)) => Some(Replacement::Refresh(refresh)),
        (None, None) => None,
    };
    if let Some(why) = replacement {
        let drain = Duration::from_secs(plan.drain_secs);
        let exe = plan.install.candidate_exe();
        match super::holder_bump::hand_over(
            home,
            &rec.attempt,
            &why,
            &exe,
            drain,
            &listen,
            &plan.exe,
        )
        .await
        {
            Ok(HandOver::Replaced(note)) => {
                rec.holder_replaced = Some(true);
                cut_over = Some(note);
            }
            Ok(HandOver::Kept(note)) => {
                // The candidate attaches to the running holder, as without a refresh.
                tracing::info!("upgrade: {note}");
                rec.holder_refresh = None;
                rec.holder_replaced = Some(false);
                cut_over = Some(note);
            }
            Err(e) => {
                let _ = hand_back_db(home, &rec.attempt, &snap);
                let what = match why {
                    Replacement::Bump(_) => "agent holder protocol bump",
                    Replacement::Refresh(_) => "agent holder refresh",
                };
                return finish_fail(home, &plan, &rec, format!("{what}: {e:#}"), false);
            }
        }
    }
    rec = rec.with(UpgradeOutcome::Trial, cut_over);
    rec.trial_ends_at = Some(super::now_ms() + i64::try_from(plan.trial_secs * 1000).unwrap_or(0));
    append(home, &rec);
    let log_from = log_len(home);
    let spawned = spawn(&plan, listeners, args);
    let (mut child, sock) = match spawned {
        Ok(x) => x,
        Err(e) => {
            let _ = hand_back_db(home, &rec.attempt, &snap);
            let reason = format!("start the candidate: {e:#}");
            let reason = holder_back(home, &plan, &listen, &mut rec, plan.drain_secs, reason).await;
            return finish_fail(home, &plan, &rec, reason, false);
        }
    };
    let pid = child.id();
    let (read, mut write) = sock.into_split();
    let mut lines = BufReader::new(read).lines();
    let verdict_at =
        tokio::time::Instant::now() + Duration::from_secs(plan.trial_secs) + VERDICT_SLACK;
    let mut ready = false;
    let outcome: Result<(), (String, bool)> = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(l)) => match serde_json::from_str::<Msg>(&l) {
                    Ok(Msg::Ready) => {
                        ready = true;
                        tracing::info!(pid, "upgrade: the candidate serves; trial running");
                    }
                    Ok(Msg::Pass) => break Ok(()),
                    Ok(Msg::Fail { reason, inconclusive }) => {
                        rec.inconclusive = inconclusive;
                        break Err((reason, true));
                    }
                    Ok(Msg::Stop) => {
                        wait_exit(&mut child, Duration::from_secs(plan.drain_secs) + EXIT_SLACK).await;
                        let _ = hand_back_db(home, &rec.attempt, &snap);
                        let reason = holder_back(home, &plan, &listen, &mut rec, 0, "the candidate was stopped during its trial".into()).await;
                        append(home, &rec.with(UpgradeOutcome::Aborted, Some(reason)));
                        plan.install.discard();
                        return Verdict::Stop;
                    }
                    Ok(other) => tracing::warn!("upgrade: unexpected {other:?} from the candidate"),
                    Err(e) => tracing::warn!("upgrade: bad control message {l:?}: {e}"),
                },
                // The candidate closed its end: it died or exited.
                Ok(None) | Err(_) => {
                    let status = wait_exit(&mut child, Duration::from_secs(10)).await;
                    let why = exit_reason(home, log_from).map(|e| format!(": {e}")).unwrap_or_default();
                    break Err((format!("the candidate exited before its verdict ({status}){}{why}", if ready { "" } else { " without serving" }), false));
                }
            },
            _ = tokio::time::sleep_until(verdict_at) => {
                break Err((format!("no verdict within {}s of the trial", (plan.trial_secs + VERDICT_SLACK.as_secs())), false));
            }
            _ = recv(&mut term) => {
                forward_stop(&mut child).await;
                let _ = hand_back_db(home, &rec.attempt, &snap);
                let reason = holder_back(home, &plan, &listen, &mut rec, 0, "the service stopped during the trial".into()).await;
                append(home, &rec.with(UpgradeOutcome::Aborted, Some(reason)));
                plan.install.discard();
                return Verdict::Stop;
            }
            _ = recv(&mut int) => {
                forward_stop(&mut child).await;
                let _ = hand_back_db(home, &rec.attempt, &snap);
                let reason = holder_back(home, &plan, &listen, &mut rec, 0, "interrupted during the trial".into()).await;
                append(home, &rec.with(UpgradeOutcome::Aborted, Some(reason)));
                plan.install.discard();
                return Verdict::Stop;
            }
        }
    };
    match outcome {
        Ok(()) => match plan.install.apply(&rec.to.sha256) {
            Ok(()) => {
                append(home, &rec.with(UpgradeOutcome::Pass, None));
                let _ = write.write_all(&encode(&Msg::Installed)).await;
                let _ = std::fs::remove_file(&snap);
                super::holder_bump::passed(home, &rec.attempt);
                Verdict::Pass
            }
            Err(e) => {
                let reason = format!("install at {}: {e}", plan.install.dest().display());
                let _ = write
                    .write_all(&encode(&Msg::InstallFailed {
                        reason: reason.clone(),
                    }))
                    .await;
                if wait_exit(
                    &mut child,
                    Duration::from_secs(plan.drain_secs) + EXIT_SLACK,
                )
                .await
                    == "still running"
                {
                    kill(&mut child).await;
                }
                let restored = hand_back_db(home, &rec.attempt, &snap).unwrap_or(false);
                let reason =
                    holder_back(home, &plan, &listen, &mut rec, plan.drain_secs, reason).await;
                finish_fail(home, &plan, &rec, reason, restored)
            }
        },
        Err((reason, draining)) => {
            let limit = if draining {
                Duration::from_secs(plan.drain_secs) + EXIT_SLACK
            } else {
                Duration::from_secs(1)
            };
            if wait_exit(&mut child, limit).await == "still running" {
                kill(&mut child).await;
            }
            let restored = match hand_back_db(home, &rec.attempt, &snap) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("upgrade handback: database: {e:#}");
                    false
                }
            };
            let reason = holder_back(home, &plan, &listen, &mut rec, plan.drain_secs, reason).await;
            finish_fail(home, &plan, &rec, reason, restored)
        }
    }
}

/// The upgrade's cutover, with this daemon stopped and the candidate not
/// started: move the agent store to the holder ([`crate::holder_cutover`]),
/// then start the holder from this binary, the build that serves again on a
/// fail. The candidate attaches to it like any holder-attached candidate.
/// Returns the note for the trial record.
async fn cutover(home: &Path, attempt: &str, exe: &Path) -> anyhow::Result<String> {
    let (h, a) = (home.to_path_buf(), attempt.to_string());
    let report =
        tokio::task::spawn_blocking(move || crate::holder_cutover::run_for_upgrade(&h, &a))
            .await??;
    tracing::info!(store = %report.store, rows = ?report.rows, "upgrade: agent store cut over");
    crate::holder_fixture::ensure_started(home, &home.join(crate::AGENT_STORE_OWNER_FILE), exe)
        .await
        .context("start the agent holder after the cutover")?;
    Ok(format!(
        "cut over to the agent session holder (legacy snapshot {})",
        report.legacy_snapshot
    ))
}

/// After a fail or a stop in a holder protocol bump, before the candidate
/// is discarded: this build's holder runs the agents again
/// ([`super::holder_bump::hand_back`], waiting at most `wait_secs` for the
/// candidate holder's turns). Returns `reason` with what went wrong there.
async fn holder_back(
    home: &Path,
    plan: &Plan,
    listen: &str,
    rec: &mut UpgradeRecord,
    wait_secs: u64,
    reason: String,
) -> String {
    if rec.holder_bump.is_none() && rec.holder_refresh.is_none() {
        return reason;
    }
    let exe = plan.install.candidate_exe();
    let back = super::holder_bump::hand_back(
        home,
        &rec.attempt,
        &exe,
        Duration::from_secs(wait_secs),
        listen,
        &plan.exe,
    )
    .await;
    rec.agent_store_restored = back.restored;
    match back.error {
        Some(error) => format!("{reason}; {error}"),
        None => reason,
    }
}

fn fail_early(home: &Path, plan: &Plan, reason: String) -> Verdict {
    finish_fail(home, plan, &plan.record, reason, false)
}

fn finish_fail(
    home: &Path,
    plan: &Plan,
    rec: &UpgradeRecord,
    reason: String,
    restored: bool,
) -> Verdict {
    let mut r = rec.with(UpgradeOutcome::Fail, Some(reason));
    r.db_restored = restored;
    append(home, &r);
    plan.install.discard();
    Verdict::Fail
}

/// What a daemon that fails logs before it exits, followed by the error.
pub const EXITED: &str = "daemon exited: ";

fn log_len(home: &Path) -> u64 {
    std::fs::metadata(home.join(crate::logfile::LOG_FILE)).map_or(0, |m| m.len())
}

/// The error the candidate logged as it exited ([`EXITED`]): the last such
/// line written to the daemon log, which the candidate shares with the
/// standby, after byte `from` (the whole file once it rotated).
fn exit_reason(home: &Path, from: u64) -> Option<String> {
    let log = std::fs::read(home.join(crate::logfile::LOG_FILE)).ok()?;
    let from = usize::try_from(from)
        .ok()
        .filter(|&f| f <= log.len())
        .unwrap_or(0);
    let log = String::from_utf8_lossy(&log[from..]);
    let line = log.lines().rev().find(|l| l.contains(EXITED))?;
    let (_, error) = line.split_once(EXITED)?;
    Some(error.trim().to_owned())
}

fn spawn(
    plan: &Plan,
    listeners: &Listeners,
    args: &[String],
) -> anyhow::Result<(tokio::process::Child, tokio::net::UnixStream)> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    let exe = plan.install.candidate_exe();
    let child = tokio::process::Command::new(&exe)
        .args(["daemon", "run"])
        .args(args)
        .arg("--handover")
        .arg("--child")
        .arg("--exe")
        .arg(plan.install.installed_exe())
        .stdin(std::process::Stdio::from(OwnedFd::from(theirs)))
        .spawn()
        .with_context(|| exe.display().to_string())?;
    let (tcp, unix, fds) = listeners.for_handover();
    let hello = Msg::Hello {
        attempt: plan.record.attempt.clone(),
        trial_secs: plan.trial_secs,
        drain_secs: plan.drain_secs,
        tcp,
        unix,
        peers: plan.peers.clone(),
        skipped_peers: plan.skipped_peers.clone(),
    };
    send_with_fds(&ours, &encode(&hello), &fds)?;
    ours.set_nonblocking(true)?;
    Ok((child, tokio::net::UnixStream::from_std(ours)?))
}

fn send_with_fds(
    sock: &std::os::unix::net::UnixStream,
    data: &[u8],
    fds: &[std::os::fd::BorrowedFd<'_>],
) -> anyhow::Result<()> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    if fds.len() > MAX_FDS {
        bail!("too many sockets to hand over");
    }
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut anc = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !anc.push(SendAncillaryMessage::ScmRights(fds)) {
        bail!("control message buffer too small");
    }
    let sent = sendmsg(sock, &[IoSlice::new(data)], &mut anc, SendFlags::empty())?;
    if sent < data.len() {
        // The descriptors went with the first byte; the rest is plain.
        use std::io::Write as _;
        (&*sock).write_all(&data[sent..])?;
    }
    Ok(())
}

async fn wait_exit(child: &mut tokio::process::Child, limit: Duration) -> String {
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(s)) => s.to_string(),
        Ok(Err(e)) => format!("wait: {e}"),
        Err(_) => "still running".into(),
    }
}

async fn kill(child: &mut tokio::process::Child) {
    if let Some(pid) = child
        .id()
        .and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        if tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = child.kill().await;
}

async fn forward_stop(child: &mut tokio::process::Child) {
    if let Some(pid) = child
        .id()
        .and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    if tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

fn signal(kind: tokio::signal::unix::SignalKind) -> Option<tokio::signal::unix::Signal> {
    tokio::signal::unix::signal(kind).ok()
}

async fn recv(s: &mut Option<tokio::signal::unix::Signal>) {
    match s {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// The candidate's end of the control socket.
pub struct Link {
    write: tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>,
    read: tokio::sync::Mutex<tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>>,
    /// The trial's parameters from [`Msg::Hello`].
    pub attempt: String,
    pub trial_secs: u64,
    pub drain_secs: u64,
    pub peers: Vec<String>,
    pub skipped_peers: Vec<SkippedPeer>,
    /// A verdict (or stop) went out; later signals are ordinary stops.
    decided: AtomicBool,
    /// The trial failed and the run ended to hand back.
    handed_back: AtomicBool,
}

impl Link {
    /// Take the control socket from stdin (stdin becomes `/dev/null`, so no
    /// child process inherits it) and read the hello with the sockets.
    pub fn connect() -> anyhow::Result<(Arc<Self>, Received)> {
        let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
        rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
        let sock = std::os::unix::net::UnixStream::from(fd);
        let (line, fds) = recv_hello(&sock)?;
        let Msg::Hello {
            attempt,
            trial_secs,
            drain_secs,
            tcp,
            unix,
            peers,
            skipped_peers,
        } = serde_json::from_slice(&line).context("handover hello")?
        else {
            bail!("the standby did not start with a hello");
        };
        if fds.len() != tcp.len() + usize::from(unix) {
            bail!(
                "expected {} sockets, got {}",
                tcp.len() + usize::from(unix),
                fds.len()
            );
        }
        let mut fds = fds.into_iter();
        let received = Received {
            tcp: tcp.into_iter().zip(fds.by_ref()).collect(),
            unix: if unix { fds.next() } else { None },
        };
        sock.set_nonblocking(true)?;
        let (r, w) = tokio::net::UnixStream::from_std(sock)?.into_split();
        Ok((
            Arc::new(Self {
                write: tokio::sync::Mutex::new(w),
                read: tokio::sync::Mutex::new(BufReader::new(r).lines()),
                attempt,
                trial_secs,
                drain_secs,
                peers,
                skipped_peers,
                decided: AtomicBool::new(false),
                handed_back: AtomicBool::new(false),
            }),
            received,
        ))
    }

    pub async fn send(&self, m: &Msg) -> std::io::Result<()> {
        if matches!(m, Msg::Pass | Msg::Fail { .. } | Msg::Stop) {
            self.decided.store(true, Ordering::SeqCst);
        }
        if matches!(m, Msg::Fail { .. }) {
            self.handed_back.store(true, Ordering::SeqCst);
        }
        self.write.lock().await.write_all(&encode(m)).await
    }

    /// The standby's next message; `None` when it is gone.
    pub async fn recv(&self) -> Option<Msg> {
        let line = self.read.lock().await.next_line().await.ok()??;
        serde_json::from_str(&line).ok()
    }

    pub fn decided(&self) -> bool {
        self.decided.load(Ordering::SeqCst)
    }

    pub fn handed_back(&self) -> bool {
        self.handed_back.load(Ordering::SeqCst)
    }
}

/// Read up to the hello's newline; the descriptors come with its first byte.
fn recv_hello(sock: &std::os::unix::net::UnixStream) -> anyhow::Result<(Vec<u8>, Vec<OwnedFd>)> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    let mut line = Vec::new();
    let mut fds = Vec::new();
    // One byte at a time, so nothing after the newline is consumed here.
    loop {
        let mut byte = [0u8; 1];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut anc = RecvAncillaryBuffer::new(&mut space);
        let got = recvmsg(
            sock,
            &mut [IoSliceMut::new(&mut byte)],
            &mut anc,
            RecvFlags::empty(),
        )?;
        for m in anc.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = m {
                for fd in received {
                    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                    fds.push(fd);
                }
            }
        }
        if got.bytes == 0 {
            bail!("the standby closed the control socket before its hello");
        }
        if byte[0] == b'\n' {
            return Ok((line, fds));
        }
        line.push(byte[0]);
    }
}

/// A normal start recovers an interrupted upgrade before opening the database.
/// If the candidate recorded an abort after losing the standby, the snapshot
/// can still be needed by the binary launched from the stable path.
pub fn recover_interrupted(home: &Path) {
    let Some(last) = super::history(home).pop() else {
        return;
    };
    let snap = dir(home).join(format!("{}.db", last.attempt));
    let orphaned = last.outcome == UpgradeOutcome::Aborted && snap.exists();
    if last.outcome.finished() && !orphaned {
        return;
    }
    let restored = if last.outcome == UpgradeOutcome::Trial || orphaned {
        hand_back_db(home, &last.attempt, &snap).unwrap_or_else(|e| {
            tracing::warn!("upgrade recovery: database: {e:#}");
            false
        })
    } else {
        false
    };
    // A standby that died in a holder protocol bump or refresh may have left
    // the candidate's holder running.
    let agents_restored = (last.holder_bump.is_some() || last.holder_refresh.is_some())
        && matches!(
            last.outcome,
            UpgradeOutcome::Draining | UpgradeOutcome::Trial
        )
        && super::holder_bump::recover(home, &last.attempt);
    if !last.outcome.finished() {
        let mut r = last.with(
            UpgradeOutcome::Aborted,
            Some(format!("the daemon restarted during the {:?} step", last.outcome).to_lowercase()),
        );
        r.db_restored = restored;
        r.agent_store_restored = agents_restored;
        append(home, &r);
    } else if restored {
        let mut r = last.clone();
        r.db_restored = true;
        append(home, &r);
    }
    let _ = std::fs::remove_file(super::sibling(Path::new(&last.install), ".candidate"));
}

/// `paseo daemon anchor`: see the module docs. Returns the exit code.
pub async fn anchor(home: &Path) -> i32 {
    let mut term = signal(tokio::signal::unix::SignalKind::terminate());
    let mut int = signal(tokio::signal::unix::SignalKind::interrupt());
    let mut owner: Option<u32> = None;
    let mut gone_since: Option<tokio::time::Instant> = None;
    let mut stopping = false;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tracing::info!(
        pid = std::process::id(),
        "anchor: following the daemon that holds the pid file"
    );
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = recv(&mut term) => stopping = true,
            _ = recv(&mut int) => stopping = true,
        }
        // Reap handed-over children that exited.
        while let Ok(Some(_)) = rustix::process::waitpid(None, rustix::process::WaitOptions::NOHANG)
        {
        }
        match crate::pidfile::running(home).ok().flatten() {
            Some(pid) => {
                if owner != Some(pid) {
                    tracing::info!(pid, "anchor: following");
                }
                owner = Some(pid);
                gone_since = None;
                if stopping
                    && let Some(p) = i32::try_from(pid)
                        .ok()
                        .and_then(rustix::process::Pid::from_raw)
                {
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::TERM);
                }
            }
            None => {
                // The last owner can serve and stop between polls, such as
                // a standby that stops immediately after a handback.
                let clean = crate::pidfile::stopped_cleanly(home);
                let since = *gone_since.get_or_insert_with(tokio::time::Instant::now);
                let grace = if stopping {
                    Duration::from_secs(2)
                } else {
                    ANCHOR_GRACE
                };
                if clean || since.elapsed() >= grace {
                    tracing::info!(clean, "anchor: the daemon is gone; exiting");
                    return if clean { 0 } else { 1 };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standby reports the error the candidate logged as it exited, and
    /// not one an earlier run logged before the candidate started.
    #[test]
    fn reads_the_candidates_exit_error() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let log = home.path().join(crate::logfile::LOG_FILE);
        std::fs::write(&log, format!("t ERROR paseo: {EXITED}an earlier run\n"))?;
        let from = log_len(home.path());
        assert_eq!(exit_reason(home.path(), from), None);
        let mut text = std::fs::read_to_string(&log)?;
        text.push_str("t INFO paseo: starting\n");
        text.push_str(&format!(
            "t ERROR paseo: {EXITED}this daemon does not serve the agent interface: [\"x\"] missing\n"
        ));
        std::fs::write(&log, text)?;
        assert_eq!(
            exit_reason(home.path(), from).as_deref(),
            Some("this daemon does not serve the agent interface: [\"x\"] missing")
        );
        Ok(())
    }

    #[tokio::test]
    async fn anchor_sees_a_clean_stop_after_missing_the_pid_transition() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let owner = crate::pidfile::acquire(home, "127.0.0.1:7767")?;
        record_clean_exit(home);
        drop(owner);

        // The owner finished before the anchor could observe its PID live.
        let status = tokio::time::timeout(Duration::from_secs(2), anchor(home))
            .await
            .context("the anchor waited after the owner's clean stop")?;
        assert_eq!(status, 0);
        Ok(())
    }

    #[test]
    fn hello_carries_the_sockets() -> anyhow::Result<()> {
        let (a, b) = std::os::unix::net::UnixStream::pair()?;
        let l1 = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = l1.local_addr()?;
        let hello = Msg::Hello {
            attempt: "upg_x".into(),
            trial_secs: 5,
            drain_secs: 6,
            tcp: vec![addr.to_string()],
            unix: false,
            peers: vec!["hst_1".into()],
            skipped_peers: vec![],
        };
        send_with_fds(&a, &encode(&hello), &[l1.as_fd()])?;
        // Something after the hello stays unread by it.
        use std::io::Write as _;
        (&a).write_all(&encode(&Msg::Installed))?;
        let (line, fds) = recv_hello(&b)?;
        assert!(matches!(
            serde_json::from_slice(&line)?,
            Msg::Hello { trial_secs: 5, .. }
        ));
        assert_eq!(fds.len(), 1);
        // The received descriptor is the same listening socket.
        drop(l1);
        let l2 = std::net::TcpListener::from(fds.into_iter().next().context("fd")?);
        assert_eq!(l2.local_addr()?, addr);
        let _c = std::net::TcpStream::connect(addr)?;
        let (_, _) = l2.accept()?;
        let mut rest = String::new();
        use std::io::BufRead as _;
        std::io::BufReader::new(&b).read_line(&mut rest)?;
        assert!(rest.contains("installed"), "{rest}");
        Ok(())
    }

    #[test]
    fn a_start_after_a_cut_off_trial_restores_the_database() -> anyhow::Result<()> {
        assert_database_recovered(UpgradeOutcome::Trial)
    }

    #[test]
    fn a_start_after_an_orphaned_trial_restores_the_database() -> anyhow::Result<()> {
        assert_database_recovered(UpgradeOutcome::Aborted)
    }

    fn assert_database_recovered(outcome: UpgradeOutcome) -> anyhow::Result<()> {
        let dir_ = tempfile::tempdir()?;
        let home = dir_.path();
        std::fs::create_dir_all(dir(home))?;
        let db = paseo_core::db::Db::open(&home.join("paseo.db"))?;
        db.migrate(&crate::migrations())?;
        drop(db);
        let rec = UpgradeRecord {
            attempt: "upg_c".into(),
            outcome,
            started_at: 1,
            ended_at: None,
            reason: None,
            from: super::super::DaemonBuild {
                sha256: "a".into(),
                label: None,
            },
            to: super::super::DaemonBuild {
                sha256: "b".into(),
                label: None,
            },
            install: home.join("paseo").display().to_string(),
            trial_ends_at: Some(2),
            db_restored: false,
            holder_bump: None,
            holder_refresh: None,
            holder_replaced: None,
            agent_store_restored: false,
            inconclusive: false,
            peers_reachable_before: Vec::new(),
            peers_skipped: Vec::new(),
        };
        snapshot(home, "upg_c")?;
        append(home, &rec);
        // The candidate migrated, then the machine rebooted.
        let c = rusqlite::Connection::open(home.join("paseo.db"))?;
        c.execute(
            "UPDATE schema_migrations SET version = version + 1 WHERE owner='core'",
            [],
        )?;
        drop(c);
        recover_interrupted(home);
        paseo_core::db::Db::check_readable(&home.join("paseo.db"), &crate::migrations())?;
        let last = super::super::history(home).pop().context("no record")?;
        assert_eq!(last.outcome, UpgradeOutcome::Aborted);
        assert!(last.db_restored);
        // Idempotent.
        recover_interrupted(home);
        assert_eq!(super::super::history(home).len(), 2);
        Ok(())
    }

    #[test]
    fn handback_keeps_a_readable_database_and_restores_a_newer_one() -> anyhow::Result<()> {
        let dir_ = tempfile::tempdir()?;
        let home = dir_.path();
        std::fs::create_dir_all(dir(home))?;
        let db = paseo_core::db::Db::open(&home.join("paseo.db"))?;
        db.migrate(&crate::migrations())?;
        drop(db);
        let snap = snapshot(home, "upg_a")?;
        assert!(snap.exists());
        assert!(!hand_back_db(home, "upg_a", &snap)?);
        assert!(!snap.exists());
        // A newer build added a step.
        let snap = snapshot(home, "upg_b")?;
        let c = rusqlite::Connection::open(home.join("paseo.db"))?;
        c.execute(
            "UPDATE schema_migrations SET version = version + 1 WHERE owner='core'",
            [],
        )?;
        c.execute("CREATE TABLE trial_only (x)", [])?;
        drop(c);
        assert!(hand_back_db(home, "upg_b", &snap)?);
        assert!(dir(home).join("upg_b.failed.db").exists());
        paseo_core::db::Db::check_readable(&home.join("paseo.db"), &crate::migrations())?;
        let c = rusqlite::Connection::open(home.join("paseo.db"))?;
        let n: i64 = c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='trial_only'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(n, 0);
        Ok(())
    }

    #[tokio::test]
    async fn handback_preserves_holder_queue_and_fences_legacy_start() -> anyhow::Result<()> {
        use paseo_core::db::Db;

        const LEGACY_QUEUE: &str =
            r#"[{"id":"prm_before","created_at":1,"p":{"text":"Before handback","images":[]}}]"#;
        const HOLDER_QUEUE: &str = r#"[{"id":"prm_before","created_at":1,"p":{"text":"Before handback","images":[]}},{"id":"prm_holder_only","created_at":2,"p":{"text":"Written by the holder during trial","images":[]}}]"#;

        let dir_ = tempfile::tempdir()?;
        let home = dir_.path();
        std::fs::create_dir_all(dir(home))?;
        let db_path = home.join("paseo.db");
        let holder_home = home.join("holder");
        std::fs::create_dir_all(&holder_home)?;
        let holder_path = holder_home.join("paseo.db");
        let config = paseo_core::config::Config::load(home)?;
        let process = super::super::Process {
            sandbox: true,
            ..Default::default()
        };
        let ctx = crate::build_with(config.clone(), process.clone()).await?;
        seed_handback_agent(&ctx.db, LEGACY_QUEUE)?;
        crate::shutdown(&ctx).await;
        drop(ctx);

        let holder = Db::open(&holder_path)?;
        holder.migrate(&[&paseo_agents::MIGRATIONS])?;
        seed_handback_agent(&holder, LEGACY_QUEUE)?;
        let marker = home.join(crate::AGENT_STORE_OWNER_FILE);
        // Removing the fixture store leaves its ownership marker dangling.
        std::os::unix::fs::symlink(&holder_path, &marker)?;
        let snap = snapshot(home, "upg_cutover")?;
        let expected = std::fs::read(&snap)?;
        holder.with(|c| {
            assert_eq!(
                c.execute(
                    "UPDATE agents SET prompt_queue=?1 WHERE id='agt_fixture'",
                    [HOLDER_QUEUE],
                )?,
                1
            );
            Ok(())
        })?;
        drop(holder);
        let c = rusqlite::Connection::open(&db_path)?;
        assert_eq!(
            c.execute(
                "UPDATE schema_migrations SET version = version + 1 WHERE owner='core'",
                [],
            )?,
            1
        );
        drop(c);

        assert!(hand_back_db(home, "upg_cutover", &snap)?);
        assert_legacy_start_fenced(config.clone(), process.clone(), &marker).await;
        assert_eq!(handback_queue(&db_path)?, LEGACY_QUEUE);
        assert_eq!(handback_queue(&holder_path)?, HOLDER_QUEUE);
        assert_eq!(std::fs::read(&db_path)?, expected);

        std::fs::remove_file(&holder_path)?;
        assert_eq!(std::fs::read_link(&marker)?, holder_path);
        assert_legacy_start_fenced(config, process, &marker).await;
        assert!(!holder_path.exists());
        assert_eq!(std::fs::read(&db_path)?, expected);
        Ok(())
    }

    fn seed_handback_agent(db: &paseo_core::db::Db, queue: &str) -> anyhow::Result<()> {
        db.with(|c| {
            c.execute(
                r#"INSERT INTO agents (id, workspace_id, status, archived, json, created_at, prompt_queue)
                   VALUES ('agt_fixture', 'wks_fixture', 'idle', 0,
                     '{"id":"agt_fixture","workspace_id":"wks_fixture","status":"idle","archived":false,
                       "title":"Fixture","provider":"codex","created_at":1,"updated_at":1}', 1, ?1)"#,
                [queue],
            )?;
            Ok(())
        })
    }

    fn handback_queue(path: &Path) -> anyhow::Result<String> {
        let c = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(c.query_row(
            "SELECT prompt_queue FROM agents WHERE id='agt_fixture'",
            [],
            |r| r.get(0),
        )?)
    }

    async fn assert_legacy_start_fenced(
        config: paseo_core::config::Config,
        process: super::super::Process,
        marker: &Path,
    ) {
        let error = match crate::build_with(config, process).await {
            Ok(ctx) => {
                crate::shutdown(&ctx).await;
                panic!("the in-process daemon opened the restored database after cutover");
            }
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            format!(
                "agent store ownership marker {} requires a daemon that supports the agent session holder, \
                 with `[holder] enabled = true` in config.toml",
                marker.display()
            )
        );
    }
}
