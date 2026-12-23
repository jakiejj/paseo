//! A peer cannot originate a call as this host's agent. While an agent waits
//! for a remote seed or handoff, its own host can perform the specific nested
//! operation on its behalf. Keep the caller and destination here, off the wire.

use std::collections::HashMap;
use std::sync::Mutex;

use paseo_core::{ApiError, ApiResult, Caller, Router, ids, lock, origin};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Cluster;

#[derive(Default)]
pub(crate) struct Pending(Mutex<HashMap<String, Grant>>);

struct Grant {
    peer: String,
    caller: Caller,
    origin: Option<origin::MessageOrigin>,
    target: String,
    operation: Operation,
}

enum Operation {
    Page {
        agent: String,
    },
    Handoff {
        source: String,
        workspace: String,
        request: Value,
    },
}

pub(crate) struct Active<'a> {
    pending: &'a Pending,
    pub id: String,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        lock(&self.pending.0).remove(&self.id);
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Callback {
    id: String,
    method: String,
    target: String,
    params: Value,
}

fn refused() -> ApiError {
    ApiError::forbidden("no matching in-flight agent operation")
}

pub(crate) async fn callback(
    c: &Cluster,
    owner: &str,
    host: &str,
    method: &str,
    params: Value,
) -> ApiResult<Value> {
    let request = Callback {
        id: origin::dispatch_id().ok_or_else(refused)?,
        method: method.into(),
        target: c.resolve_host(host),
        params,
    };
    c.forward_call(
        owner,
        Caller::Peer {
            host: c.me().into(),
        },
        "cluster.agent_callback",
        json!(request),
        0,
    )
    .await
}

impl Pending {
    pub fn begin(
        &self,
        c: &Cluster,
        caller: &Caller,
        peer: &str,
        method: &str,
        params: &Value,
    ) -> Option<Active<'_>> {
        let (target, operation) = match method {
            "agent.create" => {
                let (host, id) = params["seed"]["agent"].as_str()?.trim().split_once('/')?;
                (c.resolve_host(host), Operation::Page { agent: id.into() })
            }
            "agent.handoff" => {
                let to = &params["to"];
                (
                    c.resolve_host(to["host"].as_str()?),
                    Operation::Handoff {
                        source: format!("{peer}/{}", params["id"].as_str()?),
                        workspace: to["workspace_id"].as_str()?.into(),
                        request: params.clone(),
                    },
                )
            }
            _ => return None,
        };
        Some(self.insert(Grant {
            peer: peer.into(),
            caller: caller.clone(),
            origin: origin::current(),
            target,
            operation,
        }))
    }

    fn insert(&self, grant: Grant) -> Active<'_> {
        let id = ids::secret(24);
        lock(&self.0).insert(id.clone(), grant);
        Active { pending: self, id }
    }

    fn authorize(
        &self,
        peer: &str,
        callback: &Callback,
    ) -> ApiResult<(Caller, Option<origin::MessageOrigin>)> {
        let mut pending = lock(&self.0);
        let grant = pending.get(&callback.id).ok_or_else(refused)?;
        if grant.peer != peer || grant.target != callback.target {
            return Err(refused());
        }
        let p = &callback.params;
        let allowed = match &grant.operation {
            Operation::Page { agent } => {
                callback.method == "agent.timeline.page" && p["id"] == *agent
            }
            Operation::Handoff {
                source,
                workspace,
                request,
            } => {
                let to = &request["to"];
                callback.method == "agent.create"
                    && p["seed"]["agent"] == *source
                    && p["seed"]["up_to_rev"].is_null()
                    && p["seed"]["mode"] == request["mode"]
                    && p["workspace_id"] == *workspace
                    && (to["provider"].is_null() || p["provider"] == to["provider"])
                    && (to["model"].is_null() || p["model"] == to["model"])
                    && p["mode"] == to["agent_mode"]
                    && p["prompt"].as_str()
                        == request["prompt"].as_str().filter(|t| !t.trim().is_empty())
                    && p.as_object().is_some_and(|o| {
                        o.keys().all(|key| {
                            matches!(
                                key.as_str(),
                                "workspace_id"
                                    | "provider"
                                    | "title"
                                    | "seed"
                                    | "model"
                                    | "mode"
                                    | "options"
                                    | "parent"
                                    | "prompt"
                            )
                        })
                    })
            }
        };
        if !allowed {
            return Err(refused());
        }
        let identity = (grant.caller.clone(), grant.origin.clone());
        // Seed reads paginate. A handoff can start exactly one agent.
        if matches!(grant.operation, Operation::Handoff { .. }) {
            pending.remove(&callback.id);
        }
        Ok(identity)
    }

    pub async fn complete(&self, c: &Cluster, peer: &str, callback: Callback) -> ApiResult<Value> {
        let (caller, original) = self.authorize(peer, &callback)?;
        let call = c.ctx.call(
            &caller,
            Some(&callback.target),
            &callback.method,
            callback.params,
        );
        origin::scope(original, call).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(operation: Operation) -> Grant {
        Grant {
            peer: "source".into(),
            target: "destination".into(),
            caller: Caller::Agent {
                host: "origin".into(),
                name: "original".into(),
                agent_id: "parent".into(),
                workspace_id: "own".into(),
                account_id: None,
                grants: None,
            },
            origin: None,
            operation,
        }
    }

    #[test]
    fn nested_calls_are_bound_to_the_pending_operation() -> ApiResult<()> {
        let pending = Pending::default();
        let seed = pending.insert(grant(Operation::Page {
            agent: "child".into(),
        }));
        let mut callback = Callback {
            id: seed.id.clone(),
            target: "destination".into(),
            method: "agent.timeline.page".into(),
            params: json!({"id":"sibling"}),
        };
        assert!(pending.authorize("source", &callback).is_err());
        callback.params = json!({"id":"child"});
        assert!(pending.authorize("other", &callback).is_err());
        for _ in 0..2 {
            let (caller, _) = pending.authorize("source", &callback)?;
            assert_eq!(caller.agent_ref().as_deref(), Some("origin/parent"));
        }
        drop(seed);
        assert!(pending.authorize("source", &callback).is_err());

        let handoff = pending.insert(grant(Operation::Handoff {
            source: "source/child".into(),
            workspace: "chosen".into(),
            request: json!({"to":{"provider":"codex","agent_mode":"auto"}}),
        }));
        callback.id = handoff.id.clone();
        callback.params = json!({"seed":{"agent":"source/child"},"workspace_id":"chosen",
            "provider":"codex","mode":"auto"});
        assert!(pending.authorize("source", &callback).is_err());
        callback.method = "agent.create".into();
        callback.target = "wrong".into();
        assert!(pending.authorize("source", &callback).is_err());
        callback.target = "destination".into();
        for (key, value) in [
            ("workspace_id", json!("other")),
            ("seed", json!({"agent":"source/sibling"})),
            ("provider", json!("other")),
            ("mode", json!("full-access")),
            ("mode", json!(null)),
            ("caller", json!({"kind":"internal"})),
            ("prompt", json!("added")),
        ] {
            let mut changed = callback.params.clone();
            changed[key] = value;
            let original = std::mem::replace(&mut callback.params, changed);
            assert!(pending.authorize("source", &callback).is_err());
            callback.params = original;
        }
        let (caller, _) = pending.authorize("source", &callback)?;
        assert_eq!(caller.agent_ref().as_deref(), Some("origin/parent"));
        assert!(pending.authorize("source", &callback).is_err());
        Ok(())
    }
}
