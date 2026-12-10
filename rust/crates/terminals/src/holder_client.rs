//! The daemon's side of the `pty-holder` (V6): one connection per holder,
//! requests multiplexed by `req`, plus finding and starting holders.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use paseo_core::lock;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::holder_proto::{self as proto, Created, Event, Hello, Op, ReadStart, Size, TermEntry};

/// How a daemon starts a holder.
#[derive(Debug, Clone)]
pub enum Launch {
    /// Run `<exe> pty-holder --socket <path> --linger-ms <ms>` as its own process.
    Exe {
        running: PathBuf,
        installed: Option<PathBuf>,
    },
    /// Serve on a thread of this process (tests; a daemon that is not `paseo`).
    InProcess,
}

/// Which holder this daemon starts and talks to for new terminals. Put one
/// in `ctx.services` before `init` to override the defaults (tests).
#[derive(Debug, Clone)]
pub struct HolderSettings {
    /// The version this daemon starts holders as and prefers; holders with
    /// another version keep their terminals but get no new ones.
    pub version: String,
    pub launch: Launch,
    /// How long a holder this daemon starts stays up with only exited
    /// terminals and no daemon connected. `init` sets it from
    /// `[terminals] holder_linger_ms`.
    pub linger: Duration,
}

impl Default for HolderSettings {
    fn default() -> Self {
        let exe = std::env::current_exe()
            .ok()
            .filter(|e| e.file_stem() == Some(std::ffi::OsStr::new("paseo")));
        Self {
            version: paseo_core::protocol::BUILD_VERSION.to_string(),
            launch: exe.map_or(Launch::InProcess, |running| Launch::Exe {
                running,
                installed: None,
            }),
            linger: crate::holder::LINGER,
        }
    }
}

#[derive(Debug)]
pub enum HolderError {
    /// The holder refused the operation.
    Op(String),
    /// The connection is gone (the holder exited or crashed).
    Closed,
}

impl std::fmt::Display for HolderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HolderError::Op(e) => f.write_str(e),
            HolderError::Closed => f.write_str("pty-holder connection closed"),
        }
    }
}

impl std::error::Error for HolderError {}

/// A `read` stream's events after its start.
#[derive(Debug)]
pub enum StreamEv {
    Data(u64, Bytes),
    Exit(i32, Option<i32>),
    Eof,
}

enum Pending {
    Once(oneshot::Sender<Result<Value, HolderError>>),
    Stream {
        start: Option<oneshot::Sender<Result<Value, HolderError>>>,
        events: mpsc::UnboundedSender<StreamEv>,
    },
}

type PendingMap = Arc<Mutex<HashMap<u64, Pending>>>;

pub struct HolderClient {
    pub socket: PathBuf,
    /// The holder's version, from `hello`.
    pub version: String,
    pub pid: u32,
    out: mpsc::UnboundedSender<(Value, Bytes)>,
    pending: PendingMap,
    next: AtomicU64,
    closed: CancellationToken,
}

impl HolderClient {
    /// Connect and say hello as `version`.
    pub async fn connect(socket: &Path, version: &str) -> std::io::Result<Arc<Self>> {
        let stream = UnixStream::connect(socket).await?;
        let (mut r, mut w) = stream.into_split();
        let hello = json!({"req": 0, "op": "hello", "version": version});
        proto::write_frame(&mut w, &hello, b"").await?;
        let reply = tokio::time::timeout(Duration::from_secs(5), proto::read_frame(&mut r))
            .await
            .map_err(|_| std::io::Error::other("pty-holder did not answer hello"))??
            .ok_or_else(|| std::io::Error::other("pty-holder closed during hello"))?;
        let hello: Hello = serde_json::from_value(reply.head["result"].clone())
            .map_err(|e| std::io::Error::other(format!("pty-holder hello: {e}")))?;
        let (out, mut out_rx) = mpsc::unbounded_channel::<(Value, Bytes)>();
        let pending: PendingMap = Arc::default();
        let closed = CancellationToken::new();
        let c = closed.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c.cancelled() => break,
                    msg = out_rx.recv() => match msg {
                        Some((head, data)) => {
                            if proto::write_frame(&mut w, &head, &data).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                }
            }
            c.cancel();
        });
        let (p, c) = (pending.clone(), closed.clone());
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    _ = c.cancelled() => break,
                    f = proto::read_frame(&mut r) => f,
                };
                match frame {
                    Ok(Some(f)) => route(&p, f),
                    _ => break,
                }
            }
            c.cancel();
            // Pending calls fail, open streams end without an exit.
            for (_, pending) in lock(&p).drain() {
                match pending {
                    Pending::Once(tx) => drop(tx.send(Err(HolderError::Closed))),
                    Pending::Stream { start, .. } => {
                        if let Some(tx) = start {
                            let _ = tx.send(Err(HolderError::Closed));
                        }
                    }
                }
            }
        });
        Ok(Arc::new(Self {
            socket: socket.to_path_buf(),
            version: hello.version,
            pid: hello.pid,
            out,
            pending,
            next: AtomicU64::new(1),
            closed,
        }))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Drop the connection; open streams end.
    pub fn close(&self) {
        self.closed.cancel();
    }

    fn send(&self, op: &Op, data: Bytes, pending: Pending) -> Result<(), HolderError> {
        if self.is_closed() {
            return Err(HolderError::Closed);
        }
        let req = self.next.fetch_add(1, Ordering::SeqCst);
        let mut head = serde_json::to_value(op).map_err(|e| HolderError::Op(e.to_string()))?;
        head["req"] = json!(req);
        lock(&self.pending).insert(req, pending);
        if self.out.send((head, data)).is_err() {
            lock(&self.pending).remove(&req);
            return Err(HolderError::Closed);
        }
        Ok(())
    }

    async fn call_with(&self, op: Op, data: Bytes) -> Result<Value, HolderError> {
        let (tx, rx) = oneshot::channel();
        self.send(&op, data, Pending::Once(tx))?;
        rx.await.map_err(|_| HolderError::Closed)?
    }

    async fn call<T: serde::de::DeserializeOwned>(&self, op: Op) -> Result<T, HolderError> {
        let v = self.call_with(op, Bytes::new()).await?;
        serde_json::from_value(v).map_err(|e| HolderError::Op(format!("pty-holder reply: {e}")))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        id: &str,
        cmd: &str,
        args: &[String],
        cwd: &Path,
        env: std::collections::BTreeMap<String, String>,
        size: Size,
    ) -> Result<Created, HolderError> {
        self.call(Op::Create {
            id: Some(id.into()),
            cmd: cmd.into(),
            args: args.to_vec(),
            cwd: cwd.display().to_string(),
            env,
            size,
        })
        .await
    }

    pub async fn write(&self, id: &str, data: Vec<u8>) -> Result<(), HolderError> {
        self.call_with(Op::Write { id: id.into() }, Bytes::from(data))
            .await
            .map(drop)
    }

    pub async fn resize(&self, id: &str, size: Size) -> Result<(), HolderError> {
        self.call_with(
            Op::Resize {
                id: id.into(),
                size,
            },
            Bytes::new(),
        )
        .await
        .map(drop)
    }

    pub async fn kill(&self, id: &str) -> Result<TermEntry, HolderError> {
        self.call(Op::Kill { id: id.into() }).await
    }

    pub async fn forget(&self, id: &str) -> Result<(), HolderError> {
        self.call_with(Op::Forget { id: id.into() }, Bytes::new())
            .await
            .map(drop)
    }

    pub async fn list(&self) -> Result<Vec<TermEntry>, HolderError> {
        self.call(Op::List).await
    }

    /// Output from `from_offset`: where it starts, then the events.
    pub async fn read(
        &self,
        id: &str,
        from_offset: u64,
    ) -> Result<(ReadStart, mpsc::UnboundedReceiver<StreamEv>), HolderError> {
        let (start_tx, start_rx) = oneshot::channel();
        let (events, rx) = mpsc::unbounded_channel();
        self.send(
            &Op::Read {
                id: id.into(),
                from_offset,
            },
            Bytes::new(),
            Pending::Stream {
                start: Some(start_tx),
                events,
            },
        )?;
        let v = start_rx.await.map_err(|_| HolderError::Closed)??;
        let start = serde_json::from_value(v).map_err(|e| HolderError::Op(e.to_string()))?;
        Ok((start, rx))
    }
}

impl Drop for HolderClient {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// Hand a frame to whoever waits for its `req`.
fn route(pending: &PendingMap, f: proto::Frame) {
    let Some(req) = f.head.get("req").and_then(Value::as_u64) else {
        return;
    };
    let mut p = lock(pending);
    let result = || match f.head.get("error") {
        Some(e) => Err(HolderError::Op(e.as_str().unwrap_or("error").to_string())),
        None => Ok(f.head.get("result").cloned().unwrap_or(Value::Null)),
    };
    if f.head.get("ev").is_none() {
        match p.remove(&req) {
            Some(Pending::Once(tx)) => drop(tx.send(result())),
            Some(Pending::Stream { start, events }) => {
                let r = result();
                let ok = r.is_ok();
                if let Some(tx) = start {
                    let _ = tx.send(r);
                }
                if ok {
                    p.insert(
                        req,
                        Pending::Stream {
                            start: None,
                            events,
                        },
                    );
                }
            }
            None => {}
        }
        return;
    }
    let Some(Pending::Stream { events, .. }) = p.get(&req) else {
        return;
    };
    let ev = match serde_json::from_value::<Event>(f.head.clone()) {
        Ok(Event::Data { offset }) => StreamEv::Data(offset, f.data),
        Ok(Event::Exit { exit_code, signal }) => StreamEv::Exit(exit_code, signal),
        Ok(Event::Eof) | Err(_) => StreamEv::Eof,
    };
    let end = matches!(ev, StreamEv::Eof);
    let gone = events.send(ev).is_err();
    if end || gone {
        p.remove(&req);
    }
}

/// Connect to every holder in `home` (`pty-*.sock`), removing stale sockets.
pub async fn discover(home: &Path, version: &str) -> Vec<Arc<HolderClient>> {
    let Ok(dir) = std::fs::read_dir(home) else {
        return vec![];
    };
    let mut found = vec![];
    for e in dir.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with("pty-") && name.ends_with(".sock")) {
            continue;
        }
        let path = e.path();
        match HolderClient::connect(&path, version).await {
            Ok(c) => found.push(c),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                tracing::info!(socket = %path.display(), "removing stale pty-holder socket");
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => tracing::warn!(socket = %path.display(), "pty-holder: {e}"),
        }
    }
    found
}

/// Kill and forget every terminal of every holder in `home`, for `paseo daemon
/// stop --kill-terminals` (a quit that should not leave shells behind). Each
/// holder exits once it holds nothing and this client lets go. The count ended.
pub async fn end_all(home: &Path, version: &str) -> usize {
    let mut ended = 0;
    for c in discover(home, version).await {
        let list = match c.list().await {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(socket = %c.socket.display(), "pty-holder list: {e}");
                continue;
            }
        };
        for e in list {
            match c.forget(&e.id).await {
                Ok(()) => ended += 1,
                Err(err) => tracing::warn!("pty-holder forget {}: {err}", e.id),
            }
        }
    }
    ended
}

/// Connect to this version's holder, starting it first if none answers.
pub async fn ensure(home: &Path, settings: &HolderSettings) -> anyhow::Result<Arc<HolderClient>> {
    let socket = proto::socket_path(home, &settings.version);
    paseo_core::fsutil::private_dir(home)?;
    if let Ok(c) = HolderClient::connect(&socket, &settings.version).await {
        return Ok(c);
    }
    match &settings.launch {
        Launch::Exe { running, installed } => {
            // During trial the staged binary matches the candidate. After macOS
            // moves the bundle into place, future holders start from that install.
            let exe = installed
                .as_ref()
                .filter(|_| !running.exists())
                .unwrap_or(running);
            let log = paseo_core::fsutil::private_options()
                .create(true)
                .append(true)
                .open(home.join("pty-holder.log"))?;
            let mut child = std::process::Command::new(exe)
                .arg("pty-holder")
                .arg("--socket")
                .arg(&socket)
                .arg("--linger-ms")
                .arg(settings.linger.as_millis().to_string())
                // Each terminal gets this daemon's agent hook values at
                // create; none inherited from a terminal the daemon runs in.
                .env_remove(crate::agent_hooks::ENV_TERMINAL_ID)
                .env_remove(crate::agent_hooks::ENV_TOKEN)
                .env_remove(crate::agent_hooks::ENV_URL)
                .env_remove(crate::agent_hooks::ENV_HOOK_CLI)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(log)
                .spawn()?;
            tracing::info!(pid = child.id(), socket = %socket.display(), "started pty-holder");
            // It is our child until we exit; reap it if it exits first.
            std::thread::spawn(move || drop(child.wait()));
        }
        Launch::InProcess => {
            crate::holder::spawn_in_process(
                socket.clone(),
                settings.version.clone(),
                settings.linger,
            );
        }
    }
    let mut last = None;
    for _ in 0..250 {
        match HolderClient::connect(&socket, &settings.version).await {
            Ok(c) => return Ok(c),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!(
        "pty-holder at {} did not start: {}",
        socket.display(),
        last.map(|e| e.to_string()).unwrap_or_default()
    )
}

/// A terminal's input as a blocking writer, for the daemon's writer thread.
pub struct HolderWriter {
    pub client: Arc<HolderClient>,
    pub id: String,
    pub rt: tokio::runtime::Handle,
}

impl std::io::Write for HolderWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.rt
            .block_on(self.client.write(&self.id, buf.to_vec()))
            .map_err(std::io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
