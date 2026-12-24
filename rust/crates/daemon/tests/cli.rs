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
        .env_remove("PASEO_AGENT_ID")
        .env_remove(paseo_jj::agents::ENV_AGENT)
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
async fn agent_shells_cannot_use_device_cli() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("unused");
    for key in ["PASEO_AGENT_ID", paseo_jj::agents::ENV_AGENT] {
        let mut cmd = paseo(&home);
        cmd.env(key, "agent").args(["workspace", "create"]);
        let (code, _, err) = output(cmd).await?;
        assert_eq!(code, 1);
        assert!(err.contains("Paseo MCP"), "{err}");
        assert!(!home.exists());
    }
    let mut human = paseo(&home);
    human.arg("--version");
    assert_eq!(output(human).await?.0, 0);
    Ok(())
}

#[tokio::test]
async fn a_blank_home_is_the_default_home() -> anyhow::Result<()> {
    for blank in ["", " \t\n "] {
        let tmp = tempfile::tempdir()?;
        let user = tmp.path().join("user");
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(&user)?;
        std::fs::create_dir_all(&cwd)?;
        let run = |args: &[&str]| {
            let mut c = paseo(Path::new(blank));
            c.env("HOME", &user).current_dir(&cwd).args(args);
            output(c)
        };
        // Loading the config creates the home.
        let (_, out, err) = run(&["daemon", "install", "--print"]).await?;
        assert!(out.contains("daemon"), "{err}");
        assert!(!out.contains("PASEO_RS_HOME"), "{out}");
        assert!(user.join(".paseo-rs").is_dir(), "{err}");
        assert_eq!(std::fs::read_dir(&cwd)?.count(), 0, "{blank:?}");
    }
    Ok(())
}

#[tokio::test]
async fn relay_pair_turns_the_relay_on_only_when_told() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    // Nothing answers on port 1, so the daemon never leaves this machine.
    let relay = "[relay]\nendpoint = \"127.0.0.1:1\"\nuse_tls = false\n";
    write_config(home, &format!("127.0.0.1:{port}"), relay)?;
    let mut daemon = paseo(home);
    daemon.args(["daemon", "run"]).stderr(Stdio::null());
    let mut daemon = daemon.spawn()?;
    let run = |args: &[&str]| {
        let mut c = paseo(home);
        c.args(args);
        output(c)
    };
    let enabled = || async {
        let (code, out, err) = run(&["--json", "relay", "status"]).await?;
        anyhow::ensure!(code == 0, "{err}");
        anyhow::Ok(serde_json::from_str::<Value>(&out)?["enabled"] == json!(true))
    };
    tokio::time::timeout(WAIT, async {
        while enabled().await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;

    let (code, out, err) = run(&["relay", "pair"]).await?;
    assert_ne!(code, 0);
    assert!(err.contains("relay pair --enable"), "{err}");
    assert!(!out.contains("offer="), "a link for a relay that is off");
    assert!(!enabled().await?);

    let (code, out, err) = run(&["--json", "relay", "pair", "--enable"]).await?;
    assert_eq!(code, 0, "{err}");
    let offer: Value = serde_json::from_str(&out)?;
    let url = offer["url"].as_str().context("url")?;
    assert!(url.starts_with("paseo-rs://pair#offer="));
    assert!(enabled().await?);
    assert_eq!(run(&["relay", "pair"]).await?.0, 0);
    daemon.kill().await?;
    Ok(())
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
        "[agents]\nprobe = true\n\
         [agents.providers.codex]\ncommand = \"paseo-test-no-codex\"\n\
         [agents.providers.claude]\ncommand = \"paseo-test-no-claude\"\n\
         [agents.providers.slow]\ncommand = \"sleep\"\nargs = [\"30\"]\n"
            .into()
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

/// `pair --invite viewer` prints a direct link with `invite=`; `host add` on
/// another machine redeems it once, saves the token, and later commands with
/// `--url` use it as the new viewer account.
#[tokio::test]
async fn pair_invite_and_host_add_redeem_a_viewer() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let (code, out, err) = output(cli(
        &d,
        &[
            "--json",
            "pair",
            "--invite",
            "viewer",
            "--label",
            "Guest",
            "--address",
            &d.addr,
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    let printed: Value = serde_json::from_str(&out)?;
    let uri = printed["uri"].as_str().context("uri")?.to_string();
    assert!(
        uri.starts_with(&format!("tcp://{}?invite=paseo_inv_", d.addr)),
        "{uri}"
    );
    assert_eq!(
        printed["invitation"]["targetPermissions"],
        json!(["daemon.read", "workspace.read"])
    );

    let other = tempfile::tempdir()?;
    let mut add = paseo(other.path());
    add.args(["--json", "host", "add", &uri]);
    let (code, out, err) = output(add).await?;
    assert_eq!(code, 0, "{err}");
    let added: Value = serde_json::from_str(&out)?;
    assert_eq!(added["account"]["label"], "Guest");
    let mut again = paseo(other.path());
    again.args(["host", "add", &uri]);
    let (code, _, err) = output(again).await?;
    assert_ne!(code, 0);
    assert!(err.contains("invite_used"), "{err}");

    // `token redeem` (the desktop's LAN pairing) takes the invitation from the
    // environment and prints the token it chose.
    let (_, out, _) = output(cli(
        &d,
        &["--json", "pair", "--invite", "owner", "--address", &d.addr],
    ))
    .await?;
    let printed: Value = serde_json::from_str(&out)?;
    let mut redeem = cli(&d, &["--json", "token", "redeem", "--name", "lan-iphone-1"]);
    redeem.env(
        "PASEO_INVITE",
        printed["invite"].as_str().context("invite")?,
    );
    let (code, out, err) = output(redeem).await?;
    assert_eq!(code, 0, "{err}");
    let redeemed: Value = serde_json::from_str(&out)?;
    assert_eq!(redeemed["accountId"], "owner");
    let token = redeemed["token"].as_str().context("token")?;
    assert!(paseo_core::auth::is_standard_token(token), "{token}");
    let names: Vec<String> = d
        .ctx
        .auth
        .list()
        .await?
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(names.contains(&"lan-iphone-1".to_string()), "{names:?}");

    // The saved token still works after the refused second add.
    let mut status = paseo(other.path());
    status.args(["--json", "--url", &d.url, "call", "access.status.get"]);
    let (code, out, err) = output(status).await?;
    assert_eq!(code, 0, "{err}");
    let status: Value = serde_json::from_str(&out)?;
    assert_eq!(status["currentAccount"]["label"], "Guest");
    assert_eq!(
        status["currentAccount"]["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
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
            "--bookmark",
            "feat-x",
            "--title",
            "Feat X",
        ],
    ))
    .await?;
    assert_eq!(code, 0, "{err}");
    let ws = json_of(&out)?;
    assert_eq!(ws["bookmark"], json!("feat-x"), "{out}");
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
    write_config(
        home,
        &format!("127.0.0.1:{port}"),
        "[terminals]\nholder_linger_ms = 500\n",
    )?;
    // A PATH that does not start with the binary's directory, as a login shell's would not. jj is
    // often outside the system directories, such as in Homebrew's.
    let jj_dir = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .find(|dir| dir.join("jj").is_file())
        .unwrap_or_default();
    let path = format!("/usr/bin:/bin:{}", jj_dir.display());
    let start = || async {
        let mut daemon = paseo(home);
        daemon
            .args(["daemon", "run"])
            .env("PATH", &path)
            .stderr(Stdio::null());
        let daemon = daemon.spawn()?;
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
        anyhow::Ok(daemon)
    };
    let mut daemon = start().await?;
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
    // The pty-holder keeps the terminal across the restart (V6).
    assert!(alive(&pid), "terminal child {pid} died with the daemon");

    let mut daemon = start().await?;
    let (code, out, err) = output(run(&["--json", "daemon", "status"])).await?;
    assert_eq!(code, 0, "{err}");
    let info: Value = serde_json::from_str(&out).context(out.clone())?;
    let holders = info["pty_holders"].as_array().context("pty_holders")?;
    assert_eq!(holders.len(), 1, "{out}");
    assert_eq!(holders[0]["terminals"], json!(1), "{out}");
    let holder_pid = holders[0]["pid"].to_string();
    // The restarted daemon rebuilt the screen from the holder's ring.
    let (code, out, err) = output(run(&["terminal", "capture", id])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("END"), "{out}");

    let (code, _, err) = output(run(&["terminal", "kill", id])).await?;
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = output(run(&["daemon", "stop"])).await?;
    assert_eq!(code, 0, "{err}");
    let exit = tokio::time::timeout(WAIT, daemon.wait()).await??;
    assert!(exit.success(), "graceful stop exits 0: {exit:?}");
    // The daemon still lists the exited terminal, but with no daemon for
    // `holder_linger_ms` the holder exits by itself.
    let gone = tokio::time::timeout(WAIT, async {
        while alive(&pid) || alive(&holder_pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if gone.is_err() {
        let _ = std::process::Command::new("kill").arg(&holder_pid).status();
    }
    assert!(
        gone.is_ok(),
        "terminal {pid} or pty-holder {holder_pid} still runs"
    );

    // `paseo terminal rm` kills and forgets; the holder exits right away.
    let mut daemon = start().await?;
    let (code, out, err) = output(run(&["--json", "terminal", "ls"])).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!([]), "{out}");
    let (code, out, err) = output(run(&[
        "--json",
        "terminal",
        "create",
        "--workspace",
        ws,
        "--",
        "sh",
        "-c",
        "exec cat",
    ]))
    .await?;
    assert_eq!(code, 0, "{err}");
    let term: Value = serde_json::from_str(&out).context(out.clone())?;
    let id = term["id"].as_str().context("terminal id")?;
    let (code, out, err) = output(run(&["--json", "daemon", "status"])).await?;
    assert_eq!(code, 0, "{err}");
    let info: Value = serde_json::from_str(&out).context(out.clone())?;
    let holder_pid = info["pty_holders"][0]["pid"].to_string();
    assert!(alive(&holder_pid), "{out}");
    let (code, out, err) = output(run(&["terminal", "rm", id])).await?;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(id), "{out}");
    let (code, out, err) = output(run(&["--json", "terminal", "ls"])).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!([]), "{out}");
    let (code, _, err) = output(run(&["daemon", "stop"])).await?;
    assert_eq!(code, 0, "{err}");
    let exit = tokio::time::timeout(WAIT, daemon.wait()).await??;
    assert!(exit.success(), "graceful stop exits 0: {exit:?}");
    let gone = tokio::time::timeout(WAIT, async {
        while alive(&holder_pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if gone.is_err() {
        let _ = std::process::Command::new("kill").arg(&holder_pid).status();
    }
    assert!(gone.is_ok(), "pty-holder {holder_pid} still runs");
    Ok(())
}

/// `paseo daemon stop --kill-terminals` (the desktop app's quit with "keep
/// running" off) ends the terminals too: the shell and the pty-holder exit,
/// and the next daemon forgets the terminal.
#[cfg(unix)]
#[tokio::test]
async fn daemon_stop_kill_terminals_ends_shells_and_holder() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let port = free_port()?;
    // A linger far past WAIT: the holder must exit because it holds nothing.
    write_config(
        home,
        &format!("127.0.0.1:{port}"),
        "[terminals]\nholder_linger_ms = 600000\n",
    )?;
    let url = format!("ws://127.0.0.1:{port}/ws");
    let run = |args: &[&str]| {
        let mut c = paseo(home);
        c.args(["--url", &url]).args(args);
        c
    };
    let alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };

    let daemon = run_daemon(home, &[], &[], &[port]).await?;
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
    let (code, out, err) = output(run(&[
        "--json",
        "terminal",
        "create",
        "--workspace",
        ws,
        "--",
        "sh",
        "-c",
        "echo PID=$$; exec cat",
    ]))
    .await?;
    assert_eq!(code, 0, "{err}");
    let term: Value = serde_json::from_str(&out).context(out.clone())?;
    let id = term["id"].as_str().context("terminal id")?;
    let pid = tokio::time::timeout(WAIT, async {
        loop {
            let (_, out, _) = output(run(&["terminal", "capture", id])).await?;
            if let Some(pid) = out.lines().find_map(|l| l.trim().strip_prefix("PID=")) {
                return anyhow::Ok(pid.trim().to_string());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    let (code, out, err) = output(run(&["--json", "daemon", "status"])).await?;
    assert_eq!(code, 0, "{err}");
    let info: Value = serde_json::from_str(&out).context(out.clone())?;
    let holder_pid = info["pty_holders"][0]["pid"].to_string();
    assert!(alive(&pid) && alive(&holder_pid), "{out}");

    let mut daemon = daemon;
    let (code, out, err) = output(run(&["--json", "daemon", "stop", "--kill-terminals"])).await?;
    assert_eq!(code, 0, "{err}");
    let stopped: Value = serde_json::from_str(&out).context(out.clone())?;
    assert_eq!(stopped["terminals_ended"], json!(1), "{out}");
    let exit = tokio::time::timeout(WAIT, daemon.wait()).await??;
    assert!(exit.success(), "graceful stop exits 0: {exit:?}");
    let gone = tokio::time::timeout(WAIT, async {
        while alive(&pid) || alive(&holder_pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if gone.is_err() {
        let _ = std::process::Command::new("kill").arg(&holder_pid).status();
    }
    assert!(
        gone.is_ok(),
        "terminal {pid} or pty-holder {holder_pid} still runs"
    );

    let daemon = run_daemon(home, &[], &[], &[port]).await?;
    let (code, out, err) = output(run(&["--json", "terminal", "ls"])).await?;
    assert_eq!(code, 0, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out)?, json!([]), "{out}");
    stop_daemon(home, daemon).await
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
            "[server]\nlisten = [\"127.0.0.1:{a}\", \"127.0.0.1:{b}\"]\n[skills]\ntargets = []\n[agents]\nprobe = false\n"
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
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\n[skills]\ntargets = []\n[agents]\nprobe = false\n"
        ),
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

/// Serve a signed release feed on an ephemeral port: `/manifest.json` lists
/// `version` for this host's target, `/bin` is `bytes`. Returns the feed URL
/// and the base64 public key of the test key it was signed with.
async fn signed_feed(version: &str, bytes: Vec<u8>) -> anyhow::Result<(String, String)> {
    use base64::Engine as _;
    use ring::signature::KeyPair as _;
    use sha2::Digest as _;
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow::anyhow!("keygen"))?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("key"))?;
    let b64 = base64::engine::general_purpose::STANDARD;
    let target = paseo_daemon::update::target();
    let sha = hex::encode(sha2::Sha256::digest(&bytes));
    let sig = pair.sign(&paseo_daemon::update::signed_message(
        version, &target, &sha,
    ));
    let manifest = json!({"releases": [{"version": version, "targets": {
        target: {"url": "bin", "sha256": sha, "signature": b64.encode(sig)}
    }}]})
    .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = axum::Router::new()
        .route(
            "/manifest.json",
            axum::routing::get(move || async move { manifest }),
        )
        .route("/bin", axum::routing::get(move || async move { bytes }));
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((
        format!("{base}/manifest.json"),
        b64.encode(pair.public_key().as_ref()),
    ))
}

#[cfg(unix)]
fn write_exe(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// `paseo call <method> <params>` on the daemon of `home`, as JSON.
async fn call_json(home: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let mut c = paseo(home);
    c.args(["call", method, &params.to_string()]);
    let (code, out, err) = output(c).await?;
    if code != 0 {
        bail!("{method}: {err}");
    }
    Ok(serde_json::from_str(&out)?)
}

/// `cluster.update` across two real daemons, each started from its own
/// installed "binary" (a script that execs the test build). Each host
/// downloads the signed release from a local feed, swaps its binary keeping
/// `.prev`, restarts in place under the same pid, and rejoins reporting the
/// new version; the coordinator goes last.
#[cfg(unix)]
#[tokio::test]
async fn cluster_update_rolls_every_host_to_a_signed_release() -> anyhow::Result<()> {
    const NEW: &str = "99.0.0";
    let real = env!("CARGO_BIN_EXE_paseo");
    let released = format!(
        "#!/bin/sh\n{}={NEW} exec '{real}' \"$@\"\n",
        paseo_core::config::REPORT_VERSION_ENV
    );
    let (feed, key) = signed_feed(NEW, released.clone().into_bytes()).await?;
    let tmp = tempfile::tempdir()?;
    let mut hosts = Vec::new();
    for name in ["alpha", "beta"] {
        let dir = tmp.path().join(name);
        let home = dir.join("home");
        std::fs::create_dir_all(&home)?;
        let bin = dir.join("paseo");
        write_exe(&bin, &format!("#!/bin/sh\nexec '{real}' \"$@\"\n"))?;
        let port = free_port()?;
        std::fs::write(
            home.join("config.toml"),
            format!(
                "host_name = {name:?}\n\n[server]\nlisten = \"127.0.0.1:{port}\"\n\n\
                 [skills]\ntargets = [{:?}]\n\n\
                 [agents]\nprobe = false\n\n\
                 [update]\nfeed = {feed:?}\npublic_key = {key:?}\nbinary = {:?}\nrejoin_timeout_ms = 60000\n",
                home.join("skills-target").to_string_lossy(),
                bin.to_string_lossy(),
            ),
        )?;
        let mut c = Command::new(&bin);
        c.env("PASEO_RS_HOME", &home)
            .env_remove("PASEO_URL")
            .env_remove("PASEO_TOKEN")
            .env_remove(paseo_core::config::LISTEN_ENV)
            .env_remove(paseo_core::config::REPORT_VERSION_ENV)
            .args(["daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = c.spawn()?;
        tokio::time::timeout(WAIT, async {
            while !health(port).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("daemon never answered /health")?;
        hosts.push((home, bin, port, child));
    }
    let (a, b) = (&hosts[0], &hosts[1]);
    call_json(
        &a.0,
        "cluster.create",
        json!({"name": "t", "address": format!("ws://127.0.0.1:{}", a.2)}),
    )
    .await?;
    let code = call_json(&a.0, "cluster.invite", Value::Null).await?["code"].clone();
    call_json(
        &b.0,
        "cluster.join",
        json!({"code": code, "self_address": format!("ws://127.0.0.1:{}", b.2)}),
    )
    .await?;
    let reachable = |home: &Path, version: &str| {
        let (home, version) = (home.to_path_buf(), version.to_string());
        async move {
            call_json(&home, "host.list", Value::Null)
                .await
                .ok()
                .and_then(|l| l.as_array().cloned())
                .is_some_and(|l| {
                    l.len() == 2
                        && l.iter().all(|h| {
                            h["reachable"] == json!(true)
                                && h["version"] == json!(version)
                                && h["update_required"] == json!(false)
                        })
                })
        }
    };
    tokio::time::timeout(WAIT, async {
        while !reachable(&a.0, paseo_protocol::BUILD_VERSION).await {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("the cluster never formed")?;
    let pids: Vec<Value> = [a, b].iter().map(|h| json!(h.3.id())).collect();

    // Seed the host that updates first with real state and a terminal that is
    // still running when the new daemon takes over.
    let repo = common::init_repo(&b.0)?;
    let opened = call_json(&b.0, "project.open", json!({"path": repo})).await?;
    let workspace = opened["workspace"]["id"].as_str().context("workspace id")?;
    let issued = call_json(&b.0, "token.issue", json!({"name": "before-update"})).await?;
    let token = issued["token"].as_str().context("client token")?;
    let terminal = call_json(
        &b.0,
        "terminal.create",
        json!({
            "workspace_id": workspace,
            "command": "sh",
            "args": ["-c", "echo upgrade-terminal-ready; exec sleep 90"]
        }),
    )
    .await?;
    let terminal_id = terminal["id"].as_str().context("terminal id")?;
    tokio::time::timeout(WAIT, async {
        loop {
            let capture = call_json(&b.0, "terminal.capture", json!({"id": terminal_id})).await?;
            if capture["text"]
                .as_str()
                .is_some_and(|t| t.contains("upgrade-terminal-ready"))
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let before = call_json(&b.0, "daemon.status", Value::Null).await?;
    let holder_pid = before["pty_holders"][0]["pid"]
        .as_u64()
        .context("holder pid")?;

    let failed = call_json(&a.0, "cluster.update", json!({"version": "98.0.0"})).await?;
    assert_eq!(failed["complete"], false, "{failed}");
    assert_eq!(failed["hosts"][0]["name"], "beta", "{failed}");
    assert_eq!(failed["hosts"][0]["status"], "failed", "{failed}");
    assert_eq!(failed["hosts"][1]["status"], "skipped", "{failed}");
    assert!(reachable(&a.0, paseo_protocol::BUILD_VERSION).await);
    for h in [a, b] {
        assert!(!h.1.with_file_name("paseo.prev").exists());
    }

    let r = call_json(&a.0, "cluster.update", json!({"version": NEW})).await?;
    assert_eq!(r["complete"], json!(true), "{r}");
    let statuses: Vec<&Value> = r["hosts"]
        .as_array()
        .map(|h| h.iter().map(|h| &h["status"]).collect())
        .unwrap_or_default();
    assert_eq!(statuses, [&json!("updated"), &json!("restarting")], "{r}");
    // Beta is back on the new version when the call returns; alpha restarts
    // after the reply.
    tokio::time::timeout(Duration::from_secs(60), async {
        while !reachable(&a.0, NEW).await {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("the cluster never came back on the new version")?;
    let client =
        paseo_core::client::Client::connect(&format!("ws://127.0.0.1:{}/ws", b.2), token).await?;
    let recovered = client
        .call("workspace.get", json!({"id": workspace}), None)
        .await?;
    assert_eq!(recovered, opened["workspace"]);
    let capture = client
        .call("terminal.capture", json!({"id": terminal_id}), None)
        .await?;
    assert!(
        capture["text"]
            .as_str()
            .unwrap_or_default()
            .contains("upgrade-terminal-ready")
    );
    let after = client.call("daemon.status", Value::Null, None).await?;
    assert_eq!(after["pty_holders"][0]["pid"], json!(holder_pid));
    assert_eq!(after["pty_holders"][0]["terminals"], json!(1));
    let terminals = client
        .call("terminal.list", json!({"workspace_id": workspace}), None)
        .await?;
    assert_eq!(terminals[0]["id"], terminal_id);
    assert_eq!(terminals[0]["running"], true);
    client
        .call("terminal.remove", json!({"id": terminal_id}), None)
        .await?;
    client.shutdown().await;

    for (h, pid) in [a, b].iter().zip(&pids) {
        let st = call_json(&h.0, "daemon.status", Value::Null).await?;
        assert_eq!(&st["pid"], pid, "the daemon restarts in place");
        assert_eq!(std::fs::read_to_string(&h.1)?, released);
        let prev = std::fs::read_to_string(h.1.with_file_name("paseo.prev"))?;
        assert!(prev.contains("exec '"), "{prev}");
    }
    for (home, _, _, child) in hosts {
        stop_daemon(&home, child).await?;
    }
    Ok(())
}
