//! The saved catalog file that the TypeScript worker and the native transport share, and its
//! fingerprint. Port of `defaultClaudeCatalogFile`, `readFileStamp` (utils/file-stamp.ts), the
//! fingerprint and the read and write of `ClaudeWorkerCatalog` (rs-worker-catalog.ts).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::discovery::{DiscoveredModel, DiscoveryResult, parse_initialization_result};
use super::js;

/// `SAVED_CATALOG_MAX_AGE_MS`: the account's models change without the binary changing.
pub(crate) const SAVED_CATALOG_MAX_AGE_MS: f64 = 24.0 * 60.0 * 60_000.0;

/// `claudeConfigDir(env)`: `CLAUDE_CONFIG_DIR` when it is set (even empty, as `??` keeps it),
/// else `~/.claude`.
pub(crate) fn config_dir(env: &BTreeMap<String, String>) -> String {
    match env.get("CLAUDE_CONFIG_DIR") {
        Some(dir) => dir.clone(),
        None => {
            let home = env.get("HOME").cloned().unwrap_or_default();
            Path::new(&home)
                .join(".claude")
                .to_string_lossy()
                .into_owned()
        }
    }
}

/// `defaultClaudeCatalogFile`: one file for each Claude configuration, since each can offer
/// other models. The key hashes the config dir and the model settings in the environment.
pub(crate) fn default_catalog_file(env: &BTreeMap<String, String>) -> PathBuf {
    let pattern = regex::Regex::new(r"^(ANTHROPIC_(BASE_URL|.*MODEL.*)|CLAUDE_CODE_USE_.*)$")
        .expect("settings env pattern");
    let mut settings: Vec<(&String, &String)> = env
        .iter()
        .filter(|(name, _)| pattern.is_match(name))
        .collect();
    settings.sort_by(|left, right| left.0.cmp(right.0));
    let pairs: Vec<Value> = settings
        .iter()
        .map(|(name, value)| json!([name, value]))
        .collect();
    let text = json!([config_dir(env), pairs]).to_string();
    let digest = Sha256::digest(text.as_bytes());
    let key: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let cache = match env.get("XDG_CACHE_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env.get("HOME").map_or("", String::as_str)).join(".cache"),
    };
    cache
        .join("paseo-rs")
        .join(format!("claude-models-{key}.json"))
}

/// `readFileStamp`: `${mtimeMs}:${size}`, or nothing when the file cannot be read.
pub(crate) fn file_stamp(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    // Node computes mtimeMs as seconds * 1e3 + nanoseconds / 1e6.
    let mtime_ms = modified.as_secs() as f64 * 1e3 + f64::from(modified.subsec_nanos()) / 1e6;
    Some(format!(
        "{}:{}",
        js::number_string(mtime_ms),
        metadata.len()
    ))
}

/// `getCatalogBinaryFingerprint`: `JSON.stringify([stamp(binary), stamp(settings.json)])`.
/// Changes with the executable or settings.json, and starts no process.
pub(crate) fn binary_fingerprint(binary: Option<&Path>, config_dir: &str) -> String {
    let stamps = [
        binary.and_then(file_stamp),
        file_stamp(&Path::new(config_dir).join("settings.json")),
    ];
    json!(stamps).to_string()
}

/// What the file holds: `{savedAt, fingerprint, initialization}`.
#[derive(Debug, Clone)]
pub(crate) struct Saved {
    pub saved_at: f64,
    pub fingerprint: String,
    pub discovery: DiscoveryResult,
}

/// `readSaved` in `ClaudeWorkerCatalog`: `None` when the file is missing, unreadable, or not in
/// the saved shape. A file without models is `None` too: the caller keeps its fallback.
pub(crate) fn read_saved(file: &Path) -> Option<Saved> {
    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    let object = parsed.as_object()?;
    let saved_at = object.get("savedAt")?.as_f64()?;
    let fingerprint = object.get("fingerprint")?.as_str()?.to_string();
    let discovery = parse_initialization_result(object.get("initialization")?);
    (!discovery.models.is_empty()).then_some(Saved {
        saved_at,
        fingerprint,
        discovery,
    })
}

/// `save` in `ClaudeWorkerCatalog`: the discovery in Claude Code's own shape, so reading it back
/// goes through the same parser.
pub(crate) fn write_saved(
    file: &Path,
    saved_at: f64,
    fingerprint: &str,
    discovery: &DiscoveryResult,
) -> std::io::Result<()> {
    let mut account = Map::new();
    if let Some(provider) = &discovery.api_provider {
        account.insert("apiProvider".into(), json!(provider));
    }
    let mut initialization = Map::new();
    initialization.insert(
        "models".into(),
        Value::Array(discovery.models.iter().map(discovered_json).collect()),
    );
    if let Some(version) = &discovery.claude_code_version {
        initialization.insert("claude_code_version".into(), json!(version));
    }
    initialization.insert("account".into(), Value::Object(account));
    if let Some(reason) = &discovery.fast_mode_disabled_reason {
        initialization.insert("fast_mode_disabled_reason".into(), json!(reason));
    }
    let value = json!({
        "savedAt": saved_at,
        "fingerprint": fingerprint,
        "initialization": initialization,
    });
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Written beside the file and renamed, so a reader never sees a half-written catalog.
    let temp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_string_pretty(&value)?)?;
    std::fs::rename(&temp, file)
}

/// `JSON.stringify` of a `DiscoveredClaudeModel`: unset optional fields are left out.
fn discovered_json(model: &DiscoveredModel) -> Value {
    let mut out = Map::new();
    out.insert("value".into(), json!(model.value));
    if let Some(resolved) = &model.resolved_model {
        out.insert("resolvedModel".into(), json!(resolved));
    }
    out.insert("displayName".into(), json!(model.display_name));
    out.insert("description".into(), json!(model.description));
    for (key, flag) in [
        ("overflow", model.overflow),
        ("supportsEffort", model.supports_effort),
    ] {
        if let Some(flag) = flag {
            out.insert(key.into(), json!(flag));
        }
    }
    if let Some(levels) = &model.supported_effort_levels {
        out.insert(
            "supportedEffortLevels".into(),
            Value::Array(levels.iter().map(|level| json!(level.as_str())).collect()),
        );
    }
    for (key, flag) in [
        ("supportsAdaptiveThinking", model.supports_adaptive_thinking),
        ("supportsFastMode", model.supports_fast_mode),
        ("supportsAutoMode", model.supports_auto_mode),
        ("supportsThinkingOff", model.supports_thinking_off),
    ] {
        if let Some(flag) = flag {
            out.insert(key.into(), json!(flag));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_keeps_an_empty_override() {
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), "/home/u".into());
        assert_eq!(config_dir(&env), "/home/u/.claude");
        env.insert("CLAUDE_CONFIG_DIR".into(), String::new());
        assert_eq!(config_dir(&env), "");
    }

    #[test]
    fn catalog_file_key_follows_config_dir_and_model_settings_only() {
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), "/home/u".into());
        let base = default_catalog_file(&env);
        assert!(base.starts_with("/home/u/.cache/paseo-rs"));
        assert!(base.to_string_lossy().ends_with(".json"));
        env.insert("PATH".into(), "/usr/bin".into());
        assert_eq!(
            default_catalog_file(&env),
            base,
            "unrelated variables do not change the key"
        );
        env.insert("ANTHROPIC_MODEL".into(), "opus".into());
        assert_ne!(default_catalog_file(&env), base);
        env.insert("XDG_CACHE_HOME".into(), "/cache".into());
        assert!(default_catalog_file(&env).starts_with("/cache/paseo-rs"));
    }

    #[test]
    fn saved_catalog_round_trips_in_claude_code_shape() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("claude-models-test.json");
        let discovery = parse_initialization_result(&json!({
            "models": [{"value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus",
                        "description": "d", "supportedEffortLevels": ["low", "xhigh"]}],
            "claude_code_version": "2.1.357",
            "account": {"apiProvider": "firstParty"},
        }));
        write_saved(&file, 1_700_000_000_000.0, "fp", &discovery).unwrap();
        let saved = read_saved(&file).expect("saved");
        assert_eq!(saved.saved_at, 1_700_000_000_000.0);
        assert_eq!(saved.fingerprint, "fp");
        assert_eq!(saved.discovery, discovery);
    }

    #[test]
    fn saved_file_without_models_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("empty.json");
        let empty = DiscoveryResult::default();
        write_saved(&file, 1.0, "fp", &empty).unwrap();
        assert!(read_saved(&file).is_none());
        assert!(read_saved(&dir.path().join("missing.json")).is_none());
    }

    #[test]
    fn fingerprint_is_a_json_pair_with_null_for_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let fingerprint = binary_fingerprint(None, &dir.path().to_string_lossy());
        assert_eq!(fingerprint, "[null,null]");
    }
}
