//! Asks the parity recordings cannot show: where the worker leaves one hanging, and what the
//! SDK drops before the worker sees it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::io::{ReadHalf, WriteHalf};

use super::{AcpSide, Inner};
use paseo_provider::acp::{Adapter, Conn, Launch};

/// Records its arguments and its input, answers control requests unless `mute` exists, refuses a
/// mode while `refuse` exists, prints `before` and `after` around the answer to a mode, prints `say` for a prompt, and then exits with the code in `quit`.
const CLI: &str = r#"
echo "$*" >> "$DIR/starts"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$DIR/in"
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"control_request"'*)
      [ -e "$DIR/mute" ] && continue
      kind='"subtype":"success","response":{}'
      case "$line" in *set_permission_mode*)
        cat "$DIR/before" 2>/dev/null
        [ -e "$DIR/refuse" ] && kind='"subtype":"error","error":"no such mode"';;
      esac
      printf '{"type":"control_response","response":{"request_id":"%s",%s}}\n' "$id" "$kind"
      case "$line" in *set_permission_mode*) cat "$DIR/after" 2>/dev/null;; esac;;
    *'"type":"user"'*)
      cat "$DIR/say"
      [ -e "$DIR/quit" ] && exit "$(cat "$DIR/quit")";;
  esac
done
"#;

pub(super) struct Session {
    pub(super) inner: Arc<Inner>,
    dir: tempfile::TempDir,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
    pub(super) id: String,
}

impl Session {
    /// An open session whose Claude prints `say` for its first prompt.
    pub(super) async fn open(say: &[Value]) -> Self {
        Self::open_with(say, json!([])).await
    }

    pub(super) async fn open_with(say: &[Value], mcp: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let say: String = say.iter().map(|m| format!("{m}\n")).collect();
        std::fs::write(dir.path().join("say"), say).unwrap();
        let inner = Inner::new(&Launch {
            command: "sh".into(),
            args: vec!["-c".into(), CLI.into()],
            env: [("DIR".to_string(), dir.path().display().to_string())].into(),
            adapter: Adapter::Native(super::spawn),
            ..Default::default()
        });
        let (io, agent) = Conn::in_process_raw(Arc::new(AcpSide(inner.clone())));
        let _ = inner.acp.set(agent);
        let (read, write) = tokio::io::split(io);
        let mut s = Session {
            inner,
            lines: BufReader::new(read).lines(),
            write,
            id: String::new(),
            dir,
        };
        let cwd = s.dir.path().to_path_buf();
        let params = json!({"cwd": cwd, "mcpServers": mcp});
        let opened = s.call("open", "session/new", params).await;
        s.id = opened["result"]["sessionId"].as_str().unwrap().into();
        s
    }

    pub(super) fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    async fn send(&mut self, frame: Value) {
        let line = format!("{frame}\n");
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    pub(super) async fn request(&mut self, id: &str, method: &str, mut params: Value) {
        if !self.id.is_empty() {
            params["sessionId"] = json!(self.id);
        }
        self.send(json!({"id": id, "method": method, "params": params}))
            .await;
    }

    pub(super) async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
        self.request(id, method, params).await;
        self.next(|f| f["id"] == id && f.get("method").is_none())
            .await
    }

    async fn mode(&mut self, mode: &str) {
        let set = self
            .call(mode, "session/set_mode", json!({"modeId": mode}))
            .await;
        assert_eq!(set["result"], json!({}), "{set}");
    }

    pub(super) async fn prompt(&mut self) {
        let prompt = json!({"prompt": [{"type": "text", "text": "go"}]});
        self.request("prompt", "session/prompt", prompt).await;
    }

    pub(super) async fn next(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let find = async {
            loop {
                let line = self.lines.next_line().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if wanted(&frame) {
                    return frame;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), find)
            .await
            .expect("a frame")
    }

    pub(super) async fn ask(&mut self) -> Value {
        self.next(|f| f["method"] == "session/request_permission")
            .await
    }

    pub(super) async fn choose(&mut self, ask: &Value, option: &str) {
        self.send(json!({"id": ask["id"], "result": {
            "outcome": {"outcome": "selected", "optionId": option}}}))
            .await;
    }

    /// Claude's answer to the ask `id`, once it was sent one.
    pub(super) async fn answer(&self, id: &str) -> Value {
        for _ in 0..500 {
            if let Some(answer) = self.answers(id).pop() {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("Claude got no answer to {id}");
    }

    /// What Claude read, in order.
    pub(super) fn input(&self) -> Vec<Value> {
        std::fs::read_to_string(self.file("in"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    fn answers(&self, id: &str) -> Vec<Value> {
        self.input()
            .into_iter()
            .filter(|m| m["type"] == "control_response" && m["response"]["request_id"] == id)
            .collect()
    }
}

pub(super) fn ask(id: &str, tool: &str, input: Value) -> Value {
    json!({"type": "control_request", "request_id": id, "request": {
        "subtype": "can_use_tool", "tool_name": tool, "input": input, "tool_use_id": id, "decision_reason_type": "safetyCheck"}})
}

pub(super) fn bash(id: &str) -> Value {
    ask(id, "Bash", json!({"command": "ls"}))
}

/// Deliberately not the worker's behavior: there `setMode` throws after the ask was forgotten,
/// and Claude waits for an answer that never comes.
#[tokio::test]
async fn a_plan_whose_mode_change_fails_is_asked_again() {
    let mut s = Session::open(&[ask("c1", "ExitPlanMode", json!({"plan": "1. Go"}))]).await;
    s.mode("plan").await;
    s.prompt().await;
    let first = s.ask().await;
    std::fs::write(s.file("refuse"), "").unwrap();
    s.choose(&first, "implement").await;
    let again = s.ask().await;
    assert_eq!(again["params"], first["params"]);
    assert_eq!(s.answers("c1"), Vec::<Value>::new());
    assert_eq!(s.inner.st().session.as_ref().unwrap().mode, "plan");

    std::fs::remove_file(s.file("refuse")).unwrap();
    s.choose(&again, "implement").await;
    let answer = s.answer("c1").await;
    assert_eq!(answer["response"]["response"]["behavior"], "allow");
    assert_eq!(s.inner.st().session.as_ref().unwrap().mode, "acceptEdits");
    s.inner.close().await;
}

/// Claude answers the mode change and reports the mode in a status, in either order or not at
/// all. The runtime learns the mode once, and only when it changed.
#[tokio::test]
async fn the_mode_of_an_approved_plan_is_reported_once() {
    let status = |mode: &str| json!({"type": "system", "subtype": "status", "status": null, "permissionMode": mode});
    for report in [Some("before"), Some("after"), None] {
        // The status may be read before the answer is handled, or after.
        for _ in 0..10 {
            let mut s = Session::open(&[ask("c1", "ExitPlanMode", json!({"plan": "1. Go"}))]).await;
            s.mode("plan").await;
            s.prompt().await;
            let plan = s.ask().await;
            if let Some(file) = report {
                std::fs::write(s.file(file), format!("{}\n", status("acceptEdits"))).unwrap();
            }
            s.choose(&plan, "implement").await;
            s.answer("c1").await;
            // A request behind it all: every frame before its reply was sent before it.
            s.request(
                "stop",
                "_session/async_task/stop",
                json!({"asyncTaskId": "none"}),
            )
            .await;
            let mut modes = vec![];
            let seen = std::cell::RefCell::new(&mut modes);
            s.next(|f| {
                let update = &f["params"]["update"];
                if update["sessionUpdate"] == "current_mode_update" {
                    seen.borrow_mut().push(update["currentModeId"].clone());
                }
                f["id"] == "stop"
            })
            .await;
            assert_eq!(modes, ["acceptEdits"], "{report:?}");
            s.inner.close().await;
        }
    }
}

/// Asking without end would repeat every second under anything that answers by itself.
#[tokio::test]
async fn a_plan_whose_mode_fails_twice_or_unattended_is_denied() {
    for unattended in [false, true] {
        let mut s = Session::open(&[ask("c1", "ExitPlanMode", json!({"plan": "1. Go"}))]).await;
        s.mode("plan").await;
        s.prompt().await;
        std::fs::write(s.file("refuse"), "").unwrap();
        if unattended {
            let ask = s.ask().await;
            s.send(json!({"id": ask["id"], "result": {
                "outcome": {"outcome": "selected", "optionId": "implement"},
                "_meta": {"paseo": {"automatic": true}}}}))
                .await;
        } else {
            for _ in 0..2 {
                let ask = s.ask().await;
                s.choose(&ask, "implement").await;
            }
        }
        let answer = s.answer("c1").await["response"]["response"].clone();
        assert_eq!(answer["behavior"], "deny", "{answer}");
        let message = answer["message"].as_str().unwrap();
        assert!(message.contains("acceptEdits") && message.contains("no such mode"));
        assert!(s.inner.st().permissions.is_empty());
        assert_eq!(s.inner.st().session.as_ref().unwrap().mode, "plan");
        s.inner.close().await;
    }
}

/// The SDK's `handleControlRequest` skips a request it is still answering.
#[tokio::test]
async fn a_repeated_ask_is_shown_once() {
    let mut s = Session::open(&[bash("c1"), bash("c1"), bash("c2")]).await;
    s.prompt().await;
    let first = s.ask().await;
    let second = s.ask().await;
    assert_eq!(second["params"]["toolCall"]["toolCallId"], "c2");
    s.choose(&second, "allow_once").await;
    s.choose(&first, "allow_once").await;
    s.answer("c1").await;
    s.answer("c2").await;
    assert_eq!(s.answers("c1").len(), 1);
    s.inner.close().await;
}

/// The SDK's `handleControlRequest` skips what arrives after its query closed.
#[tokio::test]
async fn a_retired_process_gets_no_answer_even_under_bypass() {
    let mut s = Session::open(&[bash("live")]).await;
    s.mode("bypassPermissions").await;
    let (conn, live) = {
        let st = s.inner.st();
        let q = st.turns.query.as_ref().unwrap();
        (q.conn.clone(), q.generation)
    };
    s.inner
        .on_control_request(&conn, live - 1, bash("late"))
        .await;
    s.prompt().await;
    s.answer("live").await;
    assert_eq!(s.answers("late"), Vec::<Value>::new());
    s.inner.close().await;
}

/// The runtime answers an ask after its Claude is gone, and another one runs.
#[tokio::test]
async fn an_ask_ends_with_its_process() {
    let mut s = Session::open(&[ask("c1", "ExitPlanMode", json!({"plan": "1. Go"}))]).await;
    s.mode("bypassPermissions").await;
    s.mode("plan").await;
    s.prompt().await;
    let plan = s.ask().await;
    let conn = s.inner.st().turns.query.as_ref().unwrap().conn.clone();
    conn.kill().await;
    let withdrawn = s.next(|f| f["method"] == "$/cancel_request").await;
    assert_eq!(withdrawn["params"]["requestId"], plan["id"]);
    s.next(|f| f["id"] == "prompt").await;
    assert!(s.inner.st().permissions.is_empty());

    s.mode("default").await;
    let live = s.inner.st().generation;
    s.choose(&plan, "implement_resume").await;
    // A request behind the reply shows that it was read.
    let stop = json!({"asyncTaskId": "none"});
    s.call("stop", "_session/async_task/stop", stop).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.inner.st().session.as_ref().unwrap().mode, "default");
    assert_eq!(s.inner.st().generation, live);
    assert_eq!(s.answers("c1"), Vec::<Value>::new());
    s.inner.close().await;
}
