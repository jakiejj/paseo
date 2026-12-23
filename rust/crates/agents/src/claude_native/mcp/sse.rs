//! The reply reader of rs-worker-mcp.ts (`readReply`): a JSON body, or a server-sent
//! event stream whose `data:` lines are progress notes and then the reply.

use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Failed, RpcFailure};

/// The reply the daemon sent, as `response` in rs-worker-mcp.ts reads it.
pub(super) enum Reply {
    Result(Value),
    Error(String),
}

/// Decodes UTF-8 across chunk boundaries, as TextDecoderStream does: a sequence split by a
/// chunk waits for its rest, and an invalid byte becomes U+FFFD.
#[derive(Default)]
struct Utf8 {
    pending: Vec<u8>,
}

impl Utf8 {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending.clear();
                    return out;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&self.pending[..valid]).unwrap_or_default());
                    match e.error_len() {
                        // An incomplete sequence at the end: wait for the rest.
                        None => {
                            self.pending.drain(..valid);
                            return out;
                        }
                        Some(n) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid + n);
                        }
                    }
                }
            }
        }
    }
}

/// `response.parse` in rs-worker-mcp.ts, checked against the installed zod: an `error` with a
/// message wins over a result, a malformed error falls through to a present result, and an
/// object with neither (`{}`) fails.
fn parse_reply(value: &Value) -> Result<Reply, RpcFailure> {
    if let Some(message) = value["error"]
        .as_object()
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    {
        return Ok(Reply::Error(message.into()));
    }
    match value.get("result") {
        Some(result) => Ok(Reply::Result(result.clone())),
        None => Err(RpcFailure::internal("Invalid Paseo MCP reply")),
    }
}

/// `progress` in rs-worker-mcp.ts: a `notifications/progress` with an object `params`.
fn progress_note(value: &Value) -> Option<Value> {
    let params = value.get("params").filter(|p| p.is_object())?;
    (value["method"] == "notifications/progress")
        .then(|| serde_json::json!({"method": "notifications/progress", "params": params}))
}

/// Reads the reply of one forwarded call. Progress notes go to `progress` in order, before the reply.
pub(super) async fn read_reply(
    response: reqwest::Response,
    cancel: &CancellationToken,
    progress: &mut (dyn FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send),
) -> Result<Reply, Failed> {
    let is_stream = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if !is_stream {
        let body = tokio::select! {
            _ = cancel.cancelled() => return Err(Failed::Cancelled),
            b = response.bytes() => b,
        }
        .map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
        return parse_reply(&value).map_err(Failed::Rpc);
    }
    let mut chunks = response.bytes_stream();
    let mut utf8 = Utf8::default();
    let mut buffer = String::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(Failed::Cancelled),
            n = chunks.next() => n,
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
        buffer.push_str(&utf8.push(&chunk));
        // Complete lines only: the tail after the last newline waits for the next chunk.
        let Some(last) = buffer.rfind('\n') else {
            continue;
        };
        let complete: String = buffer.drain(..=last).collect();
        for line in complete.split('\n') {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let event: Value = serde_json::from_str(data)
                .map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
            match progress_note(&event) {
                Some(note) => progress(note).await,
                None => return parse_reply(&event).map_err(Failed::Rpc),
            }
        }
    }
    // The stream ended without a reply; text after its last newline was never a line.
    Err(Failed::Rpc(RpcFailure::internal(
        "Paseo MCP closed the stream without a reply",
    )))
}
