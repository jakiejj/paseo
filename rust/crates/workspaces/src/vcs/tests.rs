//! `jj.*` against a real jj in temp repositories. Each test colocates a git
//! checkout with `jj git init --colocate`, the way Paseo does, and drives the
//! registered methods through the same `Ctx` the daemon uses. Nothing here
//! mocks jj.

use std::path::Path;
use std::time::Duration;

use serde_json::json;

use crate::store;

use crate::tests::common::{Env, Setup, client, next_delta, write};

/// Run `jj` in `dir` and return its stdout; panics on failure.
fn jj(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("jj")
        .args(["--no-pager", "--color", "never"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("jj is on PATH");
    assert!(
        out.status.success(),
        "jj {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The repo's current operation, read without creating one.
fn op_id(dir: &Path) -> String {
    jj(
        dir,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n1",
            "-T",
            "id",
        ],
    )
    .trim()
    .to_string()
}

/// A git repository with one commit, colocated with jj, opened as a project.
/// Returns the env, the project id and the Main workspace id.
async fn colocated() -> anyhow::Result<(Env, String, String)> {
    let e = Setup {
        name: "myrepo",
        files: &[("a.txt", "one\n")],
        ..Setup::default()
    }
    .build()
    .await?;
    let (pid, wid) = e.open().await?;
    Ok((e, pid, wid))
}

/// The jj change id of the change `revset` names in `dir`.
fn change_id(dir: &Path, revset: &str) -> String {
    jj(
        dir,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            revset,
            "-T",
            "change_id",
        ],
    )
    .trim()
    .to_string()
}

/// Make a secondary jj workspace at `dir` for a daemon-made worktree row.
async fn add_workspace(
    e: &Env,
    project_id: &str,
    name: &str,
    dir: &Path,
) -> anyhow::Result<String> {
    // Colocated secondary workspaces need git 2.42; this host's git is 2.39.
    jj(
        &e.repo,
        &[
            "workspace",
            "add",
            "--no-colocate",
            "--name",
            name,
            dir.to_str().unwrap_or_default(),
        ],
    );
    let w = paseo_protocol::types::Workspace {
        id: paseo_core::ids::new_id("wks"),
        project_id: project_id.into(),
        kind: paseo_protocol::types::WorkspaceKind::Added,
        path: dir.to_string_lossy().into_owned(),
        title: name.into(),
        jj: Some(paseo_protocol::types::WorkspaceJjInfo {
            name: name.into(),
            colocated: false,
        }),
        bookmark: None,
        populate: None,
        caches: Vec::new(),
        archived: false,
        local_checkout: None,
        created_by_daemon: true,
        created_at: paseo_core::ids::now_ms(),
        auto_archive_on_merge: false,
        favorite: false,
        last_opened_at: None,
        archived_at: None,
        background: false,
        hidden: false,
        origin: None,
    };
    store::insert_workspace(&e.ctx, &w, store::Insert::default()).await?;
    Ok(w.id)
}

/// Commit `text` to `a.txt` as a described change, leaving `@` empty on top.
fn commit_file(dir: &Path, path: &str, text: &str, message: &str) {
    write(&dir.join(path), text);
    jj(dir, &["commit", "-m", message]);
}

#[tokio::test]
async fn status_reads_without_snapshotting_or_an_operation() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let before = op_id(&e.repo);
    write(&e.repo.join("b.txt"), "new\n");
    let st = e.call("jj.status", json!({"workspace_id": wid})).await?;
    // Nothing subscribed, so jj has not seen b.txt yet and no operation was made.
    assert_eq!(st["files"], json!([]), "{st}");
    assert_eq!(st["op_id"], json!(before), "{st}");
    assert_eq!(st["stale"], json!(false), "{st}");
    Ok(())
}

#[tokio::test]
async fn status_of_a_project_without_jj_is_a_failed_precondition() -> anyhow::Result<()> {
    let e = Setup {
        name: "plain",
        git: false,
        ..Setup::default()
    }
    .build()
    .await?;
    let (_, wid) = e.open().await?;
    let code = e.code("jj.status", json!({"workspace_id": wid})).await;
    assert_eq!(code, "failed_precondition");
    Ok(())
}

#[tokio::test]
async fn status_of_a_workspace_jj_forgot_is_a_failed_precondition() -> anyhow::Result<()> {
    let (e, pid, _) = colocated().await?;
    let side = e.repo.with_file_name("myrepo-side");
    let side_id = add_workspace(&e, &pid, "paseo-side", &side).await?;
    // Forgotten outside Paseo: the directory and its `.jj` stay, but the repo
    // has no working-copy commit for it any more.
    jj(&e.repo, &["workspace", "forget", "paseo-side"]);

    let code = e.code("jj.status", json!({"workspace_id": side_id})).await;
    assert_eq!(code, "failed_precondition");
    let err = e
        .ctx
        .subscribe_local(
            client(),
            "jj.status",
            json!({"workspace_id": side_id}),
            None,
        )
        .await
        .err()
        .expect("the subscription fails");
    assert_eq!(err.code, "failed_precondition", "{}", err.message);
    Ok(())
}

#[tokio::test]
async fn status_topic_selects_configured_remotes_without_contacting_them() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    for name in ["origin", "fork"] {
        jj(
            &e.repo,
            &[
                "git",
                "remote",
                "add",
                name,
                &format!("https://example.invalid/{name}"),
            ],
        );
    }
    jj(&e.repo, &["config", "set", "--repo", "git.push", "fork"]);
    jj(
        &e.repo,
        &[
            "config",
            "set",
            "--repo",
            "git.fetch",
            r#"["origin", "fork"]"#,
        ],
    );
    let params = json!({"workspace_id":wid,"include_remotes":true});
    let sub = e
        .ctx
        .subscribe_local(client(), "jj.status", params, None)
        .await?;
    let snap = sub.snapshot.unwrap_or_default();
    assert_eq!(
        snap["action_remotes"],
        json!({"fetch":true,"push":["fork"]})
    );
    Ok(())
}

#[tokio::test]
async fn status_topic_snapshots_first_then_follows_operations() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    write(&e.repo.join("b.txt"), "new\n");
    let mut sub = e
        .ctx
        .subscribe_local(
            client(),
            "jj.status",
            json!({"workspace_id": wid, "include_remotes":true}),
            None,
        )
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(
        snap["files"],
        json!([{"path": "b.txt", "status": "added", "conflict": false}]),
        "{snap}"
    );

    assert_eq!(snap["action_remotes"], json!({"fetch":false,"push":[]}));
    assert_eq!(snap["push_bookmark"], json!("main"));
    // Claims can change without changing files or advancing the operation log.
    paseo_jj::agents::write_agents(&e.repo, &["agt_a".into()])?;
    let team = e.repo.join(".jj/paseo-team.json");
    write(&team, r#"{"claims":{"b.txt":"agt_a"}}"#);
    loop {
        let d = next_delta(&mut sub).await?;
        if d["files"][0]["claimed_by"] == json!(["agt_a"]) {
            assert_eq!(d["action_remotes"], snap["action_remotes"]);
            assert_eq!(d["op_id"], snap["op_id"]);
            break;
        }
    }
    write(&team, r#"{"claims":{}}"#);
    loop {
        let d = next_delta(&mut sub).await?;
        if d["files"] == snap["files"] {
            assert_eq!(d["op_id"], snap["op_id"]);
            break;
        }
    }
    paseo_jj::agents::write_agents(&e.repo, &[])?;

    // An operation made outside Paseo reaches the topic as a delta.
    jj(&e.repo, &["describe", "-m", "hello from outside"]);
    let delta = loop {
        let d = next_delta(&mut sub).await?;
        if d["working_copy"]["description"] == json!("hello from outside\n") {
            break d;
        }
    };
    assert_eq!(
        delta["working_copy"]["description"],
        json!("hello from outside\n")
    );
    Ok(())
}

#[tokio::test]
async fn files_are_snapshotted_only_while_someone_subscribes() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let before = op_id(&e.repo);
    write(&e.repo.join("b.txt"), "new\n");
    // No watcher exists, so no snapshot can run; the wait only gives a
    // watcher that wrongly exists time to act.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(op_id(&e.repo), before, "nothing subscribed: no operation");

    let sub = e
        .ctx
        .subscribe_local(client(), "jj.status", json!({"workspace_id": wid}), None)
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_ne!(op_id(&e.repo), before, "the subscription snapshot made one");
    assert_eq!(snap["files"][0]["path"], json!("b.txt"), "{snap}");
    drop(sub);
    Ok(())
}

#[tokio::test]
async fn stale_workspace_after_a_rebase_from_main() -> anyhow::Result<()> {
    let (e, pid, _) = colocated().await?;
    let side = e.repo.with_file_name("myrepo-side");
    let side_id = add_workspace(&e, &pid, "paseo-side", &side).await?;
    write(&side.join("y.txt"), "side\n");
    jj(&side, &["util", "snapshot"]);
    let side_change = change_id(&side, "@");

    // Main moves the side's working copy out from under it.
    jj(&e.repo, &["new"]);
    jj(&e.repo, &["rebase", "-r", &side_change, "-o", "@-"]);

    let st = e
        .call("jj.status", json!({"workspace_id": side_id}))
        .await?;
    assert_eq!(st["stale"], json!(true), "{st}");

    // Subscribing snapshots, which updates the stale working copy first.
    let sub = e
        .ctx
        .subscribe_local(
            client(),
            "jj.status",
            json!({"workspace_id": side_id}),
            None,
        )
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert_eq!(snap["stale"], json!(false), "{snap}");
    assert_eq!(snap["files"][0]["path"], json!("y.txt"), "{snap}");
    drop(sub);
    Ok(())
}

/// The daemon's recovery of a stale working copy keeps edits jj had not recorded before
/// another workspace rewrote its change; plain update-stale reverts them on disk.
#[tokio::test]
async fn recovering_a_stale_workspace_keeps_unrecorded_edits() -> anyhow::Result<()> {
    let (e, pid, _) = colocated().await?;
    let side = e.repo.with_file_name("myrepo-side");
    let side_id = add_workspace(&e, &pid, "paseo-side", &side).await?;
    write(&side.join("y.txt"), "recorded\n");
    jj(&side, &["util", "snapshot"]);
    write(&side.join("z.txt"), "unrecorded\n");
    let side_change = change_id(&side, "@");

    jj(&e.repo, &["new"]);
    jj(&e.repo, &["rebase", "-r", &side_change, "-o", "@-"]);

    let sub = e
        .ctx
        .subscribe_local(
            client(),
            "jj.status",
            json!({"workspace_id": side_id}),
            None,
        )
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    drop(sub);
    assert_eq!(snap["stale"], json!(false), "{snap}");
    assert_eq!(std::fs::read_to_string(side.join("z.txt"))?, "unrecorded\n");
    let files: Vec<&str> = snap["files"]
        .as_array()
        .map(|fs| fs.iter().filter_map(|f| f["path"].as_str()).collect())
        .unwrap_or_default();
    assert!(
        files.contains(&"y.txt") && files.contains(&"z.txt"),
        "{snap}"
    );
    assert_eq!(
        jj(
            &side,
            &["log", "--no-graph", "-r", "divergent()", "-T", "commit_id"]
        ),
        ""
    );
    Ok(())
}

#[tokio::test]
async fn rebase_reports_a_conflicted_ancestor_even_when_the_tip_is_clean() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    commit_file(&e.repo, "a.txt", "upstream\n", "upstream");
    let onto = change_id(&e.repo, "@-");
    jj(&e.repo, &["new", "@--"]);
    commit_file(&e.repo, "a.txt", "local\n", "local");
    let local = change_id(&e.repo, "@-");
    // The second patch agrees with upstream, so only the first patch conflicts.
    commit_file(&e.repo, "a.txt", "upstream\n", "converge");
    let main = change_id(&e.repo, "main");
    let result = e
        .call(
            "jj.change.rebase",
            json!({"workspace_id": wid, "onto": onto}),
        )
        .await;
    let st = e.call("jj.status", json!({"workspace_id": wid})).await?;
    assert_eq!(st["working_copy"]["conflict"], false, "{st}");
    assert_eq!(st["conflicts"][0]["change_id"], local, "{st}");
    let err = result.unwrap_err();
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains(&local[..8]), "{err:?}");
    let push = e
        .call("jj.git.push", json!({"workspace_id": wid}))
        .await
        .unwrap_err();
    assert_eq!(push.code, "conflict", "{push:?}");
    assert_eq!(change_id(&e.repo, "main"), main);
    Ok(())
}

#[tokio::test]
async fn conflicted_change_shows_in_status_and_its_diff_has_two_sides() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    commit_file(&e.repo, "f.txt", "l1\nl2\nl3\n", "base");
    commit_file(&e.repo, "f.txt", "l1\nLEFT\nl3\n", "left");
    jj(
        &e.repo,
        &["new", "description(exact:\"base\n\")", "-m", "right"],
    );
    write(&e.repo.join("f.txt"), "l1\nRIGHT\nl3\n");
    jj(&e.repo, &["new"]);
    let right = change_id(&e.repo, "description(exact:\"right\n\")");
    let left = change_id(&e.repo, "description(exact:\"left\n\")");
    let err = e
        .call(
            "jj.change.rebase",
            json!({"workspace_id": wid, "source": right, "onto": left}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "conflict", "{err:?}");
    assert!(err.message.contains(&right[..8]), "{err:?}");

    let st = e.call("jj.status", json!({"workspace_id": wid})).await?;
    // The empty `@` on top of `right` inherits its conflict: `@` first, then the stack.
    let at = st["working_copy"]["change_id"].clone();
    assert_eq!(
        st["conflicts"],
        json!([{"change_id": at, "paths": ["f.txt"]}, {"change_id": right, "paths": ["f.txt"]}]),
        "{st}"
    );
    assert_eq!(
        st["working_copy"]["working_copies"],
        json!([wid]),
        "Paseo ids, not jj names"
    );

    let diff = e
        .call("jj.diff", json!({"workspace_id": wid, "change_id": right}))
        .await?;
    let file = &diff["files"][0];
    assert_eq!(file["path"], json!("f.txt"), "{diff}");
    assert_eq!(file["conflicted"], json!(true), "{diff}");
    let sides = file["conflict"]["sides"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(sides.len(), 2, "{diff}");
    assert_eq!(sides[0]["text"], json!("LEFT\n"), "{diff}");
    assert_eq!(sides[1]["text"], json!("RIGHT\n"), "{diff}");
    assert!(
        sides[0]["label"]
            .as_str()
            .is_some_and(|l| l.contains("\"left\"")),
        "{diff}"
    );
    assert!(
        sides[1]["label"]
            .as_str()
            .is_some_and(|l| l.contains("\"right\"")),
        "{diff}"
    );
    Ok(())
}

#[tokio::test]
async fn push_a_bookmark_to_a_local_bare_remote() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let bare = tempfile::tempdir()?;
    let remote = bare.path().join("origin.git");
    let init = std::process::Command::new("git")
        .current_dir(bare.path())
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .output()?;
    anyhow::ensure!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    jj(
        &e.repo,
        &[
            "git",
            "remote",
            "add",
            "origin",
            remote.to_str().unwrap_or_default(),
        ],
    );

    write(&e.repo.join("b.txt"), "b\n");
    e.call(
        "jj.change.commit",
        json!({"workspace_id": wid, "message": "add b", "paths": ["b.txt"]}),
    )
    .await?;
    e.call(
        "jj.bookmark.set",
        json!({"workspace_id": wid, "name": "feat", "change_id": "@-"}),
    )
    .await?;

    let pushed = e
        .call(
            "jj.git.push",
            json!({"workspace_id": wid, "bookmark": "feat"}),
        )
        .await?;
    assert_eq!(pushed["bookmark"], json!("feat"), "{pushed}");
    let remote_head = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&remote)
        .args(["rev-parse", "refs/heads/feat"])
        .output()?;
    let head = String::from_utf8_lossy(&remote_head.stdout)
        .trim()
        .to_string();
    assert_eq!(pushed["commit_id"], json!(head), "{pushed}");
    Ok(())
}

/// The bookmark calls take names, whatever characters they hold.
#[tokio::test]
async fn bookmark_calls_take_any_branch_name() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    for name in [
        "fix/#123-login",
        "feat/c++",
        "user@host",
        "release,1",
        "a|b",
    ] {
        let to = format!("{name}-2");
        for (method, params) in [
            ("jj.bookmark.set", json!({"name": name})),
            ("jj.bookmark.rename", json!({"name": name, "to": to})),
        ] {
            let mut params = params;
            params["workspace_id"] = json!(wid);
            e.call(method, params)
                .await
                .map_err(|e| anyhow::anyhow!("{method} {name}: {}", e.message))?;
        }
        let params = json!({"workspace_id": wid, "name": to});
        e.call("jj.bookmark.delete", params).await?;
        let left = e.call("jj.bookmarks", json!({"workspace_id": wid})).await?;
        assert!(!left.to_string().contains("-2"), "{name}: {left}");
    }
    Ok(())
}

/// The shim's push guard holds for `jj.git.push` too: a sideways move of the trunk bookmark
/// is refused unless the caller asks for the rewrite.
#[tokio::test]
async fn push_refuses_moving_the_trunk_sideways_unless_asked() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let bare = tempfile::tempdir()?;
    let remote = bare.path().join("origin.git");
    let init = std::process::Command::new("git")
        .current_dir(bare.path())
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .output()?;
    anyhow::ensure!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    jj(
        &e.repo,
        &[
            "git",
            "remote",
            "add",
            "origin",
            remote.to_str().unwrap_or_default(),
        ],
    );
    commit_file(&e.repo, "a.txt", "a\n", "a");
    jj(&e.repo, &["bookmark", "set", "main", "-r", "@-"]);
    let push = json!({"workspace_id": wid, "bookmark": "main"});
    e.call("jj.git.push", push.clone()).await?;

    // A sibling of the pushed commit.
    jj(&e.repo, &["new", "main-"]);
    commit_file(&e.repo, "b.txt", "b\n", "b");
    jj(&e.repo, &["bookmark", "set", "main", "-r", "@-"]);
    let err = e
        .call("jj.git.push", push.clone())
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("the sideways push went through"))?;
    let msg = format!("{err:#}");
    assert!(msg.contains("main@origin (move sideways"), "{msg}");
    assert!(msg.contains("allow_rewrite: true"), "{msg}");

    let mut rewrite = push;
    rewrite["allow_rewrite"] = json!(true);
    e.call("jj.git.push", rewrite).await?;
    Ok(())
}

#[tokio::test]
async fn log_defaults_to_the_stack_and_its_trunk() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    commit_file(&e.repo, "f.txt", "x\n", "first");
    let log = e.call("jj.log", json!({"workspace_id": wid})).await?;
    let descriptions: Vec<&str> = log
        .as_array()
        .map(|cs| {
            cs.iter()
                .filter_map(|c| c["description"].as_str())
                .collect()
        })
        .unwrap_or_default();
    // @ (empty), the commit made here, the git commit it was colocated on,
    // then trunk(), which is the root when there is no remote.
    assert_eq!(descriptions, vec!["", "first\n", "init\n", ""], "{log}");
    Ok(())
}

#[tokio::test]
async fn a_directory_made_after_subscribing_is_watched_with_its_children() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "jj.status", json!({"workspace_id": wid}), None)
        .await?;
    // `mkdir -p` then a write deep inside: the nested dirs' own create
    // events happened before any watch on them existed.
    std::fs::create_dir_all(e.repo.join("src/deep/er"))?;
    write(&e.repo.join("src/deep/er/f.rs"), "fn f() {}\n");
    let delta = loop {
        let d = next_delta(&mut sub).await?;
        if d["files"].as_array().is_some_and(|f| !f.is_empty()) {
            break d;
        }
    };
    assert_eq!(
        delta["files"],
        json!([{"path": "src/deep/er/f.rs", "status": "added", "conflict": false}]),
        "{delta}"
    );
    // A later edit inside the new tree is seen too.
    write(&e.repo.join("src/deep/er/g.rs"), "fn g() {}\n");
    loop {
        let d = next_delta(&mut sub).await?;
        if d["files"].as_array().is_some_and(|f| f.len() == 2) {
            break;
        }
    }
    Ok(())
}

/// Descriptions of `trunk()..@`, newest first.
fn stack(dir: &Path) -> Vec<String> {
    jj(
        dir,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "trunk()..@",
            "-T",
            "description.first_line() ++ \"\\n\"",
        ],
    )
    .lines()
    .map(String::from)
    .collect()
}

#[tokio::test]
async fn change_methods_rewrite_the_stack() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let call = |m: &'static str, p: serde_json::Value| {
        let e = &e;
        let wid = wid.clone();
        async move {
            let mut p = p;
            p["workspace_id"] = json!(wid);
            e.call(m, p).await
        }
    };

    // commit with paths: only b.txt goes into the committed change, and the
    // new working copy keeps c.txt with no description.
    write(&e.repo.join("b.txt"), "b\n");
    write(&e.repo.join("c.txt"), "c\n");
    let c = call(
        "jj.change.commit",
        json!({"message": "add b", "paths": ["b.txt"]}),
    )
    .await?;
    assert_eq!(c["committed"]["description"], json!("add b\n"));
    assert_eq!(c["working_copy"]["description"], json!(""));
    let st = call("jj.status", json!({})).await?;
    assert_eq!(st["files"][0]["path"], json!("c.txt"), "{st}");
    let d = call("jj.change.describe", json!({"message": "wip"})).await?;
    assert_eq!(d["description"], json!("wip\n"));
    assert_eq!(stack(&e.repo), ["wip", "add b", "init"]);

    // split: c.txt into the first change, the rest stays in a second one.
    write(&e.repo.join("d.txt"), "d\n");
    let parts = call(
        "jj.change.split",
        json!({"paths": ["c.txt"], "message": "add c"}),
    )
    .await?;
    let descriptions: Vec<&str> = parts
        .as_array()
        .map(|cs| {
            cs.iter()
                .filter_map(|c| c["description"].as_str())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(descriptions, ["wip\n", "add c\n"], "{parts}");
    assert_eq!(stack(&e.repo), ["wip", "add c", "add b", "init"]);

    // squash the working copy's d.txt into "add c", keeping its description.
    call("jj.change.squash", json!({"paths": ["d.txt"]})).await?;
    let st = call("jj.status", json!({})).await?;
    assert_eq!(st["files"], json!([]), "{st}");
    // The emptied working copy is abandoned for a fresh, undescribed one.
    assert_eq!(stack(&e.repo), ["", "add c", "add b", "init"]);

    // new with insert_after: the inserted change becomes the working copy
    // (and jj drops the empty, undescribed one it leaves).
    let add_c = change_id(&e.repo, "description(exact:\"add c\n\")");
    let inserted = call(
        "jj.change.new",
        json!({"insert_after": "description(exact:\"add b\\n\")", "message": "between"}),
    )
    .await?;
    assert_eq!(stack(&e.repo), ["between", "add b", "init"]);
    // Edit "add c", then abandon the inserted change under it.
    let back = call("jj.change.edit", json!({"change_id": add_c})).await?;
    assert_eq!(back["change_id"], json!(add_c));
    assert_eq!(stack(&e.repo), ["add c", "between", "add b", "init"]);
    call(
        "jj.change.abandon",
        json!({"change_id": inserted["change_id"]}),
    )
    .await?;
    assert_eq!(stack(&e.repo), ["add c", "add b", "init"]);

    // restore: discard an edit in the working copy.
    write(&e.repo.join("b.txt"), "changed\n");
    jj(&e.repo, &["util", "snapshot"]);
    call("jj.change.restore", json!({"paths": ["b.txt"]})).await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("b.txt"))?, "b\n");

    // rebase -r: move "add c" (the working copy) onto "init".
    call(
        "jj.change.rebase",
        json!({"revision": "description(exact:\"add c\\n\")", "onto": "description(exact:\"init\\n\")"}),
    )
    .await?;
    assert_eq!(stack(&e.repo), ["add c", "init"]);
    assert_eq!(
        call("jj.change.rebase", json!({"source": "@", "branch": "@"}))
            .await
            .map_err(|e| e.code)
            .err()
            .as_deref(),
        Some("bad_request")
    );

    // A bad revset is the caller's mistake.
    assert_eq!(
        call("jj.log", json!({"revset": "nonsense(("}))
            .await
            .map_err(|e| e.code)
            .err()
            .as_deref(),
        Some("bad_request")
    );
    Ok(())
}

#[tokio::test]
async fn edit_is_refused_for_another_workspaces_working_copy() -> anyhow::Result<()> {
    let (e, pid, wid) = colocated().await?;
    let side = e.repo.with_file_name("myrepo-side");
    add_workspace(&e, &pid, "paseo-side", &side).await?;
    let side_change = change_id(&e.repo, "paseo-side@");
    let code = e
        .code(
            "jj.change.edit",
            json!({"workspace_id": wid, "change_id": side_change}),
        )
        .await;
    assert_eq!(code, "conflict");

    commit_file(&e.repo, "f.txt", "x\n", "mine");
    let mine = change_id(&e.repo, "@-");
    let at = e
        .call(
            "jj.change.edit",
            json!({"workspace_id": wid, "change_id": mine}),
        )
        .await?;
    assert_eq!(at["change_id"], json!(mine));
    Ok(())
}

#[tokio::test]
async fn resolving_a_conflict_takes_one_side() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    commit_file(&e.repo, "f.txt", "l1\nl2\nl3\n", "base");
    commit_file(&e.repo, "f.txt", "l1\nLEFT\nl3\n", "left");
    jj(
        &e.repo,
        &["new", "description(exact:\"base\n\")", "-m", "right"],
    );
    write(&e.repo.join("f.txt"), "l1\nRIGHT\nl3\n");
    jj(&e.repo, &["new"]);
    jj(
        &e.repo,
        &[
            "rebase",
            "-s",
            "description(exact:\"right\n\")",
            "-o",
            "description(exact:\"left\n\")",
        ],
    );
    let right = change_id(&e.repo, "description(exact:\"right\n\")");
    let resolved = e
        .call(
            "jj.conflict.resolve",
            json!({"workspace_id": wid, "change_id": right, "path": "f.txt", "take": "theirs"}),
        )
        .await?;
    assert_eq!(resolved["conflict"], json!(false), "{resolved}");
    let text = jj(
        &e.repo,
        &[
            "--ignore-working-copy",
            "file",
            "show",
            "-r",
            &right,
            "f.txt",
        ],
    );
    assert_eq!(text, "l1\nRIGHT\nl3\n");
    Ok(())
}

#[tokio::test]
async fn bookmarks_are_set_renamed_and_deleted() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    commit_file(&e.repo, "f.txt", "x\n", "first");
    let set = e
        .call(
            "jj.bookmark.set",
            json!({"workspace_id": wid, "name": "feat", "change_id": "@-"}),
        )
        .await?;
    assert_eq!(set["name"], json!("feat"));
    assert_eq!(set["change_id"], json!(change_id(&e.repo, "@-")));
    let renamed = e
        .call(
            "jj.bookmark.rename",
            json!({"workspace_id": wid, "name": "feat", "to": "feature"}),
        )
        .await?;
    assert_eq!(renamed["name"], json!("feature"));
    e.call(
        "jj.bookmark.delete",
        json!({"workspace_id": wid, "name": "feature"}),
    )
    .await?;
    let all = e.call("jj.bookmarks", json!({"workspace_id": wid})).await?;
    let names: Vec<&str> = all
        .as_array()
        .map(|b| b.iter().filter_map(|x| x["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(names, ["main"], "{all}");
    assert_eq!(
        e.code(
            "jj.bookmark.set",
            json!({"workspace_id": wid, "name": "-x"})
        )
        .await,
        "bad_request"
    );
    Ok(())
}

#[tokio::test]
async fn default_push_respects_workspace_kind_and_explicit_bookmarks() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let mut w = store::workspace(&e.ctx, &wid).await?;
    assert_eq!(super::default_bookmark(&w), "main");
    w.bookmark = Some("review".into());
    assert_eq!(super::default_bookmark(&w), "review");
    w.kind = paseo_protocol::types::WorkspaceKind::Added;
    assert_eq!(super::default_bookmark(&w), "review");
    w.bookmark = None;
    assert_eq!(super::default_bookmark(&w), "myrepo");
    Ok(())
}

#[tokio::test]
async fn default_push_sets_the_workspace_bookmark_on_the_top_change() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    let bare = tempfile::tempdir()?;
    let remote = bare.path().join("origin.git");
    let init = std::process::Command::new("git")
        .current_dir(bare.path())
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .output()?;
    anyhow::ensure!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    jj(
        &e.repo,
        &[
            "git",
            "remote",
            "add",
            "origin",
            remote.to_str().unwrap_or_default(),
        ],
    );
    commit_file(&e.repo, "f.txt", "x\n", "to push");
    let mut events = e.ctx.events.subscribe();
    let pushed = e.call("jj.git.push", json!({"workspace_id": wid})).await?;
    assert_eq!(pushed["bookmark"], json!("main"), "{pushed}");
    assert_eq!(
        pushed["commit_id"],
        json!(
            jj(
                &e.repo,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    "@-",
                    "-T",
                    "commit_id"
                ]
            )
            .trim()
        )
    );
    let ev = loop {
        let ev = events.recv().await?;
        if ev.kind == "jj.pushed" {
            break ev;
        }
    };
    assert_eq!(ev.data["workspace_id"], json!(wid));
    assert_eq!(ev.data["bookmark"], json!("main"));
    // `jj.git.fetch` is not exercised: jj's fetch needs git >= 2.42
    // (docs/jj.md decision 8), and the test hosts don't all have it yet.
    Ok(())
}

// ---------------------------------------------------------------- operations

/// Poll `jj.op.log` until `pred` holds for some entry; returns that entry.
async fn wait_for_op(
    e: &Env,
    wid: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> anyhow::Result<serde_json::Value> {
    for _ in 0..100 {
        let log = e.call("jj.op.log", json!({"workspace_id": wid})).await?;
        if let Some(op) = log.as_array().into_iter().flatten().find(|o| pred(o)) {
            return Ok(op.clone());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("no matching operation in jj.op.log")
}

fn file_at(dir: &Path, rev: &str, path: &str) -> String {
    jj(
        dir,
        &["--ignore-working-copy", "file", "show", "-r", rev, path],
    )
}

#[tokio::test]
async fn turn_end_labels_the_operation_with_the_workspace_files() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    write(&e.repo.join("a.txt"), "turn one\n");
    paseo_core::agent_api::record(
        &e.ctx,
        "agt_1",
        "agent.turn_finished",
        json!({"agent_id": "agt_1", "workspace_id": wid, "reason": "end_turn", "rev": 7}),
    )
    .await;
    let op = wait_for_op(&e, &wid, |o| o["kind"] == "turn").await?;
    assert_eq!(op["agent_id"], "agt_1", "{op}");
    // The turn's edit was snapshotted into the labelled operation.
    let at = jj(
        &e.repo,
        &[
            "--ignore-working-copy",
            "--at-op",
            op["id"].as_str().unwrap_or_default(),
            "file",
            "show",
            "-r",
            "@",
            "a.txt",
        ],
    );
    assert_eq!(at, "turn one\n");

    // agent.rewind {files} finds the last checkpoint at or before a rev.
    let found = e
        .call_as(
            paseo_core::Caller::Internal,
            "jj.op.turn_checkpoint",
            json!({"workspace_id": wid, "agent_id": "agt_1", "rev": 9}),
        )
        .await?;
    assert_eq!(found["op_id"], op["id"]);
    let none = e
        .call_as(
            paseo_core::Caller::Internal,
            "jj.op.turn_checkpoint",
            json!({"workspace_id": wid, "agent_id": "agt_1", "rev": 6}),
        )
        .await?;
    assert_eq!(none, json!({}));
    Ok(())
}

#[tokio::test]
async fn workspace_restore_leaves_other_workspaces_alone_and_before_undoes_it() -> anyhow::Result<()>
{
    let (e, pid, wid) = colocated().await?;
    let side = e.repo.parent().unwrap_or(&e.repo).join("side");
    let sid = add_workspace(&e, &pid, "paseo-side", &side).await?;

    write(&e.repo.join("a.txt"), "two\n");
    let cp = e
        .call("jj.op.label", json!({"workspace_id": wid, "label": "two"}))
        .await?;
    assert_eq!(cp["kind"], "manual", "{cp}");
    assert_eq!(cp["label"], "two", "{cp}");

    write(&e.repo.join("a.txt"), "three\n");
    commit_file(&side, "b.txt", "side work\n", "side change");
    let side_before = change_id(&side, "paseo-side@-");
    let side_commit = jj(
        &side,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "paseo-side@",
            "-T",
            "commit_id",
        ],
    );

    let r = e
        .call(
            "jj.op.restore",
            json!({"workspace_id": wid, "op_id": cp["id"]}),
        )
        .await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "two\n");
    // The work after the checkpoint is kept as a change under the restore.
    assert_eq!(file_at(&e.repo, "@-", "a.txt"), "three\n");
    // The other workspace didn't move.
    assert_eq!(change_id(&side, "paseo-side@-"), side_before);
    assert_eq!(
        jj(
            &side,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                "paseo-side@",
                "-T",
                "commit_id"
            ]
        ),
        side_commit
    );
    assert_eq!(std::fs::read_to_string(side.join("b.txt"))?, "side work\n");
    assert_ne!(r["op"]["id"], r["before"]["id"]);

    // Restoring `before` brings the files back.
    e.call(
        "jj.op.restore",
        json!({"workspace_id": wid, "op_id": r["before"]["id"]}),
    )
    .await?;
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt"))?, "three\n");

    // The workspace-scope log has its own operations, not the side's.
    let log = e.call("jj.op.log", json!({"workspace_id": wid})).await?;
    let names: Vec<&str> = log
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["workspace_name"].as_str())
        .collect();
    assert!(names.iter().all(|n| *n == "default"), "{names:?}");
    assert!(
        log.as_array()
            .is_some_and(|l| l.iter().any(|o| o["id"] == cp["id"]))
    );
    let side_log = e.call("jj.op.log", json!({"workspace_id": sid})).await?;
    assert!(
        side_log.as_array().is_some_and(|l| !l.is_empty() && l.iter().all(|o| o["workspace_name"] == "paseo-side")),
        "{side_log}"
    );
    Ok(())
}

#[tokio::test]
async fn repo_restore_refuses_while_other_workspaces_or_bookmarks_moved() -> anyhow::Result<()> {
    let (e, pid, wid) = colocated().await?;
    let side = e.repo.parent().unwrap_or(&e.repo).join("side");
    let sid = add_workspace(&e, &pid, "paseo-side", &side).await?;
    let cp = e.call("jj.op.label", json!({"workspace_id": wid})).await?;

    commit_file(&side, "b.txt", "side work\n", "side change");
    jj(&e.repo, &["bookmark", "create", "feat", "-r", "@"]);

    let err = e
        .call(
            "jj.op.restore",
            json!({"workspace_id": wid, "op_id": cp["id"], "scope": "repo"}),
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("repo restore was not refused"))?;
    assert_eq!(err.code, "conflict", "{err:?}");
    assert_eq!(
        err.data,
        Some(json!({"workspaces": [sid], "bookmarks": ["feat"]})),
        "{err:?}"
    );
    assert!(jj(&e.repo, &["--ignore-working-copy", "bookmark", "list"]).contains("feat"));

    e.call(
        "jj.op.restore",
        json!({"workspace_id": wid, "op_id": cp["id"], "scope": "repo", "force": true}),
    )
    .await?;
    assert!(!jj(&e.repo, &["--ignore-working-copy", "bookmark", "list"]).contains("feat"));
    Ok(())
}

#[tokio::test]
async fn revert_undoes_one_operation_and_keeps_later_ones() -> anyhow::Result<()> {
    let (e, _, wid) = colocated().await?;
    jj(&e.repo, &["describe", "-m", "first"]);
    let described = op_id(&e.repo);
    jj(&e.repo, &["bookmark", "create", "keep", "-r", "@"]);

    let r = e
        .call(
            "jj.op.revert",
            json!({"workspace_id": wid, "op_id": described}),
        )
        .await?;
    assert_eq!(r["op"]["id"], json!(op_id(&e.repo)));
    let desc = jj(
        &e.repo,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "description",
        ],
    );
    assert_eq!(desc, "");
    assert!(jj(&e.repo, &["--ignore-working-copy", "bookmark", "list"]).contains("keep"));

    assert_eq!(
        e.code(
            "jj.op.revert",
            json!({"workspace_id": wid, "op_id": "ffffffffffff"})
        )
        .await,
        "not_found"
    );
    assert_eq!(
        e.code("jj.op.revert", json!({"workspace_id": wid, "op_id": "@-"}))
            .await,
        "bad_request"
    );
    Ok(())
}

#[tokio::test]
async fn ops_topic_upserts_new_and_relabelled_operations() -> anyhow::Result<()> {
    let (e, pid, wid) = colocated().await?;
    let mut sub = e
        .ctx
        .subscribe_local(client(), "jj.ops", json!({"project_id": pid}), None)
        .await?;
    let snap = sub.snapshot.clone().unwrap_or_default();
    assert!(snap.as_array().is_some_and(|a| !a.is_empty()), "{snap}");

    jj(&e.repo, &["describe", "-m", "from a terminal"]);
    let head = op_id(&e.repo);
    let mut seen = false;
    for _ in 0..10 {
        let d = next_delta(&mut sub).await?;
        if d["op"] == "upsert" && d["item"]["id"] == json!(head) {
            seen = true;
            break;
        }
    }
    assert!(seen, "no upsert for the terminal's operation");

    let cp = e
        .call("jj.op.label", json!({"workspace_id": wid, "label": "mark"}))
        .await?;
    e.call("jj.op.unlabel", json!({"op_id": cp["id"]})).await?;
    let mut labels = vec![];
    for _ in 0..10 {
        let d = next_delta(&mut sub).await?;
        if d["item"]["id"] == cp["id"] {
            labels.push(d["item"]["label"].clone());
            if labels.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(labels, vec![json!("mark"), serde_json::Value::Null]);
    assert_eq!(
        e.code("jj.op.unlabel", json!({"op_id": cp["id"]})).await,
        "not_found"
    );
    Ok(())
}
