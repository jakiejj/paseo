//! End-to-end over the real WebSocket: a daemon from `paseo_daemon::build` on a
//! random port, driven by the Rust client the CLI uses.
//!
//! This test binary has its own `main` (harness = false) because it doubles as
//! the agent: the daemon is configured to launch this same executable with
//! `PASEO_E2E_FAKE_ACP=1`, which then runs the scripted ACP agent from
//! `crates/agents/tests/fixtures`. That keeps `cargo test -p paseo-daemon`
//! self-contained; nothing else has to be built first.

#[path = "../../agents/tests/fixtures/fake_acp.rs"]
mod fake_acp;

mod common;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use common::Daemon;
use paseo_core::client::{Client, ClientEvent, SubHandle};
use paseo_core::permissions::{Permission, PermissionSet};
use serde_json::{Value, json};

const FAKE_ENV: &str = "PASEO_E2E_FAKE_ACP";
const WAIT: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    if std::env::var_os(FAKE_ENV).is_some() {
        fake_acp::main();
        return ExitCode::SUCCESS;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    if rt.block_on(run_all()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Config for the `fake` provider: this executable as the ACP agent.
fn fake_provider(home: &Path) -> String {
    format!(
        "[agents.providers.fake]\ncommand = {:?}\nname = \"Fake\"\nenv = {{ {FAKE_ENV} = \"1\", FAKE_ACP_LOG = {:?} }}\n\n[terminals]\nidle_ms = 60000\n",
        std::env::current_exe()
            .unwrap_or_default()
            .to_string_lossy(),
        home.join("acp.log").to_string_lossy(),
    )
}

/// Print a libtest-style line; true when `r` passed.
fn report(name: &str, r: anyhow::Result<()>) -> bool {
    match &r {
        Ok(()) => println!("test {name} ... ok"),
        Err(e) => eprintln!("test {name} ... FAILED: {e:#}"),
    }
    r.is_ok()
}

/// The shared flow first, then each scenario that builds on it. A failing
/// scenario is reported and the next one still runs.
async fn run_all() -> bool {
    let d = Daemon::start_with(fake_provider).await;
    let d = match d {
        Ok(d) => d,
        Err(e) => return report("start", Err(e)),
    };
    let client = match d.client().await {
        Ok(c) => c,
        Err(e) => return report("connect", Err(e)),
    };
    let f = match flow(&client, &d).await {
        Ok(f) => f,
        Err(e) => return report("full_flow", Err(e)),
    };
    report("full_flow", Ok(()));
    let results = [
        (
            "files_roundtrip",
            files_roundtrip(&client, &f.ws_id, &f.ws_path).await,
        ),
        (
            "agent_creates_and_uses_a_workspace",
            agent_creates_and_uses_a_workspace(&d.url, &f.agent_token, &f.project_id, &f.main_ws)
                .await,
        ),
        (
            "revoke_closes_connections",
            revoke_closes_connections(&client, &d.url).await,
        ),
        ("skills_list", skills_list(&client, &d.home).await),
        (
            "archive_agent_keeps_workspace",
            archive_agent_keeps_workspace(&client, &f.ws_id, &f.ws_path).await,
        ),
        (
            "worktree_setup_runs_once_trusted",
            worktree_setup_runs_once_trusted(&client, &d.home).await,
        ),
        (
            "archive_stops_agents",
            archive_stops_agents(&client, &f.ws_id, &f.agent_id).await,
        ),
        ("agent_on_another_host", agent_on_another_host().await),
        (
            "first_prompt_names_the_workspace",
            first_prompt_names_the_workspace().await,
        ),
        (
            "invited_accounts_hold_their_grants",
            invited_accounts_hold_their_grants(&client, &d.url).await,
        ),
        (
            "revoked_accounts_stop_what_they_started",
            revoked_accounts_stop_what_they_started(&client, &d, &f.main_ws).await,
        ),
        (
            "closed_client_fails_fast",
            closed_client_fails_fast(&client).await,
        ),
    ];
    results
        .into_iter()
        .fold(true, |ok, (name, r)| report(name, r) && ok)
}

/// Next delta (or bytes) on a subscription that satisfies `f`, within [`WAIT`].
async fn next_matching(
    sub: &mut SubHandle,
    what: &str,
    mut f: impl FnMut(&ClientEvent) -> bool,
) -> anyhow::Result<()> {
    let found = tokio::time::timeout(WAIT, async {
        while let Some(ev) = sub.events.recv().await {
            if f(&ev) {
                return true;
            }
        }
        false
    })
    .await
    .with_context(|| format!("timed out waiting for {what}"))?;
    if !found {
        bail!("subscription ended before {what}");
    }
    Ok(())
}

fn delta(ev: &ClientEvent) -> Option<&Value> {
    match ev {
        ClientEvent::Msg(m) => m.delta.as_ref(),
        ClientEvent::Bytes(_) => None,
    }
}

/// What the scenarios after [`flow`] build on.
struct Flow {
    project_id: String,
    main_ws: String,
    ws_id: String,
    ws_path: PathBuf,
    agent_id: String,
    /// The token the daemon handed the agent for MCP.
    agent_token: String,
}

/// Project and worktree, git status, a terminal, an agent turn, and MCP with
/// the agent's token.
async fn flow(client: &Client, d: &Daemon) -> anyhow::Result<Flow> {
    let addr = &d.addr;
    // A colocated jj repo, as users convert theirs.
    let repo = common::init_repo(&d.home)?;
    let opened = client
        .call("project.open", json!({ "path": repo }), None)
        .await?;
    let main_id = opened["workspace"]["id"]
        .as_str()
        .context("main workspace id")?
        .to_string();
    let project_id = opened["project"]["id"]
        .as_str()
        .context("project id")?
        .to_string();
    let ws = client
        .call(
            "workspace.create",
            json!({ "project_id": project_id, "bookmark": "e2e-branch" }),
            None,
        )
        .await?;
    assert_eq!(ws["kind"], "added");
    assert_eq!(ws["bookmark"], "e2e-branch");
    let ws_id = ws["id"].as_str().context("workspace id")?.to_string();
    let ws_path = PathBuf::from(ws["path"].as_str().context("workspace path")?);
    assert!(ws_path.join("README.md").exists(), "trunk checked out");

    // jj.status follows a file write in the Main workspace.
    let mut status = client
        .subscribe("jj.status", json!({ "workspace_id": main_id }), None, None)
        .await?;
    let snap = status
        .first
        .snapshot
        .clone()
        .context("jj.status snapshot")?;
    assert_eq!(snap["files"], json!([]), "{snap}");
    std::fs::write(repo.join("new.txt"), "fresh\n")?;
    next_matching(&mut status, "jj.status delta with new.txt", |ev| {
        delta(ev).is_some_and(|d| d["files"].to_string().contains("new.txt"))
    })
    .await?;
    client.unsubscribe(status.id).await?;
    std::fs::remove_file(repo.join("new.txt"))?;

    // Terminal output arrives on the subscription's binary channel.
    let term = client
        .call(
            "terminal.create",
            json!({ "workspace_id": ws_id, "command": "cat", "title": "e2e" }),
            None,
        )
        .await?;
    let term_id = term["id"].as_str().context("terminal id")?.to_string();
    let mut out = client
        .subscribe("terminal.output", json!({ "id": term_id }), None, None)
        .await?;
    assert!(out.first.channel.is_some(), "binary topic gets a channel");
    client
        .call(
            "terminal.input",
            json!({ "id": term_id, "data": "e2e-ping\n" }),
            None,
        )
        .await?;
    let mut seen = Vec::new();
    next_matching(&mut out, "terminal bytes", |ev| {
        if let ClientEvent::Bytes(b) = ev {
            seen.extend_from_slice(b);
        }
        String::from_utf8_lossy(&seen).contains("e2e-ping")
    })
    .await?;
    client.unsubscribe(out.id).await?;
    client
        .call("terminal.kill", json!({ "id": term_id }), None)
        .await?;

    // Agent turn with the fake ACP agent: timeline items, then attention.
    let mut attention = client
        .subscribe("attention", Value::Null, None, None)
        .await?;
    let agent = client
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake", "prompt": "hello from e2e" }),
            None,
        )
        .await?;
    let agent_id = agent["id"].as_str().context("agent id")?.to_string();
    next_matching(&mut attention, "agent_finished attention", |ev| {
        delta(ev).is_some_and(|d| {
            d["item"]["kind"] == "agent_finished" && d["item"]["target"] == agent_id.as_str()
        })
    })
    .await?;
    let done = client
        .call(
            "agent.wait",
            json!({ "id": agent_id, "timeout_ms": 10_000 }),
            None,
        )
        .await?;
    assert_eq!(done["status"], "idle");
    let timeline = client
        .subscribe("agent.timeline", json!({ "id": agent_id }), None, None)
        .await?;
    let items = timeline
        .first
        .snapshot
        .clone()
        .context("timeline snapshot")?;
    let kinds: Vec<&str> = items
        .as_array()
        .context("items")?
        .iter()
        .filter_map(|i| i["kind"].as_str())
        .collect();
    for k in ["user_message", "assistant_message", "turn_end"] {
        assert!(kinds.contains(&k), "timeline has {k}: {kinds:?}");
    }
    client.unsubscribe(timeline.id).await?;

    // MCP over HTTP with the agent's own token (read from what the agent was given).
    let log = std::fs::read_to_string(d.home.join("acp.log"))?;
    let agent_token = log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["method"] == "session/new")
        .find_map(|m| {
            let servers = m["params"]["mcpServers"].as_array()?.clone();
            servers.iter().find_map(|s| {
                s["headers"].as_array()?.iter().find_map(|h| {
                    h["value"]
                        .as_str()?
                        .strip_prefix("Bearer ")
                        .map(String::from)
                })
            })
        })
        .context("agent token in session/new")?;
    let http = reqwest::Client::new();
    let res: Value = http
        .post(format!("http://{addr}/mcp"))
        .bearer_auth(&agent_token)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let tools: Vec<&str> = res["result"]["tools"]
        .as_array()
        .context("tools")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for t in [
        "agent_create",
        "workspace_list",
        "terminal_create",
        "host_list",
    ] {
        assert!(tools.contains(&t), "agent sees MCP tool {t}: {tools:?}");
    }
    // The agent is scoped to its workspace: its workspace list is that one workspace.
    let res: Value = http
        .post(format!("http://{addr}/mcp"))
        .bearer_auth(&agent_token)
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                       "params": { "name": "workspace_list", "arguments": {} } }))
        .send()
        .await?
        .json()
        .await?;
    let listed = res["result"]["structuredContent"].to_string();
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains(&ws_id) || listed.contains(&ws_id),
        "agent lists its workspace: {res}"
    );

    let main_ws = opened["workspace"]["id"]
        .as_str()
        .context("main workspace id")?
        .to_string();
    Ok(Flow {
        project_id,
        main_ws,
        ws_id,
        ws_path,
        agent_id,
        agent_token,
    })
}

/// A closed client fails calls at once instead of hanging.
/// An invited viewer's session is refused `agent.prompt`; an invited operator's
/// reaches it, until the owner narrows the account, which cuts its session:
/// the reconnect is refused (docs/rs-accounts.md, "Invitations").
async fn invited_accounts_hold_their_grants(owner: &Client, url: &str) -> anyhow::Result<()> {
    async fn redeem(owner: &Client, url: &str, preset: &str) -> anyhow::Result<(Client, String)> {
        let permissions = paseo_core::permissions::preset(preset).context("preset")?;
        let r = owner
            .call(
                "access.invitation.create",
                json!({"targetKind": "new_account", "targetLabel": preset, "targetPermissions": permissions}),
                None,
            )
            .await?;
        let token = format!("psk_{}", paseo_core::ids::secret(24));
        let client = Client::redeem(url, r["token"].as_str().context("token")?, &token).await?;
        Ok((client, token))
    }
    let prompt = json!({"id": "agt_missing", "text": "hi"});
    let (viewer, _) = redeem(owner, url, "viewer").await?;
    let err = viewer
        .call("agent.prompt", prompt.clone(), None)
        .await
        .err();
    let err = err.context("a viewer prompted")?;
    anyhow::ensure!(err.code == "forbidden", "{err:?}");

    let (operator, token) = redeem(owner, url, "operator").await?;
    let err = operator
        .call("agent.prompt", prompt.clone(), None)
        .await
        .err();
    let err = err.context("prompting a missing agent succeeded")?;
    anyhow::ensure!(err.code != "forbidden", "{err:?}");
    let status = operator.call("access.status.get", json!({}), None).await?;
    owner
        .call(
            "access.account.update",
            json!({"accountId": status["currentAccount"]["id"], "permissions": ["daemon.read", "workspace.read"]}),
            None,
        )
        .await?;
    tokio::time::timeout(WAIT, operator.closed()).await?;
    let operator = Client::connect(url, &token).await?;
    let err = operator.call("agent.prompt", prompt, None).await.err();
    let err = err.context("a narrowed operator prompted")?;
    anyhow::ensure!(err.code == "forbidden", "{err:?}");
    Ok(())
}

/// Narrowing an operator to a viewer stops the terminal it opened, the turn
/// of the agent it started and the turn it prompted on the owner's agent,
/// and cuts its agent's connection. Revoking it then moves the ntfy topic it
/// could read; the narrowing, which left it `workspace.read`, did not.
async fn revoked_accounts_stop_what_they_started(
    owner: &Client,
    d: &Daemon,
    ws_id: &str,
) -> anyhow::Result<()> {
    let grants = paseo_core::permissions::preset("operator").context("preset")?;
    let op = d.ctx.auth.create_account("Operator", grants).await?;
    let (_, token) = d.ctx.auth.issue_client_for("operator-phone", &op).await?;
    let operator = Client::connect(&d.url, &token).await?;

    let term = operator
        .call(
            "terminal.create",
            json!({ "workspace_id": ws_id, "command": "cat", "title": "operator" }),
            None,
        )
        .await?;
    let term_id = term["id"].as_str().context("terminal id")?.to_string();
    let theirs = operator
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake", "prompt": "hang" }),
            None,
        )
        .await?;
    let theirs = theirs["id"].as_str().context("agent id")?.to_string();
    let mine = owner
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake" }),
            None,
        )
        .await?;
    let mine = mine["id"].as_str().context("agent id")?.to_string();
    operator
        .call("agent.prompt", json!({ "id": mine, "text": "hang" }), None)
        .await?;
    // The operator's agent token, as its MCP connection holds it.
    let (agent_token, _) = d
        .ctx
        .auth
        .issue_agent_for("agent:probe", &theirs, ws_id, Some(&op))
        .await?;
    let agent_watch = d.ctx.auth.watch(&agent_token.id);
    let topic = |c: &Client| {
        let c = c.clone();
        async move {
            let r = c.call("notify.subscribe_url", json!({}), None).await?;
            anyhow::Ok(r["topic"].as_str().context("topic")?.to_string())
        }
    };
    let known = topic(&operator).await?;

    let narrowed = paseo_core::permissions::preset("viewer").context("preset")?;
    owner
        .call(
            "access.account.update",
            json!({ "accountId": op, "permissions": narrowed }),
            None,
        )
        .await?;
    anyhow::ensure!(agent_watch.is_cancelled(), "the agent's connection was cut");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let list = owner
            .call("terminal.list", json!({ "workspace_id": ws_id }), None)
            .await?;
        let running = list
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["id"] == term_id.as_str() && t["running"] == true);
        if !running {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            bail!("the operator's terminal kept running");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for id in [&theirs, &mine] {
        let done = owner
            .call(
                "agent.wait",
                json!({ "id": id, "timeout_ms": 10_000 }),
                None,
            )
            .await?;
        anyhow::ensure!(done["status"] == "idle", "{id} still runs: {done}");
    }
    anyhow::ensure!(
        topic(owner).await? == known,
        "a viewer still reads the topic"
    );

    owner
        .call("access.account.revoke", json!({ "accountId": op }), None)
        .await?;
    loop {
        if topic(owner).await? != known {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            bail!("the topic the revoked account knew is still in use");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for id in [&theirs, &mine] {
        owner
            .call("agent.archive", json!({ "id": id }), None)
            .await?;
    }
    Ok(())
}

async fn closed_client_fails_fast(client: &Client) -> anyhow::Result<()> {
    client.close();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        client.call("host.info", Value::Null, None),
    )
    .await?;
    assert!(err.is_err());
    Ok(())
}

fn code_of(r: &paseo_core::ApiResult<Value>) -> &str {
    match r {
        Ok(_) => "ok",
        Err(e) => e.code.as_str(),
    }
}

/// file.write then file.read, text and base64, and no escape from the root.
async fn files_roundtrip(client: &Client, ws_id: &str, ws_path: &Path) -> anyhow::Result<()> {
    let w = client
        .call(
            "file.write",
            json!({ "workspace_id": ws_id, "path": "notes/e2e.txt", "text": "written\n" }),
            None,
        )
        .await?;
    assert_eq!(w["size"], 8);
    let r = client
        .call(
            "file.read",
            json!({ "workspace_id": ws_id, "path": "notes/e2e.txt" }),
            None,
        )
        .await?;
    assert_eq!(r["text"], "written\n");
    assert_eq!(
        std::fs::read_to_string(ws_path.join("notes/e2e.txt"))?,
        "written\n"
    );
    // base64 replaces the file; overwrite:false refuses.
    client
        .call(
            "file.write",
            json!({ "workspace_id": ws_id, "path": "notes/e2e.txt", "base64": "AAEC" }),
            None,
        )
        .await?;
    let r = client
        .call(
            "file.read",
            json!({ "workspace_id": ws_id, "path": "notes/e2e.txt" }),
            None,
        )
        .await?;
    assert_eq!(r["binary"], true);
    let again = client
        .call(
            "file.write",
            json!({ "workspace_id": ws_id, "path": "notes/e2e.txt", "text": "x", "overwrite": false }),
            None,
        )
        .await;
    assert_eq!(code_of(&again), "conflict");
    let escape = client
        .call(
            "file.write",
            json!({ "workspace_id": ws_id, "path": "../outside.txt", "text": "x" }),
            None,
        )
        .await;
    assert_ne!(
        code_of(&escape),
        "ok",
        "write outside the workspace refused"
    );
    Ok(())
}

/// An agent token lists every workspace, and reaches the files only of the one the agent created.
async fn agent_creates_and_uses_a_workspace(
    url: &str,
    agent_token: &str,
    project_id: &str,
    main_ws: &str,
) -> anyhow::Result<()> {
    let agent = Client::connect(url, agent_token).await?;
    let before = agent
        .call(
            "file.read",
            json!({ "workspace_id": main_ws, "path": "README.md" }),
            None,
        )
        .await;
    assert_eq!(
        code_of(&before),
        "forbidden",
        "main workspace is not the agent's"
    );
    let made = agent
        .call(
            "workspace.create",
            json!({ "project_id": project_id, "bookmark": "agent-made" }),
            None,
        )
        .await?;
    let made_id = made["id"].as_str().context("created workspace id")?;
    agent
        .call(
            "file.write",
            json!({ "workspace_id": made_id, "path": "from-agent.txt", "text": "hi" }),
            None,
        )
        .await?;
    let r = agent
        .call(
            "file.read",
            json!({ "workspace_id": made_id, "path": "from-agent.txt" }),
            None,
        )
        .await?;
    assert_eq!(r["text"], "hi");
    let listed = agent
        .call("workspace.list", Value::Null, None)
        .await?
        .to_string();
    assert!(
        listed.contains(made_id),
        "agent lists what it created: {listed}"
    );
    assert!(
        listed.contains(main_ws),
        "and the main workspace, as in TS: {listed}"
    );
    agent.close();
    Ok(())
}

/// Revoking a token closes a connection that is using it.
async fn revoke_closes_connections(client: &Client, url: &str) -> anyhow::Result<()> {
    let reserved = client
        .call("token.issue", json!({ "name": "link:someone" }), None)
        .await;
    assert_eq!(
        code_of(&reserved),
        "bad_request",
        "link: names are reserved"
    );
    let issued = client
        .call("token.issue", json!({ "name": "e2e-revoke" }), None)
        .await?;
    let token = issued["token"].as_str().context("token")?;
    let other = Client::connect(url, token).await?;
    other.call("host.info", Value::Null, None).await?;
    client
        .call("token.revoke", json!({ "token": "e2e-revoke" }), None)
        .await?;
    tokio::time::timeout(Duration::from_secs(10), other.closed())
        .await
        .context("revoked connection still open")?;
    assert!(other.call("host.info", Value::Null, None).await.is_err());
    assert!(
        Client::connect(url, token).await.is_err(),
        "revoked token cannot reconnect"
    );
    Ok(())
}

/// skill.list shows the bundled skills against the configured targets.
async fn skills_list(client: &Client, home: &Path) -> anyhow::Result<()> {
    let l = client.call("skill.list", Value::Null, None).await?;
    let names: Vec<&str> = l["skills"]
        .as_array()
        .context("skills")?
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(names.contains(&"paseo"), "bundled skills listed: {names:?}");
    let target = home.join("skills-target").to_string_lossy().into_owned();
    assert_eq!(l["targets"], json!([target]));
    assert!(
        l["skills"]
            .as_array()
            .context("skills")?
            .iter()
            .all(|s| s["state"] == "not_installed"),
        "nothing installed before skill.select: {l}"
    );
    Ok(())
}

/// workspace.archive archives its agents and refuses new agents and terminals.
async fn archive_stops_agents(client: &Client, ws_id: &str, agent_id: &str) -> anyhow::Result<()> {
    client
        .call("workspace.archive", json!({ "id": ws_id }), None)
        .await?;
    let a = client
        .call("agent.get", json!({ "id": agent_id }), None)
        .await?;
    assert_eq!(
        a["archived"], true,
        "agent archived with its workspace: {a}"
    );
    let create = client
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake" }),
            None,
        )
        .await;
    assert_eq!(code_of(&create), "conflict");
    let term = client
        .call("terminal.create", json!({ "workspace_id": ws_id }), None)
        .await;
    assert_eq!(code_of(&term), "conflict");
    Ok(())
}

/// D5: archiving an agent never touches its workspace. The worktree stays
/// active and on disk with its files, and a new agent can start in it.
async fn archive_agent_keeps_workspace(
    client: &Client,
    ws_id: &str,
    ws_path: &Path,
) -> anyhow::Result<()> {
    std::fs::write(ws_path.join("uncommitted.txt"), "keep me\n")?;
    let agent = client
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake", "prompt": "short-lived" }),
            None,
        )
        .await?;
    let id = agent["id"].as_str().context("agent id")?.to_string();
    client
        .call(
            "agent.wait",
            json!({ "id": id, "timeout_ms": 10_000 }),
            None,
        )
        .await?;
    let archived = client
        .call("agent.archive", json!({ "id": id }), None)
        .await?;
    assert_eq!(archived["archived"], true, "agent archived: {archived}");

    let ws = client
        .call("workspace.get", json!({ "id": ws_id }), None)
        .await?;
    assert_eq!(ws["archived"], false, "workspace still active: {ws}");
    assert!(ws_path.join("README.md").exists(), "worktree still on disk");
    assert_eq!(
        std::fs::read_to_string(ws_path.join("uncommitted.txt"))?,
        "keep me\n",
        "uncommitted work kept"
    );
    let listed = client
        .call("workspace.list", Value::Null, None)
        .await?
        .to_string();
    assert!(listed.contains(ws_id), "workspace still listed: {listed}");

    // Another agent continues in the same workspace.
    let next = client
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake", "prompt": "carry on" }),
            None,
        )
        .await?;
    let next_id = next["id"].as_str().context("next agent id")?;
    let done = client
        .call(
            "agent.wait",
            json!({ "id": next_id, "timeout_ms": 10_000 }),
            None,
        )
        .await?;
    assert_eq!(done["status"], "idle");
    Ok(())
}

/// `worktree.setup` from the repo's `.paseo/config.toml` runs when the
/// daemon creates a worktree, but only once the project is trusted, and
/// `workspace.setup.status` reports it. Untrusted, it is skipped.
async fn worktree_setup_runs_once_trusted(client: &Client, home: &Path) -> anyhow::Result<()> {
    let base = home.join("setup-project");
    std::fs::create_dir_all(&base)?;
    let repo = common::init_repo(&base)?;
    std::fs::create_dir_all(repo.join(".paseo"))?;
    std::fs::write(
        repo.join(".paseo/config.toml"),
        "[worktree]\nsetup = [\"echo setup-ran > setup-marker.txt\", \"echo setup-done\"]\n",
    )?;
    common::git(&repo, &["add", "."])?;
    common::git(&repo, &["commit", "-qm", "paseo config"])?;
    // New workspaces start from `trunk()`, which is `main` on origin.
    common::git(&repo, &["push", "-q", "origin", "main"])?;
    let opened = client
        .call("project.open", json!({ "path": repo }), None)
        .await?;
    let project_id = opened["project"]["id"].as_str().context("project id")?;
    let project_path = opened["project"]["path"]
        .as_str()
        .context("project path")?
        .to_string();

    // Untrusted: the worktree is made, setup does not run.
    let untrusted = client
        .call(
            "workspace.create",
            json!({ "project_id": project_id, "bookmark": "setup-untrusted" }),
            None,
        )
        .await?;
    let untrusted_id = untrusted["id"].as_str().context("workspace id")?;
    let untrusted_path = PathBuf::from(untrusted["path"].as_str().context("path")?);
    let none = client
        .call(
            "workspace.setup.status",
            json!({ "workspace_id": untrusted_id }),
            None,
        )
        .await;
    assert!(none.is_err(), "no setup while untrusted: {none:?}");

    // Trust the reviewed sections, then a new worktree runs setup.
    let status = client
        .call(
            "project.trust.status",
            json!({ "path": project_path }),
            None,
        )
        .await?;
    assert_eq!(status["trusted"], false, "{status}");
    let hash = status["hash"].as_str().context("trust hash")?;
    let trusted = client
        .call(
            "project.trust",
            json!({ "path": project_path, "hash": hash }),
            None,
        )
        .await?;
    assert_eq!(trusted["trusted"], true, "{trusted}");

    let ws = client
        .call(
            "workspace.create",
            json!({ "project_id": project_id, "bookmark": "setup-trusted" }),
            None,
        )
        .await?;
    let ws_id = ws["id"].as_str().context("workspace id")?;
    let ws_path = PathBuf::from(ws["path"].as_str().context("path")?);
    let done = tokio::time::timeout(WAIT, async {
        loop {
            let s = client
                .call(
                    "workspace.setup.status",
                    json!({ "workspace_id": ws_id }),
                    None,
                )
                .await?;
            if s["status"] != "running" {
                return anyhow::Ok(s);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("setup never finished")??;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["commands"][1]["log"], "setup-done\n", "{done}");

    // It ran in the new worktree.
    assert_eq!(
        std::fs::read_to_string(ws_path.join("setup-marker.txt"))?,
        "setup-ran\n"
    );
    assert!(
        !untrusted_path.join("setup-marker.txt").exists(),
        "setup did not run in the untrusted worktree"
    );
    Ok(())
}

/// Kind of the timeline item a delta upserts.
fn item_kind(ev: &ClientEvent) -> Option<&str> {
    delta(ev).and_then(|d| d["item"]["kind"].as_str())
}

/// Two daemons in one cluster: a client of A creates an agent on B, follows
/// its timeline, answers its permission request and cancels its turn, all
/// through A.
async fn agent_on_another_host() -> anyhow::Result<()> {
    let a = Daemon::start_with(fake_provider).await?;
    let b = Daemon::start_with(fake_provider).await?;
    let (ca, cb) = (a.client().await?, b.client().await?);
    ca.call(
        "cluster.create",
        json!({ "name": "e2e", "address": a.url }),
        None,
    )
    .await?;
    let code = ca.call("cluster.invite", Value::Null, None).await?["code"]
        .as_str()
        .context("invite code")?
        .to_string();
    cb.call(
        "cluster.join",
        json!({ "code": code, "self_address": b.url }),
        None,
    )
    .await?;
    let b_id = b.ctx.host_id.clone();
    let on_b = || Some(b_id.clone());
    let deadline = tokio::time::Instant::now() + WAIT;
    while ca.call("host.info", Value::Null, on_b()).await.is_err() {
        if tokio::time::Instant::now() > deadline {
            bail!("A never reached B");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A project and agent on B, made through A.
    let repo = common::init_repo(&b.home)?;
    let opened = ca
        .call("project.open", json!({ "path": repo }), on_b())
        .await?;
    let ws_id = opened["workspace"]["id"]
        .as_str()
        .context("workspace id")?
        .to_string();
    let agent = ca
        .call(
            "agent.create",
            json!({ "workspace_id": ws_id, "provider": "fake" }),
            on_b(),
        )
        .await?;
    let id = agent["id"].as_str().context("agent id")?.to_string();
    let on_b_side = cb.call("agent.get", json!({ "id": id }), None).await?;
    assert_eq!(on_b_side["workspace_id"], ws_id.as_str(), "{on_b_side}");
    let on_a_side = ca.call("agent.get", json!({ "id": id }), None).await;
    assert_eq!(
        code_of(&on_a_side),
        "not_found",
        "the agent lives on B only"
    );

    // The timeline streams to A's subscriber.
    let mut timeline = ca
        .subscribe("agent.timeline", json!({ "id": id }), None, on_b())
        .await?;
    ca.call(
        "agent.prompt",
        json!({ "id": id, "text": "permission please" }),
        on_b(),
    )
    .await?;
    next_matching(&mut timeline, "permission item on A", |ev| {
        item_kind(ev) == Some("permission")
    })
    .await?;
    let pending = ca
        .call("agent.permissions", json!({ "id": id }), on_b())
        .await?;
    let request_id = pending[0]["request_id"].clone();
    assert!(!request_id.is_null(), "pending permission: {pending}");
    let answered = ca
        .call(
            "agent.permission.respond",
            json!({ "id": id, "request_id": request_id, "option_id": "allow" }),
            on_b(),
        )
        .await?;
    assert_eq!(answered["done"], true, "{answered}");
    next_matching(&mut timeline, "turn end after the answer", |ev| {
        item_kind(ev) == Some("turn_end")
            && delta(ev).is_some_and(|d| d["item"]["data"]["reason"] == "end_turn")
    })
    .await?;
    let local = cb
        .call("agent.permissions", json!({ "id": id }), None)
        .await?;
    assert_eq!(local, json!([]), "answered on B");

    // A cancel from A ends B's turn.
    ca.call(
        "agent.prompt",
        json!({ "id": id, "text": "hang until cancelled" }),
        on_b(),
    )
    .await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    while cb.call("agent.get", json!({ "id": id }), None).await?["status"] != "running" {
        if tokio::time::Instant::now() > deadline {
            bail!("the hanging turn never started");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ca.call("agent.cancel", json!({ "id": id }), on_b()).await?;
    next_matching(&mut timeline, "cancelled turn end on A", |ev| {
        item_kind(ev) == Some("turn_end")
            && delta(ev).is_some_and(|d| {
                d["item"]["data"]["reason"] == "cancelled"
                    && d["item"]["data"]["cancelled_by"] == common::TOKEN_NAME
            })
    })
    .await?;
    let done = cb
        .call(
            "agent.wait",
            json!({ "id": id, "timeout_ms": 10_000 }),
            None,
        )
        .await?;
    assert_eq!(done["status"], "idle");
    ca.unsubscribe(timeline.id).await?;

    // Each prompt's stored user message records the account of the
    // connection that sent it, on B directly and forwarded through A. The
    // account is made on A and replicates to B.
    let grants = PermissionSet::of(&[
        Permission::DaemonRead,
        Permission::WorkspaceRead,
        Permission::WorkspaceWrite,
    ]);
    let deadline = tokio::time::Instant::now() + WAIT;
    while a.ctx.auth.check_new_account().is_err() {
        if tokio::time::Instant::now() > deadline {
            bail!("A never heard that B replicates accounts");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let operator = a.ctx.auth.create_account("Operator", grants).await?;
    while b.ctx.auth.account_permissions(&operator).await? != Some(grants) {
        if tokio::time::Instant::now() > deadline {
            bail!("the operator account never reached B");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let op_a = Client::connect(
        &a.url,
        &a.ctx
            .auth
            .issue_client_for("operator-a", &operator)
            .await?
            .1,
    )
    .await?;
    let op_b = Client::connect(
        &b.url,
        &b.ctx
            .auth
            .issue_client_for("operator-b", &operator)
            .await?
            .1,
    )
    .await?;
    let a_id = a.ctx.host_id.clone();
    for (client, target, account, via) in [
        (&cb, None, "owner", None),
        (&ca, on_b(), "owner", Some(&a_id)),
        (&op_b, None, operator.as_str(), None),
        (&op_a, on_b(), operator.as_str(), Some(&a_id)),
    ] {
        let text = format!("from {account} via {via:?}");
        client
            .call(
                "agent.prompt",
                json!({ "id": id, "text": text }),
                target.clone(),
            )
            .await?;
        let done = cb
            .call(
                "agent.wait",
                json!({ "id": id, "timeout_ms": 10_000 }),
                None,
            )
            .await?;
        assert_eq!(done["status"], "idle", "{done}");
        let origin = cb
            .call("agent.origin", json!({ "agent_id": id }), None)
            .await?;
        assert_eq!(origin["kind"], "device", "{text}: {origin}");
        assert_eq!(origin["account_id"], account, "{text}: {origin}");
        assert_eq!(
            origin.get("via_host"),
            via.map(|h| json!(h)).as_ref(),
            "{text}: {origin}"
        );
        let message = origin["message_id"].as_str().context("message id")?;
        let items = cb
            .call("agent.timeline.get", json!({ "id": id }), None)
            .await?;
        let stored = items
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["id"] == message)
            .with_context(|| format!("{text}: no item {message}"))?;
        assert_eq!(stored["kind"], "user_message", "{stored}");
        assert_eq!(stored["data"]["text"], text.as_str(), "{stored}");
    }
    op_a.close();
    op_b.close();
    ca.close();
    cb.close();
    Ok(())
}

/// Answers every structured-generation call with a fixed title; counts the
/// workspace-naming calls (their schema asks for a branch too).
#[derive(Default)]
struct FakeLlm {
    workspace_calls: std::sync::atomic::AtomicUsize,
}

const LLM_TITLE: &str = "Fix the flaky login test";

#[async_trait::async_trait]
impl paseo_core::services::LlmService for FakeLlm {
    async fn generate_json(
        &self,
        _instructions: &str,
        _input: &str,
        schema: Value,
    ) -> paseo_core::ApiResult<Value> {
        if schema["properties"].get("branch").is_some() {
            self.workspace_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(json!({ "title": LLM_TITLE }))
    }
}

/// An untitled agent's first prompt names its worktree workspace through the
/// LLM service (agents' `workspace.autoname` call); a title the user gave the
/// workspace is kept.
async fn first_prompt_names_the_workspace() -> anyhow::Result<()> {
    let d = Daemon::start_with(fake_provider).await?;
    let llm = std::sync::Arc::new(FakeLlm::default());
    let dyn_llm: std::sync::Arc<dyn paseo_core::services::LlmService> = llm.clone();
    d.ctx.services.put(dyn_llm);
    let client = d.client().await?;
    let repo = common::init_repo(&d.home)?;
    let opened = client
        .call("project.open", json!({ "path": repo }), None)
        .await?;
    let project_id = opened["project"]["id"].as_str().context("project id")?;

    let title_of = |id: String| {
        let client = &client;
        async move {
            let w = client
                .call("workspace.get", json!({ "id": id }), None)
                .await?;
            anyhow::Ok(w["title"].as_str().unwrap_or_default().to_string())
        }
    };
    let prompt_in = |ws_id: String| {
        let client = &client;
        async move {
            let a = client
                .call(
                    "agent.create",
                    json!({ "workspace_id": ws_id, "provider": "fake", "prompt": "the login test flakes on CI" }),
                    None,
                )
                .await?;
            let id = a["id"].as_str().context("agent id")?.to_string();
            client
                .call(
                    "agent.wait",
                    json!({ "id": id, "timeout_ms": 10_000 }),
                    None,
                )
                .await?;
            anyhow::Ok(id)
        }
    };

    // Placeholder title: replaced with the LLM's.
    let ws = client
        .call(
            "workspace.create",
            json!({ "project_id": project_id }),
            None,
        )
        .await?;
    let ws_id = ws["id"].as_str().context("workspace id")?.to_string();
    let placeholder = ws["title"].as_str().unwrap_or_default().to_string();
    assert_ne!(placeholder, LLM_TITLE);
    let agent_id = prompt_in(ws_id.clone()).await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    while title_of(ws_id.clone()).await? != LLM_TITLE {
        if tokio::time::Instant::now() > deadline {
            bail!("workspace kept its placeholder title {placeholder:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let agent = client
        .call("agent.get", json!({ "id": agent_id }), None)
        .await?;
    assert_eq!(agent["title"], LLM_TITLE, "{agent}");

    // A title given to create: nothing to replace, so the LLM is not asked.
    let named = client
        .call(
            "workspace.create",
            json!({ "project_id": project_id, "title": "Mine" }),
            None,
        )
        .await?;
    let named_id = named["id"].as_str().context("workspace id")?.to_string();
    prompt_in(named_id.clone()).await?;
    // The autoname request is spawned after the prompt; give it time to run if it would.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        llm.workspace_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a titled workspace has no placeholder for the LLM to replace"
    );
    assert_eq!(title_of(named_id).await?, "Mine");
    Ok(())
}
