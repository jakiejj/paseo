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
    pub repo: PathBuf,
    pub ctx: Ctx,
}

pub struct Setup<'a> {
    pub name: &'a str,
    pub git: bool,
    pub jj: bool,
    pub origin: bool,
    pub files: &'a [(&'a str, &'a str)],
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

    pub async fn code(&self, method: &str, params: Value) -> String {
        match self.call(method, params).await {
            Ok(v) => format!("ok {v}"),
            Err(e) => e.code,
        }
    }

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

pub fn write(path: &Path, text: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap_or_default();
    }
    std::fs::write(path, text).unwrap_or_default();
}

pub async fn next_delta(sub: &mut Subscription) -> anyhow::Result<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(30), sub.events.next()).await? {
            Some(SubEvent::Delta { delta, .. }) => return Ok(delta),
            Some(_) => continue,
            None => anyhow::bail!("subscription ended"),
        }
    }
}

pub fn has_path(status: &Value, path: &str) -> bool {
    status["files"]
        .as_array()
        .is_some_and(|f| f.iter().any(|x| x["path"] == path))
}
