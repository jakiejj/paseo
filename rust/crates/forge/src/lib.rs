//! GitHub forge through the `gh` CLI (V7, spec 3.8a and 3.8d): pull request
//! status, create and merge, the `forge.status` topic and change-request
//! watches that archive a workspace when its pull request merges.
//!
//! Every `gh` call goes through a [`GhRunner`] so tests run on recorded
//! output. gh runs in the workspace directory and finds the repository and
//! the branch's pull request from there.

pub mod gh;
pub mod model;
mod store;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paseo_core::services::LlmService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, internal, lock};
use paseo_protocol::types::Workspace;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub use gh::{GhOutput, GhRunner, SystemGh};
pub use model::{ForgeStatus, PrState, PullRequest};
pub use store::MIGRATIONS;

pub const TOPIC: &str = "forge.status";
/// Advertised while `gh` is on `PATH` and `gh auth status` succeeds.
pub const CAPABILITY: &str = "github";

/// `[forge]` in the daemon config.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeConfig {
    /// `forge.status` topic poll interval; default 60.
    #[serde(default)]
    pub status_poll_secs: Option<u64>,
    /// Change-request watch poll interval; default 300.
    #[serde(default)]
    pub watch_poll_secs: Option<u64>,
    /// Per `gh` run; default 30.
    #[serde(default)]
    pub gh_timeout_secs: Option<u64>,
}

// ---------------------------------------------------------------- params

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WsParams {
    #[serde(alias = "workspace_id")]
    pub workspace: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateParams {
    #[serde(alias = "workspace_id")]
    pub workspace: String,
    /// Generated with the branch's commits (spec 2.17) when omitted.
    #[serde(default)]
    pub title: Option<String>,
    /// Generated with the title when omitted.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
    /// Target branch; default the repository's default branch.
    #[serde(default)]
    pub base: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MergeParams {
    #[serde(alias = "workspace_id")]
    pub workspace: String,
    pub method: MergeMethod,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Created {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// `forge.status` right after; absent when that read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ForgeStatus>,
}

// ---------------------------------------------------------------- service

#[derive(Default)]
struct AuthCache {
    ok: bool,
    checked: Option<Instant>,
    probing: bool,
}

/// How long a `gh auth status` answer is reused.
const AUTH_TTL: Duration = Duration::from_secs(300);
const GIT_TIMEOUT: Duration = Duration::from_secs(15);
/// Caps on what goes into PR text generation.
const MAX_COMMITS: usize = 50;
const MAX_GEN_INPUT: usize = 12_000;

/// A workspace's poller: (holders, wake, stop).
type Poller = (usize, Arc<Notify>, CancellationToken);

pub struct Forge {
    ctx: Ctx,
    gh: Arc<dyn GhRunner>,
    status_every: Duration,
    watch_every: Duration,
    /// Workspaces with a `forge.status` subscriber.
    pollers: Mutex<HashMap<String, Poller>>,
    /// Last status emitted per workspace, to skip unchanged ones.
    last: Mutex<HashMap<String, Value>>,
    auth: Mutex<AuthCache>,
}

/// Keeps a workspace's poller alive; dropping the last one stops it.
struct PollGuard {
    forge: Arc<Forge>,
    workspace_id: String,
}

impl Drop for PollGuard {
    fn drop(&mut self) {
        let mut m = lock(&self.forge.pollers);
        if let Some((n, _, cancel)) = m.get_mut(&self.workspace_id) {
            *n -= 1;
            if *n == 0 {
                cancel.cancel();
                m.remove(&self.workspace_id);
                lock(&self.forge.last).remove(&self.workspace_id);
            }
        }
    }
}

impl Forge {
    pub fn new(ctx: &Ctx, cfg: &ForgeConfig, gh: Arc<dyn GhRunner>) -> Arc<Self> {
        Arc::new(Self {
            ctx: ctx.clone(),
            gh,
            status_every: Duration::from_secs(cfg.status_poll_secs.unwrap_or(60).max(1)),
            watch_every: Duration::from_secs(cfg.watch_poll_secs.unwrap_or(300).max(1)),
            pollers: Mutex::default(),
            last: Mutex::default(),
            auth: Mutex::default(),
        })
    }

    async fn gh(&self, dir: &Path, args: &[&str]) -> ApiResult<GhOutput> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.gh.run(dir, &args).await
    }

    /// A workspace the caller may use, with its directory on disk.
    async fn workspace(&self, caller: &Caller, id: &str) -> ApiResult<Workspace> {
        self.ctx.check_workspace(caller, id).await?;
        let w = self.ctx.workspace(id).await?;
        if !Path::new(&w.path).is_dir() {
            return Err(ApiError::bad_request(format!(
                "workspace directory {} is gone",
                w.path
            )));
        }
        Ok(w)
    }

    /// `gh pr view` for the workspace's branch; `pr: None` without one.
    pub async fn fetch(&self, w: &Workspace) -> ApiResult<ForgeStatus> {
        let dir = Path::new(&w.path);
        let branch = current_branch(dir).await.or_else(|| w.branch.clone());
        let mut status = ForgeStatus {
            workspace_id: w.id.clone(),
            branch,
            pr: None,
        };
        if status.branch.is_none() {
            return Ok(status); // detached HEAD: no branch, no PR
        }
        let out = self
            .gh(dir, &["pr", "view", "--json", model::PR_FIELDS])
            .await?;
        if !out.success() {
            if gh::classify(&out.stderr) == gh::GhFailure::NoPullRequest {
                return Ok(status);
            }
            return Err(gh::error("pr view", &out));
        }
        let pr = model::parse_pr(&out.stdout)
            .map_err(|e| ApiError::internal(format!("gh pr view returned bad JSON: {e}")))?;
        status.pr = Some(pr);
        Ok(status)
    }

    /// Fetch, act on a merge transition, and publish to subscribers when it changed.
    pub async fn refresh(&self, workspace_id: &str) -> ApiResult<ForgeStatus> {
        let w = self.workspace(&Caller::Internal, workspace_id).await?;
        let status = self.fetch(&w).await?;
        self.observe(&w, &status).await;
        self.publish(&status).await?;
        Ok(status)
    }

    /// A topic snapshot: like `refresh`, but the result goes to the new
    /// subscriber as its snapshot, so it is only remembered as the last sent
    /// value instead of being emitted as a delta too.
    async fn snapshot(&self, workspace_id: &str) -> ApiResult<ForgeStatus> {
        let w = self.workspace(&Caller::Internal, workspace_id).await?;
        let status = self.fetch(&w).await?;
        self.observe(&w, &status).await;
        let v = serde_json::to_value(&status).map_err(internal)?;
        lock(&self.last).insert(status.workspace_id.clone(), v);
        Ok(status)
    }

    async fn publish(&self, status: &ForgeStatus) -> ApiResult<()> {
        let id = &status.workspace_id;
        if !lock(&self.pollers).contains_key(id) {
            return Ok(());
        }
        let v = serde_json::to_value(status).map_err(internal)?;
        {
            let mut last = lock(&self.last);
            if last.get(id) == Some(&v) {
                return Ok(());
            }
            last.insert(id.clone(), v.clone());
        }
        self.ctx
            .changes
            .emit(TOPIC, id, v)
            .await
            .map_err(internal)?;
        Ok(())
    }

    /// Record the PR state; archive on an open-to-merged transition when the
    /// workspace asked for it and its HEAD is the merged head (spec 3.8d).
    async fn observe(&self, w: &Workspace, status: &ForgeStatus) {
        let Some(pr) = &status.pr else {
            return;
        };
        let prev = match store::swap(
            &self.ctx,
            &w.id,
            pr.number,
            pr.state,
            pr.head_sha.as_deref(),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(workspace_id = %w.id, "forge: record PR state: {}", e.message);
                return;
            }
        };
        if prev != Some(PrState::Open) || pr.state != PrState::Merged {
            return;
        }
        tracing::info!(workspace_id = %w.id, number = pr.number, "forge: pull request merged");
        if !w.auto_archive_on_merge || w.archived {
            return;
        }
        let head = git_out(Path::new(&w.path), &["rev-parse", "HEAD"]).await;
        if head.is_none() || head.as_deref() != pr.head_sha.as_deref() {
            tracing::info!(
                workspace_id = %w.id,
                head = ?head,
                pr_head = ?pr.head_sha,
                "forge: not archiving, HEAD is not the merged head"
            );
            return;
        }
        match self
            .ctx
            .call_internal::<Value>("workspace.archive", json!({ "id": w.id }))
            .await
        {
            Ok(_) => {
                tracing::info!(workspace_id = %w.id, number = pr.number, "forge: archived after merge");
                if let Err(e) = store::forget(&self.ctx, &w.id).await {
                    tracing::debug!("forge: forget {}: {}", w.id, e.message);
                }
            }
            Err(e) => {
                tracing::warn!(workspace_id = %w.id, "forge: archive after merge failed: {}", e.message)
            }
        }
    }

    /// One pass over the change-request watches.
    pub async fn watch_pass(&self) {
        let list: Vec<Workspace> = match self
            .ctx
            .call_internal("workspace.list", json!({ "archived": false }))
            .await
        {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!("forge: workspace.list: {}", e.message);
                return;
            }
        };
        for w in list.into_iter().filter(|w| w.auto_archive_on_merge) {
            if let Err(e) = self.refresh(&w.id).await {
                tracing::debug!(workspace_id = %w.id, "forge watch: {}", e.message);
            }
        }
    }

    fn acquire(self: &Arc<Self>, workspace_id: &str) -> PollGuard {
        let mut m = lock(&self.pollers);
        match m.get_mut(workspace_id) {
            Some((n, _, _)) => *n += 1,
            None => {
                let cancel = self.ctx.cancel.child_token();
                let wake = Arc::new(Notify::new());
                m.insert(workspace_id.into(), (1, wake.clone(), cancel.clone()));
                tokio::spawn(self.clone().poll(workspace_id.to_string(), wake, cancel));
            }
        }
        PollGuard {
            forge: self.clone(),
            workspace_id: workspace_id.into(),
        }
    }

    async fn poll(self: Arc<Self>, id: String, wake: Arc<Notify>, cancel: CancellationToken) {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(self.status_every) => {}
                _ = wake.notified() => {}
            }
            if let Err(e) = self.refresh(&id).await {
                tracing::debug!(workspace_id = %id, "forge.status poll: {}", e.message);
            }
        }
    }

    /// Wake the poller of a subscribed workspace now.
    fn poke(&self, workspace_id: &str) -> bool {
        match lock(&self.pollers).get(workspace_id) {
            Some((_, wake, _)) => {
                wake.notify_one();
                true
            }
            None => false,
        }
    }

    /// `gh auth status` (gh missing counts as not authenticated).
    pub async fn probe_auth(&self) -> bool {
        let dir = std::env::temp_dir();
        let ok = match self.gh(&dir, &["auth", "status"]).await {
            Ok(out) => out.success(),
            Err(_) => false,
        };
        let mut a = lock(&self.auth);
        a.ok = ok;
        a.checked = Some(Instant::now());
        a.probing = false;
        ok
    }

    /// The cached answer; starts a probe in the background when stale.
    fn cached_auth(self: &Arc<Self>) -> bool {
        let mut a = lock(&self.auth);
        let stale = a.checked.is_none_or(|t| t.elapsed() > AUTH_TTL);
        if stale && !a.probing {
            a.probing = true;
            let me = self.clone();
            tokio::spawn(async move {
                me.probe_auth().await;
            });
        }
        a.ok
    }

    async fn create(&self, caller: &Caller, p: CreateParams) -> ApiResult<Created> {
        let w = self.workspace(caller, &p.workspace).await?;
        let dir = Path::new(&w.path);
        let branch = current_branch(dir)
            .await
            .ok_or_else(|| ApiError::bad_request("HEAD is detached; check out a branch first"))?;
        // gh needs the branch on the remote. Until forge keys on bookmarks
        // (docs/jj.md chunk 7), push the bookmark named like the branch; a
        // workspace that is not a jj workspace yet is not pushed.
        match self
            .ctx
            .call_internal::<Value>(
                "jj.git.push",
                json!({ "workspace_id": w.id, "bookmark": branch }),
            )
            .await
        {
            Ok(_) => {}
            Err(e)
                if e.code == paseo_protocol::code::UNKNOWN_METHOD
                    || e.code == paseo_protocol::code::FAILED_PRECONDITION => {}
            Err(e) => return Err(e),
        }
        let base = p.base.clone().filter(|b| !b.trim().is_empty());
        let (title, body) = match (clean(p.title), p.body) {
            (Some(t), Some(b)) => (t, b),
            (title, body) => {
                let (gt, gb) = self
                    .pr_text(dir, &branch, base.as_deref().or(w.base.as_deref()))
                    .await;
                (title.unwrap_or(gt), body.unwrap_or(gb))
            }
        };
        let mut args = vec!["pr", "create", "--title", &title, "--body", &body];
        if p.draft.unwrap_or(false) {
            args.push("--draft");
        }
        if let Some(b) = &base {
            args.extend(["--base", b.as_str()]);
        }
        let out = self.gh(dir, &args).await?;
        if !out.success() {
            return Err(gh::error("pr create", &out));
        }
        let url = model::pr_url(&out.stdout).unwrap_or_else(|| out.stdout.trim().to_string());
        let number = model::pr_number_from_url(&url);
        tracing::info!(workspace_id = %w.id, %url, "forge: pull request created");
        let status = match self.refresh(&w.id).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::debug!("forge: status after create: {}", e.message);
                None
            }
        };
        Ok(Created {
            url,
            number,
            status,
        })
    }

    /// Title and body from the branch's commits: through the LLM (2.17) when
    /// one is configured, else like `gh pr create --fill` (one commit: its
    /// subject and body; several: the branch name and a commit list).
    async fn pr_text(&self, dir: &Path, branch: &str, base: Option<&str>) -> (String, String) {
        let commits = branch_commits(dir, base).await;
        if let Some(llm) = self.ctx.services.get::<dyn LlmService>() {
            match generate(llm.as_ref(), dir, branch, base, &commits).await {
                Ok(t) => return t,
                Err(e) => tracing::warn!("forge: PR text generation failed: {}", e.message),
            }
        }
        fill_text(branch, &commits)
    }

    async fn merge(&self, caller: &Caller, p: MergeParams) -> ApiResult<ForgeStatus> {
        let w = self.workspace(caller, &p.workspace).await?;
        // Records `open` first, so the merge below is a transition the
        // change-request watch acts on.
        let before = self.refresh(&w.id).await?;
        let pr = before
            .pr
            .ok_or_else(|| ApiError::not_found("the branch has no pull request"))?;
        if pr.state != PrState::Open {
            return Err(ApiError::bad_request(format!(
                "pull request #{} is {}",
                pr.number,
                pr.state.as_str()
            )));
        }
        let number = pr.number.to_string();
        let flag = match p.method {
            MergeMethod::Merge => "--merge",
            MergeMethod::Squash => "--squash",
            MergeMethod::Rebase => "--rebase",
        };
        // No `--delete-branch`: it checks out the base locally, which a
        // worktree cannot do while another checkout holds it.
        let mut args = vec!["pr", "merge", &number, flag];
        if let Some(sha) = &pr.head_sha {
            // Merge what the user saw, not a commit pushed since.
            args.extend(["--match-head-commit", sha.as_str()]);
        }
        let out = self.gh(Path::new(&w.path), &args).await?;
        if !out.success() {
            return Err(gh::error("pr merge", &out));
        }
        tracing::info!(workspace_id = %w.id, number = pr.number, "forge: pull request merged by request");
        match self.refresh(&w.id).await {
            Ok(s) => Ok(s),
            // Archived on merge: the directory is gone.
            Err(_) => Ok(ForgeStatus {
                workspace_id: w.id,
                branch: before.branch,
                pr: None,
            }),
        }
    }
}

fn clean(s: Option<String>) -> Option<String> {
    s.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

async fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn current_branch(dir: &Path) -> Option<String> {
    git_out(dir, &["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .filter(|b| !b.is_empty())
}

/// A commit on the branch: subject and body.
#[derive(Debug, Clone)]
struct Commit {
    subject: String,
    body: String,
}

/// Commits on HEAD not on `base` (or `origin/HEAD`), oldest first; just HEAD
/// when neither resolves.
async fn branch_commits(dir: &Path, base: Option<&str>) -> Vec<Commit> {
    let mut range = None;
    for b in base.into_iter().chain(["origin/HEAD"]) {
        let spec = format!("{b}^{{commit}}");
        if !b.starts_with('-')
            && git_out(dir, &["rev-parse", "-q", "--verify", &spec])
                .await
                .is_some()
        {
            range = Some(format!("{b}..HEAD"));
            break;
        }
    }
    let max = format!("-{MAX_COMMITS}");
    let args: Vec<&str> = match &range {
        Some(r) => vec!["log", "--reverse", &max, "--format=%s%x1f%b%x1e", r],
        None => vec!["log", "-1", "--format=%s%x1f%b%x1e"],
    };
    parse_log(&git_out(dir, &args).await.unwrap_or_default())
}

fn parse_log(s: &str) -> Vec<Commit> {
    s.split('\x1e')
        .filter_map(|rec| {
            let rec = rec.trim_start_matches('\n');
            let (subject, body) = rec.split_once('\x1f')?;
            let subject = subject.trim().to_string();
            (!subject.is_empty()).then(|| Commit {
                subject,
                body: body.trim().to_string(),
            })
        })
        .collect()
}

fn fill_text(branch: &str, commits: &[Commit]) -> (String, String) {
    match commits {
        [one] => (one.subject.clone(), one.body.clone()),
        [] => (branch.to_string(), String::new()),
        many => (
            branch.to_string(),
            many.iter()
                .map(|c| format!("- {}", c.subject))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

async fn generate(
    llm: &dyn LlmService,
    dir: &Path,
    branch: &str,
    base: Option<&str>,
    commits: &[Commit],
) -> ApiResult<(String, String)> {
    let mut input = format!("Branch: {branch}\n");
    if let Some(b) = base {
        input.push_str(&format!("Base: {b}\n"));
    }
    input.push_str("\nCommits (oldest first):\n");
    for c in commits {
        input.push_str(&format!("- {}\n", c.subject));
        if !c.body.is_empty() {
            for l in c.body.lines() {
                input.push_str(&format!("  {l}\n"));
            }
        }
    }
    let stat_base = base.map(|b| format!("{b}...HEAD"));
    let stat_args: Vec<&str> = match &stat_base {
        Some(r) => vec!["diff", "--stat", r],
        None => vec!["show", "--stat", "--format=", "HEAD"],
    };
    if let Some(stat) = git_out(dir, &stat_args).await {
        input.push_str("\nChanged files:\n");
        input.push_str(&stat);
    }
    let input: String = input.chars().take(MAX_GEN_INPUT).collect();
    let v = llm
        .generate_json(
            "You write GitHub pull request titles and descriptions from a branch's commits. \
             Title: imperative mood, at most 72 characters, no trailing period. \
             Body: GitHub Markdown, one short paragraph saying what changed and why, then a \
             bullet list of the notable changes. Do not invent details the commits do not show. \
             Reply with JSON {\"title\": string, \"body\": string}.",
            &input,
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                },
                "required": ["title", "body"],
                "additionalProperties": false,
            }),
        )
        .await?;
    let title = v["title"].as_str().map(str::trim).unwrap_or_default();
    if title.is_empty() {
        return Err(ApiError::internal("LLM returned no title"));
    }
    let title: String = title.chars().take(200).collect();
    let body = v["body"].as_str().unwrap_or_default().trim().to_string();
    Ok((title, body))
}

// ---------------------------------------------------------------- registration

/// Register methods, the topic and the capability with the real `gh`.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let cfg = ctx.config.section::<ForgeConfig>("forge")?;
    let gh = Arc::new(SystemGh::new(Duration::from_secs(
        cfg.gh_timeout_secs.unwrap_or(30).max(1),
    )));
    init_with(ctx, reg, &cfg, gh)?;
    Ok(())
}

/// [`init`] with a given gh runner (tests use recorded output).
pub fn init_with(
    ctx: &Ctx,
    reg: &mut Registry,
    cfg: &ForgeConfig,
    gh: Arc<dyn GhRunner>,
) -> anyhow::Result<Arc<Forge>> {
    store::init_schema(ctx)?;
    let forge = Forge::new(ctx, cfg, gh);
    ctx.services.put(forge.clone());

    let f = forge.clone();
    reg.dynamic_capability(move |_ctx| {
        let ok = f.cached_auth();
        async move {
            if ok {
                vec![CAPABILITY.to_string()]
            } else {
                Vec::new()
            }
        }
    });

    let f = forge.clone();
    reg.method(
        "forge.status",
        MethodOpts::agent(
            "Pull request for the workspace's branch, its checks and review state (gh)",
        )
        .mcp(),
        move |req, p: WsParams| {
            let f = f.clone();
            async move {
                f.workspace(&req.caller, &p.workspace).await?;
                f.refresh(&p.workspace).await
            }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.pr.create",
        MethodOpts::agent(
            "Push the branch and open a pull request; title and body generated when omitted",
        )
        .mcp(),
        move |req, p: CreateParams| {
            let f = f.clone();
            async move { f.create(&req.caller, p).await }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.pr.merge",
        MethodOpts::client("Merge the workspace's open pull request (merge, squash or rebase)"),
        move |req, p: MergeParams| {
            let f = f.clone();
            async move { f.merge(&req.caller, p).await }
        },
    );
    let f = forge.clone();
    reg.topic::<WsParams, _, _>(
        TOPIC,
        MethodOpts::client("forge.status of a workspace, polled every 60 s and after each push; delta = full new status"),
        move |req| {
            let f = f.clone();
            async move {
                let p: WsParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                f.workspace(&req.caller, &p.workspace).await?;
                let guard = f.acquire(&p.workspace);
                let snap_f = f.clone();
                let id = p.workspace.clone();
                let snap = Box::pin(async move {
                    serde_json::to_value(snap_f.snapshot(&id).await?).map_err(internal)
                });
                let mut sub = req
                    .ctx
                    .changes
                    .subscribe(TOPIC, Some(&p.workspace), None, snap)
                    .await?;
                sub.events = sub
                    .events
                    .map(move |e| {
                        let _keep = &guard;
                        e
                    })
                    .boxed();
                Ok(sub)
            }
        },
    );
    reg.topic_events::<ForgeStatus, ForgeStatus>(TOPIC);
    Ok(forge)
}

/// Background work: the change-request watch loop, refresh after pushes and
/// when a watch is turned on, and the first `gh auth status` probe.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(forge) = ctx.services.get::<Forge>() else {
        tracing::warn!("forge::start called without init");
        return Ok(());
    };
    let f = forge.clone();
    tokio::spawn(async move {
        f.probe_auth().await;
    });

    let f = forge.clone();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        loop {
            // First pass right away: catches PRs merged while the daemon was down.
            f.watch_pass().await;
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(f.watch_every) => {}
            }
        }
    });

    let mut rx = ctx.events.subscribe();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        loop {
            let ev = tokio::select! {
                _ = cancel.cancelled() => return,
                ev = rx.recv() => ev,
            };
            let ev = match ev {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            let Some(id) = ev.data["workspace_id"].as_str().map(str::to_string) else {
                continue;
            };
            match ev.kind.as_str() {
                "jj.pushed" => {
                    forge.poke(&id);
                }
                // A new watch records the PR's state now, so a later merge is
                // a transition.
                "workspace.updated" if ev.data["auto_archive_on_merge"] == json!(true) => {
                    let f = forge.clone();
                    tokio::spawn(async move {
                        if let Err(e) = f.refresh(&id).await {
                            tracing::debug!(workspace_id = %id, "forge watch start: {}", e.message);
                        }
                    });
                }
                _ => {}
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests;
