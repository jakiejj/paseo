//! Drives the crate through a real `Ctx` with `paseo-workspaces`, real git
//! repositories in temp dirs and a scripted gh fed recorded JSON.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{SubEvent, Subscription};

use super::*;

const OPEN: &str = include_str!("../tests/fixtures/pr_view_open.json");
const MERGED: &str = include_str!("../tests/fixtures/pr_view_merged.json");
const AUTH_OK: &str = include_str!("../tests/fixtures/auth_status_ok.txt");
const AUTH_OUT: &str = include_str!("../tests/fixtures/auth_status_logged_out.txt");
const MERGED_SHA: &str = "9f2c1e0b7a6d5c4b3a291807f6e5d4c3b2a19080";

/// Answers by the first two args (`pr view`, `auth status`): queued answers
/// first, then the sticky one. Records every call.
#[derive(Default)]
struct FakeGh {
    queued: Mutex<HashMap<String, VecDeque<GhOutput>>>,
    sticky: Mutex<HashMap<String, GhOutput>>,
    calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
}

impl FakeGh {
    fn set(&self, key: &str, out: GhOutput) {
        lock(&self.sticky).insert(key.into(), out);
    }
    fn then(&self, key: &str, out: GhOutput) {
        lock(&self.queued)
            .entry(key.into())
            .or_default()
            .push_back(out);
    }
    fn calls(&self, key: &str) -> Vec<(PathBuf, Vec<String>)> {
        lock(&self.calls)
            .iter()
            .filter(|(_, a)| a[..2.min(a.len())].join(" ") == key)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl GhRunner for FakeGh {
    async fn run(&self, cwd: &Path, args: &[String]) -> ApiResult<GhOutput> {
        lock(&self.calls).push((cwd.to_path_buf(), args.to_vec()));
        let key = args[..2.min(args.len())].join(" ");
        if let Some(out) = lock(&self.queued)
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
        {
            return Ok(out);
        }
        Ok(lock(&self.sticky)
            .get(&key)
            .cloned()
            .unwrap_or_else(|| GhOutput::fail(1, format!("unexpected gh {key}"))))
    }
}

struct FakeLlm;

#[async_trait]
impl LlmService for FakeLlm {
    async fn generate_json(&self, _i: &str, input: &str, _s: Value) -> ApiResult<Value> {
        assert!(input.contains("Add feature"), "{input}");
        Ok(json!({"title": "  Add the feature  ", "body": "Adds it.\n\n- feature"}))
    }
}

struct Env {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    remote: PathBuf,
    ctx: Ctx,
    forge: Arc<Forge>,
    gh: Arc<FakeGh>,
}

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => panic!("git {args:?}: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("git {args:?}: {e}"),
    }
}

fn client() -> Caller {
    Caller::Client {
        name: "test".into(),
    }
}

async fn env() -> anyhow::Result<Env> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    sh(&remote, &["init", "-q", "--bare", "-b", "main"]);
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "Test"],
        &["config", "commit.gpgsign", "false"],
        &["add", "-A"],
        &["commit", "-q", "-m", "init"],
        &["remote", "add", "origin", &remote.to_string_lossy()],
        &["push", "-q", "-u", "origin", "main"],
    ] {
        sh(&repo, args);
    }
    // Paseo opens only jj repos; users colocate once.
    let jj = std::process::Command::new("jj")
        .args(["git", "init", "--colocate"])
        .current_dir(&repo)
        .output()?;
    assert!(
        jj.status.success(),
        "{}",
        String::from_utf8_lossy(&jj.stderr)
    );
    let config = Config {
        home: tmp.path().join("home"),
        ..Config::default()
    };
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_workspaces::init(&ctx, &mut reg).await?;
    let gh = Arc::new(FakeGh::default());
    let cfg = ForgeConfig {
        status_poll_secs: Some(3600),
        watch_poll_secs: Some(3600),
        gh_timeout_secs: None,
    };
    let forge = init_with(&ctx, &mut reg, &cfg, gh.clone())?;
    ctx.install_registry(reg);
    Ok(Env {
        repo: std::fs::canonicalize(&repo)?,
        remote,
        _tmp: tmp,
        ctx,
        forge,
        gh,
    })
}

impl Env {
    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.ctx
            .call_local(client(), method, params, None, None)
            .await
    }

    /// A daemon-made workspace on `branch` with one commit; returns (id, path,
    /// HEAD). jj workspaces have no branch checked out: the git branch is made
    /// here, as a user would, until forge keys on bookmarks (docs/jj.md chunk 7).
    async fn worktree(&self, branch: &str) -> anyhow::Result<(String, PathBuf, String)> {
        let opened = self
            .call("project.open", json!({"path": self.repo}))
            .await?;
        let w = self
            .call(
                "workspace.create",
                json!({"project_id": opened["project"]["id"], "bookmark": branch}),
            )
            .await?;
        let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
        sh(&path, &["checkout", "-q", "-b", branch]);
        std::fs::write(path.join("b.txt"), "two\n")?;
        sh(&path, &["add", "-A"]);
        sh(
            &path,
            &["commit", "-q", "-m", "Add feature", "-m", "Details here."],
        );
        let head = sh(&path, &["rev-parse", "HEAD"]);
        Ok((w["id"].as_str().unwrap_or_default().into(), path, head))
    }
}

fn merged_at(head: &str) -> GhOutput {
    GhOutput::ok(MERGED.replace(MERGED_SHA, head))
}

#[tokio::test]
async fn status_reads_the_branch_pr_in_the_workspace_dir() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, _) = e.worktree("feat/login").await?;
    e.gh.then("pr view", GhOutput::ok(OPEN));
    let s = e.call("forge.status", json!({"workspace": id})).await?;
    assert_eq!(s["workspace_id"], json!(id));
    assert_eq!(s["branch"], json!("feat/login"));
    assert_eq!(s["pr"]["number"], json!(42));
    assert_eq!(s["pr"]["state"], json!("open"));
    assert_eq!(s["pr"]["checks_state"], json!("failure"));
    assert_eq!(s["pr"]["review_decision"], json!("review_required"));
    let calls = e.gh.calls("pr view");
    assert_eq!(calls[0].0, path);
    assert!(calls[0].1.contains(&"--json".to_string()));

    e.gh.then(
        "pr view",
        GhOutput::fail(1, "no pull requests found for branch \"feat/login\""),
    );
    let s = e.call("forge.status", json!({"workspace_id": id})).await?;
    assert_eq!(s["pr"], Value::Null);

    e.gh.then(
        "pr view",
        GhOutput::fail(
            4,
            "To get started with GitHub CLI, please run:  gh auth login",
        ),
    );
    let err = e.call("forge.status", json!({"workspace": id})).await.err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("unavailable"));
    let err = e
        .call("forge.status", json!({"workspace": "wks_nope"}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("not_found"));
    Ok(())
}

#[tokio::test]
async fn auto_archive_needs_open_to_merged_and_the_merged_head() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, head) = e.worktree("feat/login").await?;
    let w = e
        .call(
            "workspace.update",
            json!({"id": id, "auto_archive_on_merge": true}),
        )
        .await?;
    assert_eq!(w["auto_archive_on_merge"], json!(true));
    let listed = e.call("workspace.get", json!({"id": id})).await?;
    assert_eq!(listed["auto_archive_on_merge"], json!(true));

    // Merged the first time it is seen: no transition, no archive.
    e.gh.then("pr view", merged_at(&head));
    e.forge.watch_pass().await;
    assert!(path.exists());

    // Open, then merged with another head (local commits since): kept.
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.forge.watch_pass().await;
    e.gh.then("pr view", GhOutput::ok(MERGED));
    e.forge.watch_pass().await;
    assert!(path.exists());
    assert_eq!(
        e.call("workspace.get", json!({"id": id})).await?["archived"],
        json!(false)
    );

    // Open, then merged at HEAD: archived and the worktree removed.
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.forge.watch_pass().await;
    e.gh.then("pr view", merged_at(&head));
    e.forge.watch_pass().await;
    assert_eq!(
        e.call("workspace.get", json!({"id": id})).await?["archived"],
        json!(true)
    );
    assert!(!path.exists());
    // The branch stays (archive never deletes branches).
    sh(&e.repo, &["rev-parse", "--verify", "feat/login"]);
    Ok(())
}

#[tokio::test]
async fn watches_only_flagged_workspaces() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, head) = e.worktree("feat/a").await?;
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.gh.then("pr view", merged_at(&head));
    e.forge.watch_pass().await;
    e.forge.watch_pass().await;
    assert!(e.gh.calls("pr view").is_empty(), "unflagged: never polled");
    // Turned off again: not archived.
    e.call(
        "workspace.update",
        json!({"id": id, "auto_archive_on_merge": true}),
    )
    .await?;
    e.forge.refresh(&id).await?;
    e.call(
        "workspace.update",
        json!({"id": id, "auto_archive_on_merge": false}),
    )
    .await?;
    e.forge.refresh(&id).await?;
    assert!(path.exists());
    Ok(())
}

#[tokio::test]
async fn create_pushes_and_generates_title_and_body() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, _) = e.worktree("feat/gen").await?;
    let mut events = e.ctx.events.subscribe();
    e.ctx.services.put::<dyn LlmService>(Arc::new(FakeLlm));
    e.gh.set(
        "pr create",
        GhOutput::ok("https://github.com/acme/app/pull/43\n"),
    );
    e.gh.set("pr view", GhOutput::ok(OPEN));
    let r = e
        .call("forge.pr.create", json!({"workspace": id, "draft": true}))
        .await?;
    assert_eq!(r["url"], json!("https://github.com/acme/app/pull/43"));
    assert_eq!(r["number"], json!(43));
    assert_eq!(r["status"]["pr"]["number"], json!(42));
    // Create pushed the bookmark through `jj.git.push` first.
    let remote_ref = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "refs/heads/feat/gen"])
        .current_dir(&e.remote)
        .output()?;
    assert!(remote_ref.status.success());
    let mut pushed = false;
    while let Ok(ev) = events.try_recv() {
        pushed |= ev.kind == "jj.pushed";
    }
    assert!(pushed, "jj.pushed");

    let calls = e.gh.calls("pr create");
    let (cwd, args) = &calls[0];
    assert_eq!(cwd, &path);
    let at = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    assert_eq!(at("--title").as_deref(), Some("Add the feature"));
    assert_eq!(at("--body").as_deref(), Some("Adds it.\n\n- feature"));
    assert!(args.contains(&"--draft".to_string()));
    assert!(!args.contains(&"--base".to_string()));
    Ok(())
}

#[tokio::test]
async fn create_without_llm_fills_from_commits() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, _, _) = e.worktree("feat/fill").await?;
    e.gh.set(
        "pr create",
        GhOutput::ok("https://github.com/acme/app/pull/44"),
    );
    e.gh.set("pr view", GhOutput::ok(OPEN));
    e.call("forge.pr.create", json!({"workspace": id, "base": "main"}))
        .await?;
    let (_, args) = e.gh.calls("pr create").remove(0);
    let at = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    // One commit since main: its subject and body, like `gh pr create --fill`.
    assert_eq!(at("--title").as_deref(), Some("Add feature"));
    assert_eq!(at("--body").as_deref(), Some("Details here."));
    assert_eq!(at("--base").as_deref(), Some("main"));

    // A given title is used as is; an existing PR is a conflict.
    e.gh.then(
        "pr create",
        GhOutput::fail(1, "a pull request for branch \"feat/fill\" into branch \"main\" already exists:\nhttps://github.com/acme/app/pull/44"),
    );
    let err = e
        .call(
            "forge.pr.create",
            json!({"workspace": id, "title": "Mine", "body": ""}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("conflict"));
    let (_, args) = e.gh.calls("pr create").remove(1);
    assert!(args.windows(2).any(|w| w == ["--title", "Mine"]));
    Ok(())
}

#[tokio::test]
async fn merge_runs_gh_and_archives_a_watched_workspace() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, head) = e.worktree("feat/login").await?;
    e.call(
        "workspace.update",
        json!({"id": id, "auto_archive_on_merge": true}),
    )
    .await?;
    let open = OPEN.replace("3b1f0c9d8e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c", &head);
    e.gh.then("pr view", GhOutput::ok(open));
    e.gh.then("pr view", merged_at(&head));
    e.gh.set("pr merge", GhOutput::ok(""));
    e.call(
        "forge.pr.merge",
        json!({"workspace": id, "method": "squash"}),
    )
    .await?;
    let (_, args) = e.gh.calls("pr merge").remove(0);
    assert_eq!(&args[..4], ["pr", "merge", "42", "--squash"]);
    assert!(
        args.windows(2)
            .any(|w| w == ["--match-head-commit", head.as_str()])
    );
    assert!(!args.iter().any(|a| a.contains("delete")));
    assert!(!path.exists(), "archived on merge");

    // Nothing open to merge.
    let e2 = env().await?;
    let (id2, _, _) = e2.worktree("feat/x").await?;
    e2.gh.set("pr view", GhOutput::ok(MERGED));
    let err = e2
        .call(
            "forge.pr.merge",
            json!({"workspace": id2, "method": "merge"}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    let err = e2
        .call(
            "forge.pr.merge",
            json!({"workspace": id2, "method": "fast"}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));
    Ok(())
}

async fn next_delta(sub: &mut Subscription) -> anyhow::Result<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), sub.events.next()).await? {
            Some(SubEvent::Delta { delta, .. }) => return Ok(delta),
            Some(_) => continue,
            None => anyhow::bail!("subscription ended"),
        }
    }
}

#[tokio::test]
async fn topic_snapshot_then_refresh_after_push() -> anyhow::Result<()> {
    let e = env().await?;
    start(&e.ctx).await?;
    let (id, _, _) = e.worktree("feat/topic").await?;
    e.gh.set(
        "pr view",
        GhOutput::fail(1, "no pull requests found for branch \"feat/topic\""),
    );
    let mut sub = e
        .ctx
        .subscribe_local(client(), TOPIC, json!({"workspace": id}), None)
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(snap["pr"], Value::Null);
    assert_eq!(snap["branch"], json!("feat/topic"));

    // A push through the daemon refreshes at once (the poll is an hour here).
    e.gh.set("pr view", GhOutput::ok(OPEN));
    e.ctx.events.emit(
        "jj.pushed",
        json!({"workspace_id": id, "bookmark": "feat/topic", "commit_id": "0"}),
    );
    let d = next_delta(&mut sub).await?;
    assert_eq!(d["pr"]["number"], json!(42));

    // Unchanged results are not re-sent; the poller stops with the last subscriber.
    assert!(lock(&e.forge.pollers).contains_key(&id));
    drop(sub);
    assert!(!lock(&e.forge.pollers).contains_key(&id));
    Ok(())
}

#[tokio::test]
async fn capability_follows_gh_auth_status() -> anyhow::Result<()> {
    let e = env().await?;
    e.gh.set("auth status", GhOutput::fail(1, AUTH_OUT));
    assert!(!e.forge.probe_auth().await);
    assert!(!e.ctx.capabilities().await.contains(&CAPABILITY.to_string()));
    let mut ok = GhOutput::ok("");
    ok.stderr = AUTH_OK.into();
    e.gh.set("auth status", ok);
    assert!(e.forge.probe_auth().await);
    assert!(e.ctx.capabilities().await.contains(&CAPABILITY.to_string()));
    // Cached: no new probe within the TTL.
    let n = e.gh.calls("auth status").len();
    e.ctx.capabilities().await;
    tokio::task::yield_now().await;
    assert_eq!(e.gh.calls("auth status").len(), n);
    Ok(())
}
