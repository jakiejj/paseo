//! The TypeScript client from `packages/relay/dist` against [`accept`], over a
//! real WebSocket. Skipped when Node or the built package is missing.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use paseo_relay::keypair::DaemonKeypair;
use paseo_relay::stream::accept;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

const FIVE_MIB: usize = 5 * 1024 * 1024;

struct Outcome {
    /// What the TypeScript client printed.
    client: Value,
    /// Everything the daemon read from the pipe.
    received: Vec<u8>,
    /// What the daemon wrote to it.
    sent: Vec<u8>,
    /// How the daemon's reads ended.
    end: std::io::Result<()>,
}

fn helper() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/crypto_ts_client.mjs")
}

async fn skip_reason() -> Option<&'static str> {
    let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../packages/relay/dist/e2ee.js");
    if !dist.exists() {
        return Some("packages/relay/dist is not built");
    }
    let node = Command::new("node").arg("--version").output().await;
    if !node.is_ok_and(|output| output.status.success()) {
        return Some("node is not installed");
    }
    None
}

/// Runs one scenario with `bytes` random bytes each way, or `None` to skip.
async fn run(scenario: &str, bytes: usize) -> Result<Option<Outcome>> {
    if let Some(reason) = skip_reason().await {
        eprintln!("skipping the TypeScript interop test: {reason}");
        return Ok(None);
    }
    let key = Arc::new(DaemonKeypair::generate()?);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = Command::new("node")
        .arg(helper())
        .arg(scenario)
        .arg(format!("ws://{}", listener.local_addr()?))
        .arg(key.public_key_b64())
        .arg(bytes.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let exchange = async {
        let (tcp, _) = listener.accept().await?;
        let socket = tokio_tungstenite::accept_async(tcp).await?;
        let (mut reader, mut writer) = tokio::io::split(accept(socket, key).await?);
        let mut sent = vec![0; bytes];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut sent);
        let write = async {
            writer.write_all(&sent).await?;
            writer.flush().await
        };
        let mut received = Vec::new();
        let (written, end) = tokio::join!(write, reader.read_to_end(&mut received));
        written?;
        anyhow::Ok((sent, received, end.map(drop)))
    };
    let (exchanged, output) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(exchange, client.wait_with_output())
    })
    .await
    .context("scenario timed out")?;
    let output = output?;
    ensure!(
        output.status.success(),
        "client failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (sent, received, end) = exchanged?;
    let client: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(client["mode"], "protected");
    Ok(Some(Outcome {
        client,
        received,
        sent,
        end,
    }))
}

async fn sha256(bytes: &[u8]) -> Result<String> {
    let mut child = Command::new("node")
        .args([
            "-e",
            "const h=require('crypto').createHash('sha256');\
             process.stdin.on('data',d=>h.update(d)).on('end',()=>console.log(h.digest('hex')))",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    stdin.write_all(bytes).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Both sides got exactly what the other sent.
async fn assert_delivered(outcome: &Outcome, bytes: usize) -> Result<()> {
    assert_eq!(outcome.received.len(), bytes);
    assert_eq!(outcome.client["receivedBytes"], bytes);
    assert_eq!(outcome.client["sent"], sha256(&outcome.received).await?);
    assert_eq!(outcome.client["received"], sha256(&outcome.sent).await?);
    Ok(())
}

#[tokio::test]
async fn exchanges_five_mebibytes_each_way() -> Result<()> {
    let Some(outcome) = run("exchange", FIVE_MIB).await? else {
        return Ok(());
    };
    assert_delivered(&outcome, FIVE_MIB).await?;
    assert_eq!(outcome.client["close"]["code"], 1000);
    assert!(outcome.end.is_ok());
    Ok(())
}

#[tokio::test]
async fn accepts_base64_text_records() -> Result<()> {
    let Some(outcome) = run("base64-records", 200_000).await? else {
        return Ok(());
    };
    assert_delivered(&outcome, 200_000).await?;
    assert!(outcome.end.is_ok());
    Ok(())
}

#[tokio::test]
async fn answers_a_replayed_hello_without_disturbing_the_records() -> Result<()> {
    let Some(outcome) = run("replayed-hello", 1_000_000).await? else {
        return Ok(());
    };
    assert_delivered(&outcome, 1_000_000).await?;
    assert_eq!(outcome.client["readies"], 3);
    assert_eq!(outcome.client["distinctReadies"], 1);
    assert_eq!(outcome.client["close"]["code"], 1000);
    assert!(outcome.end.is_ok());
    Ok(())
}

#[tokio::test]
async fn closes_on_a_bad_record_or_a_changed_hello() -> Result<()> {
    for (scenario, code) in [
        ("tampered-record", 1011),
        ("duplicated-record", 1011),
        ("changed-hello", 1008),
    ] {
        let Some(outcome) = run(scenario, 100_000).await? else {
            return Ok(());
        };
        // Nothing beyond the good records reached the application.
        assert_delivered(&outcome, 100_000).await?;
        assert_eq!(outcome.client["close"]["code"], code, "{scenario}");
        assert!(outcome.end.is_err(), "{scenario}");
    }
    Ok(())
}
