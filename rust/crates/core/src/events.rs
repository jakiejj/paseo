//! In-process event bus for cross-crate reactions (agent finished -> notify,
//! terminal waiting -> attention). Not persisted; use the change log for that.

use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
pub struct Event {
    /// Dotted kind: `agent.status`, `agent.finished`, `terminal.exited`, `attention.raised`, ...
    pub kind: String,
    pub data: Value,
}

#[derive(Clone)]
pub struct Events {
    tx: broadcast::Sender<Event>,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(1024).0,
        }
    }
}

impl Events {
    pub fn emit(&self, kind: &str, data: Value) {
        let _ = self.tx.send(Event {
            kind: kind.to_string(),
            data,
        });
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}
