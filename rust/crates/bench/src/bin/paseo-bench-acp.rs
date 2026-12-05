//! ACP agent for load tests. A prompt `stream <chunks> <per_sec> <bytes> [tool_every]`
//! streams `<chunks>` `agent_message_chunk`s of `<bytes>` bytes at `<per_sec>`
//! chunks per second; with `tool_every`, a completed tool call is interleaved
//! every that many chunks (each closes the open text item, like a real agent
//! alternating text and tools). A prompt without `stream` answers "ok". Cancel stops a stream.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn send(out: &Mutex<std::io::Stdout>, msg: &Value) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(o, "{msg}");
    let _ = o.flush();
}

fn update(out: &Mutex<std::io::Stdout>, sid: &str, u: Value) {
    send(
        out,
        &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":u}}),
    );
}

fn stream(
    out: &Mutex<std::io::Stdout>,
    sid: &str,
    args: &[&str],
    cancelled: &AtomicBool,
) -> &'static str {
    let n: u64 = args.first().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let rate: u64 = args
        .get(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
        .max(1);
    let bytes: usize = args
        .get(2)
        .and_then(|v| v.parse().ok())
        .unwrap_or(16)
        .max(1);
    let tool_every: u64 = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
    let start = Instant::now();
    let word = "lorem ipsum dolor sit amet consectetur ";
    for i in 0..n {
        if cancelled.load(Ordering::SeqCst) {
            return "cancelled";
        }
        let text: String = word
            .chars()
            .cycle()
            .skip((i % 7) as usize)
            .take(bytes)
            .collect();
        update(
            out,
            sid,
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
        );
        if tool_every > 0 && i > 0 && i % tool_every == 0 {
            let id = format!("t{i}");
            update(
                out,
                sid,
                json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"Read file","kind":"read","status":"in_progress","rawInput":{"path":"x"}}),
            );
            update(
                out,
                sid,
                json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"completed","rawOutput":{"bytes":3}}),
            );
        }
        // Pace against the start so the rate holds on average.
        let due = start + Duration::from_micros((i + 1) * 1_000_000 / rate);
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
    }
    "end_turn"
}

fn main() {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel::<Value>();
    let c2 = cancelled.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["method"] == "session/cancel" {
                c2.store(true, Ordering::SeqCst);
                continue;
            }
            if tx.send(msg).is_err() {
                break;
            }
        }
        std::process::exit(0);
    });
    let mut sessions = 0u64;
    while let Ok(msg) = rx.recv() {
        let Some(method) = msg["method"].as_str() else {
            continue;
        };
        let id = msg["id"].clone();
        let p = &msg["params"];
        match method {
            "initialize" => send(
                &out,
                &json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":1,"agentCapabilities":{
                    "loadSession": false, "promptCapabilities": {"image": false}, "mcpCapabilities": {"http": false}}}}),
            ),
            "session/new" => {
                sessions += 1;
                send(
                    &out,
                    &json!({"jsonrpc":"2.0","id":id,"result":{"sessionId": format!("bench-{}-{sessions}", std::process::id()),
                        "modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]}}}),
                );
            }
            "session/prompt" => {
                cancelled.store(false, Ordering::SeqCst);
                let sid = p["sessionId"].as_str().unwrap_or_default().to_string();
                let text = p["prompt"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let words: Vec<&str> = text.split_whitespace().collect();
                // The daemon puts its own instructions before the user's text, so the command
                // is the last `stream` in the prompt, not its first word.
                let reason = match words.iter().rposition(|w| *w == "stream") {
                    Some(at) => stream(&out, &sid, &words[at + 1..], &cancelled),
                    None => {
                        update(
                            &out,
                            &sid,
                            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}),
                        );
                        "end_turn"
                    }
                };
                send(
                    &out,
                    &json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":reason}}),
                );
            }
            _ if !id.is_null() => send(&out, &json!({"jsonrpc":"2.0","id":id,"result":{}})),
            _ => {}
        }
    }
}
