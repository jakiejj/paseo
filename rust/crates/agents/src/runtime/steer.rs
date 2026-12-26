use super::*;
use paseo_provider::acp::{STEER_METHOD, SteerOutcome, steer_outcome, steer_params};

/// `agent.steer`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SteerResult {
    /// True when the text went into the running turn.
    pub steered: bool,
    /// Set when no turn was running to steer: the text went out as a prompt
    /// instead, next in line (a turn that was just starting or ending runs first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptResult>,
}

#[derive(Deserialize, JsonSchema, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromoteBehavior {
    #[default]
    Steer,
    Interrupt,
}

pub(super) struct Steered {
    items: Vec<Value>,
    images_dropped: bool,
}

impl AgentRt {
    fn can_steer(st: &State) -> bool {
        st.agent.capabilities.iter().any(|c| c == "steer")
    }

    pub async fn steer(self: &Arc<Self>, mut p: Prompt) -> ApiResult<SteerResult> {
        {
            let st = self.st.lock().await;
            if st.agent.archived {
                return Err(ApiError::conflict("agent is archived"));
            }
            if !Self::can_steer(&st) {
                return Err(ApiError::unsupported(format!(
                    "provider {} cannot steer a running turn; agent.prompt queues the text until the turn ends",
                    st.agent.provider
                )));
            }
        }
        p.save_images(&self.ctx).await?;
        let q = Queued {
            id: new_id("prm"),
            created_at: now_ms(),
            p,
            steer: true,
            admitted: false,
            held: false,
            batch: Vec::new(),
        };
        if self.try_steer(&q).await? {
            return Ok(SteerResult {
                steered: true,
                prompt: None,
            });
        }
        let r = self.run_next(q).await?;
        Ok(SteerResult {
            steered: false,
            prompt: Some(r),
        })
    }

    pub async fn promote(
        self: &Arc<Self>,
        prompt: &str,
        by: &str,
        behavior: PromoteBehavior,
    ) -> ApiResult<PromoteResult> {
        if behavior == PromoteBehavior::Interrupt {
            return self.promote_by_cancel(prompt, by).await;
        }
        let q = {
            let mut st = self.st.lock().await;
            if !st.busy || st.cancelled || queue_held(&st.queue) || !Self::can_steer(&st) {
                None
            } else {
                let i = st
                    .queue
                    .iter()
                    .position(|q| q.id == prompt && !q.admitted)
                    .ok_or_else(|| ApiError::not_found(format!("no queued prompt {prompt}")))?;
                if st.queue[0].p.switch.is_some() || st.queue[0].admitted {
                    None
                } else {
                    let mut queue = st.queue.clone();
                    let group = Queued::take_prefix(&mut queue, i)?;
                    self.replace_queue(&mut st, queue, None).await?;
                    Some(group)
                }
            }
        };
        let Some(q) = q else {
            return self.promote_by_cancel(prompt, by).await;
        };
        match self.try_steer(&q).await {
            Ok(true) => {
                tracing::info!(agent = %self.agent().id, by, "queued prompt steered into the turn");
                return Ok(PromoteResult {
                    cancelled: false,
                    steered: true,
                    queue: self.queue(),
                });
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(agent = %self.agent().id, "steering a promoted prompt: {e}"),
        }
        let id = q.batch.last().unwrap_or(&q).id.clone();
        if !self.run_next(q).await?.queued {
            return Ok(PromoteResult {
                cancelled: false,
                steered: false,
                queue: self.queue(),
            });
        }
        match self.promote_by_cancel(&id, by).await {
            Err(e) if e.code == "not_found" => Ok(PromoteResult {
                cancelled: false,
                steered: false,
                queue: self.queue(),
            }),
            r => r,
        }
    }

    async fn run_next(self: &Arc<Self>, mut q: Queued) -> ApiResult<PromptResult> {
        let mut st = self.st.lock().await;
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        let id = q.id.clone();
        if st.busy || self.draining() {
            let mut queue = st.queue.clone();
            let at = queue
                .iter()
                .take_while(|row| row.admitted || (q.steer && row.steer))
                .count();
            for row in std::mem::take(&mut q.batch).into_iter().rev() {
                queue.insert(at, Arc::new(row));
            }
            queue.insert(at, Arc::new(q));
            self.replace_queue(&mut st, queue, None).await?;
            st.take_over();
            return Ok(PromptResult {
                subscribed: None,
                prompt: id,
                queued: true,
                position: at + 1,
            });
        }
        let p = q.p.clone();
        self.admit(&mut st, q, None).await?;
        st.busy = true;
        self.start_turn(&mut st, p).await;
        Ok(PromptResult {
            subscribed: None,
            prompt: id,
            queued: false,
            position: 0,
        })
    }

    async fn try_steer(&self, q: &Queued) -> ApiResult<bool> {
        let gate = self.send_gate.lock().await;
        let live = {
            let mut st = self.st.lock().await;
            if !st.busy || st.cancelled {
                return Ok(false);
            }
            let live = match st.live.clone().filter(|l| !l.conn.is_closed()) {
                Some(l) => l,
                None => return Ok(false),
            };
            if live.prompt_steering {
                let (blocks, steered) = Self::steered(q, &live);
                let taken = self.steer_lane(&mut st, &live, blocks, steered).await;
                if taken {
                    Self::note_steer(&mut st, q);
                }
                return Ok(taken);
            }
            let effects = st.tl.finish_open();
            self.apply(&mut st, effects).await;
            live
        };
        let (blocks, steered) = Self::steered(q, &live);
        let steer_id = new_id("steer");
        self.st
            .lock()
            .await
            .steers
            .insert(steer_id.clone(), steered);
        let sent = async {
            let params = steer_params(&live.session_id, &steer_id, blocks);
            let reply = live.conn.send_request(STEER_METHOD, params).await?;
            drop(gate);
            let res = reply.await?;
            Ok::<_, RpcError>((steer_outcome(&res)?, res))
        }
        .await;
        let mut st = self.st.lock().await;
        let res = match sent {
            Ok((SteerOutcome::NoRunningTurn, _)) => {
                st.steers.remove(&steer_id);
                return Ok(false);
            }
            Ok((_, res)) => res,
            Err(e) => {
                st.steers.remove(&steer_id);
                return Err(internal(e));
            }
        };
        Self::note_steer(&mut st, q);
        if res["steerId"].is_null() {
            self.show_steer(&mut st, &steer_id, false).await;
        } else {
            self.record_steer(&mut st, &steer_id).await;
        }
        Ok(true)
    }

    fn steered(q: &Queued, live: &Live) -> (Vec<Value>, Steered) {
        let (blocks, images_dropped) = q.p.blocks(&q.batch, live.images);
        let items = std::iter::once(q)
            .chain(&q.batch)
            .map(|row| {
                let mut data = row.p.user_data(live.images);
                data["steered"] = json!(true);
                data["prompt"] = json!(row.id);
                if let Some(batch) = q.batch_id() {
                    data["batch"] = json!(batch);
                }
                data
            })
            .collect();
        let steered = Steered {
            items,
            images_dropped,
        };
        (blocks, steered)
    }

    fn note_steer(st: &mut State, q: &Queued) {
        for row in std::iter::once(q).chain(&q.batch) {
            match (row.p.notice_from(), st.turn_notices.as_mut()) {
                (Some(from), Some(notices)) => {
                    notices.insert(from);
                }
                _ => st.turn_notices = None,
            }
        }
        st.last_active = Instant::now();
    }

    pub(super) async fn record_steer(&self, st: &mut State, id: &str) {
        self.show_steer(st, id, true).await;
    }

    pub(super) async fn show_steer(&self, st: &mut State, id: &str, named: bool) {
        let Some(steered) = st.steers.remove(id) else {
            return;
        };
        for mut data in steered.items {
            if named {
                data["steer_id"] = json!(id);
            }
            self.push(st, TimelineKind::UserMessage, data).await;
        }
        if steered.images_dropped {
            self.push(
                st,
                TimelineKind::System,
                text("This agent does not accept images; they were not sent."),
            )
            .await;
        }
    }
}
