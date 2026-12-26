use std::future::Future;

use async_trait::async_trait;
use paseo_agents::holder::{CallClient, LeaseExpired, RemoteMethod};
use paseo_core::{Caller, Method, ScopeProvider, SubReq, Topic};

use super::*;

impl Front {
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

fn opts(remote: &RemoteMethod) -> MethodOpts {
    MethodOpts {
        perm: remote.perm,
        permission: remote.permission,
        doc: Box::leak(remote.doc.clone().into_boxed_str()),
        mcp: remote.mcp,
        ordered: remote.ordered,
    }
}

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
