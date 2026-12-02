//! Structured generation on an agent's own provider (V3 W7), for hosts with
//! no `[llm]` endpoint or Groq key: summary seeds and workspace auto-names
//! work with whatever provider the user already runs.
//!
//! Each call starts the provider's adapter directly, as a catalog probe does,
//! never through [`crate::runtime::Agents`]: no agent row, no timeline, no
//! topic event, so it appears in no list. It runs in an empty temp dir with
//! no MCP servers, no file or terminal access, and every permission request
//! refused, sends one prompt, keeps the assistant text, then stops the
//! adapter and deletes the transcript the CLI wrote.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use paseo_core::services::ProviderLlm;
use paseo_core::{ApiError, ApiResult, Caller, Ctx};
use serde_json::{Value, json};

use crate::acp::{Conn, Handler, Launch, PROTOCOL_VERSION, RpcError};
use crate::providers::Providers;
use crate::{procs, sessions};

/// Whole call, adapter start included (an npx cold start is slow).
const TIMEOUT: Duration = Duration::from_secs(180);
const GRACE: Duration = Duration::from_secs(2);

pub struct AgentProviderLlm {
    pub ctx: Ctx,
    pub providers: Arc<Providers>,
}

#[async_trait]
impl ProviderLlm for AgentProviderLlm {
    async fn generate_json(
        &self,
        agent: &str,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        let provider = self.provider_of(agent).await?;
        let launch = self.providers.resolve_agent(&provider).await?;
        let prompt = prompt_text(instructions, input, &schema);
        let text = run(&self.ctx, &provider, &launch, &prompt).await?;
        parse_json(&text)
    }
}

impl AgentProviderLlm {
    /// The agent's provider, read along the cluster route; it must be
    /// installed here as well.
    async fn provider_of(&self, agent: &str) -> ApiResult<String> {
        let (host, id) = match agent.split_once('/') {
            Some((h, id)) => (h, id),
            None => (self.ctx.host_id.as_str(), agent),
        };
        let a = self
            .ctx
            .call(
                &Caller::Internal,
                Some(host),
                "agent.get",
                json!({"id": id}),
            )
            .await?;
        let provider = a["provider"].as_str().unwrap_or_default().to_string();
        if !self.providers.exists(&provider) {
            return Err(ApiError::unavailable(format!(
                "provider {provider:?} of agent {agent} is not installed on this host"
            )));
        }
        Ok(provider)
    }
}

fn prompt_text(instructions: &str, input: &str, schema: &Value) -> String {
    format!(
        "{instructions}\n\nDo not use any tools. Reply with only a JSON object matching this JSON Schema, no other text:\n{schema}\n\n<input>\n{input}\n</input>"
    )
}

/// Keeps the assistant text; refuses everything the agent asks for.
#[derive(Default)]
struct Collect {
    text: Mutex<String>,
}

#[async_trait]
impl Handler for Collect {
    async fn notification(&self, _conn: &Arc<Conn>, method: &str, params: Value) {
        let u = &params["update"];
        if method == "session/update" && u["sessionUpdate"] == "agent_message_chunk" {
            if let Some(t) = u["content"]["text"].as_str() {
                paseo_core::lock(&self.text).push_str(t);
            }
        }
    }
    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        _params: Value,
    ) -> Result<Value, RpcError> {
        match method {
            "session/request_permission" => Ok(json!({"outcome": {"outcome": "cancelled"}})),
            _ => Err(RpcError::method_not_found(method)),
        }
    }
    async fn closed(&self, _conn: &Arc<Conn>) {}
}

async fn run(ctx: &Ctx, provider: &str, launch: &Launch, prompt: &str) -> ApiResult<String> {
    let dir = tempfile::Builder::new()
        .prefix("paseo-llm-")
        .tempdir()
        .map_err(|e| ApiError::internal(format!("temp dir: {e}")))?;
    let handler = Arc::new(Collect::default());
    let conn = Conn::spawn(launch, dir.path(), handler.clone())
        .map_err(|e| ApiError::unavailable(format!("provider {provider}: {e}")))?;
    if let Some(pid) = conn.pid() {
        procs::record(ctx, pid, &format!("llm:{provider}")).await;
    }
    let cwd = dir.path().to_string_lossy().to_string();
    let turn = async {
        conn.request("initialize", initialize_params()).await?;
        let s = conn
            .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await?;
        let sid = s["sessionId"].as_str().unwrap_or_default().to_string();
        let r = conn
            .request(
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": prompt}]}),
            )
            .await?;
        Ok::<_, RpcError>((sid, r))
    };
    let res = tokio::select! {
        r = tokio::time::timeout(TIMEOUT, turn) => Some(r),
        _ = ctx.cancel.cancelled() => None,
    };
    conn.kill().await;
    if let Some(pid) = conn.pid() {
        procs::stop_group(pid, GRACE).await;
        procs::forget(ctx, pid).await;
    }
    let err = |m: String| ApiError::unavailable(format!("provider {provider}: {m}"));
    let sid = match res {
        None => return Err(err("daemon shutting down".into())),
        Some(Err(_)) => return Err(err(format!("no reply within {TIMEOUT:?}"))),
        Some(Ok(Err(e))) => return Err(err(e.to_string())),
        Some(Ok(Ok((sid, _)))) => sid,
    };
    remove_transcript(provider, launch, dir.path(), &sid).await;
    let text = std::mem::take(&mut *paseo_core::lock(&handler.text));
    if text.trim().is_empty() {
        return Err(err("empty reply".into()));
    }
    Ok(text)
}

/// No file or terminal access, no elicitation: the session gets nothing to act with.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
        },
        "clientInfo": {"name": "paseo", "version": paseo_protocol::BUILD_VERSION},
    })
}

/// The CLI's transcript would show up as an importable session; delete it
/// (and Claude Code's project folder for the temp dir).
async fn remove_transcript(provider: &str, launch: &Launch, cwd: &Path, sid: &str) {
    let env = launch.env.clone();
    let lookup = move |k: &str| env.get(k).cloned().or_else(|| std::env::var(k).ok());
    let Some(state) = sessions::state_dir(provider, &lookup) else {
        return;
    };
    let (provider, cwd, sid) = (provider.to_string(), cwd.to_path_buf(), sid.to_string());
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(p) = sessions::transcript_path(&provider, &state, &cwd, &sid) {
            let _ = std::fs::remove_file(&p);
            if provider == "claude"
                && let Some(project) = p.parent()
            {
                let _ = std::fs::remove_dir_all(project);
            }
        }
    })
    .await;
}

/// The first JSON object in the reply: models add prose or a Markdown fence.
fn parse_json(text: &str) -> ApiResult<Value> {
    let bad = || ApiError::unavailable("the provider did not reply with JSON");
    let s = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Ok(v);
    }
    let start = s.find('{').ok_or_else(bad)?;
    let mut de = serde_json::Deserializer::from_str(&s[start..]).into_iter::<Value>();
    match de.next() {
        Some(Ok(v)) => Ok(v),
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_json_in_a_reply() {
        assert_eq!(parse_json("{\"a\":1}").ok(), Some(json!({"a":1})));
        assert_eq!(
            parse_json("Here:\n```json\n{\"a\": {\"b\": \"}\"}}\n```\n").ok(),
            Some(json!({"a": {"b": "}"}}))
        );
        assert!(parse_json("no json").is_err());
    }
}
