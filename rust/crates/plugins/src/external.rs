//! The external plugin host: one child process per enabled external plugin, speaking
//! newline-delimited JSON-RPC 2.0 on stdin/stdout (`paseo_plugin::serve` on the other end).
//!
//! The process starts on first use, in its own process group, with stderr appended to
//! `$PASEO_RS_HOME/logs/plugins/<id>.log` (rotated at 10 MiB, three old files kept). It stops after
//! 10 minutes without a call and when the daemon shuts down. `initialize` gets 10 s and every
//! other call 30 s; an exit or a timeout marks the plugin `failed`, and the next use restarts it
//! once the backoff (1 s, 5 s, 30 s, 150 s, then 5 min) has passed. A successful call resets the
//! backoff.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use paseo_core::lock;
use paseo_plugin::usage::{UsageAccount, UsageReport, UsageScope, UsageSourceMeta};
use paseo_plugin::{InitializeResult, UsageSource};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::config::PluginConfig;

/// Size at which a plugin log rotates, and how many old files are kept.
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_KEEP: usize = 3;
/// How long a stopping plugin gets between SIGTERM and SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct Timeouts {
    pub initialize: Duration,
    pub call: Duration,
    pub idle: Duration,
    /// Wait before restart after the 1st, 2nd, ... consecutive failure; the last one repeats.
    pub backoff: Vec<Duration>,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            initialize: Duration::from_secs(10),
            call: Duration::from_secs(30),
            idle: Duration::from_secs(600),
            backoff: [1, 5, 30, 150, 300]
                .into_iter()
                .map(Duration::from_secs)
                .collect(),
        }
    }
}

/// What `plugin.list` shows for an external plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Not running (never started, idle, disabled).
    Stopped,
    Ok,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The plugin answered with a JSON-RPC error.
    Rpc {
        code: i64,
        message: String,
    },
    /// Not running and not restartable yet, or it could not start.
    Failed(String),
    Exited(String),
    Timeout(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Rpc { message, .. } => f.write_str(message),
            CallError::Failed(m) | CallError::Exited(m) | CallError::Timeout(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for CallError {}

type Reply = Result<Value, CallError>;

struct Conn {
    generation: u64,
    stdin: tokio::sync::Mutex<ChildStdin>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    next: AtomicU64,
    pgid: Option<u32>,
    child: Mutex<Option<Child>>,
    last_used: Mutex<Instant>,
    /// Set once the reader saw stdout close; holds why.
    exited: Mutex<Option<String>>,
    /// Stopped on purpose (idle, disable, shutdown): the exit is not a failure.
    stopping: AtomicBool,
}

impl Conn {
    fn touch(&self) {
        *lock(&self.last_used) = Instant::now();
    }

    fn alive(&self) -> bool {
        lock(&self.exited).is_none()
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        self.touch();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if let Some(reason) = lock(&self.exited).clone() {
                return Err(CallError::Exited(reason));
            }
            pending.insert(id, tx);
        }
        let mut line =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        line.push('\n');
        let sent = async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        };
        let res = tokio::time::timeout(timeout, async {
            if let Err(e) = sent.await {
                return Err(CallError::Exited(format!(
                    "writing to the plugin failed: {e}"
                )));
            }
            rx.await
                .unwrap_or_else(|_| Err(CallError::Exited("the plugin exited".into())))
        })
        .await;
        lock(&self.pending).remove(&id);
        self.touch();
        res.unwrap_or_else(|_| {
            Err(CallError::Timeout(format!(
                "{method} timed out after {}s",
                timeout.as_secs_f32()
            )))
        })
    }

    /// SIGTERM the group, SIGKILL after the grace period. Returns at once; the kill runs on.
    fn kill(self: &Arc<Self>) {
        self.stopping.store(true, Ordering::SeqCst);
        signal_group(self.pgid, false);
        let me = self.clone();
        tokio::spawn(async move {
            let deadline = Instant::now() + STOP_GRACE;
            while me.alive() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            signal_group(me.pgid, true);
            let child = lock(&me.child).take();
            if let Some(mut c) = child {
                let _ = c.start_kill();
                let _ = c.wait().await;
            }
        });
    }
}

#[cfg(unix)]
pub(crate) fn signal_group(pgid: Option<u32>, kill: bool) {
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(pid) = pgid
        .and_then(|p| i32::try_from(p).ok())
        .filter(|p| *p > 1)
        .and_then(Pid::from_raw)
    {
        let _ = kill_process_group(pid, if kill { Signal::KILL } else { Signal::TERM });
    }
}

#[cfg(not(unix))]
pub(crate) fn signal_group(_pgid: Option<u32>, _kill: bool) {}

#[derive(Default)]
struct State {
    conn: Option<Arc<Conn>>,
    generation: u64,
    failures: u32,
    retry_at: Option<Instant>,
    meta: Option<InitializeResult>,
}

pub struct External {
    pub id: String,
    spec: Mutex<PluginConfig>,
    log_path: PathBuf,
    timeouts: Timeouts,
    state: tokio::sync::Mutex<State>,
    status: Mutex<Status>,
    me: Weak<External>,
}

impl External {
    pub fn new(id: &str, spec: PluginConfig, logs_dir: &Path, timeouts: Timeouts) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            id: id.into(),
            spec: Mutex::new(spec),
            log_path: logs_dir.join(format!("{id}.log")),
            timeouts,
            state: tokio::sync::Mutex::new(State::default()),
            status: Mutex::new(Status::Stopped),
            me: me.clone(),
        })
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    /// The manifest from the last `initialize`, if the plugin ever started.
    pub async fn cached_meta(&self) -> Option<InitializeResult> {
        self.state.lock().await.meta.clone()
    }

    /// The manifest, starting the plugin when it never answered `initialize`.
    pub async fn meta(&self) -> Result<InitializeResult, CallError> {
        if let Some(m) = self.cached_meta().await {
            return Ok(m);
        }
        self.conn().await?;
        self.cached_meta()
            .await
            .ok_or_else(|| CallError::Failed("no manifest".into()))
    }

    /// What it runs.
    pub fn spec(&self) -> PluginConfig {
        lock(&self.spec).clone()
    }

    /// Replace the command (after `plugin.reload`) and stop the running process, which also
    /// clears the failure backoff.
    pub async fn reload(&self, spec: PluginConfig) {
        *lock(&self.spec) = spec;
        let mut st = self.state.lock().await;
        if let Some(c) = st.conn.take() {
            c.kill();
        }
        st.failures = 0;
        st.retry_at = None;
        st.meta = None;
        *lock(&self.status) = Status::Stopped;
    }

    /// Stop the process (disable, idle, shutdown). Not a failure.
    pub async fn stop(&self) {
        let mut st = self.state.lock().await;
        if let Some(c) = st.conn.take() {
            c.kill();
            if matches!(self.status(), Status::Ok) {
                *lock(&self.status) = Status::Stopped;
            }
        }
    }

    /// Signal the process group without waiting for anything (daemon shutdown).
    pub fn kill_now(&self) {
        if let Ok(st) = self.state.try_lock()
            && let Some(c) = &st.conn
        {
            c.stopping.store(true, Ordering::SeqCst);
            signal_group(c.pgid, true);
        }
    }

    /// Stop the process when it has had no call for the idle period.
    pub async fn stop_if_idle(&self) {
        let mut st = self.state.lock().await;
        let idle = st
            .conn
            .as_ref()
            .is_some_and(|c| lock(&c.last_used).elapsed() >= self.timeouts.idle);
        if idle && let Some(c) = st.conn.take() {
            tracing::info!(plugin = %self.id, "stopping idle plugin");
            c.kill();
            *lock(&self.status) = Status::Stopped;
        }
    }

    /// Call `method` on the plugin, starting it when needed.
    pub async fn call(&self, method: &str, params: Value) -> Reply {
        let conn = self.conn().await?;
        let res = conn.request(method, params, self.timeouts.call).await;
        match &res {
            Ok(_) | Err(CallError::Rpc { .. }) => self.state.lock().await.failures = 0,
            Err(CallError::Timeout(reason)) => {
                self.fail(conn.generation, reason.clone()).await;
            }
            // The reader recorded the exit.
            Err(_) => {}
        }
        res
    }

    async fn fail(&self, generation: u64, reason: String) {
        let mut st = self.state.lock().await;
        if st.conn.as_ref().is_some_and(|c| c.generation == generation) {
            if let Some(c) = st.conn.take() {
                c.kill();
            }
            self.record_failure(&mut st, reason);
        }
    }

    fn record_failure(&self, st: &mut State, reason: String) {
        st.failures += 1;
        let i = (st.failures as usize - 1).min(self.timeouts.backoff.len().saturating_sub(1));
        let wait = self.timeouts.backoff.get(i).copied().unwrap_or_default();
        st.retry_at = Some(Instant::now() + wait);
        tracing::warn!(plugin = %self.id, failures = st.failures, "plugin failed: {reason}");
        *lock(&self.status) = Status::Failed(reason);
    }

    async fn conn(&self) -> Result<Arc<Conn>, CallError> {
        let mut st = self.state.lock().await;
        if let Some(c) = &st.conn
            && c.alive()
        {
            c.touch();
            return Ok(c.clone());
        }
        if let Some(at) = st.retry_at
            && Instant::now() < at
        {
            let reason = match self.status() {
                Status::Failed(r) => r,
                _ => "failed".into(),
            };
            let secs = (at - Instant::now()).as_secs_f32().ceil();
            return Err(CallError::Failed(format!(
                "plugin {} failed ({reason}); retrying in {secs}s",
                self.id
            )));
        }
        st.generation += 1;
        let generation = st.generation;
        let conn = match self.spawn(generation) {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("could not start: {e}");
                self.record_failure(&mut st, reason.clone());
                return Err(CallError::Failed(reason));
            }
        };
        let init = conn
            .request("initialize", json!({}), self.timeouts.initialize)
            .await
            .and_then(|v| {
                serde_json::from_value::<InitializeResult>(v)
                    .map_err(|e| CallError::Failed(format!("bad initialize answer: {e}")))
            });
        match init {
            Ok(meta) => {
                if meta.info.id != self.id {
                    tracing::warn!(plugin = %self.id, reported = %meta.info.id, "plugin reports another id; the config id wins");
                }
                st.meta = Some(meta);
                st.conn = Some(conn.clone());
                *lock(&self.status) = Status::Ok;
                tracing::info!(plugin = %self.id, "plugin started");
                Ok(conn)
            }
            Err(e) => {
                conn.kill();
                let reason = match &e {
                    CallError::Timeout(_) => format!(
                        "initialize timed out after {}s",
                        self.timeouts.initialize.as_secs_f32()
                    ),
                    other => format!("initialize failed: {other}"),
                };
                self.record_failure(&mut st, reason.clone());
                Err(CallError::Failed(reason))
            }
        }
    }

    fn spawn(&self, generation: u64) -> std::io::Result<Arc<Conn>> {
        let spec = lock(&self.spec).clone();
        let command = spec.command.unwrap_or_default();
        let mut cmd = tokio::process::Command::new(&command);
        cmd.args(&spec.args)
            .envs(&spec.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn()?;
        let missing = || std::io::Error::other("missing pipe");
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let conn = Arc::new(Conn {
            generation,
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            pgid: child.id(),
            child: Mutex::new(Some(child)),
            last_used: Mutex::new(Instant::now()),
            exited: Mutex::new(None),
            stopping: AtomicBool::new(false),
        });
        tokio::spawn(copy_log(stderr, self.log_path.clone()));
        tokio::spawn(read_replies(stdout, conn.clone(), self.me.clone()));
        Ok(conn)
    }

    /// The reader saw the process close stdout.
    async fn exited(&self, conn: &Arc<Conn>, reason: String) {
        if conn.stopping.load(Ordering::SeqCst) {
            return;
        }
        let mut st = self.state.lock().await;
        if st
            .conn
            .as_ref()
            .is_some_and(|c| c.generation == conn.generation)
        {
            st.conn = None;
            self.record_failure(&mut st, reason);
        }
    }
}

async fn read_replies(stdout: impl AsyncRead + Unpin, conn: Arc<Conn>, ext: Weak<External>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            tracing::debug!("plugin wrote a non-JSON line on stdout");
            continue;
        };
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let reply = match (msg.get("result"), msg.get("error")) {
            (_, Some(e)) if !e.is_null() => Err(CallError::Rpc {
                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: e
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin error")
                    .to_string(),
            }),
            (r, _) => Ok(r.cloned().unwrap_or(Value::Null)),
        };
        let tx = lock(&conn.pending).remove(&id);
        if let Some(tx) = tx {
            let _ = tx.send(reply);
        }
    }
    // Stdout closed: the process is exiting. Wait for it briefly to name the status.
    let child = lock(&conn.child).take();
    let reason = match child {
        Some(mut c) => match tokio::time::timeout(Duration::from_secs(2), c.wait()).await {
            Ok(Ok(s)) => format!("exited ({s})"),
            _ => {
                let _ = c.start_kill();
                "closed its stdout".to_string()
            }
        },
        None => "stopped".to_string(),
    };
    let pending: Vec<_> = {
        let mut p = lock(&conn.pending);
        *lock(&conn.exited) = Some(reason.clone());
        p.drain().map(|(_, tx)| tx).collect()
    };
    for tx in pending {
        let _ = tx.send(Err(CallError::Exited(format!("the plugin {reason}"))));
    }
    if let Some(ext) = ext.upgrade() {
        ext.exited(&conn, reason).await;
    }
}

/// Append the plugin's stderr to its log, rotating like the daemon log.
async fn copy_log(stderr: impl AsyncRead + Unpin, path: PathBuf) {
    let mut lines = BufReader::new(stderr).lines();
    let mut log = match LogFile::open(path) {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!("cannot open plugin log: {e}");
            None
        }
    };
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(l) = log.as_mut()
            && let Err(e) = l.write_line(&line)
        {
            tracing::warn!("plugin log write failed: {e}");
            log = None;
        }
    }
}

struct LogFile {
    path: PathBuf,
    file: std::fs::File,
    size: u64,
}

impl LogFile {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            paseo_core::fsutil::private_dir(dir)?;
        }
        let file = Self::open_file(&path)?;
        let size = file.metadata()?.len();
        Ok(Self { path, file, size })
    }

    fn open_file(path: &Path) -> std::io::Result<std::fs::File> {
        paseo_core::fsutil::private_options()
            .create(true)
            .append(true)
            .open(path)
    }

    fn rotated(&self, n: usize) -> PathBuf {
        let mut s = self.path.as_os_str().to_owned();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let n = line.len() as u64 + 1;
        if self.size > 0 && self.size + n > LOG_MAX_BYTES {
            let _ = std::fs::remove_file(self.rotated(LOG_KEEP));
            for i in (1..LOG_KEEP).rev() {
                let from = self.rotated(i);
                if from.exists() {
                    std::fs::rename(&from, self.rotated(i + 1))?;
                }
            }
            std::fs::rename(&self.path, self.rotated(1))?;
            self.file = Self::open_file(&self.path)?;
            self.size = 0;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.size += n;
        Ok(())
    }
}

/// The last `tail` lines of a plugin's log (empty when it has none).
pub fn tail_log(path: &Path, tail: usize) -> std::io::Result<Vec<String>> {
    let text = match std::fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    Ok(lines[start..].iter().map(|l| l.to_string()).collect())
}

/// An external plugin's usage source, as the engine sees it.
pub struct ProxySource {
    pub ext: Arc<External>,
    pub meta: UsageSourceMeta,
}

#[async_trait::async_trait]
impl UsageSource for ProxySource {
    fn meta(&self) -> UsageSourceMeta {
        self.meta.clone()
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        let v = self
            .ext
            .call(
                "usage.discover",
                json!({"source": self.meta.id, "scope": scope}),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    async fn fetch(&self, scope: &UsageScope, input: &Value) -> UsageReport {
        let res = self
            .ext
            .call(
                "usage.fetch",
                json!({"source": self.meta.id, "scope": scope, "input": input}),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|v| {
                serde_json::from_value(v).map_err(|e| format!("bad usage report from plugin: {e}"))
            });
        res.unwrap_or_else(|error| UsageReport::Error {
            error,
            retry_at: None,
        })
    }
}
