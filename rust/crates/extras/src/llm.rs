//! Structured generation (spec 2.17): one OpenAI-compatible chat completion with JSON output.
//!
//! The `LlmService` uses this host's key when it has one (read per call, so a
//! key stored with `groq.key.set` works at once) and otherwise sends the call
//! to a cluster host that has a key. `llm.generate` only ever uses the local
//! key, so a forwarded call cannot bounce between hosts.

use std::sync::Arc;

use async_trait::async_trait;
use paseo_core::services::LlmService;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{LlmConfig, Secret};
use crate::keys::GroqKeys;
use crate::peers::PeerCache;

/// Capability a host advertises when it has its own LLM key.
const CAPABILITY: &str = "llm";

struct GroqLlm {
    ctx: Ctx,
    http: reqwest::Client,
    url: String,
    model: String,
    keys: Arc<GroqKeys>,
    /// A peer with a key, for calls while this host has none.
    peer: PeerCache,
}

#[async_trait]
impl LlmService for GroqLlm {
    async fn generate_json(
        &self,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        match self.keys.llm() {
            Some(key) => self.local(&key, instructions, input, schema).await,
            None => self.forward(instructions, input, schema).await,
        }
    }
}

impl GroqLlm {
    async fn local(
        &self,
        key: &Secret,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        let resp = self
            .http
            .post(&self.url)
            .bearer_auth(key.expose())
            .json(&json!({
                "model": self.model,
                "temperature": 0.2,
                "messages": [
                    {"role": "system", "content": instructions},
                    {"role": "user", "content": input},
                ],
                // Best-effort mode: strict mode would reject any caller schema that
                // is not fully `required` with `additionalProperties: false`.
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {"name": "output", "schema": schema},
                },
            }))
            .send()
            .await
            .map_err(|e| ApiError::unavailable(format!("llm request failed: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ApiError::unavailable(format!("llm response: {e}")))?;
        if !status.is_success() {
            let snippet: String = text.chars().take(300).collect();
            return Err(ApiError::unavailable(format!(
                "llm returned {status}: {snippet}"
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ApiError::internal(format!("llm response: {e}")))?;
        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| ApiError::internal("llm response has no message content"))?;
        parse_json_content(content)
    }

    async fn forward(&self, instructions: &str, input: &str, schema: Value) -> ApiResult<Value> {
        let host = self.peer.get(&self.ctx).await.ok_or_else(|| {
            ApiError::unavailable(
                "no LLM configured in the cluster (set a Groq key on a host with groq.key.set or GROQ_API_KEY)",
            )
        })?;
        let params = json!({"instructions": instructions, "input": input, "schema": schema});
        let r = self
            .ctx
            .call(&Caller::Internal, Some(&host), "llm.generate", params)
            .await;
        if r.is_err() {
            self.peer.reset();
        }
        r
    }
}

/// Models sometimes wrap JSON in a Markdown fence even in JSON mode.
fn parse_json_content(content: &str) -> ApiResult<Value> {
    let s = content.trim();
    let s = s
        .strip_prefix("```json")
        .or_else(|| s.strip_prefix("```"))
        .and_then(|r| r.strip_suffix("```"))
        .unwrap_or(s)
        .trim();
    serde_json::from_str(s)
        .map_err(|e| ApiError::internal(format!("llm returned invalid JSON: {e}")))
}

#[derive(Deserialize, JsonSchema)]
struct GenerateParams {
    /// System instructions.
    instructions: String,
    /// The user input to transform.
    input: String,
    /// JSON Schema the output must follow.
    schema: Value,
}

pub fn register(
    ctx: &Ctx,
    reg: &mut Registry,
    http: reqwest::Client,
    cfg: LlmConfig,
    keys: Arc<GroqKeys>,
) -> anyhow::Result<()> {
    if keys.llm_in_config() {
        reg.capability(CAPABILITY);
    } else {
        let k = keys.clone();
        reg.dynamic_capability(move |_ctx| {
            let has = k.llm().is_some();
            async move {
                if has {
                    vec![CAPABILITY.to_string()]
                } else {
                    Vec::new()
                }
            }
        });
    }
    let svc = Arc::new(GroqLlm {
        ctx: ctx.clone(),
        http,
        url: cfg.url,
        model: cfg.model,
        keys,
        peer: PeerCache::new(CAPABILITY),
    });
    let dyn_svc: Arc<dyn LlmService> = svc.clone();
    ctx.services.put(dyn_svc);
    reg.method(
        "llm.generate",
        MethodOpts::internal(
            "One structured-generation call returning JSON that matches `schema`; this host's key only",
        ),
        move |_req, p: GenerateParams| {
            let svc = svc.clone();
            async move {
                let key = svc.keys.llm().ok_or_else(|| {
                    ApiError::unavailable("no LLM configured on this host (set a Groq key)")
                })?;
                svc.local(&key, &p.instructions, &p.input, p.schema).await
            }
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_and_plain_json() {
        assert_eq!(parse_json_content("{\"a\":1}").ok(), Some(json!({"a":1})));
        assert_eq!(
            parse_json_content("```json\n{\"a\":1}\n```").ok(),
            Some(json!({"a":1}))
        );
        assert_eq!(parse_json_content("```\n[1]\n```").ok(), Some(json!([1])));
        assert!(parse_json_content("nope").is_err());
    }
}
