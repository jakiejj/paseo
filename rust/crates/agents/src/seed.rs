//! Fork, seed and handoff (V2-SPEC V1) and conversation rewind (V3).
//!
//! A seeded agent starts from another agent's transcript: the daemon reads
//! the source's timeline (along the cluster route when it lives on another
//! host), renders it to Markdown and sends it as an ACP embedded resource in
//! the new agent's first prompt, ahead of the user's text. The new agent gets
//! the transcript, not the provider's internal state.
//!
//! The rendered transcript waits in `agent_seeds` until a prompt carrying it
//! reaches the adapter, so a failed first start or a restart does not lose it.

use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::ids::now_ms;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, agent_ref, internal};
use paseo_protocol::types::{Agent, TimelineItem, TimelineKind, Workspace};
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{check_descendant, scoped};
use crate::providers::AgentsConfig;
use crate::runtime::{Agents, Route};

/// `[agents] seed_max_chars` default (about 50k tokens).
pub const DEFAULT_SEED_MAX_CHARS: usize = 200_000;
/// Tool output keeps this many lines from each end.
const TOOL_OUTPUT_LINES: usize = 20;
/// How many `seeded_from` links a transcript follows back.
const MAX_ANCESTORS: usize = 8;
/// `agent.timeline.page` size while reading a source.
const PAGE: u64 = 1000;
/// Room kept under the limit for the header and the earlier-items part.
const RESERVE: usize = 2_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeedMode {
    /// The transcript itself; over `seed_max_chars`, the newest items
    /// verbatim and a summary (or a notice) for the older ones.
    #[default]
    Full,
    /// A summary of the whole transcript (needs the LLM service).
    Summary,
}

/// `agent.create`'s `seed`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SeedParams {
    /// Source agent, `<host>/<agent id>` (a bare id means this host).
    pub agent: String,
    /// Last timeline rev to include; default the latest. The transcript
    /// holds every item up to the newest one whose `rev` is at most this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_to_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SeedMode>,
}

/// A rendered transcript ready to attach to a new agent.
#[derive(Debug, Clone)]
pub struct Seed {
    /// Host-qualified source agent.
    pub agent: String,
    pub rev: u64,
    pub mode: SeedMode,
    pub markdown: String,
}

/// `agent.timeline.get`'s `format`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimelineFormat {
    #[default]
    Json,
    /// The items rendered as a Markdown transcript (the seed renderer).
    Markdown,
}

/// `agent.timeline.get`'s result: items, or `{markdown}`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum TimelineGet {
    Items(Vec<TimelineItem>),
    Markdown { markdown: String },
}

// ------------------------------------------------------------- rendering

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A code fence longer than any backtick run in `body`.
fn fenced(body: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in body.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{body}\n{fence}")
}

/// The first and last [`TOOL_OUTPUT_LINES`] lines, with a marker between.
pub fn cut_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= 2 * TOOL_OUTPUT_LINES {
        return text.trim_end().to_string();
    }
    let omitted = lines.len() - 2 * TOOL_OUTPUT_LINES;
    let mut out = lines[..TOOL_OUTPUT_LINES].join("\n");
    out.push_str(&format!("\n… {omitted} lines omitted …\n"));
    out.push_str(&lines[lines.len() - TOOL_OUTPUT_LINES..].join("\n"));
    out
}

/// The text a tool call produced: its ACP `content` blocks, else `output`.
fn tool_output(data: &Value) -> String {
    let mut parts = vec![];
    for c in data
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match str_of(c, "type") {
            "content" => {
                let t = crate::timeline::content_text(c.get("content").unwrap_or(&Value::Null));
                if !t.is_empty() {
                    parts.push(t);
                }
            }
            "diff" => parts.push(format!("[diff of {}]", str_of(c, "path"))),
            _ => {}
        }
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    match data.get("output") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            // Common shapes: `{output}`, `{stdout, stderr}`, `{content}`.
            let fields: Vec<&str> = ["output", "stdout", "stderr", "content", "text"]
                .iter()
                .filter_map(|k| v.get(*k).and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .collect();
            if fields.is_empty() {
                v.to_string()
            } else {
                fields.join("\n")
            }
        }
    }
}

fn quote(text: &str) -> String {
    format!("> {}", text.trim_end().replace('\n', "\n> "))
}

/// One item as Markdown, or `None` for items a transcript leaves out
/// (thoughts, ordinary turn ends).
pub fn render_item(item: &TimelineItem) -> Option<String> {
    let d = &item.data;
    match item.kind {
        TimelineKind::UserMessage => {
            let who = match d.get("from_agent").and_then(Value::as_str) {
                Some(from) => format!("### User (message from agent {from})"),
                None => "### User".to_string(),
            };
            Some(format!("{who}\n\n{}", str_of(d, "text")))
        }
        TimelineKind::AssistantMessage => Some(format!("### Assistant\n\n{}", str_of(d, "text"))),
        TimelineKind::Thought => None,
        TimelineKind::ToolCall => {
            let mut title = str_of(d, "title").trim().to_string();
            if title.is_empty() {
                title = [str_of(d, "tool_name"), str_of(d, "kind")]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or("tool")
                    .to_string();
            }
            let status = match str_of(d, "status") {
                "" => "pending",
                s => s,
            };
            let mut out = format!("- Tool: {} ({status})", first_line(&title));
            let output = tool_output(d);
            if !output.trim().is_empty() {
                out.push_str("\n\n");
                out.push_str(&fenced(&cut_lines(&output)));
            }
            Some(out)
        }
        TimelineKind::Plan => {
            let entries: Vec<String> = d
                .get("entries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|e| format!("  - [{}] {}", str_of(e, "status"), str_of(e, "content")))
                .collect();
            Some(format!("- Plan:\n{}", entries.join("\n")))
        }
        TimelineKind::Permission => {
            let answer = match str_of(d, "answer") {
                "" => "unanswered",
                a => a,
            };
            Some(format!(
                "- Permission asked: {} (answer: {answer})",
                first_line(str_of(d, "title"))
            ))
        }
        TimelineKind::System => Some(quote(str_of(d, "text"))),
        TimelineKind::Error => Some(format!("- Error: {}", first_line(str_of(d, "message")))),
        TimelineKind::TurnEnd => match str_of(d, "reason") {
            "" | "end_turn" => None,
            r => Some(format!("- Turn ended: {r}")),
        },
        TimelineKind::SeededFrom => Some(quote(&format!(
            "Continued from agent {} (rev {}, {})",
            str_of(d, "agent"),
            d.get("rev").and_then(Value::as_u64).unwrap_or_default(),
            str_of(d, "mode"),
        ))),
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or_default()
}

/// Items as one Markdown transcript, oldest first.
pub fn render(items: &[TimelineItem]) -> String {
    items
        .iter()
        .filter_map(render_item)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The longest suffix of `s` of at most `max` bytes, on a char boundary.
fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// The newest items that fit in `budget` characters, verbatim.
#[derive(Debug, PartialEq)]
pub struct Fitted {
    /// Rendered newest items, oldest first.
    pub recent: String,
    /// Rendered older items that did not fit, oldest first.
    pub older: Vec<String>,
    /// How many timeline items `older` stands for (including unrendered ones).
    pub older_items: usize,
}

/// Keep the newest items whose rendering fits in `budget` bytes; the rest
/// are `older`. A single newest item longer than the budget keeps its tail.
pub fn fit(items: &[TimelineItem], budget: usize) -> Fitted {
    let rendered: Vec<Option<String>> = items.iter().map(render_item).collect();
    let mut used = 0;
    let mut first_kept = items.len();
    for (i, r) in rendered.iter().enumerate().rev() {
        let len = r.as_ref().map_or(0, |s| s.len() + 2);
        if used + len > budget {
            break;
        }
        used += len;
        first_kept = i;
    }
    let mut recent: Vec<String> = rendered[first_kept..].iter().flatten().cloned().collect();
    let mut older_end = first_kept;
    if recent.is_empty()
        && let Some(i) = rendered.iter().rposition(Option::is_some)
    {
        // Nothing fits whole: the newest rendered item, cut from the front.
        let s = rendered[i].as_deref().unwrap_or_default();
        recent.push(format!("…{}", tail(s, budget.saturating_sub(4))));
        older_end = i;
    }
    Fitted {
        recent: recent.join("\n\n"),
        older: rendered[..older_end].iter().flatten().cloned().collect(),
        older_items: older_end,
    }
}

// ---------------------------------------------------------- reading a source

/// `(host, id)` of a possibly host-qualified agent id.
fn split_ref<'a>(ctx: &'a Ctx, r: &'a str) -> (&'a str, &'a str) {
    match r.split_once('/') {
        Some((h, id)) => (h, id),
        None => (ctx.host_id.as_str(), r),
    }
}

/// A source's items up to `up_to_rev`, oldest first, read newest first along
/// the cluster route until `budget` rendered bytes. Also returns how many
/// older items were not read, and the rev the transcript stands at.
async fn read_items(
    ctx: &Ctx,
    caller: &Caller,
    source: &str,
    up_to_rev: Option<u64>,
    budget: usize,
) -> ApiResult<(Vec<TimelineItem>, usize, u64)> {
    let (host, id) = split_ref(ctx, source);
    let mut out: Vec<TimelineItem> = vec![];
    let mut before: Option<u64> = None;
    let mut cut_found = up_to_rev.is_none();
    let mut latest = 0;
    let mut size = 0;
    loop {
        let mut p = json!({"id": id, "limit": PAGE});
        if let Some(b) = before {
            p["before"] = json!(b);
        }
        let page = if ctx.is_local_host(Some(host)) {
            ctx.call(caller, None, "agent.timeline.page", p).await?
        } else {
            Route::Timeline {
                caller: caller.clone(),
                host: host.into(),
                params: p,
            }
            .run(ctx)
            .await?
        };
        let items: Vec<TimelineItem> =
            serde_json::from_value(page["items"].clone()).map_err(internal)?;
        let has_more = page["has_more"].as_bool().unwrap_or(false);
        before = items.first().map(|i| i.index);
        for item in items.into_iter().rev() {
            let rev = item.rev.unwrap_or_default();
            latest = latest.max(rev);
            if !cut_found {
                // Everything newer than the newest item at or before the rev is dropped.
                if up_to_rev.is_some_and(|r| rev <= r) {
                    cut_found = true;
                } else {
                    continue;
                }
            }
            size += render_item(&item).map_or(0, |s| s.len() + 2);
            out.push(item);
        }
        if !has_more || size > budget || before.is_none() {
            break;
        }
    }
    if !cut_found {
        return Err(ApiError::bad_request(format!(
            "agent {source} has no timeline items at or before rev {}",
            up_to_rev.unwrap_or_default()
        )));
    }
    out.reverse();
    // Indexes are dense from 0: the first one read is the count left unread.
    let unread = out.first().map_or(0, |i| i.index as usize);
    Ok((out, unread, up_to_rev.unwrap_or(latest)))
}

/// [`read_items`], with the transcripts of the agents it was seeded from
/// (followed back through `seeded_from` items) in front, while they fit.
async fn read_with_ancestors(
    ctx: &Ctx,
    caller: &Caller,
    source: &str,
    up_to_rev: Option<u64>,
    budget: usize,
) -> ApiResult<(Vec<TimelineItem>, usize, u64)> {
    let (mut items, mut unread, rev) = read_items(ctx, caller, source, up_to_rev, budget).await?;
    for _ in 0..MAX_ANCESTORS {
        let Some(first) = items.first() else { break };
        if unread > 0 || first.kind != TimelineKind::SeededFrom {
            break;
        }
        let size: usize = items
            .iter()
            .filter_map(render_item)
            .map(|s| s.len() + 2)
            .sum();
        if size >= budget {
            break;
        }
        let parent = str_of(&first.data, "agent").to_string();
        let parent_rev = first.data.get("rev").and_then(Value::as_u64);
        match read_items(ctx, caller, &parent, parent_rev, budget - size).await {
            Ok((mut older, older_unread, _)) => {
                older.append(&mut items);
                items = older;
                unread = older_unread;
            }
            // Deleted, unreachable or out of scope: the link line stays.
            Err(e) => {
                tracing::debug!("seed: ancestor {parent}: {}", e.message);
                break;
            }
        }
    }
    Ok((items, unread, rev))
}

/// `agent`: run on that agent's provider when this host has no `[llm]` / Groq
/// key (see `Ctx::generate_json`); `None` skips the provider.
async fn summarize(
    ctx: &Ctx,
    agent: Option<&str>,
    transcript: &str,
    max: usize,
) -> ApiResult<String> {
    let schema = json!({"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]});
    let instructions = "Summarize this coding agent conversation so another agent can continue the work. \
        Keep the task, decisions made, files touched, commands run with their outcome, open problems and next steps. \
        Use Markdown. Be concise.";
    let v = ctx
        .generate_json(agent, instructions, tail(transcript, max), schema)
        .await?;
    let s = v
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if s.is_empty() {
        return Err(ApiError::unavailable("the LLM returned an empty summary"));
    }
    Ok(tail(s, max).to_string())
}

fn max_chars(ctx: &Ctx) -> usize {
    let cfg: AgentsConfig = ctx.config.section("agents").unwrap_or_default();
    cfg.seed_max_chars
        .unwrap_or(DEFAULT_SEED_MAX_CHARS)
        .max(RESERVE * 2)
}

/// Read and render a source's transcript for [`attach`].
pub async fn build(ctx: &Ctx, caller: &Caller, p: SeedParams) -> ApiResult<Seed> {
    let source = p.agent.trim();
    if source.is_empty() {
        return Err(ApiError::bad_request("seed.agent is empty"));
    }
    let (host, id) = split_ref(ctx, source);
    let source = agent_ref(host, id);
    let mode = p.mode.unwrap_or_default();
    let max = max_chars(ctx);
    if mode == SeedMode::Summary && !ctx.can_generate(Some(source.as_str())) {
        return Err(ApiError::unavailable(
            "seed mode summary needs an LLM ([llm], a Groq key, or the agent's provider); use mode full",
        ));
    }
    let (items, unread, rev) =
        read_with_ancestors(ctx, caller, &source, p.up_to_rev, 2 * max).await?;
    let budget = max - RESERVE;
    let fitted = fit(&items, budget);
    let older_items = fitted.older_items + unread;
    let dropped_notice =
        |n: usize| format!("_{n} earlier timeline item(s) were left out to fit the size limit._");
    let mut doc = format!(
        "# Transcript of agent {source}\n\nThe conversation of another Paseo agent up to its timeline rev {rev}, given to you as context. Continue the work from where it ends; the user's message follows.\n\n"
    );
    match mode {
        SeedMode::Full => {
            if older_items > 0 {
                // Best effort, so no provider session: only a configured LLM or a peer's.
                let summary = if ctx.can_generate(None) {
                    summarize(ctx, None, &fitted.older.join("\n\n"), budget / 4)
                        .await
                        .inspect_err(|e| tracing::warn!("seed summary failed: {}", e.message))
                        .ok()
                } else {
                    None
                };
                match summary {
                    Some(s) => doc.push_str(&format!(
                        "## Summary of the {older_items} earlier timeline item(s)\n\n{s}\n\n"
                    )),
                    None => doc.push_str(&format!("{}\n\n", dropped_notice(older_items))),
                }
            }
            doc.push_str("## Conversation\n\n");
            doc.push_str(&fitted.recent);
        }
        SeedMode::Summary => {
            let mut input = String::new();
            if older_items > 0 {
                input.push_str(&dropped_notice(older_items));
                input.push_str("\n\n");
            }
            input.push_str(&fitted.recent);
            let s = summarize(ctx, Some(source.as_str()), &input, budget).await?;
            doc.push_str("## Summary\n\n");
            doc.push_str(&s);
        }
    }
    doc.push('\n');
    Ok(Seed {
        agent: source,
        rev,
        mode,
        markdown: doc,
    })
}

/// An agent's own transcript for the provider it moves to
/// (`agent.provider.switch`), with what it holds for the switch marker.
#[derive(Debug, Clone)]
pub struct SwitchSeed {
    pub seed: Seed,
    /// Timeline items the transcript carries verbatim.
    pub included_items: usize,
    /// Older items were left out to fit `seed_max_chars`.
    pub truncated: bool,
    pub budget_chars: usize,
}

/// Render agent `agent_id`'s own timeline (with the agents it was seeded
/// from) for the provider it moves to. `None` when there is nothing to
/// carry. No summary: the switch should not wait on an LLM.
pub async fn build_for_switch(
    ctx: &Ctx,
    agent_id: &str,
    from: &str,
) -> ApiResult<Option<SwitchSeed>> {
    let from = from.to_string();
    own_transcript(ctx, agent_id, move |rev| {
        format!(
            "# Transcript of this conversation\n\nThis conversation ran on another agent provider ({from}) until now, up to its timeline rev {rev}; you take it over from here. Continue the work from where it ends; the user's message follows.\n\n"
        )
    })
    .await
}

/// The transcript a rewound agent's next session starts from: the rows that
/// were left (retired rows are not read). `None` when none is left.
pub async fn build_for_rewind(ctx: &Ctx, agent_id: &str) -> ApiResult<Option<SwitchSeed>> {
    own_transcript(ctx, agent_id, |rev| {
        format!(
            "# Transcript of this conversation\n\nThis conversation was rewound to its timeline rev {rev}: the messages after it are gone, and the provider session that held them with them. Continue from where it ends; the user's message follows.\n\n"
        )
    })
    .await
}

/// The agent's active timeline with the agents it was seeded from, rendered
/// under `intro(rev)`, the newest items verbatim within the size limit.
async fn own_transcript(
    ctx: &Ctx,
    agent_id: &str,
    intro: impl FnOnce(u64) -> String,
) -> ApiResult<Option<SwitchSeed>> {
    let source = agent_ref(&ctx.host_id, agent_id);
    let max = max_chars(ctx);
    let (items, unread, rev) =
        read_with_ancestors(ctx, &Caller::Internal, &source, None, 2 * max).await?;
    let budget = max - RESERVE;
    let fitted = fit(&items, budget);
    if fitted.recent.is_empty() {
        return Ok(None);
    }
    let older_items = fitted.older_items + unread;
    let mut doc = intro(rev);
    if older_items > 0 {
        doc.push_str(&format!(
            "_{older_items} earlier timeline item(s) were left out to fit the size limit._\n\n"
        ));
    }
    doc.push_str("## Conversation\n\n");
    doc.push_str(&fitted.recent);
    doc.push('\n');
    Ok(Some(SwitchSeed {
        included_items: items.len() - fitted.older_items,
        truncated: older_items > 0,
        budget_chars: budget,
        seed: Seed {
            agent: source,
            rev,
            mode: SeedMode::Full,
            markdown: doc,
        },
    }))
}

// ------------------------------------------------------ the pending seed

pub fn init_schema(c: &rusqlite::Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_seeds (
            agent_id TEXT PRIMARY KEY,
            uri TEXT NOT NULL,
            markdown TEXT NOT NULL,
            created_at INTEGER NOT NULL);",
    )
}

/// Keep `seed` for agent `agent_id`'s next prompt, replacing one still waiting.
pub async fn store_pending(ctx: &Ctx, agent_id: &str, seed: &Seed) -> ApiResult<()> {
    let uri = format!("paseo://agent/{}/transcript?rev={}", seed.agent, seed.rev);
    let (id, md) = (agent_id.to_string(), seed.markdown.clone());
    ctx.db
        .call(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO agent_seeds (agent_id, uri, markdown, created_at) VALUES (?1,?2,?3,?4)",
                params![id, uri, md, now_ms()],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

/// The prompt block carrying the agent's waiting transcript, if any: an
/// embedded resource, or a text block when the adapter does not take them.
pub async fn pending_block(ctx: &Ctx, agent_id: &str, embedded: bool) -> Option<Value> {
    let id = agent_id.to_string();
    let row = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT uri, markdown FROM agent_seeds WHERE agent_id=?1",
                params![id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?)
        })
        .await
        .inspect_err(|e| tracing::warn!("reading the seed of {agent_id}: {e}"))
        .ok()??;
    let (uri, md) = row;
    Some(if embedded {
        json!({"type": "resource", "resource": {"uri": uri, "mimeType": "text/markdown", "text": md}})
    } else {
        json!({"type": "text", "text": format!("<transcript uri=\"{uri}\">\n{md}\n</transcript>")})
    })
}

/// Whether a transcript waits for the agent's next prompt.
pub async fn pending(ctx: &Ctx, agent_id: &str) -> bool {
    let id = agent_id.to_string();
    ctx.db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_seeds WHERE agent_id=?1)",
                params![id],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .await
        .unwrap_or(false)
}

/// The transcript reached the adapter: forget it.
pub async fn sent(ctx: &Ctx, agent_id: &str) {
    let id = agent_id.to_string();
    if let Err(e) = ctx
        .db
        .call(move |c| {
            c.execute("DELETE FROM agent_seeds WHERE agent_id=?1", params![id])?;
            Ok(())
        })
        .await
    {
        tracing::warn!("dropping the seed of {agent_id}: {e}");
    }
}

// --------------------------------------------------- fork, handoff, rewind

#[derive(Deserialize, JsonSchema)]
struct ForkParams {
    id: String,
    /// Last timeline rev to carry over; default the latest.
    #[serde(default)]
    at_rev: Option<u64>,
    /// Default the source's provider.
    #[serde(default)]
    provider: Option<String>,
    /// Default the source's model (when the provider stays the same).
    #[serde(default)]
    model: Option<String>,
    /// Start in a new workspace on top of the source workspace's working
    /// copy (`@`), with its files: the fork carries the source's work.
    #[serde(default)]
    worktree: Option<bool>,
    #[serde(default)]
    mode: Option<SeedMode>,
    /// The new agent's permission mode, by the rules of `agent.create`'s `mode`. Default the
    /// source's (when the provider stays the same).
    #[serde(default)]
    agent_mode: Option<String>,
    /// Sent after the transcript as the first prompt.
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize, JsonSchema, Default)]
struct HandoffTo {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    /// The new agent's permission mode, by the rules of `agent.create`'s `mode`. Default the
    /// source's (when the provider stays the same).
    #[serde(default)]
    agent_mode: Option<String>,
    /// Cluster host to start the new agent on; default this host.
    #[serde(default)]
    host: Option<String>,
    /// Workspace on `host`; default the source's (required for another host).
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct HandoffParams {
    id: String,
    #[serde(default)]
    to: HandoffTo,
    #[serde(default)]
    mode: Option<SeedMode>,
    #[serde(default)]
    prompt: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct RewindIdParams {
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct RewindParams {
    id: String,
    /// Last timeline rev the conversation keeps; the rows after it retire.
    rev: u64,
    /// Also restore the workspace's files to the agent's last turn checkpoint
    /// at or before `rev` (a workspace-scope `jj.op.restore`).
    #[serde(default)]
    files: bool,
}

/// `agent.rewind.undo`'s result.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RewindUndone {
    pub agent: Agent,
    /// Child agents the rewind archived, now back in the listing.
    pub restored_agents: Vec<String>,
}

/// `agent.rewind`'s result.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RewindResult {
    /// The same agent. Its provider session restarts on the transcript left.
    pub agent: Agent,
    /// Timeline rows that left the conversation.
    pub retired_items: usize,
    /// Child agents the retired rows spawned; they are archived.
    pub retired_agents: Vec<String>,
    /// With `files`: the restore's `before` operation. Restoring it undoes the restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_before_op: Option<String>,
}

#[derive(Deserialize)]
struct TurnCheckpoint {
    #[serde(default)]
    op_id: Option<String>,
}

/// Restore `agent`'s workspace files to its last turn checkpoint at or before
/// `rev`. Returns the restore's `before` operation id: restoring it undoes
/// this.
pub(crate) async fn restore_turn_files(
    ctx: &Ctx,
    workspace_id: &str,
    agent_id: &str,
    rev: u64,
) -> ApiResult<String> {
    let found: TurnCheckpoint = ctx
        .call_internal(
            "jj.op.turn_checkpoint",
            json!({"workspace_id": workspace_id, "agent_id": agent_id, "rev": rev}),
        )
        .await?;
    let op_id = found.op_id.ok_or_else(|| {
        ApiError::failed_precondition(format!(
            "no turn of this agent ended at or before rev {rev}, so there are no files to restore"
        ))
    })?;
    let restored: Value = ctx
        .call_internal(
            "jj.op.restore",
            json!({"workspace_id": workspace_id, "op_id": op_id}),
        )
        .await?;
    Ok(restored["before"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

struct NewFrom<'a> {
    source: &'a Agent,
    host: Option<&'a str>,
    workspace_id: String,
    provider: Option<String>,
    model: Option<String>,
    up_to_rev: Option<u64>,
    mode: Option<SeedMode>,
    agent_mode: Option<String>,
    prompt: Option<String>,
    title: String,
}

/// `agent.create` (on `host`) seeded from `source`, with its provider,
/// model, mode and parent as defaults. Goes through `agent.create` so its
/// scope and mode rules apply to the caller.
async fn create_from(
    ctx: &Ctx,
    agents: &Agents,
    caller: &Caller,
    n: NewFrom<'_>,
) -> ApiResult<Agent> {
    let src = n.source;
    let provider = n.provider.unwrap_or_else(|| src.provider.clone());
    let same = provider == src.provider;
    let mut p = json!({
        "workspace_id": n.workspace_id,
        "provider": provider,
        "title": n.title,
        "seed": SeedParams {
            agent: agent_ref(&ctx.host_id, &src.id),
            up_to_rev: n.up_to_rev,
            mode: n.mode,
        },
    });
    if let Some(m) = n.model.or_else(|| src.model.clone().filter(|_| same)) {
        p["model"] = json!(m);
    }
    // The session options the source asked for (thinking level, ...) carry over on the same
    // provider; another provider's option ids mean nothing to it. `mode` travels as its own param.
    if same {
        let mut options = agents.launch_options(&src.id).await?;
        options.remove("mode");
        if !options.is_empty() {
            p["options"] = json!(options);
        }
    }
    // Without one, agents' children get the caller's mode from `agent.create` itself.
    let source_mode = || src.mode.clone().filter(|_| same && !caller.is_agent());
    if let Some(mode) = n.agent_mode.or_else(source_mode) {
        p["mode"] = json!(mode);
    }
    if let Some(parent) = &src.parent {
        p["parent"] = json!(parent);
    }
    if let Some(t) = n.prompt.filter(|t| !t.trim().is_empty()) {
        p["prompt"] = json!(t);
    }
    let v = match n.host {
        Some(host) if !ctx.is_local_host(Some(host)) => {
            Route::Handoff {
                caller: caller.clone(),
                host: host.into(),
                params: p,
            }
            .run(ctx)
            .await?
        }
        _ => ctx.call(caller, None, "agent.create", p).await?,
    };
    serde_json::from_value(v).map_err(internal)
}

pub fn register(reg: &mut Registry, agents: Arc<Agents>) {
    let a = agents.clone();
    reg.method(
        "agent.fork",
        MethodOpts::agent(
            "Start a new agent from this agent's transcript up to a rev, in the same workspace or a new jj workspace on top of its working copy",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: ForkParams| {
            let a = a.clone();
            async move {
                let src = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                let workspace_id = if p.worktree.unwrap_or(false) {
                    let ws = req.ctx.workspace(&src.workspace_id).await?;
                    let jj = req
                        .ctx
                        .services
                        .get::<crate::jj::JjAgents>()
                        .ok_or_else(|| ApiError::internal("paseo-agents: init was not called"))?;
                    let base = jj.fork_base(&ws).await?;
                    let v = Route::ForkWorkspace {
                        caller: req.caller.clone(),
                        project_id: ws.project_id,
                        base,
                        workspace: ws.id,
                    }
                    .run(&req.ctx)
                    .await?;
                    serde_json::from_value::<Workspace>(v).map_err(internal)?.id
                } else {
                    src.workspace_id.clone()
                };
                let title = p
                    .title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| format!("{} (fork)", src.title));
                create_from(
                    &req.ctx,
                    &a,
                    &req.caller,
                    NewFrom {
                        source: &src,
                        host: None,
                        workspace_id,
                        provider: p.provider,
                        model: p.model,
                        up_to_rev: p.at_rev,
                        mode: p.mode,
                        agent_mode: p.agent_mode,
                        prompt: p.prompt,
                        title,
                    },
                )
                .await
            }
        },
    );

    let a = agents.clone();
    reg.method(
        "agent.handoff",
        MethodOpts::agent(
            "Continue this agent's work in a new agent (another provider, model or host): fork at the latest rev, then archive the source",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: HandoffParams| {
            let a = a.clone();
            async move {
                let src = scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                if src.archived {
                    return Err(ApiError::conflict("agent is archived"));
                }
                let host = p
                    .to
                    .host
                    .filter(|h| !h.is_empty() && *h != req.ctx.host_id);
                let workspace_id = match (&host, p.to.workspace_id) {
                    (_, Some(ws)) => ws,
                    (None, None) => src.workspace_id.clone(),
                    (Some(h), None) => {
                        return Err(ApiError::bad_request(format!(
                            "to.workspace_id is required to hand off to host {h}"
                        )));
                    }
                };
                let new = create_from(
                    &req.ctx,
                    &a,
                    &req.caller,
                    NewFrom {
                        source: &src,
                        host: host.as_deref(),
                        workspace_id,
                        provider: p.to.provider,
                        model: p.to.model,
                        up_to_rev: None,
                        mode: p.mode,
                        agent_mode: p.to.agent_mode,
                        prompt: p.prompt,
                        title: src.title.clone(),
                    },
                )
                .await?;
                let target = agent_ref(host.as_deref().unwrap_or(&req.ctx.host_id), &new.id);
                a.record_handoff(&src.id, &target).await?;
                Ok(new)
            }
        },
    );

    let a = agents;
    let a2 = a.clone();
    reg.method(
        "agent.rewind.undo",
        MethodOpts::agent(
            "Undo the latest rewind of this agent: its rows come back, the provider session it started from resumes. Refused once a turn has run after the rewind",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: RewindIdParams| {
            let a = a2.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.undo_rewind(&p.id).await
            }
        },
    );
    reg.method(
        "agent.rewind",
        MethodOpts::agent(
            "Rewind the conversation in place: the rows after `rev` leave the timeline (they stay stored), the child agents they spawned are archived, and the provider session restarts from the transcript that is left. Same agent, same id. With `files`, first restore the workspace's files to the agent's last turn checkpoint at or before `rev`",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: RewindParams| {
            let a = a.clone();
            async move {
                scoped(&req.ctx, &a, &req.caller, &p.id).await?;
                check_descendant(&req.ctx, &req.caller, &p.id).await?;
                a.rewind(&p.id, p.rev, p.files).await
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(index: u64, kind: TimelineKind, data: Value) -> TimelineItem {
        TimelineItem {
            id: format!("i{index}"),
            agent_id: "agt_1".into(),
            index,
            kind,
            data,
            done: true,
            created_at: 0,
            rev: Some(index + 1),
        }
    }

    fn user(i: u64, t: &str) -> TimelineItem {
        item(i, TimelineKind::UserMessage, json!({"text": t}))
    }

    #[test]
    fn renders_messages_verbatim_and_tools_on_one_line() {
        let items = vec![
            user(0, "fix the *bug*\nplease"),
            item(1, TimelineKind::Thought, json!({"text": "hmm"})),
            item(
                2,
                TimelineKind::ToolCall,
                json!({"title": "Read src/main.rs\nextra", "status": "completed", "kind": "read"}),
            ),
            item(
                3,
                TimelineKind::ToolCall,
                json!({"title": "", "kind": "execute", "status": "failed", "output": {"stdout": "ok\n"}}),
            ),
            item(4, TimelineKind::AssistantMessage, json!({"text": "Done."})),
            item(5, TimelineKind::TurnEnd, json!({"reason": "end_turn"})),
            item(6, TimelineKind::TurnEnd, json!({"reason": "cancelled"})),
        ];
        let md = render(&items);
        assert_eq!(
            md,
            "### User\n\nfix the *bug*\nplease\n\n\
             - Tool: Read src/main.rs (completed)\n\n\
             - Tool: execute (failed)\n\n```\nok\n```\n\n\
             ### Assistant\n\nDone.\n\n\
             - Turn ended: cancelled"
        );
    }

    #[test]
    fn tool_output_keeps_first_and_last_twenty_lines() {
        let out: Vec<String> = (1..=100).map(|i| format!("line {i}")).collect();
        let it = item(
            0,
            TimelineKind::ToolCall,
            json!({"title": "Run tests", "status": "completed",
                   "content": [{"type": "content", "content": {"type": "text", "text": out.join("\n")}}]}),
        );
        let md = render_item(&it).unwrap_or_default();
        assert!(md.starts_with("- Tool: Run tests (completed)\n\n```\nline 1\n"));
        assert!(md.contains("line 20\n… 60 lines omitted …\nline 81\n"));
        assert!(md.ends_with("line 100\n```"));
        assert!(!md.contains("line 21\n"));
        // Exactly 40 lines stay whole.
        assert_eq!(cut_lines(&out[..40].join("\n")), out[..40].join("\n"));
    }

    #[test]
    fn fences_outgrow_backticks_in_output() {
        let it = item(
            0,
            TimelineKind::ToolCall,
            json!({"title": "cat", "status": "completed", "output": "a ```` b"}),
        );
        assert_eq!(
            render_item(&it).unwrap_or_default(),
            "- Tool: cat (completed)\n\n`````\na ```` b\n`````"
        );
    }

    #[test]
    fn fit_keeps_the_newest_items_under_the_limit() {
        let items: Vec<TimelineItem> = (0..10).map(|i| user(i, &"x".repeat(90))).collect();
        // Each renders to 100 bytes, plus 2 for the separator.
        let f = fit(&items, 350);
        assert_eq!(f.older_items, 7);
        assert_eq!(f.older.len(), 7);
        assert_eq!(f.recent.matches("### User").count(), 3);
        assert!(f.recent.len() <= 350);
        // Everything fits.
        let f = fit(&items, 10_000);
        assert_eq!(f.older_items, 0);
        assert!(f.older.is_empty());
        assert_eq!(f.recent, render(&items));
    }

    #[test]
    fn fit_cuts_one_oversized_newest_item() {
        let items = vec![user(0, "old"), user(1, &format!("head{}", "y".repeat(500)))];
        let f = fit(&items, 100);
        assert_eq!(f.older_items, 1);
        assert!(f.recent.starts_with('…'));
        assert!(f.recent.ends_with('y'));
        assert!(f.recent.len() <= 100);
        assert!(!f.recent.contains("head"));
    }

    #[test]
    fn fit_counts_unrendered_items_as_older() {
        let items = vec![
            user(0, &"a".repeat(200)),
            item(1, TimelineKind::Thought, json!({"text": "t"})),
            user(2, "new"),
        ];
        let f = fit(&items, 50);
        // The thought renders to nothing, so it fits; the first item does not.
        assert_eq!(f.older_items, 1);
        assert_eq!(f.recent, "### User\n\nnew");
    }

    #[test]
    fn tail_respects_char_boundaries() {
        assert_eq!(tail("héllo", 4), "llo");
        assert_eq!(tail("abc", 10), "abc");
    }
}
