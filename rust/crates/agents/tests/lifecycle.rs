//! Agent lifecycle against a scripted ACP agent (`tests/fixtures/fake_acp.rs`),
//! through the registry on a real `Ctx`.
//!
//! Tests live in `lifecycle/<topic>.rs`, so an edit rebuilds one topic. Helpers that several
//! topics use live here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, SubEvent};
use paseo_protocol::types::{
    Agent, AgentStatus, AttentionKind, TimelineItem, TimelineKind, Workspace, WorkspaceKind,
};
use serde_json::{Value, json};

#[path = "lifecycle/antigravity.rs"]
mod antigravity;
#[path = "lifecycle/archive.rs"]
mod archive;
#[path = "lifecycle/background.rs"]
mod background;
#[path = "lifecycle/catalog.rs"]
mod catalog;
#[path = "lifecycle/config.rs"]
mod config;
#[cfg(unix)]
#[path = "lifecycle/holder_process.rs"]
mod holder_process;
#[path = "lifecycle/instructions.rs"]
mod instructions;
#[path = "lifecycle/messages.rs"]
mod messages;
#[path = "lifecycle/policy.rs"]
mod policy;
#[path = "lifecycle/prompt_steering.rs"]
mod prompt_steering;
#[path = "lifecycle/prompts.rs"]
mod prompts;
#[path = "lifecycle/questions.rs"]
mod questions;
#[path = "lifecycle/queue.rs"]
mod queue;
#[path = "lifecycle/reactions.rs"]
mod reactions;
#[path = "lifecycle/real.rs"]
mod real;
#[path = "lifecycle/restart.rs"]
mod restart;
#[path = "lifecycle/sessions.rs"]
mod sessions;
#[path = "lifecycle/subscriptions.rs"]
mod subscriptions;
#[path = "lifecycle/timeline.rs"]
mod timeline;
#[path = "lifecycle/tree.rs"]
mod tree;
#[path = "lifecycle/turns.rs"]
mod turns;

const WS: &str = "wks_1";

struct FakeWorkspaces(PathBuf);

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        // `wks_3` is in another project. `wks_4` lives in `<home>/repo4` and
        // reads as archived while `<home>/repo4.archived` exists.
        let project_id = match id {
            WS | "wks_2" | "wks_4" => "prj_1",
            "wks_3" => "prj_2",
            _ => return Err(ApiError::not_found(format!("no workspace {id}"))),
        };
        let (path, archived) = match (id, self.0.parent()) {
            ("wks_4", Some(home)) => (home.join("repo4"), home.join("repo4.archived").exists()),
            _ => (self.0.clone(), false),
        };
        Ok(Workspace {
            id: id.into(),
            project_id: project_id.into(),
            kind: WorkspaceKind::Main,
            path: path.to_string_lossy().into_owned(),
            title: "repo".into(),
            jj: None,
            bookmark: None,
            populate: None,
            caches: Vec::new(),
            archived,
            local_checkout: None,
            created_by_daemon: false,
            created_at: 0,
            auto_archive_on_merge: false,
            favorite: false,
            last_opened_at: None,
            archived_at: None,
            background: false,
            hidden: false,
            origin: None,
        })
    }
    async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported("not in tests"))
    }
}

struct Env {
    dir: tempfile::TempDir,
    ctx: Ctx,
}

fn phone() -> Caller {
    Caller::client("phone")
}

/// Nothing listens on port 1.
const UNUSED_ADDRESS: &str = "127.0.0.1:1";

fn write_config(home: &Path) -> anyhow::Result<()> {
    write_config_with(home, "")
}

/// `extra_env`: more `KEY = "value"` pairs for the fake agent's env. The
/// catalog probe is off: it would start the built-in adapters.
fn write_config_with(home: &Path, extra_env: &str) -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let log = home.join("acp.log");
    std::fs::create_dir_all(home.join("repo"))?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n\n[agents.providers.fake]\ncommand = {bin:?}\nname = \"Fake\"\nenv = {{ FAKE_ACP_LOG = {:?}{extra_env} }}\n",
            log.to_string_lossy()
        ),
    )?;
    Ok(())
}

/// A home whose `antigravity` provider runs the fake ACP agent, with `env` (TOML inline-table
/// entries) added.
fn antigravity_home(env: &str) -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("repo"))?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[agents]\nprobe = false\n[agents.providers.antigravity]\ncommand = {bin:?}\nargs = [\"acp\"]\nenv = {{ {env} }}\n"
        ),
    )?;
    Ok(dir)
}

/// Import an Antigravity session (agy has no transcripts to check), giving up after 10s.
async fn import_antigravity(ctx: &Ctx) -> anyhow::Result<Value> {
    let caller = phone();
    let import = call_as(
        ctx,
        &caller,
        "agent.import",
        json!({"provider": "antigravity", "session_id": "agy-saved", "workspace_id": WS}),
    );
    match tokio::time::timeout(Duration::from_secs(10), import).await {
        Ok(r) => Ok(r?),
        Err(_) => anyhow::bail!("import still waiting for the load replay after 10s"),
    }
}

async fn boot(home: &Path, db: Db) -> anyhow::Result<Ctx> {
    Ok(boot_watching(home, db).await?.0)
}

/// [`boot`], with a subscription to `ctx.events` taken before `start`, so
/// events from restart recovery are seen.
async fn boot_watching(
    home: &Path,
    db: Db,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    boot_with(home, db, vec![]).await
}

/// [`boot`] on a host where the user has turned on no provider: a plugin's provider is off.
async fn boot_defaults(home: &Path, db: Db) -> anyhow::Result<Ctx> {
    Ok(boot_inner(home, db, vec![], false).await?.0)
}

/// [`boot_watching`] with more provider plugins. Every plugin's provider is turned on, as the
/// user does before using one.
async fn boot_with(
    home: &Path,
    db: Db,
    plugins: Vec<Arc<dyn paseo_plugin::ProviderPlugin>>,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    boot_inner(home, db, plugins, true).await
}

async fn boot_inner(
    home: &Path,
    db: Db,
    plugins: Vec<Arc<dyn paseo_plugin::ProviderPlugin>>,
    enable_plugins: bool,
) -> anyhow::Result<(
    Ctx,
    tokio::sync::broadcast::Receiver<paseo_core::events::Event>,
)> {
    let mut config = Config::load(home)?;
    // Not the default address: a daemon running on this machine listens there, and the agents
    // these tests start would call it with their test tokens.
    config.server.listen = UNUSED_ADDRESS.into();
    let ctx = Ctx::with_db(config, db)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces(home.join("repo")));
    ctx.services.put(ws);
    // What `paseo_plugins::init` stores: the built-in Antigravity provider.
    let mut all = vec![paseo_plugins::builtin::antigravity::provider()];
    all.extend(plugins);
    let plugin_ids: serde_json::Map<String, Value> = all
        .iter()
        .map(|p| (p.id().to_string(), Value::Bool(true)))
        .collect();
    ctx.services
        .put(Arc::new(paseo_plugin::ProviderPlugins(all)));
    let mut reg = ctx.new_registry();
    // What the daemon registers beside the runtime: the host's profiles.
    paseo_agents::register_profiles(&ctx, &mut reg)?;
    paseo_agents::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    if enable_plugins {
        ctx.call_local(
            phone(),
            "provider.settings.set_enabled",
            json!({ "providers": plugin_ids }),
            None,
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    }
    // What the daemon starts: agent attention reaches its table through the
    // agent events.
    paseo_core::attention::start_projection(&ctx);
    let events = ctx.events.subscribe();
    paseo_agents::start(&ctx).await?;
    Ok((ctx, events))
}

async fn env() -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    write_config(dir.path())?;
    let ctx = boot(dir.path(), Db::open_in_memory()?).await?;
    Ok(Env { dir, ctx })
}

impl Env {
    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.ctx
            .call_local(phone(), method, params, None, None)
            .await
    }

    async fn create(&self, prompt: Option<&str>) -> anyhow::Result<Agent> {
        let mut p = json!({"workspace_id": WS, "provider": "fake"});
        if let Some(t) = prompt {
            p["prompt"] = json!(t);
        }
        Ok(serde_json::from_value(self.call("agent.create", p).await?)?)
    }

    /// The agent once it stops running. A turn still running at the end is an error: a test
    /// that read on would see half a reply.
    async fn wait(&self, id: &str) -> anyhow::Result<Agent> {
        let agent: Agent = serde_json::from_value(
            self.call("agent.wait", json!({"id": id, "timeout_ms": 60_000}))
                .await?,
        )?;
        anyhow::ensure!(
            !matches!(agent.status, AgentStatus::Running | AgentStatus::Starting),
            "agent {id} still {:?} after 60 s",
            agent.status
        );
        Ok(agent)
    }

    async fn items(&self, id: &str) -> anyhow::Result<Vec<TimelineItem>> {
        Ok(serde_json::from_value(
            self.call("agent.timeline.get", json!({"id": id})).await?,
        )?)
    }

    fn log(&self) -> Vec<Value> {
        read_log(self.dir.path())
    }
}

fn read_log(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("acp.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn of_kind(items: &[TimelineItem], kind: TimelineKind) -> Vec<&TimelineItem> {
    items.iter().filter(|i| i.kind == kind).collect()
}

async fn until<F: Fn() -> bool>(what: &str, f: F) -> anyhow::Result<()> {
    for _ in 0..200 {
        if f() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("timed out waiting for {what}")
}

/// Once the daemon applied every attention change recorded so far.
async fn attention(ctx: &Ctx) -> anyhow::Result<Vec<(AttentionKind, String)>> {
    paseo_core::attention::settled(ctx).await?;
    Ok(paseo_core::attention::list(ctx)
        .await?
        .into_iter()
        .map(|a| (a.kind, a.target))
        .collect())
}

/// Wait for a notice: it is written just after the agent's status changes.
async fn raised(ctx: &Ctx, kind: AttentionKind, agent: &str) -> anyhow::Result<()> {
    let want = (kind, agent.to_owned());
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        while !attention(ctx).await?.contains(&want) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    });
    found
        .await
        .map_err(|_| anyhow::anyhow!("no {want:?} notice"))?
}

fn queue_texts(q: &Value) -> Vec<String> {
    q.as_array()
        .into_iter()
        .flatten()
        .map(|p| p["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn last_texts(home: &Path, log: &str) -> Vec<String> {
    std::fs::read_to_string(home.join(log))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| {
            m["params"]["prompt"]
                .as_array()
                .and_then(|b| b.last())
                .and_then(|b| b["text"].as_str())
                .map(str::to_owned)
        })
        .collect()
}

//
// Ignored: they spend real quota. Each runs five short turns: a plain one, one
// that needs a permission, one cancelled mid-turn, one with an image, and one
// after a daemon restart (resumed with `session/load`).

/// A user message's `uploaded_images`: one uploaded file under the home's `uploads`
/// holding [`RED_PNG`], named as the TS daemon names an inline image.
fn assert_recorded_image(e: &Env, data: &Value) {
    use base64::Engine;
    assert_eq!(data["images"], 1);
    let images = &data["uploaded_images"];
    let images = images
        .as_array()
        .expect("images is a list of uploaded files");
    assert_eq!(images.len(), 1, "{images:?}");
    let image = &images[0];
    assert_eq!(image["fileName"], "image.png");
    assert_eq!(image["mimeType"], "image/png");
    let id = image["id"].as_str().unwrap_or_default();
    assert!(id.starts_with("upload_"), "{id}");
    let path = std::path::PathBuf::from(image["path"].as_str().unwrap_or_default());
    assert_eq!(
        path,
        e.ctx.config.home.join("uploads").join(id).join("image.png")
    );
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(RED_PNG)
        .expect("png");
    assert_eq!(image["size"], bytes.len());
    assert_eq!(std::fs::read(&path).expect("saved image"), bytes);
}

/// A 16x16 solid red PNG.
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=";

/// [`write_config`]'s `fake` provider, which describes no modes, next to Claude and Antigravity,
/// whose plugins do. All three run the fake adapter, with modes `default` and `plan`.
fn write_config_with_tiers(home: &Path) -> anyhow::Result<()> {
    write_config(home)?;
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let mut config = std::fs::read_to_string(home.join("config.toml"))?;
    for id in ["claude", "antigravity"] {
        config.push_str(&format!(
            "\n[agents.providers.{id}]\ncommand = {bin:?}\nargs = [\"acp\"]\n"
        ));
    }
    std::fs::write(home.join("config.toml"), config)?;
    Ok(())
}

async fn call_as(ctx: &Ctx, who: &Caller, method: &str, params: Value) -> ApiResult<Value> {
    ctx.call_local(who.clone(), method, params, None, None)
        .await
}

fn as_agent(ctx: &Ctx, a: &Agent) -> Caller {
    Caller::Agent {
        name: format!("agent:{}", a.id),
        agent_id: a.id.clone(),
        workspace_id: a.workspace_id.clone(),
        host: ctx.host_id.clone(),
        account_id: None,
        grants: None,
    }
}

fn config(mode: &str, model: &str, effort: &str) -> [Option<String>; 3] {
    [mode, model, effort].map(|v| Some(v.to_string()))
}

fn agent_caller(e: &Env, id: &str) -> Caller {
    Caller::Agent {
        name: "agent".into(),
        agent_id: id.into(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    }
}

#[cfg(unix)]
impl Env {
    /// The models a catalog read lists for provider `id`.
    async fn models(&self, id: &str, params: Value) -> anyhow::Result<Vec<String>> {
        let list = self.call("provider.list", params).await?;
        let provider = list
            .as_array()
            .and_then(|all| all.iter().find(|p| p["id"] == id))
            .ok_or_else(|| anyhow::anyhow!("no provider {id}"))?;
        Ok(provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect())
    }

    async fn until_models(&self, id: &str, want: [&str; 2]) -> anyhow::Result<()> {
        let mut seen = vec![];
        for _ in 0..200 {
            seen = self.models(id, json!({"probe": false})).await?;
            if seen == want {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::bail!("{id} lists {seen:?}, not {want:?}")
    }

    /// How often provider `id`'s CLI was asked for a session.
    fn sessions(&self, id: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join(format!("{id}.log")))
            .unwrap_or_default()
            .matches("\"session/new\"")
            .count()
    }
}

/// Running, not a zombie.
#[cfg(target_os = "linux")]
fn alive(pid: i64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').map(|(_, r)| r.trim_start().to_string()))
        .is_some_and(|r| !r.starts_with('Z'))
}

/// Start a "question" turn and return the agent and its open question item.
async fn ask(e: &Env, prompt: &str) -> anyhow::Result<(Agent, TimelineItem)> {
    let a = e.create(Some(prompt)).await?;
    assert_eq!(e.wait(&a.id).await?.status, AgentStatus::Blocked);
    let items = e.items(&a.id).await?;
    let perm = of_kind(&items, TimelineKind::Permission)[0].clone();
    Ok((a, perm))
}

#[cfg(unix)]
async fn assert_idle_holder_busy(e: &Env, a: &Agent) -> anyhow::Result<()> {
    use paseo_agents::{Agents, holder};
    let home = e.dir.path();
    // The holder records the canonical store; macOS temp dirs sit behind /var.
    let store = home.join("paseo.db").canonicalize()?;
    std::fs::create_dir_all(home.join("agent-runtime"))?;
    let owner = holder::OwnerLock::claim(home)?;
    let agents = e.ctx.services.get::<Agents>().expect("agent runtime");
    let listener = holder::Listener::bind_for_store(agents, &store, &owner)?;
    let serving =
        tokio::spawn(async move { listener.serve_until_stop().await?.finish(Ok(())).await });
    let mut controller = holder::Controller::connect_to_store(home, &store).await?;
    let busy = controller.busy_agents().await?;
    assert_eq!(busy.len(), 1);
    assert_eq!(busy[0].id, a.id);
    assert_eq!(busy[0].status, AgentStatus::Idle);
    let error = holder::stop_store(home, &store, 0)
        .await
        .expect_err("busy holder must keep serving");
    assert!(error.to_string().contains(&a.id), "{error:#}");
    assert!(!e.ctx.cancel.is_cancelled());
    serving.abort();
    Ok(())
}

/// The replies Paseo sent the fake: its requests' responses.
fn replies(log: &[Value]) -> Vec<&Value> {
    log.iter().filter(|m| m.get("method").is_none()).collect()
}

/// Side chats for the `fake` provider: each answers by echoing, and counts the forks it opened
/// and closed.
#[derive(Default)]
struct FakeSides {
    opened: std::sync::atomic::AtomicUsize,
    closed: Arc<std::sync::atomic::AtomicUsize>,
}

struct FakeSide {
    closed: Arc<std::sync::atomic::AtomicUsize>,
    done: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl paseo_plugin::SideConversations for FakeSides {
    async fn open(
        &self,
        _open: paseo_plugin::SideOpen,
    ) -> anyhow::Result<Arc<dyn paseo_plugin::SideConversation>> {
        self.opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Arc::new(FakeSide {
            closed: self.closed.clone(),
            done: Default::default(),
        }))
    }
}

#[async_trait]
impl paseo_plugin::SideConversation for FakeSide {
    async fn send(&self, text: &str, on_text: paseo_plugin::OnText) -> anyhow::Result<String> {
        let answer = format!("side: {text}");
        on_text(&answer);
        Ok(answer)
    }
    async fn close(&self) {
        if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.closed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// A plugin for the configured `fake` provider that adds [`FakeSides`].
struct SidePlugin(Arc<FakeSides>);

#[async_trait]
impl paseo_plugin::ProviderPlugin for SidePlugin {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake"
    }
    fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
        vec![]
    }
    fn side_conversations(&self) -> Option<Arc<dyn paseo_plugin::SideConversations>> {
        Some(self.0.clone())
    }
}

/// The `session/prompt` texts the adapter got, in order.
fn prompt_texts(log: &[Value]) -> Vec<Vec<String>> {
    log.iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| {
            m["params"]["prompt"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str().map(String::from))
                .collect()
        })
        .collect()
}
