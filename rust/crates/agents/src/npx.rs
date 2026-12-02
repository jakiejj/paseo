//! Direct launches for pinned npx adapters. `npx -y <pkg>@<version>` checks
//! its cache (and often the registry) on every start, which costs 1-4s per
//! adapter. Agent sessions wait for the executable lookup so a long-lived
//! adapter can run without an npm parent. Short catalog probes can start
//! immediately while the same lookup runs in the background.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_core::db::Db;
use paseo_core::lock;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::acp::Launch;

/// A first lookup may download the package.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(180);

/// An installed npx bin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Direct {
    /// The bin's target file.
    pub script: PathBuf,
    /// The node that runs it, when its shebang names node; else the script
    /// is executed itself.
    pub node: Option<PathBuf>,
    /// npx's `node_modules/.bin` for the package, put first on `PATH` as npx
    /// does (codex-acp may look for its bundled `codex` there).
    pub bin_dir: PathBuf,
}

impl Direct {
    fn present(&self) -> bool {
        self.script.is_file() && self.node.as_deref().is_none_or(Path::is_file)
    }

    fn launch(&self, base: &Launch) -> Launch {
        let (command, mut args) = match &self.node {
            Some(node) => (
                node.to_string_lossy().into_owned(),
                vec![self.script.to_string_lossy().into_owned()],
            ),
            None => (self.script.to_string_lossy().into_owned(), vec![]),
        };
        args.extend(base.args.iter().skip(2).cloned());
        let mut env = base.env.clone();
        let mut path = vec![self.bin_dir.clone()];
        if let Some(p) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&p));
        }
        if let Ok(p) = std::env::join_paths(path) {
            env.insert("PATH".into(), p.to_string_lossy().into_owned());
        }
        Launch {
            command,
            args,
            env,
            adapter: base.adapter,
        }
    }
}

/// The package spec of an `npx -y <spec> [args..]` launch.
pub fn spec(launch: &Launch) -> Option<&str> {
    let npx = Path::new(&launch.command).file_stem()?;
    if npx != "npx" || launch.args.first().map(String::as_str) != Some("-y") {
        return None;
    }
    launch.args.get(1).map(String::as_str)
}

/// The bin npx runs for `spec`: the package name without scope or version
/// (`@scope/name@1.2.3` -> `name`).
fn bin_name(spec: &str) -> &str {
    let name = match spec.rfind('@') {
        Some(i) if i > 0 => &spec[..i],
        _ => spec,
    };
    name.rsplit('/').next().unwrap_or(name)
}

pub struct NpxBins {
    db: Db,
    known: Mutex<HashMap<String, Direct>>,
    resolving: Mutex<HashMap<String, watch::Receiver<bool>>>,
}

/// Table `npx_bins`: part of the crate's baseline step
/// ([`crate::store::MIGRATIONS`]).
pub(crate) fn init_schema(c: &rusqlite::Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS npx_bins (spec TEXT PRIMARY KEY, json TEXT NOT NULL);",
    )?;
    Ok(())
}

impl NpxBins {
    pub fn load(db: &Db) -> anyhow::Result<Self> {
        db.migrate(&[&crate::store::MIGRATIONS])?;
        let known = db.with(|c| {
            let mut s = c.prepare("SELECT spec, json FROM npx_bins")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = HashMap::new();
            for row in rows {
                let (spec, json) = row?;
                if let Ok(d) = serde_json::from_str(&json) {
                    out.insert(spec, d);
                }
            }
            Ok(out)
        })?;
        Ok(Self {
            db: db.clone(),
            known: Mutex::new(known),
            resolving: Mutex::new(HashMap::new()),
        })
    }

    /// `launch` itself unless it is `npx -y <spec>`. For npx: the direct
    /// launch when the bin is known and still on disk, else `launch`, with a
    /// lookup started for next time.
    pub fn launch(self: &Arc<Self>, launch: &Launch) -> Launch {
        let Some(spec) = spec(launch) else {
            return launch.clone();
        };
        if let Some(direct) = self.cached(spec) {
            return direct.launch(launch);
        }
        self.start_resolve(&launch.command, spec);
        launch.clone()
    }

    /// Long-lived agents share an in-flight lookup with probes and other agents.
    /// Keep the npx launch available for packages whose bin cannot be resolved.
    pub async fn launch_resolved(self: &Arc<Self>, launch: &Launch) -> Launch {
        let Some(spec) = spec(launch) else {
            return launch.clone();
        };
        if let Some(direct) = self.cached(spec) {
            return direct.launch(launch);
        }
        if let Some(mut done) = self.start_resolve(&launch.command, spec) {
            let _ = done.wait_for(|done| *done).await;
        }
        self.cached(spec)
            .map_or_else(|| launch.clone(), |direct| direct.launch(launch))
    }

    fn cached(&self, spec: &str) -> Option<Direct> {
        let mut known = lock(&self.known);
        let direct = known.get(spec)?;
        if direct.present() {
            return Some(direct.clone());
        }
        tracing::info!(spec, script = %direct.script.display(), "npx bin is gone");
        known.remove(spec);
        None
    }

    fn start_resolve(self: &Arc<Self>, npx: &str, spec: &str) -> Option<watch::Receiver<bool>> {
        let rt = tokio::runtime::Handle::try_current().ok()?;
        let mut resolving = lock(&self.resolving);
        if let Some(done) = resolving.get(spec) {
            return Some(done.clone());
        }
        // A lookup may have completed since the caller checked the cache.
        if self.cached(spec).is_some() {
            return None;
        }
        let (finished, done) = watch::channel(false);
        resolving.insert(spec.to_string(), done.clone());
        let (me, npx, spec) = (self.clone(), npx.to_string(), spec.to_string());
        rt.spawn(async move {
            let started = Instant::now();
            let found = tokio::time::timeout(RESOLVE_TIMEOUT, resolve(&npx, &spec)).await;
            let ms = started.elapsed().as_millis() as u64;
            match found {
                Ok(Ok(d)) => {
                    tracing::info!(spec, script = %d.script.display(), resolve_ms = ms, "npx bin resolved");
                    me.remember(&spec, d).await;
                }
                Ok(Err(e)) => tracing::warn!(spec, resolve_ms = ms, "resolving npx bin: {e:#}"),
                Err(_) => tracing::warn!(spec, "resolving npx bin timed out"),
            }
            lock(&me.resolving).remove(&spec);
            finished.send_replace(true);
        });
        Some(done)
    }

    async fn remember(&self, spec: &str, d: Direct) {
        lock(&self.known).insert(spec.to_string(), d.clone());
        let (spec, json) = (
            spec.to_string(),
            serde_json::to_string(&d).unwrap_or_default(),
        );
        let res = self
            .db
            .call(move |c| {
                c.execute(
                    "INSERT OR REPLACE INTO npx_bins (spec, json) VALUES (?1, ?2)",
                    [spec, json],
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = res {
            tracing::warn!("saving npx bin: {e}");
        }
    }

    /// Wait until no lookup is running (tests).
    #[cfg(test)]
    async fn settle(&self) {
        while !lock(&self.resolving).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Ask npx for the `PATH` it gives the package (its `node_modules/.bin`
/// first) and find the bin there.
pub async fn resolve(npx: &str, spec: &str) -> anyhow::Result<Direct> {
    let out = tokio::process::Command::new(npx)
        .args(["-y", "-p", spec, "-c", "echo \"$PATH\""])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    anyhow::ensure!(out.status.success(), "npx exited with {}", out.status);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let path = stdout
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("npx printed no PATH"))?;
    find_bin(path.trim(), bin_name(spec))
}

/// The first `bin` on `path` (a `PATH` value), with the node its shebang wants.
fn find_bin(path: &str, bin: &str) -> anyhow::Result<Direct> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    let (bin_dir, link) = dirs
        .iter()
        .map(|d| (d.clone(), d.join(bin)))
        .find(|(_, p)| p.is_file())
        .ok_or_else(|| anyhow::anyhow!("no {bin} on npx's PATH"))?;
    let script = std::fs::canonicalize(&link)?;
    let head = std::fs::read(&script)
        .map(|b| b.into_iter().take(128).collect::<Vec<u8>>())
        .unwrap_or_default();
    let first = String::from_utf8_lossy(&head);
    let first = first.lines().next().unwrap_or_default();
    let node = if first.starts_with("#!") && first.contains("node") {
        let node = dirs
            .iter()
            .map(|d| d.join("node"))
            .find(|p| p.is_file())
            .ok_or_else(|| anyhow::anyhow!("no node on npx's PATH"))?;
        Some(node)
    } else {
        None
    };
    Ok(Direct {
        script,
        node,
        bin_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn npx_launch(npx: &Path, spec: &str) -> Launch {
        Launch {
            command: npx.to_string_lossy().into_owned(),
            args: vec!["-y".into(), spec.into()],
            env: BTreeMap::new(),
            adapter: Default::default(),
        }
    }

    #[test]
    fn bin_names() {
        assert_eq!(
            bin_name("@agentclientprotocol/claude-agent-acp@0.113.0"),
            "claude-agent-acp"
        );
        assert_eq!(bin_name("codex-acp@2.12.1"), "codex-acp");
        assert_eq!(bin_name("@scope/x"), "x");
        assert_eq!(bin_name("plain"), "plain");
        let l = npx_launch(Path::new("/usr/bin/npx"), "a@1");
        assert_eq!(spec(&l), Some("a@1"));
        let other = Launch {
            command: "claude-agent-acp".into(),
            ..l
        };
        assert_eq!(spec(&other), None);
    }

    /// A stand-in npx that installs `fake-acp` into a `.bin` dir and prints
    /// the PATH it would run it with, counting its runs.
    #[cfg(unix)]
    fn fake_npx(root: &Path) -> anyhow::Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let pkg = root.join("node_modules/fake-acp/dist");
        let bin = root.join("node_modules/.bin");
        let node_dir = root.join("nodebin");
        std::fs::create_dir_all(&pkg)?;
        std::fs::create_dir_all(&bin)?;
        std::fs::create_dir_all(&node_dir)?;
        std::fs::write(pkg.join("index.js"), "#!/usr/bin/env node\n")?;
        std::os::unix::fs::symlink("../fake-acp/dist/index.js", bin.join("fake-acp"))?;
        std::fs::write(node_dir.join("node"), "")?;
        let npx = root.join("npx");
        std::fs::write(
            &npx,
            format!(
                "#!/bin/sh\necho run >> {runs:?}\necho 'npm notice' >&2\necho \"{bin}:{node}:/usr/bin\"\n",
                runs = root.join("runs"),
                bin = bin.display(),
                node = node_dir.display(),
            ),
        )?;
        std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o755))?;
        Ok(npx)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolves_once_then_runs_node_directly() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = std::fs::canonicalize(dir.path())?;
        let npx = fake_npx(&root)?;
        let db = Db::open_in_memory()?;
        let bins = Arc::new(NpxBins::load(&db)?);
        let via_npx = npx_launch(&npx, "fake-acp@1.0.0");
        // Cold: npx itself, while the bin is looked up.
        assert_eq!(bins.launch(&via_npx), via_npx);
        let (direct, concurrent) = tokio::join!(
            bins.launch_resolved(&via_npx),
            bins.launch_resolved(&via_npx)
        );
        assert_eq!(concurrent, direct);
        let script = root.join("node_modules/fake-acp/dist/index.js");
        assert_eq!(direct.command, root.join("nodebin/node").to_string_lossy());
        assert_eq!(direct.args, vec![script.to_string_lossy().into_owned()]);
        let path = &direct.env["PATH"];
        assert!(path.starts_with(&*root.join("node_modules/.bin").to_string_lossy()));
        bins.launch(&via_npx);
        bins.settle().await;
        let runs = std::fs::read_to_string(root.join("runs"))?;
        assert_eq!(runs.lines().count(), 1, "resolved more than once");
        // Remembered across restarts.
        let again = Arc::new(NpxBins::load(&db)?);
        assert_eq!(again.launch(&via_npx), direct);
        // A cleaned cache triggers a new lookup and falls back if the bin stays missing.
        std::fs::remove_file(&script)?;
        assert_eq!(again.launch_resolved(&via_npx).await, via_npx);
        let runs = std::fs::read_to_string(root.join("runs"))?;
        assert_eq!(runs.lines().count(), 2);
        // Other launches pass through.
        let plain = Launch {
            command: "claude-agent-acp".into(),
            args: vec![],
            env: BTreeMap::new(),
            adapter: Default::default(),
        };
        assert_eq!(again.launch(&plain), plain);
        Ok(())
    }
}
