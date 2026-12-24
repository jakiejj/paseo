//! `paseo daemon upgrade` / `daemon.upgrade.start`: switch this host to a new
//! daemon binary with a trial and an automatic way back. The design and its
//! reasons are in `docs/rs-deploy.md`; in short:
//!
//! 1. **Preflight** ([`preflight`]): the candidate runs `--sandbox` on an
//!    empty home and on a copy of this database; any failure ends here.
//! 2. **Drain**: no turn starts ([`paseo_agents::Agents::begin_drain`]; prompts queue),
//!    running turns finish (capped by `drain_secs`).
//! 3. **Handover** ([`handover`]): this daemon shuts down as on SIGTERM but
//!    keeps its process and listening sockets, snapshots the database and
//!    starts the candidate, passing it the sockets. It is now the standby.
//! 4. **Trial** ([`trial`]): the candidate serves for `trial_secs` and judges
//!    itself; the standby kills it if no verdict comes in time.
//! 5. **Pass**: the standby installs the candidate at the stable path (the
//!    replaced binary stays as `<path>.previous`) and goes away. **Fail**: the
//!    candidate drains and exits, the standby restores the database if the
//!    candidate migrated it past what this binary reads, and serves again.
//!
//! Every step is a line in `$PASEO_RS_HOME/upgrade/history.jsonl`; the last
//! line is the newest state, which `daemon.status` reports.

#[cfg(unix)]
pub mod handover;
#[cfg(unix)]
mod holder_bump;
#[cfg(unix)]
mod holder_restart;
#[cfg(unix)]
mod holder_stale;
pub mod preflight;
#[cfg(unix)]
pub mod trial;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, Caller, Ctx, MethodOpts, Registry, internal, lock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

/// Under the home dir: history, database snapshots, preflight homes.
pub const DIR: &str = "upgrade";
const HISTORY: &str = "history.jsonl";
/// Where a macOS app bundle keeps the daemon binary.
pub const BUNDLE_BIN: &str = "Contents/Resources/bin/paseo";

/// `[upgrade]` in config.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpgradeConfig {
    /// How long the candidate serves before its verdict.
    pub trial_secs: u64,
    /// How long the drain waits for running turns before it interrupts them
    /// (they resume on the next daemon, as after a restart).
    pub drain_secs: u64,
    /// Run the canary agent during the trial.
    pub canary: bool,
    /// The canary's providers, in order: the next one runs when a provider
    /// cannot run turns now (no quota, signed out, rate limited). Empty:
    /// `canary_provider`.
    pub canary_providers: Vec<String>,
    // COMPAT(canary_provider): added in v0.1.0, remove after 2027-06-01, once
    // every host config uses canary_providers.
    /// The canary's provider when `canary_providers` is empty.
    pub canary_provider: String,
    /// The first canary provider's model. Default: `haiku` for `claude`, the
    /// provider's default otherwise; later providers always use the default.
    pub canary_model: Option<String>,
    /// How long the canary may take to answer, per provider.
    pub canary_timeout_secs: u64,
    /// How often the trial checks health.
    pub health_every_secs: u64,
    /// How long preflight waits for busy agents to go idle when the
    /// candidate is another holder build, before it gives up on replacing
    /// the holder and attaches as is. The old daemon serves meanwhile. An
    /// agent blocked on a person's answer ends the wait at once.
    pub refresh_wait_secs: u64,
    /// After an upgrade kept the holder: how long every agent must be idle
    /// before the daemon replaces it.
    pub refresh_idle_secs: u64,
    /// Alert once when the holder still runs an old build after this long.
    pub refresh_alert_secs: u64,
}

impl Default for UpgradeConfig {
    fn default() -> Self {
        Self {
            trial_secs: 60,
            drain_secs: 60,
            canary: true,
            canary_providers: Vec::new(),
            canary_provider: "claude".into(),
            canary_model: None,
            canary_timeout_secs: 180,
            health_every_secs: 15,
            refresh_wait_secs: 120,
            refresh_idle_secs: 60,
            refresh_alert_secs: 4 * 3600,
        }
    }
}

impl UpgradeConfig {
    pub fn load(ctx: &Ctx) -> ApiResult<Self> {
        ctx.config
            .section("upgrade")
            .map_err(|e| ApiError::bad_request(format!("{e:#}")))
    }

    /// The canary's providers in order, each with its model.
    pub fn canaries(&self) -> Vec<(String, Option<String>)> {
        let providers = if self.canary_providers.is_empty() {
            vec![self.canary_provider.clone()]
        } else {
            self.canary_providers.clone()
        };
        providers
            .into_iter()
            .enumerate()
            .map(|(i, provider)| {
                let model = match &self.canary_model {
                    Some(m) if i == 0 && m.is_empty() => None,
                    Some(m) if i == 0 => Some(m.clone()),
                    _ => (provider == "claude").then(|| "haiku".into()),
                };
                (provider, model)
            })
            .collect()
    }
}

/// A daemon binary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonBuild {
    /// sha256 of the binary, lowercase hex.
    pub sha256: String,
    /// What the deployer called it (a commit), when one was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeOutcome {
    Preflight,
    Draining,
    Trial,
    /// The candidate passed and is installed.
    Pass,
    /// The candidate failed its trial; the previous binary serves again.
    /// Its sha256 is skipped by later upgrades unless forced.
    Fail,
    /// The candidate failed preflight; nothing changed.
    PreflightFailed,
    /// Stopped during the attempt (a service stop, `daemon stop`); the
    /// previous binary stays installed.
    Aborted,
}

impl UpgradeOutcome {
    pub fn finished(self) -> bool {
        !matches!(self, Self::Preflight | Self::Draining | Self::Trial)
    }
}

/// One line of `upgrade/history.jsonl`; the last line of an attempt is its
/// current state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpgradeRecord {
    pub attempt: String,
    pub outcome: UpgradeOutcome,
    /// Unix millis.
    pub started_at: i64,
    /// Unix millis, once the outcome is final.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub from: DaemonBuild,
    pub to: DaemonBuild,
    /// The stable path the candidate replaces on a pass.
    pub install: String,
    /// The trial ends around then (Unix millis), while `outcome` is `trial`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_ends_at: Option<i64>,
    /// After a fail: the candidate had migrated the database past what the
    /// previous binary reads, so the pre-handover snapshot was restored and
    /// writes made during the trial are in `upgrade/<attempt>.failed.db`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub db_restored: bool,
    /// The candidate speaks another agent session holder protocol: the
    /// standby replaces the holder too (`holder_bump`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_bump: Option<HolderBump>,
    /// The candidate attaches to the running holder but is another build,
    /// and no agent was busy: the standby replaces the holder if it is still
    /// idle (`holder_bump`, a holder refresh). Cleared when it was not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_refresh: Option<HolderRefresh>,
    /// Actual outcome of a holder handover. A busy holder can decline refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_replaced: Option<bool>,
    /// A fail that says nothing about the build: the trial's canary found
    /// no provider that could run a turn (no quota, signed out, rate
    /// limited). Its sha256 is not skipped, and CI does not count it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inconclusive: bool,
    /// After a fail in a holder protocol bump: the candidate's holder had
    /// left the agent store unreadable to the previous binary, so its
    /// snapshot was restored and the store from the trial is in
    /// `upgrade/<attempt>.failed.agents.db`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_store_restored: bool,
    /// Peers reachable immediately before the handover, which must recover by trial end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers_reachable_before: Vec<String>,
    /// Peers already offline before the handover; ignored by the trial check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers_skipped: Vec<SkippedPeer>,
}

/// The holder protocols of a holder protocol bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HolderBump {
    /// The running holder's, which this daemon speaks.
    pub from: u32,
    /// The candidate's.
    pub to: u32,
}

/// The builds of a holder refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HolderRefresh {
    /// The running holder's; `None` from a holder that does not say.
    pub from: Option<String>,
    /// The candidate's.
    pub to: String,
}

/// A peer excluded from the trial's before/after reachability comparison.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SkippedPeer {
    pub id: String,
    pub reason: String,
}

impl UpgradeRecord {
    pub fn with(&self, outcome: UpgradeOutcome, reason: Option<String>) -> Self {
        let mut r = self.clone();
        r.outcome = outcome;
        r.reason = reason;
        if outcome.finished() {
            r.ended_at = Some(now_ms());
            r.trial_ends_at = None;
        }
        r
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn dir(home: &Path) -> PathBuf {
    home.join(DIR)
}

pub fn append(home: &Path, rec: &UpgradeRecord) {
    use std::io::Write as _;
    let res = (|| -> anyhow::Result<()> {
        paseo_core::fsutil::private_dir(&dir(home))?;
        let mut f = paseo_core::fsutil::private_options()
            .create(true)
            .append(true)
            .open(dir(home).join(HISTORY))?;
        writeln!(f, "{}", serde_json::to_string(rec)?)?;
        f.sync_all()?;
        Ok(())
    })();
    match res {
        Ok(()) => {
            tracing::info!(attempt = %rec.attempt, outcome = ?rec.outcome, reason = rec.reason.as_deref().unwrap_or(""), "upgrade")
        }
        Err(e) => tracing::warn!("upgrade history: {e:#}"),
    }
}

/// Serving again after a failed trial did not work (a marked home whose
/// holder died or stopped answering): add why to the failed attempt, so
/// `paseo daemon upgrades` shows why no daemon runs.
#[cfg(unix)]
pub fn note_serve_again_failed(home: &Path, error: &anyhow::Error) {
    tracing::error!("serving again after the failed upgrade: {error:#}");
    if let Some(last) = history(home).pop()
        && last.outcome == UpgradeOutcome::Fail
    {
        let reason = format!(
            "{}; serving again failed and no daemon runs: {error:#}",
            last.reason.as_deref().unwrap_or("the trial failed")
        );
        append(home, &last.with(UpgradeOutcome::Fail, Some(reason)));
    }
}

/// Every record, oldest first; unreadable lines are skipped.
pub fn history(home: &Path) -> Vec<UpgradeRecord> {
    std::fs::read_to_string(dir(home).join(HISTORY))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Why `sha256` must not be tried again, when an earlier attempt failed it.
pub fn skipped(home: &Path, sha256: &str) -> Option<String> {
    history(home)
        .into_iter()
        .rev()
        .find(|r| {
            r.to.sha256 == sha256
                && !r.inconclusive
                && matches!(
                    r.outcome,
                    UpgradeOutcome::Fail | UpgradeOutcome::PreflightFailed
                )
        })
        .map(|r| {
            format!(
                "{}: {}",
                r.attempt,
                r.reason.unwrap_or_else(|| "failed".into())
            )
        })
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}

/// How this process runs, from `daemon run`'s hidden flags.
#[derive(Debug, Clone, Default)]
pub struct Process {
    /// `--holder-fixture` (test builds): attach a marked home to its holder
    /// without the `[holder]` config.
    #[cfg(unix)]
    pub holder_fixture: bool,
    /// Start the marked home's agent holder first when none owns the store:
    /// the service's own start, never a handover candidate or a standby
    /// serving again.
    #[cfg(unix)]
    pub holder_start: bool,
    /// The command-line daemon can rebuild its front on the retained listeners.
    #[cfg(unix)]
    pub can_restart_holder: bool,
    /// The stable path of this daemon's binary: where it stays after an
    /// upgrade installs it. Default: the running executable.
    pub exe: Option<PathBuf>,
    /// UpgradeStarted by an upgrade handover, not by the service: a pass makes the
    /// standby exit instead of becoming the anchor.
    pub child: bool,
    /// `--sandbox`: preflight mode (see `crate::build_with`).
    pub sandbox: bool,
}

impl Process {
    pub fn exe(&self) -> PathBuf {
        self.exe
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_default()
    }
}

/// Where a pass installs the candidate.
#[derive(Debug, Clone)]
pub enum Install {
    /// A binary: the candidate is copied to `<dest>.candidate` and renamed
    /// over `dest`; the old binary is retained as `<dest>.previous`.
    File { dest: PathBuf },
    /// A macOS app bundle: exchange the installed and staged bundles, then
    /// retain the displaced build as `<dest>.previous`.
    Bundle { staged: PathBuf, dest: PathBuf },
}

impl Install {
    pub fn dest(&self) -> &Path {
        match self {
            Self::File { dest } | Self::Bundle { dest, .. } => dest,
        }
    }

    /// The binary the trial runs.
    pub fn candidate_exe(&self) -> PathBuf {
        match self {
            Self::File { dest } => sibling(dest, ".candidate"),
            Self::Bundle { staged, .. } => staged.join(BUNDLE_BIN),
        }
    }

    /// The candidate's binary once installed.
    pub fn installed_exe(&self) -> PathBuf {
        match self {
            Self::File { dest } => dest.clone(),
            Self::Bundle { dest, .. } => dest.join(BUNDLE_BIN),
        }
    }

    /// Install and verify the candidate before replacing the previous build.
    pub fn apply(&self, expected_sha: &str) -> anyhow::Result<()> {
        let candidate = self.candidate_exe();
        verify_sha(&candidate, expected_sha)?;
        let dest = self.dest();
        let previous = sibling(dest, ".previous");
        match self {
            Self::File { .. } => {
                // Keep both the existing rollback copy and a way to undo the rename.
                let backup = tempfile::tempdir_in(parent_dir(dest))?;
                let old = backup.path().join("old");
                if std::fs::hard_link(dest, &old).is_err() {
                    std::fs::copy(dest, &old)?;
                }
                std::fs::rename(&candidate, dest)?;
                let result = verify_sha(dest, expected_sha)
                    .and_then(|()| Ok(std::fs::rename(&old, &previous)?));
                if let Err(error) = result {
                    if let Err(restore) = std::fs::rename(&old, dest) {
                        let saved = backup.keep();
                        anyhow::bail!(
                            "{error:#}; restoring {dest:?}: {restore}; backup in {saved:?}"
                        );
                    }
                    return Err(error);
                }
            }
            Self::Bundle { staged, .. } => {
                // Rollback uses .previous itself as the staged bundle. Exchanging
                // the directories keeps both builds and the stable path in place.
                anyhow::ensure!(
                    staged.is_dir()
                        && dest.is_dir()
                        && !staged.is_symlink()
                        && !dest.is_symlink()
                        && staged.canonicalize()? != dest.canonicalize()?,
                    "staged and installed bundles must be distinct directories"
                );
                let has_previous = previous.try_exists()?;
                anyhow::ensure!(
                    !previous.is_symlink() && (!has_previous || previous.is_dir()),
                    "previous bundle must be a directory"
                );
                let rollback = has_previous && staged.canonicalize()? == previous.canonicalize()?;
                exchange_bundles(staged, dest)?;
                let result = verify_sha(&self.installed_exe(), expected_sha).and_then(|()| {
                    if rollback {
                        return Ok(());
                    }
                    if has_previous {
                        exchange_bundles(staged, &previous)?;
                        if let Err(e) = std::fs::remove_dir_all(staged) {
                            tracing::warn!("upgrade: removing retired bundle {staged:?}: {e}");
                        }
                    } else {
                        std::fs::rename(staged, &previous)?;
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    if let Err(restore) = exchange_bundles(staged, dest) {
                        anyhow::bail!(
                            "{error:#}; restoring {dest:?}: {restore}; backup at {staged:?}"
                        );
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// After a failed or abandoned attempt.
    pub fn discard(&self) {
        if let Self::File { dest } = self {
            let _ = std::fs::remove_file(sibling(dest, ".candidate"));
        }
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn verify_sha(path: &Path, expected: &str) -> anyhow::Result<()> {
    let actual = sha256_file(path)?;
    anyhow::ensure!(
        actual == expected,
        "{path:?}: expected sha256 {expected}, found {actual}"
    );
    Ok(())
}

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
fn exchange_bundles(a: &Path, b: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn exchange_bundles(_a: &Path, _b: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// What the old daemon hands its process when it ends for a handover.
#[derive(Debug, Clone)]
pub struct Plan {
    pub record: UpgradeRecord,
    pub install: Install,
    pub trial_secs: u64,
    pub drain_secs: u64,
    /// `[upgrade] refresh_wait_secs`.
    pub refresh_wait_secs: u64,
    /// Cluster hosts reachable right before the handover; the candidate
    /// must reach them again.
    pub peers: Vec<String>,
    /// Hosts already unreachable before handover, recorded and ignored.
    pub skipped_peers: Vec<SkippedPeer>,
    /// `[holder] enabled` on an unmarked home: the standby cuts the home over
    /// to the agent session holder and starts it before the candidate starts
    /// (`handover::standby`).
    pub cutover: bool,
    /// This daemon's stable binary ([`Process::exe`]): the build that serves
    /// again on a fail, so the one that runs a holder the standby starts.
    pub exe: PathBuf,
}

/// The upgrade state of one daemon process, a service on the [`Ctx`].
pub struct Upgrader {
    pub process: Process,
    busy: AtomicBool,
    plan: Mutex<Option<Plan>>,
    /// This binary, hashed once in the background.
    build: Arc<OnceLock<String>>,
    hashing: std::sync::Once,
    /// SIGTERM or Ctrl-C ended this run: a plan made meanwhile is dropped,
    /// so a stop during the preflight or drain stops the daemon.
    stop_requested: AtomicBool,
    #[cfg(unix)]
    restart_holder: AtomicBool,
    /// Whether the agent holder runs this build. `None` until compared.
    #[cfg(unix)]
    holder_update: Mutex<Option<holder_stale::HolderUpdate>>,
    /// The attempt this daemon is preparing (preflight, drain).
    active: Mutex<Option<Plan>>,
}

impl Upgrader {
    pub fn new(process: Process) -> Self {
        let up = Self {
            process,
            busy: AtomicBool::new(false),
            plan: Mutex::new(None),
            build: Arc::new(OnceLock::new()),
            hashing: std::sync::Once::new(),
            stop_requested: AtomicBool::new(false),
            #[cfg(unix)]
            restart_holder: AtomicBool::new(false),
            #[cfg(unix)]
            holder_update: Mutex::new(None),
            active: Mutex::new(None),
        };
        // Hash now: a candidate runs from its staging path, and a pass moves that away.
        up.sha256();
        up
    }

    /// A stop signal arrived; see [`Upgrader::take_plan`].
    pub fn stop_requested(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    #[cfg(unix)]
    pub(crate) fn take_holder_restart(&self) -> bool {
        self.restart_holder.swap(false, Ordering::SeqCst)
            && !self.stop_requested.load(Ordering::SeqCst)
    }

    /// The handover plan, once an upgrade ended the run for one. After a
    /// stop signal the attempt is recorded as aborted and there is none.
    pub fn take_plan(&self, home: &Path) -> Option<Plan> {
        let plan = lock(&self.plan).take();
        let active = lock(&self.active).take();
        if !self.stop_requested.load(Ordering::SeqCst) {
            return plan;
        }
        if let Some(p) = plan.or(active) {
            p.install.discard();
            if history(home)
                .iter()
                .rev()
                .find(|r| r.attempt == p.record.attempt)
                .is_some_and(|r| !r.outcome.finished())
            {
                append(
                    home,
                    &p.record.with(
                        UpgradeOutcome::Aborted,
                        Some("the daemon was stopped during the upgrade".into()),
                    ),
                );
            }
        }
        None
    }

    /// This binary's sha256, hashed in the background from [`Upgrader::new`]
    /// (`None` until that is done).
    pub fn sha256(&self) -> Option<String> {
        self.hashing.call_once(|| {
            let slot = self.build.clone();
            let exe = std::env::current_exe().ok();
            std::thread::spawn(move || {
                if let Some(sha) = exe.and_then(|e| sha256_file(&e).ok()) {
                    let _ = slot.set(sha);
                }
            });
        });
        self.build.get().cloned()
    }
}

/// `daemon.status`'s view: this binary, the one it replaced, and the newest
/// attempt.
pub fn status(
    ctx: &Ctx,
) -> (
    Option<DaemonBuild>,
    Option<DaemonBuild>,
    Option<UpgradeRecord>,
) {
    let sha = ctx.services.get::<Upgrader>().and_then(|u| u.sha256());
    let history = history(&ctx.config.home);
    let last = history.last().cloned();
    let installed_by = sha.as_ref().and_then(|s| {
        history
            .iter()
            .rev()
            .find(|r| r.outcome == UpgradeOutcome::Pass && &r.to.sha256 == s)
    });
    let build = sha.map(|sha256| DaemonBuild {
        label: installed_by.and_then(|r| r.to.label.clone()),
        sha256,
    });
    (build, installed_by.map(|r| r.from.clone()), last)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpgradeParams {
    /// Path, on this host, of the new `paseo` binary, or of a macOS app
    /// bundle holding it. Not needed with `rollback`.
    #[serde(default)]
    pub candidate: Option<String>,
    /// Go back to the build the last pass replaced: the `.previous` copy of
    /// the install path, run through the same trial.
    #[serde(default)]
    pub rollback: bool,
    /// The stable path to replace on a pass. Default: this daemon's binary,
    /// or for a bundle the bundle holding it.
    #[serde(default)]
    pub install: Option<String>,
    /// A name for the candidate in the history, such as its commit.
    #[serde(default)]
    pub label: Option<String>,
    /// Override `[upgrade] trial_secs`.
    #[serde(default)]
    pub trial_secs: Option<u64>,
    /// Skip the sandbox preflight.
    #[serde(default)]
    pub skip_preflight: bool,
    /// Try a candidate an earlier attempt failed.
    #[serde(default)]
    pub force: bool,
    /// The attempt's id (`upg_` and 16 hex digits), chosen by the caller so
    /// it can follow the attempt in the history when the reply is lost:
    /// staging a large binary on a loaded host can outlast the connection.
    /// Default: a new id.
    #[serde(default)]
    pub attempt: Option<String>,
}

/// Whether `id` has the form of an attempt id: `upg_` and 16 hex digits.
pub fn valid_attempt_id(id: &str) -> bool {
    id.strip_prefix("upg_")
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UpgradeStarted {
    pub attempt: String,
    pub record: UpgradeRecord,
}

fn install_for(p: &UpgradeParams, process: &Process) -> ApiResult<Install> {
    let candidate = PathBuf::from(p.candidate.as_deref().unwrap_or_default());
    let meta = std::fs::metadata(&candidate)
        .map_err(|e| ApiError::not_found(format!("{}: {e}", candidate.display())))?;
    let own = process.exe();
    if meta.is_dir() {
        if !candidate.join(BUNDLE_BIN).is_file() {
            return Err(ApiError::bad_request(format!(
                "{} is a directory without {BUNDLE_BIN}",
                candidate.display()
            )));
        }
        let dest = match &p.install {
            Some(d) => PathBuf::from(d),
            None => bundle_of(&own).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "this daemon ({}) does not run from an app bundle; pass install",
                    own.display()
                ))
            })?,
        };
        return Ok(Install::Bundle {
            staged: candidate,
            dest,
        });
    }
    let dest = p.install.as_ref().map_or(own, PathBuf::from);
    Ok(Install::File { dest })
}

/// The `.app` holding `exe`, when it sits at [`BUNDLE_BIN`] in one.
fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let bundle = exe.ancestors().nth(4)?;
    (bundle.join(BUNDLE_BIN) == exe && bundle.extension().is_some_and(|e| e == "app"))
        .then(|| bundle.to_path_buf())
}

fn candidate_path(p: &UpgradeParams) -> PathBuf {
    let c = PathBuf::from(p.candidate.as_deref().unwrap_or_default());
    if c.is_dir() { c.join(BUNDLE_BIN) } else { c }
}

async fn start(ctx: &Ctx, up: &Arc<Upgrader>, mut p: UpgradeParams) -> ApiResult<UpgradeStarted> {
    if cfg!(not(unix)) {
        return Err(ApiError::unavailable("upgrades need a Unix host"));
    }
    if p.rollback {
        // The previous build of the install path (default: this daemon's
        // binary, or the bundle holding it).
        let dest = match &p.install {
            Some(d) => PathBuf::from(d),
            None => bundle_of(&up.process.exe()).unwrap_or_else(|| up.process.exe()),
        };
        let previous = sibling(&dest, ".previous");
        if !previous.exists() {
            return Err(ApiError::not_found(format!(
                "no previous build at {} to roll back to",
                previous.display()
            )));
        }
        p.candidate = Some(previous.display().to_string());
        p.install = Some(dest.display().to_string());
        p.force = true;
    }
    let Some(candidate) = p.candidate.clone() else {
        return Err(ApiError::bad_request("give a candidate, or rollback"));
    };
    if let Some(id) = &p.attempt {
        if !valid_attempt_id(id) {
            return Err(ApiError::bad_request(format!(
                "attempt {id:?} is not an attempt id (upg_ and 16 hex digits)"
            )));
        }
        if history(&ctx.config.home).iter().any(|r| &r.attempt == id) {
            return Err(ApiError::conflict(format!("attempt {id} already exists")));
        }
    }
    if !Path::new(&candidate).is_absolute() {
        return Err(ApiError::bad_request("candidate must be an absolute path"));
    }
    if up.process.sandbox {
        return Err(ApiError::conflict("a sandboxed daemon does not upgrade"));
    }
    let cfg = UpgradeConfig::load(ctx)?;
    // A rollback goes back to the previous build as it ran; only a new
    // build cuts the home over.
    let cutover = !p.rollback && cuts_over(ctx)?;
    if cfg.canary && (crate::holder_attached(ctx) || cutover) {
        // The canary creates an agent; this daemon's agents live in the holder.
        return Err(ApiError::conflict(format!(
            "the upgrade canary cannot run while an agent session holder owns the agents{}; \
             set [upgrade] canary = false",
            if cutover {
                " (`[holder] enabled` cuts this home over during the upgrade)"
            } else {
                ""
            }
        )));
    }
    let install = install_for(&p, &up.process)?;
    let source = candidate_path(&p);
    let to_sha = {
        let s = source.clone();
        tokio::task::spawn_blocking(move || sha256_file(&s))
            .await
            .map_err(internal)?
            .map_err(|e| ApiError::bad_request(format!("{}: {e}", source.display())))?
    };
    let home = ctx.config.home.clone();
    if !p.force
        && let Some(why) = skipped(&home, &to_sha)
    {
        return Err(ApiError::conflict(format!(
            "this candidate failed before ({why}); pass force to try it again"
        )));
    }
    let from_sha = match up.sha256() {
        Some(s) => s,
        None => {
            // The stable path: this process may run from a staging path a pass has moved.
            let exe = up.process.exe();
            tokio::task::spawn_blocking(move || sha256_file(&exe))
                .await
                .map_err(internal)?
                .map_err(internal)?
        }
    };
    if from_sha == to_sha && !p.force {
        return Err(ApiError::conflict(
            "the candidate is the binary this daemon runs; pass force to upgrade anyway",
        ));
    }
    // The history covers a candidate in its trial, which has no attempt of
    // its own in this process.
    if history(&home).last().is_some_and(|r| !r.outcome.finished())
        || up.busy.swap(true, Ordering::SeqCst)
    {
        return Err(ApiError::conflict("an upgrade is already in progress"));
    }
    let from_label = status(ctx).0.and_then(|b| b.label);
    // Stage a plain binary next to its destination (same filesystem, so
    // the pass is a rename), out of reach of the build that wrote it.
    if let Install::File { dest } = &install {
        let staged = install.candidate_exe();
        let (src, dst) = (source.clone(), staged.clone());
        let copied = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let copy = tempfile::NamedTempFile::new_in(parent_dir(&dst))?;
            std::fs::copy(&src, copy.path())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                copy.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o755))?;
            }
            copy.persist(dst)?;
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|result| result);
        if let Err(e) = copied {
            up.busy.store(false, Ordering::SeqCst);
            return Err(ApiError::bad_request(format!(
                "staging the candidate next to {}: {e}",
                dest.display()
            )));
        }
    }
    let attempt = p
        .attempt
        .clone()
        .unwrap_or_else(|| paseo_core::ids::new_id("upg"));
    let record = UpgradeRecord {
        attempt: attempt.clone(),
        outcome: UpgradeOutcome::Preflight,
        started_at: now_ms(),
        ended_at: None,
        reason: None,
        from: DaemonBuild {
            sha256: from_sha,
            label: from_label,
        },
        to: DaemonBuild {
            sha256: to_sha,
            label: p.label.clone(),
        },
        install: install.dest().display().to_string(),
        trial_ends_at: None,
        db_restored: false,
        holder_bump: None,
        holder_refresh: None,
        holder_replaced: None,
        agent_store_restored: false,
        inconclusive: false,
        peers_reachable_before: Vec::new(),
        peers_skipped: Vec::new(),
    };
    append(&home, &record);
    let plan = Plan {
        record: record.clone(),
        install,
        trial_secs: p.trial_secs.unwrap_or(cfg.trial_secs),
        drain_secs: cfg.drain_secs,
        refresh_wait_secs: cfg.refresh_wait_secs,
        peers: Vec::new(),
        skipped_peers: Vec::new(),
        cutover,
        exe: up.process.exe(),
    };
    let (ctx2, up2) = (ctx.clone(), up.clone());
    let skip_preflight = p.skip_preflight;
    let preparing = attempt.clone();
    tokio::spawn(async move {
        if let Err(reason) = prepare(&ctx2, &up2, plan, skip_preflight).await {
            up2.busy.store(false, Ordering::SeqCst);
            tracing::warn!("upgrade: {reason}");
            notify_verdict(&ctx2, &preparing);
        }
    });
    Ok(UpgradeStarted { attempt, record })
}

/// The standby writes the verdict after the old runtime has shut down.
/// Notify from the process that keeps serving, once for this transition.
/// Never replay the last result on an ordinary restart.
pub(crate) fn notify_verdict(ctx: &Ctx, attempt: &str) {
    #[cfg(not(feature = "extras"))]
    let _ = (ctx, attempt);
    #[cfg(feature = "extras")]
    if !ctx.cancel.is_cancelled()
        && let Some(last) = history(&ctx.config.home).pop()
        && last.attempt == attempt
    {
        let title = match last.outcome {
            UpgradeOutcome::Pass => "Paseo host updated",
            UpgradeOutcome::Fail if last.inconclusive => "Paseo host update inconclusive",
            UpgradeOutcome::Fail => "Paseo host update failed",
            UpgradeOutcome::Aborted => "Paseo host update stopped",
            UpgradeOutcome::PreflightFailed => "Paseo host update failed preflight",
            _ => return,
        };
        paseo_extras::notify_upgrade(ctx, title, &last.from.sha256, &last.to.sha256);
    }
}

/// Preflight, drain, then end the run with the plan for the handover.
async fn prepare(ctx: &Ctx, up: &Upgrader, mut plan: Plan, skip: bool) -> Result<(), String> {
    let home = ctx.config.home.clone();
    *lock(&up.active) = Some(plan.clone());
    let exe = plan.install.candidate_exe();
    let preflight = async move {
        tokio::time::timeout(Duration::from_secs(900), preflight::run(ctx, &exe)).await?
    };
    if !skip && let Err(e) = preflight.await {
        let reason = format!("preflight: {e:#}");
        plan.install.discard();
        append(
            &home,
            &plan
                .record
                .with(UpgradeOutcome::PreflightFailed, Some(reason.clone())),
        );
        return Err(reason);
    }
    // Even without the preflight: both the candidate and this daemon, which
    // serves again on a fail, must attach to the running holder, unless the
    // candidate runs holder mode with another protocol (a holder protocol
    // bump: the standby replaces the holder).
    if crate::holder_attached(ctx)
        && let Err(e) = prepare_holder(ctx, &mut plan).await
    {
        let reason = format!("agent holder: {e:#}");
        plan.install.discard();
        append(
            &home,
            &plan
                .record
                .with(UpgradeOutcome::PreflightFailed, Some(reason.clone())),
        );
        return Err(reason);
    }
    // Even without the preflight: a cutover needs a candidate that runs the
    // marked home, and a home the holder can carry.
    if plan.cutover
        && let Err(e) = check_cutover(ctx, &plan.install.candidate_exe()).await
    {
        let reason = format!("agent holder cutover: {e:#}");
        plan.install.discard();
        append(
            &home,
            &plan
                .record
                .with(UpgradeOutcome::PreflightFailed, Some(reason.clone())),
        );
        return Err(reason);
    }
    if ctx.cancel.is_cancelled() {
        plan.install.discard();
        append(
            &home,
            &plan
                .record
                .with(UpgradeOutcome::Aborted, Some("the daemon stopped".into())),
        );
        return Err("the daemon stopped".into());
    }
    // Turns stop starting before the history says so.
    if let Some(agents) = ctx.services.get::<paseo_agents::Agents>() {
        agents.begin_drain();
    }
    plan.record = plan.record.with(UpgradeOutcome::Draining, None);
    append(&home, &plan.record);
    *lock(&up.active) = Some(plan.clone());
    drain(ctx, Duration::from_secs(plan.drain_secs)).await;
    let peer_snapshot = if crate::holder_attached(ctx) {
        // A holder-attached daemon runs no cluster links to compare.
        Ok((Vec::new(), Vec::new()))
    } else {
        match tokio::time::timeout(Duration::from_secs(30), peer_statuses(ctx)).await {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("timed out checking peer reachability before handover".into()),
        }
    };
    let peer_snapshot = if ctx.cancel.is_cancelled() {
        Err("the daemon was stopped during the upgrade".to_string())
    } else {
        peer_snapshot
    };
    let (reachable, skipped) = match peer_snapshot {
        Ok(snapshot) => snapshot,
        Err(reason) => {
            plan.install.discard();
            append(
                &home,
                &plan
                    .record
                    .with(UpgradeOutcome::Aborted, Some(reason.clone())),
            );
            if !ctx.cancel.is_cancelled()
                && let Some(agents) = ctx.services.get::<paseo_agents::Agents>()
            {
                agents.end_drain();
            }
            return Err(reason);
        }
    };
    plan.peers = reachable;
    plan.record.peers_reachable_before = plan.peers.clone();
    plan.skipped_peers = skipped.clone();
    plan.record.peers_skipped = skipped.clone();
    tracing::info!(
        attempt = %plan.record.attempt,
        reachable = ?plan.peers,
        skipped = ?plan.skipped_peers,
        "upgrade peer baseline recorded"
    );
    append(&home, &plan.record);
    *lock(&up.plan) = Some(plan);
    ctx.cancel.cancel();
    Ok(())
}

/// Whether this upgrade cuts the home over to the agent session holder:
/// `[holder] enabled` (read from disk) on a home not cut over yet.
#[cfg(unix)]
fn cuts_over(ctx: &Ctx) -> ApiResult<bool> {
    let home = &ctx.config.home;
    let enabled = crate::HolderConfig::load(home)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?
        .enabled;
    let marked = crate::agent_store_marked(home).map_err(internal)?;
    Ok(enabled && !marked && !crate::holder_attached(ctx))
}

#[cfg(not(unix))]
fn cuts_over(_: &Ctx) -> ApiResult<bool> {
    Ok(false)
}

/// What `paseo daemon holder-capable` prints: this build's holder protocol
/// and whether it reads `[holder] enabled = true`.
#[cfg(unix)]
pub fn holder_capable_line(enabled: bool) -> String {
    format!(
        "holder-capable protocol {} enabled {enabled}",
        paseo_agents::holder::protocol()
    )
}

/// `daemon <cmd>` from the candidate binary on this home, with this
/// daemon's `PASEO*` environment left out. No fixed deadline: a loaded host
/// can take minutes to load a debug binary, so it runs while it makes
/// progress ([`paseo_agents::holder::Patience::HOLDER`]).
#[cfg(unix)]
async fn run_candidate(
    home: &Path,
    candidate: &Path,
    cmd: &str,
) -> anyhow::Result<std::process::Output> {
    run_candidate_with(
        home,
        candidate,
        &[cmd],
        paseo_agents::holder::Patience::HOLDER.limit,
    )
    .await
}

/// [`run_candidate`] with arguments, for a command that may wait idle for up
/// to `limit` (a holder stop's `--wait`): it may run that long with no sign
/// of progress, and never less patiently than a holder probe.
#[cfg(unix)]
async fn run_candidate_with(
    home: &Path,
    candidate: &Path,
    args: &[&str],
    limit: Duration,
) -> anyhow::Result<std::process::Output> {
    use anyhow::Context as _;
    let holder = paseo_agents::holder::Patience::HOLDER;
    let patience = paseo_agents::holder::Patience {
        limit: limit.max(holder.limit),
        stall: limit.max(holder.stall),
    };
    let cmd = args.first().copied().unwrap_or_default();
    let child = tokio::process::Command::new(candidate)
        .arg("daemon")
        .args(args)
        .env_clear()
        .envs(std::env::vars().filter(|(k, _)| !k.starts_with("PASEO")))
        .env("PASEO_RS_HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", candidate.display()))?;
    let what = format!("the candidate's {cmd}");
    paseo_agents::holder::patiently(&what, child.id(), patience, child.wait_with_output())
        .await?
        .with_context(|| format!("run {}", candidate.display()))
}

/// The cutover check before a drain. The home must pass the cutover's
/// fences now (live provider processes aside: this daemon's own run until
/// the drain ends), and the candidate must speak this build's holder
/// protocol and read `[holder] enabled = true`, or it could not serve the
/// home the standby hands it. The cutover itself checks everything again
/// once this daemon has stopped.
#[cfg(unix)]
async fn check_cutover(ctx: &Ctx, candidate: &Path) -> anyhow::Result<()> {
    let home = ctx.config.home.clone();
    tokio::task::spawn_blocking(move || crate::holder_cutover::check(&home)).await??;
    let output = run_candidate(&ctx.config.home, candidate, "holder-capable").await?;
    let expect = holder_capable_line(true);
    let said = String::from_utf8_lossy(&output.stdout);
    anyhow::ensure!(
        output.status.success() && said.trim() == expect,
        "the candidate cannot run this home with the agent session holder ({}; expected {expect:?}, \
         got {:?}): {}",
        output.status,
        said.trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(not(unix))]
async fn check_cutover(_: &Ctx, _: &Path) -> anyhow::Result<()> {
    anyhow::bail!("the agent session holder needs a Unix host")
}

/// Probe the serving holder once. If this daemon cannot reach it, another
/// full handshake timeout cannot tell us anything about the candidate.
#[cfg(unix)]
async fn prepare_holder(ctx: &Ctx, plan: &mut Plan) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let home = &ctx.config.home;
    let probe = crate::holder_fixture::probe_holder(home)
        .await
        .context("this daemon")?;
    let candidate = plan.install.candidate_exe();
    match check_candidate(home, &candidate, probe.protocol).await {
        Ok(()) => {
            plan.record.holder_refresh = holder_refresh(
                ctx,
                &candidate,
                probe.build.as_deref(),
                Duration::from_secs(plan.refresh_wait_secs),
            )
            .await;
        }
        Err(attach) => {
            plan.record.holder_bump =
                Some(holder_bump(ctx, &candidate, probe.protocol, attach).await?);
        }
    }
    Ok(())
}

#[cfg(not(unix))]
async fn prepare_holder(_: &Ctx, _: &mut Plan) -> anyhow::Result<()> {
    anyhow::bail!("this build cannot attach to an agent session holder")
}

#[cfg(unix)]
async fn check_candidate(home: &Path, candidate: &Path, protocol: u32) -> anyhow::Result<()> {
    let output = run_candidate(home, candidate, "holder-probe").await?;
    let expect = format!("{HOLDER_PROBE_OK}{protocol}");
    anyhow::ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == expect,
        "the candidate cannot attach ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// After the candidate passed [`check_candidate`]: a holder refresh when the
/// candidate's holder is another build than the running holder (`running`;
/// `None` when it does not say) and no agent is busy. A build is the holder's
/// code id ([`crate::HOLDER_CODE`]), so a candidate with the same holder code
/// keeps the holder at once, busy agents or not. Otherwise it waits up to
/// `wait` for busy agents to go idle. An agent blocked on a permission or
/// question keeps the holder at once, without the wait. The standby replaces the holder
/// only if it is still idle then; a holder that stays busy is kept until a
/// later upgrade. A candidate that cannot say its build keeps the holder.
#[cfg(unix)]
async fn holder_refresh(
    ctx: &Ctx,
    candidate: &Path,
    running: Option<&str>,
    wait: Duration,
) -> Option<HolderRefresh> {
    let output = run_candidate(&ctx.config.home, candidate, "holder-build")
        .await
        .ok()
        .filter(|o| o.status.success())?;
    let to = String::from_utf8_lossy(&output.stdout)
        .trim()
        .strip_prefix(HOLDER_BUILD)?
        .to_string();
    if running == Some(to.as_str()) {
        tracing::info!(build = to, "upgrade: agent holder kept: same holder code");
        return None;
    }
    let from = running.unwrap_or("unknown");
    // The old daemon serves while this waits: turns finish and new ones may
    // start. Replace the holder only once none is busy.
    let deadline = tokio::time::Instant::now() + wait;
    let mut waiting = false;
    loop {
        let busy =
            match crate::holder_fixture::Front::busy_agents(ctx, &paseo_core::Caller::Internal)
                .await
            {
                Ok(agents) => agents,
                Err(e) => {
                    tracing::info!("upgrade: agent holder kept: list agents: {e}");
                    return None;
                }
            };
        if busy.is_empty() {
            break;
        }
        // Only a person can end a turn that waits on an answer. Waiting for it
        // would delay the upgrade and still keep the holder.
        let blocked: Vec<&str> = busy
            .iter()
            .filter(|a| a.status == paseo_protocol::types::AgentStatus::Blocked)
            .map(|a| a.id.as_str())
            .collect();
        if !blocked.is_empty() {
            tracing::info!(
                from,
                to,
                blocked = blocked.join(", "),
                "upgrade: agent holder kept: another build, but agents wait on a person"
            );
            return None;
        }
        let busy: Vec<String> = busy.into_iter().map(|a| a.id).collect();
        if tokio::time::Instant::now() >= deadline || ctx.cancel.is_cancelled() {
            tracing::info!(
                from,
                to,
                busy = busy.join(", "),
                wait_secs = wait.as_secs(),
                "upgrade: agent holder kept: another build, but agents stayed busy"
            );
            return None;
        }
        if !waiting {
            waiting = true;
            tracing::info!(
                from,
                to,
                busy = busy.join(", "),
                wait_secs = wait.as_secs(),
                "upgrade: agent holder refresh waits for busy agents to go idle"
            );
        }
        tokio::time::sleep(REFRESH_POLL).await;
    }
    let store = ctx.config.home.join(crate::holder_fixture::STORE);
    if let Err(e) = crate::holder_owner::warm_store(&store, &ctx.cancel).await {
        tracing::warn!(
            from,
            to,
            "upgrade: agent holder kept: check its store: {e:#}"
        );
        return None;
    }
    #[cfg(feature = "holder-fixture")]
    refresh_gate(&ctx.config.home).await;
    Some(HolderRefresh {
        from: running.map(String::from),
        to,
    })
}

/// How often [`holder_refresh`] checks for busy agents.
#[cfg(unix)]
const REFRESH_POLL: Duration = Duration::from_secs(1);

/// Test builds: with `upgrade/refresh-gate` present, a refresh decided in
/// preflight writes `upgrade/refresh-gate.reached` and waits until the gate
/// is removed, so a test can start a turn between preflight and the standby.
#[cfg(all(unix, feature = "holder-fixture"))]
async fn refresh_gate(home: &Path) {
    let gate = home.join(DIR).join("refresh-gate");
    if !gate.exists() {
        return;
    }
    let _ = std::fs::write(sibling(&gate, ".reached"), b"");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    while gate.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// After the candidate failed [`check_candidate`] (`attach`): the bump when it
/// is one ([`holder_bump::detect`]), else that failure.
#[cfg(unix)]
async fn holder_bump(
    ctx: &Ctx,
    candidate: &Path,
    protocol: u32,
    attach: anyhow::Error,
) -> anyhow::Result<HolderBump> {
    match holder_bump::detect(&ctx.config.home, candidate, protocol).await {
        Ok(Some(bump)) => {
            tracing::info!(
                from = bump.from,
                to = bump.to,
                "upgrade: holder protocol bump; the standby replaces the agent holder"
            );
            Ok(bump)
        }
        Ok(None) => Err(attach),
        Err(e) => Err(attach.context(format!("holder protocol bump check: {e:#}"))),
    }
}

/// What `paseo daemon holder-probe` prints, followed by the protocol.
pub const HOLDER_PROBE_OK: &str = "holder-probe protocol ";
/// What `paseo daemon holder-build` prints, followed by the build.
pub const HOLDER_BUILD: &str = "holder-build ";

/// Stop starting turns and wait (at most `cap`) for the running ones. A
/// holder-attached daemon has no turns of its own: the holder keeps running
/// its turns and queues, and the next daemon attaches to them.
pub async fn drain(ctx: &Ctx, cap: Duration) {
    let Some(agents) = ctx.services.get::<paseo_agents::Agents>() else {
        if crate::holder_attached(ctx) {
            tracing::info!("upgrade drain: the agent holder keeps its turns running");
        }
        return;
    };
    agents.begin_drain();
    let deadline = tokio::time::Instant::now() + cap;
    loop {
        let busy = agents.busy();
        if busy == 0 {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                busy,
                "upgrade drain: turns still running after {}s; they are interrupted and resume on the next daemon",
                cap.as_secs()
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Other cluster hosts reachable from here now.
pub async fn reachable_peers(ctx: &Ctx) -> Vec<String> {
    peer_statuses(ctx)
        .await
        .map(|(reachable, _)| reachable)
        .unwrap_or_default()
}

/// Snapshot every non-local peer's reachability for the upgrade baseline.
async fn peer_statuses(ctx: &Ctx) -> Result<(Vec<String>, Vec<SkippedPeer>), String> {
    let Ok(list) = ctx
        .call_local(Caller::Internal, "host.list", json!({}), None, None)
        .await
    else {
        return Err("host.list failed while checking cluster peers".into());
    };
    let peers = list.as_array().into_iter().flatten().filter_map(|host| {
        Some((
            host["id"].as_str()?.to_string(),
            host["reachable"] == json!(true),
        ))
    });
    Ok(split_peer_statuses(peers, &ctx.host_id))
}

fn split_peer_statuses(
    peers: impl IntoIterator<Item = (String, bool)>,
    local_id: &str,
) -> (Vec<String>, Vec<SkippedPeer>) {
    let mut reachable = Vec::new();
    let mut skipped = Vec::new();
    for (id, is_reachable) in peers {
        if id == local_id {
            continue;
        }
        if is_reachable {
            reachable.push(id);
        } else {
            skipped.push(SkippedPeer {
                id,
                reason: "not_reachable_before_switch".into(),
            });
        }
    }
    (reachable, skipped)
}

pub fn init(ctx: &Ctx, reg: &mut Registry, process: Process) {
    let up = Arc::new(Upgrader::new(process));
    ctx.services.put(up.clone());
    #[cfg(unix)]
    holder_restart::register(ctx, reg, up.clone());
    #[cfg(unix)]
    holder_stale::watch(ctx, up.clone());
    reg.method(
        "daemon.upgrade.start",
        MethodOpts::client(
            "Switch this host to a new daemon binary: preflight, drain, hand over, trial; \
             installs it on a pass, goes back on a fail (see daemon.status last_upgrade)",
        )
        .permission(Permission::DaemonManage),
        move |req, p: UpgradeParams| {
            let up = up.clone();
            // The RPC observes the result. Disconnecting must not cancel staging
            // after the daemon has claimed the upgrade slot.
            async move {
                let started = tokio::spawn(async move { start(&req.ctx, &up, p).await })
                    .await
                    .map_err(internal)?;
                // Fixture: the reply is lost once the attempt started, as when
                // a stalled host outlasts the caller's connection.
                #[cfg(feature = "holder-fixture")]
                if started.is_ok() && std::env::var_os("PASEO_UPGRADE_FIXTURE_LOSE_REPLY").is_some()
                {
                    return Err(ApiError::unavailable("connection closed (fixture)"));
                }
                started
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canary_providers_come_in_order_with_their_models() {
        let mut cfg = UpgradeConfig::default();
        assert_eq!(
            cfg.canaries(),
            [("claude".to_string(), Some("haiku".to_string()))]
        );
        cfg.canary_provider = "codex".into();
        assert_eq!(cfg.canaries(), [("codex".to_string(), None)]);
        cfg.canary_providers = vec!["codex".into(), "claude".into()];
        cfg.canary_model = Some("gpt-5-mini".into());
        assert_eq!(
            cfg.canaries(),
            [
                ("codex".to_string(), Some("gpt-5-mini".to_string())),
                ("claude".to_string(), Some("haiku".to_string())),
            ]
        );
    }

    #[test]
    fn attempt_ids_are_checked() {
        assert!(valid_attempt_id(&paseo_core::ids::new_id("upg")));
        for bad in [
            "upg_123",
            "agt_0123456789abcdef",
            "upg_0123456789abcdeg",
            "upg_0123456789abcdef0",
        ] {
            assert!(!valid_attempt_id(bad), "{bad}");
        }
    }

    #[test]
    fn history_keeps_the_last_state_and_skips_failed_candidates() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let rec = UpgradeRecord {
            attempt: "upg_1".into(),
            outcome: UpgradeOutcome::Preflight,
            started_at: 1,
            ended_at: None,
            reason: None,
            from: DaemonBuild {
                sha256: "aa".into(),
                label: None,
            },
            to: DaemonBuild {
                sha256: "bb".into(),
                label: Some("abc123".into()),
            },
            install: "/x/paseo".into(),
            trial_ends_at: None,
            db_restored: false,
            holder_bump: None,
            holder_refresh: None,
            holder_replaced: None,
            agent_store_restored: false,
            inconclusive: false,
            peers_reachable_before: vec!["hst_online".into()],
            peers_skipped: vec![SkippedPeer {
                id: "hst_sleeping".into(),
                reason: "not_reachable_before_switch".into(),
            }],
        };
        append(dir.path(), &rec);
        assert_eq!(skipped(dir.path(), "bb"), None);
        append(
            dir.path(),
            &rec.with(UpgradeOutcome::Fail, Some("canary".into())),
        );
        let h = history(dir.path());
        assert_eq!(h.len(), 2);
        assert_eq!(h[1].outcome, UpgradeOutcome::Fail);
        assert!(h[1].ended_at.is_some());
        assert_eq!(h[1].peers_reachable_before, vec!["hst_online"]);
        assert_eq!(h[1].peers_skipped[0].id, "hst_sleeping");
        assert_eq!(h[1].peers_skipped[0].reason, "not_reachable_before_switch");
        assert_eq!(skipped(dir.path(), "bb").as_deref(), Some("upg_1: canary"));
        assert_eq!(skipped(dir.path(), "aa"), None);
        // An inconclusive fail says nothing about the build.
        let mut unsure = rec.with(UpgradeOutcome::Fail, Some("canary inconclusive".into()));
        unsure.attempt = "upg_2".into();
        unsure.to.sha256 = "cc".into();
        unsure.inconclusive = true;
        append(dir.path(), &unsure);
        assert_eq!(skipped(dir.path(), "cc"), None);
        assert!(history(dir.path())[2].inconclusive);
        Ok(())
    }

    #[test]
    fn file_install_keeps_the_previous_binary() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("paseo");
        std::fs::write(&dest, b"old")?;
        let install = Install::File { dest: dest.clone() };
        std::fs::write(install.candidate_exe(), b"new")?;
        install.apply(&sha256_file(&install.candidate_exe())?)?;
        assert_eq!(std::fs::read(&dest)?, b"new");
        assert_eq!(std::fs::read(sibling(&dest, ".previous"))?, b"old");
        assert!(!install.candidate_exe().exists());
        Ok(())
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[test]
    fn bundle_install_moves_the_bundles() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("Paseo RS.app");
        let staged = dir.path().join("stage/Paseo RS.app");
        for (b, body) in [(&dest, "old"), (&staged, "new")] {
            std::fs::create_dir_all(b.join(BUNDLE_BIN).parent().unwrap_or(b))?;
            std::fs::write(b.join(BUNDLE_BIN), body)?;
        }
        assert_eq!(bundle_of(&dest.join(BUNDLE_BIN)), Some(dest.clone()));
        assert_eq!(bundle_of(&dir.path().join("paseo")), None);
        let install = Install::Bundle {
            staged: staged.clone(),
            dest: dest.clone(),
        };
        assert_eq!(install.candidate_exe(), staged.join(BUNDLE_BIN));
        install.apply(&sha256_file(&install.candidate_exe())?)?;
        assert_eq!(std::fs::read(dest.join(BUNDLE_BIN))?, b"new");
        assert_eq!(
            std::fs::read(sibling(&dest, ".previous").join(BUNDLE_BIN))?,
            b"old"
        );
        assert!(!staged.exists());
        Ok(())
    }
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[test]
    fn bundle_rollback_swaps_distinct_builds() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("Paseo RS.app");
        let previous = sibling(&dest, ".previous");
        for (bundle, body) in [(&dest, "bad"), (&previous, "good")] {
            let exe = bundle.join(BUNDLE_BIN);
            std::fs::create_dir_all(exe.parent().expect("bundle binary parent"))?;
            std::fs::write(exe, body)?;
        }
        let install = Install::Bundle {
            staged: previous.clone(),
            dest: dest.clone(),
        };
        let expected = sha256_file(&install.candidate_exe())?;
        assert!(install.apply("wrong sha").is_err());
        assert_eq!(std::fs::read(dest.join(BUNDLE_BIN))?, b"bad");
        assert_eq!(std::fs::read(previous.join(BUNDLE_BIN))?, b"good");

        install.apply(&expected)?;
        assert_eq!(sha256_file(&install.installed_exe())?, expected);
        assert_eq!(std::fs::read(previous.join(BUNDLE_BIN))?, b"bad");
        Ok(())
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    #[test]
    fn bundle_install_restores_both_builds_if_stable_path_fails_verification() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("Paseo RS.app");
        let previous = sibling(&dest, ".previous");
        let staged = dir.path().join("stage/Paseo RS.app");
        for bundle in [&dest, &previous, &staged] {
            std::fs::create_dir_all(
                bundle
                    .join(BUNDLE_BIN)
                    .parent()
                    .expect("bundle binary parent"),
            )?;
        }
        std::fs::write(dest.join(BUNDLE_BIN), b"stable")?;
        std::fs::write(previous.join(BUNDLE_BIN), b"rollback")?;
        std::fs::write(dir.path().join("stage/binary"), b"candidate")?;
        // This resolves at the staging path, but breaks at the stable path.
        std::os::unix::fs::symlink("../../../../binary", staged.join(BUNDLE_BIN))?;
        let install = Install::Bundle { staged, dest };
        let expected = sha256_file(&install.candidate_exe())?;
        assert!(install.apply(&expected).is_err());
        assert_eq!(std::fs::read(install.installed_exe())?, b"stable");
        assert_eq!(std::fs::read(previous.join(BUNDLE_BIN))?, b"rollback");
        assert_eq!(sha256_file(&install.candidate_exe())?, expected);
        Ok(())
    }
}
