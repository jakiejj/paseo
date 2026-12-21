//! Agent methods and topics the holder serves and this front has no route
//! of its own for. Each runs in the holder's registry for the caller this
//! daemon authenticated, so the in-process handlers apply their own scope,
//! lineage and permission rules.

use std::future::Future;

use async_trait::async_trait;
use paseo_agents::holder::{CallClient, LeaseExpired, RemoteMethod};
use paseo_core::{Caller, Method, Perm, ScopeProvider, SubReq, Topic};

use super::*;

impl Front {
    /// Run `f` with a call client, renewing the controller lease once when
    /// the holder dropped it after losing the controller socket.
    async fn with_client<T, F, Fut>(&self, f: F) -> ApiResult<T>
    where
        F: Fn(CallClient) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let client = self
            .controller()
            .await?
            .call_client(false)
            .await
            .map_err(holder_error)?;
        match f(client).await {
            Err(e) if e.is::<LeaseExpired>() => {
                let client = self
                    .controller()
                    .await?
                    .call_client(true)
                    .await
                    .map_err(holder_error)?;
                f(client).await.map_err(holder_error)
            }
            result => result.map_err(holder_error),
        }
    }

    pub(super) async fn forward(
        &self,
        method: String,
        params: Value,
        caller: Caller,
    ) -> ApiResult<Value> {
        self.with_client(|client| {
            let (method, params, caller) = (method.clone(), params.clone(), caller.clone());
            async move { client.call(&method, params, &caller).await }
        })
        .await
    }

    async fn forward_topic(
        &self,
        req: SubReq,
        topic: String,
    ) -> ApiResult<paseo_core::Subscription> {
        self.with_client(|client| {
            let (topic, params, caller) = (topic.clone(), req.params.clone(), req.caller.clone());
            async move { client.subscribe(&topic, params, req.from, &caller).await }
        })
        .await
    }

    /// Register every holder method and topic this front has no route for.
    pub(super) fn register_forwarded(self: &Arc<Self>, reg: &mut Registry) {
        for remote in &self.methods {
            if remote.topic {
                if !reg.topics.contains_key(&remote.name) {
                    for cap in &remote.topic_capabilities {
                        reg.capability(cap);
                    }
                    let topic = self.forwarded_topic(remote);
                    reg.topics.insert(remote.name.clone(), topic);
                }
            } else if !reg.methods.contains_key(&remote.name) {
                let method = self.forwarded_method(remote);
                reg.methods.insert(remote.name.clone(), method);
            }
        }
        // The holder's method table carries no capabilities: advertise each
        // one the in-process runtime would, once its methods are forwarded.
        for (cap, methods) in paseo_agents::METHOD_CAPABILITIES {
            if methods.iter().all(|m| reg.methods.contains_key(*m)) {
                reg.capability(cap);
            }
        }
    }

    fn forwarded_method(self: &Arc<Self>, remote: &RemoteMethod) -> Method {
        let holder = self.clone();
        let name = remote.name.clone();
        Method {
            name: remote.name.clone(),
            opts: opts(remote),
            params_schema: remote.params.clone(),
            result_schema: remote.result.clone(),
            handler: Arc::new(move |req, params| {
                let (holder, name) = (holder.clone(), name.clone());
                Box::pin(async move { holder.forward(name, params, req.caller).await })
            }),
        }
    }

    fn forwarded_topic(self: &Arc<Self>, remote: &RemoteMethod) -> Topic {
        let holder = self.clone();
        let name = remote.name.clone();
        Topic {
            name: remote.name.clone(),
            opts: opts(remote),
            params_schema: remote.params.clone(),
            snapshot_schema: remote.snapshot.clone(),
            delta_schema: remote.delta.clone(),
            handler: Arc::new(move |req| {
                let (holder, name) = (holder.clone(), name.clone());
                Box::pin(async move { holder.forward_topic(req, name).await })
            }),
        }
    }
}

/// The holder's method table is read once per daemon process, at attach.
fn opts(remote: &RemoteMethod) -> MethodOpts {
    MethodOpts {
        perm: remote.perm,
        // COMPAT(holder-permissions): added in the Phase 2 permissions change,
        // remove after 2027-03-01. A holder that predates permissions declares
        // none: its agent methods need what every agent holds, its client-only
        // ones what only the owner holds today.
        permission: remote.permission.or(Some(match remote.perm {
            Perm::Agent => Permission::WorkspaceWrite,
            _ => Permission::DaemonManage,
        })),
        doc: Box::leak(remote.doc.clone().into_boxed_str()),
        mcp: remote.mcp,
        ordered: remote.ordered,
    }
}

/// The scope rule's agents half, answered by the holder: an agent owns a
/// workspace that holds one of its descendants. In-process, `paseo-agents`
/// installs it beside the workspaces half.
pub(crate) struct HolderScope(pub Arc<Front>);

#[async_trait]
impl ScopeProvider for HolderScope {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        let owns = self
            .0
            .with_client(|client| async move { client.owns(agent, workspace_id).await })
            .await;
        owns.unwrap_or_else(|e| {
            tracing::warn!("agent holder scope: {}", e.message);
            false
        })
    }
}
