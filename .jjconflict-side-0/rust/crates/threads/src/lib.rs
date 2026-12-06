//! `paseo-threads`: shared threads (V2). A thread is a message list that the
//! user and several agents post into; each agent keeps its own conversation
//! and the thread is where they coordinate.
//!
//! A thread lives on the host that created it. Its id is host-qualified
//! (`<host>/thr_…`); a call naming another host's thread is forwarded along
//! the cluster route with the caller unchanged, so that host applies the
//! membership and scope rules.

mod api;
mod mentions;
mod store;

use paseo_core::{Ctx, Registry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use api::{THREAD_TOPIC, THREADS_TOPIC};
pub use store::MIGRATIONS;

pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    store::init_schema(ctx)?;
    api::register(reg);
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Thread {
    /// Host-qualified: `<host>/thr_…`.
    pub id: String,
    pub title: String,
    /// Workspace on the thread's host, when the thread belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// `user`, an agent ref (`<host>/agt_…`), or `daemon`.
    pub created_by: String,
    pub archived: bool,
    pub created_at: i64,
    pub members: Vec<Member>,
    /// Seq of the newest post (0 when there is none).
    pub last_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Member {
    /// Host-qualified agent ref.
    pub agent: String,
    /// The agent's title when it joined; `@name` mentions match it.
    pub name: String,
    pub joined_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKind {
    User,
    Agent,
    System,
}

impl AuthorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthorKind::User => "user",
            AuthorKind::Agent => "agent",
            AuthorKind::System => "system",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "user" => AuthorKind::User,
            "agent" => AuthorKind::Agent,
            _ => AuthorKind::System,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Post {
    /// `seq` as a string (the collection key on topic `thread`).
    pub id: String,
    /// Host-qualified thread id.
    pub thread: String,
    /// 1, 2, 3, … per thread.
    pub seq: u64,
    pub author_kind: AuthorKind,
    /// `user`, an agent ref, or `daemon`.
    pub author_id: String,
    pub author_name: String,
    pub text: String,
    /// Resolved mentions: `user` and agent refs.
    pub mentions: Vec<String>,
    pub created_at: i64,
}
