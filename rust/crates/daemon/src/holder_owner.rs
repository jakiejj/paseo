//! `paseo daemon holder-run`: the agent session holder of a marked home,
//! started by a fixture daemon (`--holder-fixture-start`) when none runs.
//!
//! It owns the marked store exclusively ([`OWNER_LOCK`]), runs the agent
//! runtime and its provider processes, and publishes the private endpoint
//! the daemon attaches to. It leaves the daemon's session, outlives daemon
//! restarts and upgrades, and stops on the local stop request or SIGTERM.
//! A clean stop shuts its providers down and removes the endpoint. Any other
//! exit leaves the endpoint directory behind, which fences the next start
//! until someone recovers the home.
//!
//! What it takes from the host is by stable id: the host id from the host
//! database, and workspaces read from it without a writer.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use paseo_agents::Agents;
use paseo_agents::holder::Listener;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::services::WorkspaceService;
use paseo_core::{ApiError, ApiResult, Ctx, ScopeProvider, internal};
use paseo_protocol::types::Workspace;

/// Held, with the holder's pid in it, for as long as a holder owns the store.
pub(crate) const OWNER_LOCK: &str = "agent-runtime/owner.lock";

/// After a graceful stop, hold the lock until the process exits and the OS
/// closes its final database connections, including those on Tokio tasks.
static EXIT_OWNER: OnceLock<std::fs::File> = OnceLock::new();

/// Workspaces by stable id, read from the host database the daemon owns.
struct HostWorkspaces(PathBuf);

#[async_trait]
impl WorkspaceService for HostWorkspaces {
    async fn get(&self, id: &str) -> ApiResult<Workspace> {
        let (db, id) = (self.0.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || paseo_workspaces::read_workspace(&db, &id))
            .await
            .map_err(internal)?
    }

    async fn ensure_for_dir(&self, dir: &str) -> ApiResult<Workspace> {
        Err(ApiError::unsupported(format!(
            "the agent holder does not open projects ({dir}); the daemon does"
        )))
    }
}

/// The scope rule's workspaces half (see `paseo_core::Caller`): an agent
/// owns a workspace it created, read from the host database.
struct HostCreatedBy(PathBuf);

#[async_trait]
impl ScopeProvider for HostCreatedBy {
    async fn owns(&self, agent: &str, workspace_id: &str) -> bool {
        let (db, workspace, agent) = (self.0.clone(), workspace_id.to_owned(), agent.to_owned());
        let owns = tokio::task::spawn_blocking(move || {
            paseo_workspaces::read_created_by(&db, &workspace, &agent)
        })
        .await
        .map_err(internal)
        .and_then(|owns| owns);
        owns.unwrap_or_else(|e| {
            tracing::warn!("workspace scope: {}", e.message);
            false
        })
    }
}

/// Take the store's exclusive owner lock and record this pid in it.
pub(crate) fn claim(home: &Path) -> anyhow::Result<std::fs::File> {
    let path = home.join(OWNER_LOCK);
    let mut file = paseo_core::fsutil::private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    file.try_lock()
        .map_err(|e| anyhow::anyhow!("another agent holder owns {}: {e}", path.display()))?;
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    file.sync_all()?;
    Ok(file)
}

/// Whether a holder process owns the store now.
pub(crate) fn claimed(home: &Path) -> anyhow::Result<bool> {
    let file = match std::fs::File::open(home.join(OWNER_LOCK)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    Ok(match file.try_lock_shared() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    })
}

/// A marked store this build can own: a SQLite database that passes
/// `quick_check`, whose schemas are not newer than this build's, and that is
/// not pinned to another host. A store that fails stays fenced: no holder
/// opens it and the daemon does not start.
pub(crate) fn check_store(store: &Path, host: Option<&str>) -> anyhow::Result<()> {
    let checked = (|| {
        Db::check_readable(
            store,
            &[&paseo_core::ctx::MIGRATIONS, &paseo_agents::MIGRATIONS],
        )?;
        let db = rusqlite::Connection::open_with_flags(
            store,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let check: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "quick_check: {check}");
        let meta: bool = db.query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='meta'",
            [],
            |r| r.get(0),
        )?;
        if let (true, Some(host)) = (meta, host) {
            let pinned: Option<String> = db
                .query_row("SELECT v FROM meta WHERE k='host_id'", [], |r| r.get(0))
                .ok();
            ensure!(
                pinned.as_deref().is_none_or(|p| p == host),
                "pinned to host {}, not {host}",
                pinned.unwrap_or_default()
            );
        }
        anyhow::Ok(())
    })();
    checked.with_context(|| {
        format!(
            "the marked agent store {} is not usable; agent writes stay fenced until it is recovered",
            store.display()
        )
    })
}

/// The host id in the daemon's database.
pub(crate) fn host_id(home: &Path) -> anyhow::Result<String> {
    let db = rusqlite::Connection::open_with_flags(
        home.join("paseo.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("open the host database")?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.query_row("SELECT v FROM meta WHERE k='host_id'", [], |r| r.get(0))
        .context("the host database has no host id")
}

/// Request a graceful stop on the marked home without a daemon connection.
pub async fn stop(home: &Path, wait_secs: u64) -> anyhow::Result<()> {
    let marker = home.join(crate::AGENT_STORE_OWNER_FILE);
    let (home, store) = crate::holder_fixture::marked_store(home, &marker)?;
    let recorded_pid = || {
        std::fs::read_to_string(home.join(OWNER_LOCK))
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
    };
    let before = recorded_pid();
    let pid = paseo_agents::holder::stop_store(&home, &store, wait_secs)
        .await?
        .or(before);
    tokio::time::timeout(Duration::from_secs(5), async {
        while claimed(&home)? && (pid.is_none() || recorded_pid() == pid) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the agent holder acknowledged its stop but still owns the store")?
}

/// The store keeps the host's id, so agent refs, lineage and sources agree
/// with the daemon. A store pinned to another host is refused.
pub(crate) fn pin_host_id(store: &Db, host: &str) -> anyhow::Result<()> {
    store.migrate(&[&paseo_core::ctx::MIGRATIONS])?;
    store.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO meta (k, v) VALUES ('host_id', ?1)",
            [host],
        )?;
        let pinned: String =
            c.query_row("SELECT v FROM meta WHERE k='host_id'", [], |r| r.get(0))?;
        ensure!(
            pinned == host,
            "the agent store belongs to host {pinned}, not {host}"
        );
        Ok(())
    })
}

pub async fn run(config: Config) -> anyhow::Result<()> {
    // stderr is `agent-runtime/holder.log` (the daemon opens it for us);
    // `daemon.log` belongs to the daemon.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
    // Leave the daemon's session: its signals and its exit do not reach us.
    if let Err(e) = rustix::process::setsid() {
        tracing::debug!("setsid: {e}");
    }
    let marker = config.home.join(crate::AGENT_STORE_OWNER_FILE);
    let (home, store) = crate::holder_fixture::marked_store(&config.home, &marker)?;
    let owner = claim(&home)?;
    let host = host_id(&home)?;
    check_store(&store, Some(&host))?;
    let db = Db::open(&store)?;
    pin_host_id(&db, &host)?;
    let ctx = Ctx::with_db(config, db)?;
    ensure!(
        ctx.host_id == host,
        "the agent store did not keep the host id"
    );
    let workspaces: Arc<dyn WorkspaceService> = Arc::new(HostWorkspaces(home.join("paseo.db")));
    ctx.services.put(workspaces);
    ctx.scopes
        .add(Arc::new(HostCreatedBy(home.join("paseo.db"))));
    let mut registry = ctx.new_registry();
    paseo_agents::init(&ctx, &mut registry).await?;
    ctx.install_registry(registry);
    let agents = ctx.services.get::<Agents>().context("agent runtime")?;
    let mut listener = Listener::bind_for_store(agents, &store)?;
    paseo_agents::start(&ctx).await?;
    tracing::info!(pid = std::process::id(), store = %store.display(), "agent holder serving");
    let served = tokio::select! {
        served = listener.serve_until_stop() => served.map(Some),
        () = stop_signal() => Ok(None),
    };
    let groups = if matches!(&served, Ok(Some(_))) {
        paseo_agents::live_adapter_groups(&store).context("read the holder's adapter groups")
    } else {
        Ok(Vec::new())
    };
    ctx.cancel.cancel();
    paseo_agents::shutdown(&ctx).await;
    if let Some(reply) = served? {
        let provider_exit =
            async { paseo_agents::holder::wait_for_provider_exit(&groups?).await }.await;
        if let Err(error) = provider_exit {
            listener.retain_endpoint();
            let _ = reply.finish(Err(format!("{error:#}"))).await;
            return Err(error);
        }
        drop(listener);
        ensure!(
            !home.join(paseo_agents::holder::DIRECTORY).try_exists()?,
            "the holder endpoint could not be removed"
        );
        ensure!(
            EXIT_OWNER.set(owner).is_ok(),
            "the holder already registered its exit lock"
        );
        let _ = reply.finish(Ok(())).await;
    }
    tracing::info!("agent holder stopped");
    Ok(())
}

async fn stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut term), Ok(mut int)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        _ => std::future::pending().await,
    }
}
