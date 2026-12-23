//! Orders of events that the parity recordings cannot force: a prompt right after an exit, input
//! whose tasks run out of order, and an exit while a launch finishes.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::AcpSide;
use super::ask_tests::Session;
use paseo_provider::acp::{Handler, STEER_METHOD};

/// Waits until `done`.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..5000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("no {what}");
}

/// The launches of the session, without those of the catalog.
fn starts(s: &Session) -> usize {
    std::fs::read_to_string(s.file("starts"))
        .unwrap_or_default()
        .lines()
        .filter(|args| args.contains("--permission-prompt-tool"))
        .count()
}

fn text(text: &str) -> Value {
    json!({"prompt": [{"type": "text", "text": text}]})
}

/// `handleRuntimeExit` (agent.ts) drops the query at the exit, so the next prompt launches.
#[tokio::test]
async fn a_prompt_right_after_an_idle_exit_launches_claude_again() {
    for code in ["0", "1"] {
        let id = "00000000-0000-4000-8000-000000000001";
        let say = [
            json!({"type": "system", "subtype": "init", "session_id": id, "model": "m", "tools": []}),
            json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok", "session_id": id}),
        ];
        let mut s = Session::open(&say).await;
        std::fs::write(s.file("quit"), code).unwrap();
        let first = s.call("first", "session/prompt", text("go")).await;
        assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
        let conn = s
            .inner
            .st()
            .turns
            .query
            .as_ref()
            .map(|q| q.conn.clone())
            .expect("the exit was handled before the prompt's reply");
        until("exit", || conn.has_exited()).await;
        std::fs::remove_file(s.file("quit")).unwrap();
        let second = s.call("second", "session/prompt", text("again")).await;
        assert_eq!(
            second["result"]["stopReason"], "end_turn",
            "{code}: {second}"
        );
        assert_eq!(starts(&s), 2);
        s.inner.close().await;
    }
}

/// The worker handles each line's first step in order. Here each request has its own task.
#[tokio::test]
async fn steers_and_a_stop_reach_claude_in_order() {
    let mut s = Session::open(&[]).await;
    s.prompt().await;
    until("prompt", || s.input().iter().any(|m| m["type"] == "user")).await;
    let side = Arc::new(AcpSide(s.inner.clone()));
    let steer = |name: &'static str| {
        let side = side.clone();
        let mut params = text(name);
        params["sessionId"] = json!(s.id);
        async move { side.handle(Some(json!(name)), STEER_METHOD, params).await }
    };
    side.arriving(STEER_METHOD, &json!("one"));
    side.arriving(STEER_METHOD, &json!("two"));
    let two = tokio::spawn(steer("two"));
    let stop = tokio::spawn({
        let (inner, id) = (s.inner.clone(), s.id.clone());
        async move {
            let conn = inner.acp.get().unwrap();
            let params = json!({"sessionId": id});
            AcpSide(inner.clone())
                .notification(conn, "session/cancel", params)
                .await;
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(steer("one").await.unwrap(), json!({"outcome": "injected"}));
    assert_eq!(two.await.unwrap().unwrap(), json!({"outcome": "injected"}));
    stop.await.unwrap();
    let withdraws = |m: &Value| {
        m["request"]["subtype"] == "cancel_async_message" || m["request"]["subtype"] == "interrupt"
    };
    until("stop", || s.input().iter().any(withdraws)).await;
    let seen: Vec<String> = s
        .input()
        .iter()
        .filter_map(|m| match m["type"].as_str() {
            Some("user") => m["message"]["content"][0]["text"]
                .as_str()
                .map(String::from),
            _ => withdraws(m).then(|| "stop".to_string()),
        })
        .take(4)
        .collect();
    assert_eq!(seen, ["go", "one", "two", "stop"]);
    s.inner.close().await;
}

/// In agent.ts `ensureQuery` returns the query whose pump then fails the turn.
#[tokio::test]
async fn an_exit_during_setup_launches_no_second_claude() {
    let server = json!([{"name": "x", "command": "true", "args": [], "env": []}]);
    let mut s = Session::open_with(&[], server).await;
    std::fs::write(s.file("mute"), "").unwrap();
    s.prompt().await;
    until("initialize", || !s.inner.st().controls.is_empty()).await;
    {
        // The answer and the exit both arrive before the launch goes on.
        let mut st = s.inner.st();
        for (_, (_, tx)) in std::mem::take(&mut st.controls) {
            let _ = tx.send(Ok(json!({"mcp_servers_applied": true})));
        }
        st.turns.child = None;
        st.turns.query.as_mut().unwrap().ended = Some(Some("Claude is gone".into()));
    }
    let reply = s.next(|f| f["id"] == "prompt").await;
    assert_eq!(reply["error"]["message"], "Claude is gone", "{reply}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(starts(&s), 1);
    s.inner.close().await;
}
