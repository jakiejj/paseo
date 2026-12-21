//! Settings follow the runtime into the session holder. Persist only explicit
//! overrides so a patch to one field leaves the others under TOML control.
use paseo_core::Permission;
use paseo_core::{ApiResult, Ctx, Empty, MethodOpts, Registry, internal};
use rusqlite::OptionalExtension;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::AgentsConfig;

pub const CAPABILITY: &str = "idle_runtime_cleanup";
pub const GET: &str = "agent.idle_cleanup.get";
pub const PATCH: &str = "agent.idle_cleanup.patch";
pub const KEY: &str = "agents.idle_cleanup";

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct IdleCleanup {
    pub enabled: bool,
    pub force: bool,
    pub hook: String,
    // Detect disable/re-enable during a provider probe, even if values match.
    #[serde(skip)]
    pub generation: u64,
}

#[derive(Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdleCleanupPatch {
    enabled: Option<bool>,
    force: Option<bool>,
    hook: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Overrides {
    generation: u64,
    values: IdleCleanupPatch,
}

impl Overrides {
    fn resolve(self, cfg: AgentsConfig) -> IdleCleanup {
        let hook = self
            .values
            .hook
            .or(cfg.idle_release_hook)
            .unwrap_or_default();
        IdleCleanup {
            enabled: self
                .values
                .enabled
                .or(cfg.idle_runtime_cleanup)
                .unwrap_or(true),
            force: self.values.force.unwrap_or(cfg.force_idle_runtime_cleanup),
            hook: if hook.trim().is_empty() {
                String::new()
            } else {
                hook
            },
            generation: self.generation,
        }
    }
}

pub async fn load(ctx: &Ctx) -> ApiResult<IdleCleanup> {
    let stored: Overrides = ctx
        .db
        .kv_get(KEY)
        .await
        .map_err(internal)?
        .map(|v| serde_json::from_str(&v))
        .transpose()
        .map_err(internal)?
        .unwrap_or_default();
    Ok(stored.resolve(ctx.config.section("agents").map_err(internal)?))
}

async fn patch(ctx: &Ctx, p: IdleCleanupPatch) -> ApiResult<IdleCleanup> {
    let cfg = ctx.config.section("agents").map_err(internal)?;
    ctx.db
        .call(move |c| {
            // Serialize concurrent partial writes from different devices.
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut stored: Overrides = tx
                .query_row("SELECT v FROM kv WHERE k=?1", [KEY], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .map(|s| serde_json::from_str(&s))
                .transpose()?
                .unwrap_or_default();
            stored.values.enabled = p.enabled.or(stored.values.enabled);
            stored.values.force = p.force.or(stored.values.force);
            if let Some(hook) = p.hook {
                stored.values.hook = Some(if hook.trim().is_empty() {
                    String::new()
                } else {
                    hook
                });
            }
            stored.generation += 1;
            tx.execute(
                "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
                [KEY, &serde_json::to_string(&stored)?],
            )?;
            tx.commit()?;
            Ok(stored.resolve(cfg))
        })
        .await
        .map_err(internal)
}

pub fn register(reg: &mut Registry) {
    reg.capability(CAPABILITY);
    reg.method(
        GET,
        MethodOpts::client("Read idle agent runtime cleanup settings")
            .permission(Permission::DaemonRead),
        |req, _: Empty| async move { load(&req.ctx).await },
    );
    reg.method(
        PATCH,
        MethodOpts::client(
            "Patch idle agent runtime cleanup settings. A blank hook clears the command.",
        )
        .permission(Permission::DaemonManage),
        |req, p: IdleCleanupPatch| async move { patch(&req.ctx, p).await },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::{Caller, config::Config, db::Db};
    use serde_json::json;

    #[tokio::test]
    async fn partial_updates_survive_restart_and_blank_hook_clears_toml() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[agents]\nidle_release_hook = 'echo from TOML'\n")?;
        let open = || -> anyhow::Result<Ctx> {
            let ctx = Ctx::with_db(
                Config::load(dir.path())?,
                Db::open(&dir.path().join("paseo.db"))?,
            )?;
            let mut reg = ctx.new_registry();
            register(&mut reg);
            ctx.install_registry(reg);
            Ok(ctx)
        };
        {
            let ctx = open()?;
            let call = |method, p| ctx.call_local(Caller::Internal, method, p, None, None);
            assert_eq!(
                call(GET, json!({})).await?,
                json!({"enabled": true, "force": false, "hook":"echo from TOML"})
            );
            let before = load(&ctx).await?;
            call(PATCH, json!({"enabled":false})).await?;
            call(PATCH, json!({"enabled":true})).await?;
            assert_ne!(before.generation, load(&ctx).await?.generation);
            tokio::try_join!(
                call(PATCH, json!({"force":true})),
                call(PATCH, json!({"hook":"  "}))
            )?;
        }
        let ctx = open()?;
        assert_eq!(
            ctx.call_local(Caller::Internal, GET, json!({}), None, None)
                .await?,
            json!({"enabled":true, "force":true, "hook":""})
        );
        Ok(())
    }
}
