//! agy writes planner calls and their results to separate JSONL steps. Pair
//! them in order: only the result of invoke_subagent establishes a child.
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use paseo_plugin::transcripts::parse_iso;
use paseo_plugin::{
    EnvLookup, SubagentStatus as Status, ToolCall, ToolCallContext, TranscriptItem,
    TranscriptSession, TranscriptSubagent, Transcripts,
};
use serde_json::{Value, json};

const MAX_ITEMS: usize = 200;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 8;

type Items = Vec<(TranscriptItem, i64)>;
type Trees = HashMap<PathBuf, Arc<Mutex<Tree>>>;

#[derive(Default)]
pub(super) struct Cache {
    trees: Mutex<Trees>,
    // The ACP notification path never waits for file IO.
    updates: Mutex<HashMap<String, VecDeque<Update>>>,
}

struct Update {
    id: String,
    name: String,
    input: Value,
}

impl Cache {
    pub fn completed(&self, session: &str, call: &ToolCall<'_>) {
        let Some(name @ ("invoke_subagent" | "manage_subagents" | "send_message")) = call.name
        else {
            return;
        };
        let mut sessions = paseo_core::lock(&self.updates);
        if sessions.len() >= 64 && !sessions.contains_key(session) {
            sessions.clear();
        }
        let queue = sessions.entry(session.to_owned()).or_default();
        if queue.len() >= MAX_ITEMS {
            queue.pop_front();
        }
        queue.push_back(Update {
            id: call.id.into(),
            name: name.into(),
            input: call.input.clone(),
        });
    }
}

pub(super) struct Reader {
    pub args: Vec<String>,
    pub live: bool,
    pub cache: Arc<Cache>,
}

fn flag<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    args.iter()
        .enumerate()
        .rev()
        .find_map(|(i, arg)| {
            let (name, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(n, v)| (n, Some(v)));
            if !names.contains(&name) {
                return None;
            }
            value.or_else(|| args.get(i + 1).map(String::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn safe(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
        && !id.contains(['/', '\\', '\0'])
        && !Path::new(id).is_absolute()
}

fn path(dir: &Path, id: &str) -> PathBuf {
    dir.join("brain")
        .join(id)
        .join(".system_generated/logs/transcript.jsonl")
}

impl Transcripts for Reader {
    fn state_dir(&self, env: EnvLookup<'_>) -> Option<PathBuf> {
        if self.args.iter().any(|arg| {
            let (name, value) = arg.split_once('=').unwrap_or((arg, "true"));
            matches!(name, "--remote-agent" | "--remote_agent")
                && !matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "0")
        }) {
            return None;
        }
        let app = flag(&self.args, &["--app-data-dir", "--app_data_dir"]);
        let gemini = flag(&self.args, &["--gemini-dir", "--gemini_dir"]);
        if let Some(absolute) = app.filter(|s| Path::new(s).is_absolute()) {
            return Some(absolute.into());
        }
        if app.is_none()
            && gemini.is_none()
            && let Some(home) = env("ANTIGRAVITY_HOME").filter(|s| !s.trim().is_empty())
        {
            return Some(home.trim().into());
        }
        let home = ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|k| env(k).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .or_else(dirs::home_dir)?;
        Some(
            home.join(gemini.unwrap_or(".gemini"))
                .join(app.unwrap_or("antigravity-cli")),
        )
    }

    // Parent history and ownership are handled by ACP session/load and session/list.
    fn list(&self, _: &Path, _: &Path, _: usize) -> Vec<TranscriptSession> {
        vec![]
    }
    fn ran_in(&self, _: &Path, _: &Path, _: &str) -> bool {
        false
    }
    fn path(&self, _: &Path, _: &Path, _: &str) -> Option<PathBuf> {
        None
    }
    fn items(&self, _: &[u8]) -> Vec<TranscriptItem> {
        vec![]
    }

    fn session_loaded(&self, dir: &Path, _: &Path, session: &str) {
        self.read(dir, session, |_| ());
    }

    fn subagents(&self, dir: &Path, _: &Path, session: &str) -> Vec<TranscriptSubagent> {
        self.read(dir, session, |tree| {
            let mut rows: Vec<_> = tree.nodes.iter().skip(1).map(|n| n.row.clone()).collect();
            rows.sort_by_key(|r| r.created_at);
            rows
        })
        .unwrap_or_default()
    }

    fn subagent_items(&self, dir: &Path, _: &Path, session: &str, id: &str) -> Option<Items> {
        self.read(dir, session, |tree| {
            tree.nodes
                .iter()
                .skip(1)
                .find(|n| n.row.id == id)
                .map(|n| n.items.clone())
        })?
    }
}

impl Reader {
    fn read<T>(&self, dir: &Path, session: &str, get: impl FnOnce(&Tree) -> T) -> Option<T> {
        if !safe(session) {
            return None;
        }
        let root = path(dir, session);
        let state = {
            let mut cache = paseo_core::lock(&self.cache.trees);
            // Bound retained history when browsing many imported sessions.
            if cache.len() >= 8 && !cache.contains_key(&root) {
                cache.clear();
            }
            cache.entry(root.clone()).or_default().clone()
        };
        let mut tree = paseo_core::lock(&state);
        if tree.nodes.is_empty()
            || tree
                .nodes
                .iter()
                .any(|n| n.path.metadata().is_ok_and(|m| m.len() < n.offset))
        {
            tree.invocations.clear();
            tree.nodes = vec![Node::new(session, root, 0, 0)];
        }
        let updates = paseo_core::lock(&self.cache.updates)
            .remove(session)
            .unwrap_or_default();
        for update in updates {
            match update.name.as_str() {
                "invoke_subagent" => tree.invocations.push_back(update),
                "manage_subagents" if self.live => tree.manage(dir, 0, &update.input, "", 0),
                "send_message" if self.live => {
                    if let Some(i) = field(&update.input, "Recipient").and_then(|id| tree.find(id))
                    {
                        tree.nodes[i].wake(0);
                    }
                }
                _ => {}
            }
        }
        let mut index = 0;
        while index < tree.nodes.len() {
            tree.drain(dir, index);
            index += 1;
        }
        tree.link();
        if !self.live {
            for node in tree.nodes.iter_mut().skip(1) {
                node.flush("canceled");
                node.settle();
            }
        }
        Some(get(&tree))
    }
}

#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    invocations: VecDeque<Update>,
}

struct Node {
    row: TranscriptSubagent,
    path: PathBuf,
    parent: usize,
    depth: usize,
    offset: u64,
    next: u64,
    pending: VecDeque<Call>,
    items: Items,
    bytes: usize,
    wake: i64,
    closed: bool,
    terminal: Option<Status>,
    received: bool,
    type_name: Option<String>,
    role: Option<String>,
}

struct Call {
    name: String,
    args: Value,
    id: String,
    item: Option<usize>,
}

impl Node {
    fn new(id: &str, path: PathBuf, parent: usize, at: i64) -> Self {
        Self {
            row: TranscriptSubagent {
                id: id.into(),
                parent_subagent_id: None,
                title: None,
                description: None,
                status: Status::Running,
                tool_call_id: None,
                subtitle: None,
                created_at: at,
                updated_at: at,
            },
            path,
            parent,
            depth: 0,
            offset: 0,
            next: 0,
            pending: VecDeque::new(),
            items: vec![],
            bytes: 0,
            wake: 0,
            closed: false,
            terminal: None,
            received: false,
            type_name: None,
            role: None,
        }
    }

    fn score(&self, args: &Value) -> usize {
        let mut score = 0;
        for (key, value, weight) in [
            ("Role", &self.role, 4),
            ("TypeName", &self.type_name, 2),
            ("Prompt", &self.row.description, 8),
        ] {
            if let (Some(a), Some(b)) = (field(args, key), value.as_deref()) {
                if a == b {
                    score += weight;
                } else if key == "Prompt"
                    && a.chars()
                        .take(64)
                        .zip(b.chars().take(64))
                        .all(|(x, y)| x == y)
                {
                    score += 4;
                } else {
                    return 0;
                }
            }
        }
        score
    }

    fn settle(&mut self) {
        if self.row.status == Status::Running && self.pending.is_empty() {
            self.row.status = self.terminal.unwrap_or(Status::Completed);
        }
    }

    fn wake(&mut self, at: i64) {
        if self.closed {
            return;
        }
        self.wake = at;
        self.row.updated_at = self.row.updated_at.max(at);
        if self.row.status != Status::Running {
            self.row.status = Status::Running;
            self.terminal = None;
            self.received = false;
        }
    }

    fn push(&mut self, kind: &str, data: Value, at: i64) -> Option<usize> {
        if self.depth == 0 || self.items.len() >= MAX_ITEMS {
            return None;
        }
        let size = data.to_string().len();
        if size + self.bytes > MAX_BYTES {
            return None;
        }
        self.bytes += size;
        self.items.push((
            TranscriptItem {
                kind: kind.into(),
                data,
            },
            at,
        ));
        Some(self.items.len() - 1)
    }

    fn flush(&mut self, status: &str) {
        while let Some(call) = self.pending.pop_front() {
            if let Some(i) = call.item {
                self.items[i].0.data["status"] = json!(status);
            }
        }
    }

    fn planner(&mut self, step: &Value, index: u64, at: i64) {
        self.flush("completed");
        if let Some(text) = field(step, "thinking") {
            self.push("thought", json!({"text":text}), at);
        }
        for (i, raw) in step["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut call = Call {
                id: format!("{}:call:{index}:{i}", self.row.id),
                name: field(raw, "name").unwrap_or("tool").into(),
                args: decode(&raw["args"]),
                item: None,
            };
            if self.depth > 0 && !(call.name == "update_steps" && call.args["steps"].is_array()) {
                call.item = self.push("tool_call", call.data("in_progress", ""), at);
            }
            self.pending.push_back(call);
        }
        if let Some(text) = field(step, "content") {
            self.push("assistant_message", json!({"text":text}), at);
        }
        self.terminal = self.pending.is_empty().then(|| status(step));
        if self
            .terminal
            .is_some_and(|s| s != Status::Completed || self.received)
        {
            self.settle();
        }
    }

    fn result(&mut self, call: &Call, step: &Value, output: &str, at: i64) {
        let status = match status(step) {
            Status::Failed => "failed",
            Status::Canceled => "canceled",
            _ => "completed",
        };
        if call.name == "update_steps"
            && status == "completed"
            && let Some(steps) = call.args["steps"].as_array()
        {
            let entries:Vec<_>=steps.iter().filter_map(|s|Some(json!({"content":field(s,"title")?,"status":s["status"],"priority":"medium"}))).collect();
            self.push("plan", json!({"entries":entries}), at);
        } else if let Some(i) = call.item {
            let mut data = call.data(status, output);
            self.bytes -= self.items[i].0.data.to_string().len();
            if self.bytes + data.to_string().len() > MAX_BYTES {
                data = call.data(status, "Output omitted");
            }
            self.bytes += data.to_string().len();
            self.items[i].0.data = data;
        }
    }
}

impl Call {
    fn data(&self, status: &str, output: &str) -> Value {
        let call = ToolCall {
            tool_name: None,
            id: &self.id,
            name: Some(&self.name),
            kind: if self.name == "read_file" {
                "read"
            } else {
                "other"
            },
            title: &self.name,
            status,
            input: &self.args,
            output: &json!({"output":output}),
            locations: &[],
        };
        let mut data = json!({"tool_call_id":self.id,"title":self.name,"tool_name":self.name,"kind":call.kind,"status":status,"input":self.args});
        if !output.is_empty() {
            data["output"] = json!(output);
        }
        if let Some(detail) = super::tool_calls::map(&call, &ToolCallContext { mcp_servers: &[] })
            .and_then(|p| p.detail)
        {
            data["detail"] = detail;
        }
        data
    }
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn status(step: &Value) -> Status {
    match field(step, "status") {
        Some("ERROR") => Status::Failed,
        Some("CANCELED") => Status::Canceled,
        _ => Status::Completed,
    }
}

fn decode(raw: &Value) -> Value {
    let mut args = json!({});
    for (key, value) in raw.as_object().into_iter().flatten() {
        args[key] = if let Some(s) = value.as_str() {
            serde_json::from_str(s).unwrap_or_else(|_| {
                // agy can truncate in the middle of an escape sequence.
                if let Some(text) = s.strip_prefix('"') {
                    for n in 0..=5 {
                        if let Some(prefix) = text.get(..text.len().saturating_sub(n))
                            && let Ok(v) = serde_json::from_str::<String>(&format!("\"{prefix}\""))
                        {
                            return json!(v);
                        }
                    }
                    return json!(text);
                }
                value.clone()
            })
        } else {
            value.clone()
        };
    }
    args
}

impl Tree {
    // Root calls have ACP ids. Nested calls use the deterministic planner id.
    // Keep unmatched invocations for the next poll when the log trails ACP.
    fn link(&mut self) {
        self.invocations.retain(|update| {
            if self
                .nodes
                .iter()
                .any(|n| n.row.tool_call_id.as_deref() == Some(&update.id))
            {
                return false;
            }
            let mut best = None;
            let mut score = 0;
            for node in self
                .nodes
                .iter_mut()
                .skip(1)
                .filter(|n| n.parent == 0 && n.row.tool_call_id.is_none())
            {
                let candidate = node.score(&update.input);
                if candidate > score {
                    score = candidate;
                    best = Some(node);
                }
            }
            let Some(node) = best else {
                return true;
            };
            node.row.tool_call_id = Some(update.id.clone());
            if node.role.is_none()
                && let Some(role) = field(&update.input, "Role")
            {
                node.row.title = Some(role.into());
            }
            if node.row.description.is_none() {
                node.row.description = field(&update.input, "Prompt").map(str::to_owned);
            }
            false
        });
        while self.invocations.len() > MAX_ITEMS {
            self.invocations.pop_front();
        }
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.row.id == id)
    }

    fn drain(&mut self, dir: &Path, i: usize) {
        if self.nodes[i].closed {
            return;
        }
        if !self.nodes[i].path.is_file() {
            return;
        }
        let Ok(mut file) = File::open(&self.nodes[i].path) else {
            return;
        };
        let offset = self.nodes[i].offset;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return;
        }
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let Ok(n) = reader
                .by_ref()
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut line)
            else {
                break;
            };
            if n == 0 {
                break;
            }
            if !line.ends_with(b"\n") {
                // Keep the offset at the start of an incomplete record.
                if n as u64 > MAX_LINE
                    && let Ok(rest) = reader.skip_until(b'\n')
                {
                    self.nodes[i].offset += (n + rest) as u64;
                    continue;
                }
                break;
            }
            self.nodes[i].offset += n as u64;
            if let Ok(step) = serde_json::from_slice::<Value>(&line) {
                self.step(dir, i, &step);
            }
            if self.nodes[i].closed {
                break;
            }
        }
    }

    fn step(&mut self, dir: &Path, i: usize, step: &Value) {
        let node = &mut self.nodes[i];
        let index = step["step_index"].as_u64().unwrap_or(node.next);
        node.next = node.next.max(index.saturating_add(1));
        let at = field(step, "created_at")
            .and_then(parse_iso)
            .unwrap_or(node.row.updated_at);
        node.row.updated_at = node.row.updated_at.max(at);
        let content = field(step, "content").unwrap_or_default();
        match field(step, "type") {
            Some("PLANNER_RESPONSE") => node.planner(step, index, at),
            Some("USER_INPUT") => {
                let text = content
                    .split_once("<USER_REQUEST>")
                    .and_then(|(_, v)| v.split_once("</USER_REQUEST>"))
                    .map_or(content, |(s, _)| s.trim());
                if !text.is_empty() {
                    node.push("user_message", json!({"text":text}), at);
                }
            }
            Some("SYSTEM_MESSAGE") => self.message(dir, i, content, at),
            Some("ERROR_MESSAGE") => {
                let message = field(step, "error")
                    .or_else(|| field(step, "content"))
                    .unwrap_or("Subagent error");
                node.push("error", json!({"message":message}), at);
            }
            Some("GENERIC") => {
                let Some(call) = node.pending.pop_front() else {
                    return;
                };
                let mut output = content;
                let mut completed = at;
                while output.starts_with("Created At: ") || output.starts_with("Completed At: ") {
                    let Some((header, rest)) = output.split_once('\n') else {
                        break;
                    };
                    if let Some((_, date)) = header.split_once(": ")
                        && let Some(t) = parse_iso(date.trim())
                    {
                        completed = t;
                    }
                    output = rest;
                }
                node.result(&call, step, output, at);
                if status(step) != Status::Completed {
                    return;
                }
                match call.name.as_str() {
                    "invoke_subagent" => self.discover(dir, i, call, output, at),
                    "manage_subagents" => self.manage(dir, i, &call.args, output, completed),
                    "send_message" => {
                        if let Some(target) =
                            field(&call.args, "Recipient").and_then(|id| self.find(id))
                        {
                            self.nodes[target].wake(completed);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn discover(&mut self, dir: &Path, i: usize, call: Call, output: &str, at: i64) {
        let Some((_, rest)) = output.split_once("Created the following subagent:") else {
            return;
        };
        let Some(start) = rest.find('{') else { return };
        let Some(Ok(created)) = serde_json::Deserializer::from_str(&rest[start..])
            .into_iter::<Value>()
            .next()
        else {
            return;
        };
        let Some(id) = field(&created, "conversationId").filter(|id| safe(id)) else {
            return;
        };
        if self.nodes[i].depth >= MAX_DEPTH || self.find(id).is_some() {
            return;
        }
        let log = field(&created, "logAbsoluteUri")
            .and_then(|s| reqwest::Url::parse(s).ok())
            .and_then(|url| url.to_file_path().ok())
            .filter(|p| p.ends_with("transcript.jsonl"))
            .unwrap_or_else(|| path(dir, id));
        let mut child = Node::new(id, log, i, at);
        child.depth = self.nodes[i].depth + 1;
        child.role = field(&call.args, "Role").map(str::to_owned);
        child.type_name = field(&call.args, "TypeName").map(str::to_owned);
        child.row.title = child.role.clone().or_else(|| child.type_name.clone());
        child.row.description = field(&call.args, "Prompt").map(str::to_owned);
        if i != 0 {
            child.row.parent_subagent_id = Some(self.nodes[i].row.id.clone());
            child.row.tool_call_id = Some(call.id);
            if let Some(item) = call.item {
                self.nodes[i].items[item].0.data["detail"] = json!({"type":"sub_agent","subagent_id":id,"description":child.row.description,"title":child.row.title});
            }
        }
        self.nodes.push(child);
    }

    fn message(&mut self, dir: &Path, i: usize, content: &str, at: i64) {
        let Some((header, body)) = content.split_once("content=") else {
            return;
        };
        let attr = |key: &str| {
            header
                .split_whitespace()
                .find_map(|s| s.strip_prefix(key))
                .map(|s| s.trim_end_matches(']'))
        };
        let Some(sender) = attr("sender=") else {
            return;
        };
        let body = body
            .split("</SYSTEM_MESSAGE>")
            .next()
            .unwrap_or_default()
            .trim();
        let timestamp = attr("timestamp=").and_then(parse_iso).unwrap_or(at);
        if sender == "system" {
            if let Some(id) = body
                .trim_end_matches('.')
                .strip_prefix("Subagent ")
                .and_then(|s| s.strip_suffix(" has gone idle"))
            {
                self.idle(dir, i, id, timestamp);
            }
            return;
        }
        let Some(from) = self.find(sender) else {
            return;
        };
        if from != 0 && self.nodes[from].parent == i {
            self.nodes[from].received = true;
            if self.nodes[from].terminal.is_some() {
                self.nodes[from].settle();
            }
            self.nodes[i].wake(timestamp);
            return;
        }
        let mut ancestor = i;
        while ancestor != 0 {
            ancestor = self.nodes[ancestor].parent;
            if ancestor == from {
                self.nodes[i].wake(timestamp);
                if !body.is_empty() {
                    self.nodes[i].push("user_message", json!({"text":body}), at);
                }
                return;
            }
        }
    }

    fn idle(&mut self, dir: &Path, owner: usize, id: &str, at: i64) {
        let Some(target) = self.find(id) else { return };
        if target == 0 || self.nodes[target].parent != owner {
            return;
        }
        self.drain(dir, target);
        let child = &mut self.nodes[target];
        if at >= child.wake {
            child.settle();
            child.row.updated_at = child.row.updated_at.max(at);
        }
    }

    fn manage(&mut self, dir: &Path, i: usize, args: &Value, output: &str, at: i64) {
        match field(args, "Action") {
            Some("kill_all") => self.close_children(dir, i, at),
            Some("kill") => {
                for id in args["ConversationIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if let Some(target) = self.find(id)
                        && target != 0
                        && self.nodes[target].parent == i
                    {
                        self.close(dir, target, at);
                    }
                }
            }
            Some("list") => {
                let mut lines = output.lines();
                if lines.next().is_some_and(|s| {
                    s.starts_with("You have ") && s.ends_with(" active subagent(s):")
                }) && let Some(entries) = lines
                    .next()
                    .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                {
                    for entry in entries {
                        if entry["state"] == "idle"
                            && let Some(id) = field(&entry, "conversationId")
                        {
                            self.idle(dir, i, id, at);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn close_children(&mut self, dir: &Path, i: usize, at: i64) {
        for child in 1..self.nodes.len() {
            if self.nodes[child].parent == i {
                self.close(dir, child, at);
            }
        }
    }

    fn close(&mut self, dir: &Path, i: usize, at: i64) {
        if self.nodes[i].closed {
            return;
        }
        self.drain(dir, i);
        self.close_children(dir, i, at);
        let child = &mut self.nodes[i];
        child.closed = true;
        child.flush("canceled");
        if child.row.status == Status::Running {
            child.row.status = Status::Canceled;
        }
        child.row.updated_at = child.row.updated_at.max(at);
    }
}
