//! Resource ceilings belong to one live connection, never the credential.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{ApiError, ApiResult, Ctx, Permission, PermissionSet};

pub(crate) type LiveScope = watch::Sender<Option<Arc<SessionScope>>>;

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionScope {
    #[serde(
        default,
        deserialize_with = "dimension",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub project_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "dimension",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub workspace_ids: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "dimension",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub path_prefixes: Option<Vec<String>>,
}

// A missing dimension is unrestricted. An explicit null is malformed.
fn dimension<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    let mut values = Vec::<String>::deserialize(d)?;
    if values.iter().any(String::is_empty) {
        return Err(serde::de::Error::custom("empty scope entry"));
    }
    let mut seen = HashSet::new();
    values.retain(|v| seen.insert(v.clone()));
    Ok(Some(values))
}

// Resolve symlinks through the deepest existing ancestor, including for a
// prefix whose final directory doesn't exist yet.
fn normalize(raw: &str) -> ApiResult<PathBuf> {
    let mut path = std::path::absolute(crate::services::expand_home(Path::new(raw)))
        .map_err(|e| ApiError::from_io(&e))?;
    let mut tail = Vec::new();
    loop {
        match path.canonicalize() {
            Ok(mut p) => {
                for part in tail.into_iter().rev() {
                    p.push(part);
                }
                return Ok(p);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound && path.symlink_metadata().is_err() =>
            {
                let Some(name) = path.file_name() else {
                    return Err(ApiError::bad_request("Invalid scope path"));
                };
                tail.push(name.to_owned());
                path.pop();
            }
            Err(e) => return Err(ApiError::from_io(&e)),
        }
    }
}

fn within(next: &Option<Vec<String>>, old: &Option<Vec<String>>, paths: bool) -> bool {
    old.as_ref().is_none_or(|old| {
        next.as_ref().is_some_and(|new| {
            new.iter().all(|v| {
                if paths {
                    old.iter().any(|root| Path::new(v).starts_with(root))
                } else {
                    old.contains(v)
                }
            })
        })
    })
}

impl SessionScope {
    pub(super) fn normalize(&mut self) -> ApiResult<()> {
        if let Some(prefixes) = &mut self.path_prefixes {
            let mut paths = prefixes
                .iter()
                .map(|s| normalize(s))
                .collect::<ApiResult<Vec<_>>>()?;
            paths.sort();
            prefixes.clear();
            for p in paths {
                if !prefixes.iter().any(|root| p.starts_with(root)) {
                    prefixes.push(
                        p.into_os_string()
                            .into_string()
                            .map_err(|_| ApiError::bad_request("Invalid scope path"))?,
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn narrows(&self, previous: &Self) -> bool {
        within(&self.project_ids, &previous.project_ids, false)
            && within(&self.workspace_ids, &previous.workspace_ids, false)
            && within(&self.path_prefixes, &previous.path_prefixes, true)
    }

    pub(crate) fn ceiling(&self) -> PermissionSet {
        use Permission::*;
        if [&self.workspace_ids, &self.project_ids, &self.path_prefixes]
            .iter()
            .any(|d| d.as_ref().is_some_and(Vec::is_empty))
        {
            PermissionSet::of(&[DaemonRead, DaemonManage, TunnelManage, AccessManage])
        } else {
            PermissionSet::ALL
        }
    }

    pub(crate) fn unrestricted(permission: Option<Permission>) -> bool {
        matches!(
            permission,
            Some(
                Permission::DaemonRead
                    | Permission::DaemonManage
                    | Permission::AccessManage
                    | Permission::TunnelManage
            )
        )
    }

    // Resolve the authoritative workspace before dispatch. In particular an
    // agent call cannot supply its own workspace_id, and the holder receives
    // ordinary grants without the socket's resource ceiling.
    pub(crate) async fn check_call(
        &self,
        ctx: &Ctx,
        name: &str,
        permission: Option<Permission>,
        params: &Value,
    ) -> ApiResult<()> {
        let denied = || ApiError::forbidden(format!("{name} outside session scope"));
        let field = |key: &str| {
            params[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(denied)
        };
        let agent;
        let workspace = match name {
            "workspace.list" | "project.list" | "agent.list" | "terminal.list" | "agent.get" => {
                return Ok(());
            }
            "workspace.get" | "workspace.open" | "workspace.update" | "workspace.hidden.set" => {
                field("id")?
            }
            "project.config" => field("workspace_id")?,
            // resolve_file_target checks the final workspace, including for
            // absolute paths and cwd-relative targets in nested workspaces.
            "file.read"
            | "file.write"
            | "file.list"
            | "file.search"
            | "file.download"
            | "file.download_token" => return Ok(()),
            "agent.prompt"
            | "agent.steer"
            | "agent.queue_prompt"
            | "agent.timeline.get"
            | "agent.timeline.page"
            | "agent.wait"
            | "agent.permissions"
            | "agent.interrupt" => {
                agent = agent_of(ctx, field("id")?).await.ok_or_else(denied)?;
                &agent.workspace_id
            }
            // The reports themselves are the host's, but an agent's are chosen by its login.
            "usage.list" if !params["agent_id"].is_null() => {
                agent = agent_of(ctx, field("agent_id")?).await.ok_or_else(denied)?;
                &agent.workspace_id
            }
            _ if Self::unrestricted(permission) => return Ok(()),
            // New resource methods must declare how to resolve their target.
            _ => return Err(denied()),
        };
        if workspace.is_empty() || !self.allows_workspace(ctx, workspace).await {
            return Err(denied());
        }
        Ok(())
    }

    pub(crate) async fn filter_result(
        &self,
        ctx: &Ctx,
        name: &str,
        out: &mut Value,
    ) -> ApiResult<()> {
        let denied = || ApiError::forbidden(format!("{name} outside session scope"));
        if name == "agent.get" {
            let ws = out["workspace_id"].as_str().ok_or_else(denied)?;
            if !self.allows_workspace(ctx, ws).await {
                return Err(denied());
            }
        }
        if !matches!(name, "agent.list" | "terminal.list" | "project.list") {
            return Ok(());
        }
        let rows = out.as_array_mut().ok_or_else(denied)?;
        let mut allowed = HashSet::new();
        if name == "project.list" {
            if let Some(ids) = &self.workspace_ids {
                for id in ids {
                    if let Ok(ws) = ctx.workspace(id).await {
                        allowed.insert(ws.project_id);
                    }
                }
            }
            rows.retain(|row| {
                let Some(id) = row["id"].as_str() else {
                    return false;
                };
                self.project_ids
                    .as_ref()
                    .is_none_or(|ids| ids.iter().any(|p| p == id))
                    && (self.workspace_ids.is_none() || allowed.contains(id))
                    && self.allows_path(row["path"].as_str())
            });
        } else {
            // A holder may have served the list without this socket's scope.
            for row in rows.iter() {
                if let Some(id) = row["workspace_id"].as_str()
                    && !allowed.contains(id)
                    && self.allows_workspace(ctx, id).await
                {
                    allowed.insert(id.to_owned());
                }
            }
            rows.retain(|row| {
                row["workspace_id"]
                    .as_str()
                    .is_some_and(|id| allowed.contains(id))
            });
        }
        Ok(())
    }

    fn allows_path(&self, path: Option<&str>) -> bool {
        self.path_prefixes.as_ref().is_none_or(|roots| {
            path.is_some_and(|s| normalize(s).is_ok_and(|p| roots.iter().any(|r| p.starts_with(r))))
        })
    }

    pub(crate) async fn allows_workspace(&self, ctx: &Ctx, id: &str) -> bool {
        if self
            .workspace_ids
            .as_ref()
            .is_some_and(|ids| !ids.iter().any(|s| s == id))
        {
            return false;
        }
        if self.project_ids.is_none() && self.path_prefixes.is_none() {
            return true;
        }
        let Ok(ws) = ctx.workspace(id).await else {
            return false;
        };
        self.project_ids
            .as_ref()
            .is_none_or(|ids| ids.contains(&ws.project_id))
            && self.allows_path(Some(&ws.path))
    }
}

/// The agent, with the daemon's own authority: the caller checks its workspace.
async fn agent_of(ctx: &Ctx, id: &str) -> Option<crate::agent_api::AgentView> {
    Box::pin(ctx.call_internal("agent.get", json!({"id": id})))
        .await
        .ok()
}
