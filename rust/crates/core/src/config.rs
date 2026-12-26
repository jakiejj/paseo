use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const LISTEN_ENV: &str = "PASEO_LISTEN";

pub const REPORT_VERSION_ENV: &str = "PASEO_RS_REPORT_VERSION";

pub const SECTIONS: &[&str] = &[
    "agents",
    "cluster",
    "workspace_caches",
    "dictation",
    "forge",
    "holder",
    "llm",
    "notify",
    "plugins",
    "projects",
    "relay",
    "secrets",
    "skills",
    "terminals",
    "update",
    "upgrade",
    "workspaces",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listen(Vec<String>);

impl Listen {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Self::from_parts([s])
    }

    fn from_parts<'a>(parts: impl IntoIterator<Item = &'a str>) -> anyhow::Result<Self> {
        let addrs: Vec<String> = parts
            .into_iter()
            .flat_map(|p| p.split(','))
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(String::from)
            .collect();
        anyhow::ensure!(!addrs.is_empty(), "listen needs at least one address");
        Ok(Self(addrs))
    }

    pub fn addrs(&self) -> &[String] {
        &self.0
    }

    pub fn primary(&self) -> &str {
        &self.0[0]
    }
}

impl From<&str> for Listen {
    fn from(s: &str) -> Self {
        Self(vec![s.into()])
    }
}

impl std::fmt::Display for Listen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join(","))
    }
}

impl Serialize for Listen {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => s.serialize_str(one),
            all => all.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Listen {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        let parts = match Raw::deserialize(d)? {
            Raw::One(s) => vec![s],
            Raw::Many(v) => v,
        };
        Self::from_parts(parts.iter().map(String::as_str)).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_listen")]
    pub listen: Listen,
    #[serde(default)]
    pub web_root: Option<PathBuf>,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub https: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub et_listen: Option<String>,
}

impl ServerConfig {
    pub fn hello_timeout(&self) -> Duration {
        self.hello_timeout_ms
            .map_or(crate::server::HELLO_TIMEOUT, Duration::from_millis)
    }

    pub fn et_listen(&self) -> Option<&str> {
        match self.et_listen.as_deref().map(str::trim) {
            None => Some("0.0.0.0:2022"),
            Some("" | "off") => None,
            Some(a) => Some(a),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            web_root: None,
            allowed_origins: vec![],
            allowed_hosts: vec![],
            https: false,
            hello_timeout_ms: None,
            et_listen: None,
        }
    }
}

fn default_listen() -> Listen {
    "127.0.0.1:6866".into()
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(flatten)]
    pub sections: BTreeMap<String, toml::Value>,
    #[serde(skip)]
    pub home: PathBuf,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("server", &self.server)
            .field("host_name", &self.host_name)
            .field("sections", &self.sections.keys().collect::<Vec<_>>())
            .field("home", &self.home)
            .finish()
    }
}

impl Config {
    pub fn home_env() -> Option<PathBuf> {
        let home = std::env::var("PASEO_RS_HOME").ok()?;
        (!home.trim().is_empty()).then(|| PathBuf::from(home))
    }

    pub fn home_dir() -> PathBuf {
        if let Some(home) = Self::home_env() {
            return home;
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".paseo-rs")
    }

    pub fn load(home: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(home)?;
        let path = home.join("config.toml");
        let mut cfg: Config = match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        if let Some(k) = cfg
            .sections
            .keys()
            .find(|k| !SECTIONS.contains(&k.as_str()))
        {
            anyhow::bail!(
                "{}: unknown key `{k}`; expected `server`, `host_name` or one of {}",
                path.display(),
                SECTIONS.join(", ")
            );
        }
        if let Ok(v) = std::env::var(LISTEN_ENV) {
            cfg.server.listen = Listen::parse(&v).context(LISTEN_ENV)?;
        }
        cfg.home = home.to_path_buf();
        Ok(cfg)
    }

    pub fn section<T: DeserializeOwned + Default>(&self, name: &str) -> anyhow::Result<T> {
        match self.sections.get(name) {
            Some(v) => v
                .clone()
                .try_into()
                .with_context(|| format!("[{name}] in config.toml")),
            None => Ok(T::default()),
        }
    }

    pub fn reported_version(&self) -> String {
        let build = crate::protocol::BUILD_VERSION.to_string();
        if !cfg!(debug_assertions) {
            return build;
        }
        if let Ok(v) = std::env::var(REPORT_VERSION_ENV)
            && !v.is_empty()
        {
            return v;
        }
        self.sections
            .get("update")
            .and_then(|u| u.get("report_version"))
            .and_then(|v| v.as_str())
            .map_or(build, String::from)
    }

    pub fn host_name(&self) -> String {
        self.host_name.clone().unwrap_or_else(|| {
            machine_host_name(
                std::fs::read_to_string("/etc/hostname").ok(),
                std::env::var("HOSTNAME").ok(),
                kernel_nodename(),
            )
        })
    }
}

fn machine_host_name(
    etc_hostname: Option<String>,
    env_hostname: Option<String>,
    nodename: Option<String>,
) -> String {
    [etc_hostname, env_hostname, nodename]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "host".into())
}

#[cfg(unix)]
fn kernel_nodename() -> Option<String> {
    Some(
        rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(not(unix))]
fn kernel_nodename() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

pub fn write_host_name(home: &Path, name: &str) -> anyhow::Result<()> {
    edit_config(home, |table| {
        table.insert("host_name".into(), toml::Value::String(name.into()));
        Ok(())
    })
}

pub fn write_section_key(
    home: &Path,
    section: &str,
    key: &str,
    value: toml::Value,
) -> anyhow::Result<()> {
    edit_config(home, |table| {
        if !table.contains_key(section) {
            table.insert(section.into(), toml::Value::Table(toml::Table::new()));
        }
        let Some(toml::Value::Table(t)) = table.get_mut(section) else {
            anyhow::bail!("[{section}] in config.toml is not a table");
        };
        t.insert(key.into(), value);
        Ok(())
    })
}

fn edit_config(
    home: &Path,
    edit: impl FnOnce(&mut toml::Table) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let path = home.join("config.toml");
    let mut table: toml::Table = match std::fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).with_context(|| path.display().to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e.into()),
    };
    edit(&mut table)?;
    let tmp = home.join("config.toml.tmp");
    std::fs::create_dir_all(home)?;
    std::fs::write(&tmp, toml::to_string(&table)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> anyhow::Result<Config> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("config.toml"), toml)?;
        Config::load(dir.path())
    }

    #[test]
    fn write_host_name_keeps_the_rest_of_the_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "[server]\nlisten = \"127.0.0.1:1\"\n",
        )?;
        write_host_name(dir.path(), "m1pro")?;
        let cfg = Config::load(dir.path())?;
        assert_eq!(cfg.host_name(), "m1pro");
        assert_eq!(cfg.server.listen.addrs(), ["127.0.0.1:1"]);
        Ok(())
    }

    #[test]
    fn write_section_key_sets_one_key_and_keeps_the_rest() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            "host_name = \"m1\"\n[server]\nlisten = \"127.0.0.1:1\"\n[relay]\nendpoint = \"relay.example:443\"\n",
        )?;
        write_section_key(dir.path(), "relay", "enabled", toml::Value::Boolean(true))?;
        let cfg = Config::load(dir.path())?;
        assert_eq!(cfg.host_name(), "m1");
        assert_eq!(cfg.server.listen.addrs(), ["127.0.0.1:1"]);
        let relay = cfg.sections.get("relay").context("[relay]")?;
        assert_eq!(relay.get("enabled"), Some(&toml::Value::Boolean(true)));
        assert_eq!(
            relay.get("endpoint").and_then(toml::Value::as_str),
            Some("relay.example:443")
        );
        let fresh = tempfile::tempdir()?;
        write_section_key(
            fresh.path(),
            "relay",
            "enabled",
            toml::Value::Boolean(false),
        )?;
        let cfg = Config::load(fresh.path())?;
        assert_eq!(
            cfg.sections.get("relay").and_then(|r| r.get("enabled")),
            Some(&toml::Value::Boolean(false))
        );
        Ok(())
    }

    #[test]
    fn machine_host_name_takes_the_first_non_empty_source() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(machine_host_name(s("box\n"), s("env"), s("node")), "box");
        assert_eq!(machine_host_name(s("  "), s("env"), s("node")), "env");
        assert_eq!(
            machine_host_name(None, None, s("M1Pro.local")),
            "M1Pro.local"
        );
        assert_eq!(machine_host_name(None, s(""), None), "host");
    }

    #[test]
    fn listen_takes_one_address_a_comma_list_or_an_array() -> anyhow::Result<()> {
        let one = parse("[server]\nlisten = \"127.0.0.1:1\"\n")?;
        assert_eq!(one.server.listen.addrs(), ["127.0.0.1:1"]);
        let commas = parse("[server]\nlisten = \"127.0.0.1:1, [::1]:2\"\n")?;
        assert_eq!(commas.server.listen.addrs(), ["127.0.0.1:1", "[::1]:2"]);
        let array = parse("[server]\nlisten = [\"127.0.0.1:1\", \"127.0.0.1:2\"]\n")?;
        assert_eq!(array.server.listen.primary(), "127.0.0.1:1");
        assert_eq!(array.server.listen.to_string(), "127.0.0.1:1,127.0.0.1:2");
        assert!(parse("[server]\nlisten = []\n").is_err());
        assert_eq!(Config::default().server.listen.addrs(), ["127.0.0.1:6866"]);
        Ok(())
    }

    #[test]
    fn et_listen_defaults_on_and_turns_off() -> anyhow::Result<()> {
        assert_eq!(Config::default().server.et_listen(), Some("0.0.0.0:2022"));
        let set = parse("[server]\net_listen = \"127.0.0.1:2100\"\n")?;
        assert_eq!(set.server.et_listen(), Some("127.0.0.1:2100"));
        assert_eq!(
            parse("[server]\net_listen = \"off\"\n")?.server.et_listen(),
            None
        );
        Ok(())
    }

    #[test]
    fn every_section_the_readme_documents_is_known() -> anyhow::Result<()> {
        let readme = include_str!("../../../README.md");
        let block = readme
            .split("## config.toml")
            .nth(1)
            .and_then(|rest| rest.split("```toml").nth(1))
            .and_then(|rest| rest.split("```").next())
            .context("README has a config.toml block")?;
        let names: Vec<&str> = block
            .lines()
            .filter_map(|line| line.trim().strip_prefix('['))
            .filter_map(|line| line.split([']', '.']).next())
            .filter(|name| *name != "server")
            .collect();
        assert!(names.contains(&"forge"), "{names:?}");
        for name in names {
            assert!(SECTIONS.contains(&name), "README documents [{name}]");
        }
        parse("[forge]\nstatus_poll_secs = 5\n")?;
        Ok(())
    }

    #[test]
    fn unknown_keys_are_errors_that_name_the_key() -> anyhow::Result<()> {
        let e = parse("[server]\nlistne = \"x\"\n")
            .err()
            .map(|e| format!("{e:#}"));
        assert!(e.as_deref().is_some_and(|e| e.contains("listne")), "{e:?}");
        let e = parse("[agent]\nprobe = false\n")
            .err()
            .map(|e| format!("{e:#}"));
        assert!(e.as_deref().is_some_and(|e| e.contains("`agent`")), "{e:?}");
        let cfg = parse("host_name = \"h\"\n[projects.\"/x\"]\nscripts.dev = \"y\"\n[agents]\n")?;
        #[derive(Debug, Default, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Agents {
            #[allow(dead_code)]
            probe: Option<bool>,
        }
        cfg.section::<Agents>("agents")?;
        let cfg = parse("[agents]\nprobee = true\n")?;
        let e = format!(
            "{:#}",
            cfg.section::<Agents>("agents").err().context("typo")?
        );
        assert!(e.contains("[agents]") && e.contains("probee"), "{e}");
        Ok(())
    }
}
