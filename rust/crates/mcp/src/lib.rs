//! MCP endpoint for agents (D2, D8): `POST /mcp` exposes every registry method
//! marked `mcp` as a tool, authenticated with the caller's own token
//! (agent or client). Method names: API.md.
//!
//! Streamable HTTP transport. Replies are JSON, except a `tools/call` that carries
//! `_meta.progressToken` from a client that accepts `text/event-stream`: it gets an SSE stream with `notifications/progress` every
//! 10 seconds until the result, so a slow tool such as `speak` outlasts the
//! client's tool timeout (60 s in Claude Code and Pi, reset on progress). The server is stateless:
//! it hands out an `Mcp-Session-Id` on `initialize` so clients that expect one
//! are happy, but never requires it, so a daemon restart does not break agents.
//! `GET /mcp` gets 405, which tells clients there is no SSE stream to open.
//!
//! Every tool takes an optional `host` argument (a host id from `host.list`).
//! The call then runs on that cluster host through `ctx.call`, as the same
//! caller, so an agent can delegate work to another machine (D11).

mod access;
mod oauth;
mod store;
use access::Identity;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::StreamExt;
use paseo_core::protocol::BUILD_VERSION;
use paseo_core::registry::permitted;
use paseo_core::{Ctx, Registry};
use serde_json::{Map, Value, json};
pub use store::MIGRATIONS;

/// Newest first; an unknown requested version gets the newest.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const SESSION_HEADER: &str = "mcp-session-id";
/// Sent by clients after `initialize` (MCP 2025-06-18); an unsupported value is a 400.
const VERSION_HEADER: &str = "mcp-protocol-version";
/// Most messages one JSON-RPC batch may carry; a longer batch is refused whole.
/// Batching was dropped in MCP 2025-06-18; older clients still send small ones.
pub const MAX_BATCH: usize = 10;
/// Longest `agent_wait` one tool call may block. A longer (or missing)
/// `timeout_ms` is cut to this; agents wait again on timeout.
pub const MAX_WAIT_MS: u64 = 10 * 60 * 1000;

/// How often a call that asked for progress hears the tool is still working: well inside
/// the 60 s MCP clients wait on a silent call.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Register the `/mcp` HTTP route. Only POST is routed; axum answers other
/// methods (GET, DELETE) with 405.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    store::init(ctx).await?;
    access::register(reg);
    reg.http(oauth::routes(ctx));
    reg.http(
        axum::Router::new()
            .route("/mcp", post(handle_post))
            .route("/mcp/agents", post(handle_post))
            .with_state(ctx.clone()),
    );
    Ok(())
}

async fn handle_post(
    State(ctx): State<Ctx>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let caller = match access::authenticate(&ctx, &headers, uri.path() == "/mcp/agents").await {
        Ok(identity) => identity,
        Err(r) => return *r,
    };
    if let Some(v) = headers.get(VERSION_HEADER) {
        let v = v.to_str().unwrap_or_default();
        if !PROTOCOL_VERSIONS.contains(&v) {
            return bad_request(
                INVALID_REQUEST,
                &format!(
                    "unsupported MCP-Protocol-Version {v:?}; supported: {}",
                    PROTOCOL_VERSIONS.join(", ")
                ),
            );
        }
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad_request(PARSE_ERROR, &e.to_string()),
    };
    let (reply, initialized) = match msg {
        Value::Array(items) if items.is_empty() => {
            return bad_request(INVALID_REQUEST, "empty batch");
        }
        Value::Array(items) if items.len() > MAX_BATCH => {
            return bad_request(
                INVALID_REQUEST,
                &format!("batch of {} messages; at most {MAX_BATCH}", items.len()),
            );
        }
        Value::Array(items) => {
            let init = items.iter().any(is_initialize);
            // Concurrently, so a batch takes as long as its slowest call.
            let out: Vec<Value> = futures::future::join_all(
                items.into_iter().map(|m| handle_message(&ctx, &caller, m)),
            )
            .await
            .into_iter()
            .flatten()
            .collect();
            ((!out.is_empty()).then_some(Value::Array(out)), init)
        }
        m => {
            if accepts_stream(&headers)
                && let Some(token) = progress_token(&m)
            {
                return progress_stream(ctx, caller, m, token);
            }
            let init = is_initialize(&m);
            (handle_message(&ctx, &caller, m).await, init)
        }
    };
    match reply {
        Some(v) => json_response(v, initialized),
        // Only notifications or client responses: nothing to say.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// Whether the client named `text/event-stream` in `Accept`. MCP clients must; a
/// forwarder that sends `*/*` reads the reply as JSON.
fn accepts_stream(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

/// The progress token of a `tools/call` request that asked for progress.
fn progress_token(m: &Value) -> Option<Value> {
    if m.get("method").and_then(Value::as_str) != Some("tools/call") || m.get("id").is_none() {
        return None;
    }
    m.pointer("/params/_meta/progressToken")
        .filter(|t| t.is_string() || t.is_number())
        .cloned()
}

/// Run one call as an SSE stream: `notifications/progress` every 10 seconds,
/// then the reply. The call runs inside the stream, so a client that hangs up cancels it.
fn progress_stream(ctx: Ctx, caller: Identity, msg: Value, token: Value) -> Response {
    let call = Box::pin(async move { handle_message(&ctx, &caller, msg).await });
    let start = tokio::time::Instant::now() + PROGRESS_INTERVAL;
    let mut ticks = tokio::time::interval_at(start, PROGRESS_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let events = futures::stream::unfold(Some((call, ticks, 0u64)), move |state| {
        let token = token.clone();
        async move {
            let (mut call, mut ticks, sent) = state?;
            tokio::select! {
                biased;
                reply = &mut call => Some((reply?, None)),
                _ = ticks.tick() => {
                    let progress = sent + 1;
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/progress",
                        "params": {"progressToken": token, "progress": progress}});
                    Some((note, Some((call, ticks, progress))))
                }
            }
        }
    })
    .map(|v| Ok::<_, std::convert::Infallible>(Event::default().data(v.to_string())));
    let mut resp = Sse::new(events).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn is_initialize(m: &Value) -> bool {
    m.get("method").and_then(Value::as_str) == Some("initialize")
}

fn json_response(v: Value, new_session: bool) -> Response {
    let mut resp = axum::Json(v).into_response();
    if new_session && let Ok(h) = HeaderValue::from_str(&paseo_core::ids::new_id("mcs")) {
        resp.headers_mut().insert(SESSION_HEADER, h);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Streamable HTTP: input the server cannot accept is a 400, with the
/// JSON-RPC error as the body.
fn bad_request(code: i64, message: &str) -> Response {
    let mut resp = json_response(rpc_error(Value::Null, code, message), false);
    *resp.status_mut() = StatusCode::BAD_REQUEST;
    resp
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Handle one JSON-RPC message. `None` for notifications and client responses.
async fn handle_message(ctx: &Ctx, caller: &Identity, msg: Value) -> Option<Value> {
    let Value::Object(mut m) = msg else {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "expected a JSON-RPC object",
        ));
    };
    let method = match m.get("method") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Some(rpc_error(
                m.remove("id").unwrap_or(Value::Null),
                INVALID_REQUEST,
                "bad method",
            ));
        }
        // A response to a server request; we never send any, so ignore it.
        None => return None,
    };
    // Notifications (`notifications/initialized`, `notifications/cancelled`) need no reply.
    let id = m.remove("id")?;
    let params = m.remove("params").unwrap_or(Value::Null);
    let reply = match method.as_str() {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": list_tools(ctx, caller)})),
        "tools/call" => call_tool(ctx, caller, params).await,
        other => Err((METHOD_NOT_FOUND, format!("unknown method {other}"))),
    };
    Some(match reply {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => rpc_error(id, code, &message),
    })
}

fn initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| **v == requested)
        .unwrap_or(&PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "paseo", "version": BUILD_VERSION},
        "instructions": "Agents must use Paseo MCP tools for management. The CLI acts as a device. Report missing tools instead of switching interfaces. Use workspace_create and workspace_archive from the same agent on its own host. Omit host for this host. For supported remote operations use a host id from host_list.",
    })
}

/// MCP tool names may not contain dots in many clients.
fn tool_name(method: &str) -> String {
    if method == "change_request.subscribe" {
        return "subscribe_change_request".into();
    }
    if method == "change_request.unsubscribe" {
        return "unsubscribe_change_request".into();
    }
    match method {
        "agent.list" => return "list_agents".into(),
        "workspace.list" => return "list_workspaces".into(),
        "workspace.inspect" => return "inspect_workspace".into(),
        _ => {}
    }
    if method == "profiles.list" {
        return "list_profiles".into();
    }
    if method == "agent.origin" {
        return "message_origin".into();
    }
    // The tool voice mode tells agents to answer with (TS `speak`).
    if method == "voice.speak" {
        return "speak".into();
    }
    method.replace('.', "_")
}

/// Tools the caller may actually call: an agent never sees client-only methods.
fn list_tools(ctx: &Ctx, caller: &Identity) -> Vec<Value> {
    ctx.registry()
        .methods
        .values()
        .filter(|m| caller.exposes(m) && permitted(&caller.caller, m.opts.perm))
        .flat_map(|m| {
            let name = tool_name(&m.name);
            let schema = tool_schema(&m.params_schema);
            let mut tools = vec![];
            if let Some(alias) = legacy_list_name(&m.name) {
                tools.push(json!({"name":alias,"description":m.opts.doc,"inputSchema":schema}));
            }
            let mut input = schema;
            if matches!(
                name.as_str(),
                "list_agents" | "list_workspaces" | "inspect_workspace"
            ) && let Some(props) = input["properties"].as_object_mut()
            {
                rename_fields(props, DISCOVERY_KEYS);
                props.remove("archived");
                if name == "list_agents" {
                    props.insert(
                        "includeArchived".into(),
                        json!({"type":"boolean","default":false}),
                    );
                }
                if name != "inspect_workspace" {
                    props.insert(
                        "limit".into(),
                        json!({"type":"integer","minimum":1,"maximum":100,"default":20}),
                    );
                }
            }
            tools.push(json!({"name": name,"description":m.opts.doc,"inputSchema":input}));
            tools
        })
        .collect()
}

/// The routing argument every tool accepts; see the module docs.
const HOST_ARG: &str = "host";

/// True when the method's own params already have a `host` field; that tool
/// keeps its meaning of `host` and always runs locally.
fn has_own_host(schema: &Value) -> bool {
    schema
        .get("properties")
        .and_then(|p| p.get(HOST_ARG))
        .is_some()
}

/// [`input_schema`] plus the optional `host` routing argument.
fn tool_schema(params_schema: &Value) -> Value {
    let mut s = input_schema(params_schema);
    if !has_own_host(&s)
        && let Some(props) = s
            .as_object_mut()
            .map(|m| m.entry("properties").or_insert_with(|| json!({})))
            .and_then(Value::as_object_mut)
    {
        props.insert(
            HOST_ARG.into(),
            json!({
                "type": "string",
                "description": "Host id (from host_list) to run this on; omit for this host."
            }),
        );
    }
    s
}

/// MCP wants a plain object schema; schemars adds `$schema`/`title` noise and
/// emits non-object roots for odd param types.
fn input_schema(schema: &Value) -> Value {
    let mut s = match schema {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    s.remove("$schema");
    s.remove("title");
    let is_object = match s.get("type") {
        None => true,
        Some(Value::String(t)) => t == "object",
        Some(Value::Array(ts)) => ts.iter().any(|t| t == "object"),
        Some(_) => false,
    };
    if !is_object {
        s = Map::new();
    }
    s.insert("type".into(), json!("object"));
    if !s.contains_key("properties") && !s.contains_key("oneOf") && !s.contains_key("anyOf") {
        s.insert("properties".into(), json!({}));
    }
    Value::Object(s)
}

async fn call_tool(ctx: &Ctx, caller: &Identity, params: Value) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "missing tool name".to_string()))?;
    // Map back through the registry so only `mcp` methods are reachable.
    let (method, own_host) = ctx
        .registry()
        .methods
        .values()
        .find(|m| {
            caller.exposes(m)
                && (tool_name(&m.name) == name || legacy_list_name(&m.name) == Some(name))
        })
        .map(|m| {
            (
                m.name.clone(),
                has_own_host(&input_schema(&m.params_schema)),
            )
        })
        .ok_or_else(|| (INVALID_PARAMS, format!("unknown tool {name}")))?;
    let mut args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let host = match (&mut args, own_host) {
        (Value::Object(m), false) => match m.remove(HOST_ARG) {
            None | Some(Value::Null) => None,
            Some(Value::String(h)) => Some(h),
            Some(_) => return Err((INVALID_PARAMS, "`host` must be a string".into())),
        },
        _ => None,
    };
    if method == "agent.wait" {
        cap_wait(&mut args);
    }
    if matches!(
        name,
        "list_agents" | "list_workspaces" | "inspect_workspace"
    ) {
        discovery_args(name, &mut args)?;
    }
    if method == "terminal.input"
        && let Some(Value::String(data)) = args.get_mut("data")
    {
        *data = decode_terminal_escapes(data);
    }
    Ok(
        match ctx
            .call(&caller.caller, host.as_deref(), &method, args)
            .await
        {
            Ok(mut v) => {
                if matches!(name, "list_agents" | "list_workspaces") {
                    compact_page(name, &mut v);
                }
                let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string());
                let mut r = json!({"content": [{"type": "text", "text": text}], "isError": false});
                if v.is_object() {
                    r["structuredContent"] = v;
                }
                r
            }
            Err(e) => {
                json!({"content": [{"type": "text", "text": e.to_string()}], "isError": true})
            }
        },
    )
}

/// Decode the escapes `terminal_input` documents for models, which write `\r`
/// as two characters: `\r`, `\n`, `\t`, `\\`, `\xHH` and `\uHHHH`. A
/// backslash before anything else stays as typed. Only the MCP tool decodes:
/// clients send keystrokes through `terminal.input` as raw bytes, where `\r`
/// typed in a shell must stay `\r`.
fn decode_terminal_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('\\') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let hex = |n: usize| {
            after
                .get(1..1 + n)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .and_then(char::from_u32)
        };
        let (c, used) = match after.chars().next() {
            Some('r') => (Some('\r'), 1),
            Some('n') => (Some('\n'), 1),
            Some('t') => (Some('\t'), 1),
            Some('\\') => (Some('\\'), 1),
            Some('x') => (hex(2), 3),
            Some('u') => (hex(4), 5),
            _ => (None, 0),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &after[used..];
            }
            None => {
                out.push('\\');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

// Old MCP clients expect the unpaged RPC array from these names.
fn legacy_list_name(method: &str) -> Option<&'static str> {
    match method {
        "agent.list" => Some("agent_list"),
        "workspace.list" => Some("workspace_list"),
        _ => None,
    }
}

const DISCOVERY_KEYS: &[(&str, &str)] = &[
    ("workspace_id", "workspaceId"),
    ("project_id", "projectId"),
    ("include_background", "includeBackground"),
];

fn rename_fields(map: &mut Map<String, Value>, keys: &[(&str, &str)]) {
    for &(from, to) in keys {
        if let Some(value) = map.remove(from) {
            map.insert(to.to_owned(), value);
        }
    }
}

fn discovery_args(name: &str, args: &mut Value) -> Result<(), (i64, String)> {
    use paseo_core::discovery::{DEFAULT_LIMIT, MAX_LIMIT};
    if args.is_null() {
        *args = json!({});
    }
    let m = args
        .as_object_mut()
        .ok_or_else(|| (INVALID_PARAMS, "expected arguments object".into()))?;
    for &(to, from) in DISCOVERY_KEYS {
        if let Some(value) = m.remove(from) {
            m.insert(to.into(), value);
        }
    }
    if name == "inspect_workspace" {
        return Ok(());
    }
    if name == "list_agents" {
        let include = m.remove("includeArchived").unwrap_or(json!(false));
        let include = include
            .as_bool()
            .ok_or_else(|| (INVALID_PARAMS, "includeArchived must be boolean".into()))?;
        if include {
            m.remove("archived");
        } else {
            m.insert("archived".into(), json!(false));
        }
    }
    let limit = m.entry("limit").or_insert(json!(DEFAULT_LIMIT));
    if !limit
        .as_u64()
        .is_some_and(|n| (1..=MAX_LIMIT as u64).contains(&n))
    {
        return Err((INVALID_PARAMS, "limit must be between 1 and 100".into()));
    }
    Ok(())
}

fn compact_page(name: &str, result: &mut Value) {
    let Some(page) = result.as_object_mut() else {
        return;
    };
    rename_fields(
        page,
        &[("total_count", "totalCount"), ("has_more", "hasMore")],
    );
    let agents = name == "list_agents";
    let key = if agents { "agents" } else { "workspaces" };
    let Some(rows) = page.get_mut(key).and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        for key in ["updated_at", "last_opened_at", "created_at"] {
            if let Some(ms) = row.get(key).and_then(Value::as_i64) {
                row.insert(key.into(), json!(paseo_core::discovery::timestamp(ms)));
            }
        }
        if agents {
            if let Some(Value::String(model)) = row.remove("model")
                && !model.is_empty()
                && let Some(Value::String(provider)) = row.get_mut("provider")
            {
                provider.push('/');
                provider.push_str(&model);
            }
            if let Some(Value::Object(labels)) = row.get_mut("labels") {
                labels.retain(|key, _| !key.starts_with("paseo.open-agent-tab."));
                if labels.is_empty() {
                    row.remove("labels");
                }
            }
            row.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "id" | "workspace_id"
                        | "title"
                        | "status"
                        | "provider"
                        | "cwd"
                        | "updated_at"
                        | "background"
                        | "labels"
                        | "archived"
                )
            });
            rename_fields(
                row,
                &[
                    ("id", "agentId"),
                    ("workspace_id", "workspaceId"),
                    ("updated_at", "updatedAt"),
                ],
            );
            if row.get("status").and_then(Value::as_str) == Some("blocked") {
                row.insert("requiresAttention".into(), json!(true));
            }
            if row.remove("archived") == Some(json!(true)) {
                row.insert(
                    "archivedAt".into(),
                    row.get("updatedAt").cloned().unwrap_or_default(),
                );
            }
        } else {
            let added = row.get("kind") == Some(&json!("added"));
            row.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "id" | "project_id"
                        | "title"
                        | "path"
                        | "bookmark"
                        | "background"
                        | "created_at"
                        | "last_opened_at"
                        | "project"
                )
            });
            rename_fields(
                row,
                &[
                    ("id", "workspaceId"),
                    ("project_id", "projectId"),
                    ("title", "name"),
                    ("path", "cwd"),
                    ("bookmark", "branch"),
                    ("created_at", "updatedAt"),
                    ("last_opened_at", "updatedAt"),
                ],
            );
            row.insert(
                "isolation".into(),
                json!(if added { "worktree" } else { "local" }),
            );
        }
    }
}

/// Clamp `timeout_ms` to [`MAX_WAIT_MS`], filling it in when missing so the
/// cap holds whatever the daemon's default. A non-number is left for the
/// method to reject.
fn cap_wait(args: &mut Value) {
    if let Value::Object(m) = args {
        let t = match m.get("timeout_ms") {
            None | Some(Value::Null) => MAX_WAIT_MS,
            Some(v) => match v.as_u64() {
                Some(t) => t.min(MAX_WAIT_MS),
                None => return,
            },
        };
        m.insert("timeout_ms".into(), json!(t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_tools_page_by_default() {
        let mut args = Value::Null;
        discovery_args("list_agents", &mut args).unwrap();
        assert_eq!(args, json!({"limit":20,"archived":false}));
        let mut args =
            json!({"workspaceId":"w","includeArchived":true,"labels":{"role":"lead"},"limit":100});
        discovery_args("list_agents", &mut args).unwrap();
        assert_eq!(
            args,
            json!({"workspace_id":"w","labels":{"role":"lead"},"limit":100})
        );
        for limit in [json!(0), json!(101), json!("x")] {
            assert!(discovery_args("list_workspaces", &mut json!({"limit":limit})).is_err());
        }
        let mut page = json!({"agents":[{"id":"a","status":"blocked","session_id":"private"}],"total_count":25,"has_more":true});
        compact_page("list_agents", &mut page);
        assert_eq!(
            page,
            json!({"agents":[{"agentId":"a","status":"blocked","requiresAttention":true}],"totalCount":25,"hasMore":true})
        );
    }

    #[test]
    fn discovery_compacts_models_and_hides_open_tab_labels() {
        let mut page = json!({"agents":[
            {"id":"a","provider":"codex","model":"gpt-5.4","labels":{"role":"researcher","paseo.open-agent-tab.client-1":"true"}},
            {"id":"b","provider":"other","labels":{"paseo.open-agent-tab.client-2":"true"}}
        ]});
        compact_page("list_agents", &mut page);
        assert_eq!(
            page["agents"],
            json!([
                {"agentId":"a","provider":"codex/gpt-5.4","labels":{"role":"researcher"}},
                {"agentId":"b","provider":"other"}
            ])
        );
    }

    #[test]
    fn tool_names() {
        assert_eq!(tool_name("agent.list"), "list_agents");
        assert_eq!(tool_name("workspace.list"), "list_workspaces");
        assert_eq!(tool_name("workspace.inspect"), "inspect_workspace");
        assert_eq!(tool_name("agent.get"), "agent_get");
        assert_eq!(tool_name("profiles.list"), "list_profiles");
        assert_eq!(tool_name("agent.origin"), "message_origin");
        assert_eq!(tool_name("voice.speak"), "speak");
        assert_eq!(
            tool_name("change_request.subscribe"),
            "subscribe_change_request"
        );
        assert_eq!(
            tool_name("change_request.unsubscribe"),
            "unsubscribe_change_request"
        );
    }

    #[test]
    fn schema_cleanup() {
        let s = json!({"$schema": "x", "title": "P", "type": "object", "properties": {"a": {"type": "string"}}});
        assert_eq!(
            input_schema(&s),
            json!({"type": "object", "properties": {"a": {"type": "string"}}})
        );
        assert_eq!(
            input_schema(&json!({"type": "null"})),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            input_schema(&Value::Null),
            json!({"type": "object", "properties": {}})
        );
        let e = json!({"oneOf": [{"type": "object"}]});
        assert_eq!(
            input_schema(&e),
            json!({"type": "object", "oneOf": [{"type": "object"}]})
        );
    }

    #[test]
    fn version_negotiation() {
        assert_eq!(
            initialize(&json!({"protocolVersion": "2025-03-26"}))["protocolVersion"],
            "2025-03-26"
        );
        assert_eq!(
            initialize(&json!({"protocolVersion": "1999-01-01"}))["protocolVersion"],
            PROTOCOL_VERSIONS[0]
        );
    }

    #[test]
    fn host_argument_in_schema() {
        let s = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        assert_eq!(tool_schema(&s)["properties"]["host"]["type"], "string");
        assert!(tool_schema(&Value::Null)["properties"]["host"].is_object());
        // A method with its own `host` field keeps it as is.
        let own = json!({"type": "object", "properties": {"host": {"type": "integer"}}});
        assert_eq!(tool_schema(&own)["properties"]["host"]["type"], "integer");
    }

    #[test]
    fn terminal_input_escapes() {
        let cases = [
            (r"ls\r", "ls\r"),
            (r"a\nb", "a\nb"),
            (r"\t", "\t"),
            (r"\u0003", "\u{3}"),
            (r"\u000d", "\r"),
            (r"\x0d", "\r"),
            (r"\x1b[A", "\u{1b}[A"),
            (r"C:\\dir", r"C:\dir"),
            (r"\\r", r"\r"),
            // Plain text, and a backslash before anything else, stays as typed.
            ("hello world", "hello world"),
            (r"grep -E 'a\|b' \d \w", r"grep -E 'a\|b' \d \w"),
            (r"\xZZ \u12 \u{41} \", r"\xZZ \u12 \u{41} \"),
            // A control character that already arrived decoded stays one.
            ("ls\r", "ls\r"),
        ];
        for (input, want) in cases {
            assert_eq!(decode_terminal_escapes(input), want, "{input:?}");
        }
    }

    #[test]
    fn wait_cap() {
        let mut a = json!({"id": "x", "timeout_ms": 10_u64 * 60 * 60 * 1000});
        cap_wait(&mut a);
        assert_eq!(a["timeout_ms"], MAX_WAIT_MS);
        let mut a = json!({"id": "x"});
        cap_wait(&mut a);
        assert_eq!(a["timeout_ms"], MAX_WAIT_MS);
        let mut a = json!({"id": "x", "timeout_ms": 5});
        cap_wait(&mut a);
        assert_eq!(a["timeout_ms"], 5);
        let mut a = json!({"id": "x", "timeout_ms": "soon"});
        cap_wait(&mut a);
        assert_eq!(a["timeout_ms"], "soon");
    }

    #[test]
    fn names() {
        assert_eq!(tool_name("agent.timeline.get"), "agent_timeline_get");
    }
}
