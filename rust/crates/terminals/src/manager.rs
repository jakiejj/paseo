//! In-memory terminal table (D7: no pty-holder in v1, terminals die with the daemon).

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use filedescriptor::{FileDescriptor, Pipe};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use paseo_core::ids::{new_id, now_ms};
use paseo_core::protocol::types::{AttentionKind, AttentionReason, Terminal, TerminalActivity};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Subscription, attention, internal, lock};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::activity::{Action, Activity};
use crate::agent_hooks::{self, HookState};
use crate::output::{self, Output};
use crate::screen::{Effects, Screen, ShellMark};
use crate::{procs, reader};

pub const TOPIC: &str = "terminals";

/// Most bytes the mirror thread parses per lock hold, so a capture or a new
/// subscriber never waits long for it.
const MIRROR_BATCH: usize = 16 * 1024;

/// How long a kill waits for the process group to exit after SIGHUP, and
/// then after SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(3);

/// Window titles a program sets settle this long before they show, so a
/// shell retitling per prompt or command does not flood `terminals`.
const TITLE_DEBOUNCE: Duration = Duration::from_millis(150);

/// What an exited terminal's log line and `terminal.exited` event carry of
/// its output: the last lines, capped in characters (as the TS daemon).
const EXIT_LINES: usize = 12;
const EXIT_CHARS: usize = 16_000;

/// Exited terminals kept for their output; older ones are forgotten.
pub const KEEP_EXITED: usize = 20;

/// Largest terminal accepted. The mirror allocates every cell (about 32
/// bytes each), so an unbounded size could exhaust the daemon's memory.
pub const MAX_COLS: u16 = 1000;
pub const MAX_ROWS: u16 = 500;

/// `bad_request` unless `cols` is 1..=[`MAX_COLS`] and `rows` 1..=[`MAX_ROWS`].
pub fn check_size(cols: u16, rows: u16) -> ApiResult<()> {
    if !(1..=MAX_COLS).contains(&cols) || !(1..=MAX_ROWS).contains(&rows) {
        return Err(ApiError::bad_request(format!(
            "cols must be 1 to {MAX_COLS} and rows 1 to {MAX_ROWS}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalsConfig {
    /// Quiet time after output before a terminal counts as waiting.
    pub idle_ms: u64,
    /// History rows kept per terminal.
    pub scrollback: usize,
    /// Install Paseo's hooks into Claude Code, Codex and OpenCode at
    /// startup, so they report their state ([`agent_hooks`]). Off: the hooks
    /// this daemon installed are removed.
    pub agent_hooks: bool,
    /// Output bytes queued per `terminal.output` subscriber before it is
    /// dropped with a resync.
    pub output_buffer: usize,
}

impl Default for TerminalsConfig {
    fn default() -> Self {
        Self {
            idle_ms: 5000,
            scrollback: 2000,
            output_buffer: 4 << 20,
            agent_hooks: false,
        }
    }
}

/// `terminal.resize` intent (docs/terminal-performance.md, size ownership).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResizeIntent {
    /// Focus or direct interaction: take ownership of the size and apply it.
    #[default]
    Claim,
    /// A layout change: applied only if the caller owns the size.
    Update,
}

/// What to run in a new terminal.
pub struct Spec {
    pub workspace_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    /// The title follows the program's window title (OSC 0/2) until a
    /// rename; false when the caller named the terminal.
    pub auto_title: bool,
    pub script: Option<String>,
    /// The program loads shell integration (OSC 633 marks): input waits for
    /// its first prompt.
    pub integrated: bool,
}

/// Reap the child and return its exit code, `128 + signal` when a signal
/// killed it, as shells report it, and the signal. portable-pty's own `wait`
/// reports every signal death as 1.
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

/// Input for the pty, acknowledged once written when `ack` is set.
struct WriteReq {
    data: Vec<u8>,
    ack: Option<oneshot::Sender<std::io::Result<()>>>,
}

/// Most query-answer bytes queued for the writer; more are dropped.
#[cfg(target_os = "linux")]
const REPLY_QUEUE: usize = 4096;

/// Query answers are dropped while the program has this many unread input
/// bytes: it is not reading them, and filling its input queue would leave no
/// room for the user's keys (Ctrl-C included).
#[cfg(target_os = "linux")]
const REPLY_BACKLOG: usize = 1024;

// On the BSDs (macOS included) a pty master's write blocks once about 1022
// input bytes are unread (`TTYHOG`), Ctrl-C included: a backlog under the
// limit plus a full queue of answers must stay well below it.
#[cfg(not(target_os = "linux"))]
const REPLY_QUEUE: usize = 256;
#[cfg(not(target_os = "linux"))]
const REPLY_BACKLOG: usize = 512;

/// Writes to the pty, made by one thread in order. Input goes before any
/// queued query answers. Answers are best effort: a program that floods
/// queries and never reads its input gets a bounded number, not a queue that
/// grows forever and holds the user's input behind it.
#[derive(Default)]
struct WriteQueue {
    state: Mutex<WriteState>,
    wake: Condvar,
}

#[derive(Default)]
struct WriteState {
    input: std::collections::VecDeque<WriteReq>,
    replies: Vec<u8>,
    /// The terminal is gone: the writer writes the input left, then ends.
    closed: bool,
}

enum WriteJob {
    Input(WriteReq),
    Replies(Vec<u8>),
}

impl WriteQueue {
    /// Queue input; false once the writer has stopped.
    fn input(&self, req: WriteReq) -> bool {
        let mut s = lock(&self.state);
        if s.closed {
            return false;
        }
        s.input.push_back(req);
        drop(s);
        self.wake.notify_one();
        true
    }

    /// Queue query answers (complete sequences), or drop them when the queue is full.
    fn reply(&self, data: &[u8]) {
        let mut s = lock(&self.state);
        if s.closed || s.replies.len() + data.len() > REPLY_QUEUE {
            return;
        }
        s.replies.extend_from_slice(data);
        drop(s);
        self.wake.notify_one();
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.wake.notify_one();
    }

    /// The next write, input first; `None` once closed with no input left.
    fn next(&self) -> Option<WriteJob> {
        let mut s = lock(&self.state);
        loop {
            if let Some(req) = s.input.pop_front() {
                return Some(WriteJob::Input(req));
            }
            if s.closed {
                return None;
            }
            if !s.replies.is_empty() {
                return Some(WriteJob::Replies(std::mem::take(&mut s.replies)));
            }
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The writer thread's loop.
    fn run(&self, mut writer: Box<dyn Write + Send>, tty: Option<PathBuf>) {
        while let Some(job) = self.next() {
            match job {
                WriteJob::Input(w) => {
                    let r = writer.write_all(&w.data).and_then(|_| writer.flush());
                    if let Some(ack) = w.ack {
                        let _ = ack.send(r);
                    }
                }
                WriteJob::Replies(data) => {
                    if tty
                        .as_deref()
                        .and_then(unread_input)
                        .is_some_and(|n| n >= REPLY_BACKLOG)
                    {
                        tracing::debug!("dropping {} bytes of query answers", data.len());
                        continue;
                    }
                    let _ = writer.write_all(&data).and_then(|_| writer.flush());
                }
            }
        }
    }
}

/// Input bytes waiting in the pty for the program to read. The master has
/// no way to ask, so this briefly opens the slave. In canonical mode only
/// complete lines count; there the line discipline never stops taking input.
fn unread_input(tty: &Path) -> Option<usize> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        tty,
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    rustix::io::ioctl_fionread(&fd)
        .ok()
        .and_then(|n| usize::try_from(n).ok())
}

/// Input that arrived before an integrated shell drew its first prompt.
/// Written straight away, the tty would echo it ahead of the prompt.
#[derive(Default)]
struct Held {
    data: Vec<u8>,
    /// The `A` mark was seen; the prompt text follows.
    prompt: bool,
    /// When the shell first printed text with no `A` before it.
    printed: Option<Instant>,
}

/// How long input waits for the first prompt before it is written anyway
/// (startup files that never reach a prompt, such as one that execs another shell).
const HOLD_LIMIT: Duration = Duration::from_secs(3);

/// How long input waits once the shell printed text but no `A` mark: the
/// integration probably did not load (a system `zshenv` that sets
/// `ZDOTDIR`, a startup file that execs another program).
const HOLD_AFTER_TEXT: Duration = Duration::from_millis(500);

pub struct Term {
    pub id: String,
    pub workspace_id: String,
    /// `PASEO_ACTIVITY_TOKEN`: what an agent hook in this terminal proves
    /// itself with. In memory only; it dies with the terminal.
    activity_token: String,
    info: Mutex<Terminal>,
    /// The vt100 mirror. Lock order: `screen`, then `output`.
    screen: Mutex<Screen>,
    /// Subscriber queues and the mirror's queue. A subscriber's snapshot is
    /// taken holding both locks with the mirror caught up, so it and its
    /// first live byte line up exactly.
    output: Mutex<Output>,
    /// Wakes the mirror thread: bytes queued, or `output.closed`.
    mirror_wake: Condvar,
    /// Writes go through one thread, in order; it ends when the Term drops.
    writes: Arc<WriteQueue>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// The pty slave path, to find processes still holding it.
    tty: Option<PathBuf>,
    /// The client that owns the size (last `claim`); `None` is a client that sent no id.
    size_owner: Mutex<Option<String>>,
    /// Write end of the reader's stop pipe, dropped on removal to stop the reader thread.
    stop_reader: Mutex<Option<FileDescriptor>>,
    pid: Option<u32>,
    /// Set as soon as `wait()` reaps the leader: its pid may be reused from then on.
    reaped: AtomicBool,
    /// Something still holds the pty slave (the reader has not seen EOF).
    pty_open: AtomicBool,
    /// What was left of the leader's session when it was reaped (macOS
    /// only, see [`procs::session`]).
    left_behind: Mutex<Vec<procs::Proc>>,
    activity: Mutex<Activity>,
    /// `Some` until an integrated shell draws its first prompt (see [`Held`]).
    held: Mutex<Option<Held>>,
    /// Orders an activity transition with its attention write (raise vs clear).
    attention: tokio::sync::Mutex<()>,
    /// Orders `terminals` upserts so a stale one never lands after a newer one.
    upsert: tokio::sync::Mutex<()>,
    exited: watch::Receiver<bool>,
    removed: CancellationToken,
    /// When the process was spawned, for the run duration logged at exit.
    started: Instant,
    /// `Some` while the title follows the program's (see [`Spec::auto_title`]).
    /// Lock order: `auto_title`, then `info`.
    auto_title: Mutex<Option<AutoTitle>>,
}

struct AutoTitle {
    /// The title to show when the program clears its own.
    base: String,
    /// The latest title the program set, and when it may show.
    pending: Option<(String, Instant)>,
}

impl Drop for Term {
    fn drop(&mut self) {
        self.writes.close();
    }
}

impl Term {
    pub fn info(&self) -> Terminal {
        lock(&self.info).clone()
    }

    fn signal(&self, sig: Signal) {
        // The child is a session leader (portable-pty calls setsid), so its
        // pid is the process group: this reaches `sh -c` and what it started.
        // Once the leader is reaped, its pid stays reserved only while the
        // session still holds the pty; after that it may name an unrelated group.
        if self.reaped.load(Ordering::SeqCst) && !self.pty_open.load(Ordering::SeqCst) {
            return;
        }
        if let Some(pid) = self.pid
            && let Err(e) = killpg(Pid::from_raw(pid as i32), sig)
        {
            tracing::debug!("killpg {pid} {sig}: {e}");
        }
    }

    /// A chunk from the pty: queue it for subscribers and the mirror. The
    /// reader thread does no parsing, so a busy program is never slowed by it.
    fn feed(self: &Arc<Self>, data: &[u8], rt: &tokio::runtime::Handle) {
        let now = Instant::now();
        let trailing = lock(&self.output).push(data, now);
        self.mirror_wake.notify_one();
        lock(&self.activity).on_output(now);
        if let Some(at) = trailing {
            let weak = Arc::downgrade(self);
            rt.spawn(async move {
                tokio::time::sleep_until(at.into()).await;
                if let Some(t) = weak.upgrade() {
                    lock(&t.output).trailing_flush(Instant::now());
                }
            });
        }
    }

    /// Parse up to `max` queued bytes into `screen`, whose lock the caller holds.
    fn parse_queued(&self, screen: &mut Screen, max: usize) -> Effects {
        let bytes = lock(&self.output).take_mirror(max);
        screen.process(&bytes)
    }

    /// Act on what the mirror parsed: answer queries and track shell
    /// integration marks. True when `activity` or `last_exit_code` changed.
    fn apply(&self, effects: Effects) -> bool {
        if !effects.reply.is_empty() {
            self.writes.reply(&effects.reply);
        }
        let now = Instant::now();
        let mut changed = false;
        let prompt = effects.marks.contains(&ShellMark::Prompt);
        for m in effects.marks {
            let mut i = lock(&self.info);
            let before = (i.activity, i.last_exit_code);
            // False while an agent hook owns the activity (see `activity`).
            let applies = lock(&self.activity).on_mark(m, now);
            match m {
                ShellMark::Prompt => i.activity = Some(TerminalActivity::Idle),
                ShellMark::Running if applies => i.activity = Some(TerminalActivity::Running),
                ShellMark::Running => {}
                ShellMark::Finished(code) => {
                    if applies {
                        i.activity = Some(TerminalActivity::Idle);
                    }
                    i.last_exit_code = code.or(i.last_exit_code);
                }
            }
            changed |= before != (i.activity, i.last_exit_code);
        }
        if effects.printed {
            lock(&self.activity).on_printed(now);
        }
        self.prompt_drawn(prompt, effects.printed);
        changed
    }

    /// Hold `data` if the shell has not drawn its first prompt yet; true if held.
    fn hold(&self, data: &[u8]) -> bool {
        match lock(&self.held).as_mut() {
            Some(h) => {
                h.data.extend_from_slice(data);
                true
            }
            None => false,
        }
    }

    /// Track the first prompt: `A`, then its text. Readline and zle switch
    /// the tty out of echo mode before drawing the prompt, so input written
    /// after the text is not echoed ahead of it.
    fn prompt_drawn(&self, mark: bool, printed: bool) {
        let mut held = lock(&self.held);
        let Some(h) = held.as_mut() else {
            return;
        };
        h.prompt |= mark;
        if h.prompt && printed {
            self.release(&mut held);
        } else if printed && h.printed.is_none() {
            h.printed = Some(Instant::now());
        }
    }

    /// Write held input once the shell is unlikely to draw a marked prompt:
    /// [`HOLD_AFTER_TEXT`] after it printed text with no `A`, or at [`HOLD_LIMIT`].
    /// True once nothing is held.
    fn release_stale(&self, now: Instant) -> bool {
        let mut held = lock(&self.held);
        let Some(h) = held.as_ref() else {
            return true;
        };
        let after_text = !h.prompt && h.printed.is_some_and(|t| now >= t + HOLD_AFTER_TEXT);
        if after_text || now >= self.started + HOLD_LIMIT {
            self.release(&mut held);
            return true;
        }
        false
    }

    /// Write held input and stop holding. Called under the `held` lock, so
    /// later input queues behind it.
    fn release(&self, held: &mut Option<Held>) {
        if let Some(h) = held.take()
            && !h.data.is_empty()
        {
            self.writes.input(WriteReq {
                data: h.data,
                ack: None,
            });
        }
    }

    /// The program set its window title: hold it for [`TITLE_DEBOUNCE`].
    /// True when no update was pending, so the caller must start
    /// [`Term::settle_title`].
    fn title_set(&self, title: String) -> bool {
        let mut auto = lock(&self.auto_title);
        let Some(a) = auto.as_mut() else {
            return false;
        };
        let arm = a.pending.is_none();
        a.pending = Some((title, Instant::now() + TITLE_DEBOUNCE));
        arm
    }

    /// Wait until the pending title has been quiet for [`TITLE_DEBOUNCE`],
    /// then show it.
    async fn settle_title(self: Arc<Self>, ctx: Ctx) {
        loop {
            let due = match lock(&self.auto_title)
                .as_ref()
                .and_then(|a| a.pending.as_ref())
            {
                Some((_, due)) => *due,
                None => return,
            };
            tokio::time::sleep_until(due.into()).await;
            let changed = {
                let mut auto = lock(&self.auto_title);
                let Some(a) = auto.as_mut() else {
                    return;
                };
                let Some((title, due)) = a.pending.take() else {
                    return;
                };
                if due > Instant::now() {
                    a.pending = Some((title, due));
                    continue;
                }
                let title = if title.is_empty() {
                    a.base.clone()
                } else {
                    title
                };
                let mut i = lock(&self.info);
                std::mem::replace(&mut i.title, title) != i.title
            };
            if changed && let Err(e) = upsert(&ctx, &self).await {
                tracing::warn!("terminal title delta: {e}");
            }
            return;
        }
    }

    /// Move `activity` from `from` to `to`; true if it was `from`.
    fn transition(&self, from: TerminalActivity, to: TerminalActivity) -> bool {
        let mut i = lock(&self.info);
        let hit = i.activity == Some(from);
        if hit {
            i.activity = Some(to);
        }
        hit
    }

    /// Processes tied to this terminal (see [`procs`]).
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
}

pub struct Manager {
    ctx: Ctx,
    pub cfg: TerminalsConfig,
    rt: tokio::runtime::Handle,
    terms: Mutex<HashMap<String, Arc<Term>>>,
    /// Last change seq when this daemon started. Terminals die with the daemon
    /// (D7), so a `terminals` resume from before it gets a fresh snapshot.
    boot_seq: u64,
    /// Serializes script starts so one (workspace, script) never runs twice.
    pub script_lock: tokio::sync::Mutex<()>,
    /// Where the shell integration scripts live; `None` if they could not be written.
    pub shell_dir: Option<PathBuf>,
    /// The `paseo` CLI's directory, put first on every terminal's `PATH`.
    cli_dir: Option<PathBuf>,
}

/// Constant-time equality, so a token's prefix cannot be found by timing.
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The directory of the running `paseo` binary (the daemon is the CLI);
/// `None` when this process is something else, such as a test.
fn cli_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if exe.file_stem() != Some(OsStr::new("paseo")) {
        return None;
    }
    exe.parent().map(Path::to_path_buf)
}

/// The CLI's file name in [`cli_dir`], for `PASEO_HOOK_CLI`.
const CLI_NAME: &str = if cfg!(windows) { "paseo.exe" } else { "paseo" };

/// `path` with `dir` first and nowhere else.
pub fn prepend_path(dir: &Path, path: Option<&OsStr>) -> OsString {
    let rest = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|p| p != dir && !p.as_os_str().is_empty());
    std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(rest))
        // A PATH entry holding the separator cannot be joined: keep it as is.
        .unwrap_or_else(|_| path.map(OsStr::to_os_string).unwrap_or_default())
}

impl Manager {
    pub fn new(ctx: Ctx, cfg: TerminalsConfig, shell_dir: Option<PathBuf>) -> Self {
        Self {
            boot_seq: ctx.changes.current_seq(),
            ctx,
            cfg,
            rt: tokio::runtime::Handle::current(),
            terms: Mutex::new(HashMap::new()),
            script_lock: tokio::sync::Mutex::new(()),
            shell_dir,
            cli_dir: cli_dir(),
        }
    }

    pub fn ctx(&self) -> &Ctx {
        &self.ctx
    }

    /// The `from` to resume the `terminals` topic with: none (snapshot) when
    /// it predates this daemon, whose terminals are all new.
    pub fn resume_from(&self, from: Option<u64>) -> Option<u64> {
        from.filter(|f| *f > self.boot_seq)
    }

    /// Look up a terminal the caller may touch.
    pub async fn get(&self, caller: &Caller, id: &str) -> ApiResult<Arc<Term>> {
        let t = lock(&self.terms)
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("no terminal {id}")))?;
        self.ctx.check_workspace(caller, &t.workspace_id).await?;
        Ok(t)
    }

    pub fn list(&self, filter: impl Fn(&Terminal) -> bool) -> Vec<Terminal> {
        let mut v: Vec<Terminal> = lock(&self.terms)
            .values()
            .map(|t| t.info())
            .filter(|t| filter(t))
            .collect();
        v.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    pub async fn spawn(self: &Arc<Self>, spec: Spec) -> ApiResult<Terminal> {
        if !spec.cwd.is_dir() {
            return Err(ApiError::bad_request(format!(
                "cwd {} is not a directory",
                spec.cwd.display()
            )));
        }
        let id = new_id("trm");
        let size = PtySize {
            rows: spec.rows,
            cols: spec.cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system().openpty(size).map_err(internal)?;
        let mut cmd = CommandBuilder::new(&spec.program);
        cmd.args(&spec.args);
        cmd.cwd(&spec.cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // As the TS daemon: CLIs that check it turn on the kitty keyboard
        // protocol, which the app's xterm and the mirror (`CSI ? u`) speak.
        cmd.env("TERM_PROGRAM", "kitty");
        cmd.env("PASEO_TERMINAL_ID", &id);
        cmd.env("PASEO_WORKSPACE_ID", &spec.workspace_id);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        // Agent hooks report here (see `agent_hooks`). Set after the
        // caller's env, and removed when this daemon has no URL to give, so
        // a terminal never reports to a daemon that does not own it (one
        // opened from another daemon's terminal inherits that one's values).
        let activity_token = paseo_core::ids::secret(32);
        cmd.env(agent_hooks::ENV_TERMINAL_ID, &id);
        cmd.env(agent_hooks::ENV_TOKEN, &activity_token);
        match self.ctx.loopback_url(agent_hooks::ACTIVITY_PATH) {
            Some(url) => cmd.env(agent_hooks::ENV_URL, url),
            None => cmd.env_remove(agent_hooks::ENV_URL),
        }
        match &self.cli_dir {
            Some(dir) => cmd.env(agent_hooks::ENV_HOOK_CLI, dir.join(CLI_NAME)),
            None => cmd.env_remove(agent_hooks::ENV_HOOK_CLI),
        }
        // After the caller's env, so `paseo` resolves to this daemon even
        // with a PATH of its own.
        if let Some(dir) = &self.cli_dir {
            let path = prepend_path(dir, cmd.get_env("PATH"));
            cmd.env("PATH", path);
        }
        let master_fd = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| internal("pty master has no descriptor"))?;
        let reader = reader::dup(master_fd).map_err(|e| ApiError::from_io(&e))?;
        let stop = Pipe::new().map_err(internal)?;
        let writer = pair.master.take_writer().map_err(internal)?;
        let tty = pair.master.tty_name();
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| ApiError::bad_request(format!("spawn {}: {e}", spec.program)))?;
        // Our copy of the slave must go, or reads never see EOF after the child exits.
        drop(pair.slave);
        let info = Terminal {
            id: id.clone(),
            workspace_id: spec.workspace_id.clone(),
            title: spec.title,
            cols: spec.cols,
            rows: spec.rows,
            running: true,
            exit_code: None,
            script: spec.script.clone(),
            created_at: now_ms(),
            activity: None,
            last_exit_code: None,
        };
        let (exit_tx, exit_rx) = watch::channel(false);
        let writes = Arc::new(WriteQueue::default());
        let term = Arc::new(Term {
            id: id.clone(),
            workspace_id: spec.workspace_id,
            activity_token,
            info: Mutex::new(info.clone()),
            screen: Mutex::new(Screen::new(spec.cols, spec.rows, self.cfg.scrollback)),
            output: Mutex::new(Output::new(self.cfg.output_buffer)),
            mirror_wake: Condvar::new(),
            writes: writes.clone(),
            master: Mutex::new(pair.master),
            tty,
            size_owner: Mutex::new(None),
            stop_reader: Mutex::new(Some(stop.write)),
            pid: child.process_id(),
            reaped: AtomicBool::new(false),
            pty_open: AtomicBool::new(true),
            left_behind: Mutex::new(vec![]),
            activity: Mutex::new(Activity::default()),
            held: Mutex::new(spec.integrated.then(Held::default)),
            attention: tokio::sync::Mutex::new(()),
            upsert: tokio::sync::Mutex::new(()),
            exited: exit_rx,
            removed: CancellationToken::new(),
            started: Instant::now(),
            auto_title: Mutex::new(spec.auto_title.then(|| AutoTitle {
                base: info.title.clone(),
                pending: None,
            })),
        });
        lock(&self.terms).insert(id.clone(), term.clone());
        tracing::info!(
            id = %id,
            workspace = %term.workspace_id,
            script = spec.script.as_deref().unwrap_or("-"),
            program = %spec.program,
            "terminal created"
        );

        if spec.integrated {
            let weak = Arc::downgrade(&term);
            self.rt.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(100));
                loop {
                    tick.tick().await;
                    match weak.upgrade() {
                        Some(t) if !t.release_stale(Instant::now()) => {}
                        _ => break,
                    }
                }
            });
        }
        // Nothing fallible from here on: the child runs, so it must be read and reaped.
        let writer_tty = term.tty.clone();
        std::thread::spawn(move || writes.run(writer, writer_tty));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        // The reader holds only a weak reference: a removed terminal is freed
        // even before its reader notices the stop pipe.
        let weak = Arc::downgrade(&term);
        let rt = self.rt.clone();
        let mirror_done = done_tx.clone();
        std::thread::spawn(move || read_loop(weak, reader, stop.read, rt, done_tx));
        let this = self.clone();
        let mirror_term = term.clone();
        std::thread::spawn(move || this.mirror_loop(mirror_term, mirror_done));
        let this = self.clone();
        let wait_term = term.clone();
        std::thread::spawn(move || {
            let status = wait_child(&mut *child);
            #[cfg(target_os = "macos")]
            if let Some(pid) = wait_term.pid {
                *lock(&wait_term.left_behind) = procs::session(pid as i32);
            }
            wait_term.reaped.store(true, Ordering::SeqCst);
            // Let the reader and the mirror drain what the child wrote before
            // it exited. A background job still holding the pty would keep it
            // open, so bound the wait.
            let _ = done_rx.recv_timeout(Duration::from_secs(1));
            let (code, signal) = match status {
                Ok(status) => status,
                Err(e) => {
                    tracing::warn!("wait for terminal {}: {e}", wait_term.id);
                    (-1, None)
                }
            };
            let rt = this.rt.clone();
            rt.spawn(async move {
                this.on_exit(&wait_term, code, signal).await;
                let _ = exit_tx.send(true);
            });
        });
        // The terminal exists even if announcing it fails; the exit upsert follows anyway.
        if let Err(e) = upsert(&self.ctx, &term).await {
            tracing::warn!("terminal create delta: {e}");
        }
        Ok(info)
    }

    async fn on_exit(&self, term: &Arc<Term>, code: i32, signal: Option<i32>) {
        {
            let mut i = lock(&term.info);
            i.running = false;
            i.exit_code = Some(code);
            i.activity = None;
        }
        let last_output = lock(&term.screen).last_lines(EXIT_LINES, EXIT_CHARS);
        let duration_ms = term.started.elapsed().as_millis() as u64;
        let (script, title) = {
            let i = lock(&term.info);
            (i.script.clone(), i.title.clone())
        };
        match run_kind(script.as_deref(), &title) {
            Some((kind, name)) => tracing::info!(
                terminal_id = %term.id,
                workspace_id = %term.workspace_id,
                kind,
                name,
                exit_code = code,
                signal,
                duration_ms,
                "{kind} exited"
            ),
            None => tracing::info!(
                terminal_id = %term.id,
                workspace_id = %term.workspace_id,
                exit_code = code,
                signal,
                duration_ms,
                "terminal exited"
            ),
        }
        if let Err(e) = upsert(&self.ctx, term).await {
            tracing::warn!("terminal exit delta: {e}");
        }
        {
            // Nothing is waiting on a terminal that has exited. Under the
            // attention lock, a raise in flight commits before we clear it.
            let _order = term.attention.lock().await;
            *lock(&term.activity) = Default::default();
            if let Err(e) = attention::clear(
                &self.ctx,
                None,
                Some(term.id.clone()),
                Some(AttentionKind::TerminalWaiting),
            )
            .await
            {
                tracing::warn!("terminal exit attention: {e}");
            }
        }
        self.ctx.events.emit(
            "terminal.exited",
            json!({
                "id": term.id,
                "workspace_id": term.workspace_id,
                "exit_code": code,
                "signal": signal,
                "last_output": last_output,
            }),
        );
        self.prune(term).await;
    }

    /// Forget the oldest exited terminals beyond [`KEEP_EXITED`], and older
    /// exited runs of the same script as `just_exited`.
    async fn prune(&self, just_exited: &Term) {
        let script = lock(&just_exited.info).script.clone();
        let mut exited: Vec<(Terminal, Arc<Term>)> = lock(&self.terms)
            .values()
            .map(|t| (t.info(), t.clone()))
            .filter(|(i, _)| !i.running)
            .collect();
        exited.sort_by(|(a, _), (b, _)| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let mut keep_script = true;
        for (n, (info, t)) in exited.into_iter().enumerate() {
            let same_script = script.is_some()
                && info.script == script
                && t.workspace_id == just_exited.workspace_id;
            let stale_run = same_script && !std::mem::replace(&mut keep_script, false);
            if (n >= KEEP_EXITED || stale_run)
                && let Err(e) = self.forget(&t).await
            {
                tracing::warn!("prune terminal {}: {e}", t.id);
            }
        }
    }

    pub async fn input(&self, term: Arc<Term>, data: String) -> ApiResult<()> {
        if !lock(&term.info).running {
            return Err(ApiError::conflict(format!(
                "terminal {} has exited",
                term.id
            )));
        }
        {
            // Under the attention lock, a raise in flight commits before we clear it.
            let _order = term.attention.lock().await;
            if lock(&term.activity).on_input() {
                attention::clear(
                    &self.ctx,
                    None,
                    Some(term.id.clone()),
                    Some(AttentionKind::TerminalWaiting),
                )
                .await?;
            }
        }
        if term.hold(data.as_bytes()) {
            return Ok(());
        }
        let interrupt = data == "\u{3}" || data == "\u{1b}";
        let (ack, done) = oneshot::channel();
        let queued = term.writes.input(WriteReq {
            data: data.into_bytes(),
            ack: Some(ack),
        });
        if !queued {
            return Err(ApiError::conflict(format!(
                "terminal {} has exited",
                term.id
            )));
        }
        done.await
            .map_err(internal)?
            .map_err(|e| ApiError::from_io(&e))?;
        // Interrupting an agent sends no hook (Claude's `Stop` does not run
        // on Ctrl-C or Esc): a lone interrupt to a hooked, running agent
        // means it is back at its prompt.
        let interrupted = interrupt
            && lock(&term.activity).hooked()
            && term.transition(TerminalActivity::Running, TerminalActivity::Idle);
        if interrupted || term.transition(TerminalActivity::NeedsInput, TerminalActivity::Running) {
            upsert(&self.ctx, &term).await?;
        }
        Ok(())
    }

    /// The running terminal `id` whose activity token is `token`; `None`
    /// for an unknown or exited terminal and a wrong token alike. The
    /// compare takes the same time for an unknown id.
    pub fn hook_target(&self, id: &str, token: &str) -> Option<Arc<Term>> {
        let term = lock(&self.terms).get(id).cloned();
        let expected = term.as_ref().map_or("", |t| t.activity_token.as_str());
        let ok = same_secret(expected, token) && !expected.is_empty();
        term.filter(|t| ok && lock(&t.info).running)
    }

    /// An agent hook's report (`POST /api/terminal-activity`). It sets the
    /// terminal's activity and owns it until the shell's next prompt (see
    /// `activity`). A turn that ends (running to idle) raises `finished`,
    /// a question raises `needs_input`, unless someone watches; a new turn
    /// clears what was raised.
    pub async fn report_hook(&self, term: &Arc<Term>, state: HookState) -> ApiResult<()> {
        let watched = self.ctx.is_watched(&term.id);
        let changed = {
            let _order = term.attention.lock().await;
            if !lock(&term.info).running {
                return Ok(());
            }
            let to = match state {
                HookState::Running => TerminalActivity::Running,
                HookState::Idle => TerminalActivity::Idle,
                HookState::NeedsInput => TerminalActivity::NeedsInput,
            };
            let from = lock(&term.info).activity.replace(to);
            lock(&term.activity).on_hook();
            let reason = match (state, from) {
                (HookState::Idle, Some(TerminalActivity::Running)) => {
                    Some(AttentionReason::Finished)
                }
                (HookState::NeedsInput, f) if f != Some(TerminalActivity::NeedsInput) => {
                    Some(AttentionReason::NeedsInput)
                }
                _ => None,
            };
            match reason {
                Some(reason) if !watched => {
                    let title = lock(&term.info).title.clone();
                    attention::raise_with_reason(
                        &self.ctx,
                        AttentionKind::TerminalWaiting,
                        &term.id,
                        &term.workspace_id,
                        &title,
                        Some(reason),
                    )
                    .await?;
                    lock(&term.activity).set_raised();
                }
                _ if state == HookState::Running && lock(&term.activity).seen() => {
                    attention::clear(
                        &self.ctx,
                        None,
                        Some(term.id.clone()),
                        Some(AttentionKind::TerminalWaiting),
                    )
                    .await?;
                }
                _ => {}
            }
            tracing::debug!(terminal_id = %term.id, ?state, ?reason, watched, "agent hook");
            from != Some(to)
        };
        if changed {
            upsert(&self.ctx, term).await?;
        }
        Ok(())
    }

    /// Resize, if the caller may: a `claim` takes the size (last active
    /// client wins), an `update` applies only from the owner. An ignored
    /// update returns the terminal unchanged.
    pub async fn resize(
        &self,
        term: Arc<Term>,
        cols: u16,
        rows: u16,
        intent: ResizeIntent,
        client: Option<String>,
    ) -> ApiResult<Terminal> {
        check_size(cols, rows)?;
        {
            let mut owner = lock(&term.size_owner);
            match intent {
                ResizeIntent::Claim => *owner = client,
                ResizeIntent::Update if *owner != client => return Ok(term.info()),
                ResizeIntent::Update => {}
            }
        }
        {
            let i = term.info();
            if (i.cols, i.rows) == (cols, rows) {
                return Ok(i);
            }
        }
        let effects = {
            // Parse what was written at the old size first, and resize the
            // mirror and the recorded size together so snapshots match their replay.
            let mut screen = lock(&term.screen);
            let effects = term.parse_queued(&mut screen, usize::MAX);
            lock(&term.master)
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(internal)?;
            screen.resize(cols, rows);
            let mut i = lock(&term.info);
            i.cols = cols;
            i.rows = rows;
            effects
        };
        self.apply(&term, effects);
        upsert(&self.ctx, &term).await
    }

    /// SIGHUP the process group (what closing a terminal window does), then
    /// SIGKILL if it is still around after a grace period. Then SIGKILL what
    /// it started that left the group (shell jobs, `setsid` daemons, holders
    /// of the pty): those miss the group's SIGHUP or ignore it.
    pub async fn kill(&self, term: &Arc<Term>) -> ApiResult<Terminal> {
        // Before the signals: once the leader dies its children are
        // reparented and no longer findable as descendants.
        tracing::info!(id = %term.id, workspace = %term.workspace_id, "terminal kill");
        let t = term.clone();
        let before = tokio::task::spawn_blocking(move || t.ties())
            .await
            .map_err(internal)?;
        let mut exited = term.exited.clone();
        if !*exited.borrow() {
            term.signal(Signal::SIGHUP);
            let wait = tokio::time::timeout(KILL_GRACE, exited.wait_for(|e| *e));
            if wait.await.is_err() {
                term.signal(Signal::SIGKILL);
                let _ = tokio::time::timeout(KILL_GRACE, exited.wait_for(|e| *e)).await;
            }
        }
        if term.pty_open.load(Ordering::SeqCst) {
            term.signal(Signal::SIGKILL);
        }
        let t = term.clone();
        tokio::task::spawn_blocking(move || {
            procs::kill(&before);
            procs::kill(&t.ties());
        })
        .await
        .map_err(internal)?;
        Ok(term.info())
    }

    /// Set the terminal's title (a tab rename) and publish it on [`TOPIC`].
    /// The title no longer follows the program's.
    pub async fn rename(&self, term: &Arc<Term>, title: String) -> ApiResult<Terminal> {
        {
            let mut auto = lock(&term.auto_title);
            *auto = None;
            lock(&term.info).title = title;
        }
        upsert(&self.ctx, term).await
    }

    /// Kill the terminal and everything it started, and forget it.
    pub async fn remove(&self, term: Arc<Term>) -> ApiResult<()> {
        tracing::info!(id = %term.id, workspace = %term.workspace_id, "terminal remove");
        self.kill(&term).await?;
        self.forget(&term).await
    }

    /// Kill and forget every terminal in a workspace (workspace archive).
    pub async fn kill_workspace(&self, workspace_id: &str) -> ApiResult<usize> {
        let terms: Vec<Arc<Term>> = lock(&self.terms)
            .values()
            .filter(|t| t.workspace_id == workspace_id)
            .cloned()
            .collect();
        let n = terms.len();
        let results = futures::future::join_all(terms.into_iter().map(|t| self.remove(t))).await;
        results.into_iter().collect::<ApiResult<Vec<()>>>()?;
        Ok(n)
    }

    /// Drop a terminal from the table: Remove delta, subscribers closed, attention cleared.
    async fn forget(&self, term: &Term) -> ApiResult<()> {
        if lock(&self.terms).remove(&term.id).is_none() {
            return Ok(());
        }
        {
            let _order = term.upsert.lock().await;
            term.removed.cancel();
            lock(&term.output).closed = true;
            term.mirror_wake.notify_all();
            lock(&term.stop_reader).take();
            self.ctx
                .changes
                .remove(TOPIC, &term.id)
                .await
                .map_err(internal)?;
        }
        attention::clear(&self.ctx, None, Some(term.id.clone()), None).await?;
        Ok(())
    }

    /// Binary subscription: snapshot `{cols, rows, replay}`, then raw output.
    /// Output from byte `from` when it is still kept (no snapshot, `seq` is
    /// `from`), else a snapshot replaying the screen and what follows it.
    pub async fn subscribe_output(
        &self,
        term: Arc<Term>,
        from: Option<u64>,
    ) -> ApiResult<Subscription> {
        let resumed = from.and_then(|from| {
            let q = lock(&term.output).resume(from, Instant::now())?;
            Some((from, q))
        });
        let (snapshot, offset, queue) = match resumed {
            Some((from, q)) => (None, from, q),
            None => {
                let (snap, offset, q) = self.output_snapshot(&term);
                (Some(snap), offset, q)
            }
        };
        {
            let _order = term.attention.lock().await;
            if lock(&term.activity).seen() {
                attention::clear(
                    &self.ctx,
                    None,
                    Some(term.id.clone()),
                    Some(AttentionKind::TerminalWaiting),
                )
                .await?;
            }
        }
        let events = output::stream(queue, term.removed.clone());
        Ok(Subscription {
            snapshot,
            seq: offset,
            binary: true,
            watch: Some(term.id.clone()),
            events,
        })
    }

    /// A new subscriber's queue and its snapshot: the mirror caught up, so
    /// the replay and the queue's first byte line up.
    fn output_snapshot(&self, term: &Arc<Term>) -> (serde_json::Value, u64, Arc<output::Queue>) {
        let (snapshot, offset, queue, effects) = {
            let mut screen = lock(&term.screen);
            let mut out = lock(&term.output);
            let bytes = out.take_mirror(usize::MAX);
            let effects = screen.process(&bytes);
            let queue = out.subscribe(Instant::now());
            let info = lock(&term.info);
            let snap = json!({ "cols": info.cols, "rows": info.rows, "replay": screen.replay() });
            (snap, out.offset, queue, effects)
        };
        self.apply(term, effects);
        (snapshot, offset, queue)
    }

    /// Read the mirror once it has parsed everything queued.
    pub fn capture<T>(
        &self,
        term: &Arc<Term>,
        read: impl FnOnce(&mut Screen) -> T,
    ) -> (T, Terminal) {
        let (out, effects) = {
            let mut screen = lock(&term.screen);
            let effects = term.parse_queued(&mut screen, usize::MAX);
            (read(&mut screen), effects)
        };
        self.apply(term, effects);
        (out, term.info())
    }

    /// Apply a mirror's effects; announce an activity change.
    fn apply(&self, term: &Arc<Term>, mut effects: Effects) {
        if let Some(title) = effects.title.take()
            && term.title_set(title)
        {
            self.rt.spawn(term.clone().settle_title(self.ctx.clone()));
        }
        if term.apply(effects) {
            let (ctx, t) = (self.ctx.clone(), term.clone());
            self.rt.spawn(async move {
                if let Err(e) = upsert(&ctx, &t).await {
                    tracing::warn!("terminal activity delta: {e}");
                }
            });
        }
    }

    /// The mirror's thread: parse queued output in batches until the
    /// terminal closes. `_done` tells the exit waiter it drained.
    fn mirror_loop(&self, term: Arc<Term>, _done: std::sync::mpsc::Sender<()>) {
        loop {
            {
                let mut out = lock(&term.output);
                while out.mirror_idle() && !out.closed {
                    out = term
                        .mirror_wake
                        .wait(out)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if out.mirror_idle() {
                    return;
                }
            }
            let effects = term.parse_queued(&mut lock(&term.screen), MIRROR_BATCH);
            self.apply(&term, effects);
        }
    }

    /// Raise `TerminalWaiting` for terminals that went quiet while nobody
    /// watched. A command the shell reports running that went quiet after
    /// input is guessed to need input.
    pub async fn tick(&self) {
        let idle = Duration::from_millis(self.cfg.idle_ms);
        let now = Instant::now();
        let terms: Vec<Arc<Term>> = lock(&self.terms).values().cloned().collect();
        for t in terms {
            let watched = self.ctx.is_watched(&t.id);
            let _order = t.attention.lock().await;
            let action = lock(&t.activity).tick(now, idle, watched);
            if action != Action::None
                && t.transition(TerminalActivity::Running, TerminalActivity::NeedsInput)
                && let Err(e) = upsert(&self.ctx, &t).await
            {
                tracing::warn!("terminal activity delta: {e}");
            }
            if let Action::Raise(reason) = action {
                let title = lock(&t.info).title.clone();
                if let Err(e) = attention::raise_with_reason(
                    &self.ctx,
                    AttentionKind::TerminalWaiting,
                    &t.id,
                    &t.workspace_id,
                    &title,
                    Some(reason),
                )
                .await
                {
                    tracing::warn!("terminal attention: {e}");
                }
            }
        }
    }

    pub fn find_script(&self, workspace_id: &str, name: &str) -> Option<Arc<Term>> {
        lock(&self.terms)
            .values()
            .find(|t| {
                let i = lock(&t.info);
                i.running && t.workspace_id == workspace_id && i.script.as_deref() == Some(name)
            })
            .cloned()
    }

    /// Daemon shutdown: hang up every terminal still alive.
    pub fn hangup_all(&self) {
        for t in lock(&self.terms).values() {
            t.signal(Signal::SIGHUP);
        }
    }
}

fn read_loop(
    term: Weak<Term>,
    src: filedescriptor::FileDescriptor,
    stop: FileDescriptor,
    rt: tokio::runtime::Handle,
    _done: std::sync::mpsc::Sender<()>,
) {
    reader::pump(src, stop, |chunk| {
        if let Some(t) = term.upgrade() {
            t.feed(chunk, &rt);
        }
    });
    if let Some(t) = term.upgrade() {
        t.pty_open.store(false, Ordering::SeqCst);
        // Deliver the tail before the exit is announced.
        let mut out = lock(&t.output);
        out.flush(Instant::now());
        out.closed = true;
        drop(out);
        t.mirror_wake.notify_all();
    }
}

/// Title the workspaces crate gives the terminal that runs `worktree.setup`.
const SETUP_TITLE: &str = "setup";

/// What a terminal runs, for logs: `("script", name)` for a project script,
/// `("setup", "setup")` for the worktree setup terminal, `None` for a plain
/// terminal. Setup is recognised by its title, the only mark it carries.
fn run_kind<'a>(script: Option<&'a str>, title: &'a str) -> Option<(&'static str, &'a str)> {
    match script {
        Some(name) => Some(("script", name)),
        None if title == SETUP_TITLE => Some(("setup", title)),
        None => None,
    }
}

/// Emit the terminal's current state on [`TOPIC`] unless it was removed.
/// Serialized per terminal and read under that lock, so the last upsert
/// always carries the latest state and none lands after the Remove.
async fn upsert(ctx: &Ctx, term: &Term) -> ApiResult<Terminal> {
    let _order = term.upsert.lock().await;
    let info = term.info();
    if term.removed.is_cancelled() {
        return Ok(info);
    }
    ctx.changes.upsert(TOPIC, &info).await.map_err(internal)?;
    Ok(info)
}

/// [`resolve_cwd`], refusing a directory outside the workspace (symlinks
/// resolved): what agents may ask for.
pub fn resolve_cwd_inside(workspace_path: &str, cwd: Option<&str>) -> ApiResult<PathBuf> {
    let root = std::fs::canonicalize(workspace_path)
        .map_err(|e| ApiError::not_found(format!("workspace directory: {e}")))?;
    let dir = resolve_cwd(workspace_path, cwd);
    let real = std::fs::canonicalize(&dir)
        .map_err(|e| ApiError::bad_request(format!("cwd {}: {e}", dir.display())))?;
    if !real.starts_with(&root) {
        return Err(ApiError::forbidden("cwd is outside the workspace"));
    }
    Ok(real)
}

/// Resolve `cwd` (absolute, or relative to the workspace).
pub fn resolve_cwd(workspace_path: &str, cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
        Some(c) => Path::new(workspace_path).join(c),
        None => PathBuf::from(workspace_path),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;

    use super::{prepend_path, run_kind, same_secret};

    #[test]
    fn secrets_compare_whole() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "ab"));
        assert!(!same_secret("", "x"));
    }

    #[test]
    fn cli_dir_goes_first_once() {
        let dir = Path::new("/opt/paseo/bin");
        let p = |s: &str| prepend_path(dir, Some(OsStr::new(s)));
        assert_eq!(
            p("/usr/bin:/opt/paseo/bin:/bin"),
            "/opt/paseo/bin:/usr/bin:/bin"
        );
        assert_eq!(p(""), "/opt/paseo/bin");
        assert_eq!(prepend_path(dir, None), "/opt/paseo/bin");
    }

    #[test]
    fn run_kind_names_scripts_and_setup() {
        assert_eq!(run_kind(Some("dev"), "dev"), Some(("script", "dev")));
        assert_eq!(run_kind(None, "setup"), Some(("setup", "setup")));
        assert_eq!(run_kind(None, "zsh"), None);
    }
}
