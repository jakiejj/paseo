//! Only installed dependency directories are published, never a job's source or test state.
mod npm;
use crate::{Lease, Pool, checked, digest, output, run_child};
use anyhow::{Context, Result, bail, ensure};
pub(crate) use npm::interactive;
pub use npm::restore_new_workspace;
use serde::Deserialize;
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Install {
    pub dir: String,
    pub manager: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub private: bool,
}

fn dependency_input(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(OsStr::to_str),
        Some(
            "package.json"
                | "bun.lock"
                | "bun.lockb"
                | "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
                | ".npmrc"
                | "bunfig.toml"
                | ".pnpmfile.cjs"
        )
    ) || path.components().any(|p| p.as_os_str() == "patches")
}

fn files(dir: &Path, dirs: &mut Vec<PathBuf>, inputs: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let e = entry?;
        let name = e.file_name();
        let ty = e.file_type()?;
        if name == "node_modules" {
            if ty.is_dir() {
                dirs.push(e.path())
            }
            continue;
        }
        if ty.is_dir() {
            files(&e.path(), dirs, inputs)?
        } else if dependency_input(&e.path()) {
            ensure!(ty.is_file(), "unsupported dependency input link");
            inputs.push(e.path());
        }
    }
    Ok(())
}

fn clone_command(src: &Path, dst: &Path) -> Result<Command> {
    ensure!(
        !dst.symlink_metadata().is_ok(),
        "{} already exists",
        dst.display()
    );
    fs::create_dir_all(dst.parent().context("missing parent")?)?;
    let mut cp = Command::new("cp");
    #[cfg(target_os = "linux")]
    cp.args(["-a", "--reflink=always"]);
    #[cfg(target_os = "macos")]
    cp.args(["-cR", "-P", "-p"]);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("no copy-on-write support");
    cp.arg(src).arg(dst);
    Ok(cp)
}

pub(crate) async fn clone_tree(src: &Path, dst: &Path, leases: &[Lease]) -> Result<()> {
    match run_child(clone_command(src, dst)?, leases).await? {
        0 => Ok(()),
        130 => Err(io::Error::from(io::ErrorKind::Interrupted).into()),
        _ => bail!("copy-on-write unavailable"),
    }
}

// Bun and pnpm can install workspace links. A cache must remain relocatable.
fn check_links(dir: &Path, root: &Path) -> Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let ty = item.file_type()?;
        if ty.is_dir() {
            check_links(&item.path(), root)?
        }
        if ty.is_symlink() {
            let link = fs::read_link(item.path())?;
            ensure!(
                link.is_relative() && item.path().canonicalize()?.starts_with(root),
                "external dependency link: {}",
                item.path().display()
            );
        }
    }
    Ok(())
}

async fn restore(entry: &Path, root: &Path, leases: &[Lease]) -> Result<()> {
    let paths: Vec<PathBuf> = serde_json::from_slice(&fs::read(entry.join("paths.json"))?)?;
    ensure!(!paths.is_empty(), "empty snapshot");
    let mut created = vec![];
    let result = async {
        for path in paths {
            ensure!(
                path.file_name() == Some(OsStr::new("node_modules")),
                "invalid cached path"
            );
            let parent = checked(
                root,
                path.parent()
                    .context("no parent")?
                    .to_str()
                    .context("invalid path")?,
            )?;
            let dest = parent.join("node_modules");
            ensure!(
                dest.symlink_metadata().is_err(),
                "occupied dependency directory"
            );
            created.push(dest.clone());
            clone_tree(&entry.join(&path), &dest, leases).await?;
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        for p in created {
            let _ = fs::remove_dir_all(p);
        }
    }
    result
}

/// In a snapshot whose inputs matched the trunk when it was last used.
const TRUNK: &str = "trunk";

/// Whether these inputs are the trunk's too, so checkouts of the trunk use the same snapshot.
fn matches_trunk(repo: &Path, root: &Path, inputs: &[PathBuf]) -> Result<bool> {
    let Some(trunk) = crate::trunk(repo)? else {
        return Ok(false);
    };
    let tree = output(crate::git(repo)?.args(["ls-tree", "-r", "-z", "--full-tree", &trunk]))?;
    let blobs: HashMap<_, _> = tree
        .split('\0')
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(meta, path)| Some((Path::new(path), meta.split(' ').nth(2)?)))
        .collect();
    let mut hash = crate::git(repo)?;
    hash.args(["hash-object", "--no-filters", "--"])
        .args(inputs);
    let hashes = output(&mut hash)?;
    let mut hashes = hashes.lines();
    for input in inputs {
        let hash = hashes.next().context("missing input hash")?;
        if blobs.get(input.strip_prefix(root)?) != Some(&hash) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Best effort: without the mark the snapshot only rotates sooner.
fn mark_trunk(snapshot: &Path, repo: &Path, root: &Path, inputs: &[PathBuf]) {
    if matches_trunk(repo, root, inputs).unwrap_or(false) {
        let _ = fs::write(snapshot.join(TRUNK), "");
    }
}

/// Snapshots to drop when `entry` is new. The trunk's goes last: new checkouts start from it,
/// while a branch that changes its lockfile often would otherwise fill every place.
fn outdated(base: &Path, entry: &Path, keep: usize) -> Result<Vec<PathBuf>> {
    let time = |path: &Path| path.metadata().and_then(|m| m.modified()).ok();
    let mut old: Vec<_> = fs::read_dir(base)?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p != entry && p.join("paths.json").is_file())
        .collect();
    old.sort_by_key(|p| std::cmp::Reverse(time(p)));
    if !entry.join(TRUNK).exists()
        && let Some(trunk) = (0..old.len())
            .filter(|i| old[*i].join(TRUNK).exists())
            .max_by_key(|i| time(&old[*i].join(TRUNK)))
    {
        old[..=trunk].rotate_right(1);
    }
    Ok(old.split_off(old.len().min(keep - 1)))
}

async fn publish(
    entry: &Path,
    root: &Path,
    paths: &[PathBuf],
    trunk: bool,
    keep: usize,
    leases: &[Lease],
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let base = entry.parent().context("cache parent")?;
    fs::create_dir_all(base)?;
    let tmp = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(base)?;
    // macOS cp -c can silently byte-copy across filesystems.
    #[cfg(target_os = "macos")]
    {
        let probe = tmp.path().join("probe");
        crate::seed::probe(&paths[0].with_file_name("package.json"), &probe)?;
        fs::remove_file(probe)?;
    }
    let mut relative = vec![];
    for path in paths {
        check_links(path, root)?;
        let rel = path.strip_prefix(root)?;
        clone_tree(path, &tmp.path().join(rel), leases).await?;
        relative.push(rel);
    }
    fs::write(
        tmp.path().join("paths.json"),
        serde_json::to_vec(&relative)?,
    )?;
    if trunk {
        fs::write(tmp.path().join(TRUNK), "")?;
    }
    fs::rename(tmp.path(), entry)?;
    for path in outdated(base, entry, keep)? {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

fn interrupted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::Interrupted)
}

/// Environment the manager reads. Leave out what it ignores: shell profiles export
/// `BUN_INSTALL` and `PNPM_HOME` but the daemon has neither, and a key that includes them
/// keeps the daemon and agents from sharing an npm install.
fn dependency_env(
    manager: &str,
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = vars
        .filter(|(k, _)| {
            let key = k.to_string_lossy().to_ascii_lowercase();
            key.starts_with("npm_config_")
                || manager == "bun" && key.starts_with("bun_install")
                || manager == "pnpm" && key.starts_with("pnpm_")
                || key == "node_env"
                || key == "ci"
        })
        .collect();
    env.sort();
    env
}

/// Leave out nested projects that `npm ci` in `dir` never installs: they have their own
/// lockfile and `dir`'s lockfile does not list them or anything inside them. Otherwise each
/// change to one discards the saved install. A recipe names any that its scripts read.
fn drop_separate_projects(dir: &Path, inputs: &mut Vec<PathBuf>) -> Result<()> {
    let path = dir.join("package-lock.json");
    if !path.is_file() {
        return Ok(());
    }
    let lock: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    let Some(packages) = lock["packages"].as_object() else {
        return Ok(());
    };
    let members: Vec<_> = packages
        .iter()
        .flat_map(|(name, pkg)| [Some(name.as_str()), pkg["resolved"].as_str()])
        .flatten()
        .map(|p| dir.join(p))
        .collect();
    let separate: Vec<_> = inputs
        .iter()
        .filter(|p| p.file_name() == Some(OsStr::new("package-lock.json")))
        .filter_map(|p| p.parent())
        .filter(|p| *p != dir && !members.iter().any(|m| m.starts_with(p)))
        .map(Path::to_path_buf)
        .collect();
    inputs.retain(|p| !separate.iter().any(|s| p.starts_with(s)));
    Ok(())
}

fn user_configs(dir: &Path) -> Vec<PathBuf> {
    let mut configs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        configs.extend([home.join(".npmrc"), home.join(".bunfig.toml")]);
    }
    for key in ["npm_config_userconfig", "NPM_CONFIG_USERCONFIG"] {
        if let Some(path) = std::env::var_os(key) {
            configs.push(dir.join(path));
        }
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        configs.push(PathBuf::from(config).join(".bunfig.toml"));
    }
    configs
}

// A read lease protects all directories in a snapshot from generation pruning.
pub(crate) async fn reader(path: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

// Only call while holding the namespace's exclusive lock.
fn clean_pending(base: &Path) -> Result<()> {
    for item in fs::read_dir(base)? {
        let item = item?;
        if item.file_type()?.is_dir()
            && item
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".pending-")
        {
            fs::remove_dir_all(item.path())?;
        }
    }
    Ok(())
}

// Older Paseo snapshots install Git hooks unconditionally. The isolated
// archive has no Git metadata. Keep all other lifecycle scripts intact.
async fn install_snapshot(
    cmd: Command,
    leases: &[Lease],
    dir: &Path,
    manager: &str,
) -> Result<i32> {
    let path = dir.join("package.json");
    if manager != "npm" || dir.join(".git").exists() || !path.symlink_metadata()?.is_file() {
        return run_child(cmd, leases).await;
    }
    let original = fs::read(&path)?;
    let mut manifest: serde_json::Value = serde_json::from_slice(&original)?;
    if let Some(scripts) = manifest.get_mut("scripts").and_then(|v| v.as_object_mut())
        && scripts.get("prepare").and_then(|v| v.as_str()) == Some("lefthook install --force")
    {
        scripts.remove("prepare");
        fs::write(&path, serde_json::to_vec(&manifest)?)?;
        let result = run_child(cmd, leases).await;
        fs::write(&path, original)?;
        return result;
    }
    run_child(cmd, leases).await
}

impl Install {
    fn entry(
        &self,
        pool: &Pool,
        project: &str,
        root: &Path,
        dir: &Path,
        mut inputs: Vec<PathBuf>,
    ) -> Result<(PathBuf, Vec<PathBuf>)> {
        if self.manager == "npm" {
            drop_separate_projects(dir, &mut inputs)?;
        }
        for extra in &self.inputs {
            let path = checked(root, extra)?;
            ensure!(path.is_file(), "input must be a file: {extra}");
            inputs.push(path);
        }
        inputs.sort();
        let mut parts = vec![
            b"v2".to_vec(),
            std::env::consts::OS.as_bytes().to_vec(),
            std::env::consts::ARCH.as_bytes().to_vec(),
            output(
                crate::project_command(pool, project, &self.manager)?
                    .arg("--version")
                    .current_dir(dir),
            )?
            .into_bytes(),
        ];
        if self.manager != "bun"
            || dir.join("package.json").exists()
                && pool
                    .root
                    .join("toolchains")
                    .join(project)
                    .join("bin/node")
                    .exists()
        {
            parts.push(output(crate::project_command(pool,project,"node")?.args(["-p","JSON.stringify([process.version,process.versions.modules,process.report.getReport().header.glibcVersionRuntime])"]))?.into_bytes());
        }
        for (k, v) in dependency_env(&self.manager, std::env::vars_os()) {
            parts.push(k.as_encoded_bytes().to_vec());
            parts.push(v.as_encoded_bytes().to_vec());
        }
        for config in user_configs(dir) {
            if config.is_file() {
                parts.push(config.as_os_str().as_encoded_bytes().to_vec());
                parts.push(fs::read(config)?);
            }
        }
        for file in &inputs {
            parts.push(
                file.strip_prefix(root)?
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec(),
            );
            parts.push(fs::read(file)?);
        }
        let namespace = digest([
            project.as_bytes(),
            self.dir.as_bytes(),
            self.manager.as_bytes(),
        ]);
        let key = digest(parts);
        Ok((pool.root.join("cache").join(namespace).join(key), inputs))
    }

    pub async fn apply(
        &self,
        pool: &Pool,
        leases: &[Lease],
        repo: &Path,
        root: &Path,
        project: &str,
    ) -> Result<i32> {
        let dir = checked(root, &self.dir)?;
        let (lock, args): (&str, &[&str]) = match self.manager.as_str() {
            "npm" => ("package-lock.json", &["ci", "--no-audit", "--no-fund"]),
            "bun" => (
                "bun.lock",
                &["install", "--frozen-lockfile", "--backend=copyfile"],
            ),
            "pnpm" => (
                "pnpm-lock.yaml",
                &[
                    "install",
                    "--frozen-lockfile",
                    "--package-import-method=copy",
                ],
            ),
            _ => bail!("unknown installer"),
        };
        ensure!(
            dir.join(lock).is_file() || (lock == "bun.lock" && dir.join("bun.lockb").is_file()),
            "missing lockfile for {}",
            self.dir
        );
        let mut cmd = crate::project_command(pool, project, &self.manager)?;
        cmd.args(args)
            .current_dir(&dir)
            .env("PASEO_BUILD_POOL", "1");
        for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "INIT_CWD"] {
            cmd.env_remove(key);
        }
        if self.private {
            return install_snapshot(cmd, leases, &dir, &self.manager).await;
        }
        let mut inputs = vec![];
        let mut before = vec![];
        files(&dir, &mut before, &mut inputs)?;
        let (entry, inputs) = self.entry(pool, project, root, &dir, inputs)?;
        let key = entry
            .file_name()
            .and_then(OsStr::to_str)
            .context("invalid key")?;
        let base = entry.parent().context("cache parent")?;
        fs::create_dir_all(base)?;
        let lock = base.join("writer");

        // Readers may clone in parallel. Drop the read lock before waiting for
        // the writer, then check again in case another installer won the race.
        let mut guard = reader(&lock).await?;
        for exclusive in [false, true] {
            if exclusive {
                drop(guard);
                guard = crate::pool::lock_wait(&lock).await?;
                clean_pending(base)?;
            }
            if entry.exists() {
                match restore(&entry, root, leases).await {
                    Ok(()) => {
                        mark_trunk(&entry, repo, root, &inputs);
                        eprintln!(
                            "build pool: {} {} cache hit {}",
                            self.dir,
                            self.manager,
                            &key[..10]
                        );
                        return Ok(0);
                    }
                    Err(e) if interrupted(&e) => return Ok(130),
                    Err(e) if exclusive => {
                        eprintln!("build pool: discarding unusable snapshot: {e:#}");
                        fs::remove_dir_all(&entry)?;
                    }
                    Err(_) => {}
                }
            }
        }
        eprintln!(
            "build pool: {} {} install {}",
            self.dir,
            self.manager,
            &key[..10]
        );
        let code = install_snapshot(cmd, leases, &dir, &self.manager).await?;
        if code == 0 {
            let mut dirs = vec![];
            files(&dir, &mut dirs, &mut vec![])?;
            dirs.retain(|p| !before.contains(p));
            let trunk = matches_trunk(repo, root, &inputs).unwrap_or(false);
            let keep = pool.limits.generations;
            if let Err(e) = publish(&entry, root, &dirs, trunk, keep, leases).await {
                if interrupted(&e) {
                    return Ok(130);
                }
                eprintln!("build pool: leaving install private: {e:#}");
            }
        }
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_restores_legacy_hook_even_on_install_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("package.json");
        let manifest =
            r#"{ "scripts": {"prepare":"lefthook install --force","postinstall":"keep"} }"#;
        fs::write(&path, manifest)?;
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path()).args([
            "-c",
            "grep -q keep package.json && ! grep -q lefthook package.json && exit 7",
        ]);
        assert_eq!(install_snapshot(cmd, &[], dir.path(), "npm").await?, 7);
        assert_eq!(fs::read_to_string(path)?, manifest);
        Ok(())
    }

    #[test]
    fn dependency_environment_is_order_independent() {
        let vars = [
            ("NODE_ENV".into(), "production".into()),
            ("npm_config_omit".into(), "dev".into()),
            ("PWD".into(), "ignored".into()),
            ("CI".into(), "1".into()),
        ];
        let env = dependency_env("npm", vars.clone().into_iter());
        assert_eq!(env.len(), 3);
        assert_eq!(env, dependency_env("npm", vars.into_iter().rev()));
    }

    #[test]
    fn dependency_environment_ignores_other_managers() {
        let vars = [
            ("BUN_INSTALL".into(), "/home/me/.bun".into()),
            ("PNPM_HOME".into(), "/home/me/.pnpm".into()),
        ];
        let keys = |manager| {
            dependency_env(manager, vars.clone().into_iter())
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert!(keys("npm").is_empty());
        assert_eq!(keys("bun"), ["BUN_INSTALL"]);
        assert_eq!(keys("pnpm"), ["PNPM_HOME"]);
    }

    #[test]
    fn separate_npm_projects_do_not_change_the_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("package-lock.json"),
            r#"{"packages":{"":{},"packages/app":{},"node_modules/app":{"resolved":"packages/app","link":true},"outer/member":{}}}"#,
        )?;
        let keep = [
            "package-lock.json",
            "packages/app/package.json",
            // npm ignores a lockfile inside a workspace member.
            "packages/app/package-lock.json",
            // No lockfile of its own, so a root script may still install from it.
            "examples/plain/package.json",
            "outer/package-lock.json",
            "outer/member/package.json",
        ];
        let separate = [
            "packages/app/gpui/package.json",
            "packages/app/gpui/package-lock.json",
            "packages/app/gpui/masked-view/package.json",
        ];
        let mut inputs: Vec<_> = keep.iter().chain(&separate).map(|p| root.join(p)).collect();
        drop_separate_projects(root, &mut inputs)?;
        assert_eq!(inputs, keep.map(|p| root.join(p)));
        Ok(())
    }

    #[test]
    fn shrinkwrap_is_an_input_but_installed_files_are_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let installed = dir.path().join("node_modules");
        let shrinkwrap = dir.path().join("npm-shrinkwrap.json");
        fs::create_dir(&installed)?;
        fs::write(installed.join("package.json"), "{}")?;
        fs::write(&shrinkwrap, "{}")?;
        let mut paths = vec![];
        let mut inputs = vec![];
        files(dir.path(), &mut paths, &mut inputs)?;
        assert_eq!(inputs, [shrinkwrap]);
        assert_eq!(paths, [installed]);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_readers_keep_generations_from_being_pruned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("writer");
        let first = reader(&path).await?;
        let second =
            tokio::time::timeout(std::time::Duration::from_secs(2), reader(&path)).await??;
        assert!(crate::pool::lock(&path)?.is_none());
        drop(first);
        assert!(crate::pool::lock(&path)?.is_none());
        drop(second);
        // A child that another test is starting can hold a copy of the lock until its exec.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::pool::lock_wait(&path),
        )
        .await??;
        Ok(())
    }

    #[test]
    fn interrupted_publications_are_reaped_without_touching_snapshots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(".pending-abcd");
        let ready = dir.path().join("published");
        fs::create_dir_all(old.join("node_modules"))?;
        fs::create_dir_all(&ready)?;
        fs::write(ready.join("paths.json"), "[]")?;
        std::os::unix::fs::symlink(&ready, dir.path().join(".pending-link"))?;
        clean_pending(dir.path())?;
        assert!(!old.exists());
        assert!(ready.join("paths.json").exists());
        assert!(dir.path().join(".pending-link").is_symlink());
        Ok(())
    }
}
