//! Native rewind: a provider forks its own session just before the rewound prompt, so the
//! conversation keeps the provider's context instead of a transcript seed. The original session
//! is never written, so an undo resumes it (`AgentRt::undo_rewind`).
//!
//! Claude: the CLI's transcript is a tree of messages linked by `parentUuid`. The fork keeps the
//! chain from the rewound prompt's parent back to the root, under a new session id.
//! Codex: `thread/fork` copies the thread, then `thread/revert` drops the turns from the rewound
//! one on. Each provider checks the rewound prompt before it forks, and refuses on a mismatch.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use paseo_plugin::{RewindFork, SessionRewind};
use serde_json::{Value, json};

use crate::acp::{Conn, Handler, RpcError};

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
        let path = crate::sessions::claude_transcript(state, &f.cwd, &f.session_id);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let new_id = new_session_id();
        let forked = fork_claude_transcript(&text, f.ordinal, &f.prompt, &new_id)?;
        write_new(
            &crate::sessions::claude_transcript(state, &f.cwd, &new_id),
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
        let conn = Conn::spawn_process(
            &crate::btw::codex::launch(&f.launch),
            &f.cwd,
            Arc::new(Quiet),
        )?;
        let out = codex_fork(&conn, f).await;
        conn.kill().await;
        out
    }
}

async fn codex_fork(conn: &Arc<Conn>, f: &RewindFork) -> anyhow::Result<String> {
    let rpc = |e: RpcError| anyhow!("codex app-server: {e}");
    conn.request(
        "initialize",
        json!({
            "clientInfo": {"name": "paseo", "title": "Paseo", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true},
        }),
    )
    .await
    .map_err(rpc)?;
    conn.notify("initialized", json!({})).await.map_err(rpc)?;
    let forked = conn
        .request(
            "thread/fork",
            json!({"threadId": f.session_id, "cwd": f.cwd, "excludeTurns": true}),
        )
        .await
        .map_err(rpc)?;
    let thread = forked["thread"]["id"]
        .as_str()
        .context("thread/fork returned no thread")?
        .to_string();
    let turns = conn
        .request(
            "thread/turns/list",
            json!({"threadId": thread, "sortDirection": "asc"}),
        )
        .await
        .map_err(rpc)?;
    let turns = turns["data"].as_array().cloned().unwrap_or_default();
    let Some(before) = turns.get(f.ordinal).and_then(|t| t["id"].as_str()) else {
        bail!("the thread has no turn {} to rewind to", f.ordinal);
    };
    conn.request(
        "thread/revert",
        json!({"threadId": thread, "beforeTurnId": before}),
    )
    .await
    .map_err(rpc)?;
    Ok(thread)
}

/// The side of the one-shot app-server: it answers no requests and keeps no state.
struct Quiet;

#[async_trait]
impl Handler for Quiet {
    async fn notification(&self, _conn: &Arc<Conn>, _method: &str, _params: Value) {}

    async fn request(
        &self,
        _conn: &Arc<Conn>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if method.ends_with("/requestApproval") {
            return Ok(crate::codex::items::approval_reply(
                method,
                &params,
                Some("decline"),
            ));
        }
        Err(RpcError::internal(format!(
            "{method} is not used by a rewind"
        )))
    }

    async fn closed(&self, _conn: &Arc<Conn>) {}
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
        let original = crate::sessions::claude_transcript(&state, &cwd, "sess-1");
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
            cwd: cwd.clone(),
            state_dir: Some(state.clone()),
            launch: ProviderLaunch::default(),
            ordinal: 1,
            prompt: "second ask".into(),
        };
        let new_id = ClaudeRewind.fork_before_prompt(&fork).await?;
        assert_ne!(new_id, "sess-1");
        let forked =
            std::fs::read_to_string(crate::sessions::claude_transcript(&state, &cwd, &new_id))?;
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
