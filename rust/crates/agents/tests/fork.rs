//! Fork, seed, handoff and rewind (V2-SPEC V1, V3) against the scripted ACP
//! agent (`tests/fixtures/fake_acp.rs`), through the registry on a real `Ctx`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use paseo_core::Permission;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx};
use paseo_protocol::types::{Agent, AgentStatus, TimelineItem, TimelineKind, Workspace};
use serde_json::{Value, json};

const WS: &str = "wks_1";

struct FakeWorkspaces(PathBuf);

#[async_trait]
impl WorkspaceService for FakeWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        if id != WS {
            return Err(ApiError::not_found(format!("no workspace {id}")));
        }
        serde_json::from_value(json!({
            "id": id, "project_id": "prj_1", "kind": "main",
            "path": self.0.to_string_lossy(), "title": "repo",
            "archived": false, "created_by_daemon": false, "created_at": 0,
        }))
        .map_err(|e| ApiError::internal(e.to_string()))
    }
    async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported("not in tests"))
    }
}

struct Env {
    dir: tempfile::TempDir,
    ctx: Ctx,
}

/// Not the default address: a daemon running on this machine listens there, and the agents these
/// tests start would call it with their test tokens.
fn test_config(home: &Path) -> anyhow::Result<Config> {
    let mut config = Config::load(home)?;
    config.server.listen = "127.0.0.1:1".into();
    Ok(config)
}

async fn env_with(agents_extra: &str) -> anyhow::Result<Env> {
    env_full(agents_extra, "").await
}

/// `provider_env` is appended inside the fake provider's `env` table (`, KEY = "v"`).
/// In `agents_extra`, `{bin}` is the quoted fake agent and `{home}` the home dir.
async fn env_full(agents_extra: &str, provider_env: &str) -> anyhow::Result<Env> {
    env_reg(agents_extra, provider_env, |_| {}).await
}

/// [`env_full`] plus test doubles registered next to the agents crate.
async fn env_reg(
    agents_extra: &str,
    provider_env: &str,
    extra: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<Env> {
    env_plugins(agents_extra, provider_env, vec![], extra).await
}

/// [`env_reg`] with provider plugins (their hooks apply to the `fake` provider).
async fn env_plugins(
    agents_extra: &str,
    provider_env: &str,
    plugins: Vec<Arc<dyn paseo_plugin::ProviderPlugin>>,
    extra: impl FnOnce(&mut paseo_core::Registry),
) -> anyhow::Result<Env> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    let agents_extra = agents_extra
        .replace("{bin}", &format!("{bin:?}"))
        .replace("{home}", &home.to_string_lossy());
    std::fs::create_dir_all(home.join("repo"))?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[agents]\nprobe = false\n{agents_extra}\n\n[agents.providers.fake]\ncommand = {bin:?}\nname = \"Fake\"\nenv = {{ FAKE_ACP_LOG = {:?}{provider_env} }}\n",
            home.join("acp.log").to_string_lossy()
        ),
    )?;
    let ctx = Ctx::with_db(test_config(home)?, Db::open_in_memory()?)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces(home.join("repo")));
    ctx.services.put(ws);
    // A plugin's provider starts off; these tests use them as the user would, turned on.
    let plugin_ids: serde_json::Map<String, Value> = plugins
        .iter()
        .map(|p| (p.id().to_string(), Value::Bool(true)))
        .collect();
    ctx.services
        .put(Arc::new(paseo_plugin::ProviderPlugins(plugins)));
    let mut reg = ctx.new_registry();
    paseo_agents::init(&ctx, &mut reg).await?;
    extra(&mut reg);
    ctx.install_registry(reg);
    ctx.call_local(
        Caller::Internal,
        "provider.settings.set_enabled",
        serde_json::json!({ "providers": plugin_ids }),
        None,
        None,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    paseo_agents::start(&ctx).await?;
    Ok(Env { dir, ctx })
}

impl Env {
    async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        let phone = Caller::client("phone");
        self.ctx.call_local(phone, method, params, None, None).await
    }

    async fn agent(&self, method: &str, params: Value) -> anyhow::Result<Agent> {
        Ok(serde_json::from_value(self.call(method, params).await?)?)
    }

    async fn create(&self, prompt: &str) -> anyhow::Result<Agent> {
        self.agent(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": prompt}),
        )
        .await
    }

    async fn prompt(&self, id: &str, text: &str) -> anyhow::Result<Agent> {
        self.call("agent.prompt", json!({"id": id, "text": text}))
            .await?;
        self.wait(id).await
    }

    async fn wait(&self, id: &str) -> anyhow::Result<Agent> {
        let agent = self
            .agent("agent.wait", json!({"id": id, "timeout_ms": 60_000}))
            .await?;
        anyhow::ensure!(
            !matches!(agent.status, AgentStatus::Running | AgentStatus::Starting),
            "agent {id} still {:?} after 60 s",
            agent.status
        );
        Ok(agent)
    }

    /// Waits until the timeline of `id` holds `n` finished turns: the condition, not a fixed delay.
    async fn until_turn_ends(&self, id: &str, n: usize) -> anyhow::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let items = self
                    .call("agent.timeline.get", json!({"id": id, "limit": 1000}))
                    .await?;
                if items.to_string().matches("\"turn_end\"").count() >= n {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("timeline of {id} never reached {n} turn ends"))?
    }

    async fn items(&self, id: &str) -> anyhow::Result<Vec<TimelineItem>> {
        Ok(serde_json::from_value(
            self.call("agent.timeline.get", json!({"id": id, "limit": 1000}))
                .await?,
        )?)
    }

    /// The `prompt` arrays of every `session/prompt` the adapters received.
    fn prompts(&self) -> Vec<Vec<Value>> {
        read_log(self.dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/prompt")
            .map(|m| {
                m["params"]["prompt"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The prompt whose user text is `text`.
    fn prompt_with(&self, text: &str) -> anyhow::Result<Vec<Value>> {
        self.prompts()
            .into_iter()
            .find(|blocks| blocks.last().is_some_and(|b| b["text"] == text))
            .ok_or_else(|| anyhow::anyhow!("no session/prompt with {text:?}"))
    }
}

fn read_log(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("acp.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn rev_of_turn_end(items: &[TimelineItem], nth: usize) -> u64 {
    items
        .iter()
        .filter(|i| i.kind == TimelineKind::TurnEnd)
        .nth(nth)
        .and_then(|i| i.rev)
        .unwrap_or_default()
}

#[tokio::test]
async fn fork_and_rewind_carry_the_transcript_up_to_a_rev() -> anyhow::Result<()> {
    let e = env_with("").await?;
    let host = e.ctx.host_id.clone();
    let a = e.create("first ask").await?;
    e.wait(&a.id).await?;
    e.prompt(&a.id, "second ask").await?;
    let items = e.items(&a.id).await?;
    let r1 = rev_of_turn_end(&items, 0);
    assert!(r1 > 0, "{items:#?}");

    // Markdown rendering of the source's timeline.
    let md = e
        .call(
            "agent.timeline.get",
            json!({"id": a.id, "format": "markdown", "limit": 1000}),
        )
        .await?;
    let md = md["markdown"].as_str().unwrap_or_default();
    assert!(md.contains("### User\n\nfirst ask"), "{md}");
    assert!(md.contains("- Tool: Read README.md (completed)"), "{md}");
    assert!(md.contains("### Assistant\n\nEcho: second ask"), "{md}");
    assert!(!md.contains("thinking"), "thoughts are left out: {md}");

    // Fork at the end of the first turn.
    let b = e
        .agent(
            "agent.fork",
            json!({"id": a.id, "at_rev": r1, "prompt": "carry on"}),
        )
        .await?;
    assert_eq!(b.workspace_id, WS);
    assert_eq!(b.provider, "fake");
    assert_eq!(b.title, format!("{} (fork)", a.title));
    let b = e.wait(&b.id).await?;
    assert!(b.capabilities.iter().any(|c| c == "rewind"), "{b:?}");
    let b_items = e.items(&b.id).await?;
    assert_eq!(b_items[0].kind, TimelineKind::SeededFrom);
    assert_eq!(
        b_items[0].data,
        json!({"agent": format!("{host}/{}", a.id), "rev": r1, "mode": "full"})
    );
    assert_eq!(b_items[1].kind, TimelineKind::UserMessage);
    assert_eq!(b_items[1].data["text"], "carry on");

    // The first prompt: the transcript as an embedded resource, then the text.
    let blocks = e.prompt_with("carry on")?;
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(blocks[0]["type"], "resource");
    let res = &blocks[0]["resource"];
    assert_eq!(res["mimeType"], "text/markdown");
    assert_eq!(
        res["uri"],
        format!("paseo://agent/{host}/{}/transcript?rev={r1}", a.id)
    );
    let transcript = res["text"].as_str().unwrap_or_default();
    assert!(transcript.contains("first ask"), "{transcript}");
    assert!(transcript.contains("Echo: first ask"), "{transcript}");
    assert!(!transcript.contains("second ask"), "{transcript}");
    // Sent once: the next prompt is plain.
    e.prompt(&b.id, "and again").await?;
    assert_eq!(e.prompt_with("and again")?.len(), 1);
    // The source is untouched.
    let a_now = e.agent("agent.get", json!({"id": a.id})).await?;
    assert!(!a_now.archived);

    // Rewind the source to the first turn, in place: same agent, the second
    // turn's rows leave the timeline, and the child it spawned leaves with them.
    let child = e
        .agent(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "child task",
                   "parent": format!("{host}/{}", a.id)}),
        )
        .await?;
    e.wait(&child.id).await?;
    let before_ids: Vec<String> = e.items(&a.id).await?.into_iter().map(|i| i.id).collect();
    let mut changes = e.ctx.changes.listen();
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert_eq!(res["agent"]["id"], a.id.as_str(), "{res}");
    assert_eq!(res["agent"]["archived"], false, "{res}");
    assert_eq!(res["retired_agents"], json!([child.id]), "{res}");
    assert!(
        res["retired_items"].as_u64().unwrap_or_default() >= 2,
        "{res}"
    );
    assert!(res.get("files_before_op").is_none(), "{res}");

    let a_items = e.items(&a.id).await?;
    // Each retired row is announced on the agent's timeline topic, so subscribers drop it.
    let mut removed = vec![];
    while let Ok(c) = changes.try_recv() {
        if c.topic == "agent.timeline" && c.key == a.id && c.delta["op"] == "remove" {
            removed.push(c.delta["id"].as_str().unwrap_or_default().to_string());
        }
    }
    let kept_count = a_items.len() - 1;
    assert_eq!(removed, before_ids[kept_count..], "retired rows announced");
    let marker = a_items
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("{a_items:#?}"));
    assert_eq!(marker.kind, TimelineKind::System);
    assert_eq!(marker.data["rewind"]["to_rev"], r1);
    // The rows left are a prefix of the ones before, and the marker is new.
    let kept: Vec<String> = a_items[..a_items.len() - 1]
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(
        kept[..],
        before_ids[..kept.len()],
        "{kept:?} vs {before_ids:?}"
    );
    assert!(!before_ids.contains(&marker.id), "{marker:?}");
    assert!(
        a_items
            .iter()
            .all(|i| !i.data.to_string().contains("second ask")),
        "{a_items:#?}"
    );
    let child_now = e.agent("agent.get", json!({"id": child.id})).await?;
    assert!(child_now.archived, "{child_now:?}");
    let live = e.call("agent.list", json!({"archived": false})).await?;
    assert!(
        live.as_array()
            .is_some_and(|l| l.iter().all(|x| x["id"] != child.id.as_str())),
        "{live}"
    );

    // The next prompt starts a new session on the transcript that is left;
    // the rewound text is the user's to send again.
    e.prompt(&a.id, "after rewind").await?;
    let blocks = e.prompt_with("after rewind")?;
    assert_eq!(blocks[0]["type"], "resource");
    let transcript = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(transcript.contains("first ask"), "{transcript}");
    assert!(
        transcript.contains("rewound to its timeline rev"),
        "{transcript}"
    );
    assert!(!transcript.contains("second ask"), "{transcript}");
    assert!(!transcript.contains("child task"), "{transcript}");

    // A rev before every item is refused, and the agent stays as it was.
    let before = e.call("agent.list", json!({})).await?;
    let r = e.call("agent.rewind", json!({"id": a.id, "rev": 0})).await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    assert_eq!(e.call("agent.list", json!({})).await?, before);
    Ok(())
}

#[tokio::test]
async fn fork_keeps_the_source_session_options() -> anyhow::Result<()> {
    let e = env_full("", ", FAKE_ACP_CONFIG_MODELS = \"1\"").await?;
    let a = e
        .agent(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "hi",
                   "options": {"thought_level": "high"}}),
        )
        .await?;
    e.wait(&a.id).await?;
    let effort = |list: Value| {
        list["options"]
            .as_array()
            .and_then(|l| l.iter().find(|o| o["id"] == "effort"))
            .map(|o| o["current"].clone())
            .unwrap_or_default()
    };
    let b = e
        .agent("agent.fork", json!({"id": a.id, "prompt": "go on"}))
        .await?;
    e.wait(&b.id).await?;
    let opts = e.call("agent.options.list", json!({"id": b.id})).await?;
    assert_eq!(effort(opts), "high");
    Ok(())
}

#[tokio::test]
async fn handoff_archives_the_source_with_a_notice() -> anyhow::Result<()> {
    let e = env_with("").await?;
    let host = e.ctx.host_id.clone();
    let a = e.create("do the thing").await?;
    e.wait(&a.id).await?;
    let b = e
        .agent(
            "agent.handoff",
            json!({"id": a.id, "to": {}, "prompt": "pick it up"}),
        )
        .await?;
    assert_ne!(b.id, a.id);
    assert_eq!(b.title, a.title);
    let a_now = e.agent("agent.get", json!({"id": a.id})).await?;
    assert!(a_now.archived);
    let a_items = e.items(&a.id).await?;
    let notice = a_items
        .iter()
        .rfind(|i| i.kind == TimelineKind::System)
        .map(|i| i.data.clone())
        .unwrap_or_default();
    assert_eq!(notice["handoff_to"], format!("{host}/{}", b.id));
    assert!(notice["text"].as_str().is_some_and(|t| t.contains(&b.id)));
    e.wait(&b.id).await?;
    let blocks = e.prompt_with("pick it up")?;
    let transcript = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(transcript.contains("do the thing"));
    // Handing off to another host needs a workspace there.
    let c = e.create("x").await?;
    e.wait(&c.id).await?;
    let r = e
        .call(
            "agent.handoff",
            json!({"id": c.id, "to": {"host": "hst_0000000000000000"}}),
        )
        .await;
    assert_eq!(r.err().map(|e| e.code), Some("bad_request".into()));
    Ok(())
}

#[tokio::test]
async fn seed_over_the_limit_keeps_the_newest_items() -> anyhow::Result<()> {
    // The smallest limit the daemon takes.
    let e = env_with("seed_max_chars = 4000").await?;
    let a = e.create("long").await?;
    e.wait(&a.id).await?;
    e.prompt(&a.id, "newest ask").await?;
    // The seed reads the timeline, which is only settled once both turns have ended.
    e.until_turn_ends(&a.id, 2).await?;
    let b = e
        .agent(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "go",
                   "seed": {"agent": a.id}}),
        )
        .await?;
    e.wait(&b.id).await?;
    let blocks = e.prompt_with("go")?;
    let transcript = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(transcript.len() <= 4000, "{}", transcript.len());
    assert!(transcript.contains("Echo: newest ask"));
    // The 300 KB answer and the prompt before it are gone, and counted (no LLM here).
    assert!(!transcript.contains("xxxxxxxxxx"));
    assert!(
        transcript.contains("earlier timeline item(s) were left out"),
        "{transcript}"
    );

    // An unknown source makes no agent.
    let before = e.call("agent.list", json!({})).await?;
    let r = e
        .call(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "seed": {"agent": "agt_nope"}}),
        )
        .await;
    assert!(r.is_err());
    assert_eq!(e.call("agent.list", json!({})).await?, before);
    Ok(())
}

/// Without `[llm]` or a Groq key, a summary seed runs on the source agent's
/// provider in a hidden, tool-less session that never becomes an agent (V3 W7).
#[tokio::test]
async fn summary_seed_runs_on_the_agents_own_provider() -> anyhow::Result<()> {
    let e = env_with("").await?;
    let a = e.create("hello").await?;
    e.wait(&a.id).await?;
    let b = e
        .agent(
            "agent.create",
            json!({"workspace_id": WS, "provider": "fake", "prompt": "go",
                   "seed": {"agent": a.id, "mode": "summary"}}),
        )
        .await?;
    e.wait(&b.id).await?;
    let blocks = e.prompt_with("go")?;
    let transcript = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(
        transcript.contains("## Summary\n\nFake summary"),
        "{transcript}"
    );

    // Only the two agents exist; the summarizer left no row behind.
    let list = e.call("agent.list", json!({})).await?;
    let ids: Vec<&str> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert_eq!(ids.len(), 2, "{list}");
    assert!(ids.contains(&a.id.as_str()) && ids.contains(&b.id.as_str()));

    // The summarizer's session: an empty temp dir, no MCP servers, no
    // client capabilities, and the transcript as quoted input.
    let log = read_log(e.dir.path());
    let new = log
        .iter()
        .find(|m| {
            m["method"] == "session/new"
                && m["params"]["cwd"]
                    .as_str()
                    .is_some_and(|c| c.contains("paseo-llm-"))
        })
        .ok_or_else(|| anyhow::anyhow!("no summarizer session"))?;
    assert_eq!(new["params"]["mcpServers"], json!([]));
    let cwd = new["params"]["cwd"].as_str().unwrap_or_default();
    assert!(!Path::new(cwd).exists(), "temp dir removed");
    let init = log
        .iter()
        .filter(|m| m["method"] == "initialize")
        .find(|m| {
            m["params"]["clientCapabilities"]
                .get("elicitation")
                .is_none()
        })
        .ok_or_else(|| anyhow::anyhow!("no summarizer initialize"))?;
    assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
    let asked = e
        .prompts()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str().map(str::to_string))
        .find(|t| t.contains("Reply with only a JSON object"))
        .ok_or_else(|| anyhow::anyhow!("no summarizer prompt"))?;
    assert!(asked.contains("Echo: hello"), "{asked}");
    Ok(())
}

/// A second fake provider, logging to `acp2.log`.
const FAKE2: &str = "\n[agents.providers.fake2]\ncommand = {bin}\nname = \"Fake 2\"\nenv = { FAKE_ACP_LOG = \"{home}/acp2.log\" }\n";

fn prompt_in(home: &Path, log: &str, text: &str) -> anyhow::Result<Vec<Value>> {
    std::fs::read_to_string(home.join(log))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| {
            m["params"]["prompt"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .find(|blocks| blocks.last().is_some_and(|b| b["text"] == text))
        .ok_or_else(|| anyhow::anyhow!("no session/prompt with {text:?} in {log}"))
}

fn switch_markers(items: &[TimelineItem]) -> Vec<Value> {
    items
        .iter()
        .filter(|i| i.kind == TimelineKind::System)
        .filter_map(|i| i.data.get("provider_switch").cloned())
        .collect()
}

#[tokio::test]
async fn provider_switch_carries_the_conversation_to_the_new_provider() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let home = e.dir.path().to_path_buf();
    let a = e.create("first ask").await?;
    let a = e.wait(&a.id).await?;
    let sid1 = a.session_id.clone().expect("a session");

    let r = e
        .call(
            "agent.provider.switch",
            json!({"id": a.id, "provider": "fake2", "prompt": "after switch"}),
        )
        .await?;
    assert_eq!(r["agent"]["provider"], "fake2", "{r}");
    assert_eq!(r["prompt"]["queued"], false, "{r}");
    let b = e.wait(&a.id).await?;
    assert_eq!(b.provider, "fake2");
    let sid2 = b.session_id.clone().expect("a new session");
    assert_ne!(sid2, sid1);

    // The new provider got the conversation so far ahead of the prompt.
    let blocks = prompt_in(&home, "acp2.log", "after switch")?;
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(blocks[0]["type"], "resource");
    let md = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(md.starts_with("# Transcript of this conversation"), "{md}");
    assert!(md.contains("### User\n\nfirst ask"), "{md}");
    assert!(md.contains("### Assistant\n\nEcho: first ask"), "{md}");

    // The timeline marks the switch, then goes on with the new provider.
    let items = e.items(&a.id).await?;
    let markers = switch_markers(&items);
    assert_eq!(markers.len(), 1, "{items:#?}");
    let m = &markers[0];
    assert_eq!(m["from_provider"], "fake");
    assert_eq!(m["to_provider"], "fake2");
    assert_eq!(m["from_session_id"], sid1.as_str());
    assert!(
        m["context"]["included_items"].as_u64().unwrap_or(0) > 0,
        "{m}"
    );
    assert_eq!(m["context"]["truncated"], false);
    let at = items
        .iter()
        .position(|i| i.data.get("provider_switch").is_some())
        .unwrap_or_default();
    assert_eq!(items[at + 1].kind, TimelineKind::UserMessage);
    assert_eq!(items[at + 1].data["text"], "after switch");
    assert!(
        items[at..]
            .iter()
            .any(|i| i.kind == TimelineKind::AssistantMessage
                && i.data["text"] == "Echo: after switch"),
        "{items:#?}"
    );

    // The transcript goes out once.
    e.prompt(&a.id, "plain").await?;
    assert_eq!(prompt_in(&home, "acp2.log", "plain")?.len(), 1);

    // Back to the first provider: a fresh session seeded with all of it.
    e.call(
        "agent.provider.switch",
        json!({"id": a.id, "provider": "fake", "prompt": "back again"}),
    )
    .await?;
    let c = e.wait(&a.id).await?;
    assert_eq!(c.provider, "fake");
    let sid3 = c.session_id.clone().expect("a session");
    assert!(sid3 != sid1 && sid3 != sid2, "{sid1} {sid2} {sid3}");
    let blocks = prompt_in(&home, "acp.log", "back again")?;
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    let md = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(md.contains("first ask"), "{md}");
    assert!(md.contains("### Assistant\n\nEcho: plain"), "{md}");
    assert!(md.contains("Switched from fake (m1) to fake2."), "{md}");
    assert_eq!(switch_markers(&e.items(&a.id).await?).len(), 2);
    Ok(())
}

#[tokio::test]
async fn provider_switch_during_a_turn_waits_in_the_queue() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let home = e.dir.path().to_path_buf();
    let a = e.create("slow start").await?;

    // Running: without a prompt the switch is refused, with one it queues.
    let err = e
        .call(
            "agent.provider.switch",
            json!({"id": a.id, "provider": "fake2"}),
        )
        .await
        .expect_err("busy");
    assert_eq!(err.code, "conflict", "{err:?}");
    let r = e
        .call(
            "agent.provider.switch",
            json!({"id": a.id, "provider": "fake2", "prompt": "queued switch"}),
        )
        .await?;
    assert_eq!(r["prompt"]["queued"], true, "{r}");
    assert_eq!(r["agent"]["provider"], "fake", "{r}");
    let queue = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue[0]["switch_to"], "fake2", "{queue}");

    let b = e.wait(&a.id).await?;
    assert_eq!(b.provider, "fake2");
    let items = e.items(&a.id).await?;
    let seen: Vec<(TimelineKind, String)> = items
        .iter()
        .filter(|i| {
            matches!(
                i.kind,
                TimelineKind::UserMessage | TimelineKind::TurnEnd | TimelineKind::System
            )
        })
        .map(|i| {
            (
                i.kind,
                i.data["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        vec![
            (TimelineKind::UserMessage, "slow start".into()),
            (TimelineKind::TurnEnd, String::new()),
            (
                TimelineKind::System,
                "Switched from fake (m1) to fake2.".into()
            ),
            (TimelineKind::UserMessage, "queued switch".into()),
            (TimelineKind::TurnEnd, String::new()),
        ],
        "{items:#?}"
    );
    let blocks = prompt_in(&home, "acp2.log", "queued switch")?;
    let md = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(md.contains("slow start"), "{md}");
    Ok(())
}

#[tokio::test]
async fn provider_switch_to_an_unknown_provider_is_refused() -> anyhow::Result<()> {
    let e = env_with("").await?;
    let a = e.create("hello").await?;
    let a = e.wait(&a.id).await?;
    let err = e
        .call(
            "agent.provider.switch",
            json!({"id": a.id, "provider": "nope", "prompt": "x"}),
        )
        .await
        .expect_err("unknown provider");
    assert_eq!(err.code, "bad_request", "{err:?}");
    let same = e.wait(&a.id).await?;
    assert_eq!(same.provider, "fake");
    assert_eq!(same.session_id, a.session_id);
    assert!(switch_markers(&e.items(&a.id).await?).is_empty());
    Ok(())
}

/// The one entry of `agent.provider.switch_many`'s result for `id`.
fn entry<'a>(r: &'a Value, id: &str) -> &'a Value {
    r["agents"]
        .as_array()
        .and_then(|l| l.iter().find(|e| e["id"] == id))
        .unwrap_or(&Value::Null)
}

#[tokio::test]
async fn switch_many_previews_then_moves_only_the_chosen_agents() -> anyhow::Result<()> {
    let e =
        env_with(&FAKE2.replace("env = { ", "env = { FAKE_ACP_CONFIG_MODELS = \"1\", ")).await?;
    let a = e.create("first ask").await?;
    let a = e.wait(&a.id).await?;
    let b = e.create("other ask").await?;
    let b = e.wait(&b.id).await?;
    let mode = a.mode.clone().expect("the fake reports a mode");
    let model = a.model.clone().expect("the fake reports a model");
    let map = json!({
        "from": "fake", "to": "fake2",
        "map": {
            "rules": [
                {"model": "other", "to_model": "m1"},
                {"model": model, "to_model": "m2", "to_effort": "high"},
            ],
            "modes": {mode.clone(): mode.clone()},
        },
    });
    let with = |extra: Value| {
        let mut p = map.clone();
        for (k, v) in extra.as_object().into_iter().flatten() {
            p[k] = v.clone();
        }
        p
    };

    let r = e.call("agent.provider.switch_many", map.clone()).await?;
    for id in [&a.id, &b.id] {
        let x = entry(&r, id);
        assert_eq!(x["state"], "ready", "{r}");
        assert_eq!(
            x["to"],
            json!({"model": "m2", "effort": "high", "mode": mode}),
            "{r}"
        );
    }
    assert_eq!(
        e.wait(&a.id).await?.provider,
        "fake",
        "a preview moves nothing"
    );

    let err = e
        .call("agent.provider.switch_many", with(json!({"apply": true})))
        .await
        .expect_err("apply without ids");
    assert_eq!(err.code, "bad_request", "{err:?}");

    // A suggestion is never applied unseen.
    let err = e
        .call(
            "agent.provider.switch_many",
            json!({"from": "fake", "to": "fake2", "apply": true, "ids": [a.id]}),
        )
        .await
        .expect_err("apply without a map");
    assert_eq!(err.code, "bad_request", "{err:?}");

    let apply = with(json!({"apply": true, "ids": [a.id]}));
    let r = e.call("agent.provider.switch_many", apply.clone()).await?;
    assert_eq!(entry(&r, &a.id)["state"], "switched", "{r}");
    let moved = e.wait(&a.id).await?;
    assert_eq!(moved.provider, "fake2");
    assert_eq!(moved.model.as_deref(), Some("m2"));
    assert_eq!(moved.mode.as_deref(), Some(mode.as_str()));
    assert_eq!(e.wait(&b.id).await?.provider, "fake", "not chosen");

    // The applied map is the next suggestion.
    let r = e
        .call(
            "agent.provider.switch_many",
            json!({"from": "fake", "to": "fake2"}),
        )
        .await?;
    assert_eq!(r["map"]["rules"][0]["to_model"], "m2", "{r}");
    assert_eq!(entry(&r, &b.id)["to"]["effort"], "high", "{r}");

    // Again: it already moved, so there is nothing left to do.
    let r = e.call("agent.provider.switch_many", apply).await?;
    assert_eq!(r["agents"], json!([]), "{r}");
    assert_eq!(switch_markers(&e.items(&a.id).await?).len(), 1);

    // The next prompt continues the conversation on the mapped model and effort.
    let after = e.prompt(&a.id, "go on").await?;
    assert_eq!(after.model.as_deref(), Some("m2"));
    let blocks = prompt_in(e.dir.path(), "acp2.log", "go on")?;
    let md = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(md.contains("first ask"), "{md}");
    let options = e.call("agent.options.list", json!({"id": a.id})).await?;
    let effort = options["options"]
        .as_array()
        .and_then(|l| l.iter().find(|o| o["category"] == "thought_level"))
        .map(|o| o["current"].clone());
    assert_eq!(effort, Some(json!("high")), "{options}");
    Ok(())
}

#[tokio::test]
async fn switch_many_blocks_unmapped_agents_and_waits_for_working_ones() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let idle = e.create("hello").await?;
    let idle = e.wait(&idle.id).await?;
    let mode = idle.mode.clone().expect("the fake reports a mode");
    let running = e.create("slow start").await?;
    let ids = json!([idle.id, running.id]);

    // No mapping for the mode: blocked, never switched to a default mode.
    let r = e
        .call(
            "agent.provider.switch_many",
            json!({"from": "fake", "to": "fake2", "apply": true, "ids": [idle.id],
                   "map": {"rules": [{"model": idle.model, "to_model": "m2"}]}}),
        )
        .await?;
    assert_eq!(entry(&r, &idle.id)["state"], "blocked", "{r}");
    assert!(
        entry(&r, &idle.id)["reason"].to_string().contains(&mode),
        "{r}"
    );

    // No rule for the model.
    let r = e
        .call(
            "agent.provider.switch_many",
            json!({"from": "fake", "to": "fake2", "apply": true, "ids": [idle.id],
                   "map": {"rules": [{"model": "opus", "to_model": "m2"}], "modes": {mode.clone(): mode.clone()}}}),
        )
        .await?;
    assert_eq!(entry(&r, &idle.id)["state"], "blocked", "{r}");

    let r = e
        .call(
            "agent.provider.switch_many",
            json!({"from": "fake", "to": "fake2", "apply": true, "ids": ids,
                   "map": {"rules": [{"model": idle.model, "to_model": "m2"}, {"to_model": "m2"}], "modes": {mode.clone(): mode}}}),
        )
        .await?;
    assert_eq!(entry(&r, &idle.id)["state"], "switched", "{r}");
    assert_eq!(entry(&r, &running.id)["state"], "waiting", "{r}");
    Ok(())
}

/// The params that move every `fake` agent named to `fake2`.
fn move_all(ids: &[&str], extra: Value) -> Value {
    let mut p = json!({
        "from": "fake", "to": "fake2", "apply": true, "ids": ids,
        "map": {"rules": [{"model": "m1", "to_model": "m2"}, {"to_model": "m2"}],
                "modes": {"default": "default"}},
    });
    for (k, v) in extra.as_object().into_iter().flatten() {
        p[k] = v.clone();
    }
    p
}

impl Env {
    async fn until_provider(&self, id: &str, provider: &str) -> anyhow::Result<()> {
        for _ in 0..200 {
            let a = self.agent("agent.get", json!({"id": id})).await?;
            if a.provider == provider && a.status == paseo_protocol::types::AgentStatus::Idle {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        anyhow::bail!("{id} did not settle on {provider}")
    }

    async fn until_prompted(&self, log: &str, text: &str) -> anyhow::Result<()> {
        for _ in 0..200 {
            let all = std::fs::read_to_string(self.dir.path().join(log)).unwrap_or_default();
            if all
                .lines()
                .any(|l| l.contains("session/prompt") && l.contains(text))
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        anyhow::bail!("{log} got no prompt with {text:?}")
    }
}

#[tokio::test]
async fn a_working_agent_switches_after_its_turn_and_before_its_queue() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let a = e.create("slow start").await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "queued ask"}))
        .await?;
    let r = e
        .call("agent.provider.switch_many", move_all(&[&a.id], json!({})))
        .await?;
    assert_eq!(entry(&r, &a.id)["state"], "waiting", "{r}");
    let queue = e.call("agent.queue", json!({"id": a.id})).await?;
    assert_eq!(queue[0]["switch_to"], "fake2", "{queue}");

    e.until_prompted("acp2.log", "queued ask").await?;
    e.until_provider(&a.id, "fake2").await?;
    let blocks = prompt_in(e.dir.path(), "acp2.log", "queued ask")?;
    let md = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(md.contains("slow start"), "{md}");
    let items = e.items(&a.id).await?;
    let at = |f: &dyn Fn(&TimelineItem) -> bool| items.iter().position(f);
    assert!(
        at(&|i| i.kind == TimelineKind::TurnEnd && i.data["reason"] == "end_turn")
            < at(&|i| i.data.get("provider_switch").is_some()),
        "the turn finished first: {items:#?}"
    );
    assert!(e.prompt_with("queued ask").is_err(), "not sent to fake");
    assert_eq!(switch_markers(&e.items(&a.id).await?).len(), 1);
    Ok(())
}

#[tokio::test]
async fn removing_the_queued_switch_cancels_it() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let a = e.create("slow start").await?;
    e.call("agent.provider.switch_many", move_all(&[&a.id], json!({})))
        .await?;
    let queue = e.call("agent.queue", json!({"id": a.id})).await?;
    e.call(
        "agent.queue.remove",
        json!({"id": a.id, "prompt": queue[0]["id"]}),
    )
    .await?;
    e.wait(&a.id).await?;
    // Longer than the watcher's poll.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let after = e.agent("agent.get", json!({"id": a.id})).await?;
    assert_eq!(after.provider, "fake");
    Ok(())
}

#[tokio::test]
async fn a_turn_that_hits_the_usage_limit_goes_on_with_the_new_provider() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let a = e.create("run dry").await?;
    let r = e
        .call("agent.provider.switch_many", move_all(&[&a.id], json!({})))
        .await?;
    assert_eq!(entry(&r, &a.id)["state"], "waiting", "{r}");
    e.until_prompted("acp2.log", "You take over this conversation")
        .await?;
    e.until_provider(&a.id, "fake2").await
}

#[tokio::test]
async fn force_stops_the_turn_and_has_the_new_provider_go_on() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let a = e.create("hang").await?;
    e.until_prompted("acp.log", "hang").await?;
    e.call("agent.prompt", json!({"id": a.id, "text": "queued ask"}))
        .await?;
    let r = e
        .call(
            "agent.provider.switch_many",
            move_all(&[&a.id], json!({"force": true})),
        )
        .await?;
    assert_eq!(entry(&r, &a.id)["state"], "switching", "{r}");
    e.until_prompted("acp2.log", "queued ask").await?;
    e.until_provider(&a.id, "fake2").await?;
    let asked: Vec<String> = e
        .items(&a.id)
        .await?
        .iter()
        .filter(|i| i.kind == TimelineKind::UserMessage)
        .map(|i| i.data["text"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(
        asked[1].contains("cut off") && asked[1].contains("a turn is running"),
        "the interrupted work comes before the queue: {asked:?}"
    );
    assert_eq!(asked[2], "queued ask");
    Ok(())
}

#[tokio::test]
async fn an_inactive_agent_switches_only_when_named() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let a = e.create("hello").await?;
    let a = e.wait(&a.id).await?;
    let id = a.id.clone();
    e.ctx
        .db
        .call(move |c| {
            c.execute(
                "UPDATE agents SET json=json_set(json, '$.last_turn_at', 1000) WHERE id=?1",
                [id],
            )?;
            Ok(())
        })
        .await?;
    let preview = json!({"from": "fake", "to": "fake2"});
    let r = e
        .call("agent.provider.switch_many", preview.clone())
        .await?;
    assert_eq!(entry(&r, &a.id)["state"], "inactive", "{r}");
    let mut all = preview;
    all["inactive_after_days"] = json!(0);
    let r = e.call("agent.provider.switch_many", all).await?;
    assert_ne!(entry(&r, &a.id)["state"], "inactive", "{r}");
    let r = e
        .call("agent.provider.switch_many", move_all(&[&a.id], json!({})))
        .await?;
    assert_eq!(entry(&r, &a.id)["state"], "switched", "{r}");
    Ok(())
}

#[tokio::test]
async fn an_agent_applies_only_after_the_user_answers_its_preview() -> anyhow::Result<()> {
    let e = env_with(FAKE2).await?;
    let lead = e.create("hello").await?;
    e.wait(&lead.id).await?;
    let other = e.create("work").await?;
    e.wait(&other.id).await?;
    let me = Caller::Agent {
        name: "agent".into(),
        agent_id: lead.id.clone(),
        workspace_id: WS.into(),
        host: e.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    };
    let as_lead = |p: Value| {
        e.ctx
            .call_local(me.clone(), "agent.provider.switch_many", p, None, None)
    };
    let apply = move_all(&[&other.id], json!({}));

    let err = as_lead(apply.clone()).await.expect_err("no preview");
    assert_eq!(err.code, "forbidden", "{err:?}");
    as_lead(json!({"from": "fake", "to": "fake2"})).await?;
    let err = as_lead(apply.clone()).await.expect_err("no answer yet");
    assert_eq!(err.code, "forbidden", "{err:?}");
    // Another agent's message is not the user's answer.
    e.ctx
        .call_local(
            Caller::Agent {
                name: "agent".into(),
                agent_id: other.id.clone(),
                workspace_id: WS.into(),
                host: e.ctx.host_id.clone(),
                account_id: None,
                grants: None,
            },
            "agent.prompt",
            json!({"id": lead.id, "text": "go"}),
            None,
            None,
        )
        .await?;
    e.wait(&lead.id).await?;
    let err = as_lead(apply.clone()).await.expect_err("not the user");
    assert_eq!(err.code, "forbidden", "{err:?}");

    e.prompt(&lead.id, "go").await?;
    let r = as_lead(apply).await?;
    assert_eq!(entry(&r, &other.id)["state"], "switched", "{r}");
    Ok(())
}

/// docs/jj.md: `agent.fork {worktree: true}` snapshots the source workspace
/// and creates the new one on its `@` commit, cloned from it, so the fork
/// starts with the source's uncommitted work.
#[tokio::test]
async fn fork_into_a_new_workspace_starts_on_the_sources_working_copy() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo)?;
    let jj = |args: &[&str]| {
        std::process::Command::new("jj")
            .args(args)
            .current_dir(&repo)
            .env("JJ_CONFIG", home.join("jj.toml"))
            .output()
    };
    let Ok(init) = jj(&["git", "init", "--colocate"]) else {
        eprintln!("skipped: jj not installed");
        return Ok(());
    };
    anyhow::ensure!(init.status.success());
    std::fs::write(repo.join("wip.txt"), "half done\n")?;

    let bin = env!("CARGO_BIN_EXE_paseo-fake-acp");
    std::fs::write(
        home.join("config.toml"),
        format!("[agents]\nprobe = false\n\n[agents.providers.fake]\ncommand = {bin:?}\n"),
    )?;
    let ctx = Ctx::with_db(test_config(home)?, Db::open_in_memory()?)?;
    let ws: Arc<dyn WorkspaceService> = Arc::new(FakeWorkspaces(repo.clone()));
    ctx.services.put(ws);
    let mut reg = ctx.new_registry();
    paseo_agents::init(&ctx, &mut reg).await?;
    // Stands in for paseo-workspaces: records the params, answers the
    // source workspace (the only one FakeWorkspaces knows).
    let created = Arc::new(std::sync::Mutex::new(None::<Value>));
    let seen = created.clone();
    let ws_json = serde_json::to_value(ctx.workspace(WS).await?)?;
    reg.method(
        "workspace.create",
        paseo_core::MethodOpts::agent("test stand-in").permission(Permission::WorkspaceManage),
        move |_req, p: Value| {
            *seen.lock().expect("lock") = Some(p);
            let ws = ws_json.clone();
            async move { Ok(ws) }
        },
    );
    ctx.install_registry(reg);
    paseo_agents::start(&ctx).await?;
    let e = Env {
        dir: tempfile::tempdir()?,
        ctx,
    };
    let src = e.create("hello").await?;
    e.wait(&src.id).await?;
    e.agent("agent.fork", json!({"id": src.id, "worktree": true}))
        .await?;

    let p = created
        .lock()
        .expect("lock")
        .clone()
        .expect("workspace.create called");
    assert_eq!(p["from_workspace"], WS);
    let on = p["on"].as_str().expect("on").to_string();
    let at = jj(&[
        "log",
        "--no-graph",
        "-r",
        "@",
        "--ignore-working-copy",
        "-T",
        "commit_id",
    ])?;
    assert_eq!(String::from_utf8_lossy(&at.stdout), on);
    let file = jj(&[
        "file",
        "show",
        "-r",
        &on,
        "wip.txt",
        "--ignore-working-copy",
    ])?;
    assert_eq!(String::from_utf8_lossy(&file.stdout), "half done\n");
    Ok(())
}

#[tokio::test]
async fn rewind_with_files_restores_the_last_turn_checkpoint_first() -> anyhow::Result<()> {
    use paseo_core::MethodOpts;
    use std::sync::Mutex;
    // The workspaces crate's side (jj.op.*) runs against real jj in its own
    // tests; here it is a double that records what the rewind asked for.
    let restores: Arc<Mutex<Vec<Value>>> = Arc::default();
    let first_end: Arc<Mutex<u64>> = Arc::default();
    let (r, f) = (restores.clone(), first_end.clone());
    let e = env_reg("", "", move |reg| {
        reg.method(
            "jj.op.turn_checkpoint",
            MethodOpts::internal("test double"),
            move |_req, p: Value| {
                let f = f.clone();
                async move {
                    let end = *paseo_core::lock(&f);
                    let rev = p["rev"].as_u64().unwrap_or_default();
                    ApiResult::Ok(if p["workspace_id"] == WS && end > 0 && rev >= end {
                        json!({"op_id": "abc123"})
                    } else {
                        json!({})
                    })
                }
            },
        );
        reg.method(
            "jj.op.restore",
            MethodOpts::client("test double"),
            move |_req, p: Value| {
                let r = r.clone();
                async move {
                    paseo_core::lock(&r).push(p);
                    ApiResult::Ok(json!({"op": {"id": "after"}, "before": {"id": "def456"}}))
                }
            },
        );
    })
    .await?;
    let mut events = e.ctx.events.subscribe();
    let a = e.create("first ask").await?;
    e.wait(&a.id).await?;
    let items = e.items(&a.id).await?;
    let r1 = rev_of_turn_end(&items, 0);
    // The turn's end carries its rev: turn checkpoints are keyed by it.
    loop {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await??;
        if ev.kind == "agent.turn_finished" && ev.data["agent_id"] == a.id.as_str() {
            assert_eq!(ev.data["rev"], json!(r1), "{:?}", ev.data);
            break;
        }
    }
    *paseo_core::lock(&first_end) = r1;

    // Before the first turn ended there is nothing to restore: refused, and
    // the agent stays.
    let err = e
        .call(
            "agent.rewind",
            json!({"id": a.id, "rev": r1 - 1, "files": true}),
        )
        .await
        .err();
    assert_eq!(err.map(|e| e.code), Some("failed_precondition".into()));
    assert!(!e.agent("agent.get", json!({"id": a.id})).await?.archived);
    assert!(paseo_core::lock(&restores).is_empty());

    let res = e
        .call(
            "agent.rewind",
            json!({"id": a.id, "rev": r1, "files": true}),
        )
        .await?;
    assert_eq!(
        *paseo_core::lock(&restores),
        vec![json!({"workspace_id": WS, "op_id": "abc123"})]
    );
    assert_eq!(res["agent"]["id"], a.id.as_str(), "{res}");
    assert_eq!(res["files_before_op"], "def456", "{res}");
    let last = e
        .items(&a.id)
        .await?
        .last()
        .map(|i| i.data.clone())
        .unwrap_or_default();
    assert_eq!(last["rewind"]["files_before_op"], "def456", "{last}");
    Ok(())
}

// ----------------------------------------------------------- native rewind

/// Records the forks it is asked for; fails them while `fail` is set.
#[derive(Default)]
struct NativeDouble {
    /// Check each fork against the prompts the adapter in this home received, as the built-in
    /// providers check theirs.
    history: std::sync::Mutex<Option<PathBuf>>,
    forks: std::sync::Mutex<Vec<paseo_plugin::RewindFork>>,
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl paseo_plugin::SessionRewind for NativeDouble {
    async fn fork_before_prompt(&self, fork: &paseo_plugin::RewindFork) -> anyhow::Result<String> {
        paseo_core::lock(&self.forks).push(fork.clone());
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("the provider cannot fork this session");
        }
        if let Some(home) = &*paseo_core::lock(&self.history) {
            let sent: Vec<Value> = read_log(home)
                .into_iter()
                .filter(|m| m["method"] == "session/prompt" || m["method"] == "_session/steering")
                .map(|m| m["params"]["prompt"][0]["text"].clone())
                .collect();
            anyhow::ensure!(
                sent.get(fork.ordinal) == Some(&json!(fork.prompt)),
                "prompt {} is not {:?}: {sent:?}",
                fork.ordinal,
                fork.prompt
            );
        }
        Ok("forked-1".into())
    }
}

/// A provider whose only hook is the native rewind; its id is the test config's `fake`.
struct NativeProvider(Arc<NativeDouble>);

impl paseo_plugin::ProviderPlugin for NativeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn name(&self) -> &str {
        "Fake"
    }
    fn launches(&self) -> Vec<paseo_plugin::ProviderLaunch> {
        vec![]
    }
    fn session_rewind(&self) -> Option<Arc<dyn paseo_plugin::SessionRewind>> {
        Some(self.0.clone())
    }
}

/// The `session/load` ids the adapters received.
fn loaded_sessions(e: &Env) -> Vec<String> {
    read_log(e.dir.path())
        .into_iter()
        .filter(|m| m["method"] == "session/load")
        .filter_map(|m| m["params"]["sessionId"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn native_rewind_forks_the_session_and_undo_resumes_the_original() -> anyhow::Result<()> {
    let double = Arc::new(NativeDouble::default());
    let e = env_plugins(
        "",
        "",
        vec![Arc::new(NativeProvider(double.clone()))],
        |_| {},
    )
    .await?;
    let a = e.create("first ask").await?;
    e.wait(&a.id).await?;
    e.prompt(&a.id, "second ask").await?;
    let r1 = rev_of_turn_end(&e.items(&a.id).await?, 0);
    let original = e
        .agent("agent.get", json!({"id": a.id}))
        .await?
        .session_id
        .expect("the session the rewind starts from");

    // Native: the provider forks before the second prompt; the agent moves to the fork.
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert_eq!(res["agent"]["id"], a.id.as_str());
    assert_eq!(res["agent"]["session_id"], "forked-1", "{res}");
    let forks = paseo_core::lock(&double.forks).clone();
    assert_eq!(forks.len(), 1, "{forks:?}");
    assert_eq!(forks[0].session_id, original);
    assert_eq!(forks[0].ordinal, 1);
    assert_eq!(forks[0].prompt, "second ask");
    let marker = e
        .items(&a.id)
        .await?
        .last()
        .cloned()
        .unwrap_or_else(|| panic!());
    assert_eq!(marker.data["rewind"]["native"], true);
    assert_eq!(
        marker.data["rewind"]["retired"].as_array().map(Vec::len),
        Some(res["retired_items"].as_u64().unwrap_or_default() as usize)
    );
    // The next prompt resumes the fork, and carries no transcript.
    e.prompt(&a.id, "after rewind").await?;
    assert_eq!(
        loaded_sessions(&e).last().map(String::as_str),
        Some("forked-1")
    );
    assert_eq!(e.prompt_with("after rewind")?.len(), 1);

    // A turn ran after the rewind: undo is refused.
    let r = e.call("agent.rewind.undo", json!({"id": a.id})).await;
    assert_eq!(r.err().map(|e| e.code), Some("conflict".into()));

    // Undo right after a rewind: the rows come back and the original session resumes.
    let r2 = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert_eq!(r2["agent"]["session_id"], "forked-1");
    // The second rewind started from the fork, so undo returns to the fork.
    let undone = e.call("agent.rewind.undo", json!({"id": a.id})).await?;
    assert_eq!(undone["agent"]["session_id"], "forked-1", "{undone}");
    // The second rewind retired only the rows after the first one's point, so undoing it brings
    // back the prompt that came after, and "second ask" stays retired by the first rewind.
    let items = e.items(&a.id).await?;
    assert!(
        items
            .iter()
            .any(|i| i.data.to_string().contains("after rewind")),
        "{items:#?}"
    );
    assert!(
        !items
            .iter()
            .any(|i| i.data.to_string().contains("second ask")),
        "{items:#?}"
    );
    // The first rewind's marker stays; the second one's is gone.
    assert_eq!(
        items
            .iter()
            .filter(|i| i.data["rewind"]["to_rev"] == r1)
            .count(),
        1,
        "{items:#?}"
    );
    assert!(
        e.call("agent.rewind.undo", json!({"id": a.id}))
            .await
            .is_err(),
        "only one undo"
    );
    e.prompt(&a.id, "back again").await?;
    assert_eq!(
        loaded_sessions(&e).last().map(String::as_str),
        Some("forked-1")
    );
    Ok(())
}

#[tokio::test]
async fn a_provider_that_cannot_fork_rewinds_through_the_transcript_seed() -> anyhow::Result<()> {
    let double = Arc::new(NativeDouble::default());
    double.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = env_plugins(
        "",
        "",
        vec![Arc::new(NativeProvider(double.clone()))],
        |_| {},
    )
    .await?;
    let a = e.create("first ask").await?;
    e.wait(&a.id).await?;
    e.prompt(&a.id, "second ask").await?;
    let r1 = rev_of_turn_end(&e.items(&a.id).await?, 0);
    let original = e.agent("agent.get", json!({"id": a.id})).await?.session_id;

    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert_eq!(
        paseo_core::lock(&double.forks).len(),
        1,
        "the fork was tried"
    );
    assert!(res["agent"]["session_id"].is_null(), "{res}");
    let marker = e
        .items(&a.id)
        .await?
        .last()
        .cloned()
        .unwrap_or_else(|| panic!());
    assert_eq!(marker.data["rewind"]["native"], false);
    // The next session starts on the transcript that is left.
    e.prompt(&a.id, "after rewind").await?;
    let blocks = e.prompt_with("after rewind")?;
    assert_eq!(blocks[0]["type"], "resource");
    let transcript = blocks[0]["resource"]["text"].as_str().unwrap_or_default();
    assert!(
        transcript.contains("first ask") && !transcript.contains("second ask"),
        "{transcript}"
    );

    // Undo once the rewind is the newest thing: the rows come back, and the session the rewind
    // started from (the seeded one, still on disk) is the agent's again.
    let before_r2 = e.agent("agent.get", json!({"id": a.id})).await?.session_id;
    let r2 = e
        .call("agent.rewind", json!({"id": a.id, "rev": r1}))
        .await?;
    assert!(r2["agent"]["session_id"].is_null());
    let undone = e.call("agent.rewind.undo", json!({"id": a.id})).await?;
    assert_eq!(undone["agent"]["session_id"], json!(before_r2), "{undone}");
    assert!(original.is_some());
    let items = e.items(&a.id).await?;
    assert!(
        items
            .iter()
            .any(|i| i.data.to_string().contains("after rewind")),
        "{items:#?}"
    );
    assert!(
        !items
            .iter()
            .any(|i| i.data.to_string().contains("second ask")),
        "{items:#?}"
    );
    Ok(())
}

fn user_texts(items: &[TimelineItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|i| i.kind == TimelineKind::UserMessage)
        .filter_map(|i| i.data["text"].as_str())
        .collect()
}

/// An agent on the native double whose running `first` turn has `queued` waiting behind it, then
/// sent with Send now on the last one: one provider prompt, one timeline row each.
async fn sent_together(
    first: &str,
    queued: &[&str],
    env: &str,
) -> anyhow::Result<(Env, Arc<NativeDouble>, Agent)> {
    let double = Arc::new(NativeDouble::default());
    let e = env_plugins(
        "",
        env,
        vec![Arc::new(NativeProvider(double.clone()))],
        |_| {},
    )
    .await?;
    *paseo_core::lock(&double.history) = Some(e.dir.path().to_path_buf());
    let a = e.create(first).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while e.prompts().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut last = Value::Null;
    for text in queued {
        last = e
            .call("agent.prompt", json!({"id": a.id, "text": text}))
            .await?["prompt"]
            .clone();
    }
    e.call("agent.queue.promote", json!({"id": a.id, "prompt": last}))
        .await?;
    e.wait(&a.id).await?;
    Ok((e, double, a))
}

/// TS "keeps all rows and the reply of a retained provider batch and judges it once".
#[tokio::test]
async fn native_rewind_counts_messages_sent_together_as_one_prompt() -> anyhow::Result<()> {
    let (e, double, a) = sent_together("hang before", &["a", "b"], "").await?;
    e.prompt(&a.id, "after").await?;
    e.prompt(&a.id, "later").await?;
    let items = e.items(&a.id).await?;
    assert_eq!(
        user_texts(&items),
        ["hang before", "a", "b", "after", "later"]
    );
    let replies = |items: &[TimelineItem], upto: u64| {
        items
            .iter()
            .filter(|i| i.kind == TimelineKind::AssistantMessage && i.rev <= Some(upto))
            .map(|i| i.id.clone())
            .collect::<Vec<_>>()
    };

    // The turn after the group: the whole group and its reply stay.
    let kept = rev_of_turn_end(&items, 1);
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": kept}))
        .await?;
    assert_eq!(res["agent"]["session_id"], "forked-1", "{res}");
    let fork = paseo_core::lock(&double.forks).last().cloned();
    let fork = fork.ok_or_else(|| anyhow::anyhow!("no fork"))?;
    assert_eq!((fork.ordinal, fork.prompt.as_str()), (2, "after"));
    let left = e.items(&a.id).await?;
    assert_eq!(user_texts(&left), ["hang before", "a", "b"]);
    assert_eq!(replies(&left, u64::MAX), replies(&items, kept));
    assert!(
        replies(&items, kept).len() > replies(&items, rev_of_turn_end(&items, 0)).len(),
        "the group's reply"
    );

    // A cut inside the group: the provider holds one prompt, so the whole group goes.
    let row_a = left
        .iter()
        .find(|i| i.data["text"] == "a")
        .and_then(|i| i.rev)
        .unwrap_or_default();
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": row_a}))
        .await?;
    assert_eq!(res["agent"]["session_id"], "forked-1", "{res}");
    let fork = paseo_core::lock(&double.forks).last().cloned();
    let fork = fork.ok_or_else(|| anyhow::anyhow!("no fork"))?;
    assert_eq!((fork.ordinal, fork.prompt.as_str()), (1, "a\n\nb"));
    let left = e.items(&a.id).await?;
    assert_eq!(user_texts(&left), ["hang before"]);
    let marker = &left[left.len() - 1].data["rewind"];
    assert_eq!(marker["native"], true);
    assert_eq!(marker["to_rev"], row_a - 1, "the cut that was made");
    Ok(())
}

/// Counting the group's rows would name the next prompt with the same text, and the fork would
/// keep the turn the user rewound.
#[tokio::test]
async fn native_rewind_after_a_group_of_repeated_text_forks_at_the_right_prompt()
-> anyhow::Result<()> {
    let (e, double, a) = sent_together("hang", &["again", "again"], "").await?;
    e.prompt(&a.id, "again").await?;
    e.prompt(&a.id, "again").await?;
    let kept = rev_of_turn_end(&e.items(&a.id).await?, 1);
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": kept}))
        .await?;
    let fork = paseo_core::lock(&double.forks).last().cloned();
    let fork = fork.ok_or_else(|| anyhow::anyhow!("no fork"))?;
    assert_eq!((fork.ordinal, fork.prompt.as_str()), (2, "again"));
    assert_eq!(res["agent"]["session_id"], "forked-1", "{res}");
    assert_eq!(
        user_texts(&e.items(&a.id).await?),
        ["hang", "again", "again"]
    );
    Ok(())
}

/// Send now steers the group into the running turn as one provider message.
#[tokio::test]
async fn native_rewind_counts_messages_steered_together_as_one_prompt() -> anyhow::Result<()> {
    let steering = ", FAKE_ACP_STEERING = \"1\"";
    let (e, double, a) = sent_together("hang", &["a", "please finish"], steering).await?;
    e.prompt(&a.id, "after").await?;
    let items = e.items(&a.id).await?;
    assert_eq!(user_texts(&items), ["hang", "a", "please finish", "after"]);
    // The steered turn may end just before or just after its steered rows are saved.
    let after = items
        .iter()
        .position(|i| i.kind == TimelineKind::UserMessage && i.data["text"] == "after")
        .ok_or_else(|| anyhow::anyhow!("no later prompt"))?;
    let kept = items[after - 1].rev;
    let res = e
        .call("agent.rewind", json!({"id": a.id, "rev": kept}))
        .await?;
    let fork = paseo_core::lock(&double.forks).last().cloned();
    let fork = fork.ok_or_else(|| anyhow::anyhow!("no fork"))?;
    assert_eq!((fork.ordinal, fork.prompt.as_str()), (2, "after"));
    assert_eq!(res["agent"]["session_id"], "forked-1", "{res}");
    Ok(())
}
