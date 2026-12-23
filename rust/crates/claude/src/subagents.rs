//! Index Claude transcripts for session resume and the subagent panel.
use crate::claude_native::history::{self, Digest};
use crate::sessions::{self, ClaudeRecords};
use paseo_protocol::types::Timestamp;
use paseo_provider::transcript::{SummaryCache, try_cached};
use serde_json::Value;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// What each agent wrote in one transcript: `None` is the main conversation.
type Digests = Vec<(Option<String>, Arc<Digest>)>;

static CLAUDE_CACHE: LazyLock<SummaryCache<Digests>> = LazyLock::new(Mutex::default);

/// The agent a sidechain record belongs to. Claude Code wrote children into the
/// main transcript before it gave each its own file.
pub fn sidechain_agent(v: &Value) -> Option<&str> {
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
pub struct ClaudeHistory {
    /// The main conversation's file, whether or not it exists.
    pub(crate) transcript: PathBuf,
    pub replay: history::Replay,
    /// The files that hold each child's records, by agent id.
    files: HashMap<String, Vec<PathBuf>>,
    /// The transcripts of each workflow run's own agents, by run id.
    pub runs: HashMap<String, Vec<PathBuf>>,
    pub workflows: Vec<history::Workflow>,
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
pub fn claude_history(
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

fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

impl ClaudeHistory {
    /// The files of the child listed as `id`, with the agents whose records it owns.
    pub fn child_files(&self, id: &str) -> Vec<(&str, &Path)> {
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
}
