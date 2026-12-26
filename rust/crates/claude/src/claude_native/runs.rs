use serde_json::Value;
use tokio::sync::oneshot;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Owner {
    None,
    Prompt(String),
    Autonomous,
    Stopped,
    Dropped(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Autonomous {
    Starts,
    Ends,
    Unchanged,
}

#[derive(Debug, PartialEq)]
pub(super) struct Step {
    pub(super) owner: Owner,
    pub(super) autonomous: Autonomous,
    pub(super) starts_message: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Prompt,
    Steer,
}

#[derive(Debug)]
struct Waiting {
    id: String,
    kind: Kind,
    sent: bool,
    stopped: bool,
}

#[derive(Debug)]
struct Run {
    opened_by: Option<String>,
    prompt: Option<String>,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct Runs {
    waiting: Vec<Waiting>,
    run: Option<Run>,
    announces_messages: bool,
    settled: Vec<oneshot::Sender<()>>,
}

impl Runs {
    pub(super) fn hold_prompt(&mut self, id: &str) {
        self.add(id, Kind::Prompt, false);
    }

    pub(super) fn add_steer(&mut self, id: &str) {
        self.add(id, Kind::Steer, true);
    }

    fn add(&mut self, id: &str, kind: Kind, sent: bool) {
        self.waiting.push(Waiting {
            id: id.into(),
            kind,
            sent,
            stopped: false,
        });
    }

    pub(super) fn mark_sent(&mut self, id: &str) {
        if let Some(message) = self.waiting.iter_mut().find(|m| m.id == id) {
            message.sent = true;
        }
    }

    pub(super) fn is_held_back(&self, id: &str) -> bool {
        self.waiting.iter().any(|m| m.id == id && !m.sent)
    }

    pub(super) fn discard_if_held_back(&mut self, id: &str) {
        if self.is_held_back(id) {
            self.remove(id);
        }
    }

    pub(super) fn remove(&mut self, id: &str) {
        self.take(id);
        self.notify_if_settled();
    }

    pub(super) fn reset(&mut self) {
        self.waiting.retain(|m| !m.sent);
        self.run = None;
        self.announces_messages = false;
        self.notify_if_settled();
    }

    pub(super) fn is_idle(&self) -> bool {
        self.run.is_none() && self.waiting.is_empty()
    }

    pub(super) fn owner(&self) -> Owner {
        match &self.run {
            None => Owner::None,
            Some(run) if run.stopped => Owner::Stopped,
            Some(run) => run.prompt.clone().map_or(Owner::Autonomous, Owner::Prompt),
        }
    }

    pub(super) fn observe(&mut self, msg: &Value) -> Step {
        if let Some((id, state)) = command_lifecycle(msg) {
            self.announces_messages = true;
            let owner = self.observe_lifecycle(id, state);
            let starts_message = state == "started";
            let ends = starts_message && matches!(owner, Owner::Prompt(_));
            return Step {
                owner,
                autonomous: if ends {
                    Autonomous::Ends
                } else {
                    Autonomous::Unchanged
                },
                starts_message,
            };
        }
        if is_idle_state(msg) {
            self.observe_idle();
            return Step {
                owner: self.owner(),
                autonomous: Autonomous::Ends,
                starts_message: false,
            };
        }
        if !self.announces_messages && self.claim_for_newest_prompt(msg) {
            let owner = self.owner();
            if msg["type"] == "result" {
                self.close_run();
            }
            return Step {
                owner,
                autonomous: Autonomous::Ends,
                starts_message: true,
            };
        }
        self.observe_run(msg)
    }

    pub(super) fn stop(&mut self) -> Vec<String> {
        if let Some(run) = &mut self.run {
            run.stopped = true;
        }
        self.waiting
            .iter_mut()
            .filter(|m| m.sent)
            .map(|m| {
                m.stopped = true;
                m.id.clone()
            })
            .collect()
    }

    pub(super) fn has_stopped_work(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.stopped) || self.waiting.iter().any(|m| m.stopped)
    }

    pub(super) fn stopped_work_settled(&mut self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.settled.push(tx);
        self.notify_if_settled();
        rx
    }

    fn take(&mut self, id: &str) -> Option<Waiting> {
        let at = self.waiting.iter().position(|m| m.id == id)?;
        Some(self.waiting.remove(at))
    }

    fn observe_lifecycle(&mut self, id: &str, state: &str) -> Owner {
        if state == "queued" {
            return self.owner();
        }
        let message = self.take(id);
        if state == "started" {
            self.start_message(id, message);
            return self.owner();
        }
        let canceled = state == "cancelled";
        let never_started =
            canceled && message.is_some_and(|m| m.kind == Kind::Prompt && !m.stopped);
        let mut dropped = never_started;
        if canceled
            && let Some(run) = &self.run
            && run.opened_by.as_deref() == Some(id)
        {
            dropped |= run.prompt.as_deref() == Some(id) && !run.stopped;
            self.run = None;
        }
        self.notify_if_settled();
        if dropped {
            Owner::Dropped(id.into())
        } else {
            self.owner()
        }
    }

    fn start_message(&mut self, id: &str, message: Option<Waiting>) {
        let stopped = message.as_ref().is_some_and(|m| m.stopped);
        let prompt = message
            .is_some_and(|m| m.kind == Kind::Prompt)
            .then(|| id.to_string());
        match &mut self.run {
            None => {
                self.run = Some(Run {
                    opened_by: Some(id.into()),
                    prompt,
                    stopped,
                });
            }
            Some(run) if prompt.is_some() => {
                run.prompt = prompt;
                run.stopped = stopped;
            }
            Some(_) => {}
        }
        self.notify_if_settled();
    }

    fn observe_run(&mut self, msg: &Value) -> Step {
        let init = is_init(msg);
        if init && self.run.is_none() {
            self.run = Some(Run {
                opened_by: None,
                prompt: None,
                stopped: false,
            });
        }
        let owner = self.owner();
        if msg["type"] == "result" {
            self.close_run();
        }
        let starts = init && owner == Owner::Autonomous;
        Step {
            owner,
            autonomous: if starts {
                Autonomous::Starts
            } else {
                Autonomous::Unchanged
            },
            starts_message: false,
        }
    }

    fn claim_for_newest_prompt(&mut self, msg: &Value) -> bool {
        let work = is_turn_output(msg) && msg["type"] != "user";
        let taken = self
            .run
            .as_ref()
            .is_some_and(|r| r.stopped || r.prompt.is_some());
        if !is_init(msg) && (!work || taken) {
            return false;
        }
        let failed = msg["type"] == "result" && msg["subtype"] != "success";
        let mut prompts = self.waiting.iter().filter(|m| m.kind == Kind::Prompt);
        let stopped = failed
            .then(|| prompts.clone().find(|m| m.stopped))
            .flatten();
        let Some(id) = stopped
            .or_else(|| prompts.next_back())
            .map(|m| m.id.clone())
        else {
            return false;
        };
        let stopped = self.take(&id).is_some_and(|m| m.stopped);
        self.run = Some(Run {
            opened_by: Some(id.clone()),
            prompt: Some(id),
            stopped,
        });
        self.notify_if_settled();
        true
    }

    fn observe_idle(&mut self) {
        if !self.announces_messages {
            self.waiting.retain(|m| !m.stopped);
            if self.run.as_ref().is_some_and(|r| r.stopped) {
                self.run = None;
            }
        }
        if self.run.as_ref().is_some_and(|r| r.prompt.is_none()) {
            self.run = None;
        }
        let prompt = self.waiting.iter().any(|m| m.kind == Kind::Prompt);
        if !self.announces_messages && self.run.is_none() && !prompt {
            self.waiting.clear();
        }
        self.notify_if_settled();
    }

    fn close_run(&mut self) {
        self.run = None;
        self.notify_if_settled();
    }

    fn notify_if_settled(&mut self) {
        if !self.has_stopped_work() {
            for tx in self.settled.drain(..) {
                let _ = tx.send(());
            }
        }
    }
}

fn command_lifecycle(msg: &Value) -> Option<(&str, &str)> {
    let state = msg["state"].as_str()?;
    (msg["type"] == "command_lifecycle"
        && ["queued", "started", "completed", "cancelled"].contains(&state))
    .then_some((msg["command_uuid"].as_str()?, state))
}

fn is_init(msg: &Value) -> bool {
    msg["type"] == "system" && msg["subtype"] == "init"
}

pub(super) fn is_turn_output(msg: &Value) -> bool {
    match msg["type"].as_str() {
        Some("result") => true,
        Some("assistant" | "user" | "stream_event") => {
            msg["parent_tool_use_id"].as_str().is_none_or(str::is_empty)
        }
        _ => false,
    }
}

fn is_idle_state(msg: &Value) -> bool {
    msg["type"] == "system" && msg["subtype"] == "session_state_changed" && msg["state"] == "idle"
}
