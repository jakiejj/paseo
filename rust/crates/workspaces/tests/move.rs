//! `workspace.move` between two in-process hosts in one cluster, with real
//! git repositories in temp dirs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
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
    Caller::Client {
        name: "test".into(),
    }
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

#[tokio::test]
#[ignore = "moves a git branch; docs/jj.md chunk 8 moves trunk()..@ instead"]
async fn a_workspace_moves_to_another_host() -> anyhow::Result<()> {
    let (a, b) = pair().await?;

    // A shared remote with `main`; A clones it and branches off.
    let remote = a.dir.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    sh(&remote, &["init", "-q", "--bare"]);
    let seed = a.dir.path().join("seed");
    std::fs::create_dir_all(&seed)?;
    sh(&seed, &["init", "-q"]);
    write(&seed.join("a.txt"), "one\n");
    write(&seed.join("gone.txt"), "bye\n");
    write(&seed.join(".gitignore"), "ignored/\n");
    sh(&seed, &["add", "-A"]);
    sh(&seed, &["commit", "-q", "-m", "init"]);
    let remote_s = remote.to_string_lossy().into_owned();
    sh(&seed, &["push", "-q", &remote_s, "main"]);

    let clone_a = a.dir.path().join("code").join("repo");
    let opened = a
        .call(
            "project.clone",
            json!({"url": remote_s, "dir": clone_a.to_string_lossy()}),
        )
        .await?;
    let pid = opened["project"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let key = opened["project"]["remote"].clone();
    assert!(key.is_string(), "{opened}");

    let w = a
        .call(
            "workspace.create",
            json!({"project_id": pid, "branch": "feat/move", "title": "Moving"}),
        )
        .await?;
    let wdir = PathBuf::from(w["path"].as_str().unwrap_or_default());
    // A commit only A has, then uncommitted work of every kind.
    write(&wdir.join("committed.txt"), "local commit\n");
    sh(&wdir, &["add", "-A"]);
    sh(&wdir, &["commit", "-q", "-m", "local"]);
    let head = sh(&wdir, &["rev-parse", "HEAD"]);
    write(&wdir.join("a.txt"), "one\nmodified\n");
    write(&wdir.join("new/untracked.txt"), "untracked\n");
    write(&wdir.join("ignored/secret.txt"), "stays\n");
    std::fs::remove_file(wdir.join("gone.txt"))?;
    let status_before = sh(&wdir, &["status", "--porcelain"]);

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
                "carry_uncommitted": true,
                "clone_id": "mv1",
            }),
        )
        .await?;
    assert_eq!(moved["host"], json!(b.id()));
    assert_eq!(moved["cloned"], json!(true), "{moved}");
    assert_eq!(moved["carried"], json!(true));
    assert_eq!(moved["source_archived"], json!(false));
    assert_eq!(moved["workspace"]["branch"], json!("feat/move"));
    assert_eq!(moved["workspace"]["title"], json!("Moving"));
    assert_eq!(moved["project"]["remote"], key);

    let bdir = PathBuf::from(moved["workspace"]["path"].as_str().unwrap_or_default());
    assert!(bdir.starts_with(b.dir.path()), "{bdir:?}");
    assert_eq!(sh(&bdir, &["rev-parse", "HEAD"]), head);
    assert_eq!(read(&bdir.join("committed.txt")), "local commit\n");
    assert_eq!(read(&bdir.join("a.txt")), "one\nmodified\n");
    assert_eq!(read(&bdir.join("new/untracked.txt")), "untracked\n");
    assert!(!bdir.join("gone.txt").exists());
    assert!(!bdir.join("ignored").exists(), "ignored files stay behind");
    assert_eq!(sh(&bdir, &["status", "--porcelain"]), status_before);
    // The source keeps its work; temporary refs are gone on both sides.
    assert_eq!(read(&wdir.join("a.txt")), "one\nmodified\n");
    let bclone = PathBuf::from(moved["project"]["path"].as_str().unwrap_or_default());
    eventually("temporary refs removed", || async {
        sh(&clone_a, &["for-each-ref", "refs/paseo/move"]).is_empty()
            && sh(&bclone, &["for-each-ref", "refs/paseo/move"]).is_empty()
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
            json!({"project_id": pid, "branch": "feat/second"}),
        )
        .await?;
    let w2dir = PathBuf::from(w2["path"].as_str().unwrap_or_default());
    write(&w2dir.join("second.txt"), "2\n");
    sh(&w2dir, &["add", "-A"]);
    sh(&w2dir, &["commit", "-q", "-m", "second"]);
    let head2 = sh(&w2dir, &["rev-parse", "HEAD"]);
    let qualified = format!("{}/{}", a.id(), w2["id"].as_str().unwrap_or_default());
    let moved2 = b
        .call(
            "workspace.move",
            json!({
                "workspace": qualified,
                "to_host": b.id(),
                "carry_uncommitted": true,
                "archive_source": true,
            }),
        )
        .await?;
    assert_eq!(moved2["cloned"], json!(false), "{moved2}");
    assert_eq!(moved2["carried"], json!(false), "nothing uncommitted");
    assert_eq!(moved2["source_archived"], json!(true));
    assert_eq!(moved2["project"]["id"], moved["project"]["id"]);
    let b2dir = PathBuf::from(moved2["workspace"]["path"].as_str().unwrap_or_default());
    assert_eq!(sh(&b2dir, &["rev-parse", "HEAD"]), head2);
    assert_eq!(sh(&b2dir, &["status", "--porcelain"]), "");
    let archived = a.call("workspace.list", json!({"archived": true})).await?;
    assert!(
        archived
            .as_array()
            .is_some_and(|l| l.iter().any(|x| x["id"] == w2["id"])),
        "{archived}"
    );

    // The first branch again, to B by name: B's copy is checked out, so it
    // lands on a new name.
    let again = a
        .call(
            "workspace.move",
            json!({"workspace": w["id"], "to_host": "beta"}),
        )
        .await?;
    assert_eq!(again["host"], json!(b.id()));
    assert_eq!(
        again["workspace"]["branch"],
        json!("feat/move-1"),
        "{again}"
    );
    Ok(())
}

/// `workspace.move.receive` takes the move id and branch from its peer:
/// both are checked before they reach a path, a ref or a refspec.
#[tokio::test]
async fn receive_rejects_a_bad_move_id_or_branch() -> anyhow::Result<()> {
    let h = Host::new("target").await?;
    let missing = h.dir.path().join("no-such-repo");
    let params = |move_id: &str, branch: &str| {
        json!({
            "source_host": "hst_0123456789abcdef",
            "move_id": move_id,
            "remote_url": missing.to_string_lossy(),
            "remote": "example.com/o/r",
            "branch": branch,
            "title": "t",
            "snapshot": false,
        })
    };
    let bad = [
        ("../../escape", "main"),
        ("mov_0123456789abcdef/../x", "main"),
        ("mov_0123", "main"),
        ("mov_0123456789ABCDEF", "main"),
        ("mov_0123456789abcdef", "a:b"),
        ("mov_0123456789abcdef", "-x"),
        ("mov_0123456789abcdef", "a..b"),
        ("mov_0123456789abcdef", "@{-1}"),
        ("mov_0123456789abcdef", "x:refs/heads/main"),
        ("mov_0123456789abcdef", ""),
    ];
    for (move_id, branch) in bad {
        let err = h
            .ctx
            .call_local(
                Caller::Internal,
                "workspace.move.receive",
                params(move_id, branch),
                None,
                None,
            )
            .await
            .expect_err(&format!("{move_id:?} {branch:?} accepted"));
        assert_eq!(
            err.code, "bad_request",
            "{move_id:?} {branch:?}: {}",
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
            params("mov_0123456789abcdef", "feature/x"),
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
        MethodOpts::agent("test"),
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
        MethodOpts::agent("test"),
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
#[ignore = "moves a git branch; docs/jj.md chunk 8 moves trunk()..@ instead"]
async fn agents_are_handed_off_with_the_workspace() -> anyhow::Result<()> {
    let fake = Arc::new(FakeAgents::default());
    let f = fake.clone();
    let (a, b) = join(
        Host::with("alpha", move |reg| register_fake_agents(reg, f)).await?,
        Host::new("beta").await?,
    )
    .await?;

    let remote = a.dir.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    sh(&remote, &["init", "-q", "--bare"]);
    let seed = a.dir.path().join("seed");
    std::fs::create_dir_all(&seed)?;
    sh(&seed, &["init", "-q"]);
    write(&seed.join("a.txt"), "one\n");
    sh(&seed, &["add", "-A"]);
    sh(&seed, &["commit", "-q", "-m", "init"]);
    let remote_s = remote.to_string_lossy().into_owned();
    sh(&seed, &["push", "-q", &remote_s, "main"]);
    let opened = a
        .call(
            "project.clone",
            json!({"url": remote_s, "dir": a.dir.path().join("code/repo").to_string_lossy()}),
        )
        .await?;
    let w = a
        .call(
            "workspace.create",
            json!({"project_id": opened["project"]["id"], "branch": "feat/agents"}),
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
            .is_some_and(|l| l.iter().all(|x| x["branch"] != json!("feat/agents"))),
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
