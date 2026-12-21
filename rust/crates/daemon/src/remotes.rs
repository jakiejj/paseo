//! Tokens for daemons this machine joined with `paseo host add`, by socket
//! URL, in `$home/remotes.json` (mode 0600). `connect` uses the one saved for
//! `--url` when no `--token` is given.

use std::collections::BTreeMap;
use std::path::PathBuf;

use paseo_core::config::Config;
use paseo_core::fsutil;

const FILE: &str = "remotes.json";

fn path(config: &Config) -> PathBuf {
    config.home.join(FILE)
}

fn read(config: &Config) -> anyhow::Result<BTreeMap<String, String>> {
    match std::fs::read(path(config)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn write(config: &Config, all: &BTreeMap<String, String>) -> anyhow::Result<()> {
    std::fs::create_dir_all(&config.home)?;
    fsutil::write_private(&path(config), &serde_json::to_vec_pretty(all)?)?;
    Ok(())
}

/// The token saved for `url`.
pub fn token(config: &Config, url: &str) -> anyhow::Result<Option<String>> {
    Ok(read(config)?.remove(url))
}

pub fn save(config: &Config, url: &str, token: &str) -> anyhow::Result<()> {
    let mut all = read(config)?;
    all.insert(url.to_string(), token.to_string());
    write(config, &all)
}

pub fn forget(config: &Config, url: &str) -> anyhow::Result<()> {
    let mut all = read(config)?;
    if all.remove(url).is_some() {
        write(config, &all)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_tokens_round_trip_privately() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            home: dir.path().into(),
            ..Config::default()
        };
        assert_eq!(token(&config, "ws://a:1/ws")?, None);
        save(&config, "ws://a:1/ws", "psk_a")?;
        save(&config, "ws://b:1/ws", "psk_b")?;
        assert_eq!(token(&config, "ws://a:1/ws")?.as_deref(), Some("psk_a"));
        forget(&config, "ws://a:1/ws")?;
        assert_eq!(token(&config, "ws://a:1/ws")?, None);
        assert_eq!(token(&config, "ws://b:1/ws")?.as_deref(), Some("psk_b"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(path(&config))?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        Ok(())
    }
}
