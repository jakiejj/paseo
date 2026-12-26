//! Local-only build orchestration. No daemon RPC can execute project recipes.
#![cfg(unix)]
mod builds;
mod cache;
pub use cache::restore_new_workspace;
mod cargo;
// TEMP(build-metrics): remove after 2027-01-06
mod metrics;
mod pool;
mod seed;
pub mod shims;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pool::{Lease, Pool, Slot};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Parser)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Inspect local capacity, leases and queue length.
    Status,
    /// Register trusted recipes for older checkouts without a buildPool section.
    Register {
        #[arg(long, default_value = "paseo.json")]
        from: PathBuf,
        /// Also upgrade an exact historical recipe set. Preserve local variations.
        #[arg(long)]
        supersede: Option<PathBuf>,
    },
    /// Show recipes in the current checkout.
    List,
    /// Run a trusted repository recipe on a pinned source snapshot.
    Run {
        recipe: String,
        #[arg(long)]
        revision: Option<String>,
        /// Build a trunk revision into an empty target and publish it as the
        /// snapshot new checkouts start from.
        // A flag, not a recipe field: installed binaries reject unknown fields.
        #[arg(long)]
        seed: bool,
    },
    /// Gate a non-interactive build in the caller's checkout (no cleanup).
    Exec {
        #[arg(last=true,required=true,num_args=1..)]
        cmd: Vec<String>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipes {
    recipes: BTreeMap<String, Recipe>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    #[serde(default)]
    installs: Vec<cache::Install>,
    steps: Vec<Step>,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default)]
    light: bool,
    #[serde(default)]
    share: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    dir: String,
    cmd: Vec<String>,
}

fn digest(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        let data = part.as_ref();
        hash.update((data.len() as u64).to_be_bytes());
        hash.update(data);
    }
    hex::encode(hash.finalize())
}
fn output(command: &mut Command) -> Result<String> {
    let o = command
        .output()
        .with_context(|| format!("running {:?}", command.get_program()))?;
    ensure!(
        o.status.success(),
        "{}: {}",
        command.get_program().to_string_lossy(),
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(String::from_utf8(o.stdout)?.trim().to_owned())
}
fn checked(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(
        Path::new(relative)
            .components()
            .all(|p| matches!(p, Component::Normal(_) | Component::CurDir)),
        "invalid project path {relative}"
    );
    let p = root
        .join(relative)
        .canonicalize()
        .with_context(|| relative.to_owned())?;
    ensure!(p.starts_with(root), "path outside build root: {relative}");
    Ok(p)
}
/// The remote this checkout's work lands on, and its URL. In a fork's checkout `origin` can be
/// the upstream repository, so a remote named `fork` wins.
fn home_remote(repo: &Path) -> Result<Option<(&'static str, String)>> {
    for remote in ["fork", "origin"] {
        if let Ok(url) = output(git(repo)?.args(["remote", "get-url", remote])) {
            return Ok(Some((remote, url)));
        }
    }
    Ok(None)
}
fn project_url(repo: &Path) -> Result<String> {
    Ok(home_remote(repo)?.map_or_else(|| repo.display().to_string(), |(_, url)| url))
}
fn project_key(repo: &Path) -> Result<String> {
    Ok(digest([project_url(repo)?.as_bytes()]))
}
/// The repository's name for people. A URL can hold credentials, so never show all of it.
fn project_name(repo: &Path) -> Result<String> {
    let url = project_url(repo)?;
    let name = url.trim_end_matches('/').rsplit(['/', ':']).next();
    Ok(name.unwrap_or_default().trim_end_matches(".git").to_owned())
}

// Only look up repository metadata on hosts with local toolchain overrides.
fn local_project(pool: &Pool) -> Option<String> {
    if !pool.root.join("toolchains").is_dir() {
        return None;
    }
    project_key(&root().ok()?).ok()
}
fn project_command(pool: &Pool, project: &str, program: &str) -> Result<Command> {
    let mut cmd = Command::new(program);
    let bin = pool.root.join("toolchains").join(project).join("bin");
    if bin.is_dir() {
        let old = std::env::var_os("PATH").unwrap_or_default();
        cmd.env(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old)))?,
        );
    }
    Ok(cmd)
}
fn command(argv: &[String]) -> Result<Command> {
    let mut cmd = Command::new(argv.first().context("empty command")?);
    cmd.args(&argv[1..]);
    Ok(cmd)
}

async fn run_child(mut cmd: Command, leases: &[Lease]) -> Result<i32> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut limits = vec![
        ("CARGO_BUILD_JOBS", "2"),
        ("GOMAXPROCS", "2"),
        ("RAYON_NUM_THREADS", "2"),
        ("VITEST_MAX_WORKERS", "1"),
        ("TURBO_CONCURRENCY", "2"),
    ];
    for (name, limit) in limits.drain(..) {
        if std::env::var_os(name).is_none() {
            cmd.env(name, limit);
        }
    }
    if let Some(heavy) = leases.iter().find(|l| {
        l.path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("heavy-"))
    }) {
        cmd.env("PASEO_CARGO_GATED", "1")
            .env("PASEO_BUILD_PERMIT", &heavy.path)
            .env("PASEO_BUILD_OWNER", &heavy.nonce);
    }
    // A process may only start writing after the supervisor has recorded its
    // group under every lease. EOF on the pipe aborts an orphaned launcher.
    let mut launch = Command::new("/bin/sh");
    launch
        .args(["-c", r#"read -r go && exec "$@""#, "build"])
        .arg(cmd.get_program())
        .args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        launch.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        if let Some(val) = value {
            launch.env(key, val);
        } else {
            launch.env_remove(key);
        }
    }
    launch.env("PASEO_BUILD_ACTIVE", "1").stdin(Stdio::piped());
    let mut child = tokio::process::Command::from(launch)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let pid = Pid::from_raw(child.id().context("missing child")? as i32).context("invalid pid")?;
    for l in leases {
        publish(&l.path.join("pgid"), pid.as_raw_pid().to_string())?;
    }
    use tokio::io::AsyncWriteExt;
    child
        .stdin
        .take()
        .context("launcher pipe")?
        .write_all(b"go\n")
        .await?;
    let status = tokio::select! {
    s=child.wait()=>Some(s?),
    _=term.recv()=>None,
    _=interrupt.recv()=>None,
    _=hup.recv()=>None,
    };
    // Detached helpers must never outlive a writable slot. Only signal this job's group.
    if kill_process_group(pid, Signal::TERM).is_ok() {
        tokio::time::sleep(Duration::from_millis(450)).await;
        let _ = kill_process_group(pid, Signal::KILL);
    }
    // TEMP(build-metrics): remove after 2027-01-06
    // On removal keep the original child.wait().await? when status is None.
    let finished = match status {
        Some(s) => s,
        None => child.wait().await?,
    };
    metrics::ended(finished, status.is_none());
    for l in leases {
        if !pool::active(&l.path)? {
            fs::remove_file(l.path.join("pgid"))?;
        }
    }
    Ok(status.map_or(130, |s| s.code().unwrap_or(1)))
}

fn publish(path: &Path, data: String) -> Result<()> {
    let temp = tempfile::NamedTempFile::new_in(path.parent().context("missing directory")?)?;
    fs::write(temp.path(), data)?;
    temp.persist(path)?;
    Ok(())
}

fn root() -> Result<PathBuf> {
    for ancestor in std::env::current_dir()?.ancestors() {
        if ancestor.join(".jj").exists() || ancestor.join(".git").exists() {
            return Ok(ancestor.to_owned());
        }
    }
    anyhow::bail!("run inside a jj or Git checkout")
}
/// The project and checkout a command runs in, as far as they are known.
fn caller() -> (String, Option<PathBuf>) {
    let repo = root().ok();
    let project = repo.as_deref().and_then(|r| project_key(r).ok());
    (project.unwrap_or_default(), repo)
}
fn git(repo: &Path) -> Result<Command> {
    // Git archive is not in the interactive jj shim's allowlist. All
    // internal calls use fixed read-only verbs and a resolved revision.
    let mut cmd = Command::new(std::env::var_os("PASEO_GIT_REAL").unwrap_or_else(|| "git".into()));
    cmd.current_dir(repo);
    if repo.join(".jj").exists() && !repo.join(".git").exists() {
        let dir = output(Command::new("jj").current_dir(repo).args(["git", "root"]))?;
        cmd.arg("--git-dir").arg(dir);
    }
    Ok(cmd)
}
fn revision(repo: &Path, explicit: Option<&str>) -> Result<String> {
    if explicit.is_none() && repo.join(".jj").exists() {
        let rev=output(Command::new("jj").current_dir(repo).args(["log","-r","@","--no-graph","-T","if(conflict, \"conflict\", if(empty && parents.len() == 1, parents.first().commit_id(), commit_id))"]))?;
        ensure!(
            rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()),
            "resolve source conflicts before building"
        );
        return Ok(rev);
    }
    if explicit.is_none() {
        ensure!(
            output(
                Command::new("git")
                    .current_dir(repo)
                    .args(["status", "--porcelain"])
            )?
            .is_empty(),
            "dirty Git checkout: specify --revision or use exec"
        );
    }
    output(git(repo)?.args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{}^{{commit}}", explicit.unwrap_or("HEAD")),
    ]))
}
fn archive(repo: &Path, rev: &str, dest: &Path) -> Result<()> {
    let mut child = git(repo)?
        .args(["archive", "--format=tar", rev])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut tar = tar::Archive::new(child.stdout.take().context("archive pipe")?);
    // A slot may next build an older revision. Cargo relies on source mtimes.
    tar.set_preserve_mtime(false);
    let unpack = tar.unpack(dest);
    let status = child.wait()?;
    unpack?;
    ensure!(status.success(), "git archive failed");
    Ok(())
}

/// The ref of the branch this checkout's work lands on, as last fetched.
fn trunk(repo: &Path) -> Result<Option<String>> {
    let Some((remote, _)) = home_remote(repo)? else {
        return Ok(None);
    };
    let head = format!("refs/remotes/{remote}/HEAD");
    Ok(Some(
        output(git(repo)?.args(["symbolic-ref", "-q", &head]))
            .unwrap_or_else(|_| format!("refs/remotes/{remote}/main")),
    ))
}

/// Only what is on the trunk may seed other checkouts.
fn on_trunk(repo: &Path, rev: &str) -> Result<bool> {
    let Some(trunk) = trunk(repo)? else {
        return Ok(false);
    };
    Ok(git(repo)?
        .args(["merge-base", "--is-ancestor", rev, &trunk])
        .stderr(Stdio::null())
        .status()?
        .success())
}

/// The compiler this Cargo command will use, `+toolchain` and overrides included.
fn rustc(cmd: &Command) -> Result<String> {
    let mut rustc = Command::new("rustc");
    if let Some(toolchain) = cmd
        .get_args()
        .next()
        .filter(|a| a.to_str().is_some_and(|a| a.starts_with('+')))
    {
        rustc.arg(toolchain);
    }
    if let Some(dir) = cmd.get_current_dir() {
        rustc.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => rustc.env(key, value),
            None => rustc.env_remove(key),
        };
    }
    output(rustc.arg("-vV"))
}

/// Deploys and labelled builds never read a snapshot.
fn may_adopt() -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    std::env::var_os("PASEO_BUILD_SEED").is_none_or(|v| v != "0")
        && std::env::var("PASEO_BUILD_PRIORITY").as_deref() != Ok("deploy")
        && !set("PASEO_BUILD_REVISION")
}

async fn adopt(
    pool: &Pool,
    project: &str,
    cmd: &Command,
    cargo: &cargo::Invocation,
    leases: &[Lease],
) -> seed::Adoption {
    match rustc(cmd) {
        Ok(rustc) => {
            let workspace = cargo
                .workspace
                .strip_prefix(seed::repository(&cargo.workspace))
                .unwrap_or(Path::new(""));
            let base = seed::namespace(pool, project, &rustc, workspace);
            seed::adopt(&base, cargo, leases).await
        }
        Err(e) => {
            eprintln!("build pool: no target snapshot: {e:#}");
            seed::Adoption::Failed
        }
    }
}

/// Run one command under its leases and log it. `checkout` is the project of a command in the
/// caller's own checkout, whose missing target can start from a snapshot.
async fn run_job(
    pool: &Pool,
    project: &str,
    cmd: Command,
    leases: &[Lease],
    wait: Duration,
    checkout: bool,
) -> Result<i32> {
    let cargo = cargo::inspect(&cmd);
    let new_target = cargo.as_ref().map(|c| c.target.symlink_metadata().is_err());
    let mut seeded = None;
    if checkout
        && new_target == Some(true)
        && let Some(cargo) = &cargo
    {
        seeded = Some(if may_adopt() {
            match adopt(pool, project, &cmd, cargo, leases).await {
                seed::Adoption::Hit => "hit",
                seed::Adoption::Missing => "missing",
                seed::Adoption::NoCow => "no-cow",
                seed::Adoption::Failed => "failed",
                seed::Adoption::Interrupted => return Ok(130),
            }
        } else {
            "off"
        });
    }
    let tool = Path::new(cmd.get_program())
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // A command without its own directory runs in the caller's, which is this process's.
    let cwd = cmd
        .get_current_dir()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .map(|dir| dir.to_string_lossy().into_owned());
    let command = describe(&cmd);
    let since = std::time::SystemTime::now();
    let started = std::time::Instant::now();
    // TEMP(build-metrics): remove after 2027-01-06
    metrics::starting();
    let code = if checkout && tool == "npm" && shared_install(&cmd) && may_adopt() {
        cache::interactive(pool, project, cmd, leases).await?
    } else {
        run_child(cmd, leases).await?
    };
    builds::record(
        pool,
        &builds::Job {
            project,
            tool: &tool,
            subcommand: cargo.as_ref().map_or("", |c| c.subcommand.as_str()),
            cwd: cwd.as_deref(),
            command: &command,
            wait,
            run: started.elapsed(),
            code,
            units: cargo
                .as_ref()
                .and_then(|c| cargo::units(&c.target, &c.members, since)),
            new_target,
            seed: seeded,
        },
    );
    Ok(code)
}

/// `npm ci`, whose result the checkouts share. These flags change what npm prints or when it
/// rechecks its download cache, while the lockfile fixes the packages. Any other flag can change
/// what it installs.
fn shared_install(cmd: &Command) -> bool {
    let mut args = cmd.get_args();
    args.next().is_some_and(|a| a == "ci")
        && args.all(|a| a == "--no-audit" || a == "--no-fund" || a == "--prefer-offline")
}

/// What `builds.jsonl` says a job ran. Arguments can hold secrets (`sh -c 'TOKEN=… cmd'`,
/// `--token …`), so only Cargo's are logged, up to `--` and without `--config`. For any other
/// program the log has its name and a plain first word such as `run` or `install`.
fn describe(cmd: &Command) -> String {
    let program = Path::new(cmd.get_program())
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut out = vec![program];
    if out[0] == "cargo" {
        let mut args = args.into_iter().take_while(|a| a != "--");
        while let Some(arg) = args.next() {
            if arg == "--config" {
                args.next();
            } else if !arg.starts_with("--config=") {
                out.push(arg);
            }
        }
    } else if let Some(first) = args.into_iter().next()
        && first.len() <= 24
        && first.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
        && !first.starts_with('-')
    {
        out.push(first);
    }
    out.join(" ").chars().take(240).collect()
}

#[cfg(test)]
mod describe_tests {
    use super::*;

    #[test]
    fn logs_cargo_selections_and_no_other_arguments() {
        let run = |program: &str, args: &[&str]| describe(Command::new(program).args(args));
        assert_eq!(
            run(
                "/opt/bin/cargo",
                &["test", "-p", "x", "--config", "k=secret", "--", "secret"]
            ),
            "cargo test -p x"
        );
        assert_eq!(run("npm", &["run", "deploy", "--token=secret"]), "npm run");
        assert_eq!(run("sh", &["-c", "TOKEN=secret make"]), "sh");
        assert_eq!(run("curl", &["https://user:secret@host"]), "curl");
    }
}

struct JobDir(PathBuf);
impl Drop for JobDir {
    fn drop(&mut self) {
        if let Some(slot) = self.0.parent()
            && matches!(pool::active(slot), Ok(false))
            && let Err(e) = fs::remove_dir_all(&self.0)
        {
            eprintln!("build pool: cleanup pending: {e}");
        }
    }
}
fn inherited(pool: &Pool) -> Result<bool> {
    Ok(named_permit(pool)? || inside_permit(pool)?)
}

/// Whether an ancestor of this process is the job of a held heavy permit. Turbo's strict mode
/// drops the variables [`named_permit`] reads. Without this, its tasks queued for a second permit
/// while their own job held one, until every permit was held by a job waiting for another.
#[cfg(unix)]
fn inside_permit(pool: &Pool) -> Result<bool> {
    let mut jobs = Vec::new();
    for i in 0..pool.limits.heavy {
        let path = pool.root.join(format!("heavy-{i}"));
        if let Ok(pid) = fs::read_to_string(path.join("pgid"))
            && pool::lock(&path.join("lock"))?.is_none()
        {
            jobs.push(pid.trim().to_owned());
        }
    }
    if jobs.is_empty() {
        return Ok(false);
    }
    let out = Command::new("ps").args(["-axo", "pid=,ppid="]).output()?;
    let table = String::from_utf8_lossy(&out.stdout);
    let parents: std::collections::HashMap<&str, &str> = table
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some((words.next()?, words.next()?))
        })
        .collect();
    let own = std::process::id().to_string();
    let mut pid = own.as_str();
    // Bounded: the table is not one instant, so reused ids could form a loop.
    for _ in 0..parents.len() {
        if jobs.iter().any(|job| job == pid) {
            return Ok(true);
        }
        let Some(parent) = parents.get(pid) else {
            break;
        };
        pid = parent;
    }
    Ok(false)
}

#[cfg(not(unix))]
fn inside_permit(_: &Pool) -> Result<bool> {
    Ok(false)
}

/// Whether the environment names a heavy permit that is still held by the same owner.
fn named_permit(pool: &Pool) -> Result<bool> {
    let Some(path) = std::env::var_os("PASEO_BUILD_PERMIT").map(PathBuf::from) else {
        return Ok(false);
    };
    for i in 0..pool.limits.heavy {
        if path == pool.root.join(format!("heavy-{i}"))
            && path.exists()
            && fs::read_to_string(path.join("owner"))
                .ok()
                .is_some_and(|v| Some(v) == std::env::var("PASEO_BUILD_OWNER").ok())
            && pool::lock(&path.join("lock"))?.is_none()
        {
            return Ok(true);
        }
    }
    Ok(false)
}
fn recipe_section(text: &str) -> Result<Option<serde_json::Value>> {
    // Editors on Windows may start the file with a UTF-8 byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut json: serde_json::Value = serde_json::from_str(text)?;
    Ok(json
        .as_object_mut()
        .context("expected a project object")?
        .remove("buildPool"))
}

fn registered_path(pool: &Pool, project: &str) -> PathBuf {
    pool.root.join("projects").join(format!("{project}.json"))
}

fn register(pool: &Pool, project: &str, from: &Path, supersede: Option<&Path>) -> Result<()> {
    let recipes = recipe_section(&fs::read_to_string(from)?)?.context("no buildPool section")?;
    let _: Recipes = serde_json::from_value(recipes.clone())?;
    let previous = if let Some(path) = supersede {
        let old =
            recipe_section(&fs::read_to_string(path)?)?.context("no previous buildPool section")?;
        Some(digest([old.to_string()]))
    } else {
        None
    };
    let path = registered_path(pool, project);
    fs::create_dir_all(path.parent().context("missing projects directory")?)?;
    publish(
        &path,
        serde_json::json!({"buildPool":recipes,"previous":previous}).to_string(),
    )?;
    println!("{}", path.display());
    Ok(())
}

fn recipes(pool: &Pool, project: &str, source: Option<&str>) -> Result<(Recipes, String)> {
    let mut section = source.map(recipe_section).transpose()?.flatten();
    let path = registered_path(pool, project);
    if path.try_exists()? {
        let trusted: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        if section
            .as_ref()
            .is_none_or(|local| trusted["previous"].as_str() == Some(&digest([local.to_string()])))
        {
            eprintln!("build pool: using registered recipes for {project}");
            section = Some(trusted["buildPool"].clone());
        }
    }
    let section =
        section.context("no buildPool section or registered recipes for this checkout")?;
    let key = digest([section.to_string()]);
    Ok((serde_json::from_value(section)?, key))
}

async fn recipe(pool: &Pool, name: &str, requested: Option<&str>, seed: bool) -> Result<i32> {
    ensure!(
        std::env::var_os("PASEO_BUILD_ACTIVE").is_none(),
        "nested build run would wait on its parent; use one recipe"
    );
    let repo = root()?;
    let rev = revision(&repo, requested)?;
    let project = project_key(&repo)?;
    let file = output(git(&repo)?.args(["ls-tree", "--name-only", &rev, "--", "paseo.json"]))?;
    let text = if file.is_empty() {
        None
    } else {
        Some(output(
            git(&repo)?.args(["show", &format!("{rev}:paseo.json")]),
        )?)
    };
    let (mut definitions, config_key) = recipes(pool, &project, text.as_deref())?;
    let recipe = definitions.recipes.remove(name).context("unknown recipe")?;
    ensure!(
        !recipe.steps.is_empty() && (!recipe.light || recipe.installs.is_empty()),
        "light recipes cannot install; every recipe needs steps"
    );
    ensure!(
        !seed || recipe.outputs.is_empty(),
        "--seed publishes the target; this recipe publishes outputs"
    );
    ensure!(
        !seed || on_trunk(&repo, &rev)?,
        "--seed needs a revision on the remote trunk; use --revision"
    );
    let stamp = output(git(&repo)?.env("TZ", "America/Los_Angeles").args([
        "show",
        "-s",
        "--date=format-local:%y%m%d%H%M",
        "--format=%cd",
        &rev,
    ]))?;
    let env = std::env::vars_os()
        .filter(|(key, _)| {
            !matches!(
                key.to_str(),
                Some("PWD" | "OLDPWD" | "_" | "SHLVL" | "PASEO_JJ_AGENT" | "PASEO_AGENT_ID")
            )
        })
        .collect::<BTreeMap<_, _>>();
    let key = digest([
        project.as_bytes(),
        rev.as_bytes(),
        name.as_bytes(),
        config_key.as_bytes(),
        format!("{env:?}").as_bytes(),
    ]);
    ensure!(
        !recipe.share || recipe.outputs.is_empty(),
        "shared checks cannot publish private outputs"
    );
    let started = pool::stamp();
    let jobs = pool.root.join("jobs");
    let receipt = jobs.join(format!("{key}.pass"));
    // TEMP(build-metrics): remove after 2027-01-06
    metrics::recipe(name, &rev, recipe.light);
    let _same = if recipe.share && !seed {
        // TEMP(build-metrics): remove after 2027-01-06
        metrics::blocked("shared");
        let guard = pool::lock_wait(&jobs.join(&key)).await?;
        if let Ok(v) = fs::read_to_string(&receipt)
            && v.parse::<u128>().is_ok_and(|t| t > started)
        {
            // TEMP(build-metrics): remove after 2027-01-06
            metrics::joined(pool);
            eprintln!("build pool: joined {name} at {rev}");
            return Ok(0);
        }
        Some(guard)
    } else {
        None
    };
    // The archive and Cargo metadata checks below still determine what can be reused.
    let preference = if !seed
        && recipe.installs.is_empty()
        && recipe
            .steps
            .iter()
            .all(|step| step.cmd.first().is_some_and(|cmd| cmd == "cargo"))
    {
        Slot::PreferTarget
    } else {
        Slot::Any
    };
    let queued = std::time::Instant::now();
    let leases = pool
        .acquire(preference, !recipe.light, &project, Some(&repo))
        .await?;
    let mut wait = queued.elapsed();
    let slot = &leases.last().context("missing slot")?.path;
    let path = slot.join("job");
    if path.symlink_metadata().is_ok() {
        fs::remove_dir_all(&path)?;
    }
    fs::create_dir(&path)?;
    let job = JobDir(path);
    let root = job.0.join("src");
    let tmp = job.0.join("tmp");
    fs::create_dir(&root)?;
    fs::create_dir(&tmp)?;
    eprintln!("build pool: {name} {rev} in {}", slot.display());
    // A slot target holds units from older trees, so a snapshot comes from an empty one.
    let target = if seed {
        job.0.join("target")
    } else {
        slot.join("targets").join(&project)
    };
    archive(&repo, &rev, &root)?;
    let installs = recipe.installs;
    for install in &installs {
        let code = install.apply(pool, &leases, &repo, &root, &project).await?;
        if code != 0 {
            return Ok(code);
        }
    }
    // Built as each step starts: an earlier step may create a later one's folder.
    let prepare = |step: &Step| -> Result<Command> {
        let mut cmd = project_command(pool, &project, step.cmd.first().context("empty command")?)?;
        cmd.args(&step.cmd[1..]);
        cmd.current_dir(checked(&root, &step.dir)?)
            .env("TMPDIR", &tmp)
            .env(
                "TURBO_CACHE_DIR",
                pool.root
                    .join("turbo")
                    .join(&project)
                    .join(digest([&step.dir])),
            )
            .env("CARGO_TARGET_DIR", &target);
        // Only a published binary shows the label, and a new one recompiles every crate.
        if recipe.outputs.is_empty() {
            cmd.env_remove("PASEO_BUILD_REVISION")
                .env_remove("PASEO_BUILD_STAMP");
        } else {
            cmd.env("PASEO_BUILD_REVISION", &rev[..9])
                .env("PASEO_BUILD_STAMP", &stamp);
        }
        for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "INIT_CWD"] {
            cmd.env_remove(key);
        }
        Ok(cmd)
    };
    // The one Cargo workspace every step builds. Another one can hold packages with equal names, and
    // a script or an install can read files nobody records, so those get no reuse.
    let mut cargo = None;
    if installs.is_empty() {
        for step in &recipe.steps {
            let next = prepare(step)
                .ok()
                .and_then(|cmd| cargo::inspect(&cmd))
                .filter(|c| c.target == target);
            let same = cargo.as_ref().is_none_or(|c: &cargo::Invocation| {
                next.as_ref().is_some_and(|n| n.workspace == c.workspace)
            });
            cargo = next.filter(|_| same);
            if cargo.is_none() {
                break;
            }
        }
    }
    let source = root.canonicalize()?;
    let workspace = cargo.as_ref().and_then(|c| {
        let path = c.workspace.canonicalize().ok()?;
        Some(path.strip_prefix(&source).ok()?.to_owned())
    });
    ensure!(
        !seed || workspace.is_some(),
        "--seed needs a recipe whose steps all build one Cargo workspace"
    );
    // Beside the targets it describes, so clearing them clears it too.
    let list = slot.join("targets").join(format!("{project}.sources"));
    let mut tree = None;
    if seed {
        tree = Some(seed::tree("", &root)?);
    } else {
        fs::create_dir_all(slot.join("targets"))?;
        if let Some(workspace) = &workspace {
            match seed::restore_times(&list, &workspace.to_string_lossy(), &root) {
                Ok(t) => tree = Some(t),
                Err(e) => eprintln!("build pool: rebuilding all workspace crates: {e:#}"),
            }
        } else if list.try_exists()? {
            fs::remove_file(&list)?;
        }
    }
    let toolchains = if seed {
        recipe
            .steps
            .iter()
            .map(|s| rustc(&prepare(s)?))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![]
    };
    ensure!(
        toolchains.windows(2).all(|w| w[0] == w[1]),
        "--seed needs one toolchain"
    );
    let mut code = 0;
    for step in &recipe.steps {
        // TEMP(build-metrics): remove after 2027-01-06
        metrics::step(step);
        code = run_job(pool, &project, prepare(step)?, &leases, wait, false).await?;
        wait = Duration::ZERO;
        if code != 0 {
            break;
        }
    }
    if !seed
        && let Some(tree) = tree.take()
        && let Err(e) = seed::remember(&list, tree, &root)
    {
        eprintln!("build pool: the next job rebuilds all workspace crates: {e:#}");
    }
    if code != 0 {
        return Ok(code);
    }
    if let (Some(tree), Some(cargo), Some(workspace), Some(rustc)) =
        (tree, cargo, workspace, toolchains.first())
    {
        let base = seed::namespace(pool, &project, rustc, &workspace);
        let about = seed::About {
            project: project_name(&repo)?,
            workspace,
            commit: rev,
            rust: rustc.lines().next().unwrap_or_default().to_owned(),
        };
        seed::publish(pool, &base, &root, &tree, &cargo, &about).await?;
    }
    if !recipe.outputs.is_empty() {
        let out = pool.root.join("results");
        let stage = tempfile::tempdir_in(&out)?;
        for rel in recipe.outputs {
            let src = checked(&root, &rel)?;
            ensure!(src.is_file(), "output is not a regular file: {rel}");
            let dst = stage.path().join(rel);
            fs::create_dir_all(dst.parent().context("output path")?)?;
            fs::copy(src, dst)?;
        }
        let path = out.join(format!("{key}-{started}"));
        fs::rename(stage.path(), &path)?;
        println!("{}", path.display());
    }
    if recipe.share {
        publish(&receipt, pool::stamp().to_string())?;
    }
    Ok(0)
}

// TEMP(build-metrics): remove after 2027-01-06
pub async fn run(args: &Args) -> Result<i32> {
    metrics::scope(run_inner(args)).await
}

async fn run_inner(args: &Args) -> Result<i32> {
    let pool = Pool::open()?;
    match &args.action {
        Action::Status => pool.status()?,
        Action::Register { from, supersede } => {
            register(&pool, &project_key(&root()?)?, from, supersede.as_deref())?
        }
        Action::List => {
            let repo = root()?;
            let path = repo.join("paseo.json");
            let text = if path.try_exists()? {
                Some(fs::read_to_string(path)?)
            } else {
                None
            };
            let (config, _) = recipes(&pool, &project_key(&repo)?, text.as_deref())?;
            for name in config.recipes.keys() {
                println!("{name}");
            }
        }
        Action::Run {
            recipe: name,
            revision,
            seed,
        } => return recipe(&pool, name, revision.as_deref(), *seed).await,
        Action::Exec { cmd } => {
            if inherited(&pool)? {
                use std::os::unix::process::CommandExt;
                return Err(command(cmd)?.exec().into());
            }
            let (project, repo) = caller();
            let queued = std::time::Instant::now();
            let leases = pool
                .acquire(Slot::None, true, &project, repo.as_deref())
                .await?;
            let wait = queued.elapsed();
            let child = if let Some(project) = local_project(&pool) {
                let mut c =
                    project_command(&pool, &project, cmd.first().context("empty command")?)?;
                c.args(&cmd[1..]);
                c
            } else {
                command(cmd)?
            };
            return run_job(&pool, &project, child, &leases, wait, true).await;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recipes_are_read_from_a_file_saved_with_a_byte_order_mark() -> Result<()> {
        let section = recipe_section("\u{feff}{\"buildPool\":{\"recipes\":{}}}\n")?;
        assert_eq!(section, Some(serde_json::json!({"recipes": {}})));
        Ok(())
    }

    #[test]
    fn host_recipes_only_replace_missing_or_explicitly_superseded_definitions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let pool = Pool {
            root: tmp.path().to_owned(),
            limits: pool::Limits::default(),
        };
        let recipe = |name: &str| {
            serde_json::json!({"buildPool":{"recipes":{name:{"steps":[]}}}}).to_string()
        };
        let source = tmp.path().join("current");
        let previous = tmp.path().join("old");
        fs::write(&source, recipe("current"))?;
        fs::write(&previous, recipe("old"))?;
        register(&pool, "platform", &source, Some(&previous))?;
        for input in [None, Some("{}"), Some(recipe("old").as_str())] {
            assert!(
                recipes(&pool, "platform", input)?
                    .0
                    .recipes
                    .contains_key("current")
            );
        }
        assert!(
            recipes(&pool, "platform", Some(&recipe("local")))?
                .0
                .recipes
                .contains_key("local")
        );
        assert!(recipes(&pool, "platform", Some("invalid")).is_err());
        assert!(recipes(&pool, "other", None).is_err());
        Ok(())
    }
}
