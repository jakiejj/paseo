//! Shared test harness: a real `Ctx` with the workspaces crate registered and
//! a project folder in a temp dir. Also included by the crate's unit tests
//! (`src/tests.rs`), so it names the crate as `paseo_workspaces`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiResult, Caller, Ctx, Registry, SubEvent, Subscription};
use serde_json::{Value, json};

pub struct Env {
    _tmp: tempfile::TempDir,
    /// Canonical path of the project folder.
    pub repo: PathBuf,
    pub ctx: Ctx,
}

pub struct Setup<'a> {
    /// Folder name of the project (its project name).
    pub name: &'a str,
    /// `git init` and commit `files`.
    pub git: bool,
    /// With `git`: colocate jj (`jj git init --colocate`), as users do once
    /// per repo.
    pub jj: bool,
    /// With `git`: a bare `origin` that has `main`, so `trunk()` is
    /// `main@origin` (without a remote it is the root commit).
    pub origin: bool,
    /// `(relative path, content)`.
    pub files: &'a [(&'a str, &'a str)],
    /// Daemon config TOML.
    pub config: &'a str,
}

impl Default for Setup<'_> {
    fn default() -> Self {
        Self {
            name: "repo",
            git: true,
            jj: true,
            origin: false,
            files: &[("a.txt", "one\n")],
            config: "",
        }
    }
}

impl Setup<'_> {
    pub async fn build(self) -> anyhow::Result<Env> {
        self.build_with(|_| {}).await
    }

    /// `extra` registers more methods (test doubles) next to the crate's.
    pub async fn build_with(self, extra: impl FnOnce(&mut Registry)) -> anyhow::Result<Env> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join(self.name);
        std::fs::create_dir_all(&repo)?;
        for (path, text) in self.files {
            write(&repo.join(path), text);
        }
        if self.git {
            sh(&repo, &["init", "-q", "-b", "main"]);
            sh(&repo, &["config", "user.email", "t@example.com"]);
            sh(&repo, &["config", "user.name", "Test"]);
            sh(&repo, &["config", "commit.gpgsign", "false"]);
            sh(&repo, &["add", "-A"]);
            sh(&repo, &["commit", "-q", "-m", "init"]);
            if self.origin {
                let bare = tmp.path().join("origin.git");
                sh(
                    tmp.path(),
                    &["init", "-q", "--bare", &bare.to_string_lossy()],
                );
                sh(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
                sh(&repo, &["push", "-q", "origin", "main"]);
                sh(&repo, &["fetch", "-q", "origin"]);
            }
            if self.jj {
                jj(&repo, &["git", "init", "--colocate"]);
                jj(&repo, &["config", "set", "--repo", "user.name", "Test"]);
                jj(
                    &repo,
                    &["config", "set", "--repo", "user.email", "t@example.com"],
                );
            }
        }
        let mut config: Config = toml::from_str(self.config)?;
        config.home = tmp.path().join("home");
        let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        // Where the agent runtime records its events (turn checkpoints).
        paseo_core::agent_api::register_events(&mut reg);
        paseo_workspaces::init(&ctx, &mut reg).await?;
        extra(&mut reg);
        ctx.install_registry(reg);
        Ok(Env {
            repo: std::fs::canonicalize(repo)?,
            _tmp: tmp,
            ctx,
        })
    }
}

pub fn client() -> Caller {
    Caller::client("test")
}

pub fn agent(env: &Env, agent_id: &str, workspace_id: &str) -> Caller {
    Caller::Agent {
        name: format!("agent:{agent_id}"),
        agent_id: agent_id.into(),
        workspace_id: workspace_id.into(),
        host: env.ctx.host_id.clone(),
        account_id: None,
        grants: None,
    }
}

impl Env {
    pub async fn call(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.call_as(client(), method, params).await
    }

    pub async fn call_as(&self, caller: Caller, method: &str, params: Value) -> ApiResult<Value> {
        self.ctx
            .call_local(caller, method, params, None, None)
            .await
    }

    /// `ok <result>` or the error code.
    pub async fn code(&self, method: &str, params: Value) -> String {
        match self.call(method, params).await {
            Ok(v) => format!("ok {v}"),
            Err(e) => e.code,
        }
    }

    /// Opens the project folder; returns (project id, main workspace id).
    pub async fn open(&self) -> anyhow::Result<(String, String)> {
        let r = self
            .call("project.open", json!({"path": self.repo}))
            .await?;
        Ok((
            r["project"]["id"].as_str().unwrap_or_default().into(),
            r["workspace"]["id"].as_str().unwrap_or_default().into(),
        ))
    }
}

/// Run git in `dir`; panics on failure.
pub fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => panic!("git {args:?}: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("git {args:?}: {e}"),
    }
}

/// Run jj in `dir` and return its stdout; panics on failure.
pub fn jj(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("jj")
        .args(["--no-pager", "--color", "never"])
        .args(args)
        .current_dir(dir)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => panic!("jj {args:?}: {}", String::from_utf8_lossy(&o.stderr)),
        Err(e) => panic!("jj {args:?}: {e}"),
    }
}

/// jj's workspace names in the repo at `dir`.
pub fn jj_workspaces(dir: &Path) -> Vec<String> {
    jj(
        dir,
        &[
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            "name ++ \"\\n\"",
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

pub fn git_ok(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Write a file, creating its parent directories.
pub fn write(path: &Path, text: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap_or_default();
    }
    std::fs::write(path, text).unwrap_or_default();
}

/// The next delta, skipping other events. The limit is only for a lost event: a
/// busy Mac can take over 10 s to deliver a file event.
pub async fn next_delta(sub: &mut Subscription) -> anyhow::Result<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(30), sub.events.next()).await? {
            Some(SubEvent::Delta { delta, .. }) => return Ok(delta),
            Some(_) => continue,
            None => anyhow::bail!("subscription ended"),
        }
    }
}

/// True when a git status lists `path`.
pub fn has_path(status: &Value, path: &str) -> bool {
    status["files"]
        .as_array()
        .is_some_and(|f| f.iter().any(|x| x["path"] == path))
}
