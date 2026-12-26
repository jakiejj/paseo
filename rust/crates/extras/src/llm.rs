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

const CAPABILITY: &str = "llm";

enum Key {
    Groq(Arc<GroqKeys>),
    Own(Option<Secret>),
}

struct HttpLlm {
    ctx: Ctx,
    http: reqwest::Client,
    url: String,
    model: String,
    key: Key,
    peer: PeerCache,
}

#[async_trait]
impl LlmService for HttpLlm {
    fn configured(&self) -> bool {
        match &self.key {
            Key::Groq(k) => k.llm().is_some(),
            Key::Own(_) => true,
        }
    }

    async fn generate_json(
        &self,
        instructions: &str,
        input: &str,
        schema: Value,
    ) -> ApiResult<Value> {
        if self.configured() {
            self.local(instructions, input, schema).await
        } else {
            self.forward(instructions, input, schema).await
        }
    }
}

impl HttpLlm {
    fn key(&self) -> Option<Secret> {
        match &self.key {
            Key::Groq(k) => k.llm(),
            Key::Own(k) => k.clone(),
        }
    }

    async fn local(&self, instructions: &str, input: &str, schema: Value) -> ApiResult<Value> {
        let mut req = self.http.post(&self.url);
        if let Some(key) = self.key() {
            req = req.bearer_auth(key.expose());
        }
        let resp = req
            .json(&json!({
                "model": self.model,
                "temperature": 0.2,
                "messages": [
                    {"role": "system", "content": instructions},
                    {"role": "user", "content": input},
                ],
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
    let (url, groq) = cfg.endpoint()?;
    let key = if groq {
        Key::Groq(keys.clone())
    } else {
        Key::Own(cfg.key())
    };
    if !groq || keys.llm_in_config() {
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
    let model = cfg.model();
    let svc = Arc::new(HttpLlm {
        ctx: ctx.clone(),
        http,
        url,
        model,
        key,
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
                if !svc.configured() {
                    return Err(ApiError::unavailable(
                        "no LLM configured on this host (set a Groq key or [llm] base_url)",
                    ));
                }
                svc.local(&p.instructions, &p.input, p.schema).await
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
