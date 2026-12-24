//! A scripted `codex app-server` for the native Codex adapter tests: the
//! app-server JSON-RPC (newline-delimited, no `jsonrpc` field), no model
//! calls. What `turn/start` does depends on the input text:
//! - contains "permission": asks `item/commandExecution/requestApproval`,
//!   then says `decision: <decision>`
//! - contains "deny me": starts a command (or with "patch", a file change),
//!   asks to approve it and settles it `declined` when declined. "leave it"
//!   leaves it unsettled; a later "settle it" settles it `declined`
//! - contains "question": asks `item/tool/requestUserInput` (one question
//!   with options and "other", one free text), then says
//!   `answers: <json>`
//! - contains the word "hang": runs until `turn/interrupt` (status `interrupted`) or
//!   a `turn/steer` whose text contains "finish"; every steer is echoed as
//!   `steered: <text>`. Like codex-rs, `turn/interrupt` is answered when the
//!   turn aborts, and an empty `turnId` means the active turn. Variants:
//!   - "unstarted": `turn/started` only comes after a `turn/interrupt`
//!   - "legacy": an interrupt naming no turn before `turn/started` fails
//!     with "no active turn to interrupt", as older Codex does
//!   - "mismatch": the first interrupt fails with "expected active turn id
//!     <id> but found <turn>-b"
//!   - "flaky": the first interrupt fails with an internal error
//!   - "slow": the turn aborts a second after the interrupt
//!   - "stuck": interrupts are never answered; only a signal ends it
//! - contains "background": leaves a background terminal (`sleep 100`,
//!   process id `bg1`) running, listed by `thread/backgroundTerminals/list`
//!   until `thread/backgroundTerminals/terminate`
//! - contains "fail": the turn fails with error "boom"
//! - contains "crash": exits with "boom" on stderr
//! - starts with "script:": the JSON after it, `{"notify": [[method,
//!   params]], "status", "error"?}`, with `@THREAD@` and `@TURN@` standing
//!   for the thread and turn ids: sends the notifications, then completes
//!   the turn with that status
//! - with `$FAKE_CODEX_USAGE_LIMIT`, any text: the turn fails as Codex does
//!   on an exhausted account (`codexErrorInfo: usageLimitExceeded`)
//! - anything else: reasoning, a streamed `echo: <text>`, a `ls` command
//!   with output, a file change and a plan
//!
//! With a `probe-fails` file in the working directory, `thread/loaded/list`
//! fails, so the runtime safety probe errors.
//!
//! `thread/resume` returns a thread with one past turn; with a `plan-thread`
//! file in the working directory, one Codex last ran in Plan mode on
//! `gpt-big` at `high` effort. A `thread-name` file names the thread (its
//! contents as written); a `no-history` file empties its turns. `model/list` pages
//! two models over two pages, and fails while a `no-models` file is in the working
//! directory. Every message received is appended to
//! `$FAKE_CODEX_LOG` when set.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, channel};

use serde_json::{Value, json};

struct Fake {
    rx: Receiver<Value>,
    backlog: VecDeque<Value>,
    next_id: u64,
    thread: Option<String>,
    turns: u64,
    background: Vec<Value>,
}

fn send(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn notify(method: &str, params: Value) {
    send(&json!({"method": method, "params": params}));
}

fn reply(id: &Value, result: Value) {
    send(&json!({"id": id, "result": result}));
}

fn text_of(input: &Value) -> String {
    input
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Fake {
    fn next(&mut self) -> Option<Value> {
        if let Some(m) = self.backlog.pop_front() {
            return Some(m);
        }
        self.rx.recv().ok()
    }

    fn thread(&self) -> String {
        self.thread.clone().unwrap_or_default()
    }

    /// Ask the client something and wait for its answer, handling what
    /// comes meanwhile.
    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        send(&json!({"id": id, "method": method, "params": params}));
        loop {
            let Some(m) = self.next() else {
                return Value::Null;
            };
            if m.get("method").is_none() && m["id"] == id {
                return m["result"].clone();
            }
            self.handle(m);
        }
    }

    fn message(&self, turn: &str, id: &str, text: &str, stream: bool) {
        let th = self.thread();
        let item = json!({"type": "agentMessage", "id": id, "text": ""});
        notify(
            "item/started",
            json!({"threadId": th, "turnId": turn, "item": item}),
        );
        if stream {
            for part in [&text[..text.len() / 2], &text[text.len() / 2..]] {
                notify(
                    "item/agentMessage/delta",
                    json!({"threadId": th, "turnId": turn, "itemId": id, "delta": part}),
                );
            }
        }
        let item = json!({"type": "agentMessage", "id": id, "text": text});
        notify(
            "item/completed",
            json!({"threadId": th, "turnId": turn, "item": item}),
        );
    }

    fn complete(&self, turn: &str, status: &str, error: Value) {
        notify(
            "turn/completed",
            json!({"threadId": self.thread(), "turn": {"id": turn, "status": status, "items": [], "error": error}}),
        );
    }

    fn turn(&mut self, id: &Value, params: &Value) {
        self.turns += 1;
        let turn = format!("turn-{}", self.turns);
        let th = self.thread();
        let text = text_of(&params["input"]);
        let started =
            json!({"threadId": th, "turn": {"id": turn, "status": "inProgress", "items": []}});
        let unstarted = text.contains("unstarted");
        // Before the answer, so a cancel right after `turn/start` names the turn.
        if !unstarted {
            notify("turn/started", started.clone());
        }
        reply(
            id,
            json!({"turn": {"id": turn, "status": "inProgress", "items": []}}),
        );
        if let Some(index) = text
            .strip_prefix("usage:")
            .and_then(|n| n.parse::<usize>().ok())
        {
            let updates: Value = serde_json::from_str(include_str!("codex-context.json")).unwrap();
            for (thread, usage) in [
                (th.clone(), updates[index].clone()),
                ("child".into(), updates[0].clone()),
                (th.clone(), json!({"total":{"totalTokens":123}})),
            ] {
                notify(
                    "thread/tokenUsage/updated",
                    json!({"threadId":thread,"tokenUsage":usage}),
                );
            }
        }
        if let Some(script) = text.strip_prefix("script:") {
            let script = script.replace("@THREAD@", &th).replace("@TURN@", &turn);
            let script: Value = serde_json::from_str(&script).unwrap();
            for n in script["notify"].as_array().into_iter().flatten() {
                notify(n[0].as_str().unwrap(), n[1].clone());
            }
            let status = script["status"].as_str().unwrap_or("completed");
            self.complete(&turn, status, script["error"].clone());
            return;
        }
        for line in include_str!("codex-plan-compaction.jsonl").lines() {
            let case: Value = serde_json::from_str(line).unwrap();
            if !text.contains(&format!("replay:{}", case["name"].as_str().unwrap())) {
                continue;
            }
            for input in case["input"].as_array().unwrap() {
                let mut p = input["params"].clone();
                if p["threadId"] == "test-thread" {
                    p["threadId"] = json!(th);
                }
                notify(input["method"].as_str().unwrap(), p);
            }
            self.complete(&turn, case["status"].as_str().unwrap(), Value::Null);
            return;
        }
        if std::env::var_os("FAKE_CODEX_USAGE_LIMIT").is_some() {
            let error = json!({"message": "You've hit your usage limit.",
                "codexErrorInfo": "usageLimitExceeded", "additionalDetails": null});
            notify(
                "error",
                json!({"threadId": th, "turnId": turn, "willRetry": false, "error": error}),
            );
            self.complete(&turn, "failed", error);
            return;
        }
        if text.contains("crash") {
            eprintln!("boom");
            std::process::exit(1);
        }
        if let Some(gate) = ["holder-stop-first", "holder-stop-second"]
            .into_iter()
            .find(|gate| text.contains(gate))
            && let Some(log) = std::env::var_os("FAKE_CODEX_LOG")
        {
            let gate = std::path::PathBuf::from(log).with_file_name(gate);
            while !gate.exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        } else if text == "withdraw sibling" {
            // A declined command can cause Codex to resolve another request
            // without waiting for the user's answer. Keep the turn open.
            let method = "item/commandExecution/requestApproval";
            let request =
                |name: &str| json!({"threadId":th,"turnId":turn,"itemId":name,"command":name});
            self.next_id += 1;
            let sibling = self.next_id;
            send(&json!({"id":sibling,"method":method,"params":request("sibling")}));
            let decision = self.ask(method, request("deny"));
            if decision["decision"] == "decline" {
                notify(
                    "serverRequest/resolved",
                    json!({"threadId":th,"requestId":sibling}),
                );
            }
            self.ask(method, request("remaining"));
        } else if text.contains("deny me") || text.contains("settle it") {
            let patch = text.contains("patch");
            let (id, method, item) = if patch {
                (
                    "patch-deny",
                    "item/fileChange/requestApproval",
                    json!({"type": "fileChange", "id": "patch-deny", "status": "inProgress",
                        "changes": [{"path": "/tmp/a.txt", "kind": {"type": "update"}, "diff": "-a\n+b"}]}),
                )
            } else {
                (
                    "cmd-deny",
                    "item/commandExecution/requestApproval",
                    json!({"type": "commandExecution", "id": "cmd-deny", "status": "inProgress",
                        "command": "rm -rf build", "cwd": "/tmp"}),
                )
            };
            let declined = |item: &Value| {
                let mut item = item.clone();
                item["status"] = json!("declined");
                notify(
                    "item/completed",
                    json!({"threadId": th, "turnId": turn, "item": item}),
                );
            };
            if text.contains("settle it") {
                declined(&item);
            } else {
                notify(
                    "item/started",
                    json!({"threadId": th, "turnId": turn, "item": item}),
                );
                let r = self.ask(
                    method,
                    json!({"threadId": th, "turnId": turn, "itemId": id,
                    "command": "rm -rf build", "cwd": "/tmp", "reason": "clean"}),
                );
                if r["decision"] == "decline" && !text.contains("leave it") {
                    declined(&item);
                }
            }
        } else if text.contains("permission") {
            let r = self.ask(
                "item/commandExecution/requestApproval",
                json!({"threadId": th, "turnId": turn, "itemId": "cmd-perm",
                       "command": "rm -rf build", "cwd": "/tmp", "reason": "clean"}),
            );
            let d = r["decision"].as_str().unwrap_or("none").to_string();
            // A holder test can opt into a visible, non-idempotent tool
            // effect by creating the marker before it grants permission.
            if d == "accept"
                && let Some(log) = std::env::var_os("FAKE_CODEX_LOG")
                && let Ok(mut effects) = std::fs::OpenOptions::new()
                    .append(true)
                    .open(std::path::PathBuf::from(log).with_file_name("permission-effects"))
            {
                let _ = effects.write_all(b"accepted\n");
            }
            self.message(&turn, "m-perm", &format!("decision: {d}"), false);
        } else if text.contains("question") {
            let r = self.ask(
                "item/tool/requestUserInput",
                json!({"threadId": th, "turnId": turn, "itemId": "q-1", "questions": [
                    {"id": "color", "header": "Color", "question": "Which color?", "isOther": true, "isSecret": false,
                     "options": [{"label": "red", "description": "warm"}, {"label": "blue", "description": "cool"}]},
                    {"id": "name", "header": "Name", "question": "Your name?", "isOther": false, "isSecret": false, "options": null},
                ]}),
            );
            self.message(&turn, "m-q", &format!("answers: {}", r["answers"]), false);
        } else if text.split_whitespace().any(|word| word == "hang") {
            let mut n = 0;
            let mut interrupts = 0;
            // `turn/started` still to come.
            let mut pending = unstarted.then_some(started);
            loop {
                let Some(m) = self.next() else { return };
                match m["method"].as_str() {
                    Some("turn/interrupt") => {
                        interrupts += 1;
                        let named = m["params"]["turnId"].as_str().unwrap_or_default();
                        let fail = |code: i64, message: String| {
                            send(
                                &json!({"id": m["id"], "error": {"code": code, "message": message}}),
                            );
                        };
                        if text.contains("stuck") {
                            continue;
                        }
                        if named.is_empty() && text.contains("legacy") && pending.is_some() {
                            fail(-32600, "no active turn to interrupt".into());
                        } else if text.contains("mismatch") && interrupts == 1 {
                            fail(
                                -32600,
                                format!("expected active turn id {named} but found {turn}-b"),
                            );
                        } else if text.contains("flaky") && interrupts == 1 {
                            fail(-32603, "internal interrupt failure".into());
                        } else {
                            if text.contains("slow") {
                                std::thread::sleep(std::time::Duration::from_secs(1));
                            }
                            reply(&m["id"], json!({}));
                            self.complete(&turn, "interrupted", Value::Null);
                            return;
                        }
                        if let Some(started) = pending.take() {
                            notify("turn/started", started);
                        }
                    }
                    Some("turn/steer") => {
                        if m["params"]["expectedTurnId"] != turn.as_str() {
                            send(
                                &json!({"id": m["id"], "error": {"code": -32600, "message": "turn mismatch"}}),
                            );
                            continue;
                        }
                        reply(&m["id"], json!({"turnId": turn}));
                        n += 1;
                        let s = text_of(&m["params"]["input"]);
                        if text == "hang first" && n == 1 {
                            self.message(&turn, "m-previous", "previous output", true);
                        }
                        notify(
                            "item/completed",
                            json!({"threadId":th,"turnId":turn,"item":{
                                "type":"userMessage","id":format!("u-{n}"),"clientId":m["params"]["clientUserMessageId"],
                                "content":m["params"]["input"]
                            }}),
                        );
                        self.message(
                            &turn,
                            &format!("m-steer-{n}"),
                            &format!("steered: {s}"),
                            true,
                        );
                        if text == "hang conversation" {
                            self.ask("item/commandExecution/requestApproval",json!({"threadId": th,"turnId":turn,"itemId":"cmd-perm","command":"rm -rf build","cwd":"/tmp","reason":"clean"}));
                            self.ask("item/tool/requestUserInput",json!({"threadId":th,"turnId":turn,"itemId":"q-1","questions":[
                                {"id":"color","header":"Color","question":"Which color?","options":[{"label":"red"},{"label":"blue"}]},
                                {"id":"name","header":"Name","question":"Your name?"}
                            ]}));
                            self.complete(&turn, "completed", Value::Null);
                            return;
                        }
                        if s.contains("finish") {
                            self.complete(&turn, "completed", Value::Null);
                            return;
                        }
                    }
                    _ => self.handle(m),
                }
            }
        } else if text.contains("background") {
            let item = json!({"type": "commandExecution", "id": "cmd-bg", "command": "sleep 100",
                "cwd": "/tmp", "status": "inProgress", "processId": "bg1", "aggregatedOutput": null, "exitCode": null});
            notify(
                "item/started",
                json!({"threadId": th, "turnId": turn, "item": item}),
            );
            let mut done = item.clone();
            done["status"] = json!("completed");
            notify(
                "item/completed",
                json!({"threadId": th, "turnId": turn, "item": done}),
            );
            self.background
                .push(json!({"command": "sleep 100", "cwd": "/tmp",
                "itemId": "cmd-bg", "processId": "bg1", "osPid": 4242}));
            self.message(&turn, "m-bg", "started in the background", true);
        } else if text.contains("fail") {
            notify(
                "error",
                json!({"threadId": th, "turnId": turn, "willRetry": false, "error": {"message": "boom"}}),
            );
            self.complete(&turn, "failed", json!({"message": "boom"}));
            return;
        } else {
            notify(
                "item/started",
                json!({"threadId": th, "turnId": turn,
                "item": {"type": "reasoning", "id": "r-1", "summary": [], "content": []}}),
            );
            notify(
                "item/reasoning/summaryTextDelta",
                json!({"threadId": th, "turnId": turn,
                "itemId": "r-1", "delta": "thinking", "summaryIndex": 0}),
            );
            notify(
                "item/completed",
                json!({"threadId": th, "turnId": turn,
                "item": {"type": "reasoning", "id": "r-1", "summary": ["thinking"], "content": []}}),
            );
            self.message(&turn, "m-1", &format!("echo: {text}"), true);
            let cmd = json!({"type": "commandExecution", "id": "cmd-1", "command": "ls", "cwd": "/tmp",
                "status": "inProgress", "processId": "p-1", "aggregatedOutput": null, "exitCode": null});
            notify(
                "item/started",
                json!({"threadId": th, "turnId": turn, "item": cmd}),
            );
            notify(
                "item/commandExecution/outputDelta",
                json!({"threadId": th, "turnId": turn,
                "itemId": "cmd-1", "delta": "a.txt\n"}),
            );
            let mut cmd = cmd;
            cmd["status"] = json!("completed");
            cmd["aggregatedOutput"] = json!("a.txt\nb.txt\n");
            cmd["exitCode"] = json!(0);
            notify(
                "item/completed",
                json!({"threadId": th, "turnId": turn, "item": cmd}),
            );
            let fc = json!({"type": "fileChange", "id": "fc-1", "status": "completed", "changes": [
                {"path": "/tmp/a.txt", "kind": {"type": "update", "move_path": null}, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]});
            notify(
                "item/started",
                json!({"threadId": th, "turnId": turn, "item": fc}),
            );
            notify(
                "item/completed",
                json!({"threadId": th, "turnId": turn, "item": fc}),
            );
            notify(
                "turn/plan/updated",
                json!({"threadId": th, "turnId": turn, "explanation": null,
                "plan": [{"step": "look", "status": "completed"}, {"step": "edit", "status": "inProgress"}]}),
            );
        }
        self.complete(&turn, "completed", Value::Null);
    }

    fn handle(&mut self, m: Value) {
        let id = m["id"].clone();
        let p = &m["params"];
        match m["method"].as_str() {
            Some("initialize") => {
                // The release this app-server reports, for the version gates.
                let version = std::fs::read_to_string("codex-version");
                let version = version.as_deref().unwrap_or("0.0.0");
                reply(&id, json!({"userAgent": format!("fake-codex/{version}")}));
            }
            Some("collaborationMode/list") => reply(
                &id,
                json!({"data":[
                    {"name":"Plan","mode":"plan","model":null,"reasoning_effort":null},
                    {"name":"Default","mode":"default","model":null,"reasoning_effort":null}
                ]}),
            ),
            Some("model/list") if std::path::Path::new("no-models").exists() => send(
                &json!({"id": id, "error": {"code": -32603, "message": "model list unavailable"}}),
            ),
            Some("model/list") => {
                if p["cursor"].is_null() {
                    reply(
                        &id,
                        json!({"data": [{"id": "gpt-fake", "model": "gpt-fake", "displayName": "GPT Fake",
                        "description": "fast", "serviceTiers":[{"id":"priority","name":"Fast","description":"Priority processing"}], "hidden": false, "isDefault": true, "defaultReasoningEffort": "medium",
                        "supportedReasoningEfforts": [{"reasoningEffort": "low", "description": "l"}, {"reasoningEffort": "medium", "description": "m"}]}],
                        "nextCursor": "page2"}),
                    );
                } else {
                    reply(
                        &id,
                        json!({"data": [
                        {"id": "gpt-big", "model": "gpt-big", "displayName": "GPT Big",
                        "description": "smart", "hidden": false, "isDefault": false, "defaultReasoningEffort": "high",
                        "supportedReasoningEfforts": [{"reasoningEffort": "high", "description": "h"}]},
                        {"id": "gpt-6-luna[low]", "model": "gpt-6-luna", "displayName": "GPT-6 Luna",
                        "description": "luna", "hidden": false, "isDefault": false, "defaultReasoningEffort": "medium",
                        "supportedReasoningEfforts": [{"reasoningEffort": "low", "description": "l"}, {"reasoningEffort": "medium", "description": "m"}]}],
                        "nextCursor": null}),
                    );
                }
            }
            Some("thread/start") => {
                self.thread = Some("thread-1".into());
                let model = p["model"].as_str().unwrap_or("gpt-fake");
                // The reviewer: the request's, else the user's Codex config.
                let configured = std::fs::read_to_string("approvals-reviewer").ok();
                let reviewer = p["approvalsReviewer"].as_str().or(configured.as_deref());
                reply(
                    &id,
                    json!({"thread": {"id": "thread-1", "turns": []}, "model": model,
                    "reasoningEffort": "medium", "cwd": p["cwd"], "approvalsReviewer": reviewer}),
                );
            }
            Some("thread/fork") => {
                let fork = format!("{}-fork", p["threadId"].as_str().unwrap_or_default());
                reply(
                    &id,
                    json!({"thread": {"id": fork, "turns": []}, "model": "gpt-fake",
                    "reasoningEffort": "medium", "cwd": p["cwd"]}),
                );
            }
            Some("thread/turns/list") => {
                let (turn, text, next) = if p["cursor"] == "next" {
                    ("turn-second", "second", None)
                } else {
                    ("turn-first", "first", Some("next"))
                };
                reply(
                    &id,
                    json!({"data":[{"id":turn,"items":[{"type":"userMessage","content":[{"type":"text","text":text}]}],"status":"completed"}],"nextCursor":next}),
                )
            }
            Some("thread/archive" | "thread/unarchive") => {
                if std::fs::read_to_string("missing-thread").is_ok_and(|s| p["threadId"] == s) {
                    send(&json!({"id": id, "error": {"code": -32000, "message": "thread gone"}}));
                } else {
                    reply(&id, json!({}));
                }
            }
            Some("thread/resume") if std::path::Path::new("fail-resume").exists() => {
                send(
                    &json!({"id": id, "error": {"code": -32000, "message": "cannot read thread"}}),
                );
            }
            Some("thread/resume") if std::path::Path::new("plan-thread").exists() => {
                self.thread = p["threadId"].as_str().map(String::from);
                reply(
                    &id,
                    json!({"thread": {"id": p["threadId"], "turns": []},
                        "model": "gpt-big", "reasoningEffort": "high",
                        "collaborationMode": {"mode": "plan", "settings": {
                            "model": "gpt-big", "reasoning_effort": "high",
                            "developer_instructions": "from an earlier launch"}}}),
                );
            }
            Some("thread/resume") => {
                self.thread = p["threadId"].as_str().map(String::from);
                let mut resp = json!({"thread": {"id": p["threadId"], "turns": [{"id": "old", "status": "completed", "items": [
                    {"type": "userMessage", "id": "u-old", "content": [{"type": "text", "text": "earlier"}]},
                    {"type": "agentMessage", "id": "m-old", "text": "earlier reply"},
                ]}]}, "model": "gpt-fake", "reasoningEffort": "low"});
                if let Ok(name) = std::fs::read_to_string("thread-name") {
                    resp["thread"]["name"] = json!(name);
                }
                if std::path::Path::new("no-history").exists() {
                    resp["thread"]["turns"] = json!([]);
                }
                reply(&id, resp);
            }
            Some("turn/start") => self.turn(&id, p),
            Some("turn/steer") => {
                send(&json!({"id": id, "error": {"code": -32600, "message": "no active turn"}}));
            }
            Some("turn/interrupt") => reply(&id, json!({})),
            // One enabled skill and one disabled, for the composer-skill tests.
            Some("skills/list") => reply(
                &id,
                json!({"data": [{"cwd": p["cwds"][0], "errors": [], "skills": [
                    {"name": "deploy", "path": "/skills/deploy/SKILL.md", "enabled": true},
                    {"name": "retired", "path": "/skills/retired/SKILL.md", "enabled": false},
                ]}]}),
            ),
            Some("thread/loaded/list") if std::path::Path::new("probe-fails").exists() => {
                send(&json!({"id": id, "error": {"code": -32000, "message": "probe failed"}}));
            }
            Some("thread/read") if std::path::Path::new("thread-provider").exists() => {
                let provider = std::fs::read_to_string("thread-provider").unwrap_or_default();
                reply(
                    &id,
                    json!({"thread": {"id": p["threadId"], "modelProvider": provider}}),
                );
            }
            Some("thread/loaded/list") => reply(&id, json!({"data": [self.thread()]})),
            Some("thread/backgroundTerminals/list") => {
                reply(&id, json!({"data": self.background, "nextCursor": null}));
            }
            Some("thread/backgroundTerminals/terminate") => {
                let before = self.background.len();
                self.background.retain(|t| t["processId"] != p["processId"]);
                reply(&id, json!({"terminated": self.background.len() < before}));
            }
            Some(_) if !id.is_null() => {
                send(&json!({"id": id, "error": {"code": -32601, "message": "method not found"}}));
            }
            _ => {}
        }
    }
}

pub fn main() {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let log = std::env::var("FAKE_CODEX_LOG").ok();
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(path) = &log
                && let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
            {
                // One append per line: concurrent fakes share the log.
                let _ = f.write_all(format!("{line}\n").as_bytes());
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if tx.send(v).is_err() {
                break;
            }
        }
    });
    let mut fake = Fake {
        rx,
        backlog: VecDeque::new(),
        next_id: 0,
        thread: None,
        turns: 0,
        background: vec![],
    };
    while let Some(m) = fake.next() {
        fake.handle(m);
    }
}
