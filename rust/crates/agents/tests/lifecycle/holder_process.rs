use std::net::SocketAddr;
use std::ops::AsyncFnOnce;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, ensure};
use paseo_agents::holder::{self, PendingPermission, RespondParams};
use paseo_agents::{Agents, PromptResult, QueuedPrompt};
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, ApiResult, Ctx, MethodOpts, Req, internal, server};
use paseo_protocol::types::{Agent, AgentStatus, TimelineItem, TimelineKind};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;

use super::{WS, boot, phone, read_log, replies, write_config, write_config_with};

const FIXTURE_HOME: &str = "PASEO_TEST_HOLDER_HOME";
const FIXTURE_AGENT: &str = "PASEO_TEST_HOLDER_AGENT";
const FIXTURE_FRONT: &str = "PASEO_TEST_HOLDER_FRONT";
const FIXTURE_QUEUE: &str = "PASEO_TEST_HOLDER_QUEUE";
/// A holder on this store file: it recovers the store's agents and serves
/// them, for the crash tests.
const FIXTURE_STORE: &str = "PASEO_TEST_HOLDER_STORE";
const READY_RECORD: &str = "holder-ready ";
const INITIAL_PROMPT: &str = "needs permission";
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
        .env_remove(FIXTURE_QUEUE)
        .env_remove(FIXTURE_STORE)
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
    queued_prompts: &[&str],
    check: impl AsyncFnOnce(&Path, &Agent) -> anyhow::Result<()>,
) -> anyhow::Result<Vec<Value>> {
    let home = tempfile::tempdir()?;
    write_config(home.path())?;
    let mut owner = fixture(home.path())?
        .env(FIXTURE_QUEUE, serde_json::to_string(queued_prompts)?)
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
    for method in ["initialize", "session/new"] {
        assert_eq!(
            log.iter()
                .filter(|message| message["method"] == method)
                .count(),
            1,
            "{method}"
        );
    }
    assert!(
        !log.iter()
            .any(|message| message["method"] == "session/load")
    );
    Ok(log)
}

fn prompt_texts(log: &[Value]) -> Vec<&str> {
    log.iter()
        .filter(|message| message["method"] == "session/prompt")
        .map(|message| {
            message["params"]["prompt"][0]["text"]
                .as_str()
                .expect("prompt text")
        })
        .collect()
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
    let log = with_owner(&[], async |home, initial| {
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
    .await?;
    assert_eq!(prompt_texts(&log), [INITIAL_PROMPT]);
    Ok(())
}

#[tokio::test]
async fn holder_answers_original_permission_and_drains_queue_after_front_replacement()
-> anyhow::Result<()> {
    const ACTOR: &str = "holder-fixture";
    const QUEUED: [&str; 3] = [
        "first queued prompt",
        "second queued prompt",
        "third queued prompt",
    ];
    let log = with_owner(&QUEUED, async |home, initial| {
        let auth = front_context(home)?.auth.clone();
        let (_, token) = auth.issue_client(ACTOR).await?;
        let (_, agent_token) = auth.issue_agent("holder-agent", &initial.id, WS).await?;
        let (address, (pending, original_queue)) =
            with_front(home, "127.0.0.1:0".parse()?, &token, async |client| {
                check_agent(initial, &read_agent(client, &initial.id).await?)?;
                let pending = read_permissions(client, &initial.id).await?;
                let [request]: [PendingPermission; 1] = pending
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("expected one permission"))?;
                let queue = read_queue(client, &initial.id).await?;
                let prompts: Vec<_> = queue.iter().map(|entry| entry.text.as_str()).collect();
                assert_eq!(prompts, QUEUED);
                Ok((request, queue))
            })
            .await?;
        assert_eq!(prompt_texts(&read_log(home)), [INITIAL_PROMPT]);

        let (replacement, ()) = with_front(home, address, &token, async |client| {
            check_agent(initial, &read_agent(client, &initial.id).await?)?;
            assert_eq!(
                read_permissions(client, &initial.id).await?,
                std::slice::from_ref(&pending)
            );
            assert_eq!(read_queue(client, &initial.id).await?, original_queue);
            assert_eq!(prompt_texts(&read_log(home)), [INITIAL_PROMPT]);

            let respond = json!({
                "id": initial.id,
                "request_id": pending.request_id,
                "option_id": "allow",
            });
            let agent = Client::connect(&format!("ws://{address}/ws"), &agent_token).await?;
            assert_eq!(
                read_permissions(&agent, &initial.id).await?,
                std::slice::from_ref(&pending)
            );
            let denied = agent
                .call("agent.permission.respond", respond.clone(), None)
                .await;
            assert_eq!(denied.expect_err("agent cannot answer").code, "forbidden");

            let answered: TimelineItem = serde_json::from_value(
                client
                    .call("agent.permission.respond", respond.clone(), None)
                    .await?,
            )?;
            assert_eq!(answered.id, pending.item_id);
            assert_eq!(answered.kind, TimelineKind::Permission);
            assert!(answered.done);
            assert_eq!(answered.data["request_id"], pending.request_id);
            assert_eq!(answered.data["answer"], "allow");
            assert_eq!(answered.data["answered_by"], ACTOR);
            let duplicate = client.call("agent.permission.respond", respond, None).await;
            assert_eq!(
                duplicate.expect_err("permission is settled").code,
                "not_found"
            );
            assert!(read_permissions(client, &initial.id).await?.is_empty());

            // The owner fixture's deadline bounds this wait.
            loop {
                let current = read_agent(client, &initial.id).await?;
                assert_eq!(current.id, initial.id);
                assert_eq!(current.session_id, initial.session_id);
                if current.status == AgentStatus::Idle {
                    assert!(read_queue(client, &initial.id).await?.is_empty());
                    break;
                }
                ensure!(
                    matches!(current.status, AgentStatus::Blocked | AgentStatus::Running),
                    "unexpected status after answering the permission: {:?}",
                    current.status
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        })
        .await?;
        ensure!(replacement == address, "front address changed");
        Ok(())
    })
    .await?;

    let response = replies(&log);
    assert_eq!(response.len(), 1);
    assert_eq!(
        response[0]["result"],
        json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
    );
    let approval = log
        .iter()
        .position(|message| message == response[0])
        .context("provider approval response")?;
    assert_eq!(prompt_texts(&log[..approval]), [INITIAL_PROMPT]);
    assert_eq!(prompt_texts(&log[approval + 1..]), QUEUED);
    let mut sessions = log
        .iter()
        .filter(|message| message["method"] == "session/prompt")
        .map(|message| {
            message["params"]["sessionId"]
                .as_str()
                .expect("provider session id")
        });
    let original_session = sessions.next().context("original turn")?;
    assert!(sessions.all(|session| session == original_session));
    Ok(())
}

async fn read_agent(client: &Client, id: &str) -> anyhow::Result<Agent> {
    Ok(serde_json::from_value(
        client.call("agent.get", json!({ "id": id }), None).await?,
    )?)
}

async fn read_permissions(client: &Client, id: &str) -> anyhow::Result<Vec<PendingPermission>> {
    Ok(serde_json::from_value(
        client
            .call("agent.permissions", json!({ "id": id }), None)
            .await?,
    )?)
}

async fn read_queue(client: &Client, id: &str) -> anyhow::Result<Vec<QueuedPrompt>> {
    Ok(serde_json::from_value(
        client
            .call("agent.queue", json!({ "id": id }), None)
            .await?,
    )?)
}

async fn with_front<T>(
    home: &Path,
    address: SocketAddr,
    token: &str,
    check: impl AsyncFnOnce(&Client) -> anyhow::Result<T>,
) -> anyhow::Result<(SocketAddr, T)> {
    let mut front = fixture(home)?
        .env(FIXTURE_FRONT, address.to_string())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = front.stdout.take().context("front stdout")?;
    let read = async {
        let address: SocketAddr = read_report(&mut stdout, FRONT_RECORD).await?;
        let client = Client::connect(&format!("ws://{address}/ws"), token).await?;
        anyhow::Ok((address, check(&client).await?))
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

fn holder_error(error: anyhow::Error) -> ApiError {
    error.downcast::<ApiError>().unwrap_or_else(internal)
}

async fn scoped_get(req: &Req, controller: &mut holder::Controller, id: &str) -> ApiResult<Agent> {
    let agent = controller.get(id).await.map_err(holder_error)?;
    req.ctx
        .check_workspace(&req.caller, &agent.workspace_id)
        .await?;
    Ok(agent)
}

async fn serve_front(home: &Path, address: SocketAddr) -> anyhow::Result<()> {
    let ctx = front_context(home)?;
    let controller = Arc::new(Mutex::new(holder::Controller::connect(home).await?));
    let mut registry = ctx.new_registry();
    let get = controller.clone();
    registry.method(
        "agent.get",
        MethodOpts::agent("Read an agent from the holder")
            .permission(paseo_core::Permission::WorkspaceRead),
        move |req, params: GetAgent| {
            let get = get.clone();
            async move {
                let mut connection = get.lock().await;
                scoped_get(&req, &mut connection, &params.id).await
            }
        },
    );
    let permissions = controller.clone();
    registry.method(
        "agent.permissions",
        MethodOpts::agent("Read an agent's pending permissions from the holder")
            .permission(paseo_core::Permission::WorkspaceRead),
        move |req, params: GetAgent| {
            let permissions = permissions.clone();
            async move {
                let mut connection = permissions.lock().await;
                scoped_get(&req, &mut connection, &params.id).await?;
                connection
                    .permissions(&params.id)
                    .await
                    .map_err(holder_error)
            }
        },
    );
    let queue = controller.clone();
    registry.method(
        "agent.queue",
        MethodOpts::agent("Read an agent's prompt queue from the holder")
            .permission(paseo_core::Permission::WorkspaceRead),
        move |req, params: GetAgent| {
            let queue = queue.clone();
            async move {
                let mut connection = queue.lock().await;
                scoped_get(&req, &mut connection, &params.id).await?;
                connection.queue(&params.id).await.map_err(holder_error)
            }
        },
    );
    registry.method(
        "agent.permission.respond",
        MethodOpts::client("Answer a permission request with one of its options"),
        move |req, params: RespondParams| {
            let controller = controller.clone();
            async move {
                controller
                    .lock()
                    .await
                    .respond(params, req.caller.name())
                    .await
                    .map_err(holder_error)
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
    if let Some(store) = std::env::var_os(FIXTURE_STORE) {
        return serve_store(&home, Path::new(&store)).await;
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
                json!({"workspace_id": WS, "provider": "fake", "prompt": INITIAL_PROMPT}),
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
        let prompts: Vec<String> = serde_json::from_str(&std::env::var(FIXTURE_QUEUE)?)?;
        for (index, text) in prompts.into_iter().enumerate() {
            let queued: PromptResult = serde_json::from_value(
                ctx.call_local(
                    phone(),
                    "agent.prompt",
                    json!({"id": id, "text": text}),
                    None,
                    None,
                )
                .await?,
            )?;
            assert!(queued.queued);
            assert_eq!(queued.position, index + 1);
        }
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

/// The durable holder, as `paseo daemon holder-run` runs: take the owner
/// lock, boot on the store file (restart recovery runs), then serve the
/// endpoint until stdin closes or the test kills the process.
async fn serve_store(home: &Path, store: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(home.join("agent-runtime"))?;
    let owner = holder::OwnerLock::claim(home)?;
    let ctx = boot(home, Db::open(store)?).await?;
    let served = async {
        let agents = ctx.services.get::<Agents>().context("agent runtime")?;
        let listener = holder::Listener::bind_for_store(agents, store, &owner)?;
        println!(
            "{READY_RECORD}{}",
            serde_json::to_string(&std::process::id())?
        );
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

struct DurableHolder {
    child: tokio::process::Child,
    _stop: tokio::process::ChildStdin,
}

impl DurableHolder {
    async fn start(home: &Path) -> anyhow::Result<(Self, holder::Controller)> {
        let mut child = fixture(home)?
            .env(FIXTURE_STORE, home.join("paseo.db"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stop = child.stdin.take().context("holder stdin")?;
        let mut stdout = child.stdout.take().context("holder stdout")?;
        let _pid: u32 =
            tokio::time::timeout(TIMEOUT, read_report(&mut stdout, READY_RECORD)).await??;
        // Keep draining its output so the holder never blocks on a full pipe.
        tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = stdout.read_to_end(&mut sink).await;
        });
        let controller = holder::Controller::connect_to_store(home, &home.join("paseo.db")).await?;
        Ok((Self { child, _stop: stop }, controller))
    }

    /// SIGKILL: no shutdown, no cleanup. The endpoint stays behind for the
    /// next holder, which clears it once it holds the owner lock.
    async fn kill(mut self, home: &Path) -> anyhow::Result<()> {
        self.child.start_kill()?;
        self.child.wait().await?;
        ensure!(
            home.join(holder::DIRECTORY).join("endpoint.json").exists(),
            "the killed holder left its endpoint"
        );
        Ok(())
    }

    async fn stop(mut self) -> anyhow::Result<()> {
        drop(self._stop);
        let status = tokio::time::timeout(TIMEOUT, self.child.wait()).await??;
        ensure!(status.success(), "holder failed: {status}");
        Ok(())
    }
}

fn prompts_sent(home: &Path) -> Vec<String> {
    prompt_texts(&read_log(home))
        .into_iter()
        .map(str::to_owned)
        .collect()
}

async fn until_sent(home: &Path, n: usize) -> anyhow::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        while prompts_sent(home).len() < n {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for the provider to get the prompts")
}

/// Wait until the agent is idle with nothing queued.
async fn until_idle(
    controller: &mut holder::Controller,
    home: &Path,
    id: &str,
) -> anyhow::Result<Agent> {
    let mut last = None;
    let waited = tokio::time::timeout(TIMEOUT, async {
        loop {
            let agent = controller.get(id).await?;
            let queue = controller.queue(id).await?;
            if agent.status == AgentStatus::Idle && queue.is_empty() {
                return anyhow::Ok(agent);
            }
            last = Some((agent.status, queue.len()));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    waited.with_context(|| {
        format!(
            "waiting for the agent to go idle: last {last:?}, sent {:?}, timeline {:?}",
            prompts_sent(home),
            stored_timeline(home, id).ok()
        )
    })?
}

/// `(kind, text or reason)` of the agent's timeline, read from the store.
fn stored_timeline(home: &Path, id: &str) -> anyhow::Result<Vec<(String, String)>> {
    let db = rusqlite::Connection::open(home.join("paseo.db"))?;
    let mut rows = db.prepare(
        "SELECT kind, coalesce(json_extract(data, '$.text'), json_extract(data, '$.reason'), '')
         FROM timeline_items WHERE agent_id=?1 AND retired_by IS NULL ORDER BY idx",
    )?;
    let items = rows
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(items)
}

const QUEUED_BEHIND: [&str; 2] = ["first queued prompt", "second queued prompt"];

/// Create the agent, send `first` with op `op-first` and queue
/// [`QUEUED_BEHIND`] behind it (the first one with an op). Returns the
/// agent id and the receipts.
async fn admit_and_queue(
    controller: &mut holder::Controller,
    first: &str,
) -> anyhow::Result<(String, Value, Value)> {
    let agent = controller
        .create(json!({"workspace_id": WS, "provider": "fake"}), &phone())
        .await?;
    let sent = controller
        .prompt(
            &agent.id,
            first.into(),
            vec![],
            Some("op-first".into()),
            &phone(),
        )
        .await?;
    ensure!(!sent.queued, "the first prompt starts a turn");
    let queued = controller
        .prompt(
            &agent.id,
            QUEUED_BEHIND[0].into(),
            vec![],
            Some("op-queued".into()),
            &phone(),
        )
        .await?;
    ensure!(
        queued.queued && queued.position == 1,
        "queued behind the turn"
    );
    let last = controller
        .prompt(&agent.id, QUEUED_BEHIND[1].into(), vec![], None, &phone())
        .await?;
    ensure!(last.queued && last.position == 2, "queued second");
    let order: Vec<String> = controller
        .queue(&agent.id)
        .await?
        .into_iter()
        .map(|q| q.text)
        .collect();
    assert_eq!(order, QUEUED_BEHIND);
    Ok((
        agent.id,
        serde_json::to_value(sent)?,
        serde_json::to_value(queued)?,
    ))
}

/// After the restart: both op retries get their receipts and send nothing,
/// and the agent works through the prompts in order.
async fn retry_and_drain(
    controller: &mut holder::Controller,
    home: &Path,
    id: &str,
    first: &str,
    receipts: (&Value, &Value),
) -> anyhow::Result<()> {
    let retry = controller
        .prompt(id, first.into(), vec![], Some("op-first".into()), &phone())
        .await?;
    assert_eq!(&serde_json::to_value(retry)?, receipts.0);
    let retry = controller
        .prompt(
            id,
            QUEUED_BEHIND[0].into(),
            vec![],
            Some("op-queued".into()),
            &phone(),
        )
        .await?;
    assert_eq!(&serde_json::to_value(retry)?, receipts.1);
    let reused = controller
        .prompt(
            id,
            "another prompt".into(),
            vec![],
            Some("op-first".into()),
            &phone(),
        )
        .await;
    let reused = reused.expect_err("an op is not reused for another prompt");
    assert_eq!(
        reused.downcast_ref::<ApiError>().map(|e| e.code.as_str()),
        Some("conflict"),
        "{reused:#}"
    );
    until_idle(controller, home, id).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let expected = [first, QUEUED_BEHIND[0], QUEUED_BEHIND[1]];
    assert_eq!(
        prompts_sent(home),
        expected,
        "each prompt sent once, in order"
    );
    let timeline = stored_timeline(home, id)?;
    let shown: Vec<&str> = timeline
        .iter()
        .filter(|(kind, _)| kind == "user_message")
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(shown, expected, "{timeline:#?}");
    Ok(())
}

/// SIGKILL after the first prompt's receipt is saved and before the
/// provider has it (the adapter is still starting). The restarted holder
/// sends it, once, ahead of the prompts queued behind it.
#[tokio::test]
async fn holder_killed_before_dispatch_sends_the_admitted_prompt_once() -> anyhow::Result<()> {
    const FIRST: &str = "admitted before the kill";
    let home = tempfile::tempdir()?;
    let home = home.path();
    write_config_with(home, ", FAKE_ACP_INIT_DELAY_MS = \"5000\"")?;
    write_marker(home)?;
    let (holder, mut controller) = DurableHolder::start(home).await?;
    let (id, sent, queued) = admit_and_queue(&mut controller, FIRST).await?;
    tokio::time::timeout(TIMEOUT, async {
        while !read_log(home).iter().any(|m| m["method"] == "initialize") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(
        prompts_sent(home).is_empty(),
        "the adapter is still starting"
    );
    holder.kill(home).await?;
    drop(controller);

    write_config(home)?;
    let (holder, mut controller) = DurableHolder::start(home).await?;
    retry_and_drain(&mut controller, home, &id, FIRST, (&sent, &queued)).await?;
    let timeline = stored_timeline(home, &id)?;
    assert!(
        !timeline.iter().any(|(_, text)| text == "interrupted"),
        "the turn never reached the provider: {timeline:#?}"
    );
    check_marker(home)?;
    holder.stop().await
}

/// SIGKILL after the provider has the first prompt and before its turn
/// ends. The restarted holder reports that turn as interrupted, never
/// sends it again, and runs the queued prompts in order.
#[tokio::test]
async fn holder_killed_mid_turn_never_sends_the_prompt_again() -> anyhow::Result<()> {
    // The fake provider holds a "hang" turn open until it is cancelled.
    const FIRST: &str = "hang until the kill";
    let home = tempfile::tempdir()?;
    let home = home.path();
    write_config(home)?;
    write_marker(home)?;
    let (holder, mut controller) = DurableHolder::start(home).await?;
    let (id, sent, queued) = admit_and_queue(&mut controller, FIRST).await?;
    until_sent(home, 1).await?;
    assert_eq!(prompts_sent(home), [FIRST]);
    holder.kill(home).await?;
    drop(controller);

    let (holder, mut controller) = DurableHolder::start(home).await?;
    retry_and_drain(&mut controller, home, &id, FIRST, (&sent, &queued)).await?;
    let ends: Vec<String> = stored_timeline(home, &id)?
        .into_iter()
        .filter(|(kind, _)| kind == "turn_end")
        .map(|(_, reason)| reason)
        .collect();
    assert_eq!(ends.first().map(String::as_str), Some("interrupted"));
    assert_eq!(ends.iter().filter(|r| *r == "interrupted").count(), 1);
    check_marker(home)?;
    holder.stop().await
}

/// The daemon's ownership marker (`agent-store.owner`): endpoint recovery
/// never touches it.
const MARKER: &str = "agent-store.owner";
const MARKER_TEXT: &str = "marker written by the cutover";

fn write_marker(home: &Path) -> anyhow::Result<()> {
    Ok(std::fs::write(home.join(MARKER), MARKER_TEXT)?)
}

fn check_marker(home: &Path) -> anyhow::Result<()> {
    assert_eq!(std::fs::read_to_string(home.join(MARKER))?, MARKER_TEXT);
    Ok(())
}

/// While a holder serves, a second one on the same home fails to take the
/// owner lock and leaves the first one's endpoint and lock as they are.
#[tokio::test]
async fn live_holder_refuses_a_second_owner() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    write_config(home)?;
    write_marker(home)?;
    let (holder, mut controller) = DurableHolder::start(home).await?;
    let agent = controller
        .create(json!({"workspace_id": WS, "provider": "fake"}), &phone())
        .await?;
    let record = home.join(holder::DIRECTORY).join("endpoint.json");
    let endpoint = std::fs::read(&record)?;
    let lock = std::fs::read_to_string(home.join(holder::OWNER_LOCK))?;

    let second = tokio::time::timeout(
        TIMEOUT,
        fixture(home)?
            .env(FIXTURE_STORE, home.join("paseo.db"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await??;
    ensure!(!second.status.success(), "a second holder started");
    let stdout = String::from_utf8_lossy(&second.stdout);
    let stderr = String::from_utf8_lossy(&second.stderr);
    ensure!(!stdout.contains(READY_RECORD), "a second holder served");
    ensure!(
        format!("{stdout}{stderr}").contains("another agent holder owns"),
        "{stdout}{stderr}"
    );
    assert_eq!(
        std::fs::read(&record)?,
        endpoint,
        "the endpoint was touched"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(holder::OWNER_LOCK))?,
        lock,
        "the owner lock was rewritten"
    );
    check_marker(home)?;
    // The first holder still answers on the same endpoint.
    assert_eq!(controller.get(&agent.id).await?.id, agent.id);
    let mut again = holder::Controller::connect_to_store(home, &home.join("paseo.db")).await?;
    assert_eq!(again.get(&agent.id).await?.id, agent.id);
    drop(again);
    drop(controller);
    holder.stop().await
}

/// An endpoint directory holding anything but the record and the socket is
/// not cleared, even with the owner lock: the start stays fenced.
#[tokio::test]
async fn stale_endpoint_with_unknown_files_stays_fenced() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    write_config(home)?;
    let stale = home.join(holder::DIRECTORY);
    std::fs::create_dir_all(&stale)?;
    std::fs::write(stale.join("endpoint.json"), "{}")?;
    std::fs::write(stale.join("notes"), "keep me")?;
    let refused = tokio::time::timeout(
        TIMEOUT,
        fixture(home)?
            .env(FIXTURE_STORE, home.join("paseo.db"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await??;
    ensure!(
        !refused.status.success(),
        "a holder started on a fenced home"
    );
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    ensure!(output.contains("which no agent holder writes"), "{output}");
    assert_eq!(std::fs::read_to_string(stale.join("notes"))?, "keep me");
    assert_eq!(std::fs::read_to_string(stale.join("endpoint.json"))?, "{}");
    Ok(())
}
