//! Agent operations shared by the daemon's API and in-process callers.

use std::future::Future;

use super::*;
use crate::commands::SlashCommand;
use crate::search::{self, SearchHit};
use crate::seed::{self, Seed};

#[derive(PartialEq, Eq, Hash)]
pub(super) enum Operation {
    Create(String),
    Prompt(String),
    Configure(String),
    UpdateProvider(String),
}

pub(crate) enum Configuration {
    Model(String),
    Mode(String),
    Option { key: String, value: String },
    Apply(ProviderSwitch),
}

impl Agents {
    pub(crate) async fn update_provider_cli(&self, provider: &str) -> ApiResult<()> {
        let command = match provider {
            "codex" => "codex",
            "claude" => "claude",
            _ => return Err(ApiError::unsupported("provider has no built-in updater")),
        };
        let executable = crate::acp::which(command)
            .ok_or_else(|| ApiError::unavailable(format!("{command} is not on the host PATH")))?;
        let _guard = self
            .operation_lane(Operation::UpdateProvider(provider.to_string()))
            .try_lock_owned()
            .map_err(|_| ApiError::conflict(format!("{command} update is already running")))?;
        let output = tokio::time::timeout(
            Duration::from_secs(180),
            tokio::process::Command::new(executable)
                .arg("update")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| ApiError::unavailable(format!("{command} update timed out")))?
        .map_err(internal)?;
        if output.status.success() {
            return Ok(());
        }
        let mut lines = output.stdout;
        lines.extend_from_slice(&output.stderr);
        let start = lines.len().saturating_sub(4096);
        let tail = String::from_utf8_lossy(&lines[start..]);
        Err(ApiError::unavailable(format!(
            "{command} update failed ({}). {}",
            output.status,
            tail.trim()
        )))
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

    async fn lock_operation(&self, operation: Operation) -> tokio::sync::OwnedMutexGuard<()> {
        self.operation_lane(operation).lock_owned().await
    }

    pub(crate) async fn create(
        &self,
        mut new: NewAgent,
        seed: impl Future<Output = ApiResult<Option<Seed>>>,
        first_prompt: Option<Prompt>,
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

        // The host resolves and authorizes the seed only for a new agent.
        let seed = seed.await?;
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
            return rt.prompt_with_op(prompt, None).await;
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
        rt.prompt_with_op(prompt, Some(&op)).await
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
        prompt: Prompt,
    ) -> ApiResult<ReactionResult> {
        let actor = prompt.sender.clone();
        self.runtime(id)
            .await?
            .react(item, emoji, anchor, &actor, prompt)
            .await
    }

    pub(crate) async fn queue(&self, id: &str) -> ApiResult<Vec<QueuedPrompt>> {
        Ok(self.runtime(id).await?.queue())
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
            .respond(request_id, option_id, answers, actor)
            .await
    }

    pub(crate) async fn permissions(&self, id: &str) -> ApiResult<Vec<PendingPermission>> {
        Ok(self.runtime(id).await?.pending_permissions().await)
    }

    pub(crate) async fn configure(&self, id: &str, config: Configuration) -> ApiResult<Agent> {
        let _guard = self
            .lock_operation(Operation::Configure(id.to_owned()))
            .await;
        let rt = self.runtime(id).await?;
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

    pub(crate) async fn rename(&self, id: &str, title: &str) -> ApiResult<Agent> {
        self.runtime(id).await?.rename(title).await
    }

    pub(crate) async fn wait(&self, id: &str, timeout: Duration) -> ApiResult<Agent> {
        Ok(self.runtime(id).await?.wait(Some(timeout)).await)
    }

    pub(crate) async fn timeline(&self, id: &str, page: Page) -> ApiResult<Vec<TimelineItem>> {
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

    pub(crate) async fn driving(&self, id: &str) -> bool {
        self.runtime(id).await.is_ok_and(|rt| rt.driving())
    }

    pub(crate) async fn append_external(
        &self,
        id: &str,
        items: Vec<(TimelineKind, Value)>,
    ) -> ApiResult<bool> {
        Ok(self.runtime(id).await?.append_external(items).await)
    }

    pub(crate) async fn subscribe_agents(
        self: &Arc<Self>,
        from: Option<u64>,
    ) -> ApiResult<paseo_core::Subscription> {
        let agents = self.clone();
        let snapshot = Box::pin(async move {
            serde_json::to_value(agents.list(None, None).await?).map_err(internal)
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
            Box::pin(async move { serde_json::to_value(rt.items(page).await?).map_err(internal) });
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
