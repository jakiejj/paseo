//! `paseo daemon upgrade` across real processes: the built `paseo` binary
//! runs as the daemon on a temp home, upgrades to a copy of itself, and the
//! canary is the scripted ACP agent (this test binary, launched with
//! `PASEO_E2E_FAKE_ACP=1`; `$FAKE_ACP_LIE` makes it answer wrong).
//!
//! - pass: a turn running when the upgrade starts finishes on the old
//!   daemon, a prompt sent while it drains queues and runs on the new one,
//!   the binary is installed with `.previous` kept, the old process becomes
//!   the anchor, and a stop ends both with status 0.
//! - fail: preflight passes, the canary answers wrong, the standby serves
//!   again under its own pid with the binary untouched and a terminal still
//!   alive, and the same candidate is refused without `force`.

#[path = "../../agents/tests/fixtures/fake_acp.rs"]
mod fake_acp;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_agent_routes.rs"]
mod holder_agent_routes;
#[cfg(unix)]
#[cfg_attr(not(feature = "holder-fixture"), allow(dead_code))]
#[path = "upgrade/holder_boot.rs"]
mod holder_boot;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_bump.rs"]
mod holder_bump;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_cutover.rs"]
mod holder_cutover;
#[cfg(unix)]
#[path = "upgrade/holder_enable.rs"]
mod holder_enable;
#[cfg(all(unix, feature = "holder-fixture", feature = "extras"))]
#[path = "upgrade/holder_events.rs"]
mod holder_events;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_methods.rs"]
mod holder_methods;
#[cfg(all(
    unix,
    feature = "holder-fixture",
    feature = "cluster",
    feature = "extras"
))]
#[path = "upgrade/holder_mixed.rs"]
mod holder_mixed;
#[cfg(unix)]
#[path = "upgrade/holder_moved.rs"]
mod holder_moved;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_plugins.rs"]
mod holder_plugins;
#[cfg(unix)]
#[path = "upgrade/holder_previous.rs"]
mod holder_previous;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_profiles.rs"]
mod holder_profiles;
#[cfg(unix)]
#[cfg_attr(not(feature = "holder-fixture"), allow(dead_code))]
#[path = "upgrade/holder_prompt.rs"]
mod holder_prompt;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_providers.rs"]
mod holder_providers;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_reconnect.rs"]
mod holder_reconnect;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_recovery.rs"]
mod holder_recovery;
#[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
#[path = "upgrade/holder_routed.rs"]
mod holder_routed;
#[cfg(unix)]
#[cfg_attr(not(feature = "holder-fixture"), allow(dead_code))]
#[path = "upgrade/holder_start.rs"]
mod holder_start;
#[cfg(all(unix, feature = "holder-fixture"))]
#[path = "upgrade/holder_stop.rs"]
mod holder_stop;
#[cfg(unix)]
#[cfg_attr(not(feature = "holder-fixture"), allow(dead_code))]
#[path = "upgrade/holder_upgrade.rs"]
mod holder_upgrade;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use paseo_core::client::Client;
use serde_json::json;

const FAKE_ENV: &str = "PASEO_E2E_FAKE_ACP";

fn main() -> ExitCode {
    #[cfg(unix)]
    if std::env::var_os(holder_boot::FAKE_CODEX).is_some() {
        holder_boot::fake_codex::main();
        return ExitCode::SUCCESS;
    }
    if std::env::var_os(FAKE_ENV).is_some() {
        fake_acp::main();
        return ExitCode::SUCCESS;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(unix)]
    if std::env::var_os(holder_boot::OWNER).is_some() {
        return match rt.block_on(holder_boot::run_owner()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("holder fixture owner: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    let filter = std::env::args().nth(1).filter(|a| !a.starts_with('-'));
    let mut ok = true;
    for (name, f) in [
        #[cfg(all(unix, feature = "extras"))]
        ("update_verdict_push", 39),
        ("upgrade_passes_and_installs", 0),
        ("upgrade_fails_and_hands_back", 1),
        ("a_stop_during_the_drain_stops", 2),
        ("interrupted_turn_resumes_on_the_next_daemon", 3),
        ("rollback_finishes_after_the_cli_is_killed", 4),
        #[cfg(unix)]
        ("canary_falls_back_past_unavailable_providers", 22),
        #[cfg(unix)]
        ("canary_with_no_available_provider_is_inconclusive", 23),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_boots_and_reattaches", 5),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_forwards_prompts", 6),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_checks_account_grants", 40),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_upgrades_and_hands_back", 7),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_daemon_starts_holder", 8),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_cuts_over", 9),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_recovers", 10),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_reconnects", 11),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_reads_waits_and_cancels", 12),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_asks_before_the_relay", 42),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_stops_gracefully", 13),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_daemons_race_to_recover", 17),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_daemon_waits_for_a_slow_holder", 18),
        #[cfg(all(
            unix,
            feature = "holder-fixture",
            feature = "cluster",
            feature = "extras"
        ))]
        ("holder_fixture_keeps_host_services", 14),
        #[cfg(unix)]
        ("holder_config_cuts_over_on_upgrade", 15),
        #[cfg(unix)]
        ("holder_upgrades_from_the_previous_build", 28),
        #[cfg(unix)]
        ("holder_config_cuts_over_from_a_moved_binary", 30),
        #[cfg(unix)]
        ("holder_config_cutover_hands_back", 16),
        #[cfg(all(unix, feature = "holder-fixture", feature = "extras"))]
        ("holder_fixture_delivers_agent_events", 21),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_bumps_holder_protocol", 19),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_bump_hands_back", 20),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_refreshes_an_idle_holder", 31),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_refresh_hands_back_busy", 37),
        #[cfg(all(unix, feature = "holder-fixture", feature = "extras"))]
        ("holder_fixture_replaces_an_old_holder_once_idle", 41),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_qualifies_antigravity", 32),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_qualifies_custom_acp", 33),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_qualifies_codex_acp", 34),
        #[cfg(unix)]
        ("holder_build_is_the_holder_code", 35),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("upgrade_cli_follows_a_lost_reply", 24),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_front_serves_the_daemon_methods", 25),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_runtime_follows_plugin_settings", 26),
        #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
        ("holder_fixture_routed_switch_approval", 43),
        #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
        ("holder_fixture_routed_agent_scope_and_handoff", 36),
        #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
        ("holder_fixture_routed_failover", 38),
        #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
        ("holder_fixture_routed_timeline_survives_handback", 27),
        #[cfg(all(unix, feature = "holder-fixture"))]
        ("holder_fixture_keeps_provider_profiles", 29),
    ] {
        if filter.as_deref().is_some_and(|x| !name.contains(x)) {
            continue;
        }
        let r = rt.block_on(async {
            match f {
                #[cfg(all(unix, feature = "extras"))]
                39 => update_verdict_push().await,
                0 => passes().await,
                1 => fails().await,
                2 => stop_while_draining().await,
                3 => interrupted_turn_resumes_on_the_next_daemon().await,
                #[cfg(unix)]
                22 => canary_falls_back().await,
                #[cfg(unix)]
                23 => canary_inconclusive().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                5 => holder_boot::boots_and_reattaches().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                6 => holder_prompt::forwards_prompts().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                40 => holder_prompt::checks_account_grants().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                7 => holder_upgrade::upgrades_and_hands_back().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                8 => holder_start::daemon_starts_holder().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                9 => holder_cutover::cuts_over().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                10 => holder_recovery::recovers().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                11 => holder_reconnect::reconnects().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                12 => holder_agent_routes::reads_waits_and_cancels().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                42 => holder_agent_routes::asks_before_the_relay().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                13 => holder_stop::stops_gracefully().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                17 => holder_start::daemons_race_to_recover().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                18 => holder_start::daemon_waits_for_a_slow_holder().await,
                #[cfg(all(
                    unix,
                    feature = "holder-fixture",
                    feature = "cluster",
                    feature = "extras"
                ))]
                14 => holder_mixed::keeps_host_services().await,
                #[cfg(unix)]
                15 => holder_enable::cuts_over_on_upgrade().await,
                #[cfg(unix)]
                28 => holder_previous::upgrades_from_the_previous_build().await,
                #[cfg(unix)]
                30 => holder_moved::cuts_over_from_a_moved_binary().await,
                #[cfg(unix)]
                16 => holder_enable::hands_back_after_cutover().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "extras"))]
                21 => holder_events::delivers_agent_events().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                19 => holder_bump::bumps_and_passes().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                20 => holder_bump::hands_back().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                31 => holder_bump::refreshes().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                37 => holder_bump::refresh_hands_back_busy().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "extras"))]
                41 => holder_bump::replaces_old_once_idle().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                32 => holder_providers::qualifies("antigravity").await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                33 => holder_providers::qualifies("custom").await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                34 => holder_providers::qualifies("codex").await,
                #[cfg(unix)]
                35 => holder_build_is_the_holder_code().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                24 => cli_follows_a_lost_reply().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                25 => holder_methods::serves_the_daemon_methods().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                26 => holder_plugins::follows_plugin_settings().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
                43 => holder_routed::routed_switch_approval().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
                36 => holder_routed::routed_agent_scope_and_handoff().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
                38 => holder_routed::routed_failover().await,
                #[cfg(all(unix, feature = "holder-fixture", feature = "cluster"))]
                27 => holder_routed::routed_timeline_survives_handback().await,
                #[cfg(all(unix, feature = "holder-fixture"))]
                29 => holder_profiles::keeps_provider_profiles().await,
                _ => rollback_finishes_after_the_cli_is_killed().await,
            }
        });
        match &r {
            Ok(()) => println!("test {name} ... ok"),
            Err(e) => eprintln!("test {name} ... FAILED: {e:#}"),
        }
        ok &= r.is_ok();
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

struct Host {
    _dir: tempfile::TempDir,
    home: PathBuf,
    /// The stable path the "service" runs.
    bin: PathBuf,
    port: u16,
    daemon: tokio::process::Child,
    pid: u32,
}

impl Drop for Host {
    fn drop(&mut self) {
        // Whatever is left: the daemon, a candidate, pty-holders.
        // Every process here runs a binary under the temp dir.
        let _ = std::process::Command::new("pkill")
            .args(["-f", &self._dir.path().display().to_string()])
            .status();
    }
}

fn free_port() -> anyhow::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

async fn start(lie: bool) -> anyhow::Result<Host> {
    start_with(lie, 30).await
}

/// `drain_secs` is the drain cap (see `[upgrade] drain_secs`).
async fn start_with(lie: bool, drain_secs: u64) -> anyhow::Result<Host> {
    start_at(lie, drain_secs, Path::new("bin/paseo")).await
}

async fn start_at(lie: bool, drain_secs: u64, exe: &Path) -> anyhow::Result<Host> {
    start_env(lie, drain_secs, exe, &[]).await
}

/// [`start_at`], with `env` set on the daemon.
async fn start_env(
    lie: bool,
    drain_secs: u64,
    exe: &Path,
    env: &[(&str, &str)],
) -> anyhow::Result<Host> {
    start_cfg(
        lie,
        drain_secs,
        exe,
        "",
        "canary_provider = \"fake\"\n",
        env,
    )
    .await
}

/// `providers`: more `[agents.providers.*]` sections; `canary`: the
/// `[upgrade]` lines that pick the canary; `env`: set on the daemon.
async fn start_cfg(
    lie: bool,
    drain_secs: u64,
    exe: &Path,
    providers: &str,
    canary: &str,
    env: &[(&str, &str)],
) -> anyhow::Result<Host> {
    let dir = tempfile::Builder::new().prefix("pu").tempdir_in("/tmp")?;
    let home = dir.path().join("h");
    std::fs::create_dir_all(&home)?;
    let bin = dir.path().join(exe);
    std::fs::create_dir_all(bin.parent().context("binary parent")?)?;
    std::fs::copy(env!("CARGO_BIN_EXE_paseo"), &bin)?;
    let port = free_port()?;
    let lie_env = if lie { ", FAKE_ACP_LIE = \"1\"" } else { "" };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\net_listen = \"off\"\n\n\
             [terminals]\nagent_hooks = false\n\n\
             [agents]\nprobe = false\nresume_on_startup = true\n\n\
             [agents.providers.fake]\ncommand = {:?}\nname = \"Fake\"\nenv = {{ {FAKE_ENV} = \"1\"{lie_env} }}\n\n\
             {providers}\n\
             [upgrade]\ntrial_secs = 4\nhealth_every_secs = 1\ndrain_secs = {drain_secs}\n\
             {canary}canary_timeout_secs = 30\n",
            std::env::current_exe()?.to_string_lossy(),
        ),
    )?;
    let daemon = tokio::process::Command::new(&bin)
        .args(["daemon", "run"])
        .env_clear()
        .envs(
            std::env::vars().filter(|(k, _)| !k.starts_with("PASEO") && !k.starts_with("FAKE_ACP")),
        )
        .env("PASEO_RS_HOME", &home)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(dir.path().join("out.log"))?)
        .stderr(std::fs::File::create(dir.path().join("err.log"))?)
        .spawn()?;
    let pid = daemon.id().context("no pid")?;
    let host = Host {
        _dir: dir,
        home,
        bin,
        port,
        daemon,
        pid,
    };
    host.client().await?;
    Ok(host)
}

impl Host {
    async fn client(&self) -> anyhow::Result<Client> {
        let sock = self.home.join("paseo.sock");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(c) = Client::connect_unix(&sock).await
                && c.call("daemon.status", json!({}), None).await.is_ok()
            {
                return Ok(c);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("no daemon on {}", sock.display());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn owner(&self) -> Option<u32> {
        paseo_daemon::pidfile::running(&self.home).ok().flatten()
    }

    async fn outcome(
        &self,
        attempt: &str,
        limit: Duration,
    ) -> anyhow::Result<paseo_daemon::upgrade::UpgradeRecord> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(r) = paseo_daemon::upgrade::history(&self.home)
                .into_iter()
                .rev()
                .find(|r| r.attempt == attempt)
                && r.outcome.finished()
            {
                return Ok(r);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "{attempt}: no outcome; history {:?}",
                    paseo_daemon::upgrade::history(&self.home)
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn phase(
        &self,
        attempt: &str,
        want: paseo_daemon::upgrade::UpgradeOutcome,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !paseo_daemon::upgrade::history(&self.home)
            .iter()
            .any(|r| r.attempt == attempt && r.outcome == want)
        {
            if tokio::time::Instant::now() >= deadline {
                bail!("{attempt} never reached {want:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// `daemon stop`, then the process the test started must exit with
    /// status 0 (the anchor mirrors a clean stop).
    async fn stop(mut self) -> anyhow::Result<()> {
        let out = tokio::process::Command::new(&self.bin)
            .args(["daemon", "stop", "--kill-terminals"])
            .env("PASEO_RS_HOME", &self.home)
            .output()
            .await?;
        if !out.status.success() {
            bail!("daemon stop: {}", String::from_utf8_lossy(&out.stderr));
        }
        let status = tokio::time::timeout(Duration::from_secs(30), self.daemon.wait())
            .await
            .context("the service process did not exit after the stop")??;
        if !status.success() {
            bail!("the service process exited with {status}");
        }
        let log = std::fs::read_to_string(self.home.join("daemon.log")).unwrap_or_default();
        let bad: Vec<&str> = log
            .lines()
            // An interrupted turn's adapter closes under its pending call; that warning
            // is expected, not a fault.
            .filter(|l| {
                paseo_daemon::upgrade::preflight::is_error_line(l)
                    && !l.contains("agent process exited")
            })
            .collect();
        if !bad.is_empty() {
            bail!("errors in the daemon log: {bad:?}");
        }
        Ok(())
    }
}

async fn workspace(c: &Client, dir: &Path) -> anyhow::Result<String> {
    std::fs::create_dir_all(dir)?;
    let r = c.call("project.open", json!({ "path": dir }), None).await?;
    Ok(r["workspace"]["id"]
        .as_str()
        .context("workspace id")?
        .to_string())
}

async fn agent(c: &Client, ws: &str, prompt: Option<&str>) -> anyhow::Result<String> {
    let mut p = json!({ "workspace_id": ws, "provider": "fake" });
    if let Some(t) = prompt {
        p["prompt"] = json!(t);
    }
    let r = c.call("agent.create", p, None).await?;
    Ok(r["id"]
        .as_str()
        .or_else(|| r["agent"]["id"].as_str())
        .context("agent id")?
        .to_string())
}

async fn turn_ends(c: &Client, id: &str) -> anyhow::Result<Vec<String>> {
    let items = c
        .call(
            "agent.timeline.get",
            json!({ "id": id, "limit": 500 }),
            None,
        )
        .await?;
    Ok(items
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["kind"] == json!("turn_end"))
        .map(|i| i["data"]["reason"].as_str().unwrap_or_default().to_string())
        .collect())
}

fn command_of(pid: u32) -> String {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

async fn passes() -> anyhow::Result<()> {
    let h = start(false).await?;
    let c = h.client().await?;
    let ws = workspace(&c, &h.home.join("..").join("work")).await?;
    let busy = agent(&c, &ws, Some("long")).await?;
    let idle = agent(&c, &ws, None).await?;
    let original = paseo_daemon::upgrade::sha256_file(&h.bin)?;
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({
                "candidate": env!("CARGO_BIN_EXE_paseo"),
                "install": h.bin,
                "label": "t1",
                "skip_preflight": true,
                "force": true,
            }),
            None,
        )
        .await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    h.phase(&attempt, paseo_daemon::upgrade::UpgradeOutcome::Draining)
        .await?;
    // No turn starts while draining: the prompt queues.
    let q = c
        .call(
            "agent.prompt",
            json!({ "id": idle, "text": "hello after the drain" }),
            None,
        )
        .await?;
    if q["queued"] != json!(true) {
        bail!("a prompt during the drain started a turn: {q}");
    }
    let rec = h.outcome(&attempt, Duration::from_secs(120)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Pass {
        bail!("expected a pass: {rec:?}");
    }
    let owner = h.owner().context("no daemon owns the home")?;
    if owner == h.pid {
        bail!("the old process still owns the home");
    }
    // The standby records the pass, then execs the anchor.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !command_of(h.pid).contains("daemon anchor") {
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "the service process is not the anchor: {:?}",
                command_of(h.pid)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !PathBuf::from(format!("{}.previous", h.bin.display())).exists()
        || PathBuf::from(format!("{}.candidate", h.bin.display())).exists()
    {
        bail!(
            "expected {0}.previous and no {0}.candidate",
            h.bin.display()
        );
    }
    if paseo_daemon::upgrade::sha256_file(&PathBuf::from(format!("{}.previous", h.bin.display())))?
        != original
    {
        bail!(".previous is not the replaced binary");
    }
    // The new daemon ran from `.candidate`, which the pass renamed away: its
    // agents' jj and git shims still have to reach a binary.
    for shim in ["jj", "git"] {
        let link = h.home.join(paseo_jj::agents::SHIM_DIR).join(shim);
        let target = std::fs::read_link(&link).with_context(|| link.display().to_string())?;
        if std::fs::canonicalize(&link).ok() != Some(std::fs::canonicalize(&h.bin)?) {
            bail!(
                "{} links to {}, not {}",
                link.display(),
                target.display(),
                h.bin.display()
            );
        }
    }
    // Same port, new daemon; the running turn finished before the handover
    // and the queued prompt ran on the new daemon.
    let c = h.client().await?;
    let tcp = reqwest::get(format!("http://127.0.0.1:{}/health", h.port)).await?;
    if !tcp.status().is_success() {
        bail!("/health on the same port: {}", tcp.status());
    }
    let ends = turn_ends(&c, &busy).await?;
    if ends.iter().any(|r| r == "interrupted") || ends.is_empty() {
        bail!("the running turn did not finish before the handover: {ends:?}");
    }
    c.call(
        "agent.wait",
        json!({ "id": idle, "timeout_ms": 20000 }),
        None,
    )
    .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while turn_ends(&c, &idle).await?.is_empty() {
        if tokio::time::Instant::now() >= deadline {
            bail!("the prompt queued during the drain never ran");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The canary cleaned up after itself.
    let projects = c.call("project.list", json!({}), None).await?;
    if projects.to_string().contains("canary") {
        bail!("the canary's project is still listed: {projects}");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let st = c.call("daemon.status", json!({}), None).await?;
        if st["last_upgrade"]["outcome"] == json!("pass")
            && st["build"]["label"] == json!("t1")
            && st["previous_build"]["sha256"] == json!(original)
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("daemon.status does not show the upgrade: {st}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // `--rollback`: the build the pass replaced comes back through its own trial.
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({ "rollback": true, "install": h.bin, "skip_preflight": true }),
            None,
        )
        .await?;
    let back = r["attempt"].as_str().context("attempt")?.to_string();
    let rec = h.outcome(&back, Duration::from_secs(120)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Pass {
        bail!("rollback did not pass: {rec:?}");
    }
    if paseo_daemon::upgrade::sha256_file(&h.bin)? != original {
        bail!("rollback did not restore the replaced binary");
    }
    c.shutdown().await;
    h.stop().await
}

async fn fails() -> anyhow::Result<()> {
    let h = start(true).await?;
    let c = h.client().await?;
    let ws = workspace(&c, &h.home.join("..").join("work")).await?;
    let t = c
        .call(
            "terminal.create",
            json!({ "workspace_id": ws, "command": "sh", "args": ["-c", "echo ok-$((6*7)); sleep 600"] }),
            None,
        )
        .await?;
    let tid = t["id"].as_str().context("terminal id")?.to_string();
    let original = paseo_daemon::upgrade::sha256_file(&h.bin)?;
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({
                "candidate": env!("CARGO_BIN_EXE_paseo"),
                "install": h.bin,
                "label": "bad",
                "force": true,
            }),
            None,
        )
        .await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    let rec = h.outcome(&attempt, Duration::from_secs(180)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Fail
        || !rec.reason.as_deref().unwrap_or_default().contains("canary")
    {
        bail!("expected a canary fail: {rec:?}");
    }
    let c = h.client().await?;
    if h.owner() != Some(h.pid) {
        bail!(
            "the standby ({}) does not serve again; owner {:?}",
            h.pid,
            h.owner()
        );
    }
    if paseo_daemon::upgrade::sha256_file(&h.bin)? != original
        || PathBuf::from(format!("{}.previous", h.bin.display())).exists()
        || PathBuf::from(format!("{}.candidate", h.bin.display())).exists()
    {
        bail!("a failed upgrade touched the installed binary");
    }
    let cap = c
        .call("terminal.capture", json!({ "id": tid }), None)
        .await?;
    if !cap.to_string().contains("ok-42") {
        bail!("the terminal did not survive the handover and handback: {cap}");
    }
    let st = c.call("daemon.status", json!({}), None).await?;
    if st["last_upgrade"]["outcome"] != json!("fail") {
        bail!("daemon.status does not show the fail: {st}");
    }
    let again = c
        .call(
            "daemon.upgrade.start",
            json!({ "candidate": env!("CARGO_BIN_EXE_paseo"), "install": h.bin }),
            None,
        )
        .await;
    match again {
        Err(e) if e.to_string().contains("failed before") => {}
        other => bail!("the failed candidate was not skipped: {other:?}"),
    }
    c.shutdown().await;
    h.stop().await
}

/// Providers that cannot run turns, as their adapters say so: native Codex
/// out of quota (`codexErrorInfo: usageLimitExceeded`), and an ACP agent
/// rate limited as claude-agent-acp reports it (`errorKind: rate_limit`).
#[cfg(unix)]
fn unavailable_providers() -> anyhow::Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!(
        "[agents.providers.codex]\nadapter = \"native\"\ncommand = {exe:?}\nargs = [\"app-server\"]\n\
         env = {{ {} = \"1\", FAKE_CODEX_USAGE_LIMIT = \"1\" }}\n\n\
         [agents.providers.limited]\ncommand = {exe:?}\nname = \"Limited\"\n\
         env = {{ {FAKE_ENV} = \"1\", FAKE_ACP_ERROR_KIND = \"rate_limit\" }}\n",
        holder_boot::FAKE_CODEX,
    ))
}

/// The canary's first two providers cannot run turns: it falls back to the
/// third, which answers, and the upgrade passes. Their agents' errors do
/// not fail the trial.
#[cfg(unix)]
async fn canary_falls_back() -> anyhow::Result<()> {
    let h = start_cfg(
        false,
        30,
        Path::new("bin/paseo"),
        &unavailable_providers()?,
        "canary_providers = [\"codex\", \"limited\", \"fake\"]\n",
        &[],
    )
    .await?;
    let c = h.client().await?;
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({"candidate": env!("CARGO_BIN_EXE_paseo"), "install": h.bin,
                   "label": "fallback", "force": true}),
            None,
        )
        .await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    let rec = h.outcome(&attempt, Duration::from_secs(180)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Pass {
        bail!("the canary did not fall back: {rec:?}");
    }
    let log = std::fs::read_to_string(h.home.join("daemon.log"))?;
    for why in ["codex\nusage_limit", "limited\nrate_limit"] {
        let (provider, kind) = why.split_once('\n').context("case")?;
        // A provider's message can span lines, so match from the reason to the provider field.
        let fell_back = log
            .split(&format!("upgrade canary: {kind}"))
            .skip(1)
            .filter_map(|rest| rest.split_once("trying the next provider"))
            .any(|(_, rest)| {
                rest.lines()
                    .next()
                    .is_some_and(|l| l.contains(&format!("provider=\"{provider}\"")))
            });
        if !fell_back {
            bail!("no fallback from {provider} ({kind}) in the daemon log");
        }
    }
    h.client().await?.shutdown().await;
    c.shutdown().await;
    h.stop().await
}

/// No canary provider can run a turn: the trial fails as inconclusive. The
/// standby serves again, the binary is untouched, the build is not skipped,
/// and `daemon upgrades` says so.
#[cfg(unix)]
async fn canary_inconclusive() -> anyhow::Result<()> {
    let h = start_cfg(
        false,
        30,
        Path::new("bin/paseo"),
        &unavailable_providers()?,
        "canary_providers = [\"codex\", \"limited\"]\n",
        &[],
    )
    .await?;
    let c = h.client().await?;
    let original = paseo_daemon::upgrade::sha256_file(&h.bin)?;
    let start = json!({"candidate": env!("CARGO_BIN_EXE_paseo"), "install": h.bin,
                       "label": "unsure", "force": true});
    let r = c.call("daemon.upgrade.start", start, None).await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    let rec = h.outcome(&attempt, Duration::from_secs(180)).await?;
    let reason = rec.reason.clone().unwrap_or_default();
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Fail
        || !rec.inconclusive
        || !reason.contains("canary inconclusive")
        || !reason.contains("codex: usage_limit")
        || !reason.contains("limited: rate_limit")
    {
        bail!("expected an inconclusive fail: {rec:?}");
    }
    let c = h.client().await?;
    if h.owner() != Some(h.pid) {
        bail!("the standby does not serve again; owner {:?}", h.owner());
    }
    if paseo_daemon::upgrade::sha256_file(&h.bin)? != original {
        bail!("an inconclusive upgrade touched the installed binary");
    }
    let listed = tokio::process::Command::new(&h.bin)
        .args(["daemon", "upgrades", "--last", "1"])
        .env("PASEO_RS_HOME", &h.home)
        .output()
        .await?;
    let listed = String::from_utf8_lossy(&listed.stdout);
    if !listed.contains("Fail (inconclusive)") {
        bail!("daemon upgrades does not say inconclusive: {listed}");
    }
    // Not skipped: a later deploy of the same build starts without force.
    if let Some(why) = paseo_daemon::upgrade::skipped(&h.home, &rec.to.sha256) {
        bail!("the inconclusive build is skipped: {why}");
    }
    h.client().await?.shutdown().await;
    c.shutdown().await;
    h.stop().await
}

/// SIGTERM while the drain waits for a turn: the daemon stops instead of
/// handing over, and the attempt is aborted.
async fn stop_while_draining() -> anyhow::Result<()> {
    let mut h = start(false).await?;
    let c = h.client().await?;
    let ws = workspace(&c, &h.home.join("..").join("work")).await?;
    agent(&c, &ws, Some("long")).await?;
    let original = paseo_daemon::upgrade::sha256_file(&h.bin)?;
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({
                "candidate": env!("CARGO_BIN_EXE_paseo"),
                "install": h.bin,
                "skip_preflight": true,
                "force": true,
            }),
            None,
        )
        .await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    h.phase(&attempt, paseo_daemon::upgrade::UpgradeOutcome::Draining)
        .await?;
    let pid = i32::try_from(h.pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .context("pid")?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)?;
    let status = tokio::time::timeout(Duration::from_secs(30), h.daemon.wait())
        .await
        .context("the daemon kept running after SIGTERM during the drain")??;
    if !status.success() {
        bail!("the daemon exited with {status}");
    }
    let rec = h.outcome(&attempt, Duration::from_secs(5)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Aborted {
        bail!("expected aborted: {rec:?}");
    }
    anyhow::ensure!(
        paseo_daemon::upgrade::sha256_file(&h.bin)? == original,
        "a stopped upgrade replaced the installed binary"
    );
    anyhow::ensure!(
        !paseo_daemon::upgrade::sibling(&h.bin, ".candidate").exists(),
        "a stopped upgrade left its staged binary behind"
    );
    Ok(())
}

/// A turn still running when the drain cap passes is interrupted by the old daemon and resumed by
/// the next one: its timeline shows the interruption, then the resumed turn's own end.
async fn interrupted_turn_resumes_on_the_next_daemon() -> anyhow::Result<()> {
    let h = start_with(false, 2).await?;
    let c = h.client().await?;
    let ws = workspace(&c, &h.home.join("..").join("work")).await?;
    // "hang" only ends when cancelled, so the drain cap must interrupt it.
    let id = agent(&c, &ws, Some("hang")).await?;
    let r = c
        .call(
            "daemon.upgrade.start",
            json!({
                "candidate": env!("CARGO_BIN_EXE_paseo"),
                "install": h.bin,
                "skip_preflight": true,
                "force": true,
            }),
            None,
        )
        .await?;
    let attempt = r["attempt"].as_str().context("attempt")?.to_string();
    let rec = h.outcome(&attempt, Duration::from_secs(120)).await?;
    if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Pass {
        bail!("upgrade did not pass: {rec:?}");
    }
    let c = h.client().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let ends = turn_ends(&c, &id).await?;
        let resumed = ends
            .iter()
            .position(|r| r == "interrupted")
            .is_some_and(|i| ends[i + 1..].iter().any(|r| r == "end_turn"));
        if resumed {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("the interrupted turn did not resume to an end on the next daemon: {ends:?}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    c.shutdown().await;
    h.stop().await
}

async fn rollback_finishes_after_the_cli_is_killed() -> anyhow::Result<()> {
    use paseo_daemon::upgrade::{BUNDLE_BIN, UpgradeOutcome, history, sha256_file, sibling};
    let bundle = Path::new("Paseo RS.app");
    let h = start_at(false, 30, &bundle.join(BUNDLE_BIN)).await?;
    let install = h._dir.path().join(bundle);
    let previous = sibling(&install, ".previous").join(BUNDLE_BIN);
    std::fs::create_dir_all(previous.parent().context("previous binary parent")?)?;
    std::fs::copy(&h.bin, &previous)?;
    // A distinct, executable target on ELF. Appending bytes invalidates a signed Mach-O.
    #[cfg(target_os = "linux")]
    {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&previous)?
            .write_all(b"rollback build")?;
    }
    let expected = sha256_file(&previous)?;
    let old = sha256_file(&h.bin)?;
    let mut cli = tokio::process::Command::new(&h.bin)
        .args(["daemon", "upgrade", "--rollback", "--install"])
        .arg(&install)
        .args(["--skip-preflight", "--trial-secs", "10", "--wait"])
        .env("PASEO_RS_HOME", &h.home)
        .kill_on_drop(true)
        .spawn()?;
    let attempt = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(record) = history(&h.home).pop()
                && record.outcome == UpgradeOutcome::Trial
            {
                break record.attempt;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("rollback did not reach trial")?;
    cli.kill().await?;
    anyhow::ensure!(
        sha256_file(&previous)? == expected,
        "rollback source changed during trial"
    );
    let record = h.outcome(&attempt, Duration::from_secs(60)).await?;
    anyhow::ensure!(record.outcome == UpgradeOutcome::Pass, "{record:?}");
    anyhow::ensure!(sha256_file(&h.bin)? == expected, "wrong installed build");
    anyhow::ensure!(sha256_file(&previous)? == old, "wrong previous build");

    // Start another rollback to exercise the in-progress guard on the new owner.
    let next = h
        .client()
        .await?
        .call(
            "daemon.upgrade.start",
            json!({ "rollback": true, "install": install, "skip_preflight": true }),
            None,
        )
        .await?;
    let attempt = next["attempt"].as_str().context("retry attempt")?;
    let record = h.outcome(attempt, Duration::from_secs(60)).await?;
    anyhow::ensure!(record.outcome == UpgradeOutcome::Pass, "{record:?}");
    h.stop().await
}

/// The build a holder reports, which a holder refresh compares, is the
/// holder's code id, not the label `--version` prints: every commit gets a
/// new label, so with it every deploy would refresh the holder and wait for
/// busy agents, also one that changed no holder code.
#[cfg(unix)]
async fn holder_build_is_the_holder_code() -> anyhow::Result<()> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_paseo"))
        .args(["daemon", "holder-build"])
        // No fault builds, and no agent identity: the CLI refuses an agent.
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| !k.starts_with("PASEO")))
        .output()?;
    anyhow::ensure!(out.status.success(), "holder-build: {out:?}");
    let build = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let code = paseo_daemon::HOLDER_CODE;
    anyhow::ensure!(
        code.starts_with("holder-") && code != paseo_protocol::build_label(),
        "{code}"
    );
    anyhow::ensure!(
        build == format!("{}{code}", paseo_daemon::upgrade::HOLDER_BUILD),
        "holder-build said {build:?}, not {code:?}"
    );
    Ok(())
}

/// `paseo daemon upgrade --wait` whose `daemon.upgrade.start` reply is lost
/// after the attempt started (the fixture answers `unavailable`, as a
/// connection that a stalled host outlasted): the CLI follows the attempt it
/// named in this host's history to its outcome instead of failing.
#[cfg(all(unix, feature = "holder-fixture"))]
async fn cli_follows_a_lost_reply() -> anyhow::Result<()> {
    let h = start_env(
        false,
        30,
        Path::new("bin/paseo"),
        &[("PASEO_UPGRADE_FIXTURE_LOSE_REPLY", "1")],
    )
    .await?;
    let out = tokio::process::Command::new(&h.bin)
        .args(["--json", "daemon", "upgrade"])
        .arg(&h.bin)
        .arg("--install")
        .arg(&h.bin)
        .args(["--force", "--skip-preflight", "--trial-secs", "4", "--wait"])
        .env("PASEO_RS_HOME", &h.home)
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(180), out).await??;
    let stderr = String::from_utf8_lossy(&out.stderr);
    anyhow::ensure!(
        out.status.success(),
        "the CLI failed ({}): {stderr}",
        out.status
    );
    anyhow::ensure!(
        stderr.contains("following upg_"),
        "the CLI did not follow the attempt: {stderr}"
    );
    let record: paseo_daemon::upgrade::UpgradeRecord = serde_json::from_slice(&out.stdout)
        .with_context(|| format!("stdout: {}", String::from_utf8_lossy(&out.stdout)))?;
    anyhow::ensure!(
        record.outcome == paseo_daemon::upgrade::UpgradeOutcome::Pass,
        "{record:?}"
    );
    anyhow::ensure!(
        stderr.contains(&record.attempt),
        "followed another attempt than {}: {stderr}",
        record.attempt
    );
    h.stop().await
}

#[cfg(all(unix, feature = "extras"))]
async fn update_verdict_push() -> anyhow::Result<()> {
    use paseo_daemon::upgrade::UpgradeOutcome::*;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let server = format!("http://{}", listener.local_addr()?);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
            let _ = tx.send((uri, headers, body));
            async { "{}" }
        },
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    let h = start_cfg(
        false,
        1,
        Path::new("bin/paseo"),
        &format!("[notify]\nserver = \"{server}\"\ntopic = \"local\"\n"),
        "canary = false\n",
        &[],
    )
    .await?;
    let bad = h.home.join("private-path");
    std::fs::write(&bad, "invalid executable")?;
    let limit = Duration::from_secs(120);
    for (enabled, outcome, title) in [
        (false, PreflightFailed, ""),
        (true, PreflightFailed, "Paseo host update failed preflight"),
        (true, Fail, "Paseo host update failed"),
        (true, Pass, "Paseo host updated"),
    ] {
        let c = h.client().await?;
        let id = c.call("daemon.status", json!({}), None).await?["host_id"]
            .as_str()
            .context("host id")?
            .to_owned();
        let cfg = c
            .call("notify.config.set", json!({"enabled": enabled}), None)
            .await?;
        assert_eq!(cfg["upgrade_verdicts"], true);
        let candidate = if outcome == Pass {
            Path::new(env!("CARGO_BIN_EXE_paseo"))
        } else {
            &bad
        };
        let r = c
            .call(
                "daemon.upgrade.start",
                json!({
                    "candidate": candidate, "install": h.bin, "label": "private-label",
                    "skip_preflight": outcome != PreflightFailed, "trial_secs": 1, "force": true,
                }),
                None,
            )
            .await?;
        let rec = h
            .outcome(r["attempt"].as_str().context("attempt")?, limit)
            .await?;
        assert_eq!(rec.outcome, outcome, "{rec:?}");
        if enabled {
            let (uri, headers, body) = tokio::time::timeout(limit, rx.recv())
                .await?
                .context("post")?;
            assert_eq!(uri.path(), "/local");
            assert_eq!(headers["title"], title);
            assert_eq!(
                headers["click"],
                format!("paseo-rs://settings/hosts/{id}/daemon")
            );
            assert_eq!(
                body,
                format!(
                    "{:.12} → {:.12} · View host",
                    rec.from.sha256, rec.to.sha256
                )
            );
        }
    }
    h.stop().await?;
    assert!(rx.try_recv().is_err());
    Ok(())
}
