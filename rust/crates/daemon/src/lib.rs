//! Wires every crate into one daemon.

use std::time::Duration;

use anyhow::Context as _;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::fsutil;
use paseo_core::{Ctx, Registry};
use serde_json::json;

pub mod attach;
pub mod diagnostics;
pub mod dump;
#[cfg(feature = "cluster")]
pub mod et;
/// Computed by build.rs; compiled here for its tests.
#[cfg(test)]
mod holder_code;
#[cfg(unix)]
mod holder_fixture;
/// The agent session holder's code id (`holder-<hex>`, from build.rs and
/// `src/holder_code.rs`): what the holder reports as its build, so an
/// upgrade refreshes the holder only when its code changed.
pub const HOLDER_CODE: &str = env!("PASEO_HOLDER_CODE");
/// `paseo daemon holder-probe`: the passive check an upgrade runs against
/// the candidate and the standby before the drain.
#[cfg(unix)]
pub use holder_fixture::probe as holder_probe;
#[cfg(unix)]
pub mod holder_cutover;
#[cfg(unix)]
mod holder_owner;
/// `paseo daemon holder-run`: the agent session holder of a marked home.
#[cfg(unix)]
pub use holder_owner::run as holder_run;
/// `paseo daemon holder-stop`: stop the marked home's holder over its own socket.
#[cfg(unix)]
pub use holder_owner::stop as holder_stop;
/// The holder's grant checks read the daemon's accounts.
#[cfg(unix)]
pub use holder_owner::use_host_accounts as holder_use_host_accounts;
/// `paseo daemon holder-status`: the read-only diagnosis of a marked home's holder.
#[cfg(unix)]
pub mod holder_status;
pub mod listeners;
pub mod logfile;
#[cfg(unix)]
pub mod open_files;
pub mod pair;
pub mod pidfile;
pub mod relay;
pub mod remotes;
pub mod render;
pub mod service;
pub mod shim;
pub mod status;
pub mod update;
pub mod upgrade;

/// Built without the `cluster` feature there is no ET transport: an `et://`
/// `--url` fails with a clear error instead.
#[cfg(not(feature = "cluster"))]
pub mod et {
    use paseo_core::client::Client;
    use paseo_core::config::Config;

    const NO_ET: &str = "et:// addresses need a daemon built with the `cluster` feature";

    pub fn is_et(url: &str) -> bool {
        url.starts_with("et://")
    }

    pub async fn connect(_: &Config, _: &str, _: Option<&str>) -> anyhow::Result<Client> {
        anyhow::bail!(NO_ET)
    }

    pub async fn issue_token(_: &Config, _: &str, _: &str) -> anyhow::Result<String> {
        anyhow::bail!(NO_ET)
    }
}

/// How long shutdown waits for agents to stop after `serve` returns.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Published by the storage cutover outside the host database snapshot.
const AGENT_STORE_OWNER_FILE: &str = "agent-store.owner";

/// File in the home dir that caches the CLI's client token.
pub const CLI_TOKEN_FILE: &str = "cli-token";

/// Lifetime of the CLI's bootstrap token: it is used once right away, and
/// lapses on its own if the CLI dies before revoking it.
pub const BOOTSTRAP_TTL: Duration = Duration::from_secs(600);

/// Open the context and initialize every feature crate. Does not serve.
///
/// Optional crates sit behind Cargo features of the same name (README
/// "Smaller builds"); a compiled-out crate is neither registered nor started.
pub async fn build(config: Config) -> anyhow::Result<Ctx> {
    build_with(config, upgrade::Process::default()).await
}

/// [`build`] for one kind of process. A `sandbox` daemon (the upgrade
/// preflight, `daemon run --sandbox`) reaches nothing outside its home: no
/// agent resume or adapter reaping (the rows may be a copy of a live
/// database whose pids are running), no catalog probes, schedules,
/// heartbeats or notifications, no cluster dialing or ET, no forge polling,
/// and nothing written outside it (agent hooks, skills).
pub async fn build_with(mut config: Config, process: upgrade::Process) -> anyhow::Result<Ctx> {
    if process.sandbox {
        sandbox_config(&mut config);
    }
    let sandbox = process.sandbox;
    let marker = config.home.join(AGENT_STORE_OWNER_FILE);
    let marked = agent_store_marked(&config.home)?;
    #[cfg(unix)]
    let holder_mode = {
        anyhow::ensure!(
            !process.holder_fixture || marked,
            "the agent holder fixture requires a marked home"
        );
        // An unmarked home runs its agents in process whatever `[holder]`
        // says: only an upgrade's cutover marks a home.
        marked && (process.holder_fixture || HolderConfig::load(&config.home)?.enabled)
    };
    #[cfg(not(unix))]
    let holder_mode = false;
    if marked && !holder_mode {
        anyhow::bail!(
            "agent store ownership marker {} requires a daemon that supports the agent session holder{}",
            marker.display(),
            if cfg!(unix) {
                ", with `[holder] enabled = true` in config.toml"
            } else {
                ""
            }
        );
    }
    #[cfg(unix)]
    let holder = if holder_mode {
        anyhow::ensure!(
            !sandbox,
            "a sandboxed daemon does not attach to an agent holder"
        );
        // Fail closed with the diagnosis: a holder that may still run
        // providers is never replaced from here.
        if process.holder_start
            && let Err(e) =
                holder_fixture::ensure_started(&config.home, &marker, &process.exe()).await
        {
            return Err(holder_status::unavailable(&config.home, e).await);
        }
        match holder_fixture::Front::connect(&config.home, &marker).await {
            Ok(front) => Some(front),
            Err(e) => return Err(holder_status::unavailable(&config.home, e).await),
        }
    } else {
        None
    };
    let db = paseo_core::db::Db::open(&config.home.join("paseo.db"))?;
    // Every crate's missing steps in one transaction, before any crate
    // touches its tables; a database from a newer build fails here.
    let mut schemas = migrations();
    if marked {
        schemas.retain(|schema| schema.owner != paseo_agents::MIGRATIONS.owner);
    }
    db.migrate(&schemas)?;
    let ctx = Ctx::with_db(config, db)?;
    #[cfg(unix)]
    if let Some(holder) = holder {
        let holder = std::sync::Arc::new(holder);
        // The holder issues and revokes the agents' tokens; it answers for
        // them when an agent calls this daemon.
        ctx.auth
            .delegate_agent_tokens(std::sync::Arc::new(holder_fixture::HolderTokens(
                holder.clone(),
            )));
        // The agents half of the scope rule lives with the agents.
        ctx.scopes
            .add(std::sync::Arc::new(holder_fixture::HolderScope(
                holder.clone(),
            )));
        ctx.services.put(holder);
    }
    let reg = registry_with(&ctx, process).await?;
    ctx.install_registry(reg);
    #[cfg(unix)]
    if let Some(holder) = ctx.services.get::<holder_fixture::Front>() {
        holder.serve_host(&ctx).await?;
    }
    // Agent events and attention through the agent interface, in-process or
    // from the agent session holder.
    paseo_core::attention::start_projection(&ctx);
    paseo_core::hooks::start(&ctx);
    paseo_terminals::start(&ctx).await?;
    paseo_plugins::start(&ctx).await?;
    if !sandbox {
        // The holder starts its own runtime; the host services start the same
        // way on either.
        if !marked {
            paseo_agents::start(&ctx).await?;
        }
        // After the agents: archiving a vanished workspace archives its agents.
        paseo_workspaces::start(&ctx);
        paseo_workspaces::start_auto_archive(&ctx);
        #[cfg(feature = "extras")]
        paseo_extras::start(&ctx).await?;
        // Writes the selected skills into the agents' real skill dirs.
        #[cfg(feature = "skills")]
        paseo_skills::start(&ctx).await?;
        #[cfg(feature = "forge")]
        paseo_forge::start(&ctx).await?;
        #[cfg(feature = "cluster")]
        paseo_cluster::start(&ctx).await?;
    }
    ctx.changes.spawn_pruner(ctx.cancel.clone());
    paseo_core::usage::start(&ctx);
    Ok(ctx)
}

/// `[holder]` in config.toml: run this home's agents in the agent session
/// holder (`docs/agent-session-holder.md`). Off by default. With it on, the
/// next `paseo daemon upgrade` cuts an unmarked home over, and a marked home
/// attaches to its holder; a marked home refuses to start with it off.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HolderConfig {
    pub enabled: bool,
}

impl HolderConfig {
    /// Read from `config.toml` on disk, not a running daemon's copy: setting
    /// it takes effect at the next upgrade or start without a restart.
    pub fn load(home: &std::path::Path) -> anyhow::Result<Self> {
        Config::load(home)?.section("holder")
    }
}

/// Whether the storage cutover marked `home`'s agent store as owned by the
/// agent session holder. Any marker entry counts, even if its contents or
/// target are unavailable.
pub(crate) fn agent_store_marked(home: &std::path::Path) -> anyhow::Result<bool> {
    let marker = home.join(AGENT_STORE_OWNER_FILE);
    match std::fs::symlink_metadata(&marker) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error)
            .with_context(|| format!("checking agent store ownership marker {}", marker.display())),
    }
}

/// Whether this daemon serves agents from an attached agent session holder
/// instead of running them itself.
#[cfg(unix)]
pub(crate) fn holder_attached(ctx: &Ctx) -> bool {
    ctx.services.get::<holder_fixture::Front>().is_some()
}

#[cfg(not(unix))]
pub(crate) fn holder_attached(_: &Ctx) -> bool {
    false
}

/// The config settings a sandbox overrides (see [`build_with`]).
fn sandbox_config(config: &mut Config) {
    config.server.et_listen = Some("off".into());
    let mut set = |section: &str, key: &str, v: toml::Value| {
        let entry = config
            .sections
            .entry(section.into())
            .or_insert_with(|| toml::Value::Table(Default::default()));
        if let toml::Value::Table(t) = entry {
            t.insert(key.into(), v);
        }
    };
    set("agents", "resume_on_startup", toml::Value::Boolean(false));
    set("agents", "probe", toml::Value::Boolean(false));
    set("terminals", "agent_hooks", toml::Value::Boolean(false));
}

/// The migration lists of every crate in this build that owns tables (W2).
/// A crate that adds tables adds its list here.
pub fn migrations() -> Vec<&'static paseo_core::db::Migrations> {
    #[allow(unused_mut)]
    let mut all = vec![
        &paseo_core::db::MIGRATIONS,
        &paseo_core::ctx::MIGRATIONS,
        &paseo_workspaces::MIGRATIONS,
        &paseo_terminals::MIGRATIONS,
        &paseo_agents::MIGRATIONS,
    ];
    #[cfg(feature = "extras")]
    all.push(&paseo_extras::MIGRATIONS);
    #[cfg(feature = "threads")]
    all.push(&paseo_threads::MIGRATIONS);
    #[cfg(feature = "forge")]
    all.push(&paseo_forge::MIGRATIONS);
    #[cfg(feature = "cluster")]
    all.push(&paseo_cluster::MIGRATIONS);
    #[cfg(feature = "mcp")]
    all.push(&paseo_mcp::MIGRATIONS);
    all
}

/// Initialize every feature crate into a fresh registry, without starting
/// any of them. `build` uses it; so does `paseo-codegen`, which reads the
/// methods and topics to write the TypeScript client.
pub async fn registry(ctx: &Ctx) -> anyhow::Result<Registry> {
    registry_with(ctx, upgrade::Process::default()).await
}

async fn registry_with(ctx: &Ctx, process: upgrade::Process) -> anyhow::Result<Registry> {
    let mut reg = ctx.new_registry();
    status::register(&mut reg);
    paseo_core::clients::register_list(&mut reg);
    paseo_core::access::register(&mut reg);
    ctx.services.put(std::sync::Arc::new(
        paseo_core::clients::ClientRegistry::default(),
    ));
    #[cfg(unix)]
    let holder = ctx.services.get::<holder_fixture::Front>();
    #[cfg(not(unix))]
    let holder: Option<()> = None;
    // `daemon.update.apply` refuses a marked home; `daemon.upgrade.start`
    // probes its holder before it drains.
    update::init(ctx, &mut reg);
    relay::init(ctx, &mut reg);
    if let Some(installed) = &process.exe {
        if let Some(worker) = paseo_speech_local::WorkerCommand::for_daemon(Some(installed.clone()))
        {
            ctx.services.put(std::sync::Arc::new(worker));
        }
        let mut settings = paseo_terminals::HolderSettings::default();
        if let paseo_terminals::Launch::Exe {
            installed: path, ..
        } = &mut settings.launch
        {
            *path = Some(installed.clone());
        }
        ctx.services.put(std::sync::Arc::new(settings));
    }
    upgrade::init(ctx, &mut reg, process);
    paseo_workspaces::init(ctx, &mut reg).await?;
    paseo_terminals::init(ctx, &mut reg).await?;
    // The plugin host is the daemon's whichever runtime runs the agents:
    // plugin management and usage sources here; the runtime loads the
    // provider plugins it runs.
    paseo_plugins::init(ctx, &mut reg).await?;
    // Provider profiles are the daemon's too, kept in its database; their
    // listings read the usage engine the plugins crate built. The runtime
    // reads a profile when it creates an agent.
    if let Some(engine) = ctx.services.get::<paseo_plugins::usage::UsageEngine>() {
        let usage: std::sync::Arc<dyn paseo_plugin::usage::ProfileUsage> = std::sync::Arc::new(
            paseo_plugins::usage::EngineProfileUsage(engine, ctx.clone()),
        );
        ctx.services.put(usage);
    }
    paseo_agents::register_profiles(ctx, &mut reg)?;
    // The agent interface (`paseo_core::agent_api`): the in-process runtime
    // here, or the holder front below, which forwards every runtime name
    // nothing else registered.
    if holder.is_none() {
        paseo_agents::init(ctx, &mut reg).await?;
    }
    // Host services: they reach agents only through the agent interface.
    #[cfg(feature = "extras")]
    paseo_extras::init(ctx, &mut reg).await?;
    #[cfg(feature = "threads")]
    paseo_threads::init(ctx, &mut reg).await?;
    // Skills write into the providers' skill dirs on this host's disk.
    #[cfg(feature = "skills")]
    paseo_skills::init(ctx, &mut reg).await?;
    #[cfg(feature = "forge")]
    paseo_forge::init(ctx, &mut reg).await?;
    #[cfg(feature = "cluster")]
    paseo_cluster::init(ctx, &mut reg).await?;
    #[cfg(unix)]
    if let Some(holder) = &holder {
        holder.register(&mut reg);
    }
    // Agents reach this daemon's tools here, with the tokens their runtime issued.
    #[cfg(feature = "mcp")]
    paseo_mcp::init(ctx, &mut reg).await?;
    let missing = paseo_core::agent_api::missing(&reg);
    anyhow::ensure!(
        missing.is_empty(),
        "this daemon does not serve the agent interface: {missing:?} missing"
    );
    cancel_turns_on_account_change(ctx);
    Ok(reg)
}

/// An account revoked or narrowed below `workspace.write` stops running
/// agent turns, wherever the runtime runs (`agent.account.changed`).
fn cancel_turns_on_account_change(ctx: &Ctx) {
    let weak = ctx.downgrade();
    ctx.auth
        .on_account_changed(std::sync::Arc::new(move |change| {
            let weak = weak.clone();
            Box::pin(async move {
                let Some(ctx) = weak.upgrade() else { return };
                if change.holds(paseo_core::Permission::WorkspaceWrite) {
                    return;
                }
                use paseo_core::agent_api::AgentApi;
                let caller = paseo_core::Caller::Internal;
                match ctx.agent_account_changed(&caller, &change.account_id).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(account = %change.account_id, "cancelled {n} agent turns"),
                    Err(e) => tracing::warn!(account = %change.account_id, "cancel agent turns: {}", e.message),
                }
            })
        }));
}

/// How a run of the daemon ended.
pub enum RunEnd {
    /// Ctrl-C or SIGTERM.
    Stopped,
    /// `daemon.update.apply`: re-exec this binary ([`update::restart_into`]).
    Restart(std::path::PathBuf),
    /// Rebuild the front on the same listeners, starting a fresh agent holder.
    #[cfg(unix)]
    RestartHolder,
    /// `daemon.upgrade.start` drained this daemon: stand by for the
    /// candidate ([`upgrade::handover::standby`]).
    Handover(Box<upgrade::Plan>),
    /// This candidate failed its trial and drained; the standby serves again.
    HandedBack,
}

/// What `daemon run` gives one run of the daemon.
#[derive(Default)]
pub struct RunOpts {
    pub process: upgrade::Process,
    /// Set only on the first run after a failed handover.
    #[cfg(unix)]
    pub handed_back: Option<String>,
    /// Serve on these; `None` binds `[server] listen` and the local socket.
    pub listeners: Option<listeners::RunListeners>,
    /// Set when this daemon is an upgrade candidate: its trial runs.
    #[cfg(unix)]
    pub link: Option<std::sync::Arc<upgrade::handover::Link>>,
}

/// Build and serve until shutdown (Ctrl-C or SIGTERM), then stop terminals and
/// agents before returning so the process does not exit under them.
///
/// Does not take the single-instance lock: `paseo daemon run` holds a
/// [`pidfile::PidLock`] around this. Returns the binary to restart into when
/// `daemon.update.apply` ended the run ([`update::restart_into`]).
pub async fn run(config: Config) -> anyhow::Result<Option<std::path::PathBuf>> {
    Ok(match run_with(config, RunOpts::default()).await? {
        RunEnd::Restart(b) => Some(b),
        _ => None,
    })
}

/// [`run`] with the process's sockets and upgrade role; see [`RunEnd`].
pub async fn run_with(config: Config, opts: RunOpts) -> anyhow::Result<RunEnd> {
    // Agents in jj workspaces get these first on PATH (paseo-agents adds them).
    // Linked to the installed binary: an upgrade candidate runs from
    // `<install>.candidate`, which is gone once the upgrade ends either way.
    let exe = opts.process.exe();
    #[cfg(unix)]
    if let Err(e) = paseo_build::shims::install(&config.home, &exe) {
        tracing::warn!("Could not install build tools: {e:#}");
    }
    if let Err(e) = shim::install(&config.home, &exe) {
        tracing::warn!("installing the jj/git shims at {}: {e}", exe.display());
    }
    let serves_relay = !opts.process.sandbox;
    let ctx = build_with(config, opts.process).await?;
    #[cfg(unix)]
    if let Some(attempt) = opts.handed_back {
        upgrade::notify_verdict(&ctx, &attempt);
    }
    let cancel = ctx.cancel.clone();
    #[cfg(unix)]
    let link = opts.link.clone();
    let upgrader = ctx.services.get::<upgrade::Upgrader>();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = shutdown_signal() => {},
            () = cancel.cancelled() => return,
        }
        if let Some(u) = &upgrader {
            u.stop_requested();
        }
        // A candidate stopped mid-trial tells the standby to stop too.
        #[cfg(unix)]
        if let Some(l) = &link
            && !l.decided()
        {
            let _ = l.send(&upgrade::handover::Msg::Stop).await;
        }
        cancel.cancel();
    });
    #[cfg(unix)]
    if let Some(l) = &opts.link {
        let _ = l.send(&upgrade::handover::Msg::Ready).await;
        tokio::spawn(upgrade::trial::run(ctx.clone(), l.clone()));
    }
    if serves_relay {
        relay::start_run(&ctx);
    }
    let res = match opts.listeners {
        Some(l) => serve_listeners(&ctx, l).await,
        None => tokio::try_join!(
            paseo_core::server::serve(ctx.clone()),
            serve_local(ctx.clone()),
        )
        .map(|_| ()),
    };
    shutdown(&ctx).await;
    // The relay slot is free once its sockets closed; the next run's relay
    // starts only after this returns (main.rs serves runs one at a time).
    relay::finish_run(&ctx).await;
    res?;
    #[cfg(unix)]
    if opts.link.as_ref().is_some_and(|l| l.handed_back()) {
        return Ok(RunEnd::HandedBack);
    }
    if let Some(plan) = ctx
        .services
        .get::<upgrade::Upgrader>()
        .and_then(|u| u.take_plan(&ctx.config.home))
    {
        return Ok(RunEnd::Handover(Box::new(plan)));
    }
    #[cfg(unix)]
    if ctx
        .services
        .get::<upgrade::Upgrader>()
        .is_some_and(|u| u.take_holder_restart())
    {
        return Ok(RunEnd::RestartHolder);
    }
    Ok(
        match ctx
            .services
            .get::<update::Updater>()
            .and_then(|u| u.take_restart())
        {
            Some(b) => RunEnd::Restart(b),
            None => RunEnd::Stopped,
        },
    )
}

async fn serve_listeners(ctx: &Ctx, l: listeners::RunListeners) -> anyhow::Result<()> {
    for t in &l.tcp {
        if let Ok(a) = t.local_addr() {
            tracing::info!("listening on {a}");
        }
    }
    let tcp = futures_join(
        l.tcp
            .into_iter()
            .map(|t| paseo_core::server::serve_on(ctx.clone(), t)),
    );
    #[cfg(unix)]
    let local = async {
        match l.unix {
            Some(u) => {
                // Without it the CLI falls back to TCP and a token; not fatal.
                if let Err(e) = paseo_core::server::serve_unix_on(ctx.clone(), u).await {
                    tracing::warn!("local socket: {e:#}");
                }
                Ok(())
            }
            None => Ok(()),
        }
    };
    #[cfg(not(unix))]
    let local = async { anyhow::Ok(()) };
    tokio::try_join!(tcp, local).map(|_| ())
}

/// Run every future; the first error wins.
async fn futures_join<F>(futs: impl Iterator<Item = F>) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    for h in handles {
        h.await??;
    }
    Ok(())
}

/// The local socket (`$PASEO_RS_HOME/paseo.sock`): local CLI calls without a
/// token. TCP stays the way remote clients and the desktop app connect.
async fn serve_local(ctx: Ctx) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        // Without it the CLI falls back to TCP and a token; not fatal.
        let path = ctx.config.home.join(paseo_core::server::SOCKET_FILE);
        if let Err(e) = paseo_core::server::serve_unix(ctx, &path).await {
            tracing::warn!("local socket {}: {e:#}", path.display());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = ctx;
        Ok(())
    }
}

/// Connect the CLI over this home's local socket, when there is one and a
/// daemon answers on it.
pub async fn local_connect(config: &Config) -> Option<Client> {
    #[cfg(unix)]
    {
        let path = config.home.join(paseo_core::server::SOCKET_FILE);
        if !path.exists() {
            return None;
        }
        match Client::connect_unix(&path).await {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::debug!("local socket {}: {e}", path.display());
                None
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        None
    }
}

/// Cancel background work, let go of the pty-holders (terminals keep
/// running for the next daemon) and stop every agent adapter, waiting at
/// most [`SHUTDOWN_TIMEOUT`] for the agents. An attached agent session
/// holder is only released: its agents and providers keep running.
pub async fn shutdown(ctx: &Ctx) {
    // Before the agents go: buffered change-request updates are queued to them.
    #[cfg(feature = "forge")]
    paseo_forge::shutdown(ctx).await;
    ctx.cancel.cancel();
    #[cfg(unix)]
    if let Some(holder) = ctx.services.get::<holder_fixture::Front>() {
        holder.disconnect().await;
        tracing::info!("released the agent holder controller lease");
    }
    #[cfg(feature = "cluster")]
    paseo_cluster::shutdown(ctx).await;
    if let Some(m) = ctx.services.get::<paseo_terminals::Manager>() {
        m.detach();
    }
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, paseo_agents::shutdown(ctx))
        .await
        .is_err()
    {
        tracing::warn!(
            "agents did not stop within {}s; exiting anyway",
            SHUTDOWN_TIMEOUT.as_secs()
        );
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn local_auth(config: &Config) -> anyhow::Result<paseo_core::auth::Auth> {
    fsutil::private_dir(&config.home)?;
    let db = paseo_core::db::Db::open(&config.home.join("paseo.db"))?;
    // The real host id, so tokens issued here record this host as issuer.
    let host = paseo_core::ctx::host_id(&db)?;
    paseo_core::auth::Auth::open(&db, &host, paseo_core::events::Events::default())
}

/// Issue a client token by writing the local database directly. Owning the
/// machine is the authority: this is how a phone gets a token over SSH.
///
/// No daemon hears about it, so cluster replication waits until the daemon
/// next starts (it syncs tokens on start). Prefer `token.issue` through a
/// running daemon; the CLI only falls back to this when none answers.
/// `link:` names are refused, as through the daemon.
pub async fn issue_local_token(config: &Config, name: &str) -> anyhow::Result<String> {
    Ok(local_auth(config)?.issue_client(name).await?.1)
}

async fn bootstrap_token(
    auth: &paseo_core::auth::Auth,
) -> anyhow::Result<(paseo_core::auth::TokenInfo, String)> {
    auth.issue_client_expiring("cli-bootstrap", BOOTSTRAP_TTL)
        .await
}

/// How long the CLI waits for the daemon while bootstrapping its token.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `url` reaches this home's daemon: a configured listen address, or
/// a loopback address on its port. Only then may the CLI mint a token in the
/// local database for it; a token sent elsewhere could never work and leaks.
pub fn is_local_daemon_url(config: &Config, url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Ok((host, port)) = pair::split_address(authority) else {
        return false;
    };
    let loopback = host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    config.server.listen.addrs().iter().any(|a| {
        pair::split_address(a).is_ok_and(|(listen_host, listen_port)| {
            port == listen_port && (loopback || host == listen_host)
        })
    })
}

/// The CLI's client token, from `$home/cli-token` or freshly issued.
///
/// A fresh one is issued by the running daemon at `url` (so its `Auth` emits
/// `token.changed` and the cluster replicates it): the CLI writes a bootstrap
/// token that expires after [`BOOTSTRAP_TTL`] and never replicates, uses it
/// once to call `token.issue`, then revokes and deletes it. Fails when no daemon answers,
/// leaving nothing live behind for long. Refuses a `url` that is not this
/// home's daemon (see [`is_local_daemon_url`]).
pub async fn cli_token(config: &Config, url: &str) -> anyhow::Result<String> {
    ensure_local(config, url)?;
    let path = config.home.join(CLI_TOKEN_FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) => {
            fsutil::restrict(&path, 0o600)?;
            return Ok(t.trim().to_string());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let auth = local_auth(config)?;
    let (boot, secret) = bootstrap_token(&auth).await?;
    let issued = tokio::time::timeout(BOOTSTRAP_TIMEOUT, async {
        let client = Client::connect(url, &secret).await?;
        let r = client
            .call("token.issue", json!({ "name": "cli" }), None)
            .await;
        if r.is_ok() {
            // Through the daemon, which cuts this connection's watch.
            let _ = client
                .call("token.revoke", json!({ "token": boot.id }), None)
                .await;
        }
        client.shutdown().await;
        r?["token"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("token.issue returned no token"))
    })
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("no daemon answered at {url}")));
    // Covers every failure path. Deleted rather than left revoked, so
    // `token ls` does not pile up bootstrap rows; it never replicated.
    auth.delete_expiring(&boot.id).await?;
    let token = issued?;
    fsutil::write_private(&path, token.as_bytes())?;
    Ok(token)
}

/// Connect the CLI to this home's daemon with [`cli_token`]. A cached token
/// the daemon rejects (revoked, or from a wiped database) is dropped and a
/// fresh one bootstrapped, once.
pub async fn cli_connect(config: &Config, url: &str) -> anyhow::Result<Client> {
    let token = cli_token(config, url).await?;
    match Client::connect(url, &token).await {
        Err(e) if paseo_core::client::is_unauthorized(&e) => {
            std::fs::remove_file(config.home.join(CLI_TOKEN_FILE))?;
            Client::connect(url, &cli_token(config, url).await?).await
        }
        r => r,
    }
}

fn ensure_local(config: &Config, url: &str) -> anyhow::Result<()> {
    if !is_local_daemon_url(config, url) {
        anyhow::bail!(
            "{url} is not this home's daemon (listening on {}); pass --token (or PASEO_TOKEN) for it",
            config.server.listen
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon's full registry, built as `paseo-codegen` builds it.
    async fn full_registry() -> anyhow::Result<(tempfile::TempDir, Ctx, Registry)> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx::open(Config::load(dir.path())?)?;
        let reg = registry(&ctx).await?;
        Ok((dir, ctx, reg))
    }

    /// docs/rs-accounts.md Phase 2: every method and topic a client or agent can
    /// reach is classified, so none falls back to "every permission".
    #[tokio::test]
    async fn every_reachable_method_declares_a_permission() -> anyhow::Result<()> {
        let (_dir, ctx, reg) = full_registry().await?;
        ctx.cancel.cancel();
        let methods = reg.methods.values().map(|m| ("method", &m.name, &m.opts));
        let topics = reg.topics.values().map(|t| ("topic", &t.name, &t.opts));
        let unclassified: Vec<String> = methods
            .chain(topics)
            .filter(|(_, _, o)| o.perm != paseo_core::Perm::Internal && o.permission.is_none())
            .map(|(kind, name, _)| format!("{kind} {name}"))
            .collect();
        assert!(
            unclassified.is_empty(),
            "declare MethodOpts::permission (docs/permissions.md) on: {unclassified:?}"
        );
        Ok(())
    }

    /// Agent tokens keep every method they could call before permissions: each
    /// agent-callable method needs a permission agents hold.
    #[tokio::test]
    async fn agents_hold_every_permission_their_methods_need() -> anyhow::Result<()> {
        let (_dir, ctx, reg) = full_registry().await?;
        ctx.cancel.cancel();
        let held = paseo_core::permissions::AGENT_PERMISSIONS;
        let methods = reg.methods.values().map(|m| (&m.name, &m.opts));
        let outside: Vec<String> = methods
            .chain(reg.topics.values().map(|t| (&t.name, &t.opts)))
            .filter(|(_, o)| o.perm == paseo_core::Perm::Agent)
            .filter(|(_, o)| !o.permission.is_some_and(|p| held.contains(p)))
            .map(|(name, o)| format!("{name}: {:?}", o.permission))
            .collect();
        assert!(outside.is_empty(), "agents would lose: {outside:?}");
        Ok(())
    }

    #[tokio::test]
    async fn accounts_are_refused_what_they_were_not_granted() -> anyhow::Result<()> {
        use paseo_core::{Caller, Permission, PermissionSet};
        let (_dir, ctx, reg) = full_registry().await?;
        ctx.install_registry(reg);
        let read = PermissionSet::of(&[Permission::WorkspaceRead]);
        let viewer = ctx.auth.create_account("Viewer", read).await?;
        let as_account = |account_id: &str| Caller::Client {
            name: "phone".into(),
            account_id: account_id.into(),
            grants: None,
        };
        let call = |caller: Caller, method: &'static str| {
            let ctx = ctx.clone();
            async move {
                ctx.call_local(caller, method, serde_json::json!({}), None, None)
                    .await
            }
        };
        let forbidden = |r: paseo_core::ApiResult<serde_json::Value>| {
            r.err()
                .filter(|e| e.code == paseo_protocol::code::FORBIDDEN)
        };

        // A viewer reads, and is refused a write with the permission named.
        call(as_account(&viewer), "workspace.list").await?;
        let err = forbidden(call(as_account(&viewer), "workspace.create").await)
            .ok_or_else(|| anyhow::anyhow!("a viewer created a workspace"))?;
        assert_eq!(
            err.data,
            Some(serde_json::json!({"permission": "workspace.manage"}))
        );
        assert!(forbidden(call(as_account(&viewer), "terminal.input").await).is_some());

        // The owner is refused nothing: its write gets past the check to the
        // handler, which rejects the empty params instead.
        let owner = Caller::client("phone");
        call(owner.clone(), "workspace.list").await?;
        assert!(forbidden(call(owner, "terminal.input").await).is_none());

        // Topics need their read method's permission.
        let clients = ctx
            .subscribe_local(
                as_account(&viewer),
                "daemon.clients",
                serde_json::json!({}),
                None,
            )
            .await;
        assert!(matches!(clients, Err(e) if e.code == paseo_protocol::code::FORBIDDEN));

        // A revoked account is refused even what it was granted.
        assert!(ctx.auth.revoke_account(&viewer).await?);
        assert!(forbidden(call(as_account(&viewer), "workspace.list").await).is_some());
        // So is an account this host does not know.
        assert!(forbidden(call(as_account("acc_elsewhere"), "workspace.list").await).is_some());
        ctx.cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn local_issue_refuses_link_names() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config::load(dir.path())?;
        assert!(
            issue_local_token(&config, "link:hst_0000000000000001")
                .await
                .is_err()
        );
        assert!(issue_local_token(&config, "phone").await.is_ok());
        Ok(())
    }

    #[test]
    fn local_daemon_url_is_the_listen_port_on_loopback() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = Config::load(dir.path())?;
        config.server.listen = "0.0.0.0:7767".into();
        for url in [
            "ws://127.0.0.1:7767/ws",
            "ws://localhost:7767/ws",
            "ws://[::1]:7767/ws",
            "ws://0.0.0.0:7767/ws",
        ] {
            assert!(is_local_daemon_url(&config, url), "{url}");
        }
        for url in [
            "ws://127.0.0.1:7768/ws",
            "ws://10.0.0.2:7767/ws",
            "wss://example.com/ws",
            "ws://user@127.0.0.1:7767/ws",
        ] {
            assert!(!is_local_daemon_url(&config, url), "{url}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn bootstrap_token_is_local_and_expiring() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config::load(dir.path())?;
        let auth = local_auth(&config)?;
        let (info, secret) = bootstrap_token(&auth).await?;
        assert!(auth.verify(&secret).await?.is_some());
        // Not replicated: a CLI killed before revoking leaves nothing cluster-wide,
        // and the token lapses after BOOTSTRAP_TTL.
        assert!(
            auth.export_clients().await?.iter().all(|r| r.id != info.id),
            "bootstrap token must not replicate"
        );
        // Issued under this host's real id.
        let (_, _) = auth.issue_client("phone").await?;
        let host =
            paseo_core::ctx::host_id(&paseo_core::db::Db::open(&config.home.join("paseo.db"))?)?;
        assert!(host.starts_with("hst_"));
        assert!(
            auth.export_clients()
                .await?
                .iter()
                .all(|r| r.issuer.as_deref() == Some(host.as_str()))
        );
        Ok(())
    }
}
