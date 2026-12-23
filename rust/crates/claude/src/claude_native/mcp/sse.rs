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
    started: bool,
}

impl Utf8 {
    fn push(&mut self, bytes: &[u8]) -> String {
        let mut text = self.decode(bytes);
        if !self.started && !text.is_empty() {
            self.started = true;
            if text.starts_with('\u{feff}') {
                text.remove(0);
            }
        }
        text
    }

    fn decode(&mut self, bytes: &[u8]) -> String {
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

fn is_stream(content_type: Option<&str>, has_body: bool) -> bool {
    has_body && content_type.is_some_and(|v| v.starts_with("text/event-stream"))
}

/// Reads the reply of one forwarded call. Progress notes go to `progress` in order, before the reply.
pub(super) async fn read_reply(
    response: reqwest::Response,
    cancel: &CancellationToken,
    progress: &mut (dyn FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send),
) -> Result<Reply, Failed> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    // Fetch exposes a null body for these successful POST statuses, even
    // when a server included an event-stream content type.
    let has_body = !matches!(response.status().as_u16(), 204 | 205);
    if !is_stream(content_type, has_body) {
        let body = tokio::select! {
            _ = cancel.cancelled() => return Err(Failed::Cancelled),
            b = response.bytes() => b,
        }
        .map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|e| Failed::Rpc(RpcFailure::internal(e.to_string())))?;
        return parse_reply(&value).map_err(Failed::Rpc);
    }
    read_stream(response.bytes_stream(), cancel, progress).await
}

async fn read_stream(
    mut chunks: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
    cancel: &CancellationToken,
    progress: &mut (dyn FnMut(Value) -> futures::future::BoxFuture<'static, ()> + Send),
) -> Result<Reply, Failed> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REPLY: &str = "data: {\"result\":42}\n";
    const NOTE: &str =
        "data: {\"method\":\"notifications/progress\",\"params\":{\"n\":1},\"extra\":true}\n";

    fn stream(chunks: &[&str]) -> (Vec<Value>, Result<Reply, Failed>) {
        let mut notes = vec![];
        let chunks = futures::stream::iter(
            chunks
                .iter()
                .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk.as_bytes()))),
        );
        let reply = futures::executor::block_on(read_stream(
            chunks,
            &CancellationToken::new(),
            &mut |note| {
                notes.push(note);
                Box::pin(async {})
            },
        ));
        (notes, reply)
    }

    #[test]
    fn json_body_and_content_type() {
        assert!(!is_stream(Some("application/json"), true));
        assert!(!is_stream(Some("text/plain"), true));
        assert!(!is_stream(None, true));
        assert!(!is_stream(Some("text/event-stream"), false));
        assert!(is_stream(Some("text/event-stream; charset=utf-8"), true));
        for v in [json!(42), json!("json"), json!("missing"), Value::Null] {
            assert!(matches!(parse_reply(&json!({"result":v})),Ok(Reply::Result(r)) if r==v));
        }
    }

    #[test]
    fn first_matching_schema_wins() {
        assert!(
            matches!(parse_reply(&json!({"error":{"message":"oops"},"result":42})),Ok(Reply::Error(m)) if m=="oops")
        );
        assert!(
            matches!(parse_reply(&json!({"error":{},"result":42})),Ok(Reply::Result(v)) if v==42)
        );
        for invalid in [json!({}), json!(false), json!(42), json!([]), Value::Null] {
            assert!(matches!(parse_reply(&invalid),Err(e) if e.message=="Invalid Paseo MCP reply"));
        }
    }

    #[test]
    fn ordered_progress_then_first_reply() {
        let (notes, reply) = stream(&[
            NOTE,
            &format!("{}{REPLY}data:bad\n", NOTE.replace(":1", ":2")),
        ]);
        assert_eq!(
            notes,
            vec![
                json!({"method":"notifications/progress","params":{"n":1}}),
                json!({"method":"notifications/progress","params":{"n":2}}),
            ]
        );
        assert!(matches!(reply, Ok(Reply::Result(v)) if v==42));
    }

    #[test]
    fn split_lines_crlf_comments_and_bom() {
        for chunks in [
            vec!["da", "ta: {\"res", "ult\":42}", "\n"],
            vec!["data: {\"result\":42}\r\n"],
            vec![":comment\nevent: message\n data: bad\n", REPLY],
            vec!["\u{feff}", REPLY],
        ] {
            assert!(matches!(stream(&chunks).1,Ok(Reply::Result(v)) if v==42));
        }
    }

    #[test]
    fn stream_error_reply() {
        assert!(
            matches!(stream(&["data: {\"error\":{\"message\":\"oops\",\"code\":-1}}\n"]).1,Ok(Reply::Error(m)) if m=="oops")
        );
        assert!(
            matches!(stream(&["data: {\"method\":\"notifications/progress\",\"params\":[]}\n"]).1,Err(Failed::Rpc(e)) if e.message=="Invalid Paseo MCP reply")
        );
        assert!(matches!(stream(&["data: bad\n"]).1, Err(Failed::Rpc(_))));
    }

    #[test]
    fn close_drops_partial_line() {
        for chunks in [vec![], vec![NOTE], vec![REPLY.trim_end()]] {
            assert!(
                matches!(stream(&chunks).1, Err(Failed::Rpc(e)) if e.message=="Paseo MCP closed the stream without a reply")
            );
        }
    }

    #[test]
    fn split_utf8_and_replacement() {
        let mut decoder = Utf8::default();
        assert_eq!(decoder.push(&[0xef]), "");
        assert_eq!(decoder.push(&[0xbb, 0xbf, 0xc3]), "");
        assert_eq!(decoder.push(&[0xa9, 0xff]), "é\u{fffd}");
        assert_eq!(decoder.push(&[0xef, 0xbb, 0xbf]), "\u{feff}");
    }
}
