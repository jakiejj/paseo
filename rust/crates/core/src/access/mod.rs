//! `access.*`: accounts, their credentials (client tokens) and live sessions,
//! with the TS names minus `.request` and the TS payloads field for field
//! (docs/rs-accounts.md, "Invitations" wire mapping). The TS daemon is the
//! reference: `packages/server/src/server/access/`.
//!
//! The registry checks each method's declared permission first. Self-service
//! methods (status, list, avatars, editing or revoking what is your own) take
//! `daemon.read`, and the handler applies the TS rules on top: acting on
//! another account needs `access.manage`, only the owner touches the owner,
//! and nobody grants a permission they do not hold.

pub mod avatar;
pub mod invitations;
pub(crate) mod session_scope;
mod store;
use session_scope::SessionScope;

pub(crate) use store::add_external_identity;

use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth::{OWNER_ACCOUNT, TOKEN_CHANGED};
use crate::clients::ClientRegistry;
use crate::registry::{Caller, Empty, MethodOpts, Registry, SubEvent, Subscription};
use crate::{ApiError, ApiResult, Ctx, Permission, PermissionSet, internal};

use store::AccountRow;

/// Event-bus kind emitted after any change to the accounts directory.
pub use crate::auth::ACCOUNTS_CHANGED;

/// Largest base64 avatar upload (TS `AccessAvatarSourceSchema`).
const MAX_AVATAR_BASE64: usize = 720_000;

// ---------------------------------------------------------------- wire types

/// An account as the directory lists it. Only an account manager receives
/// `permissions`, `metadata` and `createdAt`; others see `credentials` on
/// their own account only.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountEntry {
    pub id: String,
    /// Software rather than a person.
    pub service: bool,
    pub label: String,
    /// Changes whenever the avatar does; null without one.
    pub avatar_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<Permission>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Vec<CredentialSummary>>,
}

/// A client token, in the TS device-credential shape. RS credentials are
/// bearer tokens: `alg` is always `ed25519` and `publicKeyB64` empty.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialSummary {
    /// The token id.
    pub id: String,
    pub account_id: String,
    pub alg: String,
    pub public_key_b64: String,
    /// The token name.
    pub label: String,
    pub client_type: String,
    pub created_at: String,
    pub last_used_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountsSnapshot {
    pub accounts: Vec<AccountEntry>,
    /// Pending invitations, for an account manager.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invitations: Option<Vec<invitations::InvitationSummary>>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccessPolicy {
    /// Always `protected`: RS requires a token on every connection.
    pub mode: String,
    pub relay_requires_auth: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CurrentAccount {
    pub id: String,
    pub service: bool,
    pub label: String,
    pub avatar_revision: Option<String>,
    pub permissions: Vec<Permission>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatusResult {
    pub policy: AccessPolicy,
    pub current_account: CurrentAccount,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpdateParams {
    /// Default: the caller's own account.
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Needs `access.manage` and no more than the caller holds.
    #[serde(default)]
    pub permissions: Option<Vec<Permission>>,
    /// Plugin data: top-level keys replace, null removes. Needs `access.manage`.
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UpdateResult {
    pub account: AccountEntry,
}

/// TS `access.account.upsert_external`: the account linked to an identity
/// at another system (the Hub's users and roles). The daemon never
/// interprets `provider` or `subject`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpsertExternalParams {
    /// Who issued the identity, such as `paseo-hub` or `okta`; 1 to 128 characters.
    pub provider: String,
    /// The identity at `provider`; 1 to 256 characters.
    pub subject: String,
    pub label: String,
    /// Software rather than a person. Default: unchanged, `false` for a new account.
    #[serde(default)]
    pub service: Option<bool>,
    /// 1 to 32, and no more than the caller holds.
    pub permissions: Vec<Permission>,
    /// Plugin data: top-level keys replace, null removes.
    #[serde(default)]
    pub metadata: Option<Map<String, Value>>,
    /// Link a revoked identity again. RS revocation is final, so this links
    /// it to a new account that keeps the old one's metadata.
    #[serde(default)]
    pub allow_reactivate: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    Open,
    Protected,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicySetParams {
    /// Only `protected`: RS always requires a token.
    #[serde(default)]
    pub mode: Option<AccessMode>,
    /// Only `true`: RS has no relay, and TS never turns this off once on.
    #[serde(default)]
    pub relay_requires_auth: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicySetResult {
    pub policy: AccessPolicy,
    /// Always null: RS credentials are bearer tokens, never enrolled device keys.
    pub enrolled_credential_id: Option<String>,
    pub disconnected_session_count: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccountParams {
    pub account_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccountRevokeResult {
    pub account_id: String,
    pub revoked: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialParams {
    /// A token id from an account's `credentials`.
    pub credential_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialRevokeResult {
    pub credential_id: String,
    pub revoked: bool,
}

// Required on the wire, but null is a valid value.
fn nullable_scope(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    generator.subschema_for::<Option<SessionScope>>()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetScopeParams {
    session_id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    #[schemars(schema_with = "nullable_scope")]
    scope: Option<SessionScope>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetScopeResult {
    session_id: String,
    updated: bool,
    scope: Option<SessionScope>,
}

/// Exactly one of `sessionId` (from `daemon.clients.list`) or `accountId`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvictParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EvictResult {
    /// Connections closed with 4401.
    pub evicted: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AvatarSource {
    /// Remove the avatar.
    Default,
    /// Base64 of a square PNG, JPEG, GIF, WebP or ICO image, at most 512 KiB and 1024 px.
    Upload { data: String },
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvatarSetParams {
    /// Default: the caller's own account.
    #[serde(default)]
    pub account_id: Option<String>,
    pub source: AvatarSource,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvatarSetResult {
    pub account_id: String,
    pub avatar_revision: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvatarPayload {
    /// Base64 image bytes.
    pub data: String,
    pub mime_type: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvatarGetResult {
    pub account_id: String,
    pub avatar_revision: Option<String>,
    pub avatar: Option<AvatarPayload>,
}

// ---------------------------------------------------------------- rules

/// Who is acting: the caller's account and what it holds on this host. The
/// daemon itself and peers act as the owner.
struct Actor {
    account_id: String,
    held: PermissionSet,
}

impl Actor {
    async fn of(ctx: &Ctx, caller: &Caller) -> ApiResult<Self> {
        Ok(Actor {
            account_id: caller.account_id().unwrap_or(OWNER_ACCOUNT).to_string(),
            held: ctx.authority(caller).await?,
        })
    }

    fn manages(&self) -> bool {
        self.held.contains(Permission::AccessManage)
    }

    fn require_manage(&self, what: &str) -> ApiResult<()> {
        if self.manages() {
            return Ok(());
        }
        Err(missing(
            PermissionSet::of(&[Permission::AccessManage]),
            &format!("{what} requires access.manage"),
        ))
    }

    /// Delegated managers administer other accounts; the owner is the root of trust.
    fn require_owner_to_touch_owner(&self, target: &str) -> ApiResult<()> {
        if target == OWNER_ACCOUNT && self.account_id != OWNER_ACCOUNT {
            return Err(ApiError::forbidden(
                "Only the owner can modify the owner account",
            ));
        }
        Ok(())
    }

    /// The account an edit targets: your own, or another with `access.manage`.
    fn edit_target(&self, requested: Option<String>) -> ApiResult<String> {
        let target = requested.unwrap_or_else(|| self.account_id.clone());
        if target != self.account_id {
            self.require_manage("Editing another account")?;
            self.require_owner_to_touch_owner(&target)?;
        }
        Ok(target)
    }

    /// A caller grants only what it holds.
    fn require_within_ceiling(&self, requested: PermissionSet) -> ApiResult<()> {
        let beyond = requested.iter().filter(|p| !self.held.contains(*p));
        let beyond: PermissionSet = beyond.collect();
        if beyond.is_empty() {
            return Ok(());
        }
        Err(missing(beyond, "You can only grant permissions you hold"))
    }
}

/// `forbidden`, naming what is missing in `data.permission` as the registry does.
fn missing(permissions: PermissionSet, message: &str) -> ApiError {
    let names: Vec<&str> = permissions.iter().map(Permission::as_str).collect();
    ApiError::forbidden(format!("{message}: lacks {}", names.join(", ")))
        .with_data(serde_json::json!({ "permission": names.join(", ") }))
}

fn iso(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(t) => format!("{t:.3}"),
        Err(_) => "1970-01-01T00:00:00.000Z".into(),
    }
}

fn credential_summary(c: &store::CredentialRow) -> CredentialSummary {
    let created = iso(c.created_at);
    CredentialSummary {
        id: c.id.clone(),
        account_id: c.account_id.clone(),
        alg: "ed25519".into(),
        public_key_b64: String::new(),
        label: c.name.clone(),
        client_type: "unknown".into(),
        last_used_at: created.clone(),
        created_at: created,
        revoked_at: None,
    }
}

/// The entry for `row` as `actor` may see it.
fn entry(
    actor: &Actor,
    row: &AccountRow,
    avatar_revision: Option<String>,
    credentials: Option<Vec<CredentialSummary>>,
) -> AccountEntry {
    let manager = actor.manages();
    let own = row.id == actor.account_id;
    AccountEntry {
        id: row.id.clone(),
        service: row.service,
        label: row.label.clone(),
        avatar_revision,
        permissions: manager.then(|| row.permissions.iter().collect()),
        metadata: manager.then(|| row.metadata.clone()),
        created_at: manager.then(|| iso(row.created_at)),
        credentials: credentials.filter(|_| manager || own),
    }
}

// ---------------------------------------------------------------- reads

async fn account(ctx: &Ctx, id: &str) -> ApiResult<Option<AccountRow>> {
    let id = id.to_string();
    ctx.db
        .call(move |c| store::account(c, &id))
        .await
        .map_err(internal)
}

/// A live account to change, or the TS errors for a missing or revoked one.
async fn live_account(ctx: &Ctx, id: &str) -> ApiResult<AccountRow> {
    match account(ctx, id).await? {
        None => Err(ApiError::not_found(format!("account {id} not found"))),
        Some(row) if row.revoked_at.is_some() => Err(ApiError::failed_precondition(format!(
            "account {id} is revoked"
        ))),
        Some(row) => Ok(row),
    }
}

async fn avatar_revisions(ctx: &Ctx, ids: Vec<String>) -> ApiResult<Vec<Option<String>>> {
    let home = ctx.config.home.clone();
    tokio::task::spawn_blocking(move || {
        ids.iter()
            .map(|id| match avatar::read(&home, id) {
                Ok(image) => image.map(|i| i.revision()),
                Err(e) => {
                    tracing::warn!(account = %id, "cannot read avatar: {e}");
                    None
                }
            })
            .collect()
    })
    .await
    .map_err(internal)
}

async fn avatar_revision(ctx: &Ctx, id: &str) -> ApiResult<Option<String>> {
    Ok(avatar_revisions(ctx, vec![id.to_string()])
        .await?
        .pop()
        .flatten())
}

/// The directory as `caller` may see it (TS `listAccounts`).
async fn snapshot(ctx: &Ctx, caller: &Caller) -> ApiResult<AccountsSnapshot> {
    let actor = Actor::of(ctx, caller).await?;
    let (rows, credentials, pending) = ctx
        .db
        .call(|c| {
            Ok((
                store::live_accounts(c)?,
                store::credentials(c)?,
                invitations::pending(c)?,
            ))
        })
        .await
        .map_err(internal)?;
    let revisions = avatar_revisions(ctx, rows.iter().map(|r| r.id.clone()).collect()).await?;
    let accounts = rows
        .iter()
        .zip(revisions)
        .map(|(row, revision)| {
            let mine = credentials
                .iter()
                .filter(|c| c.account_id == row.id)
                .map(credential_summary)
                .collect();
            entry(&actor, row, revision, Some(mine))
        })
        .collect();
    Ok(AccountsSnapshot {
        accounts,
        invitations: actor.manages().then_some(pending),
    })
}

/// RS always requires a token, as a TS daemon with `PASEO_PASSWORD` set does,
/// so the policy never changes. It dates from the owner account.
async fn policy(ctx: &Ctx) -> ApiResult<AccessPolicy> {
    let since = account(ctx, OWNER_ACCOUNT)
        .await?
        .map_or(0, |owner| owner.created_at);
    Ok(AccessPolicy {
        mode: "protected".into(),
        relay_requires_auth: true,
        updated_at: iso(since),
    })
}

async fn status(ctx: &Ctx, caller: &Caller) -> ApiResult<StatusResult> {
    let actor = Actor::of(ctx, caller).await?;
    let row = live_account(ctx, &actor.account_id).await?;
    Ok(StatusResult {
        policy: policy(ctx).await?,
        current_account: CurrentAccount {
            avatar_revision: avatar_revision(ctx, &row.id).await?,
            id: row.id,
            service: row.service,
            label: row.label,
            permissions: row.permissions.iter().collect(),
        },
    })
}

// ---------------------------------------------------------------- writes

fn changed(ctx: &Ctx) {
    ctx.events.emit(ACCOUNTS_CHANGED, Value::Null);
}

async fn update(ctx: &Ctx, caller: &Caller, p: UpdateParams) -> ApiResult<UpdateResult> {
    let actor = Actor::of(ctx, caller).await?;
    let target = actor.edit_target(p.account_id)?;
    // Permissions and metadata both decide how an account is treated (plugins
    // read metadata), so changing either takes access.manage, even on your own.
    if p.permissions.is_some() || p.metadata.is_some() {
        actor.require_manage("Changing permissions or metadata")?;
    }
    let mut row = live_account(ctx, &target).await?;
    let granted = row.permissions;
    if let Some(label) = p.label {
        let label = label.trim();
        if label.is_empty() || label.chars().count() > 128 {
            return Err(ApiError::bad_request("label must be 1 to 128 characters"));
        }
        row.label = label.to_string();
    }
    if let Some(permissions) = p.permissions {
        if row.id == OWNER_ACCOUNT {
            return Err(ApiError::bad_request(
                "Built-in owner account permissions cannot be changed",
            ));
        }
        if permissions.is_empty() || permissions.len() > 32 {
            return Err(ApiError::bad_request(
                "permissions must list 1 to 32 permissions",
            ));
        }
        let requested: PermissionSet = permissions.into_iter().collect();
        actor.require_within_ceiling(requested)?;
        row.permissions = requested;
    }
    if let Some(patch) = p.metadata {
        store::patch_metadata(&mut row.metadata, patch);
    }
    let write = row.clone();
    ctx.db
        .call(move |c| store::write_account(c, &write))
        .await
        .map_err(internal)?;
    if row.permissions == granted {
        ctx.auth.forget_account(&row.id);
    } else {
        // Open sessions reconnect under the new grants, here and, once the
        // change replicates, on every cluster host.
        ctx.auth.account_changed(&row.id).await.map_err(internal)?;
    }
    ctx.auth.announce_account(&row.id);
    Ok(UpdateResult {
        account: entry_with_credentials(ctx, &actor, &row).await?,
    })
}

/// The entry for `row` as `actor` may see it, with its credentials and avatar.
async fn entry_with_credentials(
    ctx: &Ctx,
    actor: &Actor,
    row: &AccountRow,
) -> ApiResult<AccountEntry> {
    let credentials = ctx
        .db
        .call(|c| store::credentials(c))
        .await
        .map_err(internal)?
        .iter()
        .filter(|c| c.account_id == row.id)
        .map(credential_summary)
        .collect();
    let revision = avatar_revision(ctx, &row.id).await?;
    Ok(entry(actor, row, revision, Some(credentials)))
}

/// `value` trimmed, refused unless it is 1 to `max` characters (TS's schema).
fn bounded(value: &str, max: usize, what: &str) -> ApiResult<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max {
        return Err(ApiError::bad_request(format!(
            "{what} must be 1 to {max} characters"
        )));
    }
    Ok(value.to_string())
}

/// What an upsert did to the linked account.
enum Upserted {
    Created(String),
    Updated { id: String, regranted: bool },
}

/// TS `upsertExternalAccount`: create or update the one account linked to
/// `(provider, subject)`, in one transaction. Needs `access.manage` and
/// grants only what the caller holds. A revoked account is refused unless
/// `allowReactivate`; then the identity moves to a new account, because RS
/// revocation is final (a cluster tombstone).
async fn upsert_external(
    ctx: &Ctx,
    caller: &Caller,
    p: UpsertExternalParams,
) -> ApiResult<UpdateResult> {
    let actor = Actor::of(ctx, caller).await?;
    actor.require_manage("Linking an external account")?;
    let provider = bounded(&p.provider, 128, "provider")?;
    let subject = bounded(&p.subject, 256, "subject")?;
    let label = bounded(&p.label, 128, "label")?;
    if p.permissions.is_empty() || p.permissions.len() > 32 {
        return Err(ApiError::bad_request(
            "permissions must list 1 to 32 permissions",
        ));
    }
    let requested: PermissionSet = p.permissions.into_iter().collect();
    actor.require_within_ceiling(requested)?;
    // The cluster gate for a new account, checked before the transaction so
    // a refusal changes nothing.
    let may_create = ctx.auth.check_new_account().map_err(|e| format!("{e:#}"));
    let (service, patch) = (p.service, p.metadata);
    let reactivate = p.allow_reactivate == Some(true);
    let upserted = ctx
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            let existing = store::external_account(&tx, &provider, &subject)?;
            let mut metadata = match existing {
                Some(row) if row.id == OWNER_ACCOUNT => {
                    return Ok(Err(ApiError::bad_request(
                        "Built-in owner account cannot be linked as an external account",
                    )));
                }
                Some(mut row) if row.revoked_at.is_none() => {
                    let regranted = row.permissions != requested;
                    row.label = label;
                    row.service = service.unwrap_or(row.service);
                    row.permissions = requested;
                    if let Some(patch) = patch {
                        store::patch_metadata(&mut row.metadata, patch);
                    }
                    store::write_account(&tx, &row)?;
                    tx.commit()?;
                    return Ok(Ok(Upserted::Updated {
                        id: row.id,
                        regranted,
                    }));
                }
                Some(_) if !reactivate => {
                    return Ok(Err(ApiError::failed_precondition("Account is revoked")));
                }
                Some(revoked) => {
                    store::link_external(&tx, &revoked.id, None)?;
                    revoked.metadata
                }
                None => Map::new(),
            };
            if let Err(why) = &may_create {
                return Ok(Err(ApiError::conflict(why.clone())));
            }
            if let Some(patch) = patch {
                store::patch_metadata(&mut metadata, patch);
            }
            let id = crate::auth::insert_account(
                &tx,
                &label,
                requested,
                service.unwrap_or(false),
                &metadata,
            )?;
            store::link_external(&tx, &id, Some((&provider, &subject)))?;
            tx.commit()?;
            Ok(Ok(Upserted::Created(id)))
        })
        .await
        .map_err(internal)??;
    let id = match upserted {
        Upserted::Created(id) => {
            ctx.auth.account_created(&id);
            id
        }
        Upserted::Updated { id, regranted } => {
            if regranted {
                // Open sessions reconnect under the new grants, as after
                // `access.account.update`.
                ctx.auth.account_changed(&id).await.map_err(internal)?;
            } else {
                ctx.auth.forget_account(&id);
            }
            ctx.auth.announce_account(&id);
            id
        }
    };
    let row = live_account(ctx, &id).await?;
    Ok(UpdateResult {
        account: entry_with_credentials(ctx, &actor, &row).await?,
    })
}

/// TS `setPolicy` on a daemon whose password comes from `PASEO_PASSWORD`:
/// access control cannot be turned off, and the relay latch is on, so every
/// accepted change leaves the policy as it is.
async fn set_policy(ctx: &Ctx, p: PolicySetParams) -> ApiResult<PolicySetResult> {
    if p.mode == Some(AccessMode::Open) {
        return Err(ApiError::bad_request(
            "Access control cannot be disabled: Paseo RS always requires a token",
        ));
    }
    if p.relay_requires_auth == Some(false) {
        return Err(ApiError::bad_request(
            "Invite-only relay cannot be turned off",
        ));
    }
    Ok(PolicySetResult {
        policy: policy(ctx).await?,
        enrolled_credential_id: None,
        disconnected_session_count: 0,
    })
}

/// Revoke an account: it and every token it holds, so revocations replicate
/// and live sessions close with 4003. The owner cannot be revoked.
async fn revoke_account(ctx: &Ctx, account_id: &str) -> ApiResult<AccountRevokeResult> {
    if account_id == OWNER_ACCOUNT {
        return Err(ApiError::bad_request(
            "Built-in owner account cannot be revoked",
        ));
    }
    let id = account_id.to_string();
    let tokens = ctx
        .db
        .call(move |c| store::live_token_ids(c, &id))
        .await
        .map_err(internal)?;
    let revoked = ctx
        .auth
        .revoke_account(account_id)
        .await
        .map_err(internal)?;
    for token in &tokens {
        ctx.auth.revoke_id(token).await.map_err(internal)?;
    }
    let id = account_id.to_string();
    ctx.db
        .call(move |c| invitations::consume_for_account(c, &id))
        .await
        .map_err(internal)?;
    if revoked {
        let home = ctx.config.home.clone();
        let id = account_id.to_string();
        let removed = tokio::task::spawn_blocking(move || avatar::write(&home, &id, None))
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r);
        if let Err(e) = removed {
            tracing::warn!(account = %account_id, "cannot remove a revoked account's avatar: {e}");
        }
        ctx.auth.announce_account(account_id);
    }
    Ok(AccountRevokeResult {
        account_id: account_id.to_string(),
        revoked,
    })
}

async fn revoke_credential(
    ctx: &Ctx,
    caller: &Caller,
    credential_id: &str,
) -> ApiResult<CredentialRevokeResult> {
    let actor = Actor::of(ctx, caller).await?;
    let id = credential_id.to_string();
    let owner = ctx
        .db
        .call(move |c| store::credential_account(c, &id))
        .await
        .map_err(internal)?;
    if actor.manages() {
        if let Some(owner) = &owner {
            actor.require_owner_to_touch_owner(owner)?;
        }
    } else if owner.as_deref() != Some(actor.account_id.as_str()) {
        // A foreign or unknown id gets the same answer, so a caller cannot
        // probe which credential ids exist.
        return Err(missing(
            PermissionSet::of(&[Permission::AccessManage]),
            "You can only revoke your own devices",
        ));
    }
    let revoked = match owner {
        Some(_) => ctx.auth.revoke_id(credential_id).await.map_err(internal)?,
        None => false,
    };
    if revoked {
        changed(ctx);
    }
    Ok(CredentialRevokeResult {
        credential_id: credential_id.to_string(),
        revoked,
    })
}

async fn evict(ctx: &Ctx, caller: &Caller, p: EvictParams) -> ApiResult<EvictResult> {
    let actor = Actor::of(ctx, caller).await?;
    let session = p.session_id.as_deref().map(str::trim).unwrap_or_default();
    let account = p.account_id.as_deref().map(str::trim).unwrap_or_default();
    if session.is_empty() == account.is_empty() {
        return Err(ApiError::bad_request(
            "Specify exactly one of sessionId or accountId",
        ));
    }
    let Some(registry) = ctx.services.get::<ClientRegistry>() else {
        return Ok(EvictResult { evicted: 0 });
    };
    let selected = |s: &crate::clients::ClientSession| {
        if account.is_empty() {
            s.session_id == session
        } else {
            s.account_id.as_deref() == Some(account)
        }
    };
    // A session without an account (a cluster peer link, an agent) is the owner's.
    for s in registry.list().iter().filter(|s| selected(s)) {
        actor.require_owner_to_touch_owner(s.account_id.as_deref().unwrap_or(OWNER_ACCOUNT))?;
    }
    if !account.is_empty() {
        actor.require_owner_to_touch_owner(account)?;
    }
    Ok(EvictResult {
        evicted: registry.evict(selected),
    })
}

/// One avatar write at a time, so a file and the revision read back agree.
static AVATAR_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn set_avatar(ctx: &Ctx, caller: &Caller, p: AvatarSetParams) -> ApiResult<AvatarSetResult> {
    let actor = Actor::of(ctx, caller).await?;
    let target = actor.edit_target(p.account_id)?;
    let image = match p.source {
        AvatarSource::Default => None,
        AvatarSource::Upload { data } => {
            if data.is_empty() || data.len() > MAX_AVATAR_BASE64 {
                return Err(ApiError::bad_request("Avatar upload is empty or too large"));
            }
            Some(avatar::decode_upload(&data).map_err(ApiError::bad_request)?)
        }
    };
    let _one = AVATAR_WRITES.lock().await;
    live_account(ctx, &target).await?;
    let revision = image.as_ref().map(avatar::Image::revision);
    let home = ctx.config.home.clone();
    let id = target.clone();
    tokio::task::spawn_blocking(move || avatar::write(&home, &id, image.as_ref()))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    changed(ctx);
    Ok(AvatarSetResult {
        account_id: target,
        avatar_revision: revision,
    })
}

async fn get_avatar(ctx: &Ctx, account_id: String) -> ApiResult<AvatarGetResult> {
    if account(ctx, &account_id).await?.is_none() {
        return Err(ApiError::not_found(format!(
            "account {account_id} not found"
        )));
    }
    let _one = AVATAR_WRITES.lock().await;
    let home = ctx.config.home.clone();
    let id = account_id.clone();
    let image = tokio::task::spawn_blocking(move || avatar::read(&home, &id))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(AvatarGetResult {
        account_id,
        avatar_revision: image.as_ref().map(avatar::Image::revision),
        avatar: image.map(|i| AvatarPayload {
            data: i.base64(),
            mime_type: i.mime_type.into(),
        }),
    })
}

// ---------------------------------------------------------------- registration

/// The accounts directory, live: the snapshot, then the whole snapshot again
/// after each change to accounts or tokens, as the caller may see it then.
fn accounts_topic(reg: &mut Registry) {
    reg.topic::<Empty, _, _>(
        "access.accounts",
        MethodOpts::client(
            "The accounts directory, live: access.accounts.list, then the list after each change",
        )
        .permission(Permission::DaemonRead),
        |req| async move {
            let rx = req.ctx.events.subscribe();
            let first = snapshot(&req.ctx, &req.caller).await?;
            let state = (rx, req.ctx, req.caller, 0u64);
            let events = futures::stream::unfold(Some(state), |state| async move {
                let (mut rx, ctx, caller, seq) = state?;
                loop {
                    match rx.recv().await {
                        Ok(e) if e.kind == ACCOUNTS_CHANGED || e.kind == TOKEN_CHANGED => break,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    }
                }
                // Coalesce a burst (an account revoke revokes each token).
                while let Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) =
                    rx.try_recv()
                {}
                let seq = seq + 1;
                match snapshot(&ctx, &caller).await {
                    Ok(next) => match serde_json::to_value(next) {
                        Ok(delta) => {
                            Some((SubEvent::Delta { seq, delta }, Some((rx, ctx, caller, seq))))
                        }
                        Err(e) => Some((SubEvent::Closed(internal(e)), None)),
                    },
                    Err(e) => Some((SubEvent::Closed(e), None)),
                }
            })
            .boxed();
            Ok(Subscription {
                snapshot: Some(serde_json::to_value(first).map_err(internal)?),
                seq: 0,
                binary: false,
                watch: None,
                events,
            })
        },
    );
    reg.topic_events::<AccountsSnapshot, AccountsSnapshot>("access.accounts");
}

pub fn register(reg: &mut Registry) {
    invitations::register(reg);
    reg.method(
        "access.status.get",
        MethodOpts::client("Your account and its permissions, and the access policy")
            .permission(Permission::DaemonRead),
        |req, _: Empty| async move { status(&req.ctx, &req.caller).await },
    );
    reg.method(
        "access.accounts.list",
        MethodOpts::client(
            "Accounts and their devices; permissions, metadata and every account's devices need access.manage",
        )
        .permission(Permission::DaemonRead),
        |req, _: Empty| async move { snapshot(&req.ctx, &req.caller).await },
    );
    accounts_topic(reg);
    reg.method(
        "access.policy.set",
        MethodOpts::client(
            "Change the access policy; RS always requires a token, so it can only stay protected",
        )
        .permission(Permission::AccessManage),
        |req, p: PolicySetParams| async move { set_policy(&req.ctx, p).await },
    );
    reg.method(
        "access.account.upsert_external",
        MethodOpts::client(
            "Create or update the account linked to an external identity (the Hub's users), granting no more than you hold",
        )
        .permission(Permission::AccessManage),
        |req, p: UpsertExternalParams| async move {
            upsert_external(&req.ctx, &req.caller, p).await
        },
    );
    reg.method(
        "access.account.update",
        MethodOpts::client(
            "Rename an account (your own, or any with access.manage); permissions and metadata need access.manage",
        )
        .permission(Permission::DaemonRead),
        |req, p: UpdateParams| async move { update(&req.ctx, &req.caller, p).await },
    );
    reg.method(
        "access.account.revoke",
        MethodOpts::client("Revoke an account and its tokens, closing its sessions with 4003")
            .permission(Permission::AccessManage),
        |req, p: AccountParams| async move {
            Actor::of(&req.ctx, &req.caller)
                .await?
                .require_owner_to_touch_owner(&p.account_id)?;
            revoke_account(&req.ctx, &p.account_id).await
        },
    );
    reg.method(
        "access.credential.revoke",
        MethodOpts::client(
            "Revoke one token (your own, or any with access.manage), closing its sessions with 4003",
        )
        .permission(Permission::DaemonRead),
        |req, p: CredentialParams| async move {
            revoke_credential(&req.ctx, &req.caller, &p.credential_id).await
        },
    );
    reg.method(
        "access.session.set_scope",
        MethodOpts::client("Narrow a live session's projects, workspaces and path prefixes")
            .permission(Permission::AccessManage),
        |req, mut p: SetScopeParams| async move {
            if p.session_id.is_empty() {
                return Err(ApiError::bad_request("Missing sessionId"));
            }
            if let Some(scope) = &mut p.scope {
                scope.normalize()?;
            }
            let actor = Actor::of(&req.ctx, &req.caller).await?;
            let updated = match req.ctx.services.get::<ClientRegistry>() {
                Some(registry) => {
                    registry.set_scope(&p.session_id, p.scope.clone(), |session| {
                        actor.require_owner_to_touch_owner(
                            session.account_id.as_deref().unwrap_or(OWNER_ACCOUNT),
                        )
                    })?
                }
                None => false,
            };
            Ok(SetScopeResult {
                session_id: p.session_id,
                updated,
                scope: p.scope,
            })
        },
    );
    reg.method(
        "access.session.evict",
        MethodOpts::client(
            "Close a session or an account's sessions with 4401; nothing is revoked, so they can reconnect",
        )
        .permission(Permission::AccessManage),
        |req, p: EvictParams| async move { evict(&req.ctx, &req.caller, p).await },
    );
    reg.method(
        "access.account.avatar.get",
        MethodOpts::client("An account's avatar image").permission(Permission::DaemonRead),
        |req, p: AccountParams| async move { get_avatar(&req.ctx, p.account_id).await },
    );
    reg.method(
        "access.account.avatar.set",
        MethodOpts::client(
            "Set or clear an account's avatar (your own, or any with access.manage)",
        )
        .permission(Permission::DaemonRead),
        |req, p: AvatarSetParams| async move { set_avatar(&req.ctx, &req.caller, p).await },
    );
}
