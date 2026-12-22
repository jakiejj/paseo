//! `daemon.diagnostics`: a `.tar.gz` for a bug report with the log tail, the
//! config with secrets removed, and version, feature and status info.
//!
//! Hand-written ustar (a few regular files) so the daemon needs no tar crate.

use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use paseo_core::{ApiError, ApiResult, Ctx, internal};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::logfile::LOG_FILE;

/// Default and largest `log_lines`.
pub const DEFAULT_LOG_LINES: usize = 2000;
pub const MAX_LOG_LINES: usize = 50_000;
/// The value redacted config entries get.
pub const REDACTED: &str = "<redacted>";

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DiagnosticsParams {
    /// Absolute path on the daemon's machine to write the bundle to; a
    /// directory gets `<dir>/<file_name>`. Without it the bundle comes back
    /// inline as `data`.
    #[serde(default)]
    pub path: Option<String>,
    /// Last lines of the daemon log to include (default 2000, max 50000).
    #[serde(default)]
    pub log_lines: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticsResult {
    /// Suggested name: `paseo-diagnostics-<host>-<ms>.tar.gz`.
    pub file_name: String,
    /// Size of the `.tar.gz` in bytes.
    pub bytes: u64,
    /// The files inside the archive.
    pub files: Vec<String>,
    /// Where the bundle was written, when `path` was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The `.tar.gz`, base64, when no `path` was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// Cargo features this binary was built with (README "Smaller builds").
pub fn compiled_features() -> Vec<&'static str> {
    let mut f = Vec::new();
    if cfg!(feature = "cluster") {
        f.push("cluster");
    }
    if cfg!(feature = "et") {
        f.push("et");
    }
    if cfg!(feature = "extras") {
        f.push("extras");
    }
    if cfg!(feature = "forge") {
        f.push("forge");
    }
    if cfg!(feature = "mcp") {
        f.push("mcp");
    }
    if cfg!(feature = "skills") {
        f.push("skills");
    }
    if cfg!(feature = "threads") {
        f.push("threads");
    }
    f
}

/// A config key whose value is a credential.
fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "auth",
        "cookie",
    ]
    .iter()
    .any(|s| k.contains(s))
}

/// `scheme://user:pass@host` loses its user info.
fn redact_url(s: &str) -> Option<String> {
    let (scheme, rest) = s.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    let at = auth.rfind('@')?;
    Some(format!("{scheme}://{REDACTED}@{}{tail}", &auth[at + 1..]))
}

/// Replaces every value under a secret-looking key, and user info in URLs.
pub fn redact(v: &mut toml::Value) {
    match v {
        toml::Value::Table(t) => {
            for (k, v) in t.iter_mut() {
                if is_secret_key(k) {
                    *v = toml::Value::String(REDACTED.into());
                } else {
                    redact(v);
                }
            }
        }
        toml::Value::Array(a) => a.iter_mut().for_each(redact),
        toml::Value::String(s) => {
            if let Some(r) = redact_url(s) {
                *s = r;
            }
        }
        _ => {}
    }
}

/// The daemon's config (as loaded, with `PASEO_LISTEN` applied) as TOML,
/// secrets removed.
fn redacted_config(ctx: &Ctx) -> String {
    match toml::Value::try_from(&ctx.config) {
        Ok(mut v) => {
            redact(&mut v);
            toml::to_string_pretty(&v).unwrap_or_else(|e| format!("# config: {e}\n"))
        }
        Err(e) => format!("# config: {e}\n"),
    }
}

/// The last `n` lines of the log, reading the newest rotated file too when
/// the live one is shorter (it just rotated).
pub fn log_tail(home: &Path, n: usize) -> String {
    let live = home.join(LOG_FILE);
    let mut text = String::new();
    for p in [crate::logfile::rotated_path(&live, 1), live] {
        if let Ok(b) = std::fs::read(&p) {
            text.push_str(&String::from_utf8_lossy(&b));
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// One ustar header plus the data, padded to 512-byte blocks.
fn tar_entry(out: &mut Vec<u8>, name: &str, data: &[u8], mtime: u64) {
    let mut h = [0u8; 512];
    let put = |h: &mut [u8; 512], at: usize, s: &[u8]| h[at..at + s.len()].copy_from_slice(s);
    let name = name.as_bytes();
    put(&mut h, 0, &name[..name.len().min(100)]);
    put(&mut h, 100, b"0000600\0");
    put(&mut h, 108, b"0000000\0");
    put(&mut h, 116, b"0000000\0");
    put(&mut h, 124, format!("{:011o}\0", data.len()).as_bytes());
    put(&mut h, 136, format!("{mtime:011o}\0").as_bytes());
    put(&mut h, 148, b"        ");
    h[156] = b'0';
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    put(&mut h, 148, format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

/// A gzipped tar of `files` (name, contents).
pub fn tar_gz(files: &[(String, Vec<u8>)], mtime: u64) -> std::io::Result<Vec<u8>> {
    let mut tar = Vec::new();
    for (name, data) in files {
        tar_entry(&mut tar, name, data, mtime);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar)?;
    gz.finish()
}

fn safe_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub async fn diagnostics(
    ctx: &Ctx,
    status: Value,
    p: DiagnosticsParams,
) -> ApiResult<DiagnosticsResult> {
    let lines = p
        .log_lines
        .unwrap_or(DEFAULT_LOG_LINES)
        .clamp(1, MAX_LOG_LINES);
    let now = paseo_core::ids::now_ms();
    let info = json!({
        "version": paseo_core::protocol::build_label(),
        "protocol": paseo_core::protocol::PROTOCOL_VERSION,
        "host_id": ctx.host_id,
        "host_name": ctx.host_name,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "features": compiled_features(),
        "capabilities": ctx.capabilities().await,
        "created_at": now,
    });
    let home = ctx.config.home.clone();
    let config = redacted_config(ctx);
    let files = tokio::task::spawn_blocking(move || {
        vec![
            ("info.json".to_string(), pretty(&info)),
            ("status.json".to_string(), pretty(&status)),
            ("config.toml".to_string(), config.into_bytes()),
            (LOG_FILE.to_string(), log_tail(&home, lines).into_bytes()),
        ]
    })
    .await
    .map_err(internal)?;
    let names = files.iter().map(|(n, _)| n.clone()).collect();
    let gz = tar_gz(&files, (now / 1000).max(0) as u64).map_err(internal)?;
    let file_name = format!(
        "paseo-diagnostics-{}-{now}.tar.gz",
        safe_name(&ctx.host_name)
    );
    let mut r = DiagnosticsResult {
        file_name,
        bytes: gz.len() as u64,
        files: names,
        path: None,
        data: None,
    };
    match p.path {
        Some(path) => {
            let mut target = PathBuf::from(&path);
            if !target.is_absolute() {
                return Err(ApiError::bad_request("path must be absolute"));
            }
            if target.is_dir() {
                target.push(&r.file_name);
            }
            let t = target.clone();
            tokio::task::spawn_blocking(move || paseo_core::fsutil::write_private(&t, &gz))
                .await
                .map_err(internal)?
                .map_err(|e| ApiError::bad_request(format!("{}: {e}", target.display())))?;
            r.path = Some(target.display().to_string());
        }
        None => r.data = Some(base64::engine::general_purpose::STANDARD.encode(gz)),
    }
    Ok(r)
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).unwrap_or_default();
    b.push(b'\n');
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use paseo_core::config::Config;
    use paseo_core::db::Db;
    use std::io::Read;

    /// Unpacks the regular files of a `.tar.gz` written by [`tar_gz`].
    fn untar(gz: &[u8]) -> anyhow::Result<Vec<(String, String)>> {
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(gz).read_to_end(&mut tar)?;
        let mut out = Vec::new();
        let mut at = 0;
        while at + 512 <= tar.len() && tar[at] != 0 {
            let h = &tar[at..at + 512];
            let stored: u32 = u32::from_str_radix(
                std::str::from_utf8(&h[148..154])?.trim_matches(['\0', ' ']),
                8,
            )?;
            let sum: u32 = h
                .iter()
                .enumerate()
                .map(|(i, &b)| {
                    if (148..156).contains(&i) {
                        32
                    } else {
                        u32::from(b)
                    }
                })
                .sum();
            anyhow::ensure!(sum == stored, "checksum");
            let name = std::str::from_utf8(&h[..100])?
                .trim_end_matches('\0')
                .to_string();
            let size = usize::from_str_radix(std::str::from_utf8(&h[124..135])?, 8)?;
            let data = String::from_utf8(tar[at + 512..at + 512 + size].to_vec())?;
            out.push((name, data));
            at += 512 + size.div_ceil(512) * 512;
        }
        Ok(out)
    }

    #[test]
    fn redacts_secret_keys_and_url_credentials() -> anyhow::Result<()> {
        let mut v: toml::Value = toml::from_str(
            r#"host_name = "h"
               [llm]
               api_key = "gsk_live"
               model = "m"
               [forge.github]
               token = "ghp_x"
               url = "https://user:pw@git.example.com/path?q"
               [cluster]
               peers = ["et://a:b@host:22", "plain"]
            "#,
        )?;
        redact(&mut v);
        let s = toml::to_string(&v)?;
        for leaked in ["gsk_live", "ghp_x", ":pw@", "a:b@"] {
            assert!(!s.contains(leaked), "{leaked} in {s}");
        }
        assert_eq!(v["llm"]["model"].as_str(), Some("m"));
        assert_eq!(
            v["forge"]["github"]["url"].as_str(),
            Some("https://<redacted>@git.example.com/path?q")
        );
        assert_eq!(v["cluster"]["peers"][1].as_str(), Some("plain"));
        Ok(())
    }

    #[tokio::test]
    async fn bundles_log_tail_redacted_config_and_info() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[llm]\napi_key = \"sk-secret\"\n",
        )?;
        let old: String = (0..5).map(|i| format!("old {i}\n")).collect();
        std::fs::write(dir.path().join("daemon.log.1"), old)?;
        let live: String = (0..3).map(|i| format!("live {i}\n")).collect();
        std::fs::write(dir.path().join(LOG_FILE), live)?;
        let ctx = Ctx::with_db(Config::load(dir.path())?, Db::open_in_memory()?)?;
        let mut reg = ctx.new_registry();
        reg.capability("demo");
        ctx.install_registry(reg);

        let params = DiagnosticsParams {
            path: None,
            log_lines: Some(4),
        };
        let r = diagnostics(&ctx, json!({"pid": 1}), params).await?;
        assert!(r.file_name.ends_with(".tar.gz") && r.path.is_none());
        let gz = base64::engine::general_purpose::STANDARD.decode(r.data.unwrap_or_default())?;
        assert_eq!(gz.len() as u64, r.bytes);
        let files = untar(&gz)?;
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["info.json", "status.json", "config.toml", "daemon.log"]
        );
        assert_eq!(files[3].1, "old 4\nlive 0\nlive 1\nlive 2\n");
        assert!(!files[2].1.contains("sk-secret"), "{}", files[2].1);
        assert!(files[2].1.contains(REDACTED));
        let info: Value = serde_json::from_str(&files[0].1)?;
        let capabilities = info["capabilities"].as_array().context("capabilities")?;
        assert!(capabilities.contains(&json!("demo")), "{capabilities:?}");
        assert_eq!(info["version"], paseo_core::protocol::build_label());
        assert!(info["features"].is_array());

        // Written to a directory on the daemon's machine.
        let out = tempfile::tempdir()?;
        let params = DiagnosticsParams {
            path: Some(out.path().display().to_string()),
            log_lines: None,
        };
        let r = diagnostics(&ctx, Value::Null, params).await?;
        let path = r.path.unwrap_or_default();
        assert!(path.ends_with(&r.file_name) && r.data.is_none());
        assert_eq!(untar(&std::fs::read(&path)?)?.len(), 4);
        let rel = DiagnosticsParams {
            path: Some("rel.tar.gz".into()),
            log_lines: None,
        };
        assert!(diagnostics(&ctx, Value::Null, rel).await.is_err());
        Ok(())
    }
}
