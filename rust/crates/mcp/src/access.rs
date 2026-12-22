//! External credentials are valid only on MCP HTTP routes. Management RPCs
//! stay on the authenticated client connection and never become tools.
use super::{oauth, store};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use paseo_core::registry::{Caller, Method, Req};
use paseo_core::{ApiError, ApiResult, Ctx, MethodOpts, Permission, Registry};
use serde_json::{Value, json};

pub fn register(reg: &mut Registry) {
    use Permission::{AccessManage, DaemonRead};
    reg.capability("mcp_server");
    reg.capability("mcp_server_oauth");
    for (name, permission, doc) in [
        (
            "mcp_server.get_status",
            DaemonRead,
            "External MCP endpoint and authentication settings",
        ),
        (
            "mcp_server.configure",
            AccessManage,
            "Update external MCP settings",
        ),
        (
            "mcp_server.access.list",
            AccessManage,
            "List MCP credentials and pending approvals",
        ),
        (
            "mcp_server.tokens.create",
            AccessManage,
            "Issue one app a bearer token",
        ),
        (
            "mcp_server.credentials.revoke",
            AccessManage,
            "Revoke an external MCP credential",
        ),
        (
            "mcp_server.approvals.decide",
            AccessManage,
            "Approve or deny an MCP sign-in",
        ),
        (
            "mcp_server.approval_codes.create",
            AccessManage,
            "Create a single-use MCP approval code",
        ),
    ] {
        reg.method(
            name,
            MethodOpts::client(doc).permission(permission),
            move |req, p: Value| dispatch(name, req, p),
        );
    }
}

async fn dispatch(name: &str, req: Req, p: Value) -> ApiResult<Value> {
    let ctx = &req.ctx;
    let caller = &req.caller;
    if name == "mcp_server.get_status" {
        return Ok(json!({"status":store::status(ctx).await?}));
    }
    // A workspace/path restriction cannot be encoded in a bearer grant.
    if ctx.has_session_scope() {
        return Err(ApiError::forbidden(
            "MCP access needs an unrestricted session",
        ));
    }
    match name {
        "mcp_server.configure" => {
            let status = store::configure(ctx, caller, p).await?;
            if status["enabled"] != true || status["auth"]["oauth"] != true {
                oauth::clear(ctx);
            }
            Ok(json!({"status":status}))
        }
        "mcp_server.access.list" => Ok(
            json!({"credentials":store::list(ctx).await?,"approvals":oauth::approvals(ctx).await}),
        ),
        "mcp_server.tokens.create" => store::create(ctx, caller, p).await,
        "mcp_server.credentials.revoke" => store::revoke(ctx, p).await,
        "mcp_server.approvals.decide" => oauth::decide(ctx, caller, p).await,
        "mcp_server.approval_codes.create" => oauth::create_code(ctx, caller, p).await,
        _ => Err(ApiError::bad_request("unknown MCP operation")),
    }
}

pub struct Identity {
    pub caller: Caller,
    external: bool,
}

impl Identity {
    pub fn exposes(&self, m: &Method) -> bool {
        if !m.opts.mcp {
            return false;
        }
        if !self.external {
            return true;
        }
        let Some(permission) = m.opts.permission else {
            return false;
        };
        // Expose only top-level tools. A new agent-only tool must opt in here.
        let public = matches!(
            m.name.as_str(),
            "host.list"
                | "profiles.list"
                | "provider.list"
                | "agent.create"
                | "agent.list"
                | "agent.get"
                | "agent.prompt"
                | "agent.wait"
                | "agent.cancel"
                | "agent.archive"
                | "agent.rename"
                | "agent.delete"
                | "agent.timeline.get"
                | "agent.permissions"
                | "agent.steer"
                | "agent.permission.respond"
                | "agent.fork"
                | "agent.handoff"
                | "agent.rewind"
                | "agent.rewind.undo"
                | "workspace.list"
                | "workspace.inspect"
                | "workspace.create"
                | "workspace.archive"
                | "workspace.rename"
                | "workspace.update"
                | "terminal.create"
                | "terminal.list"
                | "terminal.input"
                | "terminal.kill"
                | "terminal.capture"
                | "script.list"
                | "script.start"
                | "script.stop"
                | "schedule.create"
                | "schedule.list"
                | "schedule.inspect"
                | "schedule.logs"
                | "schedule.pause"
                | "schedule.update"
                | "schedule.run_once"
                | "schedule.delete"
                | "forge.status"
                | "forge.pr.create"
                | "jj.bookmarks"
                | "jj.git.push"
                | "jj.log"
                | "jj.status"
        );
        public && self.caller.grants().is_some_and(|g| g.contains(permission))
    }
}

pub async fn authenticate(
    ctx: &Ctx,
    headers: &HeaderMap,
    external_only: bool,
) -> Result<Identity, Box<Response>> {
    if headers.contains_key(header::ORIGIN) {
        return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
        .and_then(|(scheme, t)| scheme.eq_ignore_ascii_case("Bearer").then_some(t.trim()));
    // Keep the existing RS agent and device route. A browser cookie must
    // never authenticate an MCP app, even when its own token is invalid.
    if !external_only && bearer.is_some_and(|t| !t.starts_with("pmcp_")) {
        let mut explicit = headers.clone();
        explicit.remove(header::COOKIE);
        if let Ok(caller) = paseo_core::server::authenticate(ctx, &explicit, None).await {
            return Ok(Identity {
                caller,
                external: false,
            });
        }
    }
    if let Some(token) = bearer
        && token.starts_with("pmcp_")
        && let Ok(caller) = store::authenticate(ctx, token).await
    {
        return Ok(Identity {
            caller,
            external: true,
        });
    }
    // Anonymous access is possible only if explicitly enabled with both
    // authentication switches off. In that mode TS ignores supplied tokens.
    if let Ok(caller) = store::anonymous(ctx).await {
        return Ok(Identity {
            caller,
            external: true,
        });
    }
    let mut challenge = HeaderValue::from_static("Bearer error=\"invalid_token\"");
    if let Ok(status) = store::status(ctx).await {
        if status["enabled"] != true
            && (external_only || bearer.is_some_and(|t| t.starts_with("pmcp_")))
        {
            return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
        }
        if status["enabled"] == true
            && status["auth"]["oauth"] == true
            && let Some(issuer) = oauth::issuer(ctx, headers, status["publicUrl"].as_str())
            && let Ok(h) = HeaderValue::from_str(&format!(
                "Bearer resource_metadata=\"{issuer}/.well-known/oauth-protected-resource\""
            ))
        {
            challenge = h;
        }
    }
    Err(Box::new(
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, challenge)],
        )
            .into_response(),
    ))
}
