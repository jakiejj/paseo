use std::collections::BTreeMap;

use paseo_cluster::et::{self, EtAddress};
use paseo_core::client::Client;
use paseo_core::config::Config;
use paseo_core::fsutil;
use paseo_core::server::{IDLE_TIMEOUT, PING_INTERVAL};

pub const ET_TOKENS_FILE: &str = "et-tokens.json";

pub use et::is_et;

pub async fn connect(config: &Config, url: &str, token: Option<&str>) -> anyhow::Result<Client> {
    let key = EtAddress::parse(url)?.to_string();
    let home = &config.home;
    if let Some(t) = token {
        return et::connect_client(home, url, t, PING_INTERVAL, IDLE_TIMEOUT).await;
    }
    if let Some(t) = cached(config, &key)? {
        match et::connect_client(home, url, &t, PING_INTERVAL, IDLE_TIMEOUT).await {
            Err(e) if paseo_core::client::is_unauthorized(&e) => store(config, &key, None)?,
            r => return r,
        }
    }
    let t = issue_token(config, url, &cli_token_name()).await?;
    store(config, &key, Some(&t))?;
    et::connect_client(home, url, &t, PING_INTERVAL, IDLE_TIMEOUT).await
}

pub async fn issue_token(config: &Config, url: &str, name: &str) -> anyhow::Result<String> {
    et::issue_token(&config.home, url, name).await
}

fn cli_token_name() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    let host: String = host
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-".contains(*c))
        .take(48)
        .collect();
    if host.is_empty() {
        "cli".into()
    } else {
        format!("cli-{host}")
    }
}

fn load(config: &Config) -> anyhow::Result<BTreeMap<String, String>> {
    match std::fs::read(config.home.join(ET_TOKENS_FILE)) {
        Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_default()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn cached(config: &Config, key: &str) -> anyhow::Result<Option<String>> {
    Ok(load(config)?.remove(key))
}

fn store(config: &Config, key: &str, token: Option<&str>) -> anyhow::Result<()> {
    let mut all = load(config)?;
    match token {
        Some(t) => all.insert(key.to_string(), t.to_string()),
        None => all.remove(key),
    };
    fsutil::private_dir(&config.home)?;
    fsutil::write_private(
        &config.home.join(ET_TOKENS_FILE),
        &serde_json::to_vec_pretty(&all)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_cache_is_keyed_by_canonical_address() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config::load(dir.path())?;
        let key = EtAddress::parse("et://u@h:2022/ws")?.to_string();
        assert_eq!(key, "et://u@h");
        store(&config, &key, Some("pt_1"))?;
        assert_eq!(cached(&config, "et://u@h")?.as_deref(), Some("pt_1"));
        store(&config, &key, None)?;
        assert_eq!(cached(&config, "et://u@h")?, None);
        assert!(cli_token_name().starts_with("cli"));
        Ok(())
    }
}
