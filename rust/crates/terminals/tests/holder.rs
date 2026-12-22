//! The pty-holder (V6): its protocol, and terminals outliving the daemon side.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::protocol::types::{Workspace, WorkspaceKind};
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, SubEvent, Subscription};
use paseo_terminals::holder_proto::{self as proto, Frame};
use paseo_terminals::{HolderSettings, Launch, Manager};
use serde_json::{Value, json};
use tokio::net::UnixStream;

struct FakeWorkspaces {
    path: String,
}

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        if id != "wks_1" {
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
            archived: false,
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
    async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported("test"))
    }
}

/// A daemon's terminal side over `dir` (home and database file shared
/// across "restarts"), starting holders of `version` in this process.
async fn daemon(dir: &Path, version: &str) -> anyhow::Result<Ctx> {
    daemon_with(dir, version, None).await
}

/// [`daemon`] with `[terminals] holder_linger_ms`.
async fn daemon_with(dir: &Path, version: &str, linger_ms: Option<u64>) -> anyhow::Result<Ctx> {
    let mut config = Config {
        home: dir.join("home"),
        ..Default::default()
    };
    if let Some(ms) = linger_ms {
        config.sections.insert(
            "terminals".into(),
            toml::Value::Table(toml::map::Map::from_iter([(
                "holder_linger_ms".to_string(),
                toml::Value::Integer(ms as i64),
            )])),
        );
    }
    let ctx = Ctx::with_db(config, Db::open(&dir.join("paseo.db"))?)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces {
        path: dir.to_string_lossy().into(),
    });
    ctx.services.put(ws);
    ctx.services.put(Arc::new(HolderSettings {
        version: version.into(),
        launch: Launch::InProcess,
        linger: paseo_terminals::holder::LINGER,
    }));
    let mut reg = ctx.new_registry();
    paseo_terminals::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_terminals::start(&ctx).await?;
    Ok(ctx)
}

/// The daemon goes away: background work stops and the holder connections close.
fn stop(ctx: Ctx) {
    ctx.cancel.cancel();
    if let Some(m) = ctx.services.get::<Manager>() {
        m.detach();
    }
}

fn client() -> Caller {
    Caller::client("test")
}

async fn call(ctx: &Ctx, method: &str, params: Value) -> ApiResult<Value> {
    ctx.call_local(client(), method, params, None, None).await
}

async fn read_until(sub: &mut Subscription, needle: &str) -> anyhow::Result<Vec<u8>> {
    let mut acc = Vec::new();
    let found = |acc: &[u8]| String::from_utf8_lossy(acc).contains(needle);
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while !found(&acc) {
            match sub.events.next().await {
                Some(SubEvent::Bytes(b)) => acc.extend_from_slice(&b),
                Some(_) => {}
                None => break,
            }
        }
    })
    .await;
    anyhow::ensure!(
        found(&acc),
        "missing {needle:?} in {:?}",
        String::from_utf8_lossy(&acc)
    );
    Ok(acc)
}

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

struct Raw {
    stream: UnixStream,
    req: u64,
}

impl Raw {
    async fn connect(socket: &Path, version: &str) -> anyhow::Result<(Self, Value)> {
        let mut raw = Self {
            stream: UnixStream::connect(socket).await?,
            req: 0,
        };
        let hello = raw
            .call(json!({"op": "hello", "version": version}), b"")
            .await?;
        Ok((raw, hello))
    }

    async fn send(&mut self, mut head: Value, data: &[u8]) -> anyhow::Result<u64> {
        self.req += 1;
        head["req"] = json!(self.req);
        proto::write_frame(&mut self.stream, &head, data).await?;
        Ok(self.req)
    }

    async fn frame(&mut self) -> anyhow::Result<Frame> {
        tokio::time::timeout(Duration::from_secs(10), proto::read_frame(&mut self.stream))
            .await??
            .ok_or_else(|| anyhow::anyhow!("holder closed"))
    }

    /// One request and its result; stream events of other requests are skipped.
    async fn call(&mut self, head: Value, data: &[u8]) -> anyhow::Result<Value> {
        let req = self.send(head, data).await?;
        loop {
            let f = self.frame().await?;
            if f.head["req"] != req || f.head.get("ev").is_some() {
                continue;
            }
            if let Some(e) = f.head.get("error") {
                anyhow::bail!("holder error: {e}");
            }
            return Ok(f.head["result"].clone());
        }
    }
}

/// Every operation over the wire, against a holder serving its socket.
#[tokio::test]
async fn holder_protocol_round_trip() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let socket = proto::socket_path(dir.path(), "v-test");
    paseo_terminals::holder::spawn_in_process(
        socket.clone(),
        "v-test".into(),
        paseo_terminals::holder::LINGER,
    );
    let mut raw = eventually("holder socket", || async {
        Ok(Raw::connect(&socket, "v-test").await.ok())
    })
    .await?
    .0;
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&socket)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket mode {mode:o}");
    }
    let (_, hello) = Raw::connect(&socket, "other").await?;
    assert_eq!(hello["version"], "v-test");
    assert_eq!(hello["protocol"], proto::PROTOCOL);

    let created = raw
        .call(
            json!({"op": "create", "id": "t1", "cmd": "cat", "cwd": dir.path(),
                   "env": {"HOLDER_TEST": "1"}, "size": {"cols": 80, "rows": 24}}),
            b"",
        )
        .await?;
    assert_eq!(created["id"], "t1");
    assert!(created["pid"].as_u64().is_some());

    raw.call(json!({"op": "write", "id": "t1"}), b"ping\r")
        .await?;
    let read = raw
        .send(json!({"op": "read", "id": "t1", "from_offset": 0}), b"")
        .await?;
    let mut out = Vec::new();
    let mut started = false;
    while String::from_utf8_lossy(&out).matches("ping").count() < 2 {
        let f = raw.frame().await?;
        assert_eq!(f.head["req"], read);
        if !started {
            assert_eq!(f.head["result"]["start"], 0);
            started = true;
            continue;
        }
        assert_eq!(f.head["ev"], "data");
        assert_eq!(f.head["offset"], out.len() as u64);
        out.extend_from_slice(&f.data);
    }

    raw.call(
        json!({"op": "resize", "id": "t1", "size": {"cols": 100, "rows": 30}}),
        b"",
    )
    .await?;
    let list = raw.call(json!({"op": "list"}), b"").await?;
    let entry: proto::TermEntry = serde_json::from_value(list[0].clone())?;
    assert_eq!(entry.id, "t1");
    assert!(entry.running);
    assert_eq!((entry.size.cols, entry.size.rows), (100, 30));
    assert!(entry.end >= out.len() as u64);

    let killed: proto::TermEntry =
        serde_json::from_value(raw.call(json!({"op": "kill", "id": "t1"}), b"").await?)?;
    assert!(!killed.running);
    assert_eq!(killed.signal, Some(1), "SIGHUP ends cat");
    assert_eq!(killed.exit_code, Some(129));

    let err = raw.call(json!({"op": "bogus"}), b"").await;
    assert!(err.is_err(), "unknown ops are refused");

    raw.call(json!({"op": "forget", "id": "t1"}), b"").await?;
    let list = raw.call(json!({"op": "list"}), b"").await?;
    assert_eq!(list, json!([]));
    drop(raw);
    // Nothing left and no daemon of its version connected: it exits.
    eventually("holder exit", || async {
        Ok((!socket.exists()).then_some(()))
    })
    .await?;
    Ok(())
}

fn id_of(t: &Value) -> String {
    t["id"].as_str().unwrap_or_default().to_string()
}

fn socket(dir: &Path, version: &str) -> PathBuf {
    proto::socket_path(&dir.join("home"), version)
}

/// The daemon side goes away and comes back: the terminal is still running,
/// with its title, and output resumes from the byte offset a client reached.
#[tokio::test]
async fn terminals_survive_a_daemon_restart() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = daemon(dir.path(), "v1").await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "cat", "title": "kept"}),
    )
    .await?;
    let id = id_of(&t);
    let mut sub = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "one\r"})).await?;
    let got = read_until(&mut sub, "one\r\none").await?;
    let offset = sub.seq + got.len() as u64;
    drop(sub);
    stop(ctx);

    let ctx = daemon(dir.path(), "v1").await?;
    let list = call(&ctx, "terminal.list", json!({})).await?;
    let t = list
        .as_array()
        .and_then(|a| a.iter().find(|t| t["id"] == id))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("terminal not recovered: {list}"))?;
    assert_eq!(t["title"], "kept");
    assert_eq!(t["running"], true);

    // A client that got to `offset` before the restart gets only what follows.
    let mut resumed = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), Some(offset))
        .await?;
    assert!(resumed.snapshot.is_none(), "resumed without a snapshot");
    assert_eq!(resumed.seq, offset);
    call(&ctx, "terminal.input", json!({"id": id, "data": "two\r"})).await?;
    let rest = read_until(&mut resumed, "two\r\ntwo").await?;
    assert!(
        !String::from_utf8_lossy(&rest).contains("one"),
        "replayed bytes before the offset: {rest:?}"
    );
    // A new client gets the rebuilt screen.
    let fresh = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    let replay = fresh.snapshot.unwrap_or_default()["replay"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        replay.contains("one") && replay.contains("two"),
        "{replay:?}"
    );

    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    stop(ctx);
    // The removed terminal stays gone after another restart.
    let ctx = daemon(dir.path(), "v1").await?;
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    stop(ctx);
    Ok(())
}

/// A held terminal's agent hook token outlives the daemon: the next daemon
/// accepts the report the terminal's `paseo hooks` sends.
#[tokio::test]
async fn agent_hooks_report_after_a_daemon_restart() -> anyhow::Result<()> {
    use paseo_terminals::agent_hooks;
    let dir = tempfile::tempdir()?;
    let ctx = daemon(dir.path(), "v1").await?;
    let t = call(
        &ctx,
        "terminal.create",
        json!({"workspace_id": "wks_1", "command": "sh", "args": ["-c",
            "echo \"token=$PASEO_ACTIVITY_TOKEN\"; echo end; exec cat"]}),
    )
    .await?;
    let id = id_of(&t);
    let token = eventually("env printed", || async {
        let cap = call(&ctx, "terminal.capture", json!({"id": id})).await?;
        let text = cap["text"].as_str().unwrap_or_default().to_string();
        Ok(text.contains("end").then(|| {
            text.lines()
                .find_map(|l| l.trim().strip_prefix("token="))
                .unwrap_or_default()
                .to_string()
        }))
    })
    .await?;
    assert_eq!(token.len(), 64, "token {token:?}");
    stop(ctx);

    let ctx = daemon(dir.path(), "v1").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let url = eventually("listening", || async {
        Ok(ctx.loopback_url(agent_hooks::ACTIVITY_PATH))
    })
    .await?;
    let report = |token: String| {
        let (id, url) = (id.clone(), url.clone());
        tokio::task::spawn_blocking(move || {
            let env = move |k: &str| match k {
                agent_hooks::ENV_TERMINAL_ID => Some(id.clone()),
                agent_hooks::ENV_TOKEN => Some(token.clone()),
                agent_hooks::ENV_URL => Some(url.clone()),
                _ => None,
            };
            agent_hooks::run_hook(env, "claude", "UserPromptSubmit", &mut None::<String>)
        })
    };
    assert_eq!(report("wrong".into()).await?, Some(403));
    assert_eq!(report(token).await?, Some(204));
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert_eq!(list[0]["activity"], "running", "{list}");
    // Input still reaches the program.
    let mut sub = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "again\r"})).await?;
    read_until(&mut sub, "again\r\nagain").await?;

    call(&ctx, "terminal.remove", json!({"id": id})).await?;
    stop(ctx);
    Ok(())
}

/// After an upgrade the old holder keeps its terminals, new ones go to the
/// new holder, and the old one exits once its last terminal is gone.
#[tokio::test]
async fn version_mismatch_keeps_old_terminals() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let ctx = daemon(dir.path(), "old").await?;
    let old = id_of(
        &call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "cat"}),
        )
        .await?,
    );
    stop(ctx);

    let ctx = daemon(dir.path(), "new").await?;
    let new = id_of(
        &call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "cat"}),
        )
        .await?,
    );
    let list = call(&ctx, "terminal.list", json!({})).await?;
    let ids: Vec<&str> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["running"] == true)
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(
        ids.contains(&old.as_str()) && ids.contains(&new.as_str()),
        "{list}"
    );
    let m = ctx
        .services
        .get::<Manager>()
        .ok_or_else(|| anyhow::anyhow!("no manager"))?;
    let mut holders: Vec<(String, usize)> = m
        .holders()
        .into_iter()
        .map(|h| (h.version, h.terminals))
        .collect();
    holders.sort();
    assert_eq!(holders, vec![("new".into(), 1), ("old".into(), 1)]);
    assert!(socket(dir.path(), "old").exists() && socket(dir.path(), "new").exists());

    // The old holder's terminal still works.
    let mut sub = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": old}), None)
        .await?;
    call(
        &ctx,
        "terminal.input",
        json!({"id": old, "data": "still\r"}),
    )
    .await?;
    read_until(&mut sub, "still\r\nstill").await?;
    drop(sub);

    // Its last terminal exits: the old holder goes.
    call(&ctx, "terminal.kill", json!({"id": old})).await?;
    let old_socket = socket(dir.path(), "old");
    eventually("old holder exit", || async {
        Ok((!old_socket.exists()).then_some(()))
    })
    .await?;
    assert!(socket(dir.path(), "new").exists());
    // The exited terminal stays listed with its output.
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert!(
        list.as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"] == old && t["running"] == false),
        "{list}"
    );
    call(&ctx, "terminal.remove", json!({"id": new})).await?;
    stop(ctx);
    Ok(())
}

/// A killed terminal stays listed, and its holder waits (the linger time)
/// for a daemon to come back for its output. With no daemon for that long,
/// the holder exits; the next daemon drops the row.
#[tokio::test]
async fn holder_with_only_exited_terminals_exits_after_linger() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let linger = Some(1500);
    let ctx = daemon_with(dir.path(), "v1", linger).await?;
    let id = id_of(
        &call(
            &ctx,
            "terminal.create",
            json!({"workspace_id": "wks_1", "command": "cat"}),
        )
        .await?,
    );
    let mut sub = ctx
        .subscribe_local(client(), "terminal.output", json!({"id": id}), None)
        .await?;
    call(&ctx, "terminal.input", json!({"id": id, "data": "bye\r"})).await?;
    read_until(&mut sub, "bye\r\nbye").await?;
    drop(sub);
    let killed = call(&ctx, "terminal.kill", json!({"id": id})).await?;
    assert_eq!(killed["running"], false, "{killed}");
    let sock = socket(dir.path(), "v1");
    // A daemon is connected: the exited terminal keeps the holder up.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(sock.exists(), "holder left while a daemon was connected");
    stop(ctx);

    // Back within the linger time: the exited terminal and its output return.
    let ctx = daemon_with(dir.path(), "v1", linger).await?;
    let list = call(&ctx, "terminal.list", json!({})).await?;
    assert!(
        list.as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"] == id && t["running"] == false),
        "{list}"
    );
    let cap = call(&ctx, "terminal.capture", json!({"id": id})).await?;
    assert!(
        cap["text"].as_str().unwrap_or_default().contains("bye"),
        "{cap}"
    );
    stop(ctx);

    // No daemon for the linger time: the holder exits by itself.
    eventually("holder exit", || async {
        Ok((!sock.exists()).then_some(()))
    })
    .await?;
    let ctx = daemon(dir.path(), "v1").await?;
    assert_eq!(call(&ctx, "terminal.list", json!({})).await?, json!([]));
    stop(ctx);
    Ok(())
}
