use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ApiError;

/// First message from the client.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Hello {
    pub protocol: u32,
    /// Codecs the client can decode (`"zstd"`, `"deflate"`). The daemon
    /// picks zstd when offered, whatever the order.
    #[serde(default)]
    pub codecs: Vec<String>,
    /// Free-form client name for logs (`"app-ios"`, `"cli"`).
    #[serde(default)]
    pub client: Option<String>,
}

/// Daemon's answer to `hello`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Welcome {
    pub protocol: u32,
    pub version: String,
    /// The codec chosen, or `None` for plain JSON text frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// This host's id.
    pub host: String,
    /// Cluster id, if the host belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    /// Capability list: compiled-in features and those configured (e.g. `dictation`).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Name of the authenticated caller (token name).
    #[serde(default)]
    pub caller: String,
}

/// Every client → daemon message after `hello`.
///
/// Exactly one of `call`, `sub`, `unsub`, `cancel` is set.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello: Option<Hello>,
    /// Method name, `noun.verb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    /// Topic name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    /// Subscription id to close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsub: Option<u64>,
    /// Call id to cancel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<u64>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
    /// Resume point for a subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
    /// Target host in the cluster; `None` means the host this connection is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl ClientMsg {
    pub fn call(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            id: Some(id),
            call: Some(method.into()),
            params,
            ..Default::default()
        }
    }
    pub fn sub(id: u64, topic: impl Into<String>, params: Value, from: Option<u64>) -> Self {
        Self {
            id: Some(id),
            sub: Some(topic.into()),
            params,
            from,
            ..Default::default()
        }
    }
    pub fn unsub(sub: u64) -> Self {
        Self {
            unsub: Some(sub),
            ..Default::default()
        }
    }
    pub fn with_host(mut self, host: Option<String>) -> Self {
        self.host = host;
        self
    }
}

/// Every daemon → client message.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub welcome: Option<Welcome>,
    /// Answers a call or a subscribe with this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<ApiError>,
    /// Subscribe answer: full state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
    /// Live event for subscription `sub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<Value>,
    /// Binary channel assigned to a subscription that streams bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u16>,
    /// The subscription fell behind; client must resubscribe without `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync: Option<bool>,
    /// The subscription ended (topic gone, error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<ApiError>,
    /// Progress event for the running call `id`, sent before its `ok`/`err`. Clients that do not
    /// know the event ignore the frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// The event's payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ServerMsg {
    pub fn ok(id: u64, value: Value) -> Self {
        Self {
            id: Some(id),
            ok: Some(value),
            ..Default::default()
        }
    }
    pub fn err(id: u64, err: ApiError) -> Self {
        Self {
            id: Some(id),
            err: Some(err),
            ..Default::default()
        }
    }
    /// An event on running call `id`: `{id, event, data}`.
    pub fn event(id: u64, event: impl Into<String>, data: Value) -> Self {
        Self {
            id: Some(id),
            event: Some(event.into()),
            data: Some(data),
            ..Default::default()
        }
    }
    pub fn snapshot(id: u64, snapshot: Option<Value>, seq: u64, channel: Option<u16>) -> Self {
        Self {
            id: Some(id),
            snapshot,
            seq: Some(seq),
            channel,
            ..Default::default()
        }
    }
    pub fn delta(sub: u64, seq: u64, delta: Value) -> Self {
        Self {
            sub: Some(sub),
            seq: Some(seq),
            delta: Some(delta),
            ..Default::default()
        }
    }
    pub fn resync(sub: u64) -> Self {
        Self {
            sub: Some(sub),
            resync: Some(true),
            ..Default::default()
        }
    }
    pub fn closed(sub: u64, err: ApiError) -> Self {
        Self {
            sub: Some(sub),
            closed: Some(err),
            ..Default::default()
        }
    }
}

/// Standard delta shapes for collection topics. Deltas are idempotent so a
/// delta that races a snapshot is harmless.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CollectionDelta {
    Upsert { item: Value },
    Remove { id: String },
}

impl CollectionDelta {
    /// `{op:"upsert", item}` as a JSON value, ready to emit.
    pub fn upsert(item: &impl Serialize) -> serde_json::Result<Value> {
        serde_json::to_value(Self::Upsert {
            item: serde_json::to_value(item)?,
        })
    }

    /// `{op:"remove", id}` as a JSON value, ready to emit.
    pub fn remove(id: impl Into<String>) -> Value {
        serde_json::json!({"op": "remove", "id": id.into()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_delta_values() -> serde_json::Result<()> {
        let up = CollectionDelta::upsert(&serde_json::json!({"id": "a"}))?;
        assert_eq!(up, serde_json::json!({"op": "upsert", "item": {"id": "a"}}));
        let rm = CollectionDelta::remove("a");
        assert!(matches!(
            serde_json::from_value(rm)?,
            CollectionDelta::Remove { id } if id == "a"
        ));
        Ok(())
    }

    #[test]
    fn unknown_fields_are_ignored() -> serde_json::Result<()> {
        // Old clients may still send `op`; it must parse.
        let m: ClientMsg = serde_json::from_str(r#"{"id":1,"call":"host.ping","op":"x"}"#)?;
        assert_eq!(m.call.as_deref(), Some("host.ping"));
        Ok(())
    }

    #[test]
    fn call_event_wire_shape() -> serde_json::Result<()> {
        let m = ServerMsg::event(7, "usage.report", serde_json::json!({"id": "x"}));
        assert_eq!(
            serde_json::to_value(&m)?,
            serde_json::json!({"id": 7, "event": "usage.report", "data": {"id": "x"}})
        );
        Ok(())
    }
}
