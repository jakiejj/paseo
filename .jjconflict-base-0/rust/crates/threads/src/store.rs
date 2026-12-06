//! Tables: `threads`, `thread_posts` and `thread_members`. Ids here are
//! host-local (`thr_…`); [`crate::api`] qualifies them on the way out.

use paseo_core::changes::ChangeTx;
use paseo_core::db::Migrations;
use paseo_core::{ApiError, ApiResult, Ctx, internal};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{AuthorKind, Member, Post, Thread};

/// This crate's tables (W2): `threads`, `thread_posts`, `thread_members`. Append steps; never edit a released
/// one.
pub static MIGRATIONS: Migrations = Migrations {
    owner: "threads",
    steps: &[
        // 1: the v3.0 baseline.
        baseline,
    ],
};

pub fn init_schema(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])
}

fn baseline(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS threads (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace TEXT,
            created_by TEXT NOT NULL,
            archived INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS thread_posts (
            thread TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            seq INTEGER NOT NULL,
            author_kind TEXT NOT NULL,
            author_id TEXT NOT NULL,
            author_name TEXT NOT NULL,
            text TEXT NOT NULL,
            mentions TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (thread, seq));
         CREATE TABLE IF NOT EXISTS thread_members (
            thread TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            agent TEXT NOT NULL,
            name TEXT NOT NULL,
            joined_at INTEGER NOT NULL,
            PRIMARY KEY (thread, agent));",
    )?;
    Ok(())
}

/// A thread row without its members, qualified id or last seq.
#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub workspace: Option<String>,
    pub created_by: String,
    pub archived: bool,
    pub created_at: i64,
}

impl Row {
    pub fn into_thread(self, host: &str, members: Vec<Member>, last_seq: u64) -> Thread {
        Thread {
            id: paseo_core::agent_ref(host, &self.id),
            title: self.title,
            workspace: self.workspace,
            created_by: self.created_by,
            archived: self.archived,
            created_at: self.created_at,
            members,
            last_seq,
        }
    }
}

pub fn row(c: &Connection, id: &str) -> anyhow::Result<Option<Row>> {
    Ok(c.query_row(
        "SELECT id, title, workspace, created_by, archived, created_at FROM threads WHERE id=?1",
        [id],
        |r| {
            Ok(Row {
                id: r.get(0)?,
                title: r.get(1)?,
                workspace: r.get(2)?,
                created_by: r.get(3)?,
                archived: r.get::<_, i64>(4)? != 0,
                created_at: r.get(5)?,
            })
        },
    )
    .optional()?)
}

pub fn members(c: &Connection, id: &str) -> anyhow::Result<Vec<Member>> {
    let mut s = c.prepare(
        "SELECT agent, name, joined_at FROM thread_members WHERE thread=?1 ORDER BY joined_at, agent",
    )?;
    let rows = s.query_map([id], |r| {
        Ok(Member {
            agent: r.get(0)?,
            name: r.get(1)?,
            joined_at: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn last_seq(c: &Connection, id: &str) -> anyhow::Result<u64> {
    let n: i64 = c.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM thread_posts WHERE thread=?1",
        [id],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// The full thread, qualified with `host`.
pub fn thread(c: &Connection, host: &str, id: &str) -> anyhow::Result<Option<Thread>> {
    let Some(row) = row(c, id)? else {
        return Ok(None);
    };
    let members = members(c, id)?;
    let last = last_seq(c, id)?;
    Ok(Some(row.into_thread(host, members, last)))
}

pub async fn get(ctx: &Ctx, id: &str) -> ApiResult<Thread> {
    let (host, id2) = (ctx.host_id.clone(), id.to_string());
    ctx.db
        .call(move |c| thread(c, &host, &id2))
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found(format!("no thread {id}")))
}

pub async fn list(ctx: &Ctx, archived: bool) -> ApiResult<Vec<Thread>> {
    let host = ctx.host_id.clone();
    ctx.db
        .call(move |c| {
            let ids: Vec<String> = {
                let mut s = c.prepare(
                    "SELECT id FROM threads WHERE archived=?1 ORDER BY created_at DESC, id",
                )?;
                s.query_map([archived as i64], |r| r.get(0))?
                    .collect::<Result<_, _>>()?
            };
            let mut out = vec![];
            for id in ids {
                if let Some(t) = thread(c, &host, &id)? {
                    out.push(t);
                }
            }
            Ok(out)
        })
        .await
        .map_err(internal)
}

pub fn insert_thread(tx: &ChangeTx<'_>, row: &Row) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO threads (id, title, workspace, created_by, archived, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
        params![row.id, row.title, row.workspace, row.created_by, row.archived as i64, row.created_at],
    )?;
    Ok(())
}

/// Add a member (no-op when already one).
pub fn add_member(tx: &ChangeTx<'_>, thread: &str, m: &Member) -> anyhow::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO thread_members (thread, agent, name, joined_at) VALUES (?1,?2,?3,?4)",
        params![thread, m.agent, m.name, m.joined_at],
    )?;
    Ok(())
}

pub fn remove_member(tx: &ChangeTx<'_>, thread: &str, agent: &str) -> anyhow::Result<()> {
    tx.execute(
        "DELETE FROM thread_members WHERE thread=?1 AND agent=?2",
        params![thread, agent],
    )?;
    Ok(())
}

pub fn set_archived(tx: &ChangeTx<'_>, thread: &str, archived: bool) -> anyhow::Result<()> {
    tx.execute(
        "UPDATE threads SET archived=?2 WHERE id=?1",
        params![thread, archived as i64],
    )?;
    Ok(())
}

/// Append a post with the next seq. `post.seq` is ignored and set.
pub fn insert_post(tx: &ChangeTx<'_>, thread: &str, post: &mut Post) -> anyhow::Result<()> {
    post.seq = last_seq(tx, thread)? + 1;
    post.id = post.seq.to_string();
    tx.execute(
        "INSERT INTO thread_posts (thread, seq, author_kind, author_id, author_name, text, mentions, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            thread,
            post.seq as i64,
            post.author_kind.as_str(),
            post.author_id,
            post.author_name,
            post.text,
            serde_json::to_string(&post.mentions)?,
            post.created_at
        ],
    )?;
    Ok(())
}

/// Which posts to read.
pub enum Range {
    /// The first `limit` posts with `seq > after`.
    After(u64, usize),
    /// The latest `limit` posts.
    Latest(usize),
}

/// Posts of a thread, oldest first. `qualified` is the thread id put on each post.
pub fn posts(
    c: &Connection,
    thread: &str,
    qualified: &str,
    range: Range,
) -> anyhow::Result<Vec<Post>> {
    let (sql, a, limit) = match range {
        Range::After(after, limit) => (
            "SELECT seq, author_kind, author_id, author_name, text, mentions, created_at FROM thread_posts
             WHERE thread=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            after as i64,
            limit,
        ),
        Range::Latest(limit) => (
            "SELECT * FROM (SELECT seq, author_kind, author_id, author_name, text, mentions, created_at FROM thread_posts
             WHERE thread=?1 AND ?2=?2 ORDER BY seq DESC LIMIT ?3) ORDER BY seq",
            0,
            limit,
        ),
    };
    let mut s = c.prepare(sql)?;
    let rows = s.query_map(params![thread, a, limit as i64], |r| {
        let seq = r.get::<_, i64>(0)? as u64;
        let kind: String = r.get(1)?;
        let mentions: String = r.get(5)?;
        Ok(Post {
            id: seq.to_string(),
            thread: qualified.to_string(),
            seq,
            author_kind: AuthorKind::parse(&kind),
            author_id: r.get(2)?,
            author_name: r.get(3)?,
            text: r.get(4)?,
            mentions: serde_json::from_str(&mentions).unwrap_or_default(),
            created_at: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
