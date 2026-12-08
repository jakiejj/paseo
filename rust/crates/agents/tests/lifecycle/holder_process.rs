use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_agents::{Agents, holder};
use paseo_core::db::Db;
use paseo_protocol::types::{Agent, AgentStatus};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;

use super::{WS, boot, phone, read_log, write_config};

const FIXTURE_HOME: &str = "PASEO_TEST_HOLDER_HOME";
const FIXTURE_AGENT: &str = "PASEO_TEST_HOLDER_AGENT";
const RECORD: &str = "holder-agent ";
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
        .kill_on_drop(true);
    Ok(child)
}

async fn read_agent(stdout: impl AsyncRead + Unpin) -> anyhow::Result<Agent> {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if let Some((_, agent)) = line.split_once(RECORD) {
            return Ok(serde_json::from_str(agent)?);
        }
    }
    anyhow::bail!("fixture exited without reporting an agent")
}

#[tokio::test]
async fn holder_reattaches_across_controller_processes() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    write_config(home.path())?;
    let mut owner = fixture(home.path())?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stop = owner.stdin.take().context("owner stdin")?;
    let mut stdout = owner.stdout.take().context("owner stdout")?;

    let observed = tokio::time::timeout(TIMEOUT, async {
        let initial = read_agent(&mut stdout).await?;
        ensure!(
            initial.status == AgentStatus::Blocked,
            "turn is not blocked"
        );
        ensure!(initial.session_id.is_some(), "provider session is missing");

        for _ in 0..2 {
            let output = fixture(home.path())?
                .env(FIXTURE_AGENT, &initial.id)
                .output()
                .await?;
            ensure!(
                output.status.success(),
                "controller process failed: {}",
                output.status
            );
            let attached = read_agent(output.stdout.as_slice()).await?;
            ensure!(attached.id == initial.id, "attached to a different agent");
            ensure!(
                attached.session_id == initial.session_id,
                "provider session changed"
            );
            ensure!(attached.status == initial.status, "turn status changed");
        }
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

#[tokio::test]
#[ignore = "spawned by holder_reattaches_across_controller_processes"]
async fn fixture_process() -> anyhow::Result<()> {
    let home = PathBuf::from(std::env::var_os(FIXTURE_HOME).context("holder fixture home")?);
    if let Some(id) = std::env::var_os(FIXTURE_AGENT) {
        let id = id.to_str().context("agent id")?;
        let agent = holder::Controller::connect(&home).await?.get(id).await?;
        println!("{RECORD}{}", serde_json::to_string(&agent)?);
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
        println!("{RECORD}{}", serde_json::to_string(&agent)?);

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
