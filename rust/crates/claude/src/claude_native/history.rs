use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::children::{Child, RUNNING, task_status};
use super::js::{self, trim, trimmed};
use super::notification;
use super::presentation::{Facts, resolve_observed_model, subtitle};

#[derive(Clone, Debug, Default)]
pub(crate) struct Meta {
    agent_type: Option<String>,
    description: Option<String>,
    tool_use_id: Option<String>,
    spawn_depth: Option<f64>,
    finished: Option<bool>,
}

pub(crate) fn parse_meta(contents: &str) -> Option<Meta> {
    let parsed: Value = serde_json::from_str(contents).ok()?;
    let o = parsed.as_object()?;
    let string = |key: &str| o.get(key).and_then(Value::as_str).map(String::from);
    let meta = Meta {
        agent_type: string("agentType"),
        description: string("description"),
        tool_use_id: string("toolUseId"),
        spawn_depth: o.get("spawnDepth").and_then(Value::as_f64),
        finished: o.get("finished").and_then(Value::as_bool),
    };
    let any = meta.agent_type.is_some()
        || meta.description.is_some()
        || meta.tool_use_id.is_some()
        || meta.spawn_depth.is_some()
        || meta.finished.is_some();
    any.then_some(meta)
}

#[derive(Clone, Debug)]
pub struct Workflow {
    pub run_id: String,
    timestamp: Option<String>,
    summary: Option<String>,
    workflow_name: Option<String>,
    status: Option<String>,
    start_time: Option<f64>,
    default_model: Option<String>,
    total_tokens: Option<f64>,
    pub result: Value,
}

pub(crate) fn parse_workflow(contents: &str) -> Option<Workflow> {
    let parsed: Value = serde_json::from_str(contents).ok()?;
    let o = parsed.as_object()?;
    let string = |key: &str| o.get(key).and_then(Value::as_str).map(String::from);
    let number = |key: &str| o.get(key).and_then(Value::as_f64);
    Some(Workflow {
        run_id: string("runId")?,
        timestamp: string("timestamp"),
        summary: string("summary"),
        workflow_name: string("workflowName"),
        status: string("status"),
        start_time: number("startTime"),
        default_model: string("defaultModel"),
        total_tokens: number("totalTokens"),
        result: o.get("result").cloned().unwrap_or_default(),
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Identity {
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
}

#[derive(Clone, Debug)]
enum Fact {
    Declared(String, Identity),
    Resume {
        id: String,
        target: String,
    },
    Result {
        id: String,
        failed: bool,
        launched: bool,
        resumed: Option<String>,
        legacy_agent: Option<String>,
    },
    Notification(Notice),
    WorkflowCall(String),
    WorkflowRun {
        run: String,
        call: String,
    },
}

#[derive(Clone, Debug)]
struct Notice {
    tool_use_id: Option<String>,
    task_ids: Vec<String>,
    status: &'static str,
    restart_stop: bool,
}

#[derive(Clone, Debug, Default)]
struct Tail {
    status: Option<&'static str>,
    handback: Option<(String, bool)>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Digest {
    facts: Vec<Fact>,
    seen: bool,
    first: Option<i64>,
    last: Option<i64>,
    model: Option<String>,
    effort: Option<String>,
    tokens: Option<f64>,
    tail: Tail,
    tools: Vec<String>,
}

fn timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => js::date_parse(trim(s)),
        Value::Number(n) => {
            let n = n.as_f64()?;
            epoch(if n > 1e12 { n } else { n * 1000.0 })
        }
        _ => None,
    }
}

fn epoch(ms: f64) -> Option<i64> {
    (ms.abs() <= 8.64e15).then_some(ms as i64)
}

fn non_blank(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !trim(s).is_empty())
        .map(String::from)
}

impl Digest {
    pub(crate) fn read(&mut self, entry: &Value) {
        let at = timestamp(&entry["timestamp"]);
        if !self.seen {
            self.first = at;
        }
        self.seen = true;
        self.last = at;
        if entry["type"] == "assistant" {
            self.read_runtime(entry);
        }
        self.read_tail(entry);
        self.read_facts(entry);
    }

    pub(crate) fn append(&mut self, next: Digest) {
        if !next.seen {
            return;
        }
        if !self.seen {
            *self = next;
            return;
        }
        self.facts.extend(next.facts);
        self.tools.extend(next.tools);
        self.last = next.last;
        self.model = next.model.or(self.model.take());
        self.effort = next.effort.or(self.effort.take());
        self.tokens = next.tokens.or(self.tokens);
        self.tail = next.tail;
    }

    fn read_runtime(&mut self, entry: &Value) {
        let message = &entry["message"];
        if let Some(effort) = trimmed(&entry["effort"]) {
            self.effort = Some(effort);
        }
        if let Some(model) = message["model"].as_str().and_then(resolve_observed_model) {
            self.model = Some(model);
        }
        let counters = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "output_tokens",
        ]
        .map(|key| message["usage"][key].as_f64());
        if counters.iter().any(Option::is_some) {
            self.tokens = Some(counters.iter().flatten().sum());
        }
    }

    fn read_tail(&mut self, entry: &Value) {
        let message = &entry["message"];
        let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        if entry["type"] == "assistant" {
            self.tail = if message["stop_reason"] == "end_turn" {
                Tail {
                    status: Some("completed"),
                    handback: None,
                }
            } else {
                Tail {
                    status: None,
                    handback: blocks
                        .iter()
                        .filter(|b| b["type"] == "tool_use" && b["name"] == "SubagentHandback")
                        .find_map(|b| b["id"].as_str())
                        .filter(|id| !id.is_empty())
                        .map(|id| (id.into(), false)),
                }
            };
            return;
        }
        if entry["type"] != "user" {
            return;
        }
        let texts: Vec<&str> = match &message["content"] {
            Value::String(text) => vec![text],
            _ => blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect(),
        };
        if !texts.is_empty() {
            self.tail = Tail {
                status: texts.iter().any(|t| interrupted(t)).then_some("canceled"),
                handback: None,
            };
        } else if let Some((call, delivered)) = &mut self.tail.handback
            && let Some(result) = blocks
                .iter()
                .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == call.as_str())
        {
            *delivered = result["is_error"] != true;
        }
    }

    fn read_facts(&mut self, entry: &Value) {
        if let Some(notice) = read_notice(entry) {
            self.facts.push(Fact::Notification(notice));
        }
        let Some(content) = entry["message"]["content"].as_array() else {
            return;
        };
        for block in content {
            let id = block["id"].as_str();
            if entry["type"] == "assistant"
                && block["type"] == "tool_use"
                && let Some(id) = id
            {
                self.tools.push(id.into());
                let input = &block["input"];
                match block["name"].as_str() {
                    Some("Task" | "Agent") => self.facts.push(Fact::Declared(
                        id.into(),
                        Identity {
                            title: non_blank(&input["name"])
                                .or_else(|| non_blank(&input["subagent_type"])),
                            description: non_blank(&input["description"]),
                        },
                    )),
                    Some("SendMessage") => {
                        if let Some(target) = non_blank(&input["to"]) {
                            self.facts.push(Fact::Resume {
                                id: id.into(),
                                target,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if block["type"] == "tool_use"
                && block["name"] == "Workflow"
                && let Some(id) = trimmed(&block["id"])
            {
                self.facts.push(Fact::WorkflowCall(id));
            }
            if block["type"] != "tool_result" {
                continue;
            }
            if let Some(call) = trimmed(&block["tool_use_id"])
                && let Some(run) = read_run_id(&block["content"])
            {
                self.facts.push(Fact::WorkflowRun { run, call });
            }
            if entry["type"] == "user"
                && let Some(id) = block["tool_use_id"].as_str()
            {
                let result = &entry["toolUseResult"];
                let failed = block["is_error"] == true;
                self.facts.push(Fact::Result {
                    id: id.into(),
                    failed,
                    launched: result["status"] == "async_launched",
                    resumed: (!failed && result["success"] == true)
                        .then(|| non_blank(&result["resumedAgentId"]))
                        .flatten(),
                    legacy_agent: legacy_agent_id(&block["content"]),
                });
            }
        }
    }
}

fn interrupted(text: &str) -> bool {
    trim(text)
        .strip_prefix("[Request interrupted by user")
        .and_then(|t| t.strip_suffix(']'))
        .is_some_and(|t| !t.contains(']'))
}

fn read_notice(entry: &Value) -> Option<Notice> {
    let e = notification::outcome(entry)?;
    let status = task_status(e.status.as_deref())?;
    let restart_stop = status == "canceled"
        && e.summary.is_some_and(|s| {
            s.starts_with("Background agent \"")
                && s.ends_with("\" didn't finish before the previous session ended")
        });
    Some(Notice {
        tool_use_id: e.tool_use_id,
        task_ids: e.task_ids,
        status,
        restart_stop,
    })
}

fn legacy_agent_id(content: &Value) -> Option<String> {
    let json = content.to_string();
    json.match_indices("agentId:").find_map(|(at, tag)| {
        let id: String = json[at + tag.len()..]
            .trim_start_matches(js::is_space)
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        (!id.is_empty()).then_some(id)
    })
}

fn read_run_id(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    text.match_indices("Run ID:").find_map(|(at, tag)| {
        if at > 0 && !text[..at].ends_with('\n') {
            return None;
        }
        let id = text[at + tag.len()..]
            .trim_start_matches(js::is_space)
            .strip_prefix("wf_")?;
        let len = id
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
            .count();
        (len > 0).then(|| format!("wf_{}", &id[..len]))
    })
}

#[derive(Default)]
struct ParentFacts {
    calls: HashMap<String, Identity>,
    links: HashMap<String, String>,
    outcomes: HashMap<String, &'static str>,
}

fn parent_facts(facts: &[Fact], sidecars: &HashMap<&str, String>) -> ParentFacts {
    struct Outcome {
        status: &'static str,
        resume: Option<String>,
    }
    let mut out = ParentFacts::default();
    let mut resumes: HashMap<&str, &str> = HashMap::new();
    let mut latest_resume: HashMap<&str, &str> = HashMap::new();
    let mut outcomes: HashMap<String, Outcome> = HashMap::new();
    for fact in facts {
        match fact {
            Fact::Declared(id, identity) => {
                out.calls.insert(id.clone(), identity.clone());
            }
            Fact::Resume { id, target } => {
                resumes.insert(id, target);
            }
            Fact::Result {
                id,
                failed,
                launched,
                resumed,
                legacy_agent,
            } => {
                if let Some(task) = resumed
                    && resumes.contains_key(id.as_str())
                {
                    resumes.insert(id, task);
                    latest_resume.insert(task, id);
                }
                if !launched {
                    let status = if *failed { "failed" } else { "completed" };
                    outcomes.insert(
                        id.clone(),
                        Outcome {
                            status,
                            resume: None,
                        },
                    );
                }
                if out.calls.contains_key(id)
                    && let Some(agent) = legacy_agent
                {
                    out.links.insert(agent.clone(), id.clone());
                }
            }
            Fact::Notification(n) => {
                if let Some(call) = &n.tool_use_id {
                    let launch = resumes
                        .get(call.as_str())
                        .filter(|task| n.task_ids.first().map(String::as_str) == Some(**task))
                        .and_then(|task| {
                            sidecars
                                .get(task)
                                .filter(|c| out.calls.contains_key(*c))
                                .or_else(|| out.links.get(*task))
                        });
                    let (id, resume) = match launch {
                        Some(launch) => (launch, Some(call.clone())),
                        None => (call, None),
                    };
                    let status = n.status;
                    outcomes.insert(id.clone(), Outcome { status, resume });
                    continue;
                }
                for task in &n.task_ids {
                    let Some(call) = out.links.get(task) else {
                        continue;
                    };
                    let resumed = n.restart_stop
                        && outcomes.get(call).is_some_and(|previous| {
                            previous.status == "completed"
                                && previous.resume.is_some()
                                && previous.resume.as_deref()
                                    == latest_resume.get(task.as_str()).copied()
                        });
                    if !resumed {
                        let status = n.status;
                        outcomes.insert(
                            call.clone(),
                            Outcome {
                                status,
                                resume: None,
                            },
                        );
                    }
                }
            }
            Fact::WorkflowCall(_) | Fact::WorkflowRun { .. } => {}
        }
    }
    out.outcomes = outcomes
        .into_iter()
        .filter(|(id, _)| out.calls.contains_key(id))
        .map(|(id, outcome)| (id, outcome.status))
        .collect();
    out
}

pub(crate) struct Source<'a> {
    pub(crate) agent_id: &'a str,
    pub(crate) meta: Option<&'a Meta>,
    pub(crate) digest: &'a Digest,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Task {
    pub(crate) task_id: String,
    pub(crate) id: String,
    pub(crate) facts: Facts,
}

#[derive(Debug, Default, PartialEq)]
pub struct Replay {
    pub children: Vec<Child>,
    pub(crate) tasks: Vec<Task>,
    pub runs: HashMap<String, String>,
    pub(crate) launches: HashMap<String, Identity>,
    pub(crate) owned: HashSet<String>,
}

impl Replay {
    pub(crate) fn owns(&self, call: &str) -> bool {
        self.owned.contains(call) || self.children.iter().any(|c| c.id == call)
    }

    fn upsert(&mut self, id: &str, at: Option<i64>, now: i64, set: impl FnOnce(&mut Child)) {
        let at = at.unwrap_or(now);
        let i = self
            .children
            .iter()
            .position(|c| c.id == id)
            .unwrap_or_else(|| {
                self.children.push(Child {
                    id: id.into(),
                    title: None,
                    description: None,
                    subtitle: None,
                    parent_subagent_id: None,
                    tool_call_id: None,
                    status: RUNNING,
                    created_at: at,
                    updated_at: at,
                });
                self.children.len() - 1
            });
        set(&mut self.children[i]);
        self.children[i].updated_at = at;
    }

    fn declare(&mut self, id: &str, at: Option<i64>, now: i64, identity: Identity) {
        self.upsert(id, at, now, |c| {
            c.status = RUNNING;
            c.tool_call_id = Some(id.into());
            c.title = identity.title.or(c.title.take());
            c.description = identity.description.or(c.description.take());
        });
    }
}

fn truthy(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

fn resolve_link(source: &Source, parent: &ParentFacts) -> Option<String> {
    let meta = source
        .meta
        .and_then(|m| m.tool_use_id.as_deref())
        .map(trim)
        .filter(|id| !id.is_empty() && parent.calls.contains_key(*id));
    let link = meta.or_else(|| parent.links.get(source.agent_id).map(String::as_str))?;
    (!link.is_empty() && parent.calls.contains_key(link)).then(|| link.into())
}

pub(crate) fn replay(
    parent: &Digest,
    sources: &[Source],
    workflows: &[Workflow],
    now: i64,
) -> Replay {
    let mut out = Replay::default();
    let sidecars: HashMap<&str, String> = sources
        .iter()
        .filter_map(|s| {
            let id = trim(s.meta?.tool_use_id.as_deref()?);
            (!id.is_empty()).then(|| (s.agent_id, id.into()))
        })
        .collect();
    let root = parent_facts(&parent.facts, &sidecars);
    let mut unresolved: Vec<&Source> = sources.iter().collect();
    let depth = |s: &Source| s.meta.and_then(|m| m.spawn_depth).unwrap_or(1.0);
    unresolved.sort_by(|a, b| depth(a).total_cmp(&depth(b)));
    let mut owners: Vec<(String, ParentFacts)> = vec![];
    let mut progress = true;
    while progress {
        progress = false;
        for i in (0..unresolved.len()).rev() {
            let source = unresolved[i];
            let resolved = resolve_link(source, &root)
                .map(|link| (None, &root, link))
                .or_else(|| {
                    owners.iter().find_map(|(owner, facts)| {
                        resolve_link(source, facts).map(|link| (Some(owner.clone()), facts, link))
                    })
                });
            let Some((owner, facts, link)) = resolved else {
                continue;
            };
            observe_subagent(&mut out, source, facts, &link, owner, now);
            let own = parent_facts(&source.digest.facts, &sidecars);
            match owners.iter_mut().find(|(id, _)| *id == link) {
                Some(slot) => slot.1 = own,
                None => owners.push((link, own)),
            }
            unresolved.remove(i);
            progress = true;
        }
    }
    observe_workflows(&mut out, parent, workflows, now);
    out.launches = root.calls;
    out
}

fn observe_subagent(
    out: &mut Replay,
    source: &Source,
    parent: &ParentFacts,
    id: &str,
    owner: Option<String>,
    now: i64,
) {
    let (digest, call) = (source.digest, parent.calls.get(id));
    out.owned.extend(digest.tools.iter().cloned());
    let meta = |field: fn(&Meta) -> &Option<String>| source.meta.and_then(|m| field(m).clone());
    let title = truthy(
        call.and_then(|c| c.title.clone())
            .or_else(|| meta(|m| &m.agent_type)),
    );
    let description = truthy(
        call.and_then(|c| c.description.clone())
            .or_else(|| meta(|m| &m.description)),
    );
    let identity = Identity {
        title: title.clone(),
        description,
    };
    out.declare(id, digest.first, now, identity);
    if owner.is_some() {
        out.upsert(id, digest.first, now, |c| c.parent_subagent_id = owner);
    }
    let facts = Facts {
        title,
        model: digest.model.clone(),
        effort: digest.effort.clone(),
        total_tokens: digest.tokens,
    };
    let details = facts.model.is_some()
        || facts.effort.is_some()
        || facts.total_tokens.is_some_and(|t| t > 0.0);
    if let Some(label) = details.then(|| subtitle(&facts)).flatten() {
        out.upsert(id, digest.last, now, |c| c.subtitle = Some(label));
    }
    out.tasks.push(Task {
        task_id: source.agent_id.into(),
        id: id.into(),
        facts,
    });
    let own = digest.tail.status.or_else(|| {
        let finished = source.meta.and_then(|m| m.finished) == Some(true);
        (finished && matches!(digest.tail.handback, Some((_, true)))).then_some("completed")
    });
    if let Some(status) = parent.outcomes.get(id).copied().or(own) {
        out.upsert(id, digest.last, now, |c| c.status = status);
    }
}

fn observe_workflows(out: &mut Replay, parent: &Digest, workflows: &[Workflow], now: i64) {
    let calls: HashSet<&str> = parent
        .facts
        .iter()
        .filter_map(|f| match f {
            Fact::WorkflowCall(id) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let links: HashMap<&str, &str> = parent
        .facts
        .iter()
        .filter_map(|f| match f {
            Fact::WorkflowRun { run, call } if calls.contains(call.as_str()) => {
                Some((run.as_str(), call.as_str()))
            }
            _ => None,
        })
        .collect();
    let read = |s: &Option<String>| s.as_deref().map(trim).and_then(|s| truthy(Some(s.into())));
    for w in workflows {
        let Some(&id) = links.get(w.run_id.as_str()) else {
            continue;
        };
        let finished = w.timestamp.as_deref().and_then(js::date_parse);
        let identity = Identity {
            title: Some("Workflow".into()),
            description: w.description(),
        };
        out.declare(id, w.start_time.and_then(epoch), now, identity);
        let facts = Facts {
            title: Some("Workflow".into()),
            model: read(&w.default_model),
            effort: None,
            total_tokens: w.total_tokens,
        };
        if let Some(label) = subtitle(&facts) {
            out.upsert(id, finished, now, |c| c.subtitle = Some(label));
        }
        let status = w.outcome();
        out.upsert(id, finished, now, |c| c.status = status);
        out.runs.insert(id.into(), w.run_id.clone());
    }
}

impl Workflow {
    pub fn description(&self) -> Option<String> {
        [&self.summary, &self.workflow_name]
            .into_iter()
            .flatten()
            .find_map(|s| truthy(Some(trim(s).into())))
    }

    fn outcome(&self) -> &'static str {
        let status = self.status.as_deref().map(|s| trim(s).to_lowercase());
        match status.as_deref() {
            Some("completed") => "completed",
            Some("canceled" | "cancelled" | "killed" | "stopped") => "canceled",
            _ => "failed",
        }
    }

    pub fn finished_at(&self) -> Option<i64> {
        self.timestamp.as_deref().and_then(js::date_parse)
    }

    pub fn started_at(&self) -> Option<i64> {
        self.start_time.and_then(epoch)
    }
}

const MAX_WORKFLOW_RESULT: usize = 100_000;

pub fn workflow_result(result: &Value) -> Option<String> {
    let mut value = result;
    for _ in 0..8 {
        match value.as_object().map(Map::values) {
            Some(mut values) if values.len() == 1 => value = values.next()?,
            _ => break,
        }
    }
    let text = match value {
        Value::Null => return None,
        Value::String(s) => trim(s).to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js::number(n.as_f64()?),
        _ => format!(
            "```json\n{}\n```",
            serde_json::to_string_pretty(value).ok()?
        ),
    };
    if text.is_empty() {
        return None;
    }
    if text.encode_utf16().count() <= MAX_WORKFLOW_RESULT {
        return Some(text);
    }
    let head: Vec<u16> = text.encode_utf16().take(MAX_WORKFLOW_RESULT).collect();
    Some(format!("{}\n\n…", String::from_utf16_lossy(&head)))
}
