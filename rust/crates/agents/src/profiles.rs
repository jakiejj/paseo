//! Provider profiles (V12): named sets of model, mode and session config
//! options per provider, chosen at `agent.create {profile}`.
//!
//! Stored in the daemon's SQLite database (`provider_profiles`), not in
//! `config.toml`: the daemon never rewrites its config file, and profiles are
//! edited from the app at runtime. Each host keeps its own. The daemon serves
//! the profile methods ([`crate::register_profiles`]) whichever runtime runs
//! its agents; the runtime reads a profile at `agent.create` through
//! [`ProfileReader`].

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use paseo_core::{ApiError, ApiResult, Ctx, internal};
use rusqlite::{Connection, OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::store::Options;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Profile {
    pub provider: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Session config options, as `agent.create`'s `options`.
    #[serde(default)]
    pub options: Options,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(flatten)]
    pub details: ProfileDetails,
}

/// Presentation and launch values used by the shared profile editor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProfileDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_options: Option<BTreeMap<String, serde_json::Value>>,
}

/// What `agent.create` asked for explicitly; the profile fills the gaps.
#[derive(Debug, Default, PartialEq)]
pub struct Chosen {
    pub model: Option<String>,
    pub mode: Option<String>,
    pub options: Options,
}

impl Profile {
    /// Explicit `model` and `mode` win over the profile's; explicit options
    /// win key by key, the profile's other keys stay.
    pub fn apply(&self, explicit: Chosen) -> Chosen {
        let mut options = self.options.clone();
        if let Some(level) = &self.details.thinking_option_id {
            options
                .entry("thought_level".into())
                .or_insert_with(|| level.clone());
        }
        options.extend(explicit.options);
        Chosen {
            model: explicit.model.or_else(|| self.model.clone()),
            mode: explicit.mode.or_else(|| self.mode.clone()),
            options,
        }
    }
}

pub fn init_schema(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS provider_profiles (
            provider TEXT NOT NULL,
            name TEXT NOT NULL,
            json TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (provider, name));",
    )?;
    Ok(())
}

/// The `daemon_preferences` table. Its own agents migration step, since the
/// released baseline calls [`init_schema`]; also run by
/// [`crate::register_profiles`], because a daemon whose holder owns the agents
/// skips the agents steps.
pub fn init_preferences(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS daemon_preferences (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    Ok(())
}

/// Host-wide preference; absent rows retain the enabled default for existing databases.
pub async fn mcp_injection_enabled(ctx: &Ctx) -> ApiResult<bool> {
    if let Some(reader) = ctx.services.get::<dyn McpInjectionReader>() {
        return reader.enabled().await;
    }
    read_mcp_injection_enabled(ctx).await
}

async fn read_mcp_injection_enabled(ctx: &Ctx) -> ApiResult<bool> {
    ctx.db
        .call(|c| {
            let value: Option<String> = c
                .query_row(
                    "SELECT value FROM daemon_preferences WHERE key='mcp.injectIntoAgents'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            Ok(value.map(|v| v == "true").unwrap_or(true))
        })
        .await
        .map_err(internal)
}

#[async_trait::async_trait]
pub trait McpInjectionReader: Send + Sync {
    async fn enabled(&self) -> ApiResult<bool>;
}

pub async fn set_mcp_injection_enabled(ctx: &Ctx, enabled: bool) -> ApiResult<()> {
    ctx.db.call(move |c| {
        c.execute("INSERT INTO daemon_preferences(key, value) VALUES ('mcp.injectIntoAgents', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [enabled.to_string()])?;
        Ok(())
    }).await.map_err(internal)
}

/// Profiles by provider then name; of one provider with `Some`.
pub async fn list(ctx: &Ctx, provider: Option<String>) -> ApiResult<Vec<Profile>> {
    let rows: Vec<String> = ctx
        .db
        .call(move |c| {
            let mut s = c.prepare(
                "SELECT json FROM provider_profiles WHERE (?1 IS NULL OR provider=?1) ORDER BY provider, name",
            )?;
            let rows = s.query_map([provider], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(internal)?;
    rows.iter()
        .map(|j| serde_json::from_str(j).map_err(internal))
        .collect()
}

/// Where the runtime reads a profile from: the daemon's database, the one
/// copy. In process that is `ctx.db`; a runtime beside the daemon, such as
/// the agent session holder, puts a [`DbFile`] of it in `ctx.services`.
#[async_trait::async_trait]
pub trait ProfileReader: Send + Sync {
    async fn profile(&self, provider: &str, name: &str) -> ApiResult<Option<Profile>>;
}

/// The daemon's database at a path, read only.
pub struct DbFile(pub PathBuf);

#[async_trait::async_trait]
impl ProfileReader for DbFile {
    async fn profile(&self, provider: &str, name: &str) -> ApiResult<Option<Profile>> {
        let (path, provider, name) = (self.0.clone(), provider.to_owned(), name.to_owned());
        let row = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<String>> {
            if !path.exists() {
                return Ok(None);
            }
            paseo_core::db::read_host(&path, |c| {
                let table: bool = c.query_row(
                    "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='provider_profiles'",
                    [],
                    |r| r.get(0),
                )?;
                if !table {
                    return Ok(None);
                }
                Ok(c.query_row(
                    "SELECT json FROM provider_profiles WHERE provider=?1 AND name=?2",
                    [provider, name],
                    |r| r.get(0),
                )
                .optional()?)
            })
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        row.map(|j| serde_json::from_str(&j).map_err(internal))
            .transpose()
    }
}

#[async_trait::async_trait]
impl McpInjectionReader for DbFile {
    async fn enabled(&self) -> ApiResult<bool> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            paseo_core::db::read_host(&path, |c| {
                let value: Option<String> = c
                    .query_row(
                        "SELECT value FROM daemon_preferences WHERE key='mcp.injectIntoAgents'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(value.map(|v| v == "true").unwrap_or(true))
            })
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }
}

/// The profile `agent.create {profile}` names, from the [`ProfileReader`] in
/// `ctx.services`, else from `ctx.db`.
pub async fn lookup(ctx: &Ctx, provider: &str, name: &str) -> ApiResult<Option<Profile>> {
    match ctx.services.get::<dyn ProfileReader>() {
        Some(reader) => reader.profile(provider, name).await,
        None => get(ctx, provider, name).await,
    }
}

pub async fn get(ctx: &Ctx, provider: &str, name: &str) -> ApiResult<Option<Profile>> {
    let (provider, name) = (provider.to_string(), name.to_string());
    let row: Option<String> = ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT json FROM provider_profiles WHERE provider=?1 AND name=?2",
                [provider, name],
                |r| r.get(0),
            )
            .optional()?)
        })
        .await
        .map_err(internal)?;
    row.map(|j| serde_json::from_str(&j).map_err(internal))
        .transpose()
}

fn normalize(mut p: Profile) -> ApiResult<Profile> {
    p.name = p.name.trim().to_owned();
    if p.name.is_empty() {
        return Err(ApiError::bad_request("profile name is empty"));
    }
    let blank = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    p.model = blank(p.model);
    p.mode = blank(p.mode);
    p.details.system_prompt = blank(p.details.system_prompt);
    p.details.thinking_option_id = blank(p.details.thinking_option_id);
    Ok(p)
}

fn write(c: &Connection, p: &Profile) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO provider_profiles (provider, name, json, updated_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT(provider, name) DO UPDATE SET json=excluded.json, updated_at=excluded.updated_at",
        params![p.provider, p.name, serde_json::to_string(p)?, p.updated_at],
    )?;
    Ok(())
}

/// Insert or replace a profile (the name is trimmed; empty is `bad_request`).
pub async fn set(ctx: &Ctx, p: Profile) -> ApiResult<Profile> {
    let mut p = normalize(p)?;
    p.updated_at = paseo_core::ids::now_ms();
    ctx.db
        .call(move |c| {
            write(c, &p)?;
            Ok(p)
        })
        .await
        .map_err(internal)
}

/// Replace the editor's host-local list in one transaction, including renames.
pub async fn replace(ctx: &Ctx, list: Vec<Profile>) -> ApiResult<Vec<Profile>> {
    let list: Vec<_> = list.into_iter().map(normalize).collect::<ApiResult<_>>()?;
    let mut keys = HashSet::new();
    let mut ids = HashSet::new();
    for profile in &list {
        if !keys.insert((&profile.provider, &profile.name)) {
            return Err(ApiError::bad_request(
                "a provider cannot have two profiles with the same name",
            ));
        }
        if let Some(id) = &profile.details.id
            && (id.trim().is_empty() || !ids.insert(id))
        {
            return Err(ApiError::bad_request(
                "profile ids must be nonempty and unique",
            ));
        }
    }
    ctx.db
        .call(move |c| {
            let tx = c.transaction()?;
            tx.execute("DELETE FROM provider_profiles", [])?;
            let mut list = list;
            let now = paseo_core::ids::now_ms();
            for p in &mut list {
                p.updated_at = now;
                write(&tx, p)?;
            }
            tx.commit()?;
            list.sort_by(|a, b| (&a.provider, &a.name).cmp(&(&b.provider, &b.name)));
            Ok(list)
        })
        .await
        .map_err(internal)
}

/// Whether a profile was there to delete.
pub async fn delete(ctx: &Ctx, provider: &str, name: &str) -> ApiResult<bool> {
    let (provider, name) = (provider.to_string(), name.to_string());
    ctx.db
        .call(move |c| {
            Ok(c.execute(
                "DELETE FROM provider_profiles WHERE provider=?1 AND name=?2",
                [provider, name],
            )? > 0)
        })
        .await
        .map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(pairs: &[(&str, &str)]) -> Options {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn explicit_params_win_over_the_profile() {
        let p = Profile {
            provider: "claude".into(),
            name: "deep".into(),
            model: Some("opus".into()),
            mode: Some("plan".into()),
            options: opts(&[("thought_level", "high"), ("effort", "max")]),
            updated_at: 0,
            details: ProfileDetails::default(),
        };
        // Nothing explicit: all from the profile.
        assert_eq!(
            p.apply(Chosen::default()),
            Chosen {
                model: Some("opus".into()),
                mode: Some("plan".into()),
                options: p.options.clone(),
            }
        );
        // Explicit model and one option override; the rest is the profile's.
        assert_eq!(
            p.apply(Chosen {
                model: Some("sonnet".into()),
                mode: None,
                options: opts(&[("thought_level", "low"), ("extra", "1")]),
            }),
            Chosen {
                model: Some("sonnet".into()),
                mode: Some("plan".into()),
                options: opts(&[("effort", "max"), ("extra", "1"), ("thought_level", "low")]),
            }
        );
    }
}
