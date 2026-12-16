//! The daemon's side of the speech worker (the TS `worker-client.ts`): starts the worker on first
//! use, sends requests, and matches responses by id. When the worker exits, its pending requests
//! fail and the next request starts a new one, so a crash in native speech code costs one
//! request, not the daemon.
//!
//! One writer task owns the worker's stdin. Callers hand it whole lines, so a request is written
//! even while its caller is not being polled, and a dropped caller never leaves half a line.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{Op, Request, Response};

/// How to start the worker: a program and its arguments.
#[derive(Debug, Clone)]
pub struct WorkerCommand {
    pub program: PathBuf,
    /// A successful daemon upgrade moves the running binary here.
    pub installed: Option<PathBuf>,
    pub args: Vec<OsString>,
}

impl WorkerCommand {
    /// `$PASEO_SPEECH_WORKER` when set, else this executable's `speech-worker` subcommand.
    pub fn from_env() -> Option<Self> {
        Self::for_daemon(None)
    }

    pub fn for_daemon(installed: Option<PathBuf>) -> Option<Self> {
        if let Some(p) = std::env::var_os("PASEO_SPEECH_WORKER").filter(|p| !p.is_empty()) {
            return Some(Self {
                program: p.into(),
                installed: None,
                args: Vec::new(),
            });
        }
        let exe = std::env::current_exe().ok().or_else(|| installed.clone())?;
        Some(Self {
            program: exe,
            installed,
            args: vec!["speech-worker".into()],
        })
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>>;

struct Running {
    lines: mpsc::UnboundedSender<String>,
    pending: Pending,
    /// Set when the reader saw the worker's stdout close.
    gone: Arc<std::sync::atomic::AtomicBool>,
    _child: Child,
}

pub struct WorkerClient {
    command: WorkerCommand,
    next_id: AtomicU64,
    running: Mutex<Option<Running>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl WorkerClient {
    pub fn new(command: WorkerCommand) -> Arc<Self> {
        Arc::new(Self {
            command,
            next_id: AtomicU64::new(1),
            running: Mutex::new(None),
        })
    }

    fn spawn(&self) -> anyhow::Result<Running> {
        let start = |program: &std::path::Path| {
            Command::new(program)
                .args(&self.command.args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
        };
        // Prefer the candidate during trial. Retry at the install path only
        // after the move, including a move racing the first spawn.
        let mut program = &self.command.program;
        let mut child = start(program)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound
                    && let Some(installed) = &self.command.installed
                    && installed != program
                {
                    program = installed;
                    return start(program);
                }
                Err(e)
            })
            .map_err(|e| {
                anyhow::anyhow!("speech worker {} failed to start: {e}", program.display())
            })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("speech worker has no stdin"))?;
        let (lines, mut queue) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = queue.recv().await {
                if let Err(e) = stdin.write_all(line.as_bytes()).await {
                    // The reader sees the worker's stdout close and fails what is pending.
                    tracing::warn!("speech worker stdin closed: {e}");
                    return;
                }
            }
        });
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("speech worker has no stdout"))?;
        let pending: Pending = Arc::default();
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (p, g) = (pending.clone(), gone.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(resp) = serde_json::from_str::<Response>(&line) else {
                    tracing::warn!("speech worker wrote a bad line: {line:.200}");
                    continue;
                };
                if let Some(tx) = lock(&p).remove(&resp.id) {
                    let r = match resp.error {
                        Some(e) => Err(e),
                        None => Ok(resp.result.unwrap_or(serde_json::Value::Null)),
                    };
                    let _ = tx.send(r);
                }
            }
            g.store(true, Ordering::SeqCst);
            for (_, tx) in lock(&p).drain() {
                let _ = tx.send(Err("speech worker exited".into()));
            }
            tracing::warn!("speech worker exited");
        });
        tracing::info!(program = %program.display(), "speech worker started");
        Ok(Running {
            lines,
            pending,
            gone,
            _child: child,
        })
    }

    /// Send one request and wait for its answer.
    pub async fn call(&self, op: Op) -> anyhow::Result<serde_json::Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut line = serde_json::to_string(&Request { id, op })?;
        line.push('\n');
        let rx = {
            let mut running = lock(&self.running);
            if running
                .as_ref()
                .is_none_or(|r| r.gone.load(Ordering::SeqCst) || r.lines.is_closed())
            {
                *running = Some(self.spawn()?);
            }
            let Some(r) = running.as_mut() else {
                anyhow::bail!("speech worker is not running");
            };
            let (tx, rx) = oneshot::channel();
            lock(&r.pending).insert(id, tx);
            if r.lines.send(line).is_err() {
                lock(&r.pending).remove(&id);
                *running = None;
                anyhow::bail!("speech worker is gone");
            }
            rx
        };
        match rx.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(anyhow::anyhow!(e)),
            Err(_) => Err(anyhow::anyhow!("speech worker exited")),
        }
    }

    /// Stop the worker; the next request starts a new one.
    pub fn shutdown(&self) {
        lock(&self.running).take();
    }
}
