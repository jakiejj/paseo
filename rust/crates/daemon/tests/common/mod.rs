#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::bail;
use paseo_core::client::Client;
use paseo_core::config::Config;

pub const TOKEN_NAME: &str = "test";

pub struct Daemon {
    _dir: tempfile::TempDir,
    pub home: PathBuf,
    pub addr: String,
    pub url: String,
    pub token: String,
    pub ctx: paseo_core::Ctx,
}

impl Daemon {
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_with(|_| String::new()).await
    }

    pub async fn start_with(extra: impl FnOnce(&Path) -> String) -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().to_path_buf();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();
        write_config(&home, &addr, &extra(&home))?;
        let ctx = paseo_daemon::build(Config::load(&home)?).await?;
        let (_, token) = ctx.auth.issue_client(TOKEN_NAME).await?;
        tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
        Ok(Self {
            _dir: dir,
            home,
            url: format!("ws://{addr}/ws"),
            addr,
            token,
            ctx,
        })
    }

    pub async fn client(&self) -> anyhow::Result<Client> {
        Client::connect(&self.url, &self.token).await
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.ctx.cancel.cancel();
    }
}

pub fn write_config(home: &Path, listen: &str, extra: &str) -> anyhow::Result<()> {
    let agents = if extra.contains("[agents]") {
        ""
    } else {
        "[agents]\nprobe = false\n\n"
    };
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = {listen:?}\net_listen = \"off\"\n\n[skills]\ntargets = [{:?}]\n\n{agents}{extra}",
            home.join("skills-target").to_string_lossy()
        ),
    )?;
    Ok(())
}

pub fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()?;
    if !out.status.success() {
        bail!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

pub fn init_repo(dir: &Path) -> anyhow::Result<PathBuf> {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q"])?;
    std::fs::write(repo.join("README.md"), "hi\n")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "init"])?;
    let origin = dir.join("origin.git");
    git(dir, &["init", "-q", "--bare", &origin.to_string_lossy()])?;
    git(
        &repo,
        &["remote", "add", "origin", &origin.to_string_lossy()],
    )?;
    git(&repo, &["push", "-q", "origin", "main"])?;
    git(&repo, &["fetch", "-q", "origin"])?;
    let out = std::process::Command::new("jj")
        .args(["git", "init", "--colocate"])
        .current_dir(&repo)
        .output()?;
    if !out.status.success() {
        bail!("jj git init: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(repo)
}
