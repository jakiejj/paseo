//! Where Claude Code keeps its login, and which login a scope selects. Port of the store and route
//! half of `plugins/claude-usage-source/server/usage.ts`.
//!
//! Pi (`~/.pi/agent/auth.json`) and OMP (`agent.db`) stores are deferred to a later pass.

use std::collections::BTreeMap;

use paseo_plugin::usage::Launch;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::json::{opt_num, opt_str};
use super::keychain::{KEYCHAIN_SERVICE, keychain_account};

pub type Env = BTreeMap<String, String>;

/// The login a usage account points at. Serialized like the TS route so the locator-keyed
/// fallback key (`sha256(JSON.stringify(route))`) matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "store", rename_all = "lowercase", deny_unknown_fields)]
pub enum Route {
    Claude {
        path: String,
    },
    Keychain {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
}

/// The opaque `input` handed from `discover` to `fetch`; shape of the TS `inputSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageInput {
    pub route: Route,
    #[serde(
        rename = "accountKey",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub account_key: Option<String>,
}

impl UsageInput {
    pub fn parse(value: &Value) -> Result<Self, String> {
        let input: UsageInput = serde_json::from_value(value.clone())
            .map_err(|err| format!("Invalid Claude usage input: {err}"))?;
        let empty_path = matches!(&input.route, Route::Claude { path } if path.is_empty());
        if empty_path || input.account_key.as_deref() == Some("") {
            return Err("Invalid Claude usage input".into());
        }
        Ok(input)
    }
}

/// `claudeAiOauth` from `.credentials.json` or the Keychain item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuth {
    pub access_token: Option<String>,
    pub expires_at: Option<f64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub account_uuid: Option<String>,
    pub organization_uuid: Option<String>,
}

/// A login with a token, as fetch and discover use it.
#[derive(Debug, Clone, PartialEq)]
pub struct Credentials {
    pub access_token: String,
    pub expires: Option<f64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub account_uuid: Option<String>,
    pub organization_uuid: Option<String>,
}

impl Credentials {
    /// The account key the login names itself, when Claude Code stored both ids: no profile call
    /// is needed to know whose login it is.
    pub fn local_account_key(&self) -> Option<String> {
        Some(format!(
            "{}.{}",
            self.account_uuid.as_ref()?,
            self.organization_uuid.as_ref()?
        ))
    }
}

/// The TS `ClaudeCredentialsSchema`: `None` when the document does not match, `Some(None)` when it
/// matches but carries no `claudeAiOauth`.
pub fn parse_credentials(value: &Value) -> Option<Option<OAuth>> {
    let root = value.as_object()?;
    let Some(oauth) = root.get("claudeAiOauth") else {
        return Some(None);
    };
    let oauth: &Map<String, Value> = oauth.as_object()?;
    let parsed = OAuth {
        access_token: opt_str(oauth, "accessToken").ok()?,
        expires_at: opt_num(oauth, "expiresAt").ok()?,
        subscription_type: opt_str(oauth, "subscriptionType").ok()?,
        rate_limit_tier: opt_str(oauth, "rateLimitTier").ok()?,
        account_uuid: non_empty_str(oauth, "accountUuid")?,
        organization_uuid: non_empty_str(oauth, "organizationUuid")?,
    };
    opt_str(oauth, "refreshToken").ok()?;
    Some(Some(parsed))
}

/// `z.string().min(1).optional()`: `None` when the document does not match.
fn non_empty_str(oauth: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match opt_str(oauth, key).ok()? {
        Some(value) if value.is_empty() => None,
        value => Some(value),
    }
}

/// Credentials with a non-empty access token, like the TS `toCredentialRecord`.
pub fn credential_record(value: &Value) -> Option<Credentials> {
    let oauth = parse_credentials(value)??;
    let access_token = oauth.access_token.filter(|t| !t.is_empty())?;
    Some(Credentials {
        access_token,
        expires: oauth.expires_at,
        subscription_type: oauth.subscription_type,
        rate_limit_tier: oauth.rate_limit_tier,
        account_uuid: oauth.account_uuid,
        organization_uuid: oauth.organization_uuid,
    })
}

pub async fn read_credential_file(path: &str) -> Option<Credentials> {
    let text = tokio::fs::read_to_string(path).await.ok()?;
    credential_record(&serde_json::from_str(&text).ok()?)
}

/// `$CLAUDE_CONFIG_DIR/.credentials.json`, else `~/.claude/.credentials.json`.
pub fn credential_path(home: &str, env: &Env) -> String {
    let dir = match env.get("CLAUDE_CONFIG_DIR") {
        Some(dir) => dir.clone(),
        None => join(home, ".claude"),
    };
    join(&dir, ".credentials.json")
}

/// The Keychain item Claude Code would use under this environment.
pub fn keychain_route(env: &Env) -> Route {
    // CLAUDE_SECURESTORAGE_CONFIG_DIR short-circuits CLAUDE_CONFIG_DIR for macOS Keychain naming:
    // non-empty hashes that directory; explicitly empty forces the plain service name.
    let config_dir = env
        .get("CLAUDE_SECURESTORAGE_CONFIG_DIR")
        .or_else(|| env.get("CLAUDE_CONFIG_DIR"));
    // Claude Code appends the first 8 SHA-256 hex characters of the (NFC-normalized) config dir.
    // No NFC pass here: no normalization crate is vendored, and typed paths are NFC already.
    let suffix = match config_dir {
        Some(dir) if !dir.is_empty() => format!("-{}", &super::sha256_hex(dir)[..8]),
        _ => String::new(),
    };
    Route::Keychain {
        service: Some(format!("{KEYCHAIN_SERVICE}{suffix}")),
        account: Some(default_keychain_account(env)),
    }
}

/// `$USER` when Claude Code accepts it as an account name, else its fallback.
pub fn default_keychain_account(env: &Env) -> String {
    let user = env.get("USER").or_else(|| env.get("LOGNAME"));
    keychain_account(user.map(String::as_str))
}

fn has_non_empty(env: &Env, key: &str) -> bool {
    env.get(key).is_some_and(|v| !v.trim().is_empty())
}

fn enabled(env: &Env, key: &str) -> bool {
    env.get(key).is_some_and(|v| {
        let lower = v.to_lowercase();
        v == "1" || lower == "true" || lower == "yes"
    })
}

/// Flags that point Claude at its own settings or configuration instead of the local store
/// (`CLAUDE_ISOLATING_FLAGS` in the TypeScript usage source). Other flags leave local usage alone.
const CLAUDE_ISOLATING_FLAGS: &[&str] = &["--settings", "--setting-sources", "--bare"];

/// Skip the local `~/.claude` / Keychain login when the provider authenticates through env
/// tokens, a non-Anthropic endpoint, or a wrapper command. A custom `CLAUDE_CONFIG_DIR` on the
/// default binary is unaffected.
pub fn suppress_local_auth(env: &Env, launch: Option<&Launch>) -> bool {
    if paseo_plugin::usage::is_wrapper_launch(launch, "claude", CLAUDE_ISOLATING_FLAGS) {
        return true;
    }
    if has_non_empty(env, "CLAUDE_CODE_OAUTH_TOKEN")
        || has_non_empty(env, "ANTHROPIC_API_KEY")
        || has_non_empty(env, "ANTHROPIC_AUTH_TOKEN")
    {
        return true;
    }
    let foreign = env
        .get("ANTHROPIC_BASE_URL")
        .map(|url| url.trim())
        .filter(|url| !url.is_empty())
        .is_some_and(|url| url.trim_end_matches('/').to_lowercase() != "https://api.anthropic.com");
    enabled(env, "CLAUDE_CODE_USE_BEDROCK")
        || enabled(env, "CLAUDE_CODE_USE_VERTEX")
        || enabled(env, "CLAUDE_CODE_USE_FOUNDRY")
        || foreign
}

/// `HOME`, then `USERPROFILE` (empty counts as unset), else `fallback`.
pub fn env_home(env: &Env, fallback: &str) -> String {
    env.get("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| env.get("USERPROFILE").filter(|h| !h.is_empty()))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
}

/// Node's posix `path.join`: joins with `/` and normalizes `.`, `..` and repeated separators.
pub fn join(base: &str, child: &str) -> String {
    let joined = if base.is_empty() {
        child.to_string()
    } else {
        format!("{base}/{child}")
    };
    normalize(&joined)
}

fn normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = parts.join("/");
    if absolute {
        out.insert(0, '/');
    }
    if out.is_empty() {
        return if absolute { "/".into() } else { ".".into() };
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod join_tests {
    use super::join;

    #[test]
    fn claude_join_normalizes_like_node() {
        assert_eq!(join("/a/b/", ".claude"), "/a/b/.claude");
        assert_eq!(join("/a/./b/../c", "x"), "/a/c/x");
        assert_eq!(join("", ".credentials.json"), ".credentials.json");
        assert_eq!(join("rel//dir", "x"), "rel/dir/x");
    }
}

#[cfg(test)]
mod launch_flag_tests {
    use super::*;
    use paseo_plugin::usage::Launch;

    fn launch(args: &[&str]) -> Launch {
        Launch {
            command: "claude".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: Default::default(),
        }
    }

    #[test]
    fn harmless_flags_keep_the_local_login() {
        let env = Env::new();
        assert!(!suppress_local_auth(&env, Some(&launch(&["--chrome"]))));
        assert!(!suppress_local_auth(
            &env,
            Some(&launch(&["--model", "opus"]))
        ));
    }

    #[test]
    fn an_isolating_flag_suppresses_the_local_login() {
        let env = Env::new();
        assert!(suppress_local_auth(&env, Some(&launch(&["--bare"]))));
        assert!(suppress_local_auth(
            &env,
            Some(&launch(&["--settings=/tmp/x.json"]))
        ));
    }
}
