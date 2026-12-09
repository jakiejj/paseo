//! A client of another cluster member follows a holder-attached host's agent
//! timeline across a failed upgrade, as the M2 app followed Bakery's: the
//! member dials the host (which answers on a reverse half, having no way to
//! dial back), the candidate exits at startup, and the standby serves again.
//! The routed subscription opened before the attempt must end with `closed`
//! or `resync` so the client reopens it, or keep delivering; then the turn
//! the handback lets run reaches the client.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_core::Ctx;
use paseo_core::client::{Client, ClientEvent};
use paseo_core::config::Config;
use paseo_daemon::upgrade::UpgradeOutcome;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use super::holder_boot::TIMEOUT;
use super::holder_prompt::Fixture;
use super::holder_upgrade::{UPGRADE, clean_env, local, owner, record, upgrade};

const MEMBER_CLIENT: &str = "member-app";
/// How soon the app's store reopens a subscription that ended.
const REOPEN: Duration = Duration::from_millis(250);

/// What the member's client saw of the host's agent timeline.
enum Seen {
    Opened(u64),
    Refused(String),
    Item(Value),
    Ended(String),
}

/// Follow `id`'s timeline on `host` through `client`'s daemon like the app's
/// store: reopen 250 ms after `closed`, `resync`, a dropped stream or a
/// refused subscribe, with `since_rev` past the largest rev held.
fn follow(client: Client, host: String, id: String, mut rev: u64) -> mpsc::UnboundedReceiver<Seen> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let params = json!({"id": id, "since_rev": rev});
            let mut sub = match client
                .subscribe("agent.timeline", params, None, Some(host.clone()))
                .await
            {
                Ok(sub) => sub,
                Err(e) => {
                    if tx.send(Seen::Refused(e.to_string())).is_err() {
                        return;
                    }
                    tokio::time::sleep(REOPEN).await;
                    continue;
                }
            };
            let _ = tx.send(Seen::Opened(rev));
            for item in sub
                .first
                .snapshot
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                rev = rev.max(item["rev"].as_u64().unwrap_or(0));
                let _ = tx.send(Seen::Item(item.clone()));
            }
            let why = loop {
                match sub.events.recv().await {
                    Some(ClientEvent::Msg(m)) => {
                        if let Some(e) = &m.closed {
                            break format!("closed: {e}");
                        }
                        if m.resync.is_some() {
                            break "resync".to_string();
                        }
                        if let Some(item) = m.delta.as_ref().map(|d| &d["item"])
                            && item.is_object()
                        {
                            rev = rev.max(item["rev"].as_u64().unwrap_or(0));
                            let _ = tx.send(Seen::Item(item.clone()));
                        }
                    }
                    Some(ClientEvent::Bytes(_)) => {}
                    None => break "stream ended".to_string(),
                }
            };
            if tx.send(Seen::Ended(why)).is_err() {
                return;
            }
            tokio::time::sleep(REOPEN).await;
        }
    });
    rx
}

/// A plain daemon on its own home and port: the cluster member.
struct Member {
    _temp: tempfile::TempDir,
    home: std::path::PathBuf,
    url: String,
    token: String,
    daemon: Child,
}

impl Member {
    async fn start() -> anyhow::Result<Self> {
        let temp = tempfile::Builder::new().prefix("pr-m").tempdir_in("/tmp")?;
        let home = temp.path().canonicalize()?;
        let port = super::free_port()?;
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
                 [terminals]\nagent_hooks = false\n\n[agents]\nprobe = false\n",
            ),
        )?;
        let token = Ctx::open(Config::load(&home)?)?
            .auth
            .issue_client(MEMBER_CLIENT)
            .await?
            .1;
        let mut command = Command::new(env!("CARGO_BIN_EXE_paseo"));
        command.args(["daemon", "run"]);
        clean_env(&mut command, &home);
        let daemon = command
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(home.join("daemon.out"))?)
            .stderr(std::fs::File::create(home.join("daemon.err"))?)
            .kill_on_drop(true)
            .spawn()?;
        local(&home).await?.shutdown().await;
        Ok(Self {
            _temp: temp,
            home,
            url: format!("ws://127.0.0.1:{port}/ws"),
            token,
            daemon,
        })
    }
}

/// Whether `client`'s daemon reaches `host` now.
async fn reaches(client: &Client, host: &str) -> anyhow::Result<bool> {
    let hosts = client.call("host.list", json!({}), None).await?;
    Ok(hosts
        .as_array()
        .into_iter()
        .flatten()
        .any(|h| h["id"] == host && h["reachable"] == true))
}

async fn until_reaches(client: &Client, host: &str) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while !reaches(client, host).await? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    })
    .await
    .with_context(|| format!("the member never reached {host}"))?
}

/// The next item past `rev` the follower sees, with everything it saw.
async fn next_item(
    seen: &mut mpsc::UnboundedReceiver<Seen>,
    rev: u64,
    log: &mut Vec<String>,
) -> anyhow::Result<Value> {
    let found = tokio::time::timeout(TIMEOUT, async {
        while let Some(s) = seen.recv().await {
            log.push(match &s {
                Seen::Opened(since) => format!("opened since_rev={since}"),
                Seen::Refused(e) => format!("refused: {e}"),
                Seen::Item(i) => format!("item rev={} kind={}", i["rev"], i["kind"]),
                Seen::Ended(why) => format!("ended: {why}"),
            });
            if let Seen::Item(item) = s
                && item["rev"].as_u64().is_some_and(|r| r > rev)
            {
                return Some(item);
            }
        }
        None
    })
    .await;
    match found {
        Ok(Some(item)) => Ok(item),
        _ => anyhow::bail!("no item past rev {rev} reached the member's client; it saw {log:#?}"),
    }
}

/// A candidate that answers the holder probe and version checks as the real
/// binary but exits at startup, as the crashing build did.
fn crashing_candidate(home: &Path) -> anyhow::Result<std::path::PathBuf> {
    let path = home.join("bin/crashing");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = run ]; then\n  \
             echo 'candidate fails at startup' >&2\n  exit 1\nfi\nexec {:?} \"$@\"\n",
            env!("CARGO_BIN_EXE_paseo")
        ),
    )?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(path)
}

pub async fn routed_timeline_survives_handback() -> anyhow::Result<()> {
    let mut fixture = Fixture::start("pr", UPGRADE).await?;
    let mut member = Member::start().await?;
    let result = run(&mut fixture, &member).await;
    if result.is_err() {
        for (who, home) in [("host", &fixture.home), ("member", &member.home)] {
            for log in ["daemon.err", "daemon.log"] {
                let text = std::fs::read_to_string(home.join(log)).unwrap_or_default();
                let tail: Vec<_> = text.lines().rev().take(60).collect();
                eprintln!(
                    "--- {who} {log}\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
        }
    }
    let _ = paseo_daemon::pidfile::stop(&member.home, TIMEOUT).await;
    let _ = member.daemon.wait().await;
    let _ = paseo_daemon::pidfile::stop(&fixture.home, TIMEOUT).await;
    let _ = fixture.stop_owner().await;
    result
}

async fn run(fixture: &mut Fixture, member: &Member) -> anyhow::Result<()> {
    let home = fixture.home.clone();
    let home = home.as_path();
    let id = fixture.initial.id.clone();
    let host_url = format!("ws://127.0.0.1:{}/ws", fixture.port);

    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let _service = super::holder_upgrade::daemon(&bin, home)?;
    let host = local(home).await?;
    let serving = owner(home).context("the host daemon")?;
    let host_id = host.call("daemon.status", json!({}), None).await?["host_id"]
        .as_str()
        .context("host id")?
        .to_owned();

    // The member joins and dials the host; the host cannot dial back.
    host.call(
        "cluster.create",
        json!({"name": "routed", "address": host_url}),
        None,
    )
    .await?;
    let code = host.call("cluster.invite", json!({}), None).await?["code"]
        .as_str()
        .context("invite code")?
        .to_owned();
    let unreachable = format!("ws://127.0.0.1:{}/ws", super::free_port()?);
    let app = Client::connect(&member.url, &member.token).await?;
    app.call(
        "cluster.join",
        json!({"code": code, "self_address": unreachable}),
        None,
    )
    .await?;
    until_reaches(&app, &host_id).await?;

    // The member's client follows the agent before the attempt.
    let page = app
        .call(
            "agent.timeline.page",
            json!({"id": id}),
            Some(host_id.clone()),
        )
        .await?;
    let rev = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["rev"].as_u64())
        .max()
        .unwrap_or(0);
    let mut seen = follow(app.clone(), host_id.clone(), id.clone(), rev);
    let mut log = Vec::new();
    match tokio::time::timeout(TIMEOUT, seen.recv()).await {
        Ok(Some(Seen::Opened(_))) => {}
        Ok(Some(Seen::Refused(e))) => anyhow::bail!("the routed subscription was refused: {e}"),
        _ => anyhow::bail!("the routed subscription did not open"),
    }

    // The upgrade drains, the candidate exits at startup, the standby serves again.
    let attempt = upgrade(
        &host,
        json!({
            "candidate": crashing_candidate(home)?, "install": bin,
            "skip_preflight": true, "force": true,
        }),
    )
    .await?;
    host.shutdown().await;
    let failed = record(home, &attempt, |r| r.outcome.finished()).await?;
    ensure!(failed.outcome == UpgradeOutcome::Fail, "{failed:?}");
    let host = local(home).await?;
    ensure!(owner(home) == Some(serving), "the standby serves again");
    until_reaches(&app, &host_id).await?;

    // The handback lets the blocked turn run: its items reach the member.
    let ws = Client::connect(&host_url, &fixture.token).await?;
    let pending = ws
        .call("agent.permissions", json!({"id": id}), None)
        .await?;
    let request = pending[0]["request_id"].clone();
    ensure!(!request.is_null(), "no pending permission: {pending}");
    let rev = ws
        .call("agent.timeline.page", json!({"id": id}), None)
        .await?["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["rev"].as_u64())
        .max()
        .unwrap_or(0);
    ws.call(
        "agent.permission.respond",
        json!({"id": id, "request_id": request, "option_id": "accept"}),
        None,
    )
    .await?;
    let item = next_item(&mut seen, rev, &mut log).await?;
    ensure!(item["agent_id"] == id.as_str(), "{item}");
    ws.shutdown().await;
    host.shutdown().await;
    app.shutdown().await;
    Ok(())
}
