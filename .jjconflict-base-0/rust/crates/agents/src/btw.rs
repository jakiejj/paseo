//! `/btw` side chats: questions about an agent's session, answered by a fork of it that reuses
//! its prompt cache and never reaches its history. Each provider's own mechanism runs behind
//! [`paseo_plugin::SideConversations`] ([`claude`], [`codex`], or a plugin's); the agent lists
//! the `btw` capability when its provider has one.
//!
//! A side chat stays open for follow-ups until it is closed (`agent.btw.close`), idle for
//! [`IDLE`], or its agent is archived or deleted. It works while the agent's turn runs.

pub mod claude;
pub mod codex;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry, internal};
use paseo_plugin::SideConversation;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::api::scoped;
use crate::runtime::Agents;

pub const TOPIC: &str = "agent.btw";
/// A side chat nobody wrote to for this long is closed.
const IDLE: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SideMessage {
    /// `user` or `assistant`.
    pub role: String,
    /// For the assistant, the answer so far while `SideChat::busy`.
    pub text: String,
    /// Why the answer failed; `text` has what came before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SideChat {
    pub id: String,
    pub agent_id: String,
    pub messages: Vec<SideMessage>,
    /// Opening the fork or answering the last message.
    pub busy: bool,
    pub closed: bool,
}

struct Entry {
    agent_id: String,
    tx: watch::Sender<SideChat>,
    /// Set once the fork is open; unset while opening, or after opening failed.
    conv: OnceLock<Arc<dyn SideConversation>>,
    used: Mutex<Instant>,
    /// Opening order, for `agent.btw.list`.
    seq: u64,
}

impl Entry {
    fn new(id: &str, agent_id: &str, seq: u64) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            tx: watch::Sender::new(SideChat {
                id: id.to_string(),
                agent_id: agent_id.to_string(),
                busy: true,
                ..Default::default()
            }),
            conv: OnceLock::new(),
            used: Mutex::new(Instant::now()),
            seq,
        }
    }
}

/// The open side chats of `agent_id`, oldest first.
fn open_of(chats: &HashMap<String, Arc<Entry>>, agent_id: &str) -> Vec<SideChat> {
    let mut open: Vec<&Arc<Entry>> = chats.values().filter(|e| e.agent_id == agent_id).collect();
    open.sort_by_key(|e| e.seq);
    open.iter().map(|e| e.tx.borrow().clone()).collect()
}

pub struct Btw {
    agents: Arc<Agents>,
    chats: Mutex<HashMap<String, Arc<Entry>>>,
    next: AtomicU64,
}

impl Btw {
    pub fn new(agents: Arc<Agents>) -> Arc<Self> {
        let btw = Arc::new(Self {
            agents,
            chats: Mutex::default(),
            next: AtomicU64::new(0),
        });
        let weak = Arc::downgrade(&btw);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(IDLE / 6).await;
                let Some(btw) = weak.upgrade() else { return };
                let idle: Vec<String> = paseo_core::lock(&btw.chats)
                    .iter()
                    .filter(|(_, e)| paseo_core::lock(&e.used).elapsed() > IDLE)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in idle {
                    btw.close(&id).await;
                }
            }
        });
        btw
    }

    fn entry(&self, id: &str) -> ApiResult<Arc<Entry>> {
        paseo_core::lock(&self.chats)
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("side chat {id} not found")))
    }

    async fn open(self: &Arc<Self>, agent_id: &str, text: Option<String>) -> ApiResult<SideChat> {
        let rt = self.agents.get(agent_id).await?;
        let agent = rt.agent();
        if agent.archived {
            return Err(ApiError::conflict("the agent is archived"));
        }
        let Some(side) = self.agents.providers.side(&agent.provider) else {
            return Err(ApiError::unsupported(format!(
                "provider {} has no side chats",
                agent.provider
            )));
        };
        let open = rt.side_open().await?;
        let id = paseo_core::ids::new_id("btw");
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(Entry::new(&id, agent_id, seq));
        paseo_core::lock(&self.chats).insert(id.clone(), entry.clone());
        if let Some(t) = &text {
            push_question(&entry, t);
        }
        let snapshot = entry.tx.borrow().clone();
        self.close_with_agent(&entry, &id, rt.subscribe());
        tokio::spawn(async move {
            let conv = match side.open(open).await {
                Ok(c) => c,
                Err(e) => {
                    entry.tx.send_modify(|c| {
                        c.messages.push(SideMessage {
                            role: "assistant".into(),
                            error: Some(format!("{e:#}")),
                            ..Default::default()
                        });
                        c.busy = false;
                    });
                    return;
                }
            };
            let _ = entry.conv.set(conv.clone());
            // Closed while opening: close found no conversation to stop.
            if entry.tx.borrow().closed {
                conv.close().await;
                return;
            }
            match text {
                Some(t) => answer(&entry, conv, &t).await,
                None => entry.tx.send_modify(|c| c.busy = false),
            }
        });
        Ok(snapshot)
    }

    /// Close the side chat `id` once its agent is archived, or deleted (its runtime gone), so
    /// the fork stops then rather than after [`IDLE`].
    fn close_with_agent(
        self: &Arc<Self>,
        entry: &Entry,
        id: &str,
        mut agent: watch::Receiver<paseo_protocol::types::Agent>,
    ) {
        let mut chat = entry.tx.subscribe();
        let (weak, id) = (Arc::downgrade(self), id.to_string());
        tokio::spawn(async move {
            tokio::select! {
                _ = agent.wait_for(|a| a.archived) => {}
                _ = chat.wait_for(|c| c.closed) => return,
            }
            if let Some(btw) = weak.upgrade() {
                btw.close(&id).await;
            }
        });
    }

    fn list(&self, agent_id: &str) -> Vec<SideChat> {
        open_of(&paseo_core::lock(&self.chats), agent_id)
    }

    async fn send(&self, id: &str, text: String) -> ApiResult<SideChat> {
        let entry = self.entry(id)?;
        let Some(conv) = entry.conv.get().cloned() else {
            return Err(ApiError::conflict(if entry.tx.borrow().busy {
                "the side chat is still opening"
            } else {
                "the side chat could not be opened"
            }));
        };
        let busy = entry.tx.send_if_modified(|c| {
            if c.busy {
                return false;
            }
            c.busy = true;
            true
        });
        if !busy {
            return Err(ApiError::conflict("the side chat is still answering"));
        }
        *paseo_core::lock(&entry.used) = Instant::now();
        push_question(&entry, &text);
        let snapshot = entry.tx.borrow().clone();
        tokio::spawn(async move { answer(&entry, conv, &text).await });
        Ok(snapshot)
    }

    async fn close(&self, id: &str) {
        let Some(entry) = paseo_core::lock(&self.chats).remove(id) else {
            return;
        };
        entry.tx.send_modify(|c| {
            c.closed = true;
            c.busy = false;
        });
        // Still opening: the opener closes it.
        if let Some(c) = entry.conv.get() {
            c.close().await;
        }
    }
}

fn push_question(entry: &Entry, text: &str) {
    entry.tx.send_modify(|c| {
        c.messages.push(SideMessage {
            role: "user".into(),
            text: text.to_string(),
            error: None,
        })
    });
}

/// Ask `text` and stream the answer into the side chat.
async fn answer(entry: &Arc<Entry>, conv: Arc<dyn SideConversation>, text: &str) {
    entry.tx.send_modify(|c| {
        c.messages.push(SideMessage {
            role: "assistant".into(),
            ..Default::default()
        });
        c.busy = true;
    });
    let tx = entry.tx.clone();
    let on_text = Arc::new(move |s: &str| {
        tx.send_if_modified(|c| match c.messages.last_mut() {
            Some(m) if m.text != s => {
                m.text = s.to_string();
                true
            }
            _ => false,
        });
    });
    let r = conv.send(text, on_text).await;
    entry.tx.send_modify(|c| {
        if c.closed {
            return;
        }
        if let Some(m) = c.messages.last_mut() {
            match r {
                Ok(t) => m.text = t,
                Err(e) => m.error = Some(format!("{e:#}")),
            }
        }
        c.busy = false;
    });
    *paseo_core::lock(&entry.used) = Instant::now();
}

#[derive(Deserialize, JsonSchema)]
struct BtwOpenParams {
    /// The agent whose session the side chat forks.
    id: String,
    /// The first question; without one the side chat waits for `agent.btw.send`.
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct BtwListParams {
    /// The agent whose side chats to list.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct BtwSendParams {
    side_id: String,
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct BtwParams {
    side_id: String,
}

pub fn register(reg: &mut Registry, agents: Arc<Agents>) {
    let btw = Btw::new(agents.clone());

    let (a, b) = (agents.clone(), btw.clone());
    reg.method(
        "agent.btw.open",
        MethodOpts::client(
            "Open a side chat (`/btw`) on an agent (`btw` capability): a fork of its session that answers questions without touching its history. Returns at once; the answer streams on the `agent.btw` topic",
        ),
        move |req, p: BtwOpenParams| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let text = p.text.filter(|t| !t.trim().is_empty());
                b.open(&p.id, text).await
            }
        },
    );

    let (a, b) = (agents.clone(), btw.clone());
    reg.method(
        "agent.btw.list",
        MethodOpts::client(
            "The agent's open side chats, oldest first: how a client finds them again after a reload",
        ),
        move |req, p: BtwListParams| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                Ok(b.list(&p.id))
            }
        },
    );

    let (a, b) = (agents.clone(), btw.clone());
    reg.method(
        "agent.btw.send",
        MethodOpts::client(
            "Send a follow-up to a side chat; `conflict` while it is still answering. Returns at once",
        ),
        move |req, p: BtwSendParams| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                if p.text.trim().is_empty() {
                    return Err(ApiError::bad_request("empty message"));
                }
                let agent_id = b.entry(&p.side_id)?.agent_id.clone();
                scoped(&req.ctx, &a, &req.caller, &agent_id).await?;
                b.send(&p.side_id, p.text).await
            }
        },
    );

    let (a, b) = (agents.clone(), btw.clone());
    reg.method(
        "agent.btw.close",
        MethodOpts::client("Close a side chat and discard its fork"),
        move |req, p: BtwParams| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                let Ok(e) = b.entry(&p.side_id) else {
                    return Ok(paseo_core::Empty {});
                };
                scoped(&req.ctx, &a, &req.caller, &e.agent_id).await?;
                b.close(&p.side_id).await;
                Ok(paseo_core::Empty {})
            }
        },
    );

    let (a, b) = (agents, btw);
    reg.topic::<BtwParams, _, _>(
        TOPIC,
        MethodOpts::client(
            "A side chat: snapshot = the side chat, delta = its full new state; ends when it is closed",
        ),
        move |req| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                let p: BtwParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let entry = b.entry(&p.side_id)?;
                scoped(&req.ctx, &a, &req.caller, &entry.agent_id).await?;
                let mut rx = entry.tx.subscribe();
                let snapshot = serde_json::to_value(&*rx.borrow_and_update()).map_err(internal)?;
                let events = futures::stream::unfold((rx, 0u64), |(mut rx, seq)| async move {
                    rx.changed().await.ok()?;
                    let delta = serde_json::to_value(&*rx.borrow_and_update()).ok()?;
                    let seq = seq + 1;
                    Some((paseo_core::SubEvent::Delta { seq, delta }, (rx, seq)))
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
        },
    );
    reg.topic_events::<SideChat, SideChat>(TOPIC);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chats(entries: &[(&str, &str, u64)]) -> HashMap<String, Arc<Entry>> {
        entries
            .iter()
            .map(|(id, agent, seq)| (id.to_string(), Arc::new(Entry::new(id, agent, *seq))))
            .collect()
    }

    #[test]
    fn open_of_lists_an_agents_side_chats_oldest_first() {
        let chats = chats(&[
            ("btw_c", "agt_1", 3),
            ("btw_a", "agt_1", 1),
            ("btw_b", "agt_2", 2),
            ("btw_d", "agt_1", 4),
        ]);
        let ids: Vec<String> = open_of(&chats, "agt_1").into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["btw_a", "btw_c", "btw_d"]);
        assert!(open_of(&chats, "agt_3").is_empty());
    }

    #[test]
    fn open_of_returns_each_chats_current_state() {
        let chats = chats(&[("btw_a", "agt_1", 1)]);
        push_question(&chats["btw_a"], "why?");
        let listed = open_of(&chats, "agt_1");
        assert_eq!(listed[0].agent_id, "agt_1");
        assert_eq!(listed[0].messages[0].text, "why?");
        assert!(listed[0].busy);
    }
}
