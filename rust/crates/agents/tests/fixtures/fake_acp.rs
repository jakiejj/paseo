//! A scripted ACP agent for the integration tests. What a prompt does depends
//! on its text:
//! - contains "permission": a tool call that asks for permission first; with
//!   "withdraw" the agent withdraws the request with `$/cancel_request` after
//!   300ms and echoes the reply as `answer: <json>`; with "withdraw late"
//!   it waits for the reply, then withdraws the answered request and echoes
//!   the reply. "parallel permission" asks twice before waiting for either
//!   response; "session permission" offers an allow_always option; "speak
//!   permission" is for `mcp__paseo__speak`, named only in its `tool_call`.
//! - contains "question": an AskUserQuestion tool call asked as a form
//!   elicitation (as claude-agent-acp does); with "withdraw" the agent
//!   withdraws it with `$/cancel_request` after 300ms. The reply is echoed
//!   as `answer: <json>`
//! - contains "number form": a form elicitation with a number field
//! - contains "hang": waits for `session/cancel`; with "fail-on-cancel" it
//!   then fails the prompt with an error, as some adapters do. With
//!   `$FAKE_ACP_STEERING` a `_session/steering` message containing "finish"
//!   ends it instead
//! - contains "slow": streams for ~0.5s
//! - contains "run dry": fails after 0.5s as Claude does at its usage limit
//! - contains "long": streams 300 chunks of 1000 bytes, one every 10ms (~3s)
//! - contains "crash": exits with an error on stderr
//! - contains "relay": as agy 1.5.21 does, a subagent's `run_command` relayed
//!   onto this session as `<child-session-uuid>:<call-id>`, asking permission
//!   with only its id, between chunks of the parent's reply
//! - contains "background": as agy does, an in-progress `run_command` tool
//!   call (agy's own `name`), then `end_turn`; 300ms later the call
//!   completes, "Build finished." and a `usage_update` follow. With "daemon"
//!   the call has `IsDaemon: true` and nothing follows
//! - contains "stray text": after the prompt reply, streams `bg ` and
//!   `done` as out-of-turn assistant text (200ms and 250ms later), as
//!   adapters do for background work that finishes between turns
//! - contains "wake later": after the prompt reply, as Claude Code does when
//!   a background task it ran finishes: a `shell` async task ends, then a turn
//!   of its own streams `woke ` and, 700ms later, `up`. To a client with the
//!   AIR async tasks (`_meta.jetbrains.air`) the turn is an async task of
//!   type `turn`, spawned 200ms after the reply and completed 200ms after
//!   `up`, as claude-agent-acp reports it
//! - contains "Reply with only a JSON object" (checked first): a thought,
//!   then `{"summary", "title", "branch"}` in a Markdown fence
//! - contains "Run this shell command and reply with only its output" (the
//!   daemon upgrade canary): runs the command in the ```sh fence and replies
//!   with its output; with `$FAKE_ACP_LIE` it replies with something else
//! - anything else: thought, streamed echo, a tool call, a plan
//!
//! Every message received is appended to `$FAKE_ACP_LOG` when set; the
//! first line is `{method: "_env", params: {paseo: [names]}}`, the `PASEO*`
//! variables it was started with.
//! `$FAKE_ACP_INIT_DELAY_MS` delays the `initialize` reply.
//! `$FAKE_ACP_ERROR_KIND` fails every `session/prompt` with an internal
//! error whose `data.errorKind` is its value, as claude-agent-acp reports a
//! rate limit or a signed-out account.
//! `$FAKE_ACP_COMMANDS` sends an `available_commands_update` (a command and
//! a skill, as claude-agent-acp marks them) after `session/new` and
//! `session/load`.
//! `$FAKE_ACP_REPLAY_AFTER_LOAD` streams the loaded history after the
//! `session/load` reply, 50ms apart, as agy does, instead of before it; set to
//! `pause`, the second item comes 500ms after the first.
//! `$FAKE_ACP_SESSION_TITLE` sends a `session_info_update` with that title
//! on `session/load`, before the history.
//! `$FAKE_ACP_STATUS_AFTER_LOAD` sends a `session_info_update` every 50ms after
//! the `session/load` reply until the client sends anything.
//! `$FAKE_ACP_NO_HTTP_MCP` leaves `mcpCapabilities.http` out of `initialize`.
//! `$FAKE_ACP_CWD_MODELS` names the second model `model-for-<folder>`, after
//! the last component of the `session/new` cwd.
//! `$FAKE_ACP_CONFIG_MODELS` reports models only as a `configOptions` select
//! (like claude-agent-acp), adds a `thought_level` select `effort`, and
//! handles `session/set_config_option` for both. `$FAKE_ACP_MODE_OPTION`
//! adds the mode as a `mode` select too (like claude-agent-acp); set to `only`,
//! the session has no other mode list, as the native Codex adapter reports it.
//! `$FAKE_ACP_M2_EFFORT` gives model `m2` the efforts `medium` and `max`.
//! `session/set_model` fails for the model `$FAKE_ACP_REJECT_MODEL`.
//! `session/set_mode` fails while the file `$FAKE_ACP_FAIL_SET_MODE` exists.
//! `$FAKE_ACP_PERMISSION_ON_SET_MODE` makes `session/set_mode` send a
//! `session/request_permission` 300ms before its reply, without awaiting it.
//! `--version` prints `$FAKE_ACP_VERSION` (default 1.5.18) and exits, as
//! `agy --version` does.
//! `$FAKE_ACP_STEERING` advertises the steering extension (`_meta.steering`)
//! as claude-agent-acp and codex-acp do: `_session/steering` during a turn
//! answers `injected` and streams `steered: <text>`; between turns it
//! answers `promptRequired`.
//!
//! `crates/daemon/tests/e2e.rs` includes this file as a module and runs
//! `main` when its own binary is launched as the agent, hence `pub`.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Value, json};

struct Fake {
    rx: Receiver<Value>,
    backlog: VecDeque<Value>,
    next_id: u64,
    sessions: u64,
    cancelled: bool,
    /// A steer asked the running turn to finish.
    finish: bool,
    /// Current model when models are a config option.
    model: String,
    /// Current `effort` (thought level) config option.
    effort: String,
    speed: String,
    /// Current mode.
    mode: String,
    /// The client advertised the AIR async tasks.
    async_tasks: bool,
    lifecycle: bool,
    /// The client advertised AIR `backgroundSubagents`: a turn ends at its
    /// result while background subagents it spawned still run.
    background_subagents: bool,
}

fn config_models() -> bool {
    std::env::var_os("FAKE_ACP_CONFIG_MODELS").is_some()
}

fn log(msg: &Value) {
    if let Ok(path) = std::env::var("FAKE_ACP_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        // Discovery and the live session append to the same log. Formatting
        // directly into the file interleaves their JSON tokens.
        let _ = f.write_all(format!("{msg}\n").as_bytes());
    }
}

fn send(msg: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{msg}");
    let _ = out.flush();
}

fn reply(id: &Value, result: Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn update(sid: &str, update: Value) {
    send(
        &json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}}),
    );
}

fn chunk(sid: &str, kind: &str, text: &str) {
    update(
        sid,
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
    );
}

fn commands(sid: &str) {
    if std::env::var_os("FAKE_ACP_COMMANDS").is_none() {
        return;
    }
    update(
        sid,
        json!({"sessionUpdate": "available_commands_update", "availableCommands": [
            {"name": "review", "description": "Review a change", "input": {"hint": "<pr>"}},
            {"name": "paseo", "description": "Paseo reference",
             "_meta": {"jetbrains": {"air": {"skillPath": "/skills/paseo/SKILL.md"}}}},
        ]}),
    );
}

impl Fake {
    fn recv(&mut self) -> Option<Value> {
        if let Some(m) = self.backlog.pop_front() {
            return Some(m);
        }
        self.rx.recv().ok()
    }

    /// Wait for the response to our request `id`, noting cancels meanwhile.
    fn wait_response(&mut self, id: u64) -> Option<Value> {
        // A provider may have more than one request in flight.
        if let Some(index) = self
            .backlog
            .iter()
            .position(|m| m.get("method").is_none() && m["id"] == id)
        {
            return self.backlog.remove(index);
        }
        loop {
            let m = self.rx.recv().ok()?;
            if m["method"] == "session/cancel" {
                self.cancelled = true;
            } else if m.get("method").is_none() && m["id"] == id {
                return Some(m);
            } else {
                self.backlog.push_back(m);
            }
        }
    }

    /// A `session_info_update` (status, not history) every 50ms until the
    /// client sends anything, which is kept for the main loop.
    fn tick_status(&mut self, sid: &str) {
        loop {
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => {
                    self.backlog.push_back(m);
                    return;
                }
                Err(RecvTimeoutError::Timeout) => update(
                    sid,
                    json!({"sessionUpdate": "session_info_update", "title": "Working"}),
                ),
                Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
            }
        }
    }

    /// Sleep, but notice a cancel.
    fn pause(&mut self, ms: u64) {
        match self.rx.recv_timeout(Duration::from_millis(ms)) {
            Ok(m) if m["method"] == "session/cancel" => self.cancelled = true,
            Ok(m) if m["method"] == "_session/steering" => self.steered(&m),
            Ok(m) => self.backlog.push_back(m),
            Err(RecvTimeoutError::Timeout) => {}
            // The client went away.
            Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
        }
    }

    /// A `_session/steering` request during a turn.
    fn steered(&mut self, m: &Value) {
        let p = &m["params"];
        let sid = p["sessionId"].as_str().unwrap_or_default();
        let text: String = p["prompt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect();
        reply(&m["id"], json!({"outcome": "injected"}));
        chunk(sid, "agent_message_chunk", &format!("steered: {text}"));
        if text.contains("finish") {
            self.finish = true;
        }
    }

    fn config_options(&self) -> Value {
        let mut opts = self.model_options();
        if std::env::var_os("FAKE_ACP_MODE_OPTION").is_some()
            && let Some(a) = opts.as_array_mut()
        {
            a.push(
                json!({"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": self.mode, "options": [
                    {"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]}),
            );
        }
        if self.model == "m2"
            && std::env::var_os("FAKE_ACP_SPEED").is_some()
            && let Some(a) = opts.as_array_mut()
        {
            a.push(json!({"id":"speed", "name":"Speed", "type":"select",
                "currentValue":self.speed, "options":[
                    {"value":"normal","name":"Normal"}, {"value":"fast","name":"Fast"}]}));
        }
        opts
    }

    fn model_options(&self) -> Value {
        let second_model = std::env::var_os("FAKE_ACP_MODEL_FILE")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_else(|| "m2".into());
        json!([{"id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": self.model, "options": [
                    {"value": "m1", "name": "Model One"}, {"value": second_model, "name": "Model Two"}]},
               {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                "currentValue": self.effort, "options": self.efforts()}])
    }

    fn efforts(&self) -> Value {
        if self.model == "m2" && std::env::var_os("FAKE_ACP_M2_EFFORT").is_some() {
            return json!([{"value": "medium", "name": "Medium"}, {"value": "max", "name": "Max"}]);
        }
        json!([{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"},
               {"value": "high", "name": "High"}])
    }

    fn session(&mut self) -> Value {
        if std::env::var("FAKE_ACP_MODE_OPTION").is_ok_and(|v| v == "only") {
            return json!({"configOptions": self.config_options()});
        }
        if config_models() {
            return json!({
                "modes": {"currentModeId": "default", "availableModes": [
                    {"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]},
                "configOptions": self.config_options(),
            });
        }
        json!({
            "modes": {"currentModeId": "default", "availableModes": [
                {"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]},
            "models": {"currentModelId": "m1", "availableModels": [
                {"modelId": "m1", "name": "Model One"}, {"modelId": "m2", "name": "Model Two"}]},
        })
    }

    fn prompt(&mut self, sid: &str, text: &str) -> &'static str {
        self.cancelled = false;
        self.finish = false;
        // Structured generation (V3 W7): a fenced JSON reply after a thought.
        // First, since the input it quotes can hold any of the words below.
        if text.contains("Reply with only a JSON object") {
            chunk(sid, "agent_thought_chunk", "thinking about JSON");
            chunk(
                sid,
                "agent_message_chunk",
                "```json\n{\"summary\": \"Fake summary\", ",
            );
            chunk(
                sid,
                "agent_message_chunk",
                "\"title\": \"Fake title\", \"branch\": \"fix/fake\"}\n```",
            );
            return "end_turn";
        }
        // The daemon upgrade canary: run the fenced command, reply with its
        // output (with `$FAKE_ACP_LIE`, reply with something else).
        if text.contains("Run this shell command and reply with only its output") {
            let cmd = text
                .split("```sh\n")
                .nth(1)
                .and_then(|r| r.split("\n```").next())
                .unwrap_or_default();
            let out = std::process::Command::new("sh")
                .args(["-c", cmd])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let reply = if std::env::var_os("FAKE_ACP_LIE").is_some() {
                "I would rather not".to_string()
            } else {
                out
            };
            chunk(sid, "agent_message_chunk", &reply);
            return "end_turn";
        }
        if text.contains("crash") {
            eprintln!("boom: simulated crash");
            std::process::exit(3);
        }
        // claude-agent-acp without the subagents capability: a subagent's
        // updates reach the root session, each stamped with the Agent call it
        // runs under (`_meta.claudeCode.parentToolUseId`), between the
        // parent's own message chunks. A late update can lose the stamp.
        if text.contains("subagent") {
            let sub = json!({"claudeCode": {"parentToolUseId": "agent-1"}});
            update(
                sid,
                json!({"sessionUpdate": "tool_call", "toolCallId": "agent-1", "title": "Agent",
                       "kind": "think", "status": "in_progress",
                       "rawInput": {"description": "explore", "run_in_background": true},
                       "_meta": {"claudeCode": {"toolName": "Agent"}}}),
            );
            chunk(sid, "agent_message_chunk", "Started the explorer. ");
            update(
                sid,
                json!({"sessionUpdate": "tool_call", "toolCallId": "sub-1", "title": "ls",
                       "kind": "execute", "status": "in_progress", "rawInput": {"command": "ls"},
                       "_meta": sub}),
            );
            update(
                sid,
                json!({"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": "subagent text"}, "_meta": sub}),
            );
            chunk(sid, "agent_message_chunk", "Meanwhile I keep ");
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "sub-1",
                       "status": "completed", "_meta": sub}),
            );
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "sub-1", "status": "completed"}),
            );
            chunk(sid, "agent_message_chunk", "working.");
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "agent-1", "status": "completed"}),
            );
            return "end_turn";
        }
        // agy 1.5.21: a subagent's approval-gated `run_command` is relayed onto
        // the parent session as `<child-session-uuid>:<call-id>` while the
        // parent streams Markdown, splitting a link and a code span
        // (`plugins/antigravity-provider/server/provider.test.ts`).
        if text.contains("relay") {
            let parent = "call_14389259621460517779";
            let child = "277a0473-70f4-44e7-8ba7-2c24228b71df:call_8302772568382536906";
            update(
                sid,
                json!({"sessionUpdate": "tool_call", "toolCallId": parent, "name": "invoke_subagent",
                       "title": "Invoke subagent", "kind": "other", "status": "in_progress",
                       "rawInput": {"Prompt": "check host"}}),
            );
            chunk(
                sid,
                "agent_message_chunk",
                "Compare against [local.txt](file:///tmp/agy-probe-1",
            );
            update(
                sid,
                json!({"sessionUpdate": "tool_call", "toolCallId": child, "name": "run_command",
                       "title": "Run cat /etc/hostname", "kind": "execute", "status": "pending",
                       "rawInput": {"CommandLine": "cat /etc/hostname"}}),
            );
            let id = self.next_id;
            self.next_id += 1;
            send(
                &json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
                    "sessionId": sid,
                    "toolCall": {"toolCallId": child},
                    "options": [
                        {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                }}),
            );
            if self.wait_response(id).is_none() {
                return "cancelled";
            }
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": child, "status": "in_progress"}),
            );
            chunk(sid, "agent_message_chunk", "1541/local.txt) after `SIG");
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": child, "status": "completed",
                       "rawOutput": {"output": "host\n", "exit_code": 0}}),
            );
            chunk(sid, "agent_message_chunk", "INT`.");
            update(
                sid,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": parent, "status": "completed"}),
            );
            return "end_turn";
        }
        if text.contains("background") {
            let daemon = text.contains("daemon");
            update(
                sid,
                json!({"sessionUpdate": "tool_call", "toolCallId": "bg-1", "name": "run_command",
                       "title": "Background build", "kind": "execute", "status": "in_progress",
                       "rawInput": {"CommandLine": "sleep 1", "IsDaemon": daemon}}),
            );
            return "end_turn";
        }
        if text.contains("hang") {
            while !self.cancelled && !self.finish {
                self.pause(1000);
            }
            return if self.cancelled {
                "cancelled"
            } else {
                "end_turn"
            };
        }
        if text.contains("permission") {
            let id = self.next_id;
            let count = if text.contains("parallel permission") {
                2
            } else {
                1
            };
            let mut options = vec![
                json!({"optionId": "allow", "name": "Allow", "kind": "allow_once"}),
                json!({"optionId": "reject", "name": "Reject", "kind": "reject_once"}),
            ];
            if text.contains("session permission") {
                options.push(json!({"optionId": "allow_always", "name": "Allow for session", "kind": "allow_always"}));
            }
            for n in 0..count {
                let call = format!("p{}", n + 1);
                let tool_call = if text.contains("speak permission") {
                    json!({"sessionUpdate": "tool_call", "toolCallId": call, "title": "mcp__paseo__speak", "kind": "other", "status": "pending",
                        "_meta": {"claudeCode": {"toolName": "mcp__paseo__speak"}}})
                } else {
                    json!({"sessionUpdate": "tool_call", "toolCallId": call, "title": "Edit main.rs", "kind": "edit", "status": "pending"})
                };
                update(sid, tool_call);
                send(
                    &json!({"jsonrpc": "2.0", "id": self.next_id, "method": "session/request_permission", "params": {
                        "sessionId": sid,
                        "toolCall": {"toolCallId": call, "rawInput": {"path": "main.rs"}, "content": [
                            {"type": "diff", "path": "main.rs", "oldText": "a", "newText": "b"}]},
                        "options": options,
                    }}),
                );
                self.next_id += 1;
            }
            if text.contains("withdraw late") {
                let Some(resp) = self.wait_response(id) else {
                    return "cancelled";
                };
                send(
                    &json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}),
                );
                let answer = resp.get("result").or_else(|| resp.get("error"));
                chunk(
                    sid,
                    "agent_message_chunk",
                    &format!("answer: {}", answer.unwrap_or(&Value::Null)),
                );
                return "end_turn";
            }
            if text.contains("withdraw") {
                self.pause(300);
                send(
                    &json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}),
                );
                let Some(resp) = self.wait_response(id) else {
                    return "cancelled";
                };
                let answer = resp.get("result").or_else(|| resp.get("error"));
                chunk(
                    sid,
                    "agent_message_chunk",
                    &format!("answer: {}", answer.unwrap_or(&Value::Null)),
                );
                return "end_turn";
            }
            for n in 0..count {
                let Some(resp) = self.wait_response(id + n) else {
                    return "cancelled";
                };
                let outcome = &resp["result"]["outcome"];
                if outcome["outcome"] == "cancelled" || self.cancelled {
                    return "cancelled";
                }
                let answer = outcome["optionId"].as_str();
                let allowed = matches!(answer, Some("allow" | "allow_always"));
                let status = if allowed { "completed" } else { "failed" };
                update(
                    sid,
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": format!("p{}", n + 1), "status": status}),
                );
                let message = match answer {
                    Some("allow_always") => "granted for session",
                    Some("allow") => "edited",
                    _ => "skipped",
                };
                chunk(sid, "agent_message_chunk", message);
            }
            return "end_turn";
        }
        if text.contains("question") || text.contains("number form") {
            let reply = if text.contains("number form") {
                self.elicit(&json!({"sessionId": sid, "mode": "form", "message": "How many?",
                    "requestedSchema": {"type": "object", "properties": {"n": {"type": "number"}}}}))
            } else {
                self.ask_questions(sid, text.contains("withdraw"))
            };
            let Some(reply) = reply else {
                return "cancelled";
            };
            let answer = reply.get("result").or_else(|| reply.get("error"));
            chunk(
                sid,
                "agent_message_chunk",
                &format!("answer: {}", answer.unwrap_or(&Value::Null)),
            );
            return "end_turn";
        }
        if text.contains("long") {
            let block = "x".repeat(999);
            for i in 0..300 {
                chunk(sid, "agent_message_chunk", &format!("{}{block}", i % 10));
                self.pause(10);
                if self.cancelled {
                    return "cancelled";
                }
            }
            return "end_turn";
        }
        if text.contains("slow") {
            for i in 0..5 {
                chunk(sid, "agent_message_chunk", &format!("part{i} "));
                self.pause(100);
                if self.cancelled {
                    return "cancelled";
                }
            }
            return "end_turn";
        }
        chunk(sid, "agent_thought_chunk", "thinking");
        chunk(sid, "agent_message_chunk", "Echo: ");
        chunk(sid, "agent_message_chunk", text);
        update(
            sid,
            json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read README.md", "kind": "read",
                   "status": "in_progress", "rawInput": {"path": "README.md"}}),
        );
        update(
            sid,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "rawOutput": {"bytes": 3}}),
        );
        update(
            sid,
            json!({"sessionUpdate": "plan", "entries": [{"content": "answer", "priority": "high", "status": "completed"}]}),
        );
        chunk(sid, "agent_message_chunk", "Done.");
        "end_turn"
    }

    /// Send `elicitation/create` and wait for the reply message.
    fn elicit(&mut self, params: &Value) -> Option<Value> {
        let id = self.next_id;
        self.next_id += 1;
        send(
            &json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": params}),
        );
        self.wait_response(id)
    }

    /// claude-agent-acp's AskUserQuestion: the tool call, then its form.
    fn ask_questions(&mut self, sid: &str, withdraw: bool) -> Option<Value> {
        let opts = |labels: &[&str]| -> Vec<Value> {
            labels
                .iter()
                .map(|l| json!({"label": l, "description": format!("about {l}")}))
                .collect()
        };
        let questions = json!([
            {"question": "Which path should we take?", "header": "Path", "multiSelect": false,
             "options": opts(&["Narrow", "Wide"])},
            {"question": "Which languages?", "header": "Langs", "multiSelect": true,
             "options": opts(&["Rust", "Go", "Zig"])},
            {"question": "Which database?", "header": "DB", "multiSelect": false,
             "options": opts(&["Postgres", "SQLite"])},
        ]);
        update(
            sid,
            json!({"sessionUpdate": "tool_call", "toolCallId": "q1", "title": "AskUserQuestion", "kind": "other",
                   "status": "pending", "rawInput": {"questions": questions}}),
        );
        let mut properties = serde_json::Map::new();
        for (n, q) in questions.as_array().into_iter().flatten().enumerate() {
            let options: Vec<Value> = q["options"].as_array().into_iter().flatten()
                .map(|o| json!({"const": o["label"], "title": o["label"], "description": o["description"]}))
                .collect();
            let field = if q["multiSelect"] == true {
                json!({"type": "array", "title": q["header"], "description": q["question"], "items": {"anyOf": options}})
            } else {
                json!({"type": "string", "title": q["header"], "description": q["question"], "oneOf": options})
            };
            properties.insert(format!("question_{n}"), field);
            properties.insert(
                format!("question_{n}_custom"),
                json!({"type": "string", "title": "Other"}),
            );
        }
        let params = json!({"sessionId": sid, "toolCallId": "q1", "mode": "form",
            "message": "Please answer the following questions.",
            "requestedSchema": {"type": "object", "properties": properties}});
        if !withdraw {
            return self.elicit(&params);
        }
        let id = self.next_id;
        self.next_id += 1;
        send(
            &json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": params}),
        );
        self.pause(300);
        send(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}));
        self.wait_response(id)
    }

    fn run(&mut self) {
        while let Some(msg) = self.recv() {
            let Some(method) = msg["method"].as_str().map(String::from) else {
                continue;
            };
            let id = msg["id"].clone();
            let p = &msg["params"];
            match method.as_str() {
                "initialize" => {
                    let air = &p["clientCapabilities"]["_meta"]["jetbrains"]["air"];
                    self.async_tasks = air["version"].as_u64().is_some_and(|v| v >= 1)
                        && air["capabilities"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(|c| c == "asyncTasks"));
                    self.background_subagents = air["version"].as_u64().is_some_and(|v| v >= 1)
                        && air["capabilities"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(|c| c == "backgroundSubagents"));
                    if let Some(ms) = std::env::var("FAKE_ACP_INIT_DELAY_MS")
                        .ok()
                        .and_then(|v| v.parse().ok())
                    {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                    let mut r = json!({"protocolVersion": 1, "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": {"image": true, "embeddedContext": true},
                        "mcpCapabilities": {
                            "http": std::env::var_os("FAKE_ACP_NO_HTTP_MCP").is_none(),
                        },
                    }});
                    if std::env::var_os("FAKE_ACP_LIST").is_some() {
                        r["agentCapabilities"]["sessionCapabilities"]["list"] = json!({});
                    }
                    if std::env::var_os("FAKE_ACP_WORKER").is_some() {
                        r["_meta"]["paseo"]["claudeSdkWorker"] = json!(1);
                    }
                    if std::env::var_os("FAKE_ACP_STEERING").is_some() {
                        r["_meta"] = json!({"steering": {"supported": true}});
                    }
                    if self.async_tasks && std::env::var_os("FAKE_ACP_ASYNC_TASKS").is_some() {
                        r["_meta"]["jetbrains"]["air"] =
                            json!({"version":1, "capabilities":["asyncTasks"]});
                    }
                    reply(&id, r)
                }
                "session/list" => {
                    let result = if p["cursor"] == "more" {
                        json!({"sessions":[{"sessionId":"agy-saved","cwd":p["cwd"],"title":"Latest","updatedAt":"1970-01-01T00:00:02Z"}]})
                    } else {
                        json!({"sessions":[{"sessionId":"foreign","cwd":"/elsewhere"},{"sessionId":"old","cwd":p["cwd"],"updatedAt":"1970-01-01T00:00:01Z"}],"nextCursor":"more"})
                    };
                    reply(&id, result)
                }
                "_session/async_task/stop" => {
                    let sid = p["sessionId"].as_str().unwrap_or_default();
                    update(
                        sid,
                        json!({"sessionUpdate":"async_task_state_update", "asyncTaskId":p["asyncTaskId"], "state":"stopped"}),
                    );
                    reply(&id, json!({}));
                }
                "session/new" => {
                    self.lifecycle = p["_meta"]["claudeCode"]["emitRawSDKMessages"]
                        == json!([{"type":"command_lifecycle"}]);
                    self.sessions += 1;
                    let mut r = self.session();
                    if std::env::var_os("FAKE_ACP_CWD_MODELS").is_some() {
                        let dir = p["cwd"]
                            .as_str()
                            .and_then(|c| std::path::Path::new(c).file_name()?.to_str())
                            .unwrap_or_default();
                        r["models"]["availableModels"][1]["modelId"] =
                            json!(format!("model-for-{dir}"));
                    }
                    if std::env::var_os("FAKE_ACP_WORKER").is_some() {
                        r["_meta"]["paseo"]["inventory"] = json!({"sessionUpdate":"paseo_background_tasks","tasks":[],"subagents":[],"canStopRuntime":true});
                    }
                    r["sessionId"] =
                        json!(format!("sess-{}-{}", std::process::id(), self.sessions));
                    let sid = r["sessionId"].as_str().unwrap_or_default().to_string();
                    reply(&id, r);
                    commands(&sid);
                }
                "session/load" => {
                    if std::env::var_os("FAKE_ACP_FAIL_LOAD").is_some() {
                        send(&json!({"jsonrpc": "2.0", "id": id,
                            "error": {"code": -32603, "message": "saved session is unavailable"}}));
                        continue;
                    }
                    let sid = p["sessionId"].as_str().unwrap_or_default().to_string();
                    // A prompt the provider marks hidden (`_meta.hideFromScrollback`) sits
                    // between the question and the answer; replay must not show it.
                    let msg = |kind: &str, text: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
                    let mut hidden = msg("user_message_chunk", "hidden reminder");
                    hidden["_meta"] = json!({"hideFromScrollback": true});
                    let history = [
                        msg("user_message_chunk", "earlier question"),
                        hidden,
                        msg("agent_message_chunk", "earlier answer"),
                    ];
                    // The session's native title, as ACP agents announce it on load.
                    if let Ok(title) = std::env::var("FAKE_ACP_SESSION_TITLE") {
                        update(
                            &sid,
                            json!({"sessionUpdate": "session_info_update", "title": title}),
                        );
                    }
                    let after = std::env::var_os("FAKE_ACP_REPLAY_AFTER_LOAD").is_some();
                    if !after {
                        for u in &history {
                            update(&sid, u.clone());
                        }
                    }
                    commands(&sid);
                    reply(&id, self.session());
                    if after {
                        let pause =
                            std::env::var("FAKE_ACP_REPLAY_AFTER_LOAD").is_ok_and(|v| v == "pause");
                        for (i, u) in history.into_iter().enumerate() {
                            // `pause` holds back everything after the first item.
                            let ms = if pause && i == 1 { 500 } else { 50 };
                            std::thread::sleep(Duration::from_millis(ms));
                            update(&sid, u);
                        }
                    }
                    if std::env::var_os("FAKE_ACP_STATUS_AFTER_LOAD").is_some() {
                        self.tick_status(&sid);
                    }
                }
                "session/prompt" => {
                    let sid = p["sessionId"].as_str().unwrap_or_default().to_string();
                    // Fail every turn as claude-agent-acp does when the
                    // account cannot run one (`data.errorKind`).
                    if let Ok(kind) = std::env::var("FAKE_ACP_ERROR_KIND") {
                        send(&json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603, "message": "Internal error",
                            "data": {"errorKind": kind}}}));
                        continue;
                    }
                    // Instruction blocks are the daemon's text, not the
                    // test's: their words must not trigger the cues above.
                    let text: String = p["prompt"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .filter(|t| !t.contains("kind=\"agent-instructions\""))
                        .collect();
                    let reason = self.prompt(&sid, &text);
                    if text.contains("run dry") {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        send(&json!({"jsonrpc": "2.0", "id": id, "error": {
                            "code": -32603, "message": "Internal error",
                            "data": {"errorKind": "billing_error"}}}));
                        continue;
                    }
                    if reason == "cancelled" && text.contains("fail-on-cancel") {
                        send(&json!({"jsonrpc": "2.0", "id": id,
                            "error": {"code": -32603, "message": "request cancelled"}}));
                        continue;
                    }
                    if text.contains("inventory") {
                        let active = text.contains("active");
                        let settled = text.contains("settled");
                        // The worker's runtime safety frame (labels only) comes
                        // before the inventory with the real fields.
                        let (input, expected) = if active {
                            (
                                json!({"type":"tasks","tasks":[{"task_id":"v1","task_type":"other"}]}),
                                json!({"canStopRuntime":false,"hasPendingWakeup":true,
                                    "inventory":[{"id":"v1","kind":"other","description":null,"canStop":false}]}),
                            )
                        } else if settled {
                            (
                                json!({"type":"notification","id":"v1"}),
                                json!({"canStopRuntime":true,"hasPendingWakeup":false}),
                            )
                        } else {
                            // The completion is not delivered yet.
                            (
                                json!({"type":"tasks","tasks":[]}),
                                json!({"canStopRuntime":false,"hasPendingWakeup":true,"inventory":[]}),
                            )
                        };
                        update(
                            &sid,
                            json!({"sessionUpdate":"paseo_claude_runtime_safety",
                                "input":input,"expected":expected}),
                        );
                        // The worker's subagent shadow: the child starts with the active
                        // inventory and finishes before the next one.
                        let (child, decided) = if active {
                            (
                                json!({"subtype":"task_started","taskId":"t1","toolId":"child",
                                    "taskType":"local_agent","skipTranscript":false}),
                                json!([{"kind":"declared","id":"child","toolCallId":"child"}]),
                            )
                        } else {
                            (
                                json!({"subtype":"task_updated","taskId":"t1","status":"completed"}),
                                if text.contains("empty") {
                                    json!([{"kind":"status","id":"child","status":"completed"}])
                                } else {
                                    json!([])
                                },
                            )
                        };
                        update(
                            &sid,
                            json!({"sessionUpdate":"paseo_claude_subagents",
                                "inputs":[{"type":"message","kind":"system","system":child}],
                                "expected":decided}),
                        );
                        update(
                            &sid,
                            json!({
                                "sessionUpdate":"paseo_background_tasks",
                                "tasks":if active {json!([{"id":"wake","kind":"other","canStop":false,"safetyId":"v1"}])} else {json!([])},
                                "subagents":if active {json!([{"id":"child","status":"running","created_at":1,"updated_at":2}])} else {json!([])},
                                "canStopRuntime": settled,
                                "idle": !active,
                                "probed": true
                            }),
                        );
                    }
                    if self.async_tasks && text.contains("schedule loop") {
                        update(
                            &sid,
                            json!({"sessionUpdate":"tool_call","toolCallId":"one",
                            "_meta":{"claudeCode":{"toolName":"ScheduleWakeup"}}, "status":"pending"}),
                        );
                        update(
                            &sid,
                            json!({"sessionUpdate":"tool_call_update","toolCallId":"one",
                            "rawInput":{"delaySeconds":270,"noop":false}}),
                        );
                        update(
                            &sid,
                            json!({"sessionUpdate":"tool_call_update","toolCallId":"one",
                            "status":"completed"}),
                        );
                    }
                    if self.lifecycle && text.contains("fire loop") {
                        send(
                            &json!({"jsonrpc":"2.0","method":"_claude/sdkMessage","params":{
                                "sessionId":sid,"message":{"type":"command_lifecycle","state":"started","wakeup_source":"loop_wakeup"}
                            }}),
                        );
                    }
                    if self.async_tasks && text.contains("start shell task") {
                        update(
                            &sid,
                            json!({"sessionUpdate":"async_task_spawned", "asyncTaskId":"bash-1",
                            "taskType":"shell", "description":"Demo", "canStop":true}),
                        );
                        update(
                            &sid,
                            json!({"sessionUpdate":"async_task_progress", "asyncTaskId":"bash-1",
                            "outputFilePath":"/tmp/bash-1.output"}),
                        );
                    }
                    if text.contains("spawn subagent") {
                        // claude-agent-acp holds the reply of a turn whose
                        // background subagent still runs, unless the client
                        // advertised `backgroundSubagents`.
                        chunk(&sid, "agent_message_chunk", "Subagent launched.");
                        if !self.background_subagents {
                            std::thread::sleep(Duration::from_secs(30));
                        }
                    }
                    reply(&id, json!({"stopReason": reason}));
                    if text.contains("background") && !text.contains("daemon") {
                        std::thread::sleep(Duration::from_millis(300));
                        update(
                            &sid,
                            json!({"sessionUpdate": "tool_call_update", "toolCallId": "bg-1", "status": "completed",
                                   "rawOutput": {"output": "built", "exit_code": 0}}),
                        );
                        chunk(&sid, "agent_message_chunk", "Build finished.");
                        update(
                            &sid,
                            json!({"sessionUpdate": "usage_update", "used": 50, "size": 1000}),
                        );
                    }
                    if text.contains("wake later") {
                        let task = |update_: Value| {
                            if self.async_tasks {
                                update(&sid, update_);
                            }
                        };
                        task(
                            json!({"sessionUpdate": "async_task_spawned", "asyncTaskId": "bash-1",
                            "name": "sleep 1", "taskType": "shell", "showInTranscript": true, "canStop": true}),
                        );
                        std::thread::sleep(Duration::from_millis(100));
                        task(
                            json!({"sessionUpdate": "async_task_state_update", "asyncTaskId": "bash-1",
                            "state": "completed"}),
                        );
                        std::thread::sleep(Duration::from_millis(100));
                        task(
                            json!({"sessionUpdate": "async_task_spawned", "asyncTaskId": "autonomous-turn-1",
                            "name": "Claude is working", "taskType": "turn",
                            "description": "Background command finished", "showInTranscript": false}),
                        );
                        std::thread::sleep(Duration::from_millis(100));
                        chunk(&sid, "agent_message_chunk", "woke ");
                        std::thread::sleep(Duration::from_millis(700));
                        chunk(&sid, "agent_message_chunk", "up");
                        std::thread::sleep(Duration::from_millis(200));
                        task(json!({"sessionUpdate": "async_task_state_update",
                            "asyncTaskId": "autonomous-turn-1", "state": "completed"}));
                    }
                    if text.contains("stray text") {
                        std::thread::sleep(Duration::from_millis(200));
                        chunk(&sid, "agent_message_chunk", "bg ");
                        std::thread::sleep(Duration::from_millis(50));
                        chunk(&sid, "agent_message_chunk", "done");
                    }
                    if text.contains("late form") {
                        // A form after the turn ended (as codex-acp's async
                        // questions can come); its reply is not awaited.
                        std::thread::sleep(Duration::from_millis(300));
                        let n = self.next_id;
                        self.next_id += 1;
                        send(
                            &json!({"jsonrpc": "2.0", "id": n, "method": "elicitation/create",
                            "params": {"sessionId": sid, "mode": "form", "message": "Codex keeps working.",
                            "_meta": {"codex": {"delivery": "async"}},
                            "requestedSchema": {"type": "object", "properties": {
                                "question_0": {"type": "string", "title": "Name?"}}}}}),
                        );
                    }
                }
                "session/set_mode"
                    if std::env::var_os("FAKE_ACP_FAIL_SET_MODE")
                        .is_some_and(|f| std::path::Path::new(&f).exists()) =>
                {
                    send(&json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32603, "message": "cannot set mode"}}));
                }
                "session/set_mode" => {
                    self.mode = p["modeId"].as_str().unwrap_or_default().to_string();
                    let sid = p["sessionId"].as_str().unwrap_or_default();
                    if std::env::var_os("FAKE_ACP_PERMISSION_ON_SET_MODE").is_some() {
                        // Already in the new mode, before the reply: ask, and
                        // don't wait for the answer.
                        let n = self.next_id;
                        self.next_id += 1;
                        send(
                            &json!({"jsonrpc": "2.0", "id": n, "method": "session/request_permission", "params": {
                                "sessionId": sid,
                                "toolCall": {"toolCallId": "mode_switch_call", "title": "Run ls",
                                             "kind": "execute", "status": "pending"},
                                "options": [
                                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                                ],
                            }}),
                        );
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    update(
                        sid,
                        json!({"sessionUpdate": "current_mode_update", "currentModeId": p["modeId"]}),
                    );
                    reply(&id, json!({}));
                }
                "session/set_model"
                    if std::env::var("FAKE_ACP_REJECT_MODEL")
                        .is_ok_and(|model| p["modelId"] == model.as_str()) =>
                {
                    send(&json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": "no such model here"}}));
                }
                "session/set_model" if !config_models() => reply(&id, json!({})),
                "session/set_config_option"
                    if config_models()
                        && (p["configId"] == "model"
                            || p["configId"] == "speed"
                            || p["configId"] == "effort"
                            || p["configId"] == "mode") =>
                {
                    let sid = p["sessionId"].as_str().unwrap_or_default();
                    let value = p["value"].as_str().unwrap_or_default().to_string();
                    if p["configId"] == "model" {
                        self.model = value;
                    } else if p["configId"] == "speed" {
                        self.speed = value;
                    } else if p["configId"] == "mode" {
                        self.mode = value;
                    } else {
                        self.effort = value;
                    }
                    let opts = self.config_options();
                    update(
                        sid,
                        json!({"sessionUpdate": "config_option_update", "configOptions": opts}),
                    );
                    reply(&id, json!({"configOptions": opts}));
                }
                "session/cancel" => {}
                "_session/steering" if std::env::var_os("FAKE_ACP_STEERING").is_some() => {
                    reply(
                        &id,
                        json!({"outcome": "promptRequired", "reason": "noRunningTurn"}),
                    );
                }
                other if !id.is_null() => send(&json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32601, "message": format!("method not found: {other}")}})),
                _ => {}
            }
        }
    }
}

pub fn main() {
    if std::env::args().any(|a| a == "--version") {
        let v = std::env::var("FAKE_ACP_VERSION").unwrap_or_else(|_| "1.5.18".into());
        println!("{v}");
        return;
    }
    let paseo: Vec<String> = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("PASEO"))
        .collect();
    // The jj shim env (docs/jj.md) with values, for the jj tests.
    let jj: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(k, _)| k.starts_with("PASEO_JJ") || k.starts_with("PASEO_GIT") || k == "PATH")
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    log(&json!({"method": "_env", "params": {"paseo": paseo, "jj": jj}}));
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            log(&msg);
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
    Fake {
        rx,
        backlog: VecDeque::new(),
        next_id: 1000,
        sessions: 0,
        cancelled: false,
        finish: false,
        model: "m1".into(),
        effort: "medium".into(),
        speed: "normal".into(),
        mode: "default".into(),
        async_tasks: false,
        lifecycle: false,
        background_subagents: false,
    }
    .run();
}
