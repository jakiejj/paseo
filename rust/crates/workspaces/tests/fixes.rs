//! Regression tests for review findings, through a real `Ctx` and git repos.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::services::LlmService;
use paseo_core::{ApiResult, MethodOpts};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

mod common;

use common::{Env, Setup, client, git_ok, has_path, next_delta, sh, write};

fn setup() -> Setup<'static> {
    Setup {
        files: &[("a.txt", "one\n"), ("src/lib.rs", "fn a() {}\n")],
        ..Setup::default()
    }
}

async fn env() -> anyhow::Result<Env> {
    setup().build().await
}

#[tokio::test]
async fn watcher_covers_directories_created_with_children() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "git.status", json!({"workspace_id": wid}), None)
        .await?;
    // The watcher publishes once its watches exist; only then is `deep` new to it.
    next_delta(&mut sub).await?;
    // A tree moved in (or made by `mkdir -p`, checkout, `cp -r`) has its
    // subdirectories before `deep` is watched; their create events are gone.
    let outside = e
        .repo
        .parent()
        .map(|p| p.join("staging"))
        .unwrap_or_default();
    write(&outside.join("a/b/one.txt"), "1");
    std::fs::rename(&outside, e.repo.join("deep"))?;
    loop {
        if has_path(&next_delta(&mut sub).await?, "deep/a/b/one.txt") {
            break;
        }
    }
    // A later edit inside the nested directory must still be seen. The
    // watches for it were added before the refresh that reported one.txt.
    write(&e.repo.join("deep/a/b/two.txt"), "2");
    loop {
        if has_path(&next_delta(&mut sub).await?, "deep/a/b/two.txt") {
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn project_open_on_a_subdirectory_opens_the_repo() -> anyhow::Result<()> {
    let e = env().await?;
    let r = e
        .call("project.open", json!({"path": e.repo.join("src")}))
        .await?;
    assert_eq!(r["project"]["path"], json!(e.repo));
    assert_eq!(r["workspace"]["path"], json!(e.repo));
    let (pid, _) = e.open().await?;
    assert_eq!(r["project"]["id"], json!(pid));
    Ok(())
}

#[tokio::test]
async fn merge_never_aborts_a_merge_in_progress() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    // Two branches that conflict on a.txt.
    sh(&e.repo, &["checkout", "-q", "-b", "other"]);
    write(&e.repo.join("a.txt"), "other\n");
    sh(&e.repo, &["commit", "-q", "-am", "other"]);
    sh(&e.repo, &["checkout", "-q", "main"]);
    write(&e.repo.join("a.txt"), "main\n");
    sh(&e.repo, &["commit", "-q", "-am", "main"]);

    // A conflicting merge through the API is aborted cleanly.
    let err = e
        .call("git.merge", json!({"workspace_id": wid, "branch": "other"}))
        .await
        .err();
    assert!(err.is_some());
    assert!(!git_ok(
        &e.repo,
        &["rev-parse", "-q", "--verify", "MERGE_HEAD"]
    ));

    // The user's own merge, with a resolution staged, survives a git.merge call.
    assert!(!git_ok(&e.repo, &["merge", "other"]));
    write(&e.repo.join("a.txt"), "resolved\n");
    sh(&e.repo, &["add", "a.txt"]);
    let err = e
        .call("git.merge", json!({"workspace_id": wid, "branch": "other"}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("conflict"));
    assert!(git_ok(
        &e.repo,
        &["rev-parse", "-q", "--verify", "MERGE_HEAD"]
    ));
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "resolved\n");
    Ok(())
}

#[tokio::test]
async fn diff_caps_untracked_files() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    for i in 0..205 {
        write(&e.repo.join(format!("gen/f{i:03}.txt")), "x\n");
    }
    write(
        &e.repo.join("big.bin"),
        &"y".repeat(paseo_workspaces::MAX_PATCH_BYTES + 1),
    );
    let r = e.call("git.diff", json!({"workspace_id": wid})).await?;
    let files = r["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 206);
    let truncated: Vec<&Value> = files
        .iter()
        .filter(|f| f["truncated"] == json!(true))
        .collect();
    // The big file (listed first) plus everything past the patch cap.
    assert_eq!(
        truncated.len(),
        206 - paseo_workspaces::MAX_UNTRACKED_PATCHES + 1
    );
    assert!(truncated.iter().all(|f| f["patch"] == json!("")));
    let big = files.iter().find(|f| f["path"] == "big.bin");
    assert_eq!(big.map(|f| f["truncated"].clone()), Some(json!(true)));
    Ok(())
}

#[tokio::test]
async fn discard_handles_directories_with_tracked_and_untracked_files() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    for path in ["src", "src/"] {
        write(&e.repo.join("src/lib.rs"), "changed\n");
        write(&e.repo.join("src/new.rs"), "new\n");
        e.call("git.discard", json!({"workspace_id": wid, "paths": [path]}))
            .await?;
        assert_eq!(
            std::fs::read_to_string(e.repo.join("src/lib.rs"))?,
            "fn a() {}\n",
            "{path}"
        );
        assert!(!e.repo.join("src/new.rs").exists(), "{path}");
    }
    Ok(())
}

struct SlowLlm {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl LlmService for SlowLlm {
    async fn generate_json(&self, _: &str, _: &str, _: Value) -> ApiResult<Value> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(json!({"title": "Generated title"}))
    }
}

#[tokio::test]
async fn autoname_does_not_overwrite_a_concurrent_rename_or_archive() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    e.ctx.services.put::<dyn LlmService>(Arc::new(SlowLlm {
        started: started.clone(),
        release: release.clone(),
    }));

    for archive in [false, true] {
        let w = e
            .call("workspace.create", json!({"project_id": pid}))
            .await?;
        let id = w["id"].as_str().unwrap_or_default().to_string();
        let ctx = e.ctx.clone();
        let task_id = id.clone();
        let task = tokio::spawn(async move {
            ctx.call_internal::<Value>(
                "workspace.autoname",
                json!({"id": task_id, "text": "do things"}),
            )
            .await
        });
        started.notified().await;
        if archive {
            e.call("workspace.archive", json!({"id": id})).await?;
        } else {
            e.call("workspace.rename", json!({"id": id, "title": "Mine"}))
                .await?;
        }
        release.notify_one();
        task.await??;
        let now = e.call("workspace.get", json!({"id": id})).await?;
        if archive {
            assert_eq!(now["archived"], json!(true), "{now}");
            assert_eq!(now["title"], w["title"], "{now}");
        } else {
            assert_eq!(now["title"], json!("Mine"), "{now}");
        }
    }
    Ok(())
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WsIdParams {
    workspace_id: String,
}

#[tokio::test]
async fn archive_stops_terminals_and_agents_before_removing_the_worktree() -> anyhow::Result<()> {
    // (method, workspace id, worktree still present at call time)
    let calls: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::default();
    let paths: Arc<Mutex<Vec<(String, PathBuf)>>> = Arc::default();
    let (c, pp) = (calls.clone(), paths.clone());
    let e = setup()
        .build_with(move |reg| {
            for name in ["terminal.kill_workspace", "agent.archive_workspace"] {
                let (c, pp) = (c.clone(), pp.clone());
                reg.method(
                    name,
                    MethodOpts::internal("test double"),
                    move |_req, p: WsIdParams| {
                        let (c, pp) = (c.clone(), pp.clone());
                        async move {
                            let dir = pp
                                .lock()
                                .map(|v| {
                                    v.iter()
                                        .find(|(id, _)| *id == p.workspace_id)
                                        .map(|(_, d)| d.clone())
                                })
                                .ok()
                                .flatten();
                            let exists = dir.is_some_and(|d| d.exists());
                            if let Ok(mut v) = c.lock() {
                                v.push((name.to_string(), p.workspace_id, exists));
                            }
                            ApiResult::Ok(json!({}))
                        }
                    },
                );
            }
        })
        .await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat"}),
        )
        .await?;
    let id = w["id"].as_str().unwrap_or_default().to_string();
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    if let Ok(mut v) = paths.lock() {
        v.push((id.clone(), dir.clone()));
    }
    let r = e.call("workspace.archive", json!({"id": id})).await?;
    assert_eq!(r["archived"], json!(true));
    assert!(!dir.exists());
    let got = calls.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(
        got,
        vec![
            ("terminal.kill_workspace".into(), id.clone(), true),
            ("agent.archive_workspace".into(), id.clone(), true),
        ]
    );

    // Archiving it again is a no-op: nothing is stopped or removed twice.
    let again = e.call("workspace.archive", json!({"id": id})).await?;
    assert_eq!(again["archived"], json!(true));
    assert_eq!(calls.lock().map(|v| v.len()).unwrap_or_default(), 2);
    Ok(())
}

#[tokio::test]
async fn invalid_branch_names_are_bad_requests() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    // `@{-1}` would expand to the previous branch.
    sh(&e.repo, &["checkout", "-q", "-b", "prev"]);
    sh(&e.repo, &["checkout", "-q", "main"]);
    for bad in [
        "../evil",
        "-x",
        "a..b",
        "feat/",
        "x.lock",
        "a b",
        "@{-1}",
        "@",
        "HEAD",
        "refs/heads/x",
    ] {
        assert_eq!(
            e.code(
                "workspace.create",
                json!({"project_id": pid, "branch": bad}),
            )
            .await,
            "bad_request",
            "{bad:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn git_errors_do_not_leak_url_credentials() -> anyhow::Result<()> {
    let e = env().await?;
    let dest = tempfile::tempdir()?;
    let err = e
        .call(
            "project.clone",
            json!({
                "url": "https://user:s3cret-token@127.0.0.1:1/nope.git",
                "dir": dest.path().join("x"),
            }),
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("clone should fail"))?;
    let text = serde_json::to_string(&err)?;
    assert!(!text.contains("s3cret-token"), "{text}");
    assert!(text.contains("***@127.0.0.1"), "{text}");
    Ok(())
}

/// Names in `dir` that look like clone staging dirs.
fn staging_dirs(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".paseo-clone-"))
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_for(mut ok: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn clone_goes_through_staging_and_reports_progress() -> anyhow::Result<()> {
    let e = env().await?;
    let dest = tempfile::tempdir()?;
    let target = dest.path().join("cloned");
    // Subscribing before the call is the normal order.
    let mut sub = e
        .ctx
        .subscribe(&client(), None, "clone", json!({"clone_id": "c1"}), None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!({"state": "pending"})));
    let url = format!("file://{}", e.repo.display());
    let r = e
        .call(
            "project.clone",
            json!({"url": url, "dir": target, "clone_id": "c1"}),
        )
        .await?;
    assert_eq!(r["project"]["path"], json!(std::fs::canonicalize(&target)?));
    assert!(target.join("a.txt").exists());
    assert!(staging_dirs(dest.path()).is_empty());

    let mut seen = vec![];
    loop {
        let d = next_delta(&mut sub).await?;
        let state = d["state"].as_str().unwrap_or_default().to_string();
        seen.push(d);
        if state == "done" || state == "failed" {
            break;
        }
    }
    assert_eq!(seen.last().map(|d| d["state"].clone()), Some(json!("done")));
    assert!(
        seen.iter().any(|d| d["phase"].is_string()),
        "no progress phase in {seen:?}"
    );
    // The stream ends after the final state.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), sub.events.next())
            .await?
            .is_none()
    );

    // A non-empty target is refused before anything runs.
    let err = e
        .call("project.clone", json!({"url": url, "dir": target}))
        .await
        .err()
        .map(|e| e.code);
    assert_eq!(err.as_deref(), Some("conflict"));
    Ok(())
}

#[tokio::test]
async fn failed_or_cancelled_clones_leave_nothing_behind() -> anyhow::Result<()> {
    let e = env().await?;
    let dest = tempfile::tempdir()?;

    // Failure: git creates the staging dir, then the fetch fails.
    let err = e
        .call(
            "project.clone",
            json!({"url": "file:///nonexistent/repo.git", "dir": dest.path().join("bad")}),
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("clone should fail"))?;
    assert!(!err.message.contains('%'), "{err:?}");
    assert!(wait_for(|| staging_dirs(dest.path()).is_empty()).await);
    assert!(!dest.path().join("bad").exists());

    // Cancel: a server that accepts and never answers keeps git waiting.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let held = tokio::spawn(async move {
        let mut socks = vec![];
        while let Ok((s, _)) = listener.accept().await {
            socks.push(s);
        }
    });
    let mut sub = e
        .ctx
        .subscribe(&client(), None, "clone", json!({"clone_id": "slow"}), None)
        .await?;
    let ctx = e.ctx.clone();
    let target = dest.path().join("slow");
    let t = target.clone();
    let call = tokio::spawn(async move {
        ctx.call_local(
            client(),
            "project.clone",
            json!({"url": format!("http://{addr}/r.git"), "dir": t, "clone_id": "slow"}),
            None,
            None,
        )
        .await
    });
    assert!(
        wait_for(|| !staging_dirs(dest.path()).is_empty()).await,
        "git never created the staging dir"
    );
    // A second clone under the same id is refused while the first runs.
    let dup = e
        .call(
            "project.clone",
            json!({"url": "file:///x", "dir": dest.path().join("dup"), "clone_id": "slow"}),
        )
        .await
        .err()
        .map(|e| e.code);
    assert_eq!(dup.as_deref(), Some("conflict"));
    call.abort();
    let _ = call.await;
    assert!(
        wait_for(|| staging_dirs(dest.path()).is_empty()).await,
        "staging dir left: {:?}",
        staging_dirs(dest.path())
    );
    assert!(!target.exists());
    let last = loop {
        let d = next_delta(&mut sub).await?;
        if d["state"] != "running" {
            break d;
        }
    };
    assert_eq!(last["state"], json!("failed"), "{last}");
    assert_eq!(last["error"], json!("cancelled"), "{last}");
    held.abort();
    Ok(())
}

#[tokio::test]
async fn watcher_works_in_a_workspace_under_a_dir_named_target() -> anyhow::Result<()> {
    // The project folder itself is called `target`: only dirs below the
    // workspace root are subject to the skip list.
    let e = Setup {
        name: "target",
        ..setup()
    }
    .build()
    .await?;
    let (_, wid) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "git.status", json!({"workspace_id": wid}), None)
        .await?;
    next_delta(&mut sub).await?;
    // An empty dir changes no status; it only has to get a watch.
    std::fs::create_dir(e.repo.join("fresh"))?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    write(&e.repo.join("fresh/new.txt"), "1");
    loop {
        if has_path(&next_delta(&mut sub).await?, "fresh/new.txt") {
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_creates_with_one_title_both_succeed() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let p = json!({"project_id": pid, "title": "Same Title"});
    let (a, b) = tokio::join!(
        e.call("workspace.create", p.clone()),
        e.call("workspace.create", p.clone())
    );
    let (a, b) = (a?, b?);
    assert_ne!(a["branch"], b["branch"]);
    assert_ne!(a["path"], b["path"]);
    let mut branches = [a["branch"].clone(), b["branch"].clone()];
    branches.sort_by_key(|v| v.to_string());
    assert_eq!(branches, [json!("same-title"), json!("same-title-1")]);
    Ok(())
}

#[tokio::test]
async fn a_linked_worktree_project_shares_the_repos_worktree_root() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let a = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "one"}),
        )
        .await?;
    // The same repo opened through a worktree made outside Paseo.
    let linked = e.repo.with_file_name("linked");
    assert!(git_ok(
        &e.repo,
        &[
            "worktree",
            "add",
            "-b",
            "side",
            "--",
            &linked.to_string_lossy()
        ]
    ));
    let r = e.call("project.open", json!({"path": linked})).await?;
    let lid = r["project"]["id"].clone();
    let b = e
        .call(
            "workspace.create",
            json!({"project_id": lid, "title": "two"}),
        )
        .await?;
    let parent = |w: &Value| {
        Path::new(w["path"].as_str().unwrap_or_default())
            .parent()
            .map(Path::to_path_buf)
    };
    assert_eq!(parent(&a), parent(&b), "{a} {b} (linked project {r})");
    Ok(())
}

/// Adds a linked worktree on `branch` at `<repo>/../<name>`, outside the daemon.
fn user_worktree(repo: &Path, name: &str, branch: &str) -> PathBuf {
    let dir = repo.parent().map(|p| p.join(name)).unwrap_or_default();
    sh(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            "--",
            &dir.to_string_lossy(),
        ],
    );
    dir
}

#[tokio::test]
async fn freeing_a_branch_keeps_other_missing_worktrees() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    // `held`'s daemon worktree was deleted; `away` is only unmounted for now.
    let held = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "held"}),
        )
        .await?;
    std::fs::remove_dir_all(held["path"].as_str().unwrap_or_default())?;
    let away = user_worktree(&e.repo, "away-wt", "away");
    let parked = away.with_file_name("away-parked");
    std::fs::rename(&away, &parked)?;

    e.call(
        "workspace.create",
        json!({"project_id": pid, "branch": "held"}),
    )
    .await?;
    std::fs::rename(&parked, &away)?;
    assert!(git_ok(&away, &["status"]), "away's metadata survived");
    Ok(())
}

#[tokio::test]
async fn archive_keeps_other_missing_worktrees() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat"}),
        )
        .await?;
    let away = user_worktree(&e.repo, "away-wt", "away");
    let parked = away.with_file_name("away-parked");
    std::fs::rename(&away, &parked)?;

    e.call("workspace.archive", json!({"id": w["id"]})).await?;
    std::fs::rename(&parked, &away)?;
    assert!(git_ok(&away, &["status"]), "away's metadata survived");

    // A daemon worktree deleted by hand loses its metadata on archive.
    let gone = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "gone"}),
        )
        .await?;
    let gone_dir = PathBuf::from(gone["path"].as_str().unwrap_or_default());
    std::fs::remove_dir_all(&gone_dir)?;
    e.call("workspace.archive", json!({"id": gone["id"]}))
        .await?;
    let list = sh(&e.repo, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains(&*gone_dir.to_string_lossy()), "{list}");
    Ok(())
}

#[tokio::test]
async fn stash_pop_refuses_untracked_collisions_before_touching_the_tree() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let ws = json!({"workspace_id": wid});
    write(&e.repo.join("a.txt"), "changed\n");
    write(&e.repo.join("new.txt"), "stashed\n");
    e.call("git.stash.save", ws.clone()).await?;
    write(&e.repo.join("new.txt"), "mine\n");

    let err = e.call("git.stash.pop", ws.clone()).await.err();
    let err = err.map(|e| (e.code, e.message)).unwrap_or_default();
    assert_eq!(err.0, "conflict", "{err:?}");
    assert!(err.1.contains("new.txt"), "{err:?}");
    // Nothing applied: the tracked change is still only in the stash.
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "one\n");
    assert_eq!(std::fs::read_to_string(e.repo.join("new.txt"))?, "mine\n");
    assert_ne!(sh(&e.repo, &["stash", "list"]), "");

    // Moved away, the pop goes through.
    std::fs::remove_file(e.repo.join("new.txt"))?;
    e.call("git.stash.pop", ws).await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "changed\n");
    assert_eq!(
        std::fs::read_to_string(e.repo.join("new.txt"))?,
        "stashed\n"
    );
    Ok(())
}

#[tokio::test]
async fn base_comparison_survives_a_file_named_like_the_range() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat", "base": "main"}),
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    write(&dir.join("main...HEAD"), "x\n");
    let st = e
        .call("git.status", json!({"workspace_id": w["id"]}))
        .await?;
    assert_eq!(
        st["base"],
        json!({"ref": "main", "ahead": 0, "behind": 0}),
        "{st}"
    );
    Ok(())
}

#[tokio::test]
async fn log_ignores_show_signature_config() -> anyhow::Result<()> {
    let keys = tempfile::tempdir()?;
    let key = keys.path().join("k");
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("ssh-keygen unavailable; skipped");
        return Ok(());
    }
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let pubkey = key.with_extension("pub");
    sh(&e.repo, &["config", "gpg.format", "ssh"]);
    sh(
        &e.repo,
        &["config", "user.signingkey", &pubkey.to_string_lossy()],
    );
    sh(
        &e.repo,
        &["commit", "-q", "-S", "--allow-empty", "-m", "signed"],
    );
    sh(&e.repo, &["config", "log.showSignature", "true"]);
    let log = e.call("git.log", json!({"workspace_id": wid})).await?;
    let head = sh(&e.repo, &["rev-parse", "HEAD"]);
    assert_eq!(log[0]["sha"], json!(head.trim()), "{log}");
    assert_eq!(log[0]["subject"], json!("signed"));
    Ok(())
}

#[tokio::test]
async fn commit_diff_caps_the_file_count() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    // `git::MAX_DIFF_FILES`.
    const CAP: usize = 1000;
    for i in 0..CAP + 5 {
        write(&e.repo.join(format!("many/f{i:05}.txt")), "x\n");
    }
    sh(&e.repo, &["add", "-A"]);
    sh(&e.repo, &["commit", "-qm", "many"]);
    let d = e
        .call(
            "git.commit.diff",
            json!({"workspace_id": wid, "sha": "HEAD"}),
        )
        .await?;
    let files = d["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), CAP);
    // Counts and patches stay paired up to the cap.
    let last = &files[files.len() - 1];
    assert!(
        last["patch"]
            .as_str()
            .unwrap_or_default()
            .contains(last["path"].as_str().unwrap_or("?")),
        "{last}"
    );
    Ok(())
}

#[tokio::test]
async fn set_base_moves_the_comparison() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    sh(&e.repo, &["branch", "other"]);
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat", "base": "main"}),
        )
        .await?;
    let wid = w["id"].clone();
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    write(&dir.join("f.txt"), "f\n");
    sh(&dir, &["add", "f.txt"]);
    sh(&dir, &["commit", "-qm", "feat"]);
    // `other` gets a commit `feat` lacks.
    sh(&e.repo, &["checkout", "-q", "other"]);
    write(&e.repo.join("o.txt"), "o\n");
    sh(&e.repo, &["add", "o.txt"]);
    sh(&e.repo, &["commit", "-qm", "other"]);
    sh(&e.repo, &["checkout", "-q", "main"]);

    let mut sub = e
        .ctx
        .subscribe_local(client(), "git.status", json!({"workspace_id": wid}), None)
        .await?;
    next_delta(&mut sub).await?;

    let r = e
        .call(
            "workspace.set_base",
            json!({"workspace_id": wid, "base": "other"}),
        )
        .await?;
    assert_eq!(r["base"], json!("other"));
    let want = json!({"ref": "other", "ahead": 1, "behind": 1});
    // The watcher saw no file change; the subscriber still gets the new base.
    let mut seen = next_delta(&mut sub).await?;
    while seen["base"] != want {
        seen = next_delta(&mut sub).await?;
    }
    let st = e.call("git.status", json!({"workspace_id": wid})).await?;
    assert_eq!(st["base"], want);
    let log = e
        .call("git.log", json!({"workspace_id": wid, "since_base": true}))
        .await?;
    assert_eq!(log.as_array().map(Vec::len), Some(1), "{log}");
    assert_eq!(log[0]["subject"], json!("feat"));

    let code = |base: &str| {
        e.code(
            "workspace.set_base",
            json!({"workspace_id": wid, "base": base}),
        )
    };
    assert_eq!(code("-x").await, "bad_request");
    assert_eq!(code("").await, "bad_request");
    assert_eq!(code("nope").await, "not_found");
    let agent = e
        .call_as(
            common::agent(&e, "agt_1", wid.as_str().unwrap_or_default()),
            "workspace.set_base",
            json!({"workspace_id": wid, "base": "main"}),
        )
        .await;
    assert!(agent.is_err(), "client-only");
    let st = e.call("git.status", json!({"workspace_id": wid})).await?;
    assert_eq!(st["base"], want, "failed calls change nothing");
    Ok(())
}

/// Commit `n` files of `size` bytes under `gen/`, then rewrite them all.
fn many_changed_files(repo: &Path, n: usize, size: usize, name: &str) {
    for i in 0..n {
        write(
            &repo.join(format!("gen/{name}{i:04}.txt")),
            &format!("{}\n", "a".repeat(size - 1)),
        );
    }
    sh(repo, &["add", "-A"]);
    sh(repo, &["commit", "-qm", "many"]);
    for i in 0..n {
        write(
            &repo.join(format!("gen/{name}{i:04}.txt")),
            &format!("{}\n", "b".repeat(size - 1)),
        );
    }
}

#[tokio::test]
async fn diff_past_the_file_cap_returns_promptly() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    // 200 files past the cap carry ~800 KiB of patch, far over a pipe buffer.
    let cap = paseo_workspaces::MAX_DIFF_FILES;
    many_changed_files(&e.repo, cap + 200, 2048, "f");
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        e.call("git.diff", json!({"workspace_id": wid})),
    )
    .await
    .map_err(|_| anyhow::anyhow!("git.diff hung past the file cap"))??;
    let files = r["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), cap);
    assert!(
        files.iter().all(|f| f["patch"]
            .as_str()
            .is_some_and(|p| p.starts_with("diff --git "))),
        "every listed file keeps its patch"
    );
    Ok(())
}

#[tokio::test]
async fn diff_survives_a_flood_of_stderr_warnings() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    // Each file draws an autocrlf warning naming it: ~250 KiB of stderr.
    let long = "w".repeat(150);
    many_changed_files(&e.repo, 900, 16, &long);
    sh(&e.repo, &["config", "core.autocrlf", "true"]);
    let r = e.call("git.diff", json!({"workspace_id": wid})).await?;
    let files = r["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 900);
    assert!(files.iter().all(|f| f["patch"] != json!("")));
    Ok(())
}

#[tokio::test]
async fn diff_keeps_patches_with_submodule_log_config() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let sub = e.repo.join("sub");
    std::fs::create_dir(&sub)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "Test"],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        sh(&sub, args);
    }
    sh(&e.repo, &["add", "sub"]);
    sh(&e.repo, &["commit", "-qm", "add sub"]);
    sh(&sub, &["commit", "-q", "--allow-empty", "-m", "two"]);
    sh(&e.repo, &["config", "diff.submodule", "log"]);
    write(&e.repo.join("a.txt"), "changed\n");
    let r = e.call("git.diff", json!({"workspace_id": wid})).await?;
    let files = r["files"].as_array().cloned().unwrap_or_default();
    let a = files.iter().find(|f| f["path"] == "a.txt");
    let patch = a.and_then(|f| f["patch"].as_str()).unwrap_or_default();
    assert!(patch.contains("+changed"), "{r}");
    Ok(())
}

#[tokio::test]
async fn stash_pop_refuses_a_file_where_the_stash_needs_a_dir() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let ws = json!({"workspace_id": wid});
    write(&e.repo.join("a.txt"), "changed\n");
    write(&e.repo.join("build/out.txt"), "stashed\n");
    e.call("git.stash.save", ws.clone()).await?;
    write(&e.repo.join("build"), "a file now\n");

    let err = e.call("git.stash.pop", ws).await.err();
    let err = err.map(|e| (e.code, e.message)).unwrap_or_default();
    assert_eq!(err.0, "conflict", "{err:?}");
    assert!(err.1.contains("build/out.txt"), "{err:?}");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "one\n");
    assert_ne!(sh(&e.repo, &["stash", "list"]), "");
    Ok(())
}

/// DESIGN D5: worktree ownership lives in the database. After a restart on a
/// wiped database the daemon's old worktrees are ordinary worktrees: never
/// adopted as daemon-made, never removed by an archive or a project removal,
/// and their branches stay checked out there. Only a stale one (directory
/// gone) under the project's worktree dir is still cleared to free its branch.
#[tokio::test]
async fn worktrees_survive_a_wiped_database() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let kept = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "kept"}),
        )
        .await?;
    let kept_dir = PathBuf::from(kept["path"].as_str().unwrap_or_default());
    write(&kept_dir.join("wip.txt"), "uncommitted\n");
    let stale = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "stale"}),
        )
        .await?;
    let stale_dir = PathBuf::from(stale["path"].as_str().unwrap_or_default());

    // Same home, fresh database.
    let ctx =
        paseo_core::Ctx::with_db(e.ctx.config.clone(), paseo_core::db::Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_workspaces::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    let call = |method: &'static str, params: Value| {
        let ctx = ctx.clone();
        async move { ctx.call_local(client(), method, params, None, None).await }
    };
    let opened = call("project.open", json!({"path": e.repo})).await?;
    let pid = opened["project"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_ne!(
        Some(pid.as_str()),
        kept["project_id"].as_str(),
        "a new project"
    );
    let listed = call("workspace.list", json!({"project_id": pid})).await?;
    let listed = listed.as_array().cloned().unwrap_or_default();
    assert!(
        listed.iter().all(|w| w["created_by_daemon"] != json!(true)),
        "nothing adopted as daemon-made: {listed:?}"
    );

    // The old worktree still holds its branch.
    let err = call(
        "workspace.create",
        json!({"project_id": pid, "branch": "kept"}),
    )
    .await
    .err()
    .map(|e| (e.code, e.message))
    .unwrap_or_default();
    assert_eq!(err.0, "bad_request", "{err:?}");
    assert!(err.1.contains("already checked out"), "{err:?}");

    // A new worktree never reuses the old directory.
    let fresh = call(
        "workspace.create",
        json!({"project_id": pid, "branch": "KEPT"}),
    )
    .await?;
    assert_ne!(fresh["path"], kept["path"], "{fresh}");

    // A stale one under the worktree dir is still cleared to free its branch.
    std::fs::remove_dir_all(&stale_dir)?;
    call(
        "workspace.create",
        json!({"project_id": pid, "branch": "stale"}),
    )
    .await?;

    // Removing the project archives what this database knows; the old
    // worktree is untouched.
    call("project.remove", json!({"id": pid})).await?;
    assert_eq!(
        std::fs::read_to_string(kept_dir.join("wip.txt"))?,
        "uncommitted\n"
    );
    let list = sh(&e.repo, &["worktree", "list", "--porcelain"]);
    assert!(list.contains(&*kept_dir.to_string_lossy()), "{list}");
    assert!(git_ok(&kept_dir, &["status"]));

    // Opened on its own, the old worktree joins its repository's project as
    // a worktree nobody made here: archiving and removing it leave it on disk.
    let own = call("project.open", json!({"path": kept_dir})).await?;
    assert_eq!(own["project"]["path"], json!(e.repo.to_string_lossy()));
    assert_eq!(own["workspace"]["path"], json!(kept_dir.to_string_lossy()));
    assert_eq!(own["workspace"]["kind"], json!("worktree"));
    assert_ne!(own["workspace"]["created_by_daemon"], json!(true), "{own}");
    call("workspace.archive", json!({"id": own["workspace"]["id"]})).await?;
    call("project.remove", json!({"id": own["project"]["id"]})).await?;
    assert_eq!(
        std::fs::read_to_string(kept_dir.join("wip.txt"))?,
        "uncommitted\n"
    );
    assert!(git_ok(&kept_dir, &["status"]));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn set_base_trims_and_refuses_malformed_refs() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let set = |base: &str| json!({"workspace_id": wid, "base": base});
    let w = e.call("workspace.set_base", set(" main ")).await?;
    assert_eq!(w["base"], json!("main"), "{w}");
    for bad in [
        "ma in",
        "ma\tin",
        "ma\u{7}in",
        "main\u{0}",
        "",
        "  ",
        "-main",
    ] {
        assert_eq!(
            e.code("workspace.set_base", set(bad)).await,
            "bad_request",
            "{bad:?}"
        );
    }
    assert_eq!(
        e.code("workspace.set_base", set("no-such-branch")).await,
        "not_found"
    );
    // A refused base leaves the stored one alone.
    let ws = e.call("workspace.get", json!({"id": wid})).await?;
    assert_eq!(ws["base"], json!("main"), "{ws}");
    Ok(())
}
