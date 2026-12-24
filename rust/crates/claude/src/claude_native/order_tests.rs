//! Orders of events that the parity recordings cannot force: a prompt right after an exit, input
//! whose tasks run out of order, and an exit while a launch finishes.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::AcpSide;
use super::ask_tests::{Session, bash};
use super::permissions;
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

// Port of agent.turn-routing.test.ts. The tests print Claude's output themselves, because they
// must name the prompt it belongs to and choose when it arrives.

const CLAUDE_ID: &str = "00000000-0000-4000-8000-000000000001";

fn init() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": CLAUDE_ID, "model": "m", "tools": []})
}

fn idle() -> Value {
    json!({"type": "system", "subtype": "session_state_changed", "state": "idle", "session_id": CLAUDE_ID})
}

fn success() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "session_id": CLAUDE_ID,
        "usage": {"input_tokens": 1, "output_tokens": 1}, "total_cost_usd": 0})
}

fn aborted() -> Value {
    json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
        "session_id": CLAUDE_ID, "errors": ["Error: Request was aborted."]})
}

fn says(text: &str) -> Value {
    json!({"type": "assistant", "session_id": CLAUDE_ID,
        "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
}

impl Session {
    /// Claude prints `messages`.
    fn print(&self, messages: &[Value]) {
        self.inner.with(|st| {
            let generation = st.generation;
            for msg in messages {
                st.pumped(&self.inner, generation, msg);
            }
        });
    }

    /// Sends the prompt `name` and waits until Claude has it. Returns its `command_lifecycle`.
    async fn send_prompt(&mut self, name: &str) -> impl Fn(&str) -> Value + use<> {
        self.request(name, "session/prompt", text(name)).await;
        let sent = |s: &Session| {
            s.input()
                .iter()
                .find(|m| m["message"]["content"][0]["text"] == name)
                .map(|m| m["uuid"].clone())
        };
        until(name, || sent(self).is_some()).await;
        let uuid = sent(self).unwrap();
        move |state| json!({"type": "command_lifecycle", "command_uuid": uuid, "state": state})
    }

    /// What the runtime sees until the prompt `name` is answered: Claude's text, turns it took on
    /// its own, and the answer.
    async fn seen_until(&mut self, name: &str) -> Vec<String> {
        let mut seen = vec![];
        loop {
            let frame = self.next(|_| true).await;
            if frame["id"] == name {
                let reason = frame["result"]["stopReason"].as_str();
                seen.push(format!("{name} {}", reason.unwrap_or("failed")));
                return seen;
            }
            let update = &frame["params"]["update"];
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => {
                    seen.push(update["content"]["text"].as_str().unwrap().into());
                }
                Some("async_task_spawned") => seen.push("own turn".into()),
                _ => {}
            }
        }
    }

    /// Claude asks for permission.
    fn can_use_tool(&self, ask: Value) {
        let generation = self.inner.st().generation;
        let id = ask["request_id"].as_str().unwrap();
        self.inner.can_use_tool(generation, id, &ask["request"]);
    }

    fn cancel(&self) -> impl Future<Output = ()> + use<> {
        let inner = self.inner.clone();
        async move { inner.interrupt(true, None).await }
    }
}

/// A session whose first prompt, alpha, is answered.
async fn after_alpha() -> Session {
    let mut s = Session::open(&[]).await;
    let alpha = s.send_prompt("alpha").await;
    s.print(&[
        alpha("queued"),
        alpha("started"),
        init(),
        success(),
        alpha("completed"),
        idle(),
    ]);
    assert_eq!(s.seen_until("alpha").await, ["alpha end_turn"]);
    s
}

/// Alpha is running and Claude has said something in it.
async fn during_alpha() -> (Session, impl Fn(&str) -> Value) {
    let mut s = Session::open(&[]).await;
    let alpha = s.send_prompt("alpha").await;
    s.print(&[alpha("queued"), alpha("started"), init(), says("WORKING")]);
    (s, alpha)
}

#[tokio::test]
async fn a_wake_up_does_not_answer_the_prompt_behind_it() {
    let mut s = after_alpha().await;
    let beta = s.send_prompt("beta").await;
    s.print(&[beta("queued"), init(), says("WAKE"), success()]);
    s.print(&[
        beta("started"),
        init(),
        says("ANSWER"),
        success(),
        beta("completed"),
        idle(),
    ]);
    assert_eq!(
        s.seen_until("beta").await,
        ["WAKE", "ANSWER", "beta end_turn"]
    );
    assert!(s.inner.st().turns.runs.is_idle());
    s.inner.close().await;
}

#[tokio::test]
async fn a_wake_up_can_ask_while_a_prompt_waits_behind_it() {
    let mut s = after_alpha().await;
    let beta = s.send_prompt("beta").await;
    s.print(&[beta("queued"), init(), says("WAKE")]);
    s.can_use_tool(bash("deploy"));
    let asked = s.ask().await;
    s.choose(&asked, "allow_once").await;
    let answer = s.answer("deploy").await;
    assert_eq!(
        answer["response"]["response"]["behavior"], "allow",
        "{answer}"
    );
    s.print(&[
        success(),
        beta("started"),
        init(),
        says("ANSWER"),
        success(),
    ]);
    assert_eq!(s.seen_until("beta").await, ["ANSWER", "beta end_turn"]);
    s.inner.close().await;
}

#[tokio::test]
async fn a_prompt_read_during_a_wake_up_ends_with_its_result() {
    let mut s = after_alpha().await;
    let beta = s.send_prompt("beta").await;
    s.print(&[
        beta("queued"),
        init(),
        says("WAKE"),
        beta("started"),
        says("ANSWER"),
    ]);
    // Claude finishes a prompt it merged into a running turn before that turn's one result.
    s.print(&[beta("completed"), success(), idle()]);
    assert_eq!(
        s.seen_until("beta").await,
        ["WAKE", "ANSWER", "beta end_turn"]
    );
    s.inner.close().await;
}

#[tokio::test]
async fn a_prompt_an_older_claude_merges_into_a_wake_up_still_ends() {
    let mut s = Session::open(&[]).await;
    let _ = s.send_prompt("alpha").await;
    s.print(&[init(), success(), idle()]);
    s.seen_until("alpha").await;
    s.print(&[init(), says("WAKE")]);
    let _ = s.send_prompt("beta").await;
    s.print(&[says("ANSWER"), success(), idle()]);
    assert_eq!(
        s.seen_until("beta").await,
        ["own turn", "WAKE", "ANSWER", "beta end_turn"]
    );
    s.inner.close().await;
}

#[tokio::test]
async fn a_stop_waits_until_claude_finished_the_turn() {
    let (s, _) = during_alpha().await;
    let mut stopping = tokio::spawn(s.cancel());
    let interrupted = |m: &Value| m["request"]["subtype"] == "interrupt";
    until("interrupt", || s.input().iter().any(interrupted)).await;
    let early = tokio::time::timeout(Duration::from_millis(100), &mut stopping).await;
    assert!(early.is_err(), "the stop ended before Claude did");
    s.print(&[aborted()]);
    let done = tokio::time::timeout(Duration::from_secs(1), stopping).await;
    done.expect("Claude finished").unwrap();
    s.inner.close().await;
}

#[tokio::test]
async fn late_output_of_a_stopped_turn_reaches_no_turn() {
    let (mut s, alpha) = during_alpha().await;
    let stopping = tokio::spawn(s.cancel());
    assert_eq!(s.seen_until("alpha").await, ["WORKING", "alpha cancelled"]);
    let beta = s.send_prompt("beta").await;
    s.print(&[beta("queued"), says("LATE"), success(), alpha("cancelled")]);
    s.print(&[beta("started"), init(), says("ANSWER"), success()]);
    assert_eq!(s.seen_until("beta").await, ["ANSWER", "beta end_turn"]);
    stopping.await.unwrap();
    s.inner.close().await;
}

#[tokio::test]
async fn a_stopped_turn_can_ask_nothing_but_its_live_helper_can() {
    let (mut s, _) = during_alpha().await;
    let stopping = tokio::spawn(s.cancel());
    s.seen_until("alpha").await;
    s.can_use_tool(bash("late"));
    let refused = s.answer("late").await;
    let refused = &refused["response"]["response"];
    assert_eq!(refused["behavior"], "deny");
    assert_eq!(refused["message"], permissions::CANCELED);
    let mut helper = bash("helper");
    helper["request"]["agent_id"] = json!("helper");
    s.can_use_tool(helper);
    let asked = s.ask().await;
    s.choose(&asked, "allow_once").await;
    let answer = s.answer("helper").await;
    assert_eq!(
        answer["response"]["response"]["behavior"], "allow",
        "{answer}"
    );
    s.print(&[aborted()]);
    stopping.await.unwrap();
    s.inner.close().await;
}

#[tokio::test]
async fn a_stopped_prompt_claude_announces_late_opens_no_turn() {
    let mut s = Session::open(&[]).await;
    let alpha = s.send_prompt("alpha").await;
    s.print(&[alpha("queued"), alpha("started")]);
    let stopping = tokio::spawn(s.cancel());
    assert_eq!(s.seen_until("alpha").await, ["alpha cancelled"]);
    let mut stopped = aborted();
    stopped["errors"] = json!(["prompt_check: the turn was stopped before its prompt was checked"]);
    s.print(&[init(), stopped, alpha("cancelled")]);
    stopping.await.unwrap();
    let beta = s.send_prompt("beta").await;
    s.print(&[
        beta("queued"),
        beta("started"),
        init(),
        says("ANSWER"),
        success(),
    ]);
    assert_eq!(s.seen_until("beta").await, ["ANSWER", "beta end_turn"]);
    s.inner.close().await;
}

#[tokio::test]
async fn idle_settles_a_stop_when_an_older_claude_reports_nothing_else() {
    let mut s = Session::open(&[]).await;
    let _ = s.send_prompt("alpha").await;
    let stopping = tokio::spawn(s.cancel());
    assert_eq!(s.seen_until("alpha").await, ["alpha cancelled"]);
    s.print(&[idle()]);
    stopping.await.unwrap();
    let _ = s.send_prompt("beta").await;
    s.print(&[init(), says("ANSWER"), success(), idle()]);
    assert_eq!(s.seen_until("beta").await, ["ANSWER", "beta end_turn"]);
    s.inner.close().await;
}

#[tokio::test]
async fn a_queued_prompt_claude_cancels_ends_its_turn() {
    let mut s = after_alpha().await;
    let beta = s.send_prompt("beta").await;
    s.print(&[beta("queued"), beta("cancelled")]);
    assert_eq!(s.seen_until("beta").await, ["beta cancelled"]);
    s.inner.close().await;
}
