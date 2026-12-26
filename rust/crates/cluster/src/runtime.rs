use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use paseo_core::auth::{LINK_TOKEN_PREFIX, hash};
use paseo_core::client::{Client, ClientEvent, SubHandle};
use paseo_core::ids::{now_ms, secret};
use paseo_core::{
    ApiError, ApiResult, Caller, ConnHandle, Ctx, Router, SubEvent, Subscription, internal, lock,
};
use paseo_protocol::types::HostInfo;
use paseo_protocol::{code, version_cmp};
use rusqlite::OptionalExtension;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::api::{RemovedParams, RemovedResult};
use crate::code::{advertised, removed_url, ws_url};
use crate::log::{ClusterLog, Flood, LwwLog};
use crate::state::{
    ClusterCmd, ClusterState, Entry, EntryValue, LinkCost, Route, name_announcement,
};

pub const MAX_HOPS: u32 = 8;
const ACCOUNT_RETRY: Duration = Duration::from_secs(10);
const ANTI_ENTROPY: Duration = Duration::from_secs(300);
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const DIAL_BUDGET: Duration = Duration::from_secs(60);

fn retry_wait(backoff: Duration, cap: Duration) -> Duration {
    backoff.min(cap)
}
const BACKOFF_RECENT_MAX: Duration = Duration::from_secs(5);
const RECENTLY_UP: Duration = Duration::from_secs(60);
const STABLE_UP: Duration = Duration::from_secs(30);
const LINK_PING: Duration = Duration::from_secs(5);
const LINK_IDLE: Duration = Duration::from_secs(15);
const UNMEASURED_RTT_MS: u32 = 50;
const MIN_TIMER: Duration = Duration::from_millis(100);
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);
const FAREWELL: Duration = Duration::from_secs(10);
pub const INVITE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const REPORT_HORIZON_MS: i64 = 24 * 60 * 60 * 1000;
const LINK_SECRET: &str = "cluster.link_secret";
pub const REVERSE_CAPABILITY: &str = "cluster_reverse";
pub const ACCOUNTS_CAPABILITY: &str = "cluster_accounts";
const REVERSE_URL: &str = "ws://reverse.link/ws";
const TUNNEL_CLAIM: Duration = Duration::from_secs(30);
const TUNNEL_CHUNK: usize = 64 << 10;

/// One entry of `host.list` and the `hosts` topic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostStatus {
    #[serde(flatten)]
    pub info: HostInfo,
    /// Summed ping times of the links a call to this host crosses. A client adds its own ping to
    /// this host to rank entry hosts. Absent while a link is unmeasured, and from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_ms: Option<u32>,
    /// Why a direct link is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The version the host runs, when known (it gossips it with its links).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The build revision the host runs, when known. Display only, never compared (update
    /// checks use `version`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// What to show people for the host's build (`2612140748-c8c76e54`), when known.
    /// Absent from hosts that predate it; clients then format `version` and `revision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_label: Option<String>,
    /// Invalidate cached daemon.status even when a trial ends on the same build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_marker: Option<String>,
    /// The host runs an older version than the newest one in the cluster:
    /// it needs `daemon.update.apply` (or `cluster.update`). Such a host
    /// stays linked and routable; the app shows it as "update required".
    #[serde(default)]
    pub update_required: bool,
}

/// Which neighbours `host` is connected to, as it last said. Gossiped over
/// links (not part of the record): a link between two other hosts counts
/// for routing only while both ends report it, so a dead host drops out as
/// soon as its neighbours notice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LinkReport {
    pub host: String,
    /// Unix millis, increasing per host; the newer report wins.
    pub at: i64,
    pub up: Vec<String>,
    /// Per-neighbour keepalive RTT. Older hosts and new links may have no samples.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rtt_ms: BTreeMap<String, u32>,
    /// The version `host` runs, so every member learns every other's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The build revision `host` runs (display only, see [`HostStatus::revision`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The build label `host` runs (display only, see [`HostStatus::version_label`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_label: Option<String>,
    /// Invalidate cached daemon.status even when a trial ends on the same build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_marker: Option<String>,
    /// Cluster capabilities `host` has ([`ACCOUNTS_CAPABILITY`]); empty
    /// from builds older than them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

struct LinkSlot {
    peer: String,
    address: String,
    reverse: bool,
    stop: CancellationToken,
    wake: Notify,
    flood: mpsc::UnboundedSender<Vec<Entry>>,
    conn: Mutex<Option<Client>>,
    up: AtomicBool,
    accounts: AtomicBool,
    error: Mutex<Option<String>>,
}

impl LinkSlot {
    fn conn(&self) -> Option<Client> {
        lock(&self.conn).clone()
    }
    fn set_conn(&self, c: Option<Client>) {
        if let Some(old) = std::mem::replace(&mut *lock(&self.conn), c) {
            old.close();
        }
    }
    fn set_error(&self, e: Option<String>) {
        *lock(&self.error) = e;
    }
    fn is_up(&self) -> bool {
        self.up.load(Ordering::SeqCst)
    }
    fn half(&self) -> &'static str {
        if self.reverse { "reverse" } else { "outbound" }
    }
}

struct Tunnel {
    peer: String,
    rx: mpsc::Receiver<Bytes>,
    at: Instant,
}

/// Result of `cluster.reverse.open`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReverseOpen {
    /// Name it in the `cluster.reverse` subscription.
    pub tunnel: String,
    /// Upload channel for the bytes the dialer's daemon sends.
    pub channel: u16,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterConfig {
    lan_port: Option<u16>,
    #[serde(default)]
    lan_peers: HashMap<String, String>,
    address: Option<String>,
    sync_timeout_ms: Option<u64>,
    anti_entropy_ms: Option<u64>,
}

fn timer(value: Option<u64>, key: &str, default: Duration) -> anyhow::Result<Duration> {
    let d = value.map_or(default, Duration::from_millis);
    if d < MIN_TIMER {
        anyhow::bail!(
            "[cluster] {key} must be at least {} ms",
            MIN_TIMER.as_millis()
        );
    }
    Ok(d)
}

pub struct Cluster {
    pub(crate) dispatch: crate::dispatch::Pending,
    pub(crate) lan_port: Option<u16>,
    lan_peers: HashMap<String, String>,
    pub ctx: Ctx,
    pub log: Arc<dyn ClusterLog>,
    pub default_address: Option<String>,
    links: Mutex<HashMap<String, Arc<LinkSlot>>>,
    reverse: Mutex<HashMap<String, Arc<LinkSlot>>>,
    tunnels: Mutex<HashMap<String, Tunnel>>,
    link_secret: Mutex<Option<String>>,
    name: Mutex<String>,
    hosts_dirty: Notify,
    flood_rx: Mutex<Option<mpsc::UnboundedReceiver<Flood>>>,
    reports: Mutex<HashMap<String, LinkReport>>,
    unsent_accounts: Mutex<HashSet<String>>,
    unsent_tokens: AtomicBool,
    sync_timeout: Duration,
    anti_entropy: Duration,
}

pub static MIGRATIONS: paseo_core::db::Migrations = paseo_core::db::Migrations {
    owner: "cluster",
    steps: &[|c| {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS cluster_invites (
                    hash TEXT PRIMARY KEY,
                    expires_at INTEGER NOT NULL,
                    spent_at INTEGER,
                    -- The host that spent it, so that host may retry the handshake.
                    host_id TEXT);",
        )?;
        crate::log::init_schema(c)
    }],
};

impl Cluster {
    pub fn new(ctx: &Ctx) -> anyhow::Result<Arc<Self>> {
        let cfg: ClusterConfig = ctx.config.section("cluster")?;
        for address in cfg.lan_peers.values() {
            anyhow::ensure!(
                address.starts_with("lan://"),
                "cluster.lan_peers requires pinned lan:// addresses"
            );
        }
        let listen = ctx.config.server.listen.primary();
        let sync_timeout = timer(cfg.sync_timeout_ms, "sync_timeout_ms", SYNC_TIMEOUT)?;
        let anti_entropy = timer(cfg.anti_entropy_ms, "anti_entropy_ms", ANTI_ENTROPY)?;
        let listen = (!listen.ends_with(":0")).then(|| ws_url(listen));
        let default_address = advertised(cfg.address.as_deref(), listen);
        ctx.db.migrate(&[&MIGRATIONS])?;
        let secret = ctx.db.kv_get_now(LINK_SECRET)?;
        let (log, flood_rx) = LwwLog::open(&ctx.db, &ctx.host_id)?;
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            dispatch: Default::default(),
            log: Arc::new(log),
            default_address,
            lan_port: cfg.lan_port,
            lan_peers: cfg.lan_peers,
            links: Mutex::new(HashMap::new()),
            reverse: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(HashMap::new()),
            link_secret: Mutex::new(secret),
            name: Mutex::new(ctx.host_name.clone()),
            hosts_dirty: Notify::new(),
            flood_rx: Mutex::new(Some(flood_rx)),
            reports: Mutex::new(HashMap::new()),
            unsent_accounts: Mutex::default(),
            unsent_tokens: AtomicBool::new(false),
            sync_timeout,
            anti_entropy,
        }))
    }

    pub fn my_name(&self) -> String {
        self.name.lock().expect("name lock").clone()
    }

    pub fn set_my_name(&self, name: String) {
        *self.name.lock().expect("name lock") = name;
    }

    pub async fn announce_name(&self) -> ApiResult<()> {
        let state = self.log.state();
        if let Some(cmd) = name_announcement(&state, self.me(), &self.my_name()) {
            self.log.propose(cmd).await?;
        }
        Ok(())
    }

    pub fn me(&self) -> &str {
        &self.ctx.host_id
    }

    pub fn link_secret(&self) -> Option<String> {
        lock(&self.link_secret).clone()
    }

    pub async fn set_link_secret(&self, secret: String) -> ApiResult<()> {
        self.ctx
            .db
            .kv_set(LINK_SECRET, secret.clone())
            .await
            .map_err(internal)?;
        *lock(&self.link_secret) = Some(secret);
        Ok(())
    }

    pub async fn mint_link_token(&self) -> ApiResult<()> {
        let (_, secret) = self
            .ctx
            .auth
            .issue_link(self.me())
            .await
            .map_err(internal)?;
        self.set_link_secret(secret).await
    }

    pub async fn new_invite(&self) -> ApiResult<String> {
        let invite = format!("inv_{}", secret(24));
        let h = hash(&invite);
        let now = now_ms();
        self.ctx
            .db
            .call(move |c| {
                c.execute("DELETE FROM cluster_invites WHERE expires_at <= ?1", [now])?;
                c.execute(
                    "INSERT INTO cluster_invites (hash, expires_at) VALUES (?1, ?2)",
                    rusqlite::params![h, now + INVITE_TTL_MS],
                )?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        Ok(invite)
    }

    pub async fn invite_status(&self, invite: &str, host: &str) -> ApiResult<Option<bool>> {
        let (h, now, host) = (hash(invite), now_ms(), host.to_string());
        self.ctx
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT spent_at IS NOT NULL FROM cluster_invites WHERE hash=?1
                     AND expires_at > ?2 AND (spent_at IS NULL OR host_id=?3)",
                    rusqlite::params![h, now, host],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
            .map_err(internal)
    }

    pub async fn spend_invite(&self, invite: &str, host: &str) -> ApiResult<bool> {
        let (h, now, host) = (hash(invite), now_ms(), host.to_string());
        self.ctx
            .db
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE cluster_invites SET spent_at=COALESCE(spent_at, ?2), host_id=?3
                     WHERE hash=?1 AND expires_at > ?2 AND (spent_at IS NULL OR host_id=?3)",
                    rusqlite::params![h, now, host],
                )? == 1)
            })
            .await
            .map_err(internal)
    }

    pub async fn reset(&self) -> ApiResult<()> {
        *lock(&self.link_secret) = None;
        let halves: Vec<_> = lock(&self.links)
            .drain()
            .chain(lock(&self.reverse).drain())
            .collect();
        for (_, slot) in halves {
            slot.stop.cancel();
            slot.set_conn(None);
        }
        lock(&self.tunnels).clear();
        self.revoke_link_tokens().await?;
        self.ctx.db.kv_delete(LINK_SECRET).await.map_err(internal)?;
        self.ctx
            .db
            .call(|c| {
                c.execute("DELETE FROM cluster_invites", [])?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        self.log.reset().await.map_err(internal)?;
        lock(&self.reports).clear();
        self.hosts_dirty.notify_one();
        Ok(())
    }

    async fn revoke_link_tokens(&self) -> ApiResult<()> {
        for t in self.ctx.auth.list().await.map_err(internal)? {
            if t.revoked_at.is_none() && t.name.starts_with(LINK_TOKEN_PREFIX) {
                self.ctx.auth.revoke(&t.id).await.map_err(internal)?;
            }
        }
        Ok(())
    }

    pub fn is_removed_link(&self, token: &str) -> bool {
        let state = self.log.state();
        let h = hash(token);
        state.tokens().into_values().any(|t| {
            t.hash == h
                && t.revoked_at.is_some()
                && t.name
                    .strip_prefix(LINK_TOKEN_PREFIX)
                    .and_then(|host| state.member(host))
                    .is_some_and(|m| m.removed)
        })
    }

    async fn removed_while_away(&self, address: &str) -> bool {
        let Some(token) = self.link_secret() else {
            return false;
        };
        if crate::et::is_et(address) {
            let body = serde_json::to_vec(&RemovedParams { token }).unwrap_or_default();
            let path = crate::api::REMOVED_PATH;
            return match crate::et::post_json(&self.ctx.config.home, address, path, &body, FAREWELL)
                .await
            {
                Ok((200..=299, b)) => {
                    serde_json::from_slice::<RemovedResult>(&b).is_ok_and(|r| r.removed)
                }
                Ok(_) => false,
                Err(e) => {
                    tracing::debug!(address, "ask whether removed: {e}");
                    false
                }
            };
        }
        let res = reqwest::Client::new()
            .post(removed_url(address))
            .timeout(FAREWELL)
            .json(&RemovedParams { token })
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {
                r.json::<RemovedResult>().await.is_ok_and(|r| r.removed)
            }
            Ok(_) => false,
            Err(e) => {
                tracing::debug!(address, "ask whether removed: {e}");
                false
            }
        }
    }

    pub async fn sweep_link_tokens(&self) -> ApiResult<()> {
        if self.log.state().cluster().is_none() {
            self.revoke_link_tokens().await?;
        }
        Ok(())
    }

    fn check_forwarded(&self, caller: &Caller) -> ApiResult<()> {
        let host = match caller {
            Caller::Client { .. } => return Ok(()),
            Caller::Internal => {
                return Err(ApiError::forbidden("internal callers are not forwarded"));
            }
            Caller::Peer { host } | Caller::Agent { host, .. } => host,
        };
        if host == self.me() || self.log.state().is_live_member(host) {
            Ok(())
        } else {
            Err(ApiError::forbidden(format!(
                "caller host {host} is not a member of this cluster"
            )))
        }
    }

    pub async fn sync_tokens(&self) -> ApiResult<()> {
        let state = self.log.state();
        if state.cluster().is_none() {
            return Ok(());
        }
        let known = state.tokens();
        let gate = self.check_accounts_capable();
        let mut withheld = false;
        for rec in self.ctx.auth.export_clients().await.map_err(internal)? {
            if rec.revoked_at.is_some() && rec.name.starts_with(LINK_TOKEN_PREFIX) {
                continue;
            }
            match known.get(&rec.id) {
                Some(k) if k.revoked_at.is_some() || rec.revoked_at.is_none() => {}
                _ if gate.is_err()
                    && rec.revoked_at.is_none()
                    && !is_owner(rec.account_id.as_deref()) =>
                {
                    withheld = true;
                }
                _ => {
                    self.log.propose(ClusterCmd::PutToken(rec)).await?;
                }
            }
        }
        if let (true, Err(why)) = (withheld, gate) {
            tracing::info!("tokens of accounts besides the owner wait to replicate: {why}");
        }
        self.unsent_tokens.store(withheld, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn has_accounts(&self, peer: &str, said: bool) -> bool {
        // COMPAT(sync-capabilities): builds from before 2026-12-21 name it only
        // in their link report; remove the report check after 2027-06-30.
        said || lock(&self.reports)
            .get(peer)
            .is_some_and(|r| r.capabilities.iter().any(|c| c == ACCOUNTS_CAPABILITY))
    }

    pub fn members_without_accounts(&self) -> Vec<String> {
        let state = self.log.state();
        if state.cluster().is_none() {
            return Vec::new();
        }
        let reports = lock(&self.reports);
        state
            .members()
            .into_iter()
            .filter(|m| !m.removed && m.host_id != self.me())
            .filter(|m| {
                reports
                    .get(&m.host_id)
                    .is_none_or(|r| !r.capabilities.iter().any(|c| c == ACCOUNTS_CAPABILITY))
            })
            .map(|m| m.name)
            .collect()
    }

    pub fn check_accounts_capable(&self) -> Result<(), String> {
        let older = self.members_without_accounts();
        if older.is_empty() {
            return Ok(());
        }
        Err(format!(
            "cluster members {} run a build that cannot replicate accounts; update them first",
            older.join(", ")
        ))
    }

    pub async fn sync_accounts(&self, only: Option<&str>) -> ApiResult<()> {
        let state = self.log.state();
        if state.cluster().is_none() {
            return Ok(());
        }
        let known = state.accounts();
        let mut cmds = Vec::new();
        for rec in self.ctx.auth.export_accounts().await.map_err(internal)? {
            if only.is_some_and(|id| id != rec.id) {
                continue;
            }
            match known.get(&rec.id) {
                Some(k) if k.revoked_at.is_some() || *k == rec => {}
                Some(_) if only.is_none() => {}
                _ => cmds.push(ClusterCmd::PutAccount(rec)),
            }
        }
        if cmds.is_empty() {
            return Ok(());
        }
        if let Err(why) = self.check_accounts_capable() {
            tracing::info!("accounts wait to replicate: {why}");
            if let Some(id) = only {
                lock(&self.unsent_accounts).insert(id.to_string());
            }
            return Ok(());
        }
        self.log.propose_all(cmds).await?;
        Ok(())
    }

    fn link_ceiling(&self, _peer: Option<&str>) -> paseo_core::PermissionSet {
        paseo_core::PermissionSet::ALL
    }

    async fn admit(&self, caller: Caller, hops: u32, peer: Option<&str>) -> ApiResult<Caller> {
        if hops == 0 || caller.grant_account().is_none() {
            return Ok(caller);
        }
        let ceiling = self.link_ceiling(peer);
        if let Some(sent) = caller.grants() {
            return Ok(caller.with_grants(Some(sent.intersection(ceiling))));
        }
        if self.ctx.auth.has_other_accounts().await.map_err(internal)? {
            let older = self.members_without_accounts();
            let which = if older.is_empty() {
                "a member on an older build".to_string()
            } else {
                older.join(", ")
            };
            return Err(ApiError::forbidden(format!(
                "this call arrived without the caller's permissions from {which}; \
                 this host has accounts besides the owner, so update {which}"
            )));
        }
        Ok(caller.with_grants(Some(ceiling)))
    }

    fn halves(&self) -> Vec<Arc<LinkSlot>> {
        let mut all: Vec<_> = lock(&self.links).values().cloned().collect();
        all.extend(lock(&self.reverse).values().cloned());
        all
    }

    fn connected(&self) -> HashSet<String> {
        self.halves()
            .into_iter()
            .filter(|s| s.is_up())
            .map(|s| s.peer.clone())
            .collect()
    }

    fn routes(
        &self,
        state: &ClusterState,
        target: Option<&str>,
        max_hops: u32,
    ) -> HashMap<String, Route> {
        let reports = lock(&self.reports);
        let reported = reports
            .values()
            .map(|r| (r.host.clone(), r.up.iter().cloned().collect()))
            .collect();
        let measured = |from: &str, to: &str| reports.get(from)?.rtt_ms.get(to).copied();
        state.routes(
            self.me(),
            &self.connected(),
            &reported,
            target,
            max_hops,
            |from, to| {
                if from != self.me() && self.lan_peers.contains_key(to) {
                    return None;
                }
                let sample = measured(from, to).or_else(|| measured(to, from));
                Some(LinkCost {
                    ms: sample.unwrap_or(UNMEASURED_RTT_MS),
                    measured: sample.is_some(),
                })
            },
        )
    }

    pub fn reports(&self) -> Vec<LinkReport> {
        lock(&self.reports).values().cloned().collect()
    }

    pub fn merge_reports(&self, reports: Vec<LinkReport>, from: &str) {
        let mut mine: Option<LinkReport> = None;
        let mut fresh = Vec::new();
        let horizon = now_ms().saturating_add(REPORT_HORIZON_MS);
        {
            let mut known = lock(&self.reports);
            for r in reports {
                if r.at > horizon {
                    tracing::debug!(host = r.host, at = r.at, "link report from the future");
                } else if r.host == self.me() {
                    if mine.as_ref().is_none_or(|m| r.at > m.at) {
                        mine = Some(r);
                    }
                } else if known.get(&r.host).is_none_or(|k| r.at > k.at) {
                    known.insert(r.host.clone(), r.clone());
                    fresh.push(r);
                }
            }
        }
        if let Some(seen) = mine {
            self.publish_own_report(Some(&seen));
        }
        if !fresh.is_empty() {
            self.hosts_dirty.notify_one();
            self.gossip(fresh, Some(from));
        }
    }

    fn refresh_own_report(&self) {
        self.publish_own_report(None);
    }

    fn upgrade_marker(&self) -> Option<String> {
        std::fs::metadata(self.ctx.config.home.join("upgrade/history.jsonl"))
            .ok()
            .map(|info| info.len().to_string())
    }

    fn publish_own_report(&self, seen: Option<&LinkReport>) {
        let upgrade_marker = self.upgrade_marker();
        let report = {
            let mut known = lock(&self.reports);
            let mut up: Vec<String> = self.connected().into_iter().collect();
            up.sort();
            let prev = known.get(self.me());
            let mut rtt_ms = BTreeMap::new();
            for peer in &up {
                if let Ok(conn) = self.conn(peer)
                    && let Some(mut sample) = conn.rtt_ms()
                {
                    if let Some(&old) = prev.and_then(|p| p.rtt_ms.get(peer))
                        && old.abs_diff(sample) < (old / 10).max(2)
                    {
                        sample = old;
                    }
                    rtt_ms.insert(peer.clone(), sample);
                }
            }
            let refute = seen.is_some_and(|s| {
                prev.is_none_or(|p| s.at > p.at || (s.at == p.at && s.up != p.up))
            });
            if !refute
                && prev.is_some_and(|p| {
                    p.up == up && p.rtt_ms == rtt_ms && p.upgrade_marker == upgrade_marker
                })
            {
                return;
            }
            let floor = prev.map_or(0, |p| p.at).max(seen.map_or(0, |s| s.at));
            let report = LinkReport {
                host: self.me().into(),
                at: now_ms().max(floor.saturating_add(1)),
                up,
                rtt_ms,
                version: Some(self.ctx.version.clone()),
                revision: paseo_protocol::build_revision().map(String::from),
                version_label: Some(self.ctx.version_label.clone()),
                upgrade_marker,
                capabilities: vec![ACCOUNTS_CAPABILITY.into()],
            };
            known.insert(report.host.clone(), report.clone());
            report
        };
        self.gossip(vec![report], None);
    }

    fn gossip(&self, reports: Vec<LinkReport>, except: Option<&str>) {
        let conns: Vec<(String, Client)> = self
            .halves()
            .iter()
            .filter(|s| s.is_up() && Some(s.peer.as_str()) != except)
            .filter_map(|s| s.conn().map(|c| (s.peer.clone(), c)))
            .collect();
        let limit = self.sync_timeout;
        for (peer, conn) in conns {
            let params = json!({"reports": reports, "full": false});
            tokio::spawn(async move {
                let call = conn.call("cluster.link_state", params, None);
                match tokio::time::timeout(limit, call).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::debug!(peer, "link state: {e}"),
                    Err(_) => tracing::debug!(peer, "link state timed out"),
                }
            });
        }
    }

    async fn exchange_reports(&self, slot: &LinkSlot, conn: &Client) -> ApiResult<()> {
        let params = json!({"reports": self.reports(), "full": true});
        let call = conn.call("cluster.link_state", params, None);
        let res = bounded(&slot.stop, self.sync_timeout, "cluster.link_state", call).await?;
        let back: Vec<LinkReport> =
            serde_json::from_value(res.get("reports").cloned().unwrap_or(Value::Null))
                .unwrap_or_default();
        self.merge_reports(back, &slot.peer);
        Ok(())
    }

    pub(crate) fn resolve(&self, state: &ClusterState, target: &str) -> String {
        if state.member(target).is_some() {
            return target.to_string();
        }
        let named: Vec<_> = state
            .members()
            .into_iter()
            .filter(|m| !m.removed && m.name == target)
            .collect();
        match named.as_slice() {
            [m] => m.host_id.clone(),
            _ => target.to_string(),
        }
    }

    fn conn(&self, peer: &str) -> ApiResult<Client> {
        let halves: Vec<Arc<LinkSlot>> = [
            lock(&self.links).get(peer).cloned(),
            lock(&self.reverse).get(peer).cloned(),
        ]
        .into_iter()
        .flatten()
        .collect();
        halves
            .iter()
            .filter_map(|s| Some((!s.is_up(), s.conn()?)))
            .min_by_key(|(down, conn)| (*down, conn.rtt_ms().unwrap_or(UNMEASURED_RTT_MS)))
            .map(|(_, conn)| conn)
            .ok_or_else(|| ApiError::unavailable(format!("no link to host {peer}")))
    }

    pub fn wake_link(&self, peer: &str) {
        if self.reverse_is_up(peer) {
            return;
        }
        if let Some(slot) = lock(&self.links).get(peer)
            && slot.conn().is_none()
        {
            slot.wake.notify_one();
        }
    }

    fn reverse_is_up(&self, peer: &str) -> bool {
        lock(&self.reverse)
            .get(peer)
            .is_some_and(|slot| slot.is_up())
    }

    fn wake_outbound(&self, peer: &str) {
        if let Some(slot) = lock(&self.links).get(peer) {
            slot.wake.notify_one();
        }
    }

    fn next_hop(&self, target: &str, hops: u32) -> ApiResult<String> {
        if hops >= MAX_HOPS {
            return Err(ApiError::unavailable(format!(
                "hop limit {MAX_HOPS} reached on the way to {target}"
            )));
        }
        let state = self.log.state();
        self.routes(&state, Some(target), MAX_HOPS - hops)
            .remove(target)
            .map(|route| route.first)
            .ok_or_else(|| ApiError::unavailable(format!("host {target} is not reachable")))
    }

    pub async fn forward_call(
        &self,
        target: &str,
        caller: Caller,
        method: &str,
        params: Value,
        hops: u32,
    ) -> ApiResult<Value> {
        self.check_forwarded(&caller)?;
        let target = self.resolve(&self.log.state(), target);
        if self.ctx.is_local_host(Some(&target)) {
            let caller = self.admit(caller, hops, None).await?;
            return self
                .ctx
                .call_local(caller, method, params, None, None)
                .await;
        }
        let next = self.next_hop(&target, hops)?;
        let mut fwd = json!({"target": target, "caller": caller, "method": method, "params": params, "hops": hops + 1});
        if caller.is_agent()
            && let Some(id) = paseo_core::origin::dispatch_id()
        {
            fwd["dispatch"] = json!(id);
        }
        if let Some(origin) = paseo_core::origin::current() {
            fwd["origin"] = json!(origin.routed_via(self.me()));
        }
        self.conn(&next)?.call("cluster.forward", fwd, None).await
    }

    pub async fn forward_sub(
        &self,
        target: &str,
        caller: Caller,
        topic: &str,
        params: Value,
        from: Option<u64>,
        hops: u32,
    ) -> ApiResult<Subscription> {
        self.check_forwarded(&caller)?;
        let target = self.resolve(&self.log.state(), target);
        if self.ctx.is_local_host(Some(&target)) {
            let caller = self.admit(caller, hops, None).await?;
            let watch = match (hops, caller.grant_account()) {
                (1.., Some(account)) => Some(self.ctx.auth.account_watch(account)),
                _ => None,
            };
            let mut sub = self
                .ctx
                .subscribe_local(caller, topic, params, from)
                .await?;
            if let Some(watch) = watch {
                sub.events = cut_on(sub.events, watch);
            }
            return Ok(sub);
        }
        let next = self.next_hop(&target, hops)?;
        let conn = self.conn(&next)?;
        let fwd = json!({"target": target, "caller": caller, "topic": topic, "params": params, "hops": hops + 1});
        let handle = conn.subscribe("cluster.forward", fwd, from, None).await?;
        Ok(remote_subscription(handle, conn))
    }

    pub fn host_list(&self) -> Vec<HostStatus> {
        let state = self.log.state();
        let me = self.me().to_string();
        let member = state.member(&me);
        let mut out = vec![HostStatus {
            info: HostInfo {
                id: me.clone(),
                name: member
                    .as_ref()
                    .map_or_else(|| self.my_name(), |m| m.name.clone()),
                address: member.and_then(|m| m.address),
                reachable: true,
                hops: Some(0),
            },
            cost_ms: Some(0),
            error: None,
            version: Some(self.ctx.version.clone()),
            revision: paseo_protocol::build_revision().map(String::from),
            version_label: Some(self.ctx.version_label.clone()),
            upgrade_marker: self.upgrade_marker(),
            update_required: false,
        }];
        if state.cluster().is_none() {
            return out;
        }
        type Build = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let gossiped: HashMap<String, Build> = lock(&self.reports)
            .values()
            .map(|r| {
                let build = (
                    r.version.clone(),
                    r.revision.clone(),
                    r.version_label.clone(),
                    r.upgrade_marker.clone(),
                );
                (r.host.clone(), build)
            })
            .collect();
        let routes = self.routes(&state, None, MAX_HOPS);
        let slots = lock(&self.links).clone();
        let reverse = lock(&self.reverse).clone();
        for m in state
            .members()
            .into_iter()
            .filter(|m| !m.removed && m.host_id != me)
        {
            let route = routes.get(&m.host_id);
            let error = slots
                .get(&m.host_id)
                .or_else(|| reverse.get(&m.host_id))
                .filter(|_| route.is_none())
                .and_then(|s| lock(&s.error).clone());
            let (version, revision, version_label, upgrade_marker) =
                gossiped.get(&m.host_id).cloned().unwrap_or_default();
            out.push(HostStatus {
                info: HostInfo {
                    id: m.host_id,
                    name: m.name,
                    address: m.address,
                    reachable: route.is_some(),
                    hops: route.map(|r| r.hops),
                },
                cost_ms: route.and_then(|r| r.cost_ms),
                error,
                version,
                revision,
                version_label,
                upgrade_marker,
                update_required: false,
            });
        }
        let newest = out
            .iter()
            .filter(|h| h.info.reachable)
            .filter_map(|h| h.version.clone())
            .max_by(|a, b| version_cmp(a, b));
        if let Some(newest) = newest {
            for h in &mut out {
                h.update_required = h
                    .version
                    .as_deref()
                    .is_some_and(|v| version_cmp(v, &newest).is_lt());
            }
        }
        out
    }

    async fn publish_hosts(&self, last: &mut BTreeMap<String, HostStatus>) {
        let now: BTreeMap<String, HostStatus> = self
            .host_list()
            .into_iter()
            .map(|h| (h.info.id.clone(), h))
            .collect();
        for (id, h) in &now {
            if last.get(id) != Some(h)
                && let Err(e) = self.ctx.changes.upsert("hosts", h).await
            {
                tracing::warn!("hosts delta: {e}");
            }
        }
        for id in last.keys().filter(|id| !now.contains_key(*id)) {
            if let Err(e) = self.ctx.changes.remove("hosts", id).await {
                tracing::warn!("hosts delta: {e}");
            }
        }
        *last = now;
    }

    fn linkable(&self, state: &ClusterState) -> HashSet<String> {
        let me = self.me();
        if state.is_live_member(me) && self.link_secret().is_some() {
            state.neighbours(me).into_iter().collect()
        } else {
            HashSet::new()
        }
    }

    fn reconcile(self: &Arc<Self>, state: &ClusterState) {
        let neighbours = self.linkable(state);
        let desired: HashMap<String, String> = neighbours
            .iter()
            .filter_map(|peer| {
                let addr = self
                    .lan_peers
                    .get(peer)
                    .or_else(|| {
                        state
                            .local_dials
                            .get(&crate::state::link_key(self.me(), peer))
                    })
                    .cloned()
                    .or_else(|| state.member(peer)?.address)?;
                Some((peer.clone(), ws_url(&addr)))
            })
            .collect();
        let entries: Vec<Entry> = state.entries().cloned().collect();
        let secret = self.link_secret();
        lock(&self.reverse).retain(|peer, slot| {
            let keep = neighbours.contains(peer);
            if !keep {
                let conn = lock(&slot.conn).take();
                slot.stop.cancel();
                tokio::spawn(farewell(
                    peer.clone(),
                    String::new(),
                    conn,
                    None,
                    entries.clone(),
                ));
            }
            keep
        });
        lock(&self.tunnels).retain(|_, t| neighbours.contains(&t.peer));
        let mut links = lock(&self.links);
        links.retain(|peer, slot| {
            let keep = desired.get(peer) == Some(&slot.address);
            if !keep {
                let conn = lock(&slot.conn).take();
                slot.stop.cancel();
                tokio::spawn(farewell(
                    peer.clone(),
                    slot.address.clone(),
                    conn,
                    secret.clone(),
                    entries.clone(),
                ));
            }
            keep
        });
        for (peer, address) in desired {
            if links.contains_key(&peer) {
                continue;
            }
            let (flood, flood_rx) = mpsc::unbounded_channel();
            let slot = Arc::new(LinkSlot {
                peer: peer.clone(),
                address,
                reverse: false,
                stop: self.ctx.cancel.child_token(),
                wake: Notify::new(),
                flood,
                conn: Mutex::new(None),
                up: AtomicBool::new(false),
                accounts: AtomicBool::new(false),
                error: Mutex::new(None),
            });
            links.insert(peer, slot.clone());
            tokio::spawn(self.clone().run_link(slot, flood_rx));
        }
    }

    async fn connect_link(&self, slot: &LinkSlot) -> ApiResult<Client> {
        let secret = self
            .link_secret()
            .ok_or_else(|| ApiError::internal("this host has no link token"))?;
        let client = bounded(
            &slot.stop,
            DIAL_BUDGET,
            "dial",
            dial_link(&self.ctx.config.home, &slot.address, &secret),
        )
        .await?;
        if client.welcome.host != slot.peer {
            return Err(ApiError::conflict(format!(
                "{} answers as host {}, expected {}",
                slot.address, client.welcome.host, slot.peer
            )));
        }
        Ok(client)
    }

    async fn run_link(
        self: Arc<Self>,
        slot: Arc<LinkSlot>,
        mut flood: mpsc::UnboundedReceiver<Vec<Entry>>,
    ) {
        let mut backoff = BACKOFF_MIN;
        let mut last_up: Option<Instant> = None;
        let mut attempt: u32 = 0;
        let mut tried_address = false;
        while !slot.stop.is_cancelled() {
            while tried_address && self.reverse_is_up(&slot.peer) && !slot.is_up() {
                tokio::select! {
                    _ = slot.stop.cancelled() => break,
                    _ = slot.wake.notified() => {}
                }
            }
            if slot.stop.is_cancelled() {
                break;
            }
            tried_address = true;
            attempt += 1;
            match self.connect_link(&slot).await {
                Ok(conn) => {
                    attempt = 0;
                    if let Some(since) = self.session(&slot, conn, &mut flood).await {
                        if since.elapsed() >= STABLE_UP {
                            backoff = BACKOFF_MIN;
                        }
                        last_up = Some(Instant::now());
                    }
                }
                Err(e) => {
                    if e.code == code::UNAUTHORIZED && self.removed_while_away(&slot.address).await
                    {
                        tracing::info!(
                            peer = slot.peer,
                            "this host was removed from the cluster while away; forgetting it"
                        );
                        if let Err(e) = self.reset().await {
                            tracing::warn!("forget the cluster: {e}");
                        }
                        break;
                    }
                    tracing::info!(
                        peer = slot.peer,
                        attempt,
                        error = %e.message,
                        "cluster link dial failed; retrying"
                    );
                    slot.set_error(Some(e.message));
                }
            }
            self.hosts_dirty.notify_one();
            let cap = if last_up.is_some_and(|t| t.elapsed() < RECENTLY_UP) {
                BACKOFF_RECENT_MAX
            } else {
                BACKOFF_MAX
            };
            let wait = retry_wait(backoff, cap);
            tokio::select! {
                _ = slot.stop.cancelled() => break,
                _ = slot.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
            backoff = (backoff * 2).min(cap);
        }
        slot.up.store(false, Ordering::SeqCst);
        slot.set_conn(None);
    }

    async fn session(
        self: &Arc<Self>,
        slot: &LinkSlot,
        conn: Client,
        flood: &mut mpsc::UnboundedReceiver<Vec<Entry>>,
    ) -> Option<Instant> {
        let half = slot.half();
        if let Err(e) = self.announce_name().await {
            tracing::warn!(peer = slot.peer, half, "announce host name: {e}");
        }
        slot.set_conn(Some(conn.clone()));
        slot.accounts.store(false, Ordering::SeqCst);
        let mut since = None;
        match self.push_full(slot, &conn).await {
            Ok(()) => {
                since = Some(Instant::now());
                slot.set_error(None);
                slot.up.store(true, Ordering::SeqCst);
                self.refresh_own_report();
                let served = match self.exchange_reports(slot, &conn).await {
                    Ok(()) => {
                        self.hosts_dirty.notify_one();
                        tracing::info!(peer = slot.peer, half, "cluster link up");
                        let offer = (!slot.reverse
                            && conn
                                .welcome
                                .capabilities
                                .iter()
                                .any(|c| c == REVERSE_CAPABILITY))
                        .then(|| {
                            tokio::spawn(self.clone().offer_reverse(
                                slot.peer.clone(),
                                conn.clone(),
                                slot.stop.clone(),
                            ))
                        });
                        let r = self.serve_link(slot, &conn, flood).await;
                        if let Some(t) = offer {
                            t.abort();
                        }
                        r
                    }
                    Err(_) if slot.stop.is_cancelled() => Ok(()),
                    Err(e) => Err(e),
                };
                let why = match served {
                    Ok(()) => "connection closed".to_string(),
                    Err(e) => {
                        tracing::warn!(peer = slot.peer, half, "cluster sync failed: {e}");
                        e.message
                    }
                };
                if !slot.stop.is_cancelled() {
                    slot.set_error(Some(format!("link lost: {why}")));
                }
                tracing::info!(peer = slot.peer, half, "cluster link down");
            }
            Err(_) if slot.stop.is_cancelled() => {}
            Err(e) => {
                tracing::warn!(peer = slot.peer, half, "cluster sync failed: {e}");
                slot.set_error(Some(format!("sync: {e}")));
            }
        }
        slot.up.store(false, Ordering::SeqCst);
        slot.set_conn(None);
        since
    }

    fn may_link(&self, peer: &str) -> bool {
        self.linkable(&self.log.state()).contains(peer)
    }

    pub fn open_reverse(&self, peer: &str, conn: &ConnHandle) -> ApiResult<ReverseOpen> {
        if !self.may_link(peer) {
            return Err(ApiError::forbidden(format!("no link to host {peer}")));
        }
        let (channel, rx) = conn.open_upload();
        let tunnel = format!("tun_{}", secret(16));
        let mut tunnels = lock(&self.tunnels);
        tunnels.retain(|_, t| t.at.elapsed() < TUNNEL_CLAIM);
        tunnels.insert(
            tunnel.clone(),
            Tunnel {
                peer: peer.into(),
                rx,
                at: Instant::now(),
            },
        );
        Ok(ReverseOpen { tunnel, channel })
    }

    pub fn accept_reverse(self: &Arc<Self>, peer: &str, tunnel: &str) -> ApiResult<Subscription> {
        let t = lock(&self.tunnels)
            .remove(tunnel)
            .filter(|t| t.peer == peer)
            .ok_or_else(|| ApiError::not_found(format!("no tunnel {tunnel} from {peer}")))?;
        if !self.may_link(peer) {
            return Err(ApiError::forbidden(format!("no link to host {peer}")));
        }
        let (near, far) = tokio::io::duplex(TUNNEL_CHUNK);
        let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
        let (mut far_rd, mut far_wr) = tokio::io::split(far);
        let mut rx = t.rx;
        tokio::spawn(async move {
            while let Some(b) = rx.recv().await {
                if far_wr.write_all(&b).await.is_err() {
                    break;
                }
            }
            let _ = far_wr.shutdown().await;
        });
        tokio::spawn(async move {
            let mut buf = vec![0u8; TUNNEL_CHUNK];
            loop {
                match far_rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if out_tx
                            .send(Bytes::copy_from_slice(&buf[..n]))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        let (flood, flood_rx) = mpsc::unbounded_channel();
        let slot = Arc::new(LinkSlot {
            peer: peer.into(),
            address: String::new(),
            reverse: true,
            stop: self.ctx.cancel.child_token(),
            wake: Notify::new(),
            flood,
            conn: Mutex::new(None),
            up: AtomicBool::new(false),
            accounts: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        if let Some(old) = lock(&self.reverse).insert(peer.into(), slot.clone()) {
            old.stop.cancel();
        }
        tokio::spawn(self.clone().run_reverse(slot, flood_rx, near));
        self.wake_outbound(peer);

        let bytes = futures::stream::unfold(out_rx, |mut rx| async move {
            rx.recv().await.map(|b| (SubEvent::Bytes(b), rx))
        });
        let end = futures::stream::once(async {
            SubEvent::Closed(ApiError::unavailable("reverse link closed"))
        });
        Ok(Subscription {
            snapshot: None,
            seq: 0,
            binary: true,
            watch: None,
            events: bytes.chain(end).boxed(),
        })
    }

    async fn run_reverse(
        self: Arc<Self>,
        slot: Arc<LinkSlot>,
        mut flood: mpsc::UnboundedReceiver<Vec<Entry>>,
        io: tokio::io::DuplexStream,
    ) {
        let connected = async {
            let secret = self
                .link_secret()
                .ok_or_else(|| ApiError::internal("this host has no link token"))?;
            let connect = Client::connect_stream(REVERSE_URL, &secret, io, LINK_PING, LINK_IDLE);
            let client = match tokio::time::timeout(self.sync_timeout, connect).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    let msg = format!("reverse link: {e}");
                    return Err(if paseo_core::client::is_unauthorized(&e) {
                        ApiError::new(code::UNAUTHORIZED, msg)
                    } else {
                        ApiError::unavailable(msg)
                    });
                }
                Err(_) => return Err(ApiError::unavailable("reverse link: no welcome")),
            };
            if client.welcome.host != slot.peer {
                client.close();
                return Err(ApiError::conflict(format!(
                    "the reverse link answers as host {}, expected {}",
                    client.welcome.host, slot.peer
                )));
            }
            Ok(client)
        };
        let conn = tokio::select! {
            _ = slot.stop.cancelled() => None,
            r = connected => match r {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::debug!(peer = slot.peer, "{e}");
                    slot.set_error(Some(e.message));
                    None
                }
            },
        };
        if let Some(conn) = conn {
            self.session(&slot, conn, &mut flood).await;
        }
        slot.stop.cancel();
        slot.up.store(false, Ordering::SeqCst);
        slot.set_conn(None);
        {
            let mut reverse = lock(&self.reverse);
            if reverse
                .get(&slot.peer)
                .is_some_and(|s| Arc::ptr_eq(s, &slot))
            {
                reverse.remove(&slot.peer);
            }
        }
        self.wake_outbound(&slot.peer);
        self.hosts_dirty.notify_one();
    }

    async fn offer_reverse(self: Arc<Self>, peer: String, conn: Client, stop: CancellationToken) {
        let mut backoff = BACKOFF_MIN;
        loop {
            let started = Instant::now();
            if let Err(e) = self.carry_reverse(&conn).await {
                tracing::debug!(peer, "reverse link: {e}");
            }
            if started.elapsed() >= STABLE_UP {
                backoff = BACKOFF_MIN;
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = conn.closed() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(BACKOFF_RECENT_MAX);
        }
    }

    async fn carry_reverse(&self, conn: &Client) -> ApiResult<()> {
        let addr = self
            .ctx
            .self_addr()
            .ok_or_else(|| ApiError::unavailable("this host has no TCP listener"))?;
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| ApiError::unavailable(format!("connect {addr}: {e}")))?;
        let _ = tcp.set_nodelay(true);
        let open = tokio::time::timeout(
            self.sync_timeout,
            conn.call("cluster.reverse.open", json!({}), None),
        )
        .await
        .map_err(|_| ApiError::unavailable("cluster.reverse.open: no reply"))??;
        let open: ReverseOpen = serde_json::from_value(open).map_err(internal)?;
        let mut sub = conn
            .subscribe(
                "cluster.reverse",
                json!({"tunnel": open.tunnel}),
                None,
                None,
            )
            .await?;
        let (mut rd, mut wr) = tcp.into_split();
        let up = async {
            let mut buf = vec![0u8; TUNNEL_CHUNK];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let b = Bytes::copy_from_slice(&buf[..n]);
                        if conn.upload(open.channel, b, false).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        let down = async {
            while let Some(ClientEvent::Bytes(b)) = sub.events.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = up => {}
            _ = down => {}
            _ = conn.closed() => {}
        }
        let _ = conn.upload(open.channel, Bytes::new(), true).await;
        let _ = conn.unsubscribe(sub.id).await;
        Ok(())
    }

    async fn serve_link(
        &self,
        slot: &LinkSlot,
        conn: &Client,
        flood: &mut mpsc::UnboundedReceiver<Vec<Entry>>,
    ) -> ApiResult<()> {
        let r = self.serve_link_inner(slot, conn, flood).await;
        if slot.stop.is_cancelled() { Ok(()) } else { r }
    }

    async fn serve_link_inner(
        &self,
        slot: &LinkSlot,
        conn: &Client,
        flood: &mut mpsc::UnboundedReceiver<Vec<Entry>>,
    ) -> ApiResult<()> {
        let mut full_at = Instant::now() + self.anti_entropy;
        loop {
            tokio::select! {
                _ = slot.stop.cancelled() => return Ok(()),
                _ = conn.closed() => return Ok(()),
                _ = tokio::time::sleep_until(full_at) => {
                    full_at = Instant::now() + self.anti_entropy;
                    self.push_full(slot, conn).await?;
                    self.exchange_reports(slot, conn).await?;
                }
                Some(mut entries) = flood.recv() => {
                    while let Ok(more) = flood.try_recv() {
                        entries.extend(more);
                    }
                    if !self.has_accounts(&slot.peer, slot.accounts.load(Ordering::SeqCst)) {
                        entries.retain(for_older_build);
                    }
                    if entries.is_empty() {
                        continue;
                    }
                    let params = json!({"entries": entries, "full": false});
                    self.sync_call(slot, conn, params).await?;
                }
            }
        }
    }

    async fn sync_call(&self, slot: &LinkSlot, conn: &Client, params: Value) -> ApiResult<Value> {
        let call = conn.call("cluster.sync", params, None);
        bounded(&slot.stop, self.sync_timeout, "cluster.sync", call).await
    }

    async fn push_full(&self, slot: &LinkSlot, conn: &Client) -> ApiResult<()> {
        let peer = &slot.peer;
        let mut entries: Vec<Entry> = self.log.state().entries().cloned().collect();
        let mut withheld = Vec::new();
        if !self.has_accounts(peer, slot.accounts.load(Ordering::SeqCst)) {
            (entries, withheld) = entries.into_iter().partition(for_older_build);
        }
        let params = json!({
            "entries": entries,
            "full": true,
            "capabilities": [ACCOUNTS_CAPABILITY],
        });
        let res = self.sync_call(slot, conn, params).await?;
        let said = res
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|c| c == ACCOUNTS_CAPABILITY));
        slot.accounts.store(said, Ordering::SeqCst);
        let back: Vec<Entry> =
            serde_json::from_value(res.get("entries").cloned().unwrap_or(Value::Null))
                .unwrap_or_default();
        self.log
            .merge_remote(back, Some(peer.to_string()))
            .await
            .map_err(internal)?;
        if !withheld.is_empty() && self.has_accounts(peer, said) {
            let params = json!({"entries": withheld, "full": false});
            self.sync_call(slot, conn, params).await?;
        }
        Ok(())
    }

    pub fn start(self: &Arc<Self>) {
        let cancel = self.ctx.cancel.clone();

        if let Some(mut rx) = lock(&self.flood_rx).take() {
            let this = self.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                loop {
                    let flood = tokio::select! {
                        _ = cancel.cancelled() => break,
                        f = rx.recv() => match f { Some(f) => f, None => break },
                    };
                    for slot in this.halves() {
                        if flood.from.as_deref() != Some(slot.peer.as_str())
                            && slot.conn().is_some()
                        {
                            let _ = slot.flood.send(flood.entries.clone());
                        }
                    }
                }
            });
        }

        {
            let this = self.clone();
            let cancel = cancel.clone();
            let mut rx = self.log.watch();
            tokio::spawn(async move {
                let mut prev = BTreeMap::new();
                let mut prev_accounts = BTreeMap::new();
                loop {
                    let state = rx.borrow_and_update().clone();
                    let tokens = state.tokens();
                    let removed = state.member(this.me()).is_some_and(|m| m.removed);
                    for (id, rec) in &tokens {
                        let own_revoked = removed
                            && rec.revoked_at.is_some()
                            && rec.issuer.as_deref() == Some(this.me());
                        if prev.get(id) != Some(rec)
                            && !own_revoked
                            && let Err(e) = this.ctx.auth.import_client(rec.clone()).await
                        {
                            tracing::warn!("import token {id}: {e}");
                        }
                    }
                    prev = tokens;
                    let accounts = state.accounts();
                    for (id, rec) in &accounts {
                        if prev_accounts.get(id) != Some(rec)
                            && let Err(e) = this.ctx.auth.import_account(rec.clone()).await
                        {
                            tracing::warn!("import account {id}: {e}");
                        }
                    }
                    prev_accounts = accounts;
                    this.reconcile(&state);
                    if removed {
                        tracing::info!("this host was removed from the cluster; forgetting it");
                        if let Err(e) = this.reset().await {
                            tracing::warn!("forget the cluster: {e}");
                        }
                    }
                    this.hosts_dirty.notify_one();
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        r = rx.changed() => if r.is_err() { break },
                    }
                }
            });
        }

        {
            let this = self.clone();
            let cancel = cancel.clone();
            let mut ev = self.ctx.events.subscribe();
            tokio::spawn(async move {
                if let Err(e) = this.sync_tokens().await {
                    tracing::warn!("token sync: {e}");
                }
                if let Err(e) = this.sync_accounts(None).await {
                    tracing::warn!("account sync: {e}");
                }
                let mut retry = tokio::time::interval(ACCOUNT_RETRY);
                retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let (tokens, accounts) = tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = retry.tick() => {
                            if this.unsent_tokens.load(Ordering::SeqCst)
                                && let Err(e) = this.sync_tokens().await
                            {
                                tracing::warn!("token sync: {e}");
                            }
                            let unsent: Vec<String> =
                                lock(&this.unsent_accounts).drain().collect();
                            for id in unsent {
                                if let Err(e) = this.sync_accounts(Some(&id)).await {
                                    tracing::warn!("account sync: {e}");
                                }
                            }
                            (false, Some(None))
                        }
                        r = ev.recv() => match r {
                            Ok(e) if e.kind == paseo_core::auth::TOKEN_CHANGED => (true, None),
                            Ok(e) if e.kind == paseo_core::auth::ACCOUNTS_CHANGED
                                && e.data["replicated"] != true =>
                            {
                                match e.data["account_id"].as_str() {
                                    Some(id) => (false, Some(Some(id.to_string()))),
                                    None => (false, None),
                                }
                            }
                            Ok(_) => (false, None),
                            Err(broadcast::error::RecvError::Lagged(_)) => (true, Some(None)),
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                    };
                    if tokens && let Err(e) = this.sync_tokens().await {
                        tracing::warn!("token sync: {e}");
                    }
                    if let Some(only) = accounts
                        && let Err(e) = this.sync_accounts(only.as_deref()).await
                    {
                        tracing::warn!("account sync: {e}");
                    }
                }
            });
        }

        {
            let this = self.clone();
            tokio::spawn(async move {
                let mut last = BTreeMap::new();
                let mut samples = tokio::time::interval(LINK_PING);
                samples.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    this.refresh_own_report();
                    this.publish_hosts(&mut last).await;
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = this.hosts_dirty.notified() => {}
                        _ = samples.tick() => {}
                    }
                }
            });
        }
    }
}

#[async_trait]
impl Router for Cluster {
    async fn call(
        &self,
        host: &str,
        caller: &Caller,
        method: &str,
        params: Value,
    ) -> ApiResult<Value> {
        if matches!(caller, Caller::Internal)
            && matches!(method, "agent.subscription.observe" | "agent.notice")
            && self
                .log
                .state()
                .member(host)
                .is_some_and(|member| member.removed)
        {
            return Err(ApiError::new(
                "host_removed",
                format!("Host {host} was removed"),
            ));
        }
        if let Caller::Agent { host: owner, .. } = caller {
            if owner != self.me() && matches!(method, "agent.timeline.page" | "agent.create") {
                return crate::dispatch::callback(self, owner, host, method, params).await;
            }
            if owner == self.me() {
                let target = self.resolve_host(host);
                let grant = self.dispatch.begin(self, caller, &target, method, &params);
                let call = self.forward_call(&target, caller.clone(), method, params, 0);
                return paseo_core::origin::with_dispatch(
                    grant.as_ref().map(|g| g.id.clone()),
                    call,
                )
                .await;
            }
        }
        self.forward_call(host, as_sent(caller, self.me()), method, params, 0)
            .await
    }

    async fn subscribe(
        &self,
        host: &str,
        caller: &Caller,
        topic: &str,
        params: Value,
        from: Option<u64>,
    ) -> ApiResult<Subscription> {
        self.forward_sub(host, as_sent(caller, self.me()), topic, params, from, 0)
            .await
    }

    fn cluster_id(&self) -> Option<String> {
        self.log.state().cluster().map(|c| c.id)
    }

    fn resolve_host(&self, target: &str) -> String {
        self.resolve(&self.log.state(), target)
    }
}

async fn farewell(
    peer: String,
    address: String,
    conn: Option<Client>,
    secret: Option<String>,
    entries: Vec<Entry>,
) {
    let send = async {
        let client = match (conn, secret) {
            (Some(c), _) => c,
            (None, Some(secret)) => Client::connect(&address, &secret)
                .await
                .map_err(|e| ApiError::unavailable(format!("connect {address}: {e}")))?,
            (None, None) => return Ok(()),
        };
        let params = json!({"entries": entries, "full": false});
        let r = client.call("cluster.sync", params, None).await;
        client.close();
        r.map(|_| ())
    };
    match tokio::time::timeout(FAREWELL, send).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::debug!(peer, "farewell sync: {e}"),
        Err(_) => tracing::debug!(peer, "farewell sync timed out"),
    }
}

pub(crate) async fn dial(home: &std::path::Path, address: &str, token: &str) -> ApiResult<Client> {
    let client = crate::et::connect(
        home,
        address,
        token,
        paseo_core::server::PING_INTERVAL,
        paseo_core::server::IDLE_TIMEOUT,
    )
    .await
    .map_err(|e| ApiError::unavailable(format!("connect {address}: {e}")))?;
    Ok(client)
}

async fn dial_link(home: &std::path::Path, address: &str, token: &str) -> ApiResult<Client> {
    let client = crate::et::connect(home, address, token, LINK_PING, LINK_IDLE)
        .await
        .map_err(|e| {
            let msg = format!("connect {address}: {e}");
            if paseo_core::client::is_unauthorized(&e) {
                ApiError::new(code::UNAUTHORIZED, msg)
            } else {
                ApiError::unavailable(msg)
            }
        })?;
    Ok(client)
}

pub(crate) fn for_older_build(e: &Entry) -> bool {
    match &e.value {
        EntryValue::Account(_) => false,
        EntryValue::Token { account_id, .. } => e.removed || is_owner(account_id.as_deref()),
        _ => true,
    }
}

pub(crate) fn is_owner(account: Option<&str>) -> bool {
    account.is_none_or(|a| a == paseo_core::auth::OWNER_ACCOUNT)
}

pub(crate) struct AccountsGate(pub std::sync::Weak<Cluster>);

impl paseo_core::auth::AccountGate for AccountsGate {
    fn may_add_accounts(&self) -> Result<(), String> {
        match self.0.upgrade() {
            Some(c) => c.check_accounts_capable(),
            None => Ok(()),
        }
    }
}

fn cut_on(
    events: BoxStream<'static, SubEvent>,
    cut: CancellationToken,
) -> BoxStream<'static, SubEvent> {
    let closed = futures::stream::once(async {
        SubEvent::Closed(ApiError::unavailable(
            "the account's permissions changed; subscribe again",
        ))
    });
    let stop = Box::pin(async move { cut.cancelled_owned().await });
    events.take_until(stop).chain(closed).boxed()
}

fn as_sent(caller: &Caller, me: &str) -> Caller {
    match caller {
        Caller::Internal => Caller::Peer { host: me.into() },
        c => c.clone(),
    }
}

struct Unsub {
    client: Client,
    id: u64,
}

impl Drop for Unsub {
    fn drop(&mut self) {
        let (client, id) = (self.client.clone(), self.id);
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                let _ = client.unsubscribe(id).await;
            });
        }
    }
}

fn remote_subscription(handle: SubHandle, conn: Client) -> Subscription {
    let first = handle.first;
    let st = (
        handle.events,
        conn.clone(),
        Unsub {
            client: conn,
            id: handle.id,
        },
        false,
    );
    let events: BoxStream<'static, SubEvent> =
        futures::stream::unfold(st, |(mut rx, link, guard, done)| async move {
            if done {
                return None;
            }
            loop {
                let ev = tokio::select! {
                    m = rx.recv() => m,
                    _ = link.closed() => None,
                };
                let (out, end) = match ev {
                    Some(ClientEvent::Bytes(b)) => (SubEvent::Bytes(b), false),
                    Some(ClientEvent::Msg(m)) => {
                        let m = *m;
                        if let Some(e) = m.closed {
                            (SubEvent::Closed(e), true)
                        } else if m.resync.is_some() {
                            (SubEvent::Resync, true)
                        } else if let Some(delta) = m.delta {
                            (
                                SubEvent::Delta {
                                    seq: m.seq.unwrap_or(0),
                                    delta,
                                },
                                false,
                            )
                        } else {
                            continue;
                        }
                    }
                    None => (
                        SubEvent::Closed(ApiError::unavailable("link to the host was lost")),
                        true,
                    ),
                };
                return Some((out, (rx, link, guard, end)));
            }
        })
        .boxed();
    Subscription {
        snapshot: first.snapshot,
        seq: first.seq.unwrap_or(0),
        binary: first.channel.is_some(),
        watch: None,
        events,
    }
}

async fn bounded<T>(
    stop: &CancellationToken,
    limit: Duration,
    method: &str,
    fut: impl Future<Output = ApiResult<T>>,
) -> ApiResult<T> {
    tokio::select! {
        _ = stop.cancelled() => Err(ApiError::cancelled()),
        r = tokio::time::timeout(limit, fut) => r.unwrap_or_else(|_| {
            Err(ApiError::unavailable(format!(
                "{method}: no reply within {}s",
                limit.as_secs_f32()
            )))
        }),
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;

    #[tokio::test]
    async fn hung_dial_fails_within_budget_and_the_next_dial_succeeds() {
        let stop = CancellationToken::new();
        let budget = Duration::from_millis(60);
        let cap = Duration::from_millis(30);
        let mut backoff = Duration::from_millis(5);
        let mut attempt = 0u32;
        let started = std::time::Instant::now();
        let connected = loop {
            attempt += 1;
            let dial = async move {
                if attempt == 1 {
                    std::future::pending::<ApiResult<u32>>().await
                } else {
                    Ok(attempt)
                }
            };
            match bounded(&stop, budget, "dial", dial).await {
                Ok(n) => break n,
                Err(_) => {
                    tokio::time::sleep(retry_wait(backoff, cap)).await;
                    backoff *= 2;
                }
            }
        };
        assert_eq!(connected, 2);
        assert!(started.elapsed() < budget + cap + Duration::from_millis(100));
    }

    #[test]
    fn retry_wait_is_capped() {
        assert_eq!(
            retry_wait(Duration::from_secs(16), BACKOFF_MAX),
            Duration::from_secs(16)
        );
        assert_eq!(
            retry_wait(Duration::from_secs(480), BACKOFF_MAX),
            BACKOFF_MAX
        );
        assert!(BACKOFF_MAX <= Duration::from_secs(30));
    }

    #[tokio::test]
    async fn stalled_call_times_out() {
        let stop = CancellationToken::new();
        let r = bounded(
            &stop,
            Duration::from_millis(50),
            "x",
            std::future::pending::<ApiResult<()>>(),
        )
        .await;
        assert_eq!(r.err().map(|e| e.code), Some(code::UNAVAILABLE.to_string()));
    }

    #[tokio::test]
    async fn stalled_call_gives_up_on_stop() {
        let stop = CancellationToken::new();
        let s = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            s.cancel();
        });
        let r = bounded(
            &stop,
            Duration::from_secs(3600),
            "x",
            std::future::pending::<ApiResult<()>>(),
        )
        .await;
        assert_eq!(r.err().map(|e| e.code), Some(code::CANCELLED.to_string()));
    }

    #[tokio::test]
    async fn prompt_reply_passes_through() -> ApiResult<()> {
        let stop = CancellationToken::new();
        let v = bounded(&stop, Duration::from_secs(1), "x", async { Ok(7) }).await?;
        assert_eq!(v, 7);
        Ok(())
    }
}
