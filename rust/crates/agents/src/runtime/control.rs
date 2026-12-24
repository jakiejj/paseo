//! Agent operations shared by the daemon's API and in-process callers.

use std::future::Future;

pub(crate) mod updates;

use super::*;
use crate::commands::SlashCommand;
use crate::search::{self, SearchHit};
use crate::seed::{self, Seed};

// RS callers block on agent.wait. A dropped RPC ends the wait too. Overlapping
// calls for the same worker contribute once until the last call leaves.
struct AgentWait {
    lead: Arc<AgentRt>,
    target: String,
}

impl State {
    pub(super) fn wait_count(&self) -> Option<usize> {
        let count = self.forge_waits
            + self.awaited_agents.len()
            + self
                .subscription_waits
                .iter()
                .filter(|target| !self.awaited_agents.contains_key(*target))
                .count();
        (count > 0 && !self.agent.archived).then_some(count)
    }
}

impl Agents {
    /// A remote observation or a forge watch can change without a turn
    /// on the subscriber. Reconcile only subscribers, watch owners and
    /// previously active rows, including the last edge disappearing.
    pub(super) fn start_wait_projection(self: &Arc<Self>) {
        let agents = self.clone();
        tokio::spawn(async move {
            let mut previous = std::collections::BTreeSet::new();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = agents.ctx.cancel.cancelled() => return,
                    _ = tick.tick() => {}
                }
                let Ok(ids) = crate::subscriptions::subscribers(&agents.ctx).await else {
                    continue;
                };
                let Ok(watches) = paseo_core::agent_api::change_request_counts(&agents.ctx).await
                else {
                    continue;
                };
                let mut next = std::collections::BTreeSet::new();
                previous.extend(ids);
                previous.extend(watches.keys().cloned());
                for id in previous {
                    let Ok(targets) =
                        crate::subscriptions::active_targets(&agents, &agents.ctx, &id, &watches)
                            .await
                    else {
                        next.insert(id);
                        continue;
                    };
                    let count = watches.get(&id).copied().unwrap_or_default();
                    if !targets.is_empty() || count > 0 {
                        next.insert(id.clone());
                    } else if agents.cached(&id).is_none() {
                        continue;
                    }
                    let Ok(rt) = agents.runtime(&id).await else {
                        continue;
                    };
                    let mut st = rt.st.lock().await;
                    let before = st.wait_count();
                    st.subscription_waits = targets.into_iter().collect();
                    st.forge_waits = count;
                    if st.wait_count() != before {
                        AgentWait::publish(&rt, &st).await;
                    }
                }
                previous = next;
            }
        });
    }
}

impl AgentWait {
    async fn begin(lead: Arc<AgentRt>, target: &str) -> Self {
        let mut st = lead.st.lock().await;
        let wait = Self {
            lead: lead.clone(),
            target: target.to_owned(),
        };
        let refs = st.awaited_agents.entry(target.to_owned()).or_default();
        *refs += 1;
        if *refs == 1 {
            Self::publish(&lead, &st).await;
        }
        wait
    }

    async fn publish(lead: &AgentRt, st: &State) {
        if !st.deleted {
            let row = AgentDirectoryRow::live(st, st.agent.clone());
            if let Err(error) = lead.ctx.changes.upsert(AGENTS_TOPIC, &row).await {
                tracing::warn!("could not publish awaited agent count: {error}");
            }
        }
    }
}

impl Drop for AgentWait {
    fn drop(&mut self) {
        let lead = self.lead.clone();
        let target = self.target.clone();
        tokio::spawn(async move {
            let mut st = lead.st.lock().await;
            if let Some(refs) = st.awaited_agents.get_mut(&target) {
                *refs -= 1;
                if *refs == 0 {
                    st.awaited_agents.remove(&target);
                    AgentWait::publish(&lead, &st).await;
                }
            }
        });
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(super) enum Operation {
    Create(String),
    Prompt(String),
    Configure(String),
    Subagents(String),
}

pub(crate) enum Configuration {
    Model(String),
    Mode(String),
    Option { key: String, value: String },
    Apply(ProviderSwitch),
}

/// The CLI a provider's installation is read from, and whether `<cli> update` updates it.
/// `None`: the provider reports no installation.
fn provider_cli(provider: &str) -> Option<(&'static str, bool)> {
    match provider {
        "codex" => Some(("codex", true)),
        "claude" => Some(("claude", true)),
        "antigravity" => Some(("agy", false)),
        _ => None,
    }
}

/// How long `<cli> --version` may run; the TypeScript daemon's inspect deadline.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a read is reused; the TypeScript daemon's inspect cache.
const INSPECT_CACHE: Duration = Duration::from_secs(30);

/// A provider CLI's installed state, shaped as the protocol's `ProviderInstallationInspection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum CliInspection {
    Installed {
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    NotInstalled,
    Error {
        message: String,
    },
}

/// `provider.installation.inspect.request`'s answer. `inspection` is null for a provider that
/// reports no installation; `can_update` marks one `provider.installation.update.request` updates.
/// `verified` is the adapter and CLI pair the provider was verified against, when it records one.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct ProviderInstallationInfo {
    pub inspection: Option<CliInspection>,
    pub can_update: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<Verified>,
}

/// [`paseo_plugin::VerifiedVersions`] on the wire.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct Verified {
    pub adapter: String,
    pub cli: String,
}

type CachedInspection = Option<(Instant, CliInspection)>;

/// Cached `<cli> --version` reads, one lane per provider: concurrent reads of one provider run the
/// CLI once, and a slow CLI holds up only its own provider.
#[derive(Default)]
pub(crate) struct CliInspections {
    updates: Mutex<HashMap<String, Arc<updates::Lane>>>,
    lanes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<CachedInspection>>>>,
}

impl CliInspections {
    fn lane(&self, provider: &str) -> Arc<tokio::sync::Mutex<CachedInspection>> {
        paseo_core::lock(&self.lanes)
            .entry(provider.to_string())
            .or_default()
            .clone()
    }

    /// The cached read of `provider` unless `refresh` or it expired, else a new read of
    /// `executable` (`None`: not on the PATH).
    pub(crate) async fn read(
        &self,
        provider: &str,
        executable: Option<std::path::PathBuf>,
        refresh: bool,
    ) -> CliInspection {
        let requested = Instant::now();
        let lane = self.lane(provider);
        let mut cached = lane.lock().await;
        if let Some((at, inspection)) = cached.as_ref()
            && (*at >= requested || (!refresh && at.elapsed() < INSPECT_CACHE))
        {
            return inspection.clone();
        }
        let inspection = match executable {
            None => CliInspection::NotInstalled,
            Some(executable) => read_cli_version(&executable).await,
        };
        *cached = Some((Instant::now(), inspection.clone()));
        inspection
    }

    /// Drops `provider`'s cached read, so the next one runs the CLI again.
    pub(crate) async fn clear(&self, provider: &str) {
        *self.lane(provider).lock().await = None;
    }
}

async fn read_cli_version(executable: &std::path::Path) -> CliInspection {
    let name = executable
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let run = tokio::process::Command::new(executable)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(INSPECT_TIMEOUT, run).await {
        Err(_) => CliInspection::Error {
            message: format!("{name} --version timed out"),
        },
        Ok(Err(error)) => CliInspection::Error {
            message: format!("{name} --version could not run: {error}"),
        },
        Ok(Ok(output)) if !output.status.success() => CliInspection::Error {
            message: format!("{name} --version failed ({})", output.status),
        },
        Ok(Ok(output)) => CliInspection::Installed {
            version: paseo_plugin::version::version_of(&String::from_utf8_lossy(&output.stdout)),
        },
    }
}

impl Agents {
    /// The provider's installed CLI version, read with `<cli> --version` and cached.
    pub(crate) async fn inspect_provider_cli(
        &self,
        provider: &str,
        refresh: bool,
    ) -> ProviderInstallationInfo {
        // An account runs the CLI of the provider it extends, which is where it is updated.
        let base = self.providers.base(provider);
        if refresh {
            self.installations.clear_failed_update(&base);
        }
        let verified = self.providers.verified(provider).map(|v| Verified {
            adapter: v.adapter,
            cli: v.cli,
        });
        let Some((command, can_update)) = provider_cli(&base) else {
            return ProviderInstallationInfo {
                inspection: None,
                can_update: false,
                verified,
            };
        };
        let executable = paseo_provider::acp::which(command);
        let inspection = self.installations.read(&base, executable, refresh).await;
        ProviderInstallationInfo {
            inspection: Some(inspection),
            can_update: can_update && provider == base,
            verified,
        }
    }

    fn operation_lane(&self, operation: Operation) -> Arc<tokio::sync::Mutex<()>> {
        let mut operations = paseo_core::lock(&self.operations);
        operations.retain(|_, lane| lane.strong_count() > 0);
        let entry = operations.entry(operation).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let lane = Arc::new(tokio::sync::Mutex::new(()));
            *entry = Arc::downgrade(&lane);
            lane
        })
    }

    pub(super) async fn lock_operation(
        &self,
        operation: Operation,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.operation_lane(operation).lock_owned().await
    }

    pub(crate) async fn create(
        &self,
        mut new: NewAgent,
        seed: impl Future<Output = ApiResult<Option<Seed>>>,
        mut first_prompt: Option<Prompt>,
    ) -> ApiResult<Agent> {
        new.create_op = new
            .create_op
            .as_deref()
            .map(str::trim)
            .filter(|op| !op.is_empty())
            .map(str::to_owned);
        let mut guard = None;
        if let Some(op) = &new.create_op {
            guard = Some(
                self.lock_operation(Operation::Create(new.workspace_id.clone()))
                    .await,
            );
            if let Some(existing) = store::agent_by_op(&self.ctx, op).await? {
                if existing.workspace_id != new.workspace_id {
                    return Err(ApiError::conflict(format!(
                        "op {op:?} already created an agent in another workspace"
                    )));
                }
                return self.get(&existing.id).await;
            }
        }

        new.tool_policy = self.tool_policy_for(&mut new).await?;
        // The host resolves and authorizes the seed only for a new agent.
        let seed = seed.await?;
        // A failed upload must not leave an empty agent with a successful create receipt.
        if let Some(prompt) = &mut first_prompt {
            prompt.save_images(&self.ctx).await?;
        }
        let rt = self.insert(new).await?;
        if let Some(seed) = seed {
            seed::store_pending(&self.ctx, &rt.agent().id, &seed).await?;
            rt.append(
                TimelineKind::SeededFrom,
                json!({"agent": seed.agent, "rev": seed.rev, "mode": seed.mode}),
            )
            .await;
        }
        drop(guard);
        if let Some(prompt) = first_prompt {
            rt.prompt(prompt).await?;
        }
        Ok(rt.agent())
    }

    /// The tool policy a new agent runs under: its own, checked, with a parent's refusal
    /// carried over (TS `withInheritedToolPolicy`). Only a parent on this host is read.
    async fn tool_policy_for(&self, new: &mut NewAgent) -> ApiResult<Option<ToolPolicy>> {
        if let Some(policy) = &mut new.tool_policy {
            let pc = host::project_config(&self.ctx, &new.workspace_id)
                .await
                .unwrap_or_default();
            // The daemon adds its own server at launch, so a request never carries it.
            let servers: Vec<String> = std::iter::once("paseo".to_string())
                .chain(pc.mcp.keys().cloned())
                .collect();
            crate::tool_policy::check(policy, &servers).map_err(ApiError::bad_request)?;
        }
        let parent = match new.parent.as_deref().and_then(|p| p.split_once('/')) {
            Some((host, id)) if host == self.ctx.host_id => {
                store::agent_tool_policy_of(&self.ctx, id).await?
            }
            _ => None,
        };
        Ok(crate::tool_policy::inherit(
            new.tool_policy.take(),
            parent.as_ref(),
        ))
    }

    pub(crate) async fn get(&self, id: &str) -> ApiResult<Agent> {
        Ok(self.runtime(id).await?.agent())
    }

    pub(crate) async fn list(
        &self,
        workspace_id: Option<String>,
        archived: Option<bool>,
    ) -> ApiResult<Vec<Agent>> {
        store::list_agents(&self.ctx, workspace_id, archived).await
    }

    pub(crate) async fn prompt(
        &self,
        id: &str,
        prompt: Prompt,
        op: Option<&str>,
    ) -> ApiResult<PromptResult> {
        let rt = self.runtime(id).await?;
        let Some(key) = op.map(str::trim).filter(|op| !op.is_empty()) else {
            return self.admit_message(&rt, prompt, None).await;
        };
        // One op-keyed prompt per agent at a time: a concurrent retry waits
        // here, then finds the first attempt's receipt.
        let _guard = self.lock_operation(Operation::Prompt(id.to_owned())).await;
        let op = PromptOp {
            key,
            fingerprint: prompt.fingerprint(),
        };
        if let Some(stored) = store::prompt_op(&self.ctx, id, key).await? {
            let receipt: PromptReceipt = serde_json::from_value(stored).map_err(internal)?;
            if receipt
                .fingerprint
                .as_ref()
                .is_some_and(|f| *f != op.fingerprint)
            {
                return Err(ApiError::conflict(format!(
                    "op {key:?} was already used for a different prompt"
                )));
            }
            return Ok(receipt.result);
        }
        self.admit_message(&rt, prompt, Some(&op)).await
    }

    // Only newly admitted messages count. An op retry in a later turn
    // must not suppress that turn's report.
    async fn admit_message(
        &self,
        rt: &Arc<AgentRt>,
        prompt: Prompt,
        op: Option<&PromptOp<'_>>,
    ) -> ApiResult<PromptResult> {
        let sender = prompt
            .source
            .as_ref()
            .filter(|s| s.host == self.ctx.host_id && s.notice.is_none())
            .and_then(|s| paseo_core::lock(&self.map).get(&s.agent_id).cloned());
        let receipt = rt.prompt_with_op(prompt, op).await?;
        if let Some(sender) = sender {
            let mut st = sender.st.lock().await;
            if st.busy || st.provider_turn.is_some() {
                st.reported_to
                    .insert(agent_ref(&self.ctx.host_id, &rt.agent().id));
            }
        }
        Ok(receipt)
    }

    pub(crate) async fn cancel(&self, id: &str, actor: &str) -> ApiResult<Agent> {
        let rt = self.runtime(id).await?;
        rt.cancel(actor).await?;
        Ok(rt.agent())
    }

    pub(crate) async fn react(
        &self,
        id: &str,
        item: &str,
        emoji: &str,
        anchor: Option<ReactionAnchor>,
        actor: &str,
    ) -> ApiResult<TimelineItem> {
        self.runtime(id)
            .await?
            .react(item, emoji, anchor, actor)
            .await
    }

    pub(crate) async fn queue(&self, id: &str) -> ApiResult<Vec<QueuedPrompt>> {
        Ok(self.runtime(id).await?.queue())
    }

    pub(crate) async fn queue_draft(&self, id: &str, prompt: &str) -> ApiResult<Prompt> {
        self.runtime(id).await?.queue_draft(prompt).await
    }

    pub(crate) async fn remove_queued(
        &self,
        id: &str,
        prompt: &str,
    ) -> ApiResult<Vec<QueuedPrompt>> {
        self.runtime(id).await?.remove_queued(prompt).await
    }

    pub(crate) async fn promote(
        &self,
        id: &str,
        prompt: &str,
        actor: &str,
        behavior: PromoteBehavior,
    ) -> ApiResult<PromoteResult> {
        self.runtime(id)
            .await?
            .promote(prompt, actor, behavior)
            .await
    }

    pub(crate) async fn steer(&self, id: &str, prompt: Prompt) -> ApiResult<SteerResult> {
        self.runtime(id).await?.steer(prompt).await
    }

    pub(crate) async fn respond(
        &self,
        id: &str,
        request_id: &str,
        option_id: &str,
        answers: Option<&BTreeMap<String, String>>,
        actor: &str,
    ) -> ApiResult<TimelineItem> {
        self.runtime(id)
            .await?
            .respond(
                request_id,
                PermissionAnswer::Option(option_id, answers),
                actor,
            )
            .await
    }

    pub(crate) async fn decide(
        &self,
        p: &PermissionDecisionParams,
        actor: &str,
    ) -> ApiResult<TimelineItem> {
        self.runtime(&p.id)
            .await?
            .respond(&p.request_id, PermissionAnswer::Decision(p), actor)
            .await
    }

    pub(crate) async fn ask_host_approval(&self, p: &HostApprovalParams) -> ApiResult<bool> {
        self.runtime(&p.id).await?.ask_host_approval(p).await
    }

    pub(crate) async fn permissions(&self, id: &str) -> ApiResult<Vec<PendingPermission>> {
        Ok(self.runtime(id).await?.pending_permissions().await)
    }

    pub(crate) async fn configure(&self, id: &str, config: Configuration) -> ApiResult<Agent> {
        let _guard = self
            .lock_operation(Operation::Configure(id.to_owned()))
            .await;
        let rt = self.runtime(id).await?;
        rt.check_config_edit(match &config {
            Configuration::Mode(mode) => Some(mode),
            Configuration::Apply(config) => config.mode.as_deref(),
            _ => None,
        })?;
        match config {
            Configuration::Model(model) => rt.set_model(&model).await,
            Configuration::Mode(mode) => rt.set_mode(&mode).await,
            Configuration::Option { key, value } => rt.set_option(&key, &value).await,
            Configuration::Apply(config) => {
                if rt.agent().provider != config.provider {
                    return Err(ApiError::conflict("the agent's provider changed"));
                }
                if let Some(model) = config.model {
                    rt.set_model(&model).await?;
                }
                if let Some(mode) = config.mode {
                    rt.set_mode(&mode).await?;
                }
                for (key, value) in config.options {
                    rt.set_option(&key, &value).await?;
                }
                Ok(rt.agent())
            }
        }
    }

    pub(crate) async fn switch_provider(
        &self,
        id: &str,
        switch: ProviderSwitch,
        prompt: Option<Prompt>,
    ) -> ApiResult<SwitchResult> {
        let _guard = self
            .lock_operation(Operation::Configure(id.to_owned()))
            .await;
        self.runtime(id)
            .await?
            .switch_provider(switch, prompt)
            .await
    }

    /// [`AgentRt::queue_switch`].
    pub(crate) async fn queue_switch(&self, id: &str, switch: ProviderSwitch) -> ApiResult<()> {
        self.runtime(id).await?.queue_switch(switch).await?;
        crate::fleet::watch(&self.ctx, id);
        Ok(())
    }

    /// [`AgentRt::force_switch`].
    pub(crate) async fn force_switch(
        &self,
        id: &str,
        switch: ProviderSwitch,
        resume: String,
        by: &str,
    ) -> ApiResult<()> {
        self.runtime(id)
            .await?
            .force_switch(switch, resume, by)
            .await
    }

    pub(crate) async fn switch_waits(&self, id: &str) -> ApiResult<bool> {
        Ok(self.runtime(id).await?.switch_waits().await)
    }

    pub(crate) async fn run_waiting_switch(&self, id: &str) -> ApiResult<()> {
        self.runtime(id).await?.run_waiting_switch().await
    }

    pub(crate) async fn options(&self, id: &str) -> ApiResult<Vec<ConfigOption>> {
        Ok(self.runtime(id).await?.options().await)
    }

    pub(crate) async fn launch_options(&self, id: &str) -> ApiResult<store::Options> {
        Ok(store::load_agent(&self.ctx, id)
            .await?
            .map(|loaded| loaded.options)
            .unwrap_or_default())
    }

    pub(crate) async fn commands(&self, agent: &Agent) -> ApiResult<Vec<SlashCommand>> {
        if let Some(list) = crate::commands::of_agent(&self.ctx, &agent.id, &agent.provider).await?
        {
            return Ok(list);
        }
        let ws = self.ctx.workspace(&agent.workspace_id).await?;
        self.provider_commands(&agent.provider, &ws.path).await
    }

    pub(crate) async fn provider_commands(
        &self,
        provider: &str,
        cwd: &str,
    ) -> ApiResult<Vec<SlashCommand>> {
        crate::commands::of_provider(&self.ctx, provider, cwd).await
    }

    pub(crate) async fn detach(&self, id: &str) -> ApiResult<Agent> {
        let rt = self.runtime(id).await?;
        let detached = {
            let mut st = rt.st.lock().await;
            rt.detach_locked(&mut st).await?
        };
        crate::subscriptions::recheck(self, &self.ctx).await;
        Ok(detached)
    }

    pub(crate) async fn set_open_tab(
        &self,
        id: &str,
        client: &str,
        open: bool,
    ) -> ApiResult<Agent> {
        self.runtime(id).await?.set_open_tab(client, open).await
    }

    pub(crate) async fn reload(&self, id: &str, by: &str) -> ApiResult<Agent> {
        let _guard = self
            .lock_operation(Operation::Configure(id.to_owned()))
            .await;
        self.runtime(id).await?.reload(by).await
    }

    pub(crate) async fn unarchive(&self, id: &str) -> ApiResult<Agent> {
        self.runtime(id).await?.unarchive().await
    }

    pub(crate) async fn set_hidden(&self, id: &str, hidden: bool) -> ApiResult<Agent> {
        self.runtime(id).await?.set_hidden(hidden).await
    }

    pub(crate) async fn rename(&self, id: &str, title: &str) -> ApiResult<Agent> {
        self.runtime(id).await?.rename(title).await
    }

    pub(crate) async fn wait_for_agent(
        &self,
        id: &str,
        timeout: Duration,
        caller: Option<&str>,
    ) -> ApiResult<Agent> {
        let target = self.runtime(id).await?;
        let _wait = if !timeout.is_zero()
            && matches!(
                target.agent().status,
                AgentStatus::Running | AgentStatus::Starting
            )
            && let Some(caller) = caller
            && let Ok(lead) = self.runtime(caller).await
        {
            Some(AgentWait::begin(lead, &agent_ref(&self.ctx.host_id, id)).await)
        } else {
            None
        };
        Ok(target.wait(Some(timeout)).await)
    }

    pub(crate) async fn timeline(&self, id: &str, page: Page) -> ApiResult<store::TimelinePage> {
        self.runtime(id).await?.items(page).await
    }

    pub(crate) async fn search(
        &self,
        query: &str,
        workspace: Option<String>,
        archived: Option<bool>,
        limit: usize,
    ) -> ApiResult<Vec<SearchHit>> {
        search::search(&self.ctx, query, workspace, archived, limit).await
    }

    pub(crate) async fn tasks(&self, id: &str) -> ApiResult<tasks::BackgroundTasks> {
        self.runtime(id).await?.tasks().await
    }

    pub(crate) async fn stop_task(&self, id: &str, task: Option<&str>) -> ApiResult<()> {
        self.runtime(id).await?.stop_task(task).await
    }

    pub(crate) async fn record_handoff(&self, id: &str, target: &str) -> ApiResult<()> {
        let rt = self.runtime(id).await?;
        rt.append(
            TimelineKind::System,
            json!({"text": format!("Handed off to agent {target}."), "handoff_to": target}),
        )
        .await;
        self.archive_runtime(&rt).await?;
        Ok(())
    }

    pub(crate) async fn lineage(&self) -> ApiResult<Vec<(String, String, Option<String>)>> {
        store::lineage(&self.ctx).await
    }

    pub(crate) async fn open_side_conversation(
        &self,
        id: &str,
    ) -> ApiResult<(
        Arc<dyn paseo_plugin::SideConversations>,
        paseo_plugin::SideOpen,
        watch::Receiver<Agent>,
    )> {
        let rt = self.runtime(id).await?;
        let agent = rt.agent();
        if agent.archived {
            return Err(ApiError::conflict("the agent is archived"));
        }
        let Some(side) = self.providers.side(&agent.provider) else {
            return Err(ApiError::unsupported(format!(
                "provider {} has no side chats",
                agent.provider
            )));
        };
        let open = rt.side_open().await?;
        Ok((side, open, rt.subscribe()))
    }

    /// Whether Paseo drives the session ([`AgentRt::driving`]). An
    /// adapter whose background subagents still run writes their results to
    /// the transcript between turns: those writes are its own too.
    pub(crate) async fn driving(&self, id: &str) -> bool {
        let Ok(rt) = self.runtime(id).await else {
            return false;
        };
        rt.driving() || self.subagents_running(&rt).await
    }

    pub(crate) async fn append_external(
        &self,
        id: &str,
        items: Vec<(TimelineKind, Value)>,
    ) -> ApiResult<bool> {
        let rt = self.runtime(id).await?;
        // Subagent progress belongs to the current adapter.
        if self.subagents_running(&rt).await {
            return Ok(false);
        }
        Ok(rt.append_external(items).await)
    }

    pub(crate) async fn subscribe_agents(
        self: &Arc<Self>,
        from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        let agents = self.clone();
        let snapshot = Box::pin(async move {
            let mut awaited = HashMap::new();
            let mut pending = HashMap::new();
            for rt in agents.all() {
                let st = rt.st.lock().await;
                if let Some(count) = st.wait_count() {
                    awaited.insert(st.agent.id.clone(), count);
                }
                if !st.perm_items.is_empty() {
                    pending.insert(st.agent.id.clone(), AgentRt::permission_rows(&st, true));
                }
            }
            let rows = store::directory(&agents.ctx)
                .await?
                .into_iter()
                .map(|(agent, config)| {
                    let permissions = pending.remove(&agent.id).unwrap_or_default();
                    let count = awaited.remove(&agent.id);
                    let mut row = AgentDirectoryRow::new(agent, &config, permissions);
                    row.awaited_agents = count;
                    row
                })
                .collect::<Vec<_>>();
            serde_json::to_value(rows).map_err(internal)
        });
        self.ctx
            .changes
            .subscribe(AGENTS_TOPIC, Some(""), from, snapshot)
            .await
    }

    pub(crate) async fn subscribe_timeline(
        &self,
        id: &str,
        from: Option<u64>,
        since_rev: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        let rt = self.runtime(id).await?;
        // Before the snapshot, so no live version is missed.
        let live = rt.live_items();
        let page = match since_rev {
            Some(rev) => Page::SinceRev(rev),
            None => Page::After(None, None),
        };
        let snapshot =
            Box::pin(
                async move { serde_json::to_value(rt.items(page).await?.items).map_err(internal) },
            );
        let mut sub = self
            .ctx
            .changes
            .subscribe(TIMELINE_TOPIC, Some(id), from, snapshot)
            .await?;
        sub.events = merge_live(sub.events, live, sub.seq);
        Ok(sub)
    }

    pub(crate) async fn subscribe_queue(&self, id: &str) -> ApiResult<paseo_core::Subscription> {
        watch_subscription(self.runtime(id).await?.queue_watch())
    }

    pub(crate) async fn subscribe_tasks(&self, id: &str) -> ApiResult<paseo_core::Subscription> {
        watch_subscription(self.runtime(id).await?.tasks_watch())
    }
}

fn watch_subscription<T: Serialize + Send + Sync + 'static>(
    mut watch: watch::Receiver<T>,
) -> ApiResult<paseo_core::Subscription> {
    let snapshot = serde_json::to_value(&*watch.borrow_and_update()).map_err(internal)?;
    let events = futures::stream::unfold((watch, 0), |(mut watch, seq)| async move {
        watch.changed().await.ok()?;
        let delta = serde_json::to_value(&*watch.borrow_and_update()).ok()?;
        let seq = seq + 1;
        Some((SubEvent::Delta { seq, delta }, (watch, seq)))
    })
    .boxed();
    Ok(paseo_core::Subscription {
        snapshot: Some(snapshot),
        seq: 0,
        binary: false,
        watch: None,
        events,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::{CliInspection, CliInspections};

    /// A fake CLI: `--version` prints `version-file`'s contents, `update` writes `2.0.0` to it.
    fn fake_cli(dir: &Path) -> anyhow::Result<PathBuf> {
        let version = dir.join("version");
        std::fs::write(&version, "1.0.0 (Fake CLI)\n")?;
        let cli = dir.join("fake-cli");
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n--version) cat '{v}' ;;\nupdate) echo 2.0.0 > '{v}' ;;\n*) exit 2 ;;\nesac\n",
                v = version.display()
            ),
        )?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))?;
        Ok(cli)
    }

    fn installed(version: &str) -> CliInspection {
        CliInspection::Installed {
            version: Some(version.into()),
        }
    }

    #[tokio::test]
    async fn reads_the_installed_version() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cli = fake_cli(dir.path())?;
        let inspections = CliInspections::default();
        assert_eq!(
            inspections.read("fake", Some(cli), false).await,
            installed("1.0.0")
        );
        let json = serde_json::to_value(installed("1.0.0"))?;
        assert_eq!(
            json,
            serde_json::json!({"status": "installed", "version": "1.0.0"})
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_cli_off_the_path_is_not_installed() -> anyhow::Result<()> {
        let inspections = CliInspections::default();
        let inspection = inspections.read("fake", None, false).await;
        assert_eq!(inspection, CliInspection::NotInstalled);
        assert_eq!(
            serde_json::to_value(inspection)?,
            serde_json::json!({"status": "not_installed"})
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failing_cli_is_an_error() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cli = dir.path().join("broken");
        std::fs::write(&cli, "#!/bin/sh\nexit 3\n")?;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755))?;
        let inspection = CliInspections::default()
            .read("fake", Some(cli), false)
            .await;
        assert!(
            matches!(inspection, CliInspection::Error { .. }),
            "{inspection:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_read_is_cached_until_cleared_or_refreshed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cli = fake_cli(dir.path())?;
        let inspections = CliInspections::default();
        assert_eq!(
            inspections.read("fake", Some(cli.clone()), false).await,
            installed("1.0.0")
        );
        let status = std::process::Command::new(&cli).arg("update").status()?;
        assert!(status.success());
        // Cached: still the old version.
        assert_eq!(
            inspections.read("fake", Some(cli.clone()), false).await,
            installed("1.0.0")
        );
        // `refresh` skips the cache.
        assert_eq!(
            inspections.read("fake", Some(cli.clone()), true).await,
            installed("2.0.0")
        );
        std::fs::write(dir.path().join("version"), "3.0.0\n")?;
        // What an update does: the next read runs the CLI again.
        inspections.clear("fake").await;
        assert_eq!(
            inspections.read("fake", Some(cli), false).await,
            installed("3.0.0")
        );
        Ok(())
    }
}
