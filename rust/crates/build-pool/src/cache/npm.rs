//! Reuse a recipe's root npm install in a checkout. Never infer lifecycle inputs.
use super::*;
use std::{collections::BTreeSet, os::unix::ffi::OsStrExt};

struct Checkout {
    entry: PathBuf,
    inputs: Vec<PathBuf>,
    modules: BTreeSet<PathBuf>,
}

impl Checkout {
    fn load(pool: &Pool, project: &str, root: &Path) -> Result<Self> {
        let config = root.join("paseo.json");
        let source = if config.try_exists()? {
            Some(fs::read_to_string(config)?)
        } else {
            None
        };
        let (recipes, _) = crate::recipes(pool, project, source.as_deref())?;
        let mut installs = recipes
            .recipes
            .values()
            .flat_map(|r| &r.installs)
            .filter(|i| i.manager == "npm" && i.dir == ".");
        let install = installs.next().context("no root npm recipe")?;
        ensure!(
            !install.private && installs.all(|i| !i.private && i.inputs == install.inputs),
            "private or conflicting npm recipes"
        );
        // Use source paths like the recipe archive. Generated dist/package.json
        // files would otherwise give a different key after the first build.
        let list = crate::git(root)?
            .arg("--work-tree")
            .arg(root)
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--cached",
                // Unmerged stages share one working file, even before git add.
                "--deduplicate",
                "--others",
                "--exclude-standard",
                "-z",
            ])
            .output()?;
        ensure!(list.status.success(), "cannot list checkout inputs");
        let mut inputs = Vec::new();
        for name in list.stdout.split(|b| *b == 0) {
            let rel = Path::new(OsStr::from_bytes(name));
            if dependency_input(rel) && !rel.components().any(|c| c.as_os_str() == "node_modules") {
                let path = root.join(rel);
                ensure!(
                    path.symlink_metadata()?.is_file(),
                    "unsupported dependency input"
                );
                inputs.push(path);
            }
        }
        for name in [
            "package.json",
            "package-lock.json",
            ".npmrc",
            "npm-shrinkwrap.json",
        ] {
            let path = root.join(name);
            ensure!(
                !path.try_exists()? || inputs.contains(&path),
                "ignored npm input"
            );
        }
        let lock: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("package-lock.json"))?)?;
        let mut modules = BTreeSet::from([PathBuf::from("node_modules")]);
        for pkg in lock["packages"]
            .as_object()
            .context("missing npm packages")?
            .values()
        {
            if pkg["link"] == true {
                let rel = pkg["resolved"].as_str().context("missing link target")?;
                let parent = checked(root, rel)?;
                ensure!(
                    parent == root.join(rel) && inputs.contains(&parent.join("package.json")),
                    "unsupported npm link"
                );
                modules.insert(Path::new(rel).join("node_modules"));
            }
        }
        let (entry, inputs) = install.entry(pool, project, root, root, inputs)?;
        Ok(Self {
            entry,
            inputs,
            modules,
        })
    }

    fn writer(&self) -> PathBuf {
        self.entry.with_file_name("writer")
    }

    fn installed(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for path in &self.modules {
            let dir = root.join(path);
            match dir.symlink_metadata() {
                Ok(meta) => {
                    ensure!(meta.is_dir(), "unsupported npm directory {}", dir.display());
                    dirs.push(dir);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(dirs)
    }

    // Stage every clone before moving even one populated directory. Keep the
    // backups on the same volume until all renames have succeeded.
    fn restore(&self, root: &Path) -> Result<()> {
        let manifest = self.entry.join("paths.json");
        let paths: BTreeSet<PathBuf> = serde_json::from_slice(&fs::read(&manifest)?)?;
        ensure!(
            paths.contains(Path::new("node_modules")) && paths.is_subset(&self.modules),
            "invalid npm snapshot"
        );
        let stage = tempfile::Builder::new()
            .prefix(".paseo-npm-")
            .tempdir_in(root)?;
        fs::write(stage.path().join(".gitignore"), "*\n")?;
        crate::seed::probe(&manifest, &stage.path().join("probe"))?;
        let new = stage.path().join("new");
        for path in &paths {
            let src = self.entry.join(path);
            ensure!(src.symlink_metadata()?.is_dir(), "missing npm directory");
            ensure!(
                clone_command(&src, &new.join(path))?.status()?.success(),
                "clone failed"
            );
        }
        let old = stage.path().join("old");
        let mut moved = Vec::new();
        let result = (|| -> Result<()> {
            for dir in self.installed(root)? {
                let backup = old.join(dir.strip_prefix(root)?);
                fs::create_dir_all(backup.parent().context("backup parent")?)?;
                fs::rename(&dir, &backup)?;
                moved.push((dir, backup));
            }
            for path in paths {
                let src = new.join(&path);
                let dst = root.join(path);
                fs::rename(&src, &dst)?;
                moved.push((src, dst));
            }
            Ok(())
        })();
        if result.is_err() {
            for (from, to) in moved.into_iter().rev() {
                if let Err(e) = fs::rename(to, from) {
                    bail!(
                        "npm rollback failed: {e}, backups at {}",
                        stage.keep().display()
                    );
                }
            }
        }
        result?;
        mark_trunk(&self.entry, root, root, &self.inputs);
        Ok(())
    }
}

/// Called only during creation, before the new checkout is handed to its user.
/// Never run installs or wait for a writer from the daemon.
pub fn restore_new_workspace(root: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let pool = Pool::open()?;
    let checkout = Checkout::load(&pool, &crate::project_key(&root)?, &root)?;
    let guard = File::open(checkout.writer())?;
    guard.try_lock_shared()?;
    checkout.restore(&root)
}

async fn prepare(pool: &Pool, project: &str, root: &Path) -> Result<Option<(Checkout, File)>> {
    let checkout = Checkout::load(pool, project, root)?;
    let lock = checkout.writer();
    fs::create_dir_all(lock.parent().context("cache parent")?)?;
    let mut guard = reader(&lock).await?;
    if !checkout.entry.exists() {
        drop(guard);
        guard = crate::pool::lock_wait(&lock).await?;
    }
    if checkout.entry.exists() {
        checkout.restore(root)?;
        eprintln!("build pool: . npm cache hit");
        return Ok(None);
    }
    Ok(Some((checkout, guard)))
}

pub(crate) async fn interactive(
    pool: &Pool,
    project: &str,
    cmd: Command,
    leases: &[Lease],
) -> Result<i32> {
    let root = std::env::current_dir()?;
    if project.is_empty() || crate::root().ok().as_ref() != Some(&root) {
        return run_child(cmd, leases).await;
    }
    let (checkout, _writer) = match prepare(pool, project, &root).await {
        Ok(None) => {
            // The recipe suppresses Git hook setup in its private archive.
            let mut hooks = crate::project_command(
                pool,
                project,
                cmd.get_program().to_str().context("invalid npm path")?,
            )?;
            hooks.args(["run", "prepare", "--if-present"]);
            return run_child(hooks, leases).await;
        }
        Ok(Some(miss)) => miss,
        Err(e) => {
            eprintln!("build pool: running npm ci privately: {e:#}");
            return run_child(cmd, leases).await;
        }
    };
    eprintln!("build pool: . npm install");
    let code = run_child(cmd, leases).await?;
    if code != 0 {
        return Ok(code);
    }
    let result = async {
        ensure!(
            Checkout::load(pool, project, &root)?.entry == checkout.entry,
            "npm inputs changed during install"
        );
        let mut dirs = Vec::new();
        for dir in checkout.installed(&root)? {
            // npm ci leaves empty directories where a previous install had
            // nested dependencies. An archive install would omit these.
            if fs::read_dir(&dir)?.next().transpose()?.is_some() {
                dirs.push(dir);
            }
        }
        publish(
            &checkout.entry,
            &root,
            &dirs,
            matches_trunk(&root, &root, &checkout.inputs).unwrap_or(false),
            pool.limits.generations,
            leases,
        )
        .await
    }
    .await;
    if let Err(e) = result {
        if interrupted(&e) {
            return Ok(130);
        }
        eprintln!("build pool: leaving install private: {e:#}");
    }
    Ok(0)
}
