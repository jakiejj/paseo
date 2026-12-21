//! Account and credential rows for the `access.*` methods. A credential is a
//! client token (`tokens`); the tables belong to [`crate::auth`].

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use crate::auth::{LINK_TOKEN_PREFIX, OWNER_ACCOUNT};
use crate::permissions::PermissionSet;

/// One row of `accounts`.
#[derive(Debug, Clone)]
pub(super) struct AccountRow {
    pub id: String,
    pub label: String,
    pub service: bool,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub permissions: PermissionSet,
    pub metadata: Map<String, Value>,
}

/// One live client token of an account.
#[derive(Debug, Clone)]
pub(super) struct CredentialRow {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub created_at: i64,
}

const SELECT_ACCOUNTS: &str = "SELECT id, label, service, created_at, revoked_at, permissions_json, metadata_json FROM accounts";

fn account_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(AccountRow, String, String)> {
    Ok((
        AccountRow {
            id: r.get(0)?,
            label: r.get(1)?,
            service: r.get::<_, i64>(2)? != 0,
            created_at: r.get(3)?,
            revoked_at: r.get(4)?,
            permissions: PermissionSet::EMPTY,
            metadata: Map::new(),
        },
        r.get(5)?,
        r.get(6)?,
    ))
}

fn parse_account((mut row, permissions, metadata): (AccountRow, String, String)) -> AccountRow {
    row.permissions = PermissionSet::from_json(&permissions).unwrap_or_default();
    row.metadata = match serde_json::from_str(&metadata) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    row
}

pub(super) fn account(c: &Connection, id: &str) -> anyhow::Result<Option<AccountRow>> {
    let row = c
        .query_row(&format!("{SELECT_ACCOUNTS} WHERE id=?1"), [id], account_row)
        .optional()?;
    Ok(row.map(parse_account))
}

/// Live accounts, the owner first, then oldest first (as TS lists them).
pub(super) fn live_accounts(c: &Connection) -> anyhow::Result<Vec<AccountRow>> {
    let mut s = c.prepare(&format!(
        "{SELECT_ACCOUNTS} WHERE revoked_at IS NULL
         ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, created_at ASC, rowid ASC"
    ))?;
    let rows = s
        .query_map([OWNER_ACCOUNT], account_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().map(parse_account).collect())
}

/// Live client tokens that belong to an account: not revoked, not the CLI's
/// short-lived bootstrap tokens, not cluster link tokens.
const CREDENTIALS: &str = "SELECT id, account_id, name, created_at FROM tokens
     WHERE kind='client' AND revoked_at IS NULL AND expires_at IS NULL
       AND account_id IS NOT NULL AND substr(name, 1, 5) <> ?1";

pub(super) fn credentials(c: &Connection) -> anyhow::Result<Vec<CredentialRow>> {
    let mut s = c.prepare(&format!("{CREDENTIALS} ORDER BY created_at ASC, rowid ASC"))?;
    let rows = s
        .query_map([LINK_TOKEN_PREFIX], |r| {
            Ok(CredentialRow {
                id: r.get(0)?,
                account_id: r.get(1)?,
                name: r.get(2)?,
                created_at: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The account a client token belongs to, revoked or not; `None` for an
/// unknown id or a token that is not a credential (agent, link).
pub(super) fn credential_account(c: &Connection, id: &str) -> anyhow::Result<Option<String>> {
    Ok(c.query_row(
        "SELECT account_id FROM tokens
         WHERE id=?1 AND kind='client' AND account_id IS NOT NULL AND substr(name, 1, 5) <> ?2",
        params![id, LINK_TOKEN_PREFIX],
        |r| r.get(0),
    )
    .optional()?)
}

/// Ids of the account's tokens that are not yet revoked.
pub(super) fn live_token_ids(c: &Connection, account_id: &str) -> anyhow::Result<Vec<String>> {
    let mut s = c.prepare("SELECT id FROM tokens WHERE account_id=?1 AND revoked_at IS NULL")?;
    let ids = s
        .query_map([account_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Write an account's label, service flag, grants and plugin data.
pub(super) fn write_account(c: &Connection, row: &AccountRow) -> anyhow::Result<()> {
    c.execute(
        "UPDATE accounts SET label=?2, service=?3, permissions_json=?4, metadata_json=?5 WHERE id=?1",
        params![
            row.id,
            row.label,
            i64::from(row.service),
            row.permissions.to_json(),
            Value::Object(row.metadata.clone()).to_string()
        ],
    )?;
    Ok(())
}

/// Core migration step 5 ([`crate::ctx::MIGRATIONS`]): the external identity
/// an account is linked to (TS `external_provider`, `external_subject`), at
/// most one account per identity. Local to this host: it does not replicate.
pub(crate) fn add_external_identity(c: &Connection) -> anyhow::Result<()> {
    for column in ["external_provider", "external_subject"] {
        let has = c
            .prepare("SELECT 1 FROM pragma_table_info('accounts') WHERE name = ?1")?
            .exists([column])?;
        if !has {
            c.execute_batch(&format!("ALTER TABLE accounts ADD COLUMN {column} TEXT;"))?;
        }
    }
    c.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS accounts_external
         ON accounts (external_provider, external_subject)
         WHERE external_provider IS NOT NULL;",
    )?;
    Ok(())
}

/// The account linked to `(provider, subject)`, revoked or not.
pub(super) fn external_account(
    c: &Connection,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<AccountRow>> {
    let row = c
        .query_row(
            &format!("{SELECT_ACCOUNTS} WHERE external_provider=?1 AND external_subject=?2"),
            [provider, subject],
            account_row,
        )
        .optional()?;
    Ok(row.map(parse_account))
}

/// Link account `id` to `(provider, subject)`, or unlink it with `None`.
pub(super) fn link_external(
    c: &Connection,
    id: &str,
    identity: Option<(&str, &str)>,
) -> anyhow::Result<()> {
    let (provider, subject) = identity.unzip();
    c.execute(
        "UPDATE accounts SET external_provider=?2, external_subject=?3 WHERE id=?1",
        params![id, provider, subject],
    )?;
    Ok(())
}

/// Apply a metadata patch: top-level keys replace, `null` removes the key.
pub(super) fn patch_metadata(metadata: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (key, value) in patch {
        if value.is_null() {
            metadata.remove(&key);
        } else {
            metadata.insert(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_patches_replace_top_level_keys_and_null_removes() {
        let mut m = json!({"a": 1, "b": {"x": 1}})
            .as_object()
            .cloned()
            .unwrap_or_default();
        let patch = json!({"a": null, "b": {"y": 2}, "c": "new"})
            .as_object()
            .cloned()
            .unwrap_or_default();
        patch_metadata(&mut m, patch);
        assert_eq!(Value::Object(m), json!({"b": {"y": 2}, "c": "new"}));
    }
}
