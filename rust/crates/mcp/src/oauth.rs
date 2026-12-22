//! OAuth sign-in for the external MCP server. Only the client signing key and
//! issued credentials survive a restart. Browser and owner secrets are distinct.
mod protocol;
#[cfg(test)]
mod tests;

use crate::store;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, RawForm, RawQuery, Request as HttpRequest, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use paseo_core::{ApiError, ApiResult, Caller, Ctx, Permission};
use protocol::{Params, Request};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime as Time, format_description::well_known::Rfc3339};
use url::Url;

const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

pub(crate) fn issuer(ctx: &Ctx, headers: &HeaderMap, public_url: Option<&str>) -> Option<String> {
    let scheme = if ctx.config.server.https {
        "https"
    } else {
        "http"
    };
    let mut origins = vec![];
    if let Some(url) = public_url.and_then(|s| Url::parse(s).ok()) {
        origins.push(url.origin().ascii_serialization());
    }
    for addr in ctx.config.server.listen.addrs() {
        let Some((host, port)) = addr.rsplit_once(':') else {
            continue;
        };
        let host = host.to_ascii_lowercase();
        let wildcard = matches!(host.as_str(), "0.0.0.0" | "::" | "[::]");
        if wildcard || LOOPBACK.contains(&host.as_str()) || host == "::1" {
            origins.extend(LOOPBACK.map(|h| format!("{scheme}://{h}:{port}")));
        } else {
            origins.push(format!("{scheme}://{host}:{port}"));
        }
        if wildcard && let Ok(addrs) = if_addrs::get_if_addrs() {
            for addr in addrs {
                if let Ok(port) = port.parse::<u16>() {
                    origins.push(format!(
                        "{scheme}://{}",
                        std::net::SocketAddr::new(addr.ip(), port)
                    ));
                }
            }
        }
    }
    let read = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    for host in [
        read("x-forwarded-host").and_then(|s| s.split(',').next()),
        read("host"),
    ]
    .into_iter()
    .flatten()
    {
        for origin in &origins {
            if let Ok(url) = Url::parse(origin)
                && url[url::Position::BeforeHost..url::Position::AfterPort]
                    .eq_ignore_ascii_case(host.trim())
            {
                return Some(url.origin().ascii_serialization());
            }
        }
    }
    None
}

fn iso(t: Time) -> String {
    t.format(&Rfc3339).expect("UTC timestamp")
}

async fn signing_key(ctx: &Ctx) -> anyhow::Result<[u8; 32]> {
    fn read(c: &rusqlite::Connection) -> rusqlite::Result<Option<String>> {
        c.query_row(
            "SELECT signing_key FROM mcp_server_oauth_keys WHERE id=1",
            [],
            |row| row.get(0),
        )
        .optional()
    }

    ctx.db
        .call(|db| {
            let key = match read(db)? {
                Some(key) => key,
                None => {
                    db.execute(
                        "INSERT OR IGNORE INTO mcp_server_oauth_keys(id,signing_key,created_at)
                     VALUES(1,?1,?2)",
                        [B64.encode(rand::random::<[u8; 32]>()), iso(Time::now_utc())],
                    )?;
                    read(db)?.ok_or_else(|| anyhow::anyhow!("Missing signing key"))?
                }
            };
            B64.decode(key)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("Invalid signing key length"))
        })
        .await
}

struct Grant {
    caller: Caller,
    permissions: Value,
}
enum Outcome {
    Pending,
    Approved(Grant),
    Denied,
}
struct Waiting {
    id: String,
    key: String,
    verification: String,
    req: Request,
    created: Time,
    outcome: Outcome,
}
impl Waiting {
    fn expires(&self) -> Time {
        self.created + Duration::minutes(3)
    }
    fn public(&self) -> Value {
        json!({"id":self.id,"clientName":self.req.name,"redirectHost":self.req.host(),"verificationCode":self.verification,
            "createdAt":iso(self.created),"expiresAt":iso(self.expires())})
    }
}
struct ApprovalCode {
    digest: [u8; 32],
    expires: Time,
    grant: Grant,
}
struct AuthorizationCode {
    code: String,
    expires: Time,
    grant: Grant,
    req: Request,
}

#[derive(Default)]
struct SignIns {
    waiting: Vec<Waiting>,
    approvals: Vec<ApprovalCode>,
    codes: Vec<AuthorizationCode>,
}

fn digest(code: &str) -> [u8; 32] {
    let normalized: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            other => other,
        })
        .collect();
    Sha256::digest(normalized).into()
}

impl SignIns {
    fn prune(&mut self, now: Time) {
        self.waiting.retain(|w| w.expires() > now);
        self.approvals.retain(|a| a.expires > now);
        self.codes.retain(|c| c.expires > now);
    }
    fn create_code(&mut self, grant: Grant) -> ApiResult<Value> {
        if self.approvals.len() >= 10 {
            return Err(ApiError::conflict("At most 10 approval codes can be open."));
        }
        const ABC: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let mut code: String = rand::random::<[u8; 10]>()
            .iter()
            .map(|b| ABC[(b % 32) as usize] as char)
            .collect();
        code.insert(5, '-');
        let expires = Time::now_utc() + Duration::minutes(10);
        self.approvals.push(ApprovalCode {
            digest: digest(&code),
            expires,
            grant,
        });
        Ok(json!({"code":code,"expiresAt":iso(expires)}))
    }
    fn open(&mut self, req: Request) -> Response {
        if let Some(w) = self
            .waiting
            .iter()
            .find(|w| w.req == req && matches!(w.outcome, Outcome::Pending))
        {
            return redirect(&format!("/oauth/authorize/pending/{}", w.key));
        }
        if self.waiting.len() >= 20 {
            return code_page(
                &req,
                "Too many sign-ins are waiting. Use an approval code.",
                StatusCode::OK,
            );
        }
        let mut verification = format!("{:06}", rand::random_range(0..1_000_000));
        verification.insert(3, '-');
        let key = B64.encode(rand::random::<[u8; 32]>());
        let response = redirect(&format!("/oauth/authorize/pending/{key}"));
        self.waiting.push(Waiting {
            id: B64.encode(rand::random::<[u8; 12]>()),
            key,
            verification,
            req,
            created: Time::now_utc(),
            outcome: Outcome::Pending,
        });
        response
    }
    fn approve(&mut self, req: Request, grant: Grant) -> Response {
        let code = B64.encode(rand::random::<[u8; 32]>());
        let response = req.callback(Ok(&code));
        if self.codes.len() >= 100 {
            self.codes.remove(0);
        }
        self.codes.push(AuthorizationCode {
            code,
            req,
            grant,
            expires: Time::now_utc() + Duration::seconds(60),
        });
        response
    }
    fn redeem(&mut self, req: Request, code: &str) -> Response {
        let digest = digest(code);
        let Some(i) = self.approvals.iter().position(|a| a.digest == digest) else {
            return code_page(
                &req,
                "That code is wrong or expired.",
                StatusCode::BAD_REQUEST,
            );
        };
        let grant = self.approvals.swap_remove(i).grant;
        self.waiting.retain(|w| w.req != req);
        self.approve(req, grant)
    }
    fn pending(&mut self, key: &str, issuer: &str) -> Response {
        let Some(i) = self
            .waiting
            .iter()
            .position(|w| w.key == key && w.req.issuer == issuer)
        else {
            return page(
                StatusCode::GONE,
                "Sign-in expired. Start again from the app.",
                false,
            );
        };
        let w = &self.waiting[i];
        if matches!(w.outcome, Outcome::Pending) {
            return page(
                StatusCode::OK,
                &format!(
                    "{}<p>Open Paseo and approve only if this code matches.</p><h2>{}</h2><a href=\"/oauth/authorize/code?{}\">Use an approval code</a>",
                    identity(&w.req),
                    w.verification,
                    escape(&w.req.query())
                ),
                true,
            );
        }
        let w = self.waiting.remove(i);
        match w.outcome {
            Outcome::Approved(g) => self.approve(w.req, g),
            Outcome::Denied => w
                .req
                .callback(Err(("access_denied", "The owner denied this sign-in."))),
            Outcome::Pending => unreachable!(),
        }
    }
    fn spend(&mut self, issuer: &str, p: &Params) -> Option<AuthorizationCode> {
        let code = p.one("code")?;
        let i = self.codes.iter().position(|c| c.code == code)?;
        // A failed binding or PKCE check spends the code too.
        let c = self.codes.remove(i);
        c.req.verify(issuer, p).then_some(c)
    }
}

type Sessions = Mutex<SignIns>;
fn sessions(ctx: &Ctx) -> Arc<Sessions> {
    ctx.services
        .get::<Sessions>()
        .expect("OAuth routes installed")
}
fn with_sessions<T>(sessions: &Sessions, f: impl FnOnce(&mut SignIns) -> T) -> T {
    let mut s = sessions.lock().unwrap_or_else(|e| e.into_inner());
    s.prune(Time::now_utc());
    f(&mut s)
}

pub(crate) fn clear(ctx: &Ctx) {
    ctx.services.put(Arc::new(Sessions::default()));
}
pub(crate) async fn approvals(ctx: &Ctx) -> Vec<Value> {
    with_sessions(&sessions(ctx), |s| {
        s.waiting
            .iter()
            .filter(|w| matches!(w.outcome, Outcome::Pending))
            .map(Waiting::public)
            .collect()
    })
}

fn enabled(status: &Value) -> bool {
    status["enabled"] == true && status["auth"]["oauth"] == true
}

async fn manager(ctx: &Ctx, caller: &Caller) -> ApiResult<()> {
    ctx.check_permission(
        caller,
        Some(Permission::AccessManage),
        "mcp_server.approvals",
    )
    .await?;
    if ctx.has_session_scope() {
        return Err(ApiError::forbidden("Scoped sessions cannot grant access."));
    }
    if !enabled(&store::status(ctx).await?) {
        return Err(ApiError::unavailable("MCP sign-in is disabled."));
    }
    Ok(())
}
fn grant(caller: &Caller, p: &Value) -> ApiResult<Grant> {
    store::validate_grant(caller, &p["permissions"])?;
    Ok(Grant {
        caller: caller.clone(),
        permissions: p["permissions"].clone(),
    })
}
pub(crate) async fn decide(ctx: &Ctx, caller: &Caller, p: Value) -> ApiResult<Value> {
    let state = sessions(ctx);
    manager(ctx, caller).await?;
    let outcome = match p["decision"].as_str() {
        Some("approve") => Outcome::Approved(grant(caller, &p)?),
        Some("deny") => Outcome::Denied,
        _ => return Err(ApiError::bad_request("Expected approve or deny.")),
    };
    with_sessions(&state, |s| {
        let w = s
            .waiting
            .iter_mut()
            .find(|w| p["approvalId"] == w.id && matches!(w.outcome, Outcome::Pending))
            .ok_or_else(|| ApiError::not_found("Sign-in is no longer pending."))?;
        w.outcome = outcome;
        Ok(json!({"approvalId":w.id}))
    })
}
pub(crate) async fn create_code(ctx: &Ctx, caller: &Caller, p: Value) -> ApiResult<Value> {
    let state = sessions(ctx);
    manager(ctx, caller).await?;
    with_sessions(&state, |s| s.create_code(grant(caller, &p)?))
}

fn page(status: StatusCode, body: &str, waiting: bool) -> Response {
    let refresh = if waiting {
        r#"<meta http-equiv="refresh" content="2">"#
    } else {
        ""
    };
    (status,Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">{refresh}<title>Sign in to Paseo</title>
<style>html{{color-scheme:light dark}}body{{font:1rem/1.5 system-ui;max-width:30rem;margin:10vh auto;padding:1rem;overflow-wrap:anywhere}}input,button{{font:inherit;padding:.5rem}}h2{{font: bold 2rem monospace}}</style>
<main><h1>Sign in to Paseo</h1>{body}</main></html>"#))).into_response()
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn identity(req: &Request) -> String {
    format!(
        "<p><bdi>{}</bdi> wants access. After approval, your browser will return to <strong>{}</strong>.</p>",
        escape(&req.name),
        escape(req.host())
    )
}
fn code_page(req: &Request, notice: &str, status: StatusCode) -> Response {
    let query = escape(&req.query());
    page(
        status,
        &format!(
            r#"{}<p>{notice}</p><form method="post" action="/oauth/authorize/code?{query}">
<label>Approval code from Paseo <input name="code" autocomplete="off" required placeholder="XXXXX-XXXXX"></label>
<button>Approve</button></form><p><a href="/oauth/authorize?{query}">Wait for approval in Paseo</a></p>"#,
            identity(req)
        ),
        false,
    )
}
fn error(status: StatusCode, kind: &str, detail: &str) -> Response {
    (
        status,
        Json(json!({"error":kind,"error_description":detail})),
    )
        .into_response()
}
fn redirect(location: &str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

#[derive(Clone)]
struct Server {
    issuer: String,
    key: [u8; 32],
    sessions: Arc<Sessions>,
}

async fn gate(State(ctx): State<Ctx>, mut req: HttpRequest, next: Next) -> Response {
    let sessions = sessions(&ctx);
    let Ok(status) = store::status(&ctx).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !enabled(&status) {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"not_found"}))).into_response();
    }
    let Some(issuer) = issuer(&ctx, req.headers(), status["publicUrl"].as_str()) else {
        return error(
            StatusCode::MISDIRECTED_REQUEST,
            "misdirected_request",
            "Unknown address. Add it as a custom URL in Paseo MCP Server settings.",
        );
    };
    let Ok(key) = signing_key(&ctx).await else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "SigningKeyError: could not load the stored OAuth signing key.",
        );
    };
    req.extensions_mut().insert(Server {
        issuer,
        key,
        sessions,
    });
    let mut r = next.run(req).await;
    // A form submission can redirect to an external app, so omit form-action.
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CACHE_CONTROL, "no-store"),
        (header::PRAGMA, "no-cache"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        r.headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    r
}

async fn resource(Extension(s): Extension<Server>) -> Json<Value> {
    Json(
        json!({"resource":format!("{}/mcp",s.issuer),"authorization_servers":[s.issuer],"bearer_methods_supported":["header"],"resource_name":"Paseo"}),
    )
}
async fn metadata(Extension(s): Extension<Server>) -> Json<Value> {
    let issuer = s.issuer;
    Json(
        json!({"issuer":issuer,"authorization_endpoint":format!("{issuer}/oauth/authorize"),
        "token_endpoint":format!("{issuer}/oauth/token"),"registration_endpoint":format!("{issuer}/oauth/register"),
        "response_types_supported":["code"],"grant_types_supported":["authorization_code"],
        "code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],
        "authorization_response_iss_parameter_supported":true}),
    )
}
async fn register(Extension(s): Extension<Server>, body: axum::body::Bytes) -> Response {
    protocol::register(&s.key, &body)
}
async fn authorize(Extension(s): Extension<Server>, RawQuery(query): RawQuery) -> Response {
    match protocol::authorize(
        &s.key,
        &s.issuer,
        &Params::parse(query.unwrap_or_default().as_bytes()),
    ) {
        Ok(req) => with_sessions(&s.sessions, |state| state.open(req)),
        Err(r) => *r,
    }
}
async fn pending(Extension(s): Extension<Server>, Path(key): Path<String>) -> Response {
    with_sessions(&s.sessions, |state| state.pending(&key, &s.issuer))
}
async fn code(
    Extension(s): Extension<Server>,
    RawQuery(query): RawQuery,
    method: axum::http::Method,
    RawForm(form): RawForm,
) -> Response {
    match protocol::authorize(
        &s.key,
        &s.issuer,
        &Params::parse(query.unwrap_or_default().as_bytes()),
    ) {
        Ok(req) if method == axum::http::Method::POST => with_sessions(&s.sessions, |state| {
            state.redeem(req, Params::parse(&form).one("code").unwrap_or_default())
        }),
        Ok(req) => code_page(&req, "", StatusCode::OK),
        Err(r) => *r,
    }
}
async fn token(
    State(ctx): State<Ctx>,
    Extension(s): Extension<Server>,
    RawForm(body): RawForm,
) -> Response {
    let p = Params::parse(&body);
    if let Err(r) = protocol::check_exchange(&s.key, &p) {
        return *r;
    }
    let Some(c) = with_sessions(&s.sessions, |state| state.spend(&s.issuer, &p)) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Invalid or expired authorization code.",
        );
    };
    let params =
        json!({"label":c.req.name,"permissions":c.grant.permissions,"redirectHost":c.req.host()});
    match store::create_oauth(&ctx, &c.grant.caller, params).await {
        Ok(v) => Json(json!({"access_token":v["token"],"token_type":"Bearer"})).into_response(),
        Err(e) if e.code == "internal" => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "Could not issue token.",
        ),
        Err(_) => error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Could not grant access. Check permissions and token limits.",
        ),
    }
}

pub(crate) fn routes(ctx: &Ctx) -> Router {
    clear(ctx);
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(resource))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource))
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/authorize/pending/{key}", get(pending))
        .route("/oauth/authorize/code", get(code).post(code))
        .route("/oauth/token", post(token))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(ctx.clone(), gate))
        .with_state(ctx.clone())
}
