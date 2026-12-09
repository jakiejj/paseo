//! A fixture daemon that starts its own agent holder (`--holder-fixture-start`)
//! on an isolated marked home: one exclusive owner, a persistent endpoint
//! across daemon restarts, one provider process, and a start that recovers
//! the store when a holder died and left its endpoint, with one owner even
//! when starts race.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::json;
use tokio::process::{Child, Command};

use super::holder_boot::{
    FAKE_CODEX, STORE, TIMEOUT, provider_pid, provider_requests, unix_client,
};
use super::holder_prompt::{count, queue, turn_texts};

pub(super) const CLIENT: &str = "holder-start";
const QUEUED: &str = "queued for the started holder";
pub(super) const OWNER_LOCK: &str = "agent-runtime/owner.lock";
pub(super) const ENDPOINT: &str = "agent-holder/endpoint.json";

pub(super) fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_paseo"));
    command
        .args(args)
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("PASEO")))
        .env("HOME", home)
        .env("PASEO_RS_HOME", home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

pub(super) fn daemon(home: &Path, run: usize) -> anyhow::Result<Child> {
    Ok(command(
        home,
        &[
            "daemon",
            "run",
            "--holder-fixture",
            "--holder-fixture-start",
        ],
    )
    .stdout(std::fs::File::create(
        home.join(format!("daemon-{run}.out")),
    )?)
    .stderr(std::fs::File::create(
        home.join(format!("daemon-{run}.err")),
    )?)
    .spawn()?)
}

pub(super) async fn stop(home: &Path, mut daemon: Child) -> anyhow::Result<()> {
    paseo_daemon::pidfile::stop(home, TIMEOUT).await?;
    ensure!(
        tokio::time::timeout(TIMEOUT, daemon.wait())
            .await??
            .success()
    );
    Ok(())
}

pub(super) fn holder_pid(home: &Path) -> anyhow::Result<u32> {
    Ok(std::fs::read_to_string(home.join(OWNER_LOCK))?
        .trim()
        .parse()?)
}

pub(super) fn endpoint(home: &Path) -> anyhow::Result<u64> {
    Ok(std::fs::metadata(home.join(ENDPOINT))
        .context("the holder endpoint")?
        .ino())
}

/// Running, and not a zombie.
#[cfg(target_os = "linux")]
pub(super) fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(") ")
                .map(|(_, rest)| !rest.starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Running, and not a zombie (`ps`, where there is no `/proc`).
#[cfg(not(target_os = "linux"))]
pub(super) fn alive(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| {
            let stat = String::from_utf8_lossy(&o.stdout);
            !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
        })
}

/// Whether some process holds the store's owner lock.
pub(super) fn owned(home: &Path) -> anyhow::Result<bool> {
    let file = std::fs::File::open(home.join(OWNER_LOCK))?;
    Ok(file.try_lock_shared().is_err())
}

pub(super) fn signal(pid: u32, signal: &str) -> anyhow::Result<()> {
    let status = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()?;
    ensure!(status.success(), "kill {signal} {pid}");
    Ok(())
}

pub(super) async fn until(what: &str, mut check: impl FnMut() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {what}"))
}

pub(super) async fn get(client: &Client, id: &str) -> anyhow::Result<Agent> {
    Ok(serde_json::from_value(
        client.call("agent.get", json!({"id": id}), None).await?,
    )?)
}

pub async fn daemon_starts_holder() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("ps").tempdir_in("/tmp")?;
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
    // Whatever is left: the holder and its provider.
    if let Ok(pid) = holder_pid(home)
        && alive(pid)
    {
        let _ = signal(pid, "-KILL");
    }
    result
}

/// An isolated home after the storage cutover: an empty marked store, the
/// fake Codex provider, and `extra` appended to config.toml. Returns the
/// port and a client token.
pub(super) async fn marked_home(home: &Path, extra: &str) -> anyhow::Result<(u16, String)> {
    let store = home.join(STORE);
    paseo_core::fsutil::private_dir(&home.join("agent-runtime"))?;
    std::fs::create_dir(home.join("work"))?;
    drop(Db::open(&store)?);
    std::os::unix::fs::symlink(&store, home.join("agent-store.owner"))?;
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
             env = {{ {FAKE_CODEX} = \"1\", FAKE_CODEX_LOG = {log:?} }}\n{extra}",
        ),
    )?;
    let token = Ctx::open(Config::load(home)?)?
        .auth
        .issue_client(CLIENT)
        .await?
        .1;
    Ok((port, token))
}

async fn run(home: &Path) -> anyhow::Result<()> {
    let store = home.join(STORE);
    let (port, token) = marked_home(home, "").await?;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");

    // The daemon finds no holder and starts one outside its own session.
    let mut first = daemon(home, 1)?;
    let local = unix_client(home, &mut first).await?;
    let holder = holder_pid(home)?;
    ensure!(
        alive(holder) && Some(holder) != first.id(),
        "a separate holder"
    );
    let published = endpoint(home)?;
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;

    let ws = Client::connect(&ws_url, &token).await?;
    let create = json!({
        "workspace_id": workspace, "provider": "codex",
        "prompt": "needs permission", "op": "create-once",
    });
    let created: Agent =
        serde_json::from_value(ws.call("agent.create", create.clone(), None).await?)?;
    let again: Agent = serde_json::from_value(ws.call("agent.create", create, None).await?)?;
    assert_eq!(again.id, created.id, "the create op is applied once");
    let id = created.id.clone();
    let mut agent = get(&ws, &id).await?;
    tokio::time::timeout(TIMEOUT, async {
        while agent.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
            agent = get(&ws, &id).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("the first turn did not block on its permission")??;
    ensure!(agent.session_id.is_some());
    let pending = ws
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    ensure!(pending.as_array().is_some_and(|p| p.len() == 1));
    let prompt = json!({"id": id, "text": QUEUED, "op": "queued-once"});
    let accepted = ws.call("agent.prompt", prompt.clone(), None).await?;
    assert_eq!(accepted["position"], 1);
    let provider = provider_pid(&store, &agent)?;

    // Exclusive: a second holder refuses the store and changes nothing.
    let second = command(home, &["daemon", "holder-run"]).output().await?;
    ensure!(!second.status.success(), "a second holder started");
    let stderr = String::from_utf8_lossy(&second.stderr);
    ensure!(stderr.contains("another agent holder owns"), "{stderr}");
    assert_eq!(holder_pid(home)?, holder);
    assert_eq!(endpoint(home)?, published);
    ws.shutdown().await;
    local.shutdown().await;

    // The holder, its endpoint and its provider outlive the daemon.
    stop(home, first).await?;
    ensure!(alive(holder) && alive(provider));
    assert_eq!(endpoint(home)?, published);

    // The next daemon attaches to the same holder instead of starting one.
    let mut replacement = daemon(home, 2)?;
    let local = unix_client(home, &mut replacement).await?;
    assert_eq!(holder_pid(home)?, holder);
    assert_eq!(endpoint(home)?, published);
    assert_eq!(provider_pid(&store, &agent)?, provider);
    let ws = Client::connect(&ws_url, &token).await?;
    assert_eq!(get(&ws, &id).await?, agent);
    assert_eq!(
        ws.call("agent.permissions", json!({"id": id}), None)
            .await?,
        pending
    );
    assert_eq!(ws.call("agent.prompt", prompt, None).await?, accepted);
    let answered = ws
        .call(
            "agent.permission.respond",
            json!({"id": id, "request_id": pending[0]["request_id"], "option_id": "accept"}),
            None,
        )
        .await?;
    assert_eq!(answered["data"]["answered_by"], CLIENT);
    let idle = json!({"id": id});
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if get(&ws, &id).await?.status == AgentStatus::Idle
                && queue(&ws, &idle).await?.is_empty()
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("the turn and queue did not finish")??;
    let calls = provider_requests(home)?;
    assert_eq!(count(&calls, "initialize"), 1);
    assert_eq!(count(&calls, "thread/start"), 1);
    assert_eq!(count(&calls, "thread/resume"), 0);
    let turns = turn_texts(&calls);
    ensure!(
        turns.len() == 2 && turns[0].contains("needs permission") && turns[1].contains(QUEUED),
        "provider turns {turns:?}"
    );
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, replacement).await?;
    let host = rusqlite::Connection::open(home.join("paseo.db"))?;
    let tables: u64 = host.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('agents', 'prompt_ops')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 0, "the daemon keeps no agent records");
    drop(host);

    // A clean holder stop removes the endpoint and frees the store.
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;
    ensure!(!home.join("agent-holder").exists() && !owned(home)?);
    until("the provider to stop", || !alive(provider)).await?;

    // A clean home gets a new holder that reopens the same store.
    let mut third = daemon(home, 3)?;
    let local = unix_client(home, &mut third).await?;
    let restarted = holder_pid(home)?;
    ensure!(restarted != holder && alive(restarted));
    let ws = Client::connect(&ws_url, &token).await?;
    let reopened = get(&ws, &id).await?;
    assert_eq!(reopened.id, id);
    assert_eq!(reopened.session_id, agent.session_id);
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, third).await?;

    // A holder that dies without a clean stop leaves its endpoint. No one
    // holds the owner lock, so the next start brings up a new holder: it
    // clears the stale endpoint and reopens the same store.
    signal(restarted, "-KILL")?;
    // Its other threads still hold the lock for a moment after its main
    // thread shows as exited.
    until("the killed holder to release the store", || {
        !alive(restarted) && !owned(home).unwrap_or(true)
    })
    .await?;
    let stale = std::fs::read(home.join(ENDPOINT))?;
    let marker = std::fs::read_link(home.join("agent-store.owner"))?;
    let mut fourth = daemon(home, 4)?;
    let local = unix_client(home, &mut fourth).await?;
    let recovered = holder_pid(home)?;
    ensure!(recovered != restarted && alive(recovered), "a new holder");
    ensure!(
        std::fs::read(home.join(ENDPOINT))? != stale,
        "a new endpoint"
    );
    assert_eq!(std::fs::read_link(home.join("agent-store.owner"))?, marker);
    let ws = Client::connect(&ws_url, &token).await?;
    let reopened = get(&ws, &id).await?;
    assert_eq!(reopened.id, id);
    assert_eq!(reopened.session_id, agent.session_id);
    ws.shutdown().await;
    local.shutdown().await;
    stop(home, fourth).await?;
    signal(recovered, "-TERM")?;
    until("the holder to stop", || !alive(recovered)).await?;
    Ok(())
}

/// Live `paseo daemon holder-run` processes of `home`.
fn holder_runs(home: &Path) -> Vec<u32> {
    let wanted = format!("PASEO_RS_HOME={}", home.display());
    let mut pids: Vec<u32> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            let has =
                |bytes: &[u8], arg: &str| bytes.split(|b| *b == 0).any(|a| a == arg.as_bytes());
            has(&cmdline, "holder-run") && has(&environ, &wanted) && alive(*pid)
        })
        .collect();
    pids.sort_unstable();
    pids
}

pub async fn daemons_race_to_recover() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pr").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let result = race(home).await;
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
    for pid in holder_runs(home) {
        let _ = signal(pid, "-KILL");
    }
    result
}

/// A holder dies; two daemons and a bare `holder-run` then start at once,
/// three times over. Each time one daemon serves, the other loses the pid
/// file, and exactly one holder owns the store, whichever process took it.
async fn race(home: &Path) -> anyhow::Result<()> {
    let store = home.join(STORE);
    let (port, token) = marked_home(home, "").await?;
    let ws_url = format!("ws://127.0.0.1:{port}/ws");
    let mut first = daemon(home, 1)?;
    let local = unix_client(home, &mut first).await?;
    let opened = local
        .call("project.open", json!({"path": home.join("work")}), None)
        .await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace")?;
    let created: Agent = serde_json::from_value(
        local
            .call(
                "agent.create",
                json!({"workspace_id": workspace, "provider": "codex", "prompt": "needs permission"}),
                None,
            )
            .await?,
    )?;
    let id = created.id.clone();
    let mut agent = get(&local, &id).await?;
    tokio::time::timeout(TIMEOUT, async {
        while agent.status != AgentStatus::Blocked {
            tokio::time::sleep(Duration::from_millis(25)).await;
            agent = get(&local, &id).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("the first turn did not block on its permission")??;
    let provider = provider_pid(&store, &agent)?;
    local.shutdown().await;
    stop(home, first).await?;

    for round in 0..3 {
        let dead = holder_pid(home)?;
        if alive(dead) {
            signal(dead, "-KILL")?;
        }
        until("the killed holder to release the store", || {
            !alive(dead) && !owned(home).unwrap_or(true)
        })
        .await?;
        let stale = std::fs::read(home.join(ENDPOINT))?;

        let run = 10 + 2 * round;
        let mut a = daemon(home, run)?;
        let mut b = daemon(home, run + 1)?;
        let bare = command(home, &["daemon", "holder-run"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let bare_pid = bare.id().context("bare holder pid")?;
        let (mut server, lost) = tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Some(status) = a.try_wait()? {
                    return anyhow::Ok((b, status));
                }
                if let Some(status) = b.try_wait()? {
                    return anyhow::Ok((a, status));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("one of the racing daemons should lose the pid file")??;
        ensure!(!lost.success(), "round {round}: both daemons served");
        let local = unix_client(home, &mut server).await?;
        let owner = holder_pid(home)?;
        ensure!(alive(owner), "round {round}: the owner runs");
        until("one holder process", || holder_runs(home) == [owner]).await?;
        ensure!(owned(home)?);
        ensure!(
            std::fs::read(home.join(ENDPOINT))? != stale,
            "round {round}: a new endpoint"
        );
        if owner != bare_pid {
            let out = tokio::time::timeout(TIMEOUT, bare.wait_with_output()).await??;
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(
                !out.status.success() && stderr.contains("another agent holder owns"),
                "round {round}: the bare holder: {stderr}"
            );
        } else {
            // Ours to stop at the next round's start; keep it from being
            // killed when the child handle drops.
            std::mem::forget(bare);
        }
        let ws = Client::connect(&ws_url, &token).await?;
        let reopened = get(&ws, &id).await?;
        assert_eq!(reopened.id, id);
        assert_eq!(reopened.session_id, agent.session_id);
        ws.shutdown().await;
        local.shutdown().await;
        stop(home, server).await?;
        ensure!(
            holder_runs(home) == [owner],
            "round {round}: the holder outlives the daemon"
        );
    }
    // No provider a dead holder left still runs.
    ensure!(!alive(provider), "the dead holder's provider still runs");
    Ok(())
}

/// How long the slowed holder takes to publish its endpoint: past the fixed
/// 20 s the daemon used to allow.
const SLOW_START: Duration = Duration::from_secs(25);

/// A holder that takes longer to start than any fixed deadline would allow
/// (a loaded host stalls it with no CPU and no output) is still waited on,
/// because it runs; the daemon then serves through it.
pub async fn daemon_waits_for_a_slow_holder() -> anyhow::Result<()> {
    let temp = tempfile::Builder::new().prefix("pw").tempdir_in("/tmp")?;
    let home = temp.path().canonicalize()?;
    let home = home.as_path();
    let result = slow(home).await;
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
    for pid in holder_runs(home) {
        let _ = signal(pid, "-KILL");
    }
    result
}

async fn slow(home: &Path) -> anyhow::Result<()> {
    marked_home(home, "").await?;
    let started = std::time::Instant::now();
    let mut daemon = command(
        home,
        &[
            "daemon",
            "run",
            "--holder-fixture",
            "--holder-fixture-start",
        ],
    )
    .env(
        "PASEO_HOLDER_FIXTURE_START_DELAY_MS",
        SLOW_START.as_millis().to_string(),
    )
    .stdout(std::fs::File::create(home.join("daemon-slow.out"))?)
    .stderr(std::fs::File::create(home.join("daemon-slow.err"))?)
    .spawn()?;
    let local = unix_client(home, &mut daemon).await?;
    ensure!(
        started.elapsed() >= SLOW_START,
        "the daemon served before the slowed holder published its endpoint"
    );
    let holder = holder_pid(home)?;
    ensure!(
        alive(holder) && holder_runs(home) == vec![holder],
        "one holder"
    );
    let listed = local.call("agent.list", json!({}), None).await?;
    ensure!(
        listed.is_array() || listed.is_object(),
        "agent.list through the holder: {listed}"
    );
    local.shutdown().await;
    stop(home, daemon).await?;
    ensure!(alive(holder), "the holder outlived the daemon");
    signal(holder, "-TERM")?;
    until("the holder to stop", || !alive(holder)).await?;
    Ok(())
}
