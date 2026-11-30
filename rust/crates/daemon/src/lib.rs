//! Wires every crate into one daemon.

use std::time::Duration;

use paseo_core::Ctx;
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::fsutil;
use serde_json::json;

pub mod attach;
pub mod dump;
pub mod logfile;
pub mod pair;
pub mod pidfile;
pub mod render;
pub mod service;
pub mod status;

/// How long shutdown waits for agents to stop after `serve` returns.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// File in the home dir that caches the CLI's client token.
pub const CLI_TOKEN_FILE: &str = "cli-token";

/// Lifetime of the CLI's bootstrap token: it is used once right away, and
/// lapses on its own if the CLI dies before revoking it.
pub const BOOTSTRAP_TTL: Duration = Duration::from_secs(600);

/// Open the context and initialize every feature crate. Does not serve.
pub async fn build(config: Config) -> anyhow::Result<Ctx> {
    let ctx = Ctx::open(config)?;
    let mut reg = ctx.new_registry();
    status::register(&mut reg);
    paseo_workspaces::init(&ctx, &mut reg).await?;
    paseo_terminals::init(&ctx, &mut reg).await?;
    paseo_agents::init(&ctx, &mut reg).await?;
    paseo_extras::init(&ctx, &mut reg).await?;
    paseo_skills::init(&ctx, &mut reg).await?;
    paseo_cluster::init(&ctx, &mut reg).await?;
    paseo_mcp::init(&ctx, &mut reg).await?;
    ctx.install_registry(reg);
    paseo_terminals::start(&ctx).await?;
    paseo_agents::start(&ctx).await?;
    paseo_extras::start(&ctx).await?;
    paseo_skills::start(&ctx).await?;
    paseo_cluster::start(&ctx).await?;
    ctx.changes.spawn_pruner(ctx.cancel.clone());
    Ok(ctx)
}

/// Build and serve until shutdown (Ctrl-C or SIGTERM), then stop terminals and
/// agents before returning so the process does not exit under them.
///
/// Does not take the single-instance lock: `paseo daemon run` holds a
/// [`pidfile::PidLock`] around this.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let ctx = build(config).await?;
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        cancel.cancel();
    });
    let res = paseo_core::server::serve(ctx.clone()).await;
    shutdown(&ctx).await;
    res
}

/// Cancel background work, hang up every terminal and stop every agent adapter,
/// waiting at most [`SHUTDOWN_TIMEOUT`] for the agents.
pub async fn shutdown(ctx: &Ctx) {
    ctx.cancel.cancel();
    if let Some(m) = ctx.services.get::<paseo_terminals::Manager>() {
        m.hangup_all();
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
        Err(e) if is_unauthorized(&e) => {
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

/// A WebSocket handshake the server refused with 401 (bad or revoked token).
fn is_unauthorized(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
        Some(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
