//! Self-update (V3 W3): `daemon.update.check`, `daemon.update.apply` and
//! `cluster.update`.
//!
//! **Feed.** `[update] feed` names a JSON manifest ([`Manifest`]); unset (the
//! default) means updates are off. Each release lists, per target
//! ([`target`]), a binary URL (absolute, or relative to the feed), its sha256
//! and an ed25519 signature over [`signed_message`]. The signature binds the
//! version and target, so a valid binary cannot be replayed as another
//! version or for another platform.
//!
//! **Key.** [`RELEASE_PUBLIC_KEY`] is compiled in. It is a placeholder until
//! a real release key exists: with it, `apply` refuses. `[update]
//! public_key` overrides it (tests, private builds). The private key never
//! lives in this repository.
//!
//! **Apply.** Download next to the binary (same filesystem), check sha256
//! and signature, then swap: hard-link the current binary to `<binary>.prev`
//! and rename the new one over it, so the path always holds a whole binary.
//! The reply goes out, then the daemon shuts down as on SIGTERM (agents stop,
//! the pty-holder keeps terminals) and re-execs the new binary with the same
//! arguments, keeping its pid: the desktop app (which launched it detached
//! and watches the pid), systemd and launchd all see the same process. If
//! the exec fails, it exits with [`RESTART_EXIT_CODE`], which systemd
//! (`Restart=on-failure`) and launchd (`KeepAlive`) restart.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, Ctx, Empty, MethodOpts, Registry, internal, lock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The ed25519 public key (base64 of the 32 raw bytes) that signs releases.
///
/// The release workflow can set this at compile time with
/// `PASEO_RS_UPDATE_PUBLIC_KEY`. While it is unset, `apply` refuses unless
/// `[update] public_key` is configured.
pub const RELEASE_PUBLIC_KEY: &str = match option_env!("PASEO_RS_UPDATE_PUBLIC_KEY") {
    None => "PLACEHOLDER",
    Some(key) => key,
};

/// Exit code when the re-exec after an update fails: non-zero, so systemd's
/// `Restart=on-failure` and launchd's `KeepAlive` start the new binary.
/// (`EX_TEMPFAIL`.)
pub const RESTART_EXIT_CODE: i32 = 75;

/// Delay between the `apply` reply and the shutdown, so the reply (and a
/// forwarded one) leaves the socket first.
const RESTART_DELAY: Duration = Duration::from_millis(500);

/// How long `cluster.update` waits for each host to come back on the new
/// version (`[update] rejoin_timeout_ms`).
const REJOIN_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateConfig {
    /// URL of the release manifest. Unset: updates are off.
    feed: Option<String>,
    /// Base64 ed25519 public key that overrides [`RELEASE_PUBLIC_KEY`].
    public_key: Option<String>,
    /// The binary `apply` replaces and restarts into. Default: this
    /// process's executable.
    binary: Option<PathBuf>,
    rejoin_timeout_ms: Option<u64>,
    /// Debug builds: the version to report (read by core, see
    /// `Config::reported_version`).
    #[allow(dead_code)]
    report_version: Option<String>,
}

/// The release feed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Manifest {
    pub releases: Vec<Release>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Release {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Keyed by [`target`], e.g. `aarch64-apple-darwin`, `x86_64-linux`.
    pub targets: std::collections::BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Artifact {
    /// The `paseo` binary itself (not an archive).
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    /// Base64 ed25519 signature over [`signed_message`].
    pub signature: String,
}

/// This host's target key in the manifest: `<arch>-<os>` as Rust names them.
pub fn target() -> String {
    let os = match std::env::consts::OS {
        "macos" => "apple-darwin",
        other => other,
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

/// The bytes a release signature covers.
pub fn signed_message(version: &str, target: &str, sha256_hex: &str) -> Vec<u8> {
    format!("paseo-release\n{version}\n{target}\n{sha256_hex}\n").into_bytes()
}

/// Per-daemon update state, a service on the [`Ctx`].
#[derive(Default)]
pub struct Updater {
    applying: AtomicBool,
    /// Set by a finished `apply`: the binary to re-exec after shutdown.
    restart: Mutex<Option<PathBuf>>,
}

impl Updater {
    /// The binary to restart into, once an update asked for it.
    pub fn take_restart(&self) -> Option<PathBuf> {
        lock(&self.restart).take()
    }
}

#[derive(Serialize, JsonSchema)]
struct CheckResult {
    /// Holder-managed homes require the trial and handback path.
    #[serde(skip_serializing_if = "Option::is_none")]
    can_apply: Option<bool>,
    /// The automatic Mac deploy is already asking for confirmation.
    #[serde(skip_serializing_if = "Option::is_none")]
    countdown_active: Option<bool>,
    /// `[update] feed` is set.
    enabled: bool,
    /// The version this host runs.
    current: String,
    /// This host's target key in the manifest.
    target: String,
    /// The newest version the feed has for this target.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest: Option<String>,
    /// `latest` is newer than `current`.
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
    /// Every version the feed has for this target, newest first.
    versions: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ApplyParams {
    /// A version from the feed (see `daemon.update.check`).
    version: String,
}

#[derive(Serialize, JsonSchema)]
struct ApplyResult {
    from: String,
    to: String,
    /// The replaced binary, kept for a manual rollback.
    previous: String,
    /// The daemon restarts into the new binary right after this reply.
    restarting: bool,
}

#[derive(Deserialize, JsonSchema)]
struct ClusterUpdateParams {
    /// The version every host should end up on.
    version: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct HostOutcome {
    host: String,
    name: String,
    /// The version before (`null` when unknown).
    from: Option<String>,
    /// `current` (already on it), `updated`, `restarting` (this host, which
    /// restarts after the reply), `failed`, or `skipped` (not reached after
    /// an earlier failure).
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct ClusterUpdateResult {
    version: String,
    /// Every host is on `version` (or this host is restarting into it).
    complete: bool,
    /// In the order they were updated.
    hosts: Vec<HostOutcome>,
}

fn config(ctx: &Ctx) -> ApiResult<UpdateConfig> {
    let mut cfg: UpdateConfig = ctx
        .config
        .section("update")
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    if cfg.feed.is_none()
        && let Some(feed) = option_env!("PASEO_RS_UPDATE_FEED")
        && !feed.is_empty()
    {
        cfg.feed = Some(feed.to_owned());
    }
    Ok(cfg)
}

fn feed(cfg: &UpdateConfig) -> ApiResult<&str> {
    cfg.feed.as_deref().ok_or_else(|| {
        ApiError::unavailable("updates are off on this host: set [update] feed in config.toml")
    })
}

fn public_key(cfg: &UpdateConfig) -> ApiResult<Vec<u8>> {
    let key = cfg.public_key.as_deref().unwrap_or(RELEASE_PUBLIC_KEY);
    if key.is_empty() || key == "PLACEHOLDER" {
        return Err(ApiError::unavailable(
            "this build has no release signing key; set [update] public_key",
        ));
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(key.trim())
        .map_err(|e| ApiError::bad_request(format!("[update] public_key: {e}")))?;
    if raw.len() != 32 {
        return Err(ApiError::bad_request(
            "[update] public_key must be 32 bytes of base64 (an ed25519 public key)",
        ));
    }
    Ok(raw)
}

fn http() -> ApiResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(internal)
}

async fn fetch_manifest(feed: &str) -> ApiResult<Manifest> {
    let res = http()?
        .get(feed)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| ApiError::unavailable(format!("release feed {feed}: {e}")))?;
    res.json()
        .await
        .map_err(|e| ApiError::unavailable(format!("release feed {feed}: {e}")))
}

/// Releases with an artifact for `target`, newest first.
fn for_target<'a>(m: &'a Manifest, target: &str) -> Vec<(&'a Release, &'a Artifact)> {
    let mut v: Vec<_> = m
        .releases
        .iter()
        .filter_map(|r| r.targets.get(target).map(|a| (r, a)))
        .collect();
    v.sort_by(|a, b| paseo_core::protocol::version_cmp(&b.0.version, &a.0.version));
    v
}

async fn check(ctx: &Ctx) -> ApiResult<CheckResult> {
    let cfg = config(ctx)?;
    let target = target();
    let mut out = CheckResult {
        countdown_active: Some(
            cfg!(target_os = "macos")
                && std::fs::metadata(ctx.config.home.join("update-countdown"))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|elapsed| elapsed.as_secs() < 15),
        ),
        can_apply: Some(
            !crate::agent_store_marked(&ctx.config.home).map_err(internal)?
                && public_key(&cfg).is_ok()
                && binary_path(&cfg).is_ok(),
        ),
        enabled: cfg.feed.is_some(),
        current: ctx.version.clone(),
        target: target.clone(),
        latest: None,
        available: false,
        notes: None,
        versions: Vec::new(),
    };
    let Some(feed) = cfg.feed.as_deref() else {
        return Ok(out);
    };
    let m = fetch_manifest(feed).await?;
    let rels = for_target(&m, &target);
    if let Some((r, _)) = rels.first() {
        out.latest = Some(r.version.clone());
        out.available = paseo_core::protocol::version_cmp(&r.version, &ctx.version).is_gt();
        out.notes = r.notes.clone();
    }
    out.versions = rels.iter().map(|(r, _)| r.version.clone()).collect();
    Ok(out)
}

/// `<path><suffix>` in the same directory.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Download `url` to `dest`, returning its sha256 (hex).
async fn download(url: &str, dest: &Path) -> ApiResult<String> {
    use tokio::io::AsyncWriteExt;
    let mut res = http()?
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| ApiError::unavailable(format!("download {url}: {e}")))?;
    let mut file = tokio::fs::File::create(dest).await.map_err(internal)?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|e| ApiError::unavailable(format!("download {url}: {e}")))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(internal)?;
    }
    file.sync_all().await.map_err(internal)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Check the download against the manifest and the release key.
fn verify(
    key: &[u8],
    version: &str,
    target: &str,
    art: &Artifact,
    sha256_hex: &str,
) -> ApiResult<()> {
    if !sha256_hex.eq_ignore_ascii_case(art.sha256.trim()) {
        return Err(ApiError::bad_request(format!(
            "sha256 mismatch: the feed says {}, the download is {sha256_hex}",
            art.sha256
        )));
    }
    let sig = base64::engine::general_purpose::STANDARD
        .decode(art.signature.trim())
        .map_err(|e| ApiError::bad_request(format!("signature is not base64: {e}")))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(&signed_message(version, target, sha256_hex), &sig)
        .map_err(|_| {
            ApiError::bad_request(format!(
                "signature check failed for {version} ({target}): not signed by the release key"
            ))
        })
}

/// Swap `new` in at `binary`, keeping the current one as `<binary>.prev`.
/// The rename is atomic, so `binary` is always a whole file.
fn install(binary: &Path, new: &Path) -> std::io::Result<PathBuf> {
    let prev = sibling(binary, ".prev");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(binary).map_or(0o755, |m| m.permissions().mode() & 0o7777);
        std::fs::set_permissions(new, std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    match std::fs::remove_file(&prev) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if std::fs::hard_link(binary, &prev).is_err() {
        std::fs::copy(binary, &prev)?;
    }
    std::fs::rename(new, binary)?;
    if let Some(dir) = binary.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(prev)
}

fn binary_path(cfg: &UpdateConfig) -> ApiResult<PathBuf> {
    match &cfg.binary {
        Some(b) => Ok(b.clone()),
        None => std::env::current_exe().map_err(internal),
    }
}

async fn apply(ctx: &Ctx, upd: &Updater, version: &str) -> ApiResult<ApplyResult> {
    // A restart in place cannot check that the new binary attaches to the
    // agent session holder; `daemon.upgrade.start` probes it first.
    if crate::agent_store_marked(&ctx.config.home).map_err(internal)? {
        return Err(ApiError::conflict(
            "this home's agents run in the agent session holder; \
             use daemon.upgrade.start, which checks the holder before switching",
        ));
    }
    let cfg = config(ctx)?;
    let feed = feed(&cfg)?.to_string();
    let key = public_key(&cfg)?;
    let binary = binary_path(&cfg)?;
    if version == ctx.version {
        return Err(ApiError::conflict(format!(
            "this host already runs {version}"
        )));
    }
    if upd.applying.swap(true, Ordering::SeqCst) {
        return Err(ApiError::conflict(
            "an update is already running on this host",
        ));
    }
    let res = apply_inner(ctx, &feed, &key, &binary, version).await;
    if res.is_err() {
        upd.applying.store(false, Ordering::SeqCst);
        return res;
    }
    // Stays `applying` until the restart: a second apply would race it.
    *lock(&upd.restart) = Some(binary);
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(RESTART_DELAY).await;
        tracing::info!("restarting into the updated binary");
        cancel.cancel();
    });
    res
}

async fn apply_inner(
    ctx: &Ctx,
    feed: &str,
    key: &[u8],
    binary: &Path,
    version: &str,
) -> ApiResult<ApplyResult> {
    let target = target();
    let m = fetch_manifest(feed).await?;
    let (_, art) = for_target(&m, &target)
        .into_iter()
        .find(|(r, _)| r.version == version)
        .ok_or_else(|| ApiError::not_found(format!("the feed has no {version} for {target}")))?;
    let url = reqwest::Url::parse(feed)
        .and_then(|f| f.join(&art.url))
        .map_err(|e| ApiError::bad_request(format!("artifact url {}: {e}", art.url)))?;
    let new = sibling(binary, ".new");
    let checked = async {
        let sha = download(url.as_str(), &new).await?;
        verify(key, version, &target, art, &sha)?;
        let (b, n) = (binary.to_path_buf(), new.clone());
        tokio::task::spawn_blocking(move || install(&b, &n))
            .await
            .map_err(internal)?
            .map_err(|e| ApiError::internal(format!("replace {}: {e}", binary.display())))
    }
    .await;
    let prev = match checked {
        Ok(p) => p,
        Err(e) => {
            let _ = tokio::fs::remove_file(&new).await;
            return Err(e);
        }
    };
    tracing::info!(from = %ctx.version, to = version, binary = %binary.display(), "update installed");
    Ok(ApplyResult {
        from: ctx.version.clone(),
        to: version.to_string(),
        previous: prev.display().to_string(),
        restarting: true,
    })
}

/// One `host.list` entry, the fields `cluster.update` needs.
#[derive(Debug, Clone, Deserialize)]
struct Member {
    id: String,
    name: String,
    reachable: bool,
    #[serde(default)]
    hops: Option<u32>,
    #[serde(default)]
    version: Option<String>,
}

async fn members(ctx: &Ctx) -> ApiResult<Vec<Member>> {
    let v = ctx
        .call_local(
            paseo_core::Caller::Internal,
            "host.list",
            serde_json::Value::Null,
            None,
            None,
        )
        .await?;
    serde_json::from_value(v).map_err(internal)
}

/// Wait until `id` is reachable again and reports `version`.
async fn rejoined(ctx: &Ctx, id: &str, version: &str, limit: Duration) -> ApiResult<()> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if members(ctx)
            .await?
            .iter()
            .any(|m| m.id == id && m.reachable && m.version.as_deref() == Some(version))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ApiError::unavailable(format!(
                "host {id} did not come back on {version} within {}s",
                limit.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn cluster_update(
    ctx: &Ctx,
    caller: &paseo_core::Caller,
    version: &str,
) -> ApiResult<ClusterUpdateResult> {
    let cfg = config(ctx)?;
    let limit = cfg
        .rejoin_timeout_ms
        .map_or(REJOIN_TIMEOUT, Duration::from_millis);
    let mut all = members(ctx).await?;
    if let Some(m) = all.iter().find(|m| !m.reachable) {
        return Err(ApiError::unavailable(format!(
            "host {} ({}) is not reachable; the rollout would leave it behind",
            m.name, m.id
        )));
    }
    // Farthest first, this host last: a host is updated while the path to it
    // still runs the version that reached it, and the coordinator restarts
    // only after the reply.
    all.sort_by(|a, b| {
        let me = |m: &Member| m.id == ctx.host_id;
        me(a)
            .cmp(&me(b))
            .then(b.hops.unwrap_or(0).cmp(&a.hops.unwrap_or(0)))
            .then(a.name.cmp(&b.name))
    });
    let mut hosts = Vec::new();
    let mut failed = false;
    for m in all {
        let outcome = |status: &str, error: Option<String>| HostOutcome {
            host: m.id.clone(),
            name: m.name.clone(),
            from: m.version.clone(),
            status: status.into(),
            error,
        };
        if failed {
            hosts.push(outcome("skipped", None));
            continue;
        }
        if m.version.as_deref() == Some(version) {
            hosts.push(outcome("current", None));
            continue;
        }
        let local = m.id == ctx.host_id;
        let params = serde_json::json!({ "version": version });
        let target = (!local).then_some(m.id.as_str());
        tracing::info!(host = m.id, version, "cluster.update: updating host");
        let r = ctx
            .call(caller, target, "daemon.update.apply", params)
            .await;
        let r = match r {
            Ok(_) if local => Ok("restarting"),
            Ok(_) => rejoined(ctx, &m.id, version, limit)
                .await
                .map(|()| "updated"),
            Err(e) => Err(e),
        };
        match r {
            Ok(s) => hosts.push(outcome(s, None)),
            Err(e) => {
                tracing::warn!(host = m.id, "cluster.update stopped: {}", e.message);
                hosts.push(outcome("failed", Some(e.message)));
                failed = true;
            }
        }
    }
    Ok(ClusterUpdateResult {
        version: version.to_string(),
        complete: !failed,
        hosts,
    })
}

/// Register the update methods and put the [`Updater`] service.
pub fn init(ctx: &Ctx, reg: &mut Registry) {
    ctx.services.put(std::sync::Arc::new(Updater::default()));
    reg.method(
        "daemon.update.check",
        MethodOpts::client("Ask the release feed for newer versions of this host's daemon")
            .permission(Permission::DaemonRead),
        |req, _: Empty| async move { check(&req.ctx).await },
    );
    reg.method(
        "daemon.update.apply",
        MethodOpts::client(
            "Download a release, verify its signature, swap the binary in and restart into it",
        )
        .permission(Permission::DaemonManage),
        |req, p: ApplyParams| async move {
            let upd = req
                .ctx
                .services
                .get::<Updater>()
                .ok_or_else(|| ApiError::internal("no updater"))?;
            apply(&req.ctx, &upd, &p.version).await
        },
    );
    #[cfg(feature = "cluster")]
    reg.method(
        "cluster.update",
        MethodOpts::client(
            "Update every host to a version, one at a time, waiting for each to rejoin; stops at the first failure",
        ).permission(Permission::DaemonManage),
        |req, p: ClusterUpdateParams| async move {
            cluster_update(&req.ctx, &req.caller, &p.version).await
        },
    );
}

/// After the shutdown an update asked for: become `binary` (same pid and
/// arguments). Returns only when that failed, with the exit code that makes
/// a supervisor start it instead.
pub fn restart_into(binary: &Path) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(binary)
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("restart into {}: {err}", binary.display());
    }
    #[cfg(not(unix))]
    let _ = binary;
    RESTART_EXIT_CODE
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::Caller;
    use paseo_core::config::Config;
    use paseo_core::db::Db;
    use ring::signature::KeyPair as _;
    use serde_json::{Value, json};

    struct Feed {
        url: String,
        key: String,
    }

    /// Serve `/manifest.json` and `/bin/<name>` on an ephemeral port; each
    /// artifact is signed with a fresh test key unless `tamper` changes it.
    async fn feed(
        bins: &[(&str, &[u8])],
        tamper: impl Fn(&str, &mut Artifact),
    ) -> anyhow::Result<Feed> {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow::anyhow!("keygen"))?;
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|_| anyhow::anyhow!("key"))?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut releases = Vec::new();
        let mut files = std::collections::HashMap::new();
        for (version, bytes) in bins {
            let sha = hex::encode(Sha256::digest(bytes));
            let mut art = Artifact {
                url: format!("bin/{version}"),
                sha256: sha.clone(),
                signature: b64.encode(pair.sign(&signed_message(version, &target(), &sha))),
            };
            tamper(version, &mut art);
            files.insert(format!("/bin/{version}"), bytes.to_vec());
            releases.push(Release {
                version: (*version).into(),
                notes: None,
                targets: [(target(), art)].into_iter().collect(),
            });
        }
        let manifest = serde_json::to_vec(&Manifest { releases })?;
        files.insert("/manifest.json".into(), manifest);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let files = std::sync::Arc::new(files);
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let files = files.clone();
            async move {
                match files.get(uri.path()) {
                    Some(b) => (axum::http::StatusCode::OK, b.clone()),
                    None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Feed {
            url: format!("{base}/manifest.json"),
            key: b64.encode(pair.public_key().as_ref()),
        })
    }

    async fn daemon(dir: &Path, update: Value) -> anyhow::Result<Ctx> {
        let mut config = Config::load(dir)?;
        config
            .sections
            .insert("update".into(), toml::Value::try_from(update)?);
        let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        init(&ctx, &mut reg);
        ctx.install_registry(reg);
        Ok(ctx)
    }

    async fn call(ctx: &Ctx, method: &str, params: Value) -> ApiResult<Value> {
        let caller = Caller::client("test");
        ctx.call_local(caller, method, params, None, None).await
    }

    #[tokio::test]
    async fn check_and_apply_swap_the_binary_and_ask_for_a_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("paseo");
        std::fs::write(&binary, b"old build")?;
        let f = feed(&[("9.0.0", b"new build"), ("8.0.0", b"older")], |_, _| {}).await?;
        let ctx = daemon(
            dir.path(),
            json!({"feed": f.url, "public_key": f.key, "binary": binary}),
        )
        .await?;

        let c = call(&ctx, "daemon.update.check", Value::Null).await?;
        assert_eq!(c["enabled"], json!(true));
        assert_eq!(c["latest"], json!("9.0.0"));
        assert_eq!(c["available"], json!(true));
        assert_eq!(c["versions"], json!(["9.0.0", "8.0.0"]));

        let r = call(&ctx, "daemon.update.apply", json!({"version": "9.0.0"})).await?;
        assert_eq!(r["to"], json!("9.0.0"));
        assert_eq!(std::fs::read(&binary)?, b"new build");
        assert_eq!(std::fs::read(sibling(&binary, ".prev"))?, b"old build");
        assert!(!sibling(&binary, ".new").exists());
        // A second apply while the first restarts is refused.
        let again = call(&ctx, "daemon.update.apply", json!({"version": "8.0.0"})).await;
        assert_eq!(again.err().map(|e| e.code), Some("conflict".into()));
        tokio::time::timeout(Duration::from_secs(5), ctx.cancel.cancelled()).await?;
        let upd = ctx
            .services
            .get::<Updater>()
            .ok_or_else(|| anyhow::anyhow!("no updater"))?;
        assert_eq!(upd.take_restart(), Some(binary));
        Ok(())
    }

    #[tokio::test]
    async fn a_bad_signature_or_checksum_leaves_the_binary_alone() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("paseo");
        std::fs::write(&binary, b"old build")?;
        let f = feed(
            &[
                ("2.0.0", b"evil"),
                ("3.0.0", b"also evil"),
                ("4.0.0", b"wrong target"),
            ],
            |v, a| match v {
                // Signed by the key, but for other bytes.
                "2.0.0" => a.sha256 = hex::encode(Sha256::digest(b"something else")),
                // Right checksum, signature for another version.
                "3.0.0" => {
                    a.signature = base64::engine::general_purpose::STANDARD.encode([7u8; 64]);
                }
                _ => {}
            },
        )
        .await?;
        // A key that did not sign anything.
        let other = feed(&[], |_, _| {}).await?;
        let ctx = daemon(
            dir.path(),
            json!({"feed": f.url, "public_key": f.key, "binary": binary}),
        )
        .await?;
        for (v, needle) in [
            ("2.0.0", "sha256 mismatch"),
            ("3.0.0", "signature check failed"),
        ] {
            let e = call(&ctx, "daemon.update.apply", json!({"version": v}))
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("{v} applied"))?;
            assert!(e.message.contains(needle), "{v}: {}", e.message);
        }
        let ctx2 = daemon(
            dir.path(),
            json!({"feed": f.url, "public_key": other.key, "binary": binary}),
        )
        .await?;
        let e = call(&ctx2, "daemon.update.apply", json!({"version": "4.0.0"}))
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("applied under the wrong key"))?;
        assert!(
            e.message.contains("signature check failed"),
            "{}",
            e.message
        );
        let missing = call(&ctx, "daemon.update.apply", json!({"version": "5.0.0"})).await;
        assert_eq!(missing.err().map(|e| e.code), Some("not_found".into()));

        assert_eq!(std::fs::read(&binary)?, b"old build");
        assert!(!sibling(&binary, ".prev").exists());
        assert!(!sibling(&binary, ".new").exists());
        assert!(!ctx.cancel.is_cancelled());
        Ok(())
    }

    #[tokio::test]
    async fn updates_are_off_without_a_feed_or_a_real_key() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = daemon(dir.path(), json!({})).await?;
        let c = call(&ctx, "daemon.update.check", Value::Null).await?;
        assert_eq!(c["enabled"], json!(false));
        assert_eq!(c["available"], json!(false));
        let e = call(&ctx, "daemon.update.apply", json!({"version": "1.0.0"})).await;
        assert_eq!(e.err().map(|e| e.code), Some("unavailable".into()));

        // The built-in key is a placeholder until a release key is set.
        let f = feed(&[("1.0.0", b"x")], |_, _| {}).await?;
        let ctx = daemon(dir.path(), json!({"feed": f.url})).await?;
        let e = call(&ctx, "daemon.update.apply", json!({"version": "1.0.0"}))
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("applied without a key"))?;
        assert!(
            e.message.contains("no release signing key"),
            "{}",
            e.message
        );
        Ok(())
    }
}
