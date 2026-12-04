//! Slash commands: what an agent's session offers after `/` (commands,
//! skills, custom prompts). Adapters report them in ACP
//! `available_commands_update`; the latest list of each agent is kept in
//! `agent_commands` with the provider and directory it came from, so a
//! draft (no agent yet) gets the list a session of that provider last
//! reported, in the same directory when there is one.

use paseo_core::{ApiResult, Ctx, internal};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SlashCommand {
    /// Without the leading `/`.
    pub name: String,
    pub description: String,
    /// The adapter's hint for the text after the command, empty for none.
    #[serde(default)]
    pub argument_hint: String,
    /// `skill` for a skill, else `command`.
    pub kind: String,
}

pub(crate) fn init_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_commands (
            agent_id TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            cwd TEXT NOT NULL,
            json TEXT NOT NULL,
            updated_at INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS agent_commands_provider ON agent_commands(provider, updated_at);",
    )?;
    Ok(())
}

/// The commands of an `available_commands_update`'s `availableCommands`.
/// A skill is marked by its `SKILL.md` path in `_meta` (claude-agent-acp
/// puts it under `jetbrains.air.skillPath`).
pub fn parse(available: &Value) -> Vec<SlashCommand> {
    let mut out: Vec<SlashCommand> = Vec::new();
    for c in available.as_array().into_iter().flatten() {
        let Some(name) = c["name"].as_str().map(|n| n.trim_start_matches('/')) else {
            continue;
        };
        if name.is_empty() || out.iter().any(|o| o.name == name) {
            continue;
        }
        let skill = c["_meta"]["jetbrains"]["air"]["skillPath"].is_string()
            || c["_meta"]["kind"] == "skill";
        out.push(SlashCommand {
            name: name.to_string(),
            description: c["description"].as_str().unwrap_or_default().to_string(),
            argument_hint: c["input"]["hint"].as_str().unwrap_or_default().to_string(),
            kind: if skill { "skill" } else { "command" }.to_string(),
        });
    }
    out
}

pub async fn save(
    ctx: &Ctx,
    agent_id: &str,
    provider: &str,
    cwd: &str,
    commands: &[SlashCommand],
) -> ApiResult<()> {
    let json = serde_json::to_string(commands).map_err(internal)?;
    let (id, provider, cwd) = (agent_id.to_string(), provider.to_string(), cwd.to_string());
    ctx.db
        .call(move |c| {
            c.execute(
                "INSERT INTO agent_commands (agent_id, provider, cwd, json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(agent_id) DO UPDATE SET provider=?2, cwd=?3, json=?4, updated_at=?5",
                params![id, provider, cwd, json, paseo_core::ids::now_ms()],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)
}

/// The agent's last reported list, if a session of its current `provider`
/// has reported one (an agent switched to another provider has not yet).
pub async fn of_agent(
    ctx: &Ctx,
    agent_id: &str,
    provider: &str,
) -> ApiResult<Option<Vec<SlashCommand>>> {
    let (id, provider) = (agent_id.to_string(), provider.to_string());
    let json: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT json FROM agent_commands WHERE agent_id=?1 AND provider=?2",
                params![id, provider],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

/// The list a session of `provider` reported last: in `cwd` when one did,
/// else in any directory. Empty when none has.
const DRAFT_LIST: &str = "SELECT json FROM agent_commands WHERE provider=?1
     ORDER BY (cwd=?2) DESC, updated_at DESC LIMIT 1";

pub async fn of_provider(ctx: &Ctx, provider: &str, cwd: &str) -> ApiResult<Vec<SlashCommand>> {
    let (provider, cwd) = (provider.to_string(), cwd.to_string());
    let json: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row(DRAFT_LIST, params![provider, cwd], |r| r.get(0))
                    .optional()?,
            )
        })
        .await
        .map_err(internal)?;
    Ok(json
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default())
}

pub fn delete(c: &Connection, agent_id: &str) -> anyhow::Result<()> {
    c.execute("DELETE FROM agent_commands WHERE agent_id=?1", [agent_id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_commands_and_skills() {
        let list = parse(&json!([
            {"name": "compact", "description": "Compact the conversation"},
            {"name": "review", "description": "Review a PR", "input": {"hint": "<pr>"}},
            {"name": "paseo", "description": "Paseo reference",
             "_meta": {"jetbrains": {"air": {"skillPath": "/h/.claude/skills/paseo/SKILL.md"}}}},
            {"name": "compact", "description": "duplicate"},
            {"description": "no name"},
        ]));
        assert_eq!(
            list,
            vec![
                SlashCommand {
                    name: "compact".into(),
                    description: "Compact the conversation".into(),
                    argument_hint: String::new(),
                    kind: "command".into(),
                },
                SlashCommand {
                    name: "review".into(),
                    description: "Review a PR".into(),
                    argument_hint: "<pr>".into(),
                    kind: "command".into(),
                },
                SlashCommand {
                    name: "paseo".into(),
                    description: "Paseo reference".into(),
                    argument_hint: String::new(),
                    kind: "skill".into(),
                },
            ]
        );
    }

    #[test]
    fn draft_list_prefers_the_same_directory() -> anyhow::Result<()> {
        let c = Connection::open_in_memory()?;
        init_schema(&c)?;
        let row = |id: &str, provider: &str, cwd: &str, name: &str, at: i64| {
            c.execute(
                "INSERT INTO agent_commands VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    provider,
                    cwd,
                    format!(r#"[{{"name":"{name}","description":"","kind":"command"}}]"#),
                    at
                ],
            )
        };
        row("a1", "claude", "/p", "in-p", 1)?;
        row("a2", "claude", "/q", "newer-q", 2)?;
        row("a3", "codex", "/p", "codex", 3)?;
        let pick = |cwd: &str| -> anyhow::Result<String> {
            Ok(c.query_row(DRAFT_LIST, params!["claude", cwd], |r| r.get(0))?)
        };
        assert!(pick("/p")?.contains("in-p"));
        assert!(pick("/elsewhere")?.contains("newer-q"));
        delete(&c, "a1")?;
        assert!(pick("/p")?.contains("newer-q"));
        Ok(())
    }
}
