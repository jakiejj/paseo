//! External apps have their own credentials. Never feed them into core device
//! authentication, which would also admit the app to WebSocket and REST APIs.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use paseo_core::{
    ApiError, ApiResult, Ctx, Permission, PermissionSet, db::Migrations, internal, registry::Caller,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

mod config;
pub(super) use config::{anonymous, configure, status};
#[cfg(test)]
mod tests;

pub static MIGRATIONS: Migrations = Migrations {
    owner: "mcp_server",
    steps: &[|c| {
        c.execute_batch(
            "
 CREATE TABLE IF NOT EXISTS mcp_server_credentials (
   id TEXT PRIMARY KEY, label TEXT NOT NULL, secret_hash TEXT NOT NULL,
   permissions_json TEXT NOT NULL, created_at TEXT NOT NULL,
   last_used_at TEXT, expires_at TEXT, auth_kind TEXT NOT NULL,
   redirect_host TEXT, issuer TEXT NOT NULL
 );
 CREATE TABLE IF NOT EXISTS mcp_server_oauth_keys (
   id INTEGER PRIMARY KEY, signing_key TEXT NOT NULL, created_at TEXT NOT NULL
 );
 CREATE TABLE IF NOT EXISTS mcp_server_config (
   id INTEGER PRIMARY KEY CHECK(id=1), settings TEXT NOT NULL
 );",
        )?;
        Ok(())
    }],
};

pub(super) async fn init(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])
}

fn database_error(e: anyhow::Error) -> ApiError {
    e.downcast::<ApiError>().unwrap_or_else(internal)
}

fn invalid() -> ApiError {
    ApiError::forbidden("Invalid MCP credential")
}

// PermissionSet deserialization ignores unknown strings for account compatibility.
// Reject the entire credential instead, including when reading stored records.
fn parse_permissions(value: &Value) -> ApiResult<PermissionSet> {
    let names: Vec<Permission> = serde_json::from_value(value.clone())
        .map_err(|_| ApiError::bad_request("Invalid MCP permissions"))?;
    if names.len() > 32 {
        return Err(ApiError::bad_request("Too many MCP permissions"));
    }
    Ok(PermissionSet::of(&names))
}

pub(super) fn permissions(caller: &Caller, value: &Value) -> ApiResult<PermissionSet> {
    let set = parse_permissions(value)?;
    if !matches!(caller, Caller::Internal) && !caller.grants().is_some_and(|g| g.contains_all(set))
    {
        return Err(ApiError::forbidden(
            "Cannot grant permissions you do not hold",
        ));
    }
    Ok(set)
}

pub(super) fn validate_grant(caller: &Caller, value: &Value) -> ApiResult<()> {
    if permissions(caller, value)?.is_empty() {
        return Err(ApiError::bad_request("Choose at least one permission"));
    }
    Ok(())
}

async fn grantor(ctx: &Ctx, caller: &Caller) -> ApiResult<(String, PermissionSet)> {
    // Resource scopes cannot be represented by an MCP permission list.
    if ctx.has_session_scope() {
        return Err(ApiError::forbidden(
            "Scoped sessions cannot grant MCP access",
        ));
    }
    let id = match caller {
        Caller::Client { account_id, .. } => account_id.as_str(),
        Caller::Internal => paseo_core::auth::OWNER_ACCOUNT,
        _ => return Err(ApiError::forbidden("Only a device can grant MCP access")),
    };
    Ok((id.to_owned(), ctx.authority(caller).await?))
}

async fn principal(
    ctx: &Ctx,
    id: &str,
    account_id: String,
    grants: PermissionSet,
) -> ApiResult<Caller> {
    let account = ctx
        .auth
        .account_permissions(&account_id)
        .await
        .map_err(internal)?
        .ok_or_else(invalid)?;
    Ok(Caller::Client {
        name: format!("pmcp_{id}"),
        account_id,
        grants: Some(account.intersection(grants)),
    })
}

fn hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}
fn now() -> ApiResult<String> {
    OffsetDateTime::now_utc().format(&Rfc3339).map_err(internal)
}
fn future(s: &str) -> bool {
    OffsetDateTime::parse(s, &Rfc3339).is_ok_and(|t| t > OffsetDateTime::now_utc())
}

pub(super) async fn create(ctx: &Ctx, caller: &Caller, p: Value) -> ApiResult<Value> {
    issue(ctx, caller, &p, None).await
}
pub(super) async fn create_oauth(ctx: &Ctx, caller: &Caller, p: Value) -> ApiResult<Value> {
    let host = p["redirectHost"]
        .as_str()
        .filter(|h| !h.is_empty() && !h.contains('\0'))
        .ok_or_else(|| ApiError::bad_request("Missing redirect host"))?;
    issue(ctx, caller, &p, Some(host.to_owned())).await
}

async fn issue(
    ctx: &Ctx,
    caller: &Caller,
    p: &Value,
    redirect: Option<String>,
) -> ApiResult<Value> {
    let (issuer, held) = grantor(ctx, caller).await?;
    validate_grant(caller, &p["permissions"])?;
    let grants = parse_permissions(&p["permissions"])?;
    if !held.contains(Permission::AccessManage) || !held.contains_all(grants) {
        return Err(ApiError::forbidden(
            "Insufficient permissions for MCP credential",
        ));
    }
    let label = p["label"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 100 && !s.contains('\0'))
        .ok_or_else(|| ApiError::bad_request("Invalid MCP credential label"))?
        .to_owned();
    let expires = p
        .get("expiresAt")
        .map(|v| {
            v.as_str()
                .filter(|s| future(s))
                .map(str::to_owned)
                .ok_or_else(|| ApiError::bad_request("Expected a future expiry"))
        })
        .transpose()?;
    let id = paseo_core::ids::secret(8);
    let secret = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let token = format!("pmcp_{id}_{secret}");
    let digest = hash(&secret);
    let created = now()?;
    let kind = if redirect.is_some() { "oauth" } else { "token" };
    let credential = json!({
        "id": id, "label": label, "authKind": kind, "redirectHost": redirect,
        "permissions": grants, "createdAt": created, "lastUsedAt": null, "expiresAt": expires
    });
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            if tx.query_row("SELECT count(*) FROM mcp_server_credentials", [], |r| {
                r.get::<_, i64>(0)
            })? >= 200
            {
                return Err(ApiError::limit_exceeded(
                    "Revoke an MCP credential before adding another",
                )
                .into());
            }
            tx.execute(
                "INSERT INTO mcp_server_credentials(id, label, auth_kind, redirect_host,
            permissions_json, created_at, expires_at, secret_hash, issuer)
            VALUES(?,?,?,?,?,?,?,?,?)",
                params![
                    id,
                    label,
                    kind,
                    redirect,
                    grants.to_json(),
                    created,
                    expires,
                    digest,
                    issuer
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(database_error)?;
    Ok(json!({"token":token,"credential":credential}))
}

pub(super) async fn revoke(ctx: &Ctx, p: Value) -> ApiResult<Value> {
    let id = p["credentialId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| ApiError::bad_request("Invalid credential ID"))?
        .to_owned();
    ctx.db
        .call(move |c| {
            let revoked = c.execute("DELETE FROM mcp_server_credentials WHERE id=?", [&id])? > 0;
            Ok(json!({"credentialId":id,"revoked":revoked}))
        })
        .await
        .map_err(internal)
}

pub(super) async fn list(ctx: &Ctx) -> ApiResult<Vec<Value>> {
    ctx.db
        .call(|c| {
            let mut stmt = c.prepare(
                "SELECT id, label, auth_kind, redirect_host, permissions_json,
            created_at, last_used_at, expires_at FROM mcp_server_credentials
            ORDER BY created_at DESC, rowid DESC",
            )?;
            let mut rows = stmt.query([])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                let Ok(names) = serde_json::from_str::<Value>(&row.get::<_, String>(4)?) else {
                    continue;
                };
                let Ok(grants) = parse_permissions(&names) else {
                    continue;
                };
                let kind: String = row.get(2)?;
                if !matches!(kind.as_str(), "token" | "oauth") || grants.is_empty() {
                    continue;
                }
                result.push(json!({
                    "id": row.get::<_,String>(0)?,
                    "label": row.get::<_,String>(1)?,
                    "authKind": kind,
                    "redirectHost": row.get::<_,Option<String>>(3)?,
                    "permissions": grants,
                    "createdAt": row.get::<_,String>(5)?,
                    "lastUsedAt": row.get::<_,Option<String>>(6)?,
                    "expiresAt": row.get::<_,Option<String>>(7)?
                }));
            }
            Ok(result)
        })
        .await
        .map_err(internal)
}

pub(super) async fn authenticate(ctx: &Ctx, token: &str) -> ApiResult<Caller> {
    let (id, secret) = token
        .strip_prefix("pmcp_")
        .and_then(|s| s.split_once('_'))
        .filter(|(id, s)| {
            id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) && s.len() == 43
        })
        .ok_or_else(invalid)?;
    let key = id.to_owned();
    let digest = hash(secret);
    let (issuer, grants) = ctx
        .db
        .call(move |c| {
            let config = config::read(c)?;
            let (stored, kind, issuer, names, expires) = c
                .query_row(
                    "SELECT secret_hash, auth_kind, issuer, permissions_json, expires_at
                FROM mcp_server_credentials WHERE id=?",
                    [&key],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(invalid)?;
            if !config.accepts(&kind)
                || !bool::from(stored.as_bytes().ct_eq(digest.as_bytes()))
                || expires.is_some_and(|e| !future(&e))
            {
                return Err(invalid().into());
            }
            let grants = parse_permissions(&serde_json::from_str(&names).map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
            if grants.is_empty() {
                return Err(invalid().into());
            }
            Ok((issuer, grants))
        })
        .await
        .map_err(database_error)?;
    let caller = principal(ctx, id, issuer, grants).await?;
    let id = id.to_owned();
    ctx.db
        .call(move |c| {
            c.execute(
                "UPDATE mcp_server_credentials SET last_used_at=?
                WHERE id=? AND (last_used_at IS NULL OR
                julianday(last_used_at)<=julianday('now','-1 minute'))",
                params![now()?, id],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    Ok(caller)
}
