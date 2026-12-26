use std::collections::{BTreeMap, BTreeSet};

use anyhow::bail;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PluginsConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(flatten)]
    pub plugins: BTreeMap<String, PluginConfig>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            plugins: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl PluginsConfig {
    pub fn load(
        config: &paseo_core::config::Config,
        builtins: &BTreeSet<String>,
    ) -> anyhow::Result<Self> {
        let cfg: Self = config.section("plugins")?;
        for (id, p) in &cfg.plugins {
            if !valid_id(id) {
                bail!("[plugins.{id}]: plugin ids are lowercase letters, digits and `-`");
            }
            match &p.command {
                Some(c) if c.trim().is_empty() => bail!("[plugins.{id}]: `command` is empty"),
                Some(_) if builtins.contains(id) => {
                    bail!(
                        "[plugins.{id}]: `{id}` is a built-in plugin; pick another id for an external one"
                    )
                }
                None if !builtins.contains(id) => bail!(
                    "[plugins.{id}]: no built-in plugin `{id}`; an external plugin needs `command` (built-ins: {})",
                    builtins.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                None if !p.args.is_empty() || !p.env.is_empty() => {
                    bail!(
                        "[plugins.{id}]: `args` and `env` only apply to external plugins (with `command`)"
                    )
                }
                _ => {}
            }
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(toml: &str) -> anyhow::Result<PluginsConfig> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("config.toml"), toml)?;
        let config = paseo_core::config::Config::load(dir.path())?;
        let builtins = ["claude-usage".to_string()].into_iter().collect();
        PluginsConfig::load(&config, &builtins)
    }

    #[test]
    fn parses_master_switch_builtins_and_externals() -> anyhow::Result<()> {
        assert_eq!(load("")?, PluginsConfig::default());
        let cfg = load(
            "[plugins]\nenabled = false\n[plugins.claude-usage]\nenabled = false\n[plugins.my-quota]\ncommand = \"/bin/q\"\nargs = [\"-v\"]\nenv = { A = \"1\" }\n",
        )?;
        assert!(!cfg.enabled);
        assert_eq!(cfg.plugins["claude-usage"].enabled, Some(false));
        let q = &cfg.plugins["my-quota"];
        assert_eq!(q.command.as_deref(), Some("/bin/q"));
        assert_eq!(q.args, ["-v"]);
        assert_eq!(q.env["A"], "1");
        assert!(load("[plugins.my-quota]\ncommand = \"/bin/q\"\n")?.enabled);
        Ok(())
    }

    #[test]
    fn typos_are_errors() {
        for bad in [
            "[plugins.claude-usage]\nenabeld = false\n",
            "[plugins.nope]\nenabled = true\n",
            "[plugins.Bad_Id]\ncommand = \"/bin/q\"\n",
            "[plugins.claude-usage]\ncommand = \"/bin/q\"\n",
            "[plugins.x]\ncommand = \" \"\n",
            "[plugins.claude-usage]\nargs = [\"x\"]\n",
            "[plugins]\nenabled = \"yes\"\n",
        ] {
            assert!(load(bad).is_err(), "{bad}");
        }
    }
}
