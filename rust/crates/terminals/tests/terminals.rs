//! Real PTYs driven through the registry.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::types::{Workspace, WorkspaceKind};
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, SubEvent, Subscription};
use serde_json::{Value, json};

struct FakeWorkspaces {
    path: String,
}

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        if id != "wks_1" && id != "wks_archived" {
            return Err(ApiError::not_found(id));
        }
        Ok(Workspace {
            id: id.into(),
            project_id: "prj_1".into(),
            kind: WorkspaceKind::Main,
            path: self.path.clone(),
            title: "w".into(),
            jj: None,
            bookmark: None,
            populate: None,
            caches: Vec::new(),
            archived: id == "wks_archived",
            local_checkout: None,
            created_by_daemon: false,
            created_at: 0,
            auto_archive_on_merge: false,
            favorite: false,
            last_opened_at: None,
            archived_at: None,
            background: false,
            hidden: false,
            origin: None,
        })
    }
    async fn find_for_dir(&self, dir: &str) -> ApiResult<Workspace> {
        let dir = std::fs::canonicalize(dir).map_err(|e| ApiError::not_found(e.to_string()))?;
        if !dir.starts_with(&self.path) {
            return Err(ApiError::forbidden("outside workspace"));
        }
        self.get("wks_1").await
    }
    async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported("test"))
    }
}

async fn setup() -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    setup_with(|_| {}).await
}

/// `before` runs against the ctx before the crate registers (simulating a previous run).
async fn setup_with(
    before: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    setup_full("idle_ms = 300", before).await
}

/// `terminals` is the body of the `[terminals]` config section.
async fn setup_full(
    terminals: &str,
    before: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    let mut config = Config {
        home: dir.path().join("home"),
        ..Default::default()
    };
    config.sections = toml::from_str(&format!("[terminals]\n{terminals}\n"))?;
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces {
        // As the real service stores it: macOS temp paths go through a symlink.
        path: dir.path().canonicalize()?.to_string_lossy().into(),
    });
    ctx.services.put(ws);
    let mut reg = ctx.new_registry();
    before(&mut reg);
    paseo_terminals::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_terminals::start(&ctx).await?;
    Ok((dir, ctx))
}

fn client() -> Caller {
    Caller::client("test")
}

async fn call(ctx: &Ctx, method: &str, params: Value) -> ApiResult<Value> {
    ctx.call_local(client(), method, params, None, None).await
}

#[tokio::test]
async fn create_by_cwd_preserves_subdirectory_and_checks_scope() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub)?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"cwd": sub, "command": "sh", "args": ["-c", "pwd"]}),
    )
    .await?;
    assert_eq!(t["workspace_id"], "wks_1");
    let id = t["id"].as_str().unwrap_or_default();
    wait_exit(&ctx, id).await?;
    let capture = call(&ctx, "terminal.capture", json!({"id": id})).await?;
    assert!(
        capture["text"]
            .as_str()
            .unwrap_or_default()
            .contains(sub.to_str().unwrap_or_default())
    );
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    let other = Caller::Agent {
        name: "other".into(),
        agent_id: "other".into(),
        workspace_id: "wks_other".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = ctx
        .call_local(other, "terminal.create", json!({"cwd": sub}), None, None)
        .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    for params in [json!({}), json!({"cwd": "sub"})] {
        assert_eq!(
            call(&ctx, "terminal.create", params)
                .await
                .err()
                .map(|e| e.code),
            Some("bad_request".into())
        );
    }
    // Home shorthand reaches workspace resolution, where this fixture denies it.
    for cwd in ["~", "~/."] {
        assert_eq!(
            call(&ctx, "terminal.create", json!({"cwd": cwd}))
                .await
                .err()
                .map(|e| e.code),
            Some("forbidden".into())
        );
    }
    let outside = tempfile::tempdir()?;
    assert_eq!(
        call(&ctx, "terminal.create", json!({"cwd": outside.path()}))
            .await
            .err()
            .map(|e| e.code),
        Some("forbidden".into())
    );
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn explicit_workspace_id_keeps_client_cwd_and_confines_agents() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let outside = tempfile::tempdir()?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id":"wks_1", "cwd":outside.path(), "command":"sh", "args":["-c","pwd"]}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default();
    wait_exit(&ctx, id).await?;
    let capture = call(&ctx, "terminal.capture", json!({"id": id})).await?;
    assert!(
        capture["text"]
            .as_str()
            .unwrap_or_default()
            .contains(outside.path().to_str().unwrap_or_default())
    );
    call(&ctx, "terminal.remove", json!({"id": id})).await?;

    let agent = Caller::Agent {
        name: "agent".into(),
        agent_id: "agent".into(),
        workspace_id: "wks_1".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let denied = ctx
        .call_local(
            agent,
            "terminal.create",
            json!({"workspace_id":"wks_1", "cwd":outside.path()}),
            None,
            None,
        )
        .await;
    assert_eq!(denied.err().map(|e| e.code), Some("forbidden".into()));
    ctx.cancel.cancel();
    drop(dir);
    Ok(())
}

#[tokio::test]
async fn no_scalar_results() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let reg = ctx.registry();
    let scalar: Vec<&str> = reg
        .scalar_results()
        .into_iter()
        .filter(|m| m.starts_with("terminal.") || m.starts_with("script."))
        .collect();
    assert!(scalar.is_empty(), "scalar results: {scalar:?}");
    ctx.cancel.cancel();
    Ok(())
}

/// Read output bytes until `needle` shows up.
async fn read_until(sub: &mut Subscription, needle: &str) -> anyhow::Result<String> {
    let mut acc = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !acc.contains(needle) {
            match sub.events.next().await {
                Some(SubEvent::Bytes(b)) => acc.push_str(&String::from_utf8_lossy(&b)),
                Some(_) => {}
                None => break,
            }
        }
    })
    .await?;
    anyhow::ensure!(acc.contains(needle), "missing {needle:?} in {acc:?}");
    Ok(acc)
}

/// Poll `check` until it returns `Some`, for up to 10 s.
async fn eventually<T, F, Fut>(what: &str, mut check: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<T>>>,
{
    for _ in 0..200 {
        if let Some(v) = check().await? {
            return Ok(v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("timed out waiting for {what}")
}

async fn wait_exit(ctx: &Ctx, id: &str) -> anyhow::Result<Value> {
    eventually("exit", || async {
        let list = call(ctx, "terminal.list", json!({})).await?;
        Ok(list
            .as_array()
            .and_then(|a| a.iter().find(|t| t["id"] == id && t["running"] == false))
            .cloned())
    })
    .await
}

/// Wait for a `TerminalWaiting` item on terminal `id`; returns its reason.
async fn wait_attention(ctx: &Ctx, id: &str) -> anyhow::Result<Value> {
    eventually("TerminalWaiting", || async {
        let list = call(ctx, "attention.list", json!({})).await?;
        Ok(list.as_array().and_then(|a| {
            a.iter()
                .find(|x| x["target"] == id && x["kind"] == "terminal_waiting")
                .map(|x| x["reason"].clone())
        }))
    })
    .await
}

#[tokio::test]
async fn command_output_exit_and_replay() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    assert_eq!(terms.snapshot, Some(json!([])));

    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", "echo hi; pwd; exit 3"]}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(t["title"], "sh");
    assert_eq!(t["running"], true);

    let exited = wait_exit(&ctx, &id).await?;
    assert_eq!(exited["exit_code"], 3);

    // Deltas: created, then exited.
    let mut deltas = vec![];
    while deltas.len() < 2 {
        match tokio::time::timeout(Duration::from_secs(5), terms.events.next()).await? {
            Some(SubEvent::Delta { delta, .. }) => deltas.push(delta),
            _ => anyhow::bail!("terminals stream ended"),
        }
    }
    assert_eq!(deltas[0]["item"]["running"], true);
    assert_eq!(deltas[1]["item"]["running"], false);

    let cap = call(&ctx, "terminal.capture", json!({"id": id})).await?;
    let text = cap["text"].as_str().unwrap_or_default();
    assert!(text.contains("hi"), "{text}");
    let canonical = std::fs::canonicalize(dir.path())?;
    assert!(
        text.contains(&*canonical.to_string_lossy())
            || text.contains(&*dir.path().to_string_lossy()),
        "{text}"
    );
    assert!(cap.get("lines").is_none());
    // A line range: the first two lines of the buffer, SGR kept.
    let ranged = call(
        &ctx,
        "terminal.capture",
        json!({"id": id, "start": 0, "end": 1, "strip_ansi": false}),
    )
    .await?;
    assert_eq!(ranged["lines"][0], "hi");
    assert_eq!(ranged["lines"].as_array().map(Vec::len), Some(2));
    assert_eq!(ranged["total_lines"], cap["rows"]);
    let last = call(&ctx, "terminal.capture", json!({"id": id, "start": -1})).await?;
    assert_eq!(last["lines"], json!([""]));

    let out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    assert!(out.binary);
    let snap = out.snapshot.unwrap_or_default();
    assert_eq!(snap["cols"], 80);
    assert!(snap["replay"].as_str().unwrap_or_default().contains("hi"));

    let err = call(&ctx, "terminal.input", json!({"id": id, "data": "x"}))
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("conflict".into()));

    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    ctx.cancel.cancel();
    Ok(())
}

/// Read output bytes until `needle` shows up `times` times; returns every byte read.
async fn read_bytes_until(
    sub: &mut Subscription,
    needle: &str,
    times: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut acc = Vec::new();
    let found = |acc: &[u8]| String::from_utf8_lossy(acc).matches(needle).count() >= times;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !found(&acc) {
            match sub.events.next().await {
                Some(SubEvent::Bytes(b)) => acc.extend_from_slice(&b),
                Some(_) => {}
                None => break,
            }
        }
    })
    .await?;
    anyhow::ensure!(found(&acc), "missing {needle:?} x{times} in {acc:?}");
    Ok(acc)
}

/// `from` (a byte offset, the `seq` a subscriber counted up to) resumes with
/// only the bytes after it; an offset the daemon no longer has gets a snapshot.
#[tokio::test]
async fn output_resumes_from_a_byte_offset() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "cat"}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let mut first = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    assert!(first.snapshot.is_some());
    call(&ctx, "terminal.input", json!({"id": id, "data": "one\r"})).await?;
    // The tty's echo, then cat's copy.
    let got = read_bytes_until(&mut first, "one", 2).await?;
    let offset = first.seq + got.len() as u64;
    drop(first);
    call(&ctx, "terminal.input", json!({"id": id, "data": "two\r"})).await?;

    let mut resumed = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), Some(offset))
        .await?;
    assert_eq!(resumed.snapshot, None, "resumed with a replay");
    assert_eq!(resumed.seq, offset);
    let rest = read_bytes_until(&mut resumed, "two", 2).await?;
    assert!(
        !String::from_utf8_lossy(&rest).contains("one"),
        "bytes before the offset: {rest:?}"
    );

    // Ahead of the output (as after a daemon restart): a fresh snapshot.
    let ahead = offset + rest.len() as u64 + 1000;
    let fresh = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), Some(ahead))
        .await?;
    let replay = fresh.snapshot.unwrap_or_default()["replay"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        replay.contains("one") && replay.contains("two"),
        "{replay:?}"
    );
    assert_eq!(fresh.seq, offset + rest.len() as u64);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn interactive_input_resize_capture_kill() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let t = call(&ctx, "terminal.create", json!({"workspace_id": "wks_1", "command": "sh", "cols": 100, "rows": 30, "env": {"GREETING": "hello-env"}})).await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let mut out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    assert!(ctx.is_watched(&id));

    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "echo \"$GREETING $TERM\"\r"}),
    )
    .await?;
    read_until(&mut out, "hello-env xterm-256color").await?;

    let r = call(
        &ctx,
        "terminal.resize",
        json!({"id": id, "cols": 50, "rows": 10}),
    )
    .await?;
    assert_eq!(
        (r["cols"].clone(), r["rows"].clone()),
        (json!(50), json!(10))
    );
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "stty size\r"}),
    )
    .await?;
    read_until(&mut out, "10 50").await?;

    let cap = call(
        &ctx,
        "terminal.capture",
        json!({"id": id, "scrollback": 100}),
    )
    .await?;
    assert_eq!(cap["cols"], 50);
    assert!(
        cap["text"]
            .as_str()
            .unwrap_or_default()
            .contains("hello-env")
    );

    let killed = call(&ctx, "terminal.kill", json!({"id": id})).await?;
    assert_eq!(killed["running"], false);

    // A late subscriber's replay lines up with what was already printed.
    let late = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    assert!(
        late.snapshot.clone().unwrap_or_default()["replay"]
            .as_str()
            .unwrap_or_default()
            .contains("hello-env")
    );
    drop(out);
    drop(late);
    assert!(!ctx.is_watched(&id));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn waiting_attention_raised_and_cleared() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh"}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    // A fresh shell prompt is not news: activity::tests::shell_prompt_alone_is_quiet.
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "echo done\r"}),
    )
    .await?;
    assert_eq!(wait_attention(&ctx, &id).await?, "needs_input");

    call(&ctx, "terminal.input", json!({"id": id, "data": "\r"})).await?;
    assert_eq!(call(&ctx, "attention.list", json!({})).await?, json!([]));
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn scripts_start_stop() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    std::fs::create_dir_all(dir.path().join(".paseo"))?;
    std::fs::create_dir_all(dir.path().join("sub"))?;
    std::fs::write(
        dir.path().join(".paseo/config.toml"),
        "[scripts]\nserve = 'echo serving; sleep 30'\n[scripts.where]\ncommand = 'echo \"$X\"; pwd'\ncwd = 'sub'\nenv = { X = 'from-env' }\n",
    )?;
    let mut scripts = ctx
        .subscribe_local(
            client(),
            "workspace.scripts",
            json!({"workspace_id":"wks_1"}),
            None,
        )
        .await?;
    assert_eq!(scripts.snapshot, Some(json!([])));
    // Repo-file scripts are hidden until the project is trusted.
    let list = call(&ctx, "script.list", json!({"workspace_id": "wks_1"})).await?;
    assert_eq!(list, json!([]));
    paseo_core::project_config::set_trust(&ctx, dir.path(), false).await?;

    let event = tokio::time::timeout(Duration::from_secs(3), scripts.events.next()).await?;
    assert!(matches!(event,Some(SubEvent::Delta{delta,..}) if delta==json!(["serve","where"])));
    let list = call(&ctx, "script.list", json!({"workspace_id": "wks_1"})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(2));

    let t = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "serve"}),
    )
    .await?;
    assert_eq!(t["title"], "serve");
    assert_eq!(t["script"], "serve");
    let again = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "serve"}),
    )
    .await?;
    assert_eq!(again["id"], t["id"]);
    let list = call(&ctx, "script.list", json!({"workspace_id": "wks_1"})).await?;
    let serve = list
        .as_array()
        .and_then(|a| a.iter().find(|s| s["name"] == "serve").cloned())
        .unwrap_or_default();
    assert_eq!(serve["terminal_id"], t["id"]);

    let stopped = call(
        &ctx,
        "script.stop",
        json!({"workspace_id": "wks_1", "name": "serve"}),
    )
    .await?;
    assert_eq!(stopped["running"], false);
    let err = call(
        &ctx,
        "script.stop",
        json!({"workspace_id": "wks_1", "name": "serve"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("not_found".into()));

    let w = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "where"}),
    )
    .await?;
    let wid = w["id"].as_str().unwrap_or_default().to_string();
    wait_exit(&ctx, &wid).await?;
    let text = call(&ctx, "terminal.capture", json!({"id": wid})).await?["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(text.contains("from-env") && text.contains("/sub"), "{text}");

    let err = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "nope"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("not_found".into()));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn agent_scope_enforced() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let other = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_2".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let err = ctx
        .call_local(
            other.clone(),
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "true"}),
            None,
            None,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sleep", "args": ["5"]}),
    )
    .await?;
    let list = ctx
        .call_local(other.clone(), "terminal.list", json!({}), None, None)
        .await?;
    assert_eq!(list, json!([]));
    let err = ctx
        .call_local(
            other,
            "terminal.capture",
            json!({"id": t["id"]}),
            None,
            None,
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    call(&ctx, "terminal.remove", json!({"id": t["id"]})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn restart_forces_snapshot_and_clears_stale_attention() -> anyhow::Result<()> {
    // A previous run's state: a terminal upsert in the log and its waiting item.
    let dir = tempfile::tempdir()?;
    let config = Config {
        home: dir.path().join("home"),
        ..Default::default()
    };
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let stale = json!({"op": "upsert", "item": {"id": "trm_old", "running": true}});
    let before = ctx.changes.emit("terminals", "", stale).await?;
    paseo_core::attention::raise(
        &ctx,
        paseo_core::protocol::types::AttentionKind::TerminalWaiting,
        "trm_old",
        "wks_1",
        "old",
    )
    .await?;

    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces {
        path: dir.path().to_string_lossy().into(),
    });
    ctx.services.put(ws);
    let mut reg = ctx.new_registry();
    paseo_terminals::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_terminals::start(&ctx).await?;

    assert_eq!(call(&ctx, "attention.list", json!({})).await?, json!([]));
    for from in [before - 1, before] {
        let sub = ctx
            .subscribe_local(client(), "terminals", json!({}), Some(from))
            .await?;
        assert_eq!(sub.snapshot, Some(json!([])), "resume from {from}");
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn kill_reaches_the_group_after_the_leader_exits() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let pidfile = dir.path().join("bg.pid");
    // The job ignores the SIGHUP the leader's exit sends, and keeps the pty
    // open. The leader exits once the job's trap is set.
    let ready = dir.path().join("bg.ready");
    let script = format!(
        "(trap '' HUP; touch {r}; exec sleep 60) & echo $! > {p}; \
         while [ ! -e {r} ]; do sleep 0.01; done; exit 0",
        r = ready.display(),
        p = pidfile.display()
    );
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", script]}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    wait_exit(&ctx, &id).await?;
    let pid: i32 = std::fs::read_to_string(&pidfile)?.trim().parse()?;
    assert!(alive(pid), "background job should outlive the leader");
    call(&ctx, "terminal.kill", json!({"id": id})).await?;
    eventually("background job to die", || async {
        Ok((!alive(pid)).then_some(()))
    })
    .await?;
    ctx.cancel.cancel();
    Ok(())
}

/// A job an interactive shell put in its own process group misses the
/// group's SIGHUP and SIGKILL; `terminal.kill` must still end it.
#[tokio::test]
async fn kill_reaches_jobs_outside_the_group() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "bash"}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let pidfile = dir.path().join("job.pid");
    let ready = dir.path().join("job.ready");
    let line = format!(
        "(trap '' HUP; touch {r}; exec sleep 60) & echo $! > {p}\r",
        r = ready.display(),
        p = pidfile.display()
    );
    call(&ctx, "terminal.input", json!({"id": id, "data": line})).await?;
    eventually("job to start", || async {
        Ok((ready.exists() && pidfile.exists()).then_some(()))
    })
    .await?;
    let pid: i32 = std::fs::read_to_string(&pidfile)?.trim().parse()?;
    assert!(alive(pid));

    let killed = call(&ctx, "terminal.kill", json!({"id": id})).await?;
    assert_eq!(killed["running"], false);
    eventually("job to die", || async { Ok((!alive(pid)).then_some(())) }).await?;
    // Kill keeps the terminal in the list.
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert!(
        list.as_array()
            .is_some_and(|a| a.iter().any(|t| t["id"] == id))
    );
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// Nothing waits on a terminal that is gone: kill and exit clear its item.
#[tokio::test]
async fn waiting_attention_cleared_on_kill_and_exit() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let start = |ctx: Ctx| async move {
        let t = call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "sh"}),
        )
        .await?;
        anyhow::Ok(t["id"].as_str().unwrap_or_default().to_string())
    };

    let killed = start(ctx.clone()).await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": killed, "data": "echo done\r"}),
    )
    .await?;
    wait_attention(&ctx, &killed).await?;
    call(&ctx, "terminal.kill", json!({"id": killed})).await?;
    assert_eq!(call(&ctx, "attention.list", json!({})).await?, json!([]));

    // Raised while the command still runs, then the shell exits by itself.
    let exited = start(ctx.clone()).await?;
    let go = dir.path().join("go");
    let line = format!(
        "echo waiting; while [ ! -e {g} ]; do sleep 0.05; done; exit 0\r",
        g = go.display()
    );
    call(&ctx, "terminal.input", json!({"id": exited, "data": line})).await?;
    wait_attention(&ctx, &exited).await?;
    std::fs::write(&go, "")?;
    wait_exit(&ctx, &exited).await?;
    eventually("attention cleared", || async {
        let list = call(&ctx, "attention.list", json!({})).await?;
        Ok((list == json!([])).then_some(()))
    })
    .await?;

    call(&ctx, "terminal.remove", json!({"id": killed})).await?;
    call(&ctx, "terminal.remove", json!({"id": exited})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn scripts_use_project_config_and_replace_old_runs() -> anyhow::Result<()> {
    // project.config (paseo-workspaces) carries host overrides keyed by the project path.
    let (_dir, ctx) = setup_with(|reg| {
        reg.method(
            "project.config",
            paseo_core::MethodOpts::internal("test"),
            |_req, _p: Value| async move {
                ApiResult::Ok(json!({"scripts": {"hosted": "echo from-host"}}))
            },
        );
    })
    .await?;
    let list = call(&ctx, "script.list", json!({"workspace_id": "wks_1"})).await?;
    assert_eq!(list[0]["name"], "hosted");

    let first = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "hosted"}),
    )
    .await?;
    wait_exit(&ctx, first["id"].as_str().unwrap_or_default()).await?;
    let second = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "hosted"}),
    )
    .await?;
    wait_exit(&ctx, second["id"].as_str().unwrap_or_default()).await?;
    let ids: Vec<Value> = eventually("the old run to be forgotten", || async {
        let list = call(&ctx, "terminal.list", json!({})).await?;
        let ids: Vec<Value> = list
            .as_array()
            .map(|a| a.iter().map(|t| t["id"].clone()).collect())
            .unwrap_or_default();
        Ok((ids.len() == 1).then_some(ids))
    })
    .await?;
    assert_eq!(ids, vec![second["id"].clone()]);
    ctx.cancel.cancel();
    Ok(())
}

/// A script runs in the user's login, interactive shell: `PATH` and aliases
/// from their startup files apply (nvm, asdf), and the shell exits with the
/// command's status.
#[tokio::test]
async fn scripts_see_the_users_startup_files() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin)?;
    let tool = bin.join("paseo-rc-tool");
    std::fs::write(&tool, "#!/bin/sh\necho tool-from-rc-path\n")?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))?;
    // Whatever $SHELL is: bash -l and sh -l read ~/.profile, zsh ~/.zshrc.
    let rc = format!(
        "export PATH=\"{}:$PATH\"\nalias paseo_rc_alias='echo alias-from-rc'\n",
        bin.display()
    );
    for f in [".profile", ".zshrc"] {
        std::fs::write(home.path().join(f), &rc)?;
    }
    let env = json!({"HOME": home.path(), "ZDOTDIR": home.path()});
    let (_dir, ctx) = setup_with(move |reg| {
        reg.method(
            "project.config",
            paseo_core::MethodOpts::internal("test"),
            move |_req, _p: Value| {
                let env = env.clone();
                async move {
                    ApiResult::Ok(json!({"scripts": {"rc": {
                        "command": "paseo-rc-tool\npaseo_rc_alias\nexit 7",
                        "env": env,
                    }}}))
                }
            },
        );
    })
    .await?;
    let t = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_1", "name": "rc"}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let exited = wait_exit(&ctx, &id).await?;
    assert_eq!(exited["exit_code"], 7, "{exited}");
    let text = call(&ctx, "terminal.capture", json!({"id": id})).await?["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(text.contains("tool-from-rc-path"), "{text}");
    assert!(text.contains("alias-from-rc"), "{text}");
    ctx.cancel.cancel();
    Ok(())
}

/// Only the newest 20 exited terminals are kept; a running one is never pruned.
#[tokio::test]
async fn exited_terminals_beyond_twenty_are_forgotten() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let running = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sleep", "args": ["30"]}),
    )
    .await?;
    let mut ids = Vec::new();
    for _ in 0..22 {
        let t = call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "true"}),
        )
        .await?;
        let id = t["id"].as_str().unwrap_or_default().to_string();
        wait_exit(&ctx, &id).await?;
        ids.push(id);
        // Distinct creation times, so "oldest" is unambiguous.
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let listed: Vec<String> = eventually("the oldest two to be forgotten", || async {
        let list = call(&ctx, "terminal.list", json!({})).await?;
        let listed: Vec<String> = list
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok((listed.len() == 21).then_some(listed))
    })
    .await?;
    assert!(listed.iter().any(|id| *id == running["id"]), "{listed:?}");
    for (n, id) in ids.iter().enumerate() {
        assert_eq!(listed.contains(id), n >= 2, "terminal {n}: {listed:?}");
    }
    call(&ctx, "terminal.remove", json!({"id": running["id"]})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn kill_workspace_removes_its_terminals() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    for _ in 0..2 {
        call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "sleep", "args": ["30"]}),
        )
        .await?;
    }
    let err = call(
        &ctx,
        "terminal.kill_workspace",
        json!({"workspace_id": "wks_1"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".into()));
    let r: Value = ctx
        .call_internal("terminal.kill_workspace", json!({"workspace_id": "wks_1"}))
        .await?;
    assert_eq!(r["removed"], 2);
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn archived_workspaces_refuse_terminals_and_scripts() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    std::fs::create_dir_all(dir.path().join(".paseo"))?;
    std::fs::write(
        dir.path().join(".paseo/config.toml"),
        "[scripts]\nserve = 'sleep 30'\n",
    )?;
    let err = call(
        &ctx,
        "script.start",
        json!({"workspace_id": "wks_archived", "name": "serve"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("conflict".into()));
    let err = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_archived"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("conflict".into()));
    ctx.cancel.cancel();
    Ok(())
}

#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

/// Exists and is not a zombie, by `ps` (no `/proc`).
#[cfg(not(target_os = "linux"))]
fn alive(pid: i32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            let stat = String::from_utf8_lossy(&o.stdout);
            !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
        })
}

async fn create(ctx: &Ctx, params: Value) -> anyhow::Result<String> {
    let t = call(ctx, "terminal.create", params).await?;
    Ok(t["id"].as_str().unwrap_or_default().to_string())
}

async fn capture(ctx: &Ctx, id: &str) -> anyhow::Result<String> {
    Ok(
        call(ctx, "terminal.capture", json!({"id": id})).await?["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

#[tokio::test]
async fn daemon_answers_queries_while_detached() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let script =
        r#"stty raw -echo; printf '\033[6n'; dd bs=1 count=6 2>/dev/null | od -An -c; stty sane"#;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", script]}),
    )
    .await?;
    wait_exit(&ctx, &id).await?;
    let text = capture(&ctx, &id).await?;
    assert!(text.contains("033   [   1   ;   1   R"), "{text}");
    ctx.cancel.cancel();
    Ok(())
}

/// The app's renderer never answers queries, so the daemon answers while a
/// client watches too, exactly once.
#[tokio::test]
async fn daemon_answers_queries_while_attached() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(&ctx, json!({"workspace_id": "wks_1", "command": "sh"})).await?;
    let mut out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "stty raw -echo min 0 time 30; printf '\\033[c'; dd bs=1 count=64 2>/dev/null | od -An -c; stty sane; echo EN''D\r"}),
    )
    .await?;
    let seen = read_until(&mut out, "END").await?;
    // `od -c` output of DA1's answer `ESC [ ? 6 2 ; 4 ; 2 2 c`.
    assert_eq!(seen.matches("033   [   ?   6   2").count(), 1, "{seen:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// A signal death reports `128 + signal`, as shells do: kill sends SIGHUP.
#[tokio::test]
async fn killed_terminal_reports_the_signal() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sleep", "args": ["60"]}),
    )
    .await?;
    call(&ctx, "terminal.kill", json!({"id": id})).await?;
    assert_eq!(wait_exit(&ctx, &id).await?["exit_code"], 129);
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", "kill -TERM $$"]}),
    )
    .await?;
    assert_eq!(wait_exit(&ctx, &id).await?["exit_code"], 143);
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn slow_subscriber_resyncs_with_a_fresh_snapshot() -> anyhow::Result<()> {
    let (_dir, ctx) = setup_full("output_buffer = 65536", |_| {}).await?;
    let id = create(&ctx, json!({"workspace_id": "wks_1", "command": "sh"})).await?;
    let mut slow = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    // Never polled while 300 KB go by.
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "head -c 300000 /dev/zero | tr '\\0' x; echo; echo DO''NE\r"}),
    )
    .await?;
    eventually("DONE", || async {
        Ok(capture(&ctx, &id).await?.contains("DONE").then_some(()))
    })
    .await?;
    let ev = tokio::time::timeout(Duration::from_secs(5), slow.events.next()).await?;
    assert!(matches!(ev, Some(SubEvent::Resync)), "expected resync");
    // Resubscribing gets the current screen.
    let fresh = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    let replay = fresh.snapshot.unwrap_or_default()["replay"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(replay.contains("DONE"), "{replay:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn size_follows_the_last_claim() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(&ctx, json!({"workspace_id": "wks_1", "command": "sh"})).await?;
    let resize = |cols: u16, intent: &str, client: &str| {
        let ctx = ctx.clone();
        let p = json!({"id": id, "cols": cols, "rows": 20, "intent": intent, "client": client});
        async move { call(&ctx, "terminal.resize", p).await }
    };
    assert_eq!(resize(100, "claim", "phone").await?["cols"], 100);
    // Another client's layout change does not steal the size.
    assert_eq!(resize(60, "update", "desktop").await?["cols"], 100);
    assert_eq!(resize(90, "update", "phone").await?["cols"], 90);
    // Focus moves ownership.
    assert_eq!(resize(120, "claim", "desktop").await?["cols"], 120);
    assert_eq!(resize(80, "update", "phone").await?["cols"], 120);
    // Without intent or client: a claim, last one wins.
    let r = call(
        &ctx,
        "terminal.resize",
        json!({"id": id, "cols": 70, "rows": 20}),
    )
    .await?;
    assert_eq!(r["cols"], 70);
    let anonymous = call(
        &ctx,
        "terminal.resize",
        json!({"id":id,"cols":50,"rows":20,"intent":"update"}),
    )
    .await?;
    assert_eq!(anonymous["cols"], 70);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn remove_kills_escaped_processes_and_frees_the_terminal() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let d = dir.path().display();
    // One escapee keeps the pty as stdio; the other leaves it entirely.
    // perl calls setsid(2): the `setsid` command is Linux-only.
    let setsid = "perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or die'";
    let script = format!(
        "{setsid} sh -c 'echo $$ > {d}/p1; exec sleep 60' & \
         {setsid} sh -c 'echo $$ > {d}/p2; exec sleep 60' </dev/null >/dev/null 2>&1 & \
         exec sleep 60"
    );
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", script]}),
    )
    .await?;
    let pids: Vec<i32> = eventually("escapees to start", || async {
        let pids: Vec<i32> = ["p1", "p2"]
            .iter()
            .filter_map(|f| std::fs::read_to_string(dir.path().join(f)).ok())
            .filter_map(|s| s.trim().parse::<i32>().ok())
            .collect();
        Ok((pids.len() == 2).then_some(pids))
    })
    .await?;
    let m = ctx
        .services
        .get::<paseo_terminals::Manager>()
        .ok_or_else(|| anyhow::anyhow!("no manager"))?;
    let weak = Arc::downgrade(&m.get(&client(), &id).await?);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    eventually("escapees to die and the terminal to be freed", || async {
        Ok((pids.iter().all(|p| !alive(*p)) && weak.strong_count() == 0).then_some(()))
    })
    .await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn shell_command_finished_raises_waiting_at_once() -> anyhow::Result<()> {
    // The quiet-period guess would take a minute; the OSC 633 mark does not wait.
    let (_dir, ctx) = setup_full("idle_ms = 60000", |_| {}).await?;
    let id = create(&ctx, json!({"workspace_id": "wks_1", "command": "sh"})).await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "printf '\\033]633;D;0\\007'\r"}),
    )
    .await?;
    assert_eq!(wait_attention(&ctx, &id).await?, "finished");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn bash_gets_shell_integration() -> anyhow::Result<()> {
    // As in the test above, only the OSC 633 `D` mark can raise within the minute.
    let (dir, ctx) = setup_full("idle_ms = 60000", |_| {}).await?;
    let home = dir.path().join("user");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join(".bashrc"), "export FROM_RC=bashrc\n")?;
    std::fs::write(home.join(".profile"), "export FROM_RC=profile\n")?;
    // A plain `bash` reads ~/.bashrc; `bash -l` (the default shell's form) its login files.
    for (args, rc) in [(json!([]), "bashrc"), (json!(["-l"]), "profile")] {
        let id = create(
            &ctx,
            json!({"workspace_id": "wks_1", "command": "bash", "args": args,
                   "env": {"HOME": home.to_string_lossy()}}),
        )
        .await?;
        let mut out = ctx
            .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
            .await?;
        call(
            &ctx,
            "terminal.input",
            json!({"id": id, "data": "echo \"rc=$FROM_RC\"; false\r"}),
        )
        .await?;
        let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
        assert!(seen.contains("\x1b]633;C\x07"), "{seen:?}");
        assert!(seen.contains(&format!("rc={rc}")), "{seen:?}");
        let t = eventually("activity on the terminal", || async {
            let list = call(&ctx, "terminal.list", json!({})).await?;
            Ok(list
                .as_array()
                .and_then(|a| a.iter().find(|t| t["id"] == id && t["last_exit_code"] == 1))
                .cloned())
        })
        .await?;
        assert_eq!(t["activity"], "idle");
        // A watched terminal never raises.
        drop(out);
        // The mirror sees `D`: attention comes at once, not after `idle_ms`.
        call(&ctx, "terminal.input", json!({"id": id, "data": "true\r"})).await?;
        wait_attention(&ctx, &id).await?;
        call(&ctx, "terminal.remove", json!({"id": id})).await?;
    }
    ctx.cancel.cancel();
    Ok(())
}

/// Wait for a `terminals` upsert of `id` whose `activity` is `want`.
async fn wait_activity(terms: &mut Subscription, id: &str, want: &str) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match terms.events.next().await {
                Some(SubEvent::Delta { delta, .. })
                    if delta["item"]["id"] == id && delta["item"]["activity"] == want =>
                {
                    return Ok(delta["item"].clone());
                }
                Some(_) => {}
                None => anyhow::bail!("terminals stream ended"),
            }
        }
    })
    .await?
}

#[tokio::test]
async fn activity_follows_the_shell() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "bash",
               "env": {"HOME": dir.path().to_string_lossy()}}),
    )
    .await?;
    wait_activity(&mut terms, &id, "idle").await?;
    // A running command that prints and then goes quiet after input is
    // guessed to need input.
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "printf 'Continue? [y/n] '; read x\r"}),
    )
    .await?;
    wait_activity(&mut terms, &id, "running").await?;
    wait_activity(&mut terms, &id, "needs_input").await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "y\r"})).await?;
    let t = wait_activity(&mut terms, &id, "idle").await?;
    assert_eq!(t["last_exit_code"], 0);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// Activities `id` goes through on `terminals` until it reaches `until`.
async fn activities_until(
    terms: &mut Subscription,
    id: &str,
    until: &str,
) -> anyhow::Result<Vec<String>> {
    let mut seen = vec![];
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match terms.events.next().await {
                Some(SubEvent::Delta { delta, .. }) if delta["item"]["id"] == id => {
                    let a = delta["item"]["activity"].as_str().unwrap_or_default();
                    if seen.last().map(String::as_str) != Some(a) {
                        seen.push(a.to_string());
                    }
                    if a == until {
                        return Ok(());
                    }
                }
                Some(_) => {}
                None => anyhow::bail!("terminals stream ended"),
            }
        }
    })
    .await??;
    Ok(seen)
}

#[tokio::test]
async fn a_quiet_command_is_not_waiting_for_input() -> anyhow::Result<()> {
    // idle_ms is 300; the command prints nothing for well over that.
    let (dir, ctx) = setup().await?;
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "bash",
               "env": {"HOME": dir.path().to_string_lossy()}}),
    )
    .await?;
    wait_activity(&mut terms, &id, "idle").await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "sleep 1.5\r"}),
    )
    .await?;
    wait_activity(&mut terms, &id, "running").await?;
    let seen = activities_until(&mut terms, &id, "idle").await?;
    assert!(!seen.iter().any(|a| a == "needs_input"), "{seen:?}");
    // Nobody watched, and it finished: that is news.
    wait_attention(&ctx, &id).await?;
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn input_before_the_first_prompt_is_not_echoed_ahead_of_it() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    // A slow startup file widens the window in which typed input is echoed.
    std::fs::write(dir.path().join(".bashrc"), "sleep 0.3\nPS1='prompt$ '\n")?;
    let id = create(
        &ctx,
        // macOS's bash otherwise starts with a notice that zsh is the default.
        json!({"workspace_id": "wks_1", "command": "bash",
               "env": {"HOME": dir.path().to_string_lossy(),
                       "BASH_SILENCE_DEPRECATION_WARNING": "1"}}),
    )
    .await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "echo hi\r"}),
    )
    .await?;
    let text = eventually("the command's output", || async {
        let text = capture(&ctx, &id).await?;
        Ok(text.contains("\nhi").then_some(text))
    })
    .await?;
    assert!(text.starts_with("prompt$ echo hi\nhi"), "{text:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn a_flood_is_not_held_back_by_the_mirror() -> anyhow::Result<()> {
    // Parsing `yes` runs near 1 MB/s even in release, so 20 MB within 15 s
    // means the reader did not wait for the mirror. The flood itself takes
    // about 8 s on a Mac, so the usual 10 s `wait_exit` is too tight there
    // under load. `-opost`: the kernel's newline translation alone is about
    // that slow.
    let (_dir, ctx) = setup().await?;
    let started = std::time::Instant::now();
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh",
               "args": ["-c", "stty -opost; yes | head -c 20000000; stty opost; echo; echo DO''NE"]}),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        while wait_exit(&ctx, &id).await.is_err() {}
    })
    .await
    .map_err(|_| anyhow::anyhow!("20 MB of yes took over 15 s"))?;
    eprintln!("20 MB of yes in {:?}", started.elapsed());
    // The mirror skipped most of it but shows the end.
    assert!(capture(&ctx, &id).await?.contains("DONE"));
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn scrollback_is_bounded_by_config() -> anyhow::Result<()> {
    let (_dir, ctx) = setup_full("scrollback = 100", |_| {}).await?;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "seq", "args": ["1", "500"]}),
    )
    .await?;
    wait_exit(&ctx, &id).await?;
    let cap = call(
        &ctx,
        "terminal.capture",
        json!({"id": id, "scrollback": 1000}),
    )
    .await?;
    let lines: Vec<&str> = cap["text"].as_str().unwrap_or_default().lines().collect();
    // 100 history rows above the 24-row screen, whose last row is the empty one after 500.
    assert_eq!(lines.first(), Some(&"378"), "{lines:?}");
    assert_eq!(lines.last(), Some(&"500"));
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn rename_updates_title_and_tells_subscribers() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sleep", "args": ["5"]}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let renamed = call(
        &ctx,
        "terminal.rename",
        json!({"id": id, "title": "  build server  "}),
    )
    .await?;
    assert_eq!(renamed["id"], json!(id));
    assert_eq!(renamed["title"], "build server");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match terms.events.next().await {
                Some(SubEvent::Delta { delta, .. })
                    if delta["item"]["id"] == id && delta["item"]["title"] == "build server" =>
                {
                    return Ok(());
                }
                Some(_) => {}
                None => anyhow::bail!("terminals stream ended"),
            }
        }
    })
    .await??;
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert_eq!(list[0]["title"], "build server");

    for bad in ["", "   ", &"x".repeat(201)] {
        let err = call(&ctx, "terminal.rename", json!({"id": id, "title": bad}))
            .await
            .err();
        assert_eq!(err.map(|e| e.code), Some("bad_request".into()), "{bad:?}");
    }
    let err = call(
        &ctx,
        "terminal.rename",
        json!({"id": "trm_none", "title": "x"}),
    )
    .await
    .err();
    assert_eq!(err.map(|e| e.code), Some("not_found".into()));
    // Client-only: an agent in the same workspace may not rename.
    let agent = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    assert!(
        ctx.call_local(
            agent,
            "terminal.rename",
            json!({"id": id, "title": "y"}),
            None,
            None
        )
        .await
        .is_err()
    );
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn agents_get_a_plain_shell_inside_their_workspace() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    std::fs::create_dir_all(dir.path().join("sub"))?;
    let outside = tempfile::tempdir()?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), dir.path().join("escape"))?;
    let agent = Caller::Agent {
        name: "a".into(),
        agent_id: "agt_1".into(),
        workspace_id: "wks_1".into(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let as_agent = |params: Value| {
        let ctx = ctx.clone();
        let agent = agent.clone();
        async move {
            ctx.call_local(agent, "terminal.create", params, None, None)
                .await
        }
    };
    let code = |r: ApiResult<Value>| r.err().map(|e| e.code);

    for extra in [
        json!({"command": "sh"}),
        json!({"args": ["-c", "id"]}),
        json!({"env": {"X": "1"}}),
        json!({"command": "sh", "args": ["-c", "id"], "cwd": "/"}),
    ] {
        let mut p = json!({"workspace_id": "wks_1"});
        for (k, v) in extra.as_object().into_iter().flatten() {
            p[k] = v.clone();
        }
        assert_eq!(code(as_agent(p).await), Some("forbidden".into()), "{extra}");
    }
    let outside_path = outside.path().to_string_lossy().to_string();
    for cwd in ["/", "..", "sub/../..", outside_path.as_str(), "escape"] {
        let r = as_agent(json!({"workspace_id": "wks_1", "cwd": cwd})).await;
        assert_eq!(code(r), Some("forbidden".into()), "{cwd}");
    }
    let r = as_agent(json!({"workspace_id": "wks_1", "cwd": "missing"})).await;
    assert_eq!(code(r), Some("bad_request".into()));
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));

    // A plain shell, in the workspace or a directory inside it.
    let sub = dir.path().join("sub").to_string_lossy().to_string();
    for cwd in [None, Some("sub"), Some(sub.as_str())] {
        let mut p = json!({"workspace_id": "wks_1", "title": "mine"});
        if let Some(c) = cwd {
            p["cwd"] = json!(c);
        }
        let t = as_agent(p).await?;
        assert_eq!(t["title"], "mine");
        call(&ctx, "terminal.remove", json!({"id": t["id"]})).await?;
    }
    // Clients keep the full surface.
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "true", "cwd": outside_path, "env": {"X": "1"}}),
    )
    .await?;
    call(&ctx, "terminal.remove", json!({"id": t["id"]})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn size_and_title_are_bounded() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let code = |r: ApiResult<Value>| r.err().map(|e| e.code);
    let bad = Some("bad_request".to_string());
    // The mirror allocates every cell: a huge terminal would exhaust memory.
    for (cols, rows) in [(1001, 24), (80, 501), (0, 24), (80, 0), (65535, 65535)] {
        let p = json!({"workspace_id": "wks_1", "command": "sh", "cols": cols, "rows": rows});
        assert_eq!(
            code(call(&ctx, "terminal.create", p).await),
            bad,
            "{cols}x{rows}"
        );
    }
    let long = "x".repeat(201);
    for title in ["", "   ", long.as_str()] {
        let p = json!({"workspace_id": "wks_1", "command": "sh", "title": title});
        assert_eq!(
            code(call(&ctx, "terminal.create", p).await),
            bad,
            "{title:?}"
        );
    }
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh", "cols": 1000, "rows": 500, "title": "  build  "}),
    )
    .await?;
    assert_eq!(
        (t["cols"].clone(), t["rows"].clone()),
        (json!(1000), json!(500))
    );
    assert_eq!(t["title"], "build");
    let id = t["id"].as_str().unwrap_or_default();
    for (cols, rows) in [(1001, 24), (80, 501), (0, 24), (65535, 65535)] {
        let p = json!({"id": id, "cols": cols, "rows": rows});
        assert_eq!(
            code(call(&ctx, "terminal.resize", p).await),
            bad,
            "{cols}x{rows}"
        );
    }
    let r = call(
        &ctx,
        "terminal.resize",
        json!({"id": id, "cols": 1, "rows": 1}),
    )
    .await?;
    assert_eq!((r["cols"].clone(), r["rows"].clone()), (json!(1), json!(1)));
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// A bash terminal with `bashrc` as `~/.bashrc`, watched from the start.
async fn bash_with_rc(
    ctx: &Ctx,
    dir: &tempfile::TempDir,
    bashrc: &str,
) -> anyhow::Result<(String, Subscription)> {
    std::fs::write(dir.path().join(".bashrc"), bashrc)?;
    let id = create(
        ctx,
        json!({"workspace_id": "wks_1", "command": "bash",
               "env": {"HOME": dir.path().to_string_lossy()}}),
    )
    .await?;
    let out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    Ok((id, out))
}

#[tokio::test]
async fn bash_prompt_command_sees_the_exit_status() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let (id, mut out) = bash_with_rc(&ctx, &dir, "PROMPT_COMMAND='echo status=$?'\n").await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "false\r"})).await?;
    read_until(&mut out, "status=1").await?;
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn bash_integration_works_under_set_u() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let (id, mut out) = bash_with_rc(&ctx, &dir, "set -u\n").await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "false\r"})).await?;
    let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
    assert!(!seen.contains("unbound variable"), "{seen:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// Startup that never reaches our prompt but prints text (here bash's rc
/// execs `sh`) gets its held input after a short wait, not the full 3 s.
#[tokio::test]
async fn held_input_is_released_early_when_no_prompt_mark_comes() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let started = std::time::Instant::now();
    let (id, mut out) = bash_with_rc(&ctx, &dir, "echo welcome\nexec sh\n").await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "echo HE''LD\r"}),
    )
    .await?;
    read_until(&mut out, "HELD").await?;
    let took = started.elapsed();
    assert!(took < Duration::from_millis(2500), "held for {took:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// A program that floods queries and never reads its input: the answers
/// must not fill its input queue or hold up the user's keys, so Ctrl-C
/// still reaches it.
#[tokio::test]
async fn query_flood_does_not_block_input() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    // Non-canonical (a full input queue blocks writes), signals on.
    let script = r#"stty -icanon -echo; while :; do printf '\033[c\033[c\033[c\033[c'; done"#;
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c", script]}),
    )
    .await?;
    // Long enough to fill the pty's input queue many times over with answers.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let sent = tokio::time::timeout(
        Duration::from_secs(5),
        call(&ctx, "terminal.input", json!({"id": id, "data": "\u{3}"})),
    )
    .await;
    assert!(matches!(sent, Ok(Ok(_))), "input stuck: {sent:?}");
    let t = wait_exit(&ctx, &id).await?;
    assert_eq!(t["exit_code"], 130);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// The zsh to test with: `PASEO_TEST_ZSH`, else `zsh` on `PATH`. `None`
/// skips the zsh tests; a `PASEO_TEST_ZSH` that names no file fails them.
fn zsh() -> Option<String> {
    if let Some(z) = std::env::var_os("PASEO_TEST_ZSH").filter(|z| !z.is_empty()) {
        let z = std::path::PathBuf::from(z);
        assert!(z.is_file(), "PASEO_TEST_ZSH={} does not exist", z.display());
        return Some(z.to_string_lossy().into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("zsh"))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into())
}

/// A zsh terminal with `HOME` at `home` and the extra `env`, watched from the
/// start. `None` when there is no zsh.
async fn zsh_in(
    ctx: &Ctx,
    home: &std::path::Path,
    args: Value,
    env: Value,
) -> anyhow::Result<Option<(String, Subscription)>> {
    let Some(zsh) = zsh() else {
        eprintln!("no zsh: skipped (set PASEO_TEST_ZSH or put zsh on PATH)");
        return Ok(None);
    };
    let mut env = env;
    env["HOME"] = json!(home.to_string_lossy());
    let id = create(
        ctx,
        json!({"workspace_id": "wks_1", "command": zsh, "args": args, "env": env}),
    )
    .await?;
    let out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    Ok(Some((id, out)))
}

/// Prints what the startup files set, then fails, so `D;1` ends the output.
const ZSH_PROBE: &str = "echo \"rc=${FROM_RC-} env=${FROM_ENV-} profile=${FROM_PROFILE-} \
login=${FROM_LOGIN-} zdotdir=${ZDOTDIR-unset}\"; hi; myfn; false\r";

fn write_zsh_files(dir: &std::path::Path, tag: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(".zshenv"), format!("export FROM_ENV={tag}\n"))?;
    std::fs::write(
        dir.join(".zshrc"),
        format!("FROM_RC={tag}\nalias hi='echo alias-{tag}'\nmyfn() {{ echo fn-{tag}; }}\n"),
    )?;
    std::fs::write(dir.join(".zprofile"), format!("FROM_PROFILE={tag}\n"))?;
    std::fs::write(dir.join(".zlogin"), format!("FROM_LOGIN={tag}\n"))?;
    Ok(())
}

#[tokio::test]
async fn zsh_gets_shell_integration() -> anyhow::Result<()> {
    // Only the OSC 633 `D` mark can raise attention within the minute.
    let (dir, ctx) = setup_full("idle_ms = 60000", |_| {}).await?;
    let home = dir.path().join("user");
    write_zsh_files(&home, "home")?;
    // A plain `zsh` reads .zshenv and .zshrc; `zsh -l` the login files too.
    for (args, profile, login) in [(json!([]), "", ""), (json!(["-l"]), "home", "home")] {
        let Some((id, mut out)) = zsh_in(&ctx, &home, args, json!({})).await? else {
            return Ok(());
        };
        call(&ctx, "terminal.input", json!({"id": id, "data": ZSH_PROBE})).await?;
        let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
        assert!(seen.contains("\x1b]633;A\x07"), "{seen:?}");
        assert!(seen.contains("\x1b]633;C\x07"), "{seen:?}");
        let want = format!("rc=home env=home profile={profile} login={login} zdotdir=unset");
        assert!(seen.contains(&want), "want {want:?} in {seen:?}");
        assert!(seen.contains("alias-home"), "{seen:?}");
        assert!(seen.contains("fn-home"), "{seen:?}");
        let t = eventually("activity on the terminal", || async {
            let list = call(&ctx, "terminal.list", json!({})).await?;
            Ok(list
                .as_array()
                .and_then(|a| a.iter().find(|t| t["id"] == id && t["last_exit_code"] == 1))
                .cloned())
        })
        .await?;
        assert_eq!(t["activity"], "idle");
        // An empty line runs nothing: no `D` for it.
        call(
            &ctx,
            "terminal.input",
            json!({"id": id, "data": "\rtrue\r"}),
        )
        .await?;
        let seen = read_until(&mut out, "\x1b]633;D;0\x07").await?;
        assert_eq!(seen.matches("\x1b]633;D;").count(), 1, "{seen:?}");
        drop(out);
        // Unwatched, the `D` raises attention at once.
        call(&ctx, "terminal.input", json!({"id": id, "data": "true\r"})).await?;
        wait_attention(&ctx, &id).await?;
        call(&ctx, "terminal.remove", json!({"id": id})).await?;
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn zsh_reads_the_users_zdotdir_and_restores_it() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let home = dir.path().join("user");
    write_zsh_files(&home, "home")?;
    let zdot = dir.path().join("zdot");
    write_zsh_files(&zdot, "zdot")?;
    let zdot_s = zdot.to_string_lossy().to_string();
    for args in [json!([]), json!(["-l"])] {
        let login = args != json!([]);
        let Some((id, mut out)) =
            zsh_in(&ctx, &home, args, json!({"ZDOTDIR": zdot_s.clone()})).await?
        else {
            return Ok(());
        };
        call(&ctx, "terminal.input", json!({"id": id, "data": ZSH_PROBE})).await?;
        let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
        let l = if login { "zdot" } else { "" };
        let want = format!("rc=zdot env=zdot profile={l} login={l} zdotdir={zdot_s}");
        assert!(seen.contains(&want), "want {want:?} in {seen:?}");
        assert!(
            seen.contains("alias-zdot") && seen.contains("fn-zdot"),
            "{seen:?}"
        );
        // Exported, so a child zsh reads the user's files, not ours.
        call(
            &ctx,
            "terminal.input",
            json!({"id": id, "data": "echo \"count=$(env | grep -c '^ZDOTDIR=') [${PASEO_ZSH_ZDOTDIR-}]\"; false\r"}),
        )
        .await?;
        let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
        assert!(seen.contains("count=1 []"), "{seen:?}");
        call(&ctx, "terminal.remove", json!({"id": id})).await?;
    }
    ctx.cancel.cancel();
    Ok(())
}

/// The common `~/.zshenv` that moves everything else under `~/.config/zsh`.
#[tokio::test]
async fn zsh_follows_a_zdotdir_set_in_zshenv() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let home = dir.path().join("user");
    let conf = home.join(".config/zsh");
    write_zsh_files(&conf, "conf")?;
    std::fs::write(
        home.join(".zshenv"),
        "export FROM_ENV=home\nexport ZDOTDIR=\"$HOME/.config/zsh\"\n",
    )?;
    let conf_s = conf.to_string_lossy().to_string();
    for (args, l) in [(json!([]), ""), (json!(["-l"]), "conf")] {
        let Some((id, mut out)) = zsh_in(&ctx, &home, args, json!({})).await? else {
            return Ok(());
        };
        call(&ctx, "terminal.input", json!({"id": id, "data": ZSH_PROBE})).await?;
        let seen = read_until(&mut out, "\x1b]633;D;1\x07").await?;
        // zsh itself reads .zshenv only from the first ZDOTDIR.
        let want = format!("rc=conf env=home profile={l} login={l} zdotdir={conf_s}");
        assert!(seen.contains(&want), "want {want:?} in {seen:?}");
        call(&ctx, "terminal.remove", json!({"id": id})).await?;
    }
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn zsh_activity_follows_the_shell() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    let Some((id, out)) = zsh_in(&ctx, dir.path(), json!([]), json!({})).await? else {
        return Ok(());
    };
    drop(out);
    wait_activity(&mut terms, &id, "idle").await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "printf 'Continue? [y/n] '; read x\r"}),
    )
    .await?;
    wait_activity(&mut terms, &id, "running").await?;
    wait_activity(&mut terms, &id, "needs_input").await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "y\r"})).await?;
    let t = wait_activity(&mut terms, &id, "idle").await?;
    assert_eq!(t["last_exit_code"], 0);
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "(exit 7)\r"}),
    )
    .await?;
    wait_activity(&mut terms, &id, "running").await?;
    let t = wait_activity(&mut terms, &id, "idle").await?;
    assert_eq!(t["last_exit_code"], 7);
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn zsh_input_before_the_first_prompt_is_held() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    std::fs::write(dir.path().join(".zshrc"), "sleep 0.3\nPS1='prompt$ '\n")?;
    let Some((id, out)) = zsh_in(&ctx, dir.path(), json!([]), json!({})).await? else {
        return Ok(());
    };
    drop(out);
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "echo hi\r"}),
    )
    .await?;
    let text = eventually("the command's output", || async {
        let text = capture(&ctx, &id).await?;
        Ok(text.contains("\nhi").then_some(text))
    })
    .await?;
    assert!(text.starts_with("prompt$ echo hi\nhi"), "{text:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

/// A `.zshrc` under `nounset` that assigns `precmd_functions` and has its
/// own precmd reading `$?`.
#[tokio::test]
async fn zsh_hooks_survive_the_users_zshrc() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    std::fs::write(
        dir.path().join(".zshrc"),
        "setopt nounset\nmy_precmd() { echo \"status=$?\"; }\n\
         precmd_functions=(my_precmd)\npreexec_functions=()\n",
    )?;
    let Some((id, mut out)) = zsh_in(&ctx, dir.path(), json!([]), json!({})).await? else {
        return Ok(());
    };
    call(&ctx, "terminal.input", json!({"id": id, "data": "false\r"})).await?;
    let seen = read_until(&mut out, "status=1").await?;
    let seen = seen
        + &read_until(&mut out, "\x1b]633;A\x07")
            .await
            .unwrap_or_default();
    assert!(seen.contains("\x1b]633;C\x07"), "{seen:?}");
    assert!(seen.contains("\x1b]633;D;1\x07"), "{seen:?}");
    assert!(!seen.contains("parameter not set"), "{seen:?}");
    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn env_exit_info_and_signal() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let mut events = ctx.events.subscribe();
    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sh",
               "args": ["-c", "echo \"tp=$TERM_PROGRAM\"; for i in $(seq 1 20); do echo line$i; done; exit 4"]}),
    )
    .await?;
    let ev = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let e = events.recv().await?;
            if e.kind == "terminal.exited" && e.data["id"] == id.as_str() {
                return anyhow::Ok(e.data);
            }
        }
    })
    .await??;
    assert_eq!(ev["exit_code"], 4);
    assert_eq!(ev["signal"], Value::Null);
    let lines: Vec<String> = (9..=20).map(|i| format!("line{i}")).collect();
    assert_eq!(ev["last_output"], json!(lines));
    assert!(capture(&ctx, &id).await?.contains("tp=kitty"));

    let id = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "sleep", "args": ["30"]}),
    )
    .await?;
    call(&ctx, "terminal.kill", json!({"id": id})).await?;
    let ev = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let e = events.recv().await?;
            if e.kind == "terminal.exited" && e.data["id"] == id.as_str() {
                return anyhow::Ok(e.data);
            }
        }
    })
    .await??;
    assert_eq!(ev["exit_code"], 129);
    assert_eq!(ev["signal"], 1);
    ctx.cancel.cancel();
    Ok(())
}

async fn title(ctx: &Ctx, id: &str) -> anyhow::Result<String> {
    let t = call(ctx, "terminal.list", json!({})).await?;
    Ok(t.as_array()
        .and_then(|a| a.iter().find(|t| t["id"] == id))
        .and_then(|t| t["title"].as_str())
        .unwrap_or_default()
        .to_string())
}

#[tokio::test]
async fn titles_follow_the_program_until_renamed() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(&ctx, json!({"workspace_id": "wks_1", "command": "cat"})).await?;
    assert_eq!(title(&ctx, &id).await?, "cat");
    // `cat` prints each input line back; a burst settles on the last title.
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "\u{1b}]2;one\u{7}\u{1b}]0;tw\u{1}o\u{7}\n"}),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(title(&ctx, &id).await?, "cat", "not debounced");
    eventually("title", || async {
        Ok((title(&ctx, &id).await? == "two").then_some(()))
    })
    .await?;
    // Clearing the title goes back to the default.
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "\u{1b}]2;\u{7}\n"}),
    )
    .await?;
    eventually("default title", || async {
        Ok((title(&ctx, &id).await? == "cat").then_some(()))
    })
    .await?;
    call(&ctx, "terminal.rename", json!({"id": id, "title": "mine"})).await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": id, "data": "\u{1b}]2;later\u{7}marker\n"}),
    )
    .await?;
    let mut out = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    let _ = read_until(&mut out, "marker").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(title(&ctx, &id).await?, "mine");

    // A named terminal keeps its name.
    let named = create(
        &ctx,
        json!({"workspace_id": "wks_1", "command": "cat", "title": "named"}),
    )
    .await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": named, "data": "\u{1b}]2;other\u{7}\n"}),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(title(&ctx, &named).await?, "named");
    ctx.cancel.cancel();
    Ok(())
}

/// An agent hook in a terminal reports with the env the terminal was given;
/// the report sets the activity and raises attention as the hook says.
#[tokio::test]
async fn agent_hook_reports_move_activity_and_attention() -> anyhow::Result<()> {
    use paseo_terminals::agent_hooks::{self, HookState};
    let (_dir, ctx) = setup().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    eventually("listening", || async {
        Ok(ctx.loopback_url("").map(|_| ()))
    })
    .await?;

    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c",
            "echo \"id=$PASEO_TERMINAL_ID\"; echo \"token=$PASEO_ACTIVITY_TOKEN\"; \
             echo \"url=$PASEO_TERMINAL_ACTIVITY_URL\"; echo end; sleep 30"],
            "env": {"PASEO_ACTIVITY_TOKEN": "inherited", "PASEO_TERMINAL_ACTIVITY_URL": "http://elsewhere"}}),
    )
    .await?;
    let id = t["id"].as_str().unwrap_or_default().to_string();
    let text = eventually("env printed", || async {
        let cap = call(&ctx, "terminal.capture", json!({"id": id})).await?;
        let text = cap["text"].as_str().unwrap_or_default().to_string();
        Ok(text.contains("end").then_some(text))
    })
    .await?;
    let var = |k: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(&format!("{k}=")))
            .map(str::to_string)
            .filter(|v| !v.is_empty())
    };
    assert_eq!(var("id").as_deref(), Some(id.as_str()));
    let token = var("token").unwrap_or_default();
    assert_eq!(token.len(), 64, "{text}");
    let url = var("url").unwrap_or_default();
    assert!(
        url.starts_with("http://127.0.0.1:") && url.ends_with("/api/terminal-activity"),
        "{text}"
    );

    let env = {
        let (id, token, url) = (id.clone(), token.clone(), url.clone());
        move |k: &str| match k {
            "PASEO_TERMINAL_ID" => Some(id.clone()),
            "PASEO_ACTIVITY_TOKEN" => Some(token.clone()),
            "PASEO_TERMINAL_ACTIVITY_URL" => Some(url.clone()),
            _ => None,
        }
    };
    let hook = |agent: &'static str, event: &'static str, input: Option<&'static str>| {
        let env = env.clone();
        tokio::task::spawn_blocking(move || {
            agent_hooks::run_hook(env, agent, event, &mut input.map(str::to_string))
        })
    };
    let activity = || async {
        let list = call(&ctx, "terminal.list", json!({})).await?;
        anyhow::Ok(list[0]["activity"].clone())
    };

    assert_eq!(hook("claude", "UserPromptSubmit", None).await?, Some(204));
    assert_eq!(activity().await?, "running");
    assert_eq!(call(&ctx, "attention.list", json!({})).await?, json!([]));
    // The turn ends: idle, and `finished` for nobody watching.
    assert_eq!(hook("claude", "Stop", None).await?, Some(204));
    assert_eq!(activity().await?, "idle");
    assert_eq!(wait_attention(&ctx, &id).await?, "finished");
    // A new turn clears it; a question raises `needs_input`.
    assert_eq!(hook("codex", "PreToolUse", None).await?, Some(204));
    assert_eq!(call(&ctx, "attention.list", json!({})).await?, json!([]));
    let idle_prompt = Some(r#"{"notification_type":"idle_prompt"}"#);
    assert_eq!(
        hook("claude", "Notification", idle_prompt).await?,
        Some(204)
    );
    assert_eq!(activity().await?, "needs_input");
    assert_eq!(wait_attention(&ctx, &id).await?, "needs_input");

    // Refusals: a wrong token or terminal, a bad body, a browser.
    let body = |id: &str, token: &str| {
        json!({"terminalId": id, "token": token, "state": HookState::Idle}).to_string()
    };
    let post = |b: String| {
        let url = url.clone();
        tokio::task::spawn_blocking(move || agent_hooks::post(&url, &b))
    };
    assert_eq!(post(body(&id, "x".repeat(64).as_str())).await?, Some(403));
    assert_eq!(post(body("trm_nope", &token)).await?, Some(403));
    assert_eq!(post("{\"terminalId\":1}".into()).await?, Some(400));
    let browser = raw_post(&url, &body(&id, &token), "Origin: http://evil.test\r\n").await?;
    assert_eq!(browser, 403);
    assert_eq!(activity().await?, "needs_input");

    // After exit the token is dead.
    call(&ctx, "terminal.kill", json!({"id": id})).await?;
    wait_exit(&ctx, &id).await?;
    assert_eq!(post(body(&id, &token)).await?, Some(403));
    ctx.cancel.cancel();
    Ok(())
}

/// A raw HTTP POST with extra header lines; the status code.
async fn raw_post(url: &str, body: &str, headers: &str) -> anyhow::Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rest = url.trim_start_matches("http://");
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let mut s = tokio::net::TcpStream::connect(authority).await?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await?;
    let mut out = String::new();
    s.read_to_string(&mut out).await?;
    Ok(out.split(' ').nth(1).unwrap_or_default().parse()?)
}

/// The app shows a terminal under its own id before the host answers.
#[tokio::test]
async fn a_client_chooses_a_new_terminals_id() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let create = |id: &str| {
        let params = json!({"workspaceId": "wks_1", "cwd": dir.path(), "requestId": "r",
            "command": "cat", "terminalId": id});
        call(&ctx, "terminal.session.create", params)
    };
    // Two creates at once: one gets the id, the other is told that it is taken.
    let (a, b) = tokio::join!(
        create("trm_0123456789abcdef"),
        create("trm_0123456789abcdef")
    );
    let (made, refused) = match (a?, b?) {
        (a, b) if a["error"].is_null() => (a, b),
        (a, b) => (b, a),
    };
    assert_eq!(made["terminal"]["id"], "trm_0123456789abcdef", "{made}");
    assert_eq!(refused["error"], "terminal_id_in_use", "{refused}");
    assert_eq!(
        create("trm_0123456789abcdef").await?["error"],
        "terminal_id_in_use"
    );
    for bad in ["", "a b", "../x", "térm", &"x".repeat(257)] {
        let r = create(bad).await?;
        assert!(
            r["terminal"].is_null() && r["error"].is_string(),
            "{bad}: {r}"
        );
    }
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    // A failed create and a closed terminal free their ids.
    let missing = json!({"workspaceId": "wks_1", "cwd": dir.path(), "requestId": "r",
        "command": "/nonexistent-paseo-test-executable", "terminalId": "trm_again"});
    assert!(call(&ctx, "terminal.session.create", missing).await?["error"].is_string());
    assert!(create("trm_again").await?["error"].is_null());
    let close = json!({"requestId": "c", "terminalId": "trm_again"});
    call(&ctx, "terminal.session.close", close).await?;
    assert!(create("trm_again").await?["error"].is_null());
    Ok(())
}

#[tokio::test]
async fn shared_terminal_session_launch_and_close() -> anyhow::Result<()> {
    let (dir, ctx) = setup().await?;
    let cwd = dir.path().join("nested");
    std::fs::create_dir(&cwd)?;
    for invalid in [
        json!({"agentId":"old"}),
        json!({"command":"/nonexistent-paseo-test-executable"}),
        json!({"workspaceId":"wks_archived"}),
        json!({"workspaceId":"missing"}),
    ] {
        let mut params = invalid;
        params["requestId"] = json!("failed");
        params["cwd"] = json!(cwd);
        let result = call(&ctx, "terminal.session.create", params).await?;
        assert_eq!(result["requestId"], "failed");
        assert!(
            result["terminal"].is_null() && result["error"].is_string(),
            "{result}"
        );
    }
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    let mut terms = ctx
        .subscribe_local(client(), "terminals", json!({}), None)
        .await?;
    let result = call(
        &ctx,
        "terminal.session.create",
        json!({
            "workspaceId":"wks_1", "cwd":cwd,"name":"build","requestId":"make",
            "size":{"rows":31,"cols":151},"command":"sh",
            "args":["-c",r#"pwd; echo "$COLORFGBG"; stty size; exec cat"#],
            "client":"one","defaultColors":{"foreground":"#111","background":"#fff"},
        }),
    )
    .await?;
    let id = result["terminal"]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("{result}"))?;
    assert_eq!(result["createdTerminal"]["id"], id);
    assert_eq!(result["terminal"]["cwd"], json!(cwd));
    assert_eq!(result["terminal"]["name"], "build");
    assert_eq!(result["requestId"], "make");
    let mut stream = ctx
        .subscribe_local(client(), "terminal.output", json!({"id":id}), None)
        .await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id":id,"data":"héllo 世界\r"}),
    )
    .await?;
    let text: String = eventually("typed input", || async {
        let text = capture(&ctx, id).await?;
        Ok((text.contains("héllo 世界") && text.contains("31 151")).then_some(text))
    })
    .await?;
    assert!(
        text.contains(&*std::fs::canonicalize(cwd)?.to_string_lossy()) && text.contains("0;15"),
        "{text}"
    );
    let good = "🌍".repeat(100);
    for (title, error) in [
        (" \u{feff}".to_string(), Some("Title is required")),
        (format!("{good}x"), Some("Title is too long")),
        (format!(" {good} "), None),
    ] {
        let renamed = call(
            &ctx,
            "terminal.session.rename",
            json!({"terminalId":id,"title":title,"requestId":"rename"}),
        )
        .await?;
        assert_eq!(
            renamed,
            json!({"requestId":"rename","success":error.is_none(),"error":error})
        );
    }
    assert_eq!(
        call(&ctx, "terminal.list", json!({})).await?[0]["title"],
        good
    );
    for request in ["close", "repeat"] {
        let closed = call(
            &ctx,
            "terminal.session.close",
            json!({"terminalId":id,"requestId":request}),
        )
        .await?;
        assert_eq!(
            closed,
            json!({"terminalId":id,"requestId":request,"success":true})
        );
    }
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    let missing = call(
        &ctx,
        "terminal.session.rename",
        json!({"terminalId":id,"title":"lost","requestId":"missing"}),
    )
    .await?;
    assert_eq!(missing["error"], "Terminal not found");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut exited = false;
        while let Some(event) = terms.events.next().await {
            if let SubEvent::Delta { delta, .. } = event {
                if delta["op"] == "remove" && delta["id"] == id {
                    break;
                }
                if delta["item"]["id"] == id && delta["item"]["running"] == false {
                    exited = true;
                }
            }
        }
        assert!(exited);
        while stream.events.next().await.is_some() {}
    })
    .await?;
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn shared_terminal_session_legacy_kill_retains_exited_row() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(
        &ctx,
        json!({"workspace_id":"wks_1","command":"sleep","args":["60"]}),
    )
    .await?;
    call(&ctx, "terminal.kill", json!({"id":id})).await?;
    assert_eq!(wait_exit(&ctx, &id).await?["running"], false);
    let result = call(
        &ctx,
        "terminal.session.close",
        json!({"terminalId":id,"requestId":"after"}),
    )
    .await?;
    assert_eq!(result["success"], true);
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn shared_terminal_close_reports_manager_failure_and_allows_retry() -> anyhow::Result<()> {
    let (_dir, ctx) = setup().await?;
    let id = create(
        &ctx,
        json!({"workspace_id":"wks_1","command":"sleep","args":["60"]}),
    )
    .await?;
    ctx.db.call(|db| {
        db.execute_batch("CREATE TRIGGER refuse_close BEFORE DELETE ON terminals BEGIN SELECT RAISE(ABORT, 'cannot delete'); END;")?;
        Ok(())
    }).await?;
    let params = json!({"terminalId":id,"requestId":"close"});
    let failed = call(&ctx, "terminal.session.close", params.clone()).await?;
    assert_eq!(
        failed,
        json!({"terminalId":id,"requestId":"close","success":false})
    );
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["running"], false);
    ctx.db
        .call(|db| {
            db.execute_batch("DROP TRIGGER refuse_close")?;
            Ok(())
        })
        .await?;
    let closed = call(&ctx, "terminal.session.close", params).await?;
    assert_eq!(closed["success"], true);
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    let count: i64 = ctx
        .db
        .call(|db| Ok(db.query_row("SELECT COUNT(*) FROM terminals", [], |row| row.get(0))?))
        .await?;
    assert_eq!(count, 0);
    ctx.cancel.cancel();
    Ok(())
}
