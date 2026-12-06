//! A cluster of three real `paseo daemon run` processes driven through the
//! CLI: B joins through A and C through B (A and C are not linked), so calls
//! from A to C hop through B. Covers forwarding of calls and terminals,
//! replicated tokens, a middle host dying and returning, a direct link
//! keeping C reachable without B, and removing B.

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use common::write_config;
use serde_json::{Value, json};
use tokio::process::{Child, Command};

const WAIT: Duration = Duration::from_secs(30);

/// One daemon process with its own home and a fixed port, so a restart keeps
/// the address the cluster record holds.
struct Proc {
    name: &'static str,
    home: PathBuf,
    port: u16,
    child: Option<Child>,
}

impl Proc {
    async fn start(root: &Path, name: &'static str) -> anyhow::Result<Self> {
        let home = root.join(name);
        std::fs::create_dir_all(&home)?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        write_config(&home, &format!("127.0.0.1:{port}"), "")?;
        // `host_name` is a top-level key, so it goes before `[server]`.
        let cfg = std::fs::read_to_string(home.join("config.toml"))?;
        std::fs::write(
            home.join("config.toml"),
            format!("host_name = {name:?}\n{cfg}"),
        )?;
        let mut p = Self {
            name,
            home,
            port,
            child: None,
        };
        p.run().await?;
        Ok(p)
    }

    async fn run(&mut self) -> anyhow::Result<()> {
        let mut c = paseo(&self.home);
        c.args(["daemon", "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.child = Some(c.spawn()?);
        let health = format!("http://127.0.0.1:{}/health", self.port);
        let up = tokio::time::timeout(WAIT, async {
            loop {
                if reqwest::get(&health)
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        if up.is_err() {
            bail!("{} never answered /health", self.name);
        }
        Ok(())
    }

    /// SIGKILL: no farewell, the links just drop.
    async fn kill(&mut self) -> anyhow::Result<()> {
        if let Some(mut c) = self.child.take() {
            c.kill().await?;
        }
        Ok(())
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/ws", self.port)
    }

    /// `paseo --json <args>` against this daemon (its cached CLI token).
    async fn cli(&self, args: &[&str]) -> anyhow::Result<Value> {
        let mut c = paseo(&self.home);
        c.arg("--json").args(args);
        let (code, out, err) = output(c).await?;
        if code != 0 {
            bail!("{} paseo {args:?}: exit {code}: {err}", self.name);
        }
        serde_json::from_str(&out).with_context(|| format!("{args:?}: {out}"))
    }

    async fn id(&self) -> anyhow::Result<String> {
        let info = self.cli(&["call", "host.info"]).await?;
        Ok(info["id"].as_str().context("host id")?.to_string())
    }

    /// `host.list` entry for `id`, as this host sees it.
    async fn host(&self, id: &str) -> anyhow::Result<Value> {
        let hosts = self.cli(&["hosts"]).await?;
        hosts
            .as_array()
            .and_then(|a| a.iter().find(|h| h["id"] == json!(id)).cloned())
            .with_context(|| format!("{id} not in {hosts}"))
    }
}

fn paseo(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_paseo"));
    c.env("PASEO_RS_HOME", home)
        .env_remove("PASEO_URL")
        .env_remove("PASEO_TOKEN")
        .env_remove(paseo_core::config::LISTEN_ENV)
        .env_remove("JOURNAL_STREAM")
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    c
}

async fn output(mut c: Command) -> anyhow::Result<(i32, String, String)> {
    let o = tokio::time::timeout(WAIT, c.output()).await??;
    Ok((
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    ))
}

/// `host.info` on the daemon at `url` with a token it did not issue itself.
async fn info_with(home: &Path, url: &str, token: &str) -> anyhow::Result<Value> {
    let mut c = paseo(home);
    c.args([
        "--json",
        "--url",
        url,
        "--token",
        token,
        "call",
        "host.info",
    ]);
    let (code, out, err) = output(c).await?;
    if code != 0 {
        bail!("host.info at {url}: {err}");
    }
    Ok(serde_json::from_str(&out)?)
}

async fn eventually<F, Fut>(what: &str, mut check: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut last = None;
    loop {
        match check().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => last = Some(e),
        }
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for {what}; last error: {last:?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Is `id` reachable from `from` at `hops` (`None`: unreachable)?
async fn route_is(from: &Proc, id: &str, hops: Option<u64>) -> anyhow::Result<bool> {
    let h = from.host(id).await?;
    Ok(match hops {
        Some(n) => h["reachable"] == json!(true) && h["hops"] == json!(n),
        None => h["reachable"] == json!(false),
    })
}

#[tokio::test]
async fn three_daemon_processes_form_a_cluster() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Proc::start(root, "a").await?;
    let mut b = Proc::start(root, "b").await?;
    let c = Proc::start(root, "c").await?;

    // Join: B through A, C through B.
    a.cli(&["cluster", "create", "demo"]).await?;
    let code = a.cli(&["cluster", "invite"]).await?;
    b.cli(&["cluster", "join", code["code"].as_str().context("code")?])
        .await?;
    let code = b.cli(&["cluster", "invite"]).await?;
    let rec = c
        .cli(&["cluster", "join", code["code"].as_str().context("code")?])
        .await?;
    assert_eq!(rec["links"].as_array().map(Vec::len), Some(2), "{rec}");
    let (a_id, b_id, c_id) = (a.id().await?, b.id().await?, c.id().await?);

    eventually("A sees B at 1 hop and C at 2", || async {
        Ok(route_is(&a, &b_id, Some(1)).await? && route_is(&a, &c_id, Some(2)).await?)
    })
    .await?;
    eventually("C sees A at 2 hops", || route_is(&c, &a_id, Some(2))).await?;

    // A project, a workspace and a terminal on C, made through A (via B).
    let repo = common::init_repo(&root.join("c-src"))?;
    let repo = repo.to_str().context("repo path")?;
    let opened = a.cli(&["--host", "c", "project", "open", repo]).await?;
    let project = opened["project"]["id"].as_str().context("project")?;
    let ws = a
        .cli(&[
            "--host",
            "c",
            "workspace",
            "create",
            "--project",
            project,
            "--title",
            "remote",
        ])
        .await?;
    let ws = ws["id"].as_str().context("workspace")?.to_string();
    assert!(
        c.cli(&["workspace", "ls"]).await?.to_string().contains(&ws),
        "the workspace lives on C"
    );
    let term = a
        .cli(&[
            "--host",
            &c_id,
            "terminal",
            "create",
            "--workspace",
            &ws,
            "--",
            "sh",
        ])
        .await?;
    let term = term["id"].as_str().context("terminal")?.to_string();
    let input = json!({"id": term, "data": "echo forwarded-$((6*7))\r"}).to_string();
    a.cli(&["--host", "c", "call", "terminal.input", &input])
        .await?;
    eventually("command output captured through A", || async {
        let screen = a
            .cli(&["--host", "c", "terminal", "capture", &term])
            .await?;
        Ok(screen.to_string().contains("forwarded-42"))
    })
    .await?;

    // A token issued on A works on B and C directly once replicated.
    let tok = a.cli(&["token", "issue", "--name", "phone-a"]).await?;
    let tok = tok["token"].as_str().context("token")?.to_string();
    for p in [&b, &c] {
        eventually("A's token replicated", || async {
            Ok(info_with(&a.home, &p.url(), &tok).await?["id"] == json!(p.id().await?))
        })
        .await?;
    }

    // B dies: C drops out of A's routing. B returns: so does C.
    b.kill().await?;
    eventually("C unreachable from A without B", || {
        route_is(&a, &c_id, None)
    })
    .await?;
    let err = a
        .cli(&["--host", "c", "terminal", "ls"])
        .await
        .err()
        .context("a call to C without a path succeeded")?;
    assert!(err.to_string().contains("unavailable"), "{err}");
    b.run().await?;
    eventually("C reachable again through B", || {
        route_is(&a, &c_id, Some(2))
    })
    .await?;
    let screen = a
        .cli(&["--host", "c", "terminal", "capture", &term])
        .await?;
    assert!(screen.to_string().contains("forwarded-42"), "{screen}");

    // A direct A–C link: B dying no longer matters.
    a.cli(&["cluster", "link", &c.url()]).await?;
    eventually("C one hop from A", || route_is(&a, &c_id, Some(1))).await?;
    b.kill().await?;
    eventually("B down", || route_is(&a, &b_id, None)).await?;
    for (from, to) in [(&a, &c_id), (&c, &a_id)] {
        eventually("A and C still reach each other", || {
            route_is(from, to, Some(1))
        })
        .await?;
    }
    a.cli(&["--host", "c", "terminal", "capture", &term])
        .await?;

    // Remove B (B is back up, then removed): tokens B issued stop working on
    // A and C, B forgets the cluster, and A–C stays linked even though B
    // minted C's link token when C joined through it.
    b.run().await?;
    eventually("B back", || route_is(&a, &b_id, Some(1))).await?;
    let tok_b = b.cli(&["token", "issue", "--name", "phone-b"]).await?;
    let tok_b = tok_b["token"].as_str().context("token")?.to_string();
    for p in [&a, &c] {
        eventually("B's token replicated", || async {
            Ok(info_with(&a.home, &p.url(), &tok_b).await.is_ok())
        })
        .await?;
    }
    // By name, like `--host`.
    let rec = a.cli(&["cluster", "remove", "b"]).await?;
    assert!(
        rec["members"].as_array().is_some_and(|m| m
            .iter()
            .any(|m| m["host_id"] == json!(b_id) && m["removed"] == json!(true))),
        "{rec}"
    );
    for p in [&a, &c] {
        eventually("B's token refused", || async {
            Ok(info_with(&a.home, &p.url(), &tok_b).await.is_err())
        })
        .await?;
    }
    eventually("B forgot the cluster", || async {
        Ok(b.cli(&["cluster", "get"]).await.is_err())
    })
    .await?;
    // The removed host keeps its own tokens valid on itself.
    info_with(&a.home, &b.url(), &tok_b).await?;
    for (from, to) in [(&a, &c_id), (&c, &a_id)] {
        eventually("A and C reach each other after B's removal", || {
            route_is(from, to, Some(1))
        })
        .await?;
    }
    let info = c.cli(&["--host", "a", "call", "host.info"]).await?;
    assert_eq!(info["id"], json!(a_id));
    // A's token still works everywhere that is left.
    info_with(&a.home, &c.url(), &tok).await?;
    Ok(())
}
