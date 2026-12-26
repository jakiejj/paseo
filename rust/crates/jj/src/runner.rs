use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use paseo_protocol::{ApiError, code};
use serde_json::json;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::lock::WcLock;

pub type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    High,
    Normal,
    Background,
    Network,
}

pub const LANE_SLOTS: [usize; 4] = [4, 4, 2, 4];

static LANES: [Semaphore; 4] = [
    Semaphore::const_new(LANE_SLOTS[0]),
    Semaphore::const_new(LANE_SLOTS[1]),
    Semaphore::const_new(LANE_SLOTS[2]),
    Semaphore::const_new(LANE_SLOTS[3]),
];

impl Lane {
    pub async fn permit(self) -> ApiResult<SemaphorePermit<'static>> {
        let slot = LANES[self as usize]
            .acquire()
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let wait = SPAWNS.reserve(Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        Ok(slot)
    }
}

const SPAWNS_PER_SEC: f64 = 64.0;

static SPAWNS: LazyLock<SpawnBucket> =
    LazyLock::new(|| SpawnBucket::new(SPAWNS_PER_SEC, SPAWNS_PER_SEC));

pub(crate) struct SpawnBucket {
    rate: f64,
    burst: f64,
    state: Mutex<(f64, Instant)>,
}

impl SpawnBucket {
    pub(crate) fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            state: Mutex::new((burst, Instant::now())),
        }
    }

    pub(crate) fn reserve(&self, now: Instant) -> Duration {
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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct Jj {
    bin: PathBuf,
    git: Option<PathBuf>,
}

impl Jj {
    pub fn new(bin: impl Into<PathBuf>, git: Option<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            git,
        }
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn read<'a>(&'a self, root: &'a Path) -> JjCmd<'a> {
        JjCmd::new(self, root, Mode::Read)
    }

    pub fn write<'a>(&'a self, root: &'a Path) -> JjCmd<'a> {
        JjCmd::new(self, root, Mode::Write)
    }

    pub async fn git_init(&self, dir: &Path, colocate: bool) -> ApiResult<()> {
        let mut pre = self.base_args();
        pre.extend(["git", "init"].map(OsString::from));
        let flag = if colocate {
            "--colocate"
        } else {
            "--no-colocate"
        };
        Proc {
            program: &self.bin,
            name: "jj",
            cwd: dir,
            pre,
            timeout: LOCAL_TIMEOUT,
            lane: Lane::Normal,
            ok_codes: &[0],
            lock_root: None,
        }
        .output(&[flag])
        .await
        .map(drop)
    }

    fn global_args(&self, root: &Path, mode: Mode) -> Vec<OsString> {
        let mut a = self.base_args();
        a.push("-R".into());
        a.push(root.as_os_str().to_owned());
        if mode == Mode::Read {
            a.push("--ignore-working-copy".into());
        }
        a
    }

    fn base_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = [
            "--no-pager",
            "--color",
            "never",
            "--config",
            "ui.paginate=never",
            "--config",
            "operation.username=paseo",
        ]
        .map(OsString::from)
        .to_vec();
        if let Some(git) = &self.git {
            let path = git
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            a.push("--config".into());
            a.push(format!("git.executable-path=\"{path}\"").into());
        }
        a
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Read,
    Write,
}

pub struct JjCmd<'a> {
    jj: &'a Jj,
    root: &'a Path,
    mode: Mode,
    timeout: Duration,
    lane: Lane,
    ok_codes: &'a [i32],
}

impl<'a> JjCmd<'a> {
    fn new(jj: &'a Jj, root: &'a Path, mode: Mode) -> Self {
        Self {
            jj,
            root,
            mode,
            timeout: LOCAL_TIMEOUT,
            lane: Lane::Normal,
            ok_codes: &[0],
        }
    }

    pub fn network(mut self) -> Self {
        self.timeout = NETWORK_TIMEOUT;
        self.lane = Lane::Network;
        self
    }

    pub fn lane(mut self, lane: Lane) -> Self {
        self.lane = lane;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn ok_codes(mut self, codes: &'a [i32]) -> Self {
        self.ok_codes = codes;
        self
    }

    fn command(&self) -> Proc<'_> {
        Proc {
            program: &self.jj.bin,
            name: "jj",
            cwd: self.root,
            pre: self.jj.global_args(self.root, self.mode),
            timeout: self.timeout,
            lane: self.lane,
            ok_codes: self.ok_codes,
            lock_root: (self.mode == Mode::Write).then_some(self.root),
        }
    }

    pub async fn output<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<Output> {
        self.command().output(args).await
    }

    pub async fn run<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<String> {
        let out = self.output(args).await?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub async fn stream<S: AsRef<str>>(
        &self,
        args: &[S],
        sink: impl FnMut(&[u8]) -> bool,
    ) -> ApiResult<()> {
        self.command().stream(args, sink).await
    }
}

struct Proc<'a> {
    program: &'a Path,
    name: &'static str,
    cwd: &'a Path,
    pre: Vec<OsString>,
    timeout: Duration,
    lane: Lane,
    ok_codes: &'a [i32],
    lock_root: Option<&'a Path>,
}

impl Proc<'_> {
    fn spawnable(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(self.program);
        cmd.args(&self.pre)
            .args(args)
            .current_dir(self.cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.env("JJ_EDITOR", "false");
        cmd
    }

    async fn prepare(
        &self,
        args: &[&str],
    ) -> ApiResult<(Option<WcLock>, SemaphorePermit<'static>)> {
        let lock =
            match self.lock_root {
                Some(root) => Some(WcLock::acquire(root, self.timeout).await.map_err(|e| {
                    match e.code.as_str() {
                        code::UNAVAILABLE => tool_error(self.name, args, None, &e.message),
                        _ => e,
                    }
                })?),
                None => None,
            };
        let slot = self.lane.permit().await?;
        Ok((lock, slot))
    }

    async fn output<S: AsRef<str>>(&self, args: &[S]) -> ApiResult<Output> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let _held = self.prepare(&args).await?;
        let out = tokio::time::timeout(self.timeout, self.spawnable(&args).output())
            .await
            .map_err(|_| tool_error(self.name, &args, None, "timed out"))?
            .map_err(|e| ApiError::unavailable(format!("cannot run {}: {e}", self.name)))?;
        let status = out.status.code();
        if status.is_some_and(|c| self.ok_codes.contains(&c)) {
            Ok(out)
        } else {
            Err(tool_error(
                self.name,
                &args,
                status,
                String::from_utf8_lossy(&out.stderr).trim(),
            ))
        }
    }

    async fn stream<S: AsRef<str>>(
        &self,
        args: &[S],
        mut sink: impl FnMut(&[u8]) -> bool,
    ) -> ApiResult<()> {
        use tokio::io::AsyncReadExt;
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let _held = self.prepare(&args).await?;
        let mut cmd = self.spawnable(&args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| ApiError::unavailable(format!("cannot run {}: {e}", self.name)))?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(ApiError::internal(format!("{} pipes missing", self.name)));
        };
        let run = async {
            let mut err = vec![];
            let read_err = async {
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
                .map_err(|e| ApiError::unavailable(format!("cannot run {}: {e}", self.name)))?
                .code();
            if status.is_some_and(|c| self.ok_codes.contains(&c)) {
                Ok(())
            } else {
                Err(tool_error(
                    self.name,
                    &args,
                    status,
                    String::from_utf8_lossy(&err).trim(),
                ))
            }
        };
        tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| tool_error(self.name, &args, None, "timed out"))?
    }
}

pub fn tool_error(tool: &str, args: &[&str], exit: Option<i32>, stderr: &str) -> ApiError {
    let sub = args.first().copied().unwrap_or(tool);
    let args: Vec<String> = args.iter().map(|a| redact(a)).collect();
    let stderr = redact(stderr);
    let first = stderr
        .lines()
        .find(|l| l.starts_with("Error: "))
        .map(|l| l.trim_start_matches("Error: "))
        .unwrap_or(stderr.as_str());
    let msg = if first.is_empty() {
        format!("{tool} {sub} failed")
    } else {
        format!("{tool} {sub}: {first}")
    };
    ApiError::new(code::CONFLICT, msg)
        .with_data(json!({ "args": args, "exit": exit, "stderr": stderr }))
}

pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_lane_waits_while_others_proceed() -> anyhow::Result<()> {
        let full = Lane::Background;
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
        for _ in 0..64 {
            assert_eq!(b.reserve(t0), Duration::ZERO);
        }
        let step = Duration::from_secs_f64(1.0 / 64.0);
        let wait = b.reserve(t0);
        assert!(wait.abs_diff(step) < Duration::from_micros(10), "{wait:?}");
        let wait = b.reserve(t0);
        assert!(
            wait.abs_diff(step * 2) < Duration::from_micros(10),
            "{wait:?}"
        );
        let later = t0 + Duration::from_secs(2);
        assert_eq!(b.reserve(later), Duration::ZERO);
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
    fn tool_errors_carry_the_jj_message_and_redacted_args() {
        let e = tool_error(
            "jj",
            &["git", "push", "https://u:tok@github.com/o/r"],
            Some(1),
            "Warning: something\nError: Revision `nope` doesn't exist\nHint: try again",
        );
        assert_eq!(e.code, "conflict");
        assert_eq!(e.message, "jj git: Revision `nope` doesn't exist");
        let data = e.data.unwrap_or_default();
        assert_eq!(data["args"][2], "https://***@github.com/o/r");
        assert_eq!(data["exit"], 1);
    }
}
