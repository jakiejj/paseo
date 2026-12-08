use std::net::SocketAddr;
use std::ops::AsyncFnOnce;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_agents::{Agents, holder};
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, Ctx, MethodOpts, internal, server};
use paseo_protocol::types::{Agent, AgentStatus};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;

use super::{WS, boot, phone, read_log, write_config};

const FIXTURE_HOME: &str = "PASEO_TEST_HOLDER_HOME";
const FIXTURE_AGENT: &str = "PASEO_TEST_HOLDER_AGENT";
const FIXTURE_FRONT: &str = "PASEO_TEST_HOLDER_FRONT";
const AGENT_RECORD: &str = "holder-agent ";
const FRONT_RECORD: &str = "holder-front ";
const TIMEOUT: Duration = Duration::from_secs(15);

fn fixture(home: &Path) -> anyhow::Result<Command> {
    let mut child = Command::new(std::env::current_exe()?);
    child
        .args([
            "--ignored",
            "--exact",
            "holder_process::fixture_process",
            "--quiet",
            "--nocapture",
        ])
        .env(FIXTURE_HOME, home)
        .env_remove(FIXTURE_AGENT)
        .env_remove(FIXTURE_FRONT)
        .kill_on_drop(true);
    Ok(child)
}

async fn read_report<T: DeserializeOwned>(
    stdout: impl AsyncRead + Unpin,
    prefix: &str,
) -> anyhow::Result<T> {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if let Some((_, payload)) = line.split_once(prefix) {
            return Ok(serde_json::from_str(payload)?);
        }
    }
    anyhow::bail!("fixture exited without reporting {prefix:?}")
}

async fn with_owner(
    check: impl AsyncFnOnce(&Path, &Agent) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    write_config(home.path())?;
    let mut owner = fixture(home.path())?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stop = owner.stdin.take().context("owner stdin")?;
    let mut stdout = owner.stdout.take().context("owner stdout")?;

    let observed = tokio::time::timeout(TIMEOUT, async {
        let initial: Agent = read_report(&mut stdout, AGENT_RECORD).await?;
        ensure!(
            initial.status == AgentStatus::Blocked,
            "turn is not blocked"
        );
        ensure!(initial.session_id.is_some(), "provider session is missing");

        check(home.path(), &initial).await?;
        ensure!(
            owner.try_wait()?.is_none(),
            "agent owner exited during reattachment"
        );
        anyhow::Ok(())
    })
    .await;

    drop(stop);
    let status = tokio::time::timeout(TIMEOUT, owner.wait()).await??;
    observed??;
    ensure!(status.success(), "owner process failed: {status}");

    let log = read_log(home.path());
    for method in ["initialize", "session/new", "session/prompt"] {
        assert_eq!(
            log.iter()
                .filter(|message| message["method"] == method)
                .count(),
            1,
            "{method}"
        );
    }
    Ok(())
}

fn check_agent(initial: &Agent, attached: &Agent) -> anyhow::Result<()> {
    ensure!(attached.id == initial.id, "attached to a different agent");
    ensure!(
        attached.session_id == initial.session_id,
        "provider session changed"
    );
    ensure!(attached.status == initial.status, "turn status changed");
    Ok(())
}

#[tokio::test]
async fn holder_reattaches_across_controller_processes() -> anyhow::Result<()> {
    with_owner(async |home, initial| {
        for _ in 0..2 {
            let output = fixture(home)?
                .env(FIXTURE_AGENT, &initial.id)
                .output()
                .await?;
            ensure!(
                output.status.success(),
                "controller process failed: {}",
                output.status
            );
            let attached = read_report(output.stdout.as_slice(), AGENT_RECORD).await?;
            check_agent(initial, &attached)?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn holder_serves_authenticated_reads_after_front_replacement() -> anyhow::Result<()> {
    with_owner(async |home, initial| {
        let (_, token) = front_context(home)?
            .auth
            .issue_client("holder-fixture")
            .await?;
        let (address, before) =
            read_from_front(home, "127.0.0.1:0".parse()?, &token, &initial.id).await?;
        check_agent(initial, &before)?;

        // The first front has exited. Reuse its client address and credential.
        let (replacement, after) = read_from_front(home, address, &token, &initial.id).await?;
        ensure!(replacement == address, "front address changed");
        check_agent(initial, &after)
    })
    .await
}

async fn read_from_front(
    home: &Path,
    address: SocketAddr,
    token: &str,
    id: &str,
) -> anyhow::Result<(SocketAddr, Agent)> {
    let mut front = fixture(home)?
        .env(FIXTURE_FRONT, address.to_string())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = front.stdout.take().context("front stdout")?;
    let read = async {
        let address: SocketAddr = read_report(&mut stdout, FRONT_RECORD).await?;
        let client = Client::connect(&format!("ws://{address}/ws"), token).await?;
        let agent = client.call("agent.get", json!({ "id": id }), None).await?;
        anyhow::Ok((address, serde_json::from_value(agent)?))
    }
    .await;
    let stopped = front.kill().await;
    let report = read?;
    stopped?;
    Ok(report)
}

fn front_context(home: &Path) -> anyhow::Result<Ctx> {
    let home = home.join("front");
    std::fs::create_dir_all(&home)?;
    Ctx::open(Config::load(&home)?)
}

#[derive(Deserialize, JsonSchema)]
struct GetAgent {
    id: String,
}

async fn serve_front(home: &Path, address: SocketAddr) -> anyhow::Result<()> {
    let ctx = front_context(home)?;
    let controller = Arc::new(Mutex::new(holder::Controller::connect(home).await?));
    let mut registry = ctx.new_registry();
    registry.method(
        "agent.get",
        MethodOpts::client("Read an agent from the holder"),
        move |_req, params: GetAgent| {
            let controller = controller.clone();
            async move {
                controller
                    .lock()
                    .await
                    .get(&params.id)
                    .await
                    .map_err(|err| err.downcast::<ApiError>().unwrap_or_else(internal))
            }
        },
    );
    ctx.install_registry(registry);

    let listener = TcpListener::bind(address).await?;
    println!(
        "{FRONT_RECORD}{}",
        serde_json::to_string(&listener.local_addr()?)?
    );
    server::serve_on(ctx, listener).await
}

#[tokio::test]
#[ignore = "spawned by the holder integration tests"]
async fn fixture_process() -> anyhow::Result<()> {
    let home = PathBuf::from(std::env::var_os(FIXTURE_HOME).context("holder fixture home")?);
    if let Ok(address) = std::env::var(FIXTURE_FRONT) {
        return serve_front(&home, address.parse()?).await;
    }
    if let Some(id) = std::env::var_os(FIXTURE_AGENT) {
        let id = id.to_str().context("agent id")?;
        let agent = holder::Controller::connect(&home).await?.get(id).await?;
        println!("{AGENT_RECORD}{}", serde_json::to_string(&agent)?);
        return Ok(());
    }

    // The controllers only have the socket. The agent record and its running
    // session live in the owner process, whose database is in memory.
    let ctx = boot(&home, Db::open_in_memory()?).await?;
    let served = async {
        let created = ctx
            .call_local(
                phone(),
                "agent.create",
                json!({"workspace_id": WS, "provider": "fake", "prompt": "needs permission"}),
                None,
                None,
            )
            .await?;
        let id = created["id"].as_str().context("created agent id")?;
        let agent = ctx
            .call_local(
                phone(),
                "agent.wait",
                json!({"id": id, "timeout_ms": 10_000}),
                None,
                None,
            )
            .await?;
        let agents = ctx.services.get::<Agents>().context("agent runtime")?;
        let listener = holder::Listener::bind(agents)?;
        println!("{AGENT_RECORD}{}", serde_json::to_string(&agent)?);

        let mut stop = tokio::io::stdin();
        let mut byte = [0];
        tokio::select! {
            result = listener.serve() => result,
            result = stop.read(&mut byte) => result.map(|_| ()).map_err(Into::into),
        }
    }
    .await;
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    served
}
