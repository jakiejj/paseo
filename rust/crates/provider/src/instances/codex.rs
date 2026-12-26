//! Codex's instance hooks. A port of `providers/codex/{instance-hooks,home,model-provider}.ts`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use paseo_core::fsutil;
use serde_json::{Map, Value, json};

use super::fields::{ConfigField, FieldKind};
use super::home::{DirectoryMode, ResolvedDirectory, select_home};
use super::links::link_static_entries;
use super::{
    InstanceContext, InstanceError, InstanceHooks, InstanceResult, ResolvedInstance, js_trim,
    settings,
};

/// The variable that names Codex's home.
pub const HOME_VARIABLE: &str = "CODEX_HOME";
/// The directory setting's key.
pub const DIRECTORY_KEY: &str = "codexHome";

/// What would sign a launch in, or send it somewhere else, behind the instance's back.
pub const AMBIENT_AUTH_ENV: [&str; 4] = [
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
];

/// The entries of a Codex home that hold no login and no state.
const STATIC_ENTRIES: [&str; 3] = ["AGENTS.md", "skills", "rules"];

const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The name of the model provider an API key alone selects.
pub const API_KEY_PROVIDER_NAME: &str = "OpenAI API key";

/// Codex's own model providers, which no instance may redefine.
const BUILTIN_MODEL_PROVIDERS: [&str; 6] = [
    "openai",
    "ollama",
    "lmstudio",
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    "gcp",
];

/// An OpenAI-compatible base URL as Codex expects it, ending in `/v1`. `None` when blank.
pub fn normalize_base_url(value: &str) -> Option<String> {
    let trimmed = js_trim(value);
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed.trim_end_matches('/');
    Some(if bare.ends_with("/v1") {
        bare.to_owned()
    } else {
        format!("{bare}/v1")
    })
}

/// The key of a Paseo provider's own entry in Codex's `model_providers`. Codex saves it on each
/// thread. A colon is forbidden in Paseo ids, so it cannot override one of Codex's built-ins.
pub fn model_provider_key(id: &str) -> String {
    format!("paseo:{id}")
}

/// The `-c` arguments that define and select the model provider of instance `id`. With
/// `environment_key` it reads `OPENAI_API_KEY` from the environment instead of using Codex's
/// login; the key itself never reaches argv or disk.
pub fn model_provider_args(
    id: &str,
    name: &str,
    base_url: &str,
    environment_key: bool,
) -> Vec<String> {
    let key = model_provider_key(id);
    let mut args = vec!["-c".to_owned(), format!("model_provider={}", json!(key))];
    args.extend(provider_table(&key, name, base_url, environment_key));
    args
}

/// The `-c` arguments of one `model_providers` entry.
fn provider_table(key: &str, name: &str, base_url: &str, environment_key: bool) -> Vec<String> {
    let mut config = vec![
        ("name", json!(name)),
        ("base_url", json!(base_url)),
        ("wire_api", json!("responses")),
    ];
    if environment_key {
        config.push(("env_key", json!("OPENAI_API_KEY")));
        config.push(("requires_openai_auth", json!(false)));
    }
    config
        .into_iter()
        .flat_map(|(name, value)| {
            [
                "-c".to_owned(),
                format!("model_providers.{key}.{name}={value}"),
            ]
        })
        .collect()
}

/// The `-c` arguments that send instance `id` to the endpoint in the environment it launches
/// with, or none without one (`buildCodexCustomProviderConfig`). Codex itself reads no
/// `OPENAI_BASE_URL`.
pub fn custom_provider_args(id: &str, label: &str, env: &BTreeMap<String, String>) -> Vec<String> {
    let Some(base_url) = env
        .get("OPENAI_BASE_URL")
        .and_then(|url| normalize_base_url(url))
    else {
        return vec![];
    };
    let environment_key = env
        .get("OPENAI_API_KEY")
        .is_some_and(|key| !js_trim(key).is_empty());
    let mut args = model_provider_args(id, label, &base_url, environment_key);
    // Codex resolves an existing thread by the provider key saved on it, which was once the bare
    // id.
    if !BUILTIN_MODEL_PROVIDERS.contains(&id) {
        args.extend(provider_table(id, label, &base_url, environment_key));
    }
    args
}

pub fn parse_settings(raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    settings::parse(raw, DIRECTORY_KEY, &["cli_login", "api_key"])
}

fn home(ctx: &InstanceContext) -> InstanceResult<Option<ResolvedDirectory>> {
    let chosen = ctx.directories.get(DIRECTORY_KEY);
    select_home(&ctx.env, HOME_VARIABLE, chosen).for_launch(&ctx.id)
}

/// What the instance adds to a launch.
pub fn resolve(ctx: &InstanceContext) -> InstanceResult<ResolvedInstance> {
    let home = home(ctx)?;
    let isolated = home.is_some();
    let mut out = ResolvedInstance::default();
    if let Some(home) = home {
        out.env.insert(HOME_VARIABLE.into(), home.path);
    }
    let base_url = settings::text(&ctx.settings, "baseUrl");
    if !base_url.is_empty() {
        out.env.insert("OPENAI_BASE_URL".into(), base_url.into());
    }
    let api_key = settings::text(&ctx.settings, "credentialSource") == "api_key";
    if api_key {
        if let Some(secret) = ctx.secrets.get("apiKey") {
            out.env.insert("OPENAI_API_KEY".into(), secret.clone());
        }
        let endpoint = ctx.env.get("OPENAI_BASE_URL").map_or(base_url, |url| url);
        let url = normalize_base_url(endpoint).unwrap_or_else(|| OPENAI_BASE_URL.into());
        out.args = model_provider_args(&ctx.id, API_KEY_PROVIDER_NAME, &url, true);
    }
    if isolated || api_key {
        out.unset_env = AMBIENT_AUTH_ENV.map(String::from).to_vec();
    }
    Ok(out)
}

pub fn sign_in_command(ctx: &InstanceContext) -> InstanceResult<Option<Vec<String>>> {
    if settings::text(&ctx.settings, "credentialSource") != "cli_login" {
        return Ok(None);
    }
    let variable = home(ctx)?.map(|home| format!("{HOME_VARIABLE}={}", home.path));
    let login = ["codex", "login"].map(String::from);
    Ok(Some(variable.into_iter().chain(login).collect()))
}

/// `config.toml` with the login kept in `auth.json`, or `None` when the user already chose a
/// store: `/^[ \t]*["']?cli_auth_credentials_store["']?[ \t]*=/m`.
pub fn config_with_file_login(config: &str) -> Option<String> {
    let config = config.strip_prefix('\u{feff}').unwrap_or(config);
    let blank = |c: char| c == ' ' || c == '\t';
    let quote = |c: char| c == '"' || c == '\'';
    let chooses = |line: &str| {
        let line = line.trim_start_matches(blank);
        let line = line.strip_prefix(quote).unwrap_or(line);
        line.strip_prefix("cli_auth_credentials_store")
            .map(|rest| rest.strip_prefix(quote).unwrap_or(rest))
            .is_some_and(|rest| rest.trim_start_matches(blank).starts_with('='))
    };
    // JavaScript's line terminators.
    if config
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .any(chooses)
    {
        return None;
    }
    // A top-level key has to come before the first table, so it goes first.
    Some(format!("cli_auth_credentials_store = \"file\"\n{config}"))
}

pub struct CodexHooks {
    /// The user's own Codex home, which static entries are shared from.
    user_home: Option<PathBuf>,
}

impl CodexHooks {
    /// The hooks of this host's Codex. Codex reads an empty `CODEX_HOME` as unset.
    pub fn system() -> Self {
        Self {
            user_home: std::env::var_os(HOME_VARIABLE)
                .filter(|home| !home.is_empty())
                .map(PathBuf::from)
                .or_else(|| dirs::home_dir().map(|home| home.join(".codex"))),
        }
    }

    pub fn new(user_home: PathBuf) -> Self {
        Self {
            user_home: Some(user_home),
        }
    }
}

fn keep_login_in_file(home: &Path) -> InstanceResult<()> {
    let file = home.join("config.toml");
    let config = match std::fs::read(&file) {
        // Rewriting text that is not UTF-8 would lose it.
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| InstanceError::Failed(format!("{} is not UTF-8.", file.display())))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    if let Some(config) = config_with_file_login(&config) {
        fsutil::write_private(&file, config.as_bytes())?;
    }
    Ok(())
}

#[async_trait]
impl InstanceHooks for CodexHooks {
    fn fields(&self) -> Vec<ConfigField> {
        vec![
            ConfigField::new(FieldKind::Directory, DIRECTORY_KEY, "Config folder").describe(
                "Defaults to ~/.codex. Managed and Custom use a separate login and configuration.",
            ),
            ConfigField::new(
                FieldKind::Toggle,
                "shareStaticConfig",
                "Share instructions and skills",
            )
            .describe("Use the AGENTS.md, skills and rules of your main Codex setup.")
            .default_value(false)
            .visible_when(DIRECTORY_KEY, json!({"mode": "managed"})),
            ConfigField::new(FieldKind::Select, "credentialSource", "Credential source")
                .default_value("cli_login")
                .options(&[("cli_login", "CLI login"), ("api_key", "API key")]),
            ConfigField::new(FieldKind::Secret, "apiKey", "API key")
                .required()
                .visible_when("credentialSource", "api_key"),
            ConfigField::new(FieldKind::Text, "baseUrl", "Base URL")
                .describe("An OpenAI-compatible endpoint. Leave empty to use OpenAI."),
        ]
    }

    fn parse_settings(&self, raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        parse_settings(raw)
    }

    async fn resolve(&self, ctx: &InstanceContext) -> InstanceResult<ResolvedInstance> {
        resolve(ctx)
    }

    async fn prepare(&self, ctx: &InstanceContext) -> InstanceResult<()> {
        let Some(home) = home(ctx)?.filter(|home| home.mode == DirectoryMode::Managed) else {
            return Ok(());
        };
        let target = Path::new(&home.path);
        keep_login_in_file(target)?;
        if settings::is_on(&ctx.settings, "shareStaticConfig")
            && let Some(user_home) = &self.user_home
        {
            link_static_entries(user_home, target, &STATIC_ENTRIES)?;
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
}
