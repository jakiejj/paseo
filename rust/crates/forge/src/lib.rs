//! GitHub forge through the `gh` CLI (V7, spec 3.8a and 3.8d): pull request
//! status, create and merge, the `forge.status` topic and change-request
//! watches that archive a workspace when its pull request merges.
//!
//! A pull request points at the workspace's jj bookmark (docs/jj.md,
//! "Changed methods"): create pushes it through `jj.git.push` and passes
//! `--head`, status asks gh for that bookmark's pull request, and the
//! change-request watch compares the merged head with the bookmark's commit.
//! jj workspaces keep git's `HEAD` detached, so nothing here reads it.
//!
//! Every `gh` call goes through a [`GhRunner`] so tests run on recorded
//! output. gh runs in a git checkout of the repository: the workspace when it
//! is colocated, else the project's Main workspace.

mod details;
pub mod gh;
pub mod model;
mod search;
mod store;
pub mod watches;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::services::LlmService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, internal, lock};
use paseo_jj::{Bookmark, Change, Jj, Tools};
use paseo_protocol::types::{Workspace, WorkspaceKind};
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
    /// Agent change-request watch (`change_request.subscribe`) poll
    /// interval; default 15, as TS.
    #[serde(default)]
    pub change_request_poll_secs: Option<u64>,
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
    /// Generated from the bookmark's change descriptions (spec 2.17) when
    /// omitted.
    #[serde(default)]
    pub title: Option<String>,
    /// Generated with the title when omitted.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
    /// Target branch; default the repository's default branch, which is
    /// what jj's `trunk()` follows.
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
/// Caps on what goes into PR text generation.
const MAX_CHANGES: usize = 50;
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

    /// The checkout gh runs in: the workspace when it is a git worktree too,
    /// else the project's Main workspace (non-colocated workspaces, on hosts
    /// with git older than 2.42, have no `.git`).
    async fn gh_dir(&self, w: &Workspace) -> ApiResult<PathBuf> {
        if w.jj.as_ref().is_none_or(|j| j.colocated) {
            return Ok(PathBuf::from(&w.path));
        }
        let list: Vec<Workspace> = self
            .ctx
            .call_internal("workspace.list", json!({ "project_id": w.project_id }))
            .await?;
        list.into_iter()
            .find(|m| m.kind == WorkspaceKind::Main)
            .map(|m| PathBuf::from(m.path))
            .ok_or_else(|| {
                ApiError::failed_precondition("the project has no Main workspace for gh to run in")
            })
    }

    /// `gh pr view <bookmark>` once the workspace's bookmark is on a remote;
    /// `bookmark: None` and `pr: None` before that.
    pub async fn fetch(&self, w: &Workspace) -> ApiResult<ForgeStatus> {
        let mut status = ForgeStatus {
            workspace_id: w.id.clone(),
            bookmark: None,
            pr: None,
        };
        let Some(bm) = bookmark(w).await? else {
            return Ok(status);
        };
        if bm.remotes.is_empty() {
            return Ok(status); // not pushed: gh has nothing to look up
        }
        let dir = self.gh_dir(w).await?;
        let out = self
            .gh(&dir, &["pr", "view", &bm.name, "--json", model::PR_FIELDS])
            .await?;
        status.bookmark = Some(bm.name);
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
    /// workspace asked for it, its bookmark is at the merged head, and no
    /// work sits on top of the bookmark (spec 3.8d).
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
        if let Err(why) = merged_and_done(w, pr.head_sha.as_deref()).await {
            tracing::info!(workspace_id = %w.id, pr_head = ?pr.head_sha, "forge: not archiving, {why}");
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
        // Creating a PR must not publish directly to its base before gh runs.
        let base = clean(p.base.clone());
        if base.as_deref().is_some_and(|b| b.starts_with('-')) {
            return Err(ApiError::bad_request("base must be a branch name"));
        }
        if paseo_workspaces::default_bookmark(&w) == base.as_deref().unwrap_or("main") {
            return Err(ApiError::bad_request(
                "Create the pull request from a workspace with a separate bookmark",
            ));
        }
        // gh needs the head on the remote: set the workspace's bookmark on the
        // top of its stack and push it.
        let pushed: Pushed = self
            .ctx
            .call_internal("jj.git.push", json!({ "workspace_id": w.id }))
            .await?;
        let (title, body) = match (clean(p.title), p.body) {
            (Some(t), Some(b)) => (t, b),
            (title, body) => {
                let (gt, gb) = self.pr_text(&w, &pushed, base.as_deref()).await;
                (title.unwrap_or(gt), body.unwrap_or(gb))
            }
        };
        let dir = self.gh_dir(&w).await?;
        let mut args = vec![
            "pr",
            "create",
            "--head",
            &pushed.bookmark,
            "--title",
            &title,
            "--body",
            &body,
        ];
        if p.draft.unwrap_or(false) {
            args.push("--draft");
        }
        if let Some(b) = &base {
            args.extend(["--base", b.as_str()]);
        }
        let out = self.gh(&dir, &args).await?;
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

    /// Title and body from the pushed changes' descriptions: through the LLM
    /// (2.17) when one is configured, else like `gh pr create --fill` (one
    /// change: its subject and body; several: the bookmark and a list).
    async fn pr_text(
        &self,
        w: &Workspace,
        pushed: &Pushed,
        base: Option<&str>,
    ) -> (String, String) {
        let ws = match jj_workspace(w).await {
            Ok(ws) => Some(ws),
            Err(e) => {
                tracing::warn!(workspace_id = %w.id, "forge: PR text: {}", e.message);
                None
            }
        };
        let range = pr_range(&pushed.commit_id, base);
        let commits = match &ws {
            Some(ws) => pr_commits(ws, &range).await,
            None => Vec::new(),
        };
        if let Some(llm) = self.ctx.services.get::<dyn LlmService>() {
            let stat = match &ws {
                Some(ws) => diff_stat(ws, &range).await,
                None => None,
            };
            match generate(llm.as_ref(), &pushed.bookmark, base, &commits, stat).await {
                Ok(t) => return t,
                Err(e) => tracing::warn!("forge: PR text generation failed: {}", e.message),
            }
        }
        fill_text(&pushed.bookmark, &commits)
    }

    async fn merge(&self, caller: &Caller, p: MergeParams) -> ApiResult<ForgeStatus> {
        let w = self.workspace(caller, &p.workspace).await?;
        // Records `open` first, so the merge below is a transition the
        // change-request watch acts on.
        let before = self.refresh(&w.id).await?;
        let pr = before
            .pr
            .ok_or_else(|| ApiError::not_found("the bookmark has no pull request"))?;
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
        let dir = self.gh_dir(&w).await?;
        let out = self.gh(&dir, &args).await?;
        if !out.success() {
            return Err(gh::error("pr merge", &out));
        }
        tracing::info!(workspace_id = %w.id, number = pr.number, "forge: pull request merged by request");
        match self.refresh(&w.id).await {
            Ok(s) => Ok(s),
            // Archived on merge: the directory is gone.
            Err(_) => Ok(ForgeStatus {
                workspace_id: w.id,
                bookmark: before.bookmark,
                pr: None,
            }),
        }
    }
}

fn clean(s: Option<String>) -> Option<String> {
    s.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// What `jj.git.push` answers.
#[derive(Debug, Deserialize)]
struct Pushed {
    bookmark: String,
    commit_id: String,
}

/// jj on the daemon's `PATH`, looked up once per process.
async fn host_jj() -> ApiResult<Jj> {
    static TOOLS: tokio::sync::OnceCell<Tools> = tokio::sync::OnceCell::const_new();
    TOOLS
        .get_or_init(|| Tools::detect_from_env(None))
        .await
        .jj()
}

/// The jj workspace behind `w`; `failed_precondition` for a directory that
/// is not one (a plain directory, or a git worktree from before jj).
async fn jj_workspace(w: &Workspace) -> ApiResult<paseo_jj::Workspace> {
    let name = w.jj.as_ref().map(|j| j.name.clone()).ok_or_else(|| {
        ApiError::failed_precondition(format!("{} is not a jj workspace", w.path))
    })?;
    Ok(paseo_jj::Workspace::new(host_jj().await?, &w.path, name))
}

/// The workspace's bookmark as jj has it; `None` before jj knows it (it
/// exists once pushed or set) or when `w` is not a jj workspace.
async fn bookmark(w: &Workspace) -> ApiResult<Option<Bookmark>> {
    if w.jj.is_none() {
        return Ok(None);
    }
    let name = paseo_workspaces::default_bookmark(w);
    let ws = jj_workspace(w).await?;
    Ok(ws.bookmarks().await?.into_iter().find(|b| b.name == name))
}

/// Ok when the workspace is done with the merged pull request: its bookmark
/// is at `head`, and nothing non-empty sits between the bookmark and `@`.
/// Else why not.
async fn merged_and_done(w: &Workspace, head: Option<&str>) -> Result<(), String> {
    let bm = bookmark(w).await.map_err(|e| e.message)?;
    let at = bm.as_ref().and_then(|b| b.commit_id.as_deref());
    if at.is_none() || at != head {
        return Err(format!("the bookmark is at {at:?}, not the merged head"));
    }
    let ws = jj_workspace(w).await.map_err(|e| e.message)?;
    let since = format!("{}..@ ~ empty()", at.unwrap_or_default());
    match ws.log(&since, 1, false).await {
        Ok(after) if after.is_empty() => Ok(()),
        Ok(_) => Err("the workspace has changes after the bookmark".into()),
        Err(e) => Err(e.message),
    }
}

/// The changes a pull request from `commit` into `base` carries: ancestors of
/// `commit` not on trunk, nor on `base` when one is given.
fn pr_range(commit: &str, base: Option<&str>) -> String {
    let mut on = "trunk()".to_string();
    if let Some(b) = base {
        // A jj string literal: JSON's escapes are a subset jj reads.
        let q = serde_json::Value::from(b).to_string();
        on.push_str(&format!(
            " | bookmarks(exact:{q}) | remote_bookmarks(exact:{q})"
        ));
    }
    format!("::{commit} ~ ::({on})")
}

/// A change on the bookmark: its description's first line and the rest.
#[derive(Debug, Clone)]
struct Commit {
    subject: String,
    body: String,
}

/// The described changes in `range`, oldest first, at most [`MAX_CHANGES`].
async fn pr_commits(ws: &paseo_jj::Workspace, range: &str) -> Vec<Commit> {
    match ws.log(range, MAX_CHANGES, false).await {
        Ok(changes) => changes.iter().rev().filter_map(commit).collect(),
        Err(e) => {
            tracing::warn!("forge: changes for the PR text: {}", e.message);
            Vec::new()
        }
    }
}

fn commit(c: &Change) -> Option<Commit> {
    let (subject, body) = c
        .description
        .split_once('\n')
        .unwrap_or((&c.description, ""));
    let subject = subject.trim();
    (!subject.is_empty()).then(|| Commit {
        subject: subject.to_string(),
        body: body.trim().to_string(),
    })
}

/// `jj diff --stat` over `range`.
async fn diff_stat(ws: &paseo_jj::Workspace, range: &str) -> Option<String> {
    let out = ws
        .read()
        .run(&["diff", "--stat", &format!("--revisions={range}")])
        .await;
    match out {
        Ok(s) if !s.trim().is_empty() => Some(s.trim_end().to_string()),
        Ok(_) => None,
        Err(e) => {
            tracing::debug!("forge: diff stat for the PR text: {}", e.message);
            None
        }
    }
}

fn fill_text(bookmark: &str, commits: &[Commit]) -> (String, String) {
    match commits {
        [one] => (one.subject.clone(), one.body.clone()),
        [] => (bookmark.to_string(), String::new()),
        many => (
            bookmark.to_string(),
            many.iter()
                .map(|c| format!("- {}", c.subject))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

async fn generate(
    llm: &dyn LlmService,
    bookmark: &str,
    base: Option<&str>,
    commits: &[Commit],
    stat: Option<String>,
) -> ApiResult<(String, String)> {
    let mut input = format!("Bookmark: {bookmark}\n");
    if let Some(b) = base {
        input.push_str(&format!("Base: {b}\n"));
    }
    input.push_str("\nChanges (oldest first):\n");
    for c in commits {
        input.push_str(&format!("- {}\n", c.subject));
        if !c.body.is_empty() {
            for l in c.body.lines() {
                input.push_str(&format!("  {l}\n"));
            }
        }
    }
    if let Some(stat) = stat {
        input.push_str("\nChanged files:\n");
        input.push_str(&stat);
    }
    let input: String = input.chars().take(MAX_GEN_INPUT).collect();
    let v = llm
        .generate_json(
            "You write GitHub pull request titles and descriptions from a branch's changes. \
             Title: imperative mood, at most 72 characters, no trailing period. \
             Body: GitHub Markdown, one short paragraph saying what changed and why, then a \
             bullet list of the notable changes. Do not invent details the changes do not show. \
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
                vec![
                    CAPABILITY.to_string(),
                    "github.pr.details".into(),
                    "github.search".into(),
                ]
            } else {
                Vec::new()
            }
        }
    });

    let f = forge.clone();
    reg.method(
        "forge.status",
        MethodOpts::agent(
            "Pull request for the workspace's bookmark, its checks and review state (gh)",
        )
        .permission(Permission::WorkspaceRead)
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
            "Push the workspace's bookmark and open a pull request for it; title and body generated when omitted",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: CreateParams| {
            let f = f.clone();
            async move { f.create(&req.caller, p).await }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.pr.merge",
        MethodOpts::client("Merge the workspace's open pull request (merge, squash or rebase)")
            .permission(Permission::WorkspaceWrite),
        move |req, p: MergeParams| {
            let f = f.clone();
            async move { f.merge(&req.caller, p).await }
        },
    );
    details::register(reg, &forge);
    search::register(reg, &forge);
    let watches = watches::Watches::new(
        watches::source::Router::new().with(
            "github",
            Arc::new(watches::github::GitHubSource::new(forge.gh.clone())),
        ),
        Arc::new(watches::AgentsHost { ctx: ctx.clone() }),
        Arc::new(watches::SqliteStore { ctx: ctx.clone() }),
        Duration::from_secs(cfg.change_request_poll_secs.unwrap_or(15).max(1)),
        ctx.cancel.child_token(),
    );
    watches::register(reg, &watches);
    ctx.services.put(watches);
    ctx.services
        .put::<dyn paseo_core::agent_api::ChangeRequestWaits>(Arc::new(
            watches::WaitSource::Local(ctx.db.clone()),
        ));
    let f = forge.clone();
    reg.topic::<WsParams, _, _>(
        TOPIC,
        MethodOpts::client("forge.status of a workspace, polled every 60 s and after each push; delta = full new status").permission(Permission::WorkspaceRead),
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

    if let Some(w) = ctx.services.get::<watches::Watches>() {
        // Restores the saved watches and queues the digests a restart
        // interrupted.
        w.start().await;
    }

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

    let watches = ctx.services.get::<watches::Watches>();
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
                "agent.archived" => {
                    let (Some(w), Some(agent)) = (
                        watches.clone(),
                        ev.data["agent_id"].as_str().map(str::to_string),
                    ) else {
                        continue;
                    };
                    tokio::spawn(async move {
                        if let Err(e) = w.archive(&agent).await {
                            tracing::warn!(
                                agent,
                                "could not end an archived agent's change request watches: {}",
                                e.message
                            );
                        }
                    });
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

/// Daemon shutdown: queue the change-request digests still buffered, so
/// they reach the agents now rather than at the next start.
pub async fn shutdown(ctx: &Ctx) {
    if let Some(w) = ctx.services.get::<watches::Watches>() {
        if tokio::time::timeout(Duration::from_secs(5), w.close())
            .await
            .is_err()
        {
            tracing::warn!(
                "change request digests not queued within 5s; they are queued at the next start"
            );
        }
    }
}

#[cfg(test)]
mod tests;
