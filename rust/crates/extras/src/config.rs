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
    /// Groq's chat completions URL; calls here use the Groq key.
    pub url: String,
    /// Any other OpenAI-compatible API (`…/v1`; Ollama, OpenAI, OpenRouter).
    /// Replaces `url`, and the Groq key is never sent to it: its key comes
    /// from `api_key` / `api_key_env` only, and a local server needs none.
    pub base_url: Option<String>,
    /// Must support `response_format: json_schema` (see console.groq.com/docs/structured-outputs).
    /// Required with `base_url`.
    pub model: Option<String>,
    /// Default `GROQ_API_KEY` without `base_url`, none with it.
    pub api_key_env: Option<String>,
    pub api_key: Option<Secret>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            base_url: None,
            model: None,
            api_key_env: None,
            api_key: None,
        }
    }
}

impl LlmConfig {
    pub fn key(&self) -> Option<Secret> {
        let env = match (&self.api_key_env, &self.base_url) {
            (Some(e), _) => e.as_str(),
            (None, None) => GROQ_KEY_ENV,
            (None, Some(_)) => return self.api_key.as_ref().and_then(|k| Secret::new(&k.0)),
        };
        resolve_key(&self.api_key, env)
    }

    /// The chat completions URL, and whether it is Groq's (and so takes the Groq key).
    pub fn endpoint(&self) -> anyhow::Result<(String, bool)> {
        match &self.base_url {
            None => Ok((self.url.clone(), true)),
            Some(b) => {
                if self.model.is_none() {
                    anyhow::bail!("[llm] base_url needs a model");
                }
                Ok((
                    format!("{}/chat/completions", b.trim_end_matches('/')),
                    false,
                ))
            }
        }
    }

    pub fn model(&self) -> String {
        self.model
            .clone()
            .unwrap_or_else(|| "openai/gpt-oss-20b".into())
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

    /// The Groq key variable never reaches another endpoint.
    #[test]
    fn base_url_takes_no_groq_key() -> anyhow::Result<()> {
        let groq = LlmConfig::default();
        assert_eq!(groq.endpoint()?.1, true);
        let own = LlmConfig {
            base_url: Some("http://127.0.0.1:11434/v1/".into()),
            model: Some("m".into()),
            ..Default::default()
        };
        assert_eq!(
            own.endpoint()?,
            (
                "http://127.0.0.1:11434/v1/chat/completions".to_string(),
                false
            )
        );
        assert!(own.key().is_none());
        let keyed = LlmConfig {
            api_key: Secret::new("sk_1"),
            ..own.clone()
        };
        assert_eq!(
            keyed.key().map(|k| k.expose().to_string()).as_deref(),
            Some("sk_1")
        );
        let no_model = LlmConfig { model: None, ..own };
        assert!(no_model.endpoint().is_err());
        Ok(())
    }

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
