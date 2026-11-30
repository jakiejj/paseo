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
    let providers = st["providers"].as_array().cloned().unwrap_or_default();
    assert!(
        providers
            .iter()
            .any(|p| p["id"] == "claude" && p["on_path"].is_boolean()),
        "{st}"
    );

    // Client tokens only.
    let agent = paseo_core::Caller::Agent {
        name: "a".into(),
        agent_id: "agt_x".into(),
        workspace_id: "wks_x".into(),
        host: d.ctx.host_id.clone(),
    };
    let err = d
        .ctx
        .call_local(agent, "daemon.status", Value::Null, None, None)
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("forbidden".to_string()));
    Ok(())
}

/// Tables as the first builds made them, before the columns later added in
/// place (`ALTER TABLE ... ADD COLUMN` at startup), with a row in each.
const OLD_SCHEMA: &str = "
    CREATE TABLE projects (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
        git INTEGER NOT NULL, created_at INTEGER NOT NULL);
    CREATE TABLE workspaces (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, kind TEXT NOT NULL,
        path TEXT NOT NULL, title TEXT NOT NULL, branch TEXT,
        archived INTEGER NOT NULL DEFAULT 0, created_by_daemon INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL, created_by TEXT, base TEXT);
    CREATE TABLE agents (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL,
        archived INTEGER NOT NULL, status TEXT NOT NULL,
        auto_title INTEGER NOT NULL DEFAULT 0, json TEXT NOT NULL, created_at INTEGER NOT NULL);
    CREATE TABLE timeline_items (id TEXT PRIMARY KEY, agent_id TEXT NOT NULL,
        idx INTEGER NOT NULL, kind TEXT NOT NULL, data TEXT NOT NULL, done INTEGER NOT NULL,
        created_at INTEGER NOT NULL);
    CREATE TABLE cluster_invites (hash TEXT PRIMARY KEY, expires_at INTEGER NOT NULL,
        spent_at INTEGER);
    CREATE TABLE tokens (id TEXT PRIMARY KEY, hash TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
        kind TEXT NOT NULL, agent_id TEXT, workspace_id TEXT, created_at INTEGER NOT NULL,
        revoked_at INTEGER);
    INSERT INTO cluster_invites VALUES ('h', 1, NULL);
    INSERT INTO tokens VALUES ('tok_0000000000000001', 'x', 'old', 'client', NULL, NULL, 1, NULL);
";

fn columns(db: &std::path::Path, table: &str) -> anyhow::Result<Vec<String>> {
    let c = rusqlite::Connection::open(db)?;
    let mut st = c.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let names = st
        .query_map([table], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// A database left by an older build gains the newer columns on startup, and
/// its rows still read and write through the daemon.
#[tokio::test]
async fn an_older_database_is_upgraded_in_place() -> anyhow::Result<()> {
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
            c.execute(
                "INSERT INTO workspaces (id, project_id, kind, path, title, branch, created_at)
                 VALUES ('wks_0000000000000001', 'prj_0000000000000001', 'main', ?1, 'repo', 'main', 1)",
                [&repo_s],
            )?;
            let agent = json!({
                "id": "agt_0000000000000001", "workspace_id": "wks_0000000000000001",
                "provider": "claude", "title": "old agent", "status": "closed",
                "archived": true, "created_at": 1, "updated_at": 1,
            });
            c.execute(
                "INSERT INTO agents VALUES ('agt_0000000000000001', 'wks_0000000000000001', 1, 'closed', 0, ?1, 1)",
                [agent.to_string()],
            )?;
            c.execute_batch(
                "INSERT INTO timeline_items VALUES ('itm_1', 'agt_0000000000000001', 0,
                     'user_message', '{\"text\":\"hi\"}', 1, 1);",
            )?;
            Ok(())
        })();
        String::new()
    })
    .await?;
    setup?;

    let db = d.home.join("paseo.db");
    for (table, added) in [
        ("agents", &["options", "config_options", "create_op"][..]),
        ("timeline_items", &["rev"]),
        ("workspaces", &["create_op", "auto_branch", "title_auto"]),
        ("cluster_invites", &["host_id"]),
        ("tokens", &["issuer", "expires_at"]),
    ] {
        let cols = columns(&db, table)?;
        for col in added {
            assert!(cols.iter().any(|c| c == col), "{table}.{col} in {cols:?}");
        }
    }

    // Old rows read back; new rows write.
    let client = d.client().await?;
    let call = |m: &'static str, p: Value| {
        let client = &client;
        async move { client.call(m, p, None).await }
    };
    let projects = call("project.list", Value::Null).await?;
    assert_eq!(projects[0]["path"], json!(repo_s), "{projects}");
    let ws = call("workspace.get", json!({"id": "wks_0000000000000001"})).await?;
    assert_eq!(ws["branch"], json!("main"), "{ws}");
    let agent = call("agent.get", json!({"id": "agt_0000000000000001"})).await?;
    assert_eq!(agent["title"], json!("old agent"), "{agent}");
    let items = call("agent.timeline.get", json!({"id": "agt_0000000000000001"})).await?;
    assert!(items.to_string().contains("\"hi\""), "{items}");
    let tokens = call("token.list", Value::Null).await?;
    assert!(tokens.to_string().contains("\"old\""), "{tokens}");
    let created = call(
        "workspace.create",
        json!({"project_id": "prj_0000000000000001", "branch": "feature", "op": "op-1"}),
    )
    .await?;
    assert_eq!(created["branch"], json!("feature"), "{created}");
    Ok(())
}
