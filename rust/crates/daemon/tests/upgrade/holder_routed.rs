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
        Self::start_with_provider(false).await
    }

    async fn start_with_provider(fake_codex: bool) -> anyhow::Result<Self> {
        let temp = tempfile::Builder::new().prefix("pr-m").tempdir_in("/tmp")?;
        let home = temp.path().canonicalize()?;
        let port = super::free_port()?;
        if fake_codex {
            super::holder_enable::config(&home, port, "")?;
        } else {
            std::fs::write(
                home.join("config.toml"),
                format!(
                    "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
                 [terminals]\nagent_hooks = false\n\n[agents]\nprobe = false\n",
                ),
            )?;
        }
        let token = Ctx::open(Config::load(&home)?)?
            .auth
            .issue_client(MEMBER_CLIENT)
            .await?
            .1;
        let daemon = Self::spawn(&home)?;
        local(&home).await?.shutdown().await;
        Ok(Self {
            _temp: temp,
            home,
            url: format!("ws://127.0.0.1:{port}/ws"),
            token,
            daemon,
        })
    }

    fn spawn(home: &Path) -> anyhow::Result<Child> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_paseo"));
        command.args(["daemon", "run"]);
        clean_env(&mut command, home);
        let daemon = command
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(home.join("daemon.out"))?)
            .stderr(std::fs::File::create(home.join("daemon.err"))?)
            .kill_on_drop(true)
            .spawn()?;
        Ok(daemon)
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

#[path = "holder_failover.rs"]
mod failover;

pub async fn routed_failover() -> anyhow::Result<()> {
    with_cluster(Scenario::Failover).await
}

enum Scenario {
    Failover,
    Handback,
    AgentScope,
    SwitchApproval,
}

pub async fn routed_timeline_survives_handback() -> anyhow::Result<()> {
    with_cluster(Scenario::Handback).await
}

pub async fn routed_agent_scope_and_handoff() -> anyhow::Result<()> {
    with_cluster(Scenario::AgentScope).await
}

pub async fn routed_switch_approval() -> anyhow::Result<()> {
    with_cluster(Scenario::SwitchApproval).await
}

async fn with_cluster(scenario: Scenario) -> anyhow::Result<()> {
    let mut fixture = Fixture::start("pr", UPGRADE).await?;
    let mut member =
        Member::start_with_provider(matches!(scenario, Scenario::SwitchApproval)).await?;
    let result = run(&mut fixture, &mut member, scenario).await;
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

async fn join(host: &Client, member: &Member, host_id: &str) -> anyhow::Result<Client> {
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
    until_reaches(&app, host_id).await?;

    Ok(app)
}

async fn run(fixture: &mut Fixture, member: &mut Member, scenario: Scenario) -> anyhow::Result<()> {
    let home = fixture.home.clone();
    let home = home.as_path();
    let id = fixture.initial.id.clone();
    let host_url = format!("ws://127.0.0.1:{}/ws", fixture.port);

    let bin = home.join("bin/paseo");
    std::fs::create_dir_all(bin.parent().context("bin dir")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let mut service = super::holder_upgrade::daemon(&bin, home)?;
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
    let app = join(&host, member, &host_id).await?;
    if matches!(scenario, Scenario::Failover) {
        let mut alternate = Member::start().await?;
        let result = tokio::time::timeout(TIMEOUT, async {
            let backup = join(&host, &alternate, &host_id).await?;
            failover::run(
                fixture,
                member,
                &mut service,
                &host,
                &host_id,
                &app,
                &backup,
            )
            .await
        })
        .await;
        let _ = paseo_daemon::pidfile::stop(&alternate.home, TIMEOUT).await;
        alternate.daemon.wait().await?;
        return result.context("entry failover timed out")?;
    }
    if matches!(scenario, Scenario::SwitchApproval) {
        return tokio::time::timeout(TIMEOUT, switch_approval(member, &app, &host_id))
            .await
            .context("remote switch approval stalled")?;
    }
    if matches!(scenario, Scenario::AgentScope) {
        return tokio::time::timeout(TIMEOUT, agent_scope(fixture, member, &host, &app, &host_id))
            .await
            .context("nested agent routes stalled")?;
    }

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

async fn switch_approval(member: &Member, app: &Client, host_id: &str) -> anyhow::Result<()> {
    let ws = super::workspace(app, &member.home.join("repo")).await?;
    let agent = app
        .call(
            "agent.create",
            json!({"workspace_id": ws, "provider": "codex"}),
            None,
        )
        .await?;
    let id = agent["id"].as_str().context("caller id")?;
    let token = Ctx::open(Config::load(&member.home)?)?
        .auth
        .issue_agent("caller", id, &ws)
        .await?
        .1;
    let caller = Client::connect(&member.url, &token).await?;
    // The holder must consult the calling agent's host before applying a preview.
    let switch = "agent.provider.switch_many";
    let mut params = json!({"from": "claude", "to": "codex", "ids": []});
    let preview = caller
        .call(switch, params.clone(), Some(host_id.into()))
        .await?;
    params["apply"] = json!(true);
    params["map"] = preview["map"].clone();
    let error = caller
        .call(switch, params.clone(), Some(host_id.into()))
        .await
        .expect_err("no user reply since preview");
    ensure!(
        error.code == "forbidden" && error.message.contains("has not answered"),
        "remote approval check: {error:?}"
    );
    app.call("agent.prompt", json!({"id": id, "text": "go"}), None)
        .await?;
    app.call("agent.wait", json!({"id": id}), None).await?;
    caller.call(switch, params, Some(host_id.into())).await?;
    Ok(())
}

/// The ancestor and grandchild live on the holder. Only the other host
/// knows that the middle agent belongs to the ancestor.
async fn agent_scope(
    fixture: &Fixture,
    member: &Member,
    host: &Client,
    app: &Client,
    host_id: &str,
) -> anyhow::Result<()> {
    use super::holder_boot::WS_B;
    let peer = app.call("daemon.status", json!({}), None).await?["host_id"]
        .as_str()
        .context("member id")?
        .to_owned();
    until_reaches(host, &peer).await?;
    let remote_ws = super::workspace(app, &member.home.join("repo")).await?;
    let middle = app
        .call(
            "agent.create",
            json!({
                "workspace_id": remote_ws, "provider": "codex", "mode": "read-only",
                "parent": format!("{host_id}/{}", fixture.initial.id)
            }),
            None,
        )
        .await
        .context("middle agent")?;
    let middle_id = middle["id"].as_str().context("middle id")?;
    let middle_ref = format!("{peer}/{middle_id}");
    // Give the middle agent scope over WS_B through an existing child.
    host.call(
        "agent.create",
        json!({"workspace_id": WS_B, "provider": "codex", "parent": middle_ref}),
        None,
    )
    .await?;
    let token = Ctx::open(Config::load(&member.home)?)?
        .auth
        .issue_agent("middle", middle_id, &remote_ws)
        .await?
        .1;
    let middle_client = Client::connect(&member.url, &token).await?;
    let create = json!({"workspace_id": WS_B, "provider": "codex"});
    let mut wrong_mode = create.clone();
    wrong_mode["mode"] = json!("full-access");
    let error = middle_client
        .call("agent.create", wrong_mode, Some(host_id.into()))
        .await
        .expect_err("child mode escalation");
    ensure!(error.code == "forbidden", "wrong mode: {error:?}");
    let child = middle_client
        .call("agent.create", create.clone(), Some(host_id.into()))
        .await
        .context("remote caller creates a child on the holder")?;
    ensure!(
        child["parent"] == middle_ref && child["mode"] == "read-only",
        "lost caller: {child}"
    );
    let ancestor = Client::connect(
        &format!("ws://127.0.0.1:{}/ws", fixture.port),
        &fixture.agent_token,
    )
    .await?;
    ancestor
        .call(
            "agent.rename",
            json!({"id":child["id"],"title":"grandchild"}),
            None,
        )
        .await
        .context("ancestor controls its grandchild")?;
    let unrelated = host.call("agent.create", create, None).await?;
    let error = ancestor
        .call(
            "agent.rename",
            json!({"id":unrelated["id"],"title":"forbidden"}),
            None,
        )
        .await
        .expect_err("unrelated agent in the same workspace");
    ensure!(error.code == "forbidden", "unrelated agent: {error:?}");

    agent_handoff(
        member,
        app,
        &middle_client,
        host_id,
        &middle_ref,
        &remote_ws,
    )
    .await?;

    // Each handoff makes a nested call back to its source for the seed.
    let moved = host
        .call(
            "agent.handoff",
            json!({"id":child["id"],"to":{"host":peer,"workspace_id":remote_ws}}),
            None,
        )
        .await
        .context("handoff from holder")?;
    ensure!(
        moved["workspace_id"] == remote_ws,
        "wrong destination: {moved}"
    );
    let returned = app
        .call(
            "agent.handoff",
            json!({"id":moved["id"],"to":{"host":host_id,"workspace_id":WS_B}}),
            None,
        )
        .await
        .context("handoff to holder")?;
    ensure!(
        returned["workspace_id"] == WS_B && returned["parent"] == middle_ref,
        "wrong return: {returned}"
    );
    let page = host
        .call("agent.timeline.page", json!({"id":returned["id"]}), None)
        .await?;
    ensure!(
        page["items"]
            .as_array()
            .context("timeline")?
            .iter()
            .any(|i| i["kind"] == "seeded_from"),
        "missing seed: {page}"
    );
    Ok(())
}

/// The holder fetches the seed and creates the destination as the caller.
/// Cross-project creation keeps the same parent and permission ceiling.
async fn agent_handoff(
    member: &Member,
    app: &Client,
    caller: &Client,
    holder: &str,
    caller_ref: &str,
    own_ws: &str,
) -> anyhow::Result<()> {
    let (peer, _) = caller_ref.split_once('/').context("caller host")?;
    let other_ws = super::workspace(app, &member.home.join("other")).await?;
    let private = app
        .call(
            "agent.create",
            json!({"workspace_id":other_ws, "provider":"codex"}),
            None,
        )
        .await?;
    let private_id = private["id"].as_str().context("private agent id")?;
    let create = |source: &str| {
        json!({
            "workspace_id":super::holder_boot::WS_B, "provider":"codex", "seed":{"agent":source}
        })
    };
    // Any agent may read any agent's timeline (d2ad0f461), so a seed from an
    // agent in another workspace succeeds. It runs as the caller: the child
    // still records the caller as its parent and keeps its read-only mode.
    let other = caller
        .call(
            "agent.create",
            create(&format!("{peer}/{private_id}")),
            Some(holder.into()),
        )
        .await
        .context("seed from an agent in another workspace")?;
    ensure!(
        other["parent"] == caller_ref && other["mode"] == "read-only",
        "other-workspace seed lost its caller: {other}"
    );
    let child = caller
        .call("agent.create", create(caller_ref), Some(holder.into()))
        .await
        .context("seed child from calling agent's host")?;
    ensure!(
        child["parent"] == caller_ref && child["mode"] == "read-only",
        "lost seed caller: {child}"
    );
    for (agent, workspace) in [(&other, other_ws.as_str()), (&child, own_ws)] {
        let returned = caller
            .call(
                "agent.handoff",
                json!({"id":agent["id"], "to":{"host":peer,"workspace_id":workspace}}),
                Some(holder.into()),
            )
            .await
            .context("agent hands child back to its own host")?;
        ensure!(
            returned["workspace_id"] == workspace
                && returned["parent"] == caller_ref
                && returned["mode"] == "read-only",
            "lost handoff caller: {returned}"
        );
    }
    Ok(())
}
