//! Claude Code's instance hooks. A port of `providers/claude/instance-hooks.ts`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::fields::{ConfigField, FieldKind};
use super::home::{DirectoryMode, ResolvedDirectory, select_home};
use super::links::link_static_entries;
use super::{
    InstanceContext, InstanceError, InstanceHooks, InstanceResult, ResolvedInstance, settings,
};

/// The variable that names Claude Code's config folder.
pub const HOME_VARIABLE: &str = "CLAUDE_CONFIG_DIR";
/// Picks the store Claude keeps its login in, ahead of [`HOME_VARIABLE`].
const STORE_VARIABLE: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
/// The directory setting's key.
pub const DIRECTORY_KEY: &str = "configDir";

/// What would sign a launch in, or send it somewhere else, behind the instance's back.
pub const AMBIENT_AUTH_ENV: [&str; 11] = [
    STORE_VARIABLE,
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// The entries of a Claude config directory that hold no login and no state.
const STATIC_ENTRIES: [&str; 5] = ["CLAUDE.md", "skills", "commands", "agents", "rules"];

/// The exit status of `security` when the Keychain has no such item.
const KEYCHAIN_ITEM_NOT_FOUND: i32 = 44;

/// Runs macOS `security` and returns its exit status.
#[async_trait]
pub trait Keychain: Send + Sync {
    async fn security(&self, args: &[&str]) -> std::io::Result<Option<i32>>;
}

struct SystemKeychain;

#[async_trait]
impl Keychain for SystemKeychain {
    async fn security(&self, args: &[&str]) -> std::io::Result<Option<i32>> {
        let run = tokio::process::Command::new("security")
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status();
        let status = tokio::time::timeout(Duration::from_secs(10), run).await??;
        Ok(status.code())
    }
}

pub struct ClaudeHooks {
    /// The user's own Claude config directory, which static entries are shared from.
    user_dir: Option<PathBuf>,
    /// Where logins live outside the directory: macOS only.
    keychain: Option<Box<dyn Keychain>>,
}

impl ClaudeHooks {
    /// The hooks of this host's Claude Code.
    pub fn system() -> Self {
        let user_dir = std::env::var_os(HOME_VARIABLE)
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".claude")));
        Self {
            user_dir,
            keychain: cfg!(target_os = "macos").then(|| Box::new(SystemKeychain) as _),
        }
    }

    pub fn new(user_dir: PathBuf, keychain: Option<Box<dyn Keychain>>) -> Self {
        Self {
            user_dir: Some(user_dir),
            keychain,
        }
    }
}

/// The Keychain item Claude Code keeps a login in when its config directory is `dir`.
pub fn keychain_service(dir: &str) -> String {
    let composed: String = dir.nfc().collect();
    let digest: String = Sha256::digest(composed.as_bytes())
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("Claude Code-credentials-{digest}")
}

/// The directories of an isolated instance: its config home, and the store Claude keeps the login
/// in, which is the home unless the instance's own env names another.
fn directories(ctx: &InstanceContext) -> InstanceResult<Option<(ResolvedDirectory, String)>> {
    let chosen = ctx.directories.get(DIRECTORY_KEY);
    let Some(home) = select_home(&ctx.env, HOME_VARIABLE, chosen).for_launch(&ctx.id)? else {
        return Ok(None);
    };
    let store = select_home(&ctx.env, STORE_VARIABLE, Some(&home)).for_launch(&ctx.id)?;
    Ok(store.map(|store| (home, store.path)))
}

pub fn parse_settings(raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    settings::parse(raw, DIRECTORY_KEY, &["cli_login", "api_key", "oauth_token"])
}

/// What the instance adds to a launch.
pub fn resolve(ctx: &InstanceContext) -> InstanceResult<ResolvedInstance> {
    let isolated = directories(ctx)?.is_some();
    let source = settings::text(&ctx.settings, "credentialSource");
    let mut out = ResolvedInstance::default();
    let mut set = |name: &str, value: &str| out.env.insert(name.into(), value.into());
    if let Some(dir) = ctx.directories.get(DIRECTORY_KEY) {
        set(HOME_VARIABLE, &dir.path);
    }
    let base_url = settings::text(&ctx.settings, "baseUrl");
    if !base_url.is_empty() {
        set("ANTHROPIC_BASE_URL", base_url);
    }
    let credential = match source {
        "api_key" => Some(("ANTHROPIC_API_KEY", "apiKey")),
        "oauth_token" => Some(("CLAUDE_CODE_OAUTH_TOKEN", "oauthToken")),
        _ => None,
    };
    if let Some((name, key)) = credential
        && let Some(secret) = ctx.secrets.get(key)
    {
        set(name, secret);
    }
    if isolated || source != "cli_login" {
        out.unset_env = AMBIENT_AUTH_ENV.map(String::from).to_vec();
    }
    Ok(out)
}

pub fn sign_in_command(ctx: &InstanceContext) -> InstanceResult<Option<Vec<String>>> {
    if settings::text(&ctx.settings, "credentialSource") != "cli_login" {
        return Ok(None);
    }
    let Some((home, store)) = directories(ctx)? else {
        return Ok(Some(["claude", "auth", "login"].map(String::from).to_vec()));
    };
    // The terminal it is pasted into may export either variable, so the command sets both.
    Ok(Some(vec![
        format!("{HOME_VARIABLE}={}", home.path),
        format!("{STORE_VARIABLE}={store}"),
        "claude".into(),
        "auth".into(),
        "login".into(),
    ]))
}

#[async_trait]
impl InstanceHooks for ClaudeHooks {
    fn fields(&self) -> Vec<ConfigField> {
        vec![
            ConfigField::new(FieldKind::Directory, DIRECTORY_KEY, "Config folder").describe(
                "Defaults to ~/.claude. Managed and Custom use a separate login and configuration.",
            ),
            ConfigField::new(
                FieldKind::Toggle,
                "shareStaticConfig",
                "Share instructions and skills",
            )
            .describe(
                "Use the CLAUDE.md, skills, commands, agents and rules of your main Claude setup.",
            )
            .default_value(false)
            .visible_when(DIRECTORY_KEY, json!({"mode": "managed"})),
            ConfigField::new(FieldKind::Select, "credentialSource", "Credential source")
                .default_value("cli_login")
                .options(&[
                    ("cli_login", "CLI login"),
                    ("api_key", "API key"),
                    ("oauth_token", "OAuth token"),
                ]),
            ConfigField::new(FieldKind::Secret, "apiKey", "API key")
                .required()
                .visible_when("credentialSource", "api_key"),
            ConfigField::new(FieldKind::Secret, "oauthToken", "OAuth token")
                .required()
                .visible_when("credentialSource", "oauth_token"),
            ConfigField::new(FieldKind::Text, "baseUrl", "Base URL")
                .describe("An Anthropic-compatible endpoint. Leave empty to use Anthropic."),
        ]
    }

    fn parse_settings(&self, raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        parse_settings(raw)
    }

    async fn resolve(&self, ctx: &InstanceContext) -> InstanceResult<ResolvedInstance> {
        resolve(ctx)
    }

    async fn prepare(&self, ctx: &InstanceContext) -> InstanceResult<()> {
        let Some((home, _)) = directories(ctx)? else {
            return Ok(());
        };
        if home.mode == DirectoryMode::Managed
            && settings::is_on(&ctx.settings, "shareStaticConfig")
            && let Some(user_dir) = &self.user_dir
        {
            link_static_entries(user_dir, Path::new(&home.path), &STATIC_ENTRIES)?;
        }
        Ok(())
    }

    async fn sign_in_command(
        &self,
        ctx: &InstanceContext,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<Option<Vec<String>>> {
        sign_in_command(ctx)
    }

    /// On macOS the login lives in the Keychain, outside the directory Paseo removes.
    async fn cleanup(
        &self,
        _ctx: &InstanceContext,
        managed_dir: Option<&str>,
        _resolved: &ResolvedInstance,
    ) -> InstanceResult<()> {
        let (Some(keychain), Some(dir)) = (&self.keychain, managed_dir) else {
            return Ok(());
        };
        let service = keychain_service(dir);
        match keychain
            .security(&["delete-generic-password", "-s", &service])
            .await
        {
            Ok(Some(0 | KEYCHAIN_ITEM_NOT_FOUND)) => Ok(()),
            Ok(code) => Err(InstanceError::Failed(format!(
                "security could not delete the saved login (exit status {})",
                code.map_or("unknown".into(), |code| code.to_string())
            ))),
            Err(error) => Err(InstanceError::Failed(format!(
                "security could not delete the saved login: {error}"
            ))),
        }
    }
}
