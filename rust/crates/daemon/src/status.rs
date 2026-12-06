//! `daemon.status`: process and host diagnostics for the app's host settings
//! page and diagnostics sheet, and `paseo daemon status`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_core::{ApiResult, Caller, Ctx, Empty, MethodOpts, Registry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatus {
    pub host_id: String,
    pub host_name: String,
    pub version: String,
    /// `version` plus the build revision: what the CLI and apps display.
    pub version_label: String,
    /// The build revision, when the build has one. Clients format it with `version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Seconds since the daemon was built (`paseo_daemon::build`).
    pub uptime_secs: u64,
    pub pid: u32,
    /// `PASEO_RS_HOME`: the home dir holding config, database and log.
    pub home: String,
    /// `[server] listen` (comma-separated when several).
    pub listen: String,
    /// The live log; written only when the daemon runs as `paseo daemon run`.
    pub log_file: String,
    /// Active (unarchived) agents; null when the count failed.
    pub agents: Option<usize>,
    /// Terminals, running or exited; null when terminals are not loaded.
    pub terminals: Option<usize>,
    /// Active (unarchived) workspaces; null when the count failed.
    pub workspaces: Option<usize>,
    /// The pty-holders this daemon is connected to (they own the terminals'
    /// processes across restarts); an older version's after an upgrade.
    #[serde(default)]
    pub pty_holders: Vec<paseo_terminals::HolderStatus>,
    pub providers: Vec<ProviderStatus>,
    /// This daemon's binary (`paseo daemon upgrade`): its sha256, and the
    /// label it was installed with. Absent until hashed after start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<crate::upgrade::DaemonBuild>,
    /// The binary the upgrade that installed this one replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_build: Option<crate::upgrade::DaemonBuild>,
    /// The newest upgrade attempt: in progress (`preflight`, `draining`,
    /// `trial`) or finished (`pass`, `fail`, `preflight_failed`, `aborted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_upgrade: Option<crate::upgrade::UpgradeRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatus {
    pub id: String,
    pub name: String,
    /// One of the provider's launch commands is on PATH.
    pub on_path: bool,
}

/// How long status waits for `provider.list`. That call can wait seconds for
/// catalog probes of freshly installed providers; status only needs the PATH
/// check, so it answers with the last list it saw instead of waiting.
const PROVIDERS_WAIT: Duration = Duration::from_millis(300);

/// The last `provider.list` answer, filled by a call that outlived its wait.
type LastProviders = Arc<Mutex<Option<Vec<ProviderStatus>>>>;

pub fn register(reg: &mut Registry) {
    let started = Instant::now();
    let last = LastProviders::default();
    reg.method(
        "daemon.status",
        MethodOpts::client("Daemon process diagnostics: version, uptime, paths, counts, providers"),
        {
            let last = last.clone();
            move |req, _: Empty| {
                let last = last.clone();
                async move { Ok(status(&req.ctx, started, &last).await) }
            }
        },
    );
    reg.method(
        "daemon.diagnostics",
        MethodOpts::client(
            "Bug-report bundle (.tar.gz): log tail, config without secrets, version, features, status",
        ),
        move |req, p: crate::diagnostics::DiagnosticsParams| {
            let last = last.clone();
            async move {
                let st = serde_json::to_value(status(&req.ctx, started, &last).await)
                    .unwrap_or(Value::Null);
                crate::diagnostics::diagnostics(&req.ctx, st, p).await
            }
        },
    );
}

async fn list_providers(ctx: Ctx) -> Option<Vec<ProviderStatus>> {
    // `probe: false` asks `provider.list` to skip probing; versions that
    // don't know it ignore it, which is what the wait below is for.
    let v = ctx
        .call_local(
            Caller::Internal,
            "provider.list",
            json!({ "probe": false }),
            None,
            None,
        )
        .await
        .ok()?;
    let list = v
        .as_array()?
        .iter()
        .map(|p| ProviderStatus {
            id: p["id"].as_str().unwrap_or_default().into(),
            name: p["name"].as_str().unwrap_or_default().into(),
            on_path: p["available"].as_bool().unwrap_or(false),
        })
        .collect();
    Some(list)
}

/// `provider.list` within `PROVIDERS_WAIT`, else the last list seen (empty
/// before the first). A slow call keeps running and updates `last`.
async fn providers(ctx: &Ctx, last: &LastProviders) -> Vec<ProviderStatus> {
    let (ctx, store) = (ctx.clone(), last.clone());
    let task = tokio::spawn(async move {
        let list = list_providers(ctx).await;
        if let Some(l) = &list {
            *paseo_core::lock(&store) = Some(l.clone());
        }
        list
    });
    match tokio::time::timeout(PROVIDERS_WAIT, task).await {
        Ok(Ok(Some(list))) => list,
        _ => paseo_core::lock(last).clone().unwrap_or_default(),
    }
}

async fn len_of(ctx: &Ctx, method: &str, params: Value) -> Option<usize> {
    let r: ApiResult<Value> = ctx
        .call_local(Caller::Internal, method, params, None, None)
        .await;
    r.ok()?.as_array().map(Vec::len)
}

async fn status(ctx: &Ctx, started: Instant, last: &LastProviders) -> DaemonStatus {
    let providers = providers(ctx, last).await;
    let (build, previous_build, last_upgrade) = crate::upgrade::status(ctx);
    DaemonStatus {
        host_id: ctx.host_id.clone(),
        host_name: ctx.host_name.clone(),
        version: ctx.version.clone(),
        version_label: ctx.version_label.clone(),
        revision: paseo_core::protocol::build_revision().map(String::from),
        uptime_secs: started.elapsed().as_secs(),
        pid: std::process::id(),
        home: ctx.config.home.display().to_string(),
        listen: ctx.config.server.listen.to_string(),
        log_file: ctx
            .config
            .home
            .join(crate::logfile::LOG_FILE)
            .display()
            .to_string(),
        agents: len_of(ctx, "agent.list", json!({ "archived": false })).await,
        terminals: ctx
            .services
            .get::<paseo_terminals::Manager>()
            .map(|m| m.list(|_| true).len()),
        workspaces: len_of(ctx, "workspace.list", json!({})).await,
        pty_holders: ctx
            .services
            .get::<paseo_terminals::Manager>()
            .map(|m| m.holders())
            .unwrap_or_default(),
        providers,
        build,
        previous_build,
        last_upgrade,
    }
}
