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
