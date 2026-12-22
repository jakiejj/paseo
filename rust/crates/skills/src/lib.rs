//! Skills (spec 2.16): Paseo's orchestration skills, installed into the
//! agents' skill roots so every provider can drive other agents through the
//! Paseo MCP tools. Method names: API.md.
//!
//! The catalog is the compiled-in bundle plus `[skills] source`. Nothing is
//! installed until the user picks a selection with `skill.select`; after
//! that every daemon start brings the installed copies up to date.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, Ctx, Empty, MethodOpts, Registry, internal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod catalog;
pub mod disk;

/// `[skills]` config section.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    /// Skill roots to install into (`~` expands). Default: `~/.agents/skills`
    /// (Codex, and other agents reading the shared location), `~/.claude/skills`,
    /// `~/.gemini/config/skills`.
    pub targets: Option<Vec<PathBuf>>,
    /// A directory of extra skills (one subdirectory with a `SKILL.md` each);
    /// a name here replaces the bundled skill of that name. `skill.add`
    /// clones into it. Default: `$PASEO_RS_HOME/skills`.
    pub source: Option<PathBuf>,
}

impl SkillsConfig {
    fn retirement_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.targets();
        // Older TS versions also installed into the dedicated Codex root.
        if self.targets.is_none()
            && let Some(home) = dirs::home_dir()
        {
            roots.push(home.join(".codex/skills"));
        }
        roots
    }

    pub fn targets(&self) -> Vec<PathBuf> {
        let home = dirs::home_dir().unwrap_or_default();
        match &self.targets {
            Some(t) => t.iter().map(|p| expand(&home, p)).collect(),
            None => [".agents/skills", ".claude/skills", ".gemini/config/skills"]
                .iter()
                .map(|p| home.join(p))
                .collect(),
        }
    }
}

fn expand(home: &Path, p: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

/// Which skills the user wants installed. `all` follows the catalog as it grows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Selection {
    All,
    Custom { skills: Vec<String> },
}

impl Selection {
    /// The session holder shares the host database but does not run the skill installer.
    pub async fn load(ctx: &Ctx) -> anyhow::Result<Option<Self>> {
        let raw = ctx.db.kv_get(SELECTION_KEY).await?;
        Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
    }

    pub fn wants(&self, name: &str) -> bool {
        match self {
            Selection::All => true,
            Selection::Custom { skills } => skills.iter().any(|s| s == name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    /// In no target.
    NotInstalled,
    /// Current in every target.
    Installed,
    /// Missing from some target or older than the catalog.
    Outdated,
    /// Some target has a directory of that name that Paseo does not own; it is left alone.
    Conflict,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// From `[skills] source` rather than the bundle.
    pub custom: bool,
    pub selected: bool,
    pub state: SkillState,
    /// A skill Paseo no longer ships ([`RETIRED`]) with a copy still
    /// installed; never selected, removed only with confirmation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retired: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SkillsStatus {
    /// `null` until the user picks one: nothing is installed before that.
    pub selection: Option<Selection>,
    pub targets: Vec<String>,
    pub skills: Vec<SkillInfo>,
    /// Failures from the last apply (one per target and skill); omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct SelectParams {
    #[serde(flatten)]
    selection: Selection,
    /// Only the names confirmed in this save. Never persisted in the selection.
    #[serde(default)]
    confirmed_removals: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct AddParams {
    /// Anything `git clone` accepts (https, ssh, file://).
    url: String,
    /// Subdirectory of the repository holding the skill's `SKILL.md`; default the root.
    #[serde(default)]
    path: Option<String>,
    /// Skill directory name; default the last segment of `path`, else the repository name.
    #[serde(default)]
    name: Option<String>,
}

/// The skills service, kept in `ctx.services` so `start` finds it.
pub struct Skills {
    ctx: Ctx,
    cfg: SkillsConfig,
    /// `[skills] source`, or `$PASEO_RS_HOME/skills`.
    source: PathBuf,
    /// Serializes applies; the filesystem is the shared state.
    lock: tokio::sync::Mutex<()>,
}

const SELECTION_KEY: &str = "skills.selection";

/// TS LEGACY_SKILL_NAMES. Older installs can predate both daemons' manifests.
const RETIRED: &[&str] = &[
    "paseo-chat",
    "paseo-epic",
    "paseo-loop",
    "paseo-orchestrate",
    "paseo-orchestrator",
];

/// Register methods, store the service.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    let cfg: SkillsConfig = ctx.config.section("skills")?;
    let home = dirs::home_dir().unwrap_or_default();
    let source = match &cfg.source {
        Some(p) => expand(&home, p),
        None => ctx.config.home.join("skills"),
    };
    let s = Arc::new(Skills {
        ctx: ctx.clone(),
        cfg,
        source,
        lock: tokio::sync::Mutex::new(()),
    });
    let st = s.clone();
    reg.method(
        "skill.list",
        MethodOpts::client("Installable skills, the selection and each skill's install state")
            .permission(Permission::DaemonRead),
        move |_req, _: Empty| {
            let st = st.clone();
            async move { st.status(Vec::new()).await }
        },
    );
    let st = s.clone();
    reg.method(
        "skill.select",
        MethodOpts::client(
            "Save which skills to install ({mode:\"all\"} or {mode:\"custom\",skills}) and install them; deselected ones are removed",
        ).permission(Permission::DaemonManage),
        move |_req, sel: SelectParams| {
            let st = st.clone();
            async move { st.select(sel).await }
        },
    );
    let st = s.clone();
    reg.method(
        "skill.add",
        MethodOpts::client(
            "Shallow-clone a skill from a git URL into the skills source directory; installed when the selection includes it",
        ).permission(Permission::DaemonManage),
        move |_req, p: AddParams| {
            let st = st.clone();
            async move { st.add(p).await }
        },
    );
    let st = s.clone();
    reg.method(
        "skill.uninstall",
        MethodOpts::client("Remove every skill Paseo installed and clear the selection")
            .permission(Permission::DaemonManage),
        move |_req, _: Empty| {
            let st = st.clone();
            async move { st.uninstall().await }
        },
    );
    ctx.services.put(s);
    Ok(())
}

/// Bring installed skills up to date in the background when a selection is saved.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(s) = ctx.services.get::<Skills>() else {
        tracing::warn!("skills::start called without init");
        return Ok(());
    };
    tokio::spawn(async move {
        match s.selection().await {
            Ok(Some(sel)) => match s.apply(Some(sel)).await {
                // converge logs each failure.
                Ok(_) => {}
                Err(e) => tracing::warn!("skills update: {e}"),
            },
            Ok(None) => {}
            Err(e) => tracing::warn!("skills selection: {e}"),
        }
    });
    Ok(())
}

impl Skills {
    pub async fn selection(&self) -> anyhow::Result<Option<Selection>> {
        Selection::load(&self.ctx).await
    }

    async fn save_selection(&self, sel: Option<&Selection>) -> anyhow::Result<()> {
        match sel {
            Some(sel) => {
                let raw = serde_json::to_string(sel)?;
                self.ctx.db.kv_set(SELECTION_KEY, raw).await
            }
            None => self.ctx.db.kv_delete(SELECTION_KEY).await,
        }
    }

    async fn select(&self, params: SelectParams) -> ApiResult<SkillsStatus> {
        let sel = match params.selection {
            Selection::All => Selection::All,
            Selection::Custom { skills } => {
                let names: BTreeSet<String> = skills.into_iter().map(|s| s.trim().into()).collect();
                let known: BTreeSet<String> =
                    self.catalog().await?.into_iter().map(|s| s.name).collect();
                let unknown: Vec<&String> = names.difference(&known).collect();
                if !unknown.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "unknown skills: {unknown:?}"
                    )));
                }
                Selection::Custom {
                    skills: names.into_iter().collect(),
                }
            }
        };
        let _g = self.lock.lock().await;
        self.save_selection(Some(&sel)).await.map_err(internal)?;
        match &sel {
            Selection::All => tracing::info!("skills selection saved: all"),
            Selection::Custom { skills } => {
                tracing::info!(skills = ?skills, "skills selection saved: custom")
            }
        }
        let errors = self
            .apply_locked(Some(sel), params.confirmed_removals)
            .await?;
        drop(_g);
        self.status(errors).await
    }

    async fn add(&self, p: AddParams) -> ApiResult<SkillsStatus> {
        let url = p.url.trim().to_string();
        if url.is_empty() || url.starts_with('-') {
            return Err(ApiError::bad_request("url is not a git URL"));
        }
        let sub = match p.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(path) => {
                let rel = Path::new(path.trim_matches('/'));
                if !rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    return Err(ApiError::bad_request(
                        "path must stay inside the repository",
                    ));
                }
                Some(rel.to_path_buf())
            }
            None => None,
        };
        let name = match (&p.name, &sub) {
            (Some(n), _) => n.trim().to_string(),
            (None, Some(sub)) => sub
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            // Redacted first: `https://user:token@host` would name it `token@host`.
            (None, None) => repo_name(&redact_userinfo(&url)),
        };
        if !disk::valid_name(&name) {
            return Err(ApiError::bad_request(format!(
                "`{name}` is not a valid skill name; pass `name`"
            )));
        }
        let dest = self.source.join(&name);
        if dest.exists() {
            return Err(ApiError::conflict(format!(
                "{} already exists",
                dest.display()
            )));
        }
        std::fs::create_dir_all(&self.source).map_err(internal)?;
        // Cloned unlocked into a hidden sibling (the catalog skips dot names),
        // then moved into place under the lock.
        let stage = Stage(paseo_core::fsutil::temp_path(&dest));
        let shown = redact_userinfo(&url);
        tracing::info!(skill = %name, url = %shown, path = ?sub, "skill add started");
        let res = match clone_into(&url, &stage.0, sub.as_deref(), CLONE_TIMEOUT).await {
            Ok(skill_dir) => {
                let guard = self.lock.lock().await;
                if dest.exists() {
                    Err(ApiError::conflict(format!(
                        "{} already exists",
                        dest.display()
                    )))
                } else {
                    std::fs::rename(&skill_dir, &dest)
                        .map_err(internal)
                        .map(|()| guard)
                }
            }
            Err(e) => Err(e),
        };
        drop(stage);
        let _g = match res {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(skill = %name, url = %shown, "skill add failed: {}", redact_userinfo(&e.message));
                return Err(e);
            }
        };
        tracing::info!(skill = %name, url = %shown, dest = %dest.display(), "skill added");
        let sel = self.selection().await.map_err(internal)?;
        let errors = if sel.is_some() {
            self.apply_locked(sel, vec![]).await?
        } else {
            vec![]
        };
        drop(_g);
        self.status(errors).await
    }

    async fn uninstall(&self) -> ApiResult<SkillsStatus> {
        let _g = self.lock.lock().await;
        self.save_selection(None).await.map_err(internal)?;
        tracing::info!("skills uninstall: selection cleared");
        let errors = self.apply_locked(None, vec![]).await?;
        drop(_g);
        self.status(errors).await
    }

    /// Converge the targets on `sel` (`None` = nothing installed). Returns per-item failures.
    /// Retired skills' copies are left for the user to confirm removing.
    pub async fn apply(&self, sel: Option<Selection>) -> ApiResult<Vec<String>> {
        let _g = self.lock.lock().await;
        self.apply_locked(sel, vec![]).await
    }

    async fn apply_locked(
        &self,
        sel: Option<Selection>,
        confirmed: Vec<String>,
    ) -> ApiResult<Vec<String>> {
        let roots = self.cfg.retirement_roots();
        let targets = self.cfg.targets();
        let source = Some(self.source.clone());
        tokio::task::spawn_blocking(move || {
            converge(
                &targets,
                source.as_deref(),
                sel.as_ref(),
                &roots,
                &confirmed,
            )
        })
        .await
        .map_err(internal)
    }

    async fn catalog(&self) -> ApiResult<Vec<catalog::Skill>> {
        let source = Some(self.source.clone());
        tokio::task::spawn_blocking(move || catalog::load(source.as_deref()).skills)
            .await
            .map_err(internal)
    }

    pub async fn status(&self, errors: Vec<String>) -> ApiResult<SkillsStatus> {
        let selection = self.selection().await.map_err(internal)?;
        let roots = self.cfg.retirement_roots();
        let targets = self.cfg.targets();
        let source = Some(self.source.clone());
        let sel = selection.clone();
        let skills = tokio::task::spawn_blocking(move || {
            let catalog = catalog::load(source.as_deref()).skills;
            let retired = retired_copies(&roots, &catalog);
            let mut skills: Vec<SkillInfo> = catalog
                .into_iter()
                .map(|s| SkillInfo {
                    state: state(&targets, &s),
                    selected: sel.as_ref().is_some_and(|sel| sel.wants(&s.name)),
                    name: s.name,
                    description: s.description,
                    custom: s.custom,
                    retired: false,
                })
                .collect();
            skills.extend(retired.into_iter().map(|name| SkillInfo {
                name,
                description: String::new(),
                custom: false,
                selected: false,
                state: SkillState::Installed,
                retired: true,
            }));
            skills.sort_by(|a, b| a.name.cmp(&b.name));
            skills
        })
        .await
        .map_err(internal)?;
        Ok(SkillsStatus {
            selection,
            targets: self
                .cfg
                .targets()
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            skills,
            errors,
        })
    }
}

/// `https://host/o/my-skill.git` → `my-skill`.
fn repo_name(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let last = url.rsplit(['/', ':']).next().unwrap_or(url);
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

/// The `git clone` for [`clone_into`]. `GIT_TERMINAL_PROMPT=0` and a null
/// stdin: a URL that needs credentials fails instead of waiting on a prompt.
fn clone_command(url: &str, clone: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(["clone", "--quiet", "--depth", "1", "--"])
        .arg(url)
        .arg(clone)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Removes a staging directory when dropped.
struct Stage(PathBuf);

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `cmd` to completion within `timeout`, capturing its output. git runs
/// in its own process group so a timeout also kills its helpers
/// (`git-remote-https`, ssh), not only git itself.
async fn run_git(
    mut cmd: tokio::process::Command,
    timeout: std::time::Duration,
) -> ApiResult<std::process::Output> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ApiError::unsupported("git is not installed"),
        _ => internal(e),
    })?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(out) => out.map_err(internal),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = pid
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
            Err(ApiError::unavailable("git clone timed out"))
        }
    }
}

/// `scheme://user:token@host/...` → `scheme://***@host/...`, for every URL in
/// `s`. Errors carry git's stderr, which can echo the URL with its credentials.
pub fn redact_userinfo(s: &str) -> String {
    replace_userinfo(s, "***@", true)
}

/// Replaces `user:token@` in every URL in `s` with `mask`.
/// `lenient`: also treat `user:pa/ss@host` as userinfo (see [`userinfo_end`]).
fn replace_userinfo(s: &str, mask: &str, lenient: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // The URL runs to whitespace or a quote.
        let url_end = tail
            .find(|c: char| matches!(c, '\'' | '"' | '<' | '>') || c.is_whitespace())
            .unwrap_or(tail.len());
        // A nested URL in the rest is found by the next iteration.
        rest = match userinfo_end(&tail[..url_end], lenient) {
            Some(at) => {
                out.push_str(mask);
                &tail[at + 1..]
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
}

/// The index of the `@` that ends the userinfo of `url` (scheme already cut
/// off), or `None`. A well-formed authority ends at the first `/`, `?` or
/// `#`. When that authority holds no `@` but has a `user:` prefix, the
/// password itself may hold `/`, `?` or `#` (git and curl accept such URLs
/// unencoded), so with `lenient` the userinfo runs to the last `@` of the
/// URL. That over-masks `https://host:8080/path@v1`, which is harmless in a log.
fn userinfo_end(url: &str, lenient: bool) -> Option<usize> {
    let naive = url.find(['/', '?', '#']).unwrap_or(url.len());
    if let Some(at) = url[..naive].rfind('@') {
        return Some(at);
    }
    if lenient && naive < url.len() && url[..naive].contains(':') {
        return url.rfind('@').filter(|&at| at > naive);
    }
    None
}

/// The remote URL to keep in a clone's `.git/config`: `url` without its
/// userinfo. `None` when that is ambiguous (an `@` past the authority, or
/// the strict and lenient parses disagree), so a credential could be left in
/// it; the remote is then removed.
fn credential_free_remote(url: &str) -> Option<String> {
    let bare = replace_userinfo(url, "", true);
    let after_scheme = bare.split_once("://").map_or("", |(_, r)| r);
    (!after_scheme.contains('@') && bare == replace_userinfo(url, "", false)).then_some(bare)
}

/// `git clone --depth 1` into `clone`. Returns the skill directory: `clone`,
/// or its `sub` directory. It must hold a regular `SKILL.md`.
async fn clone_into(
    url: &str,
    clone: &Path,
    sub: Option<&Path>,
    timeout: std::time::Duration,
) -> ApiResult<PathBuf> {
    let out = run_git(clone_command(url, clone), timeout).await?;
    if !out.status.success() {
        let stderr = redact_userinfo(String::from_utf8_lossy(&out.stderr).trim());
        tracing::warn!("git clone {} failed: {stderr}", redact_userinfo(url));
        return Err(ApiError::bad_request(format!("git clone failed: {stderr}")));
    }
    // git stores the clone URL in `.git/config`; keep the credentials out of
    // it. A URL whose userinfo cannot be told apart from its path loses the
    // remote altogether: nothing fetches from it later.
    let remote = credential_free_remote(url);
    if remote.as_deref() != Some(url) {
        let mut git = tokio::process::Command::new("git");
        git.arg("-C").arg(clone);
        match &remote {
            Some(bare) => git.args(["remote", "set-url", "origin", bare]),
            None => git.args(["remote", "remove", "origin"]),
        };
        git.stdin(std::process::Stdio::null());
        if !run_git(git, timeout).await?.status.success() {
            return Err(ApiError::internal(
                "could not strip credentials from the clone's remote",
            ));
        }
    }
    let dir = match sub {
        Some(sub) => {
            let from = clone.join(sub);
            let real = std::fs::canonicalize(&from).map_err(|_| {
                ApiError::bad_request(format!("{} is not in the repository", sub.display()))
            })?;
            let root = std::fs::canonicalize(clone).map_err(internal)?;
            if !real.starts_with(&root) || !real.is_dir() {
                return Err(ApiError::bad_request(format!(
                    "{} is not a directory in the repository",
                    sub.display()
                )));
            }
            real
        }
        None => clone.to_path_buf(),
    };
    match catalog::skill_md_is_file(&dir) {
        Ok(true) => Ok(dir),
        Ok(false) => Err(ApiError::bad_request("no SKILL.md in the cloned skill")),
        Err(e) => Err(ApiError::bad_request(format!("cloned skill: {e}"))),
    }
}

/// [`RETIRED`] names outside the current catalog.
fn retired_names<'a>(catalog: &'a [catalog::Skill]) -> impl Iterator<Item = &'static str> + 'a {
    RETIRED
        .iter()
        .copied()
        .filter(|name| !catalog.iter().any(|s| s.name == *name))
}

fn retired_copies(targets: &[PathBuf], catalog: &[catalog::Skill]) -> Vec<String> {
    retired_names(catalog)
        .filter(|name| {
            targets
                .iter()
                .any(|root| root.join(name).symlink_metadata().is_ok_and(|m| m.is_dir()))
        })
        .map(String::from)
        .collect()
}

// An explicit deletion of a retired name covers the whole directory, including
// unmanifested TS copies. Never use caller-provided names as paths.
fn remove_confirmed(
    roots: &[PathBuf],
    catalog: &[catalog::Skill],
    confirmed: &[String],
    errors: &mut Vec<String>,
) {
    for name in retired_names(catalog).filter(|name| confirmed.iter().any(|s| s.as_str() == *name))
    {
        for root in roots {
            let dir = root.join(name);
            if dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                && let Err(e) = std::fs::remove_dir_all(&dir)
            {
                errors.push(format!("{}: removing {name}: {e}", root.display()));
            }
        }
    }
}

fn state(targets: &[PathBuf], skill: &catalog::Skill) -> SkillState {
    let (mut present, mut current) = (0, 0);
    for root in targets {
        match disk::inspect(root, &skill.name) {
            Ok(disk::Disk::Missing) => {}
            Ok(disk::Disk::Managed(_)) => {
                present += 1;
                if disk::matches(root, skill) {
                    current += 1;
                }
            }
            Ok(disk::Disk::Foreign) | Err(_) => return SkillState::Conflict,
        }
    }
    if present == 0 {
        SkillState::NotInstalled
    } else if current == targets.len() {
        SkillState::Installed
    } else {
        SkillState::Outdated
    }
}

/// Install every selected catalog skill into every target and remove Paseo's
/// copies of everything else (deselected, or dropped from the catalog).
/// When part of the catalog could not be read nothing is removed: a skill
/// missing from a partial catalog has not been dropped. Retired names require separate confirmation.
fn converge(
    targets: &[PathBuf],
    source: Option<&Path>,
    sel: Option<&Selection>,
    retirement_roots: &[PathBuf],
    confirmed: &[String],
) -> Vec<String> {
    let catalog = catalog::load(source);
    let mut errors = Vec::new();
    if !catalog.complete {
        errors.push(format!(
            "{}: some skills could not be read; nothing was removed",
            source.map(|s| s.display().to_string()).unwrap_or_default()
        ));
    }
    let retired: BTreeSet<_> = retired_names(&catalog.skills).collect();
    let wanted: Vec<&catalog::Skill> = catalog
        .skills
        .iter()
        .filter(|s| sel.is_some_and(|sel| sel.wants(&s.name)))
        .collect();
    for root in targets {
        let keep: BTreeSet<&str> = wanted.iter().map(|s| s.name.as_str()).collect();
        for skill in &wanted {
            match disk::install(root, skill) {
                Ok(disk::Installed::Done { changed, kept }) => {
                    if changed {
                        tracing::info!(skill = %skill.name, target = %root.display(), "skill installed");
                    }
                    for rel in kept {
                        errors.push(format!(
                            "{}: {}: {rel} was edited; kept your copy",
                            root.display(),
                            skill.name
                        ));
                    }
                }
                Ok(disk::Installed::Foreign) => errors.push(format!(
                    "{}: {} exists and is not Paseo's; left alone",
                    root.display(),
                    skill.name
                )),
                Err(e) => errors.push(format!("{}: {}: {e}", root.display(), skill.name)),
            }
        }
        if !catalog.complete {
            continue;
        }
        match disk::managed_names(root) {
            Ok(names) => {
                for name in names
                    .iter()
                    .filter(|n| !keep.contains(n.as_str()) && !retired.contains(n.as_str()))
                {
                    match disk::remove(root, name) {
                        Ok(()) => {
                            tracing::info!(skill = %name, target = %root.display(), "skill removed")
                        }
                        Err(e) => errors.push(format!("{}: removing {name}: {e}", root.display())),
                    }
                }
            }
            Err(e) => errors.push(format!("{}: {e}", root.display())),
        }
    }
    if catalog.complete && !confirmed.is_empty() {
        remove_confirmed(retirement_roots, &catalog.skills, confirmed, &mut errors);
    }
    for e in &errors {
        tracing::warn!("skills: {e}");
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_targets_are_the_agents_skill_roots() {
        let home = dirs::home_dir().unwrap_or_default();
        assert_eq!(
            SkillsConfig::default().targets(),
            vec![
                home.join(".agents/skills"),
                home.join(".claude/skills"),
                home.join(".gemini/config/skills"),
            ]
        );
        // Configured targets replace the defaults; `~` expands.
        let cfg = SkillsConfig {
            targets: Some(vec![PathBuf::from("~/x"), PathBuf::from("/abs")]),
            source: None,
        };
        assert_eq!(cfg.targets(), vec![home.join("x"), PathBuf::from("/abs")]);
    }

    #[test]
    fn redacts_userinfo_from_every_url() {
        assert_eq!(
            redact_userinfo(
                "fatal: unable to access 'https://bob:ghp_s3cret@github.com/o/r.git/': 403"
            ),
            "fatal: unable to access 'https://***@github.com/o/r.git/': 403"
        );
        assert_eq!(
            redact_userinfo("a http://tok@h:8080?x b ssh://u:p@h2/p c"),
            "a http://***@h:8080?x b ssh://***@h2/p c"
        );
        // No userinfo: unchanged.
        for s in [
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "plain",
            "",
        ] {
            assert_eq!(redact_userinfo(s), s);
        }
        // An `@` in the path is not userinfo.
        assert_eq!(redact_userinfo("https://h/o/r@v1"), "https://h/o/r@v1");
        assert_eq!(
            replace_userinfo("https://u:tok@github.com/o/r.git", "", true),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            repo_name(&redact_userinfo("https://u:tok@github.com")),
            "***@github.com"
        );
    }

    #[test]
    fn clone_never_prompts_for_credentials() {
        let cmd = clone_command("https://example.com/r.git", Path::new("/tmp/x"));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("GIT_TERMINAL_PROMPT"),
                Some(std::ffi::OsStr::new("0"))
            )),
            "{envs:?}"
        );
    }

    #[test]
    fn redacts_passwords_holding_url_delimiters() {
        for (url, want) in [
            ("https://u:a/b@host/x", "https://***@host/x"),
            ("https://u:a?b@host/x", "https://***@host/x"),
            ("https://u:a#b@host", "https://***@host"),
            ("https://u:a/b@c@host/x y", "https://***@host/x y"),
            (
                "see 'https://u:p/q@h/r' and http://t:s?x@h2",
                "see 'https://***@h/r' and http://***@h2",
            ),
        ] {
            assert_eq!(redact_userinfo(url), want, "{url}");
        }
        // Nested URLs are still found.
        assert_eq!(
            redact_userinfo("https://h/?next=https://u:p@h2/x"),
            "https://h/?next=https://***@h2/x"
        );
    }

    #[test]
    fn clone_remote_never_keeps_a_credential() {
        let remote = |u: &str| credential_free_remote(u);
        assert_eq!(
            remote("https://github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(
            remote("https://u:tok@github.com/o/r.git").as_deref(),
            Some("https://github.com/o/r.git")
        );
        assert_eq!(remote("ssh://git@h/o/r").as_deref(), Some("ssh://h/o/r"));
        assert_eq!(
            remote("git@github.com:o/r.git").as_deref(),
            Some("git@github.com:o/r.git")
        );
        // Ambiguous: the remote is dropped rather than risk keeping a secret.
        for u in [
            "https://u:a/b@host/x",
            "https://u:a?b@host",
            "https://tok/en@host/x",
            "https://h:8080/o/r@v1",
        ] {
            assert_eq!(remote(u), None, "{u}");
        }
    }

    /// A one-commit repository at `dir`; `setup` fills the work tree first.
    fn git_repo(
        dir: &Path,
        setup: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        setup(dir)?;
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "x",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()?
                .success();
            anyhow::ensure!(ok, "git {args:?}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_refuses_a_symlinked_skill_md() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "---\ndescription: host file\n---\n")?;
        git_repo(&repo, |r| {
            std::os::unix::fs::symlink(&outside, r.join("SKILL.md"))
        })?;
        let url = format!("file://{}", repo.display());
        let err = clone_into(&url, &dir.path().join("c"), None, CLONE_TIMEOUT)
            .await
            .expect_err("symlinked SKILL.md accepted");
        assert!(err.message.contains("symlink"), "{}", err.message);
        Ok(())
    }

    #[tokio::test]
    async fn missing_git_says_so() {
        let cmd = tokio::process::Command::new("paseo-test-no-such-git");
        let err = run_git(cmd, CLONE_TIMEOUT).await.expect_err("spawned");
        assert_eq!(err.code, ApiError::unsupported("").code);
        assert_eq!(err.message, "git is not installed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pidfile = dir.path().join("pid");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 60 & echo $! > {}; wait", pidfile.display()));
        let err = run_git(cmd, std::time::Duration::from_millis(500))
            .await
            .expect_err("finished");
        assert_eq!(err.code, ApiError::unavailable("").code);
        assert!(err.message.contains("timed out"), "{}", err.message);
        let pid: i32 = std::fs::read_to_string(&pidfile)?.trim().parse()?;
        let pid = rustix::process::Pid::from_raw(pid).expect("pid");
        // The orphaned helper is reaped by init once killed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rustix::process::test_kill_process(pid).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "helper outlived the timeout"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_clones_without_holding_the_lock() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home)?;
        let ctx = Ctx::open(paseo_core::config::Config::load(&home)?)?;
        let source = dir.path().join("src");
        let skills = Arc::new(Skills {
            ctx,
            cfg: SkillsConfig {
                targets: Some(vec![dir.path().join("t")]),
                source: None,
            },
            source: source.clone(),
            lock: tokio::sync::Mutex::new(()),
        });
        let repo = dir.path().join("demo");
        git_repo(&repo, |r| std::fs::write(r.join("SKILL.md"), "x"))?;

        let held = skills.lock.lock().await;
        let s = skills.clone();
        let url = format!("file://{}", repo.display());
        let task = tokio::spawn(async move {
            s.add(AddParams {
                url,
                path: None,
                name: None,
            })
            .await
        });
        // The clone completes into a staging dir while someone else holds the lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let staged = std::fs::read_dir(&source)
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| {
                    e.file_name().to_string_lossy().starts_with('.')
                        && e.path().join("SKILL.md").is_file()
                });
            if staged {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "clone waited for the lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!source.join("demo").exists());
        drop(held);
        let status = task.await?.map_err(|e| anyhow::anyhow!(e.message))?;
        assert!(status.skills.iter().any(|s| s.name == "demo" && s.custom));
        assert!(source.join("demo/SKILL.md").is_file());
        let left: Vec<_> = std::fs::read_dir(&source)?
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("demo")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn partial_catalog_never_removes_installed_skills() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let targets = vec![dir.path().join("t1"), dir.path().join("t2")];
        for n in ["good", "many", "locked"] {
            std::fs::create_dir_all(src.join(n))?;
            std::fs::write(
                src.join(n).join("SKILL.md"),
                format!("---\ndescription: {n}\n---\n"),
            )?;
        }
        let sel = Selection::All;
        let errors = converge(&targets, Some(&src), Some(&sel), &[], &[]);
        assert!(errors.is_empty(), "{errors:?}");
        for t in &targets {
            for n in ["good", "many", "locked", "paseo"] {
                assert!(t.join(n).join("SKILL.md").is_file(), "{n}");
            }
        }

        // One skill grows past the file cap, another becomes unreadable.
        for i in 0..1000 {
            std::fs::write(src.join(format!("many/f{i}")), "")?;
        }
        let locked = src.join("locked/SKILL.md");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
        let errors = converge(&targets, Some(&src), Some(&sel), &[], &[]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644))?;
        assert!(!errors.is_empty());
        for t in &targets {
            for n in ["good", "many", "locked", "paseo"] {
                assert!(
                    t.join(n).join("SKILL.md").is_file(),
                    "{n} removed from {}",
                    t.display()
                );
            }
        }

        // Once the catalog reads whole again, deselected skills do go.
        std::fs::remove_dir_all(src.join("many"))?;
        let errors = converge(&targets, Some(&src), Some(&sel), &[], &[]);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!targets[0].join("many").exists());
        assert!(targets[0].join("locked/SKILL.md").is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_fails_only_that_skill() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let targets = vec![dir.path().join("t")];
        for n in ["good", "bad"] {
            std::fs::create_dir_all(src.join(n))?;
            std::fs::write(src.join(n).join("SKILL.md"), "x")?;
        }
        let refs = src.join("bad/refs.md");
        std::fs::write(&refs, "r")?;
        std::fs::set_permissions(&refs, std::fs::Permissions::from_mode(0o000))?;
        let errors = converge(&targets, Some(&src), Some(&Selection::All), &[], &[]);
        std::fs::set_permissions(&refs, std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("bad"), "{errors:?}");
        assert!(targets[0].join("good/SKILL.md").is_file());
        assert!(!targets[0].join("bad").exists());
        Ok(())
    }

    /// A catalog skill that reuses a retired name is an ordinary skill.
    #[test]
    fn a_catalog_skill_is_never_retired() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("paseo-loop"))?;
        std::fs::write(src.join("paseo-loop/SKILL.md"), "mine")?;
        let catalog = catalog::load(Some(&src)).skills;
        assert!(retired_names(&catalog).all(|n| n != "paseo-loop"));
        assert!(retired_names(&catalog).any(|n| n == "paseo-epic"));
        Ok(())
    }
}
