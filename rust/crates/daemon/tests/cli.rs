//! The `paseo` binary against a real daemon: single instance, stop, the log
//! file, `sub` ending on revoke, `terminal attach`, `--json` and broken pipes.

mod common;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use common::{Daemon, write_config};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const WAIT: Duration = Duration::from_secs(30);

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

#[tokio::test]
async fn daemon_is_single_instance_logs_and_stops() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    write_config(home, &format!("127.0.0.1:{port}"), "")?;

    let mut first = paseo(home);
    first.args(["daemon", "run"]).stderr(Stdio::null());
    let mut first = first.spawn()?;
    let health = format!("http://127.0.0.1:{port}/health");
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
    assert!(up.is_ok(), "daemon never answered /health");
    let pid = first.id().context("pid")?;
    assert_eq!(paseo_daemon::pidfile::running(home)?, Some(pid));

    let mut second = paseo(home);
    second.args(["daemon", "run"]);
    let (code, _, err) = output(second).await?;
    assert_ne!(code, 0);
    assert!(err.contains("already running"), "{err}");
    assert!(err.contains(&format!("pid {pid}")), "{err}");

    let mut status = paseo(home);
    status.args(["--json", "daemon", "status"]);
    let (code, out, err) = output(status).await?;
    assert_eq!(code, 0, "{err}");
    let info: Value = serde_json::from_str(&out)?;
    assert_eq!(info["pid"], json!(pid), "{out}");
    assert_eq!(info["home"], json!(home.display().to_string()), "{out}");

    let mut stop = paseo(home);
    stop.args(["daemon", "stop"]);
    let (code, out, err) = output(stop).await?;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(&format!("stopped the daemon (pid {pid})")),
        "{out}"
    );
    let exit = tokio::time::timeout(WAIT, first.wait()).await??;
    assert!(exit.success(), "graceful stop exits 0: {exit:?}");

    let log = std::fs::read_to_string(home.join(paseo_daemon::logfile::LOG_FILE))?;
    assert!(log.contains("listening on"), "{log}");
    assert!(log.contains("stopped"), "{log}");
    assert!(!log.contains("\x1b["), "no ANSI colors in the file");

    let mut again = paseo(home);
    again.args(["--json", "daemon", "stop"]);
    let (code, out, _) = output(again).await?;
    assert_eq!(code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&out)?,
        json!({ "stopped": null })
    );

    let mut status = paseo(home);
    status.args(["daemon", "status"]);
    let (code, _, err) = output(status).await?;
    assert_ne!(code, 0);
    assert!(err.contains("no daemon is running"), "{err}");
    Ok(())
}

/// The CLI pointed at `d` with its token.
fn cli(d: &Daemon, args: &[&str]) -> Command {
    let mut c = paseo(&d.home);
    c.args(["--url", &d.url, "--token", &d.token]).args(args);
    c
}

#[tokio::test]
async fn sub_exits_nonzero_when_its_token_is_revoked() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let mut c = cli(&d, &["sub", "agents"]);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let stdout = child.stdout.take().context("stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let first = tokio::time::timeout(WAIT, lines.next_line())
        .await??
        .context("no first line")?;
    assert!(first.contains("snapshot"), "{first}");
    d.ctx.auth.revoke(common::TOKEN_NAME).await?;
    let (exit, err) = finish(&mut child).await?;
    assert_eq!(exit.code(), Some(1));
    assert!(err.contains("token revoked"), "{err}");
    Ok(())
}

/// Wait for `child` to exit; its status and stderr.
async fn finish(child: &mut Child) -> anyhow::Result<(std::process::ExitStatus, String)> {
    let exit = tokio::time::timeout(WAIT, child.wait()).await??;
    let mut err = String::new();
    child
        .stderr
        .take()
        .context("stderr")?
        .read_to_string(&mut err)
        .await?;
    Ok((exit, err))
}

async fn read_until(child: &mut Child, buf: &mut Vec<u8>, needle: &str) -> anyhow::Result<()> {
    let stdout = child.stdout.as_mut().context("stdout")?;
    let found = tokio::time::timeout(WAIT, async {
        let mut chunk = [0u8; 4096];
        while !String::from_utf8_lossy(buf).contains(needle) {
            let n = stdout.read(&mut chunk).await?;
            if n == 0 {
                bail!("stdout closed");
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    })
    .await;
    match found {
        Ok(r) => r,
        Err(_) => bail!(
            "{needle:?} not in output: {:?}",
            String::from_utf8_lossy(buf)
        ),
    }
}

#[tokio::test]
async fn terminal_attach_json_and_broken_pipe() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let repo = common::init_repo(&d.home)?;
    let client = d.client().await?;
    let opened = client
        .call("project.open", json!({ "path": repo }), None)
        .await?;
    let ws = opened["workspace"]["id"].clone();
    let ws = ws.as_str().context("workspace id")?;
    let (code, out, err) = output(cli(
        &d,
        &[
            "--json",
            "terminal",
            "create",
            "--workspace",
            ws,
            "--title",
            "attach-test",
            "--",
            "cat",
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    let term: Value = serde_json::from_str(&out)?;
    let id = term["id"].as_str().context("terminal id")?.to_string();

    // `terminal create` runs the command after `--` with its args; `kill` ends it.
    let (code, out, err) = output(cli(
        &d,
        &[
            "terminal",
            "create",
            "--workspace",
            ws,
            "--",
            "sleep",
            "300",
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("ID") && out.contains("running"), "{out}");
    let sleeper = out
        .lines()
        .nth(1)
        .and_then(|l| l.split_whitespace().next())
        .context("terminal id in table")?
        .to_string();
    let (code, out, err) = output(cli(&d, &["terminal", "kill", &sleeper])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(&sleeper) && out.contains("exited"), "{out}");

    // --json and the table agree.
    let (code, out, err) = output(cli(&d, &["--json", "terminal", "ls"])).await?;
    assert_eq!(code, 0, "{err}");
    let list: Value = serde_json::from_str(&out)?;
    assert!(
        list.as_array()
            .is_some_and(|l| l.iter().any(|t| t["id"] == id.as_str()))
    );
    let (code, out, _) = output(cli(&d, &["terminal", "ls"])).await?;
    assert_eq!(code, 0);
    assert!(out.starts_with("ID"), "{out}");
    assert!(out.contains(&id) && out.contains("running") && out.contains("attach-test"));
    let (code, out, _) = output(cli(&d, &["agent", "ls", "--json"])).await?;
    assert_eq!(code, 0);
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!([]));
    let (code, out, _) = output(cli(&d, &["attention", "--json"])).await?;
    assert_eq!(code, 0);
    assert!(serde_json::from_str::<Value>(&out)?.is_array());

    // Attach with piped stdin: input reaches `cat`, its echo comes back, Ctrl-] detaches.
    let mut c = cli(&d, &["terminal", "attach", &id]);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    stdin.write_all("attach-ping é\n".as_bytes()).await?;
    let mut seen = Vec::new();
    read_until(&mut child, &mut seen, "attach-ping é").await?;
    stdin.write_all(&[paseo_daemon::attach::DETACH_KEY]).await?;
    let (exit, err) = finish(&mut child).await?;
    assert!(exit.success(), "{exit:?} {err}");
    assert!(
        err.contains(&format!("detached from {id} (still running)")),
        "{err}"
    );

    // Attaching to a terminal that goes away ends with a message and exit 1.
    let mut c = cli(&d, &["terminal", "attach", &id]);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let _keep_stdin_open = child.stdin.take();
    let mut seen = Vec::new();
    // The replay of the screen arrives first.
    read_until(&mut child, &mut seen, "attach-ping").await?;
    client
        .call("terminal.remove", json!({ "id": id }), None)
        .await?;
    let (exit, err) = finish(&mut child).await?;
    assert_eq!(exit.code(), Some(1), "{err}");
    assert!(err.contains("terminal closed"), "{err}");

    // A reader that goes away early is not a panic.
    let mut c = cli(&d, &["methods"]);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn()?;
    drop(child.stdout.take());
    let (exit, err) = finish(&mut child).await?;
    assert!(exit.success(), "{exit:?} {err}");
    assert!(!err.contains("panicked"), "{err}");
    client.close();
    Ok(())
}

/// `daemon status` does not wait for provider catalog probes: a provider
/// whose adapter never answers would hold `provider.list` for seconds.
#[tokio::test]
async fn daemon_status_does_not_wait_for_provider_probes() -> anyhow::Result<()> {
    let d = Daemon::start_with(|_| {
        "[agents.providers.slow]\ncommand = \"sleep\"\nargs = [\"30\"]\n".into()
    })
    .await?;
    let started = std::time::Instant::now();
    let (code, out, err) = output(cli(&d, &["--json", "daemon", "status"])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "status took {:?}",
        started.elapsed()
    );
    let info: Value = serde_json::from_str(&out)?;
    assert!(info["providers"].is_array(), "{out}");
    // Once the slow call answers, status reports the provider.
    let client = d.client().await?;
    let seen = tokio::time::timeout(WAIT, async {
        loop {
            let s = client.call("daemon.status", json!({}), None).await?;
            let slow = s["providers"]
                .as_array()
                .and_then(|l| l.iter().find(|p| p["id"] == "slow").cloned());
            if let Some(p) = slow {
                return anyhow::Ok(p);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await??;
    assert_eq!(seen["on_path"], json!(true), "{seen}");
    client.close();
    Ok(())
}

/// The app rewrites loopback IPs to `localhost`, so the login link must use
/// `localhost` or its cookie is never sent.
#[tokio::test]
async fn web_login_link_uses_localhost_for_loopback() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let port = d.addr.rsplit_once(':').context("port")?.1;
    let (code, out, err) = output(cli(&d, &["token", "issue", "--name", "web", "--web"])).await?;
    assert_eq!(code, 0, "{err}");
    let link = out.trim();
    let prefix = format!("http://localhost:{port}/login?code=");
    assert!(link.starts_with(&prefix), "{link}");
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // The link shows a confirm page; the same-origin POST sets the cookie.
    let page = http.get(link).send().await?;
    assert_eq!(page.status(), 200);
    assert!(page.headers().get(reqwest::header::SET_COOKIE).is_none());
    let code_param = link.strip_prefix(&prefix).context("code")?.to_string();
    let r = http
        .post(format!("http://localhost:{port}/login"))
        .header("origin", format!("http://localhost:{port}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("code={code_param}"))
        .send()
        .await?;
    let cookie = r
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|c| c.to_str().ok())
        .unwrap_or_default();
    assert!(cookie.contains("paseo_token="), "{:?}", r.headers());
    Ok(())
}

/// `project trust` trusts the hash `project.trust.status` returned; the
/// agent commands added for v1 reach their methods.
#[tokio::test]
async fn project_trust_and_agent_commands() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let repo = common::init_repo(&d.home)?;
    std::fs::create_dir_all(repo.join(".paseo"))?;
    std::fs::write(
        repo.join(".paseo/config.toml"),
        "[scripts]\ndev = \"echo dev\"\n",
    )?;
    let repo_s = repo.to_str().context("repo path")?;

    let (code, out, err) = output(cli(&d, &["project", "trust", "--status", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("not trusted (scripts)"), "{out}");
    let (code, out, err) = output(cli(&d, &["project", "trust", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("trusted") && out.contains("scripts"), "{out}");
    let (code, out, err) =
        output(cli(&d, &["--json", "project", "trust", "--status", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out)?["trusted"],
        json!(true),
        "{out}"
    );
    let (code, _, err) = output(cli(&d, &["project", "trust", "--revoke", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = output(cli(&d, &["project", "trust", "--status", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("not trusted"), "{out}");

    let (code, out, err) = output(cli(
        &d,
        &[
            "--json",
            "agent",
            "sessions",
            "--cwd",
            repo_s,
            "--provider",
            "claude",
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!([]));
    let (code, out, err) = output(cli(&d, &["agent", "permissions"])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("AGENT"), "{out}");
    let (code, _, err) = output(cli(&d, &["agent", "options", "agt_missing"])).await?;
    assert_ne!(code, 0);
    assert!(err.contains("agt_missing"), "{err}");
    let (code, _, err) = output(cli(
        &d,
        &[
            "agent",
            "set-option",
            "agt_missing",
            "thought_level",
            "high",
        ],
    ))
    .await?;
    assert_ne!(code, 0);
    assert!(err.contains("agt_missing"), "{err}");
    Ok(())
}

#[tokio::test]
async fn help_hides_unset_env_values() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut c = paseo(tmp.path());
    c.arg("--help");
    let (code, out, err) = output(c).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("PASEO_URL"), "{out}");
    assert!(!out.contains("PASEO_URL="), "{out}");
    Ok(())
}

#[tokio::test]
async fn project_and_workspace_commands() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let repo = common::init_repo(&d.home)?;
    let repo_s = repo.to_str().context("repo path")?;
    let json_of = |out: &str| serde_json::from_str::<Value>(out).context(out.to_string());

    let (code, out, err) = output(cli(&d, &["--json", "project", "open", repo_s])).await?;
    assert_eq!(code, 0, "{err}");
    let opened = json_of(&out)?;
    let project = opened["project"]["id"].as_str().context("project id")?;
    let main_ws = opened["workspace"]["id"].as_str().context("workspace id")?;

    let (code, out, err) = output(cli(&d, &["project", "ls"])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("ID"), "{out}");
    assert!(out.contains(project), "{out}");

    let (code, out, err) = output(cli(
        &d,
        &[
            "--json",
            "workspace",
            "create",
            "--project",
            project,
            "--branch",
            "feat-x",
            "--title",
            "Feat X",
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    let ws = json_of(&out)?;
    assert_eq!(ws["branch"], json!("feat-x"), "{out}");
    assert_eq!(ws["title"], json!("Feat X"), "{out}");
    let wid = ws["id"].as_str().context("new workspace id")?;

    let (code, out, err) = output(cli(&d, &["workspace", "ls", "--project", project])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(wid) && out.contains(main_ws), "{out}");

    let (code, out, err) = output(cli(&d, &["--json", "workspace", "archive", wid])).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(json_of(&out)?["archived"], json!(true), "{out}");

    let (code, out, _) = output(cli(&d, &["workspace", "ls"])).await?;
    assert_eq!(code, 0);
    assert!(
        !out.contains(wid),
        "archived workspace listed without -a: {out}"
    );
    let (code, out, _) = output(cli(&d, &["workspace", "ls", "-a"])).await?;
    assert_eq!(code, 0);
    assert!(out.contains(wid) && out.contains("(archived)"), "{out}");
    Ok(())
}

/// With `--host` a path is on that host: the local working directory is not
/// sent, and a relative path is refused.
#[tokio::test]
async fn host_commands_need_an_absolute_path() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    for args in [
        &["--host", "hst_other", "project", "open"][..],
        &["--host", "hst_other", "project", "open", "rel/dir"],
        &["--host", "hst_other", "terminal", "create"],
    ] {
        let (code, _, err) = output(cli(&d, args)).await?;
        assert_ne!(code, 0, "{args:?}");
        assert!(
            err.contains("absolute path on that host"),
            "{args:?}: {err}"
        );
    }
    Ok(())
}

/// A terminal started by the real `paseo` daemon finds that same binary
/// first: its directory leads `PATH`, so `paseo` inside resolves to it.
#[cfg(unix)]
#[tokio::test]
async fn terminals_run_the_daemons_own_paseo() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    write_config(home, &format!("127.0.0.1:{port}"), "")?;
    let mut daemon = paseo(home);
    // A PATH that does not start with the binary's directory, as a login
    // shell's would not.
    daemon
        .args(["daemon", "run"])
        .env("PATH", "/usr/bin:/bin")
        .stderr(Stdio::null());
    let mut daemon = daemon.spawn()?;
    let health = format!("http://127.0.0.1:{port}/health");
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
    assert!(up.is_ok(), "daemon never answered /health");
    let url = format!("ws://127.0.0.1:{port}/ws");
    let run = |args: &[&str]| {
        let mut c = paseo(home);
        c.args(["--url", &url]).args(args);
        c
    };

    let repo = common::init_repo(home)?;
    let (code, out, err) = output(run(&[
        "--json",
        "project",
        "open",
        repo.to_str().context("repo path")?,
    ]))
    .await?;
    assert_eq!(code, 0, "{err}");
    let opened: Value = serde_json::from_str(&out).context(out.clone())?;
    let ws = opened["workspace"]["id"].as_str().context("workspace id")?;
    let script = r#"printf 'FIRST=%s\nPASEO=%s\nPID=%s\nEND\n' "${PATH%%:*}" "$(command -v paseo)" $$; exec cat"#;
    let (code, out, err) = output(run(&[
        "--json",
        "terminal",
        "create",
        "--workspace",
        ws,
        "--",
        "sh",
        "-c",
        script,
    ]))
    .await?;
    assert_eq!(code, 0, "{err}");
    let term: Value = serde_json::from_str(&out).context(out.clone())?;
    let id = term["id"].as_str().context("terminal id")?;

    // Attaching replays the screen (after its escape codes), which holds
    // the script's output.
    let mut c = run(&["terminal", "attach", id]);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let mut seen = Vec::new();
    read_until(&mut child, &mut seen, "END").await?;
    stdin.write_all(&[paseo_daemon::attach::DETACH_KEY]).await?;
    let (exit, err) = finish(&mut child).await?;
    assert!(exit.success(), "{exit:?} {err}");

    let screen = String::from_utf8_lossy(&seen).into_owned();
    let field = |name: &str| {
        screen
            .lines()
            .find_map(|l| l.split_once(name).map(|(_, v)| v.trim().to_string()))
            .with_context(|| format!("no {name} in {screen:?}"))
    };
    let bin = std::fs::canonicalize(env!("CARGO_BIN_EXE_paseo"))?;
    let dir = bin.parent().context("binary dir")?;
    assert_eq!(std::fs::canonicalize(field("FIRST=")?)?, dir, "{screen:?}");
    assert_eq!(std::fs::canonicalize(field("PASEO=")?)?, bin, "{screen:?}");
    // `exec cat` keeps the shell's pid.
    let pid = field("PID=")?;
    let alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    assert!(alive(&pid), "terminal child {pid} should run");

    let (code, _, err) = output(run(&["daemon", "stop"])).await?;
    assert_eq!(code, 0, "{err}");
    let exit = tokio::time::timeout(WAIT, daemon.wait()).await??;
    assert!(exit.success(), "graceful stop exits 0: {exit:?}");
    // Shutdown hangs up every terminal (4.1.25).
    let gone = tokio::time::timeout(WAIT, async {
        while alive(&pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(gone.is_ok(), "terminal child {pid} outlived the daemon");
    Ok(())
}

fn free_port() -> anyhow::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

async fn health(port: u16) -> bool {
    reqwest::get(format!("http://127.0.0.1:{port}/health"))
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// `paseo daemon run` with `envs` and `args`, once every port in `up` answers /health.
async fn run_daemon(
    home: &Path,
    envs: &[(&str, &str)],
    args: &[&str],
    up: &[u16],
) -> anyhow::Result<Child> {
    let mut c = paseo(home);
    c.args(["daemon", "run"])
        .args(args)
        .envs(envs.iter().copied())
        .stderr(Stdio::null());
    let child = c.spawn()?;
    tokio::time::timeout(WAIT, async {
        for &p in up {
            while !health(p).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
    .await
    .with_context(|| format!("daemon never answered /health on {up:?}"))?;
    Ok(child)
}

async fn stop_daemon(home: &Path, mut child: Child) -> anyhow::Result<()> {
    let mut stop = paseo(home);
    stop.args(["daemon", "stop"]);
    let (code, _, err) = output(stop).await?;
    assert_eq!(code, 0, "{err}");
    tokio::time::timeout(WAIT, child.wait()).await??;
    Ok(())
}

/// `[server] listen` takes a list and the daemon binds each address;
/// `--listen` beats `PASEO_LISTEN`, which beats the file.
#[tokio::test]
async fn listen_addresses_and_their_precedence() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let [a, b, c, d, e] = [
        free_port()?,
        free_port()?,
        free_port()?,
        free_port()?,
        free_port()?,
    ];
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[server]\nlisten = [\"127.0.0.1:{a}\", \"127.0.0.1:{b}\"]\n[skills]\ntargets = []\n"
        ),
    )?;

    let child = run_daemon(home, &[], &[], &[a, b]).await?;
    stop_daemon(home, child).await?;

    // The env var replaces the file's addresses for every command: `pair`
    // (no daemon running) prints its first address.
    let mut pair = paseo(home);
    pair.env("PASEO_LISTEN", format!("127.0.0.1:{c}, 127.0.0.1:{d}"))
        .args(["--json", "pair", "--name", "env"]);
    let (code, out, err) = output(pair).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out)?["address"],
        json!(format!("127.0.0.1:{c}"))
    );

    // The flag (repeated, or a comma list) beats the env var.
    let listen = format!("127.0.0.1:{d},127.0.0.1:{e}");
    let env = format!("127.0.0.1:{c}");
    let child = run_daemon(
        home,
        &[("PASEO_LISTEN", &env)],
        &["--listen", &listen],
        &[d, e],
    )
    .await?;
    for p in [a, b, c] {
        assert!(!health(p).await, "port {p} answered");
    }
    stop_daemon(home, child).await?;
    Ok(())
}

/// `daemon run --allow-origin` adds exact origins to `[server] allowed_origins`
/// (the desktop app passes `paseo://app`); other foreign origins stay refused.
#[tokio::test]
async fn allow_origin_flag_admits_that_origin_only() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let port = free_port()?;
    std::fs::write(
        home.join("config.toml"),
        format!("[server]\nlisten = \"127.0.0.1:{port}\"\n[skills]\ntargets = []\n"),
    )?;
    let mut issue = paseo(home);
    issue.args(["--json", "token", "issue", "--name", "desktop"]);
    let (code, out, err) = output(issue).await?;
    assert_eq!(code, 0, "{err}");
    let token = serde_json::from_str::<Value>(&out)?["token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let child = run_daemon(home, &[], &["--allow-origin", "paseo://app"], &[port]).await?;
    let upgrade = |origin: &'static str| {
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/ws?token={token}"))
            .header("Host", format!("localhost:{port}"))
            .header("Origin", origin)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
    };
    assert_eq!(upgrade("paseo://app").await?.status().as_u16(), 101);
    assert_eq!(upgrade("paseo://evil").await?.status().as_u16(), 403);
    assert_eq!(upgrade("https://example.com").await?.status().as_u16(), 403);
    stop_daemon(home, child).await?;
    Ok(())
}

/// A misspelled key stops the daemon with an error naming it, in `[server]`,
/// in a feature crate's section, and at the top level.
#[tokio::test]
async fn config_typos_refuse_to_start() -> anyhow::Result<()> {
    for (config, needle) in [
        ("[server]\nlistne = \"127.0.0.1:0\"\n", "listne"),
        (
            "[server]\nlisten = \"127.0.0.1:0\"\n[terminals]\nidle_mss = 5\n",
            "idle_mss",
        ),
        (
            "[server]\nlisten = \"127.0.0.1:0\"\n[agents.providers.x]\ncommand = \"x\"\nargz = []\n",
            "argz",
        ),
        (
            "[server]\nlisten = \"127.0.0.1:0\"\n[agent]\nprobe = false\n",
            "agent",
        ),
    ] {
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join("config.toml"), config)?;
        let mut run = paseo(tmp.path());
        run.args(["daemon", "run"]);
        let (code, _, err) = output(run).await?;
        assert_ne!(code, 0, "{config}");
        assert!(err.contains(&format!("`{needle}`")), "{config}: {err}");
    }
    Ok(())
}

/// `debug dump` reads the database without the daemon's help and hides secrets.
#[tokio::test]
async fn debug_dump_prints_tables_and_redacts_secrets() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    d.ctx
        .db
        .kv_set("cluster.link_secret", "s3cret-link")
        .await?;
    let (code, out, err) = output({
        let mut c = paseo(&d.home);
        c.args(["debug", "dump"]);
        c
    })
    .await?;
    assert_eq!(code, 0, "{err}");
    let dump: Value = serde_json::from_str(&out)?;
    let tokens = dump["tokens"].as_array().context("tokens")?;
    let test = tokens
        .iter()
        .find(|t| t["name"] == common::TOKEN_NAME)
        .context("test token")?;
    assert_eq!(test["hash"], json!(paseo_daemon::dump::REDACTED));
    assert!(dump["kv"].is_array() && dump["meta"].is_array(), "{out}");
    let secret = dump["kv"]
        .as_array()
        .and_then(|kv| kv.iter().find(|r| r["k"] == "cluster.link_secret"))
        .context("link secret row")?;
    assert_eq!(secret["v"], json!(paseo_daemon::dump::REDACTED));
    assert!(!out.contains(&d.token) && !out.contains("s3cret-link"));

    let mut only = paseo(&d.home);
    only.args(["debug", "dump", "tokens"]);
    let (code, out, err) = output(only).await?;
    assert_eq!(code, 0, "{err}");
    let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(&out)?
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["tokens"]);

    let mut bad = paseo(&d.home);
    bad.args(["debug", "dump", "nope"]);
    let (code, _, err) = output(bad).await?;
    assert_ne!(code, 0);
    assert!(err.contains("no table `nope`"), "{err}");
    Ok(())
}

/// `paseo call` prints the method's result as JSON.
#[tokio::test]
async fn call_prints_the_result() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let (code, out, err) = output(cli(&d, &["call", "host.info"])).await?;
    assert_eq!(code, 0, "{err}");
    let info: Value = serde_json::from_str(&out)?;
    assert_eq!(info["id"], json!(d.ctx.host_id), "{out}");

    let (code, out, err) =
        output(cli(&d, &["call", "token.issue", r#"{"name":"via-call"}"#])).await?;
    assert_eq!(code, 0, "{err}");
    let issued: Value = serde_json::from_str(&out)?;
    assert!(
        issued["token"].as_str().is_some_and(|t| !t.is_empty()),
        "{out}"
    );
    assert!(
        d.ctx
            .auth
            .list()
            .await?
            .iter()
            .any(|t| t.name == "via-call"),
        "the call reached the daemon"
    );

    let (code, _, err) = output(cli(&d, &["call", "no.such_method"])).await?;
    assert_ne!(code, 0);
    assert!(!err.is_empty());
    Ok(())
}

/// `token issue`, `list` and `revoke` through the daemon; a revoked token
/// can no longer connect.
#[tokio::test]
async fn token_issue_list_revoke() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let (code, out, err) = output(cli(&d, &["token", "issue", "--name", "phone"])).await?;
    assert_eq!(code, 0, "{err}");
    let token = out.trim().to_string();
    paseo_core::client::Client::connect(&d.url, &token)
        .await?
        .shutdown()
        .await;

    let (code, out, err) = output(cli(&d, &["--json", "token", "list"])).await?;
    assert_eq!(code, 0, "{err}");
    let list: Value = serde_json::from_str(&out)?;
    let phone = list
        .as_array()
        .and_then(|l| l.iter().find(|t| t["name"] == "phone"))
        .context("phone listed")?;
    assert!(phone["revoked_at"].is_null(), "{phone}");
    assert!(!out.contains(&token), "list never shows a token");

    let (code, _, err) = output(cli(&d, &["token", "revoke", "phone"])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(
        paseo_core::client::Client::connect(&d.url, &token)
            .await
            .is_err(),
        "a revoked token is refused"
    );
    let (_, out, _) = output(cli(&d, &["--json", "token", "list"])).await?;
    let list: Value = serde_json::from_str(&out)?;
    assert!(
        list.as_array()
            .and_then(|l| l.iter().find(|t| t["name"] == "phone"))
            .is_some_and(|t| !t["revoked_at"].is_null()),
        "{list}"
    );
    Ok(())
}
