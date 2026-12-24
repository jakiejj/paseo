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
    /// The client's stable id for this install. Optional: older clients send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// `"mobile"`, `"browser"` or `"cli"`, as the client identifies itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_type: Option<String>,
    /// The client app's version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// What the client says about its device and OS, shown in the Devices view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<ClientInfo>,
    /// An invitation secret (`paseo_inv_…`) to redeem. The connection then
    /// proceeds as `token`, which the redemption stores for the invited account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite: Option<String>,
    /// The client token this client chose for itself (`psk_` and 48 lowercase
    /// hex digits), sent with `invite`. The daemon stores only its hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Ask which host this is before signing in. The daemon answers
    /// [`HostIdentity`] without reading `invite` or `token`, then waits for
    /// the hello to act on. A daemon from before this field ignores it and
    /// answers `welcome`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub identify: bool,
}

/// The answer to a [`Hello`] with `identify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostIdentity {
    /// The id the welcome would name.
    pub host: String,
}

/// A client's own description of its device. Display text only: the daemon cleans it before showing.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `"mobile"`, `"desktop"` or `"web"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_name: Option<String>,
    /// `"desktop"`, `"web"`, `"ios"`, `"android"` or `"cli"`: the device kind a message origin
    /// records. Clients that send none are an unknown device there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// The device that sent a user message, from its connection's hello. Display text only.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct OriginDevice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `desktop`, `web`, `ios`, `android` or `cli`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
}

/// Who sent a user message, kept on its timeline item and never shown to the provider.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, schemars::JsonSchema)]
pub struct MessageOrigin {
    /// `device` (a person on a client), `schedule` (schedules and heartbeats), `agent` or
    /// `thread`. Readers treat an unknown kind as an unknown sender.
    pub kind: String,
    /// The sending device; `None` for a client that did not describe itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<OriginDevice>,
    /// The client's install id from its hello.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The cluster host the message entered through, when another host forwarded it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_host: Option<String>,
    /// The schedule, agent (`<host>/<agent id>`) or thread that sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    /// The account of the person who sent it (`owner` until accounts can be created);
    /// `None` from older builds and for messages no person sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl MessageOrigin {
    /// A message a schedule, an agent or a thread sent.
    pub fn source(kind: &str, source_id: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            source_id: Some(source_id.into()),
            ..Default::default()
        }
    }

    /// This origin as a host forwarding it to another host sends it: the first forwarding
    /// host stays the entry host on later hops.
    pub fn routed_via(mut self, host: &str) -> Self {
        if self.via_host.is_none() {
            self.via_host = Some(host.into());
        }
        self
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    #[test]
    fn the_first_forwarding_host_stays_the_entry_host() {
        let o = MessageOrigin {
            kind: "device".into(),
            ..Default::default()
        };
        let o = o.routed_via("hst_m2").routed_via("hst_mid");
        assert_eq!(o.via_host.as_deref(), Some("hst_m2"));
    }

    #[test]
    fn an_old_client_info_has_no_kind() -> serde_json::Result<()> {
        let i: ClientInfo = serde_json::from_str(r#"{"name":"x","appKind":"mobile"}"#)?;
        assert_eq!(i.kind, None);
        let i: ClientInfo = serde_json::from_str(r#"{"kind":"ios"}"#)?;
        assert_eq!(i.kind.as_deref(), Some("ios"));
        Ok(())
    }
}

#[cfg(test)]
mod welcome_session_tests {
    use super::*;

    #[test]
    fn an_old_welcome_has_no_session_and_a_new_one_names_its_connection() {
        let old: Welcome =
            serde_json::from_str(r#"{"protocol":1,"version":"0.1.0","host":"h","caller":"c"}"#)
                .unwrap();
        assert_eq!(old.session_id, None);
        let new: Welcome = serde_json::from_str(
            r#"{"protocol":1,"version":"0.1.0","host":"h","caller":"c","session_id":"7"}"#,
        )
        .unwrap();
        assert_eq!(new.session_id.as_deref(), Some("7"));
    }
}

#[cfg(test)]
mod hello_identity_tests {
    use super::*;

    #[test]
    fn an_old_hello_still_parses_without_identity() {
        let h: Hello = serde_json::from_str(r#"{"protocol":1,"client":"app-ios"}"#).unwrap();
        assert_eq!(h.client_id, None);
        assert_eq!(h.client_info, None);
    }

    #[test]
    fn a_hello_carries_the_client_identity() {
        let h: Hello = serde_json::from_str(
            r#"{"protocol":1,"client_id":"cid_1","client_type":"mobile","app_version":"0.19.0",
                "client_info":{"appKind":"mobile","name":"Mo's iPhone","platform":"ios","osName":"iOS","osVersion":"18.3","deviceModel":"iPhone"}}"#,
        )
        .unwrap();
        assert_eq!(h.client_id.as_deref(), Some("cid_1"));
        assert_eq!(
            h.client_info.unwrap().device_model.as_deref(),
            Some("iPhone")
        );
    }
}

/// Daemon's answer to `hello`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Welcome {
    pub protocol: u32,
    pub version: String,
    /// `version` plus the build revision, for display. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_label: Option<String>,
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
    /// This connection's id in `daemon.clients`, so a client can tell its own entry. Absent from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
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
    /// Answers a hello with `identify`, before any welcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<HostIdentity>,
    /// Answers a call or a subscribe with this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<ApiError>,
    /// Subscribe answer: full state. Absent on a resumed answer; `null` is a state.
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot: Option<Value>,
    /// Live event for subscription `sub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// A `null` delta is a delta (a value topic set to nothing), kept as `Some(Null)`.
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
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

/// A field that is present, `null` included, is `Some`; only an absent one is `None` (`default`).
/// Plain `Option<Value>` reads `null` as `None`, so a host relaying a member's subscription
/// would drop a `null` snapshot or delta on the way.
fn present_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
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

/// [`CollectionDelta`] with a typed item: the schema of a collection topic's
/// delta (`Registry::topic_events`). Serializes the same.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
#[schemars(rename = "{T}Change")]
pub enum CollectionChange<T> {
    /// Insert or replace the item with this `id`.
    Upsert { item: T },
    /// Drop the item with this `id`.
    Remove { id: String },
}

/// The delta of a binary topic (`terminal.output`): it has no JSON deltas.
/// Its data arrives as bytes on the subscription's binary channel (the
/// `bytes` handler of `client.subscribe`).
#[derive(Debug, Clone, Copy)]
pub struct BinaryFrames;

impl schemars::JsonSchema for BinaryFrames {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "BinaryFrames".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // An empty `enum` admits no value: `never` in TypeScript.
        schemars::json_schema!({
            "description": "No JSON deltas: the data arrives as bytes on the subscription's binary channel.",
            "enum": [],
        })
    }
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
    fn collection_change_matches_collection_delta() -> serde_json::Result<()> {
        let item = serde_json::json!({"id": "a", "n": 1});
        assert_eq!(
            serde_json::to_value(CollectionChange::Upsert { item: item.clone() })?,
            CollectionDelta::upsert(&item)?
        );
        assert_eq!(
            serde_json::to_value(CollectionChange::<Value>::Remove { id: "a".into() })?,
            CollectionDelta::remove("a")
        );
        let schema = serde_json::to_value(schemars::schema_for!(CollectionChange<Hello2>))?;
        assert_eq!(schema["title"], "Hello2Change");
        Ok(())
    }

    #[derive(schemars::JsonSchema)]
    #[allow(dead_code)]
    struct Hello2 {
        id: String,
    }

    #[test]
    fn null_snapshot_and_delta_survive_a_relay() -> serde_json::Result<()> {
        let snap: ServerMsg = serde_json::from_str(r#"{"id":1,"snapshot":null,"seq":0}"#)?;
        assert_eq!(snap.snapshot, Some(Value::Null));
        let delta: ServerMsg = serde_json::from_str(r#"{"sub":1,"seq":2,"delta":null}"#)?;
        assert_eq!(delta.delta, Some(Value::Null));
        assert_eq!(serde_json::to_value(&delta)?["delta"], Value::Null);
        assert!(serde_json::to_string(&delta)?.contains(r#""delta":null"#));
        let resumed: ServerMsg = serde_json::from_str(r#"{"id":1,"seq":4}"#)?;
        assert_eq!(resumed.snapshot, None);
        assert_eq!(resumed.delta, None);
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
