//! Semantic daemon permissions (docs/permissions.md). Every method and topic a
//! client or agent can reach declares one with [`crate::MethodOpts::permission`];
//! [`crate::Ctx::call_local`] and [`crate::Ctx::subscribe_local`] check it
//! against the caller's [`authority`] before dispatch.
//!
//! Accounts store grants as permission strings. Owner, operator and viewer are
//! UI presets that expand into explicit permissions; never store them as roles.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ApiError;
use crate::registry::Caller;

/// One permission, named on the wire as in the TS daemon (`daemon.read`, ...).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
pub enum Permission {
    #[serde(rename = "daemon.read")]
    DaemonRead,
    #[serde(rename = "daemon.manage")]
    DaemonManage,
    #[serde(rename = "tunnel.manage")]
    TunnelManage,
    #[serde(rename = "access.manage")]
    AccessManage,
    #[serde(rename = "workspace.read")]
    WorkspaceRead,
    #[serde(rename = "workspace.write")]
    WorkspaceWrite,
    #[serde(rename = "workspace.manage")]
    WorkspaceManage,
    #[serde(rename = "automation.manage")]
    AutomationManage,
    #[serde(rename = "hub.execute")]
    HubExecute,
}

impl Permission {
    /// Every permission, in the TS daemon's order (`DAEMON_PERMISSIONS`).
    pub const ALL: [Permission; 9] = [
        Permission::DaemonRead,
        Permission::DaemonManage,
        Permission::TunnelManage,
        Permission::AccessManage,
        Permission::WorkspaceRead,
        Permission::WorkspaceWrite,
        Permission::WorkspaceManage,
        Permission::AutomationManage,
        Permission::HubExecute,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Permission::DaemonRead => "daemon.read",
            Permission::DaemonManage => "daemon.manage",
            Permission::TunnelManage => "tunnel.manage",
            Permission::AccessManage => "access.manage",
            Permission::WorkspaceRead => "workspace.read",
            Permission::WorkspaceWrite => "workspace.write",
            Permission::WorkspaceManage => "workspace.manage",
            Permission::AutomationManage => "automation.manage",
            Permission::HubExecute => "hub.execute",
        }
    }

    const fn bit(self) -> u16 {
        1 << self as u16
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Permission {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Permission::ALL
            .into_iter()
            .find(|p| p.as_str() == s)
            .ok_or_else(|| format!("unknown permission {s:?}"))
    }
}

/// A set of permissions. Serializes as a sorted array of permission strings;
/// parsing skips names this build does not know, so a grant written by a newer
/// build never widens into something else here.
#[derive(Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PermissionSet(u16);

impl PermissionSet {
    pub const EMPTY: PermissionSet = PermissionSet(0);
    pub const ALL: PermissionSet = PermissionSet::of(&Permission::ALL);

    pub const fn of(permissions: &[Permission]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < permissions.len() {
            bits |= permissions[i].bit();
            i += 1;
        }
        PermissionSet(bits)
    }

    pub const fn contains(self, p: Permission) -> bool {
        self.0 & p.bit() != 0
    }

    pub const fn contains_all(self, other: PermissionSet) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: PermissionSet) -> Self {
        PermissionSet(self.0 | other.0)
    }

    pub const fn intersection(self, other: PermissionSet) -> Self {
        PermissionSet(self.0 & other.0)
    }

    pub fn insert(&mut self, p: Permission) {
        self.0 |= p.bit();
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Permission> {
        Permission::ALL
            .into_iter()
            .filter(move |p| self.contains(*p))
    }

    /// Parse a stored grant list (`accounts.permissions_json`).
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }

    pub fn to_json(self) -> String {
        let names: Vec<&str> = self.iter().map(Permission::as_str).collect();
        serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())
    }
}

impl FromIterator<Permission> for PermissionSet {
    fn from_iter<I: IntoIterator<Item = Permission>>(iter: I) -> Self {
        let mut set = PermissionSet::EMPTY;
        for p in iter {
            set.insert(p);
        }
        set
    }
}

impl fmt::Debug for PermissionSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set()
            .entries(self.iter().map(Permission::as_str))
            .finish()
    }
}

impl Serialize for PermissionSet {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}

impl schemars::JsonSchema for PermissionSet {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PermissionSet".into()
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <Vec<Permission>>::json_schema(generator)
    }
}

impl<'de> Deserialize<'de> for PermissionSet {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let names = Vec::<String>::deserialize(d)?;
        Ok(names.iter().filter_map(|n| n.parse().ok()).collect())
    }
}

/// The owner, operator and viewer UI presets, expanded into explicit
/// permissions for an invitation or an account update. Operator is TS's
/// `collaborator` preset: everything but daemon, tunnel and access management.
pub fn preset(name: &str) -> Option<PermissionSet> {
    use Permission::*;
    match name {
        "owner" => Some(PermissionSet::ALL),
        "operator" => Some(PermissionSet::of(&[
            DaemonRead,
            WorkspaceRead,
            WorkspaceWrite,
            WorkspaceManage,
            AutomationManage,
            HubExecute,
        ])),
        "viewer" => Some(PermissionSet::of(&[DaemonRead, WorkspaceRead])),
        _ => None,
    }
}

/// What an agent token may do, inside its workspace scope ([`Caller`]). TS
/// agents reach the same through their tool catalog: workspace tools,
/// schedules and heartbeats, and the read-only host and provider listings.
pub const AGENT_PERMISSIONS: PermissionSet = PermissionSet::of(&[
    Permission::DaemonRead,
    Permission::WorkspaceRead,
    Permission::WorkspaceWrite,
    Permission::WorkspaceManage,
    Permission::AutomationManage,
]);

/// What a call may do on the host that runs it (docs/rs-accounts.md, "Routed
/// authority"): the grants the caller arrived with (`None`: none were sent,
/// so no narrowing), intersected with this host's copy of the caller's
/// account (`None`: revoked or unknown here, which grants nothing) and the
/// ceiling of the link it arrived on. The origin's copy of the account never
/// widens what this host's copy allows.
pub fn effective_grants(
    sent: Option<PermissionSet>,
    account: Option<PermissionSet>,
    ceiling: PermissionSet,
) -> PermissionSet {
    match account {
        Some(account) => sent
            .unwrap_or(PermissionSet::ALL)
            .intersection(account)
            .intersection(ceiling),
        None => PermissionSet::EMPTY,
    }
}

/// The permissions `caller` holds on this host, given its account's grants
/// here (`None` for an unknown or revoked account). Peers and the daemon
/// itself hold everything: a cluster is one trust domain. A client holds
/// [`effective_grants`] of what it arrived with; an agent holds that within
/// [`AGENT_PERMISSIONS`].
pub fn authority(
    caller: &Caller,
    account: Option<PermissionSet>,
) -> Result<PermissionSet, ApiError> {
    let (sent, preset) = match caller {
        Caller::Internal | Caller::Peer { .. } => return Ok(PermissionSet::ALL),
        Caller::Agent { grants, .. } => (*grants, AGENT_PERMISSIONS),
        Caller::Client { grants, .. } => (*grants, PermissionSet::ALL),
    };
    if account.is_none() {
        return Err(ApiError::forbidden(format!(
            "account {} is revoked or unknown on this host",
            caller.grant_account().unwrap_or_default()
        )));
    }
    Ok(effective_grants(sent, account, preset))
}

/// `Ok` when `held` covers `required`. An unclassified method (`None`) needs
/// every permission, so an RPC nobody classified stays closed to everyone but
/// the owner. The error names the missing permission in `data.permission`.
pub fn check(
    caller: &Caller,
    held: PermissionSet,
    required: Option<Permission>,
    name: &str,
) -> Result<(), ApiError> {
    let ok = match required {
        Some(p) => held.contains(p),
        None => held.contains_all(PermissionSet::ALL),
    };
    if ok {
        return Ok(());
    }
    let missing = match required {
        Some(p) => p.as_str().to_string(),
        None => PermissionSet::ALL
            .iter()
            .filter(|p| !held.contains(*p))
            .map(Permission::as_str)
            .collect::<Vec<_>>()
            .join(", "),
    };
    Err(
        ApiError::forbidden(format!("{} lacks {missing} for {name}", caller.name()))
            .with_data(serde_json::json!({ "permission": missing })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_round_trip() -> anyhow::Result<()> {
        for p in Permission::ALL {
            let json = serde_json::to_value(p)?;
            assert_eq!(json, serde_json::json!(p.as_str()));
            assert_eq!(serde_json::from_value::<Permission>(json)?, p);
            assert_eq!(p.as_str().parse::<Permission>(), Ok(p));
        }
        Ok(())
    }

    #[test]
    fn sets_store_strings_and_skip_unknown_names() -> anyhow::Result<()> {
        let set = PermissionSet::of(&[Permission::WorkspaceWrite, Permission::DaemonRead]);
        assert_eq!(set.to_json(), r#"["daemon.read","workspace.write"]"#);
        assert_eq!(PermissionSet::from_json(&set.to_json())?, set);
        let newer = PermissionSet::from_json(r#"["workspace.read","future.thing"]"#)?;
        assert_eq!(newer, PermissionSet::of(&[Permission::WorkspaceRead]));
        assert_eq!(PermissionSet::ALL.iter().count(), 9);
        Ok(())
    }

    #[test]
    fn effective_grants_narrow_to_the_local_account() {
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let write = PermissionSet::of(&[Permission::WorkspaceRead, Permission::WorkspaceWrite]);
        let all = PermissionSet::ALL;
        // A missing or revoked account grants nothing, whatever was sent.
        assert_eq!(effective_grants(Some(all), None, all), PermissionSet::EMPTY);
        assert_eq!(effective_grants(None, None, all), PermissionSet::EMPTY);
        // A sent set wider than the account here is narrowed to it.
        assert_eq!(effective_grants(Some(all), Some(read), all), read);
        // A narrower sent set stays narrow; nothing sent means the account.
        assert_eq!(effective_grants(Some(read), Some(write), all), read);
        assert_eq!(effective_grants(None, Some(write), all), write);
        // The link ceiling caps both.
        assert_eq!(effective_grants(Some(all), Some(all), read), read);
    }

    #[test]
    fn agents_stay_within_their_preset_and_their_account() -> anyhow::Result<()> {
        let agent = |account: Option<&str>| Caller::Agent {
            name: "agent:a".into(),
            agent_id: "a".into(),
            workspace_id: "w".into(),
            host: "h".into(),
            account_id: account.map(Into::into),
            grants: Some(PermissionSet::ALL),
        };
        assert_eq!(
            authority(&agent(None), Some(PermissionSet::ALL))?,
            AGENT_PERMISSIONS
        );
        let viewer = PermissionSet::of(&[Permission::WorkspaceRead, Permission::DaemonRead]);
        assert_eq!(authority(&agent(Some("acc_v")), Some(viewer))?, viewer);
        assert!(authority(&agent(Some("acc_gone")), None).is_err());
        Ok(())
    }

    #[test]
    fn unclassified_needs_everything_and_denial_names_the_permission() {
        let viewer = Caller::Client {
            name: "phone".into(),
            account_id: "acc_viewer".into(),
            grants: None,
        };
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        assert!(check(&viewer, read, Some(Permission::WorkspaceRead), "file.read").is_ok());
        let err = check(
            &viewer,
            read,
            Some(Permission::WorkspaceWrite),
            "file.write",
        )
        .expect_err("a viewer cannot write");
        assert_eq!(err.code, "forbidden");
        assert!(err.message.contains("workspace.write"), "{}", err.message);
        assert_eq!(
            err.data,
            Some(serde_json::json!({"permission": "workspace.write"}))
        );
        assert!(check(&viewer, read, None, "x.y").is_err());
        assert!(check(&viewer, PermissionSet::ALL, None, "x.y").is_ok());
    }
}
