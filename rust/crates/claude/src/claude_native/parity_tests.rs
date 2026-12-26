//! The native transport against the TypeScript worker. Each case in
//! `../agents/tests/fixtures/claude-native/<case>.case.jsonl` scripts the runtime and the
//! `claude` CLI. `<case>.jsonl` is what the worker (real agent.ts and Claude Agent
//! SDK) sent for it; these tests play the same case against the native transport.
//!
//! The recordings are frozen: the worker that made them is gone. Never write or edit one
//! by hand. Cover new behavior with a unit test beside the code.
//!
//! A part listed as differing must differ: once it matches, its test fails until
//! you remove it from the list. `CLAUDE_NATIVE_PARITY_DUMP=<dir>` writes what native
//! sent to `<dir>/<case>.jsonl`, to diff with the recording.
//!
//! Both sides are normalized by one script, which is JavaScript and so reads `1.0` as `1`.
//! The daemon does not, so every frame is first checked as native wrote it ([`js_form`]).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::Instant;

use super::{AcpSide, Inner};
use paseo_provider::acp::{Adapter, Conn, Launch};

/// A part of a case, compared on its own so that a gap in one area does not hide another.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Part {
    /// The response to `session/new` or `session/load`: modes, models and options.
    Open,
    /// Text, thinking, tool calls, plans and replayed prompts.
    Timeline,
    /// Context usage and session metrics.
    Usage,
    /// Background tasks, subagents, idleness and Claude's own turns.
    Work,
    /// Commands, mode, options and resume metadata.
    State,
    /// Permission requests and questions, and their withdrawal.
    Asks,
    /// The other responses.
    Replies,
    /// How the CLI is launched.
    Launch,
    /// What the CLI receives.
    Stdin,
    /// The order of all frames, compared once every part before it matches.
    Order,
}
use Part::*;

const FRAMES: [Part; 7] = [Open, Timeline, Usage, Work, State, Asks, Replies];

impl Part {
    /// The part a normalized line belongs to. `Order` holds no lines of its own.
    fn of(line: &Value) -> Part {
        if line.get("launch").is_some() {
            return if line.get("stdin").is_some() {
                Stdin
            } else {
                Launch
            };
        }
        if let Some(id) = line.get("response") {
            return if id == "open" { Open } else { Replies };
        }
        if line.get("request").is_some() || line.get("withdrawn").is_some() {
            return Asks;
        }
        match line["update"]["sessionUpdate"].as_str().unwrap_or_default() {
            "usage_update" | "paseo_session_metrics" => Usage,
            "paseo_background_tasks" | "async_task_spawned" | "async_task_state_update" => Work,
            "available_commands_update"
            | "current_mode_update"
            | "config_option_update"
            | "paseo_resume_metadata" => State,
            _ => Timeline,
        }
    }
}

/// One test per case, and the parts of it that still differ.
macro_rules! cases {
    ($($test:ident: [$($gap:expr),*],)*) => {
        const TESTS: &[&str] = &[$(stringify!($test)),*];
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $test() {
                check(case_name(stringify!($test)), &[$($gap),*]).await;
            }
        )*
    };
}

// The recordings predate upstream's f124705e8, which native follows. These gaps are its changes:
// - autonomous_prompt: a turn of Claude's own ends with its own result, not when a prompt is sent
//   behind it, and that result no longer answers the prompt.
// - cancel_before_start: the runtime is idle once Claude gave the prompt back, just after the
//   answer. The normalizer folds that frame into the next prompt's.
// - cancel_subagent: the runtime is idle once Claude finished the turn it was told to stop.
// - crash_mid_turn, crash_plan: nothing runs once Claude is gone, so the runtime is idle.
// Those of its fe8ba9f23:
// - resume_oversized, resume_long_records: an item's limit counts the bytes of its JSON, not
//   UTF-16 units, so long items are cut elsewhere. `paseo_provider::limit` tests the cuts.
cases! {
    claude_native_parity_autonomous_cancel: [],
    claude_native_parity_autonomous_prompt: [Timeline, Work],
    claude_native_parity_autonomous_steer: [],
    claude_native_parity_background_shell: [],
    claude_native_parity_background_stop: [],
    claude_native_parity_bad_requests: [],
    claude_native_parity_cancel_before_start: [Work],
    claude_native_parity_cancel_permission: [],
    claude_native_parity_cancel_subagent: [Work],
    claude_native_parity_cancel_subagents: [],
    claude_native_parity_cancel_tool: [],
    claude_native_parity_catalog_probe: [],
    claude_native_parity_cold_catalog: [],
    claude_native_parity_compaction: [],
    claude_native_parity_crash_idle: [],
    claude_native_parity_crash_stdout_held: [],
    claude_native_parity_crash_mid_turn: [Work],
    claude_native_parity_crash_plan: [Work],
    claude_native_parity_error_api: [],
    claude_native_parity_error_auth: [],
    claude_native_parity_error_max_turns: [],
    claude_native_parity_error_rate_limit: [],
    claude_native_parity_launch_settings_refused: [],
    claude_native_parity_mcp_servers: [],
    claude_native_parity_mode_changed_by_claude: [],
    claude_native_parity_model_change_fast_mode: [],
    claude_native_parity_model_change_refused: [],
    claude_native_parity_model_change_thinking_off: [],
    claude_native_parity_permission_allow: [],
    claude_native_parity_permission_deny: [],
    claude_native_parity_permission_session_grant: [],
    claude_native_parity_plan_approve: [],
    claude_native_parity_plan_reject: [],
    claude_native_parity_question: [],
    claude_native_parity_resume_oversized: [Timeline],
    claude_native_parity_resume_todos: [],
    claude_native_parity_resume_images: [],
    claude_native_parity_resume_handback: [],
    claude_native_parity_resume_long_records: [Timeline],
    claude_native_parity_resume_unreadable: [],
    claude_native_parity_resume_transcript: [],
    claude_native_parity_resume_with_children: [],
    claude_native_parity_resume_without_receipt: [],
    claude_native_parity_settings_before_prompt: [],
    claude_native_parity_settings_between_turns: [],
    claude_native_parity_slash_commands: [],
    claude_native_parity_steer_accepted: [],
    claude_native_parity_steer_withdrawn: [],
    claude_native_parity_streamed_reply: [],
    claude_native_parity_subagent_background: [],
    claude_native_parity_subagent_foreground: [],
    claude_native_parity_subagent_handback: [],
    claude_native_parity_subagents: [],
    claude_native_parity_task_notification_user: [],
    claude_native_parity_todo_lists: [],
    claude_native_parity_tool_details_other: [],
    claude_native_parity_tool_details_search_web: [],
    claude_native_parity_tool_details_shell_files: [],
    claude_native_parity_ultracode_between_turns: [],
    claude_native_parity_ultracode_launch: [],
    claude_native_parity_usage_metrics: [],
    claude_native_parity_whole_reply: [],
}

/// How long a step waits for a frame. A gap often means that it never comes.
const WAIT: Duration = Duration::from_secs(8);
/// The last frames follow the response, such as the inventory once the runtime may stop.
const SETTLE: Duration = Duration::from_millis(300);

fn case_name(test: &str) -> &str {
    test.strip_prefix("claude_native_parity_").unwrap()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents/tests/fixtures")
}

#[test]
fn every_case_has_a_test() {
    let mut files: Vec<_> = std::fs::read_dir(fixtures().join("claude-native"))
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".case.jsonl").map(String::from)
        })
        .collect();
    files.sort();
    let mut tests: Vec<_> = TESTS.iter().map(|t| case_name(t)).collect();
    tests.sort_unstable();
    assert_eq!(files, tests);
}

/// A frame native sends and the worker does not, on purpose.
struct Extra {
    name: &'static str,
    cases: &'static [&'static str],
    update: &'static str,
}

/// The worker never tells the daemon which mode an approved plan put Claude in: AgentManager,
/// in the TypeScript daemon, reads the mode again after the answer, and Rust has no such read.
/// An agent on the worker so stays shown in plan mode while Claude edits files. Native reports it.
const EXTRAS: &[Extra] = &[Extra {
    name: "mode of an approved plan",
    cases: &["plan_approve"],
    update: r#"{"sessionUpdate":"current_mode_update","currentModeId":"acceptEdits"}"#,
}];

/// An error text that native words differently, on purpose.
struct Reworded {
    name: &'static str,
    case: &'static str,
    recorded: &'static str,
    native: &'static str,
}

/// People see these texts, and there is no worker anymore.
const REWORDED: &[Reworded] = &[
    Reworded {
        name: "request with bad parameters",
        case: "bad_requests",
        recorded: "Invalid Claude worker parameters",
        native: "Invalid Claude request parameters",
    },
    Reworded {
        name: "unknown method",
        case: "bad_requests",
        recorded: "Unsupported Claude worker method",
        native: "Unsupported Claude method",
    },
];

/// Puts the [`REWORDED`] texts of a case in its recording. Each must be there.
fn reword(case: &str, lines: &mut [Value], failures: &mut Vec<String>) {
    for text in REWORDED.iter().filter(|t| t.case == case) {
        let mut found = false;
        for message in lines
            .iter_mut()
            .filter_map(|l| l.pointer_mut("/error/message"))
        {
            if message == text.recorded {
                *message = json!(text.native);
                found = true;
            }
        }
        if !found {
            failures.push(format!("{}: not in the recording", text.name));
        }
    }
}

/// The worker's code for every failure means "sign in" to the daemon. Native answers with
/// JSON-RPC's internal error.
fn recode(lines: &mut [Value]) {
    for code in lines
        .iter_mut()
        .filter_map(|l| l.pointer_mut("/error/code"))
    {
        if *code == json!(-32000) {
            *code = json!(-32603);
        }
    }
}

/// Takes the [`EXTRAS`] of a case out of what native sent. Each must be there exactly once.
fn without_extras(case: &str, lines: &mut Vec<Value>, failures: &mut Vec<String>) {
    for extra in EXTRAS.iter().filter(|e| e.cases.contains(&case)) {
        let update: Value = serde_json::from_str(extra.update).unwrap();
        let line = json!({"update": update});
        let before = lines.len();
        lines.retain(|l| *l != line);
        if before - lines.len() != 1 {
            failures.push(format!(
                "{}: sent {} times, not once",
                extra.name,
                before - lines.len()
            ));
        }
    }
}

async fn check(case: &str, gaps: &[Part]) {
    let recording = fixtures().join(format!("claude-native/{case}.jsonl"));
    let expected = std::fs::read_to_string(recording).unwrap();
    let Played {
        log: actual,
        altered,
        stalled,
    } = run(case).await;
    if let Some(dir) = std::env::var_os("CLAUDE_NATIVE_PARITY_DUMP") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(Path::new(&dir).join(format!("{case}.jsonl")), &actual).unwrap();
    }
    let parse = |log: &str| -> Vec<Value> {
        log.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let (mut expected, mut actual) = (parse(&expected), parse(&actual));
    let mut failures: Vec<String> = altered
        .iter()
        .map(|a| format!("the daemon reads another value than the worker's, {a}"))
        .collect();
    without_extras(case, &mut actual, &mut failures);
    reword(case, &mut expected, &mut failures);
    recode(&mut expected);
    let mut compare = |part: Part, keep: &dyn Fn(Part) -> bool| {
        let pick = |lines: &[Value]| -> Vec<Value> {
            lines
                .iter()
                .filter(|l| keep(Part::of(l)))
                .cloned()
                .collect()
        };
        let diff = difference(&pick(&expected), &pick(&actual));
        match (&diff, gaps.contains(&part)) {
            (Some(d), true) => println!("{case}: {part:?} is a known gap, {d}"),
            (Some(d), false) => failures.push(format!("{part:?} differs from the worker, {d}")),
            (None, true) => failures.push(format!(
                "{part:?} now matches the worker: remove it from this case's gaps"
            )),
            (None, false) => {}
        }
        diff.is_none()
    };
    let mut same = true;
    for part in FRAMES {
        same &= compare(part, &|p| p == part);
    }
    for part in [Launch, Stdin] {
        compare(part, &|p| p == part);
    }
    if same {
        compare(Order, &|p| FRAMES.contains(&p));
    }
    if let Some(s) = stalled {
        println!("{case}: stopped early, {s}");
    }
    assert!(failures.is_empty(), "{case}\n{}", failures.join("\n"));
}

/// The first line that differs, with the fields that do.
fn difference(expected: &[Value], actual: &[Value]) -> Option<String> {
    let n = (0..expected.len().max(actual.len())).find(|&n| expected.get(n) != actual.get(n))?;
    let show = |v: Option<&Value>| v.map_or("nothing".into(), short);
    let mut out = format!(
        "at line {} of {} (native sent {})\n",
        n + 1,
        expected.len(),
        actual.len()
    );
    if n > 0 {
        out += &format!("   after: {}\n", short(&expected[n - 1]));
    }
    out += &format!("  worker: {}\n", show(expected.get(n)));
    out += &format!("  native: {}\n", show(actual.get(n)));
    if let (Some(e), Some(a)) = (expected.get(n), actual.get(n)) {
        fields("", Some(e), Some(a), &mut out);
    }
    Some(out)
}

fn short(value: &Value) -> String {
    cut(&value.to_string())
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(600) {
        Some((end, _)) => format!("{}... ({} bytes)", &text[..end], text.len()),
        None => text.into(),
    }
}

fn fields(path: &str, expected: Option<&Value>, actual: Option<&Value>, out: &mut String) {
    if expected == actual {
        return;
    }
    if let (Some(Value::Object(e)), Some(Value::Object(a))) = (expected, actual) {
        let keys: std::collections::BTreeSet<_> = e.keys().chain(a.keys()).collect();
        for k in keys {
            fields(&format!("{path}.{k}"), e.get(k), a.get(k), out);
        }
        return;
    }
    let show = |v: Option<&Value>| v.map_or("absent".into(), short);
    *out += &format!(
        "    {path}: worker {}, native {}\n",
        show(expected),
        show(actual)
    );
}

/// Expand each `$REPEAT(<n>,<text>)`.
fn repeat(text: &str) -> String {
    let mut parts = text.split("$REPEAT(");
    let mut out = parts.next().unwrap().to_string();
    for part in parts {
        let (count, rest) = part.split_once(',').unwrap();
        let (unit, rest) = rest.split_once(')').unwrap();
        out += &unit.repeat(count.parse().unwrap());
        out += rest;
    }
    out
}

/// The runtime's end of the transport, reading raw frames in the order sent.
struct Runtime {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
    inner: Arc<Inner>,
    frames: Vec<Value>,
    /// The same frames as they were written.
    raw: Vec<String>,
    seen: usize,
    session: String,
}

impl Runtime {
    fn start(launch: &Launch) -> Self {
        let inner = Inner::new(launch);
        let (io, agent) = Conn::in_process_raw(Arc::new(AcpSide(inner.clone())));
        let _ = inner.acp.set(agent);
        let (r, write) = tokio::io::split(io);
        Self {
            lines: BufReader::new(r).lines(),
            write,
            inner,
            frames: vec![],
            raw: vec![],
            seen: 0,
            session: String::new(),
        }
    }

    async fn send(&mut self, mut frame: Value) {
        frame["jsonrpc"] = json!("2.0");
        let _ = self.write.write_all(format!("{frame}\n").as_bytes()).await;
    }

    /// Read one frame. False when none came in time.
    async fn read(&mut self, deadline: Instant) -> bool {
        let Ok(Ok(Some(line))) = tokio::time::timeout_at(deadline, self.lines.next_line()).await
        else {
            return false;
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = frame["result"]["sessionId"].as_str() {
            self.session = id.into();
        }
        self.frames.push(frame);
        self.raw.push(line);
        true
    }

    /// The next frame that contains `pattern`; for a response, any.
    async fn wait(&mut self, pattern: &Value) -> Result<Value, String> {
        if pattern.get("id").is_some() {
            self.seen = 0;
        }
        let deadline = Instant::now() + WAIT;
        loop {
            while self.seen < self.frames.len() {
                self.seen += 1;
                let frame = &self.frames[self.seen - 1];
                if contains(frame, pattern) {
                    return Ok(frame.clone());
                }
            }
            if !self.read(deadline).await {
                return Err(format!("no frame like {pattern}"));
            }
        }
    }

    async fn close(self) {
        self.inner.close().await;
    }
}

/// `contains` in claude-native-cli.cjs.
fn contains(value: &Value, pattern: &Value) -> bool {
    match (value, pattern) {
        (Value::Object(v), Value::Object(p)) => p
            .iter()
            .all(|(k, p)| v.get(k).is_some_and(|v| contains(v, p))),
        (Value::Array(v), Value::Array(p)) => p
            .iter()
            .enumerate()
            .all(|(i, p)| v.get(i).is_some_and(|v| contains(v, p))),
        _ => value == pattern,
    }
}

/// What native did in a case.
struct Played {
    /// What it sent, and what the CLI received, normalized.
    log: String,
    /// The frames that normalizing changed ([`js_form`]).
    altered: Vec<String>,
    /// The step it stalled at.
    stalled: Option<String>,
}

async fn run(case: &str) -> Played {
    let cli = fixtures().join("claude-native-cli.cjs");
    let script =
        std::fs::read_to_string(fixtures().join(format!("claude-native/{case}.case.jsonl")))
            .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let (cwd, config) = (dir.join("work"), dir.join("config"));
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&config).unwrap();
    std::fs::write(dir.join("case.jsonl"), &script).unwrap();
    let paths = json!({"cwd": cwd, "config": config});
    std::fs::write(dir.join("paths.json"), paths.to_string()).unwrap();
    // Run through node: executing a file this process just wrote can fail with ETXTBSY.
    let play = dir.join("claude.cjs");
    let source = format!("require({}).play({});\n", json!(cli), json!(dir));
    std::fs::write(&play, source).unwrap();
    let launch = Launch {
        command: "node".into(),
        args: vec![play.to_str().unwrap().into()],
        env: [
            ("HOME", &dir),
            ("CLAUDE_CONFIG_DIR", &config),
            ("XDG_CACHE_HOME", &dir.join("cache")),
        ]
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
        .into_iter()
        // Empty, so a gateway set in the caller's shell does not change the catalog. The
        // worker's recordings were made without one.
        .chain([("ANTHROPIC_BASE_URL".to_string(), String::new())])
        .collect(),
        adapter: Adapter::Native(super::spawn),
        ..Default::default()
    };
    let steps: Vec<Value> = script
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|s| s.get("rs").is_some())
        .collect();
    // The daemon probes the catalog before it opens a session.
    if !steps.iter().any(|s| s["rs"] == "cold") {
        let mut probe = Runtime::start(&launch);
        let params = json!({"cwd": cwd, "mcpServers": []});
        probe
            .send(json!({"id": "probe", "method": "session/new", "params": params}))
            .await;
        probe.wait(&json!({"id": "probe"})).await.unwrap();
        probe.close().await;
    }

    let mut rt = Runtime::start(&launch);
    let project: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut found = Value::Null;
    let mut stalled = None;
    for step in &steps {
        let text = step
            .to_string()
            .replace("$SESSION", &rt.session)
            .replace("$CWD", cwd.to_str().unwrap())
            .replace("$CONFIG", config.to_str().unwrap())
            .replace("$PROJECT", &project);
        let step: Value = serde_json::from_str(&repeat(&text)).unwrap();
        match step["rs"].as_str().unwrap() {
            "file" => {
                let path = Path::new(step["path"].as_str().unwrap());
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let lines = step["lines"].as_array().unwrap();
                let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                std::fs::write(path, text).unwrap();
            }
            "send" => {
                rt.send(
                    json!({"id": step["id"], "method": step["method"], "params": step["params"]}),
                )
                .await;
            }
            "notify" => {
                rt.send(json!({"method": step["method"], "params": step["params"]}))
                    .await;
            }
            "wait" => match rt.wait(&step["for"]).await {
                Ok(frame) => found = frame,
                Err(e) => {
                    stalled = Some(e);
                    break;
                }
            },
            "reply" => {
                rt.send(json!({"id": found["id"], "result": step["result"]}))
                    .await;
            }
            "sleep" => {
                let until = Instant::now() + Duration::from_millis(step["ms"].as_u64().unwrap());
                while rt.read(until).await {}
            }
            "cold" => {}
            other => panic!("unknown step {other}"),
        }
    }
    let settled = Instant::now() + SETTLE;
    while rt.read(settled).await {}
    let altered = rt
        .raw
        .iter()
        .filter_map(|line| Some(format!("{}\n      in {}", js_form(line).err()?, cut(line))))
        .collect();
    let log: String = rt.raw.iter().map(|f| format!("{f}\n")).collect();
    std::fs::write(dir.join("frames.jsonl"), log).unwrap();
    rt.close().await;

    let out = tokio::process::Command::new("node")
        .arg(&cli)
        .arg("--normalize")
        .arg(&dir)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    Played {
        log: String::from_utf8(out.stdout).unwrap(),
        altered,
        stalled,
    }
}

/// Whether JavaScript reads `line` and writes it back without changing what serde reads from
/// it. The normalizing script would hide any such change from the comparison.
fn js_form(line: &str) -> Result<(), String> {
    use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};

    struct Js;
    impl<'de> Deserialize<'de> for Js {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(Js)
        }
    }
    impl<'de> Visitor<'de> for Js {
        type Value = Js;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON")
        }
        fn visit_unit<E: Error>(self) -> Result<Js, E> {
            Ok(Js)
        }
        fn visit_bool<E: Error>(self, _: bool) -> Result<Js, E> {
            Ok(Js)
        }
        // serde_json refuses a lone surrogate before it gets here.
        fn visit_str<E: Error>(self, _: &str) -> Result<Js, E> {
            Ok(Js)
        }
        fn visit_i64<E: Error>(self, n: i64) -> Result<Js, E> {
            self.visit_u64(n.unsigned_abs())
        }
        fn visit_u64<E: Error>(self, n: u64) -> Result<Js, E> {
            if super::js::json_number(n as f64).as_u64() == Some(n) {
                Ok(Js)
            } else {
                Err(E::custom(format!("JavaScript cannot hold {n}")))
            }
        }
        // JavaScript writes a whole number without a fraction, and -0 as 0.
        fn visit_f64<E: Error>(self, n: f64) -> Result<Js, E> {
            if super::js::json_number(n).is_f64() {
                Ok(Js)
            } else {
                Err(E::custom(format!("JavaScript writes {n:?} as an integer")))
            }
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Js, A::Error> {
            while seq.next_element::<Js>()?.is_some() {}
            Ok(Js)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Js, A::Error> {
            let mut keys = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                map.next_value::<Js>()
                    .map_err(|e| A::Error::custom(format!("{key}: {e}")))?;
                if let Some(key) = keys.replace(key) {
                    return Err(A::Error::custom(format!("two fields {key:?}")));
                }
            }
            Ok(Js)
        }
    }
    serde_json::from_str::<Js>(line)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[test]
fn what_javascript_would_change_is_seen() {
    for same in [
        r#"{"a":1000000,"b":[0,-1,0.05,1.5e-7,9007199254740992,1e300],"c":{"a":null},"d":"\ud83d\ude00"}"#,
    ] {
        assert_eq!(js_form(same), Ok(()), "{same}");
    }
    for changed in [
        r#"{"a":1000000.0}"#,
        r#"[{"a":-0.0}]"#,
        r#"[1e16]"#,
        r#"{"a":9007199254740993}"#,
        r#"{"a":-9007199254740993}"#,
        r#"{"a":1,"b":2,"a":1}"#,
        r#"["\ud83d"]"#,
    ] {
        assert!(js_form(changed).is_err(), "{changed}");
    }
}
