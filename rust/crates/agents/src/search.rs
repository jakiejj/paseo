//! Timeline search (V12): an FTS5 index over the text of user and assistant
//! messages and tool call titles, kept in sync with `timeline_items` by
//! triggers, so every write path (streaming checkpoints, imports, deletes)
//! updates it without knowing it exists. The bundled SQLite that rusqlite
//! builds (`features = ["bundled"]`) is compiled with `SQLITE_ENABLE_FTS5`.

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use rusqlite::{Connection, params};
use schemars::JsonSchema;
use serde::Serialize;

/// The text an item is found by: `NULL` (not indexed) for other kinds.
const ITEM_TEXT: &str = "CASE {r}.kind
        WHEN 'user_message' THEN json_extract({r}.data, '$.text')
        WHEN 'assistant_message' THEN json_extract({r}.data, '$.text')
        WHEN 'tool_call' THEN json_extract({r}.data, '$.title')
    END";

fn item_text(row: &str) -> String {
    ITEM_TEXT.replace("{r}", row)
}

/// Default and largest `limit` of `agent.search`.
pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 200;

/// Creates the index and its triggers; fills it from the existing rows the
/// first time (databases from builds before search).
pub fn init_schema(c: &Connection) -> anyhow::Result<()> {
    let existed: bool = c.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE name='timeline_fts'",
        [],
        |r| r.get(0),
    )?;
    // `rowid` is the `timeline_items` rowid; the text is a copy (snippets
    // need it), the rest is looked up through the rowid.
    c.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS timeline_fts USING fts5(
            text, tokenize = 'unicode61 remove_diacritics 2');
         CREATE TRIGGER IF NOT EXISTS timeline_fts_insert AFTER INSERT ON timeline_items
         WHEN ({new}) IS NOT NULL AND ({new}) != '' BEGIN
            INSERT INTO timeline_fts(rowid, text) VALUES (new.rowid, {new});
         END;
         CREATE TRIGGER IF NOT EXISTS timeline_fts_update AFTER UPDATE OF data, kind ON timeline_items BEGIN
            DELETE FROM timeline_fts WHERE rowid = old.rowid;
            INSERT INTO timeline_fts(rowid, text)
                SELECT new.rowid, {new} WHERE ({new}) IS NOT NULL AND ({new}) != '';
         END;
         CREATE TRIGGER IF NOT EXISTS timeline_fts_delete AFTER DELETE ON timeline_items BEGIN
            DELETE FROM timeline_fts WHERE rowid = old.rowid;
         END;",
        new = item_text("new"),
    ))?;
    if !existed {
        let t = item_text("timeline_items");
        c.execute_batch(&format!(
            "INSERT INTO timeline_fts(rowid, text)
                SELECT rowid, {t} FROM timeline_items WHERE ({t}) IS NOT NULL AND ({t}) != ''"
        ))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
pub struct SearchHit {
    pub agent_id: String,
    pub workspace_id: String,
    /// The agent's title.
    pub title: String,
    pub archived: bool,
    pub item_id: String,
    /// The item's timeline index (open the timeline there with `agent.timeline.page`).
    pub index: u64,
    /// `user_message`, `assistant_message` or `tool_call`.
    pub kind: String,
    /// The item's `rev`.
    pub rev: u64,
    /// The matching text around the hit, matches wrapped in `[` `]`, cut
    /// with `…`.
    pub snippet: String,
    /// Relevance: FTS5 bm25 negated, so higher is better and always > 0;
    /// hits come best first. The app merges hosts' hits by it. bm25 weighs
    /// terms by how rare they are in this host's index, so scores from
    /// different hosts are comparable in scale, not exactly.
    pub score: f64,
    pub created_at: i64,
}

/// A user's query as an FTS5 expression: each whitespace-separated word is
/// a quoted term (so `-`, `:` and quotes are text, not syntax), all must
/// match, and the last one also matches as a prefix (search as you type).
pub fn fts_query(query: &str) -> Option<String> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    let (last, rest) = words.split_last()?;
    let mut q = rest.join(" ");
    if !q.is_empty() {
        q.push(' ');
    }
    q.push_str(last);
    q.push('*');
    Some(q)
}

/// Hits for `query` on this host, best first.
pub async fn search(
    ctx: &Ctx,
    query: &str,
    workspace_id: Option<String>,
    archived: Option<bool>,
    limit: usize,
) -> ApiResult<Vec<SearchHit>> {
    let q = fts_query(query).ok_or_else(|| ApiError::bad_request("empty query"))?;
    ctx.db
        .call(move |c| {
            let mut s = c.prepare(
                "SELECT t.agent_id, a.workspace_id, json_extract(a.json, '$.title'), a.archived,
                        t.id, t.idx, t.kind, t.rev,
                        snippet(timeline_fts, 0, '[', ']', '…', 12), bm25(timeline_fts), t.created_at
                 FROM timeline_fts
                 JOIN timeline_items t ON t.rowid = timeline_fts.rowid
                 JOIN agents a ON a.id = t.agent_id
                 WHERE timeline_fts MATCH ?1
                   AND t.retired_by IS NULL
                   AND (?2 IS NULL OR a.workspace_id = ?2)
                   AND (?3 IS NULL OR a.archived = ?3)
                 ORDER BY bm25(timeline_fts), t.created_at DESC
                 LIMIT ?4",
            )?;
            let rows = s.query_map(params![q, workspace_id, archived, limit as i64], |r| {
                Ok(SearchHit {
                    agent_id: r.get(0)?,
                    workspace_id: r.get(1)?,
                    title: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    archived: r.get(3)?,
                    item_id: r.get(4)?,
                    index: r.get::<_, i64>(5)? as u64,
                    kind: r.get(6)?,
                    rev: r.get::<_, i64>(7)? as u64,
                    snippet: r.get(8)?,
                    score: -r.get::<_, f64>(9)?,
                    created_at: r.get(10)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use paseo_core::config::Config;
    use paseo_core::db::Db;
    use paseo_protocol::types::{Agent, AgentStatus, TimelineItem, TimelineKind};
    use serde_json::json;

    fn agent(id: &str, ws: &str) -> Agent {
        Agent {
            id: id.into(),
            workspace_id: ws.into(),
            provider: "claude".into(),
            title: format!("agent {id}"),
            status: AgentStatus::Idle,
            model: None,
            mode: None,
            parent: None,
            labels: Default::default(),
            open_tabs: vec![],
            capabilities: vec![],
            session_id: None,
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
        }
    }

    fn item(agent: &str, index: u64, kind: TimelineKind, data: serde_json::Value) -> TimelineItem {
        TimelineItem {
            id: format!("itm_{agent}_{index}"),
            agent_id: agent.into(),
            index,
            kind,
            data,
            done: true,
            created_at: index as i64,
            rev: Some(index + 1),
        }
    }

    #[test]
    fn quotes_words_and_prefixes_the_last() {
        assert_eq!(fts_query("  "), None);
        assert_eq!(fts_query("foo").as_deref(), Some("\"foo\"*"));
        assert_eq!(
            fts_query("a-b say\"x").as_deref(),
            Some("\"a-b\" \"say\"\"x\"*")
        );
    }

    #[tokio::test]
    async fn finds_text_with_snippets_and_follows_writes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        store::init_schema(&ctx)?;
        ctx.db.with(|c| {
            // Rows written before the index existed are backfilled.
            store::save_agent(c, &agent("agt_a", "wks_1"), false)?;
            store::save_items(
                c,
                &[item(
                    "agt_a",
                    0,
                    TimelineKind::UserMessage,
                    json!({"text": "please fix the flaky websocket reconnect test"}),
                )],
            )?;
            init_schema(c)?;
            store::save_agent(c, &agent("agt_b", "wks_2"), false)?;
            store::save_items(
                c,
                &[
                    item(
                        "agt_a",
                        1,
                        TimelineKind::AssistantMessage,
                        json!({"text": "The reconnect backoff was never reset."}),
                    ),
                    item(
                        "agt_b",
                        0,
                        TimelineKind::ToolCall,
                        json!({"title": "Read reconnect.rs", "kind": "read", "status": "completed"}),
                    ),
                    // Not indexed: thoughts and tool output.
                    item(
                        "agt_b",
                        1,
                        TimelineKind::Thought,
                        json!({"text": "reconnect reconnect reconnect"}),
                    ),
                ],
            )?;
            Ok(())
        })?;

        let hits = search(&ctx, "websocket reconn", None, None, 10).await?;
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!((h.agent_id.as_str(), h.index, h.rev), ("agt_a", 0, 1));
        assert_eq!(h.kind, "user_message");
        assert!(
            h.snippet.contains("[websocket") && h.snippet.contains("reconnect]"),
            "{}",
            h.snippet
        );
        assert!(h.score > 0.0);

        let all = search(&ctx, "reconnect", None, None, 10).await?;
        assert!(all.windows(2).all(|w| w[0].score >= w[1].score));
        let mut kinds: Vec<_> = all.iter().map(|h| h.kind.as_str()).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["assistant_message", "tool_call", "user_message"]);
        let ws2 = search(&ctx, "reconnect", Some("wks_2".into()), None, 10).await?;
        assert_eq!(ws2.len(), 1);
        assert_eq!(ws2[0].title, "agent agt_b");

        // An upsert (a streaming checkpoint) replaces the indexed text.
        ctx.db.with(|c| {
            store::save_items(
                c,
                &[item(
                    "agt_a",
                    1,
                    TimelineKind::AssistantMessage,
                    json!({"text": "Done: the backoff is reset on open."}),
                )],
            )
        })?;
        assert_eq!(search(&ctx, "reconnect", None, None, 10).await?.len(), 2);
        assert_eq!(search(&ctx, "backoff", None, None, 10).await?.len(), 1);

        // Deleting an agent's timeline (`agent.delete`) drops it from the index.
        ctx.db.with(|c| {
            c.execute("DELETE FROM timeline_items WHERE agent_id='agt_a'", [])?;
            Ok(())
        })?;
        let left = search(&ctx, "reconnect", None, None, 10).await?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].agent_id, "agt_b");
        assert!(search(&ctx, "   ", None, None, 10).await.is_err());
        Ok(())
    }
}
