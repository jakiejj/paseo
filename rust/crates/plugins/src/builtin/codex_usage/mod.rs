//! Port of `plugins/codex-usage-source`: Codex plan quota for the Codex CLI login in
//! `$CODEX_HOME/auth.json` (default `~/.codex`), or in the OS keyring when there is no such file
//! ([`keyring`]). The OpenCode, Pi and OMP stores the TS plugin
//! also reads are deferred past v1.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::usage::{
    UsageAccount, UsageProblem, UsageReport, UsageScope, UsageSource, UsageSourceMeta,
};
use paseo_plugin::{Plugin, PluginInfo, async_trait};
use serde_json::Value;

mod auth;
mod discover;
mod js;
mod keyring;
mod report;
#[cfg(test)]
mod tests;

pub(crate) use auth::hash_account_key;
use auth::{Input, Route, read_auth};
use keyring::KeyringLogins;

pub const SOURCE_ID: &str = "codex";
const ICON: &str = include_str!("icon.svg");
const DEFAULT_BASE_URL: &str = "https://chatgpt.com";
const USAGE_PATH: &str = "/backend-api/wham/usage";
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)";
const TIMEOUT: Duration = Duration::from_secs(15);

struct P;

impl Plugin for P {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "codex-usage".into(),
            name: "Codex usage".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn usage_sources(&self) -> Vec<Arc<dyn UsageSource>> {
        vec![Arc::new(
            CodexUsage::new(DEFAULT_BASE_URL).with_keyring(KeyringLogins::default()),
        )]
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(P)
}

/// The `codex` usage source. `base_url` replaces `https://chatgpt.com` in tests.
pub struct CodexUsage {
    base_url: String,
    http: reqwest::Client,
    /// Reads logins Codex keeps outside `auth.json`; without it only files are read.
    keyring: Option<KeyringLogins>,
}

impl CodexUsage {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            http: reqwest::Client::new(),
            keyring: None,
        }
    }

    fn with_keyring(mut self, keyring: KeyringLogins) -> Self {
        self.keyring = Some(keyring);
        self
    }

    async fn fetch_usage(&self, input: &Value) -> Result<UsageReport, String> {
        let path = match Input::parse(input)?.route {
            Route::Codex { path } => path,
            Route::CodexAppServer {
                launch,
                account_key,
            } => {
                let keyring = self
                    .keyring
                    .as_ref()
                    .ok_or("Codex login store cannot be read")?;
                return report::map_usage_value(&keyring.read(&launch, &account_key).await?);
            }
        };
        let auth = read_auth(Path::new(&path))
            .await
            .ok_or("Codex login store no longer exists")?;
        // The codex store carries no expiry, so the TS "expired" problem never applies here.
        let mut request = self
            .http
            .get(format!("{}{USAGE_PATH}", self.base_url))
            .timeout(TIMEOUT)
            .header("Authorization", format!("Bearer {}", auth.token))
            .header("Accept", "application/json")
            .header("User-Agent", USER_AGENT);
        if let Some(account_id) = auth.account_id.as_deref().filter(|a| !a.is_empty()) {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        let response = request.send().await.map_err(request_error)?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Ok(UsageReport::Unavailable {
                problem: UsageProblem::Rejected {
                    status,
                    refreshed_by: Some("codex".into()),
                },
            });
        }
        if !response.status().is_success() {
            return Err(format!("Codex usage API returned {status}"));
        }
        let text = response.text().await.map_err(request_error)?;
        if text.trim().starts_with('<') {
            return Err("Codex usage API returned HTML".into());
        }
        report::map_usage(&text)
    }
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        // `AbortSignal.timeout`'s message, so reports read the same as the TS plugin's.
        "The operation was aborted due to timeout".into()
    } else {
        error.to_string()
    }
}

#[async_trait]
impl UsageSource for CodexUsage {
    fn meta(&self) -> UsageSourceMeta {
        UsageSourceMeta {
            id: SOURCE_ID.into(),
            label: "Codex".into(),
            icon: Some(ICON.into()),
            provider: Some("codex".into()),
            providers: ["codex", "opencode", "pi", "omp"].map(Into::into).into(),
            locator_env_keys: ["CODEX_HOME", "OPENCODE_DB", "PI_CODING_AGENT_DIR"]
                .map(Into::into)
                .into(),
            refresh: Default::default(),
            cache_ttl_ms: None,
        }
    }

    async fn discover(&self, scope: &UsageScope) -> anyhow::Result<Vec<UsageAccount>> {
        Ok(discover::discover(scope, self.keyring.as_ref()).await)
    }

    async fn fetch(&self, _scope: &UsageScope, input: &Value) -> UsageReport {
        self.fetch_usage(input)
            .await
            .unwrap_or_else(|error| UsageReport::Error {
                error,
                retry_at: None,
            })
    }
}
