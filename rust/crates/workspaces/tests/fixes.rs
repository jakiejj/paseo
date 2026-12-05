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

use common::{Env, Setup, client, git_ok, next_delta, sh, write};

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
