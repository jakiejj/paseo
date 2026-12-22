//! `access.invitation.*` and the claim a hello redemption makes
//! (docs/rs-accounts.md, "Invitations"). TS reference:
//! `packages/server/src/server/access/internal/store.ts` (`pairing_invitations`).
//!
//! An invitation is a hashed, expiring, single-use secret that carries its
//! issuer's authority: redemption checks the issuer again, so an invitation
//! dies when its issuer is revoked or narrowed. Invitations never leave the
//! host that issued them.

use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Actor, changed, iso, live_account};
use crate::auth::{OWNER_ACCOUNT, hash};
use crate::ids::{new_id, now_ms, secret};
use crate::registry::{Caller, Empty, MethodOpts, Registry};
use crate::{ApiError, ApiResult, Ctx, Permission, PermissionSet, internal};

/// Every invitation secret starts with this (as in TS).
pub const INVITE_PREFIX: &str = "paseo_inv_";
/// Lifetime when the caller names none (TS `DEFAULT_INVITATION_TTL_MS`).
pub const DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Longest lifetime a caller may ask for (TS `MAX_INVITATION_TTL_MS`).
pub const MAX_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Core migration step 4 ([`crate::ctx::MIGRATIONS`]): pending and consumed
/// invitations, keyed by the SHA-256 of the secret. Times are ms.
pub(crate) fn create_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS invitations (
            id TEXT PRIMARY KEY,
            hash TEXT NOT NULL UNIQUE,
            target_kind TEXT NOT NULL,
            target_account_id TEXT,
            target_label TEXT,
            target_permissions_json TEXT,
            expires_at INTEGER NOT NULL,
            created_by TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            consumed_at INTEGER);",
    )?;
    Ok(())
}

// ---------------------------------------------------------------- wire types

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// Another device for an account that exists; its grants come from the account at use time.
    ExistingAccount,
    /// A new account with `targetLabel` and `targetPermissions`.
    NewAccount,
}

impl TargetKind {
    fn as_str(self) -> &'static str {
        match self {
            TargetKind::ExistingAccount => "existing_account",
            TargetKind::NewAccount => "new_account",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "existing_account" => Some(TargetKind::ExistingAccount),
            "new_account" => Some(TargetKind::NewAccount),
            _ => None,
        }
    }
}

/// An invitation as TS lists it (`AccessInvitationSummary`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InvitationSummary {
    pub id: String,
    pub target_kind: TargetKind,
    pub target_account_id: Option<String>,
    pub target_label: Option<String>,
    pub target_permissions: Option<Vec<Permission>>,
    pub expires_at: String,
    pub created_by_account_id: String,
    pub created_at: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateParams {
    pub target_kind: TargetKind,
    /// Required for `existing_account`.
    #[serde(default)]
    pub target_account_id: Option<String>,
    /// Required for `new_account`; 1 to 128 characters.
    #[serde(default)]
    pub target_label: Option<String>,
    /// Required for `new_account`: explicit permissions, never a preset name,
    /// and no more than the caller holds.
    #[serde(default)]
    pub target_permissions: Option<Vec<Permission>>,
    /// Default 24 hours, at most 30 days.
    #[serde(default)]
    pub expires_in_ms: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CreateResult {
    pub invitation: InvitationSummary,
    /// The secret, shown once. The daemon keeps only its SHA-256.
    pub token: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ListResult {
    pub invitations: Vec<InvitationSummary>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeParams {
    pub invitation_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RevokeResult {
    pub invitation_id: String,
    pub revoked: bool,
}

// ---------------------------------------------------------------- store

const SELECT: &str = "SELECT id, target_kind, target_account_id, target_label, target_permissions_json, expires_at, created_by, created_at, consumed_at FROM invitations";

struct Row {
    id: String,
    kind: TargetKind,
    account: Option<String>,
    label: Option<String>,
    permissions: Option<PermissionSet>,
    expires_at: i64,
    created_by: String,
    created_at: i64,
    consumed_at: Option<i64>,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let kind: String = r.get(1)?;
    let permissions: Option<String> = r.get(4)?;
    Ok(Row {
        id: r.get(0)?,
        // An unknown kind cannot be redeemed; list it as the narrower one.
        kind: TargetKind::parse(&kind).unwrap_or(TargetKind::ExistingAccount),
        account: r.get(2)?,
        label: r.get(3)?,
        permissions: permissions.and_then(|j| PermissionSet::from_json(&j).ok()),
        expires_at: r.get(5)?,
        created_by: r.get(6)?,
        created_at: r.get(7)?,
        consumed_at: r.get(8)?,
    })
}

fn summary(r: &Row) -> InvitationSummary {
    InvitationSummary {
        id: r.id.clone(),
        target_kind: r.kind,
        target_account_id: r.account.clone(),
        target_label: r.label.clone(),
        target_permissions: r.permissions.map(|p| p.iter().collect()),
        expires_at: iso(r.expires_at),
        created_by_account_id: r.created_by.clone(),
        created_at: iso(r.created_at),
    }
}

/// Unconsumed, unexpired invitations, oldest first.
pub(super) fn pending(c: &Connection) -> anyhow::Result<Vec<InvitationSummary>> {
    let mut s = c.prepare(&format!(
        "{SELECT} WHERE consumed_at IS NULL AND expires_at > ?1 ORDER BY created_at ASC, rowid ASC"
    ))?;
    let rows = s
        .query_map([now_ms()], row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().map(summary).collect())
}

/// Consume every pending invitation an account issued or targets (it was revoked).
pub(super) fn consume_for_account(c: &Connection, account_id: &str) -> anyhow::Result<usize> {
    Ok(c.execute(
        "UPDATE invitations SET consumed_at=?2
         WHERE (target_account_id=?1 OR created_by=?1) AND consumed_at IS NULL",
        params![account_id, now_ms()],
    )?)
}

// ---------------------------------------------------------------- redemption

/// Why a redemption failed, with the TS hello rejection reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRejected {
    /// `invalid_invite`, `invite_used`, `invite_expired`, `account_revoked` or `invalid_credential`.
    pub reason: &'static str,
    pub message: String,
}

impl InviteRejected {
    pub(crate) fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// What a claimed invitation grants.
pub(crate) enum Grant {
    NewAccount {
        label: String,
        permissions: PermissionSet,
    },
    Account(String),
}

/// The grants of a live account in `c`, or `None`.
fn live_grants(c: &Connection, id: &str) -> anyhow::Result<Option<PermissionSet>> {
    let json: Option<String> = c
        .query_row(
            "SELECT permissions_json FROM accounts WHERE id=?1 AND revoked_at IS NULL",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.and_then(|j| PermissionSet::from_json(&j).ok()))
}

/// Inside the redeeming transaction: check the invitation `secret` names is
/// unconsumed, unexpired and still within its issuer's authority, and mark
/// it consumed. The caller rolls back on a rejection, so nothing is consumed.
pub(crate) fn claim(
    c: &Connection,
    secret: &str,
    now: i64,
) -> anyhow::Result<Result<Grant, InviteRejected>> {
    let invalid = || InviteRejected::new("invalid_invite", "Invitation is invalid");
    // Redeeming and cancelling an invitation both consume it.
    let used = || InviteRejected::new("invite_used", "Invitation was already used or cancelled");
    let found = c
        .query_row(&format!("{SELECT} WHERE hash=?1"), [hash(secret)], row)
        .optional()?;
    let Some(inv) = found else {
        return Ok(Err(invalid()));
    };
    if inv.consumed_at.is_some() {
        return Ok(Err(used()));
    }
    if inv.expires_at <= now {
        return Ok(Err(InviteRejected::new(
            "invite_expired",
            "Invitation has expired",
        )));
    }
    let consumed = c.execute(
        "UPDATE invitations SET consumed_at=?2 WHERE id=?1 AND consumed_at IS NULL",
        params![inv.id, now],
    )?;
    if consumed != 1 {
        return Ok(Err(used()));
    }
    let issuer = live_grants(c, &inv.created_by)?.unwrap_or(PermissionSet::EMPTY);
    let (grant, granted) = match inv.kind {
        TargetKind::ExistingAccount => {
            let Some(target) = inv.account else {
                return Ok(Err(invalid()));
            };
            let Some(granted) = live_grants(c, &target)? else {
                return Ok(Err(InviteRejected::new(
                    "account_revoked",
                    "Target account is revoked or gone",
                )));
            };
            if target == OWNER_ACCOUNT && inv.created_by != OWNER_ACCOUNT {
                return Ok(Err(issuer_lost()));
            }
            (Grant::Account(target), granted)
        }
        TargetKind::NewAccount => {
            let permissions = inv.permissions.unwrap_or(PermissionSet::EMPTY);
            if permissions.is_empty() {
                return Ok(Err(InviteRejected::new(
                    "invalid_invite",
                    "Invitation has no valid permissions",
                )));
            }
            let label = inv
                .label
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| "Collaborator".into());
            (Grant::NewAccount { label, permissions }, permissions)
        }
    };
    if !issuer.contains(Permission::AccessManage) || !issuer.contains_all(granted) {
        return Ok(Err(issuer_lost()));
    }
    Ok(Ok(grant))
}

fn issuer_lost() -> InviteRejected {
    InviteRejected::new(
        "invalid_invite",
        "Invitation issuer is no longer authorized to grant this access",
    )
}

// ---------------------------------------------------------------- handlers

async fn create(ctx: &Ctx, caller: &Caller, p: CreateParams) -> ApiResult<CreateResult> {
    let actor = Actor::of(ctx, caller).await?;
    actor.require_manage("Inviting")?;
    let ttl = p.expires_in_ms.unwrap_or(DEFAULT_TTL_MS);
    if ttl <= 0 || ttl > MAX_TTL_MS {
        return Err(ApiError::bad_request(format!(
            "expiresInMs must be between 1 and {MAX_TTL_MS}"
        )));
    }
    let label = p.target_label.as_deref().map(str::trim).unwrap_or_default();
    if label.chars().count() > 128 {
        return Err(ApiError::bad_request(
            "targetLabel must be at most 128 characters",
        ));
    }
    let (account, label, permissions) = match p.target_kind {
        TargetKind::ExistingAccount => {
            let id = p.target_account_id.ok_or_else(|| {
                ApiError::bad_request(
                    "targetAccountId is required for existing_account invitations",
                )
            })?;
            let target = live_account(ctx, &id).await?;
            actor.require_owner_to_touch_owner(&target.id)?;
            actor.require_within_ceiling(target.permissions)?;
            let label = if label.is_empty() {
                target.label
            } else {
                label.into()
            };
            (Some(target.id), label, None)
        }
        TargetKind::NewAccount => {
            if label.is_empty() {
                return Err(ApiError::bad_request(
                    "targetLabel is required for new_account invitations",
                ));
            }
            let requested = p.target_permissions.unwrap_or_default();
            if requested.is_empty() || requested.len() > 32 {
                return Err(ApiError::bad_request(
                    "targetPermissions must list 1 to 32 permissions for new_account invitations",
                ));
            }
            let requested: PermissionSet = requested.into_iter().collect();
            actor.require_within_ceiling(requested)?;
            (None, label.to_string(), Some(requested))
        }
    };
    let token = format!("{INVITE_PREFIX}{}", secret(24));
    let now = now_ms();
    let inv = Row {
        id: new_id("inv"),
        kind: p.target_kind,
        account,
        label: Some(label),
        permissions,
        expires_at: now.saturating_add(ttl),
        created_by: actor.account_id.clone(),
        created_at: now,
        consumed_at: None,
    };
    let invitation = summary(&inv);
    let h = hash(&token);
    ctx.db
        .call(move |c| {
            c.execute(
                "INSERT INTO invitations (id, hash, target_kind, target_account_id, target_label, target_permissions_json, expires_at, created_by, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    inv.id,
                    h,
                    inv.kind.as_str(),
                    inv.account,
                    inv.label,
                    inv.permissions.map(PermissionSet::to_json),
                    inv.expires_at,
                    inv.created_by,
                    inv.created_at
                ],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    changed(ctx);
    Ok(CreateResult { invitation, token })
}

async fn list(ctx: &Ctx, caller: &Caller) -> ApiResult<ListResult> {
    Actor::of(ctx, caller)
        .await?
        .require_manage("Listing invitations")?;
    let invitations = ctx.db.call(|c| pending(c)).await.map_err(internal)?;
    Ok(ListResult { invitations })
}

async fn revoke(ctx: &Ctx, caller: &Caller, id: String) -> ApiResult<RevokeResult> {
    let actor = Actor::of(ctx, caller).await?;
    actor.require_manage("Revoking an invitation")?;
    let key = id.clone();
    let target: Option<Option<String>> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT target_account_id FROM invitations WHERE id=?1 AND consumed_at IS NULL",
                [key],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    let Some(target) = target else {
        return Ok(RevokeResult {
            invitation_id: id,
            revoked: false,
        });
    };
    if let Some(account) = &target {
        actor.require_owner_to_touch_owner(account)?;
    }
    let key = id.clone();
    let revoked = ctx
        .db
        .call(move |c| {
            Ok(c.execute(
                "UPDATE invitations SET consumed_at=?2 WHERE id=?1 AND consumed_at IS NULL",
                params![key, now_ms()],
            )? > 0)
        })
        .await
        .map_err(internal)?;
    if revoked {
        changed(ctx);
    }
    Ok(RevokeResult {
        invitation_id: id,
        revoked,
    })
}

pub(super) fn register(reg: &mut Registry) {
    reg.method(
        "access.invitation.create",
        MethodOpts::client(
            "Invite a device: a new account with explicit permissions (no more than yours), or another device for an existing account. Returns the secret once",
        )
        .permission(Permission::AccessManage),
        |req, p: CreateParams| async move { create(&req.ctx, &req.caller, p).await },
    );
    reg.method(
        "access.invitation.list",
        MethodOpts::client("Pending invitations").permission(Permission::AccessManage),
        |req, _: Empty| async move { list(&req.ctx, &req.caller).await },
    );
    reg.method(
        "access.invitation.revoke",
        MethodOpts::client("Consume a pending invitation so it can no longer be redeemed")
            .permission(Permission::AccessManage),
        |req, p: RevokeParams| async move { revoke(&req.ctx, &req.caller, p.invitation_id).await },
    );
}
