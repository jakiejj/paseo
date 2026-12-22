//! `paseo pty-holder` (V6): a small process that owns the PTYs and a ring
//! of each terminal's newest output, and nothing else, so terminals outlive
//! a daemon restart. The emulator, titles and activity stay in the daemon,
//! which rebuilds its mirror from the ring after a restart.
//!
//! The daemon starts it on first use; it detaches (`setsid`) and serves
//! `<home>/pty-<version>.sock` (mode 0600, protocol in [`crate::holder_proto`]).
//! It exits once it holds no running terminal and no daemon of its own
//! version is connected. Exited terminals keep it up only while some daemon
//! is connected, or for a linger time after the last one left (so a daemon
//! restarting can still take their final output). It kills its terminals
//! and exits if its socket goes away (the home was deleted, or another
//! holder took the name).

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use filedescriptor::{FileDescriptor, Pipe};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use paseo_core::lock;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};

use crate::holder_proto::{
    self as proto, Created, DATA_BYTES, Event, Hello, Op, PROTOCOL, RING_BYTES, ReadStart, Size,
    TermEntry,
};
use crate::{procs, reader};

/// How long a kill waits for the process group to exit after SIGHUP, and
/// then after SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(3);

/// A fresh holder waits this long for its first terminal before it exits idle.
const IDLE_START: Duration = Duration::from_secs(30);

/// How long a holder left with only exited terminals and no daemon waits for
/// one to come back before it exits (`[terminals] holder_linger_ms`).
pub const LINGER: Duration = Duration::from_secs(10);

/// How often the holder checks whether it should exit.
const CHECK_EVERY: Duration = Duration::from_millis(500);

/// Run as `paseo pty-holder`: detach from the daemon's session and serve
/// `socket` until there is nothing left to hold.
pub async fn run(socket: &Path, linger: Duration) -> anyhow::Result<()> {
    // The daemon's child, not a group leader, so this succeeds: the holder
    // leaves the daemon's session and its terminal's signals.
    if let Err(e) = nix::unistd::setsid() {
        tracing::debug!("setsid: {e}");
    }
    serve(
        socket,
        paseo_core::protocol::BUILD_VERSION.to_string(),
        linger,
    )
    .await
}

/// Serve on a thread of this process (tests, and a daemon that is not the
/// `paseo` binary). Same protocol and socket as the separate process.
pub fn spawn_in_process(socket: PathBuf, version: String, linger: Duration) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                tracing::warn!("pty-holder runtime: {e}");
                return;
            }
        };
        if let Err(e) = rt.block_on(serve(&socket, version, linger)) {
            tracing::warn!("pty-holder {}: {e:#}", socket.display());
        }
    });
}

/// Bind `socket` (mode 0600), replacing a stale one, and return the listener
/// with the socket's owner uid. Fails if a live holder answers there.
///
/// `bind` creates the file with the umask's mode, so the socket is bound in
/// a fresh 0700 directory, tightened, then hard-linked into place: it is
/// never reachable with a wider mode, and the link fails if another holder
/// took the name meanwhile. Connecting through the link reaches the same
/// socket after the staging name is gone.
fn bind(socket: &Path) -> anyhow::Result<(UnixListener, u32)> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if socket.exists() {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            anyhow::bail!("a pty-holder already serves {}", socket.display());
        }
        std::fs::remove_file(socket)?;
    }
    let dir = socket.parent().unwrap_or(Path::new("."));
    // Short: the staged path must fit a socket address as well.
    let stage = dir.join(format!(".{}", paseo_core::ids::new_id("b")));
    std::fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let staged = stage.join("s");
    let linked = (|| -> anyhow::Result<UnixListener> {
        let l = UnixListener::bind(&staged)?;
        paseo_core::fsutil::restrict(&staged, 0o600)?;
        std::fs::hard_link(&staged, socket)?;
        Ok(l)
    })();
    let _ = std::fs::remove_dir_all(&stage);
    let l = linked?;
    let owner = std::fs::metadata(socket)?.uid();
    Ok((l, owner))
}

/// Connections from the socket's owner or root only. The file mode already
/// says so; the peer check backs it up (as on the daemon's `paseo.sock`).
fn peer_allowed(peer: Option<u32>, owner: u32) -> bool {
    peer.is_some_and(|p| p == owner || p == 0)
}

fn inode(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

pub async fn serve(socket: &Path, version: String, linger: Duration) -> anyhow::Result<()> {
    let (listener, owner) = bind(socket)?;
    let ours = inode(socket);
    let h = Arc::new(Holder {
        version,
        terms: Mutex::new(HashMap::new()),
        had_terms: AtomicBool::new(false),
        same_version_clients: AtomicUsize::new(0),
        clients: AtomicUsize::new(0),
        started: Instant::now(),
        linger,
        unattended_since: Mutex::new(None),
    });
    tracing::info!(socket = %socket.display(), version = %h.version, pid = std::process::id(), "pty-holder serving");
    let mut tick = tokio::time::interval(CHECK_EVERY);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let peer = stream.peer_cred().ok().map(|c| c.uid());
                    if peer_allowed(peer, owner) {
                        tokio::spawn(conn(h.clone(), stream));
                    } else {
                        tracing::warn!(peer_uid = ?peer, "pty-holder: refused another user");
                    }
                }
                Err(e) => tracing::warn!("pty-holder accept: {e}"),
            },
            _ = tick.tick() => {
                if inode(socket) != ours {
                    tracing::warn!(socket = %socket.display(), "pty-holder socket gone; killing terminals");
                    let terms: Vec<Arc<HTerm>> = lock(&h.terms).drain().map(|(_, t)| t).collect();
                    for t in terms {
                        t.kill().await;
                        t.close();
                    }
                    return Ok(());
                }
                if h.done() {
                    tracing::info!(socket = %socket.display(), "pty-holder has nothing left to hold; exiting");
                    let _ = std::fs::remove_file(socket);
                    return Ok(());
                }
            }
        }
    }
}

struct Holder {
    version: String,
    terms: Mutex<HashMap<String, Arc<HTerm>>>,
    had_terms: AtomicBool,
    /// Connections whose `hello` named this holder's version: the current daemon.
    same_version_clients: AtomicUsize,
    /// Connections of any version that said `hello`.
    clients: AtomicUsize,
    started: Instant,
    /// How long exited terminals keep the holder up with no daemon connected.
    linger: Duration,
    /// Since when the holder has held only exited terminals with no daemon.
    unattended_since: Mutex<Option<Instant>>,
}

impl Holder {
    /// No running terminal and no daemon of this version that may ask for
    /// more. Exited terminals hold the holder while any daemon is connected
    /// (it may still read or forget them), then for [`Holder::linger`].
    fn done(&self) -> bool {
        let (any, running) = {
            let terms = lock(&self.terms);
            let running = terms.values().any(|t| lock(&t.ring).exit.is_none());
            (!terms.is_empty(), running)
        };
        let mut since = lock(&self.unattended_since);
        if running || self.same_version_clients.load(Ordering::SeqCst) > 0 {
            *since = None;
            return false;
        }
        if !any {
            return self.had_terms.load(Ordering::SeqCst) || self.started.elapsed() >= IDLE_START;
        }
        if self.clients.load(Ordering::SeqCst) > 0 {
            *since = None;
            return false;
        }
        since.get_or_insert_with(Instant::now).elapsed() >= self.linger
    }

    fn term(&self, id: &str) -> Result<Arc<HTerm>, String> {
        lock(&self.terms)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("no terminal {id}"))
    }
}

#[derive(Default)]
struct Ring {
    buf: VecDeque<u8>,
    /// Bytes written so far; `buf` ends here.
    end: u64,
    /// The reader saw EOF: every holder of the pty slave is gone.
    eof: bool,
    exit: Option<(i32, Option<i32>)>,
    /// Forgotten: readers stop.
    forgotten: bool,
}

impl Ring {
    fn start(&self) -> u64 {
        self.end - self.buf.len() as u64
    }

    fn push(&mut self, data: &[u8]) {
        self.end += data.len() as u64;
        let data = &data[data.len().saturating_sub(RING_BYTES)..];
        let over = (self.buf.len() + data.len()).saturating_sub(RING_BYTES);
        self.buf.drain(..over);
        self.buf.extend(data);
    }

    /// Up to `max` bytes from `from` (clamped to the start) and their offset.
    fn read(&self, from: u64, max: usize) -> (u64, Vec<u8>) {
        let from = from.clamp(self.start(), self.end);
        let skip = (from - self.start()) as usize;
        let n = (self.buf.len() - skip).min(max);
        (from, self.buf.range(skip..skip + n).copied().collect())
    }
}

type WriteJob = (Vec<u8>, oneshot::Sender<std::io::Result<()>>);

struct HTerm {
    id: String,
    pid: Option<u32>,
    tty: Option<PathBuf>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    size: Mutex<Size>,
    input: Mutex<Option<std::sync::mpsc::Sender<WriteJob>>>,
    ring: Mutex<Ring>,
    /// Bumped on every ring change.
    changed: watch::Sender<u64>,
    /// The leader was reaped: its pid may be reused from then on.
    reaped: AtomicBool,
    /// Something still holds the pty slave (the reader has not seen EOF).
    pty_open: AtomicBool,
    /// What was left of the leader's session when it was reaped (macOS
    /// only, see [`procs::session`]).
    left_behind: Mutex<Vec<procs::Proc>>,
    exited: watch::Receiver<bool>,
    /// Write end of the reader's stop pipe.
    stop_reader: Mutex<Option<FileDescriptor>>,
}

impl HTerm {
    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn signal(&self, sig: Signal) {
        // The child is a session leader (portable-pty calls setsid), so its
        // pid is the process group. Once the leader is reaped, its pid stays
        // reserved only while the session still holds the pty.
        if self.reaped.load(Ordering::SeqCst) && !self.pty_open.load(Ordering::SeqCst) {
            return;
        }
        if let Some(pid) = self.pid
            && let Err(e) = killpg(Pid::from_raw(pid as i32), sig)
        {
            tracing::debug!("killpg {pid} {sig}: {e}");
        }
    }

    fn ties(&self) -> Vec<procs::Proc> {
        let reaped = self.reaped.load(Ordering::SeqCst);
        let pinned = !reaped || self.pty_open.load(Ordering::SeqCst);
        let mut ties = procs::find(
            self.pid.filter(|_| pinned).map(|p| p as i32),
            !reaped,
            self.tty.as_deref(),
        );
        ties.extend(lock(&self.left_behind).iter().copied());
        ties
    }

    /// SIGHUP the process group (what closing a terminal window does), then
    /// SIGKILL if it is still around after a grace period. Then SIGKILL what
    /// it started that left the group (shell jobs, `setsid` daemons, holders
    /// of the pty): those miss the group's SIGHUP or ignore it.
    async fn kill(self: &Arc<Self>) {
        // Before the signals: once the leader dies its children are
        // reparented and no longer findable as descendants.
        let t = self.clone();
        let before = tokio::task::spawn_blocking(move || t.ties())
            .await
            .unwrap_or_default();
        let mut exited = self.exited.clone();
        if !*exited.borrow() {
            self.signal(Signal::SIGHUP);
            let wait = tokio::time::timeout(KILL_GRACE, exited.wait_for(|e| *e));
            if wait.await.is_err() {
                self.signal(Signal::SIGKILL);
                let _ = tokio::time::timeout(KILL_GRACE, exited.wait_for(|e| *e)).await;
            }
        }
        if self.pty_open.load(Ordering::SeqCst) {
            self.signal(Signal::SIGKILL);
        }
        let t = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            procs::kill(&before);
            procs::kill(&t.ties());
        })
        .await;
    }

    /// Stop the reader and the writer and wake readers: the terminal is forgotten.
    fn close(&self) {
        lock(&self.ring).forgotten = true;
        lock(&self.stop_reader).take();
        lock(&self.input).take();
        self.bump();
    }

    fn entry(&self) -> TermEntry {
        let r = lock(&self.ring);
        TermEntry {
            id: self.id.clone(),
            pid: self.pid,
            tty: self.tty.as_ref().map(|p| p.display().to_string()),
            running: r.exit.is_none(),
            exit_code: r.exit.map(|(c, _)| c),
            signal: r.exit.and_then(|(_, s)| s),
            size: *lock(&self.size),
            start: r.start(),
            end: r.end,
        }
    }
}

/// Reap the child: its exit code, `128 + signal` when a signal killed it,
/// and the signal. portable-pty's own `wait` reports every signal death as 1.
fn wait_child(
    child: &mut (dyn portable_pty::Child + Send + Sync),
) -> std::io::Result<(i32, Option<i32>)> {
    use nix::errno::Errno;
    use nix::sys::wait::{WaitStatus, waitpid};
    let Some(pid) = child.process_id() else {
        return child.wait().map(|s| (s.exit_code() as i32, None));
    };
    loop {
        match waitpid(Pid::from_raw(pid as i32), None) {
            Ok(WaitStatus::Exited(_, code)) => return Ok((code, None)),
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                return Ok((128 + sig as i32, Some(sig as i32)));
            }
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

fn create(
    h: &Holder,
    id: Option<String>,
    cmd: String,
    args: Vec<String>,
    cwd: String,
    env: std::collections::BTreeMap<String, String>,
    size: Size,
) -> Result<Created, String> {
    let id = id.unwrap_or_else(|| paseo_core::ids::new_id("trm"));
    if lock(&h.terms).contains_key(&id) {
        return Err(format!("terminal {id} exists"));
    }
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: size.rows,
            cols: size.cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("openpty: {e}"))?;
    let mut c = CommandBuilder::new(&cmd);
    c.args(&args);
    c.cwd(&cwd);
    for (k, v) in &env {
        c.env(k, v);
    }
    let master_fd = pair
        .master
        .as_raw_fd()
        .ok_or("pty master has no descriptor")?;
    let src = reader::dup(master_fd).map_err(|e| e.to_string())?;
    let stop = Pipe::new().map_err(|e| e.to_string())?;
    let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let tty = pair.master.tty_name();
    let mut child = pair
        .slave
        .spawn_command(c)
        .map_err(|e| format!("spawn {cmd}: {e}"))?;
    // Our copy of the slave must go, or reads never see EOF after the child exits.
    drop(pair.slave);
    let (input_tx, input_rx) = std::sync::mpsc::channel::<WriteJob>();
    let (exit_tx, exit_rx) = watch::channel(false);
    let t = Arc::new(HTerm {
        id: id.clone(),
        pid: child.process_id(),
        tty,
        master: Mutex::new(pair.master),
        size: Mutex::new(size),
        input: Mutex::new(Some(input_tx)),
        ring: Mutex::new(Ring::default()),
        changed: watch::channel(0).0,
        reaped: AtomicBool::new(false),
        pty_open: AtomicBool::new(true),
        left_behind: Mutex::new(vec![]),
        exited: exit_rx,
        stop_reader: Mutex::new(Some(stop.write)),
    });
    lock(&h.terms).insert(id.clone(), t.clone());
    h.had_terms.store(true, Ordering::SeqCst);
    tracing::info!(id = %id, cmd = %cmd, "pty-holder created");

    std::thread::spawn(move || {
        while let Ok((data, ack)) = input_rx.recv() {
            let _ = ack.send(writer.write_all(&data).and_then(|_| writer.flush()));
        }
    });
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let rt = t.clone();
    std::thread::spawn(move || {
        let _done = done_tx;
        reader::pump(src, stop.read, |chunk| {
            lock(&rt.ring).push(chunk);
            rt.bump();
        });
        rt.pty_open.store(false, Ordering::SeqCst);
        lock(&rt.ring).eof = true;
        rt.bump();
    });
    let wt = t.clone();
    std::thread::spawn(move || {
        let status = wait_child(&mut *child);
        #[cfg(target_os = "macos")]
        if let Some(pid) = wt.pid {
            *lock(&wt.left_behind) = procs::session(pid as i32);
        }
        wt.reaped.store(true, Ordering::SeqCst);
        // Let the reader take what the child wrote before it exited. A
        // background job still holding the pty would keep it open, so bound the wait.
        let _ = done_rx.recv_timeout(Duration::from_secs(1));
        let exit = status.unwrap_or_else(|e| {
            tracing::warn!("wait for terminal {}: {e}", wt.id);
            (-1, None)
        });
        lock(&wt.ring).exit = Some(exit);
        let _ = exit_tx.send(true);
        wt.bump();
    });
    let created = Created {
        id,
        pid: t.pid,
        tty: t.tty.as_ref().map(|p| p.display().to_string()),
    };
    Ok(created)
}

type Out = mpsc::Sender<(Value, Bytes)>;

/// One client connection: `hello`, then requests handled concurrently.
async fn conn(h: Arc<Holder>, stream: UnixStream) {
    let (mut r, mut w) = stream.into_split();
    let (out, mut out_rx) = mpsc::channel::<(Value, Bytes)>(64);
    let writer = tokio::spawn(async move {
        while let Some((head, data)) = out_rx.recv().await {
            if proto::write_frame(&mut w, &head, &data).await.is_err() {
                break;
            }
        }
    });
    let mut same_version = false;
    let mut said_hello = false;
    loop {
        let frame = match proto::read_frame(&mut r).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!("pty-holder connection: {e}");
                break;
            }
        };
        let req = frame.head.get("req").cloned().unwrap_or(Value::Null);
        let op = match serde_json::from_value::<Op>(frame.head) {
            Ok(op) => op,
            Err(e) => {
                let _ = out
                    .send((
                        json!({"req": req, "error": format!("bad request: {e}")}),
                        Bytes::new(),
                    ))
                    .await;
                continue;
            }
        };
        if let Op::Hello { version } = &op {
            if !said_hello {
                said_hello = true;
                h.clients.fetch_add(1, Ordering::SeqCst);
            }
            if !same_version && *version == h.version {
                same_version = true;
                h.same_version_clients.fetch_add(1, Ordering::SeqCst);
            }
            let hello = Hello {
                version: h.version.clone(),
                protocol: PROTOCOL,
                pid: std::process::id(),
            };
            let _ = out
                .send((json!({"req": req, "result": hello}), Bytes::new()))
                .await;
            continue;
        }
        tokio::spawn(handle(h.clone(), req, op, frame.data, out.clone()));
    }
    if same_version {
        h.same_version_clients.fetch_sub(1, Ordering::SeqCst);
    }
    if said_hello {
        h.clients.fetch_sub(1, Ordering::SeqCst);
    }
    drop(out);
    let _ = writer.await;
}

async fn handle(h: Arc<Holder>, req: Value, op: Op, data: Bytes, out: Out) {
    let result: Result<Value, String> = match op {
        Op::Hello { .. } => Ok(Value::Null),
        Op::Create {
            id,
            cmd,
            args,
            cwd,
            env,
            size,
        } => {
            let h = h.clone();
            tokio::task::spawn_blocking(move || create(&h, id, cmd, args, cwd, env, size))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .map(|c| json!(c))
        }
        Op::Write { id } => write(&h, &id, data).await.map(|_| json!({})),
        Op::Resize { id, size } => h.term(&id).and_then(|t| {
            lock(&t.master)
                .resize(PtySize {
                    rows: size.rows,
                    cols: size.cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| e.to_string())?;
            *lock(&t.size) = size;
            Ok(json!({}))
        }),
        Op::Read { id, from_offset } => match h.term(&id) {
            Ok(t) => return stream(t, req, from_offset, out).await,
            Err(e) => Err(e),
        },
        Op::Kill { id } => match h.term(&id) {
            Ok(t) => {
                tracing::info!(id = %id, "pty-holder kill");
                t.kill().await;
                Ok(json!(t.entry()))
            }
            Err(e) => Err(e),
        },
        Op::List => {
            let mut v: Vec<TermEntry> = lock(&h.terms).values().map(|t| t.entry()).collect();
            v.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(json!(v))
        }
        Op::Forget { id } => {
            let t = lock(&h.terms).get(&id).cloned();
            if let Some(t) = t {
                if lock(&t.ring).exit.is_none() {
                    t.kill().await;
                }
                lock(&h.terms).remove(&id);
                t.close();
                tracing::info!(id = %id, "pty-holder forgot");
            }
            Ok(json!({}))
        }
    };
    let head = match result {
        Ok(r) => json!({"req": req, "result": r}),
        Err(e) => json!({"req": req, "error": e}),
    };
    let _ = out.send((head, Bytes::new())).await;
}

async fn write(h: &Holder, id: &str, data: Bytes) -> Result<(), String> {
    let t = h.term(id)?;
    let (ack, done) = oneshot::channel();
    let sent = lock(&t.input)
        .as_ref()
        .is_some_and(|tx| tx.send((data.to_vec(), ack)).is_ok());
    if !sent {
        return Err(format!("terminal {id} is closed"));
    }
    match done.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("terminal {id} is closed")),
    }
}

/// A `read`: the result, then output from `from` as it comes, the exit, and `eof`.
async fn stream(t: Arc<HTerm>, req: Value, from: u64, out: Out) {
    let mut changed = t.changed.subscribe();
    let (start, end) = {
        let r = lock(&t.ring);
        (from.clamp(r.start(), r.end), r.end)
    };
    let head = json!({"req": req, "result": ReadStart { start, end }});
    if out.send((head, Bytes::new())).await.is_err() {
        return;
    }
    let mut pos = start;
    let mut exit_sent = false;
    loop {
        changed.borrow_and_update();
        let (at, chunk, exit, eof, forgotten) = {
            let r = lock(&t.ring);
            let (at, chunk) = r.read(pos, DATA_BYTES);
            (at, chunk, r.exit, r.eof, r.forgotten)
        };
        let ev = if !chunk.is_empty() && !forgotten {
            pos = at + chunk.len() as u64;
            Some((Event::Data { offset: at }, Bytes::from(chunk)))
        } else if let Some((exit_code, signal)) = exit.filter(|_| !exit_sent && !forgotten) {
            exit_sent = true;
            Some((Event::Exit { exit_code, signal }, Bytes::new()))
        } else if forgotten || (eof && exit_sent) {
            let head = json!({"req": req, "ev": "eof"});
            let _ = out.send((head, Bytes::new())).await;
            return;
        } else {
            None
        };
        match ev {
            Some((ev, data)) => {
                let mut head = json!(ev);
                head["req"] = req.clone();
                if out.send((head, data)).await.is_err() {
                    return;
                }
            }
            None => {
                if changed.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Ring, bind, peer_allowed};
    use crate::holder_proto::RING_BYTES;

    #[test]
    fn only_the_owner_or_root_may_connect() {
        assert!(peer_allowed(Some(1000), 1000));
        assert!(peer_allowed(Some(0), 1000));
        assert!(!peer_allowed(Some(1001), 1000));
        assert!(!peer_allowed(None, 1000));
    }

    /// The socket is bound in a private staging directory and only then
    /// linked into place, so it never appears with the umask's mode.
    #[tokio::test]
    async fn bind_links_a_private_socket_into_place() -> anyhow::Result<()> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("pty-test.sock");
        let (listener, owner) = bind(&socket)?;
        let meta = std::fs::metadata(&socket)?;
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(owner, meta.uid());
        // Nothing but the socket is left in the directory.
        let names: Vec<_> = std::fs::read_dir(dir.path())?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(names, vec![std::ffi::OsString::from("pty-test.sock")]);
        // The listener answers at the final path.
        let client = tokio::net::UnixStream::connect(&socket);
        let (accepted, client) = tokio::join!(listener.accept(), client);
        let (stream, _) = accepted?;
        // Kept open: macOS reports no peer credentials once the client is gone.
        let _client = client?;
        assert!(peer_allowed(
            stream.peer_cred().ok().map(|c| c.uid()),
            owner
        ));
        // A second holder on the same name is refused while this one lives.
        assert!(bind(&socket).is_err());
        Ok(())
    }

    #[test]
    fn ring_keeps_the_newest_bytes() {
        let mut r = Ring::default();
        r.push(b"hello");
        assert_eq!(r.read(0, 100), (0, b"hello".to_vec()));
        assert_eq!(r.read(3, 100), (3, b"lo".to_vec()));
        assert_eq!(r.read(9, 100), (5, vec![]));
        r.push(&vec![b'x'; RING_BYTES]);
        assert_eq!(r.start(), 5);
        assert_eq!(r.end, 5 + RING_BYTES as u64);
        // Asking for a byte that is gone starts at the oldest kept.
        let (at, chunk) = r.read(0, 3);
        assert_eq!((at, chunk.as_slice()), (5, &b"xxx"[..]));
    }
}
