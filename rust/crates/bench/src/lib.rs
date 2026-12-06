//! Harness for the daemon benchmarks: a real `paseo daemon run` process on a
//! temp `PASEO_RS_HOME` and a random port, `/proc` sampling for its CPU and
//! RSS, a raw WebSocket connection (for runs without zstd and for consumers
//! that stop reading the socket), and percentile helpers.
//!
//! The scenarios live in `src/bin/paseo-bench.rs`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use paseo_core::client::Client;
use paseo_protocol::codec::ChannelCodecs;
use paseo_protocol::{
    CONTROL_CHANNEL, ClientMsg, Frame, Hello, PROTOCOL_VERSION, ServerMsg, flags,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

// ---------------------------------------------------------------- daemon

pub struct Daemon {
    pub home: PathBuf,
    pub url: String,
    pub token: String,
    pub repo: PathBuf,
    child: Child,
    _tmp: Option<tempfile::TempDir>,
}

pub struct DaemonOpts {
    pub paseo: PathBuf,
    pub acp: PathBuf,
    pub scratch: PathBuf,
    pub keep: bool,
}

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=bench",
            "-c",
            "user.email=bench@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()?;
    if !out.status.success() {
        bail!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn jj(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("jj").args(args).current_dir(dir).output()?;
    if !out.status.success() {
        bail!("jj {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn free_port() -> anyhow::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

impl Daemon {
    pub async fn start(o: &DaemonOpts) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&o.scratch)?;
        let tmp = tempfile::Builder::new()
            .prefix("home-")
            .tempdir_in(&o.scratch)?;
        let home = tmp.path().to_path_buf();
        let port = free_port()?;
        let addr = format!("127.0.0.1:{port}");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[server]\nlisten = {addr:?}\n\n\
                 [agents.providers.bench]\ncommand = {acp:?}\nname = \"Bench\"\n\n\
                 [terminals]\nidle_ms = 600000\n\n\
                 [notify]\nenabled = false\n\n\
                 [skills]\ntargets = [{skills:?}]\n",
                acp = o.acp.to_string_lossy(),
                skills = home.join("skills-target").to_string_lossy(),
            ),
        )?;
        let repo = home.join("repo");
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q"])?;
        std::fs::write(repo.join("README.md"), "bench\n")?;
        git(&repo, &["add", "."])?;
        git(&repo, &["commit", "-qm", "init"])?;
        // The daemon opens a git repository only once jj is colocated in it.
        jj(&repo, &["git", "init", "--colocate"])?;
        jj(&repo, &["config", "set", "--repo", "user.name", "bench"])?;
        jj(
            &repo,
            &["config", "set", "--repo", "user.email", "bench@example.com"],
        )?;

        // No daemon yet, so this writes the token to the database directly.
        let out = Command::new(&o.paseo)
            .args(["token", "issue", "--name", "bench"])
            .env("PASEO_RS_HOME", &home)
            .env_remove("PASEO_URL")
            .env_remove("PASEO_TOKEN")
            .stderr(Stdio::null())
            .output()
            .context("paseo token issue")?;
        let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if token.is_empty() {
            bail!("token issue printed nothing");
        }
        let log = std::fs::File::create(home.join("daemon.log"))?;
        let child = Command::new(&o.paseo)
            .args(["daemon", "run"])
            .env("PASEO_RS_HOME", &home)
            .env(
                "RUST_LOG",
                std::env::var("BENCH_RUST_LOG").unwrap_or("warn".into()),
            )
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("spawn paseo daemon run")?;
        let url = format!("ws://{addr}/ws");
        let d = Self {
            home,
            url,
            token,
            repo,
            child,
            _tmp: if o.keep {
                let _ = tmp.keep();
                None
            } else {
                Some(tmp)
            },
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(c) = Client::connect(&d.url, &d.token).await {
                c.close();
                break;
            }
            if Instant::now() > deadline {
                bail!(
                    "daemon did not come up; see {}",
                    d.home.join("daemon.log").display()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(d)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub async fn client(&self) -> anyhow::Result<Client> {
        Client::connect(&self.url, &self.token).await
    }

    pub fn proc(&self) -> ProcSample {
        ProcSample::read(self.pid())
    }

    pub fn db_path(&self) -> PathBuf {
        self.home.join("paseo.db")
    }

    /// Opens the repo as a project; returns the Main workspace id.
    pub async fn workspace(&self, c: &Client) -> anyhow::Result<String> {
        let r = c
            .call("project.open", json!({ "path": self.repo }), None)
            .await?;
        Ok(r["workspace"]["id"]
            .as_str()
            .context("workspace id")?
            .to_string())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- /proc

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcSample {
    pub at: Option<Instant>,
    /// utime + stime in clock ticks.
    pub cpu_ticks: u64,
    pub rss_kb: u64,
    pub hwm_kb: u64,
    pub threads: u64,
}

fn clk_tck() -> u64 {
    // sysconf(_SC_CLK_TCK) is 100 on every Linux we run on.
    100
}

impl ProcSample {
    pub fn read(pid: u32) -> Self {
        let mut s = Self {
            at: Some(Instant::now()),
            ..Default::default()
        };
        if !Path::new("/proc/self/stat").exists() {
            s.read_ps(pid);
            return s;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r)
        {
            let f: Vec<&str> = rest.split_whitespace().collect();
            // Fields after ")" start at field 3 (state); utime=14, stime=15.
            let ut: u64 = f.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
            let st: u64 = f.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
            s.cpu_ticks = ut + st;
        }
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            for l in status.lines() {
                let num = |l: &str| {
                    l.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                };
                if l.starts_with("VmRSS:") {
                    s.rss_kb = num(l);
                } else if l.starts_with("VmHWM:") {
                    s.hwm_kb = num(l);
                } else if l.starts_with("Threads:") {
                    s.threads = num(l);
                }
            }
        }
        s
    }

    /// Without `/proc` (macOS): CPU time and RSS from `ps`, threads from `ps -M`.
    fn read_ps(&mut self, pid: u32) {
        let ps = |args: &[&str]| {
            Command::new("ps")
                .args(args)
                .arg(pid.to_string())
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let out = ps(&["-o", "rss=,time=", "-p"]);
        let mut fields = out.split_whitespace();
        self.rss_kb = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        self.hwm_kb = self.rss_kb;
        // `[[hours:]minutes:]seconds.hundredths`
        let seconds = fields
            .next()
            .unwrap_or("0")
            .split(':')
            .fold(0.0, |total, part| {
                total * 60.0 + part.parse::<f64>().unwrap_or(0.0)
            });
        self.cpu_ticks = (seconds * clk_tck() as f64).round() as u64;
        self.threads = ps(&["-M", "-p"]).lines().count().saturating_sub(1) as u64;
    }

    /// CPU use between two samples, in percent of one core.
    pub fn cpu_pct_since(&self, earlier: &ProcSample) -> f64 {
        let (Some(a), Some(b)) = (earlier.at, self.at) else {
            return 0.0;
        };
        let secs = b.duration_since(a).as_secs_f64();
        if secs <= 0.0 {
            return 0.0;
        }
        (self.cpu_ticks.saturating_sub(earlier.cpu_ticks)) as f64 / clk_tck() as f64 / secs * 100.0
    }
}

/// Samples a pid every `every` until stopped; keeps the peak RSS seen.
pub struct Sampler {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<(u64, Vec<ProcSample>)>>,
    start: ProcSample,
}

impl Sampler {
    pub fn start(pid: u32, every: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let start = ProcSample::read(pid);
        let handle = std::thread::spawn(move || {
            let mut peak = 0;
            let mut all = vec![];
            while !s2.load(Ordering::SeqCst) {
                let s = ProcSample::read(pid);
                peak = peak.max(s.rss_kb);
                all.push(s);
                std::thread::sleep(every);
            }
            (peak, all)
        });
        Self {
            stop,
            handle: Some(handle),
            start,
        }
    }

    /// `(avg cpu %, peak rss kB, end sample)`.
    pub fn finish(mut self, pid: u32) -> (f64, u64, ProcSample) {
        self.stop.store(true, Ordering::SeqCst);
        let (peak, _) = self
            .handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let end = ProcSample::read(pid);
        (end.cpu_pct_since(&self.start), peak.max(end.rss_kb), end)
    }
}

// ---------------------------------------------------------------- raw connection

/// What a raw connection hands back.
#[derive(Debug)]
pub enum RawEvent {
    Msg(Box<ServerMsg>),
    Bytes(u16, Bytes),
}

/// A minimal protocol client over tokio-tungstenite with the codec chosen by
/// the caller. `paseo_core::client::Client` always offers zstd; this one can
/// turn it off. With `read = false` it never reads the socket after `welcome`
/// (a stalled consumer: TCP backpressure reaches the daemon's writer).
pub struct RawConn {
    pub tx: mpsc::UnboundedSender<ClientMsg>,
    pub rx: mpsc::UnboundedReceiver<RawEvent>,
    pub compressed: bool,
    /// Wire bytes received (after framing, before decompression).
    pub wire_bytes: Arc<std::sync::atomic::AtomicU64>,
    stop_reading: Arc<AtomicBool>,
}

impl RawConn {
    pub async fn connect(url: &str, token: &str, zstd: bool) -> anyhow::Result<Self> {
        let mut req = url.into_client_request()?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        let (mut sink, mut stream) = ws.split();
        let hello = ClientMsg {
            hello: Some(Hello {
                protocol: PROTOCOL_VERSION,
                codecs: if zstd { vec!["zstd".into()] } else { vec![] },
                client: Some("bench".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        sink.send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        let welcome = loop {
            match stream.next().await {
                Some(Ok(Message::Text(t))) => {
                    let m: ServerMsg = serde_json::from_str(&t)?;
                    if let Some(w) = m.welcome {
                        break w;
                    }
                    if let Some(e) = m.err {
                        bail!("{e}");
                    }
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
                None => bail!("closed before welcome"),
            }
        };
        let compressed = welcome.codec.is_some();
        let (tx, mut crx) = mpsc::unbounded_channel::<ClientMsg>();
        let (etx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut enc = ChannelCodecs::default();
            while let Some(m) = crx.recv().await {
                let json = serde_json::to_vec(&m).unwrap_or_default();
                let msg = if compressed {
                    let Ok(z) = enc.compress(CONTROL_CHANNEL, &json) else {
                        break;
                    };
                    Message::Binary(
                        Frame {
                            flags: flags::COMPRESSED,
                            channel: CONTROL_CHANNEL,
                            payload: z.into(),
                        }
                        .encode(),
                    )
                } else {
                    Message::Text(String::from_utf8_lossy(&json).into_owned().into())
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let wire = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let w2 = wire.clone();
        let stop_reading = Arc::new(AtomicBool::new(false));
        let stop2 = stop_reading.clone();
        tokio::spawn(async move {
            let mut dec = ChannelCodecs::default();
            loop {
                if stop2.load(Ordering::SeqCst) {
                    // Hold the stream without reading: the socket fills up.
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    continue;
                }
                let Some(Ok(m)) = stream.next().await else {
                    break;
                };
                let (ch, payload) = match m {
                    Message::Text(t) => {
                        w2.fetch_add(t.len() as u64, Ordering::Relaxed);
                        (CONTROL_CHANNEL, Bytes::from(t.as_bytes().to_vec()))
                    }
                    Message::Binary(b) => {
                        w2.fetch_add(b.len() as u64, Ordering::Relaxed);
                        let Some(f) = Frame::decode(&b) else { continue };
                        let p = if f.is_compressed() {
                            match dec.decompress(f.channel, &f.payload) {
                                Ok(v) => Bytes::from(v),
                                Err(_) => break,
                            }
                        } else {
                            f.payload
                        };
                        (f.channel, p)
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };
                let ev = if ch == CONTROL_CHANNEL {
                    match serde_json::from_slice::<ServerMsg>(&payload) {
                        Ok(m) => RawEvent::Msg(Box::new(m)),
                        Err(_) => continue,
                    }
                } else {
                    RawEvent::Bytes(ch, payload)
                };
                if etx.send(ev).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            tx,
            rx,
            compressed,
            wire_bytes: wire,
            stop_reading,
        })
    }

    /// Stop reading the socket (after messages already in flight).
    pub fn stall(&self) {
        self.stop_reading.store(true, Ordering::SeqCst);
    }

    pub fn send(&self, m: ClientMsg) -> anyhow::Result<()> {
        self.tx
            .send(m)
            .map_err(|_| anyhow::anyhow!("raw conn closed"))
    }

    /// Call and wait for the answer, passing other events to `other`.
    pub async fn call(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        mut other: impl FnMut(RawEvent),
    ) -> anyhow::Result<ServerMsg> {
        self.send(ClientMsg::call(id, method, params))?;
        loop {
            match self.rx.recv().await {
                Some(RawEvent::Msg(m)) if m.id == Some(id) => return Ok(*m),
                Some(ev) => other(ev),
                None => bail!("raw conn closed"),
            }
        }
    }
}

// ---------------------------------------------------------------- stats

#[derive(Debug, Clone, Default)]
pub struct Lat {
    pub us: Vec<u64>,
}

impl Lat {
    pub fn push(&mut self, d: Duration) {
        self.us.push(d.as_micros() as u64);
    }

    pub fn pct(&self, p: f64) -> f64 {
        if self.us.is_empty() {
            return f64::NAN;
        }
        let mut v = self.us.clone();
        v.sort_unstable();
        let i = ((p / 100.0) * (v.len() - 1) as f64).round() as usize;
        v[i.min(v.len() - 1)] as f64 / 1000.0
    }

    pub fn summary(&self) -> Value {
        json!({
            "n": self.us.len(),
            "p50_ms": round3(self.pct(50.0)),
            "p90_ms": round3(self.pct(90.0)),
            "p99_ms": round3(self.pct(99.0)),
            "max_ms": round3(self.pct(100.0)),
        })
    }
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn mb(bytes: u64) -> f64 {
    round3(bytes as f64 / (1024.0 * 1024.0))
}
