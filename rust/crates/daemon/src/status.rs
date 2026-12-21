//! `daemon.status`: process and host diagnostics for the app's host settings
//! page and diagnostics sheet, and `paseo daemon status`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_core::Permission;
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
    /// An exec into an updated binary can preserve the PID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// `PASEO_RS_HOME`: the home dir holding config, database and log.
    pub home: String,
    /// `[server] listen` (comma-separated when several).
    pub listen: String,
    /// The live log; written only when the daemon runs as `paseo daemon run`.
    pub log_file: String,
    /// Active (unarchived) agents: the last count, which may be a moment
    /// old; null before the first count answered.
    pub agents: Option<usize>,
    /// Terminals, running or exited; null when terminals are not loaded.
    pub terminals: Option<usize>,
    /// Active (unarchived) workspaces: the last count, which may be a moment
    /// old; null before the first count answered.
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

/// How long status waits for a fresh agent or workspace count. Those lists
/// wait behind startup recovery, the agent holder and the disk: on a loaded
/// host minutes, during which an upgrade preflight and every health check
/// polled a status that did not answer. Status answers with the last count.
const COUNT_WAIT: Duration = Duration::from_secs(1);

/// A value status reports that another method computes and that can be slow.
/// One refresh runs at a time, in the background; status waits a moment for
/// it and otherwise answers with the last value.
struct Recent<T> {
    state: Arc<Mutex<RecentState<T>>>,
}

struct RecentState<T> {
    last: Option<T>,
    /// Closed when the refresh in flight ends.
    refreshing: Option<tokio::sync::watch::Receiver<()>>,
}

impl<T> Clone for Recent<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(RecentState {
                last: None,
                refreshing: None,
            })),
        }
    }
}

impl<T: Clone + Send + 'static> Recent<T> {
    /// The value `refresh` makes if it ends within `wait`, else the last one.
    /// `refresh` runs only when no refresh is in flight; a `None` keeps the
    /// last value.
    async fn get<F>(&self, wait: Duration, refresh: F) -> Option<T>
    where
        F: std::future::Future<Output = Option<T>> + Send + 'static,
    {
        let mut done = {
            let mut st = paseo_core::lock(&self.state);
            match &st.refreshing {
                Some(done) => done.clone(),
                None => {
                    let (end, done) = tokio::sync::watch::channel(());
                    st.refreshing = Some(done.clone());
                    let state = self.state.clone();
                    tokio::spawn(async move {
                        let value = refresh.await;
                        let mut st = paseo_core::lock(&state);
                        if value.is_some() {
                            st.last = value;
                        }
                        st.refreshing = None;
                        drop(st);
                        drop(end);
                    });
                    done
                }
            }
        };
        // Ends when the sender drops: the refresh stored its value.
        let _ = tokio::time::timeout(wait, done.changed()).await;
        paseo_core::lock(&self.state).last.clone()
    }
}

/// What status keeps between calls.
#[derive(Clone, Default)]
struct Last {
    providers: Recent<Vec<ProviderStatus>>,
    agents: Recent<usize>,
    workspaces: Recent<usize>,
}

pub fn register(reg: &mut Registry) {
    let started = Instant::now();
    let last = Last::default();
    reg.method(
        "daemon.status",
        MethodOpts::client("Daemon process diagnostics: version, uptime, paths, counts, providers")
            .permission(Permission::DaemonRead),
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
        ).permission(Permission::DaemonRead),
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

async fn len_of(ctx: Ctx, method: &'static str, params: Value) -> Option<usize> {
    let r: ApiResult<Value> = ctx
        .call_local(Caller::Internal, method, params, None, None)
        .await;
    r.ok()?.as_array().map(Vec::len)
}

async fn status(ctx: &Ctx, started: Instant, last: &Last) -> DaemonStatus {
    // Each waits at most its moment, all at once.
    let (providers, agents, workspaces) = tokio::join!(
        last.providers
            .get(PROVIDERS_WAIT, list_providers(ctx.clone())),
        last.agents.get(
            COUNT_WAIT,
            len_of(ctx.clone(), "agent.list", json!({ "archived": false }))
        ),
        last.workspaces
            .get(COUNT_WAIT, len_of(ctx.clone(), "workspace.list", json!({}))),
    );
    let (build, previous_build, last_upgrade) = crate::upgrade::status(ctx);
    static INSTANCE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| paseo_core::ids::new_id("worker"));
    DaemonStatus {
        instance: Some(INSTANCE.clone()),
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
        agents,
        terminals: ctx
            .services
            .get::<paseo_terminals::Manager>()
            .map(|m| m.list(|_| true).len()),
        workspaces,
        pty_holders: ctx
            .services
            .get::<paseo_terminals::Manager>()
            .map(|m| m.holders())
            .unwrap_or_default(),
        providers: providers.unwrap_or_default(),
        build,
        previous_build,
        last_upgrade,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// `agent.list` stuck behind startup recovery on a loaded host: status
    /// still answers at once, with the count null until the list answers,
    /// and never starts a second list while one waits.
    #[tokio::test]
    async fn status_answers_while_a_list_waits() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::open(paseo_core::config::Config::load(dir.path())?)?;
        let mut reg = ctx.new_registry();
        let release = Arc::new(tokio::sync::Notify::new());
        let lists = Arc::new(AtomicUsize::new(0));
        {
            let (release, lists) = (release.clone(), lists.clone());
            reg.method(
                "agent.list",
                MethodOpts::client("test: waits until released"),
                move |_, _: Value| {
                    let (release, lists) = (release.clone(), lists.clone());
                    async move {
                        lists.fetch_add(1, Ordering::SeqCst);
                        release.notified().await;
                        Ok(json!([1, 2]))
                    }
                },
            );
        }
        reg.method(
            "workspace.list",
            MethodOpts::client("test"),
            |_, _: Value| async { Ok(json!([1])) },
        );
        register(&mut reg);
        ctx.install_registry(reg);
        let status = || async {
            tokio::time::timeout(
                Duration::from_secs(10),
                ctx.call_local(Caller::Internal, "daemon.status", json!({}), None, None),
            )
            .await
            .map_err(|_| anyhow::anyhow!("daemon.status waited on agent.list"))?
            .map_err(anyhow::Error::from)
        };
        for _ in 0..3 {
            let st = status().await?;
            assert_eq!(st["agents"], Value::Null, "{st}");
            assert_eq!(st["workspaces"], json!(1), "{st}");
        }
        assert_eq!(
            lists.load(Ordering::SeqCst),
            1,
            "a second agent.list started"
        );
        release.notify_one();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if status().await?["agents"] == json!(2) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "the count never arrived");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}
