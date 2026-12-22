//! Drive `/mcp` over real HTTP against a real Ctx with fake methods.

use paseo_core::Permission;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, Ctx, Done, Empty, MethodOpts};
use reqwest::StatusCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, JsonSchema)]
struct EchoParams {
    /// Text to echo back.
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct EchoResult {
    text: String,
    caller: String,
}

struct Server {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    url: String,
    http: reqwest::Client,
}

async fn start() -> anyhow::Result<Server> {
    start_with(|_| {}).await
}

/// [`start`] plus extra methods registered by `extra`.
async fn start_with(extra: impl FnOnce(&mut paseo_core::Registry)) -> anyhow::Result<Server> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::load(dir.path())?;
    config.server.listen = "127.0.0.1:0".into();
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    reg.method(
        "test.echo",
        MethodOpts::agent("Echo text")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        |req, p: EchoParams| async move {
            Ok(EchoResult {
                text: p.text,
                caller: req.caller.name().to_string(),
            })
        },
    );
    reg.method(
        "test.secret",
        MethodOpts::client("Client-only tool").mcp(),
        |_req, _: Empty| async move {
            Ok(EchoResult {
                text: "secret".into(),
                caller: String::new(),
            })
        },
    );
    reg.method(
        "test.hidden",
        MethodOpts::agent("Not an MCP tool").permission(Permission::WorkspaceRead),
        |_req, _: Empty| async move { Ok(Done::ok()) },
    );
    reg.method(
        "test.fail",
        MethodOpts::agent("Always fails")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        |_req, _: Empty| async move { Err::<Done, _>(ApiError::not_found("no such thing")) },
    );
    // Echoes its params, so tests see what the MCP layer forwards.
    reg.method(
        "agent.wait",
        MethodOpts::agent("Fake wait")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        |_req, p: Value| async move { Ok(p) },
    );
    extra(&mut reg);
    paseo_mcp::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(Server {
        _dir: dir,
        ctx,
        url,
        http: reqwest::Client::new(),
    })
}

impl Server {
    async fn post(&self, token: &str, body: Value) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .http
            .post(&self.url)
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await?)
    }

    async fn rpc(&self, token: &str, method: &str, params: Value) -> anyhow::Result<Value> {
        let resp = self
            .post(
                token,
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        Ok(resp.json().await?)
    }
}

fn tool_names(list: &Value) -> Vec<String> {
    list["result"]["tools"]
        .as_array()
        .map(|t| {
            t.iter()
                .filter_map(|x| x["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn initialize_list_and_call() -> anyhow::Result<()> {
    let s = start().await?;
    let (_, client) = s.ctx.auth.issue_client("laptop").await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;

    // Auth.
    let r = s
        .http
        .post(&s.url)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = s
        .post(
            "psk_bogus",
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await?;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // No SSE stream.
    let r = s.http.get(&s.url).bearer_auth(&agent).send().await?;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);

    // initialize + session header.
    let r = s
        .post(
            &agent,
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        )
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers().get("mcp-session-id").is_some());
    let init: Value = r.json().await?;
    assert_eq!(init["id"], 0);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let r = s
        .post(
            &agent,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await?;
    assert_eq!(r.status(), StatusCode::ACCEPTED);

    let ping = s.rpc(&agent, "ping", Value::Null).await?;
    assert_eq!(ping["result"], json!({}));

    // tools/list: mcp methods only, filtered by the caller's permission.
    let list = s.rpc(&agent, "tools/list", json!({})).await?;
    let mut names = tool_names(&list);
    names.sort();
    assert_eq!(names, vec!["agent_wait", "test_echo", "test_fail"]);
    let echo = list["result"]["tools"]
        .as_array()
        .and_then(|t| t.iter().find(|x| x["name"] == "test_echo").cloned())
        .unwrap_or_default();
    assert_eq!(echo["description"], "Echo text");
    assert_eq!(echo["inputSchema"]["type"], "object");
    assert!(echo["inputSchema"]["properties"]["text"].is_object());
    assert!(echo["inputSchema"].get("$schema").is_none());
    assert!(echo["inputSchema"].get("title").is_none());

    let mut client_names = tool_names(&s.rpc(&client, "tools/list", json!({})).await?);
    client_names.sort();
    assert_eq!(
        client_names,
        vec!["agent_wait", "test_echo", "test_fail", "test_secret"]
    );

    // tools/call success.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi"}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(
        r["result"]["structuredContent"],
        json!({"text": "hi", "caller": "agent:a"})
    );
    let text = r["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        serde_json::from_str::<Value>(text)?,
        json!({"text": "hi", "caller": "agent:a"})
    );

    // Bad arguments and API errors are tool errors.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], true);
    let r = s
        .rpc(&agent, "tools/call", json!({"name": "test_fail"}))
        .await?;
    assert_eq!(r["result"]["isError"], true);
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("no such thing")
    );

    // An agent cannot call a client-only method; a client can.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_secret", "arguments": {}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], true);
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("forbidden")
    );
    let r = s
        .rpc(
            &client,
            "tools/call",
            json!({"name": "test_secret", "arguments": {}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(r["result"]["structuredContent"]["text"], "secret");

    // Non-mcp methods and unknown names are not reachable as tools.
    for name in ["test_hidden", "test.echo", "nope"] {
        let r = s
            .rpc(
                &client,
                "tools/call",
                json!({"name": name, "arguments": {}}),
            )
            .await?;
        assert_eq!(r["error"]["code"], -32602, "{name}");
    }

    // Unknown JSON-RPC method, parse error, batch.
    let r = s.rpc(&agent, "resources/list", json!({})).await?;
    assert_eq!(r["error"]["code"], -32601);
    let r = s
        .http
        .post(&s.url)
        .bearer_auth(&agent)
        .body("{not json")
        .send()
        .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(r.json::<Value>().await?["error"]["code"], -32700);
    let r = s
        .post(
            &agent,
            json!([
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}
            ]),
        )
        .await?;
    let batch: Value = r.json().await?;
    assert_eq!(batch.as_array().map(Vec::len), Some(2));
    assert_eq!(batch[1]["id"], 2);

    // A batch past the cap is refused whole; one at the cap runs.
    let pings = |n: usize| {
        Value::Array(
            (0..n)
                .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "ping"}))
                .collect(),
        )
    };
    let r = s.post(&agent, pings(paseo_mcp::MAX_BATCH + 1)).await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = r.json().await?;
    assert_eq!(v["error"]["code"], -32600, "{v}");
    let r = s.post(&agent, pings(paseo_mcp::MAX_BATCH)).await?;
    let v: Value = r.json().await?;
    assert_eq!(v.as_array().map(Vec::len), Some(paseo_mcp::MAX_BATCH));

    let r = s.post(&agent, json!([])).await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(r.json::<Value>().await?["error"]["code"], -32600);

    // A revoked token is rejected.
    s.ctx.auth.revoke_agent("agt_1").await?;
    let r = s
        .post(&agent, json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .await?;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    s.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn http_route_registered_through_call_local_registry() -> anyhow::Result<()> {
    // `rpc.list` (core, via call_local) reports MCP-exposed methods the same way tools/list does.
    let s = start().await?;
    let (_, client) = s.ctx.auth.issue_client("laptop").await?;
    let methods = s
        .ctx
        .call_local(
            paseo_core::Caller::client("t"),
            "rpc.list",
            Value::Null,
            None,
            None,
        )
        .await?;
    let mcp: Vec<String> = methods
        .as_array()
        .map(|m| {
            m.iter()
                .filter(|x| x["mcp"] == true)
                .filter_map(|x| x["name"].as_str().map(|n| n.replace('.', "_")))
                .collect()
        })
        .unwrap_or_default();
    let mut listed = tool_names(&s.rpc(&client, "tools/list", json!({})).await?);
    listed.sort();
    let mut mcp = mcp;
    mcp.sort();
    assert_eq!(listed, mcp);
    s.ctx.cancel.cancel();
    Ok(())
}

/// Records forwarded calls instead of reaching a real cluster.
#[derive(Default)]
struct FakeRouter {
    calls: std::sync::Mutex<Vec<(String, String, String, Value)>>,
}

#[async_trait::async_trait]
impl paseo_core::Router for FakeRouter {
    async fn call(
        &self,
        host: &str,
        caller: &paseo_core::Caller,
        method: &str,
        params: Value,
    ) -> paseo_core::ApiResult<Value> {
        paseo_core::lock(&self.calls).push((
            host.into(),
            caller.name().to_string(),
            method.into(),
            params,
        ));
        Ok(json!({"remote": host}))
    }
    async fn subscribe(
        &self,
        _host: &str,
        _caller: &paseo_core::Caller,
        _topic: &str,
        _params: Value,
        _from: Option<u64>,
    ) -> paseo_core::ApiResult<paseo_core::Subscription> {
        Err(ApiError::unavailable("no subscriptions in this test"))
    }
    fn cluster_id(&self) -> Option<String> {
        Some("cls_test".into())
    }
}

#[tokio::test]
async fn host_argument_routes_through_the_cluster() -> anyhow::Result<()> {
    let s = start().await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;

    // Every tool advertises the optional `host`.
    let list = s.rpc(&agent, "tools/list", json!({})).await?;
    for t in list["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        assert_eq!(
            t["inputSchema"]["properties"]["host"]["type"], "string",
            "{t}"
        );
    }

    // Without a cluster another host is unavailable, never silently local.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi", "host": "hst_other"}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], true);
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("not reachable")
    );

    let router = std::sync::Arc::new(FakeRouter::default());
    s.ctx.set_router(router.clone());
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi", "host": "hst_other"}}),
        )
        .await?;
    assert_eq!(
        r["result"]["structuredContent"],
        json!({"remote": "hst_other"})
    );
    let calls = paseo_core::lock(&router.calls).clone();
    assert_eq!(
        calls,
        vec![(
            "hst_other".to_string(),
            "agent:a".to_string(),
            "test.echo".to_string(),
            json!({"text": "hi"})
        )]
    );

    // This host's own id (or no host) runs locally; `host` is stripped.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi", "host": s.ctx.host_id}}),
        )
        .await?;
    assert_eq!(
        r["result"]["structuredContent"],
        json!({"text": "hi", "caller": "agent:a"})
    );
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi", "host": 3}}),
        )
        .await?;
    assert_eq!(r["error"]["code"], -32602);
    s.ctx.cancel.cancel();
    Ok(())
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct OwnHostParams {
    /// The method's own host, not a routing target.
    host: String,
}

/// A method whose params already have `host` keeps it: the schema is its own,
/// the value reaches the method, and the call never leaves this host.
#[tokio::test]
async fn own_host_field_runs_locally() -> anyhow::Result<()> {
    let s = start_with(|reg| {
        reg.method(
            "test.own_host",
            MethodOpts::agent("Has its own host param")
                .permission(Permission::WorkspaceRead)
                .mcp(),
            |_req, p: OwnHostParams| async move { Ok(p) },
        );
    })
    .await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    let router = std::sync::Arc::new(FakeRouter::default());
    s.ctx.set_router(router.clone());

    let list = s.rpc(&agent, "tools/list", json!({})).await?;
    let tool = list["result"]["tools"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["name"] == "test_own_host"))
        .cloned()
        .expect("test_own_host listed");
    assert_eq!(
        tool["inputSchema"]["properties"]["host"]["description"],
        "The method's own host, not a routing target.",
        "{tool}"
    );

    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_own_host", "arguments": {"host": "hst_other"}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"],
        json!({"host": "hst_other"})
    );
    assert!(paseo_core::lock(&router.calls).is_empty());
    s.ctx.cancel.cancel();
    Ok(())
}

/// `initialize` with a version this server does not speak (or none) answers
/// with the newest one it does.
#[tokio::test]
async fn initialize_falls_back_to_the_newest_version() -> anyhow::Result<()> {
    let s = start().await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    for params in [
        json!({"protocolVersion": "2099-01-01", "capabilities": {}}),
        json!({"protocolVersion": "1999-01-01", "capabilities": {}}),
        json!({"capabilities": {}}),
    ] {
        let r = s.rpc(&agent, "initialize", params.clone()).await?;
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18", "{params}");
    }
    s.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn protocol_version_header() -> anyhow::Result<()> {
    let s = start().await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let send = |version: &'static str| {
        s.http
            .post(&s.url)
            .bearer_auth(&agent)
            .header("MCP-Protocol-Version", version)
            .json(&ping)
            .send()
    };
    for v in ["2025-06-18", "2025-03-26", "2024-11-05"] {
        let r = send(v).await?;
        assert_eq!(r.status(), StatusCode::OK, "{v}");
    }
    for v in ["1999-01-01", "2099-01-01", ""] {
        let r = send(v).await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{v:?}");
        assert_eq!(r.json::<Value>().await?["error"]["code"], -32600);
    }
    // No header at all is fine (older clients).
    let r = s.post(&agent, ping.clone()).await?;
    assert_eq!(r.status(), StatusCode::OK);
    s.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn agent_wait_timeout_is_capped() -> anyhow::Result<()> {
    let s = start().await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    let wait = |args: Value| {
        s.rpc(
            &agent,
            "tools/call",
            json!({"name": "agent_wait", "arguments": args}),
        )
    };
    let r = wait(json!({"id": "agt_x", "timeout_ms": 8 * 60 * 60 * 1000})).await?;
    assert_eq!(
        r["result"]["structuredContent"]["timeout_ms"],
        paseo_mcp::MAX_WAIT_MS
    );
    let r = wait(json!({"id": "agt_x"})).await?;
    assert_eq!(
        r["result"]["structuredContent"]["timeout_ms"],
        paseo_mcp::MAX_WAIT_MS
    );
    let r = wait(json!({"id": "agt_x", "timeout_ms": 1000})).await?;
    assert_eq!(r["result"]["structuredContent"]["timeout_ms"], 1000);
    s.ctx.cancel.cancel();
    Ok(())
}

/// The real agent methods: the ones agents need are tools, the ones kept
/// from agents on purpose are not.
#[tokio::test]
async fn agent_tools_from_the_real_registry() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = Config::load(dir.path())?;
    config.server.listen = "127.0.0.1:0".into();
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    let mut reg = ctx.new_registry();
    paseo_agents::init(&ctx, &mut reg).await?;
    paseo_mcp::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let s = Server {
        url: format!("http://{}/mcp", listener.local_addr()?),
        _dir: dir,
        ctx: ctx.clone(),
        http: reqwest::Client::new(),
    };
    tokio::spawn(paseo_core::server::serve_on(ctx, listener));
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;

    let names = tool_names(&s.rpc(&agent, "tools/list", json!({})).await?);
    for want in [
        "agent_permissions",
        "agent_get",
        "provider_list",
        "agent_rename",
        "agent_delete",
        "agent_create",
        "agent_prompt",
        "agent_wait",
        "agent_timeline_get",
        "agent_permission_respond",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} missing: {names:?}");
    }
    // Answering is exposed but needs the user's grant (paseo_core::grants);
    // setting another agent's mode stays client-only.
    for never in ["agent_set_mode", "permission_grant_create"] {
        assert!(!names.iter().any(|n| n == never), "{never} exposed");
    }

    // provider_list carries models and modes, so agents can pick ids.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "provider_list", "arguments": {"probe": false}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], false, "{r}");
    let text = r["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    let providers: Value = serde_json::from_str(text)?;
    let first = &providers[0];
    assert!(first["id"].is_string(), "{providers}");
    assert!(first["models"].is_array() && first["modes"].is_array());

    // Scope stays with the daemon: an agent cannot delete one that is not its child.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "agent_delete", "arguments": {"id": "agt_other"}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], true, "{r}");
    s.ctx.cancel.cancel();
    Ok(())
}

/// `terminal_input` decodes the escapes its schema documents before the
/// method sees them: a model writes `\r` as two characters.
#[tokio::test]
async fn terminal_input_decodes_escapes() -> anyhow::Result<()> {
    let s = start_with(|reg| {
        reg.method(
            "terminal.input",
            MethodOpts::agent("Fake input")
                .permission(Permission::WorkspaceWrite)
                .mcp(),
            |_req, p: Value| async move { Ok(p) },
        );
    })
    .await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "terminal_input", "arguments": {"id": "t1", "data": r"echo hi\r\u0003"}}),
        )
        .await?;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"],
        json!({"id": "t1", "data": "echo hi\r\u{3}"})
    );
    s.ctx.cancel.cancel();
    Ok(())
}

/// TS `keeps a client with a 60 s tool timeout waiting while playback blocks the call`: a
/// call that asked for progress gets an SSE stream with `notifications/progress` well inside
/// a 60 s timeout that resets on progress, then its result. Without a progress token the
/// reply stays plain JSON.
#[tokio::test]
async fn slow_tool_reports_progress_to_a_client_that_asked() -> anyhow::Result<()> {
    let s = start_with(|reg| {
        reg.method(
            "test.slow",
            MethodOpts::agent("Blocks like a long spoken reply")
                .permission(Permission::WorkspaceRead)
                .mcp(),
            |_req, _: Empty| async move {
                tokio::time::sleep(std::time::Duration::from_secs(150)).await;
                Ok(Done::ok())
            },
        );
    })
    .await?;
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_1", "wks_1").await?;
    let call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": "test_slow", "arguments": {}, "_meta": {"progressToken": "tok"}}});
    // The stream opens at once, not when the tool is done.
    let mut resp =
        tokio::time::timeout(std::time::Duration::from_secs(60), s.post(&agent, call)).await??;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["content-type"].to_str()?,
        "text/event-stream"
    );
    // Skip the tool's 150 s. A paused clock also jumps while a real socket is busy, so
    // nothing here may wait with a timeout; the number of updates shows their interval.
    tokio::time::pause();
    let mut buf = String::new();
    let mut messages: Vec<Value> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        buf.push_str(std::str::from_utf8(&chunk)?);
        while let Some(end) = buf.find("\n\n") {
            let event: String = buf.drain(..end + 2).collect();
            for line in event.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    messages.push(serde_json::from_str(data.trim())?);
                }
            }
        }
    }
    let (result, progress) = messages
        .split_last()
        .ok_or_else(|| anyhow::anyhow!("empty stream"))?;
    assert_eq!(result["id"], 7, "{result}");
    assert_eq!(result["result"]["structuredContent"], json!({"ok": true}));
    // One every 10 s of the 150 s call; the last may lose to the result.
    assert!((14..=15).contains(&progress.len()), "{progress:?}");
    for (n, p) in progress.iter().enumerate() {
        assert_eq!(
            p,
            &json!({"jsonrpc": "2.0", "method": "notifications/progress",
                "params": {"progressToken": "tok", "progress": n + 1}})
        );
    }

    tokio::time::resume();

    // A client that does not accept a stream gets JSON, token or not.
    let plain = s
        .http
        .post(&s.url)
        .bearer_auth(&agent)
        .json(&json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {"name": "test_echo", "arguments": {"text": "hi"},
                "_meta": {"progressToken": "tok"}}}))
        .send()
        .await?;
    assert_eq!(
        plain.headers()["content-type"].to_str()?,
        "application/json"
    );
    let r: Value = plain.json().await?;
    assert_eq!(r["result"]["structuredContent"]["text"], "hi", "{r}");

    // No progress token: one JSON reply, as before.
    let r = s
        .rpc(
            &agent,
            "tools/call",
            json!({"name": "test_echo", "arguments": {"text": "hi"}}),
        )
        .await?;
    assert_eq!(r["result"]["structuredContent"]["text"], "hi", "{r}");
    s.ctx.cancel.cancel();
    Ok(())
}

async fn manage(s: &Server, method: &str, params: Value) -> paseo_core::ApiResult<Value> {
    s.ctx
        .call_local(
            paseo_core::Caller::client("owner").with_grants(Some(paseo_core::PermissionSet::ALL)),
            method,
            params,
            None,
            None,
        )
        .await
}

#[tokio::test]
async fn app_token_is_mcp_only_limited_and_revocable() -> anyhow::Result<()> {
    let s = start_with(|reg| {
        for (name, permission) in [
            ("agent.cancel", Permission::WorkspaceWrite),
            ("heartbeat.create", Permission::WorkspaceRead),
        ] {
            reg.method(
                name,
                MethodOpts::agent("Test restricted tool")
                    .permission(permission)
                    .mcp(),
                |_, _: Empty| async { Ok(Done::ok()) },
            );
        }
    })
    .await?;
    let status = manage(&s, "mcp_server.get_status", json!({})).await?;
    assert_eq!(status["status"]["enabled"], false);
    manage(&s, "mcp_server.configure", json!({"enabled":true})).await?;
    let grant = manage(
        &s,
        "mcp_server.tokens.create",
        json!({"label":"reader","permissions":["workspace.read"]}),
    )
    .await?;
    let token = grant["token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no token"))?;
    assert!(token.starts_with("pmcp_"));
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse()?);
    assert!(
        paseo_core::server::authenticate(&s.ctx, &headers, None)
            .await
            .is_err()
    );
    let list = s.rpc(token, "tools/list", json!({})).await?;
    assert_eq!(tool_names(&list), ["agent_wait"]);
    let ok = s
        .rpc(
            token,
            "tools/call",
            json!({"name":"agent_wait","arguments":{"timeout_ms":20}}),
        )
        .await?;
    assert_eq!(ok["result"]["isError"], false);
    for name in [
        "agent_cancel",
        "heartbeat_create",
        "mcp_server_tokens_create",
    ] {
        let denied = s
            .rpc(
                token,
                "tools/call",
                json!({"name":name,"arguments":{"host":"remote"}}),
            )
            .await?;
        assert_eq!(denied["error"]["code"], -32602);
    }
    let access = manage(&s, "mcp_server.access.list", json!({})).await?;
    assert!(!access.to_string().contains(token));
    assert!(access["credentials"][0]["lastUsedAt"].is_string());
    let body = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
    let (_, device) = s.ctx.auth.issue_client("existing").await?;
    manage(&s, "mcp_server.configure", json!({"enabled":false})).await?;
    assert_eq!(s.post(token, body.clone()).await?.status(), 404);
    assert_eq!(s.post(&device, body.clone()).await?.status(), 200);
    manage(&s, "mcp_server.configure", json!({"enabled":true})).await?;
    assert_eq!(s.post(token, body.clone()).await?.status(), 200);
    let revoked = manage(
        &s,
        "mcp_server.credentials.revoke",
        json!({"credentialId":grant["credential"]["id"]}),
    )
    .await?;
    assert_eq!(revoked["revoked"], true);
    assert_eq!(s.post(token, body).await?.status(), 401);
    s.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn app_grants_cannot_exceed_the_grantor() -> anyhow::Result<()> {
    let s = start().await?;
    let limited =
        paseo_core::Caller::client("limited").with_grants(Some(paseo_core::PermissionSet::of(&[
            Permission::AccessManage,
        ])));
    for (method, p) in [
        (
            "mcp_server.tokens.create",
            json!({"permissions":["workspace.write"],"label":"no"}),
        ),
        (
            "mcp_server.configure",
            json!({"auth":{"defaultPermissions":["workspace.write"]}}),
        ),
        ("mcp_server.configure", json!({"enabled":true})),
    ] {
        let r = s
            .ctx
            .call_local(limited.clone(), method, p, None, None)
            .await;
        assert_eq!(r.err().map(|e| e.code), Some("forbidden".into()));
    }
    let (_, agent) = s.ctx.auth.issue_agent("agent:a", "agt_a", "wks_a").await?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {agent}").parse()?);
    let caller = paseo_core::server::authenticate(&s.ctx, &headers, None)
        .await
        .map_err(|_| anyhow::anyhow!("agent auth"))?;
    assert!(
        s.ctx
            .call_local(caller, "mcp_server.access.list", json!({}), None, None)
            .await
            .is_err()
    );
    s.ctx.cancel.cancel();
    Ok(())
}

#[tokio::test]
async fn external_mcp_rejects_browser_origins_and_ignores_cookies() -> anyhow::Result<()> {
    let s = start().await?;
    let body = json!({"id":1,"jsonrpc":"2.0","method":"tools/list"});
    let url = format!("{}/agents", s.url);
    let request = || s.http.post(&url).json(&body);
    assert_eq!(request().send().await?.status(), 404);
    manage(
        &s,
        "mcp_server.configure",
        json!({"enabled":true,"auth":{"oauth":true},"publicUrl":"https://app.example"}),
    )
    .await?;
    let challenge = request()
        .header("x-forwarded-host", "app.example")
        .send()
        .await?;
    assert_eq!(challenge.status(), 401);
    assert!(
        challenge.headers()["www-authenticate"]
            .to_str()?
            .contains("https://app.example/.well-known/oauth-protected-resource")
    );
    let (_, device) = s.ctx.auth.issue_client("phone").await?;
    assert_eq!(request().bearer_auth(&device).send().await?.status(), 401);
    manage(&s,"mcp_server.configure",json!({"auth":{"bearerTokens":false,"oauth":false,"defaultPermissions":["workspace.read"]}})).await?;
    assert_eq!(
        request()
            .header("Origin", "http://localhost")
            .send()
            .await?
            .status(),
        403
    );
    let list: Value = request()
        .bearer_auth("pmcp_unknown")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tool_names(&list), ["agent_wait"]);
    let list: Value = s
        .http
        .post(&s.url)
        .header("cookie", format!("paseo_token={device}"))
        .json(&body)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tool_names(&list), ["agent_wait"]);
    s.ctx.cancel.cancel();
    Ok(())
}
