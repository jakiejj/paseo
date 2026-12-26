use async_trait::async_trait;
use serde_json::Value;

use super::store::parse_credentials;

pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const FALLBACK_ACCOUNT: &str = "claude-code-user";

#[async_trait]
pub trait Keychain: Send + Sync {
    async fn read(&self, service: &str, account: &str) -> Option<Value>;
}

#[async_trait]
pub trait SecurityRunner: Send + Sync {
    async fn run(&self, args: &[String]) -> Option<String>;
}

pub struct SecurityKeychain<R>(pub R);

#[async_trait]
impl<R: SecurityRunner> Keychain for SecurityKeychain<R> {
    async fn read(&self, service: &str, account: &str) -> Option<Value> {
        read_keychain_credentials(&self.0, account, service).await
    }
}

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
