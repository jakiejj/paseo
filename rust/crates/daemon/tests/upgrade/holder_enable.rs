//! The production switch, on a build without the `holder-fixture` feature: a
//! home whose agents run in process gets `[holder] enabled = true`, and the
//! CI's ordinary deploy (`paseo --json daemon upgrade`, then `paseo daemon
//! upgrades --wait`) cuts it over. Before the drain, a home the holder cannot
//! carry and a candidate that cannot run holder mode stop the upgrade with
//! nothing changed. The deploy that cuts over passes with the holder started
//! by the standby and the agent's provider session kept; the next ordinary
//! deploy keeps a turn blocked on its approval, its queue and its provider
//! process. With the config off, the marked home refuses to start. A
//! cutover deploy whose trial fails hands back to a standby that serves the
//! marked home through the holder ([`hands_back_after_cutover`]).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use paseo_core::client::Client;
use paseo_daemon::upgrade::{UpgradeOutcome, history};
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::{Value, json};
use tokio::process::Command;

use super::holder_boot::{FAKE_CODEX, STORE, TIMEOUT, provider_pid, provider_requests};
use super::holder_prompt::{count, queue, turn_texts};
use super::holder_start::{alive, get, holder_pid, signal, until};
use super::holder_upgrade::{clean_env, command_of, local, owner, record};

const UPGRADE: &str =
    "\n[upgrade]\ntrial_secs = 2\ndrain_secs = 5\nhealth_every_secs = 1\ncanary = false\n";
pub(super) const ENABLED: &str = "\n[holder]\nenabled = true\n";
const FIRST: &str = "first turn, in process";
const BLOCKED: &str = "needs permission after the cutover";
const QUEUED: &str = "queued across the next deploy";

pub async fn cuts_over_on_upgrade() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { run(&home).await })).await
}

pub async fn hands_back_after_cutover() -> anyhow::Result<()> {
    isolated(|home| Box::pin(async move { hand_back(&home).await })).await
}

pub(super) type Body = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>>>>;

/// Run `body` on a temp home; on failure print its history and logs, and
/// always kill what it left running.
pub(super) async fn isolated(body: impl FnOnce(std::path::PathBuf) -> Body) -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pe").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let result = body(home.clone()).await;
    if result.is_err() {
        eprintln!("history: {:#?}", history(&home));
        for log in ["daemon.err", "daemon.log", "agent-runtime/holder.log"] {
            let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
            let tail: Vec<_> = text.lines().rev().take(40).collect();
            eprintln!(
                "--- {log}\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
    if let Ok(pid) = holder_pid(&home)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    // Whatever is left runs a binary under the temp home.
    let _ = std::process::Command::new("pkill")
        .args(["-f", &home.display().to_string()])
        .status();
    result
}

pub(super) fn config(home: &Path, port: u16, extra: &str) -> anyhow::Result<()> {
    config_upgrade(home, port, "", extra)
}

/// [`config`] with `upgrade` appended to its `[upgrade]` section. Keys only
/// this build knows break older builds, which reject unknown keys.
pub(super) fn config_upgrade(
    home: &Path,
    port: u16,
    upgrade: &str,
    extra: &str,
) -> anyhow::Result<()> {
    let executable = std::env::current_exe()?;
    let log = home.join("codex.log");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
             [terminals]\nagent_hooks = false\n\n\
             [agents]\nprobe = false\n\n\
             [agents.providers.codex]\nadapter = \"native\"\ncommand = {executable:?}\n\
             args = [\"app-server\"]\nenv = {{ {FAKE_CODEX} = \"1\", FAKE_CODEX_LOG = {log:?} }}\n\n\
             [agents.providers.other]\ncommand = {executable:?}\nname = \"Other\"\n\
             env = {{ {} = \"1\" }}\n{UPGRADE}{upgrade}{extra}",
            // An ACP provider the holder is not qualified for: a live agent of
            // it fences the cutover.
            super::FAKE_ENV,
        ),
    )?;
    Ok(())
}

/// A stopped, idle agent row as a legacy daemon leaves it. Here, not in
/// `holder_cutover`: this module builds without `holder-fixture`.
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

pub(super) fn cli(bin: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin);
    command.args(args);
    clean_env(&mut command, home);
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// What the Linux deploy wrapper does: start the upgrade with the installed
/// CLI and read the attempt from its JSON. Then the follower's wait, whose
/// exit status says whether the attempt passed.
pub(super) async fn deploy(
    bin: &Path,
    home: &Path,
    candidate: &Path,
    label: &str,
    extra: &[&str],
) -> anyhow::Result<(String, bool)> {
    let attempt = start_deploy(bin, home, candidate, label, extra).await?;
    let passed = finish_deploy(bin, home, &attempt).await?;
    Ok((attempt, passed))
}

/// The follower's wait for a started deploy: whether it passed.
pub(super) async fn finish_deploy(bin: &Path, home: &Path, attempt: &str) -> anyhow::Result<bool> {
    let waited = tokio::time::timeout(
        Duration::from_secs(180),
        cli(bin, home, &["daemon", "upgrades", "--wait", attempt]).output(),
    )
    .await
    .context("daemon upgrades --wait did not return")??;
    Ok(waited.status.success())
}

/// The deploy wrapper's start: `paseo --json daemon upgrade`, and the attempt
/// from its JSON.
pub(super) async fn start_deploy(
    bin: &Path,
    home: &Path,
    candidate: &Path,
    label: &str,
    extra: &[&str],
) -> anyhow::Result<String> {
    let mut args = vec!["--json", "daemon", "upgrade"];
    let candidate = candidate.to_string_lossy();
    let install = bin.to_string_lossy();
    args.extend([candidate.as_ref(), "--install", install.as_ref()]);
    args.extend(["--label", label, "--force"]);
    args.extend(extra);
    let started = cli(bin, home, &args).output().await?;
    ensure!(started.status.success(), "daemon upgrade: {started:?}");
    let started: Value = serde_json::from_slice(&started.stdout)?;
    let attempt = started["attempt"]
        .as_str()
        .with_context(|| format!("no attempt in {started}"))?
        .to_owned();
    Ok(attempt)
}

pub(super) async fn idle(client: &Client, id: &str) -> anyhow::Result<Agent> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let agent = get(client, id).await?;
            if agent.status == AgentStatus::Idle
                && queue(client, &json!({"id": id})).await?.is_empty()
            {
                return anyhow::Ok(agent);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("{id} did not go idle"))?
}

fn marked(home: &Path) -> bool {
    std::fs::symlink_metadata(home.join("agent-store.owner")).is_ok()
}

/// A refused attempt: preflight_failed, never drained, the same daemon serving.
fn refused_before_drain(home: &Path, attempt: &str, serving: u32) -> anyhow::Result<String> {
    let records: Vec<_> = history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect();
    let last = records.last().context("no record")?;
    ensure!(
        last.outcome == UpgradeOutcome::PreflightFailed,
        "{records:?}"
    );
    ensure!(
        !records
            .iter()
            .any(|r| r.outcome == UpgradeOutcome::Draining),
        "drained: {records:?}"
    );
    ensure!(owner(home) == Some(serving), "another daemon serves");
    ensure!(!marked(home), "the refused attempt marked the home");
    Ok(last.reason.clone().unwrap_or_default())
}

async fn run(home: &Path) -> anyhow::Result<()> {
    let port = super::free_port()?;
    std::fs::create_dir(home.join("work"))?;
    config(home, port, "")?;
    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let mut service = cli(&bin, home, &["daemon", "run"])
        .stdout(std::fs::File::create(home.join("daemon.out"))?)
        .stderr(std::fs::File::create(home.join("daemon.err"))?)
        .kill_on_drop(false)
        .spawn()?;
    let first = service.id().context("daemon pid")?;
    let client = local(home).await?;
    ensure!(owner(home) == Some(first));

    // Agents run in process, as today.
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        client
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": "codex", "prompt": FIRST}),
                None,
            )
            .await?,
    )?;
    let id = created.id.clone();
    let before = idle(&client, &id).await?;
    let session = before.session_id.clone().context("no provider session")?;
    // A live agent of a provider the config no longer declares.
    insert_stopped(home, workspace, "agt_opencode", "opencode")?;
    ensure!(!marked(home) && !home.join("agent-runtime").exists());

    // The switch. The running daemon reads it at its next upgrade; nothing
    // changes before then.
    config(home, port, ENABLED)?;
    ensure!(!marked(home));

    // A live agent of a provider the holder does not carry: the read-only
    // check says so on the running home, and the deploy is refused before
    // the drain.
    let checked = cli(&bin, home, &["daemon", "holder-cutover", "--check"])
        .output()
        .await?;
    ensure!(
        !checked.status.success()
            && String::from_utf8_lossy(&checked.stderr).contains("other than Codex"),
        "{checked:?}"
    );
    let (attempt, passed) = deploy(&bin, home, &bin, "fenced", &["--skip-preflight"]).await?;
    ensure!(!passed, "the fenced attempt passed");
    let reason = refused_before_drain(home, &attempt, first)?;
    ensure!(
        reason.contains("agent holder cutover") && reason.contains("other than Codex"),
        "{reason}"
    );
    let db = rusqlite::Connection::open(home.join("paseo.db"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    ensure!(db.execute("DELETE FROM agents WHERE id='agt_opencode'", [])? == 1);
    drop(db);
    let checked = cli(&bin, home, &["daemon", "holder-cutover", "--check"])
        .output()
        .await?;
    ensure!(checked.status.success(), "{checked:?}");
    ensure!(!marked(home), "the check changed the home");

    // A candidate that cannot run holder mode: refused before the drain,
    // even with the preflight skipped.
    let bad = home.join("bin/incompatible");
    std::fs::write(&bad, "#!/bin/sh\necho no holder support >&2\nexit 3\n")?;
    std::fs::set_permissions(&bad, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let (attempt, passed) = deploy(&bin, home, &bad, "old", &["--skip-preflight"]).await?;
    ensure!(!passed, "the incompatible attempt passed");
    let reason = refused_before_drain(home, &attempt, first)?;
    ensure!(
        reason.contains("agent holder cutover") && reason.contains("candidate"),
        "{reason}"
    );
    assert_eq!(get(&client, &id).await?.session_id, Some(session.clone()));
    client.shutdown().await;

    // The ordinary deploy, preflight included: drain, cutover, the holder
    // started by the standby, trial, pass.
    let (attempt, passed) = deploy(
        &bin,
        home,
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        "cutover",
        &[],
    )
    .await?;
    let records: Vec<_> = history(home)
        .into_iter()
        .filter(|r| r.attempt == attempt)
        .collect();
    ensure!(passed, "the cutover deploy did not pass: {records:?}");
    ensure!(
        records.iter().any(|r| r.outcome == UpgradeOutcome::Trial
            && r.reason
                .as_deref()
                .is_some_and(|x| x.contains("cut over to the agent session holder"))),
        "{records:?}"
    );
    ensure!(marked(home), "no ownership marker");
    assert_eq!(
        std::fs::read_link(home.join("agent-store.owner"))?,
        home.join(STORE)
    );
    let legacy = std::fs::read_dir(home.join("agent-runtime"))?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with("legacy-"));
    ensure!(legacy, "no legacy snapshot");
    let client = local(home).await?;
    let serving = owner(home).context("upgraded daemon")?;
    let holder = holder_pid(home)?;
    ensure!(serving != first && alive(holder) && holder != serving && holder != first);
    until("the service process to become the anchor", || {
        command_of(first).contains("daemon anchor")
    })
    .await?;
    let moved = get(&client, &id).await?;
    ensure!(
        moved.session_id.as_deref() == Some(session.as_str()),
        "the provider session changed: {moved:?}"
    );
    let host = rusqlite::Connection::open_with_flags(
        home.join("paseo.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    // The legacy row stays where it was, inert behind the marker.
    let rows: i64 = host.query_row("SELECT count(*) FROM agents", [], |r| r.get(0))?;
    ensure!(rows == 1, "legacy agent rows: {rows}");
    drop(host);

    // An active turn in the holder: blocked on its approval, a prompt queued.
    client
        .call(
            "agent.prompt",
            json!({"id": id, "text": BLOCKED, "op": "blocked-once"}),
            None,
        )
        .await?;
    let mut agent = get(&client, &id).await?;
    tokio::time::timeout(TIMEOUT, async {
        while agent.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
            agent = get(&client, &id).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("the turn did not block on its permission")??;
    let pending = client
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(pending.as_array().is_some_and(|p| p.len() == 1));
    let queued = json!({"id": id, "text": QUEUED, "op": "queued-once"});
    let accepted = client.call("agent.prompt", queued.clone(), None).await?;
    assert_eq!(accepted["position"], 1);
    let store = home.join(STORE);
    let provider = provider_pid(&store, &agent)?;
    let interrupts = count(&provider_requests(home)?, "turn/interrupt");
    client.shutdown().await;

    // The next ordinary deploy: the holder keeps the turn running.
    let (attempt, passed) = deploy(
        &bin,
        home,
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        "after-cutover",
        &[],
    )
    .await?;
    ensure!(
        passed,
        "the deploy after the cutover did not pass: {:?}",
        record(home, &attempt, |r| r.outcome.finished()).await?
    );
    let client = local(home).await?;
    let next = owner(home).context("next daemon")?;
    ensure!(next != serving && next != first);
    ensure!(holder_pid(home)? == holder && alive(holder));
    ensure!(provider_pid(&store, &agent)? == provider && alive(provider));
    assert_eq!(get(&client, &id).await?, agent);
    assert_eq!(
        client
            .call("agent.permissions", json!({"id": id}), None)
            .await?,
        pending
    );
    assert_eq!(client.call("agent.prompt", queued, None).await?, accepted);
    let answered = client
        .call(
            "agent.permission.respond",
            json!({"id": id, "request_id": pending[0]["request_id"], "option_id": "accept"}),
            None,
        )
        .await?;
    ensure!(answered.is_object(), "{answered}");
    idle(&client, &id).await?;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "thread/start"), 1, "one provider session");
    assert_eq!(
        count(&calls, "turn/interrupt"),
        interrupts,
        "the deploy interrupted the turn"
    );
    let turns = turn_texts(&calls);
    let expected = [FIRST, BLOCKED, QUEUED];
    ensure!(
        turns.len() == expected.len()
            && turns
                .iter()
                .zip(expected)
                .all(|(turn, text)| turn.contains(text)),
        "provider turns {turns:?}, expected {expected:?}"
    );
    client.shutdown().await;

    // Stop the service: the anchor exits with the daemon it follows. The
    // holder and its agents stay.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    let anchor = tokio::time::timeout(TIMEOUT, service.wait())
        .await
        .context("the anchor did not exit")??;
    if !anchor.success() {
        bail!("the anchor exited with {anchor}");
    }
    ensure!(alive(holder), "the holder stopped with the daemon");

    // With the config off, the marked home refuses to start instead of
    // running the stale legacy rows.
    config(home, port, "")?;
    let refused = cli(&bin, home, &["daemon", "run"]).output().await?;
    ensure!(
        !refused.status.success(),
        "a daemon started with the config off"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    ensure!(
        stderr.contains("requires a daemon that supports the agent session holder")
            && stderr.contains("[holder] enabled = true"),
        "{stderr}"
    );
    ensure!(owner(home).is_none() && alive(holder));

    // The holder stops on its own request, leaving the marked store.
    let stopped = cli(&bin, home, &["daemon", "holder-stop"]).output().await?;
    ensure!(stopped.status.success(), "{stopped:?}");
    until("the holder to exit", || !alive(holder)).await?;
    ensure!(marked(home) && !home.join("agent-holder").exists());
    Ok(())
}

/// A cutover deploy whose trial fails: the marker stays (the holder may have
/// written), and the standby, which ran the agents in process before, serves
/// again attached to the holder it started. The agent keeps its provider
/// session and runs its next turn in the holder.
async fn hand_back(home: &Path) -> anyhow::Result<()> {
    let port = super::free_port()?;
    std::fs::create_dir(home.join("work"))?;
    config(home, port, "")?;
    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let mut service = cli(&bin, home, &["daemon", "run"])
        .stdout(std::fs::File::create(home.join("daemon.out"))?)
        .stderr(std::fs::File::create(home.join("daemon.err"))?)
        .kill_on_drop(false)
        .spawn()?;
    let first = service.id().context("daemon pid")?;
    let client = local(home).await?;
    let opened = client
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        client
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": "codex", "prompt": FIRST}),
                None,
            )
            .await?,
    )?;
    let id = created.id.clone();
    let session = idle(&client, &id)
        .await?
        .session_id
        .context("no provider session")?;
    client.shutdown().await;
    config(home, port, ENABLED)?;

    let attempt = start_deploy(
        &bin,
        home,
        Path::new(env!("CARGO_BIN_EXE_paseo")),
        "cutover-then-fail",
        &["--skip-preflight", "--trial-secs", "60"],
    )
    .await?;
    record(home, &attempt, |r| r.outcome == UpgradeOutcome::Trial).await?;
    ensure!(marked(home), "no marker during the trial");
    let holder = holder_pid(home)?;
    let trial = local(home).await?;
    let candidate = owner(home).context("trial candidate")?;
    ensure!(candidate != first && command_of(candidate).contains("--child"));
    trial.shutdown().await;
    signal(candidate, "-KILL")?;
    let failed = record(home, &attempt, |r| r.outcome.finished()).await?;
    ensure!(failed.outcome == UpgradeOutcome::Fail, "{failed:?}");

    // The same process serves again, now through the holder.
    let client = local(home).await?;
    ensure!(
        owner(home) == Some(first),
        "the standby does not serve again"
    );
    ensure!(marked(home) && holder_pid(home)? == holder && alive(holder));
    let agent = get(&client, &id).await?;
    ensure!(
        agent.session_id.as_deref() == Some(session.as_str()),
        "{agent:?}"
    );
    client
        .call(
            "agent.prompt",
            json!({"id": id, "text": QUEUED, "op": "after-handback"}),
            None,
        )
        .await?;
    idle(&client, &id).await?;
    let turns = turn_texts(&provider_requests(home)?);
    ensure!(
        turns.len() == 2 && turns[0].contains(FIRST) && turns[1].contains(QUEUED),
        "provider turns {turns:?}"
    );
    let runs = std::fs::read_to_string(home.join(STORE).with_file_name("holder.log"))?;
    ensure!(runs.contains("agent holder serving"), "{runs}");
    client.shutdown().await;

    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    let stopped = tokio::time::timeout(TIMEOUT, service.wait())
        .await
        .context("the standby did not stop")??;
    ensure!(stopped.success(), "the standby exited with {stopped}");
    ensure!(alive(holder), "the holder stopped with the daemon");
    Ok(())
}
