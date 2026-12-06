//! The macOS Keychain item Claude Code stores its login in. Read through the `security` CLI like
//! the TS plugin, behind traits so tests never touch the real Keychain.

use async_trait::async_trait;
use serde_json::Value;

use super::store::parse_credentials;

pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const FALLBACK_ACCOUNT: &str = "claude-code-user";

/// Reads one Keychain item as parsed JSON. `None` when there is no usable item.
#[async_trait]
pub trait Keychain: Send + Sync {
    async fn read(&self, service: &str, account: &str) -> Option<Value>;
}

/// Runs `security` with `args`; trimmed stdout, or `None` on failure or empty output.
#[async_trait]
pub trait SecurityRunner: Send + Sync {
    async fn run(&self, args: &[String]) -> Option<String>;
}

/// A [`Keychain`] backed by a `security` runner.
pub struct SecurityKeychain<R>(pub R);

#[async_trait]
impl<R: SecurityRunner> Keychain for SecurityKeychain<R> {
    async fn read(&self, service: &str, account: &str) -> Option<Value> {
        read_keychain_credentials(&self.0, account, service).await
    }
}

/// Keep in sync with Claude Code's Keychain account derivation.
pub fn keychain_account(user: Option<&str>) -> String {
    match user {
        Some(user)
            if !user.is_empty()
                && user
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) =>
        {
            user.to_string()
        }
        _ => FALLBACK_ACCOUNT.to_string(),
    }
}

/// Read Claude Code's account-specific Keychain item, then try the legacy lookup.
pub async fn read_keychain_credentials(
    run: &(impl SecurityRunner + ?Sized),
    account: &str,
    service: &str,
) -> Option<Value> {
    let lookups: [Vec<String>; 2] = [
        ["find-generic-password", "-a", account, "-w", "-s", service]
            .map(String::from)
            .to_vec(),
        ["find-generic-password", "-w", "-s", service]
            .map(String::from)
            .to_vec(),
    ];
    for args in lookups {
        let Some(raw) = run.run(&args).await else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let has_token = matches!(
            parse_credentials(&parsed),
            Some(Some(oauth)) if oauth.access_token.as_deref().is_some_and(|t| !t.is_empty())
        );
        if has_token {
            return Some(parsed);
        }
    }
    None
}

/// The real `security` CLI, with the TS plugin's 2 s timeout.
#[cfg(target_os = "macos")]
pub struct SecurityCli;

#[cfg(target_os = "macos")]
#[async_trait]
impl SecurityRunner for SecurityCli {
    async fn run(&self, args: &[String]) -> Option<String> {
        let child = tokio::process::Command::new("security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(2), child)
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!stdout.is_empty()).then_some(stdout)
    }
}

/// The Keychain on macOS; none elsewhere (Claude Code only uses it on macOS).
pub fn default_keychain() -> Option<std::sync::Arc<dyn Keychain>> {
    #[cfg(target_os = "macos")]
    {
        Some(std::sync::Arc::new(SecurityKeychain(SecurityCli)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}
