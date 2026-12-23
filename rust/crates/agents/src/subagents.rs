//! Provider subagents (API.md `agent.subagents`): Claude Code Task/Agent
//! subagents and Codex child threads, read on demand from the transcripts
//! the provider CLI writes. Only archive timestamps are stored. Imported sessions and
//! sessions from before a restart list their subagents too.
//!
//! Claude Code writes each subagent to `<project>/<session>/subagents/
//! agent-<aid>.jsonl` with an `agent-<aid>.meta.json` naming the `Task`/
//! `Agent` tool call that launched it. Codex writes each child thread to its
//! own rollout and logs `SubAgentActivity` items in the parent's.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use paseo_plugin::{
    SubagentStatus as TranscriptStatus, TranscriptItem, TranscriptSubagent, Transcripts,
};
use paseo_protocol::types::{TimelineItem, TimelineKind, Timestamp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude_native::children::Child;
use crate::claude_native::history::{self, Digest};
use crate::external_sessions::{claude_record, codex_record, message, transcript_item};
use crate::sessions::{self, ClaudeRecords};

/// Items an `agent.subagent.timeline` page holds without `limit`.
pub const DEFAULT_LIMIT: usize = 200;
/// The largest `limit` honoured.
pub const MAX_LIMIT: usize = 1000;
/// Codex child threads deeper than this are not listed.
const MAX_CODEX_DEPTH: usize = 4;
/// Transcript summaries kept; the cache is dropped when it grows past this.
const CACHE_FILES: usize = 512;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

/// One subagent of an agent's provider session.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Subagent {
    /// Claude: the launching tool call's id. Codex: the child thread id.
    pub id: String,
    /// The subagent that launched this one, when it is nested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
    /// Claude: the subagent type. Codex: the agent path's last segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Claude: the task description. Codex sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: SubagentStatus,
    /// The parent's tool call that launched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// `title · model · effort · tokens`, the parts the transcript has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<Timestamp>,
}

/// `agent.subagents` result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubagentList {
    pub subagents: Vec<Subagent>,
    /// The agent is running or a subagent is: the list may still change.
    pub active: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct SubagentArchiveParams {
    pub id: String,
    pub subagent_ids: Option<HashSet<String>>,
    /// Omit for all depths, null for roots, or an id for direct children.
    #[serde(default, deserialize_with = "parent_filter")]
    pub parent_subagent_id: Option<Option<String>>,
}

fn parent_filter<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ArchivedSubagent {
    subagent_id: String,
    archived_at: Timestamp,
}

#[derive(Default, Serialize, JsonSchema)]
pub(crate) struct SubagentArchiveResult {
    archived: Vec<ArchivedSubagent>,
    skipped_ids: Vec<String>,
}

impl SubagentList {
    pub(crate) fn apply_archives(
        &mut self,
        c: &mut rusqlite::Connection,
        id: &str,
        request: Option<&SubagentArchiveParams>,
    ) -> anyhow::Result<SubagentArchiveResult> {
        let tx = c.transaction()?;
        let json: String = tx.query_row(
            "SELECT subagent_archives FROM agents WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        let mut stamps: HashMap<String, Timestamp> = serde_json::from_str(&json)?;
        let mut changed = false;
        let mut result = SubagentArchiveResult::default();
        let now = paseo_core::ids::now_ms();
        for child in &mut self.subagents {
            let running = child.status == SubagentStatus::Running;
            // A late terminal update keeps the stamp. A resumed child loses
            // it permanently, including when it finishes a second time.
            if running {
                changed |= stamps.remove(&child.id).is_some();
            }
            child.archived_at = stamps.get(&child.id).copied();
            let Some(filter) = request else { continue };
            if filter
                .subagent_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(&child.id))
                || filter
                    .parent_subagent_id
                    .as_ref()
                    .is_some_and(|parent| parent != &child.parent_subagent_id)
            {
                continue;
            }
            if running {
                result.skipped_ids.push(child.id.clone());
                continue;
            }
            let stamp = *child.archived_at.get_or_insert_with(|| {
                changed = true;
                stamps.insert(child.id.clone(), now);
                now
            });
            result.archived.push(ArchivedSubagent {
                subagent_id: child.id.clone(),
                archived_at: stamp,
            });
        }
        if changed {
            tx.execute(
                "UPDATE agents SET subagent_archives=?2 WHERE id=?1",
                rusqlite::params![id, serde_json::to_string(&stamps)?],
            )?;
        }
        tx.commit()?;
        Ok(result)
    }
}

/// `agent.subagent.timeline` result: items in index order.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubagentTimeline {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<Subagent>,
    /// `id` is `<subagent>:<index>`, `agent_id` the parent agent, `index`
    /// dense from 0 within the subagent; all are `done`.
    pub items: Vec<TimelineItem>,
    pub has_older: bool,
    pub has_newer: bool,
}

/// A page of a subagent's timeline: items after `after`, before `before`,
/// or the newest, `limit` at most.
#[derive(Debug, Clone, Copy, Default)]
pub struct Page {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub limit: Option<usize>,
}

/// The provider session a lookup reads.
pub struct Session {
    pub transcripts: Arc<dyn Transcripts>,
    pub state_dir: PathBuf,
    pub cwd: PathBuf,
    pub session_id: String,
}

impl From<TranscriptStatus> for SubagentStatus {
    fn from(s: TranscriptStatus) -> Self {
        match s {
            TranscriptStatus::Running => Self::Running,
            TranscriptStatus::Completed => Self::Completed,
            TranscriptStatus::Failed => Self::Failed,
            TranscriptStatus::Canceled => Self::Canceled,
        }
    }
}

impl From<TranscriptSubagent> for Subagent {
    fn from(s: TranscriptSubagent) -> Self {
        Self {
            id: s.id,
            parent_subagent_id: s.parent_subagent_id,
            title: s.title,
            description: s.description,
            status: s.status.into(),
            tool_call_id: s.tool_call_id,
            subtitle: s.subtitle,
            created_at: s.created_at,
            updated_at: s.updated_at,
            archived_at: None,
        }
    }
}

// A provider process cannot survive a host reboot. Use the child file's
// last write, since provider timestamps can be missing or copied from a
// parent. A live SDK roster bypasses transcript replay altogether.
static HOST_BOOT: LazyLock<Option<SystemTime>> = LazyLock::new(|| {
    let seconds = boot_seconds()?;
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(seconds))
});

#[cfg(target_os = "linux")]
fn boot_seconds() -> Option<u64> {
    std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime ")?.trim().parse().ok())
}

#[cfg(target_os = "macos")]
fn boot_seconds() -> Option<u64> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_mac_boot(std::str::from_utf8(&output.stdout).ok()?)
}

#[cfg(any(target_os = "macos", test))]
fn parse_mac_boot(value: &str) -> Option<u64> {
    value
        .trim()
        .strip_prefix("{ sec = ")?
        .split_once(',')?
        .0
        .trim()
        .parse()
        .ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_seconds() -> Option<u64> {
    None
}

fn replay_status(status: TranscriptStatus, path: &Path) -> TranscriptStatus {
    if status == TranscriptStatus::Running
        && let Some(boot) = *HOST_BOOT
        && let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified())
        && modified < boot
    {
        return TranscriptStatus::Canceled;
    }
    status
}

/// The session's subagents, oldest first.
pub fn list(s: &Session) -> Vec<Subagent> {
    s.transcripts
        .subagents(&s.state_dir, &s.cwd, &s.session_id)
        .into_iter()
        .map(Subagent::from)
        .collect()
}

/// A page of subagent `id`'s timeline, `None` when the session has no such
/// subagent.
pub fn timeline(s: &Session, agent_id: &str, id: &str, page: Page) -> Option<SubagentTimeline> {
    let items = s
        .transcripts
        .subagent_items(&s.state_dir, &s.cwd, &s.session_id, id)?
        .into_iter()
        .filter_map(|(item, at)| {
            let kind: TimelineKind = serde_json::from_value(Value::String(item.kind)).ok()?;
            Some((kind, item.data, at))
        })
        .collect();
    Some(paginate(items, agent_id, id, page))
}

type Items = Vec<(TimelineKind, Value, Timestamp)>;

/// Plugin timeline items: each kind as its snake_case name.
fn transcript_items(items: Items) -> Vec<(TranscriptItem, Timestamp)> {
    items
        .into_iter()
        .map(|(kind, data, at)| (transcript_item(kind, data), at))
        .collect()
}

fn paginate(items: Items, agent_id: &str, id: &str, page: Page) -> SubagentTimeline {
    let n = items.len();
    let limit = page.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let (start, end) = match (page.after, page.before) {
        (Some(a), _) => {
            let s = usize::try_from(a).map_or(n, |a| a.saturating_add(1).min(n));
            (s, s.saturating_add(limit).min(n))
        }
        (None, Some(b)) => {
            let e = usize::try_from(b).map_or(n, |b| b.min(n));
            (e.saturating_sub(limit), e)
        }
        (None, None) => (n.saturating_sub(limit), n),
    };
    let items = items
        .into_iter()
        .enumerate()
        .skip(start)
        .take(end - start)
        .map(|(i, (kind, data, at))| TimelineItem {
            id: format!("{id}:{i}"),
            agent_id: agent_id.to_string(),
            index: i as u64,
            kind,
            data,
            done: true,
            created_at: at,
            rev: None,
        })
        .collect();
    SubagentTimeline {
        descriptor: None,
        items,
        has_older: start > 0,
        has_newer: end < n,
    }
}

/// Items read record by record, each stamped with its record's time (or the
/// last one seen).
#[derive(Default)]
struct Stamped {
    out: Vec<(TimelineKind, Value)>,
    times: Vec<Timestamp>,
    at: Timestamp,
}

impl Stamped {
    fn read(&mut self, v: &Value, each: impl FnOnce(&Value, &mut Vec<(TimelineKind, Value)>)) {
        if let Some(t) = v["timestamp"].as_str().and_then(parse_iso) {
            self.at = t;
        }
        each(v, &mut self.out);
        self.times.resize(self.out.len(), self.at);
    }

    fn finish(self) -> Items {
        let times = self.out.into_iter().zip(self.times);
        times.map(|((k, d), t)| (k, d, t)).collect()
    }
}

fn stamped(
    records: impl Iterator<Item = Value>,
    mut each: impl FnMut(&Value, &mut Vec<(TimelineKind, Value)>),
) -> Items {
    let mut items = Stamped::default();
    for v in records {
        items.read(&v, &mut each);
    }
    items.finish()
}

// ---- summaries -------------------------------------------------------------

/// Per-file summaries, valid while the file's length and mtime hold.
type SummaryCache<T> = Mutex<HashMap<PathBuf, (u64, Option<SystemTime>, Arc<T>)>>;

fn cached<T>(cache: &SummaryCache<T>, path: &Path, build: impl FnOnce(&Path) -> T) -> Arc<T> {
    match try_cached(cache, path, |p| Ok::<_, std::convert::Infallible>(build(p))) {
        Ok(s) => s,
        Err(e) => match e {},
    }
}

/// [`cached`] for a summary that can fail. A failure is not kept, so the next call retries.
fn try_cached<T, E>(
    cache: &SummaryCache<T>,
    path: &Path,
    build: impl FnOnce(&Path) -> Result<T, E>,
) -> Result<Arc<T>, E> {
    let meta = std::fs::metadata(path).ok();
    let key = (
        meta.as_ref().map_or(0, std::fs::Metadata::len),
        meta.and_then(|m| m.modified().ok()),
    );
    if let Ok(c) = cache.lock()
        && let Some((len, mtime, s)) = c.get(path)
        && (*len, *mtime) == key
    {
        return Ok(s.clone());
    }
    let s = Arc::new(build(path)?);
    if let Ok(mut c) = cache.lock() {
        if c.len() >= CACHE_FILES {
            c.clear();
        }
        c.insert(path.to_path_buf(), (key.0, key.1, s.clone()));
    }
    Ok(s)
}

fn subtitle(parts: &[Option<String>]) -> Option<String> {
    let parts: Vec<&str> = parts.iter().flatten().map(String::as_str).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn effort_label(e: &str) -> String {
    if e == "xhigh" {
        return "Extra High".into();
    }
    let mut c = e.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

// ---- Claude Code -----------------------------------------------------------

/// What each agent wrote in one transcript: `None` is the main conversation.
type Digests = Vec<(Option<String>, Arc<Digest>)>;

static CLAUDE_CACHE: LazyLock<SummaryCache<Digests>> = LazyLock::new(Mutex::default);

/// The agent a sidechain record belongs to. Claude Code wrote children into the
/// main transcript before it gave each its own file.
fn sidechain_agent(v: &Value) -> Option<&str> {
    (v["isSidechain"] == true).then(|| v["agentId"].as_str())?
}

fn claude_digests(path: &Path) -> std::io::Result<Digests> {
    let mut order: HashMap<Option<String>, usize> = HashMap::new();
    let mut out: Vec<(Option<String>, Digest)> = vec![];
    for v in ClaudeRecords::open(path)? {
        let v = v?;
        let agent = sidechain_agent(&v).map(String::from);
        if agent.is_none() && v["isSidechain"] == true {
            continue;
        }
        let i = *order.entry(agent.clone()).or_insert_with(|| {
            out.push((agent, Digest::default()));
            out.len() - 1
        });
        out[i].1.read(&v);
    }
    Ok(out.into_iter().map(|(a, d)| (a, Arc::new(d))).collect())
}

/// A session's transcripts, as `indexHistory` (claude/transcript-history.ts) finds them.
pub(crate) struct ClaudeHistory {
    /// The main conversation's file, whether or not it exists.
    pub(crate) transcript: PathBuf,
    pub(crate) replay: history::Replay,
    /// The files that hold each child's records, by agent id.
    files: HashMap<String, Vec<PathBuf>>,
    /// The transcripts of each workflow run's own agents, by run id.
    runs: HashMap<String, Vec<PathBuf>>,
    workflows: Vec<history::Workflow>,
}

/// A directory's entries by name, as Node lists them; none when it does not exist.
fn dir_entries(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let mut entries = match std::fs::read_dir(dir).and_then(Iterator::collect::<Result<Vec<_>, _>>)
    {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => vec![],
        Err(e) => return Err(sessions::with_path(&e, dir)),
    };
    entries.sort_by_key(std::fs::DirEntry::file_name);
    Ok(entries)
}

/// The children and workflows of a session, or `None` when it has no transcript. One that
/// exists and cannot be read is an error, never a shorter history. `now` dates a child whose
/// records have no time.
pub(crate) fn claude_history(
    state_dir: &Path,
    cwd: &Path,
    session_id: &str,
    now: Timestamp,
) -> std::io::Result<Option<ClaudeHistory>> {
    let parent = sessions::find_claude_transcript(state_dir, cwd, session_id);
    match std::fs::metadata(&parent) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(sessions::with_path(&e, &parent)),
    }
    let session = parent.with_extension("");
    let root = session.join("subagents");
    let mut transcripts = vec![parent.clone()];
    let mut runs: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut metas: HashMap<String, history::Meta> = HashMap::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for e in dir_entries(&dir)? {
            let (path, Ok(kind)) = (e.path(), e.file_type()) else {
                continue;
            };
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = e.file_name();
            let Some(name) = name.to_str().filter(|_| kind.is_file()) else {
                continue;
            };
            if name.ends_with(".jsonl") {
                // A workflow's agents, `workflows/<run>/…`, belong to its row.
                let run = path.strip_prefix(&root).ok().and_then(|p| {
                    let parts: Vec<_> = p.iter().collect();
                    (parts.len() >= 3 && parts[0] == "workflows").then(|| parts[1].to_owned())
                });
                match run {
                    Some(run) => runs
                        .entry(run.to_string_lossy().into_owned())
                        .or_default()
                        .push(path),
                    None => transcripts.push(path),
                }
            } else if let Some(agent) = name
                .strip_prefix("agent-")
                .and_then(|n| n.strip_suffix(".meta.json"))
                && let Some(meta) = read_text(&path).and_then(|t| history::parse_meta(&t))
            {
                metas.insert(agent.into(), meta);
            }
        }
    }
    let mut main = Arc::<Digest>::default();
    let mut agents: Vec<(String, Arc<Digest>)> = vec![];
    let mut files: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (i, path) in transcripts.into_iter().enumerate() {
        for (agent, digest) in try_cached(&CLAUDE_CACHE, &path, claude_digests)?.iter() {
            let Some(agent) = agent else {
                if i == 0 {
                    main = digest.clone();
                }
                continue;
            };
            files.entry(agent.clone()).or_default().push(path.clone());
            match agents.iter_mut().find(|(id, _)| id == agent) {
                Some((_, d)) => Arc::make_mut(d).append((**digest).clone()),
                None => agents.push((agent.clone(), digest.clone())),
            }
        }
    }
    let sources: Vec<_> = agents
        .iter()
        .map(|(agent_id, digest)| history::Source {
            agent_id,
            meta: metas.get(agent_id),
            digest,
        })
        .collect();
    let workflows: Vec<_> = dir_entries(&session.join("workflows"))?
        .into_iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| history::parse_workflow(&read_text(&p)?))
        .collect();
    Ok(Some(ClaudeHistory {
        transcript: parent,
        replay: history::replay(&main, &sources, &workflows, now),
        files,
        runs,
        workflows,
    }))
}

/// `history`, for a caller that lists what it can show. An unreadable one is logged.
fn or_logged<T>(history: std::io::Result<Option<T>>) -> Option<T> {
    history.unwrap_or_else(|e| {
        tracing::warn!("reading Claude history: {e}");
        None
    })
}

fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

impl ClaudeHistory {
    /// The files of the child listed as `id`, with the agents whose records it owns.
    fn child_files(&self, id: &str) -> Vec<(&str, &Path)> {
        self.replay
            .tasks
            .iter()
            .filter(|t| t.id == id)
            .flat_map(|t| {
                let files = self.files.get(&t.task_id).into_iter().flatten();
                files.map(|f| (t.task_id.as_str(), f.as_path()))
            })
            .collect()
    }

    fn status(&self, child: &Child) -> TranscriptStatus {
        let status = match child.status {
            "completed" => TranscriptStatus::Completed,
            "failed" => TranscriptStatus::Failed,
            "canceled" => TranscriptStatus::Canceled,
            _ => TranscriptStatus::Running,
        };
        match self.child_files(&child.id).last() {
            Some((_, path)) => replay_status(status, path),
            None => status,
        }
    }
}

pub(crate) fn claude_list(
    state_dir: &Path,
    cwd: &Path,
    session_id: &str,
) -> Vec<TranscriptSubagent> {
    let Some(mut history) = or_logged(claude_history(state_dir, cwd, session_id, 0)) else {
        return vec![];
    };
    let children = std::mem::take(&mut history.replay.children);
    let mut out: Vec<TranscriptSubagent> = children
        .into_iter()
        .map(|c| TranscriptSubagent {
            status: history.status(&c),
            id: c.id,
            parent_subagent_id: c.parent_subagent_id,
            title: c.title,
            description: c.description,
            tool_call_id: c.tool_call_id,
            subtitle: c.subtitle,
            created_at: c.created_at,
            updated_at: c.updated_at,
        })
        .collect();
    out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    out
}

pub(crate) fn claude_items(
    state_dir: &Path,
    cwd: &Path,
    session_id: &str,
    id: &str,
) -> Option<Vec<(TranscriptItem, Timestamp)>> {
    let history = or_logged(claude_history(state_dir, cwd, session_id, 0))?;
    or_logged(history.items(id)).map(transcript_items)
}

impl ClaudeHistory {
    /// The panel of the child or workflow listed as `id`.
    fn items(&self, id: &str) -> std::io::Result<Option<Items>> {
        if let Some(run) = self.replay.runs.get(id) {
            return self.workflow_items(run).map(Some);
        }
        let files = self.child_files(id);
        if files.is_empty() {
            return Ok(None);
        }
        let mut items = Stamped::default();
        for (agent, path) in files {
            for v in ClaudeRecords::open(path)? {
                let v = v?;
                if sidechain_agent(&v) == Some(agent) {
                    items.read(&v, claude_record);
                }
            }
        }
        Ok(Some(items.finish()))
    }

    /// A workflow's panel, as `observeWorkflowTimeline` (claude/subagents/
    /// workflow-replay-source.ts) builds it: what it was asked, what its agents did in
    /// time order, and its result unless one of them said it.
    fn workflow_items(&self, run: &str) -> std::io::Result<Items> {
        let mut entries: Vec<(Option<Timestamp>, Value)> = vec![];
        for path in self.runs.get(run).into_iter().flatten() {
            for v in ClaudeRecords::open(path)? {
                let v = v?;
                let result = v["message"]["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_result"));
                // The prompts its script wrote are not the user's.
                if v["type"] != "user" || result {
                    entries.push((v["timestamp"].as_str().and_then(parse_iso), v));
                }
            }
        }
        entries.sort_by_key(|(at, _)| (at.is_none(), *at));
        let mut items = stamped(entries.into_iter().map(|(_, v)| v), claude_record);
        let Some(workflow) = self.workflows.iter().rfind(|w| w.run_id == run) else {
            return Ok(items);
        };
        let started = workflow.started_at().unwrap_or(0);
        let last = items.last().map_or(started, |(.., at)| *at);
        if let Some(text) = history::workflow_result(&workflow.result)
            && !items.iter().any(|(kind, data, _)| {
                *kind == TimelineKind::AssistantMessage
                    && data["text"].as_str().map(str::trim) == Some(text.trim())
            })
        {
            let at = workflow.finished_at().unwrap_or(last);
            items.push((TimelineKind::AssistantMessage, message(&text), at));
        }
        if let Some(prompt) = workflow.description() {
            items.insert(0, (TimelineKind::UserMessage, message(&prompt), started));
        }
        Ok(items)
    }
}

// ---- Codex -----------------------------------------------------------------

/// One child thread as a rollout's `SubAgentActivity` items describe it.
#[derive(Debug, Clone, Default)]
struct Activity {
    thread: String,
    path: Option<String>,
    call_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    kind: String,
    first: Option<Timestamp>,
}

#[derive(Debug, Default)]
struct CodexSummary {
    meta: Value,
    /// Index of the first record of the thread's own history: a forked
    /// child's rollout starts with a copy of its parent's.
    start: usize,
    /// Child threads in first-mention order, from the own history.
    activities: Vec<Activity>,
    status: Option<TranscriptStatus>,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
}

fn non_empty(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

static CODEX_CACHE: LazyLock<SummaryCache<CodexSummary>> = LazyLock::new(Mutex::default);

fn codex_parent_thread(meta: &Value) -> Option<&str> {
    meta["parent_thread_id"]
        .as_str()
        .or_else(|| meta["source"]["subagent"]["thread_spawn"]["parent_thread_id"].as_str())
}

/// `/root/a/b` → `/root/a`.
fn parent_path(meta: &Value) -> Option<&str> {
    let p = meta["agent_path"].as_str()?;
    p.rfind('/').filter(|i| *i > 0).map(|i| &p[..i])
}

fn codex_summary(path: &Path) -> CodexSummary {
    let mut s = CodexSummary::default();
    let mut started = false;
    for (i, v) in sessions::records(path).enumerate() {
        let p = &v["payload"];
        if v["type"] == "session_meta" {
            if s.meta.is_null() {
                s.meta = p.clone();
                // A fork waits for its own first turn; anything else is
                // its own from the start.
                started = parent_path(&s.meta).is_none() || s.meta["forked_from_id"].is_null();
            }
            continue;
        }
        if !started {
            let own = v["type"] == "event_msg"
                && p["type"] == "task_started"
                && p["turn_attribution"]["initiating_agent_path"].as_str() == parent_path(&s.meta);
            if !own {
                continue;
            }
            started = true;
            s.start = i;
        }
        let at = v["timestamp"].as_str().and_then(parse_iso);
        if let Some(t) = at {
            s.first.get_or_insert(t);
            s.last = Some(t);
        }
        if v["type"] != "event_msg" {
            continue;
        }
        match p["type"].as_str() {
            Some("task_started") => s.status = Some(TranscriptStatus::Running),
            Some("task_complete") => s.status = Some(TranscriptStatus::Completed),
            Some("turn_aborted") => s.status = Some(TranscriptStatus::Canceled),
            Some("item_completed") if p["item"]["type"] == "SubAgentActivity" => {
                let item = &p["item"];
                let Some(thread) = non_empty(&item["agent_thread_id"]) else {
                    continue;
                };
                let kind = item["kind"].as_str().unwrap_or_default().to_string();
                let a = match s.activities.iter_mut().find(|a| a.thread == thread) {
                    Some(a) => a,
                    None => {
                        s.activities.push(Activity {
                            thread,
                            first: at,
                            ..Activity::default()
                        });
                        s.activities.last_mut().expect("just pushed")
                    }
                };
                if kind == "started" {
                    a.call_id = non_empty(&item["id"]);
                }
                a.path = a.path.take().or_else(|| non_empty(&item["agent_path"]));
                a.model = non_empty(&item["model"]).or(a.model.take());
                a.effort = non_empty(&item["reasoning_effort"]).or(a.effort.take());
                a.kind = kind;
            }
            _ => {}
        }
    }
    if !started {
        s.start = usize::MAX;
    }
    s
}

/// Rollouts by thread id (`rollout-<time>-<thread id>.jsonl`).
fn codex_index(state_dir: &Path) -> HashMap<String, PathBuf> {
    sessions::jsonl_files(&state_dir.join("sessions"), 3)
        .into_iter()
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?;
            let id = stem.get(stem.len().checked_sub(36)?..)?.to_string();
            Some((id, p))
        })
        .collect()
}

pub(crate) fn codex_list(
    state_dir: &Path,
    _cwd: &Path,
    session_id: &str,
) -> Vec<TranscriptSubagent> {
    let Some(root) = sessions::codex_rollouts(state_dir, session_id).next() else {
        return vec![];
    };
    let root_summary = cached(&CODEX_CACHE, &root, codex_summary);
    if root_summary.activities.is_empty() {
        return vec![];
    }
    let index = codex_index(state_dir);
    let mut out = vec![];
    let mut seen = HashSet::from([session_id.to_string()]);
    codex_children(
        session_id,
        &root_summary,
        None,
        0,
        &index,
        &mut seen,
        &mut out,
    );
    out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    out
}

fn codex_children(
    thread: &str,
    summary: &CodexSummary,
    parent_subagent_id: Option<&str>,
    depth: usize,
    index: &HashMap<String, PathBuf>,
    seen: &mut HashSet<String>,
    out: &mut Vec<TranscriptSubagent>,
) {
    for a in &summary.activities {
        let Some(path) = index.get(&a.thread) else {
            continue;
        };
        let child = cached(&CODEX_CACHE, path, codex_summary);
        // A child's rollout also mentions its parent; only its own children
        // name it as their parent.
        if codex_parent_thread(&child.meta) != Some(thread) || !seen.insert(a.thread.clone()) {
            continue;
        }
        let status = child.status.unwrap_or(match a.kind.as_str() {
            "completed" => TranscriptStatus::Completed,
            "interrupted" => TranscriptStatus::Canceled,
            _ => TranscriptStatus::Running,
        });
        let agent_path = a
            .path
            .clone()
            .or_else(|| non_empty(&child.meta["agent_path"]));
        let title = agent_path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        let nickname = non_empty(&child.meta["agent_nickname"]);
        let created_at = a.first.or(child.first).unwrap_or(0);
        out.push(TranscriptSubagent {
            id: a.thread.clone(),
            parent_subagent_id: parent_subagent_id.map(str::to_string),
            title,
            description: None,
            status: replay_status(status, path),
            tool_call_id: a.call_id.clone(),
            subtitle: subtitle(&[
                nickname,
                a.model.clone(),
                a.effort.as_deref().map(effort_label),
            ]),
            created_at,
            updated_at: child.last.unwrap_or(created_at).max(created_at),
        });
        if depth + 1 < MAX_CODEX_DEPTH {
            codex_children(
                &a.thread,
                &child,
                Some(&a.thread),
                depth + 1,
                index,
                seen,
                out,
            );
        }
    }
}

/// The rollout of thread `id` when it descends from the session's thread.
fn codex_descendant(
    state_dir: &Path,
    session_id: &str,
    id: &str,
) -> Option<(PathBuf, Arc<CodexSummary>)> {
    let index = codex_index(state_dir);
    let path = index.get(id)?.clone();
    let summary = cached(&CODEX_CACHE, &path, codex_summary);
    let mut up = codex_parent_thread(&summary.meta).map(str::to_string);
    for _ in 0..MAX_CODEX_DEPTH {
        let parent = up?;
        if parent == session_id {
            return Some((path, summary));
        }
        let p = index.get(&parent)?;
        up = codex_parent_thread(&cached(&CODEX_CACHE, p, codex_summary).meta).map(str::to_string);
    }
    None
}

// Child timelines are read from rollouts. An item and context_compacted
// can both settle the same notice. The child's turn end also settles it.
#[derive(Default)]
struct ChildCompaction(Option<usize>);

impl ChildCompaction {
    fn observe(
        &mut self,
        event: &Value,
        out: &mut Vec<(TimelineKind, Value)>,
    ) -> Option<&'static str> {
        let ty = event["type"].as_str()?;
        let compact = matches!(
            event["item"]["type"].as_str(),
            Some("ContextCompaction" | "contextCompaction")
        );
        if ty == "item_started" && compact && self.0.is_none() {
            self.0 = Some(out.len());
            out.push((TimelineKind::System, message("Compacting context...")));
            return Some("loading");
        }
        if ((ty == "item_completed" && compact)
            || matches!(ty, "context_compacted" | "task_complete" | "turn_aborted"))
            && let Some(index) = self.0.take()
        {
            out[index].1 = message("Context compacted");
            return Some("completed");
        }
        None
    }
}

pub(crate) fn codex_items(
    state_dir: &Path,
    _cwd: &Path,
    session_id: &str,
    id: &str,
) -> Option<Vec<(TranscriptItem, Timestamp)>> {
    let (path, summary) = codex_descendant(state_dir, session_id, id)?;
    // Codex 0.172 logs messages as `item_completed` items; older rollouts
    // (and the parent's) as `agent_message`/`agent_reasoning` events, which
    // `codex_record` reads. Items read here are dropped when both exist.
    let mut newer = HashSet::new();
    let mut compaction = ChildCompaction::default();
    let items = stamped(sessions::records(&path).skip(summary.start), |v, out| {
        codex_record(v, out);
        if v["type"] == "event_msg" {
            compaction.observe(&v["payload"], out);
        }
        let item = &v["payload"]["item"];
        if v["type"] != "event_msg" || v["payload"]["type"] != "item_completed" {
            return;
        }
        let (kind, parts, key) = match item["type"].as_str() {
            Some("AgentMessage") => (TimelineKind::AssistantMessage, &item["content"], "text"),
            Some("Reasoning") => (TimelineKind::Thought, &item["summary_text"], ""),
            _ => return,
        };
        let text: Vec<&str> = parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                if key.is_empty() {
                    p.as_str()
                } else {
                    p[key].as_str()
                }
            })
            .collect();
        let text = text.join("\n\n");
        if !text.trim().is_empty() {
            newer.insert(out.len());
            out.push((kind, message(&text)));
        }
    });
    let older: Vec<TimelineKind> = items
        .iter()
        .enumerate()
        .filter(|(i, _)| !newer.contains(i))
        .map(|(_, (k, _, _))| *k)
        .collect();
    Some(transcript_items(
        items
            .into_iter()
            .enumerate()
            .filter(|(i, (k, _, _))| !(newer.contains(i) && older.contains(k)))
            .map(|(_, item)| item)
            .collect(),
    ))
}

pub(crate) use paseo_plugin::transcripts::parse_iso;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_jsonl(path: &Path, lines: &[Value]) {
        std::fs::create_dir_all(path.parent().expect("test fixture")).expect("test fixture");
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, body).expect("test fixture");
    }

    #[test]
    fn parses_rfc3339_times() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso("2026-11-26T22:35:18.245Z"),
            Some(1_795_732_518_245)
        );
        assert_eq!(
            parse_iso("2026-11-26T23:35:18.2+01:00"),
            Some(1_795_732_518_200)
        );
        assert_eq!(parse_iso("not a time"), None);
    }

    /// A child whose prompt and tool result are over 1 MiB.
    #[test]
    fn a_claude_panel_shows_records_of_any_length() {
        let dir = tempfile::tempdir().unwrap();
        let parent = sessions::claude_transcript(dir.path(), Path::new("/w"), "s1");
        write_jsonl(
            &parent,
            &[json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "toolu_a", "name": "Agent", "input": {"prompt": "x"}}]}})],
        );
        let long = "word ".repeat(400_000);
        let side = |kind: &str, content: Value| {
            json!({"type": kind, "isSidechain": true, "agentId": "a1", "uuid": "u",
                   "message": {"role": kind, "content": content}})
        };
        let child = parent.with_extension("").join("subagents/agent-a1.jsonl");
        write_jsonl(
            &child,
            &[
                side("user", json!(long)),
                side("assistant", json!([{"type": "text", "text": long}])),
                side("assistant", json!([{"type": "text", "text": "Fine."}])),
            ],
        );
        std::fs::write(
            child.with_extension("meta.json"),
            r#"{"toolUseId":"toolu_a"}"#,
        )
        .unwrap();
        let items = claude_items(dir.path(), Path::new("/w"), "s1", "toolu_a").unwrap();
        assert_eq!(items.len(), 3);
        assert!(items[1].0.data["text"].as_str().unwrap().len() > 1 << 20);
    }

    #[test]
    fn an_unreadable_child_transcript_is_an_error_and_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let read = || claude_history(dir.path(), Path::new("/w"), "s1", 0);
        assert!(read().unwrap().is_none(), "a missing transcript is none");
        let parent = sessions::claude_transcript(dir.path(), Path::new("/w"), "s1");
        write_jsonl(&parent, &[json!({"type": "user"})]);
        // Where the folder of children should be.
        let children = parent.with_extension("").join("subagents");
        std::fs::create_dir_all(children.parent().unwrap()).unwrap();
        std::fs::write(&children, "").unwrap();
        assert!(read().is_err());
        std::fs::remove_file(&children).unwrap();
        assert!(read().unwrap().is_some());
    }

    #[test]
    fn labels_effort() {
        assert_eq!(effort_label("xhigh"), "Extra High");
        assert_eq!(effort_label("high"), "High");
    }

    /// Recorded by Claude's agent.sub-agent-replay.test.ts.
    #[test]
    fn claude_provider_parity_subagents() {
        let cases = include_str!("../tests/fixtures/claude-subagents.jsonl");
        assert!(!cases.trim().is_empty());
        for line in cases.lines() {
            let case: Value = serde_json::from_str(line).expect("recorded replay");
            let dir = tempfile::tempdir().expect("test fixture");
            let session = Session {
                transcripts: Arc::new(crate::sessions::Claude),
                state_dir: dir.path().join("claude"),
                cwd: dir.path().to_owned(),
                session_id: "replay-session".into(),
            };
            let parent =
                sessions::claude_transcript(&session.state_dir, &session.cwd, &session.session_id);
            write_jsonl(&parent, case["parent"].as_array().expect("parent rows"));
            let id = case["agentId"].as_str().expect("agent id");
            let child = parent
                .with_extension("")
                .join("subagents")
                .join(format!("agent-{id}.jsonl"));
            write_jsonl(&child, case["child"].as_array().expect("child rows"));
            std::fs::write(child.with_extension("meta.json"), case["meta"].to_string())
                .expect("meta");
            let actual: Vec<_> = list(&session)
                .into_iter()
                .map(|a| json!({"id":a.id,"status":a.status}))
                .collect();
            assert_eq!(json!(actual), json!([case["expected"]]), "{}", case["name"]);
        }
    }

    fn task(id: &str, ty: &str, bg: bool) -> Value {
        json!({"type":"assistant","timestamp":"2026-01-01T00:00:01Z","message":{"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":"Agent","input":{"subagent_type":ty,"description":format!("do {ty}"),"prompt":"p","run_in_background":bg}}]}})
    }

    fn result(id: &str, err: bool) -> Value {
        json!({"type":"user","timestamp":"2026-01-01T00:00:09Z","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"is_error":err,"content":"done"}]}})
    }

    fn launched(id: &str) -> Value {
        let mut launch = result(id, false);
        launch["toolUseResult"] = json!({"isAsync": true, "status": "async_launched"});
        launch
    }

    /// Claude Code backgrounds an agent on its own: no `run_in_background`
    /// in the input, and the parent's result is the launch. The subagent
    /// still runs, so the idle adapter must not be stopped as a session
    /// continued outside Paseo (agt_02d219e758725ff8, 2026-12-14).
    #[test]
    fn claude_provider_parity_auto_backgrounded_subagent_is_running_until_it_finishes() {
        let dir = tempfile::tempdir().expect("test fixture");
        let (state, cwd) = (dir.path().join("claude"), dir.path().to_path_buf());
        let parent = sessions::claude_transcript(&state, &cwd, "s1");
        let launched = json!({"type":"user","timestamp":"2026-01-01T00:00:02Z",
            "toolUseResult":{"isAsync":true,"status":"async_launched","agentId":"a1"},
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1",
                "content":[{"type":"text","text":"Async agent launched successfully."}]}]}});
        let mut decl = task("t1", "Explore", false);
        decl["message"]["content"][0]["input"]
            .as_object_mut()
            .expect("test fixture")
            .remove("run_in_background");
        write_jsonl(&parent, &[decl, launched]);
        let subs = parent.with_extension("").join("subagents");
        let mut child = vec![
            json!({"type":"user","isSidechain":true,"timestamp":"2026-01-01T00:00:03Z","message":{"role":"user","content":"review"}}),
            json!({"type":"assistant","isSidechain":true,"timestamp":"2026-01-01T00:00:04Z","message":{"role":"assistant","stop_reason":null,"content":[{"type":"thinking","thinking":"..."}]}}),
        ];
        write_jsonl(&subs.join("agent-a1.jsonl"), &of("a1", &child));
        let meta = subs.join("agent-a1.meta.json");
        let write_meta = |m: Value| std::fs::write(&meta, m.to_string()).expect("test fixture");
        write_meta(json!({"toolUseId":"t1","requestShape":"background"}));
        let s = Session {
            transcripts: Arc::new(crate::sessions::Claude),
            state_dir: state.clone(),
            cwd: cwd.clone(),
            session_id: "s1".into(),
        };
        assert_eq!(list(&s)[0].status, SubagentStatus::Running);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            predate_boot(&subs.join("agent-a1.jsonl"));
            assert_eq!(list(&s)[0].status, SubagentStatus::Canceled);
        }
        // A finished sidecar alone is not the outcome (TS `readChildOutcome`).
        write_meta(json!({"toolUseId":"t1","requestShape":"background","finished":true}));
        child.push(json!({"type":"assistant","isSidechain":true,"timestamp":"2026-01-01T00:00:05Z","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"text","text":"more"}]}}));
        write_jsonl(&subs.join("agent-a1.jsonl"), &of("a1", &child));
        assert_eq!(list(&s)[0].status, SubagentStatus::Running);
        // It finished on a delivered handback.
        child.extend(handback(false));
        write_jsonl(&subs.join("agent-a1.jsonl"), &of("a1", &child));
        assert_eq!(list(&s)[0].status, SubagentStatus::Completed);
    }

    /// A child's records name it.
    fn of(agent: &str, lines: &[Value]) -> Vec<Value> {
        let name = |v: &Value| {
            let mut v = v.clone();
            v["agentId"] = json!(agent);
            v
        };
        lines.iter().map(name).collect()
    }

    /// An auto-mode child's last act: a `SubagentHandback` call and its result.
    fn handback(error: bool) -> [Value; 2] {
        [
            json!({"type":"assistant","isSidechain":true,"timestamp":"2026-01-01T00:00:06Z","message":{"role":"assistant","stop_reason":"tool_use","content":[
                {"type":"tool_use","id":"hb","name":"SubagentHandback","input":{"message":"done"}}]}}),
            json!({"type":"user","isSidechain":true,"timestamp":"2026-01-01T00:00:07Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"hb","content":"OK","is_error":error}]}}),
        ]
    }

    #[test]
    fn lists_claude_subagents_with_nesting_and_status() {
        let dir = tempfile::tempdir().expect("test fixture");
        let (state, cwd) = (dir.path().join("claude"), dir.path().to_path_buf());
        let parent = sessions::claude_transcript(&state, &cwd, "s1");
        write_jsonl(
            &parent,
            &[
                task("t1", "Explore", false),
                task("t2", "general-purpose", true),
                result("t1", true),
                launched("t2"),
            ],
        );
        let subs = parent.with_extension("").join("subagents");
        let child = |aid: &str, tool: &str, lines: &[Value], meta: Value| {
            write_jsonl(&subs.join(format!("agent-{aid}.jsonl")), &of(aid, lines));
            let mut m = meta;
            m["toolUseId"] = json!(tool);
            std::fs::write(subs.join(format!("agent-{aid}.meta.json")), m.to_string())
                .expect("test fixture");
        };
        child(
            "a1",
            "t1",
            &[
                json!({"type":"user","isSidechain":true,"timestamp":"2026-01-01T00:00:02Z","message":{"role":"user","content":"find it"}}),
            ],
            json!({"agentType":"Explore"}),
        );
        child(
            "a2",
            "t2",
            &[
                json!({"type":"user","isSidechain":true,"timestamp":"2026-01-01T00:00:03Z","message":{"role":"user","content":"work"}}),
                json!({"type":"assistant","isSidechain":true,"timestamp":"2026-01-01T00:00:04Z","effort":"xhigh","message":{"role":"assistant","model":"claude-x","stop_reason":"tool_use",
                    "usage":{"input_tokens":1000,"cache_read_input_tokens":200,"output_tokens":34},
                    "content":[{"type":"text","text":"on it"},{"type":"tool_use","id":"t3","name":"Task","input":{"subagent_type":"nested"}}]}}),
            ],
            json!({}),
        );
        child("a3", "t3", &handback(false), json!({"finished": true}));
        // Not declared anywhere: skipped.
        child("a4", "zz", &[], json!({}));

        let s = Session {
            transcripts: Arc::new(crate::sessions::Claude),
            state_dir: state.clone(),
            cwd: cwd.clone(),
            session_id: "s1".into(),
        };
        let list = list(&s);
        let ids: Vec<_> = list.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2", "t3"]);
        let by = |id: &str| list.iter().find(|x| x.id == id).expect("listed");
        assert_eq!(by("t1").status, SubagentStatus::Failed);
        assert_eq!(by("t1").title.as_deref(), Some("Explore"));
        assert_eq!(by("t1").description.as_deref(), Some("do Explore"));
        assert_eq!(by("t1").subtitle, None);
        // Background: the parent's result is the launch, not the outcome.
        assert_eq!(by("t2").status, SubagentStatus::Running);
        assert_eq!(
            by("t2").subtitle.as_deref(),
            Some("general-purpose · claude-x · Extra High · 1.2k tokens")
        );
        assert_eq!(by("t3").parent_subagent_id.as_deref(), Some("t2"));
        assert_eq!(by("t3").status, SubagentStatus::Completed);

        let tl = timeline(&s, "agent-1", "t2", Page::default()).expect("test fixture");
        let kinds: Vec<_> = tl.items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            [
                TimelineKind::UserMessage,
                TimelineKind::AssistantMessage,
                TimelineKind::ToolCall
            ]
        );
        assert_eq!(tl.items[1].id, "t2:1");
        assert_eq!(
            tl.items[1].created_at,
            parse_iso("2026-01-01T00:00:04Z").expect("test fixture")
        );
        let page = timeline(
            &s,
            "agent-1",
            "t2",
            Page {
                after: Some(0),
                before: None,
                limit: Some(1),
            },
        )
        .expect("test fixture");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].index, 1);
        assert!(page.has_older && page.has_newer);
        assert!(timeline(&s, "agent-1", "zz", Page::default()).is_none());
    }

    /// A run's agents write beside its subagents; its summary has the outcome.
    #[test]
    fn lists_a_workflow_with_its_panel() {
        let dir = tempfile::tempdir().expect("test fixture");
        let (state, cwd) = (dir.path().join("claude"), dir.path().to_path_buf());
        // The session started in another directory.
        let parent = sessions::claude_transcript(&state, Path::new("/elsewhere"), "s1");
        let mut launch = result("w1", false);
        launch["message"]["content"][0]["content"] = json!("Started.\nRun ID: wf_a-1");
        write_jsonl(
            &parent,
            &[
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"w1","name":"Workflow","input":{}}]}}),
                launch,
            ],
        );
        let session = parent.with_extension("");
        let text = |at: &str, text: &str| json!({"type":"assistant","isSidechain":true,"agentId":"x","timestamp":at,"message":{"content":[{"type":"text","text":text}]}});
        let run = session.join("subagents/workflows/wf_a-1");
        write_jsonl(
            &run.join("agent-x.jsonl"),
            &[
                json!({"type":"user","isSidechain":true,"agentId":"x","timestamp":"2026-01-01T00:00:01Z","message":{"content":"scripted prompt"}}),
                text("2026-01-01T00:00:04Z", "later"),
            ],
        );
        write_jsonl(
            &run.join("agent-y.jsonl"),
            &[text("2026-01-01T00:00:03Z", "sooner")],
        );
        std::fs::create_dir_all(session.join("workflows")).expect("test fixture");
        std::fs::write(
            session.join("workflows/wf_a-1.json"),
            json!({"runId":"wf_a-1","summary":"Audit","status":"completed","totalTokens":2000,
                "startTime":1_767_225_600_000_i64,"timestamp":"2026-01-01T00:00:09Z","result":{"answer":"All good"}})
            .to_string(),
        )
        .expect("test fixture");
        let s = Session {
            transcripts: Arc::new(crate::sessions::Claude),
            state_dir: state,
            cwd,
            session_id: "s1".into(),
        };
        let rows = list(&s);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, SubagentStatus::Completed);
        assert_eq!(rows[0].description.as_deref(), Some("Audit"));
        assert_eq!(rows[0].subtitle.as_deref(), Some("Workflow · 2k tokens"));
        let panel = timeline(&s, "agent-1", "w1", Page::default()).expect("a panel");
        let texts: Vec<_> = panel
            .items
            .iter()
            .map(|i| i.data["text"].as_str().expect("text item"))
            .collect();
        assert_eq!(texts, ["Audit", "sooner", "later", "All good"]);
    }

    #[test]
    fn codex_provider_parity_child_compaction() {
        let case = include_str!("../tests/fixtures/codex-plan-compaction.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|row| row["name"] == "child")
            .unwrap();
        let mut children = HashMap::<String, (ChildCompaction, Vec<_>)>::new();
        let mut actual = vec![];
        for event in case["input"].as_array().unwrap() {
            let p = &event["params"];
            let thread = p["threadId"].as_str().unwrap();
            if thread == "test-thread" {
                continue;
            }
            let ty = match event["method"].as_str().unwrap() {
                "item/started" => "item_started",
                "item/completed" => "item_completed",
                "thread/compacted" => "context_compacted",
                "turn/completed" => "task_complete",
                other => panic!("unexpected event {other}"),
            };
            let (state, items) = children.entry(thread.into()).or_default();
            if let Some(status) = state.observe(&json!({"type":ty,"item":p["item"]}), items) {
                actual.push(json!({"thread":thread,"status":status}));
            }
        }
        assert_eq!(json!(actual), case["compactions"]);
        for (_, items) in children.values() {
            assert_eq!(
                *items,
                vec![(TimelineKind::System, message("Context compacted"))]
            );
        }
    }

    #[test]
    fn mac_boot_time() {
        assert_eq!(
            parse_mac_boot("{ sec = 1797390526, usec = 123 } Tue Dec 15"),
            Some(1797390526)
        );
        assert_eq!(parse_mac_boot("unknown"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn predate_boot(path: &Path) {
        let boot = HOST_BOOT.expect("host boot time");
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("fixture")
            .set_modified(boot - std::time::Duration::from_secs(60))
            .expect("fixture mtime");
    }

    #[test]
    fn codex_provider_parity_lists_codex_child_threads() {
        let dir = tempfile::tempdir().expect("test fixture");
        let state = dir.path().join("codex");
        let day = state.join("sessions/2026/11/26");
        let root = "01a219ef-f9dc-71b0-aaa4-5b582437e98b";
        let kid = "01a219ff-b552-7e43-bf9c-0d703707b3ad";
        let grandkid = "01a219ff-c813-7101-ac0b-45fe912d7124";
        let activity = |thread: &str, path: &str, kind: &str, id: &str| {
            json!({"timestamp":"2026-11-26T22:35:18Z","type":"event_msg","payload":{"type":"item_completed","item":{
                "type":"SubAgentActivity","model":"gpt-x","reasoning_effort":"high","id":id,"kind":kind,"agent_thread_id":thread,"agent_path":path}}})
        };
        let meta = |id: &str, parent: Option<&str>, path: Option<&str>| json!({"timestamp":"2026-11-26T22:35:00Z","type":"session_meta","payload":{"id":id,"parent_thread_id":parent,"forked_from_id":parent,"agent_path":path,"agent_nickname":"Turing"}});
        let ev = |ty: &str, ts: &str, extra: Value| {
            let mut p = json!({"type": ty});
            p.as_object_mut()
                .expect("test fixture")
                .extend(extra.as_object().expect("test fixture").clone());
            json!({"timestamp": ts, "type":"event_msg","payload": p})
        };
        write_jsonl(
            &day.join(format!("rollout-2026-11-26T14-18-07-{root}.jsonl")),
            &[
                meta(root, None, None),
                activity(kid, "/root/target", "started", "call_1"),
                activity(kid, "/root/target", "completed", "call_2"),
            ],
        );
        write_jsonl(
            &day.join(format!("rollout-2026-11-26T14-35-18-{kid}.jsonl")),
            &[
                meta(kid, Some(root), Some("/root/target")),
                // The copy of the parent's history.
                ev(
                    "task_started",
                    "2026-11-26T22:30:00Z",
                    json!({"turn_attribution":{"initiating_agent_path":null}}),
                ),
                ev(
                    "agent_message",
                    "2026-11-26T22:30:01Z",
                    json!({"message":"parent text"}),
                ),
                ev("task_complete", "2026-11-26T22:30:02Z", json!({})),
                ev(
                    "task_started",
                    "2026-11-26T22:35:19Z",
                    json!({"turn_attribution":{"initiating_agent_path":"/root"}}),
                ),
                ev(
                    "item_completed",
                    "2026-11-26T22:35:20Z",
                    json!({"item":{"type":"AgentMessage","content":[{"type":"Text","text":"child text"}]}}),
                ),
                // A mention of the parent: not a child.
                activity(root, "/root", "interacted", "call_3"),
                activity(grandkid, "/root/target/deep", "started", "call_4"),
                ev("task_complete", "2026-11-26T22:36:00Z", json!({})),
            ],
        );
        write_jsonl(
            &day.join(format!("rollout-2026-11-26T14-36-00-{grandkid}.jsonl")),
            &[
                meta(grandkid, Some(kid), Some("/root/target/deep")),
                ev(
                    "task_started",
                    "2026-11-26T22:36:01Z",
                    json!({"turn_attribution":{"initiating_agent_path":"/root/target"}}),
                ),
            ],
        );
        let cwd = dir.path().to_path_buf();
        let s = Session {
            transcripts: Arc::new(crate::sessions::Codex),
            state_dir: state.clone(),
            cwd: cwd.clone(),
            session_id: root.into(),
        };
        let list = list(&s);
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0].id, kid);
        assert_eq!(list[0].title.as_deref(), Some("target"));
        assert_eq!(list[0].status, SubagentStatus::Completed);
        assert_eq!(list[0].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(list[0].subtitle.as_deref(), Some("Turing · gpt-x · High"));
        assert_eq!(list[1].id, grandkid);
        assert_eq!(list[1].parent_subagent_id.as_deref(), Some(kid));
        assert_eq!(list[1].status, SubagentStatus::Running);

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let path = day.join(format!("rollout-2026-11-26T14-36-00-{grandkid}.jsonl"));
            predate_boot(&path);
            let after = super::list(&s);
            assert_eq!(after[0].status, SubagentStatus::Completed);
            assert_eq!(after[1].status, SubagentStatus::Canceled);
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("fixture")
                .set_modified(SystemTime::now())
                .expect("fixture mtime");
            assert_eq!(super::list(&s)[1].status, SubagentStatus::Running);
        }
        let tl = timeline(&s, "a", kid, Page::default()).expect("test fixture");
        let texts: Vec<_> = tl
            .items
            .iter()
            .map(|i| i.data["text"].as_str().expect("text item"))
            .collect();
        assert_eq!(texts, ["child text"]);
        assert!(timeline(&s, "a", root, Page::default()).is_none());
    }
}
