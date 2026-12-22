//! Operations that need the workspace owner's registry. The runtime supplies
//! the agent's own placement, never a method name or an arbitrary jj operation.
use paseo_core::{ApiResult, Ctx, internal, project_config::ProjectConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Serialize, Deserialize)]
pub(super) enum Host {
    Autoname {
        id: String,
        agent: String,
        text: String,
    },
    RestoreTurnFiles {
        workspace_id: String,
        agent_id: String,
        rev: u64,
    },
    ProjectConfig {
        workspace_id: String,
    },
}

impl Host {
    pub(super) async fn run(self, ctx: &Ctx) -> ApiResult<Value> {
        #[cfg(unix)]
        if let Some(host) = ctx.services.get::<super::holder::HostChannel>() {
            return host.call(self).await;
        }
        self.local(ctx).await
    }

    pub(super) async fn local(self, ctx: &Ctx) -> ApiResult<Value> {
        match self {
            Self::Autoname { id, agent, text } => {
                ctx.call_internal(
                    "workspace.autoname",
                    json!({ "id": id, "agent": agent, "text": text }),
                )
                .await
            }
            Self::RestoreTurnFiles {
                workspace_id,
                agent_id,
                rev,
            } => crate::seed::restore_turn_files(ctx, &workspace_id, &agent_id, rev)
                .await
                .map(Value::String),
            Self::ProjectConfig { workspace_id } => {
                serde_json::to_value(ctx.project_config(&workspace_id).await?).map_err(internal)
            }
        }
    }
}

pub(super) async fn project_config(ctx: &Ctx, workspace_id: &str) -> ApiResult<ProjectConfig> {
    #[cfg(unix)]
    if let Some(host) = ctx.services.get::<super::holder::HostChannel>() {
        let value = host
            .call(Host::ProjectConfig {
                workspace_id: workspace_id.to_owned(),
            })
            .await?;
        return serde_json::from_value(value).map_err(internal);
    }
    ctx.project_config(workspace_id).await
}

/// Requests that need the daemon's cluster or workspace registry. Only
/// lineage and mode checks read as the daemon. Return only the checked fields.
#[derive(Serialize, Deserialize)]
pub(crate) enum Route {
    ObserveSubscriptions {
        host: String,
        params: Value,
    },
    Notice {
        host: String,
        params: Value,
    },
    Parent {
        host: String,
        id: String,
    },
    CallerMode {
        caller: paseo_core::Caller,
    },
    Timeline {
        caller: paseo_core::Caller,
        host: String,
        params: Value,
    },
    Handoff {
        caller: paseo_core::Caller,
        host: String,
        params: Value,
    },
    ForkWorkspace {
        caller: paseo_core::Caller,
        project_id: String,
        base: String,
        workspace: String,
    },
}

impl Route {
    pub(crate) async fn run(self, ctx: &Ctx) -> ApiResult<Value> {
        #[cfg(unix)]
        if let Some(channel) = ctx.services.get::<super::holder::RouteChannel>() {
            return channel.call(self).await;
        }
        self.local(ctx).await
    }

    pub(super) async fn local(self, ctx: &Ctx) -> ApiResult<Value> {
        use paseo_core::Caller;
        match self {
            Self::ObserveSubscriptions { host, params } => {
                ctx.call(
                    &Caller::Internal,
                    Some(&host),
                    "agent.subscription.observe",
                    params,
                )
                .await
            }
            Self::Notice { host, params } => {
                ctx.call(&Caller::Internal, Some(&host), "agent.notice", params)
                    .await
            }
            Self::Parent { host, id } => {
                let agent = ctx
                    .call(
                        &Caller::Internal,
                        Some(&host),
                        "agent.get",
                        json!({ "id": id }),
                    )
                    .await?;
                Ok(agent["parent"].clone())
            }
            Self::CallerMode { caller } => {
                let Caller::Agent { host, agent_id, .. } = &caller else {
                    return Err(paseo_core::ApiError::forbidden("expected an agent caller"));
                };
                // A peer cannot originate a call as another host's agent.
                // Verify the authenticated caller on its own host.
                let agent: paseo_protocol::types::Agent = serde_json::from_value(
                    ctx.call(
                        &Caller::Internal,
                        Some(host),
                        "agent.get",
                        json!({"id": agent_id}),
                    )
                    .await?,
                )
                .map_err(internal)?;
                Ok(json!((agent.provider, agent.mode)))
            }
            Self::Timeline {
                caller,
                host,
                params,
            } => {
                ctx.call(&caller, Some(&host), "agent.timeline.page", params)
                    .await
            }
            Self::Handoff {
                caller,
                host,
                params,
            } => ctx.call(&caller, Some(&host), "agent.create", params).await,
            Self::ForkWorkspace {
                caller,
                project_id,
                base,
                workspace,
            } => {
                ctx.call(
                    &caller,
                    None,
                    "workspace.create",
                    json!({
                        "project_id": project_id, "on": base, "from_workspace": workspace
                    }),
                )
                .await
            }
        }
    }
}
