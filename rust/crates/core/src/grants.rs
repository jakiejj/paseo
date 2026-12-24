//! Permission grants: the user lets one agent answer permission requests for
//! agents the user names, until the granted agent is archived or deleted.
//! Without a grant only clients answer permission requests.
//!
//! A grant lives on the granted agent's host, in `kv` under [`KEY`]. A host
//! answering a permission request for an agent caller asks the caller's host
//! with `permission.grant.check` ([`allows`]).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::Permission;
use crate::agent_api::AgentApi as _;
use crate::ids::{new_id, now_ms};
use crate::registry::{Caller, MethodOpts, Registry, Req, agent_ref};
use crate::{ApiError, ApiResult, Ctx, internal};

const KEY: &str = "grants.permission";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PermissionGrant {
    /// `pgr_…`, on the granted agent's host.
    pub id: String,
    /// The granted agent, `<host>/<agent id>`.
    pub agent: String,
    /// The agents whose permission requests it may answer, `<host>/<agent id>`.
    pub targets: Vec<String>,
    pub created_at: i64,
}

#[derive(Deserialize, JsonSchema)]
struct CreateParams {
    /// The agent to grant, an id on the host called or `<host>/<agent id>`.
    agent: String,
    /// Agents whose permission requests it may answer, ids on the host called
    /// or `<host>/<agent id>`.
    targets: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ListParams {
    /// Only this agent's grants.
    #[serde(default)]
    agent: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct RevokeParams {
    id: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct CheckParams {
    agent: String,
    target: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct CheckResult {
    allowed: bool,
}

fn qualify(host: &str, agent: &str) -> String {
    let agent = agent.trim();
    if agent.contains('/') {
        agent.to_string()
    } else {
        agent_ref(host, agent)
    }
}

async fn load(ctx: &Ctx) -> ApiResult<Vec<PermissionGrant>> {
    match ctx.db.kv_get(KEY).await.map_err(internal)? {
        Some(v) => serde_json::from_str(&v).map_err(internal),
        None => Ok(vec![]),
    }
}

async fn save(ctx: &Ctx, grants: &[PermissionGrant]) -> ApiResult<()> {
    let v = serde_json::to_string(grants).map_err(internal)?;
    ctx.db.kv_set(KEY, v).await.map_err(internal)
}

/// Whether the granted agent's session is still open: it exists and is not
/// archived.
async fn live(ctx: &Ctx, agent: &str) -> bool {
    ctx.agent_get(&Caller::Internal, agent)
        .await
        .is_ok_and(|a| !a.archived)
}

/// This host's grants whose agent is still live; ended ones are dropped.
async fn current(ctx: &Ctx) -> ApiResult<Vec<PermissionGrant>> {
    let all = load(ctx).await?;
    let mut kept = Vec::with_capacity(all.len());
    for g in &all {
        if live(ctx, &g.agent).await {
            kept.push(g.clone());
        }
    }
    if kept.len() != all.len() {
        save(ctx, &kept).await?;
    }
    Ok(kept)
}

async fn create(req: Req, p: CreateParams) -> ApiResult<PermissionGrant> {
    let ctx = &req.ctx;
    let agent = qualify(&ctx.host_id, &p.agent);
    let targets: Vec<String> = p.targets.iter().map(|t| qualify(&ctx.host_id, t)).collect();
    let (host, _) = agent.split_once('/').unwrap_or_default();
    if !ctx.is_local_host(Some(host)) {
        let out = ctx
            .call(
                &req.caller,
                Some(host),
                "permission.grant.create",
                json!({"agent": agent, "targets": targets}),
            )
            .await?;
        return serde_json::from_value(out).map_err(internal);
    }
    if targets.is_empty() {
        return Err(ApiError::bad_request("name at least one target agent"));
    }
    if targets.contains(&agent) {
        return Err(ApiError::bad_request(
            "an agent cannot answer its own permission requests",
        ));
    }
    if !live(ctx, &agent).await {
        return Err(ApiError::not_found(format!(
            "agent {agent} is not live on this host"
        )));
    }
    let grant = PermissionGrant {
        id: new_id("pgr"),
        agent,
        targets,
        created_at: now_ms(),
    };
    let mut grants = current(ctx).await?;
    grants.push(grant.clone());
    save(ctx, &grants).await?;
    Ok(grant)
}

async fn list(req: Req, p: ListParams) -> ApiResult<Vec<PermissionGrant>> {
    let agent = p.agent.map(|a| qualify(&req.ctx.host_id, &a));
    let mut grants = current(&req.ctx).await?;
    if let Some(agent) = agent {
        grants.retain(|g| g.agent == agent);
    }
    Ok(grants)
}

async fn revoke(req: Req, p: RevokeParams) -> ApiResult<PermissionGrant> {
    let mut grants = load(&req.ctx).await?;
    let i = grants
        .iter()
        .position(|g| g.id == p.id)
        .ok_or_else(|| ApiError::not_found(format!("no grant {}", p.id)))?;
    let gone = grants.remove(i);
    save(&req.ctx, &grants).await?;
    Ok(gone)
}

async fn check(req: Req, p: CheckParams) -> ApiResult<CheckResult> {
    let grants = current(&req.ctx).await?;
    let allowed = grants
        .iter()
        .any(|g| g.agent == p.agent && g.targets.contains(&p.target));
    Ok(CheckResult { allowed })
}

/// Prefix of a request id that asks a person about this host itself (turning
/// its relay on). No grant covers one, and `agent.permission.respond` refuses
/// it from everyone: outside MCP apps can call that as their device. Only
/// `agent.permission.decide`, which no tool reaches, answers it.
pub const HOST_APPROVAL: &str = "hostperm";

pub fn is_host_approval(request_id: &str) -> bool {
    request_id
        .strip_prefix(HOST_APPROVAL)
        .is_some_and(|rest| rest.starts_with('_'))
}

/// Whether `caller` may answer permission requests for `target` (an id on
/// this host): clients always; an agent never for itself, otherwise only with
/// a live grant naming `target`.
pub async fn check_answer(
    ctx: &Ctx,
    caller: &Caller,
    target: &str,
    request_id: &str,
) -> ApiResult<()> {
    if is_host_approval(request_id) {
        return Err(ApiError::forbidden(
            "only a person can answer this request, in the Paseo app",
        ));
    }
    let Caller::Agent { host, agent_id, .. } = caller else {
        return Ok(());
    };
    let me = agent_ref(host, agent_id);
    let target = agent_ref(&ctx.host_id, target);
    if me == target {
        return Err(ApiError::forbidden(
            "an agent cannot answer its own permission requests",
        ));
    }
    let out = ctx
        .call(
            &Caller::Internal,
            Some(host),
            "permission.grant.check",
            serde_json::to_value(CheckParams {
                agent: me.clone(),
                target: target.clone(),
            })
            .map_err(internal)?,
        )
        .await?;
    let r: CheckResult = serde_json::from_value(out).map_err(internal)?;
    if r.allowed {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!(
            "agent {me} may not answer permission requests for {target}: the user grants that in the app"
        )))
    }
}

/// Advertised in `welcome` so clients show the grant controls only on hosts
/// that serve `permission.grant.*`.
pub const CAPABILITY: &str = "permission_grants";

pub(crate) fn register(reg: &mut Registry) {
    reg.capability(CAPABILITY);
    reg.method(
        "permission.grant.create",
        MethodOpts::client(
            "Let an agent answer permission requests for the named agents until it is archived",
        )
        .permission(Permission::WorkspaceWrite),
        create,
    );
    reg.method(
        "permission.grant.list",
        MethodOpts::client("Live permission grants of agents on this host")
            .permission(Permission::WorkspaceRead),
        list,
    );
    reg.method(
        "permission.grant.revoke",
        MethodOpts::client("Revoke a permission grant").permission(Permission::WorkspaceWrite),
        revoke,
    );
    reg.method(
        "permission.grant.check",
        MethodOpts::internal("Whether an agent on this host holds a live grant for a target"),
        check,
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    #[derive(Deserialize, JsonSchema)]
    struct IdParams {
        id: String,
    }

    /// Agents `agt_a`, `agt_b` and `agt_c` on this host; ids in `archived`
    /// read as archived.
    fn fixture() -> anyhow::Result<(Ctx, Arc<Mutex<HashSet<String>>>)> {
        let ctx = Ctx::with_db(Config::default(), Db::open_in_memory()?)?;
        let archived = Arc::new(Mutex::new(HashSet::new()));
        let seen = archived.clone();
        let mut reg = ctx.new_registry();
        reg.method(
            "agent.get",
            MethodOpts::agent("test").permission(Permission::WorkspaceRead),
            move |_req, p: IdParams| {
                let known = ["agt_a", "agt_b", "agt_c"].contains(&p.id.as_str());
                let gone = crate::lock(&seen).contains(&p.id);
                async move {
                    if !known {
                        return Err(ApiError::not_found(format!("no agent {}", p.id)));
                    }
                    Ok(json!({"id": p.id, "archived": gone}))
                }
            },
        );
        ctx.install_registry(reg);
        Ok((ctx, archived))
    }

    fn client() -> Caller {
        Caller::client("phone")
    }

    fn agent(ctx: &Ctx, id: &str) -> Caller {
        Caller::Agent {
            name: format!("agent:{id}"),
            agent_id: id.into(),
            workspace_id: "wks_1".into(),
            host: ctx.host_id.clone(),
            account_id: None,
            grants: None,
        }
    }

    async fn call(ctx: &Ctx, caller: &Caller, method: &str, params: Value) -> ApiResult<Value> {
        ctx.call_local(caller.clone(), method, params, None, None)
            .await
    }

    fn forbidden(r: ApiResult<()>) -> bool {
        r.err().is_some_and(|e| e.code == "forbidden")
    }

    #[tokio::test]
    async fn grants_let_an_agent_answer_only_for_named_agents_while_live() -> anyhow::Result<()> {
        let (ctx, archived) = fixture()?;
        let a = agent(&ctx, "agt_a");

        // Without a grant an agent answers nobody's permissions; clients do.
        assert!(forbidden(check_answer(&ctx, &a, "agt_b", "perm_1").await));
        check_answer(&ctx, &client(), "agt_b", "perm_1").await?;
        assert!(forbidden(
            check_answer(&ctx, &client(), "agt_b", "hostperm_1").await
        ));

        // Only clients grant.
        let denied = call(
            &ctx,
            &a,
            "permission.grant.create",
            json!({"agent": "agt_a", "targets": ["agt_b"]}),
        )
        .await;
        assert!(denied.is_err());
        let grant = call(
            &ctx,
            &client(),
            "permission.grant.create",
            json!({"agent": "agt_a", "targets": ["agt_b"]}),
        )
        .await?;
        assert_eq!(grant["agent"], format!("{}/agt_a", ctx.host_id));

        // The grant covers the named agent only, never the agent itself.
        check_answer(&ctx, &a, "agt_b", "perm_1").await?;
        assert!(forbidden(check_answer(&ctx, &a, "agt_c", "perm_1").await));
        assert!(forbidden(check_answer(&ctx, &a, "agt_a", "perm_1").await));
        assert!(forbidden(
            check_answer(&ctx, &agent(&ctx, "agt_c"), "agt_b", "perm_1").await
        ));

        // Revoked, it stops.
        call(
            &ctx,
            &client(),
            "permission.grant.revoke",
            json!({"id": grant["id"]}),
        )
        .await?;
        assert!(forbidden(check_answer(&ctx, &a, "agt_b", "perm_1").await));

        // It ends with the granted agent's session.
        call(
            &ctx,
            &client(),
            "permission.grant.create",
            json!({"agent": "agt_a", "targets": ["agt_b"]}),
        )
        .await?;
        check_answer(&ctx, &a, "agt_b", "perm_1").await?;
        crate::lock(&archived).insert("agt_a".into());
        assert!(forbidden(check_answer(&ctx, &a, "agt_b", "perm_1").await));
        let listed = call(&ctx, &client(), "permission.grant.list", json!({})).await?;
        assert_eq!(listed, json!([]));
        Ok(())
    }
}
