//! The daemon's terminal table (V6). The processes and their ptys live in a
//! `pty-holder` ([`crate::holder`]), so they outlive a daemon restart; the
//! daemon keeps the emulator, titles and activity, and the `terminals` table
//! ([`crate::store`]) so a restarted daemon can put them back.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use paseo_core::ids::{new_id, now_ms};
use paseo_core::protocol::types::{AttentionKind, AttentionReason, Terminal, TerminalActivity};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Subscription, attention, internal, lock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::activity::{Action, Activity};
use crate::agent_hooks::{self, HookState};
use crate::holder_client::{self, HolderClient, HolderSettings, HolderWriter, StreamEv};
use crate::holder_proto::{Size, TermEntry};
use crate::output::{self, Output};
use crate::screen::{Effects, Palette, Screen, ShellMark};
use crate::store;

pub const TOPIC: &str = "terminals";

/// Most bytes the mirror thread parses per lock hold, so a capture or a new
/// subscriber never waits long for it.
const MIRROR_BATCH: usize = 16 * 1024;

/// How long a kill waits for the exit to be processed once the holder
/// reports the process gone.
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
    /// How long the pty-holder stays up with only exited terminals once no
    /// daemon is connected, so a restarting daemon still gets their output.
    pub holder_linger_ms: u64,
}

impl Default for TerminalsConfig {
    fn default() -> Self {
        Self {
            idle_ms: 5000,
            scrollback: 2000,
            output_buffer: 4 << 20,
            agent_hooks: false,
            holder_linger_ms: crate::holder::LINGER.as_millis() as u64,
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
    /// The id a client chose; `None` picks one.
    pub(crate) id: Option<String>,
    pub(crate) palette: Option<(String, Palette)>,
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
    /// The account of whoever opened it ([`paseo_core::Caller::grant_account`]):
    /// revoking it, or taking its `workspace.write`, stops the terminal.
    pub account: Option<String>,
}

/// An id being created with, free again when dropped.
struct ReservedId {
    id: String,
    manager: Arc<Manager>,
}

impl Drop for ReservedId {
    fn drop(&mut self) {
        lock(&self.manager.creating).remove(&self.id);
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
    /// [`Spec::account`].
    account: Option<String>,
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
    /// The pty-holder that owns the process.
    holder: Arc<HolderClient>,
    /// The pty slave path, to see whether the program reads its input.
    tty: Option<PathBuf>,
    /// The client that owns the size (last `claim`); `None` is a client that sent no id.
    size_owner: tokio::sync::Mutex<Option<String>>,
    activity: Mutex<Activity>,
    /// `Some` until an integrated shell draws its first prompt (see [`Held`]).
    held: Mutex<Option<Held>>,
    /// Orders an activity transition with its attention write (raise vs clear).
    attention: tokio::sync::Mutex<()>,
    /// Orders `terminals` upserts so a stale one never lands after a newer one.
    upsert: tokio::sync::Mutex<()>,
    /// Set once the exit was handled ([`Manager::on_exit`]).
    exited: watch::Sender<bool>,
    removed: CancellationToken,
    /// When the process was spawned (or recovered), for the run duration logged at exit.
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

    /// A chunk from the pty: queue it for subscribers and the mirror. The
    /// reader thread does no parsing, so a busy program is never slowed by it.
    /// `offset` is where `data` starts in the holder's output.
    fn feed(self: &Arc<Self>, offset: u64, data: &[u8], rt: &tokio::runtime::Handle) {
        let now = Instant::now();
        let trailing = {
            let mut out = lock(&self.output);
            let data = match offset.checked_sub(out.offset) {
                // Already seen (a recovered terminal's replay overlaps).
                None => &data[((out.offset - offset) as usize).min(data.len())..],
                Some(0) => data,
                Some(_) => {
                    out.skip_to(offset);
                    data
                }
            };
            if data.is_empty() {
                return;
            }
            out.push(data, now)
        };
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
}

pub struct Manager {
    ctx: Ctx,
    pub cfg: TerminalsConfig,
    rt: tokio::runtime::Handle,
    terms: Mutex<HashMap<String, Arc<Term>>>,
    /// Ids of terminals being created ([`Manager::reserve_id`]).
    creating: Mutex<HashSet<String>>,
    /// Last change seq when this daemon started: a `terminals` resume from
    /// before it gets a fresh snapshot (the recovered terminals are re-announced).
    boot_seq: u64,
    /// Which holder new terminals go to, and how to start it.
    holder: HolderSettings,
    /// Every holder connected to: this version's, and older ones still
    /// holding terminals from before an upgrade.
    holders: Mutex<Vec<Arc<HolderClient>>>,
    /// Serializes starting this version's holder.
    starting: tokio::sync::Mutex<()>,
    /// Serializes script starts so one (workspace, script) never runs twice.
    pub script_lock: tokio::sync::Mutex<()>,
    /// Where the shell integration scripts live; `None` if they could not be written.
    pub shell_dir: Option<PathBuf>,
}

/// Constant-time equality, so a token's prefix cannot be found by timing.
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn set_cli_env(env: &mut BTreeMap<String, String>, launch: &holder_client::Launch) {
    let holder_client::Launch::Exe { running, installed } = launch else {
        return;
    };
    // Even terminals opened during the upgrade trial can outlive the staged bundle.
    let cli = installed.as_ref().unwrap_or(running);
    env.insert(
        agent_hooks::ENV_HOOK_CLI.into(),
        cli.to_string_lossy().into_owned(),
    );
    if let Some(dir) = cli.parent() {
        let current = env
            .get("PATH")
            .map(OsString::from)
            .or_else(|| std::env::var_os("PATH"));
        let path = prepend_path(dir, current.as_deref());
        env.insert("PATH".into(), path.to_string_lossy().into_owned());
    }
}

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

/// A connected pty-holder, for `paseo daemon status`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HolderStatus {
    pub version: String,
    pub pid: u32,
    pub socket: String,
    /// Terminals of this daemon it holds.
    pub terminals: usize,
}

impl Manager {
    pub fn new(
        ctx: Ctx,
        cfg: TerminalsConfig,
        shell_dir: Option<PathBuf>,
        holder: HolderSettings,
    ) -> Self {
        Self {
            boot_seq: ctx.changes.current_seq(),
            ctx,
            cfg,
            rt: tokio::runtime::Handle::current(),
            terms: Mutex::new(HashMap::new()),
            creating: Mutex::new(HashSet::new()),
            holder,
            holders: Mutex::new(Vec::new()),
            starting: tokio::sync::Mutex::new(()),
            script_lock: tokio::sync::Mutex::new(()),
            shell_dir,
        }
    }

    pub fn ctx(&self) -> &Ctx {
        &self.ctx
    }

    /// This version's holder, started if none answers.
    async fn current_holder(&self) -> ApiResult<Arc<HolderClient>> {
        let _one = self.starting.lock().await;
        if let Some(c) = lock(&self.holders)
            .iter()
            .find(|c| c.version == self.holder.version && !c.is_closed())
        {
            return Ok(c.clone());
        }
        let c = holder_client::ensure(&self.ctx.config.home, &self.holder)
            .await
            .map_err(|e| internal(format!("{e:#}")))?;
        let mut hs = lock(&self.holders);
        hs.retain(|h| !h.is_closed());
        hs.push(c.clone());
        Ok(c)
    }

    /// The holders this daemon is connected to.
    pub fn holders(&self) -> Vec<HolderStatus> {
        let terms: Vec<Arc<Term>> = lock(&self.terms).values().cloned().collect();
        lock(&self.holders)
            .iter()
            .filter(|h| !h.is_closed())
            .map(|h| HolderStatus {
                version: h.version.clone(),
                pid: h.pid,
                socket: h.socket.display().to_string(),
                terminals: terms.iter().filter(|t| Arc::ptr_eq(&t.holder, h)).count(),
            })
            .collect()
    }

    /// Daemon shutdown: drop the holder connections. The terminals keep
    /// running in their holders for the next daemon.
    pub fn detach(&self) {
        for h in lock(&self.holders).drain(..) {
            h.close();
        }
    }

    /// Daemon start: put back the terminals the holders kept from the last
    /// run, as the `terminals` table describes them. A holder terminal with
    /// no row is killed; a row whose terminal is gone is deleted.
    pub async fn recover(self: &Arc<Self>) -> anyhow::Result<usize> {
        let rows = store::load(&self.ctx).await?;
        let found = holder_client::discover(&self.ctx.config.home, &self.holder.version).await;
        let mut held: HashMap<String, (Arc<HolderClient>, TermEntry)> = HashMap::new();
        for c in &found {
            match c.list().await {
                Ok(list) => {
                    for e in list {
                        held.insert(e.id.clone(), (c.clone(), e));
                    }
                }
                Err(e) => tracing::warn!(socket = %c.socket.display(), "pty-holder list: {e}"),
            }
        }
        lock(&self.holders).extend(found.iter().cloned());
        let mut restores = vec![];
        for row in rows {
            match held.remove(&row.info.id) {
                Some((c, e)) => restores.push(self.restore(row, c, e)),
                None => {
                    tracing::info!(id = %row.info.id, holder = %row.holder, "terminal gone with its pty-holder; forgetting it");
                    store::delete(&self.ctx, row.info.id).await?;
                }
            }
        }
        let n = futures::future::join_all(restores)
            .await
            .into_iter()
            .filter(|ok| *ok)
            .count();
        for (id, (c, _)) in held {
            tracing::info!(id = %id, "pty-holder terminal with no record; killing it");
            if let Err(e) = c.forget(&id).await {
                tracing::warn!("pty-holder forget {id}: {e}");
            }
        }
        // An older holder left with nothing of ours exits once we let go.
        let terms: Vec<Arc<Term>> = lock(&self.terms).values().cloned().collect();
        lock(&self.holders).retain(|h| {
            let keep =
                h.version == self.holder.version || terms.iter().any(|t| Arc::ptr_eq(&t.holder, h));
            if !keep {
                h.close();
            }
            keep
        });
        Ok(n)
    }

    /// Rebuild one terminal from its row and its holder's ring. True if it is back.
    async fn restore(
        self: &Arc<Self>,
        row: store::Row,
        holder: Arc<HolderClient>,
        entry: TermEntry,
    ) -> bool {
        let id = row.info.id.clone();
        match self.restore_inner(row, holder.clone(), entry).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(id = %id, "recover terminal: {e:#}");
                let _ = holder.forget(&id).await;
                let _ = store::delete(&self.ctx, id).await;
                false
            }
        }
    }

    async fn restore_inner(
        self: &Arc<Self>,
        row: store::Row,
        holder: Arc<HolderClient>,
        entry: TermEntry,
    ) -> anyhow::Result<()> {
        let (start, mut rx) = holder.read(&entry.id, 0).await?;
        // The ring up to where it ended when asked: the replay.
        let mut replay = Vec::new();
        let mut pos = start.start;
        let mut pending = None;
        while pos < start.end {
            match rx.recv().await {
                Some(StreamEv::Data(off, data)) => {
                    if off != pos {
                        replay.clear();
                    }
                    replay.extend_from_slice(&data);
                    pos = off + data.len() as u64;
                }
                Some(ev) => {
                    pending = Some(ev);
                    break;
                }
                None => anyhow::bail!("pty-holder closed during replay"),
            }
        }
        let mut info = row.info;
        info.cols = entry.size.cols;
        info.rows = entry.size.rows;
        if !entry.running {
            info.running = false;
            info.exit_code = entry.exit_code.or(info.exit_code);
            info.activity = None;
        }
        // Parse the replay into a fresh mirror. Its effects already happened
        // in the last run: queries were answered, titles shown.
        let (cols, rows, scrollback) = (info.cols, info.rows, self.cfg.scrollback);
        let (screen, replay) = tokio::task::spawn_blocking(move || {
            let mut screen = Screen::new(cols, rows, scrollback);
            let _ = screen.process(&replay);
            (screen, replay)
        })
        .await?;
        let mut output = Output::new(self.cfg.output_buffer);
        output.restore(pos, &replay);
        let (exit_tx, _) = watch::channel(!info.running);
        let writes = Arc::new(WriteQueue::default());
        let tty = entry.tty.as_ref().map(PathBuf::from);
        // A row from before tokens were kept gets a fresh one: that
        // terminal's hooks are refused until it is recreated.
        let activity_token = row
            .activity_token
            .unwrap_or_else(|| paseo_core::ids::secret(32));
        let term = Arc::new(Term {
            id: info.id.clone(),
            workspace_id: info.workspace_id.clone(),
            activity_token,
            account: row.account,
            info: Mutex::new(info.clone()),
            screen: Mutex::new(screen),
            output: Mutex::new(output),
            mirror_wake: Condvar::new(),
            writes: writes.clone(),
            holder: holder.clone(),
            tty,
            size_owner: tokio::sync::Mutex::new(None),
            activity: Mutex::new(Activity::default()),
            held: Mutex::new(None),
            attention: tokio::sync::Mutex::new(()),
            upsert: tokio::sync::Mutex::new(()),
            exited: exit_tx,
            removed: CancellationToken::new(),
            started: Instant::now(),
            auto_title: Mutex::new(row.auto_title.map(|base| AutoTitle {
                base,
                pending: None,
            })),
        });
        lock(&self.terms).insert(term.id.clone(), term.clone());
        tracing::info!(
            id = %term.id,
            workspace = %term.workspace_id,
            holder = %holder.version,
            running = info.running,
            replay = pos - start.start,
            "terminal recovered"
        );
        self.run(&term, writes, rx, pending);
        if !info.running && holder.version != self.holder.version {
            // Its output is here now; let the old holder go.
            let _ = holder.forget(&term.id).await;
        }
        if let Err(e) = upsert(&self.ctx, &term).await {
            tracing::warn!("terminal recover delta: {e}");
        }
        Ok(())
    }

    /// Start a terminal's threads: the writer, the mirror, and the task
    /// taking the holder's output stream.
    fn run(
        self: &Arc<Self>,
        term: &Arc<Term>,
        writes: Arc<WriteQueue>,
        rx: mpsc::UnboundedReceiver<StreamEv>,
        first: Option<StreamEv>,
    ) {
        let writer = HolderWriter {
            client: term.holder.clone(),
            id: term.id.clone(),
            rt: self.rt.clone(),
        };
        let writer_tty = term.tty.clone();
        std::thread::spawn(move || writes.run(Box::new(writer), writer_tty));
        let this = self.clone();
        let mirror_term = term.clone();
        std::thread::spawn(move || this.mirror_loop(mirror_term));
        self.rt.spawn(
            self.clone()
                .pump(Arc::downgrade(term), term.removed.clone(), rx, first),
        );
    }

    /// Take the holder's events for one terminal until it is removed, the
    /// stream ends, or the daemon stops. Holds the terminal weakly, so a
    /// removed one is freed at once.
    async fn pump(
        self: Arc<Self>,
        term: Weak<Term>,
        removed: CancellationToken,
        mut rx: mpsc::UnboundedReceiver<StreamEv>,
        mut first: Option<StreamEv>,
    ) {
        let cancel = self.ctx.cancel.clone();
        loop {
            let ev = match first.take() {
                Some(ev) => Some(ev),
                None => tokio::select! {
                    _ = removed.cancelled() => return,
                    _ = cancel.cancelled() => return,
                    ev = rx.recv() => ev,
                },
            };
            let Some(t) = term.upgrade() else { return };
            match ev {
                Some(StreamEv::Data(offset, data)) => t.feed(offset, &data, &self.rt),
                Some(StreamEv::Exit(code, signal)) => {
                    // Deliver the tail before the exit is announced.
                    lock(&t.output).flush(Instant::now());
                    if !*t.exited.borrow() {
                        self.on_exit(&t, code, signal).await;
                        t.exited.send_replace(true);
                    }
                    if t.holder.version != self.holder.version {
                        // An older holder exits once its last terminal is gone.
                        let _ = t.holder.forget(&t.id).await;
                    }
                }
                Some(StreamEv::Eof) | None => {
                    {
                        let mut out = lock(&t.output);
                        out.flush(Instant::now());
                        out.closed = true;
                    }
                    t.mirror_wake.notify_all();
                    if !*t.exited.borrow() && !cancel.is_cancelled() && !removed.is_cancelled() {
                        tracing::warn!(id = %t.id, "pty-holder lost the terminal");
                        self.on_exit(&t, -1, None).await;
                        t.exited.send_replace(true);
                    }
                    return;
                }
            }
        }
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

    /// Take an id for a new terminal. A client's id may name a terminal that runs or is still
    /// being created; that is refused, since a second create would take it over.
    fn reserve_id(self: &Arc<Self>, chosen: Option<String>) -> ApiResult<ReservedId> {
        let id = chosen.unwrap_or_else(|| new_id("trm"));
        let mut creating = lock(&self.creating);
        if lock(&self.terms).contains_key(&id) || !creating.insert(id.clone()) {
            // The app compares this message (`create_terminal_response.error`).
            return Err(ApiError::conflict("terminal_id_in_use"));
        }
        Ok(ReservedId {
            id,
            manager: self.clone(),
        })
    }

    pub async fn spawn(self: &Arc<Self>, spec: Spec) -> ApiResult<Terminal> {
        if !spec.cwd.is_dir() {
            return Err(ApiError::bad_request(format!(
                "cwd {} is not a directory",
                spec.cwd.display()
            )));
        }
        // Held until this returns: by then the terminal is in `terms`, or its create failed.
        let reserved = self.reserve_id(spec.id)?;
        let id = reserved.id.clone();
        let holder = self.current_holder().await?;
        let mut env = BTreeMap::new();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".into(), "truecolor".into());
        // As the TS daemon: CLIs that check it turn on the kitty keyboard
        // protocol, which the app's xterm and the mirror (`CSI ? u`) speak.
        env.insert("TERM_PROGRAM".into(), "kitty".into());
        env.insert("PASEO_TERMINAL_ID".into(), id.clone());
        env.insert("PASEO_WORKSPACE_ID".into(), spec.workspace_id.clone());
        let mut screen = Screen::new(spec.cols, spec.rows, self.cfg.scrollback);
        if let Some((client, palette)) = spec.palette {
            env.insert("COLORFGBG".into(), palette.colorfgbg().into());
            screen.palette(client, true, palette);
        }
        env.extend(spec.env.clone());
        // Agent hooks report here (see `agent_hooks`). Set after the
        // caller's env. The holder starts without these variables (see
        // `holder_client::ensure`), so a terminal never reports to a daemon
        // that does not own it (one opened from another daemon's terminal
        // would inherit that one's values).
        let activity_token = paseo_core::ids::secret(32);
        env.insert(agent_hooks::ENV_TERMINAL_ID.into(), id.clone());
        env.insert(agent_hooks::ENV_TOKEN.into(), activity_token.clone());
        if let Some(url) = self.ctx.loopback_url(agent_hooks::ACTIVITY_PATH) {
            env.insert(agent_hooks::ENV_URL.into(), url);
        }
        set_cli_env(&mut env, &self.holder.launch);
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
        let auto_base = spec.auto_title.then(|| info.title.clone());
        // The row first: a holder terminal without one is killed at the next start.
        store::save(
            &self.ctx,
            info.clone(),
            holder.version.clone(),
            auto_base.clone(),
            activity_token.clone(),
            spec.account.clone(),
        )
        .await
        .map_err(internal)?;
        let size = Size {
            cols: spec.cols,
            rows: spec.rows,
        };
        let created = holder
            .create(&id, &spec.program, &spec.args, &spec.cwd, env, size)
            .await;
        let stream = match &created {
            Ok(_) => holder.read(&id, 0).await,
            Err(_) => Err(holder_client::HolderError::Closed),
        };
        let (tty, rx) = match (created, stream) {
            (Ok(c), Ok((_, rx))) => (c.tty.map(PathBuf::from), rx),
            (created, stream) => {
                let _ = store::delete(&self.ctx, id.clone()).await;
                let _ = holder.forget(&id).await;
                return Err(match created.err().or(stream.err()) {
                    Some(holder_client::HolderError::Op(e)) => ApiError::bad_request(e),
                    e => internal(e.map(|e| e.to_string()).unwrap_or_default()),
                });
            }
        };
        let (exit_tx, _) = watch::channel(false);
        let writes = Arc::new(WriteQueue::default());
        let term = Arc::new(Term {
            id: id.clone(),
            workspace_id: spec.workspace_id,
            activity_token,
            account: spec.account,
            info: Mutex::new(info.clone()),
            screen: Mutex::new(screen),
            output: Mutex::new(Output::new(self.cfg.output_buffer)),
            mirror_wake: Condvar::new(),
            writes: writes.clone(),
            holder,
            tty,
            size_owner: tokio::sync::Mutex::new(None),
            activity: Mutex::new(Activity::default()),
            held: Mutex::new(spec.integrated.then(Held::default)),
            attention: tokio::sync::Mutex::new(()),
            upsert: tokio::sync::Mutex::new(()),
            exited: exit_tx,
            removed: CancellationToken::new(),
            started: Instant::now(),
            auto_title: Mutex::new(auto_base.map(|base| AutoTitle {
                base,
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
        self.run(&term, writes, rx, None);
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
        let (last_output, effects) = {
            let mut screen = lock(&term.screen);
            let effects = term.parse_queued(&mut screen, usize::MAX);
            (screen.last_lines(EXIT_LINES, EXIT_CHARS), effects)
        };
        self.apply(term, effects);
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

    pub(crate) fn palette(
        &self,
        term: Arc<Term>,
        client: String,
        intent: ResizeIntent,
        palette: Palette,
    ) -> ApiResult<()> {
        if client.is_empty() {
            return Err(ApiError::bad_request("a palette requires a client"));
        }
        if let Some(report) =
            lock(&term.screen).palette(client, intent == ResizeIntent::Claim, palette)
        {
            term.writes.reply(report.as_bytes());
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
        // Connections order their own messages. Serialize the holder write and
        // mirror update too so another client's claim cannot overtake either.
        let mut owner = term.size_owner.lock().await;
        match intent {
            ResizeIntent::Claim => *owner = client,
            ResizeIntent::Update if client.is_none() || *owner != client => {
                return Ok(term.info());
            }
            ResizeIntent::Update => {}
        }
        {
            let i = term.info();
            if (i.cols, i.rows) == (cols, rows) {
                return Ok(i);
            }
        }
        // Parse what was written at the old size first, and resize the
        // mirror and the recorded size together so snapshots match their
        // replay. Output the program writes between the holder's resize and
        // the mirror's is parsed at the old size.
        let before = term.parse_queued(&mut lock(&term.screen), usize::MAX);
        self.apply(&term, before);
        term.holder
            .resize(&term.id, Size { cols, rows })
            .await
            .map_err(|e| internal(e.to_string()))?;
        let effects = {
            let mut screen = lock(&term.screen);
            let effects = term.parse_queued(&mut screen, usize::MAX);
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
    /// of the pty): those miss the group's SIGHUP or ignore it. The holder
    /// does it; this returns once the exit was handled.
    pub async fn kill(&self, term: &Arc<Term>) -> ApiResult<Terminal> {
        tracing::info!(id = %term.id, workspace = %term.workspace_id, "terminal kill");
        let mut exited = term.exited.subscribe();
        if let Err(e) = term.holder.kill(&term.id).await
            && !*exited.borrow()
        {
            tracing::warn!(id = %term.id, "pty-holder kill: {e}");
        }
        let _ = tokio::time::timeout(KILL_GRACE, exited.wait_for(|e| *e)).await;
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
        if self.kill(&term).await?.running {
            // Keep the terminal addressable so a failed close can be retried.
            return Err(ApiError::unavailable("terminal did not exit"));
        }
        self.forget(&term).await
    }

    /// `account_id` was revoked or narrowed: unless it still holds
    /// `workspace.write`, stop the running terminals it opened. They stay in
    /// the list, exited, as after `terminal.kill`. Returns how many.
    pub async fn account_changed(&self, change: &paseo_core::auth::AccountChange) -> usize {
        if change.holds(paseo_core::Permission::WorkspaceWrite) {
            return 0;
        }
        let terms: Vec<Arc<Term>> = lock(&self.terms)
            .values()
            .filter(|t| t.account.as_deref() == Some(change.account_id.as_str()))
            .filter(|t| t.info().running)
            .cloned()
            .collect();
        let n = terms.len();
        futures::future::join_all(terms.iter().map(|t| {
            tracing::info!(id = %t.id, account = %change.account_id, "account may no longer run terminals; stopping it");
            self.kill(t)
        }))
        .await;
        n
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
        {
            let _order = term.upsert.lock().await;
            if term.removed.is_cancelled() {
                return Ok(());
            }
            // Leave the exited row addressable on a storage failure. A retry
            // must delete it before the directory can acknowledge removal.
            store::delete(&self.ctx, term.id.clone())
                .await
                .map_err(internal)?;
            lock(&self.terms).remove(&term.id);
            term.removed.cancel();
            lock(&term.output).closed = true;
            term.mirror_wake.notify_all();
            self.ctx
                .changes
                .remove(TOPIC, &term.id)
                .await
                .map_err(internal)?;
        }
        if let Err(e) = term.holder.forget(&term.id).await {
            tracing::debug!(id = %term.id, "pty-holder forget: {e}");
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
            let snap = serde_json::to_value(OutputSnapshot {
                cols: info.cols,
                rows: info.rows,
                replay: screen.replay(),
            })
            .unwrap_or_default();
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
    /// terminal closes.
    fn mirror_loop(&self, term: Arc<Term>) {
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

/// The `terminal.output` snapshot. Output that follows arrives as bytes on
/// the subscription's binary channel (no JSON deltas).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OutputSnapshot {
    pub cols: u16,
    pub rows: u16,
    /// Escape sequences that redraw the screen and its scrollback.
    pub replay: String,
}

/// Emit the terminal's current state on [`TOPIC`] unless it was removed.
/// Serialized per terminal and read under that lock, so the last upsert
/// always carries the latest state and none lands after the Remove.
/// The row in the `terminals` table follows, so a restarted daemon has it.
async fn upsert(ctx: &Ctx, term: &Term) -> ApiResult<Terminal> {
    let _order = term.upsert.lock().await;
    let info = term.info();
    if term.removed.is_cancelled() {
        return Ok(info);
    }
    let base = lock(&term.auto_title).as_ref().map(|a| a.base.clone());
    let saved = store::save(
        ctx,
        info.clone(),
        term.holder.version.clone(),
        base,
        term.activity_token.clone(),
        term.account.clone(),
    );
    if let Err(e) = saved.await {
        tracing::warn!(id = %term.id, "save terminal: {e:#}");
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
    fn terminal_cli_survives_removing_the_staged_bundle() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let stage = root.path().join("stage");
        let bin = root.path().join("Paseo RS.app/Contents/Resources/bin");
        let installed = bin.join("paseo");
        let running = stage.join("paseo");
        std::fs::create_dir(&stage)?;
        std::fs::write(&running, b"candidate")?;
        let launch = super::holder_client::Launch::Exe {
            running: running.clone(),
            installed: Some(installed.clone()),
        };
        let terminal_env = || {
            let mut env = std::collections::BTreeMap::from([("PATH".into(), "/usr/bin".into())]);
            super::set_cli_env(&mut env, &launch);
            env
        };
        let during_trial = terminal_env();
        std::fs::create_dir_all(&bin)?;
        std::fs::rename(&running, &installed)?;
        std::fs::remove_dir(stage)?;
        for env in [during_trial, terminal_env()] {
            assert_eq!(Path::new(&env["PASEO_HOOK_CLI"]), installed);
            assert_eq!(
                std::env::split_paths(&env["PATH"]).next(),
                Some(bin.clone())
            );
        }
        Ok(())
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
