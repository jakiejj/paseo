//! `[dictation]`, `[llm]` and `[notify]` sections of the daemon config.

use std::fmt;

use serde::Deserialize;

const GROQ_KEY_ENV: &str = "GROQ_API_KEY";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DictationConfig {
    pub url: String,
    pub model: String,
    pub api_key_env: String,
    /// Inline key; wins over `api_key_env`. Mostly for tests and hosts without a service manager env.
    pub api_key: Option<Secret>,
    /// Host to forward audio to when this host has no key.
    pub via_host: Option<String>,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            url: "https://api.groq.com/openai/v1/audio/transcriptions".into(),
            model: "whisper-large-v3-turbo".into(),
            api_key_env: GROQ_KEY_ENV.into(),
            api_key: None,
            via_host: None,
        }
    }
}

impl DictationConfig {
    pub fn key(&self) -> Option<Secret> {
        resolve_key(&self.api_key, &self.api_key_env)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub url: String,
    /// Must support `response_format: json_schema` on Groq (see console.groq.com/docs/structured-outputs).
    pub model: String,
    pub api_key_env: String,
    pub api_key: Option<Secret>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            model: "openai/gpt-oss-20b".into(),
            api_key_env: GROQ_KEY_ENV.into(),
            api_key: None,
        }
    }
}

impl LlmConfig {
    pub fn key(&self) -> Option<Secret> {
        resolve_key(&self.api_key, &self.api_key_env)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub server: String,
    /// `true` / `false` turns notifications on or off unless `notify.config.set`
    /// stored a value. Unset: off until the user opts in by running
    /// `notify.test` (on any host of the cluster).
    pub enabled: Option<bool>,
    /// Used when the host is in no cluster; else a random topic is generated and kept.
    pub topic: Option<String>,
    /// App URL scheme for the `Click` deep link. The default is the Paseo RS
    /// app's (`packages/app/app.config.js`, variant `rust`): the Paseo app
    /// registers `paseo`, but only Paseo RS can talk to this daemon.
    pub scheme: String,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            server: "https://ntfy.sh".into(),
            enabled: None,
            topic: None,
            scheme: "paseo-rs".into(),
        }
    }
}

/// An API key. `Debug` never prints it; read it with [`Secret::expose`] only
/// where it goes on the wire.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Trimmed; `None` when empty.
    pub fn new(s: &str) -> Option<Self> {
        let s = s.trim();
        (!s.is_empty()).then(|| Self(s.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

fn resolve_key(inline: &Option<Secret>, env: &str) -> Option<Secret> {
    match inline {
        Some(k) => Secret::new(&k.0),
        None => std::env::var(env).ok().and_then(|k| Secret::new(&k)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_is_redacted() {
        let cfg = DictationConfig {
            api_key: Secret::new(" gsk_DEBUG_LEAK "),
            ..Default::default()
        };
        assert_eq!(
            cfg.key().map(|k| k.expose().to_string()).as_deref(),
            Some("gsk_DEBUG_LEAK")
        );
        assert!(!format!("{cfg:?}").contains("gsk_DEBUG_LEAK"));
        assert!(Secret::new("  ").is_none());
    }
}
