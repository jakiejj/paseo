//! Workspace caches (docs/workspace-caches.md): which build caches a new
//! workspace clones from the main checkout, and the clone step itself.
//!
//! Rules come in layers (built-in, user config, project `paseo.json`),
//! merged by name. The clone step runs after populate and reuses its
//! copy-on-write cloner. A skipped cache never fails the create.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use paseo_core::config::Config;
use paseo_protocol::types::{CacheStatus, WorkspaceCache};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::populate::{self, Cloner};

/// The shipped rules, the first layer.
const BUILTIN: &str = include_str!("caches/default-rules.toml");
/// The table name in the user config (`[workspace_caches]`), and the key in `paseo.json`.
pub const CONFIG_SECTION: &str = "workspace_caches";
/// The `paseo.json` key for the project layer.
pub const PROJECT_KEY: &str = "workspaceCaches";
const DEFAULT_BUDGET_MS: u64 = 5_000;
/// Detection stops at this depth and entry count. Deeper or bigger trees are not searched.
const MAX_DEPTH: usize = 8;
const MAX_ENTRIES: usize = 100_000;

/// Where a rule's setting came from. Later layers win.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Builtin,
    User,
    Project,
}

/// `when` takes one glob or a list.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

/// One `[workspace_caches]` table as written in a layer. Every field is
/// optional so a later layer names only what it changes.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CachesFile {
    pub enabled: Option<bool>,
    #[serde(alias = "budgetMs")]
    pub budget_ms: Option<u64>,
    #[serde(default)]
    pub rules: Vec<RuleFile>,
}

/// One `[[workspace_caches.rules]]` entry.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RuleFile {
    pub name: String,
    pub when: Option<OneOrMany>,
    pub path: Option<String>,
    pub keys: Option<Vec<String>>,
    pub busy: Option<String>,
    pub enabled: Option<bool>,
}

/// A merged rule, ready to detect and clone.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Rule {
    pub name: String,
    pub when: Vec<String>,
    pub path: String,
    pub keys: Vec<String>,
    pub busy: Option<String>,
    pub enabled: bool,
    /// The last layer that set any field of this rule.
    pub source: Layer,
}

/// The merged settings for one create (or for `workspace.cache_rules`).
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Effective {
    pub enabled: bool,
    pub budget_ms: u64,
    pub rules: Vec<Rule>,
}

/// `workspace.cache_rules` params.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RulesParams {
    /// Include this project's `paseo.json` layer.
    #[serde(default)]
    pub project_id: Option<String>,
}

#[derive(Default)]
struct Partial {
    when: Option<Vec<String>>,
    path: Option<String>,
    keys: Option<Vec<String>>,
    busy: Option<String>,
    enabled: Option<bool>,
    source: Option<Layer>,
}

/// The built-in layer. The shipped file parses; a test keeps it that way.
pub fn builtin() -> CachesFile {
    toml::from_str(BUILTIN).expect("built-in workspace cache rules parse")
}

/// The user layer, from `[workspace_caches]` in the daemon config. A bad
/// table is logged and ignored, so it can't fail a create.
pub fn user_layer(cfg: &Config) -> CachesFile {
    cfg.section::<CachesFile>(CONFIG_SECTION)
        .unwrap_or_else(|e| {
            tracing::warn!("workspace caches: {e:#}; user layer ignored");
            CachesFile::default()
        })
}

/// The project layer: the `workspaceCaches` key of the repo's `paseo.json`.
/// Not gated by `project.trust`: it runs no commands and only names folders.
/// A missing file or key is no layer; an unreadable one is logged and ignored.
pub fn project_layer(project: &Path) -> CachesFile {
    let path = project.join("paseo.json");
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return CachesFile::default(),
        Err(e) => {
            tracing::warn!(
                "workspace caches: {}: {e}; project layer ignored",
                path.display()
            );
            return CachesFile::default();
        }
    };
    // Editors on Windows may start the file with a UTF-8 byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let doc: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "workspace caches: {}: {e}; project layer ignored",
                path.display()
            );
            return CachesFile::default();
        }
    };
    match doc.get(PROJECT_KEY).cloned() {
        None => CachesFile::default(),
        Some(v) => serde_json::from_value(v).unwrap_or_else(|e| {
            tracing::warn!(
                "workspace caches: {}: {e}; project layer ignored",
                path.display()
            );
            CachesFile::default()
        }),
    }
}

/// Merge the built-in, user and project layers for `project` (none for a
/// create that has no project path).
pub fn resolve(cfg: &Config, project: Option<&Path>) -> Effective {
    let project = project.map(project_layer).unwrap_or_default();
    merge(&[
        (Layer::Builtin, builtin()),
        (Layer::User, user_layer(cfg)),
        (Layer::Project, project),
    ])
}

/// Merge layers in order; a later layer's set field wins. A rule new to the
/// merge needs `when` and `path`. A rule that doesn't validate is logged and
/// dropped.
pub fn merge(layers: &[(Layer, CachesFile)]) -> Effective {
    let mut enabled = true;
    let mut budget_ms = DEFAULT_BUDGET_MS;
    let mut order: Vec<String> = Vec::new();
    let mut parts: BTreeMap<String, Partial> = BTreeMap::new();
    for (layer, file) in layers {
        if let Some(e) = file.enabled {
            enabled = e;
        }
        if let Some(b) = file.budget_ms {
            budget_ms = b;
        }
        for r in &file.rules {
            if !parts.contains_key(&r.name) {
                order.push(r.name.clone());
            }
            let p = parts.entry(r.name.clone()).or_default();
            if let Some(w) = &r.when {
                p.when = Some(w.clone().into_vec());
            }
            if let Some(v) = &r.path {
                p.path = Some(v.clone());
            }
            if let Some(v) = &r.keys {
                p.keys = Some(v.clone());
            }
            if let Some(v) = &r.busy {
                p.busy = Some(v.clone());
            }
            if let Some(v) = r.enabled {
                p.enabled = Some(v);
            }
            p.source = Some(*layer);
        }
    }
    let rules = order
        .iter()
        .filter_map(|name| finish(name, &parts[name]))
        .collect();
    Effective {
        enabled,
        budget_ms,
        rules,
    }
}

fn finish(name: &str, p: &Partial) -> Option<Rule> {
    let drop = |why: &str| {
        tracing::warn!("workspace cache rule {name}: {why}; dropped");
        None
    };
    let when = match &p.when {
        Some(w) if !w.is_empty() => w.clone(),
        _ => return drop("no `when`"),
    };
    if when.iter().any(|w| Glob::new(&glob_pattern(w)).is_err()) {
        return drop("bad `when` glob");
    }
    let Some(path) = p.path.as_deref().and_then(rel_path) else {
        return drop("`path` must be a relative folder inside the workspace");
    };
    let keys = match p
        .keys
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|k| match k.trim().trim_end_matches('/').strip_suffix('?') {
            Some(key) => rel_path(key).map(|k| format!("{k}?")),
            None => rel_path(k),
        })
        .collect::<Option<Vec<_>>>()
    {
        Some(k) => k,
        None => return drop("`keys` must be relative paths inside the workspace"),
    };
    let busy = match &p.busy {
        None => None,
        Some(b) => match rel_path(b) {
            Some(b) => Some(b),
            None => return drop("`busy` must be a relative path inside the workspace"),
        },
    };
    Some(Rule {
        name: name.to_string(),
        when,
        path,
        keys,
        busy,
        enabled: p.enabled.unwrap_or(true),
        source: p.source?,
    })
}

/// A relative path with only normal components, trailing `/` trimmed.
fn rel_path(s: &str) -> Option<String> {
    let s = s.trim().trim_end_matches('/');
    let p = Path::new(s);
    let ok = !s.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
    ok.then(|| s.to_string())
}

/// A bare name matches at any depth; a pattern with `/` is used as written.
fn glob_pattern(w: &str) -> String {
    if w.contains('/') {
        w.to_string()
    } else {
        format!("**/{w}")
    }
}

// ---------------------------------------------------------------- detection

/// One place a rule applies. `dir` is relative to the donor root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Trigger {
    rule: usize,
    dir: PathBuf,
}

/// Walk the donor tree once and find each enabled rule's triggers. The walk
/// skips `.jj`, `.git`, and any directory named as a rule's cache (a cache is
/// never searched for triggers), and stops at [`MAX_DEPTH`] / [`MAX_ENTRIES`].
fn detect(donor: &Path, rules: &[Rule]) -> Vec<Trigger> {
    let matchers: Vec<(usize, GlobSet)> = rules
        .iter()
        .enumerate()
        .filter(|(_, r)| r.enabled)
        .filter_map(|(i, r)| {
            let mut b = GlobSetBuilder::new();
            for w in &r.when {
                b.add(Glob::new(&glob_pattern(w)).ok()?);
            }
            b.build().ok().map(|s| (i, s))
        })
        .collect();
    let skip: Vec<OsString> = rules
        .iter()
        .filter_map(|r| Path::new(&r.path).file_name().map(OsString::from))
        .collect();
    let walk = WalkBuilder::new(donor)
        .standard_filters(false)
        .hidden(false)
        .max_depth(Some(MAX_DEPTH))
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            let name = e.file_name();
            !(is_dir
                && (matches!(name.to_str(), Some(".jj" | ".git"))
                    || skip.iter().any(|s| s == name)))
        })
        .build();

    let mut found = Vec::new();
    for (n, entry) in walk.enumerate() {
        if n >= MAX_ENTRIES {
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(donor) else {
            continue;
        };
        let dir = rel.parent().unwrap_or(Path::new("")).to_path_buf();
        for (i, set) in &matchers {
            if set.is_match(rel) {
                found.push(Trigger {
                    rule: *i,
                    dir: dir.clone(),
                });
            }
        }
    }
    found.sort();
    found.dedup();
    // One cache folder, one clone: the lowest rule index (the earlier layer's rule) wins.
    let mut seen = HashSet::new();
    found.retain(|t| seen.insert(t.dir.join(&rules[t.rule].path)));
    found
}

// ---------------------------------------------------------------- cloning

/// What the clone step needs, shared by every cache of one create.
struct Step<'a> {
    donor: &'a Path,
    dest: &'a Path,
    platform: Option<Cloner>,
    started: Instant,
    budget: Duration,
    creating: bool,
}

/// Detect the caches for a new workspace at `dest` cloned from `donor`, and
/// clone the ones that qualify. Returns one report per trigger, in detection
/// order. Blocking: call from `spawn_blocking`.
pub fn run(
    donor: &Path,
    dest: &Path,
    rules: &[Rule],
    budget: Duration,
    platform: Option<Cloner>,
    creating: bool,
) -> Vec<WorkspaceCache> {
    let step = Step {
        donor,
        dest,
        platform,
        started: Instant::now(),
        creating,
        budget,
    };
    let triggers = detect(donor, rules);
    let mut out = Vec::with_capacity(triggers.len());
    for t in &triggers {
        let rule = &rules[t.rule];
        let cache = t.dir.join(&rule.path);
        let began = Instant::now();
        let outcome = attempt(&step, rule, &t.dir, &cache);
        let ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (status, reason) = match outcome {
            Ok(()) => (CacheStatus::Cloned, None),
            Err(why) => {
                tracing::info!(rule = %rule.name, path = %cache.display(), "workspace cache skipped: {why}");
                (CacheStatus::Skipped, Some(why))
            }
        };
        out.push(WorkspaceCache {
            rule: rule.name.clone(),
            path: cache.to_string_lossy().into_owned(),
            status,
            reason,
            ms,
        });
    }
    let cloned = out
        .iter()
        .filter(|c| c.status == CacheStatus::Cloned)
        .count();
    tracing::info!(
        donor = %donor.display(), dest = %dest.display(), caches = out.len(), cloned,
        ms = u64::try_from(step.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "workspace caches"
    );
    out
}

#[derive(Deserialize)]
struct NpmLock {
    packages: BTreeMap<String, NpmPackage>,
}

#[derive(Deserialize)]
struct NpmPackage {
    version: Option<String>,
    integrity: Option<String>,
    resolved: Option<String>,
    link: Option<bool>,
    optional: Option<bool>,
    os: Option<Vec<String>>,
    cpu: Option<Vec<String>>,
    libc: Option<Vec<String>>,
}

fn npm_stale(lock: &Path, modules: &Path) -> bool {
    let read =
        |path: &Path| -> Option<NpmLock> { serde_json::from_slice(&fs::read(path).ok()?).ok() };
    // Legacy v1 lockfiles have no path-indexed package map.
    let Some(want) = read(lock) else { return false };
    let Some(have) = read(&modules.join(".package-lock.json")) else {
        return true;
    };
    let installed = |path: &str| path.split('/').any(|part| part == "node_modules");
    for (path, pkg) in &want.packages {
        if !installed(path) {
            continue;
        }
        match have.packages.get(path) {
            Some(actual)
                if actual.version == pkg.version
                    && actual.integrity == pkg.integrity
                    && actual.link == pkg.link
                    && (pkg.link != Some(true) || actual.resolved == pkg.resolved) => {}
            // npm omits unsupported native binaries and failed optional installs.
            None if pkg.optional == Some(true)
                || pkg.os.is_some()
                || pkg.cpu.is_some()
                || pkg.libc.is_some() => {}
            _ => return true,
        }
    }
    have.packages
        .keys()
        .any(|path| installed(path) && !want.packages.contains_key(path))
}

/// One cache, in the order the safety checks run. `Err` is the skip reason.
fn attempt(step: &Step, rule: &Rule, dir: &Path, cache: &Path) -> Result<(), String> {
    let dst = step.dest.join(cache);
    let present = fs::symlink_metadata(&dst).is_ok();
    if rule.name == "npm" && rule.path == "node_modules" && rule.keys == ["package-lock.json"] {
        let lock = step.dest.join(dir).join("package-lock.json");
        let source = step.donor.join(cache);
        let modules = if present { &dst } else { &source };
        let stale = modules.is_dir() && npm_stale(&lock, modules);
        #[cfg(unix)]
        if step.creating
            && dir.as_os_str().is_empty()
            && (stale || !present)
            && step.platform.is_some()
            && step.started.elapsed() < step.budget
            && rule.busy.is_none()
            && lock.is_file()
        {
            match paseo_build::restore_new_workspace(step.dest) {
                Ok(()) => return Ok(()),
                Err(e) => tracing::debug!("npm snapshot unavailable: {e:#}"),
            }
        }
        if stale {
            return Err("stale npm install".into());
        }
    }
    if !present && !step.donor.join(cache).is_dir() {
        return Err("no source".into());
    }
    // Populate can copy ignored files before jj restores a different tracked
    // lockfile. Report that mismatch without replacing an existing install.
    let mut matched = rule.keys.is_empty();
    for raw in &rule.keys {
        let optional = raw.strip_suffix('?');
        let key = optional.unwrap_or(raw);
        let k = dir.join(key);
        match (fs::read(step.donor.join(&k)), fs::read(step.dest.join(&k))) {
            (Ok(a), Ok(b)) if a == b => matched = true,
            (Err(a), Err(b))
                if optional.is_some()
                    && a.kind() == io::ErrorKind::NotFound
                    && b.kind() == io::ErrorKind::NotFound =>
            {
                continue;
            }
            _ => {
                let prefix = if present { "already present, " } else { "" };
                return Err(format!("{prefix}keys differ: {key}"));
            }
        }
    }
    if !matched {
        return Err("no matching key files".into());
    }
    if present {
        return Err("already present".into());
    }
    if let Some(b) = &rule.busy
        && busy(&step.donor.join(dir).join(b))
    {
        return Err("busy".into());
    }
    if step.started.elapsed() >= step.budget {
        return Err("time budget".into());
    }
    match populate::clone_into(step.platform, step.donor, step.dest, cache) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err("no copy-on-write".into()),
        Err(e) => {
            remove_partial(&dst);
            Err(format!("clone failed: {e}"))
        }
    }
}

/// A marker is busy while another process holds its lock. A marker that
/// exists unlocked doesn't count: cargo leaves `.cargo-lock` behind after
/// every build. An unreadable marker counts as busy.
fn busy(marker: &Path) -> bool {
    let file = match File::open(marker) {
        Ok(f) => f,
        Err(e) => return e.kind() != io::ErrorKind::NotFound,
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => true,
    }
}

fn remove_partial(p: &Path) {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return;
    };
    let _ = if meta.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    };
}

#[cfg(test)]
mod tests;
