//! Drives the crate through a real `Ctx` with `paseo-workspaces`, real jj
//! repositories (colocated, pushing to a bare git remote) in temp dirs and a
//! scripted gh fed recorded JSON.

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

fn run(bin: &str, dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(bin)
        .args(args)
        .current_dir(dir)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => panic!("{bin} {args:?}: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("{bin} {args:?}: {e}"),
    }
}

fn sh(dir: &Path, args: &[&str]) -> String {
    run("git", dir, args)
}

fn jj(dir: &Path, args: &[&str]) -> String {
    run("jj", dir, args)
}

/// The commit a bookmark points at, as jj has it.
fn bookmark_commit(dir: &Path, name: &str) -> String {
    jj(dir, &["log", "--no-graph", "-r", name, "-T", "commit_id"])
}

fn client() -> Caller {
    Caller::client("test")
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
    jj(&repo, &["git", "init", "--colocate"]);
    jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
    jj(
        &repo,
        &["config", "set", "--repo", "user.email", "t@example.com"],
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
        change_request_poll_secs: Some(3600),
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

    /// A daemon-made workspace with bookmark `bookmark` and one described
    /// change, pushed; returns (id, path, the bookmark's commit).
    async fn worktree(&self, bookmark: &str) -> anyhow::Result<(String, PathBuf, String)> {
        let (id, path) = self.unpushed(bookmark).await?;
        self.call("jj.git.push", json!({"workspace_id": id}))
            .await?;
        let head = bookmark_commit(&path, bookmark);
        Ok((id, path, head))
    }

    /// Like [`Env::worktree`], before the first push: the bookmark is only a
    /// name.
    async fn unpushed(&self, bookmark: &str) -> anyhow::Result<(String, PathBuf)> {
        let opened = self
            .call("project.open", json!({"path": self.repo}))
            .await?;
        let w = self
            .call(
                "workspace.create",
                json!({"project_id": opened["project"]["id"], "bookmark": bookmark}),
            )
            .await?;
        let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
        std::fs::write(path.join("b.txt"), "two\n")?;
        jj(&path, &["commit", "-m", "Add feature\n\nDetails here."]);
        Ok((w["id"].as_str().unwrap_or_default().into(), path))
    }
}

fn merged_at(head: &str) -> GhOutput {
    GhOutput::ok(MERGED.replace(MERGED_SHA, head))
}

#[tokio::test]
async fn status_reads_the_bookmark_pr_in_the_workspace_dir() -> anyhow::Result<()> {
    let e = env().await?;
    // Not pushed: no bookmark, and gh is not asked.
    let (draft, _) = e.unpushed("feat/draft").await?;
    let s = e.call("forge.status", json!({"workspace": draft})).await?;
    assert_eq!(s.get("bookmark"), None, "{s}");
    assert_eq!(s["pr"], Value::Null);
    assert!(e.gh.calls("pr view").is_empty());

    let (id, path, _) = e.worktree("feat/login").await?;
    e.gh.then("pr view", GhOutput::ok(OPEN));
    let s = e.call("forge.status", json!({"workspace": id})).await?;
    assert_eq!(s["workspace_id"], json!(id));
    assert_eq!(s["bookmark"], json!("feat/login"));
    assert_eq!(s["pr"]["number"], json!(42));
    assert_eq!(s["pr"]["state"], json!("open"));
    assert_eq!(s["pr"]["checks_state"], json!("failure"));
    assert_eq!(s["pr"]["review_decision"], json!("review_required"));
    let calls = e.gh.calls("pr view");
    assert_eq!(calls[0].0, path);
    // jj leaves git's HEAD detached: gh is told which branch.
    assert_eq!(&calls[0].1[..4], ["pr", "view", "feat/login", "--json"]);

    // A workspace that is not a git worktree (git older than 2.42) has no
    // `.git`: gh runs in the project's Main workspace instead.
    let mut w = e.ctx.workspace(&id).await?;
    if let Some(j) = w.jj.as_mut() {
        j.colocated = false;
    }
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.forge.fetch(&w).await?;
    assert_eq!(e.gh.calls("pr view")[1].0, e.repo);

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

    // Merged at the bookmark, but with work committed on top of it: kept.
    std::fs::write(path.join("c.txt"), "three\n")?;
    jj(&path, &["commit", "-m", "More"]);
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.forge.watch_pass().await;
    e.gh.then("pr view", merged_at(&head));
    e.forge.watch_pass().await;
    assert!(path.exists());

    // Open, then merged at the bookmark with nothing on top: archived and
    // the directory removed.
    jj(&path, &["abandon", "@-"]);
    e.gh.then("pr view", GhOutput::ok(OPEN));
    e.forge.watch_pass().await;
    e.gh.then("pr view", merged_at(&head));
    e.forge.watch_pass().await;
    assert_eq!(
        e.call("workspace.get", json!({"id": id})).await?["archived"],
        json!(true)
    );
    assert!(!path.exists());
    // The bookmark stays (archive never deletes bookmarks).
    assert_eq!(bookmark_commit(&e.repo, "feat/login"), head);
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
async fn create_rejects_main_before_pushing_to_it() -> anyhow::Result<()> {
    let e = env().await?;
    let opened = e.call("project.open", json!({"path": e.repo})).await?;
    let before = bookmark_commit(&e.repo, "main");
    std::fs::write(e.repo.join("b.txt"), "two\n")?;
    jj(&e.repo, &["commit", "-m", "Unpublished"]);
    let error = e
        .call(
            "forge.pr.create",
            json!({"workspace": opened["workspace"]["id"]}),
        )
        .await
        .unwrap_err();
    assert!(error.message.contains("separate bookmark"), "{error:?}");
    assert_eq!(bookmark_commit(&e.repo, "main"), before);
    Ok(())
}

#[tokio::test]
async fn create_pushes_and_generates_title_and_body() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path) = e.unpushed("feat/gen").await?;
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
    let head = bookmark_commit(&path, "feat/gen");
    assert_eq!(sh(&e.remote, &["rev-parse", "refs/heads/feat/gen"]), head);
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
    assert_eq!(at("--head").as_deref(), Some("feat/gen"));
    assert_eq!(at("--title").as_deref(), Some("Add the feature"));
    assert_eq!(at("--body").as_deref(), Some("Adds it.\n\n- feature"));
    assert!(args.contains(&"--draft".to_string()));
    assert!(!args.contains(&"--base".to_string()));
    Ok(())
}

#[tokio::test]
async fn create_without_llm_fills_from_change_descriptions() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, path, _) = e.worktree("feat/fill").await?;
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
    // One change since main: its subject and body, like `gh pr create --fill`.
    assert_eq!(at("--head").as_deref(), Some("feat/fill"));
    assert_eq!(at("--title").as_deref(), Some("Add feature"));
    assert_eq!(at("--body").as_deref(), Some("Details here."));
    assert_eq!(at("--base").as_deref(), Some("main"));

    // Two changes: the bookmark moves to the newer one, and the text is the
    // bookmark name and a list, oldest first.
    std::fs::write(path.join("c.txt"), "three\n")?;
    jj(&path, &["commit", "-m", "Second change"]);
    e.call("forge.pr.create", json!({"workspace": id})).await?;
    let (_, args) = e.gh.calls("pr create").remove(1);
    let at = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    assert_eq!(at("--title").as_deref(), Some("feat/fill"));
    assert_eq!(
        at("--body").as_deref(),
        Some("- Add feature\n- Second change")
    );
    assert_eq!(
        sh(&e.remote, &["rev-parse", "refs/heads/feat/fill"]),
        bookmark_commit(&path, "feat/fill")
    );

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
    let (_, args) = e.gh.calls("pr create").remove(2);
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
    assert_eq!(snap["bookmark"], json!("feat/topic"));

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

#[tokio::test]
async fn pr_sheet_reads_and_revalidates_actions() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, _, head) = e.worktree("feat/login").await?;
    e.gh.set(
        "pr view",
        GhOutput::ok(OPEN.replace("3b1f0c9d8e7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c", &head)),
    );
    let target = json!({"workspace":id,"number":42,"head_sha":head});
    let mut repo = json!({"autoMergeAllowed":true,"squashMergeAllowed":true,"pullRequest":{
        "headRefOid":head,"state":"OPEN","mergeStateStatus":"BLOCKED","viewerCanEnableAutoMerge":true,"isMergeQueueEnabled":false,"isInMergeQueue":false,
        "reviews":{"nodes":[{"submittedAt":"2","state":"APPROVED"}]},
        "comments":{"nodes":[{"createdAt":"1","body":"hello"}]},
        "reviewThreads":{"nodes":[{"path":"a.rs","line":9,"isResolved":true,"comments":{"nodes":[{"createdAt":"3","body":"fix"}],"pageInfo":{"hasNextPage":true}}}]}
    }});
    let graph = |r: &Value| {
        e.gh.set(
            "api graphql",
            GhOutput::ok(json!({"data":{"repository":r}}).to_string()),
        )
    };
    graph(&repo);
    let timeline = e.call("forge.pr.timeline", target.clone()).await?;
    assert_eq!(timeline["items"][0]["body"], "hello");
    assert_eq!(timeline["items"][1]["review"], "APPROVED");
    assert_eq!(timeline["items"][2]["line"], 9);
    assert_eq!(timeline["truncated"], true);
    let facts = e.call("forge.pr.auto_merge", target.clone()).await?;
    assert_eq!(facts["methods"], json!(["squash"]));
    e.gh.set("pr merge", GhOutput::ok(""));
    let mut params = json!({"target":target,"enabled":true,"method":"squash"});
    e.call("forge.pr.set_auto_merge", params.clone()).await?;
    assert_eq!(
        e.gh.calls("pr merge")[0].1,
        [
            "pr",
            "merge",
            "42",
            "--auto",
            "--squash",
            "--match-head-commit",
            &head
        ]
    );
    repo["pullRequest"]["isInMergeQueue"] = json!(true);
    graph(&repo);
    assert!(
        e.call("forge.pr.set_auto_merge", params.clone())
            .await
            .is_err()
    );
    repo["pullRequest"]["autoMergeRequest"] = json!({"mergeMethod":"SQUASH"});
    repo["pullRequest"]["viewerCanDisableAutoMerge"] = json!(true);
    graph(&repo);
    params["enabled"] = json!(false);
    e.call("forge.pr.set_auto_merge", params.clone()).await?;
    params["target"]["head_sha"] = json!("stale");
    assert!(e.call("forge.pr.set_auto_merge", params).await.is_err());
    assert_eq!(e.gh.calls("pr merge").len(), 2);
    assert_eq!(
        e.gh.calls("pr merge")[1].1,
        ["pr", "merge", "42", "--disable-auto"]
    );
    for (path, response) in [
        ("check-runs/5010", r#"{"output":{"title":"test failed"}}"#),
        (
            "check-runs/5010/annotations?per_page=20",
            r#"[{"path":"test.rs","start_line":4,"message":"panic"}]"#,
        ),
        (
            "actions/runs/1002/jobs?per_page=100",
            r#"{"jobs":[{"id":5010,"name":"test","conclusion":"failure"}]}"#,
        ),
        ("actions/jobs/5010/logs", "log tail"),
    ] {
        e.gh.set(
            &format!("api repos/{{owner}}/{{repo}}/{path}"),
            GhOutput::ok(response),
        );
    }
    let details = e
        .call(
            "forge.check.details",
            json!({"target":target,"url":"https://github.com/acme/app/actions/runs/1002/job/5010"}),
        )
        .await?;
    assert_eq!(details["annotations"][0], "test.rs:4 panic");
    assert_eq!(details["failed_jobs"][0], "test\nlog tail");
    assert!(
        e.call(
            "forge.check.details",
            json!({"target":target,"url":"https://github.com/acme/app/actions/runs/1001/job/5003"})
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn pr_sheet_search_references_by_kind() -> anyhow::Result<()> {
    let e = env().await?;
    let (id, _, _) = e.worktree("feat/login").await?;
    e.gh.set("pr list", GhOutput::ok(format!("[{OPEN}]")));
    e.gh.set("issue list", GhOutput::ok(r#"[{"number":9,"title":"Bug","state":"OPEN","url":"https://github.com/acme/app/issues/9","labels":[{"name":"bug"}],"updatedAt":"2026-10-01"}]"#));
    let items=e.call("forge.search",json!({"workspace":id,"query":"https://github.com/acme/app/pull/42#x","kinds":["change_request"]})).await?;
    assert_eq!(items[0]["head_ref_name"], "feat/login");
    assert!(e.gh.calls("issue list").is_empty());
    assert_eq!(e.gh.calls("pr list")[0].1[3], "42");
    let items = e
        .call("forge.search", json!({"workspace":id,"query":""}))
        .await?;
    assert_eq!(items[0]["labels"], json!(["bug"]));
    assert_eq!(items[1]["kind"], "change_request");
    Ok(())
}

/// Agent change-request watches are for agents only, and their records
/// round-trip through the daemon's database.
#[tokio::test]
async fn change_request_watches_are_agent_only_and_saved_in_the_database() -> anyhow::Result<()> {
    use paseo_core::agent_api::{ChangeRequestWaits, change_request_counts, change_request_waits};
    use watches::{Group, Record, WatchStore, Watcher};
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("paseo.db");
    let ctx = Ctx::with_db(
        Config {
            home: tmp.path().into(),
            ..Config::default()
        },
        Db::open(&path)?,
    )?;
    let mut reg = ctx.new_registry();
    init_with(
        &ctx,
        &mut reg,
        &ForgeConfig::default(),
        Arc::new(FakeGh::default()),
    )?;
    ctx.install_registry(reg);
    let denied = ctx
        .call_local(
            client(),
            "change_request.subscribe",
            json!({"url": "https://github.com/o/r/pull/1"}),
            None,
            None,
        )
        .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".to_string()));

    let store = watches::SqliteStore { ctx: ctx.clone() };
    assert!(store.load().await?.is_empty());
    let record = |url: &str| Record {
        group: Group {
            forge: "github".into(),
            url: url.into(),
            snapshot: watches::source::ChangeRequestStatus {
                state: watches::source::ChangeRequestState::Open,
                head_sha: "aaa".into(),
                checks_state: watches::source::CheckState::Pending,
                checks: vec![],
                review_decision: None,
            },
            seen_activity: vec!["c1".into()],
            activity_updated_at: [("c1".to_string(), "2026-11-27T10:00:00Z".to_string())]
                .into_iter()
                .collect(),
            watchers: vec![Watcher {
                agent_id: "agt_1".into(),
                started_at: Some(1),
            }],
        },
        pending_digest: None,
    };
    let records = vec![
        record("https://github.com/o/r/pull/2"),
        record("https://github.com/o/r/pull/1"),
    ];
    store.save(&records).await?;
    assert_eq!(store.load().await?, records);
    // Neither the daemon nor the session holder should need a live poller.
    let holder = watches::WaitSource::Host(path);
    assert_eq!(change_request_waits(&ctx, "agt_1").await?, 2);
    assert_eq!(change_request_waits(&ctx, "agt_2").await?, 0);
    assert_eq!(holder.counts().await?, change_request_counts(&ctx).await?);
    store.save(&records[1..]).await?;
    assert_eq!(store.load().await?, records[1..]);
    assert_eq!(holder.counts().await?["agt_1"], 1);
    let mut closed = records[1].clone();
    closed.group.watchers.clear();
    closed.pending_digest = Some(watches::PendingDigest {
        id: "digest".into(),
        recipients: vec![watches::Recipient {
            agent_id: "agt_1".into(),
            events: vec!["merged".into()],
        }],
    });
    store.save(&[closed]).await?;
    assert!(holder.counts().await?.is_empty());
    assert_eq!(change_request_waits(&ctx, "agt_1").await?, 0);
    Ok(())
}
