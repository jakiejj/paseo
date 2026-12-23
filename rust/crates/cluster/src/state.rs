//! The replicated cluster record (D11): a set of independent entries.
//!
//! Each entry merges on its own: the newer write wins, ordered by
//! `(at, origin)`, or for an account by `(version, origin)`. Removing a
//! member, a token or an account is a permanent tombstone: it beats any
//! live write, and between two tombstones the newer one wins.
//! Links are plain last-write-wins, so an unlinked pair can be linked again.
//! That makes merging commutative and idempotent, so hosts can flood entries
//! in any order and converge.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use paseo_core::auth::{AccountRecord, ClientTokenRecord};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryValue {
    Cluster {
        id: String,
        name: String,
        ntfy_topic: String,
    },
    Member {
        host_id: String,
        name: String,
        #[serde(default)]
        address: Option<String>,
    },
    Link {
        a: String,
        b: String,
    },
    /// A client token, hash only.
    Token {
        id: String,
        name: String,
        hash: String,
        created_at: i64,
        #[serde(default)]
        revoked_at: Option<i64>,
        /// Host that issued the token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issuer: Option<String>,
        /// The account it belongs to; unset in entries from older builds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
    },
    /// An account other than the owner (docs/rs-accounts.md, "Routed
    /// authority"). Older builds cannot parse it, so it is only written
    /// while every live member has [`crate::runtime::ACCOUNTS_CAPABILITY`].
    /// A revoked account is a permanent tombstone.
    Account(AccountRecord),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct Entry {
    pub key: String,
    pub value: EntryValue,
    /// Unix millis of the write, monotonic per origin.
    pub at: i64,
    /// Host that wrote it; breaks timestamp ties.
    pub origin: String,
    #[serde(default)]
    pub removed: bool,
    /// An account's write count: one more than the highest the writer had
    /// seen. Accounts order by it, not by `at`, so a narrowing cannot lose
    /// to an earlier write stamped by a clock that runs ahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
}

impl Entry {
    fn newer_than(&self, other: &Entry) -> bool {
        // COMPAT(account-version): added 2026-12-21, remove after
        // 2027-06-30. Account entries written before versions have none: any
        // versioned write supersedes them, and among themselves they keep
        // `(at, origin)`. A member on that build orders by `at` and drops
        // `version` when it relays, so update every member.
        match (self.version.unwrap_or(0), other.version.unwrap_or(0)) {
            (0, 0) => (self.at, &self.origin) > (other.at, &other.origin),
            (a, b) if a != b => a > b,
            _ => (&self.origin, self.at) > (&other.origin, other.at),
        }
    }

    /// Members and tokens stay removed for good; links can come back.
    fn permanent_tombstone(&self) -> bool {
        self.removed && !matches!(self.value, EntryValue::Link { .. })
    }
}

/// Typed changes, applied deterministically. A consensus log would replicate
/// exactly these.
#[derive(Debug, Clone, PartialEq)]
pub enum ClusterCmd {
    Create {
        id: String,
        name: String,
        ntfy_topic: String,
    },
    AddMember {
        host_id: String,
        name: String,
        address: Option<String>,
    },
    RemoveMember {
        host_id: String,
    },
    AddLink {
        /// Only the initiating daemon can use this route. Never replicate it.
        dial_address: Option<String>,
        a: String,
        b: String,
    },
    RemoveLink {
        a: String,
        b: String,
    },
    /// Insert or revoke (when `revoked_at` is set) a client token.
    PutToken(ClientTokenRecord),
    /// Insert, change or revoke (when `revoked_at` is set) an account.
    PutAccount(AccountRecord),
}

pub fn member_key(host: &str) -> String {
    format!("member/{host}")
}

pub fn account_key(id: &str) -> String {
    format!("account/{id}")
}

pub fn link_key(a: &str, b: &str) -> String {
    let (a, b) = sorted(a, b);
    format!("link/{a}/{b}")
}

fn sorted<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a <= b { (a, b) } else { (b, a) }
}

impl ClusterCmd {
    /// Turn the command into the entry it writes, stamped `(at, origin)`.
    pub fn into_entry(self, state: &ClusterState, at: i64, origin: &str) -> Result<Entry, String> {
        let entry = |key: String, value: EntryValue, removed: bool| Entry {
            key,
            value,
            at,
            origin: origin.to_string(),
            removed,
            version: None,
        };
        Ok(match self {
            ClusterCmd::Create {
                id,
                name,
                ntfy_topic,
            } => {
                if let Some(c) = state.cluster() {
                    return Err(format!("this host already belongs to cluster {}", c.id));
                }
                entry(
                    "cluster".into(),
                    EntryValue::Cluster {
                        id,
                        name,
                        ntfy_topic,
                    },
                    false,
                )
            }
            ClusterCmd::AddMember {
                host_id,
                name,
                address,
            } => entry(
                member_key(&host_id),
                EntryValue::Member {
                    host_id,
                    name,
                    address,
                },
                false,
            ),
            ClusterCmd::RemoveMember { host_id } => {
                let value = state
                    .entries
                    .get(&member_key(&host_id))
                    .map(|e| e.value.clone())
                    .unwrap_or(EntryValue::Member {
                        host_id: host_id.clone(),
                        name: host_id.clone(),
                        address: None,
                    });
                entry(member_key(&host_id), value, true)
            }
            ClusterCmd::AddLink { a, b, .. } | ClusterCmd::RemoveLink { a, b } if a == b => {
                return Err("a host cannot link to itself".into());
            }
            ClusterCmd::AddLink { a, b, .. } => {
                let (x, y) = sorted(&a, &b);
                entry(
                    link_key(x, y),
                    EntryValue::Link {
                        a: x.into(),
                        b: y.into(),
                    },
                    false,
                )
            }
            ClusterCmd::RemoveLink { a, b } => {
                let (x, y) = sorted(&a, &b);
                entry(
                    link_key(x, y),
                    EntryValue::Link {
                        a: x.into(),
                        b: y.into(),
                    },
                    true,
                )
            }
            ClusterCmd::PutToken(r) => {
                let removed = r.revoked_at.is_some();
                entry(
                    format!("token/{}", r.id),
                    EntryValue::Token {
                        id: r.id,
                        name: r.name,
                        hash: r.hash,
                        created_at: r.created_at,
                        revoked_at: r.revoked_at,
                        issuer: r.issuer,
                        account_id: r.account_id,
                    },
                    removed,
                )
            }
            ClusterCmd::PutAccount(r) => {
                if r.id == paseo_core::auth::OWNER_ACCOUNT {
                    return Err(
                        "the owner account is seeded on every host; it never travels".into(),
                    );
                }
                let removed = r.revoked_at.is_some();
                let key = account_key(&r.id);
                let seen = state.get(&key).and_then(|e| e.version).unwrap_or(0);
                Entry {
                    version: Some(seen + 1),
                    ..entry(key, EntryValue::Account(r), removed)
                }
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClusterRecord {
    pub id: String,
    pub name: String,
    pub ntfy_topic: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MemberInfo {
    pub host_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LinkInfo {
    pub a: String,
    pub b: String,
    pub removed: bool,
}

/// What one link costs a route.
#[derive(Debug, Clone, Copy)]
pub struct LinkCost {
    pub ms: u32,
    /// False when `ms` stands in for a link without a ping sample.
    pub measured: bool,
}

/// The cheapest path to a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub hops: u32,
    /// The neighbour the path starts with.
    pub first: String,
    /// Summed ping times, or `None` while a link on the path is unmeasured.
    pub cost_ms: Option<u32>,
}

/// The committed cluster record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClusterState {
    entries: BTreeMap<String, Entry>,
    pub(crate) local_dials: BTreeMap<String, String>,
}

impl ClusterState {
    /// Merge one entry. Returns true when the state changed.
    pub fn merge(&mut self, e: Entry) -> bool {
        let wins = match self.entries.get(&e.key) {
            None => true,
            Some(cur) if *cur == e => false,
            Some(cur) => match (cur.permanent_tombstone(), e.permanent_tombstone()) {
                (true, false) => false,
                (false, true) => true,
                _ => e.newer_than(cur),
            },
        };
        if wins {
            if e.removed {
                self.local_dials.remove(&e.key);
            }
            self.entries.insert(e.key.clone(), e);
        }
        wins
    }

    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key)
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    pub fn cluster(&self) -> Option<ClusterRecord> {
        match self.entries.get("cluster").map(|e| &e.value) {
            Some(EntryValue::Cluster {
                id,
                name,
                ntfy_topic,
            }) => Some(ClusterRecord {
                id: id.clone(),
                name: name.clone(),
                ntfy_topic: ntfy_topic.clone(),
            }),
            _ => None,
        }
    }

    pub fn members(&self) -> Vec<MemberInfo> {
        self.entries
            .values()
            .filter_map(|e| match &e.value {
                EntryValue::Member {
                    host_id,
                    name,
                    address,
                } => Some(MemberInfo {
                    host_id: host_id.clone(),
                    name: name.clone(),
                    address: address.clone(),
                    removed: e.removed,
                }),
                _ => None,
            })
            .collect()
    }

    /// `wanted`, or `wanted-2`, `wanted-3`, … when a live member already has
    /// that name, so `--host <name>` tells members apart (two daemons on one
    /// machine both default to its hostname). A removed member's name is free.
    pub fn unique_member_name(&self, wanted: &str) -> String {
        let taken: HashSet<String> = self
            .members()
            .into_iter()
            .filter(|m| !m.removed)
            .map(|m| m.name)
            .collect();
        if !taken.contains(wanted) {
            return wanted.to_string();
        }
        (2..)
            .map(|n| format!("{wanted}-{n}"))
            .find(|n| !taken.contains(n))
            .unwrap_or_else(|| wanted.to_string())
    }

    pub fn member(&self, host: &str) -> Option<MemberInfo> {
        self.members().into_iter().find(|m| m.host_id == host)
    }

    pub fn is_live_member(&self, host: &str) -> bool {
        self.member(host).is_some_and(|m| !m.removed)
    }

    pub fn links(&self) -> Vec<LinkInfo> {
        self.entries
            .values()
            .filter_map(|e| match &e.value {
                EntryValue::Link { a, b } => Some(LinkInfo {
                    a: a.clone(),
                    b: b.clone(),
                    removed: e.removed,
                }),
                _ => None,
            })
            .collect()
    }

    /// Links that are not removed and whose ends are both live members.
    pub fn live_links(&self) -> Vec<(String, String)> {
        self.links()
            .into_iter()
            .filter(|l| !l.removed && self.is_live_member(&l.a) && self.is_live_member(&l.b))
            .map(|l| (l.a, l.b))
            .collect()
    }

    /// Live neighbours of `host`.
    pub fn neighbours(&self, host: &str) -> Vec<String> {
        self.live_links()
            .into_iter()
            .filter_map(|(a, b)| {
                if a == host {
                    Some(b)
                } else if b == host {
                    Some(a)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn tokens(&self) -> BTreeMap<String, ClientTokenRecord> {
        self.entries
            .values()
            .filter_map(|e| match &e.value {
                EntryValue::Token {
                    id,
                    name,
                    hash,
                    created_at,
                    revoked_at,
                    issuer,
                    account_id,
                } => Some((
                    id.clone(),
                    ClientTokenRecord {
                        id: id.clone(),
                        name: name.clone(),
                        hash: hash.clone(),
                        created_at: *created_at,
                        revoked_at: *revoked_at,
                        issuer: issuer.clone(),
                        account_id: account_id.clone(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    /// Replicated accounts by id.
    pub fn accounts(&self) -> BTreeMap<String, AccountRecord> {
        self.entries
            .values()
            .filter_map(|e| match &e.value {
                EntryValue::Account(a) => Some((a.id.clone(), a.clone())),
                _ => None,
            })
            .collect()
    }

    /// Cheapest first, then fewest hops and first host ID. With a destination,
    /// stop as soon as its route wins: every further hop adds positive cost.
    pub fn routes(
        &self,
        me: &str,
        connected: &HashSet<String>,
        reported: &HashMap<String, HashSet<String>>,
        target: Option<&str>,
        max_hops: u32,
        cost: impl Fn(&str, &str) -> Option<LinkCost>,
    ) -> HashMap<String, Route> {
        let reports = |x: &str, y: &str| reported.get(x).is_some_and(|up| up.contains(y));
        let links = self.live_links();
        let mut neighbours: HashMap<&str, Vec<&str>> = HashMap::new();
        for (a, b) in &links {
            let up = if a == me {
                connected.contains(b)
            } else if b == me {
                connected.contains(a)
            } else {
                reports(a, b) && reports(b, a)
            };
            if up {
                neighbours.entry(a).or_default().push(b);
                neighbours.entry(b).or_default().push(a);
            }
        }

        // Settle the destination before equally costly partial paths.
        let mut queue = BinaryHeap::from([Reverse((0_u64, true, 0_u32, me, me, true))]);
        let mut routes = HashMap::new();
        let mut expanded = HashMap::new();
        while let Some(Reverse((total, _, hops, first, host, measured))) = queue.pop() {
            // A costlier but shorter prefix can still reach peers beyond the
            // cheaper prefix's remaining hop budget.
            if expanded.get(host).is_some_and(|&depth| depth <= hops) {
                continue;
            }
            expanded.insert(host, hops);
            if host != me {
                routes.entry(host.to_owned()).or_insert_with(|| Route {
                    hops,
                    first: first.to_owned(),
                    cost_ms: measured.then(|| u32::try_from(total).unwrap_or(u32::MAX)),
                });
                if Some(host) == target {
                    break;
                }
            }
            if hops == max_hops {
                continue;
            }
            for &next in neighbours.get(host).into_iter().flatten() {
                if expanded.get(next).is_some_and(|&depth| depth <= hops + 1) {
                    continue;
                }
                let Some(link) = cost(host, next) else {
                    continue;
                };
                let first = if host == me { next } else { first };
                queue.push(Reverse((
                    total + u64::from(link.ms.max(1)),
                    Some(next) != target,
                    hops + 1,
                    first,
                    next,
                    measured && link.measured,
                )));
            }
        }
        routes
    }
}

/// The command that makes this host's member record carry `name`. `None` when this host is not
/// a live member, the record already has the name, or another live member holds it. The record's
/// address is kept, so the announcement never drops how peers dial this host.
pub fn name_announcement(state: &ClusterState, me: &str, name: &str) -> Option<ClusterCmd> {
    let member = state.member(me)?;
    if member.removed || member.name == name {
        return None;
    }
    let taken = state
        .members()
        .iter()
        .any(|m| !m.removed && m.host_id != me && m.name == name);
    if taken {
        return None;
    }
    Some(ClusterCmd::AddMember {
        host_id: me.into(),
        name: name.into(),
        address: member.address,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_announced_after_a_restart_reaches_the_creator() -> anyhow::Result<()> {
        let mut creator = ClusterState::default();
        let add = |h: &str, name: &str, address: Option<&str>| ClusterCmd::AddMember {
            host_id: h.into(),
            name: name.into(),
            address: address.map(String::from),
        };
        creator.merge(
            add("creator", "box", None)
                .into_entry(&creator, 1, "creator")
                .expect("entry"),
        );
        // m1 joined under the default name, so the creator stores "host" with m1's address.
        creator.merge(
            add("m1", "host", Some("ws://m1"))
                .into_entry(&creator, 2, "creator")
                .expect("entry"),
        );
        // m1 restarts with its configured name and announces it.
        let m1 = creator.clone();
        let cmd = name_announcement(&m1, "m1", "m1pro").expect("the record is stale");
        creator.merge(cmd.into_entry(&m1, 3, "m1").expect("entry"));
        let m1_record = creator.member("m1").expect("m1 is a member");
        assert_eq!(m1_record.name, "m1pro");
        assert_eq!(m1_record.address.as_deref(), Some("ws://m1"));
        Ok(())
    }

    #[test]
    fn name_announcement_is_quiet_when_nothing_needs_saying() -> anyhow::Result<()> {
        let mut s = ClusterState::default();
        s.merge(
            ClusterCmd::AddMember {
                host_id: "a".into(),
                name: "box".into(),
                address: None,
            }
            .into_entry(&s, 1, "a")
            .expect("entry"),
        );
        s.merge(
            ClusterCmd::AddMember {
                host_id: "b".into(),
                name: "m1pro".into(),
                address: None,
            }
            .into_entry(&s, 1, "b")
            .expect("entry"),
        );
        assert!(
            name_announcement(&s, "a", "box").is_none(),
            "already has the name"
        );
        assert!(
            name_announcement(&s, "a", "m1pro").is_none(),
            "another live member holds it"
        );
        assert!(name_announcement(&s, "c", "box").is_none(), "not a member");
        Ok(())
    }

    fn apply(s: &mut ClusterState, cmd: ClusterCmd, at: i64, origin: &str) -> bool {
        let e = cmd
            .into_entry(s, at, origin)
            .unwrap_or_else(|e| panic!("{e}"));
        s.merge(e)
    }

    fn add_member(h: &str) -> ClusterCmd {
        ClusterCmd::AddMember {
            host_id: h.into(),
            name: h.into(),
            address: None,
        }
    }

    #[test]
    fn member_names_are_made_unique() {
        let mut s = ClusterState::default();
        let named = |id: &str, name: &str| ClusterCmd::AddMember {
            host_id: id.into(),
            name: name.into(),
            address: None,
        };
        assert_eq!(s.unique_member_name("box"), "box");
        apply(&mut s, named("a", "box"), 1, "a");
        assert_eq!(s.unique_member_name("box"), "box-2");
        assert_eq!(s.unique_member_name("other"), "other");
        apply(&mut s, named("b", "box-2"), 2, "a");
        assert_eq!(s.unique_member_name("box"), "box-3");
        // A removed member's name is free again.
        apply(
            &mut s,
            ClusterCmd::RemoveMember {
                host_id: "a".into(),
            },
            3,
            "b",
        );
        assert_eq!(s.unique_member_name("box"), "box");
    }

    #[test]
    fn newer_write_wins_with_origin_tiebreak() {
        let mut s = ClusterState::default();
        assert!(apply(
            &mut s,
            ClusterCmd::AddMember {
                host_id: "x".into(),
                name: "old".into(),
                address: None
            },
            10,
            "a"
        ));
        // Older write is ignored.
        assert!(!apply(
            &mut s,
            ClusterCmd::AddMember {
                host_id: "x".into(),
                name: "older".into(),
                address: None
            },
            5,
            "z"
        ));
        // Same timestamp: higher origin wins.
        assert!(apply(
            &mut s,
            ClusterCmd::AddMember {
                host_id: "x".into(),
                name: "tie".into(),
                address: None
            },
            10,
            "b"
        ));
        assert_eq!(s.member("x").map(|m| m.name), Some("tie".into()));
        // Re-applying is a no-op.
        let e = s.get(&member_key("x")).cloned();
        assert!(e.is_some_and(|e| !s.clone().merge(e)));
    }

    fn account(permissions: &[paseo_core::Permission]) -> ClusterCmd {
        ClusterCmd::PutAccount(AccountRecord {
            id: "acc_1".into(),
            label: "Ops".into(),
            service: false,
            permissions: paseo_core::PermissionSet::of(permissions),
            created_at: 1,
            revoked_at: None,
        })
    }

    #[test]
    fn an_account_write_beats_what_its_writer_saw_whatever_the_clocks() {
        use paseo_core::Permission::{WorkspaceRead, WorkspaceWrite};
        let day = 86_400_000;
        let mut s = ClusterState::default();
        assert!(apply(&mut s, account(&[WorkspaceRead]), 100, "a"));
        // A grant from a host whose clock runs a day ahead.
        assert!(apply(
            &mut s,
            account(&[WorkspaceRead, WorkspaceWrite]),
            100 + day,
            "b"
        ));
        // A later downgrade stamped by a correct clock still wins.
        let downgrade = account(&[WorkspaceRead]).into_entry(&s, 200, "a");
        let downgrade = downgrade.unwrap_or_else(|e| panic!("{e}"));
        let mut other_order = ClusterState::default();
        assert!(other_order.merge(downgrade.clone()));
        for e in s.entries().cloned().collect::<Vec<_>>() {
            assert!(!other_order.merge(e), "an older write loses in any order");
        }
        assert!(s.merge(downgrade));
        assert_eq!(s, other_order);
        let held = s.accounts().get("acc_1").map(|a| a.permissions);
        assert_eq!(held, Some(paseo_core::PermissionSet::of(&[WorkspaceRead])));
    }

    #[test]
    fn unversioned_account_entries_keep_timestamp_order() {
        use paseo_core::Permission::{WorkspaceRead, WorkspaceWrite};
        let legacy = |cmd: ClusterCmd, at: i64, origin: &str| Entry {
            version: None,
            ..cmd
                .into_entry(&ClusterState::default(), at, origin)
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let mut s = ClusterState::default();
        assert!(s.merge(legacy(account(&[WorkspaceRead]), 100, "a")));
        assert!(s.merge(legacy(account(&[WorkspaceRead, WorkspaceWrite]), 200, "b")));
        assert!(!s.merge(legacy(account(&[WorkspaceRead]), 150, "c")));
        // A versioned write supersedes them all.
        assert!(apply(&mut s, account(&[WorkspaceRead]), 1, "a"));
        assert_eq!(
            s.get(&account_key("acc_1")).and_then(|e| e.version),
            Some(1)
        );
    }

    #[test]
    fn tombstone_survives_concurrent_readd_in_any_order() {
        let mut base = ClusterState::default();
        apply(&mut base, add_member("c"), 1, "a");
        let remove = ClusterCmd::RemoveMember {
            host_id: "c".into(),
        }
        .into_entry(&base, 2, "a");
        let readd = add_member("c").into_entry(&base, 3, "b");
        let (Ok(remove), Ok(readd)) = (remove, readd) else {
            panic!("entries")
        };
        let mut one = base.clone();
        one.merge(remove.clone());
        one.merge(readd.clone());
        let mut two = base.clone();
        two.merge(readd);
        two.merge(remove);
        assert_eq!(one, two);
        assert_eq!(one.member("c").map(|m| m.removed), Some(true));
    }

    #[test]
    fn link_can_be_readded_after_unlink() {
        let mut s = ClusterState::default();
        let link = |removed: bool| {
            if removed {
                ClusterCmd::RemoveLink {
                    a: "a".into(),
                    b: "b".into(),
                }
            } else {
                ClusterCmd::AddLink {
                    dial_address: None,
                    a: "b".into(),
                    b: "a".into(),
                }
            }
        };
        assert!(apply(&mut s, link(false), 1, "a"));
        assert!(apply(&mut s, link(true), 2, "a"));
        assert!(apply(&mut s, link(false), 3, "b"));
        assert_eq!(s.links().first().map(|l| l.removed), Some(false));
        // An older removal arriving late does not undo the re-add.
        assert!(!apply(&mut s, link(true), 2, "z"));
    }

    #[test]
    fn concurrent_tombstones_converge_on_the_newer() {
        let rec = |revoked_at| ClientTokenRecord {
            id: "t1".into(),
            name: "phone".into(),
            hash: "h".into(),
            created_at: 1,
            revoked_at: Some(revoked_at),
            issuer: None,
            account_id: None,
        };
        let base = ClusterState::default();
        let e1 = ClusterCmd::PutToken(rec(100)).into_entry(&base, 100, "a");
        let e2 = ClusterCmd::PutToken(rec(105)).into_entry(&base, 105, "b");
        let (Ok(e1), Ok(e2)) = (e1, e2) else {
            panic!("entries")
        };
        let mut one = base.clone();
        one.merge(e1.clone());
        one.merge(e2.clone());
        let mut two = base.clone();
        two.merge(e2);
        two.merge(e1);
        assert_eq!(one, two);
        assert_eq!(one.tokens().get("t1").and_then(|t| t.revoked_at), Some(105));
    }

    #[test]
    fn create_rejected_when_already_in_cluster() {
        let mut s = ClusterState::default();
        let c = || ClusterCmd::Create {
            id: "c1".into(),
            name: "n".into(),
            ntfy_topic: "t".into(),
        };
        assert!(apply(&mut s, c(), 1, "a"));
        assert!(c().into_entry(&s, 2, "a").is_err());
    }

    #[test]
    fn revoked_token_never_comes_back() {
        let mut s = ClusterState::default();
        let rec = ClientTokenRecord {
            id: "t1".into(),
            name: "phone".into(),
            hash: "h".into(),
            created_at: 1,
            revoked_at: None,
            issuer: None,
            account_id: None,
        };
        apply(
            &mut s,
            ClusterCmd::PutToken(ClientTokenRecord {
                revoked_at: Some(5),
                ..rec.clone()
            }),
            5,
            "a",
        );
        assert!(!apply(&mut s, ClusterCmd::PutToken(rec), 9, "b"));
        assert_eq!(s.tokens().get("t1").and_then(|t| t.revoked_at), Some(5));
    }

    #[test]
    fn routes_rank_live_paths_by_latency_within_the_hop_limit() {
        fn path(route: &Route) -> (u32, &str) {
            (route.hops, &route.first)
        }
        let ms = |ms| Some(LinkCost { ms, measured: true });
        let mut s = ClusterState::default();
        for h in ["a", "b", "c", "d"] {
            apply(&mut s, add_member(h), 1, "a");
        }
        for (x, y) in [("a", "b"), ("b", "c"), ("c", "d"), ("a", "d")] {
            apply(
                &mut s,
                ClusterCmd::AddLink {
                    dial_address: None,
                    a: x.into(),
                    b: y.into(),
                },
                1,
                "a",
            );
        }
        let set = |hs: &[&str]| -> HashSet<String> { hs.iter().map(|s| s.to_string()).collect() };
        let mut reported = HashMap::from([
            ("b".to_string(), set(&["a", "c"])),
            ("c".to_string(), set(&["b", "d"])),
            ("d".to_string(), set(&["a", "c"])),
        ]);
        let all = set(&["b", "d"]);
        let r = s.routes("a", &all, &reported, None, 8, |_, _| ms(1));
        assert_eq!(r.get("c").map(|x| x.hops), Some(2));
        assert_eq!(r.get("b").map(path), Some((1, "b")));
        // A slow direct link loses to three faster links, unless the remaining
        // hop budget is too small. Equal costs favor the shorter path.
        let delay = |from: &str, to: &str| ms(if (from, to) == ("a", "d") { 80 } else { 5 });
        let r = s.routes("a", &all, &reported, None, 8, delay);
        assert_eq!(path(&r["d"]), (3, "b"));
        assert_eq!(r["d"].cost_ms, Some(15));
        // One unmeasured link makes the whole cost unknown, not a guess.
        let r = s.routes("a", &all, &reported, None, 8, |from, to| {
            Some(LinkCost {
                ms: 5,
                measured: (from, to) != ("b", "c"),
            })
        });
        assert_eq!(r["b"].cost_ms, Some(5));
        assert_eq!(r["c"].cost_ms, None);
        let r = s.routes("a", &all, &reported, Some("d"), 2, delay);
        assert_eq!(path(&r["d"]), (1, "d"));
        let r = s.routes("a", &all, &reported, None, 8, |from, to| {
            ms(if (from, to) == ("a", "d") { 15 } else { 5 })
        });
        assert_eq!(path(&r["d"]), (1, "d"));
        // Once the direct path wins, even an equally expensive first hop
        // cannot improve it. Never evaluate that neighbour's onward links.
        for first_hop in [5, 80] {
            let r = s.routes("a", &all, &reported, Some("d"), 8, |from, to| {
                assert_eq!(from, "a");
                ms(if to == "d" { 5 } else { first_hop })
            });
            assert_eq!(path(&r["d"]), (1, "d"));
        }
        // a-d down: d is reached through b and c.
        let only_b = set(&["b"]);
        let r = s.routes("a", &only_b, &reported, None, 8, |_, _| ms(1));
        assert_eq!(r.get("d").map(path), Some((3, "b")));
        // A link counts only when both ends report it: c says c-d is down,
        // whatever d's stale report says.
        reported.insert("c".into(), set(&["b"]));
        let r = s.routes("a", &only_b, &reported, None, 8, |_, _| ms(1));
        assert!(!r.contains_key("d"));
        // No report from a host: none of its far links count.
        reported.remove("c");
        let r = s.routes("a", &only_b, &reported, None, 8, |_, _| ms(1));
        assert_eq!(r.keys().collect::<Vec<_>>(), vec!["b"]);
        reported.insert("c".into(), set(&["b", "d"]));
        // A removed member drops out of routing.
        apply(
            &mut s,
            ClusterCmd::RemoveMember {
                host_id: "c".into(),
            },
            2,
            "a",
        );
        let r = s.routes("a", &only_b, &reported, None, 8, |_, _| ms(1));
        assert!(!r.contains_key("d"));
        assert!(
            ClusterCmd::AddLink {
                dial_address: None,
                a: "a".into(),
                b: "a".into()
            }
            .into_entry(&s, 3, "a")
            .is_err()
        );
    }
}
