//! Local-only build orchestration. No daemon RPC can execute project recipes.
#![cfg(unix)]
mod cache;
mod pool;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pool::{Lease, Pool};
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
    /// Show recipes in the current checkout.
    List,
    /// Run a trusted repository recipe on a pinned source snapshot.
    Run {
        recipe: String,
        #[arg(long)]
        revision: Option<String>,
    },
    /// Gate a non-interactive build in the caller's checkout (no cleanup).
    Exec {
        #[arg(last=true,required=true,num_args=1..)]
        cmd: Vec<String>,
    },
}
#[derive(Deserialize)]
struct Config {
    #[serde(rename = "buildPool")]
    build_pool: Recipes,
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
    if status.is_none() {
        child.wait().await?;
    }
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
fn git(repo: &Path) -> Result<Command> {
    let mut cmd = Command::new("git");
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
async fn recipe(pool: &Pool, name: &str, requested: Option<&str>) -> Result<i32> {
    ensure!(
        std::env::var_os("PASEO_BUILD_ACTIVE").is_none(),
        "nested build run would wait on its parent; use one recipe"
    );
    let repo = root()?;
    let rev = revision(&repo, requested)?;
    let text = output(git(&repo)?.args(["show", &format!("{rev}:paseo.json")]))?;
    let recipe = serde_json::from_str::<Config>(&text)?
        .build_pool
        .recipes
        .remove(name)
        .context("unknown recipe")?;
    ensure!(
        !recipe.steps.is_empty() && (!recipe.light || recipe.installs.is_empty()),
        "light recipes cannot install; every recipe needs steps"
    );
    let project = output(git(&repo)?.args(["remote", "get-url", "origin"]))
        .or_else(|_| output(git(&repo)?.args(["remote", "get-url", "fork"])))
        .unwrap_or_else(|_| repo.display().to_string());
    let project = digest([project.as_bytes()]);
    let stamp = output(git(&repo)?.env("TZ", "America/Los_Angeles").args([
        "show",
        "-s",
        "--date=format-local:%y%m%d%H%M",
        "--format=%cd",
        &rev,
    ]))?;
    let env = std::env::vars_os()
        .filter(|(key, _)| !matches!(key.to_str(), Some("PWD" | "OLDPWD" | "_" | "SHLVL")))
        .collect::<BTreeMap<_, _>>();
    let key = digest([
        project.as_bytes(),
        rev.as_bytes(),
        name.as_bytes(),
        format!("{env:?}").as_bytes(),
    ]);
    ensure!(
        !recipe.share || recipe.outputs.is_empty(),
        "shared checks cannot publish private outputs"
    );
    let started = pool::stamp();
    let jobs = pool.root.join("jobs");
    let receipt = jobs.join(format!("{key}.pass"));
    let _same = if recipe.share {
        let guard = pool::lock_wait(&jobs.join(&key)).await?;
        if let Ok(v) = fs::read_to_string(&receipt)
            && v.parse::<u128>().is_ok_and(|t| t > started)
        {
            eprintln!("build pool: joined {name} at {rev}");
            return Ok(0);
        }
        Some(guard)
    } else {
        None
    };
    let leases = pool.acquire(true, !recipe.light).await?;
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
    archive(&repo, &rev, &root)?;
    let target = slot.join("targets").join(&project);
    for install in recipe.installs {
        let code = install.apply(pool, &leases, &root, &project).await?;
        if code != 0 {
            return Ok(code);
        }
    }
    for step in recipe.steps {
        let mut cmd = command(&step.cmd)?;
        cmd.current_dir(checked(&root, &step.dir)?)
            .env("TMPDIR", &tmp)
            .env("PASEO_BUILD_STAMP", &stamp)
            .env(
                "TURBO_CACHE_DIR",
                pool.root
                    .join("turbo")
                    .join(&project)
                    .join(digest([&step.dir])),
            )
            .env("PASEO_BUILD_REVISION", &rev[..9])
            .env("CARGO_TARGET_DIR", &target);
        for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "INIT_CWD"] {
            cmd.env_remove(key);
        }
        let code = run_child(cmd, &leases).await?;
        if code != 0 {
            return Ok(code);
        }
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

pub async fn run(args: &Args) -> Result<i32> {
    let pool = Pool::open()?;
    match &args.action {
        Action::Status => pool.status()?,
        Action::List => {
            let repo = root()?;
            let config: Config =
                serde_json::from_slice(&fs::read(Path::new(&repo).join("paseo.json"))?)?;
            for name in config.build_pool.recipes.keys() {
                println!("{name}");
            }
        }
        Action::Run {
            recipe: name,
            revision,
        } => return recipe(&pool, name, revision.as_deref()).await,
        Action::Exec { cmd } => {
            if inherited(&pool)? {
                use std::os::unix::process::CommandExt;
                return Err(command(cmd)?.exec().into());
            }
            let leases = pool.acquire(false, true).await?;
            return run_child(command(cmd)?, &leases).await;
        }
    }
    Ok(0)
}
