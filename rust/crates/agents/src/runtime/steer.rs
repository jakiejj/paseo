//! Steering (V9): `agent.steer` and the steering form of
//! `agent.queue.promote`, over the ACP steering extension
//! ([`paseo_provider::acp::STEER_METHOD`]). An agent has the `steer` capability when
//! its adapter advertised the extension in `initialize`, or takes prompts into its running turn
//! ([`super::prompt_lane`]).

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

/// A steer on its way to the provider: the timeline items that show it.
pub(super) struct Steered {
    items: Vec<Value>,
    images_dropped: bool,
}

impl AgentRt {
    fn can_steer(st: &State) -> bool {
        st.agent.capabilities.iter().any(|c| c == "steer")
    }

    /// Send `p` into the running turn; with no turn running, send it as the
    /// next prompt. `unsupported` when the agent lacks the `steer` capability.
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

    /// Steer a compatible group from the front of the queue or interrupt
    /// the current turn once, always keeping older prompts ahead of later ones.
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
                // A provider switch cannot go into the running turn.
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
            // No turn left to cancel: it runs now.
            return Ok(PromoteResult {
                cancelled: false,
                steered: false,
                queue: self.queue(),
            });
        }
        match self.promote_by_cancel(&id, by).await {
            // The turn ended and took it from the queue in between.
            Err(e) if e.code == "not_found" => Ok(PromoteResult {
                cancelled: false,
                steered: false,
                queue: self.queue(),
            }),
            r => r,
        }
    }

    /// Put `q` first in the queue while a turn runs, else start it now.
    async fn run_next(self: &Arc<Self>, mut q: Queued) -> ApiResult<PromptResult> {
        let mut st = self.st.lock().await;
        if st.agent.archived {
            return Err(ApiError::conflict("agent is archived"));
        }
        let id = q.id.clone();
        if st.busy || self.draining() {
            let mut queue = st.queue.clone();
            // Steers that fell back earlier stay in front of this one, so the
            // queue runs them in the order they were sent.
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

    /// Inject `p` into the running turn. `Ok(false)`: no turn to steer
    /// (none running, cancelled, not yet sent to the adapter, or the adapter
    /// says it already ended); the caller sends it as a prompt instead.
    async fn try_steer(&self, q: &Queued) -> ApiResult<bool> {
        // A turn's prompt is written under the gate: steer after it.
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
            // The steered reply starts its own item instead of continuing
            // the text streamed so far.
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
            // Never under `st`: the reader needs it for the updates ahead of the reply.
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
        // An adapter that reports when the provider takes a steer up has recorded it already.
        if res["steerId"].is_null() {
            self.show_steer(&mut st, &steer_id, false).await;
        } else {
            self.record_steer(&mut st, &steer_id).await;
        }
        Ok(true)
    }

    /// `q` as prompt blocks, and the timeline items that show it.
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

    /// The running turn now answers `q` too.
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

    /// Put the message of steer `id` in the timeline, unless it is there. The provider's echo of
    /// it comes before the reply to it; the answer to our request can come after both.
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
