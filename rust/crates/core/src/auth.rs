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
//! A delegated agent token is revoked in another process, so its watch asks
//! that process again every [`DELEGATED_RECHECK`] while a connection holds it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::access::invitations::{Grant, InviteRejected, claim};
use crate::db::Db;
use crate::events::Events;
use crate::ids::{new_id, now_ms, secret};
use crate::permissions::PermissionSet;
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
    /// The account the token belongs to. Unset on tokens from older builds,
    /// which import as [`OWNER_ACCOUNT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// An account as replicated between hosts (`account/<id>` in the cluster
/// record). The owner is seeded everywhere and never travels. Metadata and
/// avatars stay on the host that wrote them.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct AccountRecord {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub service: bool,
    pub permissions: PermissionSet,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

/// Emitted after a write to the accounts table, with `{"account_id": id}`
/// for a change made on this host and `{"account_id": id, "replicated":
/// true}` for one imported from the cluster record. `paseo-cluster`
/// replicates the first kind; the `access.accounts` topic refreshes on both.
pub const ACCOUNTS_CHANGED: &str = "access.accounts.changed";

/// Decides whether this host may add a non-owner account now. `paseo-cluster`
/// installs one ([`Auth::gate_accounts`]): older members cannot parse a
/// replicated account, so it refuses while one is live.
pub trait AccountGate: Send + Sync {
    /// `Err` names why not (the members to update).
    fn may_add_accounts(&self) -> Result<(), String>;
}

/// The account every host seeds and every client token belongs to until
/// accounts can be created. Matches the TS daemon's root account id.
pub const OWNER_ACCOUNT: &str = "owner";

/// [`OWNER_ACCOUNT`] as an owned string, for serde defaults.
pub fn owner_account() -> String {
    OWNER_ACCOUNT.into()
}

#[derive(Clone)]
pub struct Auth {
    db: Db,
    host: String,
    events: Events,
    watches: Arc<Watches>,
    authority: Arc<std::sync::OnceLock<Arc<dyn AgentTokenAuthority>>>,
    /// Tokens the authority said no to, so a bad token costs it one round trip.
    refused: Arc<Mutex<Refused>>,
    recheck: Duration,
    /// Account grants read so far; `None` for a revoked or unknown account.
    /// Every account write here clears it. Unused once accounts are delegated.
    accounts: Arc<Mutex<HashMap<String, Option<PermissionSet>>>>,
    accounts_from: Arc<std::sync::OnceLock<Arc<dyn AccountAuthority>>>,
    gate: Arc<std::sync::OnceLock<Arc<dyn AccountGate>>>,
    /// One token per account with forwarded subscriptions open on this
    /// host; [`Auth::account_changed`] fires and forgets it.
    account_watches: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Delegated agent tokens verified here, by the account they act for:
    /// [`Auth::account_changed`] cuts their connections as it does the
    /// account's own tokens, which this database does not hold.
    delegated_accounts: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    /// Run by [`Auth::account_changed`], in order ([`Auth::on_account_changed`]).
    account_hooks: Arc<Mutex<Vec<AccountHook>>>,
}

/// What an [`AccountHook`] hears: an account's grants changed or it was
/// revoked.
#[derive(Clone, Debug)]
pub struct AccountChange {
    pub account_id: String,
    /// What the account holds now; `None` once it is revoked or unknown.
    pub grants: Option<PermissionSet>,
    /// What it held before, when this host knows: `None` when no grant
    /// check read them since the last change.
    pub before: Option<PermissionSet>,
    /// Made on this host. `false` when it arrived through the cluster record,
    /// where the host that made it already acted for the whole cluster.
    pub local: bool,
}

impl AccountChange {
    /// Does the account still hold `p`?
    pub fn holds(&self, p: crate::permissions::Permission) -> bool {
        self.grants.is_some_and(|g| g.contains(p))
    }

    /// Did it hold `p` before the change, or might it have (unknown)?
    pub fn may_have_held(&self, p: crate::permissions::Permission) -> bool {
        self.before.is_none_or(|g| g.contains(p))
    }
}

/// Stops what an account started once it may no longer run it: terminals,
/// ET sessions, agent turns. Registered with [`Auth::on_account_changed`].
pub type AccountHook =
    Arc<dyn Fn(AccountChange) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// Where accounts live when this process is not the daemon that owns them
/// (the agent session holder): [`Auth::account_permissions`] asks it on
/// every check, because account changes are made and announced elsewhere.
#[async_trait::async_trait]
pub trait AccountAuthority: Send + Sync {
    /// The account's grants; `None` when it is revoked or unknown.
    async fn account_permissions(&self, account_id: &str) -> anyhow::Result<Option<PermissionSet>>;
}

/// The daemon's database at a path, read only: the accounts a process
/// beside the daemon checks callers against.
pub struct HostAccounts(pub std::path::PathBuf);

#[async_trait::async_trait]
impl AccountAuthority for HostAccounts {
    async fn account_permissions(&self, account_id: &str) -> anyhow::Result<Option<PermissionSet>> {
        let (path, id) = (self.0.clone(), account_id.to_string());
        let json = tokio::task::spawn_blocking(move || {
            crate::db::read_host(&path, |c| -> anyhow::Result<Option<String>> {
                // COMPAT(holder-accounts): added in the Phase 2 permissions
                // change, remove after 2027-03-01. A database restored from
                // before migration step 3 has no grants: only `owner` exists
                // there, and it holds everything.
                let graded = c
                    .prepare(
                        "SELECT 1 FROM pragma_table_info('accounts') WHERE name='permissions_json'",
                    )?
                    .exists([])?;
                if !graded {
                    return Ok((id == OWNER_ACCOUNT).then(|| PermissionSet::ALL.to_json()));
                }
                Ok(c.query_row(
                    "SELECT permissions_json FROM accounts WHERE id=?1 AND revoked_at IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()?)
            })
        })
        .await??;
        Ok(json.map(|j| PermissionSet::from_json(&j)).transpose()?)
    }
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

/// How often a connection on a delegated token asks the authority whether
/// it was revoked there. MCP over HTTP verifies every request instead.
pub const DELEGATED_RECHECK: Duration = Duration::from_secs(2);

/// Every token [`Auth::issue`] mints: this prefix, then [`SECRET_BYTES`] as hex.
const TOKEN_PREFIX: &str = "psk_";
const SECRET_BYTES: usize = 24;

/// Could `token` be one that some [`Auth`] issued? Others never reach the authority.
fn issued_shape(token: &str) -> bool {
    token
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|s| s.len() == SECRET_BYTES * 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `token` is a client token in the standard format: [`TOKEN_PREFIX`]
/// and [`SECRET_BYTES`] as lowercase hex, as [`Auth::issue`] mints them. A
/// client that chooses its own token for an invitation must send this shape.
pub fn is_standard_token(token: &str) -> bool {
    token.strip_prefix(TOKEN_PREFIX).is_some_and(|s| {
        s.len() == SECRET_BYTES * 2 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Insert an account row; returns its id. Both [`Auth::create_account`] and a
/// redemption ([`Auth::redeem_invitation`]) create accounts through this and
/// then [`Auth::account_created`], as does `access.account.upsert_external`
/// (a `service` account with plugin `metadata`).
pub(crate) fn insert_account(
    c: &rusqlite::Connection,
    label: &str,
    permissions: PermissionSet,
    service: bool,
    metadata: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<String> {
    let id = new_id("acc");
    c.execute(
        "INSERT INTO accounts (id, label, service, created_at, permissions_json, metadata_json)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            id,
            label,
            i64::from(service),
            now_ms(),
            permissions.to_json(),
            serde_json::Value::Object(metadata.clone()).to_string()
        ],
    )?;
    Ok(id)
}

/// Hashes of tokens the authority refused, for [`Refused::TTL`], at most
/// [`Refused::CAP`] of them; the oldest go first. Errors are never kept.
#[derive(Default)]
struct Refused {
    at: HashMap<String, Instant>,
    order: VecDeque<(String, Instant)>,
}

impl Refused {
    const CAP: usize = 1024;
    const TTL: Duration = Duration::from_secs(60);

    fn contains(&mut self, hash: &str, now: Instant) -> bool {
        self.expire(now);
        self.at.contains_key(hash)
    }

    fn insert(&mut self, hash: String, now: Instant) {
        self.expire(now);
        while self.order.len() >= Self::CAP {
            self.pop_oldest();
        }
        self.at.insert(hash.clone(), now);
        self.order.push_back((hash, now));
    }

    fn expire(&mut self, now: Instant) {
        while self
            .order
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) >= Self::TTL)
        {
            self.pop_oldest();
        }
    }

    fn pop_oldest(&mut self) {
        if let Some((hash, at)) = self.order.pop_front()
            && self.at.get(&hash) == Some(&at)
        {
            self.at.remove(&hash);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.at.len()
    }
}

/// What a connection holds for its token: [`TokenWatch::cancelled`] fires
/// when the token is revoked. For a delegated token it also keeps asking the
/// authority until the watch is dropped.
pub struct TokenWatch {
    revoked: CancellationToken,
    _recheck: Option<DropGuard>,
}

impl TokenWatch {
    /// A watch that never fires: a connection without a token.
    pub fn none() -> Self {
        Self {
            revoked: CancellationToken::new(),
            _recheck: None,
        }
    }

    pub async fn cancelled(&self) {
        self.revoked.cancelled().await;
    }

    pub fn is_cancelled(&self) -> bool {
        self.revoked.is_cancelled()
    }
}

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

/// SQL condition for the tokens a manager other than the owner administers:
/// client tokens of accounts other than [`OWNER_ACCOUNT`], not `link:` ones.
/// Tokens without an account belong to the owner.
const NON_OWNER_TOKENS: &str = "kind='client' AND account_id IS NOT NULL AND account_id <> 'owner' AND substr(name, 1, 5) <> 'link:'";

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

/// Core migration step 2 ([`crate::ctx::MIGRATIONS`]): the `accounts` table with
/// [`OWNER_ACCOUNT`] seeded, and `tokens.account_id`, set to it on every client
/// token. Agent tokens keep it null: an agent is attributed by `origin.kind`.
/// Each part checks first, so a database that already has one is left alone.
pub(crate) fn add_accounts(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS accounts (
            id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            service INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            revoked_at INTEGER);",
    )?;
    c.execute(
        "INSERT OR IGNORE INTO accounts (id, label, created_at) VALUES (?1, 'Owner', ?2)",
        params![OWNER_ACCOUNT, now_ms()],
    )?;
    let has: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('tokens') WHERE name = 'account_id'")?
        .exists([])?;
    if !has {
        c.execute_batch("ALTER TABLE tokens ADD COLUMN account_id TEXT;")?;
    }
    c.execute(
        "UPDATE tokens SET account_id = ?1 WHERE kind = 'client' AND account_id IS NULL",
        [OWNER_ACCOUNT],
    )?;
    Ok(())
}

/// Core migration step 3 ([`crate::ctx::MIGRATIONS`]): each account's grants
/// as permission strings (`permissions_json`) and its plugin data
/// (`metadata_json`, which Paseo never reads). The owner gets every permission.
pub(crate) fn add_account_permissions(c: &rusqlite::Connection) -> anyhow::Result<()> {
    for (column, default) in [("permissions_json", "'[]'"), ("metadata_json", "'{}'")] {
        let has: bool = c
            .prepare("SELECT 1 FROM pragma_table_info('accounts') WHERE name = ?1")?
            .exists([column])?;
        if !has {
            c.execute_batch(&format!(
                "ALTER TABLE accounts ADD COLUMN {column} TEXT NOT NULL DEFAULT {default};"
            ))?;
        }
    }
    c.execute(
        "UPDATE accounts SET permissions_json = ?2 WHERE id = ?1",
        params![OWNER_ACCOUNT, PermissionSet::ALL.to_json()],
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
            refused: Arc::default(),
            recheck: DELEGATED_RECHECK,
            accounts: Arc::default(),
            accounts_from: Arc::default(),
            gate: Arc::default(),
            account_watches: Arc::default(),
            delegated_accounts: Arc::default(),
            account_hooks: Arc::default(),
        })
    }

    /// [`Auth::open`], with delegated watches asking again every `recheck`.
    #[doc(hidden)]
    pub fn open_with_recheck(
        db: &Db,
        host: &str,
        events: Events,
        recheck: Duration,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            recheck,
            ..Self::open(db, host, events)?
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

    /// From now on accounts are `authority`'s: every grant check asks it,
    /// and this database's own accounts are ignored. Set once.
    pub fn delegate_accounts(&self, authority: Arc<dyn AccountAuthority>) {
        if self.accounts_from.set(authority).is_err() {
            tracing::warn!("accounts were already delegated");
        }
    }

    /// From now on a new non-owner account needs `gate`'s consent. Set once.
    pub fn gate_accounts(&self, gate: Arc<dyn AccountGate>) {
        if self.gate.set(gate).is_err() {
            tracing::warn!("accounts were already gated");
        }
    }

    /// `Err` (`conflict`-worthy, naming why) when this host may not add a
    /// non-owner account now. [`Auth::create_account`] checks it; check it
    /// first wherever a failed creation must leave other state untouched
    /// (an invitation's redemption).
    pub fn check_new_account(&self) -> anyhow::Result<()> {
        if let Some(gate) = self.gate.get() {
            gate.may_add_accounts().map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    /// Fires when `account_id`'s grants change or it is revoked on this
    /// host, locally or through the cluster record. Forwarded subscriptions
    /// end on it so they reopen under the new grants.
    pub fn account_watch(&self, account_id: &str) -> CancellationToken {
        crate::lock(&self.account_watches)
            .entry(account_id.to_string())
            .or_default()
            .clone()
    }

    /// `account_id`'s grants changed or it was revoked on this host: drop the
    /// cached grants, cut connections on its client and agent tokens (they
    /// reconnect under the new grants), end its forwarded subscriptions, and
    /// run the hooks that stop what it may no longer run. Calls already
    /// running finish.
    pub async fn account_changed(&self, account_id: &str) -> anyhow::Result<()> {
        self.account_changed_from(account_id, true, None).await
    }

    /// Run `hook` on every account change from now on, after the account's
    /// connections are cut. A hook that does slow work spawns it.
    pub fn on_account_changed(&self, hook: AccountHook) {
        crate::lock(&self.account_hooks).push(hook);
    }

    /// `before`: the grants it held, when the caller read them before the
    /// write; else this host's cached copy, if any.
    async fn account_changed_from(
        &self,
        account_id: &str,
        local: bool,
        before: Option<PermissionSet>,
    ) -> anyhow::Result<()> {
        let cached = crate::lock(&self.accounts)
            .get(account_id)
            .copied()
            .flatten();
        let before = before.or(cached);
        self.forget_account(account_id);
        if let Some(watch) = crate::lock(&self.account_watches).remove(account_id) {
            watch.cancel();
        }
        let id = account_id.to_string();
        let mut tokens = self
            .db
            .call(move |c| {
                Ok(c.prepare("SELECT id FROM tokens WHERE account_id=?1")?
                    .query_map([&id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .await?;
        if let Some(delegated) = crate::lock(&self.delegated_accounts).remove(account_id) {
            tokens.extend(delegated);
        }
        self.watches.cut(&tokens);
        let change = AccountChange {
            account_id: account_id.to_string(),
            grants: self.account_permissions(account_id).await?,
            before,
            local,
        };
        let hooks = crate::lock(&self.account_hooks).clone();
        for hook in hooks {
            hook(change.clone()).await;
        }
        Ok(())
    }

    /// Announce a local write to `account_id` for replication and the
    /// `access.accounts` topic ([`ACCOUNTS_CHANGED`]).
    pub fn announce_account(&self, account_id: &str) {
        self.events.emit(
            ACCOUNTS_CHANGED,
            serde_json::json!({ "account_id": account_id }),
        );
    }

    /// The account a prompt from `account_id` names as its author: `None`
    /// for a `service` account (the Hub, plugins), which surfaces about
    /// people leave out (TS `AccessSession.promptAuthor`).
    pub async fn prompt_author(&self, account_id: &str) -> anyhow::Result<Option<String>> {
        let id = account_id.to_string();
        let service: Option<bool> = self
            .db
            .call(move |c| {
                Ok(
                    c.query_row("SELECT service FROM accounts WHERE id=?1", [id], |r| {
                        r.get::<_, i64>(0).map(|s| s != 0)
                    })
                    .optional()?,
                )
            })
            .await?;
        Ok((service != Some(true)).then(|| account_id.to_string()))
    }

    /// Does this host know any account but the owner, revoked or not?
    pub async fn has_other_accounts(&self) -> anyhow::Result<bool> {
        self.db
            .call(|c| {
                Ok(c.prepare("SELECT 1 FROM accounts WHERE id <> ?1")?
                    .exists([OWNER_ACCOUNT])?)
            })
            .await
    }

    /// Every account but the owner, for replication.
    pub async fn export_accounts(&self) -> anyhow::Result<Vec<AccountRecord>> {
        self.db
            .call(|c| {
                let mut s = c.prepare(
                    "SELECT id, label, service, permissions_json, created_at, revoked_at
                     FROM accounts WHERE id <> ?1",
                )?;
                let rows = s
                    .query_map([OWNER_ACCOUNT], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter()
                    .map(
                        |(id, label, service, permissions, created_at, revoked_at)| {
                            Ok(AccountRecord {
                                id,
                                label,
                                service: service != 0,
                                permissions: PermissionSet::from_json(&permissions)?,
                                created_at,
                                revoked_at,
                            })
                        },
                    )
                    .collect()
            })
            .await
    }

    /// Insert or update a replicated account. Revocation is permanent, and
    /// the owner is never imported. A change to its grants or a revocation
    /// cuts its connections and forwarded subscriptions
    /// ([`Auth::account_changed`]); its tokens stop verifying once revoked.
    pub async fn import_account(&self, rec: AccountRecord) -> anyhow::Result<()> {
        if rec.id == OWNER_ACCOUNT {
            return Ok(());
        }
        let r = rec.clone();
        let changed = self
            .db
            .call(move |c| {
                let tx = c.transaction()?;
                let before: Option<(String, Option<i64>)> = tx
                    .query_row(
                        "SELECT permissions_json, revoked_at FROM accounts WHERE id=?1",
                        [&r.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                tx.execute(
                    "INSERT INTO accounts (id, label, service, created_at, revoked_at, permissions_json)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET label=excluded.label, service=excluded.service,
                       permissions_json=CASE WHEN accounts.revoked_at IS NULL
                         THEN excluded.permissions_json ELSE accounts.permissions_json END,
                       revoked_at=COALESCE(accounts.revoked_at, excluded.revoked_at)",
                    params![
                        r.id,
                        r.label,
                        i64::from(r.service),
                        r.created_at,
                        r.revoked_at,
                        r.permissions.to_json()
                    ],
                )?;
                tx.commit()?;
                Ok(match before {
                    None => (None, None),
                    Some((permissions, revoked_at)) => {
                        let held = PermissionSet::from_json(&permissions)?;
                        (
                            Some(
                                revoked_at.is_none()
                                    && (r.revoked_at.is_some() || held != r.permissions),
                            ),
                            revoked_at.is_none().then_some(held),
                        )
                    }
                })
            })
            .await?;
        let (changed, held) = changed;
        // A new account may already have tokens that arrived before it.
        if changed.unwrap_or(true) {
            self.account_changed_from(&rec.id, false, held).await?;
        }
        self.events.emit(
            ACCOUNTS_CHANGED,
            serde_json::json!({ "account_id": rec.id, "replicated": true }),
        );
        Ok(())
    }

    /// Fires when `token_id` is revoked. Every watcher of one token id shares
    /// the revocation. Check [`Auth::is_active`] after taking the watch to
    /// close the race with a revoke that landed just before.
    ///
    /// A delegated token is revoked in the authority's process, so while this
    /// watch lives it asks there every [`DELEGATED_RECHECK`]. Only a definite
    /// "not active" cuts: an unreachable authority keeps the connection.
    pub fn watch(&self, token_id: &str) -> TokenWatch {
        let revoked = crate::lock(&self.watches.0)
            .entry(token_id.to_string())
            .or_default()
            .clone();
        let recheck = token_id
            .strip_prefix(DELEGATED)
            .zip(self.authority.get().cloned())
            .zip(tokio::runtime::Handle::try_current().ok())
            .map(|((id, authority), runtime)| {
                let stop = CancellationToken::new();
                runtime.spawn(recheck_delegated(
                    authority,
                    self.watches.clone(),
                    token_id.to_string(),
                    id.to_string(),
                    revoked.clone(),
                    stop.clone(),
                    self.recheck,
                ));
                stop.drop_guard()
            });
        TokenWatch {
            revoked,
            _recheck: recheck,
        }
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

    /// [`Auth::issue_agent`] for an agent started on behalf of `account`,
    /// whose grants then bound it on every host ([`Caller::Agent`]).
    pub async fn issue_agent_for(
        &self,
        name: &str,
        agent_id: &str,
        workspace_id: &str,
        account: Option<&str>,
    ) -> anyhow::Result<(TokenInfo, String)> {
        self.issue_as(
            name,
            "agent",
            Some(agent_id),
            Some(workspace_id),
            None,
            account,
        )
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
        // Client tokens are the owner's unless issued for another account.
        let account = (kind == "client").then_some(OWNER_ACCOUNT);
        self.issue_as(name, kind, agent_id, workspace_id, expires_at, account)
            .await
    }

    async fn issue_as(
        &self,
        name: &str,
        kind: &str,
        agent_id: Option<&str>,
        workspace_id: Option<&str>,
        expires_at: Option<i64>,
        account: Option<&str>,
    ) -> anyhow::Result<(TokenInfo, String)> {
        let token = format!("{TOKEN_PREFIX}{}", secret(SECRET_BYTES));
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
        let account = account.map(str::to_string);
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO tokens (id, hash, name, kind, agent_id, workspace_id, created_at, issuer, expires_at, account_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    params![i.id, h, i.name, i.kind, i.agent_id, i.workspace_id, i.created_at, issuer, expires_at, account],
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

    /// The permissions `account_id` grants, or `None` when the account is
    /// revoked or this host does not know it. Cached until an account
    /// changes, unless [`Auth::delegate_accounts`] moved them elsewhere.
    pub async fn account_permissions(
        &self,
        account_id: &str,
    ) -> anyhow::Result<Option<PermissionSet>> {
        if let Some(authority) = self.accounts_from.get() {
            return authority.account_permissions(account_id).await;
        }
        if let Some(found) = crate::lock(&self.accounts).get(account_id) {
            return Ok(*found);
        }
        let id = account_id.to_string();
        let json: Option<String> = self
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT permissions_json FROM accounts WHERE id=?1 AND revoked_at IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await?;
        let grants = json.map(|j| PermissionSet::from_json(&j)).transpose()?;
        crate::lock(&self.accounts).insert(account_id.to_string(), grants);
        Ok(grants)
    }

    /// A new account holding `permissions`. Returns its id. Refused while
    /// [`Auth::check_new_account`] refuses. Every account is made here, so
    /// the cluster replicates it from the announcement.
    pub async fn create_account(
        &self,
        label: &str,
        permissions: PermissionSet,
    ) -> anyhow::Result<String> {
        self.check_new_account()?;
        let label = label.to_string();
        let id = self
            .db
            .call(move |c| insert_account(c, &label, permissions, false, &Default::default()))
            .await?;
        self.account_created(&id);
        Ok(id)
    }

    /// After an account row was inserted (and committed): announce it for
    /// replication and the `access.accounts` topic.
    pub(crate) fn account_created(&self, id: &str) {
        crate::lock(&self.accounts).remove(id);
        self.announce_account(id);
    }

    /// Redeem invitation `invite` for the client token `token` the client
    /// chose, in one transaction: the invitation is checked and consumed, the
    /// account it invites to is created (`new_account`), and `token` is stored
    /// (hash only) for that account under `name`. Returns `(token id, caller)`
    /// for the connection to proceed as, or why the hello is refused, in which
    /// case nothing changed.
    pub async fn redeem_invitation(
        &self,
        invite: &str,
        token: &str,
        name: &str,
    ) -> anyhow::Result<Result<(String, Caller), InviteRejected>> {
        if !is_standard_token(token) {
            return Ok(Err(InviteRejected::new(
                "invalid_credential",
                "the client token must be psk_ and 48 lowercase hex digits",
            )));
        }
        let name = if check_client_name(name).is_ok() && !name.trim().is_empty() {
            name.to_string()
        } else {
            "invited device".to_string()
        };
        let (invite, h, issuer) = (invite.to_string(), hash(token), self.host.clone());
        let info = TokenInfo {
            id: new_id("tok"),
            name,
            kind: "client".into(),
            agent_id: None,
            workspace_id: None,
            created_at: now_ms(),
            revoked_at: None,
        };
        let row = info.clone();
        // The cluster gate for a first non-owner account, checked before the
        // invitation is consumed so a refusal leaves it pending.
        let may_create = self.check_new_account().map_err(|e| format!("{e:#}"));
        let outcome = self
            .db
            .call(move |c| {
                let tx = c.transaction()?;
                let grant = match claim(&tx, &invite, row.created_at)? {
                    Ok(grant) => grant,
                    Err(rejected) => return Ok(Err(rejected)),
                };
                let (account, created) = match grant {
                    Grant::Account(id) => (id, false),
                    Grant::NewAccount { label, permissions } => match &may_create {
                        Ok(()) => (
                            insert_account(&tx, &label, permissions, false, &Default::default())?,
                            true,
                        ),
                        Err(why) => {
                            return Ok(Err(InviteRejected::new("update_required", why.clone())));
                        }
                    },
                };
                let taken = tx
                    .prepare("SELECT 1 FROM tokens WHERE hash=?1")?
                    .exists([&h])?;
                if taken {
                    return Ok(Err(InviteRejected::new(
                        "invalid_credential",
                        "choose another client token",
                    )));
                }
                tx.execute(
                    "INSERT INTO tokens (id, hash, name, kind, created_at, issuer, account_id) VALUES (?1,?2,?3,'client',?4,?5,?6)",
                    params![row.id, h, row.name, row.created_at, issuer, account],
                )?;
                tx.commit()?;
                Ok(Ok((account, created)))
            })
            .await?;
        let (account, created) = match outcome {
            Ok(done) => done,
            Err(rejected) => return Ok(Err(rejected)),
        };
        if created {
            self.account_created(&account);
        } else {
            self.events.emit(ACCOUNTS_CHANGED, serde_json::Value::Null);
        }
        tracing::info!(name = %info.name, account = %account, "invitation redeemed");
        self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        let caller = Caller::Client {
            name: info.name,
            account_id: account,
            grants: None,
        };
        Ok(Ok((info.id, self.bind_grants(caller).await?)))
    }

    /// Revoke an account: its tokens stop verifying and its live connections
    /// are cut. The owner cannot be revoked. Returns whether one was revoked.
    pub async fn revoke_account(&self, account_id: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(
            account_id != OWNER_ACCOUNT,
            "the owner account cannot be revoked"
        );
        let id = account_id.to_string();
        let (revoked, tokens, held) = self
            .db
            .call(move |c| {
                let held: Option<String> = c
                    .query_row(
                        "SELECT permissions_json FROM accounts WHERE id=?1 AND revoked_at IS NULL",
                        [&id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let n = c.execute(
                    "UPDATE accounts SET revoked_at=?2 WHERE id=?1 AND revoked_at IS NULL",
                    params![id, now_ms()],
                )?;
                let tokens = c
                    .prepare("SELECT id FROM tokens WHERE account_id=?1")?
                    .query_map([&id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let held = held.map(|p| PermissionSet::from_json(&p)).transpose()?;
                Ok((n > 0, tokens, held))
            })
            .await?;
        self.watches.cut(&tokens);
        self.account_changed_from(account_id, true, held).await?;
        if revoked {
            self.announce_account(account_id);
        }
        Ok(revoked)
    }

    /// New client token for `account_id` (an account [`Auth::create_account`] made).
    pub async fn issue_client_for(
        &self,
        name: &str,
        account_id: &str,
    ) -> anyhow::Result<(TokenInfo, String)> {
        check_client_name(name)?;
        self.issue_as(name, "client", None, None, None, Some(account_id))
            .await
    }

    /// Resolve a presented token to a caller.
    pub async fn verify(&self, token: &str) -> anyhow::Result<Option<Caller>> {
        Ok(self.verify_id(token).await?.map(|(_, c)| c))
    }

    /// Resolve a presented token to `(token id, caller)`. Connections keep the
    /// id to [`Auth::watch`] it.
    pub async fn verify_id(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        let Some((id, caller)) = self.verify_unbound(token).await? else {
            return Ok(None);
        };
        Ok(Some((id, self.bind_grants(caller).await?)))
    }

    /// Fill in what `caller` may do from its account here, unless it already
    /// says (an agent the holder verified): the account's grants, within the
    /// agent preset for an agent. An account this host does not know (a
    /// token that arrived before its account) grants nothing.
    async fn bind_grants(&self, caller: Caller) -> anyhow::Result<Caller> {
        if caller.grants().is_some() {
            return Ok(caller);
        }
        let Some(account) = caller.grant_account() else {
            return Ok(caller);
        };
        let held = self.account_permissions(account).await?;
        let preset = match caller {
            Caller::Agent { .. } => crate::permissions::AGENT_PERMISSIONS,
            _ => PermissionSet::ALL,
        };
        let grants = held.unwrap_or(PermissionSet::EMPTY).intersection(preset);
        Ok(caller.with_grants(Some(grants)))
    }

    async fn verify_unbound(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        let local = self.verify_local(token).await?;
        let Some(authority) = self.authority.get() else {
            return Ok(local);
        };
        match local {
            Some((_, Caller::Agent { .. })) | None => {}
            found => return Ok(found),
        }
        // A bad token costs the authority at most one round trip per
        // `Refused::TTL`, and one that no Auth could have issued costs none.
        if !issued_shape(token) {
            return Ok(None);
        }
        let key = hash(token);
        if crate::lock(&self.refused).contains(&key, Instant::now()) {
            return Ok(None);
        }
        let found = match authority.verify(token).await? {
            Some((id, caller @ Caller::Agent { .. })) if matches!(&caller, Caller::Agent { host, .. } if *host == self.host) =>
            {
                let id = format!("{DELEGATED}{id}");
                if let Some(account) = caller.grant_account() {
                    crate::lock(&self.delegated_accounts)
                        .entry(account.to_string())
                        .or_default()
                        .insert(id.clone());
                }
                Some((id, caller))
            }
            Some((_, other)) => {
                tracing::warn!(
                    caller = other.name(),
                    "the agent token authority answered a non-agent caller"
                );
                None
            }
            None => None,
        };
        if found.is_none() {
            crate::lock(&self.refused).insert(key, Instant::now());
        }
        Ok(found)
    }

    async fn verify_local(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
        let (h, now) = (hash(token), now_ms());
        let host = self.host.clone();
        self.db
            .call(move |c| {
                let row = c
                    .query_row(
                        "SELECT id, name, kind, agent_id, workspace_id, account_id FROM tokens
                         WHERE hash=?1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2)
                           AND (account_id IS NULL OR account_id NOT IN
                                (SELECT id FROM accounts WHERE revoked_at IS NOT NULL))",
                        params![h, now],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, Option<String>>(5)?,
                            ))
                        },
                    )
                    .optional()?;
                Ok(row.map(|(id, name, kind, agent_id, workspace_id, account_id)| {
                    let caller = match kind.as_str() {
                        "agent" => Caller::Agent {
                            name,
                            agent_id: agent_id.unwrap_or_default(),
                            workspace_id: workspace_id.unwrap_or_default(),
                            host,
                            account_id,
                            grants: None,
                        },
                        _ => match name.strip_prefix(LINK_TOKEN_PREFIX) {
                            Some(peer) => Caller::Peer { host: peer.into() },
                            None => Caller::Client {
                                name,
                                account_id: account_id.unwrap_or_else(owner_account),
                                grants: None,
                            },
                        },
                    };
                    (id, caller)
                }))
            })
            .await
    }

    pub async fn list(&self) -> anyhow::Result<Vec<TokenInfo>> {
        self.list_where("1").await
    }

    /// The tokens a manager other than the owner may see and revoke: other
    /// accounts' devices, never the owner's, a `link:` token or an agent's.
    pub async fn list_non_owner(&self) -> anyhow::Result<Vec<TokenInfo>> {
        self.list_where(NON_OWNER_TOKENS).await
    }

    async fn list_where(&self, cond: &str) -> anyhow::Result<Vec<TokenInfo>> {
        let q = format!(
            "SELECT id, name, kind, agent_id, workspace_id, created_at, revoked_at FROM tokens WHERE {cond} ORDER BY created_at",
        );
        self.db
            .call(move |c| {
                let mut s = c.prepare(&q)?;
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

    /// [`Auth::revoke`] limited to the tokens [`Auth::list_non_owner`] shows.
    pub async fn revoke_non_owner(&self, id_or_name: &str) -> anyhow::Result<usize> {
        let ids = self
            .revoke_where(
                &format!("(id=?1 OR name=?1) AND {NON_OWNER_TOKENS}"),
                id_or_name,
            )
            .await?;
        if !ids.is_empty() {
            self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        }
        Ok(ids.len())
    }

    /// Revoke the token with this id (never one with that name). Returns
    /// whether one was revoked; live connections on it are cut.
    pub async fn revoke_id(&self, id: &str) -> anyhow::Result<bool> {
        let ids = self.revoke_where("id=?1", id).await?;
        if !ids.is_empty() {
            self.events.emit(TOKEN_CHANGED, serde_json::Value::Null);
        }
        Ok(!ids.is_empty())
    }

    /// Drop the cached grants of `account_id` after a write to its row
    /// elsewhere (`paseo_core::access`), so its next call reads them again.
    pub fn forget_account(&self, account_id: &str) {
        crate::lock(&self.accounts).remove(account_id);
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

    async fn revoke_where(&self, cond: &str, arg: &str) -> anyhow::Result<Vec<String>> {
        let k = arg.to_string();
        let q = format!("SELECT id, name FROM tokens WHERE {cond} AND revoked_at IS NULL");
        let rows = self
            .db
            .call(move |c| {
                let tx = c.transaction()?;
                let rows = {
                    let mut s = tx.prepare(&q)?;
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
                    "SELECT id, name, hash, created_at, revoked_at, issuer, account_id FROM tokens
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
                        account_id: r.get(6)?,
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
        // A record from an older peer names no account: it is the owner's.
        let account = rec.account_id.unwrap_or_else(owner_account);
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO tokens (id, hash, name, kind, created_at, revoked_at, issuer, account_id) VALUES (?1,?2,?3,'client',?4,?5,?6,?7)
                     ON CONFLICT(id) DO UPDATE SET revoked_at=COALESCE(tokens.revoked_at, excluded.revoked_at),
                       issuer=COALESCE(tokens.issuer, excluded.issuer),
                       account_id=COALESCE(tokens.account_id, excluded.account_id)",
                    params![rec.id, rec.hash, rec.name, rec.created_at, rec.revoked_at, rec.issuer, account],
                )?;
                Ok(())
            })
            .await
    }
}

/// Ask `authority` about `id` every `every` until it says the token is no
/// longer active (then cut `token_id`'s watchers), the watch is cut, or its
/// connection drops the watch (`stop`).
async fn recheck_delegated(
    authority: Arc<dyn AgentTokenAuthority>,
    watches: Arc<Watches>,
    token_id: String,
    id: String,
    revoked: CancellationToken,
    stop: CancellationToken,
    every: Duration,
) {
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = revoked.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        match authority.is_active(&id).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(token = %token_id, "delegated token revoked; cutting its connections");
                watches.cut(&[token_id]);
                return;
            }
            Err(e) => tracing::debug!(token = %token_id, "delegated token recheck failed: {e:#}"),
        }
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

    /// The holder's auth, counting what the front asks it; `fail` makes it unreachable.
    #[derive(Clone)]
    struct Counted {
        auth: Auth,
        verifies: Arc<std::sync::atomic::AtomicUsize>,
        actives: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Counted {
        fn new(auth: &Auth) -> Self {
            Self {
                auth: auth.clone(),
                verifies: Arc::default(),
                actives: Arc::default(),
                fail: Arc::default(),
            }
        }
        fn verifies(&self) -> usize {
            self.verifies.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn actives(&self) -> usize {
            self.actives.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn set_failing(&self, fail: bool) {
            self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
        }
        fn failing(&self) -> anyhow::Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("the holder is unreachable");
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl AgentTokenAuthority for Counted {
        async fn verify(&self, token: &str) -> anyhow::Result<Option<(String, Caller)>> {
            self.verifies
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.failing()?;
            self.auth.verify_id(token).await
        }
        async fn is_active(&self, token_id: &str) -> anyhow::Result<bool> {
            self.actives
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.failing()?;
            self.auth.is_active(token_id).await
        }
    }

    #[tokio::test]
    async fn bad_tokens_cost_the_authority_one_round_trip() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let holder = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let counted = Counted::new(&holder);
        auth.delegate_agent_tokens(Arc::new(counted.clone()));
        let (_, client) = auth.issue_client("phone").await?;
        let (_, live) = holder.issue_agent("agent:a", "a", "w").await?;
        let (_, smuggled) = holder.issue_client("smuggled").await?;
        assert!(issued_shape(&client) && issued_shape(&live));

        // This store's own tokens never reach the authority.
        assert!(auth.verify(&client).await?.is_some());
        // Nor does a token no Auth could have issued.
        for bad in [
            "",
            "nope",
            "psk_",
            "psk_abc",
            &format!("{live}0"),
            &live.replace("psk_", "psx_"),
        ] {
            assert!(auth.verify(bad).await?.is_none(), "{bad}");
        }
        assert_eq!(counted.verifies(), 0);

        // An unknown well-formed token, and a non-agent answer, are asked once.
        let unknown = format!("{TOKEN_PREFIX}{}", secret(SECRET_BYTES));
        for _ in 0..3 {
            assert!(auth.verify(&unknown).await?.is_none());
            assert!(auth.verify(&smuggled).await?.is_none());
        }
        assert_eq!(counted.verifies(), 2);

        // A live token is asked every time, so a revocation there is seen at once.
        assert!(auth.verify(&live).await?.is_some());
        assert!(auth.verify(&live).await?.is_some());
        assert_eq!(counted.verifies(), 4);
        holder.revoke_agent("a").await?;
        assert!(auth.verify(&live).await?.is_none());
        assert!(auth.verify(&live).await?.is_none());
        assert_eq!(counted.verifies(), 5);

        // An unreachable authority is an error each time, never a cached refusal.
        let (_, later) = holder.issue_agent("agent:b", "b", "w").await?;
        counted.set_failing(true);
        assert!(auth.verify(&later).await.is_err());
        assert!(auth.verify(&later).await.is_err());
        counted.set_failing(false);
        assert!(auth.verify(&later).await?.is_some());
        assert_eq!(counted.verifies(), 8);
        Ok(())
    }

    #[test]
    fn refused_tokens_are_bounded_and_expire() {
        let mut refused = Refused::default();
        let start = Instant::now();
        for i in 0..Refused::CAP + 10 {
            refused.insert(format!("h{i}"), start);
        }
        assert_eq!(refused.len(), Refused::CAP);
        assert!(!refused.contains("h0", start), "the oldest go first");
        assert!(refused.contains(&format!("h{}", Refused::CAP + 9), start));
        // Refused again later: the newer entry is what counts.
        refused.insert("h500".into(), start + Duration::from_secs(30));
        let later = start + Refused::TTL;
        assert!(refused.contains("h500", later));
        assert!(!refused.contains("h501", later));
        assert_eq!(refused.len(), 1);
        assert!(!refused.contains("h500", start + Duration::from_secs(30) + Refused::TTL));
    }

    #[tokio::test]
    async fn revoking_a_delegated_token_cuts_its_live_connections() -> anyhow::Result<()> {
        let every = Duration::from_millis(20);
        let auth = Auth::open_with_recheck(&Db::open_in_memory()?, "h1", Events::default(), every)?;
        let holder = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let counted = Counted::new(&holder);
        auth.delegate_agent_tokens(Arc::new(counted.clone()));
        let (_, live) = holder.issue_agent("agent:a", "a", "w").await?;
        let (id, _) = auth.verify_id(&live).await?.expect("the holder's token");
        let first = auth.watch(&id);
        let second = auth.watch(&id);

        // An unreachable holder keeps the connections.
        counted.set_failing(true);
        tokio::time::sleep(every * 5).await;
        assert!(counted.actives() >= 2);
        assert!(!first.is_cancelled() && !second.is_cancelled());
        counted.set_failing(false);

        holder.revoke_agent("a").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            first.cancelled().await;
            second.cancelled().await;
        })
        .await?;

        // A dropped watch stops asking.
        let (_, other) = holder.issue_agent("agent:b", "b", "w").await?;
        let (id, _) = auth.verify_id(&other).await?.expect("the holder's token");
        let watch = auth.watch(&id);
        tokio::time::sleep(every * 3).await;
        assert!(!watch.is_cancelled());
        drop(watch);
        tokio::time::sleep(every * 2).await;
        let asked = counted.actives();
        tokio::time::sleep(every * 5).await;
        assert_eq!(counted.actives(), asked, "a dropped watch kept asking");
        Ok(())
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
        assert_eq!(auth.verify(&client).await?, Some(Caller::client("phone")));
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
        assert_eq!(auth.verify(&t).await?, Some(Caller::client("phone")));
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
    async fn a_baseline_database_gives_its_client_tokens_to_the_owner() -> anyhow::Result<()> {
        use crate::db::Migrations;
        let db = Db::open_in_memory()?;
        let baseline = Migrations {
            owner: crate::ctx::MIGRATIONS.owner,
            steps: &crate::ctx::MIGRATIONS.steps[..1],
        };
        db.migrate(&[&crate::db::MIGRATIONS, &baseline])?;
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO tokens (id, hash, name, kind, created_at) VALUES ('tok_phone', 'h1', 'phone', 'client', 1);
                 INSERT INTO tokens (id, hash, name, kind, agent_id, workspace_id, created_at)
                   VALUES ('tok_agent', 'h2', 'agent:x', 'agent', 'agt_1', 'wks_1', 1);",
            )?;
            Ok(())
        })?;
        // Step 2 runs on open; running it again changes nothing.
        let auth = Auth::open(&db, "h1", Events::default())?;
        db.with(|c| crate::auth::add_accounts(c))?;
        let accounts: Vec<(String, String)> = db.with(|c| {
            Ok(c.prepare("SELECT id, label FROM accounts")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })?;
        let account_of = |kind: &str| -> anyhow::Result<Vec<Option<String>>> {
            db.with(|c| {
                Ok(c.prepare("SELECT account_id FROM tokens WHERE kind=?1")?
                    .query_map([kind], |r| r.get(0))?
                    .collect::<Result<_, _>>()?)
            })
        };
        let (owners, agents) = (account_of("client")?, account_of("agent")?);
        assert_eq!(accounts, vec![("owner".to_string(), "Owner".to_string())]);
        assert_eq!(owners, vec![Some("owner".to_string())]);
        assert_eq!(agents, vec![None]);
        let exported = auth.export_clients().await?;
        assert_eq!(exported[0].account_id.as_deref(), Some(OWNER_ACCOUNT));
        Ok(())
    }

    #[tokio::test]
    async fn the_owner_is_granted_every_permission_once() -> anyhow::Result<()> {
        let db = Db::open_in_memory()?;
        let auth = Auth::open(&db, "h1", Events::default())?;
        // Step 3 runs on open; running it again changes nothing.
        db.with(|c| crate::auth::add_account_permissions(c))?;
        let (grants, metadata): (String, String) = db.with(|c| {
            Ok(c.query_row(
                "SELECT permissions_json, metadata_json FROM accounts WHERE id='owner'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })?;
        assert_eq!(PermissionSet::from_json(&grants)?, PermissionSet::ALL);
        assert!(
            grants.contains("\"workspace.read\""),
            "stored as strings: {grants}"
        );
        assert_eq!(metadata, "{}");
        assert_eq!(
            auth.account_permissions(OWNER_ACCOUNT).await?,
            Some(PermissionSet::ALL)
        );
        assert_eq!(auth.account_permissions("acc_missing").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_revoked_account_cannot_sign_in() -> anyhow::Result<()> {
        use crate::permissions::Permission;
        let db = Db::open_in_memory()?;
        let auth = Auth::open(&db, "h1", Events::default())?;
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let viewer = auth.create_account("Viewer", read).await?;
        let (info, secret) = auth.issue_client_for("tablet", &viewer).await?;
        assert_eq!(
            auth.verify(&secret)
                .await?
                .and_then(|c| c.account_id().map(str::to_owned)),
            Some(viewer.clone())
        );
        assert_eq!(auth.account_permissions(&viewer).await?, Some(read));
        let watch = auth.watch(&info.id);
        assert!(auth.revoke_account(&viewer).await?);
        tokio::time::timeout(Duration::from_secs(1), watch.cancelled()).await?;
        assert_eq!(auth.verify(&secret).await?, None);
        assert_eq!(auth.account_permissions(&viewer).await?, None);
        assert!(auth.revoke_account(OWNER_ACCOUNT).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn delegated_accounts_are_read_at_every_check() -> anyhow::Result<()> {
        use crate::permissions::Permission;
        let dir = tempfile::tempdir()?;
        let host = Auth::open(
            &Db::open(&dir.path().join("paseo.db"))?,
            "h1",
            Events::default(),
        )?;
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let viewer = host.create_account("Viewer", read).await?;
        let holder = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        assert_eq!(holder.account_permissions(&viewer).await?, None);
        holder.delegate_accounts(Arc::new(HostAccounts(dir.path().join("paseo.db"))));
        assert_eq!(holder.account_permissions(&viewer).await?, Some(read));
        assert!(host.revoke_account(&viewer).await?);
        assert_eq!(holder.account_permissions(&viewer).await?, None);

        // A database from before grants existed: only the owner, holding all.
        let old = dir.path().join("old.db");
        rusqlite::Connection::open(&old)?.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, label TEXT NOT NULL, revoked_at INTEGER);
             INSERT INTO accounts (id, label) VALUES ('owner', 'Owner');",
        )?;
        let old = HostAccounts(old);
        assert_eq!(
            old.account_permissions(OWNER_ACCOUNT).await?,
            Some(PermissionSet::ALL)
        );
        assert_eq!(old.account_permissions(&viewer).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn tokens_carry_their_accounts_grants() -> anyhow::Result<()> {
        use crate::permissions::{AGENT_PERMISSIONS, Permission};
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let read = PermissionSet::of(&[Permission::WorkspaceRead, Permission::DaemonRead]);
        let viewer = auth.create_account("Viewer", read).await?;
        let (_, device) = auth.issue_client_for("phone", &viewer).await?;
        assert_eq!(
            auth.verify(&device).await?.and_then(|c| c.grants()),
            Some(read)
        );
        let (_, agent) = auth
            .issue_agent_for("agent:a", "a", "w", Some(&viewer))
            .await?;
        let caller = auth
            .verify(&agent)
            .await?
            .ok_or_else(|| anyhow::anyhow!("agent verifies"))?;
        assert_eq!(caller.grant_account(), Some(viewer.as_str()));
        assert_eq!(caller.grants(), Some(read.intersection(AGENT_PERMISSIONS)));
        // COMPAT(agent-token-account): a token without an account is the owner's.
        let (_, old) = auth.issue_agent("agent:b", "b", "w").await?;
        let caller = auth
            .verify(&old)
            .await?
            .ok_or_else(|| anyhow::anyhow!("old agent verifies"))?;
        assert_eq!(caller.grant_account(), Some(OWNER_ACCOUNT));
        assert_eq!(caller.grants(), Some(AGENT_PERMISSIONS));
        Ok(())
    }

    #[tokio::test]
    async fn account_changes_cut_agent_tokens_and_run_hooks() -> anyhow::Result<()> {
        use crate::permissions::Permission;
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let holder = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        auth.delegate_agent_tokens(Arc::new(Elsewhere(holder.clone())));
        let write = PermissionSet::of(&[Permission::WorkspaceRead, Permission::WorkspaceWrite]);
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let op = auth.create_account("Operator", write).await?;
        let heard = Arc::new(Mutex::new(Vec::<AccountChange>::new()));
        let h = heard.clone();
        auth.on_account_changed(Arc::new(move |change| {
            crate::lock(&h).push(change);
            Box::pin(async {})
        }));

        // An agent the operator started here, and one in the holder.
        let (local_info, _) = auth.issue_agent_for("agent:a", "a", "w", Some(&op)).await?;
        let (_, held) = holder
            .issue_agent_for("agent:b", "b", "w", Some(&op))
            .await?;
        let (held_id, _) = auth.verify_id(&held).await?.expect("the holder's token");
        let (_, owner_agent) = holder.issue_agent("agent:c", "c", "w").await?;
        let (owner_id, _) = auth.verify_id(&owner_agent).await?.expect("owner agent");
        let local = auth.watch(&local_info.id);
        let delegated = auth.watch(&held_id);
        let unrelated = auth.watch(&owner_id);

        auth.import_account(AccountRecord {
            id: op.clone(),
            label: "Operator".into(),
            service: false,
            permissions: read,
            created_at: 1,
            revoked_at: None,
        })
        .await?;
        assert!(local.is_cancelled(), "a narrowing cuts the agent's token");
        assert!(delegated.is_cancelled(), "and the holder's agent token");
        assert!(
            !unrelated.is_cancelled(),
            "another account's agent keeps going"
        );
        {
            let heard = crate::lock(&heard);
            let last = heard.last().expect("the hook ran");
            assert_eq!(last.account_id, op);
            assert_eq!((last.grants, last.before), (Some(read), Some(write)));
            assert!(!last.local, "an imported change is another host's");
            assert!(!last.holds(Permission::WorkspaceWrite));
        }

        auth.revoke_account(&op).await?;
        let heard = crate::lock(&heard);
        let last = heard.last().expect("the hook ran");
        assert_eq!(
            (last.grants, last.before, last.local),
            (None, Some(read), true)
        );
        Ok(())
    }

    #[tokio::test]
    async fn replicated_accounts_cut_sessions_and_stay_revoked() -> anyhow::Result<()> {
        use crate::permissions::Permission;
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let write = PermissionSet::of(&[Permission::WorkspaceRead, Permission::WorkspaceWrite]);
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let mut rec = AccountRecord {
            id: "acc_op".into(),
            label: "Operator".into(),
            service: false,
            permissions: write,
            created_at: 1,
            revoked_at: None,
        };
        // A token that arrived before its account has no authority yet.
        auth.import_row(ClientTokenRecord {
            id: "tok_op".into(),
            name: "op-phone".into(),
            hash: hash("psk_op"),
            created_at: 1,
            revoked_at: None,
            issuer: Some("h2".into()),
            account_id: Some("acc_op".into()),
        })
        .await?;
        assert_eq!(
            auth.verify("psk_op").await?.and_then(|c| c.grants()),
            Some(PermissionSet::EMPTY)
        );
        auth.import_account(rec.clone()).await?;
        assert_eq!(auth.account_permissions("acc_op").await?, Some(write));
        let session = auth.watch("tok_op");
        let forwarded = auth.account_watch("acc_op");
        // The same entry again changes nothing.
        auth.import_account(rec.clone()).await?;
        assert!(!session.is_cancelled() && !forwarded.is_cancelled());
        rec.permissions = read;
        auth.import_account(rec.clone()).await?;
        assert!(session.is_cancelled(), "a downgrade cuts the session");
        assert!(forwarded.is_cancelled(), "and its forwarded subscriptions");
        assert_eq!(auth.account_permissions("acc_op").await?, Some(read));
        rec.revoked_at = Some(2);
        auth.import_account(rec.clone()).await?;
        assert_eq!(auth.account_permissions("acc_op").await?, None);
        assert_eq!(auth.verify("psk_op").await?, None);
        rec.revoked_at = None;
        rec.permissions = write;
        auth.import_account(rec.clone()).await?;
        assert_eq!(
            auth.account_permissions("acc_op").await?,
            None,
            "revocation is permanent"
        );
        // The owner never travels.
        auth.import_account(AccountRecord {
            id: OWNER_ACCOUNT.into(),
            permissions: PermissionSet::EMPTY,
            ..rec
        })
        .await?;
        assert_eq!(
            auth.account_permissions(OWNER_ACCOUNT).await?,
            Some(PermissionSet::ALL)
        );
        assert!(
            auth.export_accounts()
                .await?
                .iter()
                .all(|a| a.id != OWNER_ACCOUNT)
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_tokens_belong_to_the_owner() -> anyhow::Result<()> {
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        let (_, t) = auth.issue_client("phone").await?;
        assert_eq!(
            auth.verify(&t).await?,
            Some(Caller::Client {
                name: "phone".into(),
                account_id: "owner".into(),
                grants: Some(PermissionSet::ALL),
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_record_from_an_older_peer_imports_as_the_owner() -> anyhow::Result<()> {
        // An older peer's record has no `account_id`, and still parses.
        let rec: ClientTokenRecord = serde_json::from_value(serde_json::json!({
            "id": "tok_old", "name": "laptop", "hash": hash("psk_old"),
            "created_at": 1, "revoked_at": null, "issuer": "h2",
        }))?;
        assert_eq!(rec.account_id, None);
        assert!(
            !serde_json::to_string(&rec)?.contains("account_id"),
            "an unset account is left out, as older peers wrote it"
        );
        let auth = Auth::open(&Db::open_in_memory()?, "h1", Events::default())?;
        auth.import_client(rec).await?;
        assert_eq!(
            auth.verify("psk_old")
                .await?
                .and_then(|c| c.account_id().map(str::to_owned)),
            Some("owner".into())
        );
        assert_eq!(
            auth.export_clients().await?[0].account_id.as_deref(),
            Some(OWNER_ACCOUNT)
        );
        // A caller an older holder sent, without the account, reads as the
        // owner's, and carries no grants: only the account here bounds it.
        let caller: Caller =
            serde_json::from_value(serde_json::json!({"kind": "client", "name": "web"}))?;
        assert_eq!(caller, Caller::client("web").with_grants(None));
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
