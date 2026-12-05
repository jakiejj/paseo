//! `project.clone` and its `clone` progress topic. Git clones into a hidden
//! staging directory next to the target (`git clone --progress`: jj's clone
//! prints no parseable progress), jj colocates it (`jj git init --colocate`)
//! and the result is renamed into place, so the target never holds a
//! half-cloned repo or one without jj. A failed, timed-out or
//! cancelled clone (the call's future is dropped) kills git's whole process
//! group and deletes the staging directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use paseo_core::{
    ApiError, ApiResult, Ctx, MethodOpts, Registry, SubEvent, Subscription, internal, lock,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

use crate::git::{self, Lane};
use crate::{CloneParams, Opened, WorkspacesConfig, open_project};

pub const TOPIC: &str = "clone";
/// Stderr kept for the error message.
const STDERR_TAIL: usize = 8 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CloneProgress {
    /// `pending` (subscribed before the call), `running`, `done` or `failed`.
    pub state: String,
    /// Git's current phase: `Receiving objects`, `Resolving deltas`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CloneProgress {
    fn state(state: &str) -> Self {
        Self {
            state: state.into(),
            ..Self::default()
        }
    }

    fn finished(&self) -> bool {
        self.state == "done" || self.state == "failed"
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CloneTopicParams {
    /// The `clone_id` passed to `project.clone`.
    pub clone_id: String,
}

struct Entry {
    tx: watch::Sender<CloneProgress>,
    subs: usize,
    running: bool,
}

/// Progress channels by `clone_id`. An entry lives while a clone runs or a
/// subscriber holds it.
#[derive(Default)]
pub(crate) struct Clones {
    active: Mutex<HashMap<String, Entry>>,
}

impl Clones {
    fn entry<'a>(m: &'a mut HashMap<String, Entry>, id: &str) -> &'a mut Entry {
        m.entry(id.to_string()).or_insert_with(|| Entry {
            tx: watch::channel(CloneProgress::state("pending")).0,
            subs: 0,
            running: false,
        })
    }

    /// Claim `id` for a clone; `conflict` if one already runs under it.
    pub(crate) fn start(self: &Arc<Self>, id: &str) -> ApiResult<RunGuard> {
        let mut m = lock(&self.active);
        let e = Self::entry(&mut m, id);
        if e.running {
            return Err(ApiError::conflict(format!("clone {id} is already running")));
        }
        e.running = true;
        e.tx.send_replace(CloneProgress::state("running"));
        Ok(RunGuard {
            clones: self.clone(),
            id: id.to_string(),
            tx: e.tx.clone(),
        })
    }

    fn subscribe(self: &Arc<Self>, id: &str) -> (watch::Receiver<CloneProgress>, SubGuard) {
        let mut m = lock(&self.active);
        let e = Self::entry(&mut m, id);
        e.subs += 1;
        (
            e.tx.subscribe(),
            SubGuard {
                clones: self.clone(),
                id: id.to_string(),
            },
        )
    }

    fn release(&self, id: &str, sub: bool) {
        let mut m = lock(&self.active);
        if let Some(e) = m.get_mut(id) {
            if sub {
                e.subs = e.subs.saturating_sub(1);
            } else {
                e.running = false;
            }
            if e.subs == 0 && !e.running {
                m.remove(id);
            }
        }
    }
}

/// Publishes progress for one clone; marks it `failed` if dropped unfinished
/// (the call was cancelled).
pub(crate) struct RunGuard {
    clones: Arc<Clones>,
    id: String,
    tx: watch::Sender<CloneProgress>,
}

impl RunGuard {
    pub(crate) fn update(&self, f: impl FnOnce(&mut CloneProgress)) {
        self.tx.send_if_modified(|p| {
            let before = p.clone();
            f(p);
            *p != before
        });
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.tx.send_if_modified(|p| {
            if p.finished() {
                return false;
            }
            *p = CloneProgress {
                error: Some("cancelled".into()),
                ..CloneProgress::state("failed")
            };
            true
        });
        self.clones.release(&self.id, false);
    }
}

struct SubGuard {
    clones: Arc<Clones>,
    id: String,
}

impl Drop for SubGuard {
    fn drop(&mut self) {
        self.clones.release(&self.id, true);
    }
}

/// Owns the staging directory until it is renamed into place. Dropped while
/// armed, it kills git's process group (clone spawns `git-remote-*` and
/// `index-pack`, which would keep writing) and deletes the directory.
struct Staging {
    path: PathBuf,
    pgid: Option<u32>,
    armed: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pgid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let path = std::mem::take(&mut self.path);
        // Killed processes may still be exiting; retry until the tree stays gone.
        std::thread::spawn(move || {
            for _ in 0..20 {
                match std::fs::remove_dir_all(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    _ => return,
                }
            }
            tracing::warn!("could not remove clone staging dir {}", path.display());
        });
    }
}

/// `scheme://user:token@host/...` -> `scheme://***@host/...` for every URL in
/// `s`, so logs never carry clone credentials (git errors echo the URL).
pub(crate) fn redact_userinfo(s: &str) -> String {
    crate::git::redact(s)
}

/// `owner/repo.git`, `git@host:owner/repo`, `https://host/owner/repo/` -> `repo`.
pub(crate) fn repo_name(url: &str) -> Option<String> {
    let last = url.trim_end_matches('/').rsplit(['/', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

fn non_empty(dir: &Path) -> bool {
    dir.exists()
        && std::fs::read_dir(dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
}

/// `(phase, percent, current, total)`.
pub type Progress = (String, Option<u32>, Option<u64>, Option<u64>);

/// One `--progress` line: `Receiving objects:  45% (450/1000), 1.2 MiB | ...`,
/// `remote: Counting objects: 100% (5/5), done.`, `remote: Enumerating objects: 5, done.`
pub fn parse_progress(line: &str) -> Option<Progress> {
    let line = line.trim();
    let line = line.strip_prefix("remote:").map_or(line, str::trim_start);
    let (phase, rest) = line.split_once(':')?;
    if phase.is_empty() || !phase.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') {
        return None;
    }
    let rest = rest.trim_start();
    let num = |s: &str| -> Option<u64> {
        let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        s[..end].parse().ok()
    };
    let (percent, current, total) = match rest.split_once('%') {
        Some((pct, after)) => {
            let pct = pct.trim().parse::<u32>().ok()?;
            let (cur, tot) = after
                .split_once('(')
                .and_then(|(_, r)| r.split_once(')'))
                .and_then(|(inner, _)| inner.split_once('/'))
                .map(|(a, b)| (num(a), num(b)))
                .unwrap_or((None, None));
            (Some(pct.min(100)), cur, tot)
        }
        None => (None, Some(num(rest)?), None),
    };
    Some((phase.to_string(), percent, current, total))
}

async fn clone_project(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    clones: &Arc<Clones>,
    p: CloneParams,
) -> ApiResult<Opened> {
    if p.url.starts_with('-') {
        return Err(ApiError::bad_request("invalid url"));
    }
    let run = match p.clone_id.as_deref() {
        Some(id) => Some(clones.start(id)?),
        None => None,
    };
    let url = redact_userinfo(&p.url);
    tracing::info!(url = %url, clone_id = ?p.clone_id, dir = ?p.dir, "project clone started");
    let started = std::time::Instant::now();
    let res = clone_into(ctx, cfg, &p, run.as_ref(), git::NETWORK_TIMEOUT).await;
    match &res {
        Ok(o) => tracing::info!(
            url = %url,
            project_id = %o.project.id,
            path = %o.project.path,
            ms = started.elapsed().as_millis() as u64,
            "project clone done"
        ),
        Err(e) => {
            tracing::warn!(url = %url, "project clone failed: {}", redact_userinfo(&e.message))
        }
    }
    if let Some(run) = &run {
        // The last phase stays: a subscriber that only sees the end still
        // learns how far git got.
        run.update(|s| match &res {
            Ok(_) => s.state = "done".into(),
            Err(e) => {
                s.state = "failed".into();
                s.error = Some(e.message.clone());
            }
        });
    }
    res
}

/// Where a clone lands: `dir` (a leading `~` is `$HOME`), else
/// `<clone_root>/<repo name>`.
pub(crate) fn target_dir(cfg: &WorkspacesConfig, p: &CloneParams) -> ApiResult<PathBuf> {
    if let Some(d) = &p.dir {
        return Ok(crate::expand_home(Path::new(d)));
    }
    let name = repo_name(&p.url)
        .ok_or_else(|| ApiError::bad_request("cannot derive a directory from the url"))?;
    let root = cfg
        .clone_root
        .as_deref()
        .map(crate::expand_home)
        .or_else(|| dirs::home_dir().map(|h| h.join("code")));
    Ok(root
        .ok_or_else(|| ApiError::bad_request("no home directory; pass dir"))?
        .join(name))
}

/// `timeout` bounds the whole `git clone` (tests shorten it).
pub(crate) async fn clone_into(
    ctx: &Ctx,
    cfg: &WorkspacesConfig,
    p: &CloneParams,
    run: Option<&RunGuard>,
    timeout: std::time::Duration,
) -> ApiResult<Opened> {
    let dir = target_dir(cfg, p)?;
    // Before the download: a clone jj can't open is no use.
    let jj = crate::vcs::host_jj().await?;
    let exists = || ApiError::conflict(format!("{} already exists", dir.display()));
    if non_empty(&dir) {
        return Err(exists());
    }
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(ApiError::bad_request("invalid dir"));
    };
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| ApiError::from_io(&e))?;
    let mut staging = Staging {
        path: parent.join(format!(
            ".{}.paseo-clone-{}",
            name.to_string_lossy(),
            paseo_core::ids::secret(4)
        )),
        pgid: None,
        armed: true,
    };
    let staging_s = staging.path.to_string_lossy().into_owned();
    let args = ["clone", "--progress", "--", &p.url, &staging_s];

    let _slot = Lane::Network.permit().await?;
    let mut cmd = git::command(parent, &args);
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::unavailable(format!("cannot run git: {e}")))?;
    staging.pgid = child.id();
    let mut stderr = child.stderr.take();

    let work = async {
        let mut tail: Vec<u8> = vec![];
        let mut line: Vec<u8> = vec![];
        let mut buf = [0u8; 4096];
        while let Some(err) = stderr.as_mut() {
            let n = err
                .read(&mut buf)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 2 * STDERR_TAIL {
                tail.drain(..tail.len() - STDERR_TAIL);
            }
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    if let (Some(run), Some((phase, percent, current, total))) =
                        (run, parse_progress(&String::from_utf8_lossy(&line)))
                    {
                        run.update(|s| {
                            s.phase = Some(phase);
                            s.percent = percent;
                            s.current = current;
                            s.total = total;
                        });
                    }
                    line.clear();
                } else if line.len() < 1024 {
                    line.push(b);
                }
            }
        }
        let status = child.wait().await.map_err(internal)?;
        ApiResult::Ok((status, tail))
    };
    let (status, tail) = tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| git::git_error(&args, None, "timed out"))??;
    // The leader exited; its group may still hold stragglers until cleanup.
    if !status.success() {
        let text = String::from_utf8_lossy(&tail);
        // Progress lines are noise in an error; keep git's messages.
        let msg: Vec<&str> = text
            .split(['\r', '\n'])
            .filter(|l| !l.trim().is_empty() && parse_progress(l).is_none())
            .collect();
        return Err(git::git_error(&args, status.code(), msg.join("\n").trim()));
    }
    staging.pgid = None;
    // jj records the workspace root; it follows the rename on its next command.
    jj.git_init(&staging.path, true).await?;
    // The target may have appeared while git ran; an empty dir is replaced.
    if non_empty(&dir) {
        return Err(exists());
    }
    if dir.exists() {
        let _ = std::fs::remove_dir(&dir);
    }
    std::fs::rename(&staging.path, &dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists || dir.exists() {
            exists()
        } else {
            internal(e)
        }
    })?;
    staging.armed = false;
    open_project(ctx, &dir.to_string_lossy()).await
}

/// `clones` is shared with `workspace.move`, which reports on the same topic.
pub(crate) fn register(reg: &mut Registry, cfg: Arc<WorkspacesConfig>, clones: Arc<Clones>) {
    let c = clones.clone();
    reg.method(
        "project.clone",
        MethodOpts::client(
            "git clone a URL (into ~/code/<repo> by default), colocate jj and open it; progress on the `clone` topic",
        ),
        move |req, p: CloneParams| {
            let (cfg, clones) = (cfg.clone(), c.clone());
            async move { clone_project(&req.ctx, &cfg, &clones, p).await }
        },
    );
    reg.topic::<CloneTopicParams, _, _>(
        TOPIC,
        MethodOpts::client("Progress of a `project.clone` started with this `clone_id`"),
        move |req| {
            let clones = clones.clone();
            async move {
                let p: CloneTopicParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let (mut rx, guard) = clones.subscribe(&p.clone_id);
                let first = rx.borrow_and_update().clone();
                let snapshot = serde_json::to_value(&first).map_err(internal)?;
                let done = first.finished();
                let events = futures::stream::unfold(
                    (rx, guard, done, 0u64),
                    |(mut rx, guard, done, seq)| async move {
                        if done || rx.changed().await.is_err() {
                            return None;
                        }
                        let v = rx.borrow_and_update().clone();
                        let done = v.finished();
                        let delta = serde_json::to_value(&v).ok()?;
                        let seq = seq + 1;
                        Some((SubEvent::Delta { seq, delta }, (rx, guard, done, seq)))
                    },
                )
                .boxed();
                Ok(Subscription {
                    snapshot: Some(snapshot),
                    seq: 0,
                    binary: false,
                    watch: None,
                    events,
                })
            }
        },
    );
    reg.topic_events::<CloneProgress, CloneProgress>(TOPIC);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output();
        assert!(
            out.as_ref().is_ok_and(|o| o.status.success()),
            "git {args:?}: {out:?}"
        );
    }

    /// `project.clone` waits for a network-lane slot: with every slot held it
    /// stays pending, and it clones once one is released.
    #[tokio::test]
    async fn clone_waits_for_a_network_slot() -> anyhow::Result<()> {
        use std::time::Duration;
        let tmp = tempfile::tempdir()?;
        let config = paseo_core::config::Config {
            home: tmp.path().join("home"),
            ..Default::default()
        };
        let ctx = Ctx::with_db(config, paseo_core::db::Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        crate::init(&ctx, &mut reg).await?;
        ctx.install_registry(reg);

        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("a.txt"), "one\n")?;
        git(&src, &["init", "-q"]);
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-qm", "init"]);
        let bare = tmp.path().join("remote.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &src.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );
        let target = tmp.path().join("copy");

        // Other tests in this binary share the lane; wait for their slots.
        let mut held = vec![];
        for _ in 0..git::LANE_SLOTS[Lane::Network as usize] {
            held.push(
                tokio::time::timeout(Duration::from_secs(60), Lane::Network.permit()).await??,
            );
        }
        let client = paseo_core::Caller::Client {
            name: "test".into(),
        };
        let params = serde_json::json!({"url": bare, "dir": target});
        let mut call = Box::pin(ctx.call_local(client, "project.clone", params, None, None));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut call)
                .await
                .is_err(),
            "clone ran without a network slot"
        );
        assert!(!target.exists());
        let staging = std::fs::read_dir(tmp.path())?
            .filter_map(Result::ok)
            .any(|d| d.file_name().to_string_lossy().contains("paseo-clone"));
        assert!(!staging, "git started before a slot was free");

        drop(held);
        let r = tokio::time::timeout(Duration::from_secs(60), call).await??;
        assert_eq!(r["project"]["name"], serde_json::json!("copy"));
        assert!(target.join("a.txt").exists());
        Ok(())
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("Receiving objects:  45% (450/1000), 1.20 MiB | 2.00 MiB/s"),
            Some(("Receiving objects".into(), Some(45), Some(450), Some(1000)))
        );
        assert_eq!(
            parse_progress("remote: Counting objects: 100% (5/5), done."),
            Some(("Counting objects".into(), Some(100), Some(5), Some(5)))
        );
        assert_eq!(
            parse_progress("remote: Enumerating objects: 5, done."),
            Some(("Enumerating objects".into(), None, Some(5), None))
        );
        assert_eq!(parse_progress("Cloning into '/tmp/x'..."), None);
        assert_eq!(parse_progress("fatal: repository 'x' does not exist"), None);
        assert_eq!(parse_progress(""), None);
    }

    #[test]
    fn redacts_clone_credentials() {
        assert_eq!(
            redact_userinfo("fatal: https://u:tok@github.com/o/r.git failed"),
            "fatal: https://***@github.com/o/r.git failed"
        );
        assert_eq!(redact_userinfo("git@github.com:o/r"), "git@github.com:o/r");
    }

    #[test]
    fn repo_names() {
        assert_eq!(repo_name("https://h/o/r.git/").as_deref(), Some("r"));
        assert_eq!(repo_name("git@h:o/r").as_deref(), Some("r"));
        assert_eq!(repo_name("https://h/o/.."), None);
    }
}
