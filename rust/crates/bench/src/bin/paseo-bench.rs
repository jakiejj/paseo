//! Daemon benchmarks over the real WebSocket client. Each scenario starts its
//! own `paseo daemon run` (temp `PASEO_RS_HOME`, random port), drives it and
//! prints a JSON report; everything is also written to `--out`.
//!
//! ```text
//! paseo-bench [--paseo PATH] [--acp PATH] [--scratch DIR] [--out FILE] [--keep] SCENARIO...
//! SCENARIO: idle | throughput | echo | fanout | agent-stream | resume | churn | codec-mem | all
//! ```
//!
//! Sizes scale with env vars: `BENCH_TERM_MB` (default 200), `BENCH_ECHO_KEYS`
//! (300), `BENCH_FANOUT_SECS` (15), `BENCH_AGENTS` (4), `BENCH_CHUNKS` (20000),
//! `BENCH_CHUNK_RATE` (2000/s), `BENCH_RESUME_SECS` (20).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use paseo_bench::{Daemon, DaemonOpts, Lat, RawConn, RawEvent, Sampler, mb, round3};
use paseo_core::client::{Client, ClientEvent, SubHandle};
use paseo_protocol::ClientMsg;
use serde_json::{Value, json};

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut take = |flag: &str| -> Option<String> {
        let i = args.iter().position(|a| a == flag)?;
        args.remove(i);
        (i < args.len()).then(|| args.remove(i))
    };
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let paseo = take("--paseo")
        .map(PathBuf::from)
        .unwrap_or(exe_dir.join("paseo"));
    let acp = take("--acp")
        .map(PathBuf::from)
        .unwrap_or(exe_dir.join("paseo-bench-acp"));
    let scratch = take("--scratch")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("paseo-bench"));
    let out = take("--out").map(PathBuf::from);
    let keep = if let Some(i) = args.iter().position(|a| a == "--keep") {
        args.remove(i);
        true
    } else {
        false
    };
    // The daemon runs with another cwd: paths must be absolute.
    let paseo = std::fs::canonicalize(&paseo)
        .with_context(|| format!("{} not found (pass --paseo)", paseo.display()))?;
    let acp = std::fs::canonicalize(&acp)
        .with_context(|| format!("{} not found (pass --acp)", acp.display()))?;
    let mut scen = args;
    if scen.is_empty() || scen.iter().any(|s| s == "all") {
        scen = [
            "idle",
            "throughput",
            "echo",
            "fanout",
            "agent-stream",
            "resume",
            "churn",
        ]
        .map(String::from)
        .to_vec();
    }
    let opts = DaemonOpts {
        paseo,
        acp,
        scratch,
        keep,
    };
    let mut report = serde_json::Map::new();
    for sc in &scen {
        eprintln!("== {sc}");
        let t = Instant::now();
        let r = match sc.as_str() {
            "idle" => idle(&opts).await,
            "throughput" => throughput(&opts).await,
            "echo" => echo(&opts).await,
            "fanout" => fanout(&opts).await,
            "agent-stream" => agent_stream(&opts).await,
            "resume" => resume(&opts).await,
            "churn" => churn(&opts).await,
            "codec-mem" => codec_mem(&opts).await,
            other => Err(anyhow::anyhow!("unknown scenario {other}")),
        };
        let v = match r {
            Ok(v) => v,
            Err(e) => json!({ "error": format!("{e:#}") }),
        };
        eprintln!("{}", serde_json::to_string_pretty(&v)?);
        eprintln!("({sc} took {:.1}s)", t.elapsed().as_secs_f64());
        report.insert(sc.clone(), v);
    }
    let all = Value::Object(report);
    if let Some(out) = out {
        std::fs::write(&out, serde_json::to_string_pretty(&all)?)?;
        eprintln!("wrote {}", out.display());
    }
    println!("{}", serde_json::to_string_pretty(&all)?);
    Ok(())
}

// ---------------------------------------------------------------- helpers

async fn terminal(c: &Client, ws: &str, script: &str, title: &str) -> anyhow::Result<String> {
    let t = c
        .call(
            "terminal.create",
            json!({ "workspace_id": ws, "command": "sh", "args": ["-c", script],
                    "title": title, "cols": 120, "rows": 40 }),
            None,
        )
        .await?;
    Ok(s(&t["id"]))
}

/// Keeps the last bytes seen so a marker split across frames is still found.
struct Tail(Vec<u8>);

impl Tail {
    fn push(&mut self, b: &[u8]) -> &[u8] {
        self.0.extend_from_slice(b);
        let keep = 64usize;
        if self.0.len() > 4096 {
            let cut = self.0.len() - keep;
            self.0.drain(..cut);
        }
        &self.0
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Sample the daemon's RSS after things settle.
async fn settled_rss(d: &Daemon) -> u64 {
    tokio::time::sleep(Duration::from_millis(1500)).await;
    d.proc().rss_kb
}

// ---------------------------------------------------------------- idle

async fn idle(o: &DaemonOpts) -> anyhow::Result<Value> {
    let d = Daemon::start(o).await?;
    let boot = settled_rss(&d).await;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    // host.ping RTT: the floor for every call.
    let mut ping = Lat::default();
    for _ in 0..500 {
        let t = Instant::now();
        c.call("host.ping", Value::Null, None).await?;
        ping.push(t.elapsed());
    }
    let mut conns = vec![];
    for _ in 0..20 {
        conns.push(d.client().await?);
    }
    let with_conns = settled_rss(&d).await;
    let p0 = d.proc();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let p1 = d.proc();
    let mut terms = vec![];
    for i in 0..10 {
        terms.push(terminal(&c, &ws, "exec cat", &format!("idle{i}")).await?);
    }
    let with_terms = settled_rss(&d).await;
    Ok(json!({
        "rss_boot_mb": mb(boot * 1024),
        "rss_21_conns_mb": mb(with_conns * 1024),
        "rss_21_conns_10_terms_mb": mb(with_terms * 1024),
        "idle_cpu_pct_5s": round3(p1.cpu_pct_since(&p0)),
        "threads": p1.threads,
        "host_ping_rtt": ping.summary(),
    }))
}

// ---------------------------------------------------------------- throughput

#[derive(Clone, Copy, Debug)]
enum Mode {
    /// `paseo_core::client::Client` (always zstd).
    Client,
    RawZstd,
    RawPlain,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Client => "client_zstd",
            Mode::RawZstd => "raw_zstd",
            Mode::RawPlain => "raw_plain",
        }
    }
}

/// One subscriber for terminal output, whichever client it uses.
#[allow(clippy::large_enum_variant)]
enum OutSub {
    Client {
        c: Client,
        sub: SubHandle,
    },
    Raw {
        conn: RawConn,
        channel: u16,
        sub_id: u64,
        next_id: u64,
    },
}

enum Got {
    Bytes(Bytes),
    Resync,
    Closed,
    Other,
}

impl OutSub {
    async fn open(d: &Daemon, mode: Mode, term: &str) -> anyhow::Result<Self> {
        match mode {
            Mode::Client => {
                let c = d.client().await?;
                let sub = c
                    .subscribe("terminal.output", json!({ "id": term }), None, None)
                    .await?;
                Ok(OutSub::Client { c, sub })
            }
            Mode::RawZstd | Mode::RawPlain => {
                let conn =
                    RawConn::connect(&d.url, &d.token, matches!(mode, Mode::RawZstd)).await?;
                let mut s = OutSub::Raw {
                    conn,
                    channel: 0,
                    sub_id: 0,
                    next_id: 1,
                };
                s.resubscribe(term).await?;
                Ok(s)
            }
        }
    }

    async fn resubscribe(&mut self, term: &str) -> anyhow::Result<()> {
        match self {
            OutSub::Client { c, sub } => {
                *sub = c
                    .subscribe("terminal.output", json!({ "id": term }), None, None)
                    .await?;
            }
            OutSub::Raw {
                conn,
                channel,
                sub_id,
                next_id,
            } => {
                let id = *next_id;
                *next_id += 1;
                conn.send(ClientMsg::sub(
                    id,
                    "terminal.output",
                    json!({ "id": term }),
                    None,
                ))?;
                loop {
                    match conn.rx.recv().await {
                        Some(RawEvent::Msg(m)) if m.id == Some(id) => {
                            if let Some(e) = m.err {
                                bail!("{e}");
                            }
                            *channel = m.channel.context("binary channel")?;
                            *sub_id = id;
                            break;
                        }
                        Some(_) => {}
                        None => bail!("raw closed"),
                    }
                }
            }
        }
        Ok(())
    }

    async fn next(&mut self) -> Got {
        match self {
            OutSub::Client { sub, .. } => match sub.events.recv().await {
                Some(ClientEvent::Bytes(b)) => Got::Bytes(b),
                Some(ClientEvent::Msg(m)) if m.resync.is_some() => Got::Resync,
                Some(ClientEvent::Msg(m)) if m.closed.is_some() => Got::Closed,
                Some(_) => Got::Other,
                None => Got::Closed,
            },
            OutSub::Raw {
                conn,
                channel,
                sub_id,
                ..
            } => match conn.rx.recv().await {
                Some(RawEvent::Bytes(ch, b)) if ch == *channel => Got::Bytes(b),
                Some(RawEvent::Msg(m)) if m.sub == Some(*sub_id) && m.resync.is_some() => {
                    Got::Resync
                }
                Some(RawEvent::Msg(m)) if m.sub == Some(*sub_id) && m.closed.is_some() => {
                    Got::Closed
                }
                Some(_) => Got::Other,
                None => Got::Closed,
            },
        }
    }

    fn wire_bytes(&self) -> Option<u64> {
        match self {
            OutSub::Raw { conn, .. } => Some(conn.wire_bytes.load(Ordering::Relaxed)),
            OutSub::Client { .. } => None,
        }
    }

    async fn input(&mut self, d: &Daemon, term: &str, data: &str) -> anyhow::Result<()> {
        // Inputs go over a separate client so the subscriber's socket is only output.
        let c = d.client().await?;
        c.call("terminal.input", json!({ "id": term, "data": data }), None)
            .await?;
        c.close();
        Ok(())
    }
}

/// Make a ~`mb` MiB text file that looks like build/log output.
fn big_file(dir: &Path, mib: u64) -> anyhow::Result<PathBuf> {
    let p = dir.join(format!("big-{mib}m.txt"));
    if p.exists() {
        return Ok(p);
    }
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(&p)?);
    let target = mib << 20;
    let mut n = 0u64;
    let mut i = 0u64;
    while n < target {
        let line = format!(
            "{i:>8} \x1b[32m   Compiling\x1b[0m crate-{} v0.{}.{} (/home/user/src/project/crates/module_{}/src/lib.rs:{}:{})\n",
            i % 97,
            i % 13,
            i % 7,
            i % 211,
            i % 1000,
            i % 80
        );
        f.write_all(line.as_bytes())?;
        n += line.len() as u64;
        i += 1;
    }
    f.flush()?;
    Ok(p)
}

async fn throughput_run(
    d: &Daemon,
    ws: &str,
    mode: Mode,
    label: &str,
    producer: &str,
) -> anyhow::Result<Value> {
    let c = d.client().await?;
    let times = d.home.join(format!("times-{label}-{}", mode.name()));
    let script = format!(
        "stty -echo; read _; s=$(date +%s%N); {producer}; e=$(date +%s%N); echo $s $e > {times}; printf '\\n__BENCH_DONE__\\n'; exec sleep 600",
        times = times.display()
    );
    let term = terminal(&c, ws, &script, label).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut sub = OutSub::open(d, mode, &term).await?;
    let sampler = Sampler::start(d.pid(), Duration::from_millis(100));
    let t0 = Instant::now();
    sub.input(d, &term, "\n").await?;
    let mut tail = Tail(vec![]);
    let mut bytes = 0u64;
    let mut frames = 0u64;
    let mut resyncs = 0u64;
    let mut first_byte = None;
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut done = false;
    while Instant::now() < deadline {
        let got = tokio::time::timeout(Duration::from_secs(30), sub.next()).await;
        match got {
            Ok(Got::Bytes(b)) => {
                first_byte.get_or_insert_with(|| t0.elapsed());
                bytes += b.len() as u64;
                frames += 1;
                if contains(tail.push(&b), b"__BENCH_DONE__") {
                    done = true;
                    break;
                }
            }
            Ok(Got::Resync) => {
                resyncs += 1;
                sub.resubscribe(&term).await?;
            }
            Ok(Got::Closed) => bail!("terminal.output closed"),
            Ok(Got::Other) => {}
            Err(_) => break,
        }
    }
    let elapsed = t0.elapsed();
    let (cpu, peak_rss, _) = sampler.finish(d.pid());
    let produced = std::fs::read_to_string(&times).unwrap_or_default();
    let mut it = produced
        .split_whitespace()
        .filter_map(|v| v.parse::<u64>().ok());
    let producer_secs = match (it.next(), it.next()) {
        (Some(a), Some(b)) => (b - a) as f64 / 1e9,
        _ => f64::NAN,
    };
    let wire = sub.wire_bytes();
    let _ = c.call("terminal.remove", json!({ "id": term }), None).await;
    let rss_after = settled_rss(d).await;
    Ok(json!({
        "mode": mode.name(),
        "workload": label,
        "completed": done,
        "secs_to_marker": round3(elapsed.as_secs_f64()),
        "first_byte_ms": first_byte.map(|f| round3(f.as_secs_f64() * 1000.0)),
        "producer_secs": round3(producer_secs),
        "bytes_received_mb": mb(bytes),
        "delivered_mb_s": round3(mb(bytes) / elapsed.as_secs_f64()),
        "frames": frames,
        "avg_frame_bytes": bytes.checked_div(frames).unwrap_or(0),
        "wire_mb": wire.map(mb),
        "resyncs": resyncs,
        "daemon_cpu_pct": round3(cpu),
        "daemon_peak_rss_mb": mb(peak_rss * 1024),
        "daemon_rss_after_remove_mb": mb(rss_after * 1024),
    }))
}

async fn throughput(o: &DaemonOpts) -> anyhow::Result<Value> {
    let size = env_u64("BENCH_TERM_MB", 200);
    let file = big_file(&o.scratch, size / 2)?;
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    let rss0 = settled_rss(&d).await;
    let mut runs = vec![];
    let yes = format!("yes | head -c {}", size << 20);
    let cat = format!("cat {}", file.display());
    for mode in [Mode::Client, Mode::RawZstd, Mode::RawPlain] {
        for (label, prod) in [("yes", yes.as_str()), ("cat_file", cat.as_str())] {
            eprintln!("  {label} via {}", mode.name());
            let r = throughput_run(&d, &ws, mode, label, prod).await;
            runs.push(r.unwrap_or_else(
                |e| json!({"mode": mode.name(), "workload": label, "error": format!("{e:#}")}),
            ));
        }
    }
    Ok(json!({
        "yes_bytes_mb": size,
        "cat_file_mb": size / 2,
        "rss_before_mb": mb(rss0 * 1024),
        "runs": runs,
    }))
}

// ---------------------------------------------------------------- echo

/// Keystroke -> echo latency for one terminal running `cat`.
async fn echo_once(d: &Daemon, ws: &str, mode: Mode, keys: u64) -> anyhow::Result<Value> {
    let c = d.client().await?;
    let term = terminal(&c, ws, "exec cat", "echo").await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut lat = Lat::default();
    let mut ack = Lat::default();
    let alphabet: Vec<char> = ('a'..='z').chain('A'..='Z').collect();
    match mode {
        Mode::Client => {
            let mut sub = c
                .subscribe("terminal.output", json!({ "id": term }), None, None)
                .await?;
            for i in 0..keys {
                let ch = alphabet[(i % alphabet.len() as u64) as usize];
                let t = Instant::now();
                let call = c.call(
                    "terminal.input",
                    json!({ "id": term, "data": ch.to_string() }),
                    None,
                );
                let wait = async {
                    loop {
                        match sub.events.recv().await {
                            Some(ClientEvent::Bytes(b)) if b.contains(&(ch as u8)) => {
                                return Some(t.elapsed());
                            }
                            Some(_) => {}
                            None => return None,
                        }
                    }
                };
                let (r, e) = tokio::join!(
                    async {
                        let r = call.await;
                        (r, t.elapsed())
                    },
                    tokio::time::timeout(Duration::from_secs(5), wait)
                );
                r.0?;
                ack.push(r.1);
                match e {
                    Ok(Some(d)) => lat.push(d),
                    _ => bail!("echo {i} lost"),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Mode::RawZstd | Mode::RawPlain => {
            let mut conn =
                RawConn::connect(&d.url, &d.token, matches!(mode, Mode::RawZstd)).await?;
            conn.send(ClientMsg::sub(
                1,
                "terminal.output",
                json!({ "id": term }),
                None,
            ))?;
            let channel = loop {
                match conn.rx.recv().await {
                    Some(RawEvent::Msg(m)) if m.id == Some(1) => break m.channel.context("ch")?,
                    Some(_) => {}
                    None => bail!("closed"),
                }
            };
            for i in 0..keys {
                let ch = alphabet[(i % alphabet.len() as u64) as usize];
                let id = 100 + i;
                let t = Instant::now();
                conn.send(ClientMsg::call(
                    id,
                    "terminal.input",
                    json!({ "id": term, "data": ch.to_string() }),
                ))?;
                let (mut got_ack, mut got_echo) = (false, false);
                let dl = Instant::now() + Duration::from_secs(5);
                while !(got_ack && got_echo) {
                    let ev = tokio::time::timeout_at(dl.into(), conn.rx.recv())
                        .await
                        .ok()
                        .flatten();
                    match ev {
                        Some(RawEvent::Msg(m)) if m.id == Some(id) => {
                            got_ack = true;
                            ack.push(t.elapsed());
                        }
                        Some(RawEvent::Bytes(c2, b))
                            if c2 == channel && b.contains(&(ch as u8)) =>
                        {
                            if !got_echo {
                                got_echo = true;
                                lat.push(t.elapsed());
                            }
                        }
                        Some(_) => {}
                        None => bail!("echo {i} lost"),
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    let _ = c.call("terminal.remove", json!({ "id": term }), None).await;
    Ok(json!({ "mode": mode.name(), "echo": lat.summary(), "input_call_ack": ack.summary() }))
}

/// Background load for "under load" runs: a terminal flooding output to a
/// subscriber on its own connection, and agents streaming to timeline subscribers.
struct Load {
    stop: tokio_util_shim::Stop,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    pub bytes: Arc<AtomicU64>,
}

mod tokio_util_shim {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone, Default)]
    pub struct Stop(Arc<AtomicBool>);
    impl Stop {
        pub fn set(&self) {
            self.0.store(true, Ordering::SeqCst)
        }
        pub fn is_set(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
}

impl Load {
    async fn start(
        d: &Daemon,
        ws: &str,
        flood_terms: usize,
        agents: usize,
    ) -> anyhow::Result<Self> {
        let stop = tokio_util_shim::Stop::default();
        let bytes = Arc::new(AtomicU64::new(0));
        let mut tasks = vec![];
        let c = d.client().await?;
        for i in 0..flood_terms {
            // Build-log-like output, ~1-2 MB/s, forever.
            let term = terminal(
                &c,
                ws,
                "while :; do seq 1 2000 | sed 's/^/   Compiling crate-/'; sleep 0.02; done",
                &format!("flood{i}"),
            )
            .await?;
            let sc = d.client().await?;
            let mut sub = sc
                .subscribe("terminal.output", json!({ "id": term }), None, None)
                .await?;
            let (stop2, b2) = (stop.clone(), bytes.clone());
            tasks.push(tokio::spawn(async move {
                let _keep = sc;
                while !stop2.is_set() {
                    match tokio::time::timeout(Duration::from_millis(200), sub.events.recv()).await
                    {
                        Ok(Some(ClientEvent::Bytes(b))) => {
                            b2.fetch_add(b.len() as u64, Ordering::Relaxed);
                        }
                        Ok(Some(_)) | Err(_) => {}
                        Ok(None) => break,
                    }
                }
            }));
        }
        for _ in 0..agents {
            let a = c
                .call(
                    "agent.create",
                    json!({ "workspace_id": ws, "provider": "bench",
                            "prompt": "stream 1000000 1000 24 0" }),
                    None,
                )
                .await?;
            let id = s(&a["id"]);
            let sc = d.client().await?;
            let mut sub = sc
                .subscribe("agent.timeline", json!({ "id": id }), None, None)
                .await?;
            let stop2 = stop.clone();
            let c2 = c.clone();
            tasks.push(tokio::spawn(async move {
                let _keep = sc;
                while !stop2.is_set() {
                    match tokio::time::timeout(Duration::from_millis(200), sub.events.recv()).await
                    {
                        Ok(Some(_)) | Err(_) => {}
                        Ok(None) => break,
                    }
                }
                let _ = c2.call("agent.cancel", json!({ "id": id }), None).await;
            }));
        }
        Ok(Self { stop, tasks, bytes })
    }

    async fn stop(self) {
        self.stop.set();
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

async fn echo(o: &DaemonOpts) -> anyhow::Result<Value> {
    let keys = env_u64("BENCH_ECHO_KEYS", 300);
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    let mut idle_runs = vec![];
    for mode in [Mode::Client, Mode::RawZstd, Mode::RawPlain] {
        idle_runs.push(echo_once(&d, &ws, mode, keys).await?);
    }
    let load = Load::start(&d, &ws, 2, 2).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let sampler = Sampler::start(d.pid(), Duration::from_millis(100));
    let t = Instant::now();
    let mut loaded_runs = vec![];
    for mode in [Mode::Client, Mode::RawPlain] {
        loaded_runs.push(echo_once(&d, &ws, mode, keys).await?);
    }
    let secs = t.elapsed().as_secs_f64();
    let (cpu, peak, _) = sampler.finish(d.pid());
    let flood = load.bytes.load(Ordering::Relaxed);
    load.stop().await;
    Ok(json!({
        "keys": keys,
        "idle": idle_runs,
        "under_load": {
            "load": "2 terminals flooding build-like output to their own subscribers + 2 agents streaming 1000 chunks/s",
            "flood_mb_s_delivered": round3(mb(flood) / secs),
            "daemon_cpu_pct": round3(cpu),
            "daemon_peak_rss_mb": mb(peak * 1024),
            "runs": loaded_runs,
        },
    }))
}

// ---------------------------------------------------------------- fanout

#[derive(Default)]
struct ConnStats {
    events: AtomicU64,
    bytes: AtomicU64,
    resyncs: AtomicU64,
    ended: AtomicU64,
}

async fn fanout(o: &DaemonOpts) -> anyhow::Result<Value> {
    let secs = env_u64("BENCH_FANOUT_SECS", 15);
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    let rss0 = settled_rss(&d).await;
    // 4 terminals with steady output, 2 agents streaming, 1 probe terminal.
    let mut terms = vec![];
    for i in 0..4 {
        terms.push(
            terminal(
                &c,
                &ws,
                "while :; do seq 1 500 | sed 's/^/line /'; sleep 0.05; done",
                &format!("out{i}"),
            )
            .await?,
        );
    }
    let mut agents = vec![];
    for _ in 0..2 {
        let a = c
            .call(
                "agent.create",
                json!({ "workspace_id": ws, "provider": "bench",
                        "prompt": "stream 1000000 500 24 100" }),
                None,
            )
            .await?;
        agents.push(s(&a["id"]));
    }
    let probe = terminal(&c, &ws, "exec cat", "probe").await?;

    // Per connection: 4 terminal.output + agents + terminals + attention +
    // 2 agent.timeline + workspaces = 10 subscriptions. 20 connections = 200.
    let topics: Vec<(String, Value)> = terms
        .iter()
        .map(|t| ("terminal.output".to_string(), json!({ "id": t })))
        .chain([
            ("agents".to_string(), Value::Null),
            ("terminals".to_string(), Value::Null),
            ("attention".to_string(), Value::Null),
            ("workspaces".to_string(), Value::Null),
        ])
        .chain(
            agents
                .iter()
                .map(|a| ("agent.timeline".to_string(), json!({ "id": a }))),
        )
        .collect();
    const FAST: usize = 14;
    const SLOW: usize = 4;
    const STALLED: usize = 2;
    let stop = tokio_util_shim::Stop::default();
    let mut tasks = vec![];
    let mut stats: Vec<(String, Arc<ConnStats>)> = vec![];
    let mut keep_clients = vec![];
    let mut keep_raw = vec![];
    let sub_start = Instant::now();
    for ci in 0..(FAST + SLOW) {
        let kind = if ci < FAST { "fast" } else { "slow" };
        let cl = d.client().await?;
        let st = Arc::new(ConnStats::default());
        stats.push((kind.to_string(), st.clone()));
        for (topic, params) in &topics {
            let mut sub = cl.subscribe(topic, params.clone(), None, None).await?;
            let (stop2, st2) = (stop.clone(), st.clone());
            let slow = kind == "slow";
            tasks.push(tokio::spawn(async move {
                while !stop2.is_set() {
                    match tokio::time::timeout(Duration::from_millis(200), sub.events.recv()).await
                    {
                        Ok(Some(ev)) => {
                            st2.events.fetch_add(1, Ordering::Relaxed);
                            match ev {
                                ClientEvent::Bytes(b) => {
                                    st2.bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
                                }
                                ClientEvent::Msg(m) if m.resync.is_some() => {
                                    st2.resyncs.fetch_add(1, Ordering::Relaxed);
                                }
                                ClientEvent::Msg(_) => {}
                            }
                            if slow {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                        Ok(None) => {
                            st2.ended.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => {}
                    }
                }
            }));
        }
        keep_clients.push(cl);
    }
    for _ in 0..STALLED {
        let mut raw = RawConn::connect(&d.url, &d.token, true).await?;
        for (i, (topic, params)) in topics.iter().enumerate() {
            raw.send(ClientMsg::sub(i as u64 + 1, topic, params.clone(), None))?;
        }
        // Wait for the answers, then stop reading the socket.
        let mut answered = 0;
        while answered < topics.len() {
            match tokio::time::timeout(Duration::from_secs(10), raw.rx.recv()).await {
                Ok(Some(RawEvent::Msg(m))) if m.id.is_some() => answered += 1,
                Ok(Some(_)) => {}
                _ => bail!("stalled conn setup"),
            }
        }
        raw.stall();
        keep_raw.push(raw);
    }
    let subscribe_secs = sub_start.elapsed().as_secs_f64();
    let total_subs = (FAST + SLOW + STALLED) * topics.len();

    // Probe keystroke latency on its own fast connection during the fan-out.
    let pc = d.client().await?;
    let mut psub = pc
        .subscribe("terminal.output", json!({ "id": probe }), None, None)
        .await?;
    let sampler = Sampler::start(d.pid(), Duration::from_millis(200));
    let mut lat = Lat::default();
    let mut rss_track = vec![];
    let t0 = Instant::now();
    let mut i = 0u64;
    let mut lost = 0u64;
    while t0.elapsed() < Duration::from_secs(secs) {
        let ch = (b'a' + (i % 26) as u8) as char;
        let t = Instant::now();
        let call = pc.call(
            "terminal.input",
            json!({ "id": probe, "data": ch.to_string() }),
            None,
        );
        let wait = async {
            loop {
                match psub.events.recv().await {
                    Some(ClientEvent::Bytes(b)) if b.contains(&(ch as u8)) => return true,
                    Some(_) => {}
                    None => return false,
                }
            }
        };
        let (r, ok) = tokio::join!(call, tokio::time::timeout(Duration::from_secs(5), wait));
        r?;
        match ok {
            Ok(true) => lat.push(t.elapsed()),
            _ => lost += 1,
        }
        i += 1;
        if i.is_multiple_of(50) {
            rss_track.push(mb(d.proc().rss_kb * 1024));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let (cpu, peak, _) = sampler.finish(d.pid());
    stop.set();
    for t in tasks {
        let _ = t.await;
    }
    let agg = |kind: &str| {
        let v: Vec<&Arc<ConnStats>> = stats
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, s)| s)
            .collect();
        let n = v.len().max(1) as f64;
        let sum = |f: &dyn Fn(&ConnStats) -> u64| v.iter().map(|s| f(s)).sum::<u64>();
        json!({
            "connections": v.len(),
            "events_per_conn_s": round3(sum(&|s| s.events.load(Ordering::Relaxed)) as f64 / n / elapsed),
            "terminal_mb_per_conn_s": round3(mb(sum(&|s| s.bytes.load(Ordering::Relaxed))) / n / elapsed),
            "resyncs": sum(&|s| s.resyncs.load(Ordering::Relaxed)),
            "subs_ended": sum(&|s| s.ended.load(Ordering::Relaxed)),
        })
    };
    for a in &agents {
        let _ = c.call("agent.cancel", json!({ "id": a }), None).await;
    }
    // Drop the stalled connections and see whether memory comes back.
    drop(keep_raw);
    drop(keep_clients);
    let rss_end = settled_rss(&d).await;
    Ok(json!({
        "subscriptions": total_subs,
        "connections": FAST + SLOW + STALLED,
        "subscribe_all_secs": round3(subscribe_secs),
        "fast": agg("fast"),
        "slow_20ms_per_event": agg("slow"),
        "stalled_never_read": STALLED,
        "probe_echo": lat.summary(),
        "probe_lost": lost,
        "daemon_cpu_pct": round3(cpu),
        "daemon_rss_before_mb": mb(rss0 * 1024),
        "daemon_peak_rss_mb": mb(peak * 1024),
        "daemon_rss_track_mb": rss_track,
        "daemon_rss_after_disconnect_mb": mb(rss_end * 1024),
    }))
}

// ---------------------------------------------------------------- agent stream

fn db_stats(db: &Path) -> anyhow::Result<Value> {
    let c = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_secs(5))?;
    let (rows, bytes): (i64, i64) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(delta)),0) FROM changes WHERE topic='agent.timeline'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (all_rows, all_bytes): (i64, i64) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(delta)),0) FROM changes",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (items, item_bytes): (i64, i64) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(data)),0) FROM timeline_items",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let size = |p: PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let wal = db.with_extension("db-wal");
    Ok(json!({
        "timeline_changes": rows,
        "timeline_changes_mb": mb(bytes as u64),
        "all_changes": all_rows,
        "all_changes_mb": mb(all_bytes as u64),
        "timeline_items": items,
        "timeline_items_mb": mb(item_bytes as u64),
        "db_file_mb": mb(size(db.to_path_buf())),
        "wal_file_mb": mb(size(wal)),
    }))
}

async fn agent_stream_run(
    d: &Daemon,
    ws: &str,
    agents: u64,
    chunks: u64,
    rate: u64,
    bytes: u64,
    tool_every: u64,
) -> anyhow::Result<Value> {
    let c = d.client().await?;
    let before = db_stats(&d.db_path())?;
    let mut ids = vec![];
    for _ in 0..agents {
        // Created idle so the subscriber sees the whole turn.
        let a = c
            .call(
                "agent.create",
                json!({ "workspace_id": ws, "provider": "bench" }),
                None,
            )
            .await?;
        ids.push(s(&a["id"]));
    }
    // One subscriber per agent on its own connection.
    let delta_msgs = Arc::new(AtomicU64::new(0));
    let delta_bytes = Arc::new(AtomicU64::new(0));
    let resyncs = Arc::new(AtomicU64::new(0));
    let max_gap_ms = Arc::new(AtomicU64::new(0));
    let mut tasks = vec![];
    for id in &ids {
        let sc = d.client().await?;
        let mut sub = sc
            .subscribe("agent.timeline", json!({ "id": id }), None, None)
            .await?;
        let (m, b, r, g) = (
            delta_msgs.clone(),
            delta_bytes.clone(),
            resyncs.clone(),
            max_gap_ms.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let _keep = sc;
            let mut last: Option<Instant> = None;
            while let Some(ev) = sub.events.recv().await {
                if let ClientEvent::Msg(msg) = ev {
                    if msg.resync.is_some() {
                        r.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    if let Some(dl) = &msg.delta {
                        m.fetch_add(1, Ordering::Relaxed);
                        b.fetch_add(dl.to_string().len() as u64, Ordering::Relaxed);
                        let now = Instant::now();
                        if let Some(l) = last {
                            g.fetch_max(
                                now.duration_since(l).as_millis() as u64,
                                Ordering::Relaxed,
                            );
                        }
                        last = Some(now);
                        if dl["item"]["kind"] == "turn_end" {
                            break;
                        }
                    }
                }
            }
        }));
    }
    let sampler = Sampler::start(d.pid(), Duration::from_millis(100));
    let t0 = Instant::now();
    for id in &ids {
        c.call(
            "agent.prompt",
            json!({ "id": id, "text": format!("stream {chunks} {rate} {bytes} {tool_every}") }),
            None,
        )
        .await?;
    }
    for id in &ids {
        let r = c
            .call(
                "agent.wait",
                json!({ "id": id, "timeout_ms": 600_000 }),
                None,
            )
            .await?;
        if r["status"] != "idle" {
            bail!("agent {id} ended {}", r["status"]);
        }
    }
    let turn_secs = t0.elapsed().as_secs_f64();
    for t in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
    }
    let (cpu, peak, _) = sampler.finish(d.pid());
    let after = db_stats(&d.db_path())?;
    // A timeline.get the way MCP get_agent_activity does it.
    let t = Instant::now();
    let tl = c
        .call(
            "agent.timeline.get",
            json!({ "id": ids[0], "limit": 200 }),
            None,
        )
        .await?;
    let get_ms = t.elapsed().as_secs_f64() * 1000.0;
    let text_bytes: usize = tl
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["data"]["text"].as_str())
        .map(str::len)
        .sum();
    let dm = delta_msgs.load(Ordering::Relaxed);
    let db_b = delta_bytes.load(Ordering::Relaxed);
    let diff =
        |k: &str| round3(after[k].as_f64().unwrap_or(0.0) - before[k].as_f64().unwrap_or(0.0));
    for id in &ids {
        let _ = c.call("agent.archive", json!({ "id": id }), None).await;
    }
    Ok(json!({
        "agents": agents,
        "chunks_per_agent": chunks,
        "chunk_rate_per_s": rate,
        "chunk_bytes": bytes,
        "tool_every": tool_every,
        "text_per_agent_mb": mb(chunks * bytes),
        "ideal_turn_secs": round3(chunks as f64 / rate as f64),
        "actual_turn_secs": round3(turn_secs),
        "subscriber_delta_msgs": dm,
        "subscriber_delta_mb": mb(db_b),
        "subscriber_amplification": round3(db_b as f64 / (agents * chunks * bytes).max(1) as f64),
        "max_gap_between_deltas_ms": max_gap_ms.load(Ordering::Relaxed),
        "resyncs": resyncs.load(Ordering::Relaxed),
        "changes_added": diff("timeline_changes"),
        "changes_added_mb": diff("timeline_changes_mb"),
        "timeline_items_added_mb": diff("timeline_items_mb"),
        "db_file_mb_after": after["db_file_mb"],
        "wal_file_mb_after": after["wal_file_mb"],
        "daemon_cpu_pct": round3(cpu),
        "daemon_peak_rss_mb": mb(peak * 1024),
        "timeline_get_200_ms": round3(get_ms),
        "timeline_get_200_text_mb": mb(text_bytes as u64),
    }))
}

async fn agent_stream(o: &DaemonOpts) -> anyhow::Result<Value> {
    let agents = env_u64("BENCH_AGENTS", 4);
    let chunks = env_u64("BENCH_CHUNKS", 20_000);
    let rate = env_u64("BENCH_CHUNK_RATE", 2000);
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    let rss0 = settled_rss(&d).await;
    let mut runs = vec![];
    eprintln!("  one long message per agent");
    runs.push(agent_stream_run(&d, &ws, agents, chunks, rate, 24, 0).await?);
    eprintln!("  text interleaved with tool calls every 100 chunks");
    runs.push(agent_stream_run(&d, &ws, agents, chunks, rate, 24, 100).await?);
    eprintln!("  single agent, 4x rate");
    runs.push(agent_stream_run(&d, &ws, 1, chunks, rate * 4, 24, 0).await?);
    let rss_end = settled_rss(&d).await;
    Ok(json!({
        "rss_before_mb": mb(rss0 * 1024),
        "rss_after_mb": mb(rss_end * 1024),
        "runs": runs,
        "db_end": db_stats(&d.db_path())?,
    }))
}

// ---------------------------------------------------------------- resume

/// What one subscriber saw of a topic.
#[derive(Default, Debug)]
struct Seen {
    seqs: Vec<u64>,
    /// item id -> (done, text len in UTF-16 units, status) from the latest
    /// upsert or append.
    items: BTreeMap<String, (bool, usize, String)>,
    removed: BTreeSet<String>,
    order_violations: u64,
    /// Appends for an item we don't hold, or whose text is shorter than
    /// their offset: a missed upsert (a real client would resubscribe).
    append_gaps: u64,
    duplicates: u64,
    snapshots_on_resume: u64,
}

impl Seen {
    fn apply(&mut self, seq: u64, delta: &Value, strict: bool) {
        if let Some(&last) = self.seqs.last() {
            if seq < last || (strict && seq == last) {
                self.order_violations += 1;
            }
            if strict && seq == last {
                self.duplicates += 1;
            }
        }
        self.seqs.push(seq);
        match delta["op"].as_str() {
            Some("upsert") => {
                let it = &delta["item"];
                let id = s(&it["id"]);
                let len = text_len(&it["data"]["text"]);
                let status = it["status"]
                    .as_str()
                    .or(it["running"]
                        .as_bool()
                        .map(|b| if b { "running" } else { "exited" }))
                    .unwrap_or_default()
                    .to_string();
                let done = it["done"].as_bool().unwrap_or(false);
                // Keep the furthest-along version (live text can be ahead of a checkpoint).
                let e = self
                    .items
                    .entry(id.clone())
                    .or_insert((false, 0, String::new()));
                if !(e.0 && !done) {
                    *e = (done, len.max(if done { 0 } else { e.1 }), status);
                    if done {
                        e.1 = len;
                    }
                }
                self.removed.remove(&id);
            }
            // `{op:"append", id, offset, text, rev?}`: the client's text cut
            // to `offset` (UTF-16 units) plus `text`, on an open item.
            Some("append") => {
                let id = s(&delta["id"]);
                let offset = delta["offset"].as_u64().unwrap_or(0) as usize;
                let len = offset + text_len(&delta["text"]);
                match self.items.get_mut(&id) {
                    Some(e) if e.1 >= offset => {
                        // A done item never gets appends; keep its final length.
                        if !e.0 {
                            e.1 = len;
                        }
                    }
                    _ => self.append_gaps += 1,
                }
            }
            Some("remove") => {
                let id = s(&delta["id"]);
                self.items.remove(&id);
                self.removed.insert(id);
            }
            _ => {}
        }
    }

    fn seed(&mut self, snapshot: &Value) {
        for it in snapshot.as_array().into_iter().flatten() {
            let id = s(&it["id"]);
            let len = text_len(&it["data"]["text"]);
            let status = it["status"]
                .as_str()
                .or(it["running"]
                    .as_bool()
                    .map(|b| if b { "running" } else { "exited" }))
                .unwrap_or_default()
                .to_string();
            self.items
                .insert(id, (it["done"].as_bool().unwrap_or(false), len, status));
        }
    }
}

/// Text length as the protocol counts it (JS `string.length`).
fn text_len(v: &Value) -> usize {
    v.as_str().map_or(0, |t| t.encode_utf16().count())
}

struct Topic {
    name: &'static str,
    params: Value,
    /// Deltas carry strictly increasing seqs (every delta is logged).
    strict: bool,
}

async fn follow(
    c: &Client,
    t: &Topic,
    from: Option<u64>,
    seen: &mut Seen,
) -> anyhow::Result<SubHandle> {
    let sub = c.subscribe(t.name, t.params.clone(), from, None).await?;
    if let Some(snap) = &sub.first.snapshot {
        if from.is_some() {
            seen.snapshots_on_resume += 1;
        }
        seen.items.clear();
        seen.seed(snap);
    }
    if seen.seqs.is_empty() {
        seen.seqs.push(sub.first.seq.unwrap_or(0));
    }
    Ok(sub)
}

async fn resume(o: &DaemonOpts) -> anyhow::Result<Value> {
    let secs = env_u64("BENCH_RESUME_SECS", 20);
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    // Agent A streams long text with frequent tool checkpoints; the load
    // churns terminals (create/kill) so `terminals` has a steady change rate.
    let a = c
        .call(
            "agent.create",
            json!({ "workspace_id": ws, "provider": "bench" }),
            None,
        )
        .await?;
    let aid = s(&a["id"]);
    let topics = [
        Topic {
            name: "terminals",
            params: Value::Null,
            strict: true,
        },
        Topic {
            name: "agents",
            params: Value::Null,
            strict: true,
        },
        Topic {
            name: "agent.timeline",
            params: json!({ "id": aid }),
            strict: false,
        },
    ];
    // Control: one connection that never drops.
    let control = d.client().await?;
    let mut ctl_seen: Vec<Seen> = topics.iter().map(|_| Seen::default()).collect();
    let mut ctl_subs = vec![];
    for (i, t) in topics.iter().enumerate() {
        ctl_subs.push(follow(&control, t, None, &mut ctl_seen[i]).await?);
    }
    let mut seen: Vec<Seen> = topics.iter().map(|_| Seen::default()).collect();
    let mut subs = vec![];
    let mut cl = d.client().await?;
    for (i, t) in topics.iter().enumerate() {
        subs.push(follow(&cl, t, None, &mut seen[i]).await?);
    }

    let stop = tokio_util_shim::Stop::default();
    let churn = {
        let (c, ws, stop) = (c.clone(), ws.clone(), stop.clone());
        tokio::spawn(async move {
            let mut n = 0u64;
            while !stop.is_set() {
                if let Ok(t) = terminal(&c, &ws, "exec sleep 600", &format!("churn{n}")).await {
                    let _ = c
                        .call("terminal.input", json!({ "id": t, "data": "x" }), None)
                        .await;
                    let _ = c.call("terminal.remove", json!({ "id": t }), None).await;
                }
                n += 1;
            }
            n
        })
    };
    c.call(
        "agent.prompt",
        json!({ "id": aid, "text": format!("stream {} 2000 24 50", secs * 2000) }),
        None,
    )
    .await?;
    let sampler = Sampler::start(d.pid(), Duration::from_millis(200));

    // Drive both: the test client drops and resumes every 300-900ms.
    let t0 = Instant::now();
    let mut reconnects = 0u64;
    let mut next_drop = Instant::now() + Duration::from_millis(500);
    let mut rng = 0x9e3779b97f4a7c15u64;
    let mut ctl_events = 0u64;
    let mut ended_early = 0u64;
    loop {
        let done = t0.elapsed() > Duration::from_secs(secs + 2);
        // Drain control.
        for (i, sub) in ctl_subs.iter_mut().enumerate() {
            while let Ok(ev) = sub.events.try_recv() {
                if let ClientEvent::Msg(m) = ev {
                    if let (Some(seq), Some(dl)) = (m.seq, &m.delta) {
                        ctl_seen[i].apply(seq, dl, topics[i].strict);
                        ctl_events += 1;
                    } else if m.resync.is_some() {
                        bail!("control subscription {} lagged", topics[i].name);
                    }
                }
            }
        }
        for (i, sub) in subs.iter_mut().enumerate() {
            loop {
                match sub.events.try_recv() {
                    Ok(ClientEvent::Msg(m)) => {
                        if let (Some(seq), Some(dl)) = (m.seq, &m.delta) {
                            seen[i].apply(seq, dl, topics[i].strict);
                        } else if m.resync.is_some() || m.closed.is_some() {
                            ended_early += 1;
                        }
                    }
                    Ok(ClientEvent::Bytes(_)) => {}
                    Err(_) => break,
                }
            }
        }
        if done {
            break;
        }
        if Instant::now() >= next_drop {
            cl.close();
            drop(std::mem::take(&mut subs));
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            // Stay away a little so changes pile up while disconnected.
            tokio::time::sleep(Duration::from_millis(50 + rng % 200)).await;
            cl = d.client().await?;
            for (i, t) in topics.iter().enumerate() {
                let from = seen[i].seqs.last().copied();
                subs.push(follow(&cl, t, from, &mut seen[i]).await?);
            }
            reconnects += 1;
            next_drop = Instant::now() + Duration::from_millis(300 + rng % 600);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.set();
    let churned = churn.await.unwrap_or(0);
    let _ = c
        .call(
            "agent.wait",
            json!({ "id": aid, "timeout_ms": 60_000 }),
            None,
        )
        .await;
    // Let the tail arrive on both, then compare with a fresh snapshot.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for (i, sub) in ctl_subs.iter_mut().enumerate() {
        while let Ok(ev) = sub.events.try_recv() {
            if let ClientEvent::Msg(m) = ev
                && let (Some(seq), Some(dl)) = (m.seq, &m.delta)
            {
                ctl_seen[i].apply(seq, dl, topics[i].strict);
            }
        }
    }
    for (i, sub) in subs.iter_mut().enumerate() {
        while let Ok(ev) = sub.events.try_recv() {
            if let ClientEvent::Msg(m) = ev
                && let (Some(seq), Some(dl)) = (m.seq, &m.delta)
            {
                seen[i].apply(seq, dl, topics[i].strict);
            }
        }
    }
    let (cpu, peak, _) = sampler.finish(d.pid());
    let mut per_topic = vec![];
    let mut ok = true;
    for (i, t) in topics.iter().enumerate() {
        let fresh_c = d.client().await?;
        let mut fresh = Seen::default();
        let _f = follow(&fresh_c, t, None, &mut fresh).await?;
        // Logged seqs: compare the sets after the test client's first reply seq.
        let start = seen[i].seqs.first().copied().unwrap_or(0);
        let a: BTreeSet<u64> = ctl_seen[i]
            .seqs
            .iter()
            .copied()
            .filter(|s| *s > start)
            .collect();
        let b: BTreeSet<u64> = seen[i]
            .seqs
            .iter()
            .copied()
            .filter(|s| *s > start)
            .collect();
        let missing: Vec<u64> = a.difference(&b).copied().take(10).collect();
        let extra: Vec<u64> = b.difference(&a).copied().take(10).collect();
        let n_missing = a.difference(&b).count();
        // Final state: every item in the fresh snapshot, as the test client has it.
        let mut state_mismatch = vec![];
        for (id, v) in &fresh.items {
            match seen[i].items.get(id) {
                Some(mine) if mine.0 == v.0 && mine.1 == v.1 => {}
                other => state_mismatch.push(
                    json!({"id": id, "fresh": format!("{v:?}"), "resumed": format!("{other:?}")}),
                ),
            }
        }
        for id in seen[i].items.keys() {
            if !fresh.items.contains_key(id) {
                state_mismatch.push(json!({"id": id, "fresh": "absent", "resumed": "present"}));
            }
        }
        // agent.timeline drops replayed checkpoints older than the live text
        // it already sent (runtime.rs merge_live), so seq holes are expected
        // there; the final state must still match.
        let topic_ok = (n_missing == 0 || !t.strict)
            && seen[i].order_violations == 0
            && seen[i].append_gaps == 0
            && state_mismatch.is_empty()
            && seen[i].snapshots_on_resume == 0;
        ok &= topic_ok;
        state_mismatch.truncate(5);
        per_topic.push(json!({
            "topic": t.name,
            "ok": topic_ok,
            "control_deltas": ctl_seen[i].seqs.len().saturating_sub(1),
            "resumed_deltas": seen[i].seqs.len().saturating_sub(1),
            "missing_seqs": n_missing,
            "missing_sample": missing,
            "extra_seqs_sample": extra,
            "order_violations": seen[i].order_violations,
            "duplicate_seqs": seen[i].duplicates,
            "append_gaps": seen[i].append_gaps,
            "snapshots_on_resume": seen[i].snapshots_on_resume,
            "control_order_violations": ctl_seen[i].order_violations,
            "final_items_fresh": fresh.items.len(),
            "final_state_mismatches": state_mismatch,
        }));
    }
    Ok(json!({
        "ok": ok,
        "secs": secs,
        "reconnects": reconnects,
        "terminals_churned": churned,
        "control_events": ctl_events,
        "test_subs_ended_by_resync_or_close": ended_early,
        "daemon_cpu_pct": round3(cpu),
        "daemon_peak_rss_mb": mb(peak * 1024),
        "topics": per_topic,
    }))
}

// ---------------------------------------------------------------- codec-mem

/// Daemon RSS for 20 connections x 4 busy terminal.output subscriptions, with
/// and without zstd (per-channel compressor state is the suspect).
async fn codec_mem(o: &DaemonOpts) -> anyhow::Result<Value> {
    let mut out = serde_json::Map::new();
    for zstd in [false, true] {
        let d = Daemon::start(o).await?;
        let c = d.client().await?;
        let ws = d.workspace(&c).await?;
        let mut terms = vec![];
        for i in 0..4 {
            terms.push(
                terminal(
                    &c,
                    &ws,
                    "while :; do seq 1 500 | sed 's/^/line /'; sleep 0.05; done",
                    &format!("o{i}"),
                )
                .await?,
            );
        }
        let before = settled_rss(&d).await;
        let mut conns = vec![];
        for _ in 0..20 {
            let raw = RawConn::connect(&d.url, &d.token, zstd).await?;
            for (i, t) in terms.iter().enumerate() {
                raw.send(ClientMsg::sub(
                    i as u64 + 1,
                    "terminal.output",
                    json!({ "id": t }),
                    None,
                ))?;
            }
            conns.push(raw);
        }
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) {
            for c in conns.iter_mut() {
                while c.rx.try_recv().is_ok() {}
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let during = d.proc().rss_kb;
        drop(conns);
        let after = settled_rss(&d).await;
        out.insert(
            if zstd { "zstd" } else { "plain" }.into(),
            json!({ "rss_before_mb": mb(before * 1024), "rss_20x4_subs_mb": mb(during * 1024),
                    "rss_after_disconnect_mb": mb(after * 1024) }),
        );
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------- churn

/// Does a removed terminal give its memory back? Each round fills a terminal's
/// scrollback (20k lines of ~110 bytes), removes it, and samples RSS.
async fn churn(o: &DaemonOpts) -> anyhow::Result<Value> {
    let d = Daemon::start(o).await?;
    let c = d.client().await?;
    let ws = d.workspace(&c).await?;
    let file = big_file(&o.scratch, 2)?;
    let mut rss = vec![mb(settled_rss(&d).await * 1024)];
    for i in 0..8 {
        let script = format!(
            "stty -echo; read _; cat {}; printf '\\n__BENCH_DONE__\\n'; exec sleep 600",
            file.display()
        );
        let term = terminal(&c, &ws, &script, &format!("churn{i}")).await?;
        let mut sub = c
            .subscribe("terminal.output", json!({ "id": term }), None, None)
            .await?;
        c.call("terminal.input", json!({ "id": term, "data": "\n" }), None)
            .await?;
        let mut tail = Tail(vec![]);
        loop {
            match tokio::time::timeout(Duration::from_secs(60), sub.events.recv()).await {
                Ok(Some(ClientEvent::Bytes(b))) => {
                    if contains(tail.push(&b), b"__BENCH_DONE__") {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                _ => bail!("terminal {i} output stalled"),
            }
        }
        let full = d.proc().rss_kb;
        drop(sub);
        c.call("terminal.remove", json!({ "id": term }), None)
            .await?;
        rss.push(mb(full * 1024));
        rss.push(mb(settled_rss(&d).await * 1024));
    }
    Ok(json!({
        "note": "pairs of (full, after remove) per round, after the boot value",
        "rss_mb": rss,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_applies_timeline_appends_in_utf16_units() {
        let mut seen = Seen::default();
        let item = |text: &str, done: bool| json!({"op": "upsert", "item": {"id": "i1", "data": {"text": text}, "done": done}});
        seen.apply(1, &item("hé😀", false), false);
        assert_eq!(seen.items["i1"].1, 4);
        // Extends the 4 units the client holds.
        seen.apply(
            1,
            &json!({"op": "append", "id": "i1", "offset": 4, "text": "ab"}),
            false,
        );
        assert_eq!(seen.items["i1"].1, 6);
        // Rewinds: cut to the offset, then append.
        seen.apply(
            1,
            &json!({"op": "append", "id": "i1", "offset": 3, "text": "😀"}),
            false,
        );
        assert_eq!(seen.items["i1"].1, 5);
        assert_eq!(seen.append_gaps, 0);
        // Past what the client holds, or for an unknown item: a gap.
        seen.apply(
            1,
            &json!({"op": "append", "id": "i1", "offset": 9, "text": "x"}),
            false,
        );
        seen.apply(
            1,
            &json!({"op": "append", "id": "i2", "offset": 0, "text": "x"}),
            false,
        );
        assert_eq!(seen.append_gaps, 2);
        assert_eq!(seen.items["i1"].1, 5);
        seen.apply(2, &item("done text", true), false);
        assert_eq!(seen.items["i1"], (true, 9, String::new()));
    }
}
