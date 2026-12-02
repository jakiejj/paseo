//! `--url et://…` end to end against a private OpenSSH + Eternal Terminal
//! fixture on loopback. Skipped (passes) when `etserver`, `etterminal`,
//! `sshd` or `ssh-keygen` is missing.

#![cfg(feature = "et")]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use common::Daemon;
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(60);

fn which(bin: &str) -> Option<PathBuf> {
    let out = Command::new("sh")
        .args(["-c", &format!("command -v {bin}")])
        .output()
        .ok()?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !p.is_empty()).then(|| PathBuf::from(p))
}

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> anyhow::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

fn wait_listening(port: u16) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("nothing listens on {port}")
}

struct Fixture {
    _procs: Vec<Kill>,
    et_port: u16,
    ssh_port: u16,
    client_key: PathBuf,
}

/// etserver plus an sshd whose forced command runs `etterminal` for the ET
/// bootstrap and anything else through `sh` with `paseo` (this build) on
/// `$HOME/.local/bin` and `PASEO_RS_HOME` set to the daemon's home.
fn fixture(dir: &Path, daemon_home: &Path) -> anyhow::Result<Option<Fixture>> {
    let (Some(etserver), Some(etterminal), Some(keygen)) =
        (which("etserver"), which("etterminal"), which("ssh-keygen"))
    else {
        return Ok(None);
    };
    let sshd = which("sshd").unwrap_or_else(|| PathBuf::from("/usr/sbin/sshd"));
    if !sshd.exists() {
        return Ok(None);
    }
    let d = dir.display();
    let et_port = free_port()?;
    let fifo = dir.join("et.sock");
    std::fs::write(dir.join("et.cfg"), "[Debug]\ntelemetry = false\n")?;
    let mut procs = vec![Kill(
        Command::new(&etserver)
            .args(["--bindip", "127.0.0.1", "--port", &et_port.to_string()])
            .arg("--cfgfile")
            .arg(dir.join("et.cfg"))
            .arg("--serverfifo")
            .arg(&fifo)
            .arg("--logdir")
            .arg(dir)
            .arg("--pidfile")
            .arg(dir.join("et.pid"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    )];
    wait_listening(et_port)?;
    for name in ["host", "client"] {
        let ok = Command::new(&keygen)
            .args(["-q", "-t", "ed25519", "-N", ""])
            .arg("-f")
            .arg(dir.join(name))
            .status()?
            .success();
        anyhow::ensure!(ok, "ssh-keygen failed");
    }
    let remote_home = dir.join("remote-home");
    std::fs::create_dir_all(remote_home.join(".local/bin"))?;
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_paseo"),
        remote_home.join(".local/bin/paseo"),
    )?;
    let wrapper = dir.join("force.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport HOME='{}' PASEO_RS_HOME='{}'\n\
             case \"$SSH_ORIGINAL_COMMAND\" in\n\
             etterminal) exec '{}' --serverfifo '{}' --logdir '{d}' ;;\n\
             *) exec sh -c \"$SSH_ORIGINAL_COMMAND\" ;;\nesac\n",
            remote_home.display(),
            daemon_home.display(),
            etterminal.display(),
            fifo.display(),
        ),
    )?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let user = std::env::var("USER").context("USER")?;
    let ssh_port = free_port()?;
    let conf = dir.join("sshd_config");
    std::fs::write(
        &conf,
        format!(
            "Port {ssh_port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nPidFile {d}/sshd.pid\n\
             AllowUsers {user}\nAuthorizedKeysFile {d}/client.pub\nUsePAM no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\n\
             AuthenticationMethods publickey\nDisableForwarding yes\nPermitTTY no\n\
             ForceCommand {}\nStrictModes no\nLogLevel QUIET\n",
            wrapper.display()
        ),
    )?;
    procs.push(Kill(
        Command::new(&sshd)
            .args(["-D", "-e", "-f"])
            .arg(&conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    ));
    wait_listening(ssh_port)?;
    Ok(Some(Fixture {
        _procs: procs,
        et_port,
        ssh_port,
        client_key: dir.join("client"),
    }))
}

async fn paseo(home: &Path, key: &Path, args: &[&str]) -> anyhow::Result<(bool, String, String)> {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_paseo"));
    c.env("PASEO_RS_HOME", home)
        .env("PASEO_SSH_IDENTITY", key)
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("PASEO_URL")
        .env_remove("PASEO_TOKEN")
        .env_remove(paseo_core::config::LISTEN_ENV)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let o = tokio::time::timeout(WAIT, c.output()).await??;
    Ok((
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    ))
}

#[tokio::test]
async fn cli_reaches_a_daemon_over_et() -> anyhow::Result<()> {
    let d = Daemon::start().await?;
    let tmp = tempfile::tempdir()?;
    let Some(fx) = fixture(tmp.path(), &d.home)? else {
        eprintln!("skipped: etserver, etterminal, sshd or ssh-keygen not installed");
        return Ok(());
    };
    let dport = d.addr.rsplit(':').next().context("port")?;
    let user = std::env::var("USER")?;
    let url = format!(
        "et://{user}@127.0.0.1:{}?ssh={}&port={dport}",
        fx.et_port, fx.ssh_port
    );
    let local = tmp.path().join("local");

    // No token: issued over SSH, cached, then the call runs over the tunnel.
    let (ok, out, err) = paseo(
        &local,
        &fx.client_key,
        &["--url", &url, "--json", "call", "host.info"],
    )
    .await?;
    assert!(ok, "{err}");
    let info: Value = serde_json::from_str(&out)?;
    assert_eq!(info["id"].as_str(), Some(d.ctx.host_id.as_str()), "{out}");
    let pins = std::fs::read_to_string(local.join("et_known_hosts"))?;
    assert!(
        pins.starts_with(&format!("[127.0.0.1]:{} ssh-ed25519 ", fx.ssh_port)),
        "{pins}"
    );
    let cached: Value = serde_json::from_slice(&std::fs::read(local.join("et-tokens.json"))?)?;
    assert!(cached.as_object().is_some_and(|m| m.len() == 1), "{cached}");

    // The app's flow: issue its own token over SSH, then use it directly.
    let (ok, out, err) = paseo(
        &local,
        &fx.client_key,
        &["--url", &url, "--json", "token", "issue", "--name", "phone"],
    )
    .await?;
    assert!(ok, "{err}");
    let token: Value = serde_json::from_str(&out)?;
    let token = token["token"].as_str().context("token")?;
    let c = paseo_core::client::Client::connect(&d.url, token).await?;
    assert_eq!(c.welcome.host, d.ctx.host_id);

    // A changed host key is refused.
    let line = pins.lines().next().context("pin")?;
    let other = line.replace(
        line.split_whitespace().nth(2).context("b64")?,
        "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    );
    std::fs::write(local.join("et_known_hosts"), format!("{other}\n"))?;
    let (ok, _, err) = paseo(
        &local,
        &fx.client_key,
        &["--url", &url, "call", "host.info"],
    )
    .await?;
    assert!(!ok);
    assert!(err.contains("does not match"), "{err}");
    Ok(())
}
