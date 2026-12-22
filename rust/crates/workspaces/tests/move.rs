//! `workspace.move` between two in-process hosts in one cluster, with real
//! jj repositories (colocated with git) in temp dirs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use paseo_core::Permission;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, SubEvent};
use serde_json::{Value, json};

struct Host {
    dir: tempfile::TempDir,
    ctx: Ctx,
    url: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.ctx.cancel.cancel();
    }
}

fn client() -> Caller {
    Caller::client("test")
}

impl Host {
    async fn new(name: &str) -> anyhow::Result<Host> {
        Host::with(name, |_| {}).await
    }

    /// `extra` registers more methods (stand-ins for other crates).
    async fn with(name: &str, extra: impl FnOnce(&mut Registry)) -> anyhow::Result<Host> {
        let dir = tempfile::tempdir()?;
        let mut config = Config::load(dir.path())?;
        config.host_name = Some(name.into());
        config.server.listen = "127.0.0.1:0".into();
        let section: toml::Value = toml::from_str(&format!(
            "clone_root = {:?}\nworktree_root = {:?}\n",
            dir.path().join("code").to_string_lossy(),
            dir.path().join("worktrees").to_string_lossy(),
        ))?;
        config.sections.insert("workspaces".into(), section);
        let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        paseo_cluster::init(&ctx, &mut reg).await?;
        paseo_workspaces::init(&ctx, &mut reg).await?;
        extra(&mut reg);
        ctx.install_registry(reg);
        paseo_cluster::start(&ctx).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/ws", listener.local_addr()?);
        tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
        Ok(Host { dir, ctx, url })
    }

    fn id(&self) -> String {
        self.ctx.host_id.clone()
    }

    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.ctx
            .call_local(client(), method, params, None, None)
            .await
    }
}

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `jj` in `dir`, as a user with a name and email.
fn jj(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("jj")
        .args([
            "--no-pager",
            "--color",
            "never",
            "--config",
            "user.name=Test",
            "--config",
            "user.email=t@example.com",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("jj {args:?}: {e}"));
    assert!(
        out.status.success(),
        "jj {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `change_id commit_id` of each change in `revset`, newest first.
fn changes(dir: &Path, revset: &str) -> String {
    jj(
        dir,
        &[
            "log",
            "--no-graph",
            "--ignore-working-copy",
            "-r",
            revset,
            "-T",
            r#"change_id ++ " " ++ commit_id ++ "\n""#,
        ],
    )
}

fn write(path: &Path, text: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).ok();
    }
    std::fs::write(path, text).unwrap_or_else(|e| panic!("write {path:?}: {e}"));
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

async fn eventually<F, Fut>(what: &str, mut check: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if check().await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("timed out waiting for {what}")
}

/// A and B in one cluster, both seeing each other.
async fn pair() -> anyhow::Result<(Host, Host)> {
    join(Host::new("alpha").await?, Host::new("beta").await?).await
}

async fn join(a: Host, b: Host) -> anyhow::Result<(Host, Host)> {
    a.call("cluster.create", json!({"name": "home", "address": a.url}))
        .await?;
    let code = a.call("cluster.invite", Value::Null).await?["code"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    b.call("cluster.join", json!({"code": code, "self_address": b.url}))
        .await?;
    for h in [&a, &b] {
        eventually("both hosts reachable", || async {
            h.call("host.list", Value::Null)
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .is_some_and(|l| l.len() == 2 && l.iter().all(|h| h["reachable"] == json!(true)))
        })
        .await?;
    }
    Ok((a, b))
}

/// Collects every `clone` progress state for `clone_id` on `h`.
async fn watch_clone(h: &Host, clone_id: &str) -> anyhow::Result<Arc<Mutex<Vec<Value>>>> {
    let sub = h
        .ctx
        .subscribe_local(client(), "clone", json!({"clone_id": clone_id}), None)
        .await?;
    let seen = Arc::new(Mutex::new(vec![sub.snapshot.unwrap_or_default()]));
    let s = seen.clone();
    let mut events = sub.events;
    tokio::spawn(async move {
        while let Some(SubEvent::Delta { delta, .. }) = events.next().await {
            if let Ok(mut v) = s.lock() {
                v.push(delta);
            }
        }
    });
    Ok(seen)
}

fn states(seen: &Mutex<Vec<Value>>) -> Vec<Value> {
    seen.lock().map(|v| v.clone()).unwrap_or_default()
}

/// A bare remote with `main` (`a.txt`, `gone.txt`, `.gitignore`), cloned
/// on `h` as a jj project; returns (remote path, project).
async fn project_on(h: &Host) -> anyhow::Result<(String, Value)> {
    let remote = h.dir.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    sh(&remote, &["init", "-q", "--bare"]);
    let seed = h.dir.path().join("seed");
    std::fs::create_dir_all(&seed)?;
    sh(&seed, &["init", "-q"]);
    write(&seed.join("a.txt"), "one\n");
    write(&seed.join("gone.txt"), "bye\n");
    write(&seed.join(".gitignore"), "ignored/\n");
    sh(&seed, &["add", "-A"]);
    sh(&seed, &["commit", "-q", "-m", "init"]);
    let remote_s = remote.to_string_lossy().into_owned();
    sh(&seed, &["push", "-q", &remote_s, "main"]);
    let opened = h
        .call(
            "project.clone",
            json!({"url": remote_s, "dir": h.dir.path().join("code/repo").to_string_lossy()}),
        )
        .await?;
    Ok((remote_s, opened))
}

#[tokio::test]
async fn a_workspace_moves_to_another_host() -> anyhow::Result<()> {
    let (a, b) = pair().await?;

    // A clones the shared remote and starts a workspace on trunk.
    let (remote_s, opened) = project_on(&a).await?;
    let clone_a = PathBuf::from(opened["project"]["path"].as_str().unwrap_or_default());
    let pid = opened["project"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let key = opened["project"]["remote"].clone();
    assert!(key.is_string(), "{opened}");

    let w = a
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "feat/move", "title": "Moving"}),
        )
        .await?;
    let wdir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    // A change only A has, then work in @ of every kind, which no jj
    // command has seen yet (the move snapshots it).
    write(&wdir.join("committed.txt"), "local commit\n");
    jj(&wdir, &["commit", "-m", "local"]);
    jj(&wdir, &["bookmark", "set", "feat/move", "-r", "@-"]);
    write(&wdir.join("a.txt"), "one\nmodified\n");
    write(&wdir.join("new/untracked.txt"), "untracked\n");
    write(&wdir.join("ignored/secret.txt"), "stays\n");
    std::fs::remove_file(wdir.join("gone.txt"))?;

    // Moving to oneself is refused, whether the host is named by id or name.
    for to in [a.id(), "alpha".to_string(), "local".to_string()] {
        let own = a
            .call(
                "workspace.move",
                json!({"workspace": w["id"], "to_host": to}),
            )
            .await;
        let err = own.expect_err("move to the local host");
        assert_eq!(err.code, "bad_request", "{to}: {}", err.message);
        assert!(
            err.message.contains("already on this host"),
            "{to}: {}",
            err.message
        );
    }

    let seen = watch_clone(&b, "mv1").await?;
    let moved = a
        .call(
            "workspace.move",
            json!({
                "workspace": w["id"],
                "to_host": b.id(),
                "clone_id": "mv1",
            }),
        )
        .await?;
    // The move snapshotted A's working copy; this is what travelled.
    let stack = changes(&wdir, "trunk()..@");
    assert_eq!(stack.lines().count(), 2, "{stack}");
    let diff_a = jj(&wdir, &["diff", "--summary", "--ignore-working-copy"]);
    assert_eq!(moved["host"], json!(b.id()));
    assert_eq!(moved["cloned"], json!(true), "{moved}");
    assert_eq!(moved["carried"], json!(true));
    assert_eq!(moved["source_archived"], json!(false));
    assert_eq!(moved["workspace"]["bookmark"], json!("feat/move"));
    assert_eq!(moved["workspace"]["title"], json!("Moving"));
    assert_eq!(moved["project"]["remote"], key);

    // B has the same changes, same change ids and commits, with the moved
    // `@` as its working copy and the bookmark where A had it.
    let bdir = PathBuf::from(moved["workspace"]["path"].as_str().unwrap_or_default());
    assert!(bdir.starts_with(b.dir.path().canonicalize()?), "{bdir:?}");
    assert_eq!(changes(&bdir, "trunk()..@"), stack);
    assert_eq!(changes(&bdir, "feat/move"), changes(&wdir, "@-"));
    assert_eq!(
        jj(&bdir, &["diff", "--summary", "--ignore-working-copy"]),
        diff_a
    );
    assert_eq!(read(&bdir.join("committed.txt")), "local commit\n");
    assert_eq!(read(&bdir.join("a.txt")), "one\nmodified\n");
    assert_eq!(read(&bdir.join("new/untracked.txt")), "untracked\n");
    assert!(!bdir.join("gone.txt").exists());
    assert!(!bdir.join("ignored").exists(), "ignored files stay behind");
    // A snapshot on B finds nothing new: the files on disk are `@`.
    jj(&bdir, &["util", "snapshot"]);
    assert_eq!(changes(&bdir, "@"), changes(&wdir, "@"));
    // The source keeps its work; temporary refs and bookmarks are gone on
    // both sides.
    assert_eq!(read(&wdir.join("a.txt")), "one\nmodified\n");
    let bclone = PathBuf::from(moved["project"]["path"].as_str().unwrap_or_default());
    eventually("temporary refs removed", || async {
        sh(&clone_a, &["for-each-ref", "refs/paseo/move"]).is_empty()
            && sh(
                &bclone,
                &["for-each-ref", "refs/paseo/move", "refs/heads/paseo-move-*"],
            )
            .is_empty()
            && !jj(&bclone, &["bookmark", "list", "--ignore-working-copy"]).contains("paseo-move")
    })
    .await?;

    // Progress went to the `clone` topic and ended done.
    eventually("clone progress done", || async {
        states(&seen)
            .last()
            .is_some_and(|s| s["state"] == json!("done"))
    })
    .await?;
    assert!(
        states(&seen)
            .iter()
            .any(|s| s["phase"] == json!("Receiving bundle")),
        "{:?}",
        states(&seen)
    );

    // B finds the project by its remote; a local path is kept verbatim
    // apart from a trailing slash.
    let found = b
        .call("project.list", json!({"remote": format!("{remote_s}/")}))
        .await?;
    assert_eq!(found.as_array().map(Vec::len), Some(1), "{found}");

    // A second workspace moves into the same project, addressed through B
    // with a host-qualified id; the source is archived.
    let w2 = a
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": "feat/second"}),
        )
        .await?;
    let w2dir = PathBuf::from(w2["path"].as_str().unwrap_or_default());
    write(&w2dir.join("second.txt"), "2\n");
    jj(&w2dir, &["commit", "-m", "second"]);
    let stack2 = changes(&w2dir, "trunk()..@");
    let qualified = format!("{}/{}", a.id(), w2["id"].as_str().unwrap_or_default());
    let moved2 = b
        .call(
            "workspace.move",
            json!({
                "workspace": qualified,
                "to_host": b.id(),
                "archive_source": true,
            }),
        )
        .await?;
    assert_eq!(moved2["cloned"], json!(false), "{moved2}");
    assert_eq!(moved2["carried"], json!(false), "@ was empty");
    assert_eq!(moved2["source_archived"], json!(true));
    assert_eq!(moved2["project"]["id"], moved["project"]["id"]);
    let b2dir = PathBuf::from(moved2["workspace"]["path"].as_str().unwrap_or_default());
    assert_eq!(changes(&b2dir, "trunk()..@"), stack2);
    assert_eq!(read(&b2dir.join("second.txt")), "2\n");
    let archived = a.call("workspace.list", json!({"archived": true})).await?;
    assert!(
        archived
            .as_array()
            .is_some_and(|l| l.iter().any(|x| x["id"] == w2["id"])),
        "{archived}"
    );

    // The first workspace again, to B by name. B already has its `@` as the
    // first moved workspace's working copy, so the new one starts on top of
    // it instead of sharing it, under a new bookmark.
    let again = a
        .call(
            "workspace.move",
            json!({"workspace": w["id"], "to_host": "beta"}),
        )
        .await?;
    assert_eq!(again["host"], json!(b.id()));
    assert_eq!(
        again["workspace"]["bookmark"],
        json!("feat/move-1"),
        "{again}"
    );
    let b3dir = PathBuf::from(again["workspace"]["path"].as_str().unwrap_or_default());
    assert_eq!(changes(&b3dir, "@-"), changes(&wdir, "@"));
    assert_eq!(changes(&bdir, "@"), changes(&wdir, "@"));
    Ok(())
}

/// A target that lacks the commits trunk has on the source gets the full
/// bundle: here trunk moved after the target cloned.
#[tokio::test]
async fn a_thin_bundle_falls_back_to_the_full_history() -> anyhow::Result<()> {
    let (a, b) = pair().await?;
    let (remote_s, opened) = project_on(&a).await?;
    let on_b = b
        .call(
            "project.clone",
            json!({"url": remote_s, "dir": b.dir.path().join("code/repo").to_string_lossy()}),
        )
        .await?;
    let clone_b = PathBuf::from(on_b["project"]["path"].as_str().unwrap_or_default());
    let clone_a = PathBuf::from(opened["project"]["path"].as_str().unwrap_or_default());
    write(&clone_a.join("new-trunk.txt"), "after B cloned\n");
    jj(&clone_a, &["commit", "-m", "trunk moves"]);
    jj(&clone_a, &["bookmark", "track", "main@origin"]);
    jj(&clone_a, &["bookmark", "set", "main", "-r", "@-"]);
    jj(&clone_a, &["git", "push", "-b", "main"]);
    let trunk = changes(&clone_a, "trunk()");
    let w = a
        .call(
            "workspace.create",
            json!({"project_id": opened["project"]["id"], "bookmark": "feat/thin"}),
        )
        .await?;
    let wdir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    write(&wdir.join("work.txt"), "wip\n");
    assert_ne!(changes(&clone_b, "trunk()"), trunk, "B has the new trunk");

    let moved = a
        .call(
            "workspace.move",
            json!({"workspace": w["id"], "to_host": b.id()}),
        )
        .await?;
    assert_eq!(moved["cloned"], json!(false), "{moved}");
    let bdir = PathBuf::from(moved["workspace"]["path"].as_str().unwrap_or_default());
    assert_eq!(changes(&bdir, "@"), changes(&wdir, "@"));
    assert_eq!(changes(&bdir, "@-"), trunk);
    assert_eq!(read(&bdir.join("new-trunk.txt")), "after B cloned\n");
    assert_eq!(read(&bdir.join("work.txt")), "wip\n");
    Ok(())
}

/// `workspace.move.receive` takes the move id, commit and bookmark from its
/// peer: each is checked before it reaches a path, a ref, a revset or a
/// refspec.
#[tokio::test]
async fn receive_rejects_a_bad_move_id_commit_or_bookmark() -> anyhow::Result<()> {
    let h = Host::new("target").await?;
    let missing = h.dir.path().join("no-such-repo");
    let good = "0123456789abcdef0123456789abcdef01234567";
    let params = |move_id: &str, commit: &str, bookmark: &str| {
        json!({
            "source_host": "hst_0123456789abcdef",
            "move_id": move_id,
            "remote_url": missing.to_string_lossy(),
            "remote": "example.com/o/r",
            "commit": commit,
            "bookmark": bookmark,
            "bookmark_commit": commit,
            "title": "t",
        })
    };
    let bad = [
        ("../../escape", good, "main"),
        ("mov_0123456789abcdef/../x", good, "main"),
        ("mov_0123", good, "main"),
        ("mov_0123456789ABCDEF", good, "main"),
        ("mov_0123456789abcdef", "HEAD", "main"),
        ("mov_0123456789abcdef", "trunk()", "main"),
        (
            "mov_0123456789abcdef",
            "0123456789ABCDEF0123456789abcdef01234567",
            "main",
        ),
        ("mov_0123456789abcdef", "-x", "main"),
        ("mov_0123456789abcdef", good, "a:b"),
        ("mov_0123456789abcdef", good, "-x"),
        ("mov_0123456789abcdef", good, "a..b"),
        ("mov_0123456789abcdef", good, "a@{1}"),
        ("mov_0123456789abcdef", good, "x\") | all() | (\""),
        ("mov_0123456789abcdef", good, ""),
    ];
    for (move_id, commit, bookmark) in bad {
        let err = h
            .ctx
            .call_local(
                Caller::Internal,
                "workspace.move.receive",
                params(move_id, commit, bookmark),
                None,
                None,
            )
            .await
            .expect_err(&format!("{move_id:?} {commit:?} {bookmark:?} accepted"));
        assert_eq!(
            err.code, "bad_request",
            "{move_id:?} {commit:?} {bookmark:?}: {}",
            err.message
        );
    }
    assert!(!h.dir.path().join("moves").exists());
    // A well-formed one gets past the checks (and fails later: no repo).
    let err = h
        .ctx
        .call_local(
            Caller::Internal,
            "workspace.move.receive",
            params("mov_0123456789abcdef", good, "feature/x"),
            None,
            None,
        )
        .await
        .expect_err("cloned a missing repo");
    assert_ne!(err.code, "bad_request", "{}", err.message);
    Ok(())
}

/// Stand-in agents for `workspace.move {agents: "handoff"}`: `agent.list`
/// returns `list`, `agent.handoff` records its params.
#[derive(Default)]
struct FakeAgents {
    list: Mutex<Vec<Value>>,
    handoffs: Mutex<Vec<Value>>,
}

fn fake_agent(id: &str, ws: &str, status: &str) -> Value {
    json!({
        "id": id, "workspace_id": ws, "provider": "claude", "title": format!("Agent {id}"),
        "status": status, "model": "opus", "capabilities": [], "archived": false,
        "created_at": 0, "updated_at": 0,
    })
}

fn register_fake_agents(reg: &mut Registry, fake: Arc<FakeAgents>) {
    let f = fake.clone();
    reg.method(
        "agent.list",
        MethodOpts::agent("test").permission(Permission::WorkspaceRead),
        move |_req, p: Value| {
            let f = f.clone();
            async move {
                let ws = p["workspace_id"].clone();
                let all = f.list.lock().map(|l| l.clone()).unwrap_or_default();
                ApiResult::Ok(
                    all.into_iter()
                        .filter(|a| a["workspace_id"] == ws)
                        .collect::<Vec<_>>(),
                )
            }
        },
    );
    reg.method(
        "agent.handoff",
        MethodOpts::agent("test").permission(Permission::WorkspaceWrite),
        move |_req, p: Value| {
            let f = fake.clone();
            async move {
                if p["id"] == json!("agt_broken") {
                    return Err(ApiError::internal("provider is gone"));
                }
                let new = format!("{}_new", p["id"].as_str().unwrap_or_default());
                if let Ok(mut h) = f.handoffs.lock() {
                    h.push(p);
                }
                ApiResult::Ok(json!({"id": new}))
            }
        },
    );
}

#[tokio::test]
async fn agents_are_handed_off_with_the_workspace() -> anyhow::Result<()> {
    let fake = Arc::new(FakeAgents::default());
    let f = fake.clone();
    let (a, b) = join(
        Host::with("alpha", move |reg| register_fake_agents(reg, f)).await?,
        Host::new("beta").await?,
    )
    .await?;

    let (_, opened) = project_on(&a).await?;
    let w = a
        .call(
            "workspace.create",
            json!({"project_id": opened["project"]["id"], "bookmark": "feat/agents"}),
        )
        .await?;
    let ws = w["id"].as_str().unwrap_or_default().to_string();

    // A running agent (or one waiting on a permission) refuses the move,
    // before anything reaches B, and the error names it.
    if let Ok(mut l) = fake.list.lock() {
        *l = vec![
            fake_agent("agt_idle", &ws, "idle"),
            fake_agent("agt_busy", &ws, "running"),
            fake_agent("agt_ask", &ws, "blocked"),
            fake_agent("agt_other", "wks_elsewhere", "running"),
        ];
    }
    let err = a
        .call(
            "workspace.move",
            json!({"workspace": ws, "to_host": b.id(), "agents": "handoff"}),
        )
        .await
        .expect_err("moved with a running agent");
    assert_eq!(err.code, "conflict", "{}", err.message);
    assert!(err.message.contains("agt_busy"), "{}", err.message);
    assert!(err.message.contains("agt_ask"), "{}", err.message);
    assert!(!err.message.contains("agt_idle"), "{}", err.message);
    assert!(!err.message.contains("agt_other"), "{}", err.message);
    assert!(
        b.call("workspace.list", json!({}))
            .await?
            .as_array()
            .is_some_and(|l| l.iter().all(|x| x["bookmark"] != json!("feat/agents"))),
        "B got the workspace"
    );

    // With every agent idle, each is handed off to the moved workspace on B;
    // a failed handoff is reported, the move still stands.
    if let Ok(mut l) = fake.list.lock() {
        *l = vec![
            fake_agent("agt_idle", &ws, "idle"),
            fake_agent("agt_err", &ws, "error"),
            fake_agent("agt_broken", &ws, "idle"),
        ];
    }
    let moved = a
        .call(
            "workspace.move",
            json!({"workspace": ws, "to_host": b.id(), "agents": "handoff"}),
        )
        .await?;
    let target_ws = moved["workspace"]["id"].clone();
    let calls = fake.handoffs.lock().map(|h| h.clone()).unwrap_or_default();
    assert_eq!(calls.len(), 2, "{calls:?}");
    for (c, id) in calls.iter().zip(["agt_idle", "agt_err"]) {
        assert_eq!(c["id"], json!(id));
        assert_eq!(c["to"], json!({"host": b.id(), "workspace_id": target_ws}));
        assert_eq!(c["mode"], json!("full"));
    }
    assert_eq!(
        moved["agents"],
        json!([
            {"id": "agt_idle", "to": format!("{}/agt_idle_new", b.id())},
            {"id": "agt_err", "to": format!("{}/agt_err_new", b.id())},
            {"id": "agt_broken", "error": "provider is gone"},
        ]),
        "{moved}"
    );

    // The default leaves agents alone, running or not.
    fake.handoffs.lock().map(|mut h| h.clear()).ok();
    if let Ok(mut l) = fake.list.lock() {
        *l = vec![fake_agent("agt_busy", &ws, "running")];
    }
    let again = a
        .call(
            "workspace.move",
            json!({"workspace": ws, "to_host": b.id()}),
        )
        .await?;
    assert!(again.get("agents").is_none(), "{again}");
    assert!(fake.handoffs.lock().map(|h| h.is_empty()).unwrap_or(false));
    Ok(())
}

/// A workspace on A's `pid` project with one commit on `bookmark`, pushed
/// to A's remote so the bookmark tracks it. Returns (workspace id, path).
async fn pushed_workspace(
    a: &Host,
    pid: &str,
    bookmark: &str,
) -> anyhow::Result<(String, PathBuf)> {
    let w = a
        .call(
            "workspace.create",
            json!({"project_id": pid, "bookmark": bookmark, "title": bookmark}),
        )
        .await?;
    let wdir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    write(&wdir.join(format!("{bookmark}.txt")), "work\n");
    jj(&wdir, &["commit", "-m", bookmark]);
    jj(&wdir, &["bookmark", "set", bookmark, "-r", "@-"]);
    jj(
        &wdir,
        &["git", "push", "--remote", "origin", "--bookmark", bookmark],
    );
    Ok((w["id"].as_str().unwrap_or_default().to_string(), wdir))
}

#[tokio::test]
async fn move_matches_the_checkout_by_remote_then_by_root() -> anyhow::Result<()> {
    let (a, b) = pair().await?;
    let (remote_s, opened) = project_on(&a).await?;
    let pid = opened["project"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    // B's checkout of a mirror: the same history under another remote, so
    // the same root and no shared remote with A.
    let mirror_s = b
        .dir
        .path()
        .join("mirror.git")
        .to_string_lossy()
        .into_owned();
    sh(
        b.dir.path(),
        &["clone", "-q", "--bare", &remote_s, &mirror_s],
    );
    let mirror = b
        .call(
            "project.clone",
            json!({"url": mirror_s, "dir": b.dir.path().join("code/mirror").to_string_lossy()}),
        )
        .await?;
    let mirror_pid = mirror["project"]["id"].clone();
    let mirror_dir = PathBuf::from(mirror["project"]["path"].as_str().unwrap_or_default());

    // Only the mirror has A's root: the move finds it, without cloning.
    let (w1, _) = pushed_workspace(&a, &pid, "feat/one").await?;
    let moved = a
        .call(
            "workspace.move",
            json!({"workspace": w1, "to_host": b.id(), "clone_id": "mv-root"}),
        )
        .await?;
    assert_eq!(moved["cloned"], json!(false), "{moved}");
    assert_eq!(moved["project"]["id"], mirror_pid, "{moved}");

    // Then a checkout with A's remote appears: it wins over the mirror, even
    // though the mirror is the older one.
    let same = b
        .call(
            "project.clone",
            json!({"url": remote_s, "dir": b.dir.path().join("code/same").to_string_lossy()}),
        )
        .await?;
    let same_pid = same["project"]["id"].clone();
    let (w2, _) = pushed_workspace(&a, &pid, "feat/two").await?;
    let moved2 = a
        .call(
            "workspace.move",
            json!({"workspace": w2, "to_host": b.id(), "clone_id": "mv-remote"}),
        )
        .await?;
    assert_eq!(moved2["cloned"], json!(false), "{moved2}");
    assert_eq!(moved2["project"]["id"], same_pid, "{moved2}");
    drop(mirror_dir);
    Ok(())
}

#[tokio::test]
async fn move_adds_the_missing_remote_and_keeps_the_push_target() -> anyhow::Result<()> {
    let (a, b) = pair().await?;
    let (remote_s, opened) = project_on(&a).await?;
    let pid = opened["project"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mirror_s = b
        .dir
        .path()
        .join("mirror.git")
        .to_string_lossy()
        .into_owned();
    sh(
        b.dir.path(),
        &["clone", "-q", "--bare", &remote_s, &mirror_s],
    );
    let mirror = b
        .call(
            "project.clone",
            json!({"url": mirror_s, "dir": b.dir.path().join("code/mirror").to_string_lossy()}),
        )
        .await?;
    let mirror_dir = PathBuf::from(mirror["project"]["path"].as_str().unwrap_or_default());
    // The mirror's own remote is named `origin` too, so A's remote gets a new name.
    let (w1, _) = pushed_workspace(&a, &pid, "feat/push").await?;
    let moved = a
        .call(
            "workspace.move",
            json!({"workspace": w1, "to_host": b.id(), "clone_id": "mv-push"}),
        )
        .await?;
    let remotes = jj(&mirror_dir, &["git", "remote", "list"]);
    let added = remotes
        .lines()
        .find(|l| l.ends_with(&remote_s) && !l.starts_with("origin "))
        .unwrap_or_default()
        .to_string();
    assert!(added.starts_with("origin-"), "{remotes}");
    // The moved bookmark tracks the remote A pushed it to, not the mirror's origin.
    let target = jj(
        &mirror_dir,
        &[
            "bookmark",
            "list",
            "--tracked",
            "-T",
            r#"if(remote, remote ++ "\n", "")"#,
            "exact:\"feat/push\"",
        ],
    );
    let added_name = added.split_whitespace().next().unwrap_or_default();
    assert_eq!(target.trim(), added_name, "{moved}");
    Ok(())
}
