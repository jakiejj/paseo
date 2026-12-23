//! Native rewind: a provider forks its own session just before the rewound prompt, so the
//! conversation keeps the provider's context instead of a transcript seed. The original session
//! is never written, so an undo resumes it (`AgentRt::undo_rewind`).
//!
//! Claude: the CLI's transcript is a tree of messages linked by `parentUuid`. The fork keeps the
//! chain from the rewound prompt's parent back to the root, under a new session id.
//! Codex: locate the user message in paged history and fork before its containing turn.
//! Each provider checks the rewound prompt before it forks, and refuses on a mismatch.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use paseo_plugin::{RewindFork, SessionRewind};
use paseo_protocol::types::{TimelineItem, TimelineKind};
use serde_json::{Value, json};

use paseo_provider::acp::{Conn, RpcError};

/// One prompt as the provider got it: the `user_message` rows of a group sent together
/// (`data.batch`), or a single row. As TS agent-timeline.ts `providerGroups`.
#[derive(Debug)]
pub(crate) struct ProviderPrompt<'a>(Vec<&'a TimelineItem>);

/// The provider prompts behind a timeline's rows, in order. A row without `data.batch`, as every
/// row was before groups were recorded, is a prompt of its own.
pub(crate) fn provider_prompts(items: &[TimelineItem]) -> Vec<ProviderPrompt<'_>> {
    let mut prompts: Vec<ProviderPrompt> = Vec::new();
    for row in items.iter().filter(|i| i.kind == TimelineKind::UserMessage) {
        let batch = row.data["batch"].as_str();
        match prompts.last_mut() {
            Some(p) if batch.is_some() && p.0[0].data["batch"].as_str() == batch => p.0.push(row),
            _ => prompts.push(ProviderPrompt(vec![row])),
        }
    }
    prompts
}

/// `rev`, or just before the group it cuts through.
pub(crate) fn whole_prompt_cut(prompts: &[ProviderPrompt], rev: u64) -> u64 {
    prompts
        .iter()
        .find(|p| p.first_rev() <= rev && p.0.iter().any(|r| r.rev.unwrap_or_default() > rev))
        .map_or(rev, |p| p.first_rev().saturating_sub(1))
}

impl ProviderPrompt<'_> {
    pub(crate) fn first_rev(&self) -> u64 {
        self.0[0].rev.unwrap_or_default()
    }

    /// The text the provider's history holds, joined as `Prompt::blocks` sends a group: one block
    /// of paragraphs, or with images a text block per message, which history readers join by line.
    pub(crate) fn text(&self) -> String {
        let images = self.0.iter().any(|r| r.data["images"].is_number());
        let texts: Vec<&str> = self
            .0
            .iter()
            .map(|r| r.data["text"].as_str().unwrap_or_default())
            .collect();
        texts.join(if images { "\n" } else { "\n\n" })
    }
}

/// The text of a prompt line of a Claude transcript: a user message with text, not a tool result
/// and not a sub-agent's.
fn prompt_text(line: &Value) -> Option<String> {
    if line["type"] != "user" || line["isSidechain"] == true {
        return None;
    }
    match &line["message"]["content"] {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// The transcript of a fork of `text` before its `ordinal`-th prompt, as session `new_id`.
/// Refused unless that prompt's text is `prompt`.
pub(crate) fn fork_claude_transcript(
    text: &str,
    ordinal: usize,
    prompt: &str,
    new_id: &str,
) -> anyhow::Result<String> {
    let lines: Vec<(&str, Value)> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok().map(|v| (l, v)))
        .collect();
    let anchor = lines
        .iter()
        .filter(|(_, v)| prompt_text(v).is_some())
        .nth(ordinal)
        .map(|(_, v)| v.clone())
        .context("the transcript has no such prompt")?;
    anyhow::ensure!(
        prompt_text(&anchor).as_deref().map(str::trim) == Some(prompt.trim()),
        "the transcript's prompt {ordinal} is not the rewound one"
    );
    let parent_of: HashMap<&str, Option<&str>> = lines
        .iter()
        .filter_map(|(_, v)| Some((v["uuid"].as_str()?, v["parentUuid"].as_str())))
        .collect();
    let mut chain: HashSet<&str> = HashSet::new();
    let mut cur = anchor["parentUuid"].as_str();
    while let Some(u) = cur {
        if !chain.insert(u) {
            break;
        }
        cur = parent_of.get(u).copied().flatten();
    }
    let mut out = String::new();
    for (_, v) in &lines {
        let mut v = v.clone();
        match v["uuid"].as_str() {
            Some(u) if !chain.contains(u) => continue,
            _ => {}
        }
        if v.get("sessionId").is_some() {
            v["sessionId"] = json!(new_id);
        }
        out.push_str(&serde_json::to_string(&v)?);
        out.push('\n');
    }
    Ok(out)
}

fn new_session_id() -> String {
    let b: [u8; 16] = rand::random();
    let mut b = b;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub(crate) struct ClaudeRewind;

#[async_trait]
impl SessionRewind for ClaudeRewind {
    async fn fork_before_prompt(&self, f: &RewindFork) -> anyhow::Result<String> {
        let state = f
            .state_dir
            .as_deref()
            .context("no Claude state directory")?;
        let path = paseo_claude::sessions::claude_transcript(state, &f.cwd, &f.session_id);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let new_id = new_session_id();
        let forked = fork_claude_transcript(&text, f.ordinal, &f.prompt, &new_id)?;
        write_new(
            &paseo_claude::sessions::claude_transcript(state, &f.cwd, &new_id),
            &forked,
        )?;
        Ok(new_id)
    }
}

fn write_new(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

pub(crate) struct CodexRewind;

#[async_trait]
impl SessionRewind for CodexRewind {
    async fn fork_before_prompt(&self, f: &RewindFork) -> anyhow::Result<String> {
        paseo_codex::codex::one_shot(&f.launch, &f.cwd, |conn| async move {
            codex_fork(&conn, f).await
        })
        .await
    }
}

async fn codex_fork(conn: &Conn, f: &RewindFork) -> anyhow::Result<String> {
    let rpc = |e: RpcError| anyhow!("codex app-server: {e}");
    let before = codex_target(conn, f).await?;
    let model = f
        .model
        .as_deref()
        .map(|m| paseo_codex::codex::items::split_model_choice(m).0);
    // Match revertCodexConversation: no writes to the parent, no rollback
    // on the copy. A full fork followed by revert is not a supported RPC.
    let forked = conn
        .request(
            "thread/fork",
            json!({
                "threadId":f.session_id, "beforeTurnId":before, "cwd":f.cwd,
                "model": model, "excludeTurns":true,"persistExtendedHistory":true,
            }),
        )
        .await
        .map_err(rpc)?;
    forked["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != f.session_id)
        .map(str::to_owned)
        .context("thread/fork returned no new thread")
}

// A steer can add another user message to an existing turn. Count messages,
// not turns, and reject a stale ordinal rather than cutting the wrong thread.
async fn codex_target(conn: &Conn, f: &RewindFork) -> anyhow::Result<String> {
    let mut query =
        json!({"threadId":f.session_id,"sortDirection":"asc","itemsView":"full","limit":32});
    let mut seen = HashSet::new();
    let mut ordinal = 0;
    loop {
        let page = conn
            .request("thread/turns/list", query.clone())
            .await
            .map_err(|e| anyhow!("codex history: {e}"))?;
        for turn in page["data"].as_array().context("missing turns")? {
            for item in turn["items"].as_array().context("missing turn items")? {
                if item["type"] != "userMessage" {
                    continue;
                }
                if ordinal == f.ordinal {
                    let text = item["content"]
                        .as_array()
                        .context("missing user content")?
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if text != f.prompt {
                        bail!("Codex history differs at prompt {ordinal}");
                    }
                    return turn["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .context("missing Codex turn id");
                }
                ordinal += 1;
            }
        }
        let Some(cursor) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
            bail!("the thread has no prompt {} to rewind to", f.ordinal);
        };
        if !seen.insert(cursor.to_owned()) {
            bail!("repeated Codex history cursor");
        }
        query["cursor"] = json!(cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_plugin::{ProviderLaunch, RewindFork};

    fn line(uuid: &str, parent: Option<&str>, kind: &str, content: Value) -> String {
        json!({"type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": "old",
               "message": {"role": kind, "content": content}})
        .to_string()
    }

    fn row(rev: u64, data: Value) -> TimelineItem {
        serde_json::from_value(
            json!({"id": format!("i{rev}"), "agent_id": "a", "index": rev,
            "kind": "user_message", "data": data, "done": true, "created_at": 1, "rev": rev}),
        )
        .expect("a timeline item")
    }

    #[test]
    fn a_group_is_one_prompt_and_old_rows_are_one_each() {
        let items = [
            row(1, json!({"text": "old"})),
            row(2, json!({"text": "old"})),
            row(4, json!({"text": "a", "batch": "p1"})),
            row(5, json!({"text": "b", "batch": "p1"})),
            row(7, json!({"text": "c", "batch": "p2"})),
            row(8, json!({"text": "d", "batch": "p2", "images": 1})),
        ];
        let prompts = provider_prompts(&items);
        let seen: Vec<_> = prompts.iter().map(|p| (p.first_rev(), p.text())).collect();
        assert_eq!(
            seen,
            [
                (1, "old".into()),
                (2, "old".into()),
                (4, "a\n\nb".into()),
                (7, "c\nd".into())
            ]
        );
        for (rev, cut) in [(1, 1), (3, 3), (4, 3), (5, 5), (6, 6), (7, 6), (9, 9)] {
            assert_eq!(whole_prompt_cut(&prompts, rev), cut, "rev {rev}");
        }
    }

    #[test]
    fn keeps_the_chain_before_the_rewound_prompt_under_the_new_id() -> anyhow::Result<()> {
        let text = [
            line("p1", None, "user", json!("first ask")),
            line(
                "a1",
                Some("p1"),
                "assistant",
                json!([{"type":"text","text":"Echo"}]),
            ),
            line("p2", Some("a1"), "user", json!("second ask")),
            line(
                "a2",
                Some("p2"),
                "assistant",
                json!([{"type":"text","text":"Echo 2"}]),
            ),
            // A tool result is not a prompt; it is on the second prompt's branch.
            line(
                "t1",
                Some("a2"),
                "user",
                json!([{"type":"tool_result","content":"x"}]),
            ),
        ]
        .join("\n");
        // Rewind to before the second prompt: its parent a1 and p1 are kept.
        let out = fork_claude_transcript(&text, 1, "second ask", "new-id")?;
        let kept: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let uuids: Vec<&str> = kept.iter().filter_map(|v| v["uuid"].as_str()).collect();
        assert_eq!(uuids, ["p1", "a1"]);
        assert!(kept.iter().all(|v| v["sessionId"] == "new-id"));
        // The original text is untouched.
        assert!(text.contains("\"sessionId\":\"old\""));
        Ok(())
    }

    #[test]
    fn refuses_a_prompt_that_is_not_the_rewound_one() {
        let text = line("p1", None, "user", json!("first ask"));
        assert!(fork_claude_transcript(&text, 0, "something else", "n").is_err());
        assert!(fork_claude_transcript(&text, 3, "first ask", "n").is_err());
    }

    #[tokio::test]
    async fn claude_fork_writes_a_new_transcript_and_leaves_the_original() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (state, cwd) = (dir.path().join("claude"), dir.path().join("repo"));
        std::fs::create_dir_all(&cwd)?;
        let original = paseo_claude::sessions::claude_transcript(&state, &cwd, "sess-1");
        std::fs::create_dir_all(original.parent().unwrap_or(&cwd))?;
        let text = [
            line("p1", None, "user", json!("first ask")),
            line(
                "a1",
                Some("p1"),
                "assistant",
                json!([{"type":"text","text":"Echo"}]),
            ),
            line("p2", Some("a1"), "user", json!("second ask")),
        ]
        .join(
            "
",
        );
        std::fs::write(
            &original,
            format!(
                "{text}
"
            ),
        )?;
        let fork = RewindFork {
            session_id: "sess-1".into(),
            model: None,
            cwd: cwd.clone(),
            state_dir: Some(state.clone()),
            launch: ProviderLaunch::default(),
            ordinal: 1,
            prompt: "second ask".into(),
        };
        let new_id = ClaudeRewind.fork_before_prompt(&fork).await?;
        assert_ne!(new_id, "sess-1");
        let forked = std::fs::read_to_string(paseo_claude::sessions::claude_transcript(
            &state, &cwd, &new_id,
        ))?;
        assert!(
            forked.contains("first ask") && !forked.contains("second ask"),
            "{forked}"
        );
        assert_eq!(
            std::fs::read_to_string(&original)?,
            format!(
                "{text}
"
            ),
            "the original is untouched"
        );
        Ok(())
    }

    #[test]
    fn new_ids_are_uuids() {
        let id = new_session_id();
        assert_eq!(id.len(), 36);
        assert_eq!(id.as_bytes()[14], b'4');
    }
}
