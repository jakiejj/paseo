//! `agent.origin` (MCP `message_origin`): who sent a user message. The runtime records the
//! sender ([`paseo_core::origin`]) on the `user_message` timeline item; the provider never
//! sees it, and an agent reads it only by asking.

use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::origin::{MessageOrigin, OriginDevice};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, internal};
use rusqlite::OptionalExtension as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::scoped;
use crate::runtime::Agents;

/// The capability a host with `agent.origin` advertises.
pub const CAPABILITY: &str = "message_origin";

/// Shown when a message's sender did not describe its device: an older client, or one from
/// before origins were recorded.
const UNKNOWN_DEVICE: &str = "unknown device";

#[derive(Deserialize, JsonSchema)]
struct OriginParams {
    /// The agent whose message to look up; default the calling agent.
    #[serde(default)]
    agent_id: Option<String>,
    /// The `user_message` timeline item id; default the agent's latest user message.
    #[serde(default)]
    message_id: Option<String>,
}

/// Who sent one user message.
#[derive(Debug, Serialize, JsonSchema, PartialEq)]
pub struct OriginResult {
    /// The `user_message` timeline item id.
    pub message_id: String,
    /// When it was sent, unix milliseconds.
    pub sent_at: i64,
    /// `device` (a person on a client), `schedule` (schedules and heartbeats), `agent` or
    /// `thread`.
    pub kind: String,
    /// The sending device for `kind: device`; `null` when it is unknown (see `reason`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<OriginDevice>")]
    pub device: Option<Value>,
    /// Why `device` is `null`: `unknown device`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The cluster host the message entered through, when another host forwarded it here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_host: Option<String>,
    /// The sending client's install id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The schedule, agent (`<host>/<agent id>`) or thread that sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    /// The account of the person who sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// The answer for a `user_message` item's `data`.
fn result(message_id: String, sent_at: i64, data: &Value) -> OriginResult {
    let recorded: Option<MessageOrigin> = data
        .get("origin")
        .and_then(|o| serde_json::from_value(o.clone()).ok());
    // Older items: an agent sender is still named by `from_agent`.
    let origin = recorded.unwrap_or_else(|| match data["from_agent"].as_str() {
        Some(agent) => MessageOrigin::source("agent", agent),
        None => MessageOrigin {
            kind: "device".into(),
            ..Default::default()
        },
    });
    let is_device = origin.kind == "device";
    let device = is_device.then(|| {
        origin
            .device
            .as_ref()
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or(Value::Null)
    });
    OriginResult {
        message_id,
        sent_at,
        reason: (is_device && origin.device.is_none()).then(|| UNKNOWN_DEVICE.into()),
        device,
        kind: origin.kind,
        via_host: origin.via_host,
        client_id: origin.client_id,
        source_id: origin.source_id,
        account_id: origin.account_id,
    }
}

/// The `user_message` item `message_id`, or the agent's latest active one: (id, created_at,
/// data).
async fn user_message(
    ctx: &Ctx,
    agent_id: &str,
    message_id: Option<String>,
) -> ApiResult<Option<(String, i64, Value)>> {
    let agent_id = agent_id.to_string();
    let row = ctx
        .db
        .call(move |c| {
            let row = match message_id {
                Some(item) => c
                    .query_row(
                        "SELECT id, created_at, data FROM timeline_items
                         WHERE agent_id=?1 AND id=?2 AND kind='user_message'",
                        [&agent_id, &item],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)),
                    )
                    .optional()?,
                None => c
                    .query_row(
                        "SELECT id, created_at, data FROM timeline_items
                         WHERE agent_id=?1 AND kind='user_message' AND retired_by IS NULL
                         ORDER BY idx DESC LIMIT 1",
                        [&agent_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)),
                    )
                    .optional()?,
            };
            Ok(row)
        })
        .await
        .map_err(internal)?;
    Ok(row.map(|(id, at, data): (String, i64, String)| {
        (id, at, serde_json::from_str(&data).unwrap_or(Value::Null))
    }))
}

pub(crate) fn register(reg: &mut Registry, agents: Arc<Agents>) {
    reg.capability(CAPABILITY);
    reg.method(
        "agent.origin",
        MethodOpts::agent(
            "Who sent a user message: the device (name, kind, platform, app version), or the schedule or agent. Default: the calling agent's latest user message",
        ).permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: OriginParams| {
            let a = agents.clone();
            async move {
                let id = match (p.agent_id, &req.caller) {
                    (Some(id), _) => id,
                    (None, Caller::Agent { agent_id, .. }) => agent_id.clone(),
                    (None, _) => return Err(ApiError::bad_request("agent_id is required")),
                };
                scoped(&req.ctx, &a, &req.caller, &id).await?;
                let wanted = p.message_id.clone();
                let (message_id, sent_at, data) = user_message(&req.ctx, &id, p.message_id)
                    .await?
                    .ok_or_else(|| {
                        ApiError::not_found(match wanted {
                            Some(m) => format!("agent {id} has no user message {m}"),
                            None => format!("agent {id} has no user message"),
                        })
                    })?;
                ApiResult::<OriginResult>::Ok(result(message_id, sent_at, &data))
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_recorded_device_is_returned_with_its_route() {
        let data = json!({"text": "hi", "origin": {
            "kind": "device", "client_id": "cid_1", "via_host": "hst_m2",
            "device": {"name": "Mo's iPhone", "kind": "ios", "platform": "ios", "app_version": "0.20.0"},
        }});
        let r = result("itm_1".into(), 5, &data);
        assert_eq!(r.kind, "device");
        assert_eq!(
            r.device.as_ref().map(|d| &d["name"]),
            Some(&json!("Mo's iPhone"))
        );
        assert_eq!(r.via_host.as_deref(), Some("hst_m2"));
        assert_eq!(r.client_id.as_deref(), Some("cid_1"));
        assert_eq!(r.reason, None);
    }

    #[test]
    fn an_unknown_device_and_an_item_from_before_origins_read_unknown() -> serde_json::Result<()> {
        for data in [
            json!({"text": "hi", "origin": {"kind": "device", "client_id": "cid_old"}}),
            json!({"text": "hi", "sender": "owner"}),
        ] {
            let v = serde_json::to_value(result("itm_1".into(), 5, &data))?;
            assert_eq!(v["kind"], "device");
            assert_eq!(v["device"], Value::Null);
            assert!(v.as_object().is_some_and(|o| o.contains_key("device")));
            assert_eq!(v["reason"], "unknown device");
        }
        Ok(())
    }

    #[test]
    fn schedule_and_agent_senders_name_their_source() -> serde_json::Result<()> {
        let s = result(
            "itm_1".into(),
            5,
            &json!({"origin": {"kind": "schedule", "source_id": "sch_1"}}),
        );
        let v = serde_json::to_value(&s)?;
        assert_eq!(v["kind"], "schedule");
        assert_eq!(v["source_id"], "sch_1");
        assert!(v.get("device").is_none());
        // An item from before origins: `from_agent` still names the sender.
        let a = result("itm_2".into(), 5, &json!({"from_agent": "hst_1/agt_1"}));
        assert_eq!(a.kind, "agent");
        assert_eq!(a.source_id.as_deref(), Some("hst_1/agt_1"));
        Ok(())
    }
}
