//! Validation of the settings the built-in providers share (the zod schemas in
//! `providers/{claude,codex}/instance-hooks.ts`).

use serde_json::{Map, Value};

use super::home::DirectoryChoice;
use super::js_trim;

/// Reads `raw` with the shape both CLIs' settings have: a directory choice under `directory_key`,
/// one of `credential_sources` (the first is the default), an optional `baseUrl` and
/// `shareStaticConfig`. Unknown keys are dropped.
pub(super) fn parse(
    raw: &Map<String, Value>,
    directory_key: &str,
    credential_sources: &[&str],
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    if let Some(value) = raw.get(directory_key) {
        let choice = match DirectoryChoice::parse(value) {
            Some(DirectoryChoice::Managed) => serde_json::json!({"mode": "managed"}),
            Some(DirectoryChoice::Custom(path)) => {
                serde_json::json!({"mode": "custom", "path": path})
            }
            None => {
                return Err(format!(
                    "{directory_key} must be a managed or a custom folder"
                ));
            }
        };
        out.insert(directory_key.into(), choice);
    }
    let source = match raw.get("credentialSource") {
        None => credential_sources[0],
        Some(value) => value
            .as_str()
            .filter(|source| credential_sources.contains(source))
            .ok_or_else(|| {
                format!(
                    "credentialSource must be one of {}",
                    credential_sources.join(", ")
                )
            })?,
    };
    out.insert("credentialSource".into(), source.into());
    if let Some(value) = raw.get("baseUrl") {
        let url = value.as_str().ok_or("baseUrl must be text")?;
        out.insert("baseUrl".into(), js_trim(url).into());
    }
    let share = match raw.get("shareStaticConfig") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or("shareStaticConfig must be true or false")?,
    };
    out.insert("shareStaticConfig".into(), share.into());
    Ok(out)
}

pub(super) fn text<'a>(settings: &'a Map<String, Value>, key: &str) -> &'a str {
    settings.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn is_on(settings: &Map<String, Value>, key: &str) -> bool {
    settings.get(key).and_then(Value::as_bool) == Some(true)
}
