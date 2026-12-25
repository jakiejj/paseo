//! A small ACP (Agent Client Protocol) client: newline-delimited JSON-RPC 2.0
//! over the adapter's stdio. Hand-rolled instead of the `agent-client-protocol`
//! crate: we need five requests and two inbound messages, and owning the
//! framing lets us keep notification order exactly as the agent sent it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// ACP protocol version we speak.
pub const PROTOCOL_VERSION: u64 = 1;
/// ACP's `authRequired` error code.
const AUTH_REQUIRED: i64 = -32000;
/// [`RpcError::closed`]: the agent process is gone. Ours, not the agent's,
/// and apart from [`AUTH_REQUIRED`].
const PROCESS_EXITED: i64 = -32099;
/// Stderr lines kept: enough for the 4000 characters TypeScript searches for a cause.
const STDERR_TAIL: usize = 200;
const IN_PROCESS_BUF: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl std::error::Error for RpcError {}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)?;
        if let Some(d) = &self.data {
            write!(f, ": {d}")?;
        }
        Ok(())
    }
}

impl RpcError {
    pub fn method_not_found(m: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method not found: {m}"),
            data: None,
        }
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: m.into(),
            data: None,
        }
    }
    /// The reply to a request the agent withdrew (`$/cancel_request`).
    pub fn request_cancelled() -> Self {
        Self {
            code: -32800,
            message: "request cancelled".into(),
            data: None,
        }
    }
    fn closed(tail: &str) -> Self {
        let msg = if tail.is_empty() {
            "agent process exited".to_string()
        } else {
            format!("agent process exited: {tail}")
        };
        Self {
            code: PROCESS_EXITED,
            message: msg,
            data: None,
        }
    }

    /// Why the provider cannot run turns now, when the adapter said so with
    /// a structured code: `auth`, `usage_limit` or `rate_limit`. A build
    /// cannot fix these, so an upgrade trial does not blame the build for
    /// them. Read from the error's code and `data`, never its text:
    /// - ACP's `authRequired` code;
    /// - `data.errorKind`, the Claude Agent SDK's assistant message error
    ///   that claude-agent-acp passes on (`rate_limit`, `billing_error`,
    ///   `authentication_failed` and the other account and credential kinds);
    /// - `data.codexErrorInfo`, Codex's turn error (codex-acp and the native
    ///   adapter): `usageLimitExceeded`, `unauthorized`, or a variant with
    ///   `httpStatusCode` 401 or 429.
    pub fn unavailable(&self) -> Option<&'static str> {
        if self.code == AUTH_REQUIRED {
            return Some("auth");
        }
        let data = self.data.as_ref()?;
        if let Some(kind) = data.get("errorKind").and_then(Value::as_str) {
            return match kind {
                "authentication_failed"
                | "oauth_org_not_allowed"
                | "account_on_hold"
                | "verification_required"
                | "cloud_credential_error" => Some("auth"),
                "billing_error" => Some("usage_limit"),
                "rate_limit" => Some("rate_limit"),
                _ => None,
            };
        }
        match data.get("codexErrorInfo")? {
            Value::String(info) => match info.as_str() {
                "usageLimitExceeded" => Some("usage_limit"),
                "unauthorized" => Some("auth"),
                _ => None,
            },
            Value::Object(info) => {
                let status = info
                    .values()
                    .find_map(|v| v.get("httpStatusCode").and_then(Value::as_u64));
                match status {
                    Some(401) => Some("auth"),
                    Some(429) => Some("rate_limit"),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Receives what the agent sends us.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    /// Called inline by the reader, so notifications are handled in order and
    /// before the response that follows them (ACP sends a turn's updates before
    /// the `session/prompt` result).
    async fn notification(&self, conn: &Arc<Conn>, method: &str, params: Value);
    /// Agent-to-client request. Runs in its own task (it may wait on a person).
    async fn request(
        &self,
        conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError>;
    /// The process exited or its stdout closed.
    async fn closed(&self, conn: &Arc<Conn>);
    /// The process exited, for one spawned with a grace period: once, before
    /// [`Handler::closed`], and also while something else holds its stdout open.
    async fn process_exited(&self, _conn: &Arc<Conn>, _status: Option<std::process::ExitStatus>) {}
    /// A JSON object that is neither a request, a response nor a notification: a
    /// provider's own line protocol on the same stdio (Claude Code's stream-json).
    /// Called inline by the reader, in order. Ignored unless the handler wants it.
    async fn message(&self, _conn: &Arc<Conn>, _msg: Value) {}
    /// Called inline by the reader before a request's own task runs, so that the
    /// handler can order it against the notifications around it.
    fn arriving(&self, _method: &str, _id: &Value) {}
    /// The reply to a request sent with [`Conn::send_answered`]. Called inline by the reader, so
    /// that the updates before the reply are handled and those after it are not.
    async fn answered(&self, _conn: &Arc<Conn>, _id: u64, _res: Result<Value, RpcError>) {}
}

/// What to run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    /// Removed from the environment the command inherits, before `env` applies.
    pub unset_env: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// How the daemon talks to the command.
    pub adapter: Adapter,
}

/// An ACP adapter, unless the caller says otherwise.
impl From<paseo_plugin::ProviderLaunch> for Launch {
    fn from(launch: paseo_plugin::ProviderLaunch) -> Self {
        Self {
            command: launch.command,
            args: launch.args,
            unset_env: launch.unset_env,
            env: launch.env,
            adapter: Adapter::Acp,
        }
    }
}

/// Starts a native adapter in-process: drives `launch` in `cwd` and returns
/// the runtime's end of an ACP connection to it ([`Conn::in_process`]).
pub type NativeSpawn = fn(&Launch, &Path, Arc<dyn Handler>) -> anyhow::Result<Arc<Conn>>;

/// The protocol a provider's command speaks.
#[derive(Debug, Clone, Copy, Default)]
pub enum Adapter {
    /// An ACP adapter on stdio.
    #[default]
    Acp,
    /// The provider's own protocol, driven by a built-in native adapter that
    /// presents it to the runtime as an ACP agent.
    Native(NativeSpawn),
}

impl PartialEq for Adapter {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Acp, Self::Acp) => true,
            (Self::Native(a), Self::Native(b)) => std::ptr::fn_addr_eq(*a, *b),
            _ => false,
        }
    }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>;

tokio::task_local! {
    /// Cancelled when the agent withdraws the request being handled.
    static WITHDRAWN: CancellationToken;
    /// The JSON-RPC id of the agent request currently handled by this task.
    static REQUEST_ID: Value;
}

/// Inside [`Handler::request`]: cancelled when the agent withdraws that
/// request with `$/cancel_request`. The handler should then reply soon,
/// with [`RpcError::request_cancelled`] or a result.
pub fn request_withdrawn() -> CancellationToken {
    WITHDRAWN.try_with(Clone::clone).unwrap_or_default()
}

/// The JSON-RPC id of the request currently handled by this task.
pub fn request_id() -> Option<Value> {
    REQUEST_ID.try_with(Clone::clone).ok()
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// One JSON-RPC connection: to an adapter process over its stdio, or one end
/// of an in-process pair ([`Conn::in_process`]).
///
/// A native adapter (D4) is the agent end of an in-process pair: it
/// implements [`Handler`] for the ACP requests the runtime sends
/// (`initialize`, `session/new`, `session/load`, `session/prompt`,
/// `session/cancel`, `session/set_config_option`, [`STEER_METHOD`],
/// [`TASKS_METHOD`], [`TASK_STOP_METHOD`]) and sends `session/update` and
/// `session/request_permission` back through the `Conn` it is handed, so the
/// runtime drives it exactly like an adapter process.
pub struct Conn {
    /// The native Claude transport's client end: it reports its background work
    /// and safety inputs to the runtime (`runtime::tasks::worker`).
    pub claude_native: bool,
    stdin: tokio::sync::Mutex<Option<Writer>>,
    pending: Mutex<Pending>,
    /// Requests whose reply goes to [`Handler::answered`].
    answered: Mutex<HashSet<u64>>,
    /// The agent's requests being handled, by JSON id, for `$/cancel_request`.
    incoming: Mutex<HashMap<String, CancellationToken>>,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    process_exited: CancellationToken,
    pid: Option<u32>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    closed: Mutex<bool>,
    /// The process behind an in-process adapter: killed with this one.
    linked: Mutex<Option<Arc<Conn>>>,
    linked_pid: tokio::sync::watch::Sender<Option<u32>>,
    /// Set for a process that gets time to clean up; it owns the child and stdin.
    supervised: Option<supervised::Supervised>,
}

impl Conn {
    /// Spawn the adapter in `cwd` and start reading its stdout.
    pub fn spawn(
        launch: &Launch,
        cwd: &Path,
        handler: Arc<dyn Handler>,
    ) -> anyhow::Result<Arc<Conn>> {
        match launch.adapter {
            Adapter::Acp => Self::spawn_process(launch, cwd, handler),
            Adapter::Native(spawn) => spawn(launch, cwd, handler),
        }
    }

    /// Spawn `launch` in `cwd` and speak newline-delimited JSON-RPC on its
    /// stdio, whatever the protocol on top.
    pub fn spawn_process(
        launch: &Launch,
        cwd: &Path,
        handler: Arc<dyn Handler>,
    ) -> anyhow::Result<Arc<Conn>> {
        Self::spawn_command(launch, cwd, handler, std::time::Duration::ZERO, false)
    }

    /// [`Conn::spawn_process`] with exactly `launch.env` as the child's environment, for a
    /// caller that has decided what a child inherits (`launch::child_env`). A process that
    /// cleans up on SIGTERM gets `grace` before a kill becomes SIGKILL.
    pub fn spawn_exact(
        launch: &Launch,
        cwd: &Path,
        handler: Arc<dyn Handler>,
        grace: std::time::Duration,
    ) -> anyhow::Result<Arc<Conn>> {
        Self::spawn_command(launch, cwd, handler, grace, true)
    }

    fn spawn_command(
        launch: &Launch,
        cwd: &Path,
        handler: Arc<dyn Handler>,
        grace: std::time::Duration,
        exact: bool,
    ) -> anyhow::Result<Arc<Conn>> {
        // A missing folder otherwise fails the spawn with ENOENT against the adapter's binary, which
        // reads as a missing node. Say which folder is gone; the TypeScript daemon says the same.
        ensure_working_dir(cwd)?;
        let mut cmd = Command::new(&launch.command);
        if exact {
            cmd.env_clear();
        } else {
            // The daemon's own settings (PASEO_HOME, PASEO_RS_*, tokens) are not
            // the adapter's: an agent that runs `paseo` must not inherit them.
            // Only the provider's configured `env` reaches it.
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("PASEO_") {
                    cmd.env_remove(key);
                }
            }
            for key in &launch.unset_env {
                cmd.env_remove(key);
            }
        }
        cmd.args(&launch.args)
            .envs(&launch.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Own process group, so killing it also takes down the adapter's children.
        #[cfg(unix)]
        cmd.process_group(0);
        let (supervised, lines) = (!grace.is_zero())
            .then(|| supervised::Supervised::new(grace))
            .unzip();
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to start {}: {e}", launch.command))?;
        let mut stdin = child.stdin.take().map(|s| Box::new(s) as Writer);
        if let (Some(supervised), Some(lines)) = (&supervised, lines)
            && let Some(stdin) = stdin.take()
        {
            supervised.start_writer(lines, stdin);
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        let stderr = child.stderr.take();
        let conn = Arc::new(Conn {
            stdin: tokio::sync::Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            answered: Mutex::new(HashSet::new()),
            incoming: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            pid: child.id(),
            child: Mutex::new(None),
            process_exited: CancellationToken::new(),
            stderr: Arc::new(Mutex::new(VecDeque::new())),
            closed: Mutex::new(false),
            claude_native: false,
            linked: Mutex::new(None),
            linked_pid: Default::default(),
            supervised,
        });
        if conn.supervised.is_some() {
            supervised::watch(conn.clone(), child, handler.clone());
        } else {
            *paseo_core::lock(&conn.child) = Some(child);
        }
        if let Some(err) = stderr {
            let tail = conn.stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "acp.stderr", "{line}");
                    let mut t = paseo_core::lock(&tail);
                    if t.len() >= STDERR_TAIL {
                        t.pop_front();
                    }
                    t.push_back(line);
                }
            });
        }
        conn.clone().read(stdout, handler);
        Ok(conn)
    }

    /// An in-process connection: `(client end, agent end)`. `client` handles
    /// what the agent end sends, `agent` what the client end sends. `linked`
    /// is the process the agent end drives: killing the client end kills it,
    /// and the client end reports its pid and stderr.
    pub fn in_process(
        client: Arc<dyn Handler>,
        agent: Arc<dyn Handler>,
        linked: Option<Arc<Conn>>,
    ) -> (Arc<Conn>, Arc<Conn>) {
        Self::in_process_as(client, agent, linked, false)
    }

    /// [`Conn::in_process`] for the native Claude transport, which sets
    /// [`Conn::claude_native`] on the client end.
    pub fn in_process_as(
        client: Arc<dyn Handler>,
        agent: Arc<dyn Handler>,
        linked: Option<Arc<Conn>>,
        claude_native: bool,
    ) -> (Arc<Conn>, Arc<Conn>) {
        let (a, b) = tokio::io::duplex(IN_PROCESS_BUF);
        (
            Self::in_process_end(a, client, linked, claude_native),
            Self::in_process_end(b, agent, None, false),
        )
    }

    /// [`Conn::in_process`] with the client end left as a raw stream, for a test
    /// that reads the agent's frames in the order it wrote them.
    #[cfg(feature = "test-support")]
    pub fn in_process_raw(agent: Arc<dyn Handler>) -> (tokio::io::DuplexStream, Arc<Conn>) {
        let (a, b) = tokio::io::duplex(IN_PROCESS_BUF);
        (a, Self::in_process_end(b, agent, None, false))
    }

    fn in_process_end(
        io: tokio::io::DuplexStream,
        handler: Arc<dyn Handler>,
        linked: Option<Arc<Conn>>,
        claude_native: bool,
    ) -> Arc<Conn> {
        let (r, w) = tokio::io::split(io);
        let conn = Arc::new(Conn {
            stdin: tokio::sync::Mutex::new(Some(Box::new(w) as Writer)),
            pending: Mutex::new(HashMap::new()),
            answered: Mutex::new(HashSet::new()),
            incoming: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            pid: linked.as_ref().and_then(|l| l.pid),
            child: Mutex::new(None),
            process_exited: linked.as_ref().map_or_else(
                || {
                    let exited = CancellationToken::new();
                    exited.cancel();
                    exited
                },
                |conn| conn.process_exited.clone(),
            ),
            stderr: linked
                .as_ref()
                .map_or_else(Default::default, |l| l.stderr.clone()),
            closed: Mutex::new(false),
            claude_native,
            linked: Mutex::new(linked),
            linked_pid: Default::default(),
            supervised: None,
        });
        conn.clone().read(r, handler);
        conn
    }

    /// Read messages until the other end closes, or until a line is too large to keep: that ends
    /// this agent's stream and nothing else.
    fn read<R: AsyncRead + Send + Unpin + 'static>(
        self: Arc<Self>,
        reader: R,
        handler: Arc<dyn Handler>,
    ) {
        let reader_conn = self;
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader);
            let mut failure: Option<String> = None;
            loop {
                match next_stdout_line(&mut lines, PROVIDER_LINE_BYTES).await {
                    Ok(StdoutLine::Line(bytes)) => {
                        reader_conn
                            .dispatch(&String::from_utf8_lossy(&bytes), &handler)
                            .await
                    }
                    Ok(StdoutLine::Oversized(head)) => {
                        tracing::warn!(target: "paseo_agents::acp",
                            head = %head,
                            "acp stdout line exceeds {PROVIDER_LINE_BYTES} bytes; ending this agent's stream"
                        );
                        failure = Some(format!(
                            "Provider stdout line exceeds {PROVIDER_LINE_BYTES} bytes. Start a new thread or reduce the provider response size."
                        ));
                        break;
                    }
                    Ok(StdoutLine::End) => break,
                    Err(e) => {
                        tracing::warn!(target: "paseo_agents::acp", "acp read failed: {e}");
                        break;
                    }
                }
            }
            reader_conn.mark_closed();
            // Give stderr a moment to drain so the error message has context.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let err = match failure {
                Some(message) => RpcError::closed(&message),
                None => RpcError::closed(&reader_conn.stderr_tail()),
            };
            let answered: Vec<_> = paseo_core::lock(&reader_conn.answered).drain().collect();
            for id in answered {
                handler.answered(&reader_conn, id, Err(err.clone())).await;
            }
            let pending: Vec<_> = paseo_core::lock(&reader_conn.pending).drain().collect();
            for (_, tx) in pending {
                let _ = tx.send(Err(err.clone()));
            }
            if let Some(supervised) = &reader_conn.supervised {
                supervised.stdout_closed(&reader_conn).await;
            }
            handler.closed(&reader_conn).await;
            reader_conn.reap();
        });
    }

    async fn dispatch(self: &Arc<Self>, line: &str, handler: &Arc<dyn Handler>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Some adapters log to stdout; skip anything that is not JSON.
                tracing::debug!(target: "paseo_agents::acp", "acp: ignoring non-JSON line: {line}");
                return;
            }
        };
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        match (method, id) {
            (Some(method), Some(id)) => {
                let mut params = msg.get("params").cloned().unwrap_or(Value::Null);
                // `Value` sorts object keys; the form's field order is the agent's.
                if method == "elicitation/create"
                    && params.is_object()
                    && let Some(order) = crate::elicitation::property_order(line)
                {
                    params[crate::elicitation::ORDER_KEY] = json!(order);
                }
                handler.arriving(&method, &id);
                let (conn, handler) = (self.clone(), handler.clone());
                let key = id.to_string();
                let withdrawn = CancellationToken::new();
                paseo_core::lock(&self.incoming).insert(key.clone(), withdrawn.clone());
                tokio::spawn(async move {
                    let res = WITHDRAWN
                        .scope(
                            withdrawn,
                            REQUEST_ID.scope(id.clone(), handler.request(&conn, &method, params)),
                        )
                        .await;
                    paseo_core::lock(&conn.incoming).remove(&key);
                    let reply = match res {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err(e) => {
                            let mut error = json!({"code": e.code, "message": e.message});
                            if let Some(data) = e.data {
                                error["data"] = data;
                            }
                            json!({"jsonrpc": "2.0", "id": id, "error": error})
                        }
                    };
                    let _ = conn.write(&reply).await;
                });
            }
            (Some(method), None) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if method == "$/cancel_request" {
                    let key = params.get("requestId").map(Value::to_string);
                    let token = key.and_then(|k| paseo_core::lock(&self.incoming).get(&k).cloned());
                    if let Some(t) = token {
                        t.cancel();
                    }
                }
                handler.notification(self, &method, params).await;
            }
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { return };
                let answered = paseo_core::lock(&self.answered).remove(&id);
                let tx = paseo_core::lock(&self.pending).remove(&id);
                if tx.is_none() && !answered {
                    return;
                }
                let res = match msg.get("error") {
                    Some(e) => Err(RpcError {
                        code: e.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                        message: e
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("error")
                            .to_string(),
                        data: e.get("data").cloned(),
                    }),
                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                };
                match tx {
                    Some(tx) => {
                        let _ = tx.send(res);
                    }
                    None => handler.answered(self, id, res).await,
                }
            }
            (None, None) => handler.message(self, msg).await,
        }
    }

    /// Write one JSON line as is, outside JSON-RPC framing.
    pub async fn send_raw(&self, msg: &Value) -> Result<(), RpcError> {
        self.write(msg).await
    }

    async fn write(&self, msg: &Value) -> Result<(), RpcError> {
        let mut line = msg.to_string();
        line.push('\n');
        if let Some(supervised) = &self.supervised {
            return supervised.send(line);
        }
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(RpcError::closed(""));
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|e| RpcError::internal(e.to_string()))
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.send_request(method, params).await?.await
    }

    /// Write a request and return the future of its response. The request is
    /// on the wire when this returns, so later writes are ordered after it.
    pub async fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<impl std::future::Future<Output = Result<Value, RpcError>> + use<>, RpcError> {
        let (_, reply) = self.send_request_with_id(method, params).await?;
        Ok(reply)
    }

    /// Write a request and return its id and response future. The id lets a
    /// caller send `$/cancel_request` if the remote peer withdraws it.
    pub async fn send_request_with_id(
        &self,
        method: &str,
        params: Value,
    ) -> Result<
        (
            u64,
            impl std::future::Future<Output = Result<Value, RpcError>> + use<>,
        ),
        RpcError,
    > {
        if self.is_closed() {
            return Err(RpcError::closed(&self.stderr_tail()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        paseo_core::lock(&self.pending).insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&msg).await {
            paseo_core::lock(&self.pending).remove(&id);
            return Err(e);
        }
        let stderr = self.stderr.clone();
        let reply = async move {
            rx.await
                .unwrap_or_else(|_| Err(RpcError::closed(&tail(&stderr))))
        };
        Ok((id, reply))
    }

    /// Reserve the id of a request to send with [`Conn::send_answered`], for a caller that must
    /// know it before the reply can arrive.
    pub fn reserve_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Write a request as `id` ([`Conn::reserve_id`]). Its reply, or the error of a closed
    /// connection, goes to [`Handler::answered`]; an error returned here does not.
    pub async fn send_answered(
        &self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<(), RpcError> {
        paseo_core::lock(&self.answered).insert(id);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // Checked after the insert: the reader closes first and then answers what is there.
        let sent = if self.is_closed() {
            Err(RpcError::closed(&self.stderr_tail()))
        } else {
            self.write(&msg).await
        };
        match sent {
            // The reader answered it already.
            Err(_) if !paseo_core::lock(&self.answered).remove(&id) => Ok(()),
            sent => sent,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// The adapter's pid, which is also its process group id.
    pub fn pid(&self) -> Option<u32> {
        self.pid
            .or_else(|| paseo_core::lock(&self.linked).as_ref()?.pid)
    }

    /// Put `process` behind this in-process end, in place of the one before it:
    /// killing this end kills it.
    pub fn link(&self, process: Option<Arc<Conn>>) {
        let pid = process.as_ref().and_then(|p| p.pid);
        *paseo_core::lock(&self.linked) = process;
        self.linked_pid.send_replace(pid);
    }

    /// The pid of each process [`Conn::link`] puts behind this end.
    pub fn linked_pids(&self) -> tokio::sync::watch::Receiver<Option<u32>> {
        self.linked_pid.subscribe()
    }

    pub fn has_pending_requests(&self) -> bool {
        paseo_core::lock(&self.pending)
            .values()
            .any(|tx| !tx.is_closed())
    }

    pub fn is_closed(&self) -> bool {
        *paseo_core::lock(&self.closed)
    }

    /// The process ended, though its stdout may still be open.
    pub fn has_exited(&self) -> bool {
        self.process_exited.is_cancelled()
    }

    /// Take no new requests. An in-process adapter calls this on the runtime's end when its
    /// process ended, before it answers the turn: the next prompt then starts a new adapter
    /// instead of reaching this one.
    pub fn mark_closed(&self) {
        *paseo_core::lock(&self.closed) = true;
    }

    pub fn stderr_tail(&self) -> String {
        tail(&self.stderr)
    }

    /// All of the stderr kept, for an adapter that looks for a cause in it.
    pub fn stderr_text(&self) -> String {
        let lines = paseo_core::lock(&self.stderr);
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// The exit status, once stdout closed. None when the process was killed from
    /// here, or did not exit within two seconds and was killed then.
    pub async fn exit_status(&self) -> Option<std::process::ExitStatus> {
        if let Some(supervised) = &self.supervised {
            return supervised.status();
        }
        let mut child = paseo_core::lock(&self.child).take()?;
        let status =
            match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
                Ok(status) => status.ok(),
                Err(_) => {
                    let _ = child.kill().await;
                    None
                }
            };
        self.process_exited.cancel();
        status
    }

    /// Wait for the child to exit, including when the stdout reader took it for reaping. An
    /// in-process end waits for the process linked to it now.
    pub async fn wait_for_process_exit(&self) {
        let linked = paseo_core::lock(&self.linked).clone();
        if let Some(process) = linked {
            return process.process_exited.cancelled().await;
        }
        self.process_exited.cancelled().await;
    }

    /// Stop the adapter and everything it started. Signals first: a write
    /// blocked on a full stdin pipe holds the stdin lock until the process dies.
    pub async fn kill(self: &Arc<Self>) {
        if let Some(supervised) = &self.supervised {
            self.mark_closed();
            return supervised.terminate(self).await;
        }
        let linked = paseo_core::lock(&self.linked).clone();
        if let Some(l) = &linked {
            Box::pin(l.kill()).await;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // Signal the whole group, so the adapter's children go too.
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        let child = paseo_core::lock(&self.child).take();
        if let Some(mut child) = child {
            let exited = self.process_exited.clone();
            let _ = child.start_kill();
            tokio::spawn(async move {
                if child.wait().await.is_ok() {
                    exited.cancel();
                }
            });
        }
        self.mark_closed();
        // Shut the write side down: an in-process peer reads EOF only then.
        let writer = self.stdin.lock().await.take();
        if let Some(mut w) = writer {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), w.shutdown()).await;
        }
        // A process with a grace period is not gone yet, and a daemon that is shutting down
        // would leave what it started behind.
        if let Some(process) = linked
            && let Some(supervised) = &process.supervised
        {
            supervised.ended(&process).await;
        }
    }

    /// Reap the process after stdout closed.
    fn reap(&self) {
        let child = paseo_core::lock(&self.child).take();
        if let Some(mut child) = child {
            let exited = self.process_exited.clone();
            tokio::spawn(async move {
                let result =
                    match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
                        .await
                    {
                        Ok(result) => result.map(|_| ()),
                        Err(_) => child.kill().await,
                    };
                if result.is_ok() {
                    exited.cancel();
                }
            });
        }
    }
}

fn tail(stderr: &Mutex<VecDeque<String>>) -> String {
    let t = paseo_core::lock(stderr);
    t.iter()
        .rev()
        .take(5)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ACP steering extension both Claude and Codex adapters implement
/// (claude-agent-acp, codex-acp): a message injected into the running turn
/// instead of queued as a separate `session/prompt`. Not in ACP v1 itself;
/// ACP v2 (draft) makes every `session/prompt` an insertion instead.
pub const STEER_METHOD: &str = "_session/steering";

/// Whether an `initialize` result advertises [`STEER_METHOD`]
/// (`_meta.steering.supported`, a sibling of `agentCapabilities`).
pub fn steering_supported(init: &Value) -> bool {
    init["_meta"]["steering"]["supported"].as_bool() == Some(true)
}

/// [`STEER_METHOD`] params. `idleBehavior: promptRequired` makes an adapter
/// with no running turn answer [`SteerOutcome::NoRunningTurn`] instead of
/// starting a turn of its own, which the runtime would not track.
///
/// `steer_id` names the steer. An adapter that hears when the provider takes the message up sends
/// a [`STEER_CONSUMED`] update with it, ahead of the reply to it.
pub fn steer_params(session_id: &str, steer_id: &str, prompt: Vec<Value>) -> Value {
    json!({
        "sessionId": session_id,
        "prompt": prompt,
        "_meta": {"steering": {"idleBehavior": "promptRequired", "steerId": steer_id}},
    })
}

/// The `sessionUpdate` kind that says the provider took up the steer `steerId`.
pub const STEER_CONSUMED: &str = "_paseo_steer_consumed";

/// What a [`STEER_METHOD`] request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Injected into the running turn.
    Injected,
    /// The adapter ignored `promptRequired` and started a turn itself.
    StartedNewTurn,
    /// No turn was running; send it as a prompt instead.
    NoRunningTurn,
}

pub fn steer_outcome(result: &Value) -> Result<SteerOutcome, RpcError> {
    match result["outcome"].as_str() {
        Some("injected") => Ok(SteerOutcome::Injected),
        Some("startedNewTurn") => Ok(SteerOutcome::StartedNewTurn),
        Some("promptRequired") => Ok(SteerOutcome::NoRunningTurn),
        _ => Err(RpcError::internal(format!(
            "unexpected {STEER_METHOD} result: {result}"
        ))),
    }
}

/// The client side of the JetBrains AIR ACP extension: the async tasks, which
/// claude-agent-acp implements. With it an adapter reports the turn it starts
/// on its own, as Claude Code does for a background task's notification, as an
/// `async_task_spawned` session update with `taskType: "turn"`, and its end as
/// an `async_task_state_update`. Background jobs come as tasks of other types;
/// the runtime takes those from the provider's task source instead.
///
/// `backgroundSubagents` makes a prompt's turn end at its result while
/// background subagents it spawned still run, as the TS daemon's Claude turn
/// does. Without it claude-agent-acp holds the `session/prompt` reply until
/// those subagents finish (its `Turn.deferredSettle`), so the agent stays
/// `running` for as long as a background agent works, with no turn end. Their
/// later output comes out of turn, and the `turn` task above runs the
/// follow-up their results start.
pub fn air_client_meta() -> Value {
    json!({"jetbrains": {"air": {"version": 1, "capabilities": ["asyncTasks", "backgroundSubagents"]}}})
}
pub const ASYNC_TASK_SPAWNED: &str = "async_task_spawned";
pub const ASYNC_TASK_STATE: &str = "async_task_state_update";
/// The `taskType` of a turn the adapter started without a prompt.
pub const ASYNC_TASK_TURN: &str = "turn";

/// Whether an async task's `state` is final.
pub fn async_task_ended(state: &Value) -> bool {
    matches!(state.as_str(), Some("completed" | "failed" | "stopped"))
}

/// Paseo's background-task extension, which native adapters implement.
/// `{sessionId}` → `{tasks: [{id, kind, command?, cwd?, pid?}]}`:
/// what the session left running outside its current turn.
pub const TASKS_METHOD: &str = "_paseo/tasks";
/// Adapter → runtime notification `{sessionId}`: the session's background tasks may have
/// changed; list them again.
pub const TASKS_CHANGED_METHOD: &str = "_paseo/tasks/changed";
/// `{sessionId, taskId}` → `{}`; error `-32002` when no such task runs.
pub const TASK_STOP_METHOD: &str = "_paseo/task/stop";
/// The error code of [`TASK_STOP_METHOD`] for an unknown task.
pub const TASK_NOT_FOUND: i64 = -32002;
/// A second Stop for a turn that `session/cancel` did not end (TS
/// `AgentSession.forceInterrupt`). `{sessionId}` → `{}` once the turn ended
/// as cancelled, which may end the adapter too; the next prompt resumes the
/// session. An adapter that cannot force answers method not found.
pub const FORCE_CANCEL_METHOD: &str = "_paseo/session/forceCancel";

/// Find a command on PATH (or check an explicit path).
pub fn which(cmd: &str) -> Option<std::path::PathBuf> {
    which_in(
        Path::new(cmd),
        &std::env::var_os("PATH").unwrap_or_default(),
    )
}

/// [`which`] on another `PATH`.
pub fn which_in(cmd: &Path, path: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    if cmd.components().count() > 1 {
        return cmd.is_file().then(|| cmd.to_path_buf());
    }
    std::env::split_paths(path)
        .map(|d| d.join(cmd))
        .find(|c| c.is_file())
}

/// Longest stdout line a provider may write: the same bound as the TypeScript daemon's
/// `JSONL_PROVIDER_LINE_BYTES`. Provider stdout only, not a wire limit.
pub const PROVIDER_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Bytes of an oversized line kept for the log (its JSON-RPC id is near the start).
const OVERSIZED_HEAD_BYTES: usize = 256;

enum StdoutLine {
    /// One line's bytes, without its newline. Decoded by the caller, leniently.
    Line(Vec<u8>),
    /// The line passed the limit; its head is kept and the rest is skipped to the newline.
    Oversized(String),
    End,
}

/// Reads one newline-terminated line of at most `limit` bytes.
async fn next_stdout_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<StdoutLine> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(if line.is_empty() {
                StdoutLine::End
            } else {
                StdoutLine::Line(line)
            });
        }
        let newline = chunk.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if line.len() + take > limit {
            let mut head = line;
            head.extend_from_slice(&chunk[..take.min(OVERSIZED_HEAD_BYTES)]);
            head.truncate(OVERSIZED_HEAD_BYTES);
            let head = String::from_utf8_lossy(&head).into_owned();
            // Skip to the end of the line so the stream stays in step, then report it.
            loop {
                let rest = reader.fill_buf().await?;
                if rest.is_empty() {
                    break;
                }
                match rest.iter().position(|b| *b == b'\n') {
                    Some(i) => {
                        reader.consume(i + 1);
                        break;
                    }
                    None => {
                        let n = rest.len();
                        reader.consume(n);
                    }
                }
            }
            return Ok(StdoutLine::Oversized(head));
        }
        line.extend_from_slice(&chunk[..take]);
        match newline {
            Some(i) => {
                reader.consume(i + 1);
                return Ok(StdoutLine::Line(line));
            }
            None => {
                let n = chunk.len();
                reader.consume(n);
            }
        }
    }
}

/// The folder an agent runs in must exist when it is started, as the TypeScript daemon checks it.
fn ensure_working_dir(cwd: &Path) -> anyhow::Result<()> {
    if !cwd.is_dir() {
        anyhow::bail!("Working directory does not exist: {}", cwd.display());
    }
    Ok(())
}

mod supervised;

#[cfg(all(test, unix))]
mod process_tests;
#[cfg(test)]
mod tests {
    use super::*;

    fn err(code: i64, data: Value) -> RpcError {
        RpcError {
            code,
            message: "Internal error".into(),
            data: Some(data),
        }
    }

    #[test]
    fn unavailable_reads_structured_codes_only() {
        let cases = [
            // claude-agent-acp
            (
                err(-32603, json!({"errorKind": "rate_limit"})),
                Some("rate_limit"),
            ),
            (
                err(-32603, json!({"errorKind": "billing_error"})),
                Some("usage_limit"),
            ),
            (
                err(-32603, json!({"errorKind": "authentication_failed"})),
                Some("auth"),
            ),
            (err(-32603, json!({"errorKind": "server_error"})), None),
            (err(-32603, json!({"errorKind": "no_result"})), None),
            // codex-acp and the native adapter
            (
                err(
                    -32603,
                    json!({"codexErrorInfo": "usageLimitExceeded", "message": "limit"}),
                ),
                Some("usage_limit"),
            ),
            (
                err(-32603, json!({"codexErrorInfo": "unauthorized"})),
                Some("auth"),
            ),
            (
                err(
                    -32603,
                    json!({"codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 429}}}),
                ),
                Some("rate_limit"),
            ),
            (
                err(
                    -32603,
                    json!({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 401}}}),
                ),
                Some("auth"),
            ),
            (
                err(
                    -32603,
                    json!({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 500}}}),
                ),
                None,
            ),
            (
                err(-32603, json!({"codexErrorInfo": "contextWindowExceeded"})),
                None,
            ),
            // ACP authRequired
            (err(-32000, json!(null)), Some("auth")),
        ];
        for (e, want) in cases {
            assert_eq!(e.unavailable(), want, "{e}");
        }
        // The text is not read, and an exited process is not an auth error.
        let text = RpcError::internal("You've hit your usage limit (rate limit, unauthorized)");
        assert_eq!(text.unavailable(), None);
        assert_eq!(RpcError::closed("").unavailable(), None);
    }

    /// Reads the stream line by line with a small limit, as the reader does with the real one.
    async fn read_all(input: &[u8], limit: usize) -> Vec<String> {
        let mut reader = BufReader::new(input);
        let mut out = Vec::new();
        loop {
            match next_stdout_line(&mut reader, limit).await.unwrap() {
                StdoutLine::Line(b) => out.push(format!("line:{}", String::from_utf8_lossy(&b))),
                StdoutLine::Oversized(head) => out.push(format!("oversized:{head}")),
                StdoutLine::End => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn an_oversized_stdout_line_ends_the_stream_and_the_next_line_still_reads() {
        let mut input = b"{\"id\":1}\n".to_vec();
        input.extend(std::iter::repeat_n(b'x', 40));
        input.extend_from_slice(b"\n{\"id\":2}\n");
        let lines = read_all(&input, 16).await;
        assert_eq!(lines[0], "line:{\"id\":1}");
        assert!(lines[1].starts_with("oversized:xxx"), "{lines:?}");
        assert_eq!(lines[2], "line:{\"id\":2}");
        assert_eq!(lines.len(), 3);
    }

    #[tokio::test]
    async fn a_line_at_the_limit_is_kept_and_invalid_utf8_is_read_leniently() {
        let mut input = b"abcdefghijklmnop\n".to_vec(); // exactly 16 bytes
        input.extend_from_slice(&[0xff, b'o', b'k', b'\n']);
        let lines = read_all(&input, 16).await;
        assert_eq!(lines[0], "line:abcdefghijklmnop");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].starts_with("line:"));
    }

    #[tokio::test]
    async fn a_final_line_without_a_newline_is_read() {
        assert_eq!(
            read_all(b"{\"a\":1}", 64).await,
            vec!["line:{\"a\":1}".to_string()]
        );
    }

    #[test]
    fn a_missing_working_directory_is_named_not_reported_as_a_missing_binary() {
        let gone = std::env::temp_dir().join(format!("paseo-gone-{}", std::process::id()));
        let err = ensure_working_dir(&gone).unwrap_err().to_string();
        assert_eq!(
            err,
            format!("Working directory does not exist: {}", gone.display())
        );
        assert!(ensure_working_dir(&std::env::temp_dir()).is_ok());
    }

    /// The `initialize` result claude-agent-acp 0.113 sends (trimmed).
    const CLAUDE_INIT: &str = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,
        "promptCapabilities":{"image":true,"embeddedContext":true}},
        "agentInfo":{"name":"@agentclientprotocol/claude-agent-acp","version":"0.113.0"},
        "authMethods":[],"_meta":{"steering":{"supported":true}}}"#;

    #[test]
    fn steering_is_read_from_initialize_meta() {
        let init: Value = serde_json::from_str(CLAUDE_INIT).unwrap_or_default();
        assert!(steering_supported(&init));
        assert!(!steering_supported(&json!({"agentCapabilities": {}})));
        assert!(!steering_supported(
            &json!({"_meta": {"steering": {"supported": false}}})
        ));
    }

    #[test]
    fn steer_request_asks_for_prompt_required_when_idle() {
        let p = steer_params("s1", "steer_1", vec![json!({"type": "text", "text": "hi"})]);
        assert_eq!(
            p,
            json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "hi"}],
                   "_meta": {"steering": {"idleBehavior": "promptRequired", "steerId": "steer_1"}}})
        );
    }

    #[test]
    fn steer_outcomes_map() {
        assert_eq!(
            steer_outcome(&json!({"outcome": "injected"})),
            Ok(SteerOutcome::Injected)
        );
        assert_eq!(
            steer_outcome(&json!({"outcome": "startedNewTurn"})),
            Ok(SteerOutcome::StartedNewTurn)
        );
        assert_eq!(
            steer_outcome(&json!({"outcome": "promptRequired", "reason": "noRunningTurn"})),
            Ok(SteerOutcome::NoRunningTurn)
        );
        assert!(steer_outcome(&json!({})).is_err());
    }
}
