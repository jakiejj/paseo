//! Drives the crate through a real `Ctx`, registry and git repositories in temp dirs.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::services::{LlmService, WorkspaceService};
use paseo_core::{ApiResult, Caller, SubEvent};
use serde_json::{Value, json};

use super::*;

#[path = "../tests/common/mod.rs"]
mod common;

use common::{Env, Setup, client, has_path, next_delta, sh, write};

async fn env_with(config: &str) -> anyhow::Result<Env> {
    Setup {
        name: "myrepo",
        files: &[("a.txt", "one\n"), (".gitignore", "ignored/\n")],
        config,
        ..Setup::default()
    }
    .build()
    .await
}

async fn env() -> anyhow::Result<Env> {
    env_with("").await
}

#[tokio::test]
async fn open_is_idempotent_and_detects_git() -> anyhow::Result<()> {
    let e = env().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "projects", Value::Null, None)
        .await?;
    assert_eq!(sub.snapshot, Some(json!([])));
    let r1 = e.call("project.open", json!({"path": e.repo})).await?;
    let r2 = e
        .call(
            "project.open",
            json!({"path": format!("{}/./", e.repo.display())}),
        )
        .await?;
    assert_eq!(r1["project"]["id"], r2["project"]["id"]);
    assert_eq!(r1["project"]["git"], json!(true));
    assert_eq!(r1["project"]["name"], json!("myrepo"));
    assert_eq!(r1["workspace"]["kind"], json!("main"));
    assert_eq!(r1["workspace"]["branch"], json!("main"));
    let ev = tokio::time::timeout(Duration::from_secs(5), sub.events.next()).await?;
    assert!(matches!(ev, Some(SubEvent::Delta { delta, .. }) if delta["op"] == "upsert"));

    let plain = tempfile::tempdir()?;
    let r = e
        .call("project.open", json!({"path": plain.path()}))
        .await?;
    assert_eq!(r["project"]["git"], json!(false));
    assert!(r["workspace"].get("branch").is_none());
    let list = e.call("project.list", Value::Null).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(2));

    let pid = r["project"]["id"].clone();
    e.call("project.remove", json!({"id": pid})).await?;
    assert!(plain.path().exists());
    let list = e.call("workspace.list", json!({})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    Ok(())
}

#[tokio::test]
async fn worktree_create_and_archive() -> anyhow::Result<()> {
    let marker_dir = tempfile::tempdir()?;
    let marker = marker_dir.path().join("torn-down");
    let e = env().await?;
    std::fs::create_dir_all(e.repo.join(".paseo"))?;
    std::fs::write(
        e.repo.join(".paseo/config.toml"),
        format!(
            "[worktree]\nsetup=['echo hi']\nteardown=['false', 'touch {}']\n",
            marker.display()
        ),
    )?;
    // Repo-file setup/teardown only run once the project is trusted.
    paseo_core::project_config::set_trust(&e.ctx, &e.repo, false).await?;
    let (pid, main_id) = e.open().await?;

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat/login"}),
        )
        .await?;
    let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
    let hash = slug::project_hash(&e.repo.canonicalize()?.to_string_lossy());
    assert!(
        path.ends_with(format!("worktrees/{hash}/feat-login")),
        "{path:?}"
    );
    assert!(path.join("a.txt").exists());
    assert_eq!(w["kind"], json!("worktree"));
    assert_eq!(w["created_by_daemon"], json!(true));
    assert_eq!(w["title"], json!("feat/login"));
    assert_eq!(
        w["base"],
        json!("main"),
        "no base given: the project's branch"
    );

    // Same branch again: the directory gets a suffix, the existing branch is refused by git worktree.
    let generated = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "Fix the Thing"}),
        )
        .await?;
    assert_eq!(generated["branch"], json!("fix-the-thing"));
    // The same title again: Paseo's `-1` suffix, for the branch and the directory.
    let again = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "Fix the Thing"}),
        )
        .await?;
    assert_eq!(again["branch"], json!("fix-the-thing-1"));
    assert!(
        again["path"]
            .as_str()
            .is_some_and(|p| p.ends_with(&format!("{hash}/fix-the-thing-1"))),
        "{again}"
    );
    // A slug taken by a directory but not a branch: only the directory moves on.
    std::fs::create_dir_all(path.with_file_name("taken"))?;
    let taken = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "taken"}),
        )
        .await?;
    assert_eq!(taken["branch"], json!("taken"));
    assert!(
        taken["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("/taken-1")),
        "{taken}"
    );
    let random = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    let name = random["branch"].as_str().unwrap_or_default();
    assert_eq!(name.split('-').count(), 2, "{random}");
    assert_eq!(slugify(name), name);

    let wid = w["id"].clone();
    let archived = e.call("workspace.archive", json!({"id": wid})).await?;
    assert_eq!(archived["archived"], json!(true));
    assert!(!path.exists(), "daemon worktree removed");
    assert!(marker.exists(), "teardown ran past a failing command");
    assert!(
        sh(&e.repo, &["branch", "--list", "feat/login"]).contains("feat/login"),
        "branch kept"
    );

    // A worktree the daemon did not create is only flagged.
    let user_wt = e
        .repo
        .parent()
        .map(|p| p.join("user-wt"))
        .unwrap_or_default();
    sh(
        &e.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mine",
            user_wt.to_str().unwrap_or_default(),
        ],
    );
    let foreign = Workspace {
        id: "wks_foreign".into(),
        project_id: pid.clone(),
        kind: WorkspaceKind::Worktree,
        path: user_wt.to_string_lossy().into(),
        title: "mine".into(),
        branch: Some("mine".into()),
        archived: false,
        created_by_daemon: false,
        base: None,
        created_at: 0,
        auto_archive_on_merge: false,
    };
    store::insert_workspace(&e.ctx, &foreign, store::Insert::default()).await?;
    e.call("workspace.archive", json!({"id": "wks_foreign"}))
        .await?;
    assert!(user_wt.exists());

    e.call("workspace.archive", json!({"id": main_id})).await?;
    assert!(e.repo.join("a.txt").exists());
    let archived = e.call("workspace.list", json!({"archived": true})).await?;
    assert_eq!(archived.as_array().map(Vec::len), Some(3));
    // Reopening brings the Main workspace back.
    let r = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(r["workspace"]["archived"], json!(false));
    Ok(())
}

#[tokio::test]
async fn unarchive_needs_the_directory() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    // The Main workspace's directory stays on archive: it comes back.
    e.call("workspace.archive", json!({"id": main_id})).await?;
    let back = e
        .call("workspace.unarchive", json!({"id": main_id}))
        .await?;
    assert_eq!(back["archived"], json!(false));
    // Unarchiving a live workspace is a no-op.
    let same = e
        .call("workspace.unarchive", json!({"id": main_id}))
        .await?;
    assert_eq!(same["archived"], json!(false));

    // Archive removes a daemon-made worktree: unarchive names the branch.
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat/undo"}),
        )
        .await?;
    let wid = w["id"].clone();
    e.call("workspace.archive", json!({"id": wid})).await?;
    let err = e
        .call("workspace.unarchive", json!({"id": wid}))
        .await
        .err()
        .map(|e| (e.code, e.message));
    let (code, message) = err.unwrap_or_default();
    assert_eq!(code, paseo_protocol::code::CONFLICT, "{message}");
    assert!(message.contains("feat/undo"), "{message}");
    let still = e.call("workspace.list", json!({"archived": true})).await?;
    assert!(
        still
            .as_array()
            .is_some_and(|a| a.iter().any(|w| w["id"] == wid)),
        "{still}"
    );
    assert_eq!(
        e.code("workspace.unarchive", json!({"id": "wks_nope"}))
            .await,
        paseo_protocol::code::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn projects_are_found_by_remote() -> anyhow::Result<()> {
    let e = env().await?;
    sh(
        &e.repo,
        &["remote", "add", "origin", "git@GitHub.com:Owner/Repo.git"],
    );
    let (pid, _) = e.open().await?;
    let p = e.call("project.list", json!({})).await?[0].clone();
    assert_eq!(p["remote"], json!("github.com/Owner/Repo"));
    // The cross-host key: GitHub ignores path case.
    assert_eq!(p["key"], json!("remote:github.com/owner/repo"));
    let found = e
        .call(
            "project.list",
            json!({"remote": "https://github.com/Owner/Repo/"}),
        )
        .await?;
    assert_eq!(found.as_array().map(Vec::len), Some(1), "{found}");
    assert_eq!(found[0]["id"], json!(pid));
    let none = e
        .call("project.list", json!({"remote": "github.com/other/repo"}))
        .await?;
    assert_eq!(none, json!([]));
    // A changed remote is picked up when the project is opened again.
    sh(
        &e.repo,
        &["remote", "set-url", "origin", "https://gitlab.com/o/r.git"],
    );
    e.call("project.open", json!({"path": e.repo})).await?;
    let found = e
        .call("project.list", json!({"remote": "gitlab.com/o/r"}))
        .await?;
    assert_eq!(found.as_array().map(Vec::len), Some(1), "{found}");
    assert_eq!(found[0]["key"], json!("remote:gitlab.com/o/r"));
    // A local-path remote is no cross-host identity.
    sh(&e.repo, &["remote", "set-url", "origin", "/srv/git/r.git"]);
    let reopened = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(reopened["project"]["remote"], json!("/srv/git/r.git"));
    assert!(reopened["project"].get("key").is_none(), "{reopened}");
    Ok(())
}

#[tokio::test]
async fn base_is_only_stored_for_new_branches() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    sh(&e.repo, &["branch", "already-here"]);
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "already-here", "base": "main"}),
        )
        .await?;
    assert!(w.get("base").is_none(), "existing branch: no base {w}");
    let got = e.call("workspace.get", json!({"id": w["id"]})).await?;
    assert!(got.get("base").is_none(), "{got}");
    let fresh = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "brand-new", "base": "main"}),
        )
        .await?;
    assert_eq!(fresh["base"], json!("main"));
    Ok(())
}

#[tokio::test]
async fn status_compares_with_the_base() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_ws) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "ahead", "base": "main"}),
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("b.txt"), "b\n")?;
    sh(&dir, &["add", "b.txt"]);
    sh(&dir, &["commit", "-qm", "b"]);
    let st = e
        .call("git.status", json!({"workspace_id": w["id"]}))
        .await?;
    assert_eq!(st["base"], json!({"ref": "main", "ahead": 1, "behind": 0}));
    let main = e
        .call("git.status", json!({"workspace_id": main_ws}))
        .await?;
    assert!(main.get("base").is_none(), "{main}");
    Ok(())
}

#[tokio::test]
async fn existing_branch_held_by_a_deleted_worktree_is_freed() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let elsewhere = tempfile::tempdir()?;
    let live = elsewhere.path().join("live");
    let s = |p: &Path| p.to_string_lossy().into_owned();
    // A daemon worktree whose directory was deleted is freed.
    let made = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "held"}),
        )
        .await?;
    std::fs::remove_dir_all(made["path"].as_str().unwrap_or_default())?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "held"}),
        )
        .await?;
    assert_eq!(w["branch"], json!("held"));

    sh(
        &e.repo,
        &["worktree", "add", "-q", "-b", "busy", "--", &s(&live)],
    );
    let err = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "busy"}),
        )
        .await
        .err()
        .map(|e| e.message)
        .unwrap_or_default();
    assert!(err.contains("already checked out"), "{err}");
    Ok(())
}

#[tokio::test]
async fn a_users_moved_worktree_is_never_removed() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let elsewhere = tempfile::tempdir()?;
    let wt = elsewhere.path().join("mine");
    let s = |p: &Path| p.to_string_lossy().into_owned();
    sh(
        &e.repo,
        &["worktree", "add", "-q", "-b", "mine", "--", &s(&wt)],
    );
    // Moved without `git worktree move`: git sees it as missing (prunable).
    let moved = elsewhere.path().join("moved");
    std::fs::rename(&wt, &moved)?;
    let err = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "mine"}),
        )
        .await
        .err()
        .map(|e| (e.code, e.message))
        .unwrap_or_default();
    assert_eq!(err.0, "bad_request", "{err:?}");
    assert!(
        err.1.contains("held by a missing worktree") && err.1.contains("git worktree repair"),
        "{err:?}"
    );
    // Its metadata survives, so `git worktree repair` can reconnect it.
    sh(&moved, &["worktree", "repair"]);
    assert_eq!(sh(&moved, &["branch", "--show-current"]).trim(), "mine");
    let list = sh(&e.repo, &["worktree", "list", "--porcelain"]);
    assert!(list.contains("moved"), "{list}");
    Ok(())
}

#[tokio::test]
async fn project_remove_archives_its_workspaces() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "doomed"}),
        )
        .await?;
    let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
    assert!(path.exists());
    e.call("project.remove", json!({"id": pid})).await?;
    assert!(!path.exists(), "daemon worktree removed");
    assert!(e.repo.join("a.txt").exists(), "project folder untouched");
    assert!(
        sh(&e.repo, &["branch", "--list", "doomed"]).contains("doomed"),
        "branch kept"
    );
    assert!(
        !sh(&e.repo, &["worktree", "list"]).contains("doomed"),
        "worktree pruned"
    );
    for archived in [false, true] {
        let list = e
            .call("workspace.list", json!({"archived": archived}))
            .await?;
        assert_eq!(list.as_array().map(Vec::len), Some(0), "{list}");
    }
    let err = e.call("project.remove", json!({"id": pid})).await;
    assert!(err.is_err_and(|e| e.code == paseo_protocol::code::NOT_FOUND));
    Ok(())
}

#[test]
fn config_paths_expand_home() {
    let home = dirs::home_dir().unwrap_or_default();
    assert_eq!(expand_home(Path::new("~/code")), home.join("code"));
    assert_eq!(expand_home(Path::new("~")), home);
    assert_eq!(expand_home(Path::new("/abs/~x")), PathBuf::from("/abs/~x"));
    assert_eq!(
        expand_home(Path::new("~other/x")),
        PathBuf::from("~other/x")
    );
}

#[test]
fn clone_dir_expands_home() -> anyhow::Result<()> {
    let home = dirs::home_dir().unwrap_or_default();
    let params = |dir: Option<&str>| -> anyhow::Result<CloneParams> {
        Ok(serde_json::from_value(
            json!({"url": "https://example.com/o/r.git", "dir": dir}),
        )?)
    };
    let cfg = WorkspacesConfig::default();
    let at = |dir| -> anyhow::Result<PathBuf> { Ok(clone::target_dir(&cfg, &params(dir)?)?) };
    assert_eq!(at(Some("~/src/r"))?, home.join("src/r"));
    assert_eq!(at(Some("/abs/r"))?, PathBuf::from("/abs/r"));
    assert_eq!(at(None)?, home.join("code/r"));
    Ok(())
}

#[tokio::test]
async fn worktree_root_config_and_agent_scope() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let e = env_with(&format!(
        "[workspaces]\nworktree_root = '{}'\n",
        root.path().display()
    ))
    .await?;
    let (pid, main_id) = e.open().await?;
    let agent = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: main_id.clone(),
        host: e.ctx.host_id.clone(),
    };
    let w = e
        .ctx
        .call_local(
            agent.clone(),
            "workspace.create",
            json!({"project_id": pid, "branch": "x"}),
            None,
            None,
        )
        .await?;
    let root_s = std::fs::canonicalize(root.path())?
        .to_string_lossy()
        .into_owned();
    assert!(
        w["path"].as_str().is_some_and(|p| p.starts_with(&root_s)),
        "{w}"
    );
    // The agent sees its own workspace and the one it created, and may use it.
    let list = e
        .ctx
        .call_local(agent.clone(), "workspace.list", json!({}), None, None)
        .await?;
    assert_eq!(list.as_array().map(Vec::len), Some(2));
    e.ctx
        .call_local(
            agent.clone(),
            "file.list",
            json!({"workspace_id": w["id"]}),
            None,
            None,
        )
        .await?;
    // Another agent in the same workspace did not create it.
    let other = Caller::Agent {
        name: "b".into(),
        agent_id: "agt_2".into(),
        workspace_id: main_id.clone(),
        host: e.ctx.host_id.clone(),
    };
    let err = e
        .ctx
        .call_local(
            other,
            "file.list",
            json!({"workspace_id": w["id"]}),
            None,
            None,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    let err = e
        .ctx
        .call_local(
            agent,
            "workspace.archive",
            json!({"id": main_id}),
            None,
            None,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn status_topic_follows_file_writes() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "git.status", json!({"workspace_id": wid}), None)
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(snap["branch"], json!("main"));
    assert_eq!(snap["files"], json!([]));

    std::fs::create_dir_all(e.repo.join("src"))?;
    std::fs::write(e.repo.join("a.txt"), "two\n")?;
    // The watcher's first refresh publishes once even without a change.
    let delta = loop {
        let d = next_delta(&mut sub).await?;
        if d["files"].as_array().is_some_and(|f| !f.is_empty()) {
            break d;
        }
    };
    assert!(
        delta["files"].as_array().is_some_and(|f| f
            .iter()
            .any(|x| x["path"] == "a.txt" && x["worktree"] == "M")),
        "{delta}"
    );

    // A file in a directory created after the watch started.
    std::fs::write(e.repo.join("src/new.rs"), "fn main() {}\n")?;
    let delta = loop {
        let d = next_delta(&mut sub).await?;
        if d["files"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x["path"] == "src/new.rs"))
        {
            break d;
        }
    };
    assert!(
        delta["files"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x["index"] == "?"))
    );

    // Ignored files change nothing: the next delta is the sentinel's.
    std::fs::create_dir_all(e.repo.join("ignored"))?;
    std::fs::write(e.repo.join("ignored/x"), "x")?;
    std::fs::write(e.repo.join("sentinel.txt"), "x")?;
    let delta = next_delta(&mut sub).await?;
    assert!(has_path(&delta, "sentinel.txt"), "{delta}");
    assert!(!has_path(&delta, "ignored/x"), "{delta}");

    // Dropping the sub stops the watcher; changes made while nobody watches
    // are not in the log, so a resume gets a fresh snapshot.
    let seq = e.ctx.changes.current_seq();
    drop(sub);
    std::fs::write(e.repo.join("later.txt"), "x")?;
    let sub2 = e
        .ctx
        .subscribe_local(
            client(),
            "git.status",
            json!({"workspace_id": wid}),
            Some(seq),
        )
        .await?;
    let snap = sub2.snapshot.unwrap_or_default();
    assert!(
        snap["files"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x["path"] == "later.txt")),
        "{snap}"
    );
    Ok(())
}

/// Waits, bounded, for a git.status delta that satisfies `pred`.
async fn delta_where(
    sub: &mut paseo_core::Subscription,
    pred: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let d = next_delta(sub).await?;
            if pred(&d) {
                return Ok(d);
            }
        }
    })
    .await?
}

#[tokio::test]
async fn status_topic_follows_outside_git_commands() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "git.status", json!({"workspace_id": wid}), None)
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(snap["files"], json!([]));

    let file = |d: &Value, path: &str| {
        d["files"]
            .as_array()
            .and_then(|f| f.iter().find(|x| x["path"] == path).cloned())
    };

    // Wait for the unstaged edit first, so the next change is in `.git` only.
    std::fs::write(e.repo.join("a.txt"), "two\n")?;
    delta_where(&mut sub, |d| {
        file(d, "a.txt").is_some_and(|x| x["worktree"] == "M" && x["index"] != "M")
    })
    .await?;

    // `git add` touches only the index.
    sh(&e.repo, &["add", "a.txt"]);
    let delta = delta_where(&mut sub, |d| {
        file(d, "a.txt").is_some_and(|x| x["index"] == "M")
    })
    .await?;
    assert_ne!(
        file(&delta, "a.txt").map(|x| x["worktree"].clone()),
        Some(json!("M")),
        "{delta}"
    );

    // `git commit` moves the branch ref and rewrites the index.
    sh(&e.repo, &["commit", "-q", "-m", "outside"]);
    let delta = delta_where(&mut sub, |d| d["files"] == json!([])).await?;
    assert_eq!(delta["branch"], json!("main"), "{delta}");

    // `git checkout -b` rewrites HEAD.
    sh(&e.repo, &["checkout", "-q", "-b", "other"]);
    delta_where(&mut sub, |d| d["branch"] == json!("other")).await?;
    Ok(())
}

#[tokio::test]
async fn diff_stage_commit_discard() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    std::fs::write(e.repo.join("a.txt"), "one\ntwo\n")?;
    std::fs::write(e.repo.join("new.txt"), "x\ny\n")?;

    let d = e.call("git.diff", json!({"workspace_id": wid})).await?;
    let files = d["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 2, "{d}");
    assert_eq!(files[0]["path"], json!("a.txt"));
    assert_eq!(files[0]["status"], json!("modified"));
    assert_eq!(
        (
            files[0]["additions"].as_u64(),
            files[0]["deletions"].as_u64()
        ),
        (Some(1), Some(0))
    );
    assert!(
        files[0]["patch"]
            .as_str()
            .is_some_and(|p| p.contains("+two"))
    );
    assert_eq!(files[1]["status"], json!("untracked"));
    assert_eq!(files[1]["additions"], json!(2));

    e.call(
        "git.stage",
        json!({"workspace_id": wid, "paths": ["new.txt"]}),
    )
    .await?;
    let staged = e
        .call("git.diff", json!({"workspace_id": wid, "staged": true}))
        .await?;
    assert_eq!(staged["files"][0]["status"], json!("added"));
    e.call(
        "git.unstage",
        json!({"workspace_id": wid, "paths": ["new.txt"]}),
    )
    .await?;
    let st = e.call("git.status", json!({"workspace_id": wid})).await?;
    assert!(st["files"].as_array().is_some_and(|f| {
        f.iter()
            .any(|x| x["path"] == "new.txt" && x["index"] == "?")
    }));

    e.call(
        "git.discard",
        json!({"workspace_id": wid, "paths": ["new.txt", "a.txt"]}),
    )
    .await?;
    assert!(!e.repo.join("new.txt").exists());
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "one\n");

    std::fs::write(e.repo.join("b.txt"), "b\n")?;
    let err = e
        .call(
            "git.commit",
            json!({"workspace_id": wid, "message": "nothing staged"}),
        )
        .await
        .err();
    assert_eq!(err.as_ref().map(|e| e.code.as_str()), Some("conflict"));
    assert!(
        err.and_then(|e| e.data).is_some(),
        "git errors carry stderr"
    );
    let c = e
        .call(
            "git.commit",
            json!({"workspace_id": wid, "message": "add b", "all": true}),
        )
        .await?;
    assert_eq!(c["sha"].as_str().map(str::len), Some(40));
    let base = e
        .call("git.diff", json!({"workspace_id": wid, "base": "HEAD~1"}))
        .await?;
    assert_eq!(base["files"][0]["path"], json!("b.txt"));
    // A diff against a ref that ends at the working tree lists untracked files.
    std::fs::write(e.repo.join("u.txt"), "u\n")?;
    let base = e
        .call("git.diff", json!({"workspace_id": wid, "base": "HEAD~1"}))
        .await?;
    assert_eq!(base["files"][1]["path"], json!("u.txt"), "{base}");
    assert_eq!(base["files"][1]["status"], json!("untracked"));
    std::fs::remove_file(e.repo.join("u.txt"))?;

    let b = e.call("git.branches", json!({"workspace_id": wid})).await?;
    assert_eq!(b["current"], json!("main"));
    assert_eq!(b["local"], json!(["main"]));
    let date = b["dates"]["main"].as_i64().unwrap_or_default();
    assert!(date > 1_700_000_000_000, "{b}");

    // D5: the daemon never switches the main checkout's branch.
    assert_eq!(
        e.code(
            "git.checkout",
            json!({"workspace_id": wid, "branch": "side", "create": true}),
        )
        .await,
        "forbidden"
    );
    let ws = e.call("workspace.get", json!({"id": wid})).await?;
    assert_eq!(ws["branch"], json!("main"));
    assert_eq!(sh(&e.repo, &["branch", "--list", "side"]).trim(), "");

    // Merge a branch back (the user switches branches themselves).
    sh(&e.repo, &["checkout", "-q", "-b", "side"]);
    std::fs::write(e.repo.join("c.txt"), "c\n")?;
    e.call(
        "git.commit",
        json!({"workspace_id": wid, "message": "c", "all": true}),
    )
    .await?;
    // main moves on after side branched: merge_base hides main's new commit.
    sh(&e.repo, &["checkout", "-q", "main"]);
    std::fs::write(e.repo.join("m.txt"), "m\n")?;
    e.call(
        "git.stage",
        json!({"workspace_id": wid, "paths": ["m.txt"]}),
    )
    .await?;
    e.call("git.commit", json!({"workspace_id": wid, "message": "m"}))
        .await?;
    sh(&e.repo, &["checkout", "-q", "side"]);
    let paths = |d: &Value| -> Vec<String> {
        d["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["path"].as_str().map(String::from))
            .collect()
    };
    let plain = e
        .call("git.diff", json!({"workspace_id": wid, "base": "main"}))
        .await?;
    assert_eq!(paths(&plain), ["c.txt", "m.txt"], "{plain}");
    let mb = e
        .call(
            "git.diff",
            json!({"workspace_id": wid, "base": "main", "merge_base": true}),
        )
        .await?;
    assert_eq!(paths(&mb), ["c.txt"], "{mb}");
    let err = e
        .call("git.diff", json!({"workspace_id": wid, "merge_base": true}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("bad_request".to_string()));
    sh(&e.repo, &["checkout", "-q", "main"]);
    e.call("git.merge", json!({"workspace_id": wid, "branch": "side"}))
        .await?;
    assert!(e.repo.join("c.txt").exists());
    Ok(())
}

#[tokio::test]
async fn file_ops_and_escape() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    std::fs::create_dir_all(e.repo.join("src/deep"))?;
    std::fs::write(e.repo.join("src/deep/main.rs"), "fn main() {}\n")?;
    std::fs::write(e.repo.join("bin.dat"), [0u8, 1, 2, 255])?;
    std::fs::create_dir_all(e.repo.join("ignored"))?;
    std::fs::write(e.repo.join("ignored/main.rs"), "x")?;

    let l = e.call("file.list", json!({"workspace_id": wid})).await?;
    let names: Vec<_> = l
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x["name"].as_str())
        .collect();
    assert_eq!(
        names.first().copied(),
        Some("ignored"),
        "dirs first: {names:?}"
    );
    assert!(names.contains(&"a.txt") && !names.contains(&".git"));
    let l = e
        .call("file.list", json!({"workspace_id": wid, "path": "src"}))
        .await?;
    assert_eq!(l[0]["path"], json!("src/deep"));
    assert_eq!(l[0]["kind"], json!("dir"));

    let r = e
        .call("file.read", json!({"workspace_id": wid, "path": "a.txt"}))
        .await?;
    assert_eq!(r["text"], json!("one\n"));
    assert_eq!(r["binary"], json!(false));
    let r = e
        .call("file.read", json!({"workspace_id": wid, "path": "bin.dat"}))
        .await?;
    assert_eq!(r["binary"], json!(true));
    assert_eq!(r["base64"], json!("AAEC/w=="));

    let big = std::fs::File::create(e.repo.join("big.bin"))?;
    big.set_len(files::READ_CAP + 1)?;
    let err = e
        .call("file.read", json!({"workspace_id": wid, "path": "big.bin"}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("bad_request"));

    let s = e
        .call("file.search", json!({"workspace_id": wid, "query": "main"}))
        .await?;
    assert_eq!(
        s,
        json!(["src/deep/main.rs"]),
        "gitignored files are skipped"
    );

    for bad in ["../outside", "/etc/passwd", "src/../../x"] {
        let err = e
            .call("file.read", json!({"workspace_id": wid, "path": bad}))
            .await
            .err();
        assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"), "{bad}");
    }
    let err = e
        .call("file.list", json!({"workspace_id": wid, "path": ".."}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn service_and_autoname() -> anyhow::Result<()> {
    let e = env().await?;
    let svc = e
        .ctx
        .services
        .get::<dyn WorkspaceService>()
        .ok_or_else(|| anyhow::anyhow!("no service"))?;
    std::fs::create_dir_all(e.repo.join("sub/dir"))?;
    let w = svc
        .ensure_for_dir(&e.repo.join("sub/dir").to_string_lossy())
        .await?;
    assert_eq!(PathBuf::from(&w.path), e.repo, "opens the repo root");
    let again = svc.ensure_for_dir(&e.repo.to_string_lossy()).await?;
    assert_eq!(again.id, w.id);
    assert_eq!(svc.get(&w.id).await?.id, w.id);

    // Without an LlmService autoname is a no-op.
    let r = e
        .call(
            "workspace.autoname",
            json!({"id": w.id, "text": "fix login"}),
        )
        .await;
    assert_eq!(
        r.err().map(|e| e.code).as_deref(),
        Some("forbidden"),
        "internal only"
    );
    let same: Workspace = e
        .ctx
        .call_internal(
            "workspace.autoname",
            json!({"id": w.id, "text": "fix login"}),
        )
        .await?;
    assert_eq!(same.title, "myrepo");

    struct Fake;
    #[async_trait]
    impl LlmService for Fake {
        async fn generate_json(&self, _: &str, input: &str, _: Value) -> ApiResult<Value> {
            Ok(json!({"title": format!("Task: {input}"), "branch": "ignored"}))
        }
    }
    e.ctx.services.put::<dyn LlmService>(Arc::new(Fake));
    let named: Workspace = e
        .ctx
        .call_internal(
            "workspace.autoname",
            json!({"id": w.id, "text": "fix login"}),
        )
        .await?;
    // Main's title is the folder name, not a placeholder: kept.
    assert_eq!(named.title, "myrepo");
    assert_eq!(named.branch.as_deref(), Some("main"));

    let r = e
        .call("workspace.rename", json!({"id": w.id, "title": "  New  "}))
        .await?;
    assert_eq!(r["title"], json!("New"));
    let cfg = e
        .call("project.config", json!({"workspace_id": w.id}))
        .await?;
    assert_eq!(cfg["worktree"]["setup"], json!([]));
    Ok(())
}

#[tokio::test]
async fn clone_by_url() -> anyhow::Result<()> {
    let e = env().await?;
    let dest = tempfile::tempdir()?;
    let target = dest.path().join("copy");
    let r = e
        .call("project.clone", json!({"url": e.repo, "dir": target}))
        .await?;
    assert_eq!(r["project"]["name"], json!("copy"));
    assert!(target.join("a.txt").exists());
    let err = e
        .call("project.clone", json!({"url": e.repo, "dir": target}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("conflict"));
    assert_eq!(
        clone::repo_name("git@github.com:me/thing.git").as_deref(),
        Some("thing")
    );
    assert_eq!(clone::repo_name("https://host/a/b/").as_deref(), Some("b"));
    Ok(())
}

#[tokio::test]
async fn push_fetch_pull_through_a_bare_remote() -> anyhow::Result<()> {
    let e = env().await?;
    let remotes = tempfile::tempdir()?;
    let bare = remotes.path().join("origin.git");
    sh(
        remotes.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    let bare_s = bare.to_string_lossy().into_owned();
    sh(&e.repo, &["remote", "add", "origin", &bare_s]);
    let (_, wid) = e.open().await?;
    let ws = json!({"workspace_id": wid});

    // No upstream yet: push sets it.
    e.call("git.push", ws.clone()).await?;
    let head = sh(&e.repo, &["rev-parse", "HEAD"]);
    assert_eq!(sh(&bare, &["rev-parse", "main"]), head);
    assert_eq!(
        sh(&e.repo, &["rev-parse", "--abbrev-ref", "@{u}"]).trim(),
        "origin/main"
    );

    // Someone else pushes a commit.
    let other = remotes.path().join("other");
    sh(remotes.path(), &["clone", "-q", &bare_s, "other"]);
    std::fs::write(other.join("a.txt"), "two\n")?;
    let id = [
        "-c",
        "user.email=o@example.com",
        "-c",
        "user.name=O",
        "-c",
        "commit.gpgsign=false",
    ];
    sh(&other, &[&id[..], &["commit", "-qam", "upstream"]].concat());
    sh(&other, &["push", "-q", "origin", "main"]);
    let theirs = sh(&other, &["rev-parse", "HEAD"]);

    // Fetch moves origin/main only; pull fast-forwards.
    e.call("git.fetch", ws.clone()).await?;
    assert_eq!(sh(&e.repo, &["rev-parse", "origin/main"]), theirs);
    assert_eq!(sh(&e.repo, &["rev-parse", "HEAD"]), head);
    let st = e.call("git.status", ws.clone()).await?;
    assert_eq!(st["behind"], json!(1));
    e.call("git.pull", ws.clone()).await?;
    assert_eq!(sh(&e.repo, &["rev-parse", "HEAD"]), theirs);
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "two\n");
    Ok(())
}

#[tokio::test]
async fn workspaces_topic_follows_create_rename_archive() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "workspaces", Value::Null, None)
        .await?;
    let snapshot = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(snapshot.as_array().map(Vec::len), Some(1));
    assert_eq!(snapshot[0]["id"], json!(main_id));

    // The next upsert of workspace `id`.
    async fn upsert_of(sub: &mut paseo_core::Subscription, id: &Value) -> anyhow::Result<Value> {
        loop {
            let d = next_delta(sub).await?;
            if d["op"] == "upsert" && &d["item"]["id"] == id {
                return Ok(d["item"].clone());
            }
        }
    }

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "topic-test"}),
        )
        .await?;
    let item = upsert_of(&mut sub, &w["id"]).await?;
    assert_eq!(item["kind"], json!("worktree"));
    assert_eq!(item["branch"], json!("topic-test"));

    e.call(
        "workspace.rename",
        json!({"id": w["id"], "title": "Renamed"}),
    )
    .await?;
    assert_eq!(
        upsert_of(&mut sub, &w["id"]).await?["title"],
        json!("Renamed")
    );

    e.call("workspace.archive", json!({"id": w["id"]})).await?;
    assert_eq!(
        upsert_of(&mut sub, &w["id"]).await?["archived"],
        json!(true)
    );
    Ok(())
}

#[tokio::test]
async fn every_result_is_an_object_or_list() -> anyhow::Result<()> {
    let e = env().await?;
    assert_eq!(e.ctx.registry().scalar_results(), Vec::<&str>::new());
    Ok(())
}

#[tokio::test]
async fn stash_save_and_pop_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let ws = json!({"workspace_id": wid});
    // Nothing to save, nothing to pop.
    let r = e.call("git.stash.save", ws.clone()).await?;
    assert_eq!(r, json!({"stashed": false}));
    assert_eq!(e.code("git.stash.pop", ws.clone()).await, "not_found");

    std::fs::write(e.repo.join("a.txt"), "changed\n")?;
    std::fs::write(e.repo.join("new.txt"), "new\n")?;
    let r = e
        .call(
            "git.stash.save",
            json!({"workspace_id": wid, "message": "wip"}),
        )
        .await?;
    assert_eq!(r, json!({"stashed": true}));
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "one\n");
    assert!(!e.repo.join("new.txt").exists(), "untracked stashed too");
    assert!(sh(&e.repo, &["stash", "list"]).contains("wip"));
    e.call("git.stash.pop", ws.clone()).await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "changed\n");
    assert!(e.repo.join("new.txt").exists());
    assert_eq!(sh(&e.repo, &["stash", "list"]), "");

    // A conflicting pop is a clear error and keeps the stash.
    e.call("git.stash.save", ws.clone()).await?;
    std::fs::write(e.repo.join("a.txt"), "other\n")?;
    sh(&e.repo, &["commit", "-qam", "other"]);
    let err = e.call("git.stash.pop", ws.clone()).await.err();
    let err = err.map(|e| (e.code, e.message)).unwrap_or_default();
    assert_eq!(err.0, "conflict", "{err:?}");
    assert!(err.1.contains("a.txt") && err.1.contains("kept"), "{err:?}");
    assert_ne!(sh(&e.repo, &["stash", "list"]), "");
    Ok(())
}

#[tokio::test]
async fn log_and_commit_diff() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_ws) = e.open().await?;
    let log = e.call("git.log", json!({"workspace_id": main_ws})).await?;
    let root = log[0]["sha"].as_str().unwrap_or_default().to_string();
    assert_eq!(log.as_array().map(Vec::len), Some(1));
    assert_eq!(log[0]["subject"], json!("init"));
    assert_eq!(log[0]["author"], json!("Test"));
    assert!(log[0]["at"].as_i64().unwrap_or_default() > 1_000_000_000_000);
    // A root commit diffs against the empty tree.
    let d = e
        .call(
            "git.commit.diff",
            json!({"workspace_id": main_ws, "sha": root}),
        )
        .await?;
    let files = d["files"].as_array().cloned().unwrap_or_default();
    assert_eq!(files.len(), 2, "{d}");
    assert!(files.iter().all(|f| f["status"] == "added"), "{d}");

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat", "base": "main"}),
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("a.txt"), "one\ntwo\n")?;
    sh(&dir, &["commit", "-qam", "second line"]);
    std::fs::write(dir.join("untracked.txt"), "x\n")?;
    let since = e
        .call(
            "git.log",
            json!({"workspace_id": w["id"], "since_base": true}),
        )
        .await?;
    assert_eq!(since.as_array().map(Vec::len), Some(1), "{since}");
    assert_eq!(since[0]["subject"], json!("second line"));
    let all = e
        .call("git.log", json!({"workspace_id": w["id"], "limit": 1}))
        .await?;
    assert_eq!(all.as_array().map(Vec::len), Some(1));
    let d = e
        .call(
            "git.commit.diff",
            json!({"workspace_id": w["id"], "sha": since[0]["sha"]}),
        )
        .await?;
    assert_eq!(
        d["files"],
        json!([{"path": "a.txt", "status": "modified", "additions": 1, "deletions": 0,
                "binary": false, "patch": d["files"][0]["patch"]}]),
        "untracked files stay out of a commit diff"
    );
    assert_eq!(
        e.code(
            "git.commit.diff",
            json!({"workspace_id": w["id"], "sha": "nope"})
        )
        .await,
        "not_found"
    );
    assert_eq!(
        e.code(
            "git.log",
            json!({"workspace_id": main_ws, "since_base": true})
        )
        .await,
        "bad_request"
    );
    Ok(())
}

#[tokio::test]
async fn project_create_makes_a_new_dir_under_home_only() -> anyhow::Result<()> {
    let e = env().await?;
    let home = tempfile::tempdir()?;
    let home_p = std::fs::canonicalize(home.path())?;
    let outside = tempfile::tempdir()?;
    let parent = home_p.to_string_lossy().into_owned();

    let o = create_project_dir(&e.ctx, &home_p, &parent, "fresh").await?;
    assert_eq!(
        o.project.path,
        home_p.join("fresh").to_string_lossy().as_ref()
    );
    assert!(home_p.join("fresh").is_dir());

    let code = |r: ApiResult<Opened>| r.err().map(|e| e.code).unwrap_or_default();
    // Inside a repository the new dir would open as the enclosing repo: refused.
    let inside_repo = home_p.join("repo");
    std::fs::create_dir(&inside_repo)?;
    sh(&inside_repo, &["init", "-q"]);
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &inside_repo.to_string_lossy(), "sub").await),
        "bad_request"
    );
    assert!(!inside_repo.join("sub").exists());
    // Inside the `.git` dir, or in a bare repository: refused too.
    let git_dir = inside_repo.join(".git").to_string_lossy().into_owned();
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &git_dir, "sub").await),
        "bad_request"
    );
    let bare = home_p.join("bare.git");
    std::fs::create_dir(&bare)?;
    sh(&bare, &["init", "-q", "--bare"]);
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &bare.to_string_lossy(), "sub").await),
        "bad_request"
    );
    assert!(!bare.join("sub").exists());
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &parent, "fresh").await),
        "conflict"
    );
    let out = outside.path().to_string_lossy().into_owned();
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &out, "x").await),
        "forbidden"
    );
    assert!(!outside.path().join("x").exists());
    // `..` in the parent resolves before the home check.
    let escape = format!("{parent}/../");
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &escape, "y").await),
        "forbidden"
    );
    for bad in ["", "a/b", "..", ".", " lead", "nul\0"] {
        assert_eq!(
            code(create_project_dir(&e.ctx, &home_p, &parent, bad).await),
            "bad_request",
            "{bad:?}"
        );
    }
    assert_eq!(
        code(create_project_dir(&e.ctx, &home_p, &format!("{parent}/missing"), "z").await),
        "not_found"
    );

    // Agents cannot call it at all.
    let (_, wid) = e.open().await?;
    let err = e
        .call_as(
            common::agent(&e, "agt_1", &wid),
            "project.create",
            json!({"parent": "~", "name": "nope"}),
        )
        .await
        .err()
        .map(|e| e.code)
        .unwrap_or_default();
    assert_eq!(err, "forbidden");
    Ok(())
}

#[tokio::test]
async fn create_with_op_is_idempotent() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let params = json!({"project_id": pid, "op": "op-1"});
    let first = e.call("workspace.create", params.clone()).await?;
    let retry = e.call("workspace.create", params).await?;
    assert_eq!(first["id"], retry["id"]);
    assert_eq!(first["branch"], retry["branch"]);
    let other = e
        .call("workspace.create", json!({"project_id": pid, "op": "op-2"}))
        .await?;
    assert_ne!(other["id"], first["id"]);
    let list = e.call("workspace.list", json!({"project_id": pid})).await?;
    assert_eq!(
        list.as_array().map(Vec::len),
        Some(3),
        "main + two worktrees"
    );
    Ok(())
}

#[tokio::test]
async fn squash_merge_makes_one_commit() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let head = sh(&e.repo, &["rev-parse", "HEAD"]);
    sh(&e.repo, &["checkout", "-q", "-b", "side"]);
    for f in ["x.txt", "y.txt"] {
        std::fs::write(e.repo.join(f), "x\n")?;
        sh(&e.repo, &["add", f]);
        sh(&e.repo, &["commit", "-qm", f]);
    }
    sh(&e.repo, &["checkout", "-q", "main"]);
    let ws = json!({"workspace_id": wid, "branch": "side", "squash": true});
    e.call("git.merge", ws.clone()).await?;
    assert_eq!(
        sh(&e.repo, &["rev-parse", "HEAD~1"]),
        head,
        "one new commit"
    );
    assert_eq!(
        sh(&e.repo, &["log", "-1", "--format=%s"]).trim(),
        "Squash merge side"
    );
    assert!(e.repo.join("y.txt").exists());
    let parents = sh(&e.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 2, "not a merge commit");
    // Nothing left to squash: no commit, no error.
    let tip = sh(&e.repo, &["rev-parse", "HEAD"]);
    e.call("git.merge", ws).await?;
    assert_eq!(sh(&e.repo, &["rev-parse", "HEAD"]), tip);

    // A conflicting squash leaves the checkout clean.
    sh(&e.repo, &["checkout", "-q", "-b", "clash"]);
    std::fs::write(e.repo.join("a.txt"), "theirs\n")?;
    sh(&e.repo, &["commit", "-qam", "theirs"]);
    sh(&e.repo, &["checkout", "-q", "main"]);
    std::fs::write(e.repo.join("a.txt"), "ours\n")?;
    sh(&e.repo, &["commit", "-qam", "ours"]);
    let r = e
        .call(
            "git.merge",
            json!({"workspace_id": wid, "branch": "clash", "squash": true, "message": "m"}),
        )
        .await;
    assert!(r.is_err());
    assert_eq!(sh(&e.repo, &["status", "--porcelain"]).trim(), "");
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "ours\n");
    Ok(())
}

#[tokio::test]
async fn autoname_renames_placeholder_branch_once() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    struct Fake;
    #[async_trait]
    impl LlmService for Fake {
        async fn generate_json(&self, _: &str, _: &str, _: Value) -> ApiResult<Value> {
            Ok(json!({"title": "Fix login bug", "branch": "Fix/Login Bug"}))
        }
    }
    e.ctx.services.put::<dyn LlmService>(Arc::new(Fake));
    let placeholder = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    let named = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "mine"}),
        )
        .await?;
    let autoname = |id: &Value| {
        e.ctx.call_internal::<Workspace>(
            "workspace.autoname",
            json!({"id": id, "text": "fix the login bug"}),
        )
    };

    let w = autoname(&placeholder["id"]).await?;
    assert_eq!(w.branch.as_deref(), Some("fix/login-bug"));
    assert_eq!(w.title, "Fix login bug");
    assert_eq!(w.path, placeholder["path"].as_str().unwrap_or_default());
    let dir = PathBuf::from(&w.path);
    assert_eq!(
        sh(&dir, &["branch", "--show-current"]).trim(),
        "fix/login-bug"
    );
    assert!(
        sh(
            &e.repo,
            &[
                "branch",
                "--list",
                placeholder["branch"].as_str().unwrap_or("?")
            ]
        )
        .trim()
        .is_empty()
    );

    // Once only: a second first prompt keeps the name.
    sh(&dir, &["branch", "-m", "fix/login-bug", "kept"]);
    e.ctx
        .call_internal::<Value>(
            "git.checkout",
            json!({"workspace_id": w.id, "branch": "kept"}),
        )
        .await?;
    let again = autoname(&placeholder["id"]).await?;
    assert_eq!(again.branch.as_deref(), Some("kept"));

    // A branch the caller chose is never renamed.
    let w = autoname(&named["id"]).await?;
    assert_eq!(w.branch.as_deref(), Some("mine"));
    assert_eq!(
        sh(&PathBuf::from(&w.path), &["branch", "--show-current"]).trim(),
        "mine"
    );
    Ok(())
}

/// Titles a workspace `Task: <prompt>`; suggests no branch.
struct EchoLlm;

#[async_trait]
impl LlmService for EchoLlm {
    async fn generate_json(&self, _: &str, input: &str, _: Value) -> ApiResult<Value> {
        Ok(json!({"title": format!("Task: {input}")}))
    }
}

#[tokio::test]
async fn autoname_replaces_only_a_placeholder_title() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    e.ctx.services.put::<dyn LlmService>(Arc::new(EchoLlm));
    let autoname = |id: &Value, text: &str| {
        e.ctx
            .call_internal::<Workspace>("workspace.autoname", json!({"id": id, "text": text}))
    };

    // No title given: the branch stands in and autoname replaces it, once.
    let placeholder = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    assert_eq!(placeholder["title"], placeholder["branch"]);
    let w = autoname(&placeholder["id"], "first").await?;
    assert_eq!(w.title, "Task: first");
    let w = autoname(&placeholder["id"], "second").await?;
    assert_eq!(w.title, "Task: first", "an earlier auto-title stays");

    // A branch the caller named still gets a real title.
    let branch_only = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "named-branch"}),
        )
        .await?;
    assert_eq!(autoname(&branch_only["id"], "x").await?.title, "Task: x");

    // A title given to create is kept.
    let titled = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "My work"}),
        )
        .await?;
    assert_eq!(autoname(&titled["id"], "x").await?.title, "My work");

    // A user rename is kept, even back to the placeholder text.
    let renamed = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    e.call(
        "workspace.rename",
        json!({"id": renamed["id"], "title": renamed["title"]}),
    )
    .await?;
    assert_eq!(
        autoname(&renamed["id"], "x").await?.title,
        renamed["title"].as_str().unwrap_or_default()
    );
    Ok(())
}

/// Without an `LlmService`, the prompting agent's provider names the
/// workspace (V3 W7), and only while there is a placeholder to replace.
#[tokio::test]
async fn autoname_uses_the_agents_provider_without_an_llm() -> anyhow::Result<()> {
    #[derive(Default)]
    struct ByAgent(std::sync::Mutex<Vec<String>>);
    #[async_trait]
    impl paseo_core::services::ProviderLlm for ByAgent {
        async fn generate_json(
            &self,
            agent: &str,
            _: &str,
            input: &str,
            _: Value,
        ) -> ApiResult<Value> {
            paseo_core::lock(&self.0).push(agent.to_string());
            Ok(json!({"title": format!("By {agent}: {input}")}))
        }
    }
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    let p = Arc::new(ByAgent::default());
    e.ctx
        .services
        .put::<dyn paseo_core::services::ProviderLlm>(p.clone());
    let w = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    // No agent, no provider: nothing to run on.
    let same: Workspace = e
        .ctx
        .call_internal("workspace.autoname", json!({"id": w["id"], "text": "x"}))
        .await?;
    assert_eq!(same.title, w["title"].as_str().unwrap_or_default());
    let named: Workspace = e
        .ctx
        .call_internal(
            "workspace.autoname",
            json!({"id": w["id"], "text": "fix it", "agent": "agt_1"}),
        )
        .await?;
    assert_eq!(named.title, "By agt_1: fix it");
    // The Main checkout has no placeholder: no session is started.
    let calls = paseo_core::lock(&p.0).len();
    let main: Workspace = e
        .ctx
        .call_internal(
            "workspace.autoname",
            json!({"id": main_id, "text": "y", "agent": "agt_1"}),
        )
        .await?;
    assert_eq!(main.title, "myrepo");
    assert_eq!(paseo_core::lock(&p.0).len(), calls);
    Ok(())
}

#[tokio::test]
async fn create_checks_out_a_remote_only_branch_tracking_it() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let remotes = tempfile::tempdir()?;
    // `origin` has `foo`; a second remote, `upstream`, has `bar`.
    for (remote, branch) in [("origin", "foo"), ("upstream", "bar")] {
        let bare = remotes.path().join(format!("{remote}.git"));
        sh(
            remotes.path(),
            &["init", "-q", "--bare", &bare.to_string_lossy()],
        );
        sh(&e.repo, &["remote", "add", remote, &bare.to_string_lossy()]);
        sh(&e.repo, &["checkout", "-q", "-b", branch]);
        std::fs::write(e.repo.join(format!("{branch}.txt")), "x\n")?;
        sh(&e.repo, &["add", "-A"]);
        sh(&e.repo, &["commit", "-q", "-m", branch]);
        sh(&e.repo, &["push", "-q", remote, branch]);
        sh(&e.repo, &["checkout", "-q", "main"]);
        sh(&e.repo, &["branch", "-q", "-D", branch]);
    }
    for (remote, branch) in [("origin", "foo"), ("upstream", "bar")] {
        let w = e
            .call(
                "workspace.create",
                json!({"project_id": pid, "branch": branch}),
            )
            .await?;
        assert_eq!(w["branch"], json!(branch));
        assert!(w.get("base").is_none(), "{w}");
        let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
        assert!(
            dir.join(format!("{branch}.txt")).exists(),
            "remote's commit"
        );
        assert_eq!(
            sh(&dir, &["rev-parse", "HEAD"]),
            sh(&e.repo, &["rev-parse", &format!("{remote}/{branch}")])
        );
        assert_eq!(
            sh(&dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]).trim(),
            format!("{remote}/{branch}")
        );
    }
    Ok(())
}

#[tokio::test]
async fn branch_rename_renames_the_worktree_branch() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    let w = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    let id = w["id"].clone();
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    let mut sub = e
        .ctx
        .subscribe_local(client(), "workspaces", Value::Null, None)
        .await?;

    let r = e
        .call(
            "git.branch.rename",
            json!({"workspace_id": id, "name": " feat/login "}),
        )
        .await?;
    assert_eq!(r["branch"], json!("feat/login"));
    assert_eq!(sh(&dir, &["branch", "--show-current"]).trim(), "feat/login");
    let item = loop {
        let d = next_delta(&mut sub).await?;
        if d["op"] == "upsert" && d["item"]["id"] == id {
            break d["item"].clone();
        }
    };
    assert_eq!(item["branch"], json!("feat/login"));

    // The user named it: autoname no longer renames the branch.
    struct BranchLlm;
    #[async_trait]
    impl LlmService for BranchLlm {
        async fn generate_json(&self, _: &str, _: &str, _: Value) -> ApiResult<Value> {
            Ok(json!({"title": "T", "branch": "other-name"}))
        }
    }
    e.ctx.services.put::<dyn LlmService>(Arc::new(BranchLlm));
    let after: Workspace = e
        .ctx
        .call_internal("workspace.autoname", json!({"id": id, "text": "x"}))
        .await?;
    assert_eq!(after.branch.as_deref(), Some("feat/login"));

    for (params, code) in [
        (
            json!({"workspace_id": id, "name": "bad..name"}),
            "bad_request",
        ),
        (json!({"workspace_id": id, "name": "-x"}), "bad_request"),
        (json!({"workspace_id": id, "name": "main"}), "conflict"),
        (
            json!({"workspace_id": main_id, "name": "trunk"}),
            "bad_request",
        ),
    ] {
        assert_eq!(
            e.code("git.branch.rename", params.clone()).await,
            code,
            "{params}"
        );
    }
    assert_eq!(sh(&dir, &["branch", "--show-current"]).trim(), "feat/login");
    assert_eq!(sh(&e.repo, &["branch", "--show-current"]).trim(), "main");
    Ok(())
}

#[tokio::test]
async fn status_watcher_is_shared_and_stops_after_the_last_holder() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let watchers = Arc::new(watch::Watchers::default());
    let branch = || async {
        store::workspace(&e.ctx, &wid)
            .await
            .ok()
            .and_then(|w| w.branch)
    };
    async fn wait_for_branch<F, Fut>(branch: F, want: &str) -> bool
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Option<String>>,
    {
        for _ in 0..100 {
            if branch().await.as_deref() == Some(want) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    let first = watchers.acquire(&e.ctx, &wid, e.repo.clone());
    let second = watchers.acquire(&e.ctx, &wid, e.repo.clone());
    assert_eq!(watchers.holders(&wid), 2, "one watcher, two holders");
    drop(first);
    assert!(watchers.watching(&wid));
    // The remaining holder's watcher still runs: a branch switch reaches the store.
    sh(&e.repo, &["checkout", "-q", "-b", "one"]);
    assert!(wait_for_branch(branch, "one").await);
    // Let any refresh in flight finish before stopping.
    tokio::time::sleep(Duration::from_millis(500)).await;

    drop(second);
    assert!(!watchers.watching(&wid));
    sh(&e.repo, &["checkout", "-q", "-b", "two"]);
    // Past the debounce's 2 s cap: a live watcher would have refreshed.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(branch().await.as_deref(), Some("one"), "watcher stopped");
    Ok(())
}

#[tokio::test]
async fn clone_times_out_and_leaves_nothing_behind() -> anyhow::Result<()> {
    let e = env().await?;
    let dest = tempfile::tempdir()?;
    // A server that accepts and never answers keeps git waiting.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let held = tokio::spawn(async move {
        let mut socks = vec![];
        while let Ok((s, _)) = listener.accept().await {
            socks.push(s);
        }
    });
    let p = CloneParams {
        url: format!("http://{addr}/r.git"),
        dir: Some(dest.path().join("slow").to_string_lossy().into_owned()),
        clone_id: None,
    };
    let started = std::time::Instant::now();
    let err = clone::clone_into(
        &e.ctx,
        &WorkspacesConfig::default(),
        &p,
        None,
        Duration::from_secs(1),
    )
    .await
    .err()
    .ok_or_else(|| anyhow::anyhow!("clone should time out"))?;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(err.message.contains("timed out"), "{err:?}");
    held.abort();
    // The staging dir goes with the killed git.
    let mut left = 0;
    for _ in 0..50 {
        left = std::fs::read_dir(dest.path())?.count();
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(left, 0, "nothing left in {}", dest.path().display());
    Ok(())
}

/// Polls `workspace.setup.status` until the run is over.
async fn setup_done(e: &Env, ws: &Value) -> anyhow::Result<Value> {
    for _ in 0..200 {
        let s = e
            .call("workspace.setup.status", json!({"workspace_id": ws}))
            .await?;
        if s["status"] != "running" {
            return Ok(s);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("setup still running")
}

#[tokio::test]
async fn setup_runs_each_command_and_reports_status() -> anyhow::Result<()> {
    let e = env().await?;
    let config = e.repo.join(".paseo/config.toml");
    write(
        &config,
        "[worktree]\nsetup=['echo one', 'printf two >&2; exit 3', 'echo never']\n",
    );
    paseo_core::project_config::set_trust(&e.ctx, &e.repo, false).await?;
    let (pid, main_id) = e.open().await?;
    let mut setups = e
        .ctx
        .subscribe_local(client(), "workspace.setups", Value::Null, None)
        .await?;
    assert_eq!(setups.snapshot, Some(json!([])));

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "s1"}),
        )
        .await?;
    let wid = w["id"].clone();
    let mut topic = e
        .ctx
        .subscribe_local(
            client(),
            "workspace.setup",
            json!({"workspace_id": wid}),
            None,
        )
        .await?;
    let s = setup_done(&e, &wid).await?;
    assert_eq!(s["status"], "failed", "{s}");
    let cmds = &s["commands"];
    assert_eq!(cmds[0]["status"], "succeeded");
    assert_eq!(cmds[0]["exit_code"], 0);
    assert_eq!(cmds[0]["log"], "one\n");
    assert_eq!(cmds[1]["status"], "failed");
    assert_eq!(cmds[1]["exit_code"], 3);
    assert_eq!(cmds[1]["log"], "two");
    assert_eq!(cmds[2]["status"], "pending", "a failure stops the run");
    assert!(s["finished_at"].is_i64());

    // The collection goes running, then failed.
    let d = next_delta(&mut setups).await?;
    assert_eq!(d["item"], json!({"id": wid, "status": "running"}));
    let d = next_delta(&mut setups).await?;
    assert_eq!(d["item"], json!({"id": wid, "status": "failed"}));
    // The topic follows the run to the same final status.
    let mut last = topic.snapshot.clone().unwrap_or_default();
    while last["status"] != "failed" {
        last = next_delta(&mut topic).await?;
    }
    assert_eq!(last, s);

    // Changed config: untrusted again, so it does not run.
    let marker_dir = tempfile::tempdir()?;
    let marker = marker_dir.path().join("marker");
    let cmd = format!("sleep 2 && touch {}", marker.display());
    write(&config, &format!("[worktree]\nsetup=['{cmd}']\n"));
    assert_eq!(
        e.code("workspace.setup.run", json!({"workspace_id": wid}))
            .await,
        "forbidden"
    );
    paseo_core::project_config::set_trust(&e.ctx, &e.repo, false).await?;
    let r = e
        .call("workspace.setup.run", json!({"workspace_id": wid}))
        .await?;
    assert_eq!(r["status"], "running");
    assert_eq!(r["commands"][0]["command"], cmd);
    assert_eq!(
        e.code("workspace.setup.run", json!({"workspace_id": wid}))
            .await,
        "conflict"
    );
    assert_eq!(
        e.code("workspace.setup.run", json!({"workspace_id": main_id}))
            .await,
        "bad_request",
        "only worktrees"
    );
    let d = next_delta(&mut setups).await?;
    assert_eq!(d["item"]["status"], "running");

    // Archiving stops it and forgets the status.
    e.call("workspace.archive", json!({"id": wid})).await?;
    assert_eq!(
        next_delta(&mut setups).await?,
        json!({"op": "remove", "id": wid})
    );
    assert_eq!(
        e.code("workspace.setup.status", json!({"workspace_id": wid}))
            .await,
        "not_found"
    );
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!marker.exists(), "the command was killed");
    Ok(())
}

// ---------------------------------------------------------------- checkpoints

/// What a checkpoint must leave alone: HEAD, the index (staged entries and
/// what is staged against HEAD) and the stash.
fn user_state(repo: &Path) -> (String, String, String, String) {
    (
        sh(repo, &["rev-parse", "HEAD"]),
        sh(repo, &["ls-files", "-s"]),
        sh(repo, &["diff", "--cached", "--name-status"]),
        sh(repo, &["stash", "list"]),
    )
}

fn tree_paths(repo: &Path, commit: &str) -> Vec<String> {
    sh(repo, &["ls-tree", "-r", "--name-only", commit])
        .lines()
        .map(String::from)
        .collect()
}

fn diff_paths(r: &Value) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = r["files"]
        .as_array()
        .map(|f| {
            f.iter()
                .map(|x| {
                    (
                        x["path"].as_str().unwrap_or_default().to_string(),
                        x["status"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[tokio::test]
async fn checkpoint_restore_round_trip() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let repo = e.repo.clone();
    // A staged change, then an unstaged one on top; untracked and ignored files.
    write(&repo.join("a.txt"), "staged\n");
    sh(&repo, &["add", "a.txt"]);
    write(&repo.join("a.txt"), "worktree\n");
    write(&repo.join("u.txt"), "untracked\n");
    write(&repo.join("ignored/x"), "ignored\n");
    let state = user_state(&repo);

    let c1 = e
        .call(
            "workspace.checkpoint",
            json!({"workspace": wid, "label": " first "}),
        )
        .await?;
    let c1_id = c1["id"].as_str().unwrap_or_default().to_string();
    let c1_commit = c1["commit"].as_str().unwrap_or_default().to_string();
    assert_eq!(c1["label"], "first");
    assert_eq!(c1["workspace"], json!(wid));
    assert_eq!(c1["created_by"], "test");
    assert_eq!(
        sh(
            &repo,
            &[
                "rev-parse",
                &format!("refs/paseo/checkpoints/{wid}/{c1_id}")
            ]
        )
        .trim(),
        c1_commit
    );
    assert_eq!(
        sh(&repo, &["rev-parse", &format!("{c1_commit}^")]),
        state.0,
        "parent is HEAD"
    );
    assert_eq!(
        tree_paths(&repo, &c1_commit),
        vec![".gitignore", "a.txt", "u.txt"],
        "untracked included, ignored left out"
    );
    assert_eq!(
        sh(&repo, &["show", &format!("{c1_commit}:a.txt")]),
        "worktree\n"
    );
    assert_eq!(user_state(&repo), state, "index, HEAD and stash untouched");

    // Change everything: edit, delete, add a file and a directory, more ignored.
    write(&repo.join("a.txt"), "edited\n");
    std::fs::remove_file(repo.join("u.txt"))?;
    write(&repo.join("new.txt"), "new\n");
    write(&repo.join("newdir/deep/f.txt"), "f\n");
    write(&repo.join("ignored/y"), "ignored too\n");

    // Checkpoint against the working tree, untracked files included.
    let d = e
        .call(
            "git.diff",
            json!({"workspace_id": wid, "from_checkpoint": c1_id}),
        )
        .await?;
    let want = vec![
        ("a.txt".to_string(), "modified".to_string()),
        ("new.txt".into(), "added".into()),
        ("newdir/deep/f.txt".into(), "added".into()),
        ("u.txt".into(), "deleted".into()),
    ];
    assert_eq!(diff_paths(&d), want);
    let c2 = e
        .call("workspace.checkpoint", json!({"workspace_id": wid}))
        .await?;
    let c2_id = c2["id"].as_str().unwrap_or_default().to_string();
    assert!(c2.get("label").is_none());
    let d = e
        .call(
            "git.diff",
            json!({"workspace_id": wid, "from_checkpoint": c1_id, "to_checkpoint": c2_id}),
        )
        .await?;
    assert_eq!(diff_paths(&d), want);
    // Working tree to a checkpoint: the reverse.
    let d = e
        .call(
            "git.diff",
            json!({"workspace_id": wid, "to_checkpoint": c1_id, "path": "u.txt"}),
        )
        .await?;
    assert_eq!(diff_paths(&d), vec![("u.txt".into(), "added".into())]);
    assert_eq!(
        e.code(
            "git.diff",
            json!({"workspace_id": wid, "from_checkpoint": c1_id, "staged": true})
        )
        .await,
        "bad_request"
    );

    // Restore the first: tracked and untracked files come back, files it
    // lacked go, ignored files stay.
    let r = e.call("workspace.restore", json!({"id": c1_id})).await?;
    assert_eq!(r["restored"]["id"], json!(c1_id));
    assert_eq!(r["before"]["label"], "before restore");
    assert_eq!(std::fs::read_to_string(repo.join("a.txt"))?, "worktree\n");
    assert_eq!(std::fs::read_to_string(repo.join("u.txt"))?, "untracked\n");
    assert!(!repo.join("new.txt").exists());
    assert!(!repo.join("newdir").exists(), "emptied directories go too");
    assert!(repo.join("ignored/x").exists() && repo.join("ignored/y").exists());
    assert_eq!(user_state(&repo), state, "the user's index is as it was");
    // Same content as the checkpoint, so its snapshot diff is empty.
    let d = e
        .call(
            "git.diff",
            json!({"workspace_id": wid, "from_checkpoint": c1_id}),
        )
        .await?;
    assert_eq!(diff_paths(&d), vec![]);

    // Undo the restore with the "before restore" checkpoint.
    let before = r["before"]["id"].as_str().unwrap_or_default().to_string();
    e.call("workspace.restore", json!({"id": before})).await?;
    assert_eq!(std::fs::read_to_string(repo.join("a.txt"))?, "edited\n");
    assert_eq!(
        std::fs::read_to_string(repo.join("newdir/deep/f.txt"))?,
        "f\n"
    );
    assert!(!repo.join("u.txt").exists());

    // Newest first; delete drops the ref too.
    let list = e
        .call("workspace.checkpoints", json!({"workspace": wid}))
        .await?;
    assert_eq!(list.as_array().map(Vec::len), Some(4));
    assert_eq!(list[3]["id"], json!(c1_id));
    e.call("workspace.checkpoint.delete", json!({"id": c2_id}))
        .await?;
    assert!(!common::git_ok(
        &repo,
        &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/paseo/checkpoints/{wid}/{c2_id}")
        ]
    ));
    assert_eq!(
        e.code("workspace.checkpoint.delete", json!({"id": c2_id}))
            .await,
        "not_found"
    );
    let list = e
        .call("workspace.checkpoints", json!({"workspace": wid}))
        .await?;
    assert_eq!(list.as_array().map(Vec::len), Some(3));

    // Archiving the workspace removes its refs and rows.
    e.call("workspace.archive", json!({"id": wid})).await?;
    assert_eq!(sh(&repo, &["for-each-ref", "refs/paseo/"]), "");
    let list = e
        .call("workspace.checkpoints", json!({"workspace": wid}))
        .await?;
    assert_eq!(list, json!([]));
    assert_eq!(
        e.code("workspace.checkpoint", json!({"workspace": wid}))
            .await,
        "conflict",
        "archived"
    );
    assert_eq!(user_state(&repo), state);
    Ok(())
}

#[tokio::test]
async fn checkpoints_on_an_unborn_branch_agent_scope_and_non_git() -> anyhow::Result<()> {
    let e = Setup {
        files: &[("a.txt", "one\n")],
        git: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (_, plain) = e.open().await?;
    assert_eq!(
        e.code("workspace.checkpoint", json!({"workspace": plain}))
            .await,
        "bad_request",
        "not a git repository"
    );

    // An unborn branch: the checkpoint has no parent.
    let e = Setup {
        files: &[],
        git: false,
        ..Setup::default()
    }
    .build()
    .await?;
    sh(&e.repo, &["init", "-q", "-b", "main"]);
    write(&e.repo.join("f.txt"), "f\n");
    let (_, wid) = e.open().await?;
    let agent = common::agent(&e, "agt_1", &wid);
    let c = e
        .call_as(
            agent.clone(),
            "workspace.checkpoint",
            json!({"workspace": wid}),
        )
        .await?;
    let commit = c["commit"].as_str().unwrap_or_default();
    assert_eq!(c["created_by"], json!(format!("{}/agt_1", e.ctx.host_id)));
    assert_eq!(tree_paths(&e.repo, commit), vec!["f.txt"]);
    assert!(!common::git_ok(
        &e.repo,
        &["rev-parse", "-q", "--verify", &format!("{commit}^")]
    ));
    assert_eq!(sh(&e.repo, &["ls-files"]), "", "index untouched");
    // An agent of another workspace may not see, take or delete them.
    let (_, other_ws) = {
        let tmp = tempfile::tempdir()?;
        let o = e.call("project.open", json!({"path": tmp.path()})).await?;
        (
            tmp,
            o["workspace"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    };
    let stranger = common::agent(&e, "agt_2", &other_ws);
    for (m, p) in [
        ("workspace.checkpoint", json!({"workspace": wid})),
        ("workspace.checkpoints", json!({"workspace": wid})),
        ("workspace.checkpoint.delete", json!({"id": c["id"]})),
    ] {
        let err = e.call_as(stranger.clone(), m, p).await.err();
        assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"), "{m}");
    }
    // Restore is for clients.
    let err = e
        .call_as(agent, "workspace.restore", json!({"id": c["id"]}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code).as_deref(), Some("forbidden"));
    Ok(())
}

#[tokio::test]
async fn restore_refuses_while_an_agent_runs_a_turn() -> anyhow::Result<()> {
    let status: Arc<std::sync::Mutex<&'static str>> = Arc::new(std::sync::Mutex::new("running"));
    let s = status.clone();
    let e = Setup::default()
        .build_with(move |reg| {
            reg.method(
                "agent.list",
                MethodOpts::internal("test double"),
                move |_req, p: Value| {
                    let s = s.clone();
                    async move {
                        let st = *paseo_core::lock(&s);
                        ApiResult::Ok(json!([{
                            "id": "agt_1", "workspace_id": p["workspace_id"], "provider": "claude",
                            "title": "t", "status": st, "capabilities": [], "archived": false,
                            "created_at": 0, "updated_at": 0,
                        }]))
                    }
                },
            );
        })
        .await?;
    let (_, wid) = e.open().await?;
    let c = e
        .call("workspace.checkpoint", json!({"workspace": wid}))
        .await?;
    write(&e.repo.join("a.txt"), "changed\n");
    let err = e
        .call("workspace.restore", json!({"id": c["id"]}))
        .await
        .err();
    assert_eq!(err.as_ref().map(|e| e.code.as_str()), Some("conflict"));
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "changed\n");
    let list = e
        .call("workspace.checkpoints", json!({"workspace": wid}))
        .await?;
    assert_eq!(
        list.as_array().map(Vec::len),
        Some(1),
        "no before-restore checkpoint"
    );

    *paseo_core::lock(&status) = "idle";
    e.call("workspace.restore", json!({"id": c["id"]})).await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "one\n");
    Ok(())
}

/// A changed branch emits `workspace.checkout_changed` (the
/// `checkout_changed` hook); checking out the current branch does not.
#[tokio::test]
async fn checkout_emits_checkout_changed() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat/hook"}),
        )
        .await?;
    let wid = w["id"].as_str().unwrap_or_default().to_string();
    let mut events = e.ctx.events.subscribe();
    e.call(
        "git.checkout",
        json!({"workspace_id": wid, "branch": "feat/hook"}),
    )
    .await?;
    e.call(
        "git.checkout",
        json!({"workspace_id": wid, "branch": "feat/other", "create": true}),
    )
    .await?;
    let mut seen = vec![];
    while let Ok(ev) = events.try_recv() {
        if ev.kind == "workspace.checkout_changed" {
            seen.push(ev.data);
        }
    }
    assert_eq!(
        seen,
        vec![json!({"workspace_id": wid, "branch": "feat/other"})]
    );
    Ok(())
}

#[tokio::test]
async fn a_linked_worktree_opens_as_a_workspace_of_its_repository() -> anyhow::Result<()> {
    let e = env().await?;
    let parent = e.repo.parent().map(Path::to_path_buf).unwrap_or_default();
    sh(&e.repo, &["worktree", "add", "-b", "feat", "../wt-feat"]);
    sh(&e.repo, &["worktree", "add", "-b", "old", "../wt-old"]);
    let main = e.call("project.open", json!({"path": e.repo})).await?;
    let wt = e
        .call("project.open", json!({"path": parent.join("wt-feat")}))
        .await?;
    assert_eq!(wt["project"]["id"], main["project"]["id"]);
    assert_eq!(wt["workspace"]["kind"], json!("worktree"));
    assert_eq!(wt["workspace"]["branch"], json!("feat"));
    let again = e
        .call("project.open", json!({"path": parent.join("wt-feat/")}))
        .await?;
    assert_eq!(again["workspace"]["id"], wt["workspace"]["id"]);

    // An older build opened a worktree as its own project: startup folds it in.
    let old = parent.join("wt-old").canonicalize()?;
    let (stale, stale_ws) =
        store::insert_project(&e.ctx, &old.to_string_lossy(), "wt-old", true, None, None).await?;
    merge_worktree_projects(&e.ctx).await?;
    let projects = store::projects(&e.ctx).await?;
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert!(projects.iter().all(|p| p.id != stale.id));
    let moved = store::workspace(&e.ctx, &stale_ws.id).await?;
    assert_eq!(
        Some(moved.project_id.as_str()),
        main["project"]["id"].as_str()
    );
    assert_eq!(moved.kind, WorkspaceKind::Worktree);
    Ok(())
}
