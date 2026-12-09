//! Provider profiles are the daemon's, kept in its database, and reach the
//! agent runtime wherever it runs. A profile a legacy daemon saved survives
//! the cutover where it was, the holder front lists it, an agent the holder
//! creates with it takes its model, and profile changes on the front reach
//! the holder's next create. The holder's store never gets a copy.

use std::path::Path;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use serde_json::{Value, json};

use super::holder_boot::{FAKE_CODEX, STORE, unix_client};
use super::holder_cutover::{cutover, daemon};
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

/// Create a Codex agent with the `deep` profile; its model.
async fn create_with_profile(ws: &Client, workspace: &str, title: &str) -> anyhow::Result<Value> {
    let created = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": title, "profile": "deep"}),
            None,
        )
        .await?;
    Ok(created["model"].clone())
}

/// Profile rows in the database at `path`.
fn profile_rows(path: &Path) -> anyhow::Result<i64> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(db.query_row("SELECT count(*) FROM provider_profiles", [], |r| r.get(0))?)
}

async fn run(home: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(home.join("work"))?;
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
    let token = Ctx::open(Config::load(home)?)?
        .auth
        .issue_client(CLIENT)
        .await?
        .1;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    // A legacy daemon saves a profile and creates an agent with it.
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
    ws.call("provider.profiles.set", profile("gpt-deep"), None)
        .await?;
    let model = create_with_profile(&ws, &workspace, "legacy").await?;
    ensure!(model == "gpt-deep", "the legacy agent's model: {model}");
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, legacy).await?;

    // The cutover has nothing to refuse for a profile.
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

    // The profile survived the cutover, where it was.
    let listed = ws
        .call("provider.profiles.list", json!({"provider": "codex"}), None)
        .await?;
    ensure!(
        listed.as_array().is_some_and(|l| l
            .iter()
            .any(|p| p["name"] == "deep" && p["model"] == "gpt-deep")),
        "provider.profiles.list: {listed}"
    );
    let advisor = ws.call("profiles.list", json!({}), None).await?;
    ensure!(
        advisor["profiles"][0]["notes"] == "for hard problems",
        "profiles.list: {advisor}"
    );

    // The holder creates an agent with it.
    let model = create_with_profile(&ws, &workspace, "holder").await?;
    ensure!(model == "gpt-deep", "the holder agent's model: {model}");

    // A change on the front reaches the holder's next create.
    ws.call("provider.profiles.set", profile("gpt-deeper"), None)
        .await?;
    let model = create_with_profile(&ws, &workspace, "changed").await?;
    ensure!(model == "gpt-deeper", "after the change: {model}");
    // The provider check asks the runtime which providers it offers.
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

    // One copy: the daemon's database, never the holder's store.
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
