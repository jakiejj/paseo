//! Provider profiles (V12): named sets of model, mode and session config
//! options per provider, chosen at `agent.create {profile}`.
//!
//! Stored in SQLite (`provider_profiles`), next to the provider catalog
//! cache, not in `config.toml`: the daemon never rewrites its config file,
//! and profiles are edited from the app at runtime. Each host keeps its own.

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

/// Insert or replace a profile (the name is trimmed; empty is `bad_request`).
pub async fn set(ctx: &Ctx, mut p: Profile) -> ApiResult<Profile> {
    p.name = p.name.trim().to_string();
    if p.name.is_empty() {
        return Err(ApiError::bad_request("profile name is empty"));
    }
    let blank = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    p.model = blank(p.model);
    p.mode = blank(p.mode);
    p.updated_at = paseo_core::ids::now_ms();
    let json = serde_json::to_string(&p).map_err(internal)?;
    let (provider, name, at) = (p.provider.clone(), p.name.clone(), p.updated_at);
    ctx.db
        .call(move |c| {
            c.execute(
                "INSERT INTO provider_profiles (provider, name, json, updated_at) VALUES (?1,?2,?3,?4)
                 ON CONFLICT(provider, name) DO UPDATE SET json=excluded.json, updated_at=excluded.updated_at",
                params![provider, name, json, at],
            )?;
            Ok(())
        })
        .await
        .map_err(internal)?;
    Ok(p)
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
