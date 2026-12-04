//! Git through the `git` CLI (spec §3: behavior must match the CLI, hooks and
//! credential helpers included), plus the porcelain parsers.

use std::path::Path;
use std::process::Output;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paseo_core::{ApiError, ApiResult, internal, lock};
use paseo_protocol::code;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};

/// Which pool of git processes a command waits in. Each lane has its own
/// slots, so a flood in one (watcher refreshes on a big repo, slow remotes)
/// never delays another (the diff the user just opened).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// User-facing reads for a workspace on screen: `git.status`, `git.diff`.
    High,
    /// Everything else local: mutations, branches, worktrees.
    Normal,
    /// Watcher refreshes and other housekeeping nobody waits on.
    Background,
    /// Commands that talk to a remote (clone, push, pull, fetch): minutes long,
    /// mostly idle on the network.
    Network,
}

/// Concurrent git processes per lane, indexed by `Lane as usize`. Local
/// lanes add up to 10, close to Paseo's cap of 8; a burst of watcher events
/// or app refreshes must not fork-bomb the host.
pub(crate) const LANE_SLOTS: [usize; 4] = [4, 4, 2, 4];

static LANES: [Semaphore; 4] = [
    Semaphore::const_new(LANE_SLOTS[0]),
    Semaphore::const_new(LANE_SLOTS[1]),
    Semaphore::const_new(LANE_SLOTS[2]),
    Semaphore::const_new(LANE_SLOTS[3]),
];

impl Lane {
    /// A lane slot, then a spawn token: hold it while the git process runs.
    pub async fn permit(self) -> ApiResult<SemaphorePermit<'static>> {
        let slot = LANES[self as usize].acquire().await.map_err(internal)?;
        let wait = SPAWNS.reserve(Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        Ok(slot)
    }
}

/// Git process spawns per second across all lanes. Short commands free their
/// lane slot in milliseconds, so the lanes alone don't bound the spawn rate.
const SPAWNS_PER_SEC: f64 = 64.0;

static SPAWNS: LazyLock<SpawnBucket> =
    LazyLock::new(|| SpawnBucket::new(SPAWNS_PER_SEC, SPAWNS_PER_SEC));

/// A token bucket: `burst` spawns at once, refilled at `rate` per second.
/// Callers reserve a token and sleep for the returned delay, so waiters are
/// spaced out in arrival order.
struct SpawnBucket {
    rate: f64,
    burst: f64,
    /// (tokens, last refill); tokens go negative while callers are queued.
    state: Mutex<(f64, Instant)>,
}

impl SpawnBucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            state: Mutex::new((burst, Instant::now())),
        }
    }

    /// Take one token at `now`; returns how long to wait before spawning.
    fn reserve(&self, now: Instant) -> Duration {
        let mut s = lock(&self.state);
        let (tokens, last) = *s;
        let refill = now.saturating_duration_since(last).as_secs_f64() * self.rate;
        let tokens = (tokens + refill).min(self.burst) - 1.0;
        *s = (tokens, now.max(last));
        if tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-tokens / self.rate)
        }
    }
}

const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Network operations (clone, push, pull, fetch) get longer.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Git<'a> {
    cwd: &'a Path,
    timeout: Duration,
    ok_codes: &'a [i32],
    lane: Lane,
    /// Extra environment, e.g. `GIT_INDEX_FILE` for a temporary index.
    env: Vec<(&'static str, std::ffi::OsString)>,
}

pub fn git(cwd: &Path) -> Git<'_> {
    Git {
        cwd,
        timeout: LOCAL_TIMEOUT,
        ok_codes: &[0],
        lane: Lane::Normal,
        env: Vec::new(),
    }
}

impl<'a> Git<'a> {
    /// A command that talks to a remote: longer timeout, the network lane.
    pub fn network(mut self) -> Self {
        self.timeout = NETWORK_TIMEOUT;
        self.lane = Lane::Network;
        self
    }

    pub fn lane(mut self, lane: Lane) -> Self {
        self.lane = lane;
        self
    }

    pub fn env(mut self, key: &'static str, value: impl Into<std::ffi::OsString>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    pub fn ok_codes(mut self, codes: &'a [i32]) -> Self {
        self.ok_codes = codes;
        self
    }

    pub async fn output<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<Output> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let _slot = self.lane.permit().await?;
        let mut cmd = command(self.cwd, &args);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.kill_on_drop(true);
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| git_error(&args, None, "timed out"))?
            .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?;
        let status = out.status.code();
        if status.is_some_and(|c| self.ok_codes.contains(&c)) {
            Ok(out)
        } else {
            Err(git_error(
                &args,
                status,
                String::from_utf8_lossy(&out.stderr).trim(),
            ))
        }
    }

    pub async fn run<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<String> {
        let out = self.output(args).await?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Run git and hand its stdout to `sink` as it arrives, never holding it
    /// all. `sink` returns false once it has enough: git is killed and the
    /// exit status ignored.
    pub async fn stream<S: AsRef<str>>(
        &self,
        args: &[S],
        mut sink: impl FnMut(&[u8]) -> bool,
    ) -> ApiResult<()> {
        use tokio::io::AsyncReadExt;
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let _slot = self.lane.permit().await?;
        let mut cmd = command(self.cwd, &args);
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(internal("git pipes missing"));
        };
        let run = async {
            let mut err = vec![];
            let read_err = async {
                // Only the start of stderr goes into the error; the rest is
                // drained so git never dies of SIGPIPE mid-command.
                let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut err).await;
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            };
            let read_out = async {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match stdout.read(&mut buf).await {
                        Ok(0) => return Ok(true),
                        Ok(n) => {
                            if !sink(&buf[..n]) {
                                // Stop git now: it would otherwise block on
                                // the full stdout pipe and keep stderr open.
                                drop(stdout);
                                let _ = child.start_kill();
                                return Ok(false);
                            }
                        }
                        Err(e) => {
                            let _ = child.start_kill();
                            return Err(ApiError::from_io(&e));
                        }
                    }
                }
            };
            let (complete, ()) = tokio::join!(read_out, read_err);
            if !complete? {
                let _ = child.wait().await;
                return Ok(());
            }
            let status = child
                .wait()
                .await
                .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?
                .code();
            if status.is_some_and(|c| self.ok_codes.contains(&c)) {
                Ok(())
            } else {
                Err(git_error(
                    &args,
                    status,
                    String::from_utf8_lossy(&err).trim(),
                ))
            }
        };
        tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| git_error(&args, None, "timed out"))?
    }
}

/// A `git` command with the daemon's environment; stdin closed.
pub fn command(cwd: &Path, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        // Never block on a credential prompt; there is no terminal.
        .env("GIT_TERMINAL_PROMPT", "0")
        // Status and diff would otherwise refresh the index, which the
        // status watcher sees as a change and recomputes forever.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null());
    cmd
}

pub fn git_error(args: &[&str], exit: Option<i32>, stderr: &str) -> ApiError {
    let sub = args.first().copied().unwrap_or("git");
    // Clone and remote URLs may carry `user:token@`; errors get logged and forwarded.
    let args: Vec<String> = args.iter().map(|a| redact(a)).collect();
    let stderr = redact(stderr);
    let stderr = stderr.as_str();
    let msg = if stderr.is_empty() {
        format!("git {sub} failed")
    } else {
        format!("git {sub}: {stderr}")
    };
    ApiError::new(code::CONFLICT, msg)
        .with_data(json!({ "args": args, "exit": exit, "stderr": stderr }))
}

/// Replace the userinfo of every `scheme://user[:pass]@host` in `s` with `***`.
pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // The URL runs to whitespace, a quote or an angle bracket.
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .unwrap_or(tail.len());
        match userinfo_end(&tail[..end]) {
            Some(at) => {
                out.push_str("***");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// Where the userinfo of `url` (the part after `scheme://`) ends: the last
/// `@` that starts the host. A pasted password can hold `/`, `?` or `#`
/// unencoded, so an `@` after one of those still counts when what follows
/// looks like a host (`github.com`, `host:22`, `[::1]`, `localhost`); an `@`
/// in a plain path (`/@types/node`) does not. Ambiguous cases mask too much,
/// never too little.
fn userinfo_end(url: &str) -> Option<usize> {
    let delims = ['/', '?', '#'];
    let first = url.find(delims).unwrap_or(url.len());
    url.rmatch_indices('@').map(|(i, _)| i).find(|&i| {
        let after = &url[i + 1..];
        i < first || looks_like_host(&after[..after.find(delims).unwrap_or(after.len())])
    })
}

fn looks_like_host(h: &str) -> bool {
    let named = h.contains('.')
        || h.contains(':')
        || h.starts_with('[')
        || h.eq_ignore_ascii_case("localhost");
    named
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '[' | ']'))
}

/// True when `dir` is inside a git work tree.
pub async fn is_repo(dir: &Path) -> bool {
    git(dir)
        .run(&["rev-parse", "--is-inside-work-tree"])
        .await
        .is_ok_and(|s| s.trim() == "true")
}

/// Current branch, `None` when detached or not a repo.
pub async fn current_branch(dir: &Path) -> Option<String> {
    let s = git(dir)
        .ok_codes(&[0, 1])
        .run(&["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

pub async fn branch_exists(dir: &Path, branch: &str) -> bool {
    git(dir)
        .run(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .await
        .is_ok()
}

/// The remote-tracking ref (`origin/foo`) for a branch that exists on a
/// remote. `origin` wins over other remotes; otherwise the first remote that
/// has it, in `git remote` order.
pub async fn remote_branch(dir: &Path, branch: &str) -> Option<String> {
    let remotes = git(dir).run(&["remote"]).await.ok()?;
    let mut remotes: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    remotes.sort_by_key(|r| *r != "origin");
    for r in remotes {
        let ok = git(dir)
            .run(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/remotes/{r}/{branch}"),
            ])
            .await
            .is_ok();
        if ok {
            return Some(format!("{r}/{branch}"));
        }
    }
    None
}

// ---------------------------------------------------------------- status

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct GitStatus {
    /// `None` when HEAD is detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    /// `upstream` is configured but its branch is gone (deleted on the
    /// remote and pruned); `ahead`/`behind` are then 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upstream_gone: bool,
    pub ahead: u32,
    pub behind: u32,
    /// How HEAD compares with the workspace's base branch; omitted without a
    /// base or when the base no longer resolves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseCompare>,
    /// At most [`MAX_STATUS_FILES`], in git's order.
    pub files: Vec<StatusFile>,
    /// More files changed than `files` holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BaseCompare {
    pub r#ref: String,
    /// Commits on HEAD that the base lacks.
    pub ahead: u32,
    /// Commits on the base that HEAD lacks.
    pub behind: u32,
}

/// Files reported by `git.status`. An unignored `node_modules` or build
/// output can list hundreds of thousands; nobody reads past a few thousand,
/// and every status goes over the wire on each watcher refresh.
pub const MAX_STATUS_FILES: usize = 5000;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct StatusFile {
    pub path: String,
    /// Source path of a rename or copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Index (staged) state: git's XY letter, `.` = unchanged, `?` = untracked.
    pub index: String,
    /// Worktree state, same letters.
    pub worktree: String,
}

/// `base` is the workspace's base branch, compared with HEAD.
pub async fn status(dir: &Path, base: Option<&str>, lane: Lane) -> ApiResult<GitStatus> {
    let out = git(dir)
        .lane(lane)
        .output(&[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
        ])
        .await?;
    let mut st = parse_status_v2(&String::from_utf8_lossy(&out.stdout), MAX_STATUS_FILES);
    if let Some(b) = base {
        // A deleted or renamed base leaves the comparison out, not the status.
        st.base = ahead_behind(dir, b, lane)
            .await
            .ok()
            .flatten()
            .map(|ab| BaseCompare {
                r#ref: b.to_string(),
                ahead: ab.ahead,
                behind: ab.behind,
            });
    }
    Ok(st)
}

/// Parse `git status --porcelain=v2 --branch -z`, keeping at most `max` files.
pub fn parse_status_v2(out: &str, max: usize) -> GitStatus {
    let mut st = GitStatus::default();
    // git omits `branch.ab` when the upstream ref no longer exists.
    let mut has_ab = false;
    let mut records = out.split('\0');
    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix("# ") {
            let (key, val) = h.split_once(' ').unwrap_or((h, ""));
            match key {
                "branch.head" if val != "(detached)" => st.branch = Some(val.to_string()),
                "branch.upstream" => st.upstream = Some(val.to_string()),
                "branch.ab" => {
                    has_ab = true;
                    for part in val.split(' ') {
                        if let Some(n) = part.strip_prefix('+') {
                            st.ahead = n.parse().unwrap_or(0);
                        } else if let Some(n) = part.strip_prefix('-') {
                            st.behind = n.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let kind = rec.as_bytes()[0];
        let (xy, path, old_path) = match kind {
            // 1 XY sub mH mI mW hH hI path
            b'1' => match rec.splitn(9, ' ').collect::<Vec<_>>()[..] {
                [_, xy, _, _, _, _, _, _, path] => (xy, path, None),
                _ => continue,
            },
            // 2 XY sub mH mI mW hH hI Xscore path, then the original path as its own record
            b'2' => match rec.splitn(10, ' ').collect::<Vec<_>>()[..] {
                [_, xy, _, _, _, _, _, _, _, path] => {
                    (xy, path, records.next().map(str::to_string))
                }
                _ => continue,
            },
            // u XY sub m1 m2 m3 mW h1 h2 h3 path
            b'u' => match rec.splitn(11, ' ').collect::<Vec<_>>()[..] {
                [_, xy, _, _, _, _, _, _, _, _, path] => (xy, path, None),
                _ => continue,
            },
            b'?' => ("??", &rec[2.min(rec.len())..], None),
            _ => continue,
        };
        if st.files.len() >= max {
            st.truncated = true;
            continue;
        }
        let mut chars = xy.chars();
        st.files.push(StatusFile {
            path: path.to_string(),
            old_path,
            index: chars.next().unwrap_or('.').to_string(),
            worktree: chars.next().unwrap_or('.').to_string(),
        });
    }
    st.upstream_gone = st.upstream.is_some() && !has_ab;
    st
}

// ---------------------------------------------------------------- diff

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct DiffFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// `added`, `deleted`, `renamed`, `modified` or `untracked`.
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
    pub patch: String,
    /// The patch was left out: the file is too big, or past the untracked-file cap.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// Patches above this are left out (`truncated`); matches the `file.read` cap.
pub const MAX_PATCH_BYTES: usize = 5 * 1024 * 1024;
/// Files one diff lists; the rest are dropped.
pub const MAX_DIFF_FILES: usize = 1000;
/// Patch text one diff holds across its files; past it, files are `truncated`.
pub const MAX_DIFF_PATCH_BYTES: usize = 32 * 1024 * 1024;
/// What a left-out patch keeps: enough for its extended headers.
const PATCH_HEAD_BYTES: usize = 4096;
/// Untracked files listed in a working-tree diff; the rest are dropped.
pub const MAX_UNTRACKED_FILES: usize = 1000;
/// Untracked files that get a patch; the rest are listed `truncated`.
pub const MAX_UNTRACKED_PATCHES: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct NumStat {
    pub path: String,
    pub old_path: Option<String>,
    /// `None` for binary files (`-`).
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
}

/// Parse `git diff --numstat -z`: `add\tdel\tpath\0`, or for renames `add\tdel\t\0old\0new\0`.
pub fn parse_numstat_z(out: &str) -> Vec<NumStat> {
    let mut res = vec![];
    let mut recs = out.split('\0');
    while let Some(rec) = recs.next() {
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (path, old_path) = if path.is_empty() {
            let old = recs.next().unwrap_or_default().to_string();
            (recs.next().unwrap_or_default().to_string(), Some(old))
        } else {
            (path.to_string(), None)
        };
        res.push(NumStat {
            path,
            old_path,
            additions: a.parse().ok(),
            deletions: d.parse().ok(),
        });
    }
    res
}

/// One file's patch from [`PatchSplitter`].
#[derive(Debug, Default)]
pub struct PatchChunk {
    buf: Vec<u8>,
    /// Over a cap: `buf` holds only the start, for [`patch_status`].
    pub dropped: bool,
}

impl PatchChunk {
    pub fn status(&self) -> &'static str {
        let head = &self.buf[..self.buf.len().min(PATCH_HEAD_BYTES)];
        patch_status(&String::from_utf8_lossy(head))
    }

    /// The patch, empty when dropped.
    pub fn into_text(self) -> String {
        if self.dropped {
            String::new()
        } else {
            String::from_utf8(self.buf)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        }
    }
}

/// Splits a multi-file patch, fed in pieces as git writes it, into one chunk
/// per `diff --git` header. Memory stays bounded: a chunk over `per_file`
/// bytes, or past `total` across chunks, keeps only its headers and is
/// `dropped`; after `max_files` chunks it asks for no more input.
pub struct PatchSplitter {
    per_file: usize,
    total: usize,
    max_files: usize,
    kept: usize,
    chunks: Vec<PatchChunk>,
    /// The start of the current line while it may still be a header.
    head: Vec<u8>,
    at_line_start: bool,
    full: bool,
}

const DIFF_HEADER: &[u8] = b"diff --git ";

impl PatchSplitter {
    pub fn new(per_file: usize, total: usize, max_files: usize) -> Self {
        Self {
            per_file,
            total,
            max_files,
            kept: 0,
            chunks: vec![],
            head: vec![],
            at_line_start: true,
            full: false,
        }
    }

    /// Take the next piece; false once `max_files` chunks are complete.
    pub fn feed(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            if self.full {
                return false;
            }
            if self.at_line_start {
                let b = data[0];
                data = &data[1..];
                self.head.push(b);
                if DIFF_HEADER.starts_with(&self.head) {
                    if self.head.len() == DIFF_HEADER.len() {
                        if self.chunks.len() >= self.max_files {
                            self.full = true;
                            return false;
                        }
                        self.chunks.push(PatchChunk::default());
                        self.flush_head();
                    }
                } else {
                    self.flush_head();
                    self.at_line_start = b == b'\n';
                }
                continue;
            }
            let end = data
                .iter()
                .position(|&b| b == b'\n')
                .map_or(data.len(), |i| i + 1);
            self.append(&data[..end]);
            self.at_line_start = data[end - 1] == b'\n';
            data = &data[end..];
        }
        true
    }

    pub fn finish(mut self) -> Vec<PatchChunk> {
        self.flush_head();
        self.chunks
    }

    fn flush_head(&mut self) {
        let head = std::mem::take(&mut self.head);
        self.append(&head);
        self.at_line_start = false;
    }

    /// Add to the current chunk; text before the first header is dropped.
    fn append(&mut self, bytes: &[u8]) {
        let Some(c) = self.chunks.last_mut() else {
            return;
        };
        if !c.dropped
            && (c.buf.len() + bytes.len() > self.per_file || self.kept + bytes.len() > self.total)
        {
            c.dropped = true;
            let keep = c.buf.len().min(PATCH_HEAD_BYTES);
            self.kept -= c.buf.len() - keep;
            c.buf.truncate(keep);
            c.buf.shrink_to_fit();
        }
        let take = if c.dropped {
            bytes
                .len()
                .min(PATCH_HEAD_BYTES.saturating_sub(c.buf.len()))
        } else {
            bytes.len()
        };
        c.buf.extend_from_slice(&bytes[..take]);
        self.kept += take;
    }
}

/// Split a multi-file patch into one chunk per `diff --git` header.
#[cfg(test)]
pub fn split_patch(patch: &str) -> Vec<String> {
    let mut chunks: Vec<String> = vec![];
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") || chunks.is_empty() {
            chunks.push(String::new());
        }
        if let Some(c) = chunks.last_mut() {
            c.push_str(line);
        }
    }
    chunks.retain(|c| c.starts_with("diff --git "));
    chunks
}

/// File status from a patch chunk's extended headers.
pub fn patch_status(chunk: &str) -> &'static str {
    for line in chunk.lines().take_while(|l| !l.starts_with("@@")) {
        if line.starts_with("new file mode") {
            return "added";
        }
        if line.starts_with("deleted file mode") {
            return "deleted";
        }
        if line.starts_with("rename from") {
            return "renamed";
        }
    }
    "modified"
}

pub struct DiffOpts<'a> {
    pub path: Option<&'a str>,
    pub staged: bool,
    pub base: Option<&'a str>,
    /// Diff from `git merge-base base HEAD` instead of `base` itself.
    pub merge_base: bool,
    /// Diff `base` against this commit instead of the index or working
    /// tree (needs `base`; no untracked files).
    pub to: Option<&'a str>,
}

pub async fn diff(dir: &Path, o: DiffOpts<'_>) -> ApiResult<Vec<DiffFile>> {
    let mut rev: Vec<String> = vec![];
    if o.staged {
        rev.push("--cached".into());
    }
    if let Some(b) = o.base {
        if b.starts_with('-') {
            return Err(ApiError::bad_request("base must be a ref"));
        }
        if o.merge_base {
            rev.push("--merge-base".into());
        }
        rev.push(b.into());
        if let Some(t) = o.to {
            if t.starts_with('-') {
                return Err(ApiError::bad_request("to must be a ref"));
            }
            rev.push(t.into());
        }
    } else if o.merge_base || o.to.is_some() {
        return Err(ApiError::bad_request("merge_base and to need base"));
    }
    let mut tail: Vec<String> = vec!["--".into()];
    tail.extend(o.path.map(String::from));

    let mut numstat_args: Vec<String> =
        vec!["diff".into(), "--numstat".into(), "-z".into(), "-M".into()];
    numstat_args.extend(rev.iter().cloned());
    numstat_args.extend(tail.iter().cloned());
    let mut patch_args: Vec<String> = [
        "diff",
        "--patch",
        "-M",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        // `diff.submodule=log` would print submodule changes without a
        // `diff --git` header and misalign every patch after them.
        "--submodule=short",
    ]
    .map(String::from)
    .to_vec();
    patch_args.extend(rev);
    patch_args.extend(tail);

    let g = git(dir).lane(Lane::High);
    // The patch streams through a splitter: a vendoring commit can be
    // hundreds of MB, and only what fits the caps is ever held.
    let mut splitter = PatchSplitter::new(MAX_PATCH_BYTES, MAX_DIFF_PATCH_BYTES, MAX_DIFF_FILES);
    let (stats, ()) = tokio::try_join!(
        g.run(&numstat_args),
        g.stream(&patch_args, |b| splitter.feed(b))
    )?;
    let mut stats = parse_numstat_z(&stats);
    stats.truncate(MAX_DIFF_FILES);
    let chunks = splitter.finish();
    // Both commands list files in the same order; if they ever disagree,
    // keep the counts and drop the patches rather than misattribute them.
    let aligned = chunks.len() == stats.len();
    let mut chunks = chunks.into_iter();
    let mut files: Vec<DiffFile> = stats
        .into_iter()
        .map(|s| {
            let chunk = if aligned {
                chunks.next().unwrap_or_default()
            } else {
                PatchChunk::default()
            };
            let truncated = chunk.dropped;
            let status = if s.old_path.is_some() {
                "renamed"
            } else {
                chunk.status()
            };
            DiffFile {
                binary: s.additions.is_none(),
                additions: s.additions.unwrap_or(0),
                deletions: s.deletions.unwrap_or(0),
                status: status.into(),
                path: s.path,
                old_path: s.old_path,
                patch: chunk.into_text(),
                truncated,
            }
        })
        .collect();

    // Untracked files only show up when the diff ends at the working tree.
    if !o.staged && o.to.is_none() {
        let mut args: Vec<&str> = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        args.extend(o.path);
        let list = g.run(&args).await?;
        let paths: Vec<String> = list
            .split('\0')
            .filter(|p| !p.is_empty())
            .take(MAX_UNTRACKED_FILES)
            .map(String::from)
            .collect();
        // Two at a time: each holds a high-lane slot, and a `git.status` must
        // still get one while a big untracked diff runs.
        let untracked = futures::stream::iter(paths.into_iter().enumerate())
            .map(|(i, path)| {
                let dir = dir.to_path_buf();
                async move { untracked_entry(&dir, i, path).await }
            })
            .buffered(2)
            .collect::<Vec<ApiResult<DiffFile>>>()
            .await;
        for f in untracked {
            files.push(f?);
        }
    }
    Ok(files)
}

/// The `i`th untracked file: a patch within the caps, else listed `truncated`.
async fn untracked_entry(dir: &Path, i: usize, path: String) -> ApiResult<DiffFile> {
    let size = tokio::fs::symlink_metadata(dir.join(&path))
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if i >= MAX_UNTRACKED_PATCHES || size > MAX_PATCH_BYTES as u64 {
        Ok(DiffFile {
            path,
            old_path: None,
            status: "untracked".into(),
            additions: 0,
            deletions: 0,
            binary: false,
            patch: String::new(),
            truncated: true,
        })
    } else {
        untracked_diff(dir, &path).await
    }
}

async fn untracked_diff(dir: &Path, path: &str) -> ApiResult<DiffFile> {
    let out = git(dir)
        .lane(Lane::High)
        .ok_codes(&[0, 1])
        .output(&[
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
            "--numstat",
            "-p",
            "--",
            "/dev/null",
            path,
        ])
        .await?;
    let text = String::from_utf8_lossy(&out.stdout);
    // --numstat + -p prints the numstat line, a blank line, then the patch.
    let (stat, patch) = match text.find("diff --git ") {
        Some(i) => (&text[..i], &text[i..]),
        None => (&text[..], ""),
    };
    let mut nums = stat.split('\t');
    let additions = nums.next().and_then(|n| n.trim().parse::<u32>().ok());
    Ok(DiffFile {
        path: path.into(),
        old_path: None,
        status: "untracked".into(),
        additions: additions.unwrap_or(0),
        deletions: 0,
        binary: additions.is_none() && !patch.is_empty(),
        patch: patch.into(),
        truncated: false,
    })
}

// ---------------------------------------------------------------- branches

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Branches {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// Newest commit first.
    pub local: Vec<String>,
    pub remote: Vec<String>,
    /// Committer date (ms since the epoch) of each branch's tip, keyed like
    /// `local` and `remote`.
    #[serde(default)]
    pub dates: std::collections::BTreeMap<String, i64>,
}

pub async fn branches(dir: &Path) -> ApiResult<Branches> {
    let g = git(dir);
    let fmt = "--format=%(refname:short)%00%(committerdate:unix)";
    let local_args = ["for-each-ref", fmt, "--sort=-committerdate", "refs/heads"];
    let remote_args = ["for-each-ref", fmt, "--sort=-committerdate", "refs/remotes"];
    let (local, remote) = tokio::try_join!(g.run(&local_args), g.run(&remote_args))?;
    let mut dates = std::collections::BTreeMap::new();
    let mut lines = |s: &str| {
        let mut names = vec![];
        for l in s.lines() {
            let (name, date) = l.split_once('\0').unwrap_or((l, ""));
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if let Ok(secs) = date.trim().parse::<i64>() {
                dates.insert(name.to_string(), secs * 1000);
            }
            names.push(name.to_string());
        }
        names
    };
    let local = lines(&local);
    // `origin/HEAD` is shortened to `origin`; it is an alias, not a branch.
    let remote: Vec<String> = lines(&remote)
        .into_iter()
        .filter(|r| r.contains('/') && !r.ends_with("/HEAD"))
        .collect();
    dates.retain(|k, _| local.contains(k) || remote.contains(k));
    Ok(Branches {
        current: current_branch(dir).await,
        local,
        remote,
        dates,
    })
}

// ---------------------------------------------------------------- log

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct LogEntry {
    pub sha: String,
    /// First line of the message.
    pub subject: String,
    pub author: String,
    /// Author date, ms since the epoch.
    pub at: i64,
}

/// Commits reachable from HEAD, newest first, at most `limit`; with `since`,
/// only those not on `since` (`since..HEAD`). An unborn HEAD has none.
pub async fn log(dir: &Path, since: Option<&str>, limit: usize) -> ApiResult<Vec<LogEntry>> {
    if since.is_some_and(|s| s.starts_with('-')) {
        return Err(ApiError::bad_request("base must be a ref"));
    }
    let g = git(dir).lane(Lane::High);
    if g.run(&["rev-parse", "-q", "--verify", "HEAD"])
        .await
        .is_err()
    {
        return Ok(vec![]);
    }
    let range = since.map_or_else(|| "HEAD".to_string(), |s| format!("{s}..HEAD"));
    let out = g
        .run(&[
            "log",
            "-z",
            "--no-color",
            // `log.showSignature` would put gpg output in the records.
            "--no-show-signature",
            &format!("--max-count={limit}"),
            "--format=%H%x1f%an%x1f%at%x1f%s",
            &range,
            "--",
        ])
        .await?;
    Ok(parse_log_z(&out))
}

/// Parse `git log -z --format=%H%x1f%an%x1f%at%x1f%s`.
pub fn parse_log_z(out: &str) -> Vec<LogEntry> {
    out.split('\0')
        .filter_map(|rec| {
            let mut f = rec.trim_start_matches('\n').splitn(4, '\x1f');
            let sha = f.next().filter(|s| !s.is_empty())?;
            let author = f.next()?;
            let at = f.next()?.trim().parse::<i64>().ok()?;
            Some(LogEntry {
                sha: sha.to_string(),
                subject: f.next().unwrap_or_default().to_string(),
                author: author.to_string(),
                at: at * 1000,
            })
        })
        .collect()
}

/// What commit `sha` changed, against its first parent (the empty tree for
/// a root commit), in [`diff`]'s shape.
pub async fn commit_diff(dir: &Path, sha: &str) -> ApiResult<Vec<DiffFile>> {
    if sha.is_empty() || sha.starts_with('-') {
        return Err(ApiError::bad_request("sha must be a commit"));
    }
    let g = git(dir).lane(Lane::High);
    let commit = g
        .run(&["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")])
        .await
        .map_err(|_| ApiError::not_found(format!("no commit {sha}")))?;
    let commit = commit.trim();
    let parent = match g
        .run(&["rev-parse", "-q", "--verify", &format!("{commit}^1")])
        .await
    {
        Ok(p) => p.trim().to_string(),
        // A root commit: compare with the empty tree of this repo's hash.
        Err(_) => g
            .run(&["hash-object", "-t", "tree", "--stdin"])
            .await?
            .trim()
            .to_string(),
    };
    diff(
        dir,
        DiffOpts {
            path: None,
            staged: false,
            base: Some(&parent),
            merge_base: false,
            to: Some(commit),
        },
    )
    .await
}

// ---------------------------------------------------------------- stash

/// `git stash push --include-untracked`. False when there was nothing to save.
pub async fn stash_save(dir: &Path, message: Option<&str>) -> ApiResult<bool> {
    let g = git(dir);
    let top = || async {
        g.run(&["rev-parse", "-q", "--verify", "refs/stash"])
            .await
            .ok()
    };
    let before = top().await;
    let mut args = vec!["stash", "push", "--include-untracked"];
    if let Some(m) = message.map(str::trim).filter(|m| !m.is_empty()) {
        args.extend(["-m", m]);
    }
    g.run(&args).await?;
    Ok(top().await != before)
}

/// Apply and drop the newest stash. A conflict keeps the stash and leaves
/// the conflict markers for the user, as `git stash pop` does.
pub async fn stash_pop(dir: &Path) -> ApiResult<()> {
    let g = git(dir);
    if g.run(&["rev-parse", "-q", "--verify", "refs/stash"])
        .await
        .is_err()
    {
        return Err(ApiError::not_found("no stash to pop"));
    }
    // Git writes the tracked changes before it restores the untracked files,
    // so a collision there leaves the pop half done. Refuse it up front.
    let existing = untracked_collisions(dir).await?;
    if !existing.is_empty() {
        return Err(ApiError::conflict(format!(
            "the stash has untracked files that already exist: {}; move them away, then pop again",
            existing.join(", ")
        ))
        .with_data(json!({ "existing": existing })));
    }
    match g.output(&["stash", "pop"]).await {
        Ok(_) => Ok(()),
        Err(e) => {
            let conflicted = g
                .run(&["diff", "--name-only", "--diff-filter=U", "-z"])
                .await
                .map(|o| {
                    o.split('\0')
                        .filter(|p| !p.is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if conflicted.is_empty() {
                return Err(e);
            }
            Err(ApiError::conflict(format!(
                "the stash conflicts with your changes in {}; resolve them, then drop the stash (it was kept)",
                conflicted.join(", ")
            ))
            .with_data(json!({ "conflicted": conflicted })))
        }
    }
}

/// Untracked files saved in the newest stash that exist in the work tree.
async fn untracked_collisions(dir: &Path) -> ApiResult<Vec<String>> {
    let g = git(dir);
    // The third parent holds the untracked files, when there are any.
    if g.run(&["rev-parse", "-q", "--verify", "refs/stash^3"])
        .await
        .is_err()
    {
        return Ok(vec![]);
    }
    let top = g.run(&["rev-parse", "--show-toplevel"]).await?;
    let top = Path::new(top.trim_end_matches(['\r', '\n']));
    let names = g
        .run(&["ls-tree", "-r", "-z", "--name-only", "refs/stash^3", "--"])
        .await?;
    Ok(names
        .split('\0')
        .filter(|p| !p.is_empty() && collides(top, p))
        .map(String::from)
        .collect())
}

/// Restoring `rel` under `top` would clobber something: the path exists, or
/// one of its parents is a file or symlink (git will not write through it).
fn collides(top: &Path, rel: &str) -> bool {
    let full = top.join(rel);
    if full.symlink_metadata().is_ok() {
        return true;
    }
    Path::new(rel)
        .ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .any(|a| top.join(a).symlink_metadata().is_ok_and(|m| !m.is_dir()))
}

// ---------------------------------------------------------------- worktrees

/// One record of `git worktree list --porcelain`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: Option<String>,
    /// Without `refs/heads/`; `None` when detached or bare.
    pub branch: Option<String>,
    pub bare: bool,
    /// The directory is gone; `git worktree prune` drops the record. Its
    /// branch still counts as checked out until then.
    pub prunable: bool,
}

impl WorktreeEntry {
    /// A checkout you can work in: not bare, not pruned away.
    pub fn usable(&self) -> bool {
        !self.bare && !self.prunable
    }
}

/// Every worktree of the repository at `dir`, main first. Uses `-z` (git
/// 2.36+) so paths may hold newlines; older git falls back to lines.
pub async fn worktrees(dir: &Path) -> ApiResult<Vec<WorktreeEntry>> {
    let g = git(dir);
    match g.run(&["worktree", "list", "--porcelain", "-z"]).await {
        Ok(out) => Ok(parse_worktree_list(&out, true)),
        Err(_) => Ok(parse_worktree_list(
            &g.run(&["worktree", "list", "--porcelain"]).await?,
            false,
        )),
    }
}

/// The main worktree of the repository whose linked worktree is `top` (a
/// canonical top level), `None` when `top` is the main one or the main is
/// bare or gone. TS groups a repository's worktrees under its main checkout.
pub async fn main_worktree_of(top: &Path) -> Option<std::path::PathBuf> {
    let first = worktrees(top).await.ok()?.into_iter().next()?;
    if !first.usable() {
        return None;
    }
    let main = tokio::fs::canonicalize(&first.path).await.ok()?;
    (main != top).then_some(main)
}

/// Parse `git worktree list --porcelain`, NUL-separated when `z`. Paseo's
/// `parseWorktreeEntriesTokens`: paths are kept byte for byte (no trimming),
/// `locked` and `detached` lines are ignored, records without a path dropped.
pub fn parse_worktree_list(out: &str, z: bool) -> Vec<WorktreeEntry> {
    let mut entries = vec![];
    let mut current: Option<WorktreeEntry> = None;
    let flush = |entries: &mut Vec<WorktreeEntry>, c: Option<WorktreeEntry>| {
        if let Some(c) = c.filter(|c| !c.path.is_empty()) {
            entries.push(c);
        }
    };
    for raw in out.split(if z { '\0' } else { '\n' }) {
        let token = if z {
            raw
        } else {
            raw.strip_suffix('\r').unwrap_or(raw)
        };
        if let Some(path) = token.strip_prefix("worktree ") {
            flush(&mut entries, current.take());
            current = Some(WorktreeEntry {
                path: path.to_string(),
                ..WorktreeEntry::default()
            });
            continue;
        }
        let Some(c) = current.as_mut() else { continue };
        if let Some(r) = token.strip_prefix("branch ") {
            let r = js_trim(r);
            c.branch = Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string());
        } else if let Some(h) = token.strip_prefix("HEAD ") {
            c.head = Some(js_trim(h).to_string());
        } else if token == "bare" {
            c.bare = true;
        } else if token.starts_with("prunable") {
            c.prunable = true;
        } else if (if z { token } else { js_trim(token) }).is_empty() {
            flush(&mut entries, current.take());
        }
    }
    flush(&mut entries, current);
    entries
}

// ---------------------------------------------------------------- ahead/behind

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AheadBehind {
    pub ahead: u32,
    pub behind: u32,
}

/// Commits `HEAD` has that `base` lacks (`ahead`) and the reverse, via
/// `rev-list --left-right --count base...HEAD`. `None` when git prints
/// something unreadable.
pub async fn ahead_behind(dir: &Path, base: &str, lane: Lane) -> ApiResult<Option<AheadBehind>> {
    if base.starts_with('-') {
        return Err(ApiError::bad_request("base must be a ref"));
    }
    let out = git(dir)
        .lane(lane)
        .run(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
            "--",
        ])
        .await?;
    Ok(parse_rev_list_left_right(&out))
}

/// Parse `git rev-list --left-right --count base...HEAD` (`behind\tahead`),
/// with Paseo's `parseInt` leniency: a missing second count is 0.
pub fn parse_rev_list_left_right(out: &str) -> Option<AheadBehind> {
    let t = js_trim(out);
    if t.is_empty() {
        return None;
    }
    let mut parts = t.split(js_space).filter(|p| !p.is_empty());
    let behind = parse_count(parts.next().unwrap_or("0"))?;
    let ahead = parse_count(parts.next().unwrap_or("0"))?;
    Some(AheadBehind { ahead, behind })
}

/// JavaScript's `\s`: Unicode `White_Space` without U+0085, plus the BOM.
/// The ports trim exactly what Paseo trims.
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// `Number.parseInt(s, 10)` for a count: an optional sign, then the leading
/// digits (`12abc` is 12, `1e3` is 1). `None` without digits or for a
/// negative count; too big saturates.
fn parse_count(s: &str) -> Option<u32> {
    let s = s.trim_start_matches(js_space);
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        return None;
    }
    let zero = digits.bytes().all(|b| b == b'0');
    if neg && !zero {
        return None;
    }
    Some(digits.parse().unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Holding every slot of one lane blocks the next caller in that lane
    /// while the other lanes still hand out slots.
    #[tokio::test]
    async fn a_full_lane_waits_while_others_proceed() -> anyhow::Result<()> {
        let full = Lane::Background;
        // Other tests in this binary share the lanes: waiting for their
        // slots to come back is fine, a short timeout is not.
        let wait = Duration::from_secs(30);
        let mut held = vec![];
        for _ in 0..LANE_SLOTS[full as usize] {
            held.push(tokio::time::timeout(wait, full.permit()).await??);
        }
        let mut next = Box::pin(full.permit());
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut next)
                .await
                .is_err(),
            "a full lane hands out no more slots"
        );
        for other in [Lane::High, Lane::Normal, Lane::Network] {
            let p = tokio::time::timeout(wait, other.permit()).await??;
            drop(p);
        }
        held.pop();
        let p = tokio::time::timeout(wait, next).await??;
        drop((p, held));
        Ok(())
    }

    #[test]
    fn spawn_bucket_caps_the_rate() {
        let b = SpawnBucket::new(64.0, 64.0);
        let t0 = Instant::now();
        // A burst of 64 goes straight through.
        for _ in 0..64 {
            assert_eq!(b.reserve(t0), Duration::ZERO);
        }
        // Then each spawn waits its 1/64 s turn.
        let step = Duration::from_secs_f64(1.0 / 64.0);
        let wait = b.reserve(t0);
        assert!(wait.abs_diff(step) < Duration::from_micros(10), "{wait:?}");
        let wait = b.reserve(t0);
        assert!(
            wait.abs_diff(step * 2) < Duration::from_micros(10),
            "{wait:?}"
        );
        // A second later the queue has drained and tokens are back.
        let later = t0 + Duration::from_secs(2);
        assert_eq!(b.reserve(later), Duration::ZERO);
    }

    #[test]
    fn parses_status_v2() {
        let out = "# branch.oid 1234\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
                   1 .M N... 100644 100644 100644 aaa aaa src/a b.rs\0\
                   2 R. N... 100644 100644 100644 aaa aaa R100 new.rs\0old.rs\0\
                   u UU N... 100644 100644 100644 100644 a b c conflict.txt\0\
                   ? untracked.txt\0";
        let st = parse_status_v2(out, 100);
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (2, 1));
        let paths: Vec<_> = st
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.index.as_str(), f.worktree.as_str()))
            .collect();
        assert_eq!(
            paths,
            vec![
                ("src/a b.rs", ".", "M"),
                ("new.rs", "R", "."),
                ("conflict.txt", "U", "U"),
                ("untracked.txt", "?", "?")
            ]
        );
        assert_eq!(st.files[1].old_path.as_deref(), Some("old.rs"));
        assert!(!st.truncated);
    }

    #[test]
    fn caps_status_files() {
        // A rename's second record must still be consumed past the cap.
        let out = "# branch.head main\0? a\0? b\0\
                   2 R. N... 100644 100644 100644 aaa aaa R100 new.rs\0old.rs\0? c\0";
        let st = parse_status_v2(out, 2);
        let paths: Vec<_> = st.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a", "b"]);
        assert!(st.truncated);
        assert_eq!(st.branch.as_deref(), Some("main"));
        let all = parse_status_v2(out, 100);
        assert_eq!(all.files.len(), 4);
        assert!(!all.truncated);
    }

    #[test]
    fn redacts_url_credentials() {
        assert_eq!(
            redact("clone -- https://user:ghp_secret@github.com/o/r.git"),
            "clone -- https://***@github.com/o/r.git"
        );
        assert_eq!(
            redact("fatal: could not read from 'https://tok@host/x' and ssh://git@h:22/y"),
            "fatal: could not read from 'https://***@host/x' and ssh://***@h:22/y"
        );
        assert_eq!(redact("https://github.com/o/r"), "https://github.com/o/r");
        // Unencoded `/`, `?`, `#` and `@` in a password are masked whole.
        for pass in ["p/ss", "p?ss", "p#ss", "p@ss", "a/b?c#d@e"] {
            let url = format!("https://user:{pass}@github.com/o/r.git");
            assert_eq!(
                redact(&format!("fatal: '{url}' failed")),
                "fatal: 'https://***@github.com/o/r.git' failed",
                "{pass}"
            );
        }
        assert_eq!(
            redact("https://tok@github.com/o/r@v1"),
            "https://***@github.com/o/r@v1"
        );
        assert_eq!(
            redact("https://registry.npmjs.org/@types/node"),
            "https://registry.npmjs.org/@types/node"
        );
        assert_eq!(redact("no url here"), "no url here");
    }

    #[test]
    fn detached_head_has_no_branch() {
        let st = parse_status_v2("# branch.oid abc\0# branch.head (detached)\0", 100);
        assert_eq!(st.branch, None);
        assert!(st.files.is_empty());
    }

    #[test]
    fn parses_numstat_with_renames_and_binary() {
        let s = parse_numstat_z("3\t1\ta.txt\0-\t-\timg.png\0\x30\t0\t\0old name\0new name\0");
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].additions, Some(3));
        assert_eq!(s[1].additions, None);
        assert_eq!(s[2].path, "new name");
        assert_eq!(s[2].old_path.as_deref(), Some("old name"));
    }

    #[test]
    fn gone_upstream_has_no_ab_line() {
        let gone = parse_status_v2("# branch.head main\0# branch.upstream origin/x\0", 100);
        assert!(gone.upstream_gone);
        assert_eq!((gone.ahead, gone.behind), (0, 0));
        let none = parse_status_v2("# branch.head main\0", 100);
        assert!(!none.upstream_gone && none.upstream.is_none());
        let tracked = parse_status_v2(
            "# branch.head main\0# branch.upstream origin/main\0# branch.ab +0 -0\0",
            100,
        );
        assert!(!tracked.upstream_gone);
    }

    fn worktree_json(w: &WorktreeEntry) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("path".into(), json!(w.path));
        if let Some(h) = &w.head {
            m.insert("head".into(), json!(h));
        }
        if let Some(b) = &w.branch {
            m.insert("branchName".into(), json!(b));
        }
        if !w.usable() {
            m.insert("unusable".into(), json!(true));
        }
        if w.bare {
            m.insert("isBare".into(), json!(true));
        }
        serde_json::Value::Object(m)
    }

    /// Paseo's own results, recorded by rust-anything from the TS parsers
    /// (`worktree.ts` `parseWorktreeEntriesTokens`, `checkout-git.ts`
    /// rev-list counts), including real git output with a
    /// prunable, a detached, a bare and a space-suffixed worktree.
    #[test]
    fn matches_recorded_paseo_parsers() {
        let cases = include_str!("../tests/data/git_parse_cases.jsonl");
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for line in cases.lines().filter(|l| !l.is_empty()) {
            let case: serde_json::Value = serde_json::from_str(line).expect("case json");
            let f = case["fn"].as_str().unwrap_or_default();
            let args = &case["args"];
            let text = args[0].as_str().unwrap_or_default();
            // `-0` is recorded as `{"$num":"-0"}`; it is 0 here.
            let want: serde_json::Value =
                serde_json::from_str(&case["ok"].to_string().replace(r#"{"$num":"-0"}"#, "0"))
                    .expect("ok json");
            let got = match f {
                "parseWorktreeEntries" => {
                    let line_mode = args[1].as_bool().unwrap_or(false);
                    json!(
                        parse_worktree_list(text, !line_mode)
                            .iter()
                            .map(worktree_json)
                            .collect::<Vec<_>>()
                    )
                }
                "parseRevListLeftRight" => match parse_rev_list_left_right(text) {
                    Some(ab) => json!({"ahead": ab.ahead, "behind": ab.behind}),
                    None => serde_json::Value::Null,
                },
                other => panic!("unknown fn {other}"),
            };
            assert_eq!(got, want, "{f}({args})");
            *counts.entry(f.to_string()).or_default() += 1;
        }
        assert_eq!(counts["parseWorktreeEntries"], 133);
        assert_eq!(counts["parseRevListLeftRight"], 135);
    }

    #[test]
    fn worktree_paths_keep_newlines_and_spaces_with_z() {
        let out = "worktree /r\0HEAD a\0branch refs/heads/main\0\0\
                   worktree /w 3\nx \0HEAD a\0detached\0\0\
                   worktree /l\0HEAD a\0branch refs/heads/l\0locked why\nnot\0\0";
        let w = parse_worktree_list(out, true);
        assert_eq!(w.len(), 3);
        assert_eq!(w[1].path, "/w 3\nx ");
        assert_eq!(w[1].branch, None);
        assert!(w[1].usable());
        assert_eq!(w[2].branch.as_deref(), Some("l"));
        assert!(w[2].usable(), "locked is still usable");
    }

    #[test]
    fn rev_list_counts_saturate_and_reject_negatives() {
        assert_eq!(parse_rev_list_left_right(""), None);
        assert_eq!(parse_rev_list_left_right("-3\t1"), None);
        assert_eq!(
            parse_rev_list_left_right("99999999999\t1"),
            Some(AheadBehind {
                ahead: 1,
                behind: u32::MAX
            })
        );
    }

    #[test]
    fn splits_patches() {
        let p = "diff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+hi\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b\n";
        let c = split_patch(p);
        assert_eq!(c.len(), 2);
        assert_eq!(patch_status(&c[0]), "added");
        assert_eq!(patch_status(&c[1]), "modified");
    }

    fn split_streamed(p: &str, piece: usize, caps: (usize, usize, usize)) -> Vec<PatchChunk> {
        let mut s = PatchSplitter::new(caps.0, caps.1, caps.2);
        for part in p.as_bytes().chunks(piece) {
            if !s.feed(part) {
                break;
            }
        }
        s.finish()
    }

    #[test]
    fn streamed_patches_split_like_whole_ones_and_stay_within_caps() {
        let p = "preamble\ndiff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+diff --git x\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b";
        let whole = split_patch(p);
        // Any piece size, header split across pieces included.
        for piece in [1, 3, 11, 12, 1000] {
            let c = split_streamed(p, piece, (usize::MAX, usize::MAX, usize::MAX));
            assert_eq!(c.len(), 2, "{piece}");
            assert_eq!(c[0].status(), "added");
            assert_eq!(c[1].status(), "modified");
            let texts: Vec<String> = c.into_iter().map(PatchChunk::into_text).collect();
            assert_eq!(texts, whole, "{piece}");
        }

        let big = format!(
            "diff --git a/x b/x\nnew file mode 100644\n@@ -0,0 +1 @@\n+{}\ndiff --git a/y b/y\n@@ -1 +1 @@\n-a\n+b\n",
            "z".repeat(PATCH_HEAD_BYTES * 4)
        );
        // Per file: the big one is dropped and keeps only its head.
        let mut s = PatchSplitter::new(1000, usize::MAX, usize::MAX);
        assert!(s.feed(big.as_bytes()));
        assert!(s.kept <= PATCH_HEAD_BYTES + 100, "{}", s.kept);
        let c = s.finish();
        assert!(c[0].dropped && c[0].status() == "added");
        assert!(!c[1].dropped);
        // Total: the second file no longer fits once the first used it up.
        let c = split_streamed(&big, 7, (usize::MAX, PATCH_HEAD_BYTES * 4 + 60, usize::MAX));
        assert!(!c[0].dropped && c[1].dropped);
        // File count: input stops being wanted at the next header.
        let mut s = PatchSplitter::new(usize::MAX, usize::MAX, 1);
        assert!(!s.feed(big.as_bytes()));
        assert_eq!(s.finish().len(), 1);
    }
}
