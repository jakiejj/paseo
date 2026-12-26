use super::steer::Steered;
use super::*;

const MAX_OUT: usize = 2;

pub(super) struct PromptLane {
    turn: u64,
    conn: Arc<Conn>,
    out: HashMap<u64, u64>,
    waiting: VecDeque<Vec<Value>>,
    steers: u64,
    latest: Option<(u64, Option<String>)>,
    outcome: Option<Outcome>,
}

#[derive(Clone)]
enum Outcome {
    Cancelled,
    Failed(ApiError),
    Stopped(String),
}

impl PromptLane {
    fn end_with(&mut self, next: Outcome) {
        self.outcome = Some(match (self.outcome.take(), next) {
            (Some(Outcome::Cancelled), _) | (_, Outcome::Cancelled) => Outcome::Cancelled,
            (Some(failed @ Outcome::Failed(_)), _) => failed,
            (_, next) => next,
        });
    }
}

impl AgentRt {
    pub(super) fn steers_with_prompts(&self, provider: &str) -> bool {
        self.providers
            .plugin(provider)
            .is_some_and(|p| p.steers_with_prompts())
    }

    pub(super) async fn open_lane(&self, live: &Live, turn: u64, params: Value) -> ApiResult<()> {
        let id = live.conn.reserve_id();
        self.st.lock().await.lane = Some(PromptLane {
            turn,
            conn: live.conn.clone(),
            out: HashMap::from([(id, 0)]),
            waiting: VecDeque::new(),
            steers: 0,
            latest: None,
            outcome: None,
        });
        let sent = live.conn.send_answered(id, "session/prompt", params).await;
        if let Err(e) = sent {
            self.close_lane(&mut *self.st.lock().await, turn);
            return Err(provider_error(e));
        }
        Ok(())
    }

    fn close_lane(&self, st: &mut State, turn: u64) {
        if st.lane.as_ref().is_some_and(|l| l.turn == turn) {
            st.lane = None;
        }
    }

    pub(super) async fn steer_lane(
        &self,
        st: &mut State,
        live: &Live,
        blocks: Vec<Value>,
        steered: Steered,
    ) -> bool {
        let turn = st.turn;
        let open = st.lane.as_ref().is_some_and(|l| {
            l.turn == turn && l.outcome.is_none() && Arc::ptr_eq(&l.conn, &live.conn)
        });
        if !open {
            return false;
        }
        let id = new_id("steer");
        st.steers.insert(id.clone(), steered);
        self.show_steer(st, &id, false).await;
        if let Some(lane) = &mut st.lane {
            lane.waiting.push_back(blocks);
        }
        self.wake.notify_waiters();
        true
    }

    pub(super) async fn prompt_answered(
        &self,
        conn: &Arc<Conn>,
        id: u64,
        res: Result<Value, RpcError>,
    ) {
        let mut guard = self.st.lock().await;
        let st = &mut *guard;
        let Some(lane) = st.lane.as_mut().filter(|l| Arc::ptr_eq(&l.conn, conn)) else {
            return;
        };
        let Some(number) = lane.out.remove(&id) else {
            return;
        };
        let mut failed = None;
        match res {
            Err(e) if number > 0 && !conn.is_closed() => failed = Some(e.message),
            Err(e) => lane.end_with(Outcome::Failed(provider_error(e))),
            Ok(res) => {
                let reason = res["stopReason"].as_str().unwrap_or("end_turn");
                let error = (reason == "end_turn").then(|| st.tl.turn_error()).flatten();
                if reason == "cancelled" {
                    lane.end_with(Outcome::Cancelled);
                } else if let Some(error) = error {
                    lane.end_with(Outcome::Failed(ApiError::internal(error)));
                } else {
                    let stopped = (reason != "end_turn").then(|| reason.to_string());
                    if number == 0 {
                        if let Some(reason) = stopped {
                            lane.end_with(Outcome::Stopped(reason));
                        }
                    } else if lane.latest.as_ref().is_none_or(|(n, _)| number > *n) {
                        lane.latest = Some((number, stopped));
                    }
                }
            }
        }
        if lane.out.is_empty() && lane.waiting.is_empty() {
            if let Some((_, Some(reason))) = lane.latest.take() {
                lane.end_with(Outcome::Stopped(reason));
            }
            if lane.outcome.is_none() {
                st.deferred_reply_done = false;
                let effects = st.tl.finish_open();
                self.apply(st, effects).await;
            }
        }
        if let Some(error) = failed {
            self.follow_up_failed(st, &error).await;
        }
        st.last_active = Instant::now();
        self.wake.notify_waiters();
    }

    async fn follow_up_failed(&self, st: &mut State, error: &str) {
        let notice = format!("Follow-up prompt failed: {error}");
        self.push(st, TimelineKind::System, text(&notice)).await;
    }

    pub(super) async fn run_lane(&self, live: &Live, turn: u64) -> ApiResult<String> {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.send_waiting(live, turn).await {
                continue;
            }
            {
                let mut guard = self.st.lock().await;
                let st = &mut *guard;
                if st.turn != turn {
                    self.close_lane(st, turn);
                    return Ok("cancelled".into());
                }
                let Some(lane) = &mut st.lane else {
                    return Ok("cancelled".into());
                };
                if st.cancelled {
                    lane.end_with(Outcome::Cancelled);
                }
                let outcome = lane.outcome.clone();
                let answered = lane.out.is_empty();
                if outcome.is_some() {
                    let unsent = std::mem::take(&mut lane.waiting).len();
                    for _ in 0..unsent {
                        self.follow_up_failed(st, "The turn ended before this follow-up was sent.")
                            .await;
                    }
                }
                let waiting = st.lane.as_ref().is_some_and(|l| !l.waiting.is_empty());
                if answered && !waiting && (outcome.is_some() || self.lane_settled(st, live)) {
                    st.lane = None;
                    st.deferring = false;
                    st.deferred_reply_done = false;
                    return match outcome {
                        None => Ok("end_turn".into()),
                        Some(Outcome::Cancelled) => Ok("cancelled".into()),
                        Some(Outcome::Stopped(reason)) => Ok(reason),
                        Some(Outcome::Failed(e)) => Err(e),
                    };
                }
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    fn lane_settled(&self, st: &mut State, live: &Live) -> bool {
        let open = st.tl.keeps_turn_open();
        if !st.deferring {
            if !open {
                return true;
            }
            st.deferring = true;
            st.deferred_reply_done = false;
        }
        live.conn.is_closed()
            || self.ctx.cancel.is_cancelled()
            || (!open && (st.deferred_reply_done || st.last_active.elapsed() >= DEFER_QUIET))
    }

    async fn send_waiting(&self, live: &Live, turn: u64) -> bool {
        let _gate = self.send_gate.lock().await;
        let (id, prompt) = {
            let mut guard = self.st.lock().await;
            let st = &mut *guard;
            if st.turn != turn || st.cancelled {
                return false;
            }
            let Some(lane) = &mut st.lane else {
                return false;
            };
            if lane.outcome.is_some() || lane.out.len() >= MAX_OUT {
                return false;
            }
            let Some(prompt) = lane.waiting.pop_front() else {
                return false;
            };
            let id = live.conn.reserve_id();
            lane.steers += 1;
            lane.out.insert(id, lane.steers);
            st.deferred_reply_done = false;
            let effects = st.tl.finish_open();
            self.apply(st, effects).await;
            (id, prompt)
        };
        let params = json!({"sessionId": live.session_id, "prompt": prompt});
        if let Err(e) = live.conn.send_answered(id, "session/prompt", params).await {
            self.prompt_answered(&live.conn, id, Err(e)).await;
        }
        true
    }
}
