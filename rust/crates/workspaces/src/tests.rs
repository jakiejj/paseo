//! Drives the crate through a real `Ctx`, registry and jj repos (colocated
//! with git) in temp dirs.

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
pub(crate) mod common;

use common::{Env, Setup, client, jj, jj_workspaces, next_delta, sh, write};

async fn env_with(config: &str) -> anyhow::Result<Env> {
    Setup {
        name: "myrepo",
        files: &[("a.txt", "one\n"), (".gitignore", "ignored/\n")],
        config,
        origin: true,
        ..Setup::default()
    }
    .build()
    .await
}

async fn env() -> anyhow::Result<Env> {
    env_with("").await
}

/// Commit the project's files to `main` on origin, so new workspaces get
/// them. A workspace runs the setup and teardown in its own checkout.
fn publish_main(e: &Env) {
    jj(&e.repo, &["commit", "-m", "publish"]);
    jj(&e.repo, &["bookmark", "set", "main", "-r", "@-"]);
    sh(&e.repo, &["push", "-q", "origin", "main"]);
    jj(&e.repo, &["git", "import"]);
}

#[tokio::test]
async fn project_actions_recent_folders() -> anyhow::Result<()> {
    let recent = tempfile::tempdir()?;
    let root = recent.path().canonicalize()?.join("checkout");
    std::fs::create_dir_all(root.join(".jj/repo"))?;
    std::fs::create_dir_all(root.join("src"))?;
    let git = recent.path().join("git");
    std::fs::create_dir_all(git.join(".git"))?;
    let plain = recent.path().join("plain");
    std::fs::create_dir_all(&plain)?;
    let e = Setup::default()
        .build_with(|reg| {
            reg.method(
                "agent.sessions.recent",
                MethodOpts::internal("test"),
                move |req, p: Value| {
                    let root = root.clone();
                    let plain = plain.clone();
                    let git = git.clone();
                    async move {
                        assert_eq!(p["since"], 10);
                        let open = store::projects(&req.ctx).await?;
                        ApiResult::Ok(json!({"sessions":[
                    {"cwd":root,"provider":"codex","last_activity_at":30},
                    {"cwd":root.join("src"),"provider":"claude","last_activity_at":50},
                    {"cwd":root.join("missing"),"provider":"claude","last_activity_at":90},
                    {"cwd":git,"provider":"codex","last_activity_at":100},
                    {"cwd":plain,"provider":"claude","last_activity_at":20},
                    {"cwd":open[0].path,"provider":"claude","last_activity_at":70}
                ],"provider_errors":[]}))
                    }
                },
            );
        })
        .await?;
    e.open().await?;
    let r = e.call("project.suggestions", json!({"since":10})).await?;
    assert_eq!(r["suggestions"].as_array().map(Vec::len), Some(2));
    assert_eq!(r["suggestions"][0]["display_name"], "checkout");
    assert_eq!(r["suggestions"][0]["session_count"], 2);
    assert_eq!(
        r["suggestions"][0]["provider_ids"],
        json!(["claude", "codex"])
    );
    assert_eq!(r["suggestions"][0]["last_activity_at"], 50);
    let limited = e
        .call("project.suggestions", json!({"since":10,"limit":1}))
        .await?;
    assert_eq!(limited["suggestions"], json!([r["suggestions"][0]]));
    Ok(())
}

#[tokio::test]
async fn project_actions_rename_and_reset() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        name: "myrepo",
        ..Setup::default()
    }
    .build()
    .await?;
    let (id, _) = e.open().await?;
    let mut projects = e
        .ctx
        .subscribe_local(client(), "projects", Value::Null, None)
        .await?;
    for (input, custom, display) in [
        (json!("  My fork "), json!("My fork"), "My fork"),
        (json!(null), json!(null), "myrepo"),
        (json!("Again"), json!("Again"), "Again"),
        (json!(" "), json!(null), "myrepo"),
    ] {
        let p = e
            .call("project.rename", json!({"id": id, "custom_name": input}))
            .await?;
        assert_eq!(p["custom_name"], custom);
        assert_eq!(p["name"], display);
        assert_eq!(next_delta(&mut projects).await?["item"], p);
        assert_eq!(e.call("project.list", json!({})).await?[0], p);
    }
    assert_eq!(
        e.code("project.rename", json!({"id":"unknown","custom_name":"X"}))
            .await,
        "not_found"
    );
    Ok(())
}

#[tokio::test]
async fn project_actions_workspace_unread() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (_, id) = e.open().await?;
    let params = json!({"workspace_id": id});
    let mut updates = e
        .ctx
        .subscribe_local(client(), "attention", Value::Null, None)
        .await?;
    for (i, (name, status, parent)) in [
        ("older", "closed", None),
        ("error", "error", Some("host/away")),
        ("child", "idle", Some("host/older")),
        ("busy", "running", None),
        ("permission", "idle", None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut a = fake_agent(name, &json!(id), name, i as i64, None);
        a["status"] = json!(status);
        a["parent"] = json!(parent);
        add_agent(&agents, a);
    }
    paseo_core::attention::raise(
        &e.ctx,
        paseo_protocol::types::AttentionKind::PermissionPending,
        "permission",
        &id,
        "allow?",
    )
    .await?;
    next_delta(&mut updates).await?;
    for (name, kind) in [("error", "agent_error"), ("older", "agent_finished")] {
        let a = e.call("workspace.mark_unread", params.clone()).await?;
        assert_eq!(a["target"], name);
        assert_eq!(a["kind"], kind);
        assert_eq!(next_delta(&mut updates).await?["item"], a);
    }
    assert_eq!(
        e.code("workspace.mark_unread", params.clone()).await,
        "conflict"
    );
    assert_eq!(
        e.call("attention.mark_read", json!({"workspace_ids":[id]}))
            .await?["cleared"],
        2
    );
    assert_eq!(
        e.call("attention.list", json!({})).await?[0]["target"],
        "permission"
    );
    assert_eq!(
        e.call("workspace.mark_unread", params).await?["target"],
        "error"
    );
    Ok(())
}

#[tokio::test]
async fn open_is_idempotent_and_detects_jj() -> anyhow::Result<()> {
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
    assert_eq!(r1["project"]["jj"], json!({"colocated": true}));
    assert_eq!(r1["project"]["name"], json!("myrepo"));
    assert_eq!(r1["workspace"]["kind"], json!("main"));
    assert_eq!(
        r1["workspace"]["jj"],
        json!({"name": "default", "colocated": true})
    );
    assert!(r1["workspace"].get("bookmark").is_none(), "{r1}");
    let ev = tokio::time::timeout(Duration::from_secs(5), sub.events.next()).await?;
    assert!(matches!(ev, Some(SubEvent::Delta { delta, .. }) if delta["op"] == "upsert"));

    let plain = tempfile::tempdir()?;
    let r = e
        .call("project.open", json!({"path": plain.path()}))
        .await?;
    assert!(r["project"].get("jj").is_none(), "{r}");
    assert!(r["workspace"].get("jj").is_none(), "{r}");
    let list = e.call("project.list", Value::Null).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(2));

    let pid = r["project"]["id"].clone();
    e.call("project.remove", json!({"id": pid})).await?;
    assert!(plain.path().exists());
    let list = e.call("workspace.list", json!({})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    Ok(())
}

/// Paseo never converts a repo: a git repo without jj is refused with the
/// command that converts it, and opens once the user ran it.
#[tokio::test]
async fn a_git_repo_without_jj_is_refused_until_converted() -> anyhow::Result<()> {
    let e = Setup {
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    std::fs::create_dir_all(e.repo.join("sub"))?;
    for path in [e.repo.clone(), e.repo.join("sub")] {
        let err = e
            .call("project.open", json!({"path": path}))
            .await
            .err()
            .unwrap_or_else(|| ApiError::internal("opened"));
        assert_eq!(err.code, paseo_protocol::code::FAILED_PRECONDITION);
        assert!(
            err.message.contains("jj git init --colocate"),
            "{}",
            err.message
        );
        let data = err.data.unwrap_or_default();
        assert_eq!(data["command"], json!("jj git init --colocate"));
        assert_eq!(data["path"], json!(e.repo));
    }
    assert!(!e.repo.join(".jj").exists(), "Paseo did not convert it");
    assert_eq!(e.call("project.list", json!({})).await?, json!([]));

    jj(&e.repo, &["git", "init", "--colocate"]);
    let r = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(r["project"]["jj"], json!({"colocated": true}));
    Ok(())
}

#[tokio::test]
async fn workspace_create_and_archive() -> anyhow::Result<()> {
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
    publish_main(&e);
    std::fs::write(e.repo.join("uncommitted.txt"), "wip\n")?;
    // Repo-file setup/teardown only run once the project is trusted.
    paseo_core::project_config::set_trust(&e.ctx, &e.repo, false).await?;
    let (pid, main_id) = e.open().await?;

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "feat/login"}),
        )
        .await?;
    let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
    let hash = slug::project_hash(&e.repo.canonicalize()?.to_string_lossy());
    assert!(
        path.ends_with(format!("worktrees/{hash}/feat-login")),
        "{path:?}"
    );
    assert!(path.join("a.txt").exists(), "trunk's files");
    assert!(
        !path.join("uncommitted.txt").exists(),
        "Main's uncommitted files stay there"
    );
    assert_eq!(w["kind"], json!("added"));
    assert_eq!(w["created_by_daemon"], json!(true));
    assert_eq!(w["title"], json!("feat/login"));
    assert_eq!(w["bookmark"], json!("feat/login"));
    assert_eq!(
        w["jj"],
        json!({"name": "paseo-feat-login", "colocated": true})
    );
    // `clonefile` on APFS, `checkout` where there is no copy-on-write.
    assert!(
        w["populate"]["method"].is_string() && w["populate"]["ms"].is_u64(),
        "{w}"
    );
    assert!(jj_workspaces(&e.repo).contains(&"paseo-feat-login".to_string()));
    // Colocated: git tools work inside it.
    assert!(
        sh(&path, &["rev-parse", "--show-toplevel"])
            .trim()
            .ends_with("feat-login")
    );

    let generated = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "Fix the Thing"}),
        )
        .await?;
    assert_eq!(generated["bookmark"], json!("fix-the-thing"));
    // The same title again: Paseo's `-1` suffix, for the bookmark, the jj
    // workspace and the directory.
    let again = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "title": "Fix the Thing"}),
        )
        .await?;
    assert_eq!(again["bookmark"], json!("fix-the-thing-1"));
    assert_eq!(again["jj"]["name"], json!("paseo-fix-the-thing-1"));
    assert!(
        again["path"]
            .as_str()
            .is_some_and(|p| p.ends_with(&format!("{hash}/fix-the-thing-1"))),
        "{again}"
    );
    // A slug taken by a directory: only the directory and jj name move on.
    std::fs::create_dir_all(path.with_file_name("taken"))?;
    let taken = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "taken"}),
        )
        .await?;
    assert_eq!(taken["bookmark"], json!("taken"));
    assert_eq!(taken["jj"]["name"], json!("paseo-taken-1"));
    assert!(
        taken["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("/taken-1")),
        "{taken}"
    );
    let random = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    let name = random["bookmark"].as_str().unwrap_or_default();
    assert_eq!(name.split('-').count(), 2, "{random}");
    assert_eq!(slugify(name), name);

    let wid = w["id"].clone();
    let archived = e.call("workspace.archive", json!({"id": wid})).await?;
    assert_eq!(archived["archived"], json!(true));
    assert!(!path.exists(), "daemon-made directory removed");
    assert!(marker.exists(), "teardown ran past a failing command");
    assert!(!jj_workspaces(&e.repo).contains(&"paseo-feat-login".to_string()));
    assert!(
        !sh(&e.repo, &["worktree", "list"]).contains("feat-login"),
        "jj removed the git worktree"
    );

    // A workspace the user added is only flagged.
    let user_ws = e
        .repo
        .parent()
        .map(|p| p.join("user-ws"))
        .unwrap_or_default();
    jj(
        &e.repo,
        &[
            "workspace",
            "add",
            "--name",
            "mine",
            user_ws.to_str().unwrap_or_default(),
        ],
    );
    let opened = e.call("project.open", json!({"path": user_ws})).await?;
    assert_eq!(
        opened["project"]["id"],
        json!(pid),
        "joins its repo's project"
    );
    assert_eq!(opened["workspace"]["kind"], json!("added"));
    assert_eq!(opened["workspace"]["created_by_daemon"], json!(false));
    assert_eq!(opened["workspace"]["jj"]["name"], json!("mine"));
    e.call(
        "workspace.archive",
        json!({"id": opened["workspace"]["id"]}),
    )
    .await?;
    assert!(user_ws.exists());
    assert!(jj_workspaces(&e.repo).contains(&"mine".to_string()));

    e.call("workspace.archive", json!({"id": main_id})).await?;
    assert!(e.repo.join("a.txt").exists());
    let archived = e.call("workspace.list", json!({"archived": true})).await?;
    assert_eq!(archived.as_array().map(Vec::len), Some(3));
    // Reopening brings the Main workspace back.
    let r = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(r["workspace"]["archived"], json!(false));
    Ok(())
}

/// Archive forgets the jj workspace but keeps its work: the edits nobody
/// snapshotted yet are recorded first.
#[tokio::test]
async fn archive_forgets_the_workspace_and_keeps_its_changes() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "keep"}),
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("work.txt"), "unsnapshotted\n")?;
    e.call("workspace.archive", json!({"id": w["id"]})).await?;
    assert!(!dir.exists());
    let found = jj(
        &e.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            "all() ~ ::trunk() & diff_contains(\"unsnapshotted\")",
            "-T",
            "description ++ \"|\" ++ diff.summary()",
        ],
    );
    assert!(found.contains("A work.txt"), "{found}");

    // A daemon-made workspace whose directory was deleted by hand: archive
    // still makes jj forget it.
    let gone = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "gone"}),
        )
        .await?;
    std::fs::remove_dir_all(gone["path"].as_str().unwrap_or_default())?;
    e.call("workspace.archive", json!({"id": gone["id"]}))
        .await?;
    assert!(!jj_workspaces(&e.repo).contains(&"paseo-gone".to_string()));
    Ok(())
}

/// What `agent.fork {worktree: true}` asks for (docs/jj.md): a workspace on
/// the source's `@` commit, populated from the source. The fork's `@` is a
/// new change on the source's `@`, with the source's work in its files and
/// nothing of its own.
#[tokio::test]
async fn a_fork_starts_on_the_source_working_copy() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let src = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "src"}),
        )
        .await?;
    let sdir = PathBuf::from(src["path"].as_str().unwrap_or_default());
    write(&sdir.join("a.txt"), "one\nedited\n");
    write(&sdir.join("new.txt"), "new\n");
    jj(&sdir, &["util", "snapshot"]);
    let at = |dir: &Path, rev: &str| {
        jj(
            dir,
            &[
                "log",
                "--no-graph",
                "--ignore-working-copy",
                "-r",
                rev,
                "-T",
                "change_id ++ \" \" ++ commit_id",
            ],
        )
    };
    let src_at = at(&sdir, "@");
    let commit = src_at.split(' ').nth(1).unwrap_or_default().to_string();

    let fork = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "on": commit, "from_workspace": src["id"]}),
        )
        .await?;
    let fdir = PathBuf::from(fork["path"].as_str().unwrap_or_default());
    assert_eq!(at(&fdir, "@-"), src_at);
    assert_eq!(
        std::fs::read_to_string(fdir.join("a.txt"))?,
        "one\nedited\n"
    );
    assert_eq!(std::fs::read_to_string(fdir.join("new.txt"))?, "new\n");
    jj(&fdir, &["util", "snapshot"]);
    let empty = jj(&fdir, &["log", "--no-graph", "-r", "@", "-T", "empty"]);
    assert_eq!(empty, "true", "the fork's @ carries nothing of its own");
    // The source keeps its work.
    assert_eq!(at(&sdir, "@"), src_at);
    Ok(())
}

#[tokio::test]
async fn create_starts_on_a_revset_and_checks_out_sparse_paths() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    write(&e.repo.join("b.txt"), "two\n");
    write(&e.repo.join("docs/d.txt"), "d\n");
    jj(&e.repo, &["commit", "-m", "two"]);

    // Default: trunk(), which lacks the local commit.
    let w = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    assert!(dir.join("a.txt").exists() && !dir.join("b.txt").exists());

    let on = e
        .call("workspace.create", json!({"project_id": pid, "on": "@-"}))
        .await?;
    let dir = PathBuf::from(on["path"].as_str().unwrap_or_default());
    assert!(dir.join("b.txt").exists(), "{on}");
    // `@` there is a new empty change on top of `on`.
    let desc = jj(
        &dir,
        &["log", "--no-graph", "-r", "@-", "-T", "description"],
    );
    assert_eq!(desc.trim(), "two");

    let sparse = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "on": "@-", "sparse": ["docs"]}),
        )
        .await?;
    let dir = PathBuf::from(sparse["path"].as_str().unwrap_or_default());
    assert!(dir.join("docs/d.txt").exists(), "{sparse}");
    assert!(!dir.join("a.txt").exists() && !dir.join("b.txt").exists());

    for (params, code) in [
        (json!({"on": "nope("}), "bad_request"),
        (json!({"on": "all()"}), "bad_request"),
        (json!({"on": "--help"}), "bad_request"),
        (json!({"sparse": ["../x"]}), "bad_request"),
        (json!({"sparse": []}), "bad_request"),
        (json!({"bookmark": "a..b"}), "bad_request"),
    ] {
        let mut p = params.clone();
        p["project_id"] = json!(pid);
        assert_eq!(e.code("workspace.create", p).await, code, "{params}");
    }
    let list = e.call("workspace.list", json!({"project_id": pid})).await?;
    assert_eq!(
        list.as_array().map(Vec::len),
        Some(4),
        "nothing left from refusals"
    );
    Ok(())
}

#[tokio::test]
async fn unarchive_needs_the_directory_or_a_recorded_change() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    assert!(
        e.ctx
            .capabilities()
            .await
            .contains(&"workspace_recovery".into())
    );
    // The Main workspace's directory stays on archive: it comes back.
    e.call("workspace.archive", json!({"id": main_id})).await?;
    let inspection = e
        .call("workspace.recovery.inspect", json!({"id": main_id}))
        .await?;
    assert_eq!(
        inspection,
        json!({"kind": "unarchive", "workspace_name": "myrepo"})
    );
    let mut updates = e
        .ctx
        .subscribe_local(client(), "workspaces", Value::Null, None)
        .await?;
    assert_eq!(
        updates
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot[0]["archived"].as_bool()),
        Some(true)
    );
    let back = e
        .call("workspace.unarchive", json!({"id": main_id}))
        .await?;
    assert_eq!(back["archived"], json!(false));
    assert_eq!(
        next_delta(&mut updates).await?,
        json!({"op": "upsert", "item": back})
    );
    let live = e
        .call("workspace.recovery.inspect", json!({"id": main_id}))
        .await?;
    assert_eq!(live["reason"], "workspace_not_archived");
    // Unarchiving a live workspace is a no-op.
    let same = e
        .call("workspace.unarchive", json!({"id": main_id}))
        .await?;
    assert_eq!(same["archived"], json!(false));

    // An existing directory that lost its jj workspace identity is unavailable.
    e.call("workspace.archive", json!({"id": main_id})).await?;
    let jj_dir = e.repo.join(".jj");
    let moved_jj_dir = e.repo.join(".jj-moved");
    std::fs::rename(&jj_dir, &moved_jj_dir)?;
    let missing_metadata = e
        .call("workspace.recovery.inspect", json!({"id": main_id}))
        .await?;
    assert_eq!(missing_metadata["reason"], "jj_metadata_missing");
    let error = e
        .call("workspace.unarchive", json!({"id": main_id}))
        .await
        .expect_err("no jj workspace");
    assert_eq!(error.code, paseo_protocol::code::CONFLICT);
    assert_eq!(missing_metadata["message"], error.message);
    std::fs::rename(moved_jj_dir, jj_dir)?;

    // A directory the daemon did not make is never recreated: once it is gone, unarchive points
    // at its changes.
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "feat/undo"}),
        )
        .await?;
    let wid = w["id"].clone();
    e.call("workspace.archive", json!({"id": wid})).await?;
    let id = wid.as_str().unwrap_or_default().to_string();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE workspaces SET created_by_daemon=0 WHERE id=?1",
                [&id],
            )?;
            Ok(())
        })
        .await?;
    let err = e
        .call("workspace.unarchive", json!({"id": wid}))
        .await
        .err()
        .map(|e| (e.code, e.message));
    let (code, message) = err.unwrap_or_default();
    assert_eq!(code, paseo_protocol::code::CONFLICT, "{message}");
    assert!(message.contains("changes stay"), "{message}");
    let removed = e
        .call("workspace.recovery.inspect", json!({"id": wid}))
        .await?;
    assert_eq!(
        removed,
        json!({"kind": "unavailable", "reason": "directory_missing", "message": message})
    );
    assert!(!Path::new(w["path"].as_str().unwrap_or_default()).exists());
    let still = e.call("workspace.list", json!({"archived": true})).await?;
    assert!(
        still
            .as_array()
            .is_some_and(|a| a.iter().any(|w| w["id"] == wid)),
        "{still}"
    );
    let unknown = e
        .call("workspace.recovery.inspect", json!({"id": "wks_nope"}))
        .await?;
    assert_eq!(unknown["reason"], "workspace_not_found");
    assert_eq!(
        e.code("workspace.unarchive", json!({"id": "wks_nope"}))
            .await,
        paseo_protocol::code::NOT_FOUND
    );
    Ok(())
}

/// Make an archive look like one from before archives recorded anything: no time, no change to
/// recreate on, no agents.
async fn make_old_style_archive(e: &Env, id: &Value) -> anyhow::Result<()> {
    let id = id.as_str().unwrap_or_default().to_string();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE workspaces SET archived_at=NULL, archived_change=NULL, archived_agents=NULL
                 WHERE id=?1",
                [&id],
            )?;
            Ok(())
        })
        .await
}

/// Agents as `agent.list`, `agent.archive_workspace` and `agent.unarchive` see them.
type FakeAgents = Arc<std::sync::Mutex<Vec<Value>>>;

fn fake_agent(
    id: &str,
    workspace_id: &Value,
    title: &str,
    created_at: i64,
    last: Option<i64>,
) -> Value {
    json!({
        "id": id, "workspace_id": workspace_id, "title": title, "provider": "claude",
        "status": "idle", "archived": false, "created_at": created_at,
        "last_user_message_at": last, "updated_at": created_at,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn add_agent(agents: &FakeAgents, agent: Value) {
    paseo_core::lock(agents).push(agent);
}

fn agent_archived(agents: &FakeAgents, id: &str) -> Option<bool> {
    paseo_core::lock(agents)
        .iter()
        .find(|a| a["id"] == id)
        .and_then(|a| a["archived"].as_bool())
}

/// An env whose agent methods are test doubles over `agents`.
async fn env_with_agents(agents: FakeAgents) -> anyhow::Result<Env> {
    env_with_activity(agents, Default::default()).await
}

async fn env_with_activity(
    agents: FakeAgents,
    terminals: Arc<std::sync::Mutex<Vec<Value>>>,
) -> anyhow::Result<Env> {
    Setup {
        name: "myrepo",
        files: &[("a.txt", "one\n"), (".gitignore", "ignored/\n")],
        origin: true,
        ..Setup::default()
    }
    .build_with(move |reg| {
        reg.method(
            "terminal.list",
            MethodOpts::internal("test double"),
            move |_req, _: Value| {
                let list = paseo_core::lock(&terminals).clone();
                async move { ApiResult::Ok(json!(list)) }
            },
        );
        let a = agents.clone();
        reg.method(
            "agent.get",
            MethodOpts::internal("test double"),
            move |_req, p: Value| {
                let agent = paseo_core::lock(&a)
                    .iter()
                    .find(|x| x["id"] == p["id"])
                    .cloned();
                async move { agent.ok_or_else(|| ApiError::conflict("unknown agent")) }
            },
        );
        let a = agents.clone();
        reg.method(
            "agent.list",
            MethodOpts::internal("test double"),
            move |_req, p: Value| {
                let a = a.clone();
                async move {
                    let list: Vec<Value> = paseo_core::lock(&a)
                        .iter()
                        .filter(|x| {
                            p["workspace_id"].is_null() || x["workspace_id"] == p["workspace_id"]
                        })
                        .filter(|x| p["include_background"] == true || x["background"] != true)
                        .filter(|x| p["archived"].is_null() || x["archived"] == p["archived"])
                        .cloned()
                        .collect();
                    ApiResult::Ok(json!(list))
                }
            },
        );
        let a = agents.clone();
        reg.method(
            "agent.archive_workspace",
            MethodOpts::internal("test double"),
            move |_req, p: Value| {
                let a = a.clone();
                async move {
                    let mut n = 0;
                    for x in paseo_core::lock(&a).iter_mut() {
                        if x["workspace_id"] == p["workspace_id"] && x["archived"] == false {
                            x["archived"] = json!(true);
                            x["updated_at"] = json!(now_ms());
                            n += 1;
                        }
                    }
                    ApiResult::Ok(json!({"archived": n}))
                }
            },
        );
        let a = agents;
        reg.method(
            "agent.unarchive",
            MethodOpts::internal("test double"),
            move |_req, p: Value| {
                let a = a.clone();
                async move {
                    let mut all = paseo_core::lock(&a);
                    let x = all
                        .iter_mut()
                        .find(|x| x["id"] == p["id"])
                        .ok_or_else(|| ApiError::not_found("no such agent"))?;
                    x["archived"] = json!(false);
                    ApiResult::Ok(x.clone())
                }
            },
        );
    })
    .await
}

#[tokio::test]
async fn archive_list_shows_background_agents_only_in_background_workspaces() -> anyhow::Result<()>
{
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (pid, _) = e.open().await?;
    for (name, background) in [("task", true), ("regular", false)] {
        let w = e
            .call(
                "workspace.create",
                json!({
                    "project_id": pid, "bookmark": name, "background": background
                }),
            )
            .await?;
        let mut agent = fake_agent(name, &w["id"], "Invoices", 1, None);
        agent["background"] = json!(true);
        add_agent(&agents, agent);
        e.call("workspace.archive", json!({"id": w["id"]})).await?;
    }
    let list = e
        .call(
            "workspace.archive.list",
            json!({
                "limit": 5, "query": "invoices", "include_background": true
            }),
        )
        .await?;
    assert_eq!(
        list["workspaces"].as_array().map(Vec::len),
        Some(1),
        "{list}"
    );
    assert_eq!(list["workspaces"][0]["agents"][0]["id"], "task");
    Ok(())
}

/// `workspace.archive.list`: latest archive first, cut at `limit`, filtered by workspace and
/// query, each row with the agent used last plus the agents whose title matched.
#[tokio::test]
async fn archive_list_orders_limits_and_matches() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    assert!(
        e.ctx
            .capabilities()
            .await
            .contains(&"workspace_archive_list".into())
    );
    assert!(e.ctx.capabilities().await.contains(&"archive_heads".into()));
    let (pid, _) = e.open().await?;
    let mut ids = Vec::new();
    for (title, bookmark) in [
        ("Alpha login", "alpha"),
        ("Beta", "beta"),
        ("Gamma", "gamma"),
    ] {
        let w = e
            .call(
                "workspace.create",
                json!({"project_id": pid, "title": title, "bookmark": bookmark}),
            )
            .await?;
        ids.push(w["id"].clone());
    }
    let (alpha, beta, gamma) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    add_agent(
        &agents,
        fake_agent("agt_a1", &alpha, "Fix the parser", 1, Some(50)),
    );
    add_agent(
        &agents,
        fake_agent("agt_a2", &alpha, "Write docs", 100, None),
    );
    add_agent(&agents, fake_agent("agt_a3", &alpha, "", 10, None));
    add_agent(
        &agents,
        fake_agent("agt_b1", &beta, "Refactor billing", 5, None),
    );
    add_agent(
        &agents,
        fake_agent("agt_g1", &gamma, "Reparse config", 30, None),
    );
    add_agent(
        &agents,
        fake_agent("agt_g2", &gamma, "Parse logs", 20, None),
    );
    add_agent(&agents, fake_agent("agt_g3", &gamma, "Notes", 40, None));
    for id in &ids {
        e.call("workspace.archive", json!({"id": id})).await?;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(agent_archived(&agents, "agt_a1"), Some(true));
    let got = e.call("workspace.get", json!({"id": alpha})).await?;
    assert!(got["archived_at"].is_i64(), "{got}");

    let list = |params: Value| {
        let e = &e;
        async move { e.call("workspace.archive.list", params).await }
    };
    let ids_of = |v: &Value| -> Vec<Value> {
        v["workspaces"]
            .as_array()
            .map(|a| a.iter().map(|w| w["workspace_id"].clone()).collect())
            .unwrap_or_default()
    };
    let all = list(json!({"limit": 10})).await?;
    assert_eq!(
        ids_of(&all),
        vec![gamma.clone(), beta.clone(), alpha.clone()],
        "{all}"
    );
    assert_eq!(all["has_more"], json!(false));
    let row = &all["workspaces"][2];
    assert_eq!(row["project_id"], json!(pid));
    assert_eq!(row["project_name"], json!("myrepo"));
    assert_eq!(row["name"], json!("Alpha login"));
    assert_eq!(row["bookmark"], json!("alpha"));
    assert_eq!(row["archived_at"], got["archived_at"]);
    // The agent used last only: its creation is later than agt_a1's last prompt.
    assert_eq!(
        row["agents"],
        json!([{"id": "agt_a2", "title": "Write docs", "provider": "claude"}])
    );
    assert_eq!(all["workspaces"][0]["agents"][0]["id"], json!("agt_g3"));

    let cut = list(json!({"limit": 2})).await?;
    assert_eq!(ids_of(&cut), vec![gamma.clone(), beta.clone()]);
    assert_eq!(cut["has_more"], json!(true));
    let rest = list(json!({"limit": 2, "before": cut["workspaces"][1]})).await?;
    assert_eq!(ids_of(&rest), vec![alpha.clone()]);
    assert_eq!(rest["has_more"], json!(false));
    let one = list(json!({"limit": 5, "workspace_id": alpha})).await?;
    assert_eq!(ids_of(&one), vec![alpha.clone()]);

    // A query matching only an agent title brings that agent along with the latest.
    let parser = list(json!({"limit": 5, "query": "PARSER fix"})).await?;
    assert_eq!(ids_of(&parser), vec![alpha.clone()]);
    let agent_ids: Vec<Value> = parser["workspaces"][0]["agents"]
        .as_array()
        .map(|a| a.iter().map(|x| x["id"].clone()).collect())
        .unwrap_or_default();
    assert_eq!(agent_ids, vec![json!("agt_a2"), json!("agt_a1")]);
    // Words may come from the workspace and one agent together.
    let mixed = list(json!({"limit": 5, "query": "beta billing"})).await?;
    assert_eq!(ids_of(&mixed), vec![beta.clone()]);
    assert_eq!(
        mixed["workspaces"][0]["agents"],
        json!([{"id": "agt_b1", "title": "Refactor billing", "provider": "claude"}])
    );
    // Typos are forgiven as the app's matcher forgives them.
    let typo = list(json!({"limit": 5, "query": "billnig"})).await?;
    assert_eq!(ids_of(&typo), vec![beta.clone()]);
    // Matched agents come closest first, after the latest; a word match beats an inside-word one.
    let parse = list(json!({"limit": 5, "query": "parse"})).await?;
    assert_eq!(ids_of(&parse), vec![gamma.clone(), alpha.clone()]);
    let gamma_agents: Vec<Value> = parse["workspaces"][0]["agents"]
        .as_array()
        .map(|a| a.iter().map(|x| x["id"].clone()).collect())
        .unwrap_or_default();
    assert_eq!(
        gamma_agents,
        vec![json!("agt_g3"), json!("agt_g2"), json!("agt_g1")]
    );
    let by_name = list(json!({"limit": 5, "query": "alpha"})).await?;
    assert_eq!(ids_of(&by_name), vec![alpha.clone()]);
    let by_project = list(json!({"limit": 2, "query": "myrepo"})).await?;
    assert_eq!(ids_of(&by_project), vec![gamma.clone(), beta.clone()]);
    assert_eq!(by_project["has_more"], json!(true));
    let none = list(json!({"limit": 5, "query": "nothing like it"})).await?;
    assert_eq!(none, json!({"workspaces": [], "has_more": false}));

    // An archive from before archive times were recorded comes last.
    let legacy = beta.as_str().unwrap_or_default().to_string();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE workspaces SET archived_at=NULL WHERE id=?1",
                [&legacy],
            )?;
            Ok(())
        })
        .await?;
    let all = list(json!({"limit": 10})).await?;
    assert_eq!(
        ids_of(&all),
        vec![gamma.clone(), alpha.clone(), beta.clone()],
        "{all}"
    );

    // A tied timestamp resumes by id even after the boundary workspace disappears.
    e.ctx
        .db
        .call(|c| {
            c.execute("UPDATE workspaces SET archived_at=42 WHERE archived=1", [])?;
            Ok(())
        })
        .await?;
    ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    let first = list(json!({"limit": 1})).await?;
    assert_eq!(ids_of(&first), vec![ids[0].clone()]);
    e.call("workspace.unarchive", json!({"id": ids[0]})).await?;
    let tied =
        list(json!({"limit": 1, "before": first["workspaces"][0], "query": "myrepo"})).await?;
    assert_eq!(ids_of(&tied), vec![ids[1].clone()]);
    assert_eq!(tied["has_more"], json!(true));

    for bad in [0, 201] {
        assert_eq!(
            e.code("workspace.archive.list", json!({"limit": bad}))
                .await,
            paseo_protocol::code::BAD_REQUEST
        );
    }
    Ok(())
}

/// Archive records the change a daemon-made workspace's work is on; unarchive recreates the
/// workspace there, with its files, and brings back the agents the archive took down.
#[tokio::test]
async fn unarchive_recreates_a_daemon_made_workspace_and_its_agents() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "feat/back"}),
        )
        .await?;
    let wid = w["id"].clone();
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("work.txt"), "kept\n")?;
    std::fs::write(dir.join("a.txt"), "two\n")?;
    add_agent(&agents, fake_agent("agt_live", &wid, "Live", 1, None));
    let mut done = fake_agent("agt_done", &wid, "Done before", 1, None);
    done["archived"] = json!(true);
    add_agent(&agents, done);

    let archived = e.call("workspace.archive", json!({"id": wid})).await?;
    assert!(archived["archived_at"].is_i64(), "{archived}");
    assert!(!dir.exists());
    assert_eq!(agent_archived(&agents, "agt_live"), Some(true));
    assert_eq!(
        e.call("workspace.recovery.inspect", json!({"id": wid}))
            .await?,
        json!({"kind": "unarchive", "workspace_name": "feat/back"})
    );

    let back = e.call("workspace.unarchive", json!({"id": wid})).await?;
    assert_eq!(back["archived"], json!(false));
    assert!(back.get("archived_at").is_none(), "{back}");
    assert_eq!(std::fs::read_to_string(dir.join("work.txt"))?, "kept\n");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "two\n");
    assert!(jj_workspaces(&e.repo).contains(&"paseo-feat-back".to_string()));
    assert_eq!(agent_archived(&agents, "agt_live"), Some(false));
    assert_eq!(
        agent_archived(&agents, "agt_done"),
        Some(true),
        "not taken down by the archive"
    );

    // The recreated `@` is empty: archive again records its parent, which keeps the work.
    e.call("workspace.archive", json!({"id": wid})).await?;
    assert!(!dir.exists());
    // Something else at the path now: refused until it moves away.
    std::fs::write(&dir, "not a workspace\n")?;
    let err = e
        .call("workspace.unarchive", json!({"id": wid}))
        .await
        .err()
        .map(|e| (e.code, e.message))
        .unwrap_or_default();
    assert_eq!(err.0, paseo_protocol::code::CONFLICT, "{}", err.1);
    assert!(err.1.contains("taken"), "{}", err.1);
    std::fs::remove_file(&dir)?;
    e.call("workspace.unarchive", json!({"id": wid})).await?;
    assert_eq!(std::fs::read_to_string(dir.join("work.txt"))?, "kept\n");
    Ok(())
}

/// An archive made before archives recorded a change or agents (the row has none of
/// `archived_at`, `archived_change`, `archived_agents`): unarchive finds the workspace's last `@`
/// in the op log, recreates it there, and brings back the agents archived together with it.
#[tokio::test]
async fn unarchive_restores_an_old_style_archive_from_the_op_log() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (pid, _) = e.open().await?;

    // Work in `@`: the op log's last `@` carries it.
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "old/work"}),
        )
        .await?;
    let wid = w["id"].clone();
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("work.txt"), "kept\n")?;
    add_agent(&agents, fake_agent("agt_live", &wid, "Live", 1, None));
    // Archived on its own long before the workspace: it stays archived.
    let mut alone = fake_agent("agt_alone", &wid, "Archived alone", 1, None);
    alone["archived"] = json!(true);
    add_agent(&agents, alone);
    e.call("workspace.archive", json!({"id": wid})).await?;
    assert!(!dir.exists());
    make_old_style_archive(&e, &wid).await?;
    let old = e.call("workspace.get", json!({"id": wid})).await?;
    assert!(old.get("archived_at").is_none(), "{old}");
    assert_eq!(
        e.call("workspace.recovery.inspect", json!({"id": wid}))
            .await?,
        json!({"kind": "unarchive", "workspace_name": "old/work"})
    );
    let back = e.call("workspace.unarchive", json!({"id": wid})).await?;
    assert_eq!(back["archived"], json!(false));
    assert_eq!(std::fs::read_to_string(dir.join("work.txt"))?, "kept\n");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "one\n");
    assert!(jj_workspaces(&e.repo).contains(&"paseo-old-work".to_string()));
    assert_eq!(agent_archived(&agents, "agt_live"), Some(false));
    assert_eq!(agent_archived(&agents, "agt_alone"), Some(true));

    // An empty `@` (as for a workspace nobody edited): jj abandoned it on forget, so the
    // workspace comes back on its parent.
    let empty = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "old/empty"}),
        )
        .await?;
    let eid = empty["id"].clone();
    let edir = PathBuf::from(empty["path"].as_str().unwrap_or_default());
    e.call("workspace.archive", json!({"id": eid})).await?;
    make_old_style_archive(&e, &eid).await?;
    e.call("workspace.unarchive", json!({"id": eid})).await?;
    assert_eq!(std::fs::read_to_string(edir.join("a.txt"))?, "one\n");
    assert!(!edir.join("work.txt").exists());
    Ok(())
}

/// The reconciliation pass archives a workspace whose checkout is gone: its directory was
/// deleted, or jj forgot it (`jj workspace forget`, or a `jj op restore` to before it
/// existed). A forgotten workspace keeps its directory, which may hold the only copy of
/// unsnapshotted edits, until it is archived a second time. A workspace with an agent in a turn waits for
/// a later pass.
#[tokio::test]
async fn reconcile_archives_workspaces_whose_checkout_is_gone() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (pid, main_id) = e.open().await?;
    let mut ids = std::collections::HashMap::new();
    for name in ["deleted", "forgotten", "busy", "healthy"] {
        let w = e
            .call(
                "workspace.create",
                json!({"project_id": pid, "bookmark": name}),
            )
            .await?;
        ids.insert(name, w);
    }
    let path = |name: &str| PathBuf::from(ids[name]["path"].as_str().unwrap_or_default());
    std::fs::remove_dir_all(path("deleted"))?;
    std::fs::write(path("forgotten").join("work.txt"), "unsnapshotted\n")?;
    jj(
        &e.repo,
        &["workspace", "forget", "paseo-forgotten", "paseo-busy"],
    );
    add_agent(
        &agents,
        fake_agent("agt_idle", &ids["forgotten"]["id"], "Idle", 1, None),
    );
    let mut running = fake_agent("agt_running", &ids["busy"]["id"], "Running", 1, None);
    running["status"] = json!("running");
    add_agent(&agents, running);

    crate::reconcile::pass(&e.ctx).await?;

    let archived = async |name: &str| {
        let id = ids[name]["id"].as_str().unwrap_or_default();
        store::workspace(&e.ctx, id).await.map(|w| w.archived)
    };
    assert!(archived("deleted").await?);
    assert!(
        !jj_workspaces(&e.repo).contains(&"paseo-deleted".to_string()),
        "jj forgets a workspace whose directory is gone"
    );
    assert!(archived("forgotten").await?);
    assert_eq!(
        std::fs::read_to_string(path("forgotten").join("work.txt"))?,
        "unsnapshotted\n"
    );
    assert_eq!(agent_archived(&agents, "agt_idle"), Some(true));
    assert!(!archived("busy").await?, "waits for the turn to end");
    assert!(!archived("healthy").await?);
    assert!(!store::workspace(&e.ctx, &main_id).await?.archived);

    // jj does not know it, so it can't come back in place.
    let inspection = e
        .call(
            "workspace.recovery.inspect",
            json!({"id": ids["forgotten"]["id"]}),
        )
        .await?;
    assert_eq!(
        inspection["reason"], "jj_workspace_forgotten",
        "{inspection}"
    );
    // The deleted one comes back on its recorded change.
    let back = e
        .call("workspace.unarchive", json!({"id": ids["deleted"]["id"]}))
        .await?;
    assert_eq!(back["archived"], json!(false));
    assert!(path("deleted").join("a.txt").exists());

    // An archive by hand before a pass got to it keeps the directory too.
    std::fs::write(path("busy").join("work.txt"), "unsnapshotted\n")?;
    e.call("workspace.archive", json!({"id": ids["busy"]["id"]}))
        .await?;
    assert!(archived("busy").await?);
    assert!(path("busy").join("work.txt").exists());
    // Archiving the archived row again is the cleanup.
    for name in ["forgotten", "busy"] {
        e.call("workspace.archive", json!({"id": ids[name]["id"]}))
            .await?;
        assert!(!path(name).exists(), "{name}");
    }
    Ok(())
}

/// A missing project root is an unmounted or offline location, not a deletion: its
/// workspaces stay.
#[tokio::test]
async fn reconcile_leaves_workspaces_of_an_unreachable_project() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "away"}),
        )
        .await?;
    std::fs::remove_dir_all(w["path"].as_str().unwrap_or_default())?;
    let away = e.repo.with_file_name("myrepo-unmounted");
    std::fs::rename(&e.repo, &away)?;
    let pass = crate::reconcile::pass(&e.ctx).await;
    std::fs::rename(&away, &e.repo)?;
    pass?;
    let id = w["id"].as_str().unwrap_or_default();
    assert!(!store::workspace(&e.ctx, id).await?.archived);
    Ok(())
}

/// A workspace remembers who created it: the agent, or the device of the client's connection.
#[tokio::test]
async fn origin_names_who_created_the_workspace() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    let by_agent = e
        .call_as(
            common::agent(&e, "agt_1", &main_id),
            "workspace.create",
            json!({"project_id": pid, "bookmark": "by-agent"}),
        )
        .await?;
    let agent_origin = json!({"kind": "agent", "source_id": format!("{}/agt_1", e.ctx.host_id)});
    assert_eq!(by_agent["origin"], agent_origin);
    let stored = e
        .call("workspace.get", json!({"id": by_agent["id"]}))
        .await?;
    assert_eq!(stored["origin"], agent_origin);

    let device = MessageOrigin {
        kind: "device".into(),
        client_id: Some("cid_1".into()),
        ..Default::default()
    };
    let by_device = paseo_core::origin::scope(
        Some(device),
        e.call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "by-device"}),
        ),
    )
    .await?;
    let device_origin = json!({"kind": "device", "client_id": "cid_1"});
    assert_eq!(by_device["origin"], device_origin);
    let stored = e
        .call("workspace.get", json!({"id": by_device["id"]}))
        .await?;
    assert_eq!(stored["origin"], device_origin);

    let unknown = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "by-nobody"}),
        )
        .await?;
    assert!(unknown.get("origin").is_none(), "{unknown}");

    // A workspace an agent created before origins were recorded: `created_by` names it.
    let id = by_agent["id"].as_str().unwrap_or_default().to_string();
    e.ctx
        .db
        .call(move |c| {
            c.execute("UPDATE workspaces SET origin=NULL WHERE id=?1", [&id])?;
            Ok(())
        })
        .await?;
    let old = e
        .call("workspace.get", json!({"id": by_agent["id"]}))
        .await?;
    assert_eq!(old["origin"], agent_origin);
    Ok(())
}

#[tokio::test]
async fn forks_share_a_root_commit_across_remotes() -> anyhow::Result<()> {
    let e = env().await?;
    sh(
        &e.repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/upstream/repo",
        ],
    );
    let first = sh(&e.repo, &["rev-list", "--max-parents=0", "HEAD"]);
    let first = first.trim();
    // A later commit and a merged-in unrelated history leave the root alone.
    write(&e.repo.join("b.txt"), "two\n");
    jj(&e.repo, &["commit", "-m", "two"]);
    let two = jj(
        &e.repo,
        &["log", "--no-graph", "-r", "@-", "-T", "change_id"],
    );
    jj(&e.repo, &["new", "root()", "-m", "other"]);
    write(&e.repo.join("c.txt"), "other\n");
    let other = jj(
        &e.repo,
        &["log", "--no-graph", "-r", "@", "-T", "change_id"],
    );
    jj(&e.repo, &["new", two.trim(), other.trim(), "-m", "merge"]);
    let opened = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(opened["project"]["root_commit"], json!(first));

    // A clone whose origin is a fork: another key, the same root.
    let parent = e.repo.parent().expect("repo has a parent");
    jj(
        parent,
        &[
            "git",
            "clone",
            "--colocate",
            &e.repo.to_string_lossy(),
            "fork",
        ],
    );
    let fork = parent.join("fork");
    jj(
        &fork,
        &[
            "git",
            "remote",
            "set-url",
            "origin",
            "git@github.com:someone/repo.git",
        ],
    );
    let forked = e.call("project.open", json!({"path": fork})).await?;
    assert_eq!(
        forked["project"]["key"],
        json!("remote:github.com/someone/repo")
    );
    assert_eq!(
        opened["project"]["key"],
        json!("remote:github.com/upstream/repo")
    );
    assert_eq!(forked["project"]["root_commit"], json!(first));
    let listed = e.call("project.list", json!({})).await?;
    let roots: Vec<&Value> = listed
        .as_array()
        .map(|ps| ps.iter().map(|p| &p["root_commit"]).collect())
        .unwrap_or_default();
    assert_eq!(roots, [&json!(first), &json!(first)], "{listed}");

    // A plain directory has none.
    let dir = parent.join("plain");
    std::fs::create_dir(&dir)?;
    let plain = e.call("project.open", json!({"path": dir})).await?;
    assert_eq!(plain["project"].get("root_commit"), None);
    Ok(())
}

#[tokio::test]
async fn projects_are_found_by_remote() -> anyhow::Result<()> {
    let e = env().await?;
    sh(
        &e.repo,
        &[
            "remote",
            "set-url",
            "origin",
            "git@GitHub.com:Owner/Repo.git",
        ],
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
async fn project_remove_archives_its_workspaces() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "doomed"}),
        )
        .await?;
    let path = PathBuf::from(w["path"].as_str().unwrap_or_default());
    assert!(path.exists());
    e.call("project.remove", json!({"id": pid})).await?;
    assert!(!path.exists(), "daemon-made directory removed");
    assert!(e.repo.join("a.txt").exists(), "project folder untouched");
    assert_eq!(jj_workspaces(&e.repo), vec!["default".to_string()]);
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
async fn agent_workspace_cleanup() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let terminals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let e = env_with_activity(agents.clone(), terminals.clone()).await?;
    let (project, main) = e.open().await?;
    let caller = |id: &str| Caller::Agent {
        name: id.into(),
        agent_id: id.into(),
        workspace_id: main.clone(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let device = e
        .call(
            "workspace.create",
            json!({"project_id":project,"bookmark":"device"}),
        )
        .await?;
    let denied = e
        .ctx
        .call_local(
            caller("creator"),
            "workspace.archive",
            json!({"id":device["id"]}),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(denied.code, "forbidden");
    assert!(denied.message.contains("workspace_create"));
    assert!(Path::new(device["path"].as_str().unwrap()).exists());
    let w = e
        .ctx
        .call_local(
            caller("creator"),
            "workspace.create",
            json!({"project_id":project,"bookmark":"cleanup"}),
            None,
            None,
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    use paseo_jj::agents::{is_shared, read_agents, write_agents};
    write_agents(&e.repo, &["creator".into(), "other".into()])?;
    assert_eq!(read_agents(&dir), ["creator"]);
    assert!(read_agents(Path::new(device["path"].as_str().unwrap())).is_empty());
    write_agents(&dir, &["child".into()])?;
    assert!(is_shared(&dir));
    write_agents(&e.repo, &["other".into()])?;
    assert_eq!(read_agents(&dir), ["child"]);
    write_agents(&dir, &[])?;
    write_agents(&e.repo, &[])?;
    let archive = |who: &str| {
        e.ctx.call_local(
            caller(who),
            "workspace.archive",
            json!({"id":w["id"]}),
            None,
            None,
        )
    };
    assert_eq!(
        archive("other").await.err().map(|e| e.code).as_deref(),
        Some("forbidden")
    );
    let refused = |result: ApiResult<Value>, reason: &str| {
        assert!(
            matches!(&result, Err(e) if e.message.contains(reason)),
            "{result:?}"
        );
    };
    paseo_core::lock(&terminals).push(json!({"id":"term", "workspace_id":w["id"], "title":"shell", "cols":80, "rows":24, "running":true, "created_at":now_ms()}));
    refused(archive("creator").await, "running terminals");
    paseo_core::lock(&terminals).clear();
    add_agent(
        &agents,
        fake_agent("child", &w["id"], "child", now_ms(), None),
    );
    refused(archive("creator").await, "unarchived");
    assert_eq!(agent_archived(&agents, "child"), Some(false));
    paseo_core::lock(&agents).clear();
    std::fs::create_dir_all(dir.join("ignored/nested/.git"))?;
    refused(archive("creator").await, "nested checkout");
    std::fs::remove_dir_all(dir.join("ignored/nested"))?;
    std::fs::write(dir.join("a.txt"), "unpublished")?;
    refused(archive("creator").await, "unpublished");
    jj(&dir, &["new"]);
    refused(archive("creator").await, "unpublished");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "unpublished");
    assert_eq!(
        e.call("workspace.get", json!({"id":w["id"]})).await?["archived"],
        false
    );
    jj(&dir, &["new", "trunk()"]);
    // Recorded edits plus a rewrite from another workspace leave the checkout
    // stale, and every jj command in it fails. The agent cannot run
    // `jj workspace update-stale`, so archiving updates it: the change was
    // abandoned elsewhere, nothing is pending, and the workspace archives.
    std::fs::write(dir.join("scratch.txt"), "left behind")?;
    jj(&dir, &["status"]);
    let name = w["jj"]["name"].as_str().unwrap_or_default().to_owned();
    jj(&e.repo, &["abandon", &format!("{name}@")]);
    assert_eq!(archive("creator").await?["archived"], true);
    assert!(!dir.exists());
    assert_eq!(archive("creator").await?["archived"], true);
    Ok(())
}

async fn is_archived(e: &Env, ws: &Value) -> anyhow::Result<bool> {
    Ok(e.call("workspace.get", json!({"id": ws["id"]})).await?["archived"] == true)
}

/// An agent-created workspace is archived once its agents are closed or
/// archived and nothing in it is unlanded; every other case stays visible.
#[tokio::test]
async fn auto_archive_takes_only_finished_agent_workspaces() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let terminals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let e = env_with_activity(agents.clone(), terminals.clone()).await?;
    let (project, main) = e.open().await?;
    let caller = |id: &str| Caller::Agent {
        name: id.into(),
        agent_id: id.into(),
        workspace_id: main.clone(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let create = |who: &str, bookmark: &str| {
        e.ctx.call_local(
            caller(who),
            "workspace.create",
            json!({"project_id":project,"bookmark":bookmark}),
            None,
            None,
        )
    };
    let device = e
        .call(
            "workspace.create",
            json!({"project_id":project,"bookmark":"device"}),
        )
        .await?;
    let finished = create("done", "finished").await?;
    assert_eq!(finished["origin"]["kind"], "agent");
    let terminal = create("term", "terminal").await?;
    let unlanded = create("unlanded", "unlanded").await?;
    let idle = create("idle", "idle").await?;
    // Created with no agent yet, like a workspace an agent is about to use.
    let fresh = create("fresh", "fresh").await?;
    let in_ws = |id: &str, ws: &Value, status: &str| {
        let mut a = fake_agent(id, &ws["id"], id, now_ms(), None);
        a["status"] = json!(status);
        add_agent(&agents, a);
    };
    in_ws("done", &finished, "closed");
    in_ws("term", &terminal, "closed");
    in_ws("unlanded", &unlanded, "closed");
    in_ws("idle", &idle, "idle");
    let dir = PathBuf::from(unlanded["path"].as_str().unwrap_or_default());

    // Not an agent's workspace.
    auto_archive::archive_if_finished(&e.ctx, device["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &device).await?);
    // An agent that is still idle keeps its workspace.
    auto_archive::archive_if_finished(&e.ctx, idle["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &idle).await?);
    // A running terminal keeps it too.
    paseo_core::lock(&terminals).push(json!({"id":"term", "workspace_id":terminal["id"], "title":"shell", "cols":80, "rows":24, "running":true, "created_at":now_ms()}));
    auto_archive::archive_if_finished(&e.ctx, terminal["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &terminal).await?);
    paseo_core::lock(&terminals).clear();
    // Work that is in neither trunk nor a pushed bookmark keeps it.
    std::fs::write(dir.join("a.txt"), "unpublished")?;
    auto_archive::archive_if_finished(&e.ctx, unlanded["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &unlanded).await?);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt"))?, "unpublished");

    // A workspace with no agent yet stays.
    auto_archive::archive_if_finished(&e.ctx, fresh["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &fresh).await?);
    // A finished workspace stays while its agents are inside the quiet period.
    auto_archive::archive_if_finished(&e.ctx, finished["id"].as_str().unwrap_or_default()).await?;
    assert!(!is_archived(&e, &finished).await?);

    // Once the quiet period has passed, the sweep takes the finished ones and no others.
    age_agents(&agents, &["done", "term", "unlanded", "idle"]);
    auto_archive::pass(&e.ctx).await?;
    assert!(is_archived(&e, &finished).await?);
    assert!(!Path::new(finished["path"].as_str().unwrap_or_default()).exists());
    assert_eq!(agent_archived(&agents, "done"), Some(true));
    assert!(is_archived(&e, &terminal).await?);
    assert!(!is_archived(&e, &idle).await?);
    assert!(!is_archived(&e, &unlanded).await?);
    assert!(!is_archived(&e, &device).await?);
    assert!(!is_archived(&e, &fresh).await?);
    Ok(())
}

/// Moves the agents' last change past the auto-archive quiet period (30 minutes).
fn age_agents(agents: &FakeAgents, ids: &[&str]) {
    let old = now_ms() - 31 * 60_000;
    for a in paseo_core::lock(agents).iter_mut() {
        if ids.contains(&a["id"].as_str().unwrap_or_default()) {
            a["created_at"] = json!(old);
            a["updated_at"] = json!(old);
        }
    }
}

#[tokio::test]
async fn auto_archive_is_off_when_the_config_says_so() -> anyhow::Result<()> {
    let e = env_with("[workspaces]\nauto_archive_finished = false\n").await?;
    let (project, main) = e.open().await?;
    let finished = e
        .ctx
        .call_local(
            Caller::Agent {
                name: "done".into(),
                agent_id: "done".into(),
                workspace_id: main.clone(),
                host: e.ctx.host_id.clone(),
                account_id: None,
                grants: None,
            },
            "workspace.create",
            json!({"project_id":project,"bookmark":"finished"}),
            None,
            None,
        )
        .await?;
    auto_archive::pass(&e.ctx).await?;
    assert!(!is_archived(&e, &finished).await?);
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
        account_id: None,
        grants: None,
    };
    let w = e
        .ctx
        .call_local(
            agent.clone(),
            "workspace.create",
            json!({"project_id": pid, "bookmark": "x"}),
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
        account_id: None,
        grants: None,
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
async fn file_read_revision_hit_omits_bytes() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    std::fs::write(e.repo.join("shot.png"), b"\x89PNG")?;
    let first = e
        .call(
            "file.read",
            json!({"workspace_id": wid, "path": "shot.png"}),
        )
        .await?;
    let revision = first["revision"]
        .as_str()
        .filter(|r| !r.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing revision"))?;
    let hit = e
        .call(
            "file.read",
            json!({"cwd": e.repo, "path": "shot.png", "if_revision": revision}),
        )
        .await?;
    assert_eq!(
        hit,
        json!({"not_modified": true, "revision": revision, "mtime": first["mtime"], "size": 4, "binary": true})
    );
    Ok(())
}

#[tokio::test]
async fn file_read_revision_miss_and_missing() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    let request = json!({"workspace_id": wid, "path": "shot.png", "if_revision": "stale"});
    assert_eq!(
        e.call("file.read", request.clone()).await.unwrap_err().code,
        "not_found"
    );
    std::fs::write(e.repo.join("shot.png"), b"\x89PNG")?;
    let fresh = e.call("file.read", request).await?;
    assert_eq!(fresh["base64"], "iVBORw==");
    assert!(fresh["revision"].is_string());
    std::fs::write(e.repo.join("shot.png"), "changed")?;
    let changed = e
        .call(
            "file.read",
            json!({"workspace_id": wid, "path": "shot.png", "if_revision": fresh["revision"]}),
        )
        .await?;
    assert_eq!(changed["text"], "changed");
    assert_ne!(changed["revision"], fresh["revision"]);
    Ok(())
}

#[tokio::test]
async fn file_read_revision_revalidates_chunked_download() -> anyhow::Result<()> {
    let e = env().await?;
    let (_, wid) = e.open().await?;
    std::fs::File::create(e.repo.join("large.png"))?.set_len(files::READ_CAP + 1)?;
    let chunk = e
        .call(
            "file.download",
            json!({"workspace_id": wid, "path": "large.png", "length": 4}),
        )
        .await?;
    assert!(chunk["revision"].is_string());
    let hit = e
        .call(
            "file.read",
            json!({"workspace_id": wid, "path": "large.png", "if_revision": chunk["revision"]}),
        )
        .await?;
    assert_eq!(hit["not_modified"], true);
    assert!(hit.get("base64").is_none());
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
    assert!(names.contains(&"a.txt") && !names.contains(&".git") && !names.contains(&".jj"));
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
async fn terminal_cwd_selects_the_deepest_active_workspace_with_stable_ties() -> anyhow::Result<()>
{
    let e = env().await?;
    let service = e
        .ctx
        .services
        .get::<dyn WorkspaceService>()
        .ok_or_else(|| anyhow::anyhow!("no workspace service"))?;
    let root = service.ensure_for_dir(&e.repo.to_string_lossy()).await?;
    let nested = e.repo.join("nested");
    let cwd = nested.join("inner");
    std::fs::create_dir_all(&cwd)?;
    for (id, path, archived, created_at) in [
        ("archived", &cwd, true, 0),
        ("later", &nested, false, 2),
        ("first", &nested, false, 1),
        ("tie", &nested, false, 1),
    ] {
        let mut row = root.clone();
        row.id = id.into();
        row.path = path.to_string_lossy().into_owned();
        row.archived = archived;
        row.created_at = created_at;
        store::insert_workspace(&e.ctx, &row, store::Insert::default()).await?;
    }
    assert_eq!(
        service.find_for_dir(&cwd.to_string_lossy()).await?.id,
        "first"
    );
    #[cfg(unix)]
    {
        let alias = e.repo.join("alias");
        std::os::unix::fs::symlink(&cwd, &alias)?;
        assert_eq!(
            service.find_for_dir(&alias.to_string_lossy()).await?.id,
            "first"
        );
    }
    let outside = tempfile::tempdir()?;
    let denied = service
        .find_for_dir(&outside.path().to_string_lossy())
        .await;
    assert_eq!(denied.err().map(|e| e.code).as_deref(), Some("forbidden"));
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
    assert_eq!(named.bookmark, None);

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
            json!({"project_id": pid, "bookmark": "topic-test"}),
        )
        .await?;
    let item = upsert_of(&mut sub, &w["id"]).await?;
    assert_eq!(item["kind"], json!("added"));
    assert_eq!(item["bookmark"], json!("topic-test"));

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
    assert_eq!(
        o.project.jj.map(|j| j.colocated),
        Some(true),
        "a colocated jj repo"
    );
    assert!(home_p.join("fresh/.jj").is_dir() && home_p.join("fresh/.git").is_dir());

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
    assert_eq!(first["bookmark"], retry["bookmark"]);
    let other = e
        .call("workspace.create", json!({"project_id": pid, "op": "op-2"}))
        .await?;
    assert_ne!(other["id"], first["id"]);
    let list = e.call("workspace.list", json!({"project_id": pid})).await?;
    assert_eq!(
        list.as_array().map(Vec::len),
        Some(3),
        "main + two workspaces"
    );
    Ok(())
}

#[tokio::test]
async fn autoname_renames_placeholder_bookmark_and_jj_workspace_once() -> anyhow::Result<()> {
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
            json!({"project_id": pid, "bookmark": "mine"}),
        )
        .await?;
    let pushed = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    // jj has this one's bookmark already (as after a push): its name stays.
    let pushed_name = pushed["bookmark"].as_str().unwrap_or_default();
    jj(
        &PathBuf::from(pushed["path"].as_str().unwrap_or_default()),
        &["bookmark", "create", pushed_name, "-r", "@"],
    );
    let autoname = |id: &Value| {
        e.ctx.call_internal::<Workspace>(
            "workspace.autoname",
            json!({"id": id, "text": "fix the login bug"}),
        )
    };

    let w = autoname(&placeholder["id"]).await?;
    assert_eq!(w.bookmark.as_deref(), Some("fix/login-bug"));
    assert_eq!(w.title, "Fix login bug");
    assert_eq!(w.path, placeholder["path"].as_str().unwrap_or_default());
    let jj_name = w.jj.as_ref().map(|j| j.name.clone()).unwrap_or_default();
    assert_eq!(jj_name, "paseo-fix-login-bug");
    let names = jj_workspaces(&e.repo);
    assert!(names.contains(&jj_name), "{names:?}");
    let old = placeholder["jj"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!names.contains(&old), "{names:?}");

    // Once only: a second first prompt keeps the names.
    let again = autoname(&placeholder["id"]).await?;
    assert_eq!(again.bookmark.as_deref(), Some("fix/login-bug"));
    assert_eq!(again.jj, w.jj);

    // A bookmark the caller chose is never renamed.
    let w = autoname(&named["id"]).await?;
    assert_eq!(w.bookmark.as_deref(), Some("mine"));
    assert_eq!(w.jj.map(|j| j.name).as_deref(), Some("paseo-mine"));

    // Pushed: the bookmark and the jj workspace keep their names.
    let w = autoname(&pushed["id"]).await?;
    assert_eq!(w.bookmark.as_deref(), Some(pushed_name));
    assert_eq!(
        w.jj.map(|j| j.name),
        pushed["jj"]["name"].as_str().map(String::from)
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

    // No title given: the bookmark stands in and autoname replaces it, once.
    let placeholder = e
        .call("workspace.create", json!({"project_id": pid}))
        .await?;
    assert_eq!(placeholder["title"], placeholder["bookmark"]);
    let w = autoname(&placeholder["id"], "first").await?;
    assert_eq!(w.title, "Task: first");
    let w = autoname(&placeholder["id"], "second").await?;
    assert_eq!(w.title, "Task: first", "an earlier auto-title stays");

    // A bookmark the caller named still gets a real title.
    let branch_only = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "named-branch"}),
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

/// `on: name@remote` continues a remote bookmark: jj tracks it, and the
/// workspace pushes back to it.
#[tokio::test]
async fn create_on_a_remote_bookmark_tracks_it() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    let remotes = tempfile::tempdir()?;
    // `upstream` has `bar`, which this repo has never seen locally.
    let bare = remotes.path().join("upstream.git");
    sh(
        remotes.path(),
        &[
            "clone",
            "-q",
            "--bare",
            &e.repo.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    );
    let other = remotes.path().join("other");
    sh(
        remotes.path(),
        &[
            "clone",
            "-q",
            &bare.to_string_lossy(),
            &other.to_string_lossy(),
        ],
    );
    sh(&other, &["checkout", "-q", "-b", "bar"]);
    std::fs::write(other.join("bar.txt"), "x\n")?;
    sh(&other, &["add", "-A"]);
    sh(
        &other,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.x",
            "commit",
            "-q",
            "-m",
            "bar",
        ],
    );
    sh(&other, &["push", "-q", "origin", "bar"]);
    jj(
        &e.repo,
        &["git", "remote", "add", "upstream", &bare.to_string_lossy()],
    );
    jj(&e.repo, &["git", "fetch", "--remote", "upstream"]);

    let w = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "on": "bar@upstream"}),
        )
        .await?;
    assert_eq!(w["bookmark"], json!("bar"));
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    assert!(dir.join("bar.txt").exists(), "the remote's commit");
    let tracked = jj(
        &e.repo,
        &[
            "bookmark",
            "list",
            "--tracked",
            "-T",
            "name ++ \"@\" ++ remote ++ \"\\n\"",
        ],
    );
    assert!(tracked.contains("bar@upstream"), "{tracked}");
    Ok(())
}

/// The names TS checks out in `git-mutation-service.test.ts`. jj reads most of them as an
/// expression, or as another name, unless they are quoted.
const BRANCH_NAMES: [&str; 8] = [
    "feature",
    "fix/#123-login",
    "feat/c++",
    "user@host",
    "исправление",
    "fix/\u{80}x",
    "release,1",
    "say-\"hi\"",
];

/// A workspace continues any branch git accepts: it starts on the branch and pushes back to it.
#[tokio::test]
async fn create_on_any_branch_name_git_accepts() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    sh(&e.repo, &["checkout", "-q", "--detach"]);
    std::fs::write(e.repo.join("side.txt"), "x\n")?;
    sh(&e.repo, &["add", "side.txt"]);
    sh(&e.repo, &["commit", "-q", "-m", "side"]);
    // What `user@host` and `feat/c++` would name if they were read as expressions.
    for name in BRANCH_NAMES.iter().chain(&["feat/c"]) {
        sh(&e.repo, &["branch", name]);
    }
    jj(&e.repo, &["git", "import"]);
    for name in BRANCH_NAMES {
        let w = e
            .call(
                "workspace.create",
                json!({"project_id": pid, "on": name, "bookmark": name}),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{name}: {}", e.message))?;
        assert_eq!(w["bookmark"], json!(name));
        let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
        assert!(dir.join("side.txt").exists(), "{name}: the branch's commit");

        std::fs::write(dir.join("more.txt"), name)?;
        jj(&dir, &["commit", "-m", "more"]);
        let pushed = e
            .call("jj.git.push", json!({"workspace_id": w["id"]}))
            .await
            .map_err(|e| anyhow::anyhow!("push {name}: {}", e.message))?;
        assert_eq!(pushed["bookmark"], json!(name));
        let there = sh(
            &e.repo,
            &["ls-remote", "origin", &format!("refs/heads/{name}")],
        );
        let commit = pushed["commit_id"].as_str().unwrap_or_default();
        assert!(there.starts_with(commit), "{name}: {there}");
    }
    Ok(())
}

/// `name@remote` keeps meaning the remote bookmark for those names, and a revset stays a revset.
#[tokio::test]
async fn create_on_a_remote_branch_with_any_name_and_on_revsets() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _) = e.open().await?;
    for name in BRANCH_NAMES {
        sh(
            &e.repo,
            &["push", "-q", "origin", &format!("main:refs/heads/{name}")],
        );
    }
    jj(&e.repo, &["git", "fetch"]);
    for name in BRANCH_NAMES {
        let on = format!("{name}@origin");
        let w = e
            .call("workspace.create", json!({"project_id": pid, "on": on}))
            .await
            .map_err(|e| anyhow::anyhow!("{on}: {}", e.message))?;
        assert_eq!(w["bookmark"], json!(name));
    }
    let tracked = jj(
        &e.repo,
        &[
            "bookmark",
            "list",
            "--tracked",
            "-T",
            r#"if(remote == "origin", json(name) ++ "\n")"#,
        ],
    );
    for name in BRANCH_NAMES {
        let line = serde_json::to_string(name)?;
        assert!(tracked.lines().any(|l| l == line), "{name}: {tracked}");
    }

    for on in [
        "trunk()",
        "\"main\"",
        "main & trunk()",
        "\"main\"@origin",
        "main+-",
    ] {
        let code = e
            .code("workspace.create", json!({"project_id": pid, "on": on}))
            .await;
        assert!(code.starts_with("ok "), "{on}: {code}");
    }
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
    write(
        &e.repo.join(".paseo/config.toml"),
        "[worktree]\nsetup=['echo one', 'printf two >&2; exit 3', 'echo never']\n",
    );
    publish_main(&e);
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
            json!({"project_id": pid, "bookmark": "s1"}),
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
    assert_eq!(d["item"]["id"], wid);
    assert_eq!(d["item"]["status"], "running");
    let d = next_delta(&mut setups).await?;
    assert_eq!(d["item"]["id"], wid);
    assert_eq!(d["item"]["status"], "failed");
    // The topic follows the run to the same final status.
    let mut last = topic.snapshot.clone().unwrap_or_default();
    while last["status"] != "failed" {
        last = next_delta(&mut topic).await?;
    }
    assert_eq!(last, s);

    // Changed config in the workspace: untrusted again, so it does not run.
    let checkout = PathBuf::from(w["path"].as_str().unwrap_or_default());
    let marker_dir = tempfile::tempdir()?;
    let marker = marker_dir.path().join("marker");
    let cmd = format!("sleep 2 && touch {}", marker.display());
    write(
        &checkout.join(".paseo/config.toml"),
        &format!("[worktree]\nsetup=['{cmd}']\n"),
    );
    assert_eq!(
        e.code("workspace.setup.run", json!({"workspace_id": wid}))
            .await,
        "forbidden"
    );
    paseo_core::project_config::set_trust(&e.ctx, &checkout, false).await?;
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

#[tokio::test]
async fn startup_refresh_picks_up_a_converted_repo() -> anyhow::Result<()> {
    let e = Setup {
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    // As a pre-jj store left it: a project with no jj.
    let (p, main) =
        store::insert_project(&e.ctx, &e.repo.to_string_lossy(), "repo", None, None).await?;
    assert_eq!(p.jj, None);
    refresh_projects(&e.ctx).await?;
    assert_eq!(
        store::project(&e.ctx, &p.id).await?.jj,
        None,
        "not converted yet"
    );
    jj(&e.repo, &["git", "init", "--colocate"]);
    refresh_projects(&e.ctx).await?;
    let p = store::project(&e.ctx, &p.id).await?;
    assert_eq!(p.jj.map(|j| j.colocated), Some(true));
    let main = store::workspace(&e.ctx, &main.id).await?;
    assert_eq!(main.jj.map(|j| j.name).as_deref(), Some("default"));
    Ok(())
}

#[tokio::test]
async fn favorite_is_stored_per_workspace_and_listed() -> anyhow::Result<()> {
    let e = env().await?;
    let opened = e.call("project.open", json!({"path": e.repo})).await?;
    let id = opened["workspace"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no workspace id"))?
        .to_string();
    let before = e.call("workspace.get", json!({"id": id})).await?;
    assert!(
        before.get("favorite").is_none(),
        "unset favorite is omitted"
    );

    let starred = e
        .call("workspace.update", json!({"id": id, "favorite": true}))
        .await?;
    assert_eq!(starred["favorite"], json!(true));
    let listed = e.call("workspace.get", json!({"id": id})).await?;
    assert_eq!(listed["favorite"], json!(true));

    let unstarred = e
        .call("workspace.update", json!({"id": id, "favorite": false}))
        .await?;
    assert!(unstarred.get("favorite").is_none());
    Ok(())
}

/// `workspace.open` records `last_opened_at` for every subscriber, at most once a minute per
/// workspace, and changes nothing else.
#[tokio::test]
async fn open_is_recorded_once_a_minute_and_published_to_every_subscriber() -> anyhow::Result<()> {
    let e = env().await?;
    let (_pid, main_id) = e.open().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "workspaces", Value::Null, None)
        .await?;
    async fn next_upsert(
        sub: &mut paseo_core::Subscription,
        id: &Value,
    ) -> anyhow::Result<Option<Value>> {
        // A quiet subscription yields nothing within the window.
        match tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                let d = next_delta(sub).await?;
                if d["op"] == "upsert" && &d["item"]["id"] == id {
                    return Ok::<_, anyhow::Error>(d["item"].clone());
                }
            }
        })
        .await
        {
            Ok(item) => Ok(Some(item?)),
            Err(_) => Ok(None),
        }
    }

    let before = e.call("workspace.get", json!({"id": main_id})).await?;
    assert!(
        before.get("last_opened_at").is_none(),
        "never opened: no stamp"
    );

    e.call("workspace.open", json!({"id": main_id})).await?;
    let first = next_upsert(&mut sub, &json!(main_id))
        .await?
        .expect("the first open is published");
    let stamp = first["last_opened_at"].as_i64().expect("stamped");
    assert_eq!(
        first["title"], before["title"],
        "an open changes no other field"
    );

    // Inside the minute: nothing is written or published.
    e.call("workspace.open", json!({"id": main_id})).await?;
    assert!(
        next_upsert(&mut sub, &json!(main_id)).await?.is_none(),
        "a second open within a minute publishes nothing"
    );
    let again = e.call("workspace.get", json!({"id": main_id})).await?;
    assert_eq!(again["last_opened_at"], json!(stamp));

    // A minute later it counts again.
    // Simulate a minute passing by writing the old stamp straight to the row.
    let (id, old) = (main_id.clone(), stamp - 120_000);
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE workspaces SET last_opened_at=?2 WHERE id=?1",
                rusqlite::params![id, old],
            )?;
            Ok(())
        })
        .await
        .map_err(paseo_core::internal)?;
    e.call("workspace.open", json!({"id": main_id})).await?;
    let later = next_upsert(&mut sub, &json!(main_id))
        .await?
        .expect("an open after the minute is published");
    assert!(later["last_opened_at"].as_i64().unwrap() > stamp - 120_000);
    Ok(())
}

/// A shallow clone of `e.repo` (its history cut to one commit) with `url` as
/// origin, opened as a jj repo. Returns its path.
fn shallow_clone(e: &Env, name: &str, url: &str) -> std::path::PathBuf {
    let parent = e.repo.parent().expect("repo has a parent");
    // Push the two-commit history, so a depth-1 clone is really shallow.
    jj(&e.repo, &["bookmark", "set", "main", "-r", "@-"]);
    sh(
        &e.repo,
        &[
            "push",
            "-q",
            "-f",
            &parent.join("origin.git").to_string_lossy(),
            "main",
        ],
    );
    // The bare origin holds `main`, the same trunk the full repo sees.
    let src = format!("file://{}", parent.join("origin.git").to_string_lossy());
    sh(
        parent,
        &[
            "clone", "-q", "--depth", "1", "--branch", "main", &src, name,
        ],
    );
    let dir = parent.join(name);
    sh(&dir, &["remote", "set-url", "origin", url]);
    jj(&dir, &["git", "init", "--git-repo", "."]);
    dir
}

#[tokio::test]
async fn a_shallow_clone_omits_the_root_and_sets_shallow() -> anyhow::Result<()> {
    let e = env().await?;
    write(&e.repo.join("b.txt"), "two\n");
    jj(&e.repo, &["commit", "-m", "two"]);
    let dir = shallow_clone(&e, "shallow", "https://github.com/owner/repo");
    let opened = e.call("project.open", json!({"path": dir})).await?;
    assert_eq!(opened["project"]["shallow"], json!(true), "{opened}");
    assert_eq!(opened["project"].get("root_commit"), None, "{opened}");
    assert_eq!(
        opened["project"]["remotes"],
        json!(["remote:github.com/owner/repo"]),
        "{opened}"
    );
    // A full clone reports neither a shallow flag nor a missing root.
    let full = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(full["project"].get("shallow"), None, "{full}");
    assert!(full["project"]["root_commit"].is_string(), "{full}");
    Ok(())
}

#[tokio::test]
async fn unshallowing_publishes_the_root_without_a_restart() -> anyhow::Result<()> {
    let e = env().await?;
    write(&e.repo.join("b.txt"), "two\n");
    jj(&e.repo, &["commit", "-m", "two"]);
    let dir = shallow_clone(&e, "unshallow", "https://github.com/owner/repo");
    // The root of `main`, the trunk the daemon reads: its first commit.
    let origin = e.repo.parent().expect("parent").join("origin.git");
    let first = sh(&origin, &["rev-list", "--max-parents=0", "main"])
        .trim()
        .to_string();
    // Fetch from the local source: the unshallow must reach a real remote.
    let src = format!(
        "file://{}",
        e.repo
            .parent()
            .expect("parent")
            .join("origin.git")
            .to_string_lossy()
    );
    sh(&dir, &["remote", "set-url", "origin", &src]);
    let opened = e.call("project.open", json!({"path": dir})).await?;
    let wid = opened["workspace"]["id"].clone();
    let mut status = e
        .ctx
        .subscribe_local(client(), "jj.status", json!({"workspace_id": wid}), None)
        .await?;
    let mut projects = e
        .ctx
        .subscribe_local(client(), "projects", Value::Null, None)
        .await?;
    sh(&dir, &["fetch", "-q", "--unshallow", "origin"]);
    // A jj operation: the op-heads watcher re-reads the project.
    // `git fetch --unshallow` writes no jj operation; a jj operation wakes the watcher.
    jj(&dir, &["bookmark", "create", "-r", "@", "probe"]);
    loop {
        let d = next_delta(&mut projects).await?;
        if d["item"]["root_commit"] == json!(first) {
            break;
        }
    }
    drop(status);
    let listed = e.call("project.list", json!({})).await?;
    let p = listed
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["id"] == opened["project"]["id"]))
        .cloned()
        .unwrap_or_default();
    assert_eq!(p.get("shallow"), None, "{p}");
    assert_eq!(p["root_commit"], json!(first), "{p}");
    Ok(())
}

#[tokio::test]
async fn a_renamed_remote_keeps_the_root() -> anyhow::Result<()> {
    let e = env().await?;
    sh(
        &e.repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/owner/repo",
        ],
    );
    let first = sh(&e.repo, &["rev-list", "--max-parents=0", "HEAD"]);
    let first = first.trim().to_string();
    let before = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(before["project"]["root_commit"], json!(first));
    sh(&e.repo, &["remote", "rename", "origin", "upstream"]);
    let after = e.call("project.open", json!({"path": e.repo})).await?;
    assert_eq!(after["project"]["root_commit"], json!(first), "{after}");
    assert_eq!(
        after["project"]["remotes"],
        json!(["remote:github.com/owner/repo"]),
        "{after}"
    );
    Ok(())
}

/// A create whose caller goes away partway (a client timeout, a dropped connection) must not leave
/// a jj workspace the store does not know about: a retry would then pick a new name and make a
/// duplicate of it.
#[tokio::test]
async fn a_cancelled_create_leaves_no_orphan_workspace() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _main_id) = e.open().await?;
    let ctx = e.ctx.clone();
    let params = json!({"project_id": pid, "bookmark": "cancelled"});
    let call = tokio::spawn({
        let ctx = ctx.clone();
        let params = params.clone();
        async move {
            ctx.call_local(client(), "workspace.create", params, None, None)
                .await
        }
    });
    // Cancel once jj has added the workspace, while the rest of the create is still to run.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !jj_workspaces(&e.repo)
        .iter()
        .any(|n| n == "paseo-cancelled")
    {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "create never added a workspace"
        );
        anyhow::ensure!(
            !call.is_finished(),
            "create finished before it could be cancelled"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    call.abort();
    // Whatever the daemon still owns gets time to finish.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let rows = store::workspaces(&ctx, Some(pid.clone()), None).await?;
    let stored = rows
        .iter()
        .any(|w| w.jj.as_ref().is_some_and(|j| j.name == "paseo-cancelled"));
    let on_disk = jj_workspaces(&e.repo)
        .iter()
        .any(|n| n == "paseo-cancelled");
    assert_eq!(
        stored, on_disk,
        "a jj workspace must exist exactly when the store has its row"
    );
    Ok(())
}

#[tokio::test]
async fn local_workspace_multiplicity() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (project, main) = e.open().await?;
    let path = e.repo.canonicalize()?;
    let params = json!({"project_id":project,"path":path,"op":"same","title":"second"});
    let (one, retry) = tokio::join!(
        e.call("workspace.create_local", params.clone()),
        e.call("workspace.create_local", params)
    );
    let one = one?;
    assert_eq!(one["id"], retry?["id"]);
    assert_ne!(one["id"], main);
    assert_eq!(one["path"], json!(path));
    assert_eq!(one["kind"], "main");
    assert_eq!(one["title"], "second");
    assert_eq!(one["created_by_daemon"], false);
    assert_eq!(e.open().await?.1, main);
    add_agent(&agents, fake_agent("first", &json!(main), "first", 1, None));
    add_agent(&agents, fake_agent("second", &one["id"], "second", 2, None));
    e.call("workspace.archive", json!({"id":one["id"]})).await?;
    assert_eq!(agent_archived(&agents, "first"), Some(false));
    assert_eq!(agent_archived(&agents, "second"), Some(true));
    assert!(path.join("a.txt").exists());
    assert_eq!(
        e.call("workspace.get", json!({"id":main})).await?["archived"],
        false
    );
    let other = tempfile::tempdir()?;
    assert!(
        e.call(
            "workspace.create_local",
            json!({"project_id":project,"path":other.path()})
        )
        .await
        .is_err()
    );
    let plain = e.call("project.open", json!({"path":other.path()})).await?;
    let extra = e
        .call(
            "workspace.create_local",
            json!({"project_id":plain["project"]["id"],"path":plain["project"]["path"]}),
        )
        .await?;
    assert_ne!(extra["id"], plain["workspace"]["id"]);
    assert!(extra["jj"].is_null());
    e.call("workspace.archive", json!({"id":plain["workspace"]["id"]}))
        .await?;
    let reopened = e.call("project.open", json!({"path":other.path()})).await?;
    assert_eq!(reopened["workspace"]["id"], extra["id"]);
    Ok(())
}

#[tokio::test]
async fn local_workspace_multiplicity_keeps_external_checkouts() -> anyhow::Result<()> {
    let e = env().await?;
    let (project, _) = e.open().await?;
    let linked = e.repo.with_file_name("external");
    jj(
        &e.repo,
        &[
            "workspace",
            "add",
            "--name",
            "outside",
            &linked.to_string_lossy(),
        ],
    );
    let w = e
        .call("workspace.create_local", json!({"path":linked}))
        .await?;
    assert_eq!(w["project_id"], project);
    assert_eq!(w["created_by_daemon"], false);
    e.call("workspace.archive", json!({"id":w["id"]})).await?;
    assert!(linked.join(".jj").exists());
    Ok(())
}

#[tokio::test]
async fn local_workspace_multiplicity_cleans_up_last_managed_reference() -> anyhow::Result<()> {
    let e = env().await?;
    let (project, _) = e.open().await?;
    let path = e.repo.canonicalize()?;
    for owner_first in [true, false] {
        let owner = e
            .call("workspace.create", json!({"project_id":project}))
            .await?;
        let dir = PathBuf::from(owner["path"].as_str().unwrap());
        let choices = e.call("project.checkouts", json!({"path":path})).await?;
        assert!(
            choices
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == owner["path"])
        );
        let peer = e
            .call(
                "workspace.create_local",
                json!({"project_id":project,"path":dir}),
            )
            .await?;
        let (first, last) = if owner_first {
            (&owner, &peer)
        } else {
            (&peer, &owner)
        };
        e.call("workspace.archive", json!({"id":first["id"]}))
            .await?;
        assert!(dir.join("a.txt").exists());
        let reopened = e.call("project.open", json!({"path":dir})).await?;
        assert_eq!(reopened["workspace"]["id"], last["id"]);
        e.call("workspace.archive", json!({"id":last["id"]}))
            .await?;
        assert!(!dir.exists());
    }
    Ok(())
}

#[test]
fn a_workspace_is_background_when_asked_or_when_its_caller_is() {
    use super::inherit_background;
    assert!(!inherit_background(None, false, false));
    assert!(
        inherit_background(None, true, false),
        "a background caller agent"
    );
    assert!(
        inherit_background(None, false, true),
        "a background caller workspace"
    );
    assert!(inherit_background(Some(true), false, false));
    assert!(
        !inherit_background(Some(false), true, true),
        "an explicit false wins"
    );
}

/// A workspace an agent creates is hidden unless the agent says otherwise; user and app
/// workspaces are not. Lists keep hidden workspaces, and `workspace.hidden.set` changes the flag.
#[tokio::test]
async fn a_workspace_an_agent_creates_is_hidden_until_shown() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main_id) = e.open().await?;
    let agent = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: main_id.clone(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let as_agent = |params: Value| {
        e.ctx
            .call_local(agent.clone(), "workspace.create", params, None, None)
    };
    let made = as_agent(json!({"project_id": pid, "bookmark": "agent-made"})).await?;
    assert_eq!(made["hidden"], json!(true), "{made}");
    let asked = as_agent(json!({"project_id": pid, "bookmark": "asked", "hidden": false})).await?;
    assert!(asked.get("hidden").is_none(), "{asked}");
    let user = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "user-made"}),
        )
        .await?;
    assert!(user.get("hidden").is_none(), "{user}");
    let user_hidden = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "user-hidden", "hidden": true}),
        )
        .await?;
    assert_eq!(user_hidden["hidden"], json!(true), "{user_hidden}");

    let made_id = made["id"].as_str().unwrap().to_string();
    let listed = e.call("workspace.list", json!({})).await?;
    let row = |list: &Value, id: &str| -> Value {
        list.as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(row(&listed, &made_id)["hidden"], json!(true), "{listed}");

    let shown = e
        .call(
            "workspace.hidden.set",
            json!({"id": made_id, "hidden": false}),
        )
        .await?;
    assert!(shown.get("hidden").is_none(), "{shown}");
    let listed = e.call("workspace.list", json!({})).await?;
    assert!(row(&listed, &made_id).get("hidden").is_none(), "{listed}");
    // The background flag is untouched by it.
    assert!(
        row(&listed, &made_id).get("background").is_none(),
        "{listed}"
    );
    let again = e
        .call(
            "workspace.hidden.set",
            json!({"id": made_id, "hidden": true}),
        )
        .await?;
    assert_eq!(again["hidden"], json!(true), "{again}");
    Ok(())
}

#[tokio::test]
async fn background_workspaces_are_listed_only_on_request() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, _main) = e.open().await?;
    let bg = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "bg-task", "background": true}),
        )
        .await?;
    assert_eq!(bg["background"], json!(true));
    let fg = e
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "fg-task"}),
        )
        .await?;
    assert!(fg.get("background").is_none(), "{fg}");

    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap().to_string())
            .collect()
    };
    let bg_id = bg["id"].as_str().unwrap().to_string();
    let fg_id = fg["id"].as_str().unwrap().to_string();

    let default = e.call("workspace.list", json!({})).await?;
    assert!(!ids(&default).contains(&bg_id), "{default}");
    assert!(ids(&default).contains(&fg_id), "{default}");

    let all = e
        .call("workspace.list", json!({"include_background": true}))
        .await?;
    assert!(ids(&all).contains(&bg_id), "{all}");
    assert!(ids(&all).contains(&fg_id), "{all}");
    Ok(())
}

#[tokio::test]
async fn project_icon_skips_rejected_candidates() -> anyhow::Result<()> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (id, _) = e.open().await?;
    let lookup = async || {
        let result = e.call("project.icon", json!({"id":id})).await?;
        ApiResult::Ok(result["icon"].clone())
    };
    assert_eq!(lookup().await?, Value::Null);
    write(&e.repo.join("assets/favicon.svg"), &"x".repeat(32769));
    write(&e.repo.join("logo.svg"), "<svg/>");
    assert_eq!(
        lookup().await?,
        json!({"mime_type":"image/svg+xml","data":STANDARD.encode("<svg/>")})
    );

    write(&e.repo.join("apps/web/public/icon.svg"), "package");
    assert_eq!(lookup().await?["data"], STANDARD.encode("package"));
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x10\0\0\0\x20".to_vec();
    std::fs::write(e.repo.join("assets/favicon.png"), &png)?;
    write(&e.repo.join("assets/logo.svg"), "fallback");
    assert_eq!(lookup().await?["data"], STANDARD.encode("fallback"));
    png[23] = 16;
    std::fs::write(e.repo.join("assets/favicon-16.png"), &png)?;
    assert_eq!(
        lookup().await?,
        json!({"mime_type":"image/png","data":STANDARD.encode(&png)})
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn project_icon_respects_file_boundaries() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (id, _) = e.open().await?;
    write(&e.ctx.config.home.join("favicon.svg"), "private");
    symlink(&e.ctx.config.home, e.repo.join("public"))?;
    symlink(
        e.ctx.config.home.join("favicon.svg"),
        e.repo.join("favicon.svg"),
    )?;
    std::fs::create_dir(e.repo.join("icon.svg"))?;
    assert_eq!(
        e.call("project.icon", json!({"id":id})).await?,
        json!({"icon":null})
    );
    write(&e.repo.join("src/image.svg"), "<svg/>");
    symlink("src/image.svg", e.repo.join("logo.svg"))?;
    assert_eq!(
        e.call("project.icon", json!({"id":id})).await?["icon"]["mime_type"],
        "image/svg+xml"
    );
    Ok(())
}

/// TS `workspace-directory.test.ts` / `mcp-server.test.ts`: `workspace.list` with `query`,
/// `cwd` and `limit` returns a bounded, ranked page with the full count, and `workspace.inspect`
/// without an id is the calling agent's own workspace (`inspect_workspace`).
#[tokio::test]
async fn workspace_list_queries_and_pages_and_get_defaults_to_the_callers_workspace()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let e = env_with(&format!(
        "[workspaces]\nworktree_root = '{}'\n",
        root.path().display()
    ))
    .await?;
    let (pid, main_id) = e.open().await?;
    for bookmark in ["auth-fix", "docs-update"] {
        e.call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": bookmark}),
        )
        .await?;
    }
    // Without the new params: every workspace, as a list.
    let all = e.call("workspace.list", json!({})).await?;
    assert_eq!(all.as_array().map(Vec::len), Some(3), "{all}");
    let page = e.call("workspace.list", json!({"limit": 2})).await?;
    assert_eq!(
        page["workspaces"].as_array().map(Vec::len),
        Some(2),
        "{page}"
    );
    assert_eq!(
        (page["total_count"].clone(), page["has_more"].clone()),
        (json!(3), json!(true))
    );
    let found = e
        .call("workspace.list", json!({"query": "auth", "limit": 20}))
        .await?;
    assert_eq!(found["total_count"], 1, "{found}");
    assert_eq!(found["workspaces"][0]["bookmark"], "auth-fix");
    let none = e
        .call(
            "workspace.list",
            json!({"query": "zzz-nothing", "limit": 20}),
        )
        .await?;
    assert_eq!(
        (none["total_count"].clone(), none["has_more"].clone()),
        (json!(0), json!(false))
    );
    let main_path = all
        .as_array()
        .and_then(|l| l.iter().find(|w| w["id"] == main_id.as_str()))
        .map(|w| w["path"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default();
    let under_main = e.call("workspace.list", json!({"cwd": main_path})).await?;
    assert_eq!(under_main.as_array().map(Vec::len), Some(1), "{under_main}");

    let agent = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: main_id.clone(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let own = e
        .ctx
        .call_local(agent, "workspace.inspect", json!({}), None, None)
        .await?;
    assert_eq!(own["workspaceId"], main_id.as_str());
    assert_eq!(own["status"], "done");
    let err = e.call("workspace.inspect", json!({})).await.err();
    assert_eq!(err.map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

#[tokio::test]
async fn archive_warning_dirty_checkout() -> anyhow::Result<()> {
    let e = env().await?;
    let (pid, main) = e.open().await?;
    let w = e
        .call(
            "workspace.create",
            json!({"project_id":pid,"bookmark":"dirty"}),
        )
        .await?;
    let dir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    std::fs::write(dir.join("edit"), "unsnapshotted\n")?;
    let result = e
        .call(
            "workspace.archive.inspect",
            json!({"workspace_ids":[main,w["id"],"missing"]}),
        )
        .await?;
    assert_eq!(result["results"][0]["warnings"], json!([]));
    let warnings = &result["results"][1]["warnings"];
    assert_eq!(warnings[0]["code"], "worktree.uncommitted_changes");
    assert_eq!(warnings[0]["params"]["files"], 1);
    assert_eq!(warnings[0]["params"]["additions"], 1);
    assert!(result["results"][2]["error"].is_string());
    let peer = e
        .call(
            "workspace.create_local",
            json!({"project_id":pid,"path":dir}),
        )
        .await?;
    let one = e
        .call(
            "workspace.archive.inspect",
            json!({"workspace_ids":[peer["id"]]}),
        )
        .await?;
    assert_eq!(one["results"][0]["warnings"], json!([]));
    let both = e
        .call(
            "workspace.archive.inspect",
            json!({"workspace_ids":[peer["id"],w["id"]]}),
        )
        .await?;
    assert_eq!(both["results"][0]["warnings"], *warnings);
    assert_eq!(both["results"][1]["warnings"], *warnings);
    e.call("workspace.archive", json!({"id":peer["id"],"force":false}))
        .await?;
    let blocked = e
        .call("workspace.archive", json!({"id":w["id"],"force":false}))
        .await
        .unwrap_err();
    assert_eq!(blocked.data.unwrap_or_default()["warnings"], *warnings);
    assert!(dir.exists());
    e.call("workspace.archive", json!({"id":w["id"],"force":true}))
        .await?;
    assert!(!dir.exists());
    Ok(())
}

#[tokio::test]
async fn archive_warning_running_agents() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (pid, id) = e.open().await?;
    let mut running = fake_agent("a", &json!(id), "busy", 1, None);
    running["status"] = json!("running");
    add_agent(&agents, running);
    add_agent(&agents, fake_agent("b", &json!(id), "idle", 2, None));
    let params = json!({"id":id,"force":false});
    let blocked = e.call("workspace.archive", params).await.unwrap_err();
    let warnings = blocked.data.unwrap_or_default()["warnings"].clone();
    assert_eq!(warnings[0]["code"], "agents.running");
    assert_eq!(warnings[0]["params"]["count"], 1);
    let error = e
        .call("project.remove", json!({"id":pid,"force":false}))
        .await
        .unwrap_err();
    assert_eq!(
        error.data.unwrap_or_default()["blocked"],
        json!([{"workspace_id":id,"warnings":warnings}])
    );
    assert_eq!(e.call("workspace.list", json!({})).await?[0]["id"], id);
    e.call("project.remove", json!({"id":pid,"force":true}))
        .await?;
    Ok(())
}

#[tokio::test]
async fn archive_warning_plugins() -> anyhow::Result<()> {
    use paseo_plugin::{ArchiveCheck, ArchiveChecks, ArchiveWarning, ArchiveWorkspace, PluginInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Checks(Arc<AtomicUsize>);
    struct Guard(Arc<AtomicUsize>, &'static str);
    #[async_trait]
    impl ArchiveChecks for Checks {
        async fn enabled(&self) -> Vec<(PluginInfo, Arc<dyn ArchiveCheck>)> {
            ["preview", "broken", "invalid"]
                .into_iter()
                .map(|id| {
                    (
                        PluginInfo {
                            id: id.into(),
                            name: format!("{id} guard"),
                            version: "1".into(),
                        },
                        Arc::new(Guard(self.0.clone(), id)) as Arc<dyn ArchiveCheck>,
                    )
                })
                .collect()
        }
    }
    #[async_trait]
    impl ArchiveCheck for Guard {
        async fn check(&self, w: &ArchiveWorkspace) -> anyhow::Result<Vec<ArchiveWarning>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            if self.1 == "broken" {
                anyhow::bail!("unavailable");
            }
            Ok(vec![ArchiveWarning {
                code: Some("preview.live".into()),
                message: if self.1 == "invalid" {
                    " ".into()
                } else {
                    format!("{} is live", w.id)
                },
            }])
        }
    }
    let e = env().await?;
    let (pid, id) = e.open().await?;
    let calls = Arc::new(AtomicUsize::new(0));
    e.ctx
        .services
        .put::<dyn ArchiveChecks>(Arc::new(Checks(calls.clone())));
    let result = e
        .call("workspace.archive.inspect", json!({"workspace_ids":[id]}))
        .await?;
    let warnings = &result["results"][0]["warnings"];
    assert_eq!(
        warnings[0],
        json!({"message":format!("{id} is live"),"code":"preview.live","plugin":{"id":"preview","name":"preview guard"}})
    );
    assert_eq!(warnings[1]["code"], "check_failed");
    assert_eq!(warnings[2]["code"], "check_failed");
    let blocked = e
        .call("workspace.archive", json!({"id":id}))
        .await
        .unwrap_err();
    assert_eq!(
        blocked.message,
        format!("preview guard: {id} is live (+2 more warnings)")
    );
    assert_eq!(blocked.data.unwrap_or_default()["warnings"], *warnings);
    assert_eq!(
        e.code("project.remove", json!({"id":pid})).await,
        "conflict"
    );
    assert_eq!(e.call("workspace.list", json!({})).await?[0]["id"], id);
    e.call("workspace.archive", json!({"id":id,"force":true}))
        .await?;
    assert_eq!(calls.load(Ordering::SeqCst), 9);
    Ok(())
}

#[tokio::test]
async fn projectless_managed_directory() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let input = json!({"isolation":"managed","title":"Parser spike","op":"once"});
    let a = e.call("workspace.create", input.clone()).await?;
    let b = e.call("workspace.create", json!({})).await?;
    assert_ne!(a["id"], b["id"]);
    assert_eq!(a, e.call("workspace.create", input).await?);
    let path = std::fs::canonicalize(&e.ctx.config.home)?
        .join("workspaces")
        .join(a["id"].as_str().unwrap());
    assert_eq!(a["path"], json!(path));
    assert_eq!(a["title"], "Parser spike");
    assert_eq!(a["project_id"], "");
    assert_eq!(std::fs::read_dir(&path)?.count(), 0);
    assert_eq!(
        e.call("workspace.list", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(e.call("project.open", json!({"path":path})).await.is_err());
    let nested = path.join("nested");
    std::fs::create_dir(&nested)?;
    let sibling = e
        .call("workspace.create_local", json!({"path":nested}))
        .await?;
    assert_eq!(sibling["project_id"], "");
    assert_eq!(e.call("project.list", json!({})).await?, json!([]));
    let id = json!({"id":a["id"]});
    e.call("workspace.archive", id.clone()).await?;
    assert!(nested.exists());
    let archive = e
        .call(
            "workspace.archive.list",
            json!({"query":"Parser","limit":10}),
        )
        .await?;
    assert_eq!(archive["workspaces"][0]["workspace_id"], a["id"]);
    assert_eq!(e.call("workspace.unarchive", id).await?["id"], a["id"]);
    Ok(())
}

#[tokio::test]
async fn projectless_rejects_checkout_options() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    for key in ["project_id", "path", "on", "bookmark", "from_workspace"] {
        assert_eq!(
            e.code(
                "workspace.create",
                json!({"isolation":"managed", (key):"bad"})
            )
            .await,
            "bad_request"
        );
    }
    Ok(())
}

#[tokio::test]
async fn projectless_agent_scope_and_visibility() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (project, main) = e.open().await?;
    let caller = common::agent(&e, "creator", &main);
    let managed = e
        .call_as(
            caller.clone(),
            "workspace.create",
            json!({"isolation":"managed"}),
        )
        .await?;
    assert_eq!(managed["title"], "New workspace");
    assert_eq!(managed["hidden"], true);
    assert!(
        e.call_as(caller, "workspace.get", json!({"id": managed["id"]}))
            .await
            .is_ok()
    );
    assert_eq!(
        e.call("workspace.list", json!({"project_id":project}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        e.call_as(
            common::agent(&e, "other", &main),
            "file.list",
            json!({"workspace_id":managed["id"]})
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn projectless_rolls_back_failed_insert() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    e.ctx.db.call(|c| {
        c.execute_batch("CREATE TRIGGER fail_insert BEFORE INSERT ON workspaces BEGIN SELECT RAISE(ABORT, 'no space'); END;")?;
        Ok(())
    }).await?;
    let err = e
        .call("workspace.create", json!({"isolation":"managed"}))
        .await
        .unwrap_err();
    assert!(err.message.contains("no space"), "{}", err.message);
    assert_eq!(
        std::fs::read_dir(e.ctx.config.home.join("workspaces"))?.count(),
        0
    );
    Ok(())
}

#[tokio::test]
async fn projectless_observes_init_without_registering_project() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    reconcile::start(&e.ctx);
    let w = e
        .call("workspace.create", json!({"isolation":"managed"}))
        .await?;
    let root = Path::new(w["path"].as_str().unwrap());
    let mut sub = e
        .ctx
        .subscribe_local(client(), "workspaces", Value::Null, None)
        .await?;
    sh(root, &["init", "-q", "-b", "main"]);
    let item = next_delta(&mut sub).await?["item"].clone();
    assert_eq!(item["id"], w["id"]);
    assert_eq!(item["project_id"], "");
    assert_eq!(item["local_checkout"]["branch"], "main");
    assert_eq!(e.call("project.list", json!({})).await?, json!([]));
    let id = json!({"id":w["id"]});
    e.call("workspace.archive", id.clone()).await?;
    sh(root, &["symbolic-ref", "HEAD", "refs/heads/topic"]);
    reconcile::pass(&e.ctx).await?;
    assert_eq!(
        e.call("workspace.get", id.clone()).await?["local_checkout"]["branch"],
        "main"
    );
    e.call("workspace.unarchive", id.clone()).await?;
    reconcile::pass(&e.ctx).await?;
    assert_eq!(
        e.call("workspace.get", id).await?["local_checkout"]["branch"],
        "topic"
    );
    e.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn projectless_reconciles_only_its_own_checkout() -> anyhow::Result<()> {
    let e = Setup {
        git: false,
        jj: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let w = e.call("workspace.create", json!({})).await?;
    let root = Path::new(w["path"].as_str().unwrap());
    sh(root.parent().unwrap(), &["init", "-q", "-b", "outside"]);
    let id = json!({"id":w["id"]});
    reconcile::pass(&e.ctx).await?;
    assert_eq!(e.call("workspace.get", id.clone()).await?, w);
    jj(root, &["git", "init", "--colocate"]);
    reconcile::pass(&e.ctx).await?;
    let updated = e.call("workspace.get", id.clone()).await?;
    assert_eq!(updated["jj"]["name"], "default");
    assert_eq!(updated["project_id"], "");
    assert_eq!(e.call("project.list", json!({})).await?, json!([]));
    std::fs::rename(root, root.with_extension("gone"))?;
    reconcile::pass(&e.ctx).await?;
    assert_eq!(e.call("workspace.get", id).await?["archived"], true);
    Ok(())
}

/// The home host of `hst_far/agt_far`, a background agent.
struct FarHost;

#[async_trait]
impl paseo_core::Router for FarHost {
    async fn call(
        &self,
        host: &str,
        _caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        match (host, method, params["id"].as_str()) {
            ("hst_far", "agent.get", Some("agt_far")) => Ok(json!({"background": true})),
            ("hst_far", "workspace.get", Some("wks_far")) => Ok(json!({})),
            _ => Err(ApiError::not_found("nothing there")),
        }
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        Err(ApiError::unsupported("not in tests"))
    }
    fn cluster_id(&self) -> Option<String> {
        None
    }
}

/// TS `list_workspaces`, `inspect_workspace` and `create_workspace`: an agent sees every workspace
/// on the host and creates in any project, from any host. Files keep their scope check.
#[tokio::test]
async fn agents_discover_and_create_workspaces_like_ts() -> anyhow::Result<()> {
    let e = env().await?;
    let (project, main) = e.open().await?;
    let elsewhere = tempfile::tempdir()?;
    let home = e
        .call("project.open", json!({"path": elsewhere.path()}))
        .await?["workspace"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!home.is_empty());
    let local = common::agent(&e, "agt_1", &home);
    let remote = |id: &str| Caller::Agent {
        name: id.into(),
        agent_id: id.into(),
        workspace_id: "wks_far".into(),
        host: "hst_far".into(),
        account_id: None,
        grants: None,
    };
    let main_id = json!({"id": main});
    for caller in [local.clone(), remote("agt_far")] {
        let page = e
            .call_as(caller.clone(), "workspace.list", json!({"limit": 20}))
            .await?;
        assert_eq!(page["total_count"], 2, "{page}");
        e.call_as(caller.clone(), "workspace.get", main_id.clone())
            .await?;
        let one = e
            .call_as(
                caller.clone(),
                "workspace.inspect",
                json!({"workspace_id": main}),
            )
            .await?;
        assert_eq!(one["projectId"], project.as_str());
        let files = e
            .call_as(caller, "file.list", json!({"workspace_id": main}))
            .await;
        assert_eq!(files.err().map(|e| e.code).as_deref(), Some("forbidden"));
    }

    e.ctx.set_router(Arc::new(FarHost));
    let create = |caller: Caller, bookmark: &str| {
        e.call_as(
            caller,
            "workspace.create",
            json!({"project_id": project, "bookmark": bookmark}),
        )
    };
    let w = create(local, "other-project").await?;
    assert_eq!(w["project_id"], project.as_str());
    // A background agent's workspace is background too, on whichever host it is made.
    let w = create(remote("agt_far"), "from-afar").await?;
    assert_eq!(w["origin"]["source_id"], "hst_far/agt_far");
    assert_eq!(w["background"], true);
    e.call_as(
        remote("agt_far"),
        "file.list",
        json!({"workspace_id": w["id"]}),
    )
    .await?;
    // An agent its home host cannot describe still gets its workspace.
    let w = create(remote("agt_gone"), "unknown").await?;
    assert!(w.get("background").is_none(), "{w}");
    Ok(())
}

#[tokio::test]
async fn projectless_creator_archive_and_recovery() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (_, main) = e.open().await?;
    let caller = |id| common::agent(&e, id, &main);
    let w = e
        .call_as(caller("creator"), "workspace.create", json!({}))
        .await?;
    let dir = Path::new(w["path"].as_str().unwrap());
    let archive = |who, force: Option<bool>| {
        e.call_as(
            caller(who),
            "workspace.archive",
            json!({"id":w["id"],"force":force}),
        )
    };
    jj(dir, &["git", "init", "--colocate"]);
    reconcile::pass(&e.ctx).await?;
    assert_eq!(
        archive("other", Some(true)).await.unwrap_err().code,
        "forbidden"
    );
    let check = e
        .call(
            "workspace.archive.inspect",
            json!({"workspace_ids":[w["id"]]}),
        )
        .await?;
    let warning = &check["results"][0]["warnings"][0];
    assert_eq!(warning["code"], "directory.not_empty");
    assert_eq!(
        warning["params"]["entries"],
        std::fs::read_dir(dir)?.count()
    );
    assert!(archive("creator", None).await.is_err());
    assert!(archive("creator", Some(false)).await.is_err());
    assert!(dir.join(".git").exists());
    let mut child = fake_agent("child", &w["id"], "child", now_ms(), None);
    child["background"] = json!(true);
    add_agent(&agents, child);
    assert!(archive("creator", Some(true)).await.is_err());
    paseo_core::lock(&agents).clear();
    archive("creator", Some(true)).await?;
    assert!(!dir.exists());
    let id = json!({"id":w["id"]});
    let restored = e.call("workspace.unarchive", id).await?;
    assert!(restored["jj"].is_null());
    assert!(restored["local_checkout"].is_null());
    assert_eq!(std::fs::read_dir(dir)?.count(), 0);
    archive("creator", None).await?;
    assert!(!dir.exists());
    Ok(())
}

#[tokio::test]
async fn projectless_sweep_requires_archived_creator_and_empty_directory() -> anyhow::Result<()> {
    let agents = FakeAgents::default();
    let e = env_with_agents(agents.clone()).await?;
    let (_, main) = e.open().await?;
    let w = e
        .call_as(
            common::agent(&e, "creator", &main),
            "workspace.create",
            json!({}),
        )
        .await?;
    let dir = Path::new(w["path"].as_str().unwrap());
    let mut creator = fake_agent("creator", &json!(main), "creator", 1, None);
    add_agent(&agents, creator.clone());
    auto_archive::pass(&e.ctx).await?;
    assert!(dir.exists());
    creator["archived"] = json!(true);
    creator["archived_at"] = json!(2);
    paseo_core::lock(&agents)[0] = creator;
    std::fs::write(dir.join("keep"), "work")?;
    auto_archive::pass(&e.ctx).await?;
    assert!(dir.join("keep").exists());
    std::fs::remove_file(dir.join("keep"))?;
    auto_archive::pass(&e.ctx).await?;
    assert!(!dir.exists());
    e.call("workspace.unarchive", json!({"id":w["id"]})).await?;
    auto_archive::pass(&e.ctx).await?;
    assert!(dir.exists());
    Ok(())
}

#[tokio::test]
async fn projectless_legacy_and_late_writes_survive() -> anyhow::Result<()> {
    let e = Setup::default().build().await?;
    let w = e.call("workspace.create", json!({})).await?;
    let row = store::workspace(&e.ctx, w["id"].as_str().unwrap()).await?;
    let path = Path::new(&row.path);
    archive::guard(&e.ctx, &row, Some(false)).await?;
    std::fs::write(path.join("late"), "keep")?;
    managed::dispose(&e.ctx, &row, false).await?;
    assert!(path.join("late").exists());
    e.call("workspace.archive", json!({"id":row.id})).await?;
    assert!(path.join("late").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn projectless_replaced_root_is_never_removed_or_reopened() -> anyhow::Result<()> {
    let e = Setup::default().build().await?;
    let w = e.call("workspace.create", json!({})).await?;
    let dir = Path::new(w["path"].as_str().unwrap());
    let outside = tempfile::tempdir()?;
    std::fs::write(outside.path().join("keep"), "work")?;
    std::fs::remove_dir(dir)?;
    std::os::unix::fs::symlink(outside.path(), dir)?;
    e.call("workspace.archive", json!({"id":w["id"],"force":true}))
        .await?;
    assert!(dir.is_symlink());
    assert!(outside.path().join("keep").exists());
    assert!(
        e.call("workspace.unarchive", json!({"id":w["id"]}))
            .await
            .is_err()
    );
    Ok(())
}
