use std::path::Path;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use serde_json::{Value, json};

use super::holder_boot::{FAKE_CODEX, STORE, provider_requests, unix_client};
use super::holder_cutover::{cutover, daemon, run_turn};
use super::holder_start::{CLIENT, alive, holder_pid, signal, stop};

pub async fn keeps_provider_profiles() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pf").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let result = run(&home).await;
    if result.is_err() {
        for log in ["agent-runtime/holder.log", "daemon.log"] {
            let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(40).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    if let Ok(Some(pid)) = paseo_daemon::pidfile::running(&home) {
        let _ = signal(pid, "-KILL");
    }
    if let Ok(pid) = holder_pid(&home)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    result
}

fn profile(model: &str) -> Value {
    json!({"provider": "codex", "name": "deep", "model": model, "notes": "for hard problems"})
}

async fn create_with_profile(ws: &Client, workspace: &str, title: &str) -> anyhow::Result<Value> {
    let created = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": title, "profile": "deep"}),
            None,
        )
        .await?;
    Ok(created)
}

fn profile_rows(path: &Path) -> anyhow::Result<i64> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(db.query_row("SELECT count(*) FROM provider_profiles", [], |r| r.get(0))?)
}

async fn check_injection(
    home: &Path,
    ws: &Client,
    workspace: &str,
    title: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    let created = create_with_profile(ws, workspace, title).await?;
    ensure!(created["model"] == "gpt-big", "wrong profile on {title}");
    let id = created["id"].as_str().context("agent id")?;
    run_turn(home, ws, id, "check injection", title).await?;
    let launch = provider_requests(home)?
        .into_iter()
        .rev()
        .find(|call| call["method"] == "thread/start")
        .context("Codex did not start a thread")?;
    let servers = launch["params"]["config"]["mcp_servers"]
        .as_object()
        .context("Codex launch missing mcp_servers")?;
    ensure!(
        servers.contains_key("paseo") == enabled,
        "unexpected Paseo MCP injection on {title}"
    );
    ensure!(
        servers
            .get("db")
            .is_some_and(|db| db["command"] == "db-mcp"),
        "missing project MCP on {title}"
    );
    Ok(())
}

async fn run(home: &Path) -> anyhow::Result<()> {
    let work = home.join("work");
    std::fs::create_dir_all(work.join(".paseo"))?;
    std::fs::write(
        work.join(".paseo/config.toml"),
        "[mcp.db]\ncommand = \"db-mcp\"\n",
    )?;
    let port = super::free_port()?;
    let executable = std::env::current_exe()?;
    let log = home.join("codex.log");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
             [terminals]\nagent_hooks = false\n\n\
             [agents]\nprobe = false\n\n\
             [agents.providers.codex]\nadapter = \"native\"\ncommand = {executable:?}\nargs = [\"app-server\"]\n\
             env = {{ {FAKE_CODEX} = \"1\", FAKE_CODEX_LOG = {log:?} }}\n",
        ),
    )?;
    let token = {
        let ctx = Ctx::open(Config::load(home)?)?;
        paseo_core::project_config::set_trust(&ctx, &work, false).await?;
        ctx.auth.issue_client(CLIENT).await?.1
    };
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    let mut legacy = daemon(home, "legacy", &[])?;
    let local = unix_client(home, &mut legacy).await?;
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"]
        .as_str()
        .context("workspace")?
        .to_owned();
    let ws = Client::connect(&ws_url, &token).await?;
    ws.call("provider.profiles.set", profile("gpt-big"), None)
        .await?;
    let agent = create_with_profile(&ws, &workspace, "legacy").await?;
    ensure!(agent["model"] == "gpt-big", "wrong legacy profile");
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, legacy).await?;

    let done = cutover(home, &[]).await?;
    ensure!(done.status.success(), "{done:?}");

    let mut front = daemon(
        home,
        "front",
        &["--holder-fixture", "--holder-fixture-start"],
    )?;
    let local = unix_client(home, &mut front).await?;
    holder_pid(home)?;
    let ws = Client::connect(&ws_url, &token).await?;

    let listed = ws
        .call("provider.profiles.list", json!({"provider": "codex"}), None)
        .await?;
    ensure!(
        listed.as_array().is_some_and(|l| l
            .iter()
            .any(|p| p["name"] == "deep" && p["model"] == "gpt-big")),
        "provider.profiles.list: {listed}"
    );
    let advisor = ws.call("profiles.list", json!({}), None).await?;
    ensure!(
        advisor["profiles"][0]["notes"] == "for hard problems",
        "profiles.list: {advisor}"
    );

    let enabled = ws.call("daemon.mcp_injection.get", json!({}), None).await?;
    ensure!(
        enabled["enabled"] == true,
        "holder preference default: {enabled}"
    );
    check_injection(home, &ws, &workspace, "default", true).await?;
    ws.call("daemon.mcp_injection.set", json!({"enabled": false}), None)
        .await?;
    check_injection(home, &ws, &workspace, "disabled", false).await?;
    ws.call("daemon.mcp_injection.set", json!({"enabled": true}), None)
        .await?;
    check_injection(home, &ws, &workspace, "enabled-again", true).await?;

    ws.call("provider.profiles.set", profile("gpt-fake"), None)
        .await?;
    let agent = create_with_profile(&ws, &workspace, "changed").await?;
    ensure!(agent["model"] == "gpt-fake", "wrong updated profile");
    let unknown = ws
        .call(
            "provider.profiles.set",
            json!({"provider": "nope", "name": "x"}),
            None,
        )
        .await;
    ensure!(
        unknown
            .as_ref()
            .is_err_and(|e| e.to_string().contains("unknown provider nope")),
        "{unknown:?}"
    );
    ws.call(
        "provider.profiles.delete",
        json!({"provider": "codex", "name": "deep"}),
        None,
    )
    .await?;
    let gone = create_with_profile(&ws, &workspace, "deleted").await;
    ensure!(
        gone.as_ref()
            .is_err_and(|e| e.to_string().contains("no codex profile")),
        "after the delete: {gone:?}"
    );

    ensure!(
        profile_rows(&home.join(STORE))? == 0,
        "the holder's store has profiles"
    );
    ws.call("provider.profiles.set", profile("gpt-again"), None)
        .await?;
    ensure!(profile_rows(&home.join("paseo.db"))? == 1);
    ensure!(profile_rows(&home.join(STORE))? == 0);
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, front).await?;
    Ok(())
}
