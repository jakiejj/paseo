//! End-to-end: real daemon on a random port, real client.

mod common;

use common::Daemon;
use paseo_core::client::Client;
use paseo_core::config::Config;
use serde_json::{Value, json};

#[tokio::test]
async fn hello_call_and_subscribe() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let (client, ctx) = (d.client().await?, &d.ctx);
    assert_eq!(client.welcome.codec.as_deref(), Some("zstd"));
    let info = client.call("host.info", Value::Null, None).await?;
    assert_eq!(info["id"], json!(ctx.host_id));
    let methods = client.call("rpc.list", Value::Null, None).await?;
    assert!(
        methods
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x["name"] == "token.issue"))
    );

    let mut sub = client
        .subscribe("attention", Value::Null, None, None)
        .await?;
    assert_eq!(sub.first.snapshot, Some(json!([])));
    paseo_core::attention::raise(
        ctx,
        paseo_protocol::types::AttentionKind::AgentFinished,
        "agt_x",
        "wks_x",
        "hi",
    )
    .await?;
    let ev = tokio::time::timeout(std::time::Duration::from_secs(5), sub.events.recv()).await?;
    assert!(matches!(ev, Some(paseo_core::client::ClientEvent::Msg(m)) if m.delta.is_some()));

    let err = client.call("nope.nope", Value::Null, None).await.err();
    assert_eq!(err.map(|e| e.code), Some("unknown_method".to_string()));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cli_token_is_issued_by_the_daemon_and_private() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start().await?;
    let (client, ctx, url) = (d.client().await?, &d.ctx, &d.url);
    let mut events = ctx.events.subscribe();

    let config = Config::load(&d.home)?;
    let token = paseo_daemon::cli_token(&config, url).await?;

    // Issued through the daemon's Auth, so replication hears about it.
    let changed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(e) = events.recv().await
                && e.kind == paseo_core::auth::TOKEN_CHANGED
            {
                return;
            }
        }
    })
    .await;
    assert!(changed.is_ok(), "no token.changed event");

    let path = d.home.join(paseo_daemon::CLI_TOKEN_FILE);
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(std::fs::metadata(&d.home)?.permissions().mode() & 0o077, 0);
    assert_eq!(std::fs::read_to_string(&path)?, token);

    let cli = Client::connect(url, &token).await?;
    cli.call("host.info", Value::Null, None).await?;
    let tokens = client.call("token.list", Value::Null, None).await?;
    let by_name = |n: &str| {
        tokens
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["name"] == n)
            .cloned()
            .collect::<Vec<_>>()
    };
    // Deleted, not left behind as a revoked row.
    assert_eq!(by_name("cli-bootstrap"), Vec::<Value>::new());
    assert_eq!(by_name("cli").len(), 1);

    // Cached afterwards.
    assert_eq!(paseo_daemon::cli_token(&config, url).await?, token);
    paseo_daemon::shutdown(ctx).await;
    assert!(ctx.cancel.is_cancelled());
    Ok(())
}

#[tokio::test]
async fn cli_token_fails_cleanly_without_a_daemon() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // Nothing listens on a port we just released.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    common::write_config(dir.path(), &addr.to_string(), "")?;
    let config = Config::load(dir.path())?;
    let r = paseo_daemon::cli_token(&config, &format!("ws://{addr}/ws")).await;
    assert!(r.is_err());
    assert!(!dir.path().join(paseo_daemon::CLI_TOKEN_FILE).exists());
    let ctx = paseo_core::Ctx::open(config)?;
    assert_eq!(
        ctx.auth.list().await?.len(),
        0,
        "bootstrap token left behind"
    );
    Ok(())
}

/// A `--url` that is not this home's daemon gets no bootstrap token: it
/// would be minted here and sent to another server.
#[tokio::test]
async fn cli_token_is_not_bootstrapped_for_another_daemon() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let dir = tempfile::tempdir()?;
    common::write_config(dir.path(), "127.0.0.1:1", "")?;
    let config = Config::load(dir.path())?;
    let err = paseo_daemon::cli_token(&config, &d.url)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("bootstrapped for another daemon"))?;
    assert!(err.to_string().contains("--token"), "{err}");
    assert!(!dir.path().join(paseo_daemon::CLI_TOKEN_FILE).exists());
    let ctx = paseo_core::Ctx::open(config)?;
    assert_eq!(ctx.auth.list().await?.len(), 0);
    Ok(())
}

/// A cached token the daemon rejects is replaced by a fresh one, once.
#[tokio::test]
async fn cli_connect_replaces_a_rejected_cached_token() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let config = Config::load(&d.home)?;
    let path = d.home.join(paseo_daemon::CLI_TOKEN_FILE);
    std::fs::write(&path, "pst_stale")?;
    let client = paseo_daemon::cli_connect(&config, &d.url).await?;
    client.call("host.info", Value::Null, None).await?;
    let fresh = std::fs::read_to_string(&path)?;
    assert_ne!(fresh, "pst_stale");
    Client::connect(&d.url, &fresh).await?;
    Ok(())
}

#[tokio::test]
async fn daemon_status_reports_process_paths_and_counts() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let client = d.client().await?;
    let st = client.call("daemon.status", Value::Null, None).await?;
    assert_eq!(st["host_id"], json!(d.ctx.host_id));
    assert_eq!(st["pid"], json!(std::process::id()));
    assert_eq!(st["version"], json!(paseo_protocol::BUILD_VERSION));
    // The label is the one string every surface shows: the daemon's status and its host info
    // must name the same build identically.
    let info = client.call("host.info", Value::Null, None).await?;
    assert_eq!(st["version_label"], info["version_label"]);
    assert_eq!(st["version_label"], json!(paseo_protocol::build_label()));
    assert_eq!(st["home"], json!(d.home.display().to_string()));
    assert_eq!(st["listen"], json!(d.addr));
    assert_eq!(
        st["log_file"],
        json!(
            d.home
                .join(paseo_daemon::logfile::LOG_FILE)
                .display()
                .to_string()
        )
    );
    assert!(st["uptime_secs"].is_u64(), "{st}");
    assert_eq!(st["agents"], json!(0));
    assert_eq!(st["terminals"], json!(0));
    assert_eq!(st["workspaces"], json!(0));
    // Status leaves out providers that have not answered yet.
    let listed = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let st = client.call("daemon.status", Value::Null, None).await?;
            if st["providers"].as_array().is_some_and(|l| {
                l.iter()
                    .any(|p| p["id"] == "claude" && p["on_path"].is_boolean())
            }) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    listed.await??;

    // Client tokens only.
    let agent = paseo_core::Caller::Agent {
        name: "a".into(),
        agent_id: "agt_x".into(),
        workspace_id: "wks_x".into(),
        host: d.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let err = d
        .ctx
        .call_local(agent, "daemon.status", Value::Null, None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".to_string()));
    Ok(())
}

/// Tables as a v1 build made them (no `user_version` stamp), with a row in each.
const OLD_SCHEMA: &str = "
    CREATE TABLE projects (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
        git INTEGER NOT NULL, created_at INTEGER NOT NULL);
    CREATE TABLE tokens (id TEXT PRIMARY KEY, hash TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
        kind TEXT NOT NULL, agent_id TEXT, workspace_id TEXT, created_at INTEGER NOT NULL,
        revoked_at INTEGER);
    INSERT INTO tokens VALUES ('tok_0000000000000001', 'x', 'old', 'client', NULL, NULL, 1, NULL);
";

/// W2: a database from before migrations (v1 never stamped one, so version
/// 0) is the last one not upgraded. It is renamed to `paseo.db.<version>.bak`,
/// kept intact, and the daemon starts empty and writes.
#[tokio::test]
async fn a_pre_migrations_database_is_set_aside() -> anyhow::Result<()> {
    let repo_dir = tempfile::tempdir()?;
    let repo = std::fs::canonicalize(common::init_repo(repo_dir.path())?)?;
    let repo_s = repo.to_string_lossy().into_owned();
    let mut setup: anyhow::Result<()> = Ok(());
    let d = common::Daemon::start_with(|home| {
        setup = (|| {
            let c = rusqlite::Connection::open(home.join("paseo.db"))?;
            c.execute_batch(OLD_SCHEMA)?;
            c.execute(
                "INSERT INTO projects VALUES ('prj_0000000000000001', ?1, 'repo', 1, 1)",
                [&repo_s],
            )?;
            Ok(())
        })();
        String::new()
    })
    .await?;
    setup?;

    // The old file is kept, rows and all.
    let bak = d.home.join("paseo.db.0.bak");
    let old = rusqlite::Connection::open(&bak)?;
    let n: i64 = old.query_row("SELECT count(*) FROM projects", [], |r| r.get(0))?;
    assert_eq!(n, 1, "{}", bak.display());
    let v: i32 = rusqlite::Connection::open(d.home.join("paseo.db"))?.pragma_query_value(
        None,
        "user_version",
        |r| r.get(0),
    )?;
    assert_eq!(v, paseo_core::db::FORMAT_VERSION);

    // The daemon starts empty and writes.
    let client = d.client().await?;
    let projects = client.call("project.list", Value::Null, None).await?;
    assert_eq!(projects, json!([]), "{projects}");
    let tokens = client.call("token.list", Value::Null, None).await?;
    assert!(!tokens.to_string().contains("\"old\""), "{tokens}");
    let opened = client
        .call("project.open", json!({ "path": repo_s }), None)
        .await?;
    assert_eq!(opened["project"]["path"], json!(repo_s), "{opened}");
    Ok(())
}

/// W2: a restart keeps projects and tokens, and every table owner the daemon
/// recorded is one `paseo_daemon::migrations()` applies at start.
#[tokio::test]
async fn a_restart_keeps_data() -> anyhow::Result<()> {
    let repo_dir = tempfile::tempdir()?;
    let repo = std::fs::canonicalize(common::init_repo(repo_dir.path())?)?;
    let repo_s = repo.to_string_lossy().into_owned();
    let d = common::Daemon::start().await?;
    let client = d.client().await?;
    client
        .call("project.open", json!({ "path": repo_s }), None)
        .await?;
    let owners: Vec<String> = d.ctx.db.applied()?.into_iter().map(|(o, _)| o).collect();
    let listed: Vec<&str> = paseo_daemon::migrations().iter().map(|m| m.owner).collect();
    for o in &owners {
        assert!(
            listed.contains(&o.as_str()),
            "{o} missing from migrations()"
        );
    }
    // Restart: stop the first daemon, build a second one on the same home.
    d.ctx.cancel.cancel();
    let ctx = paseo_daemon::build(Config::load(&d.home)?).await?;
    let projects = ctx
        .call_local(
            paseo_core::Caller::client("t"),
            "project.list",
            Value::Null,
            None,
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    assert!(projects.to_string().contains(&repo_s), "{projects}");
    assert!(
        ctx.auth
            .list()
            .await?
            .iter()
            .any(|t| t.name == common::TOKEN_NAME)
    );
    ctx.cancel.cancel();
    Ok(())
}

/// W2: a database written by a newer build is refused with its version, and
/// left as it was.
#[tokio::test]
async fn a_newer_database_is_refused() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    common::write_config(&home, "127.0.0.1:0", "")?;
    {
        let db = paseo_core::db::Db::open(&home.join("paseo.db"))?;
        db.migrate(&paseo_daemon::migrations())?;
        let steps = paseo_agents::MIGRATIONS.steps.len() + 1;
        db.with(|c| {
            Ok(c.execute(
                "UPDATE schema_migrations SET version=?1 WHERE owner='agents'",
                [steps as i64],
            )?)
        })?;
    }
    let err = paseo_daemon::build(Config::load(&home)?)
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
    let want = format!(
        "agents schema version {}",
        paseo_agents::MIGRATIONS.steps.len() + 1
    );
    assert!(err.contains(&want) && err.contains("newer Paseo"), "{err}");
    Ok(())
}
