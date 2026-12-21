//! Checkout-local coordination for agents using the jj shim. All state
//! transitions hold the same working-copy lock as normal agent commands.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use paseo_jj::agents::read_agents;
use serde::{Deserialize, Serialize};

use super::{ENV_GIT, LOCK_NOTICE, LOCK_TIMEOUT, WcLock, jj_prefix, real_tool};

#[derive(Default, Deserialize, Serialize)]
struct Team {
    claims: BTreeMap<PathBuf, String>,
    saves: BTreeMap<String, BTreeMap<String, String>>,
    checks: BTreeMap<String, Check>,
}

#[derive(Deserialize, Serialize)]
struct Check {
    agent: String,
    revision: String,
    passed: bool,
}

impl Team {
    fn load(root: &Path) -> Result<Self> {
        let mut team: Self = match std::fs::read(root.join(".jj/paseo-team.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        let live = read_agents(root);
        team.claims.retain(|_, owner| live.contains(owner));
        Ok(team)
    }

    fn write(&self, root: &Path) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(root.join(".jj"))?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.persist(root.join(".jj/paseo-team.json"))?;
        Ok(())
    }

    fn check(&self, agent: &str, paths: &[PathBuf]) -> Result<()> {
        for path in paths {
            for (other, owner) in &self.claims {
                if owner != agent && (path.starts_with(other) || other.starts_with(path)) {
                    bail!(
                        "{} overlaps {} claimed by {owner}. Coordinate before editing.",
                        path.display(),
                        other.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn claim(&mut self, agent: &str, paths: &[PathBuf]) -> Result<()> {
        self.check(agent, paths)?;
        for path in paths {
            self.claims.insert(path.clone(), agent.to_owned());
        }
        Ok(())
    }
}

// Literal paths cover the normal agent workflow. Fileset expressions are
// interpreted by jj and are outside this advisory check.
pub(super) fn check_paths(root: &Path, cwd: &Path, agent: &str, args: &[String]) -> Result<()> {
    let team = Team::load(root)?;
    let paths: Vec<_> = args
        .iter()
        .filter_map(|p| {
            if p == "." && cwd == root {
                Some(PathBuf::new())
            } else {
                relative(root, cwd, p).ok()
            }
        })
        .collect();
    team.check(agent, &paths)
}

fn relative(root: &Path, cwd: &Path, path: &str) -> Result<PathBuf> {
    let mut result = cwd.strip_prefix(root)?.to_owned();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(name) if name != ".jj" && name != ".git" => result.push(name),
            Component::CurDir => (),
            Component::ParentDir if result.pop() => (),
            _ => bail!("expected a relative project path, got {path:?}"),
        }
    }
    ensure!(
        !path.is_empty() && !result.as_os_str().is_empty(),
        "name a project file or subdirectory"
    );
    Ok(result)
}

fn lock(root: &Path) -> Result<WcLock> {
    WcLock::acquire_blocking(root, LOCK_TIMEOUT, LOCK_NOTICE, || {
        eprintln!("Waiting for another jj command in this workspace...");
    })
    .map_err(|e| anyhow::anyhow!("{}", e.message))
}

fn snapshot(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .args([
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "if(conflict, \"conflict\", commit_id)",
        ])
        .output()?;
    ensure!(
        out.status.success(),
        "jj snapshot failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8(out.stdout)?;
    ensure!(
        id.len() == 40 && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "resolve conflicts before saving or verifying"
    );
    Ok(id)
}

/// When the checkout is stale: a line naming the operations that made it
/// stale and how to recover. `None` when it is current or that can't be told.
fn stale_since(jj: &dyn Fn() -> Command, root: &Path) -> Option<String> {
    use paseo_jj::stale;
    let since = stale::checkout_op(root)?;
    let mut read = |extra: &[&str], args: &[&str]| -> Option<String> {
        let out = jj()
            .args(["--ignore-working-copy", "--color=never"])
            .args(extra)
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let head = ["log", "--no-graph", "-r", "@", "-T", "commit_id"];
    let now = read(&[], &head)?;
    let at = format!("--at-operation={since}");
    let then = read(&[&at], &head)?;
    if now == then {
        return None;
    }
    let ops = read(
        &[],
        &[
            "op",
            "log",
            "--no-graph",
            "-n",
            stale::OP_LIMIT,
            "-T",
            stale::OP_LINES,
        ],
    )
    .unwrap_or_default();
    let cause = stale::ops_since(&ops, &since)
        .iter()
        .take(3)
        .map(|o| {
            format!(
                "{} by {} ({})",
                &o.id[..o.id.len().min(12)],
                o.user.split('@').next().unwrap_or(&o.user),
                o.description
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(format!(
        "Stale since operation {}: {cause}. Run `jj workspace update-stale`; Paseo keeps your edits.",
        &since[..12]
    ))
}

pub(super) fn run(
    root: &Path,
    cwd: &Path,
    real: &Path,
    agent: &str,
    args: &[String],
) -> Result<()> {
    let guard = lock(root)?;
    let mut team = Team::load(root)?;
    let jj = || {
        let mut cmd = Command::new(real);
        cmd.current_dir(root)
            .args(jj_prefix(Some(agent), real_tool("git", ENV_GIT).as_deref()));
        cmd
    };
    let (action, rest) = args
        .split_first()
        .context("use jj team status, claim, release, save, recover or verify")?;
    match (action.as_str(), rest) {
        ("status", []) => {
            // A stale checkout can't be snapshotted; say why instead of failing.
            let revision = match stale_since(&jj, root) {
                Some(line) => {
                    println!("{line}");
                    String::new()
                }
                None => {
                    let revision = snapshot(&mut jj())?;
                    println!("Current snapshot {revision}");
                    revision
                }
            };
            for (path, owner) in team.claims {
                println!("claim {owner} {}", path.display());
            }
            for (owner, saves) in team.saves {
                for (label, id) in saves {
                    println!("save {owner} {label} {id}");
                }
            }
            for (recipe, check) in team.checks {
                let result = if check.passed { "passed" } else { "failed" };
                let freshness = if revision == check.revision {
                    "current"
                } else {
                    "older snapshot"
                };
                println!(
                    "{recipe} {result} ({freshness}) by {} on {}",
                    check.agent, check.revision
                );
            }
            return Ok(());
        }
        ("claim" | "release", paths) => {
            let paths = paths
                .iter()
                .map(|p| relative(root, cwd, p))
                .collect::<Result<Vec<_>>>()?;
            if action == "claim" {
                ensure!(!paths.is_empty(), "name the paths to claim");
                ensure!(
                    read_agents(root).iter().any(|a| a == agent),
                    "agent is not registered in this checkout"
                );
                team.claim(agent, &paths)?;
            } else {
                team.claims
                    .retain(|p, owner| owner != agent || (!paths.is_empty() && !paths.contains(p)));
            }
        }
        ("save", [label]) => {
            let saves = team.saves.entry(agent.to_owned()).or_default();
            ensure!(
                !label.is_empty() && !saves.contains_key(label),
                "choose a new snapshot label"
            );
            let id = snapshot(&mut jj())?;
            saves.insert(label.clone(), id);
        }
        ("recover", [owner, label, path]) => {
            let id = team
                .saves
                .get(owner)
                .and_then(|m| m.get(label))
                .context("unknown agent or snapshot label")?;
            let file = relative(root, cwd, path)?;
            let literal = format!("root-file:{}", serde_json::to_string(&file)?);
            let status = jj()
                .args([
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "-r",
                    id,
                    "--",
                    &literal,
                ])
                .status()?;
            ensure!(status.success(), "could not read file from snapshot");
            return Ok(());
        }
        ("verify", [recipe]) => {
            ensure!(
                !recipe.starts_with('-') && !recipe.is_empty(),
                "expected a recipe name"
            );
            let revision = snapshot(&mut jj())?;
            // Builds can take minutes and may themselves invoke the jj shim.
            drop(guard);
            let status = Command::new("paseo-build")
                .current_dir(root)
                .args(["run", recipe, "--revision", &revision])
                .status()?;
            let _guard = lock(root)?;
            let mut latest = Team::load(root)?;
            let current = snapshot(&mut jj())?;
            if current == revision
                || latest
                    .checks
                    .get(recipe)
                    .is_none_or(|c| c.revision != current)
            {
                latest.checks.insert(
                    recipe.clone(),
                    Check {
                        agent: agent.to_owned(),
                        revision: revision.clone(),
                        passed: status.success(),
                    },
                );
                latest.write(root)?;
            }
            ensure!(status.success(), "{recipe} failed on {revision}");
            ensure!(
                current == revision,
                "{recipe} passed on {revision}, but the checkout changed. Verify the new snapshot."
            );
            return Ok(());
        }
        _ => bail!(
            "usage: jj team status | claim PATH... | release [PATH...] | save LABEL | recover AGENT LABEL FILE | verify RECIPE"
        ),
    }
    team.write(root)
}
