//! Sessions continued outside Paseo (V12). Claude Code (`claude --resume`)
//! and Codex (`codex resume`) append a resumed session's turns to the same
//! transcript `agent.sessions.list` and `agent.import` read. For every live
//! Claude or Codex agent with a session id, the transcript's directory is
//! watched (inotify / FSEvents through `notify`, no polling); after a quiet
//! [`DEBOUNCE`] the lines appended since the last look become timeline items
//! marked `external: true`, followed by a `turn_end`.
//!
//! The adapter Paseo runs writes the same file. Writes seen while Paseo
//! drives the session (a turn in flight, or the adapter active within
//! `OWN_WRITE_GRACE`; an imported or finished agent's adapter may sit idle)
//! are its own: they only move the read offset
//! (kept per agent in `external_sessions`, so turns made while the daemon was
//! down are imported at the next start). A transcript first seen is taken as
//! read up to its end: its history came in through `session/load`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use notify::{EventKind, RecursiveMode, Watcher};
use paseo_core::Ctx;
use paseo_protocol::types::{Agent, TimelineKind};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use paseo_plugin::{TranscriptItem, Transcripts};

use crate::runtime::{AGENTS_TOPIC, Agents};
use crate::sessions;
use crate::timeline::tool_detail;

/// Quiet time after the last write before new lines are read: a turn's
/// records arrive in a burst.
pub const DEBOUNCE: Duration = Duration::from_millis(500);
/// An agent whose transcript was not found is looked up again at most this
/// often (agents upsert on every status change).
const RETRY_MISSING: Duration = Duration::from_secs(60);
/// Most bytes read per look; a longer backlog is read over several looks.
const MAX_READ: u64 = 32 << 20;

pub fn init_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS external_sessions (
            agent_id TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            -- Bytes of the transcript already in the timeline (or Paseo's own).
            offset INTEGER NOT NULL);",
    )?;
    Ok(())
}

/// Start following transcripts; ends with `ctx.cancel`.
pub fn spawn(ctx: Ctx, agents: Arc<Agents>) {
    tokio::spawn(async move {
        if let Err(e) = run(ctx, agents).await {
            tracing::warn!("external session watch stopped: {e}");
        }
    });
}

struct Tracked {
    /// The provider and session followed: another (`agent.provider.switch`)
    /// means another transcript.
    session: (String, String),
    path: PathBuf,
    dir: PathBuf,
    tx: mpsc::UnboundedSender<()>,
    cancel: CancellationToken,
}

struct State {
    ctx: Ctx,
    agents: Arc<Agents>,
    watcher: notify::RecommendedWatcher,
    /// Watched directories and how many tracked transcripts are in each.
    dirs: HashMap<PathBuf, usize>,
    tracked: HashMap<String, Tracked>,
    missing: HashMap<String, Instant>,
}

async fn run(ctx: Ctx, agents: Arc<Agents>) -> anyhow::Result<()> {
    let (fs_tx, mut fs_rx) = mpsc::unbounded_channel::<notify::Event>();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let _ = fs_tx.send(ev);
        }
    })?;
    // Listen before the first reconcile, so no agent change is missed.
    let mut changes = ctx.changes.listen();
    let mut st = State {
        ctx: ctx.clone(),
        agents,
        watcher,
        dirs: HashMap::new(),
        tracked: HashMap::new(),
        missing: HashMap::new(),
    };
    st.reconcile_all().await;
    loop {
        tokio::select! {
            () = ctx.cancel.cancelled() => break,
            ev = fs_rx.recv() => {
                let Some(ev) = ev else { break };
                if matches!(ev.kind, EventKind::Access(_)) {
                    continue;
                }
                for t in st.tracked.values() {
                    if ev.paths.contains(&t.path) {
                        let _ = t.tx.send(());
                    }
                }
            }
            ch = changes.recv() => match ch {
                Ok(ch) if ch.topic == AGENTS_TOPIC => match ch.delta["op"].as_str() {
                    Some("upsert") => {
                        if let Ok(a) = serde_json::from_value::<Agent>(ch.delta["item"].clone()) {
                            st.reconcile(&a).await;
                        }
                    }
                    Some("remove") => st.untrack(&ch.key),
                    _ => {}
                },
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => st.reconcile_all().await,
                Err(RecvError::Closed) => break,
            },
        }
    }
    for (_, t) in st.tracked.drain() {
        t.cancel.cancel();
    }
    Ok(())
}

impl State {
    async fn reconcile_all(&mut self) {
        let all = match self.agents.list(None, None).await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!("external session watch: listing agents: {e}");
                return;
            }
        };
        let ids: std::collections::HashSet<_> = all.iter().map(|a| a.id.clone()).collect();
        let gone: Vec<String> = self
            .tracked
            .keys()
            .filter(|id| !ids.contains(*id))
            .cloned()
            .collect();
        for id in gone {
            self.untrack(&id);
        }
        for a in &all {
            self.reconcile(a).await;
        }
    }

    async fn reconcile(&mut self, a: &Agent) {
        let Some(session_id) = a.session_id.as_deref().filter(|_| !a.archived) else {
            self.untrack(&a.id);
            return;
        };
        match self.tracked.get(&a.id) {
            Some(t) if t.session.0 == a.provider && t.session.1 == session_id => return,
            Some(_) => self.untrack(&a.id),
            None => {}
        }
        if self
            .missing
            .get(&a.id)
            .is_some_and(|at| at.elapsed() < RETRY_MISSING)
        {
            return;
        }
        let Some((transcripts, state_dir)) = self.agents.providers.transcripts(&a.provider) else {
            return;
        };
        let Ok(ws) = self.ctx.workspace(&a.workspace_id).await else {
            self.missing.insert(a.id.clone(), Instant::now());
            return;
        };
        let sid = session_id.to_string();
        let found = tokio::task::spawn_blocking(move || {
            transcripts.path(&state_dir, Path::new(&ws.path), &sid)
        })
        .await
        .ok()
        .flatten();
        let Some(path) = found else {
            self.missing.insert(a.id.clone(), Instant::now());
            return;
        };
        // File events carry the canonical path (macOS reports /private/var for /var, the temp
        // dir's form), and changes are matched by equality, so track the canonical path too.
        let path = path.canonicalize().unwrap_or(path);
        let Some(dir) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        if !self.dirs.contains_key(&dir)
            && let Err(e) = self.watcher.watch(&dir, RecursiveMode::NonRecursive)
        {
            tracing::debug!("not watching {}: {e}", dir.display());
            self.missing.insert(a.id.clone(), Instant::now());
            return;
        }
        *self.dirs.entry(dir.clone()).or_default() += 1;
        self.missing.remove(&a.id);
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = self.ctx.cancel.child_token();
        tokio::spawn(follow(
            self.ctx.clone(),
            self.agents.clone(),
            a.id.clone(),
            a.provider.clone(),
            path.clone(),
            rx,
            cancel.clone(),
        ));
        self.tracked.insert(
            a.id.clone(),
            Tracked {
                session: (a.provider.clone(), session_id.to_string()),
                path,
                dir,
                tx,
                cancel,
            },
        );
    }

    fn untrack(&mut self, id: &str) {
        self.missing.remove(id);
        let Some(t) = self.tracked.remove(id) else {
            return;
        };
        t.cancel.cancel();
        if let Some(n) = self.dirs.get_mut(&t.dir) {
            *n -= 1;
            if *n == 0 {
                self.dirs.remove(&t.dir);
                let _ = self.watcher.unwatch(&t.dir);
            }
        }
    }
}

/// Whether the agent's own adapter is what writes the transcript now.
/// One agent's transcript: catch up, then read after each burst of writes.
async fn follow(
    ctx: Ctx,
    agents: Arc<Agents>,
    id: String,
    provider: String,
    path: PathBuf,
    mut rx: mpsc::UnboundedReceiver<()>,
    cancel: CancellationToken,
) {
    let own = agents.driving(&id).await;
    sync_logged(&ctx, &agents, &id, &provider, &path, own).await;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            ev = rx.recv() => if ev.is_none() { return },
        }
        // Checked at each write, not only after the quiet time: the adapter
        // may have exited by then.
        let mut own = agents.driving(&id).await;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                ev = rx.recv() => {
                    if ev.is_none() {
                        return;
                    }
                    own |= agents.driving(&id).await;
                }
                () = tokio::time::sleep(DEBOUNCE) => break,
            }
        }
        sync_logged(&ctx, &agents, &id, &provider, &path, own).await;
    }
}

async fn sync_logged(ctx: &Ctx, agents: &Agents, id: &str, provider: &str, path: &Path, own: bool) {
    match sync(ctx, agents, id, provider, path, own).await {
        Ok(0) => {}
        Ok(n) => {
            tracing::info!(agent = %id, provider = %provider, items = n, "imported turns continued outside Paseo")
        }
        Err(e) => tracing::warn!("reading the transcript of agent {id}: {e}"),
    }
}

/// Read what was appended since the last look; import it unless `own`.
/// Returns how many items were added.
async fn sync(
    ctx: &Ctx,
    agents: &Agents,
    id: &str,
    provider: &str,
    path: &Path,
    own: bool,
) -> anyhow::Result<usize> {
    let path_s = path.to_string_lossy().into_owned();
    let (aid, p) = (id.to_string(), path_s.clone());
    let stored: Option<u64> = ctx
        .db
        .call(move |c| {
            let row: Option<(String, i64)> = c
                .query_row(
                    "SELECT path, offset FROM external_sessions WHERE agent_id=?1",
                    [aid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(row.filter(|(rp, _)| *rp == p).map(|(_, o)| o as u64))
        })
        .await?;
    let file = path.to_path_buf();
    let from = stored;
    let (end, bytes) = tokio::task::spawn_blocking(move || read_new(&file, from)).await??;
    let mut added = 0;
    if stored.is_some() && !own && !bytes.is_empty() {
        let mut items = match agents
            .providers
            .plugin(provider)
            .and_then(|p| p.transcripts())
        {
            Some(t) => parse(t.as_ref(), &bytes),
            None => vec![],
        };
        if !items.is_empty() {
            items.push((
                TimelineKind::TurnEnd,
                json!({"reason": "end_turn", "external": true}),
            ));
            let n = items.len();
            // Refused while Paseo drives the session: the lines are its own.
            if agents.append_external(id, items).await? {
                added = n;
            }
        }
    }
    if stored != Some(end) {
        let aid = id.to_string();
        ctx.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO external_sessions (agent_id, path, offset) VALUES (?1,?2,?3)
                     ON CONFLICT(agent_id) DO UPDATE SET path=excluded.path, offset=excluded.offset",
                    params![aid, path_s, end as i64],
                )?;
                Ok(())
            })
            .await?;
    }
    Ok(added)
}

/// `(new offset, complete lines after from)`. Without `from` (first sight):
/// the end, nothing read. A file shorter than `from` was rewritten: its end.
fn read_new(path: &Path, from: Option<u64>) -> std::io::Result<(u64, Vec<u8>)> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, vec![])),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    let Some(from) = from.filter(|&o| o <= len) else {
        return Ok((len, vec![]));
    };
    f.seek(SeekFrom::Start(from))?;
    let mut buf = vec![];
    f.take(MAX_READ).read_to_end(&mut buf)?;
    // A line still being written waits for the next look.
    let keep = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    buf.truncate(keep);
    Ok((from + keep as u64, buf))
}

/// The items `record` makes of each JSON line in `bytes`.
pub(crate) fn items(
    bytes: &[u8],
    record: impl Fn(&Value, &mut Vec<(TimelineKind, Value)>),
) -> Vec<TranscriptItem> {
    let mut out = vec![];
    for line in bytes.split(|&b| b == b'\n') {
        if let Ok(v) = serde_json::from_slice::<Value>(line) {
            record(&v, &mut out);
        }
    }
    out.into_iter()
        .map(|(kind, data)| transcript_item(kind, data))
        .collect()
}

/// A timeline item as a transcript reads it: its kind as the snake_case name.
pub(crate) fn transcript_item(kind: TimelineKind, data: Value) -> TranscriptItem {
    TranscriptItem {
        kind: serde_json::to_value(kind)
            .ok()
            .and_then(|k| k.as_str().map(String::from))
            .unwrap_or_default(),
        data,
    }
}

/// Timeline items for the transcript lines in `bytes`, read by
/// `transcripts`; items of a kind the timeline does not know are dropped.
pub fn parse(transcripts: &dyn Transcripts, bytes: &[u8]) -> Vec<(TimelineKind, Value)> {
    transcripts
        .items(bytes)
        .into_iter()
        .filter_map(|i| Some((serde_json::from_value(Value::String(i.kind)).ok()?, i.data)))
        .collect()
}

fn str_at<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn tool_item(id: &str, name: &str, title: String, kind: &str, input: Value) -> Value {
    let mut data = json!({
        "tool_call_id": id,
        "title": title,
        "kind": kind,
        "status": "completed",
        "input": input,
        "tool_name": name,
        "external": true,
    });
    data["detail"] = tool_detail(&data);
    data
}

pub(crate) fn message(text: &str) -> Value {
    json!({"text": text, "external": true})
}

/// One Claude Code record's items.
pub(crate) fn claude_record(v: &Value, out: &mut Vec<(TimelineKind, Value)>) {
    let content = &v["message"]["content"];
    match v["type"].as_str() {
        Some("user") => {
            if is_synthetic_user(v) {
                return;
            }
            let mut texts = vec![];
            match content {
                Value::String(s) => texts.push(s.as_str()),
                Value::Array(blocks) => {
                    for b in blocks {
                        match b["type"].as_str() {
                            Some("text") => texts.extend(b["text"].as_str()),
                            Some("tool_result") if b["is_error"] == true => {
                                mark_failed(out, b["tool_use_id"].as_str());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            let joined = texts.join("\n\n");
            let bare = sessions::strip_reminders(&joined);
            if sessions::is_task_notification(bare) {
                out.push((
                    TimelineKind::ToolCall,
                    task_notification(bare, v["uuid"].as_str()),
                ));
            } else if let Some(t) =
                sessions::typed_text(&joined).and_then(paseo_claude::sessions::user_prompt_text)
            {
                out.push((TimelineKind::UserMessage, message(&t)));
            }
        }
        Some("assistant") => {
            let Some(blocks) = content.as_array() else {
                return;
            };
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                            out.push((TimelineKind::AssistantMessage, message(t)));
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b["thinking"].as_str().filter(|t| !t.trim().is_empty()) {
                            out.push((TimelineKind::Thought, message(t)));
                        }
                    }
                    Some("tool_use") => {
                        let name = b["name"].as_str().unwrap_or("tool");
                        let input = b["input"].clone();
                        let (title, kind) = claude_tool(name, &input);
                        let id = b["id"].as_str().unwrap_or_default();
                        out.push((
                            TimelineKind::ToolCall,
                            tool_item(id, name, title, kind, input),
                        ));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// `isSyntheticHistoryUserEntry`: a user record Claude Code wrote itself
/// (`isMeta`, `isSynthetic`, tool output, or the `/model` command row with
/// `noCommandRan` that a model switch through the SDK leaves) and that
/// carries no `tool_result` block, which still settles a tool call.
fn is_synthetic_user(v: &Value) -> bool {
    let truthy = |v: &Value| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    };
    let synthetic = v["isSynthetic"] == true
        || v["isMeta"] == true
        || v["noCommandRan"] == true
        || truthy(&v["toolUseResult"]);
    let tool_result = v["message"]["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"));
    synthetic && !tool_result
}

/// A background task's `<task-notification>` as a compact tool call row:
/// the summary as its label, never the raw XML.
fn task_notification(text: &str, uuid: Option<&str>) -> Value {
    let tag = |name: &str| {
        paseo_claude::sessions::tag_body(text, name)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let status = tag("status").map(str::to_ascii_lowercase);
    let status = match status.as_deref() {
        Some("failed" | "error") => "failed",
        Some("canceled" | "cancelled" | "stopped" | "killed") => "canceled",
        _ => "completed",
    };
    let label = match (tag("summary"), status) {
        (Some(s), _) => s.to_string(),
        (None, "completed") => "Background task completed".to_string(),
        (None, s) => format!("Background task {s}"),
    };
    let id = uuid.or_else(|| tag("task-id")).unwrap_or("background_task");
    let mut detail = json!({"type": "plain_text", "label": label, "icon": "wrench"});
    if let Some(f) = tag("output-file").or_else(|| tag("output_file")) {
        detail["text"] = json!(format!("Output: {f}"));
    }
    let mut item = json!({
        "tool_call_id": format!("task_notification_{id}"),
        "title": label,
        "kind": "other",
        "status": status,
        "input": {"task_id": tag("task-id"), "tool_use_id": tag("tool-use-id").or_else(|| tag("tool_use_id"))},
        "tool_name": "task_notification",
        "detail": detail,
        "external": true,
    });
    if status == "failed" {
        item["error"] = json!(label);
    }
    item
}

fn mark_failed(out: &mut [(TimelineKind, Value)], tool_use_id: Option<&str>) {
    let Some(id) = tool_use_id else { return };
    if let Some((_, d)) = out
        .iter_mut()
        .rev()
        .find(|(k, d)| *k == TimelineKind::ToolCall && d["tool_call_id"] == id)
    {
        d["status"] = json!("failed");
    }
}

fn claude_tool(name: &str, input: &Value) -> (String, &'static str) {
    let path = str_at(input, &["file_path", "path", "notebook_path"]).unwrap_or_default();
    match name {
        "Bash" => (
            str_at(input, &["command"]).unwrap_or(name).to_string(),
            "execute",
        ),
        "Read" => (format!("Read {path}"), "read"),
        "Edit" | "MultiEdit" | "NotebookEdit" => (format!("Edit {path}"), "edit"),
        "Write" => (format!("Write {path}"), "edit"),
        "Grep" | "Glob" => (
            format!("{name} {}", str_at(input, &["pattern"]).unwrap_or_default()),
            "search",
        ),
        "WebFetch" => (
            format!("Fetch {}", str_at(input, &["url"]).unwrap_or_default()),
            "fetch",
        ),
        "WebSearch" => (
            format!("Search {}", str_at(input, &["query"]).unwrap_or_default()),
            "fetch",
        ),
        _ => (name.to_string(), "other"),
    }
}

pub(crate) fn codex_record(v: &Value, out: &mut Vec<(TimelineKind, Value)>) {
    let p = &v["payload"];
    match (v["type"].as_str(), p["type"].as_str()) {
        (Some("event_msg"), Some("user_message")) => {
            if let Some(t) = str_at(p, &["message"]).filter(|t| !sessions::is_codex_noise(t)) {
                out.push((TimelineKind::UserMessage, message(t.trim())));
            }
        }
        (Some("event_msg"), Some("agent_message")) => {
            if let Some(t) = str_at(p, &["message"]) {
                out.push((TimelineKind::AssistantMessage, message(t)));
            }
        }
        (Some("event_msg"), Some("agent_reasoning")) => {
            if let Some(t) = str_at(p, &["text"]) {
                out.push((TimelineKind::Thought, message(t)));
            }
        }
        (Some("response_item"), Some("function_call" | "custom_tool_call")) => {
            let name = p["name"].as_str().unwrap_or("tool");
            let id = str_at(p, &["call_id", "id"]).unwrap_or_default();
            // `arguments` is a JSON string; a custom tool's `input` is text.
            let input = match p.get("arguments").and_then(Value::as_str) {
                Some(args) => serde_json::from_str(args).unwrap_or_else(|_| json!(args)),
                None => json!({"input": p["input"]}),
            };
            let (title, kind) = codex_tool(name, &input);
            out.push((
                TimelineKind::ToolCall,
                tool_item(id, name, title, kind, input),
            ));
        }
        (Some("response_item"), Some("local_shell_call")) => {
            let input = p["action"].clone();
            let id = str_at(p, &["call_id", "id"]).unwrap_or_default();
            let (title, kind) = codex_tool("shell", &input);
            out.push((
                TimelineKind::ToolCall,
                tool_item(id, "shell", title, kind, input),
            ));
        }
        _ => {}
    }
}

fn codex_tool(name: &str, input: &Value) -> (String, &'static str) {
    match name {
        "shell" | "shell_command" | "exec_command" | "container.exec" => {
            let cmd = match input.get("command").or_else(|| input.get("cmd")) {
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Value::String(s)) => s.clone(),
                _ => name.to_string(),
            };
            (cmd, "execute")
        }
        "apply_patch" => ("Apply patch".into(), "edit"),
        _ => (name.to_string(), "other"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{self, Page};
    use async_trait::async_trait;
    use paseo_core::config::Config;
    use paseo_core::db::Db;
    use paseo_core::services::WorkspaceService;
    use paseo_core::{ApiError, ApiResult};
    use paseo_protocol::types::{AgentStatus, Workspace, WorkspaceKind};

    struct OneWorkspace(PathBuf);

    #[async_trait]
    impl WorkspaceService for OneWorkspace {
        async fn get(&self, id: &str) -> ApiResult<Workspace> {
            Ok(Workspace {
                id: id.into(),
                project_id: "prj_1".into(),
                kind: WorkspaceKind::Main,
                path: self.0.to_string_lossy().into_owned(),
                title: "repo".into(),
                jj: None,
                bookmark: None,
                populate: None,
                caches: Vec::new(),
                archived: false,
                local_checkout: None,
                created_by_daemon: false,
                created_at: 0,
                auto_archive_on_merge: false,
                favorite: false,
                last_opened_at: None,
                archived_at: None,
                background: false,
                hidden: false,
                origin: None,
            })
        }
        async fn ensure_for_dir(&self, _dir: &str) -> ApiResult<Workspace> {
            Err(ApiError::unsupported("not in tests"))
        }
    }

    const APPENDED: &str = include_str!("../tests/fixtures/claude_continued.jsonl");

    #[test]
    fn parses_a_claude_turn() {
        let items = parse(&sessions::Claude, APPENDED.as_bytes());
        let kinds: Vec<_> = items.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            [
                TimelineKind::UserMessage,
                TimelineKind::Thought,
                TimelineKind::ToolCall,
                TimelineKind::AssistantMessage,
            ]
        );
        assert_eq!(items[0].1["text"], "also handle the empty case");
        assert_eq!(items[2].1["title"], "cargo test -p demo");
        assert_eq!(items[2].1["kind"], "execute");
        assert_eq!(items[2].1["status"], "failed");
        assert_eq!(items[2].1["detail"]["type"], "shell");
        assert!(items.iter().all(|(_, d)| d["external"] == true));
    }

    #[test]
    fn a_task_notification_is_a_compact_tool_call() {
        let note = "<task-notification>\n<task-id>bx1</task-id>\n<tool-use-id>toolu_9</tool-use-id>\n<status>completed</status>\n<summary>Background command \"npm test\" completed (exit code 0)</summary>\n<output-file>/tmp/bx1.output</output-file>\n</task-notification>\n<system-reminder>ctx</system-reminder>";
        let failed = "<system-reminder>r</system-reminder><task-notification><task-id>bx2</task-id><status>failed</status></task-notification>";
        let lines = [note, failed]
            .iter()
            .enumerate()
            .map(|(i, t)| {
                json!({"type": "user", "uuid": format!("u{i}"), "message": {"role": "user", "content": [{"type": "text", "text": t}]}})
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let items = parse(&sessions::Claude, lines.as_bytes());
        assert_eq!(items.len(), 2);
        let (kind, d) = &items[0];
        assert_eq!(*kind, TimelineKind::ToolCall);
        assert_eq!(d["tool_name"], "task_notification");
        assert_eq!(d["tool_call_id"], "task_notification_u0");
        assert_eq!(d["status"], "completed");
        assert_eq!(d["external"], true);
        assert_eq!(d["detail"]["type"], "plain_text");
        assert_eq!(
            d["detail"]["label"],
            "Background command \"npm test\" completed (exit code 0)"
        );
        assert_eq!(d["detail"]["text"], "Output: /tmp/bx1.output");
        assert!(!d.to_string().contains("<task-notification>"));
        assert!(!d.to_string().contains("system-reminder"));
        let (kind, d) = &items[1];
        assert_eq!(*kind, TimelineKind::ToolCall);
        assert_eq!(d["status"], "failed");
        assert_eq!(d["detail"]["label"], "Background task failed");
        assert!(d["detail"].get("text").is_none());
    }

    /// Upstream `claude/agent.model-switch-history.test.ts`: a model switch
    /// through the SDK journals a `/model` command row with `noCommandRan`
    /// (as Claude Code 2.1.337 writes it). It is not a prompt anyone sent.
    #[test]
    fn a_model_switch_is_not_a_prompt() {
        let switched = include_str!("../tests/fixtures/claude_model_switch.jsonl");
        let prompts: Vec<_> = parse(&sessions::Claude, switched.as_bytes())
            .into_iter()
            .filter(|(k, _)| *k == TimelineKind::UserMessage)
            .map(|(_, d)| d["text"].clone())
            .collect();
        assert_eq!(prompts, ["first", "second", "third"]);
        // A synthetic record's tool result still settles its tool call.
        let failed = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"false"}}]}}"#,
            r#"{"type":"user","isMeta":true,"toolUseResult":"error","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true}]}}"#,
        ]
        .join("\n");
        let items = parse(&sessions::Claude, failed.as_bytes());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].1["status"], "failed");
    }

    #[test]
    fn parses_a_codex_turn() {
        let lines = [
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"<environment_context>x</environment_context>"}}"#,
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"run the tests"}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"npm test\"]}","call_id":"call_1"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"dup"}]}}"#,
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"All green."}}"#,
        ]
        .join("\n");
        let items = parse(&sessions::Codex, lines.as_bytes());
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].1["text"], "run the tests");
        assert_eq!(items[1].1["title"], "bash -lc npm test");
        assert_eq!(items[2].1["text"], "All green.");
    }

    async fn timeline(ctx: &Ctx, id: &str) -> Vec<paseo_protocol::types::TimelineItem> {
        store::items(ctx, id, Page::After(None, None))
            .await
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn imports_turns_appended_to_an_adopted_session() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let repo = home.path().join("repo");
        let claude_dir = home.path().join("claude");
        std::fs::create_dir_all(&repo)?;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "[agents]\nprobe = false\n\n[agents.providers.claude]\ncommand = \"true\"\nenv = {{ CLAUDE_CONFIG_DIR = {:?} }}\n",
                claude_dir.to_string_lossy()
            ),
        )?;
        let ctx = Ctx::with_db(Config::load(home.path())?, Db::open_in_memory()?)?;
        let ws: Arc<dyn WorkspaceService> = Arc::new(OneWorkspace(repo.clone()));
        ctx.services.put(ws);
        let agents = Arc::new(Agents::new(ctx.clone())?);

        // The transcript as adopted: history already in the timeline.
        let path = paseo_claude::sessions::claude_transcript(&claude_dir, &repo, "sess-1");
        std::fs::create_dir_all(path.parent().unwrap_or(&repo))?;
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"sessionId\":\"sess-1\",\"message\":{\"role\":\"user\",\"content\":\"first prompt\"}}\n",
        )?;
        let agent = Agent {
            id: "agt_1".into(),
            workspace_id: "wks_1".into(),
            provider: "claude".into(),
            title: "first prompt".into(),
            status: AgentStatus::Idle,
            model: None,
            mode: None,
            parent: None,
            labels: Default::default(),
            open_tabs: vec![],
            capabilities: vec![],
            session_id: Some("sess-1".into()),
            cwd: None,
            archived: false,
            archived_at: None,
            created_at: 0,
            updated_at: 0,
            last_turn_at: None,
            last_user_message_at: None,
            last_usage: None,
            session_metrics: Vec::new(),
            background_tasks: 0,
            background: false,
            hidden: false,
        };
        ctx.db.with(|c| store::save_agent(c, &agent, false))?;

        spawn(ctx.clone(), agents.clone());
        // First sight: offset at the end, nothing imported.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen: Option<i64> = ctx.db.with(|c| {
                Ok(c.query_row(
                    "SELECT offset FROM external_sessions WHERE agent_id='agt_1'",
                    [],
                    |r| r.get(0),
                )
                .optional()?)
            })?;
            if seen.is_some() {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "transcript never tracked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(timeline(&ctx, "agt_1").await.is_empty());

        // `claude --resume sess-1` appends a turn.
        let mut f = std::fs::OpenOptions::new().append(true).open(&path)?;
        std::io::Write::write_all(&mut f, APPENDED.as_bytes())?;
        drop(f);

        let deadline = Instant::now() + Duration::from_secs(10);
        let items = loop {
            let items = timeline(&ctx, "agt_1").await;
            if items.iter().any(|i| i.kind == TimelineKind::TurnEnd) {
                break items;
            }
            anyhow::ensure!(Instant::now() < deadline, "turn never imported");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            [
                TimelineKind::UserMessage,
                TimelineKind::Thought,
                TimelineKind::ToolCall,
                TimelineKind::AssistantMessage,
                TimelineKind::TurnEnd,
            ]
        );
        assert_eq!(items[0].data["text"], "also handle the empty case");
        assert!(items.iter().all(|i| i.done && i.rev.is_some()));

        // A partial line waits; finishing it imports only the new turn.
        let mut f = std::fs::OpenOptions::new().append(true).open(&path)?;
        std::io::Write::write_all(
            &mut f,
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"one more",
        )?;
        tokio::time::sleep(DEBOUNCE * 3).await;
        assert_eq!(timeline(&ctx, "agt_1").await.len(), 5);
        std::io::Write::write_all(&mut f, b"\"}}\n")?;
        drop(f);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let items = timeline(&ctx, "agt_1").await;
            if items.len() == 7 {
                assert_eq!(items[5].data["text"], "one more");
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "second turn never imported");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ctx.cancel.cancel();
        Ok(())
    }
}
