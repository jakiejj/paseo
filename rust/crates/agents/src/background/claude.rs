//! Claude Code's background tasks.
//!
//! Modern adapters fold SDK task events into the AIR async task stream. Older
//! adapters only expose the same data through Claude's session transcript.

mod events;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_plugin::{
    BackgroundTasks, Task, TaskSession, TaskSink, TaskWatch, Transcripts, async_trait,
};
use serde_json::Value;

pub struct Claude;

/// Tool calls remembered for matching their results; the oldest are dropped beyond this.
const MAX_CALLS: usize = 500;

/// How often the watch checks that its tasks' output files are still held, and how long a
/// task must have been seen before it is checked.
const LIVENESS_EVERY: Duration = Duration::from_secs(5);

fn supports_events(init: &Value) -> bool {
    init["_meta"]["jetbrains"]["air"]["capabilities"]
        .as_array()
        .is_some_and(|caps| caps.iter().any(|cap| cap == "asyncTasks"))
}

#[async_trait]
impl BackgroundTasks for Claude {
    fn session_meta(&self, init: &Value) -> Option<Value> {
        // claude-agent-acp 0.113 emits scheduled turn causes as display text.
        // Request just the structured lifecycle frame, never prompts or results.
        supports_events(init).then(|| {
            serde_json::json!({
                "claudeCode":{"emitRawSDKMessages":[{"type":"command_lifecycle"}]}
            })
        })
    }

    async fn watch(
        &self,
        session: TaskSession,
        sink: TaskSink,
    ) -> anyhow::Result<Option<Box<dyn TaskWatch>>> {
        if supports_events(&session.init) {
            return Ok(Some(Box::new(events::Events::new(session, sink))));
        }
        let env = |k: &str| {
            session
                .launch
                .env
                .get(k)
                .cloned()
                .or_else(|| std::env::var(k).ok())
        };
        let transcript = crate::sessions::Claude
            .state_dir(&env)
            .and_then(|dir| crate::sessions::Claude.path(&dir, &session.cwd, &session.session_id));
        // Replay what the session already wrote: a watch that starts after a task did (a
        // daemon restart, a reloaded or re-adopted session) still lists it.
        let (reducer, mut tail) = match transcript {
            Some(path) => tokio::task::spawn_blocking(move || replay(path))
                .await
                .map(|(r, t)| (r, Some(t)))
                .unwrap_or_default(),
            None => (Reducer::default(), None),
        };
        let initial = reducer.tasks.clone();
        let shared = Arc::new(Mutex::new(Shared {
            reducer,
            sink: sink.clone(),
        }));
        sink(initial);
        let poll_shared = shared.clone();
        let poll = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            let mut last_liveness = Instant::now();
            loop {
                ticker.tick().await;
                let rows = tail.as_mut().map(Tail::read_new).unwrap_or_default();
                // A Claude process that exits kills its tasks and writes no notification for
                // them, while the adapter lives on: check the old tasks' output files.
                let liveness = if last_liveness.elapsed() >= LIVENESS_EVERY {
                    last_liveness = Instant::now();
                    let checked = {
                        let st = poll_shared.lock().expect("background tasks state");
                        st.reducer.outputs_seen_before(LIVENESS_EVERY)
                    };
                    let probe = checked.clone();
                    let held: HashSet<PathBuf> = tokio::task::spawn_blocking(move || {
                        probe.into_iter().filter(|p| is_held(p)).collect()
                    })
                    .await
                    .unwrap_or_default();
                    Some((checked, held))
                } else {
                    None
                };
                let (changed, snapshot, sink) = {
                    let mut st = poll_shared.lock().expect("background tasks state");
                    let mut changed = false;
                    for row in &rows {
                        changed |= st.reducer.apply(row);
                    }
                    changed |= st.reducer.drop_missing_outputs();
                    if let Some((checked, held)) = &liveness {
                        changed |= st.reducer.drop_unheld(LIVENESS_EVERY, |p| {
                            held.contains(p) || !checked.contains(p)
                        });
                    }
                    let snapshot = st.reducer.tasks.clone();
                    (changed, snapshot, st.sink.clone())
                };
                if changed {
                    sink(snapshot);
                }
            }
        });
        Ok(Some(Box::new(ClaudeWatch {
            session,
            shared,
            poll,
        })))
    }
}

/// Folds a transcript's existing rows into a reducer and returns it with a tail at the end of
/// the rows read. Tasks started there are kept only while their output file is still held: a
/// task that ended without a notification (its Claude process exited) leaves none, and a monitor
/// (no output file) from an earlier process cannot be checked.
fn replay(path: PathBuf) -> (Reducer, Tail) {
    use std::io::BufRead;
    let mut reducer = Reducer::default();
    let mut offset = 0u64;
    if let Ok(file) = std::fs::File::open(&path) {
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if line.last() != Some(&b'\n') {
                        break; // a row still being written: the tail reads it whole
                    }
                    offset += n as u64;
                    if replay_relevant(&line)
                        && let Ok(row) = serde_json::from_slice::<Value>(&line)
                    {
                        reducer.apply(&row);
                    }
                }
            }
        }
    }
    reducer.drop_missing_outputs();
    reducer.drop_unheld(Duration::ZERO, is_held);
    reducer.tasks.retain(|t| t.output_path.is_some());
    reducer.forget_dropped();
    (
        reducer,
        Tail {
            path,
            offset,
            partial: Vec::new(),
        },
    )
}

/// Rows that can start or end a task; the rest of a long transcript is not parsed.
fn replay_relevant(line: &[u8]) -> bool {
    const MARKS: [&[u8]; 6] = [
        b"\"tool_use\"",
        b"backgroundTaskId",
        b"Monitor started",
        b"task-notification",
        b"\"task_id\"",
        b"\"shell_id\"",
    ];
    MARKS.iter().any(|m| line.windows(m.len()).any(|w| w == *m))
}

/// The `tool_use` a result answers.
#[derive(Debug, Clone, Default)]
struct Call {
    name: String,
    command: Option<String>,
    description: Option<String>,
}

/// Folds transcript rows into the live task set.
#[derive(Debug, Default)]
pub(crate) struct Reducer {
    calls: HashMap<String, Call>,
    order: VecDeque<String>,
    tasks: Vec<Task>,
    /// When each task was first seen.
    seen: HashMap<String, Instant>,
}

impl Reducer {
    /// Applies one transcript row. `true` when the task set changed.
    pub(crate) fn apply(&mut self, row: &Value) -> bool {
        match row["type"].as_str() {
            Some("assistant") => {
                self.remember_calls(row);
                false
            }
            Some("user") => self.user_row(row),
            Some("queue-operation") if row["operation"] == "enqueue" => {
                self.notification(row["content"].as_str().unwrap_or_default())
            }
            _ => false,
        }
    }

    /// Drops tasks seen at least `older_than` ago whose known output file no process holds
    /// (`held`); `true` when any was dropped.
    pub(crate) fn drop_unheld(
        &mut self,
        older_than: Duration,
        held: impl Fn(&Path) -> bool,
    ) -> bool {
        let before = self.tasks.len();
        let seen = &self.seen;
        self.tasks.retain(|t| {
            let old = seen.get(&t.id).is_some_and(|at| at.elapsed() >= older_than);
            !old || t.output_path.as_deref().is_none_or(|p| held(Path::new(p)))
        });
        self.forget_dropped();
        self.tasks.len() != before
    }

    /// The output files of the tasks seen at least `older_than` ago.
    pub(crate) fn outputs_seen_before(&self, older_than: Duration) -> HashSet<PathBuf> {
        self.tasks
            .iter()
            .filter(|t| {
                self.seen
                    .get(&t.id)
                    .is_some_and(|at| at.elapsed() >= older_than)
            })
            .filter_map(|t| t.output_path.as_deref().map(PathBuf::from))
            .collect()
    }

    fn forget_dropped(&mut self) {
        let live: HashSet<&str> = self.tasks.iter().map(|t| t.id.as_str()).collect();
        self.seen.retain(|id, _| live.contains(id.as_str()));
    }

    /// Drops tasks whose known output file is gone; `true` when any was dropped.
    pub(crate) fn drop_missing_outputs(&mut self) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| {
            t.output_path
                .as_deref()
                .is_none_or(|p| Path::new(p).exists())
        });
        self.forget_dropped();
        self.tasks.len() != before
    }

    fn remember_calls(&mut self, row: &Value) {
        for block in row["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            let call = Call {
                name: block["name"].as_str().unwrap_or_default().to_string(),
                command: block["input"]["command"].as_str().map(str::to_string),
                description: block["input"]["description"].as_str().map(str::to_string),
            };
            if self.calls.insert(id.to_string(), call).is_none() {
                self.order.push_back(id.to_string());
            }
            while self.order.len() > MAX_CALLS {
                if let Some(old) = self.order.pop_front() {
                    self.calls.remove(&old);
                }
            }
        }
    }

    fn user_row(&mut self, row: &Value) -> bool {
        let mut changed = false;
        let content = &row["message"]["content"];
        if let Some(text) = content.as_str() {
            changed |= self.notification(text);
        }
        for block in content.as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_result") => {
                    changed |= self.tool_result(row, block);
                }
                Some("text") => {
                    changed |= self.notification(block["text"].as_str().unwrap_or_default());
                }
                _ => {}
            }
        }
        let result = &row["toolUseResult"];
        if let Some(id) = result["task_id"]
            .as_str()
            .or_else(|| result["shell_id"].as_str())
        {
            changed |= self.remove(id);
        }
        changed
    }

    /// A tool result that starts a task: a background Bash call or a started Monitor.
    fn tool_result(&mut self, row: &Value, block: &Value) -> bool {
        let Some(call_id) = block["tool_use_id"].as_str() else {
            return false;
        };
        let Some(call) = self.calls.get(call_id).cloned() else {
            return false;
        };
        let text = result_text(&block["content"]);
        if let Some(id) = row["toolUseResult"]["backgroundTaskId"].as_str() {
            if self.tasks.iter().any(|t| t.id == id) {
                return false;
            }
            self.seen.insert(id.to_string(), Instant::now());
            self.tasks.push(Task {
                id: id.to_string(),
                kind: "shell".into(),
                description: call.description,
                command: call.command,
                cwd: None,
                pid: None,
                can_stop: Some(true),
                started_at: row["timestamp"].as_str().and_then(parse_utc_ms),
                output_path: output_path(&text),
            });
            return true;
        }
        if let Some((id, tool)) = mcp_background(&text) {
            if self.tasks.iter().any(|t| t.id == id) {
                return false;
            }
            self.seen.insert(id.clone(), Instant::now());
            self.tasks.push(Task {
                id,
                kind: "other".into(),
                description: Some(tool),
                command: None,
                cwd: None,
                pid: None,
                can_stop: Some(false),
                started_at: row["timestamp"].as_str().and_then(parse_utc_ms),
                output_path: None,
            });
            return true;
        }
        if call.name == "Monitor" {
            let Some(rest) = text.strip_prefix("Monitor started (task ") else {
                return false;
            };
            let id: String = rest
                .chars()
                .take_while(|c| !matches!(c, ',' | ' ' | ')'))
                .collect();
            if id.is_empty() || self.tasks.iter().any(|t| t.id == id) {
                return false;
            }
            self.seen.insert(id.clone(), Instant::now());
            self.tasks.push(Task {
                id,
                kind: "monitor".into(),
                description: call.description,
                command: call.command,
                cwd: None,
                pid: None,
                can_stop: Some(false),
                started_at: row["timestamp"].as_str().and_then(parse_utc_ms),
                output_path: None,
            });
            return true;
        }
        false
    }

    /// A `<task-notification>` ends the task it names.
    fn notification(&mut self, text: &str) -> bool {
        if !text.contains("<task-notification>") {
            return false;
        }
        let Some(id) = paseo_claude::sessions::tag_body(text, "task-id") else {
            return false;
        };
        self.remove(id.trim())
    }

    fn remove(&mut self, id: &str) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|t| t.id != id);
        self.seen.remove(id);
        self.tasks.len() != before
    }
}

/// The text of a tool result: a string, or the text blocks of an array.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// An MCP call Claude moved to the background: `MCP tool "<server>/<tool>" was moved to the
/// background as task <id> ...`. Returns the task id and the `<server>/<tool>` name.
fn mcp_background(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix("MCP tool \"")?;
    let (tool, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(" was moved to the background as task ")?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    (!id.is_empty()).then(|| (id, tool.to_string()))
}

/// The output file named in a background start: `... Output is being written to: <path>.output. ...`.
fn output_path(text: &str) -> Option<String> {
    const MARK: &str = "Output is being written to: ";
    let rest = &text[text.find(MARK)? + MARK.len()..];
    let end = rest.find(".output")? + ".output".len();
    Some(rest[..end].trim().to_string())
}

/// Reads a transcript as it grows: complete lines only.
#[derive(Debug)]
pub(crate) struct Tail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl Tail {
    /// Tails `path` from its current end (0 when it does not exist yet).
    #[cfg(test)]
    pub(crate) fn at_end(path: PathBuf) -> Self {
        let offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self {
            path,
            offset,
            partial: Vec::new(),
        }
    }

    /// The rows appended since the last call.
    fn read_new(&mut self) -> Vec<Value> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return Vec::new();
        };
        if meta.len() < self.offset {
            self.offset = meta.len();
            self.partial.clear();
        }
        if meta.len() == self.offset {
            return Vec::new();
        }
        let mut bytes = Vec::new();
        let read = std::fs::File::open(&self.path).and_then(|mut f| {
            f.seek(SeekFrom::Start(self.offset))?;
            f.take(meta.len() - self.offset).read_to_end(&mut bytes)
        });
        match read {
            Ok(n) => {
                self.offset += n as u64;
                self.feed(&bytes)
            }
            Err(_) => Vec::new(),
        }
    }

    /// Feeds bytes read from the file; returns the rows completed by them.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<Value> {
        self.partial.extend_from_slice(bytes);
        let Some(last) = self.partial.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        let rest = self.partial.split_off(last + 1);
        let complete = std::mem::replace(&mut self.partial, rest);
        complete
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .collect()
    }
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fff]Z` to ms since the epoch.
pub(crate) fn parse_utc_ms(s: &str) -> Option<i64> {
    let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    if d.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|p| p.parse::<i64>().ok());
    let (h, mi, sec) = (t.next()??, t.next()??, t.next()??);
    if t.next().is_some() {
        return None;
    }
    let frac: String = frac.chars().take(3).collect();
    let ms = format!("{frac:0<3}").parse::<i64>().ok()?;
    // Days since the epoch (Howard Hinnant's civil-calendar algorithm).
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + h * 3600 + mi * 60 + sec) * 1000 + ms)
}

/// State shared by the poll task and [`ClaudeWatch::stop`].
struct Shared {
    reducer: Reducer,
    sink: TaskSink,
}

/// One session's watch: the poll task is aborted when this is dropped.
pub(crate) struct ClaudeWatch {
    session: TaskSession,
    shared: Arc<Mutex<Shared>>,
    poll: tokio::task::JoinHandle<()>,
}

impl Drop for ClaudeWatch {
    fn drop(&mut self) {
        self.poll.abort();
    }
}

#[async_trait]
impl TaskWatch for ClaudeWatch {
    async fn stop(&self, id: &str) -> anyhow::Result<bool> {
        let (task, others, sink) = {
            let st = self.shared.lock().expect("background tasks state");
            let Some(task) = st.reducer.tasks.iter().find(|t| t.id == id).cloned() else {
                return Ok(false);
            };
            if task.can_stop != Some(true) {
                anyhow::bail!("only the agent can stop task {id}");
            }
            let others: Vec<String> = st
                .reducer
                .tasks
                .iter()
                .filter_map(|t| t.output_path.clone())
                .collect();
            (task, others, st.sink.clone())
        };
        let path = task
            .output_path
            .map(PathBuf::from)
            .unwrap_or_else(|| fallback_output(&self.session, id, &others));
        tokio::task::spawn_blocking(move || signal_holders(&path))
            .await
            .map_err(|e| anyhow::anyhow!("stop task {id}: {e}"))?;
        let snapshot = {
            let mut st = self.shared.lock().expect("background tasks state");
            st.reducer.remove(id);
            st.reducer.tasks.clone()
        };
        sink(snapshot);
        Ok(true)
    }
}

/// Where a task's output file is when the transcript did not say: next to another task's
/// output, else in Claude Code's per-session tasks directory.
fn fallback_output(session: &TaskSession, id: &str, others: &[String]) -> PathBuf {
    if let Some(dir) = others.iter().find_map(|p| Path::new(p).parent()) {
        return dir.join(format!("{id}.output"));
    }
    let env = |k: &str| {
        session
            .launch
            .env
            .get(k)
            .cloned()
            .or_else(|| std::env::var(k).ok())
    };
    let tmp = env("CLAUDE_CODE_TMPDIR").unwrap_or_else(|| "/tmp".into());
    PathBuf::from(tmp)
        .join(format!("claude-{}", current_uid()))
        .join(paseo_claude::sessions::encode(
            &paseo_provider::transcript::canonical(&session.cwd),
        ))
        .join(&session.session_id)
        .join("tasks")
        .join(format!("{id}.output"))
}

fn current_uid() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|u| u.split_whitespace().next().map(str::to_string))
        })
        .or_else(|| {
            let out = std::process::Command::new("id").arg("-u").output().ok()?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "0".into())
}

/// Some process holds `path` open. When the holders cannot be listed (no `lsof`), the task is
/// taken as still running: dropping a live task hides it, keeping a finished one shows it until
/// its notification arrives.
pub(crate) fn is_held(path: &Path) -> bool {
    path.exists()
        && holders(&paseo_provider::transcript::canonical(path)).is_none_or(|pids| !pids.is_empty())
}

/// Sends SIGTERM to each process group holding `path` open, except the daemon's own group.
fn signal_holders(path: &Path) {
    let path = paseo_provider::transcript::canonical(path);
    let own = pgid_of(std::process::id());
    let groups: std::collections::BTreeSet<u32> = holders(&path)
        .unwrap_or_default()
        .into_iter()
        .filter_map(pgid_of)
        .filter(|g| *g > 1 && Some(*g) != own)
        .collect();
    for g in groups {
        paseo_provider::procs::signal_group(g, "TERM");
    }
}

/// Pids with `path` open; `None` when they cannot be listed.
#[cfg(target_os = "linux")]
fn holders(path: &Path) -> Option<Vec<u32>> {
    let mut pids = Vec::new();
    let procs = std::fs::read_dir("/proc").ok()?;
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p == path))
        {
            pids.push(pid);
        }
    }
    Some(pids)
}

/// Pids with `path` open; `None` when they cannot be listed. `lsof` lives in `/usr/sbin` on
/// macOS, which a launchd service's PATH can lack.
#[cfg(not(target_os = "linux"))]
fn holders(path: &Path) -> Option<Vec<u32>> {
    let out = ["/usr/sbin/lsof", "lsof"].iter().find_map(|bin| {
        std::process::Command::new(bin)
            .arg("-t")
            .arg(path)
            .output()
            .ok()
    })?;
    // `lsof` exits 1 both when nothing holds the file and on errors; errors print to stderr.
    if !out.status.success() && !out.stderr.is_empty() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect(),
    )
}

/// The process group of `pid`.
#[cfg(target_os = "linux")]
fn pgid_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised command name: state, ppid, pgrp.
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(2)?.parse().ok()
}

/// The process group of `pid`.
#[cfg(not(target_os = "linux"))]
fn pgid_of(pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::broadcast;

    /// Recorded by Claude's background-work.test.ts.
    #[test]
    fn claude_provider_parity_tasks() {
        let cases = include_str!("../../tests/fixtures/claude-background.jsonl");
        assert!(!cases.trim().is_empty());
        let mut reducer = Reducer::default();
        for (step, line) in cases.lines().enumerate() {
            let case: Value = serde_json::from_str(line).expect("recorded tasks");
            for row in case["rows"].as_array().expect("transcript rows") {
                reducer.apply(row);
            }
            let actual: Vec<_> = reducer
                .tasks
                .iter()
                .map(|task| json!({"id":task.id,"kind":task.kind,"description":task.description}))
                .collect();
            assert_eq!(json!(actual), case["expected"], "step {step}");
        }
    }

    fn bash_call(id: &str, command: &str, description: &str) -> Value {
        json!({"type": "assistant", "message": {"content": [{
            "type": "tool_use", "id": id, "name": "Bash",
            "input": {"command": command, "description": description, "run_in_background": true}
        }]}})
    }

    fn bash_start(call: &str, task: &str, output: &str) -> Value {
        json!({"type": "user", "timestamp": "2026-12-04T16:08:01.123Z",
            "toolUseResult": {"stdout": "", "backgroundTaskId": task},
            "message": {"content": [{"type": "tool_result", "tool_use_id": call,
                "content": format!("Command running in background with ID: {task}. Output is being written to: {output}. You will be notified when it completes.")}]}})
    }

    fn notification(task: &str) -> String {
        format!(
            "<task-notification>\n<task-id>{task}</task-id>\n<tool-use-id>toolu_x</tool-use-id>\n<output-file>/tmp/x.output</output-file>\n<status>completed</status>\n<summary>done</summary>\n</task-notification>"
        )
    }

    fn enqueue(task: &str) -> Value {
        json!({"type": "queue-operation", "operation": "enqueue", "content": notification(task)})
    }

    fn output_path(task: &str) -> String {
        format!("/tmp/claude-1004/-home-x/SID/tasks/{task}.output")
    }

    #[test]
    fn background_bash_start_is_a_shell_task() {
        let mut r = Reducer::default();
        assert!(!r.apply(&bash_call("toolu_1", "sleep 300", "Wait")));
        assert!(r.apply(&bash_start(
            "toolu_1",
            "blo6v1773",
            &output_path("blo6v1773")
        )));
        let t = &r.tasks[0];
        assert_eq!(t.id, "blo6v1773");
        assert_eq!(t.kind, "shell");
        assert_eq!(t.can_stop, Some(true));
        assert_eq!(t.command.as_deref(), Some("sleep 300"));
        assert_eq!(t.description.as_deref(), Some("Wait"));
        assert_eq!(
            t.started_at,
            Some(parse_utc_ms("2026-12-04T16:08:01.123Z").expect("test fixture"))
        );
        assert_eq!(
            t.output_path.as_deref(),
            Some(output_path("blo6v1773").as_str())
        );
    }

    #[test]
    fn monitor_start_is_a_monitor_task() {
        let mut r = Reducer::default();
        let call = json!({"type": "assistant", "message": {"content": [{
            "type": "tool_use", "id": "toolu_m", "name": "Monitor",
            "input": {"command": "tail -f log", "description": "Watch log"}}]}});
        r.apply(&call);
        let result = json!({"type": "user", "message": {"content": [{
            "type": "tool_result", "tool_use_id": "toolu_m",
            "content": "Monitor started (task b8p823j8y, expires in 15m). Events will arrive."}]}});
        assert!(r.apply(&result));
        let t = &r.tasks[0];
        assert_eq!(t.id, "b8p823j8y");
        assert_eq!(t.kind, "monitor");
        assert_eq!(t.can_stop, Some(false));
        assert_eq!(t.command.as_deref(), Some("tail -f log"));
        assert_eq!(t.description.as_deref(), Some("Watch log"));
        assert_eq!(t.output_path, None);
    }

    /// Rows from a real Claude Code 2.1.331 transcript (M2, task khod4gads).
    #[test]
    fn an_mcp_call_moved_to_the_background_is_an_other_task_until_notified() {
        let mut r = Reducer::default();
        r.apply(&json!({"type": "assistant", "message": {"content": [{
            "type": "tool_use", "id": "toolu_01NiFngbKBkLfaD4kJMADdkX",
            "name": "mcp__paseo__workspace_create", "input": {"title": "deploy"}}]}}));
        let text = "MCP tool \"paseo/workspace_create\" was moved to the background as task khod4gads so that a message that arrived while it was running can reach you; it was not interrupted and keeps running; you'll receive a notification with the result when it completes. You can keep working in the meantime. To stop it, use TaskStop with task_id \"khod4gads\". Note: it does not survive exiting this session.";
        let start = json!({"type": "user", "timestamp": "2026-12-14T03:01:16.679Z",
            "message": {"role": "user", "content": [{"tool_use_id": "toolu_01NiFngbKBkLfaD4kJMADdkX",
                "type": "tool_result", "content": [{"type": "text", "text": text}]}]},
            "toolUseResult": [{"type": "text", "text": text}],
            "mcpCallNotReadOnly": "no_hint"});
        assert!(r.apply(&start));
        let t = &r.tasks[0];
        assert_eq!(t.id, "khod4gads");
        assert_eq!(t.kind, "other");
        assert_eq!(t.can_stop, Some(false));
        assert_eq!(t.description.as_deref(), Some("paseo/workspace_create"));
        assert_eq!(t.command, None);
        assert_eq!(t.output_path, None);
        assert_eq!(
            t.started_at,
            Some(parse_utc_ms("2026-12-14T03:01:16.679Z").expect("test fixture"))
        );
        assert!(!r.apply(&start), "a repeated start adds nothing");
        let ended = json!({"type": "queue-operation", "operation": "enqueue",
            "content": "<task-notification>\n<task-id>khod4gads</task-id>\n<status>failed</status>\n<summary>MCP task khod4gads (paseo/workspace_create) failed.</summary>\n<result>\nTask failed: The operation timed out.\n</result>\n</task-notification>"});
        assert!(r.apply(&ended));
        assert!(r.tasks.is_empty());
    }

    #[test]
    fn queue_notification_ends_the_task() {
        let mut r = Reducer::default();
        r.apply(&bash_call("toolu_1", "sleep 1", "d"));
        r.apply(&bash_start(
            "toolu_1",
            "blo6v1773",
            &output_path("blo6v1773"),
        ));
        assert!(r.apply(&enqueue("blo6v1773")));
        assert!(r.tasks.is_empty());
    }

    #[test]
    fn user_task_notification_string_ends_the_task() {
        let mut r = Reducer::default();
        r.apply(&bash_call("toolu_1", "sleep 1", "d"));
        r.apply(&bash_start(
            "toolu_1",
            "blo6v1773",
            &output_path("blo6v1773"),
        ));
        let row = json!({"type": "user", "origin": {"kind": "task-notification"},
            "message": {"content": notification("blo6v1773")}});
        assert!(r.apply(&row));
        assert!(r.tasks.is_empty());
    }

    #[test]
    fn task_stop_result_ends_the_task_and_kill_shell_too() {
        let mut r = Reducer::default();
        r.apply(&bash_call("toolu_1", "sleep 1", "d"));
        r.apply(&bash_start(
            "toolu_1",
            "blo6v1773",
            &output_path("blo6v1773"),
        ));
        r.apply(&bash_call("toolu_2", "sleep 2", "e"));
        r.apply(&bash_start("toolu_2", "bxyz1234", &output_path("bxyz1234")));
        let stop = json!({"type": "user", "toolUseResult": {
            "message": "Successfully stopped task: blo6v1773 (sleep 1)",
            "task_id": "blo6v1773", "task_type": "local_bash"}, "message": {"content": []}});
        assert!(r.apply(&stop));
        assert_eq!(r.tasks.len(), 1);
        let kill = json!({"type": "user", "toolUseResult": {"shell_id": "bxyz1234"},
            "message": {"content": []}});
        assert!(r.apply(&kill));
        assert!(r.tasks.is_empty());
    }

    /// A Claude process that exits kills its background shells without writing their
    /// notifications, and `claude-agent-acp` outlives it (it replaces or closes the query). A
    /// task whose output file no process holds any more has ended, as TS's list clears when
    /// the Claude process exits. A task seen too recently, or without an output file, stays.
    #[test]
    fn a_task_whose_output_nobody_holds_has_ended() {
        let mut r = Reducer::default();
        for (call, task) in [("toolu_1", "bheld"), ("toolu_2", "bgone")] {
            r.apply(&bash_call(call, "sleep 300", "Wait"));
            r.apply(&bash_start(call, task, &output_path(task)));
        }
        let held = |p: &Path| p.to_string_lossy().contains("bheld");
        assert!(
            !r.drop_unheld(Duration::from_secs(60), held),
            "tasks seen just now are not checked"
        );
        assert!(r.drop_unheld(Duration::ZERO, held));
        let ids: Vec<_> = r.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["bheld"]);
        assert!(!r.drop_unheld(Duration::ZERO, held));
    }

    /// A command Claude moved to the background when it outran its Bash timeout (the `du` that
    /// hit 180s) carries `backgroundTaskId` like a `run_in_background` call; its call has no
    /// `run_in_background`.
    #[test]
    fn a_command_moved_to_the_background_on_timeout_is_a_shell_task() {
        let mut r = Reducer::default();
        r.apply(&json!({"type": "assistant", "message": {"content": [{
            "type": "tool_use", "id": "toolu_du", "name": "Bash",
            "input": {"command": "du -sh ~/Library/Caches", "description": "Size caches", "timeout": 180000}
        }]}}));
        let out = output_path("b267wv3hr");
        assert!(r.apply(&json!({"type": "user", "timestamp": "2026-12-14T01:53:17.000Z",
            "toolUseResult": {"stdout": "", "backgroundTaskId": "b267wv3hr", "timedOutAfterMs": 180000},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_du",
                "content": format!("Command did not complete within its 180s timeout and was moved to the background (ID: b267wv3hr). Output is being written to: {out}. You will be notified when it completes.")}]}})));
        assert_eq!(r.tasks[0].id, "b267wv3hr");
        assert_eq!(
            r.tasks[0].command.as_deref(),
            Some("du -sh ~/Library/Caches")
        );
        assert_eq!(r.tasks[0].output_path.as_deref(), Some(out.as_str()));
    }

    /// A watch that starts after a task did (daemon restart, reloaded session) finds it in the
    /// transcript; tasks that ended, or whose output nobody holds any more, are not listed, and
    /// the tail goes on from the end of the rows read.
    #[cfg(target_os = "linux")]
    #[test]
    fn replay_lists_the_tasks_still_running() {
        let dir = tempfile::tempdir().expect("test fixture");
        let live = dir.path().join("blive.output");
        let gone = dir.path().join("bgone.output");
        let done = dir.path().join("bdone.output");
        let file = std::fs::File::create(&live).expect("test fixture");
        std::fs::File::create(&gone).expect("test fixture");
        std::fs::File::create(&done).expect("test fixture");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::from(file))
            .spawn()
            .expect("test fixture");
        let mut rows = Vec::new();
        for (call, task, out) in [
            ("toolu_1", "blive", &live),
            ("toolu_2", "bgone", &gone),
            ("toolu_3", "bdone", &done),
        ] {
            rows.push(bash_call(call, "sleep 300", "Wait"));
            rows.push(bash_start(call, task, &out.to_string_lossy()));
        }
        rows.push(enqueue("bdone"));
        rows.push(
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "ok"}]}}),
        );
        let transcript = dir.path().join("session.jsonl");
        let mut body: String = rows.iter().map(|r| format!("{r}\n")).collect();
        let complete = body.len() as u64;
        body.push_str("{\"type\": \"user\""); // a row still being written
        std::fs::write(&transcript, body).expect("test fixture");

        let (r, tail) = replay(transcript);
        let _ = child.kill();
        let _ = child.wait();
        let ids: Vec<_> = r.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["blive"]);
        assert_eq!(tail.offset, complete);
    }

    #[test]
    fn replay_of_a_missing_transcript_lists_nothing() {
        let (r, tail) = replay(PathBuf::from("/nonexistent/transcript.jsonl"));
        assert!(r.tasks.is_empty());
        assert_eq!(tail.offset, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_output_file_is_held_while_its_process_runs() {
        let dir = tempfile::tempdir().expect("test fixture");
        let out = dir.path().join("bsleep2.output");
        let file = std::fs::File::create(&out).expect("test fixture");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::from(file))
            .spawn()
            .expect("test fixture");
        let held_while_running = is_held(&out);
        let _ = child.kill();
        let _ = child.wait();
        assert!(held_while_running);
        assert!(!is_held(&out));
        assert!(!is_held(&dir.path().join("missing.output")));
    }

    #[test]
    fn notification_for_an_unknown_id_is_ignored() {
        let mut r = Reducer::default();
        r.apply(&bash_call("toolu_1", "sleep 1", "d"));
        r.apply(&bash_start(
            "toolu_1",
            "blo6v1773",
            &output_path("blo6v1773"),
        ));
        assert!(!r.apply(&enqueue("a7subagent")));
        assert_eq!(r.tasks.len(), 1);
    }

    #[test]
    fn foreground_bash_without_background_id_is_not_a_task() {
        let mut r = Reducer::default();
        r.apply(&bash_call("toolu_1", "ls", "list"));
        let row = json!({"type": "user", "toolUseResult": {"stdout": "a\nb", "stderr": ""},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_1",
                "content": "a\nb"}]}});
        assert!(!r.apply(&row));
        assert!(r.tasks.is_empty());
    }

    #[test]
    fn remembered_calls_are_bounded() {
        let mut r = Reducer::default();
        for i in 0..(MAX_CALLS + 10) {
            r.apply(&bash_call(&format!("toolu_{i}"), "true", "d"));
        }
        assert!(r.calls.len() <= MAX_CALLS);
        assert!(!r.calls.contains_key("toolu_0"));
        assert!(r.calls.contains_key(&format!("toolu_{}", MAX_CALLS + 9)));
    }

    #[test]
    fn tail_holds_a_partial_line_until_its_newline_arrives() {
        let mut t = Tail::at_end(PathBuf::from("/nonexistent/transcript.jsonl"));
        assert!(t.feed(b"{\"a\":1}\n{\"b\"").len() == 1);
        let rows = t.feed(b":2}\n\n");
        assert_eq!(rows, vec![json!({"b": 2})]);
    }

    #[test]
    fn tail_skips_bad_lines() {
        let mut t = Tail::at_end(PathBuf::from("/nonexistent/transcript.jsonl"));
        let rows = t.feed(b"not json\n{\"ok\":true}\n");
        assert_eq!(rows, vec![json!({"ok": true})]);
    }

    #[test]
    fn parses_utc_timestamps() {
        assert_eq!(parse_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc_ms("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(
            parse_utc_ms("2026-12-04T16:08:01.123Z"),
            Some(1_796_400_481_123)
        );
        assert_eq!(parse_utc_ms("2026-12-04 16:08:01"), None);
    }

    fn session(dir: &Path, session_id: &str) -> TaskSession {
        struct NoAdapter(broadcast::Sender<(String, Value)>);
        #[async_trait]
        impl paseo_plugin::AdapterLink for NoAdapter {
            async fn request(&self, _m: &str, _p: Value) -> anyhow::Result<Value> {
                anyhow::bail!("no adapter in this test")
            }
            fn notifications(&self) -> broadcast::Receiver<(String, Value)> {
                self.0.subscribe()
            }
        }
        let mut launch = paseo_plugin::ProviderLaunch::new("claude", &[]);
        launch.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            dir.join("config").display().to_string(),
        );
        TaskSession {
            session_id: session_id.into(),
            cwd: dir.join("work"),
            launch,
            init: Value::Null,
            adapter: Arc::new(NoAdapter(broadcast::channel(1).0)),
        }
    }

    async fn wait_for(f: impl Fn() -> bool) {
        for _ in 0..100 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition not reached in 5s");
    }

    #[tokio::test]
    async fn air_tasks_work_without_a_transcript_and_stop_through_the_adapter() -> anyhow::Result<()>
    {
        struct Adapter;
        #[async_trait]
        impl paseo_plugin::AdapterLink for Adapter {
            async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
                assert_eq!(method, "_session/async_task/stop");
                assert_eq!(params, json!({"sessionId":"SID","asyncTaskId":"b"}));
                Ok(json!({}))
            }
            fn notifications(&self) -> broadcast::Receiver<(String, Value)> {
                broadcast::channel(1).1
            }
        }

        let dir = tempfile::tempdir()?;
        let mut session = session(dir.path(), "SID");
        session.init =
            json!({"_meta":{"jetbrains":{"air":{"version":1,"capabilities":["asyncTasks"]}}}});
        session.adapter = Arc::new(Adapter);
        let (tx, rx) = tokio::sync::watch::channel(vec![]);
        let watch = Claude
            .watch(
                session,
                Arc::new(move |tasks| {
                    tx.send_replace(tasks);
                }),
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing task watch"))?;
        watch.session_update(&json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"b","taskType":"shell","canStop":true}));
        assert_eq!(rx.borrow().len(), 1);
        assert!(!watch.stop("unknown").await?);
        assert!(watch.stop("b").await?);
        assert_eq!(rx.borrow().len(), 1);
        watch.session_update(
            &json!({"sessionUpdate":"async_task_state_update","asyncTaskId":"b","state":"stopped"}),
        );
        assert!(rx.borrow().is_empty());
        watch.session_update(&json!({"sessionUpdate":"async_task_spawned","asyncTaskId":"m","taskType":"monitor","canStop":false}));
        assert_eq!(rx.borrow()[0].kind, "monitor");
        assert!(watch.stop("m").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn watch_follows_the_transcript_live() {
        let dir = tempfile::tempdir().expect("test fixture");
        let session = session(dir.path(), "SID");
        std::fs::create_dir_all(dir.path().join("work")).expect("test fixture");
        let transcript = paseo_claude::sessions::claude_transcript(
            &dir.path().join("config"),
            &dir.path().join("work"),
            "SID",
        );
        std::fs::create_dir_all(transcript.parent().expect("test fixture")).expect("test fixture");
        std::fs::write(&transcript, "").expect("test fixture");
        let out = dir.path().join("blo6v1773.output");
        std::fs::write(&out, "").expect("test fixture");

        let seen: Arc<StdMutex<Vec<Vec<Task>>>> = Arc::default();
        let sink_seen = seen.clone();
        let sink: TaskSink =
            Arc::new(move |tasks| sink_seen.lock().expect("test fixture").push(tasks));
        let watch = Claude
            .watch(session, sink)
            .await
            .expect("test fixture")
            .expect("a watch");
        let last_len = || seen.lock().expect("test fixture").last().map(Vec::len);
        wait_for(|| last_len() == Some(0)).await;

        let start = bash_call("toolu_1", "sleep 300", "Wait");
        let start_result = bash_start("toolu_1", "blo6v1773", &out.display().to_string());
        let mut text = format!("{start}\n{start_result}\n");
        std::fs::write(&transcript, &text).expect("test fixture");
        wait_for(|| last_len() == Some(1)).await;

        text.push_str(&format!("{}\n", enqueue("blo6v1773")));
        std::fs::write(&transcript, &text).expect("test fixture");
        wait_for(|| last_len() == Some(0)).await;
        drop(watch);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stop_signals_the_group_holding_the_output_file() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().expect("test fixture");
        let out = dir.path().join("bsleep1.output");
        let file = std::fs::File::create(&out).expect("test fixture");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::from(file))
            .process_group(0)
            .spawn()
            .expect("test fixture");

        let mut reducer = Reducer::default();
        reducer.apply(&bash_call("toolu_1", "sleep 30", "Wait"));
        reducer.apply(&bash_start(
            "toolu_1",
            "bsleep1",
            &out.display().to_string(),
        ));
        let watch = ClaudeWatch {
            session: session(dir.path(), "SID"),
            shared: Arc::new(Mutex::new(Shared {
                reducer,
                sink: Arc::new(|_| {}),
            })),
            poll: tokio::spawn(async {}),
        };

        assert!(!watch.stop("nope").await.expect("test fixture"));
        assert!(watch.stop("bsleep1").await.expect("test fixture"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait().expect("test fixture").is_some() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "sleep still running");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
