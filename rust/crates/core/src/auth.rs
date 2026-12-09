//! Tokens (D6). Client tokens: per device, full access. Agent tokens: one per
//! agent, scoped to its workspace. Only sha256 hashes are stored.
//!
//! Client tokens are replicated across the cluster by `paseo-cluster`, which
//! calls [`Auth::import_client`] / [`Auth::export_clients`]. Every local issue
//! or revoke emits `token.changed` on the event bus so replication sees tokens
//! made from Rust code as well as from the `token.*` methods.
//!
//! Revocation cuts live connections: a connection holds [`Auth::watch`] for
//! the token it authenticated with, and every revoke path (`revoke`,
//! `revoke_agent`, a replicated revocation through `import_client`) fires it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::db::Db;
use crate::events::Events;
use crate::ids::{new_id, now_ms, secret};
use crate::registry::Caller;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct TokenInfo {
    pub id: String,
    pub name: String,
    /// `client` or `agent`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

/// A client token as replicated between hosts (hash only, never the secret).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ClientTokenRecord {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    /// Host that issued it. `cluster.remove_host` revokes every token the
    /// removed host issued. Unset on tokens from older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
}

#[derive(Clone)]
pub struct Auth {
    db: Db,
    host: String,
    events: Events,
    watches: Arc<Watches>,
    authority: Arc<std::sync::OnceLock<Arc<dyn AgentTokenAuthority>>>,
}

/// Where this host's agent tokens live when another process runs its agents
/// (the agent session holder): it issues and revokes them in its own store,
/// and answers for them here ([`Auth::delegate_agent_tokens`]).
#[async_trait::async_trait]
pub trait AgentTokenAuthority: Send + Sync {
    /// `(token id, caller)` for a token it issued and has not revoked.
    async fn verify(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>>;
    /// Whether the token with this id is still live.
    async fn is_active(&self, token_id: &str) -> anyhow::Result<bool>;
}

/// Token ids [`Auth::verify_id`] hands out for the authority's tokens.
const DELEGATED: &str = "delegated:";

/// One cancellation token per watched token id; revoking cancels and forgets it.
#[derive(Default)]
struct Watches(Mutex<HashMap<String, CancellationToken>>);

impl Watches {
    fn cut(&self, ids: &[String]) {
        let mut m = crate::lock(&self.0);
        for id in ids {
            if let Some(c) = m.remove(id) {
                c.cancel();
            }
        }
    }
}

pub const TOKEN_CHANGED: &str = "token.changed";

/// Name prefix of the per-host tokens cluster links authenticate with
/// (`link:<host id>`). Such a token verifies as [`Caller::Peer`].
pub const LINK_TOKEN_PREFIX: &str = "link:";

/// `link:` names are reserved for [`Auth::issue_link`].
pub fn check_client_name(name: &str) -> anyhow::Result<()> {
    if name.starts_with(LINK_TOKEN_PREFIX) {
        anyhow::bail!("token names starting with {LINK_TOKEN_PREFIX:?} are reserved");
    }
    Ok(())
}

pub fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Table `tokens`: part of core's baseline step ([`crate::ctx::MIGRATIONS`]).
pub(crate) fn create_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tokens (
            id TEXT PRIMARY KEY,
            hash TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            agent_id TEXT,
            workspace_id TEXT,
            created_at INTEGER NOT NULL,
            revoked_at INTEGER,
            issuer TEXT,
            expires_at INTEGER);",
    )?;
    Ok(())
}

impl Auth {
    pub fn open(db: &Db, host: &str, events: Events) -> anyhow::Result<Self> {
        db.migrate(&[&crate::ctx::MIGRATIONS])?;
        Ok(Self {
            db: db.clone(),
            host: host.into(),
            events,
            watches: Arc::default(),
            authority: Arc::default(),
        })
    }

    /// From now on agent tokens are `authority`'s: agent tokens in this
    /// database no longer verify (they predate the move), and a token this
    /// database does not know is asked there. Only an agent of this host
    /// comes back from it. Set once.
    pub fn delegate_agent_tokens(&self, authority: Arc<dyn AgentTokenAuthority>) {
        if self.authority.set(authority).is_err() {
            tracing::warn!("agent tokens were already delegated");
        }
    }

    /// A token that is cancelled when `token_id` is revoked. Every watcher of
    /// one token id shares it. Check [`Auth::is_active`] after taking the watch
    /// to close the race with a revoke that landed just before.
    pub fn watch(&self, token_id: &str) -> CancellationToken {
        crate::lock(&self.watches.0)
            .entry(token_id.to_string())
            .or_default()
            .clone()
    }

    /// Is the token with this id present and not revoked?
    pub async fn is_active(&self, token_id: &str) -> anyhow::Result<bool> {
        if let Some(id) = token_id.strip_prefix(DELEGATED) {
            return match self.authority.get() {
                Some(authority) => authority.is_active(id).await,
                None => Ok(false),
            };
        }
        let id = token_id.to_string();
        self.db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT 1 FROM tokens WHERE id=?1 AND revoked_at IS NULL",
                    [id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
            })
            .await
    }

    /// New client token. Returns `(info, secret)`; the secret is shown once.
    /// `link:` names are refused: only [`Auth::issue_link`] mints those.
    pub async fn issue_client(&self, name: &str) -> anyhow::Result<(TokenInfo, String)> {
        check_client_name(name)?;
        self.issue(name, "client", None, None, None).await
    }

    /// A client token that stops verifying after `ttl` and never replicates
    /// (the CLI's bootstrap token).
    pub async fn issue_client_expiring(
        &self,
        name: &str,
        ttl: std::time::Duration,
    ) -> anyhow::Result<(TokenInfo, String)> {
        check_client_name(name)?;
        let expires_at = now_ms().saturating_add(i64::try_from(ttl.as_millis())?);
        self.issue(name, "client", None, None, Some(expires_at))
            .await
    }

    /// The cluster's link token for `host` (`link:<host>`), which verifies as
    /// [`Caller::Peer`]. Only `paseo-cluster` calls this.
    pub async fn issue_link(&self, host: &str) -> anyhow::Result<(TokenInfo, String)> {
        self.issue(
            &format!("{LINK_TOKEN_PREFIX}{host}"),
            "client",
            None,
            None,
            None,
        )
        .await
    }

    pub async fn issue_agent(
        &self,
        name: &str,
        agent_id: &str,
        workspace_id: &str,
    ) -> anyhow::Result<(TokenInfo, String)> {
        self.issue(name, "agent", Some(agent_id), Some(workspace_id), None)
            .await
    }

    async fn issue(
        &self,
        name: &str,
        kind: &str,
        agent_id: Option<&str>,
        workspace_id: Option<&str>,
        expires_at: Option<i64>,
    ) -> anyhow::Result<(TokenInfo, String)> {
        let token = format!("psk_{}", secret(24));
        let info = TokenInfo {
            id: new_id("tok"),
            name: name.into(),
            kind: kind.into(),
            agent_id: agent_id.map(Into::into),
            workspace_id: workspace_id.map(Into::into),
            created_at: now_ms(),
            revoked_at: None,
        };
        let (i, h, issuer) = (info.clone(), hash(&token), self.host.clone());
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO tokens (id, hash, name, kind, agent_id, workspace_id, created_at, issuer, expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![i.id, h, i.name, i.kind, i.agent_id, i.workspace_id, i.created_at, issuer, expires_at],
                )?;
                Ok(())
            })
            .await?;
        tracing::info!(name = %info.name, kind, "token issued");
        // Agent and expiring tokens never leave this host, so only the
        // other client tokens need replicating.
        if kind == "client" && expires_at.is_none() {
            self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        }
        Ok((info, token))
    }

    /// Resolve a presented token to a caller.
    pub async fn verify(&self, token: &str) -> anyhow::Result<Option<Caller>> {
        Ok(self.verify_id(token).await?.map(|(_, c)| c))
    }

    /// Resolve a presented token to `(token id, caller)`. Connections keep the
    /// id to [`Auth::watch`] it.
    pub async fn verify_id(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        let local = self.verify_local(token).await?;
        let Some(authority) = self.authority.get() else {
            return Ok(local);
        };
        match local {
            Some((_, Caller::Agent { .. })) | None => {}
            found => return Ok(found),
        }
        Ok(match authority.verify(token).await? {
            Some((id, caller @ Caller::Agent { .. })) if matches!(&caller, Caller::Agent { host, .. } if *host == self.host) => {
                Some((format!("{DELEGATED}{id}"), caller))
            }
            Some((_, other)) => {
                tracing::warn!(
                    caller = other.name(),
                    "the agent token authority answered a non-agent caller"
                );
                None
            }
            None => None,
        })
    }

    async fn verify_local(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        let (h, now) = (hash(token), now_ms());
        let host = self.host.clone();
        self.db
            .call(move |c| {
                let row = c
                    .query_row(
                        "SELECT id, name, kind, agent_id, workspace_id FROM tokens
                         WHERE hash=?1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2)",
                        params![h, now],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        },
                    )
                    .optional()?;
                Ok(row.map(|(id, name, kind, agent_id, workspace_id)| {
                    let caller = match kind.as_str() {
                        "agent" => Caller::Agent {
                            name,
                            agent_id: agent_id.unwrap_or_default(),
                            workspace_id: workspace_id.unwrap_or_default(),
                            host,
                        },
                        _ => match name.strip_prefix(LINK_TOKEN_PREFIX) {
                            Some(peer) => Caller::Peer { host: peer.into() },
                            None => Caller::Client { name },
                        },
                    };
                    (id, caller)
                }))
            })
            .await
    }

    pub async fn list(&self) -> anyhow::Result<Vec<TokenInfo>> {
        self.db
            .call(|c| {
                let mut s = c.prepare(
                    "SELECT id, name, kind, agent_id, workspace_id, created_at, revoked_at FROM tokens ORDER BY created_at",
                )?;
                let rows = s.query_map([], |r| {
                    Ok(TokenInfo {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        kind: r.get(2)?,
                        agent_id: r.get(3)?,
                        workspace_id: r.get(4)?,
                        created_at: r.get(5)?,
                        revoked_at: r.get(6)?,
                    })
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// Revoke by id or name. Returns how many tokens were revoked. Live
    /// connections using them are cut.
    pub async fn revoke(&self, id_or_name: &str) -> anyhow::Result<usize> {
        let ids = self.revoke_where("(id=?1 OR name=?1)", id_or_name).await?;
        if !ids.is_empty() {
            self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        }
        Ok(ids.len())
    }

    /// Delete a short-lived token (one with an expiry; those never replicate,
    /// so no peer holds a row to tombstone). Returns whether one was deleted.
    /// Tokens without an expiry are refused: they replicate and need a revoke.
    pub async fn delete_expiring(&self, id: &str) -> anyhow::Result<bool> {
        let k = id.to_string();
        let n = self
            .db
            .call(move |c| {
                Ok(c.execute(
                    "DELETE FROM tokens WHERE id=?1 AND expires_at IS NOT NULL",
                    [k],
                )?)
            })
            .await?;
        self.watches.cut(&[id.to_string()]);
        Ok(n > 0)
    }

    /// Revoke every client token `host` issued (it was removed from the
    /// cluster). Returns how many. `link:` tokens are not the removed host's
    /// own: the member that accepted a join mints the joiner's, so another
    /// member's link token would die with the host it happened to join through.
    pub async fn revoke_issued_by(&self, host: &str) -> anyhow::Result<usize> {
        // `link:` is LINK_TOKEN_PREFIX; `revoke_where` takes a static condition.
        let ids = self
            .revoke_where("issuer=?1 AND name NOT LIKE 'link:%'", host)
            .await?;
        if !ids.is_empty() {
            self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        }
        Ok(ids.len())
    }

    /// Revoke every token belonging to an agent (agent archived or deleted).
    pub async fn revoke_agent(&self, agent_id: &str) -> anyhow::Result<()> {
        self.revoke_where("agent_id=?1", agent_id).await?;
        Ok(())
    }

    async fn revoke_where(&self, cond: &'static str, arg: &str) -> anyhow::Result<Vec<String>> {
        let k = arg.to_string();
        let rows = self
            .db
            .call(move |c| {
                let tx = c.transaction()?;
                let rows = {
                    let mut s = tx.prepare(&format!(
                        "SELECT id, name FROM tokens WHERE {cond} AND revoked_at IS NULL"
                    ))?;
                    s.query_map([&k], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
                };
                for (id, _) in &rows {
                    tx.execute(
                        "UPDATE tokens SET revoked_at=?2 WHERE id=?1",
                        params![id, now_ms()],
                    )?;
                }
                tx.commit()?;
                Ok(rows)
            })
            .await?;
        let ids: Vec<String> = rows
            .into_iter()
            .map(|(id, name)| {
                tracing::info!(name = %name, "token revoked");
                id
            })
            .collect();
        self.watches.cut(&ids);
        Ok(ids)
    }

    pub async fn export_clients(&self) -> anyhow::Result<Vec<ClientTokenRecord>> {
        self.db
            .call(|c| {
                let mut s = c.prepare(
                    "SELECT id, name, hash, created_at, revoked_at, issuer FROM tokens
                     WHERE kind='client' AND expires_at IS NULL",
                )?;
                let rows = s.query_map([], |r| {
                    Ok(ClientTokenRecord {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        hash: r.get(2)?,
                        created_at: r.get(3)?,
                        revoked_at: r.get(4)?,
                        issuer: r.get(5)?,
                    })
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// Insert or update a replicated client token. Revocation is permanent.
    /// A replicated revocation cuts live connections like a local one.
    pub async fn import_client(&self, rec: ClientTokenRecord) -> anyhow::Result<()> {
        if rec.revoked_at.is_some() {
            let id = rec.id.clone();
            self.import_row(rec).await?;
            self.watches.cut(&[id]);
            return Ok(());
        }
        self.import_row(rec).await
    }

    async fn import_row(&self, rec: ClientTokenRecord) -> anyhow::Result<()> {
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO tokens (id, hash, name, kind, created_at, revoked_at, issuer) VALUES (?1,?2,?3,'client',?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET revoked_at=COALESCE(tokens.revoked_at, excluded.revoked_at),
                       issuer=COALESCE(tokens.issuer, excluded.issuer)",
                    params![rec.id, rec.hash, rec.name, rec.created_at, rec.revoked_at, rec.issuer],
                )?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another store's auth, as the agent session holder keeps it.
    struct Elsewhere(Auth);

    #[async_trait::async_trait]
    impl AgentTokenAuthority for Elsewhere {
        async fn verify(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
            self.0.verify_id(token).await
        }
        async fn is_active(&self, token_id: &str) -> anyhow::Result<bool> {
            self.0.is_active(token_id).await
        }
    }

    #[tokio::test]
    async fn delegated_agent_tokens_verify_only_there() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let holder = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let foreign = Auth::open(&Db::open_in_memory()?, "h2", Events::default())?;
        let (_, client) = auth.issue_client("phone").await?;
        let (_, stale) = auth.issue_agent("agent:a", "a", "w").await?;
        let (_, live) = holder.issue_agent("agent:a", "a", "w").await?;
        let (_, holder_client) = holder.issue_client("smuggled").await?;
        let (_, other_host) = foreign.issue_agent("agent:b", "b", "w").await?;
        assert!(
            auth.verify(&live).await?.is_none(),
            "unknown before delegating"
        );
        assert!(auth.verify(&stale).await?.is_some());

        auth.delegate_agent_tokens(Arc::new(Elsewhere(holder.clone())));
        assert_eq!(
            auth.verify(&client).await?,
            Some(Caller::Client {
                name: "phone".into()
            })
        );
        assert!(
            auth.verify(&stale).await?.is_none(),
            "this store's agent tokens are stale"
        );
        let (id, caller) = auth
            .verify_id(&live)
            .await?
            .expect("the holder's agent token");
        assert!(
            matches!(&caller, Caller::Agent { agent_id, host, .. } if agent_id == "a" && host == "h1")
        );
        assert!(id.starts_with(DELEGATED));
        assert!(auth.is_active(&id).await?);
        // Only an agent of this host comes back.
        assert!(auth.verify(&holder_client).await?.is_none());
        let elsewhere = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        elsewhere.delegate_agent_tokens(Arc::new(Elsewhere(foreign)));
        assert!(
            elsewhere.verify(&other_host).await?.is_none(),
            "an agent of another host"
        );
        // Revoked there, gone here.
        holder.revoke_agent("a").await?;
        assert!(auth.verify(&live).await?.is_none());
        assert!(!auth.is_active(&id).await?);
        Ok(())
    }

    #[tokio::test]
    async fn delete_expiring_removes_only_short_lived_tokens() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let auth = Auth::open(&db, "h1", Events::default())?;
        let (boot, secret) = auth
            .issue_client_expiring("cli-bootstrap", std::time::Duration::from_secs(60))
            .await?;
        let (phone, _) = auth.issue_client("phone").await?;
        assert!(!auth.delete_expiring(&phone.id).await?);
        assert!(auth.delete_expiring(&boot.id).await?);
        assert!(auth.verify(&secret).await?.is_none());
        let names: Vec<_> = auth.list().await?.into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["phone".to_string()]);
        Ok(())
    }

    #[tokio::test]
    async fn issue_verify_revoke() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let events = Events::default();
        let mut rx = events.subscribe();
        let auth = Auth::open(&db, "h1", events)?;
        let (_, t) = auth.issue_client("phone").await?;
        assert_eq!(
            auth.verify(&t).await?,
            Some(Caller::Client {
                name: "phone".into()
            })
        );
        let (_, a) = auth.issue_agent("agent:x", "agt_1", "wks_1").await?;
        assert!(matches!(auth.verify(&a).await?, Some(Caller::Agent { .. })));
        assert_eq!(auth.revoke("phone").await?, 1);
        let mut changed = 0;
        while let Ok(e) = rx.try_recv() {
            changed += usize::from(e.kind == TOKEN_CHANGED);
        }
        assert_eq!(changed, 2, "one client issue and one revoke");
        assert_eq!(auth.verify(&t).await?, None);
        assert_eq!(auth.verify("nope").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn revocation_fires_watches_on_every_path() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let auth = Auth::open(&db, "h1", Events::default())?;

        let (info, t) = auth.issue_client("phone").await?;
        let (id, _) = auth.verify_id(&t).await?.expect("valid");
        assert_eq!(id, info.id);
        let w = auth.watch(&id);
        assert!(auth.is_active(&id).await?);
        assert!(!w.is_cancelled());
        auth.revoke("phone").await?;
        assert!(w.is_cancelled());
        assert!(!auth.is_active(&id).await?);

        let (ai, _) = auth.issue_agent("agent:x", "agt_1", "wks_1").await?;
        let w = auth.watch(&ai.id);
        auth.revoke_agent("agt_1").await?;
        assert!(w.is_cancelled());

        // A revocation replicated from another host.
        let (ci, _) = auth.issue_client("laptop").await?;
        let w = auth.watch(&ci.id);
        let mut rec = auth
            .export_clients()
            .await?
            .into_iter()
            .find(|r| r.id == ci.id)
            .expect("exported");
        rec.revoked_at = Some(now_ms());
        auth.import_client(rec).await?;
        assert!(w.is_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn link_tokens_are_peers() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let auth = Auth::open(&db, "h1", Events::default())?;
        let (_, t) = auth.issue_link("hst_b").await?;
        assert_eq!(
            auth.verify(&t).await?,
            Some(Caller::Peer {
                host: "hst_b".into()
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn link_names_are_reserved_outside_issue_link() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        assert!(auth.issue_client("link:hst_b").await.is_err());
        let ttl = std::time::Duration::from_secs(60);
        assert!(auth.issue_client_expiring("link:hst_b", ttl).await.is_err());
        assert!(auth.list().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn expiring_tokens_lapse_and_stay_local() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let (_, live) = auth
            .issue_client_expiring("boot", std::time::Duration::from_secs(600))
            .await?;
        assert!(auth.verify(&live).await?.is_some());
        let (_, dead) = auth
            .issue_client_expiring("old", std::time::Duration::ZERO)
            .await?;
        assert_eq!(auth.verify(&dead).await?, None, "expired");
        assert!(auth.export_clients().await?.is_empty(), "never replicated");
        Ok(())
    }

    #[tokio::test]
    async fn tokens_record_their_issuer() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let (_, mine) = auth.issue_client("phone").await?;
        let exported = auth.export_clients().await?;
        assert_eq!(exported[0].issuer.as_deref(), Some("h1"));
        let (_, theirs) = auth.issue_client("tmp").await?;
        let mut rec = auth
            .export_clients()
            .await?
            .into_iter()
            .find(|r| r.name == "tmp")
            .expect("exported");
        // The same token as if replicated from h2.
        auth.revoke("tmp").await?;
        rec.id = "tok_h2".into();
        rec.hash = hash("psk_h2");
        rec.issuer = Some("h2".into());
        auth.import_client(rec).await?;
        assert!(auth.verify("psk_h2").await?.is_some());
        assert_eq!(auth.revoke_issued_by("h2").await?, 1);
        assert_eq!(auth.verify("psk_h2").await?, None);
        assert!(auth.verify(&mine).await?.is_some(), "h1's tokens stay");
        // A link token h2 minted for another host when it accepted that
        // host's join belongs to that host and stays.
        let (_, link) = auth.issue_link("hst_3").await?;
        let mut rec = auth
            .export_clients()
            .await?
            .into_iter()
            .find(|r| r.name == "link:hst_3")
            .expect("exported");
        auth.revoke("link:hst_3").await?;
        rec.id = "tok_h2_link".into();
        rec.hash = hash("psk_h2_link");
        rec.issuer = Some("h2".into());
        auth.import_client(rec).await?;
        assert_eq!(auth.revoke_issued_by("h2").await?, 0);
        assert!(auth.verify("psk_h2_link").await?.is_some());
        assert_eq!(auth.verify(&link).await?, None);
        assert_eq!(auth.verify(&theirs).await?, None);
        Ok(())
    }
}
