//! Runs a plugin as an external process: newline-delimited JSON-RPC 2.0 over stdin/stdout.
//!
//! Methods (daemon → plugin):
//!
//! - `initialize {}` → [`InitializeResult`]
//! - `workspace.archive.before {workspace}` → `{warnings}`
//! - `usage.discover {source, scope}` → `[UsageAccount]`
//! - `usage.fetch {source, scope, input}` → `UsageReport`
//!
//! Requests may overlap: each runs on its own task and answers when done, so a slow fetch never
//! holds up another. Errors use JSON-RPC codes: `-32700` parse error, `-32601` unknown method,
//! `-32602` bad params or unknown source, `-32000` a failed discovery.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::usage::{UsageScope, UsageSourceMeta};
use crate::{Plugin, PluginInfo, UsageSource};

pub const PARSE_ERROR: i64 = -32700;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const SOURCE_ERROR: i64 = -32000;

/// The answer to `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InitializeResult {
    pub info: PluginInfo,
    #[serde(default)]
    pub contributes: Contributes,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Contributes {
    #[serde(default)]
    pub usage_sources: Vec<UsageSourceMeta>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace_archive_before: bool,
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct DiscoverParams {
    source: String,
    scope: UsageScope,
}

#[derive(Deserialize)]
struct FetchParams {
    source: String,
    scope: UsageScope,
    #[serde(default)]
    input: Value,
}

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Serve `plugin` on stdin/stdout until the daemon closes stdin.
pub async fn serve(plugin: Arc<dyn Plugin>) -> anyhow::Result<()> {
    serve_io(plugin, tokio::io::stdin(), tokio::io::stdout()).await
}

/// [`serve`] over any reader and writer (tests use a pipe).
pub async fn serve_io<R, W>(plugin: Arc<dyn Plugin>, reader: R, writer: W) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let sources: Arc<HashMap<String, Arc<dyn UsageSource>>> = Arc::new(
        plugin
            .usage_sources()
            .into_iter()
            .map(|s| (s.meta().id, s))
            .collect(),
    );
    let archive = plugin.workspace_archive_before();
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let write = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(msg) = rx.recv().await {
            let mut line = serde_json::to_vec(&msg)?;
            line.push(b'\n');
            writer.write_all(&line).await?;
            writer.flush().await?;
        }
        anyhow::Ok(())
    });

    let mut tasks = tokio::task::JoinSet::new();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx
                    .send(reply(
                        Value::Null,
                        Err(RpcError::new(PARSE_ERROR, e.to_string())),
                    ))
                    .await;
                continue;
            }
        };
        let (plugin, sources, tx) = (plugin.clone(), sources.clone(), tx.clone());
        let archive = archive.clone();
        tasks.spawn(async move {
            let result = handle(
                &*plugin,
                archive.as_deref(),
                &sources,
                &req.method,
                req.params,
            )
            .await;
            // Notifications (no id) get no answer.
            if let Some(id) = req.id {
                let _ = tx.send(reply(id, result)).await;
            }
        });
        // Reap finished tasks so a long session does not keep their handles.
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    write.await??;
    Ok(())
}

fn reply(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
        Err(e) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": e.code, "message": e.message},
        }),
    }
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, RpcError> {
    serde_json::from_value(v).map_err(|e| RpcError::new(INVALID_PARAMS, e.to_string()))
}

fn source<'a>(
    sources: &'a HashMap<String, Arc<dyn UsageSource>>,
    id: &str,
) -> Result<&'a Arc<dyn UsageSource>, RpcError> {
    sources
        .get(id)
        .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("unknown usage source {id}")))
}

fn to_value(v: impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(SOURCE_ERROR, e.to_string()))
}

async fn handle(
    plugin: &dyn Plugin,
    archive: Option<&dyn crate::ArchiveCheck>,
    sources: &HashMap<String, Arc<dyn UsageSource>>,
    method: &str,
    p: Value,
) -> Result<Value, RpcError> {
    match method {
        "initialize" => {
            let mut usage_sources: Vec<UsageSourceMeta> =
                sources.values().map(|s| s.meta()).collect();
            usage_sources.sort_by(|a, b| a.id.cmp(&b.id));
            to_value(InitializeResult {
                info: plugin.info(),
                contributes: Contributes {
                    usage_sources,
                    workspace_archive_before: archive.is_some(),
                },
            })
        }
        "workspace.archive.before" => {
            let hook = archive.ok_or_else(|| RpcError::new(METHOD_NOT_FOUND, "No archive hook"))?;
            let workspace = params(p["workspace"].clone())?;
            let warnings = hook
                .check(&workspace)
                .await
                .map_err(|e| RpcError::new(SOURCE_ERROR, e.to_string()))?;
            Ok(json!({"warnings":warnings}))
        }
        "usage.discover" => {
            let p: DiscoverParams = params(p)?;
            let accounts = source(sources, &p.source)?
                .discover(&p.scope)
                .await
                .map_err(|e| RpcError::new(SOURCE_ERROR, format!("{e:#}")))?;
            to_value(accounts)
        }
        "usage.fetch" => {
            let p: FetchParams = params(p)?;
            to_value(source(sources, &p.source)?.fetch(&p.scope, &p.input).await)
        }
        other => Err(RpcError::new(
            METHOD_NOT_FOUND,
            format!("unknown method {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::usage::{ScopeKind, UsageAccount, UsageReport};

    struct Slow;

    #[async_trait::async_trait]
    impl UsageSource for Slow {
        fn meta(&self) -> UsageSourceMeta {
            UsageSourceMeta {
                id: "slow".into(),
                label: "Slow".into(),
                icon: None,
                provider: None,
                providers: vec!["claude".into()],
                locator_env_keys: Vec::new(),
                refresh: Default::default(),
                cache_ttl_ms: None,
            }
        }
        async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
            anyhow::ensure!(scope.env.contains_key("OK"), "no store");
            Ok(vec![UsageAccount {
                key: "a".into(),
                label: Some("A".into()),
                harness: None,
                provider: None,
                input: json!({"path": "x"}),
            }])
        }
        async fn fetch(&self, _scope: &UsageScope, input: &Value) -> UsageReport {
            if input["wait"].as_bool() == Some(true) {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            UsageReport::Error {
                error: input["say"].as_str().unwrap_or_default().into(),
                retry_at: None,
            }
        }
    }

    struct P;

    impl Plugin for P {
        fn info(&self) -> PluginInfo {
            PluginInfo {
                id: "p".into(),
                name: "P".into(),
                version: "1".into(),
            }
        }
        fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
            vec![Arc::new(Slow)]
        }
    }

    fn scope(ok: bool) -> Value {
        let mut env = std::collections::BTreeMap::new();
        if ok {
            env.insert("OK".to_string(), "1".to_string());
        }
        serde_json::to_value(UsageScope {
            home: "/h".into(),
            env,
            launch: None,
            kind: ScopeKind::Global,
        })
        .unwrap_or_default()
    }

    #[tokio::test]
    async fn round_trip_and_overlapping_requests() -> anyhow::Result<()> {
        let (daemon, plugin) = tokio::io::duplex(1 << 16);
        let (pr, pw) = tokio::io::split(plugin);
        let server = tokio::spawn(serve_io(Arc::new(P), pr, pw));
        let (dr, mut dw) = tokio::io::split(daemon);
        let mut lines = BufReader::new(dr).lines();
        let send = |v: Value| format!("{v}\n");
        let mut out = String::new();
        out += &send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
        out += &send(json!({"jsonrpc":"2.0","id":2,"method":"usage.fetch",
            "params":{"source":"slow","scope":scope(true),"input":{"wait":true,"say":"late"}}}));
        out += &send(json!({"jsonrpc":"2.0","id":3,"method":"usage.fetch",
            "params":{"source":"slow","scope":scope(true),"input":{"say":"early"}}}));
        out += &send(json!({"jsonrpc":"2.0","id":4,"method":"usage.discover",
            "params":{"source":"slow","scope":scope(true)}}));
        out += &send(json!({"jsonrpc":"2.0","id":5,"method":"usage.discover",
            "params":{"source":"slow","scope":scope(false)}}));
        out += &send(json!({"jsonrpc":"2.0","id":6,"method":"nope"}));
        out += &send(
            json!({"jsonrpc":"2.0","id":7,"method":"usage.fetch","params":{"source":"x","scope":scope(true)}}),
        );
        out += "not json\n";
        dw.write_all(out.as_bytes()).await?;

        let mut got = HashMap::new();
        let mut order = Vec::new();
        while got.len() < 8 {
            let line = lines
                .next_line()
                .await?
                .ok_or_else(|| anyhow::anyhow!("eof"))?;
            let v: Value = serde_json::from_str(&line)?;
            order.push(v["id"].clone());
            got.insert(v["id"].to_string(), v);
        }
        let init = &got["1"]["result"];
        assert_eq!(init["info"]["id"], "p");
        assert_eq!(init["contributes"]["usage_sources"][0]["id"], "slow");
        assert_eq!(
            got["3"]["result"],
            json!({"status":"error","error":"early"})
        );
        assert_eq!(got["2"]["result"]["error"], "late");
        // The slow fetch answered last.
        assert_eq!(order.last(), Some(&json!(2)));
        assert_eq!(got["4"]["result"][0]["key"], "a");
        assert_eq!(got["5"]["error"]["code"], SOURCE_ERROR);
        assert!(
            got["5"]["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("no store"))
        );
        assert_eq!(got["6"]["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(got["7"]["error"]["code"], INVALID_PARAMS);
        assert_eq!(got["null"]["error"]["code"], PARSE_ERROR);

        // Closing stdin ends `serve`.
        dw.shutdown().await?;
        tokio::time::timeout(Duration::from_secs(5), server).await???;
        Ok(())
    }
}
