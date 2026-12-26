use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use paseo_core::client::Client;
use sha2::{Digest, Sha256};

pub const SCHEME: &str = "et://";
pub const DEFAULT_ET_PORT: u16 = 2022;
pub const DEFAULT_SSH_PORT: u16 = 22;
pub const DEFAULT_DAEMON_PORT: u16 = 6866;
pub const KNOWN_HOSTS_FILE: &str = "et_known_hosts";

pub fn is_et(address: &str) -> bool {
    address
        .trim()
        .get(..SCHEME.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(SCHEME))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EtAddress {
    pub user: Option<String>,
    pub host: String,
    pub et_port: u16,
    pub ssh_port: u16,
    pub daemon_port: u16,
}

impl EtAddress {
    pub fn parse(address: &str) -> anyhow::Result<Self> {
        let a = address.trim();
        if !is_et(a) {
            bail!("{a}: not an et:// address");
        }
        let rest = &a[SCHEME.len()..];
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        if !matches!(path, "" | "/" | "/ws" | "/ws/") {
            bail!("{a}: et:// addresses take no path");
        }
        let (user, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        if let Some(u) = user
            && (u.is_empty()
                || u.chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == ':'))
        {
            bail!("{a}: bad user name");
        }
        let (host, et_port) = if let Some(v6) = hostport.strip_prefix('[') {
            let (h, after) = v6
                .split_once(']')
                .with_context(|| format!("{a}: unclosed ["))?;
            let port = match after {
                "" => None,
                p => Some(
                    p.strip_prefix(':')
                        .with_context(|| format!("{a}: junk after ]"))?,
                ),
            };
            (h, port)
        } else {
            match hostport.split_once(':') {
                Some((_, p)) if p.contains(':') => {
                    bail!("{a}: put an IPv6 host in brackets")
                }
                Some((h, p)) => (h, Some(p)),
                None => (hostport, None),
            }
        };
        if host.is_empty()
            || host.len() > 253
            || host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "/@[]?#".contains(c))
        {
            bail!("{a}: bad host");
        }
        let port = |what: &str, v: &str| -> anyhow::Result<u16> {
            match v.parse::<u16>() {
                Ok(p) if p != 0 => Ok(p),
                _ => bail!("{a}: bad {what} port {v:?}"),
            }
        };
        let mut out = EtAddress {
            user: user.map(String::from),
            host: host.to_string(),
            et_port: et_port
                .map(|p| port("et", p))
                .transpose()?
                .unwrap_or(DEFAULT_ET_PORT),
            ssh_port: DEFAULT_SSH_PORT,
            daemon_port: DEFAULT_DAEMON_PORT,
        };
        for kv in query.split('&').filter(|s| !s.is_empty()) {
            match kv.split_once('=') {
                Some(("ssh", v)) => out.ssh_port = port("ssh", v)?,
                Some(("port", v)) => out.daemon_port = port("daemon", v)?,
                _ => bail!("{a}: unknown option {kv:?} (known: ssh=, port=)"),
            }
        }
        Ok(out)
    }

    pub fn user(&self) -> anyhow::Result<String> {
        if let Some(u) = &self.user {
            return Ok(u.clone());
        }
        std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .context("no user in the et:// address and $USER is unset")
    }

    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/ws", self.daemon_port)
    }

    fn bracketed_host(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

impl std::fmt::Display for EtAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(SCHEME)?;
        if let Some(u) = &self.user {
            write!(f, "{u}@")?;
        }
        f.write_str(&self.bracketed_host())?;
        if self.et_port != DEFAULT_ET_PORT {
            write!(f, ":{}", self.et_port)?;
        }
        let mut q = Vec::new();
        if self.ssh_port != DEFAULT_SSH_PORT {
            q.push(format!("ssh={}", self.ssh_port));
        }
        if self.daemon_port != DEFAULT_DAEMON_PORT {
            q.push(format!("port={}", self.daemon_port));
        }
        if !q.is_empty() {
            write!(f, "?{}", q.join("&"))?;
        }
        Ok(())
    }
}

pub fn normalize(address: &str) -> String {
    EtAddress::parse(address).map_or_else(|_| address.trim().to_string(), |a| a.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    Known,
    Added,
}

pub struct HostKeys {
    path: PathBuf,
}

static PIN_LOCK: Mutex<()> = Mutex::new(());

impl HostKeys {
    pub fn new(home: &Path) -> Self {
        Self {
            path: home.join(KNOWN_HOSTS_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verify(&self, host: &str, port: u16, key: &[u8]) -> anyhow::Result<Pin> {
        let kind = key_type(key).context("malformed SSH host key")?;
        let pattern = host_pattern(host, port);
        let _g = PIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).context(format!("read {}", self.path.display())),
        };
        let mut seen_other = false;
        for (pat, blob) in parse_pins(&text) {
            if !pat.split(',').any(|p| p == pattern) {
                continue;
            }
            if blob == key {
                return Ok(Pin::Known);
            }
            seen_other = true;
        }
        if seen_other {
            bail!(
                "SSH host key for {pattern} does not match the pinned one in {} \
                 (server offers {kind} {}). If the host was reinstalled, delete its line there.",
                self.path.display(),
                fingerprint(key)
            );
        }
        let mut out = text;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{pattern} {kind} {}\n", STANDARD.encode(key)));
        if let Some(dir) = self.path.parent() {
            paseo_core::fsutil::private_dir(dir)?;
        }
        paseo_core::fsutil::write_private(&self.path, out.as_bytes())
            .with_context(|| format!("write {}", self.path.display()))?;
        tracing::warn!(
            host = pattern,
            "pinned SSH host key {kind} {} in {}",
            fingerprint(key),
            self.path.display()
        );
        Ok(Pin::Added)
    }
}

fn host_pattern(host: &str, port: u16) -> String {
    let host = host.to_ascii_lowercase();
    if port == DEFAULT_SSH_PORT {
        host
    } else {
        format!("[{host}]:{port}")
    }
}

fn parse_pins(text: &str) -> Vec<(&str, Vec<u8>)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with('@') {
                return None;
            }
            let mut f = l.split_whitespace();
            let (pat, _kind, b64) = (f.next()?, f.next()?, f.next()?);
            Some((pat, STANDARD.decode(b64).ok()?))
        })
        .collect()
}

fn key_type(blob: &[u8]) -> Option<&str> {
    let len = u32::from_be_bytes(blob.get(..4)?.try_into().ok()?) as usize;
    let name = std::str::from_utf8(blob.get(4..4 + len)?).ok()?;
    (!name.is_empty() && name.is_ascii()).then_some(name)
}

pub fn fingerprint(blob: &[u8]) -> String {
    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
}

pub async fn connect(
    home: &Path,
    url: &str,
    token: &str,
    ping: Duration,
    idle: Duration,
) -> anyhow::Result<Client> {
    if url.starts_with("lan://") {
        return crate::lan::connect(url, token, ping, idle).await;
    }
    if is_et(url) {
        connect_client(home, url, token, ping, idle).await
    } else {
        Client::connect_with_keepalive(url, token, ping, idle).await
    }
}

fn check_token_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:@-".contains(c))
    {
        bail!("token name {name:?}: use letters, digits and . _ : @ -");
    }
    Ok(())
}

fn remote_paseo(args: &str) -> String {
    format!(
        "sh -lc 'PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:$PATH\"; exec \"$(command -v paseo-rs || echo paseo)\" {args}'"
    )
}

pub fn token_issue_command(name: &str) -> anyhow::Result<String> {
    check_token_name(name)?;
    Ok(remote_paseo(&format!("token issue --json --name {name}")))
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn first_json(out: &str, what: &str) -> anyhow::Result<serde_json::Value> {
    let start = out
        .lines()
        .find(|l| l.trim_start().starts_with('{'))
        .map(|l| l.as_ptr() as usize - out.as_ptr() as usize)
        .with_context(|| format!("{what} printed no JSON"))?;
    Ok(serde_json::Deserializer::from_str(&out[start..])
        .into_iter()
        .next()
        .with_context(|| format!("{what} printed no JSON"))??)
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn parse_token_output(out: &str) -> anyhow::Result<String> {
    first_json(out, "paseo token issue")?["token"]
        .as_str()
        .map(String::from)
        .context("paseo token issue printed no token")
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn et_session_command() -> String {
    remote_paseo("et session --json")
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn parse_et_session(out: &str) -> anyhow::Result<(String, [u8; 32], u16)> {
    let v = first_json(out, "paseo et session")?;
    let line = format!(
        "IDPASSKEY:{}/{}",
        v["id"].as_str().unwrap_or_default(),
        v["passkey"].as_str().unwrap_or_default()
    );
    let (id, key) = parse_idpasskey(&line).context("paseo et session gave no credentials")?;
    let port = v["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .context("paseo et session gave no port")?;
    Ok((id, key, port))
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn parse_http_response(raw: &[u8]) -> anyhow::Result<(u16, Vec<u8>)> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("truncated HTTP response")?;
    let head = std::str::from_utf8(&raw[..end])?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .context("bad HTTP status line")?;
    let chunked = lines.any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    let mut body = &raw[end + 4..];
    if !chunked {
        return Ok((status, body.to_vec()));
    }
    let mut out = Vec::new();
    loop {
        let nl = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("bad chunk")?;
        let size_str = std::str::from_utf8(&body[..nl])?;
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)?;
        body = &body[nl + 2..];
        if size == 0 {
            return Ok((status, out));
        }
        out.extend_from_slice(body.get(..size).context("short chunk")?);
        body = body.get(size + 2..).context("short chunk")?;
    }
}

#[cfg(feature = "et")]
pub use transport::{connect_client, connect_stream, issue_token, post_json, ssh_command};

#[cfg(not(feature = "et"))]
mod disabled {
    use super::*;
    const OFF: &str = "this build has no ET support (built without feature `et`); \
         forward a port with `et -t` and use a ws:// address";
    pub async fn connect_client(
        _: &Path,
        _: &str,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> anyhow::Result<Client> {
        bail!(OFF)
    }
    pub async fn post_json(
        _: &Path,
        _: &str,
        _: &str,
        _: &[u8],
        _: Duration,
    ) -> anyhow::Result<(u16, Vec<u8>)> {
        bail!(OFF)
    }
    pub async fn ssh_command(_: &Path, _: &str, _: &str) -> anyhow::Result<String> {
        bail!(OFF)
    }
    pub async fn issue_token(_: &Path, _: &str, _: &str) -> anyhow::Result<String> {
        bail!(OFF)
    }
}
#[cfg(not(feature = "et"))]
pub use disabled::{connect_client, issue_token, post_json, ssh_command};

#[cfg(feature = "et")]
mod transport {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    const SSH_TIMEOUT: Duration = Duration::from_secs(20);
    const ET_BUDGET: Duration = Duration::from_secs(30);
    const PATH_POLL: Duration = Duration::from_secs(2);
    const BUF: usize = 16 * 1024;

    struct Ssh {
        sess: ssh2::Session,
        peer: SocketAddr,
    }

    fn ssh_connect(addr: &EtAddress, home: &Path) -> anyhow::Result<Ssh> {
        let user = addr.user()?;
        let who = format!("{user}@{}:{}", addr.bracketed_host(), addr.ssh_port);
        let targets: Vec<SocketAddr> = (addr.host.as_str(), addr.ssh_port)
            .to_socket_addrs()
            .with_context(|| format!("resolve {}", addr.host))?
            .collect();
        let mut last = None;
        let mut tcp = None;
        for t in &targets {
            match TcpStream::connect_timeout(t, SSH_TIMEOUT) {
                Ok(s) => {
                    tcp = Some((s, *t));
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let (tcp, peer) = match (tcp, last) {
            (Some(t), _) => t,
            (None, Some(e)) => return Err(e).context(format!("ssh {who}")),
            (None, None) => bail!("ssh {who}: host has no address"),
        };
        let mut sess = ssh2::Session::new().context("ssh session")?;
        sess.set_tcp_stream(tcp);
        sess.set_timeout(SSH_TIMEOUT.as_millis() as u32);
        sess.handshake()
            .with_context(|| format!("ssh {who}: handshake"))?;
        let (key, _) = sess
            .host_key()
            .with_context(|| format!("ssh {who}: no host key"))?;
        HostKeys::new(home).verify(&addr.host, addr.ssh_port, key)?;
        authenticate(&sess, &user).with_context(|| format!("ssh {who}"))?;
        Ok(Ssh { sess, peer })
    }

    fn authenticate(sess: &ssh2::Session, user: &str) -> anyhow::Result<()> {
        let mut tried = Vec::new();
        if std::env::var_os("SSH_AUTH_SOCK").is_some() {
            if sess.userauth_agent(user).is_ok() && sess.authenticated() {
                return Ok(());
            }
            tried.push("ssh-agent".to_string());
        }
        let mut files: Vec<PathBuf> = std::env::var_os("PASEO_SSH_IDENTITY")
            .map(PathBuf::from)
            .into_iter()
            .collect();
        if let Some(h) = std::env::var_os("HOME") {
            let ssh = PathBuf::from(h).join(".ssh");
            for k in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                files.push(ssh.join(k));
            }
        }
        for f in files.iter().filter(|f| f.is_file()) {
            if sess.userauth_pubkey_file(user, None, f, None).is_ok() && sess.authenticated() {
                return Ok(());
            }
            tried.push(f.display().to_string());
        }
        if tried.is_empty() {
            bail!("no SSH key: start ssh-agent or set PASEO_SSH_IDENTITY");
        }
        bail!(
            "no key accepted for {user} (tried {}; passphrase keys need ssh-agent)",
            tried.join(", ")
        )
    }

    fn run(sess: &ssh2::Session, cmd: &str, stdin: &[u8]) -> anyhow::Result<String> {
        let mut ch = sess.channel_session()?;
        ch.exec(cmd)?;
        if !stdin.is_empty() {
            ch.write_all(stdin)?;
        }
        ch.send_eof()?;
        let mut out = Vec::new();
        (&mut ch).take(1 << 20).read_to_end(&mut out)?;
        let mut err = String::new();
        let _ = ch.stderr().take(8192).read_to_string(&mut err);
        ch.wait_close()?;
        let status = ch.exit_status()?;
        if status != 0 {
            let err = err.trim();
            bail!("`{cmd}` exited with {status}: {err}");
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn et_register(sess: &ssh2::Session, et_port: u16) -> anyhow::Result<(String, [u8; 32], u16)> {
        match run(sess, &et_session_command(), b"").and_then(|out| parse_et_session(&out)) {
            Ok((id, key, listening)) => {
                let port = if et_port == DEFAULT_ET_PORT {
                    listening
                } else {
                    et_port
                };
                return Ok((id, key, port));
            }
            Err(e) => tracing::debug!("no embedded ET server, trying etterminal: {e:#}"),
        }
        // COMPAT(etserver): added in v0.1.0, remove after 2027-06-01, once
        // every host's daemon has the embedded ET server.
        let (id, key) = gen_id_passkey();
        let out = run(
            sess,
            "etterminal",
            format!("XXX{}/{key}_xterm\n", &id[3..]).as_bytes(),
        )
        .context("no embedded ET server (`paseo et session`) and no etterminal on the host")?;
        let (id, key) = parse_idpasskey(&out).context("etterminal gave no credentials")?;
        Ok((id, key, et_port))
    }

    fn open_tunnel(
        addr: &EtAddress,
        home: &Path,
    ) -> anyhow::Result<(et_tunnel::Tunnel, SocketAddr)> {
        let ssh = ssh_connect(addr, home)?;
        let (id, key, et_port) = et_register(&ssh.sess, addr.et_port)?;
        drop(ssh.sess);
        let endpoint = SocketAddr::new(ssh.peer.ip(), et_port);
        let config = et_tunnel::Config {
            endpoint,
            id,
            key,
            target: "127.0.0.1".into(),
            port: addr.daemon_port,
            budget: ET_BUDGET,
        };
        let cancel = et_tunnel::OpenCancellation::default();
        let tunnel = if addr.host.parse::<IpAddr>().is_ok() {
            et_tunnel::Tunnel::open_cancellable(config, &cancel)
        } else {
            et_tunnel::Tunnel::open_cancellable_with_recovery_host(config, &addr.host, &cancel)
        }
        .map_err(|e| anyhow::anyhow!("et {endpoint} -> 127.0.0.1:{}: {e:?}", addr.daemon_port))?;
        Ok((tunnel, endpoint))
    }

    pub async fn connect_stream(home: &Path, address: &str) -> anyhow::Result<DuplexStream> {
        let addr = EtAddress::parse(address)?;
        let home = home.to_path_buf();
        let (tunnel, endpoint) =
            tokio::task::spawn_blocking(move || open_tunnel(&addr, &home)).await??;
        Ok(bridge(tunnel, endpoint))
    }

    fn bridge(tunnel: et_tunnel::Tunnel, endpoint: SocketAddr) -> DuplexStream {
        let tunnel = Arc::new(tunnel);
        let done = Arc::new(AtomicBool::new(false));
        let (app, inner) = tokio::io::duplex(4 * BUF);
        let (mut rd, mut wr) = tokio::io::split(inner);
        let rt = tokio::runtime::Handle::current();

        let (t, d, h) = (tunnel.clone(), done.clone(), rt.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; BUF];
            while let Ok(n @ 1..) = t.read(&mut buf) {
                if h.block_on(wr.write_all(&buf[..n])).is_err() {
                    break;
                }
            }
            let _ = h.block_on(wr.shutdown());
            d.store(true, Ordering::SeqCst);
            t.close();
        });

        let (t, d) = (tunnel.clone(), done.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; BUF];
            while let Ok(n @ 1..) = rt.block_on(rd.read(&mut buf)) {
                if t.write(&buf[..n]).is_err() {
                    break;
                }
            }
            d.store(true, Ordering::SeqCst);
            t.close();
        });

        std::thread::spawn(move || {
            let mut route = local_route(endpoint);
            let step = Duration::from_millis(250);
            let mut waited = Duration::ZERO;
            while !done.load(Ordering::SeqCst) {
                std::thread::sleep(step);
                waited += step;
                if waited < PATH_POLL {
                    continue;
                }
                waited = Duration::ZERO;
                let now = local_route(endpoint);
                if now != route {
                    tracing::info!(%endpoint, "network path changed; recovering ET tunnel");
                    tunnel.path_changed();
                    route = now;
                }
            }
        });
        app
    }

    fn local_route(to: SocketAddr) -> Option<IpAddr> {
        let bind: SocketAddr = if to.is_ipv4() {
            ([0, 0, 0, 0], 0).into()
        } else {
            ([0u16; 8], 0).into()
        };
        let s = UdpSocket::bind(bind).ok()?;
        s.connect(to).ok()?;
        Some(s.local_addr().ok()?.ip())
    }

    pub async fn connect_client(
        home: &Path,
        address: &str,
        token: &str,
        ping: Duration,
        idle: Duration,
    ) -> anyhow::Result<Client> {
        let addr = EtAddress::parse(address)?;
        let io = connect_stream(home, address).await?;
        Client::connect_stream(&addr.ws_url(), token, io, ping, idle).await
    }

    pub async fn post_json(
        home: &Path,
        address: &str,
        path: &str,
        body: &[u8],
        timeout: Duration,
    ) -> anyhow::Result<(u16, Vec<u8>)> {
        let addr = EtAddress::parse(address)?;
        tokio::time::timeout(timeout, async {
            let mut io = connect_stream(home, address).await?;
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                addr.daemon_port,
                body.len()
            );
            io.write_all(head.as_bytes()).await?;
            io.write_all(body).await?;
            io.flush().await?;
            let mut raw = Vec::new();
            io.read_to_end(&mut raw).await?;
            parse_http_response(&raw)
        })
        .await
        .with_context(|| format!("{address}{path}: timed out"))?
    }

    pub async fn ssh_command(home: &Path, address: &str, cmd: &str) -> anyhow::Result<String> {
        let addr = EtAddress::parse(address)?;
        let (home, cmd) = (home.to_path_buf(), cmd.to_string());
        tokio::task::spawn_blocking(move || {
            let ssh = ssh_connect(&addr, &home)?;
            run(&ssh.sess, &cmd, &[])
        })
        .await?
    }

    pub async fn issue_token(home: &Path, address: &str, name: &str) -> anyhow::Result<String> {
        let cmd = token_issue_command(name)?;
        parse_token_output(&ssh_command(home, address, &cmd).await?)
    }

    fn gen_id_passkey() -> (String, String) {
        use rand::Rng;
        const ALNUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let mut rng = rand::rng();
        let mut pick = |n: usize| -> String {
            (0..n)
                .map(|_| ALNUM[rng.random_range(0..ALNUM.len())] as char)
                .collect()
        };
        (pick(16), pick(32))
    }
}

#[cfg_attr(not(feature = "et"), allow(dead_code))]
fn parse_idpasskey(out: &str) -> Option<(String, [u8; 32])> {
    let mut lines = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("IDPASSKEY:"));
    let (id, key) = lines.next()?.split_once('/')?;
    if lines.next().is_some()
        || id.len() != 16
        || !id.bytes().all(|b| b.is_ascii_alphanumeric())
        || key.len() != 32
        || !key.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    Some((id.to_string(), key.as_bytes().try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(kind: &str, body: &[u8]) -> Vec<u8> {
        let mut b = (kind.len() as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind.as_bytes());
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn parses_addresses() -> anyhow::Result<()> {
        let a = EtAddress::parse("et://alice@box.lan")?;
        assert_eq!(
            a,
            EtAddress {
                user: Some("alice".into()),
                host: "box.lan".into(),
                et_port: 2022,
                ssh_port: 22,
                daemon_port: 6866,
            }
        );
        assert_eq!(a.to_string(), "et://alice@box.lan");
        assert_eq!(a.ws_url(), "ws://127.0.0.1:6866/ws");
        let legacy = EtAddress::parse("et://alice@box.lan?port=7767")?;
        assert_eq!(legacy.to_string(), "et://alice@box.lan?port=7767");

        let a = EtAddress::parse(" ET://box:2023/ws?ssh=2222&port=9000 ")?;
        assert_eq!(
            (a.user.as_deref(), a.et_port, a.ssh_port, a.daemon_port),
            (None, 2023, 2222, 9000)
        );
        assert_eq!(a.to_string(), "et://box:2023?ssh=2222&port=9000");

        let a = EtAddress::parse("et://u@[fe80::1]:2100")?;
        assert_eq!((a.host.as_str(), a.et_port), ("fe80::1", 2100));
        assert_eq!(a.to_string(), "et://u@[fe80::1]:2100");
        assert_eq!(EtAddress::parse("et://10.0.0.2/")?.host, "10.0.0.2");
        for s in ["et://a@h", "et://h:1?ssh=2", "et://[::1]?port=3"] {
            assert_eq!(EtAddress::parse(s)?.to_string(), s);
        }
        Ok(())
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in [
            "ws://h:1",
            "et://",
            "et://@h",
            "et://h:0",
            "et://h:x",
            "et://h:70000",
            "et://fe80::1",
            "et://[::1",
            "et://h/other",
            "et://h?bogus=1",
            "et://h?ssh=0",
            "et://a b@h",
            "et://h h",
        ] {
            assert!(EtAddress::parse(bad).is_err(), "{bad}");
        }
        assert!(is_et("et://h") && is_et("Et://h") && !is_et("ws://h") && !is_et("et:"));
        assert_eq!(normalize("et://h:2022/"), "et://h");
        assert_eq!(normalize("et://h:0"), "et://h:0");
    }

    #[test]
    fn pins_host_keys_on_first_use() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let keys = HostKeys::new(dir.path());
        let k1 = blob("ssh-ed25519", &[1; 32]);
        let k2 = blob("ssh-ed25519", &[2; 32]);
        assert_eq!(keys.verify("Box.lan", 22, &k1)?, Pin::Added);
        assert_eq!(keys.verify("box.lan", 22, &k1)?, Pin::Known);
        let err = keys
            .verify("box.lan", 22, &k2)
            .expect_err("changed key accepted")
            .to_string();
        assert!(err.contains("does not match"), "{err}");
        assert!(err.contains(&fingerprint(&k2)), "{err}");
        assert_eq!(keys.verify("box.lan", 2222, &k2)?, Pin::Added);
        assert_eq!(keys.verify("box.lan", 2222, &k2)?, Pin::Known);
        let text = std::fs::read_to_string(keys.path())?;
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.starts_with("box.lan ssh-ed25519 "), "{text}");
        assert!(text.contains("[box.lan]:2222 ssh-ed25519 "), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(keys.path())?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(keys.verify("other", 22, &[0, 0]).is_err());
        Ok(())
    }

    #[test]
    fn reads_openssh_known_hosts_lines() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let k = blob("ecdsa-sha2-nistp256", &[7; 65]);
        std::fs::write(
            dir.path().join(KNOWN_HOSTS_FILE),
            format!(
                "# comment\n@revoked * ssh-rsa AAAA\nhost-a,10.0.0.1 ecdsa-sha2-nistp256 {}\ngarbage\n",
                STANDARD.encode(&k)
            ),
        )?;
        let keys = HostKeys::new(dir.path());
        assert_eq!(keys.verify("10.0.0.1", 22, &k)?, Pin::Known);
        assert_eq!(keys.verify("host-a", 22, &k)?, Pin::Known);
        assert!(
            keys.verify("host-a", 22, &blob("ssh-ed25519", &[0; 32]))
                .is_err()
        );
        Ok(())
    }

    fn run_with_fake_clis(command: &str, bins: &[&str]) -> anyhow::Result<String> {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let dir = home.path().join(".local/bin");
        std::fs::create_dir_all(&dir)?;
        for name in bins {
            let path = dir.join(name);
            std::fs::write(
                &path,
                format!("#!/bin/sh\necho '{{\"token\":\"{name}\"}}'\n"),
            )?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()?;
        parse_token_output(&String::from_utf8(out.stdout)?)
    }

    #[test]
    fn remote_commands_prefer_paseo_rs() -> anyhow::Result<()> {
        for command in [token_issue_command("phone-1")?, et_session_command()] {
            assert_eq!(
                run_with_fake_clis(&command, &["paseo-rs", "paseo"])?,
                "paseo-rs",
                "{command}"
            );
            assert_eq!(
                run_with_fake_clis(&command, &["paseo"])?,
                "paseo",
                "{command}"
            );
        }
        Ok(())
    }

    #[test]
    fn token_command_and_output() -> anyhow::Result<()> {
        assert_eq!(
            token_issue_command("phone-1")?,
            "sh -lc 'PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:$PATH\"; exec \"$(command -v paseo-rs || echo paseo)\" token issue --json --name phone-1'"
        );
        for bad in ["", "a b", "x'y", "$(id)", "a;b"] {
            assert!(token_issue_command(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_token_output("motd\n{\n  \"token\": \"x\"\n}\n")?, "x");
        assert_eq!(
            parse_token_output("motd\n{\"token\":\"pt_abc\"}\n")?,
            "pt_abc"
        );
        assert!(parse_token_output("no json").is_err());
        let (id, key) = ("A".repeat(16), "b".repeat(32));
        let ok = format!("motd\n{{\"id\":\"{id}\",\"passkey\":\"{key}\",\"port\":2022}}\n");
        let (i, k, p) = parse_et_session(&ok)?;
        assert_eq!((i.as_str(), &k[..], p), (id.as_str(), key.as_bytes(), 2022));
        let short = format!("{{\"id\":\"{id}\",\"passkey\":\"short\",\"port\":1}}");
        assert!(parse_et_session(&short).is_err());
        let no_port = format!("{{\"id\":\"{id}\",\"passkey\":\"{key}\"}}");
        assert!(parse_et_session(&no_port).is_err());
        Ok(())
    }

    #[test]
    fn parses_etterminal_output() {
        let id = "ABCDEFGHIJKLMNOP";
        let key = "0123456789abcdef0123456789abcdef";
        let (i, k) =
            parse_idpasskey(&format!("banner\nIDPASSKEY:{id}/{key}\n")).unwrap_or_default();
        assert_eq!((i.as_str(), &k[..]), (id, key.as_bytes()));
        assert!(parse_idpasskey("IDPASSKEY:short/key").is_none());
        assert!(parse_idpasskey(&format!("IDPASSKEY:{id}/{key}\nIDPASSKEY:{id}/{key}")).is_none());
    }

    #[test]
    fn parses_http_responses() -> anyhow::Result<()> {
        let (s, b) = parse_http_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")?;
        assert_eq!((s, b.as_slice()), (200, &b"{}"[..]));
        let (s, b) = parse_http_response(
            b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n",
        )?;
        assert_eq!((s, b.as_slice()), (403, &b"abcde"[..]));
        assert!(parse_http_response(b"HTTP/1.1 200").is_err());
        Ok(())
    }
}
