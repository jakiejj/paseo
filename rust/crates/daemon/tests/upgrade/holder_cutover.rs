//! `paseo daemon holder-cutover` on a home a legacy daemon used: refused
//! while a daemon runs or an upgrade is unfinished, an interruption before
//! the marker leaves the legacy daemon usable, a completed cutover keeps the
//! legacy rows, fences the legacy start, and a fixture daemon then starts
//! the holder on the copied store. A marked store that is missing fails
//! closed.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_daemon::upgrade::{DaemonBuild, UpgradeOutcome, UpgradeRecord};
use paseo_protocol::types::AgentStatus;
use serde_json::{Value, json};
use tokio::process::Child;

use super::holder_boot::{FAKE_CODEX, TIMEOUT, provider_requests, unix_client};
use super::holder_prompt::count;
use super::holder_start::{
    CLIENT, ENDPOINT, alive, command, get, holder_pid, owned, signal, stop, until,
};

pub(super) const MARKER: &str = "agent-store.owner";
const STORE: &str = "agent-runtime/paseo.db";
const FENCED: &str = "requires a daemon that supports the agent session holder";

pub(super) fn daemon(home: &Path, name: &str, args: &[&str]) -> anyhow::Result<Child> {
    let mut all = vec!["daemon", "run"];
    all.extend(args);
    Ok(command(home, &all)
        .stdout(std::fs::File::create(home.join(format!("{name}.out")))?)
        .stderr(std::fs::File::create(home.join(format!("{name}.err")))?)
        .spawn()?)
}

pub(super) async fn cutover(home: &Path, args: &[&str]) -> anyhow::Result<std::process::Output> {
    let mut all = vec!["daemon", "holder-cutover"];
    all.extend(args);
    Ok(command(home, &all)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?)
}

pub(super) fn refused(output: &std::process::Output, why: &str) -> anyhow::Result<()> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(!output.status.success(), "the cutover ran: {output:?}");
    ensure!(stderr.contains(why), "expected {why:?}: {stderr}");
    Ok(())
}

/// The agent rows of the host database, as the legacy daemon left them.
pub(super) fn legacy_rows(home: &Path) -> anyhow::Result<Vec<(String, String, Option<String>)>> {
    let db = rusqlite::Connection::open_with_flags(
        home.join("paseo.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut q = db.prepare("SELECT id, json, prompt_queue FROM agents ORDER BY id")?;
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// A live agent of a provider the holder has not qualified fences the
/// cutover, even when its previous process is gone.
async fn rejects_unqualified_provider(home: &Path, workspace: &str) -> anyhow::Result<()> {
    insert_stopped(home, workspace, "agt_opencode", "opencode")?;
    let before = legacy_rows(home)?;
    refused(
        &cutover(home, &[]).await?,
        "1 live agent(s) use a provider other than Codex, Claude Code, Antigravity or a custom ACP provider",
    )?;
    assert_eq!(legacy_rows(home)?, before);
    ensure!(!home.join(MARKER).exists());
    ensure!(!home.join(ENDPOINT).exists());
    let conn = rusqlite::Connection::open(home.join("paseo.db"))?;
    assert_eq!(
        conn.execute("DELETE FROM agents WHERE id='agt_opencode'", [])?,
        1
    );
    Ok(())
}

/// A stopped, idle agent row as a legacy daemon leaves it.
pub(super) fn insert_stopped(
    home: &Path,
    workspace: &str,
    id: &str,
    provider: &str,
) -> anyhow::Result<()> {
    let conn = rusqlite::Connection::open(home.join("paseo.db"))?;
    let agent = json!({
        "id": id, "workspace_id": workspace, "provider": provider,
        "session_id": format!("sess_{provider}"), "mode": "default", "archived": false,
        "status": "idle", "title": format!("Stopped {provider}"), "created_at": 1, "updated_at": 2
    });
    conn.execute(
        "INSERT INTO agents (id, workspace_id, archived, status, json, created_at)
         VALUES (?1, ?2, 0, 'idle', ?3, 1)",
        rusqlite::params![id, workspace, agent.to_string()],
    )?;
    Ok(())
}

pub(super) fn turns(home: &Path) -> usize {
    provider_requests(home).map_or(0, |calls| count(&calls, "turn/start"))
}

/// Prompt and wait until the provider ran the turn and the agent is idle again.
pub(super) async fn run_turn(
    home: &Path,
    ws: &Client,
    id: &str,
    text: &str,
    op: &str,
) -> anyhow::Result<Value> {
    let before = turns(home);
    let accepted = ws
        .call(
            "agent.prompt",
            json!({"id": id, "text": text, "op": op}),
            None,
        )
        .await?;
    tokio::time::timeout(TIMEOUT, async {
        while turns(home) <= before || get(ws, id).await?.status != AgentStatus::Idle {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("the turn {text:?} did not finish"))??;
    Ok(accepted)
}

pub async fn cuts_over() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pc").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let result = run(home).await;
    if result.is_err() {
        for log in ["agent-runtime/holder.log", "daemon.log"] {
            let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(30).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    if let Ok(pid) = holder_pid(home)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    result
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

    // A legacy daemon owns the agents: one agent with two finished turns.
    let mut legacy = daemon(home, "legacy-1", &[])?;
    let local = unix_client(home, &mut legacy).await?;
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let ws = Client::connect(&ws_url, &token).await?;
    let created = ws
        .call(
            "agent.create",
            json!({"workspace_id": workspace, "provider": "codex", "title": "Legacy agent"}),
            None,
        )
        .await?;
    let id = created["id"].as_str().context("agent id")?.to_owned();
    run_turn(home, &ws, &id, "first legacy turn", "legacy-1").await?;
    let legacy_op = json!({"id": id, "text": "second legacy turn", "op": "legacy-2"});
    let accepted = run_turn(home, &ws, &id, "second legacy turn", "legacy-2").await?;

    // Not while the daemon runs.
    refused(
        &cutover(home, &[]).await?,
        "the cutover needs the daemon stopped",
    )?;
    ensure!(!home.join(MARKER).exists() && !home.join(STORE).exists());
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, legacy).await?;

    // Not while an upgrade attempt is unfinished.
    let attempt = UpgradeRecord {
        attempt: "upg_cutover_fixture".into(),
        outcome: UpgradeOutcome::Trial,
        started_at: 1,
        ended_at: None,
        reason: None,
        from: DaemonBuild {
            sha256: "a".into(),
            label: None,
        },
        to: DaemonBuild {
            sha256: "b".into(),
            label: None,
        },
        install: home.join("bin/paseo").display().to_string(),
        trial_ends_at: None,
        db_restored: false,
        holder_bump: None,
        holder_refresh: None,
        agent_store_restored: false,
        inconclusive: false,
        peers_reachable_before: Vec::new(),
        peers_skipped: Vec::new(),
    };
    paseo_daemon::upgrade::append(home, &attempt);
    refused(&cutover(home, &[]).await?, "finish it before the cutover")?;
    paseo_daemon::upgrade::append(home, &attempt.with(UpgradeOutcome::Aborted, None));

    // Interrupted after the store is in place, before the marker: the legacy
    // daemon starts and keeps serving and writing the same agent.
    refused(
        &cutover(home, &["--fail-before-marker"]).await?,
        "before publishing the marker",
    )?;
    ensure!(home.join(STORE).exists() && !home.join(MARKER).exists());
    let mut legacy = daemon(home, "legacy-2", &[])?;
    let local = unix_client(home, &mut legacy).await?;
    let ws = Client::connect(&ws_url, &token).await?;
    let agent = get(&ws, &id).await?;
    assert_eq!(agent.title, "Legacy agent");
    assert_eq!(
        ws.call("agent.prompt", legacy_op.clone(), None).await?,
        accepted
    );
    let after = run_turn(
        home,
        &ws,
        &id,
        "legacy turn after the interruption",
        "legacy-3",
    )
    .await?;
    let agent = get(&ws, &id).await?;
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, legacy).await?;
    rejects_unqualified_provider(home, workspace).await?;
    // Claude Code is qualified: its stopped agent moves with the Codex one.
    insert_stopped(home, workspace, "agt_claude", "claude")?;
    let before_cutover = legacy_rows(home)?;
    ensure!(before_cutover.len() == 2);

    // The cutover: store in place, marker last, legacy rows kept.
    let done = cutover(home, &[]).await?;
    ensure!(done.status.success(), "{done:?}");
    let report: Value = serde_json::from_str(
        String::from_utf8_lossy(&done.stdout)
            .trim()
            .strip_prefix("holder-cutover ")
            .context("cutover report")?,
    )?;
    assert_eq!(report["rows"]["agents"], 2);
    assert_eq!(std::fs::read_link(home.join(MARKER))?, home.join(STORE));
    let store = std::fs::metadata(home.join(STORE))?;
    ensure!(store.nlink() == 1 && store.permissions().mode() & 0o077 == 0);
    // Everything is in the main file; a read-only check may leave an empty WAL.
    let wal = std::fs::metadata(format!("{}-wal", home.join(STORE).display()));
    ensure!(wal.map_or(true, |m| m.len() == 0), "the store kept a WAL");
    ensure!(
        Path::new(report["legacy_snapshot"].as_str().context("snapshot")?).exists(),
        "the legacy snapshot"
    );
    assert_eq!(legacy_rows(home)?, before_cutover, "the legacy rows stay");
    refused(&cutover(home, &[]).await?, "is already cut over")?;
    let fenced = daemon(home, "legacy-3", &[])?.wait_with_output().await?;
    ensure!(!fenced.status.success());
    ensure!(std::fs::read_to_string(home.join("legacy-3.err"))?.contains(FENCED));

    // A fixture daemon starts the holder on the copied store.
    let initialized = count(&provider_requests(home)?, "initialize");
    let resumed = count(&provider_requests(home)?, "thread/resume");
    let mut front = daemon(
        home,
        "front",
        &["--holder-fixture", "--holder-fixture-start"],
    )?;
    let local = unix_client(home, &mut front).await?;
    let holder = holder_pid(home)?;
    ensure!(alive(holder) && Some(holder) != front.id() && home.join(ENDPOINT).exists());
    let ws = Client::connect(&ws_url, &token).await?;
    let moved = get(&ws, &id).await?;
    assert_eq!(moved.id, agent.id);
    assert_eq!(moved.title, agent.title);
    assert_eq!(moved.session_id, agent.session_id);
    let claude = get(&ws, "agt_claude").await?;
    assert_eq!(claude.provider, "claude");
    assert_eq!(claude.session_id.as_deref(), Some("sess_claude"));
    assert_eq!(claude.status, AgentStatus::Idle);
    assert_eq!(ws.call("agent.prompt", legacy_op, None).await?, accepted);
    assert_eq!(
        ws.call(
            "agent.prompt",
            json!({"id": id, "text": "legacy turn after the interruption", "op": "legacy-3"}),
            None
        )
        .await?,
        after
    );
    run_turn(home, &ws, &id, "first turn in the holder", "holder-1").await?;
    let calls = provider_requests(home)?;
    assert_eq!(
        count(&calls, "initialize"),
        initialized + 1,
        "one provider in the holder"
    );
    assert_eq!(
        count(&calls, "thread/resume"),
        resumed + 1,
        "the holder resumed the session"
    );
    assert_eq!(
        legacy_rows(home)?,
        before_cutover,
        "the holder never writes the host database"
    );
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, front).await?;
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;

    // A marked store that is gone fails closed: no holder starts.
    let aside = home.join("agent-runtime/moved.db");
    std::fs::rename(home.join(STORE), &aside)?;
    let missing = daemon(
        home,
        "front-missing",
        &["--holder-fixture", "--holder-fixture-start"],
    )?
    .wait_with_output()
    .await?;
    ensure!(!missing.status.success() && !owned(home)?);
    ensure!(
        std::fs::read_to_string(home.join("front-missing.err"))?.contains("marked agent store"),
        "the missing store is named"
    );
    std::fs::rename(&aside, home.join(STORE))?;
    Ok(())
}
