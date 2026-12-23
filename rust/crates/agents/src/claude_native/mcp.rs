//! The daemon's Paseo MCP server, served to the CLI in process (`mcp_message`).
//!
//! Port of rs-worker-mcp.ts (`createWorkerPaseoServer`): the CLI sees the server as an
//! in-process `sdk` server named `paseo`, and its `tools/list` and `tools/call` go to the
//! daemon's `/mcp` endpoint. The bearer token stays in this process, out of argv and the
//! CLI's environment (the SDK sends an argv server's headers on the command line).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use std::sync::Arc;

use super::{Inner, random_uuid};
use crate::acp::Conn;

mod sse;

/// The server's name, as the CLI addresses it (`PASEO_MCP_SERVER_NAME`).
pub(super) const SERVER_NAME: &str = "paseo";
/// `serverInfo.version` in rs-worker-mcp.ts.
const SERVER_VERSION: &str = "2.0.0";
/// The legacy protocol revisions the MCP server library answers `initialize` with, the
/// latest first (`SUPPORTED_PROTOCOL_VERSIONS` in @modelcontextprotocol/core).
const PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
/// The SDK version the worker's bundled SDK reports, in the manifest capture's clientInfo.
const SDK_VERSION: &str = "0.3.354";

/// How long the SDK waits for the manifest capture (sdk.mjs `captureSdkMcpServerManifests`, `xce`).
const MANIFEST_DEADLINE_MS: u64 = 250;

/// The response to a notification in the SDK's `mcp_message` branch (sdk.mjs).
fn notification_reply() -> Value {
    json!({"jsonrpc": "2.0", "result": {}, "id": 0})
}

/// Why a call produced no reply: a JSON-RPC error, or the CLI cancelled it (no reply is sent).
#[derive(Debug)]
pub(super) enum Failed {
    Rpc(RpcFailure),
    Cancelled,
}

/// A JSON-RPC error: the McpServer library's code and message.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RpcFailure {
    pub code: i64,
    pub message: String,
}

impl RpcFailure {
    fn method_not_found() -> Self {
        Self {
            code: -32601,
            message: "Method not found".into(),
        }
    }

    /// A thrown error inside a handler (the library's InternalError).
    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }
}

/// `pairs` in rs-worker.ts: `[{name, value}]` to a header map, a later name overrides an earlier.
fn header_pairs(pairs: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for p in pairs.as_array().into_iter().flatten() {
        let (Some(name), Some(value)) = (p["name"].as_str(), p["value"].as_str()) else {
            continue;
        };
        match out.iter_mut().find(|(n, _)| n == name) {
            Some(entry) => entry.1 = value.into(),
            None => out.push((name.into(), value.into())),
        }
    }
    out
}

/// The daemon endpoint of a `paseoBuiltin` server in `session/new`.
pub(super) struct Endpoint {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// The endpoint of the builtin Paseo server, when the session gets one. rs-worker.ts uses it
/// only when no external server is named `paseo`.
pub(super) fn builtin_endpoint(servers: &Value) -> Option<Endpoint> {
    let external_paseo = servers
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["name"] == SERVER_NAME && s["paseoBuiltin"] != true);
    if external_paseo {
        return None;
    }
    let mut builtin = None;
    for s in servers.as_array().into_iter().flatten() {
        if s["name"] == SERVER_NAME && s["type"] == "http" && s["paseoBuiltin"] == true {
            builtin = Some(Endpoint {
                url: s["url"].as_str().unwrap_or_default().into(),
                headers: header_pairs(&s["headers"]),
            });
        }
    }
    builtin
}

/// The server one CLI process talks to. Calls are answered as they finish, so a
/// long call never holds the CLI's message pump.
pub(super) struct PaseoServer {
    endpoint: Endpoint,
    client: reqwest::Client,
    /// The JSON-RPC id of the next call to the daemon (`++id` in rs-worker-mcp.ts).
    next_id: AtomicU64,
    /// One cancellation scope per CLI process: its calls end with it (`end_generation`).
    scopes: Mutex<HashMap<u64, CancellationToken>>,
    /// Calls awaiting a reply, by CLI process and the CLI's request id (JSON text, so `1` and
    /// `"1"` differ), with the registration number that identifies the call's own entry.
    calls: Mutex<HashMap<(u64, String), (u64, CancellationToken)>>,
    registrations: AtomicU64,
}

/// A call's entry in `calls`. Dropping it removes the entry unless a later call has taken the
/// same key, so a call that ends late never removes a newer call's token.
struct Registration<'a> {
    server: &'a PaseoServer,
    entry: Option<((u64, String), u64)>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some((key, number)) = self.entry.take() {
            let mut calls = self.server.calls.lock().unwrap_or_else(|e| e.into_inner());
            if calls.get(&key).is_some_and(|(n, _)| *n == number) {
                calls.remove(&key);
            }
        }
    }
}

impl PaseoServer {
    pub(super) fn new(endpoint: Endpoint) -> anyhow::Result<Self> {
        // rs-worker-mcp.ts sends `redirect: "error"`: a redirect never reaches the daemon.
        // The bearer token goes only to the daemon: no system proxy may see the request.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            endpoint,
            client,
            next_id: AtomicU64::new(0),
            scopes: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
            registrations: AtomicU64::new(0),
        })
    }

    /// Starts a call of the CLI process `generation`. `None` is the manifest capture, which
    /// ends at its own deadline and is not tied to a process.
    fn register(
        &self,
        generation: Option<u64>,
        request_id: &str,
    ) -> (Registration<'_>, CancellationToken) {
        let Some(generation) = generation else {
            return (
                Registration {
                    server: self,
                    entry: None,
                },
                CancellationToken::new(),
            );
        };
        let cancel = self
            .scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(generation)
            .or_insert_with(CancellationToken::new)
            .child_token();
        let number = self.registrations.fetch_add(1, Ordering::Relaxed) + 1;
        let key = (generation, request_id.to_string());
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), (number, cancel.clone()));
        (
            Registration {
                server: self,
                entry: Some((key, number)),
            },
            cancel,
        )
    }

    /// `notifications/cancelled`: stops the call the CLI names, which sends no reply.
    fn cancel(&self, generation: u64, params: &Value) {
        let key = (generation, params["requestId"].to_string());
        if let Some((_, token)) = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            token.cancel();
        }
    }

    /// The CLI process `generation` ended: its calls end with it, without a reply.
    pub(super) fn end_generation(&self, generation: u64) {
        let scope = self
            .scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&generation);
        if let Some(scope) = scope {
            scope.cancel();
        }
    }

    /// `tools/list` and `tools/call`: the daemon's reply, or the error it maps to.
    async fn forward(
        &self,
        method: &str,
        params: &Value,
        cancel: &CancellationToken,
        progress: &mut (dyn FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send),
    ) -> Result<Value, Failed> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let body = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": if params.is_null() { json!({}) } else { params.clone() },
            "id": id,
        });
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &self.endpoint.headers {
            let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.insert(name, value);
        }
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let send = self
            .client
            .post(&self.endpoint.url)
            .headers(headers)
            .json(&body)
            .send();
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(Failed::Cancelled),
            r = send => r,
        }
        .map_err(|_| Failed::Rpc(RpcFailure::internal("fetch failed")))?;
        let status = response.status();
        // A redirect is an error for fetch with `redirect: "error"`.
        if status.is_redirection() {
            return Err(Failed::Rpc(RpcFailure::internal("fetch failed")));
        }
        if !status.is_success() {
            return Err(Failed::Rpc(RpcFailure::internal(format!(
                "Paseo MCP returned HTTP {}",
                status.as_u16()
            ))));
        }
        match sse::read_reply(response, cancel, progress).await? {
            sse::Reply::Error(message) => Err(Failed::Rpc(RpcFailure::internal(message))),
            sse::Reply::Result(result) => Ok(result),
        }
    }

    /// One request from the CLI, answered as the McpServer library answers it. `generation` is
    /// the CLI process that sent it; `None` is a call the SDK makes itself.
    pub(super) async fn request(
        &self,
        generation: Option<u64>,
        request_id: String,
        method: &str,
        params: &Value,
        progress: &mut (dyn FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send),
    ) -> Result<Value, Failed> {
        match method {
            "initialize" => Ok(initialize_result(params)),
            "ping" => Ok(json!({})),
            "tools/list" | "tools/call" => {
                let (_registration, cancel) = self.register(generation, &request_id);
                let result = self.forward(method, params, &cancel, progress).await?;
                if method == "tools/list" {
                    tool_list(&result).ok_or_else(|| {
                        Failed::Rpc(RpcFailure::internal("Invalid Paseo MCP tool list"))
                    })
                } else if valid_call_result(&result) {
                    Ok(result)
                } else {
                    Err(Failed::Rpc(RpcFailure::internal(
                        "Invalid Paseo MCP tool result",
                    )))
                }
            }
            _ => Err(Failed::Rpc(RpcFailure::method_not_found())),
        }
    }

    /// The manifest of this server, as the SDK captures it before `initialize`
    /// (sdk.mjs `captureSdkMcpServerManifests`): the server's own `initialize` answer and,
    /// when it advertises tools, its `tools/list`. None when either answers with an error, or
    /// when the capture is not done within 250 ms: the SDK races it against that deadline and
    /// then launches without a manifest.
    pub(super) async fn capture_manifest(&self) -> Option<Value> {
        tokio::time::timeout(
            Duration::from_millis(MANIFEST_DEADLINE_MS),
            self.capture_manifest_now(),
        )
        .await
        .ok()
        .flatten()
    }

    async fn capture_manifest_now(&self) -> Option<Value> {
        let mut quiet =
            |_: Value| -> futures::future::BoxFuture<'static, ()> { Box::pin(async {}) };
        let init = self
            .request(
                None,
                "sdk-manifest-capture:initialize".into(),
                "initialize",
                &json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "claude-code", "title": "Claude Code",
                        "description": "Anthropic's agentic coding tool",
                        "websiteUrl": "https://claude.com/claude-code", "version": SDK_VERSION},
                }),
                &mut quiet,
            )
            .await
            .ok()?;
        let mut manifest = json!({"initializeResult": init.clone()});
        // `"tools" in capabilities`, not null (sdk.mjs captureSdkMcpServerManifests).
        if !init["capabilities"]["tools"].is_null() {
            let list = self
                .request(
                    None,
                    "sdk-manifest-capture:tools-list".into(),
                    "tools/list",
                    &json!({}),
                    &mut quiet,
                )
                .await
                .ok()?;
            // A paginated list is left to the CLI.
            if list.get("nextCursor").is_none() {
                manifest["toolsListResult"] = list;
            }
        }
        Some(manifest)
    }

    /// A notification from the CLI: only cancellation has an effect.
    pub(super) fn notify(&self, generation: u64, method: &str, params: &Value) {
        if method == "notifications/cancelled" {
            self.cancel(generation, params);
        }
    }
}

/// The keys of a tool that the spec's Tool schema keeps; zod strips the rest (probe 23 of the
/// worker capture: `madeUp` is dropped, `annotations`, `title`, `_meta` and `outputSchema` stay).
const TOOL_KEYS: [&str; 9] = [
    "name",
    "title",
    "description",
    "inputSchema",
    "outputSchema",
    "annotations",
    "icons",
    "_meta",
    "execution",
];

/// `specTypeSchemas.ListToolsResult` (rs-worker-mcp.ts), approximated: an object whose `tools`
/// entries each name a tool with an object input schema. Each tool keeps the spec's keys. The
/// zod shape of the schemas below the tool level is not reproduced.
fn tool_list(result: &Value) -> Option<Value> {
    let tools = result["tools"].as_array()?;
    if !result.is_object() {
        return None;
    }
    let mut out = result.clone();
    let mut kept = vec![];
    for tool in tools {
        if !(tool["name"].is_string() && tool["inputSchema"].is_object()) {
            return None;
        }
        let mut entry = serde_json::Map::new();
        for key in TOOL_KEYS {
            if let Some(value) = tool.get(key) {
                entry.insert(key.into(), value.clone());
            }
        }
        kept.push(Value::Object(entry));
    }
    out["tools"] = Value::Array(kept);
    Some(out)
}

/// `specTypeSchemas.CallToolResult` (rs-worker-mcp.ts), approximated: an object with a
/// `content` array, optional `structuredContent` object and `isError` boolean.
fn valid_call_result(result: &Value) -> bool {
    result.is_object()
        && result["content"].is_array()
        && (result.get("structuredContent").is_none_or(Value::is_object))
        && (result.get("isError").is_none_or(Value::is_boolean))
}

/// `_oninitialize` of the MCP server library: echo a supported legacy revision, else the
/// latest, with the server identity and the `tools` capability (`registerCapabilities`).
fn initialize_result(params: &Value) -> Value {
    let requested = params["protocolVersion"].as_str().unwrap_or_default();
    let version = PROTOCOL_VERSIONS
        .iter()
        .find(|v| **v == requested)
        .copied()
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
    })
}

/// The wire message the CLI gets for a server message, a JSON-RPC envelope around `method`.
fn server_notification(method: &str, params: &Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

impl Inner {
    /// The CLI process `generation` ended (exited, was replaced, or the session closed): its
    /// Paseo MCP calls end with it.
    pub(super) fn end_mcp_calls(&self, generation: u64) {
        let server = self.st().session.as_ref().and_then(|s| s.paseo.clone());
        if let Some(server) = server {
            server.end_generation(generation);
        }
    }

    /// An `mcp_message` control request from the CLI (the SDK's `mcp_message` branch).
    pub(super) async fn mcp_message(
        self: &Arc<Self>,
        cli: &Arc<Conn>,
        generation: u64,
        request_id: String,
        request: &Value,
    ) {
        let server = self.st().session.as_ref().and_then(|s| s.paseo.clone());
        let name = request["server_name"].as_str().unwrap_or_default();
        let Some(server) = server.filter(|_| name == SERVER_NAME) else {
            // `U7` in sdk.mjs, with the name the CLI asked for.
            let error = json!({"type": "control_response", "response": {
                "subtype": "error", "request_id": request_id,
                "error": format!("SDK MCP server not found: {name}"),
            }});
            let _ = cli.send_raw(&error).await;
            return;
        };
        let message = request["message"].clone();
        let is_request =
            message.get("method").is_some() && message.get("id").is_some_and(|id| !id.is_null());
        if !is_request {
            // A notification gets the SDK's fixed reply; cancellation is its only effect here.
            if let Some(method) = message["method"].as_str() {
                server.notify(generation, method, &message["params"]);
            }
            let _ = cli
                .send_raw(&super::control_success(
                    &request_id,
                    json!({"mcp_response": notification_reply()}),
                ))
                .await;
            return;
        }
        // Answered on its own task, so the CLI's message pump keeps reading.
        let cli = cli.clone();
        tokio::spawn(async move {
            let id = message["id"].clone();
            let method = message["method"].as_str().unwrap_or_default().to_string();
            let params = message["params"].clone();
            // Each progress note goes to the CLI before the reply, as readReply awaits them.
            let mut progress = |note: Value| {
                let cli = cli.clone();
                Box::pin(async move {
                    let message = server_notification(
                        note["method"].as_str().unwrap_or_default(),
                        &note["params"],
                    );
                    let _ = cli
                        .send_raw(
                            &json!({"type": "control_request", "request_id": random_uuid(),
                            "request": {"subtype": "mcp_message", "server_name": SERVER_NAME,
                                "message": message}}),
                        )
                        .await;
                }) as futures::future::BoxFuture<'static, ()>
            };
            let response = match server
                // Keyed as `notifications/cancelled` names it: the JSON-RPC id, as JSON text.
                .request(
                    Some(generation),
                    id.to_string(),
                    &method,
                    &params,
                    &mut progress,
                )
                .await
            {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(Failed::Rpc(e)) => json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": e.code, "message": e.message}}),
                // A cancelled call gets no reply.
                Err(Failed::Cancelled) => return,
            };
            let _ = cli
                .send_raw(&super::control_success(
                    &request_id,
                    json!({"mcp_response": response}),
                ))
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_echoes_a_supported_revision_else_the_latest() {
        let r = initialize_result(&json!({"protocolVersion": "2025-06-18"}));
        assert_eq!(r["protocolVersion"], "2025-06-18");
        let r = initialize_result(&json!({"protocolVersion": "1999-01-01"}));
        assert_eq!(r["protocolVersion"], "2025-11-25");
        assert_eq!(
            r["serverInfo"],
            json!({"name": "paseo", "version": "2.0.0"})
        );
    }

    #[test]
    fn builtin_endpoint_yields_to_an_external_paseo_server() {
        let builtin = json!([{"name": "paseo", "type": "http", "url": "http://x/mcp",
            "headers": [{"name": "Authorization", "value": "Bearer t"}], "paseoBuiltin": true}]);
        let e = builtin_endpoint(&builtin).expect("builtin");
        assert_eq!(
            e.headers,
            vec![("Authorization".to_string(), "Bearer t".to_string())]
        );
        let both = json!([builtin[0].clone(), {"name": "paseo", "type": "http", "url": "http://y/mcp", "headers": []}]);
        assert!(builtin_endpoint(&both).is_none());
    }

    #[test]
    fn header_pairs_keeps_the_last_value_of_a_name() {
        let pairs = json!([{"name": "A", "value": "1"}, {"name": "B", "value": "2"}, {"name": "A", "value": "3"}]);
        assert_eq!(
            header_pairs(&pairs),
            vec![
                ("A".to_string(), "3".to_string()),
                ("B".to_string(), "2".to_string())
            ]
        );
    }

    #[test]
    fn unknown_methods_are_method_not_found() {
        assert_eq!(RpcFailure::method_not_found().code, -32601);
    }
}

#[cfg(test)]
mod http_tests {
    use std::sync::{Arc as StdArc, Mutex};

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// A daemon that answers `tools/call` by the scenario named in the call's arguments, and
    /// records each request's Authorization header.
    async fn daemon() -> (String, StdArc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = StdArc::new(Mutex::new(vec![]));
        let record = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let record = record.clone();
                tokio::spawn(async move { answer(&mut sock, &record).await });
            }
        });
        (url, seen)
    }

    async fn read_request(sock: &mut TcpStream) -> Option<(String, Value)> {
        let mut buf = vec![];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0u8; 1024];
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        while buf.len() < head_end + length {
            let mut chunk = [0u8; 1024];
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = serde_json::from_slice(&buf[head_end..]).ok()?;
        Some((head, body))
    }

    async fn answer(sock: &mut TcpStream, seen: &Mutex<Vec<String>>) {
        let Some((head, body)) = read_request(sock).await else {
            return;
        };
        if let Some(auth) = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
        {
            seen.lock().unwrap().push(auth.to_string());
        }
        let id = body["id"].clone();
        let scenario = body["params"]["arguments"]["scenario"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let progress = |n: i64| {
            format!(
                "data: {}\n",
                json!({"method": "notifications/progress",
                    "params": {"progressToken": "t1", "progress": n, "total": 3}})
            )
        };
        let reply = json!({"jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": "done"}]}});
        let stream = |body: String| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            )
        };
        let response = match scenario.as_str() {
            "ok" => {
                let text = json!({"jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": "ok"}]}})
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
            }
            "sse" => stream(format!("{}{}data: {reply}\n", progress(1), progress(2))),
            "noreply" => stream(progress(1)),
            "http500" => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope".into(),
            "redirect" => "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            "jsonerr" => {
                let text = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "boom"}}).to_string();
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
            }
            "badresult" => {
                let text = json!({"jsonrpc": "2.0", "id": id, "result": "not an object"}).to_string();
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
            }
            "slow" => {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let text = reply.to_string();
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
            }
            _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        };
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
    }

    fn endpoint(url: String) -> Endpoint {
        Endpoint {
            url,
            headers: vec![("Authorization".into(), "Bearer fake-token".into())],
        }
    }

    fn server(url: String) -> PaseoServer {
        PaseoServer::new(endpoint(url)).unwrap()
    }

    /// A client reads the system proxy from the environment when it is built. The crate forbids
    /// unsafe code, which setting a variable in this process would need, so the proxy is named
    /// in a child process: it builds the server and calls the daemon, and the parent checks the
    /// call reached the daemon and nothing reached the proxy.
    #[tokio::test]
    async fn the_daemon_is_reached_directly_even_with_a_system_proxy() {
        const CHILD: &str = "PASEO_MCP_PROXY_CHILD";
        if let Some(url) = std::env::var_os(CHILD) {
            let server = server(url.into_string().unwrap());
            let (result, _) = call(&server, "ok").await;
            assert_eq!(result.unwrap()["content"][0]["text"], "ok");
            return;
        }
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let reached = StdArc::new(Mutex::new(Vec::<String>::new()));
        let record = reached.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy.accept().await {
                let mut buf = vec![0u8; 4096];
                if let Ok(n) = sock.read(&mut buf).await {
                    record
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                }
            }
        });
        let (url, auth) = daemon().await;
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "claude_native::mcp::http_tests::the_daemon_is_reached_directly_even_with_a_system_proxy",
                "--nocapture",
            ])
            .env(CHILD, &url)
            .env("HTTP_PROXY", format!("http://{proxy_addr}"))
            // A NO_PROXY that covers loopback would send the call direct without the proxy.
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .status()
            .await
            .unwrap();
        assert!(status.success(), "the child call failed: {status}");
        assert_eq!(
            auth.lock().unwrap().as_slice(),
            ["authorization: Bearer fake-token"]
        );
        let reached = reached.lock().unwrap();
        assert!(
            reached.is_empty(),
            "the proxy received a request: {reached:?}"
        );
    }

    type Notes = StdArc<Mutex<Vec<Value>>>;

    fn sink() -> (
        Notes,
        impl FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send,
    ) {
        let notes: Notes = StdArc::new(Mutex::new(vec![]));
        let shared = notes.clone();
        let progress = move |note: Value| {
            let shared = shared.clone();
            Box::pin(async move { shared.lock().unwrap().push(note) })
                as futures::future::BoxFuture<'static, ()>
        };
        (notes, progress)
    }

    async fn call(server: &PaseoServer, scenario: &str) -> (Result<Value, Failed>, Vec<Value>) {
        let (notes, mut progress) = sink();
        let params = json!({"name": "x", "arguments": {"scenario": scenario},
            "_meta": {"progressToken": "t1"}});
        let result = server
            .request(Some(1), "1".into(), "tools/call", &params, &mut progress)
            .await;
        let notes = notes.lock().unwrap().clone();
        (result, notes)
    }

    fn rpc_error(result: Result<Value, Failed>) -> (i64, String) {
        match result {
            Err(Failed::Rpc(e)) => (e.code, e.message),
            other => panic!("expected an RPC error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_call_forwards_the_endpoint_headers_and_returns_the_result() {
        let (url, seen) = daemon().await;
        let (result, notes) = call(&server(url), "ok").await;
        assert_eq!(result.unwrap()["content"][0]["text"], "ok");
        assert!(notes.is_empty());
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["authorization: Bearer fake-token"]
        );
    }

    #[tokio::test]
    async fn progress_notes_arrive_before_the_reply() {
        let (url, _) = daemon().await;
        let (result, notes) = call(&server(url), "sse").await;
        assert_eq!(result.unwrap()["content"][0]["text"], "done");
        assert_eq!(
            notes,
            vec![
                json!({"method": "notifications/progress", "params": {"progressToken": "t1", "progress": 1, "total": 3}}),
                json!({"method": "notifications/progress", "params": {"progressToken": "t1", "progress": 2, "total": 3}}),
            ]
        );
    }

    #[tokio::test]
    async fn errors_map_as_the_worker_maps_them() {
        let (url, _) = daemon().await;
        let s = server(url);
        assert_eq!(
            rpc_error(call(&s, "http500").await.0),
            (-32603, "Paseo MCP returned HTTP 500".into())
        );
        assert_eq!(
            rpc_error(call(&s, "redirect").await.0),
            (-32603, "fetch failed".into())
        );
        assert_eq!(
            rpc_error(call(&s, "jsonerr").await.0),
            (-32603, "boom".into())
        );
        assert_eq!(
            rpc_error(call(&s, "badresult").await.0),
            (-32603, "Invalid Paseo MCP tool result".into())
        );
        assert_eq!(
            rpc_error(call(&s, "noreply").await.0),
            (-32603, "Paseo MCP closed the stream without a reply".into())
        );
    }

    #[tokio::test]
    async fn a_cancelled_call_sends_no_reply() {
        let (url, _) = daemon().await;
        let s = StdArc::new(server(url));
        let task = {
            let s = s.clone();
            tokio::spawn(async move { call(&s, "slow").await.0 })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        s.notify(1, "notifications/cancelled", &json!({"requestId": 1}));
        assert!(matches!(task.await.unwrap(), Err(Failed::Cancelled)));
    }

    #[tokio::test]
    async fn an_unknown_method_is_method_not_found() {
        let (url, _) = daemon().await;
        let (notes, mut progress) = sink();
        let _ = notes;
        let result = server(url)
            .request(
                None,
                "2".into(),
                "resources/list",
                &json!({}),
                &mut progress,
            )
            .await;
        assert_eq!(rpc_error(result), (-32601, "Method not found".into()));
    }

    #[tokio::test]
    async fn a_stuck_manifest_capture_gives_up_at_its_deadline() {
        // A daemon that accepts and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = vec![];
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let started = std::time::Instant::now();
        assert!(server(url).capture_manifest().await.is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn ending_a_cli_process_cancels_its_calls_without_a_reply() {
        let (url, _) = daemon().await;
        let s = StdArc::new(server(url));
        let task = {
            let s = s.clone();
            tokio::spawn(async move { call(&s, "slow").await.0 })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        s.end_generation(1);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("the call outlived its process")
            .unwrap();
        assert!(matches!(outcome, Err(Failed::Cancelled)));
    }

    #[tokio::test]
    async fn a_finished_call_leaves_a_newer_call_with_the_same_id_cancellable() {
        let (url, _) = daemon().await;
        let s = server(url);
        // The old call's entry is replaced by a newer call with the same key, then the old
        // call finishes: it must not remove the newer call's token.
        let (old, _) = s.register(Some(1), "1");
        let (_newer, token) = s.register(Some(1), "1");
        drop(old);
        s.cancel(1, &json!({"requestId": 1}));
        assert!(token.is_cancelled());
    }
}
