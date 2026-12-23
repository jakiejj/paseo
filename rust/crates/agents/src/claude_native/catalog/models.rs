//! Port of `packages/server/src/server/agent/providers/claude/models.ts`: the catalog that
//! discovered and fallback rows resolve to, and each model's capabilities.
//!
//! Pure, except `read_settings_catalog_info`, the one function that reads `settings.json`.
//!
//! Regex flags: JS `/i` without `u` folds ASCII letters only, and JS `\s` is the JS whitespace
//! class. Letters are therefore scoped as `(?i-u:...)` and whitespace is `js::JS_SPACE_CLASS`,
//! which `(?i-u)` cannot hold, so the two never share a group.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::discovery::{DiscoveredModel, DiscoveryResult};
use super::js;
use super::manifest::{
    Capabilities, CapabilityInput, Effort, MODEL_FAMILIES, ManifestEntry, ModelDefinition,
    ModelDefinitionInput, ResolvedCatalog, ULTRACODE_THINKING_OPTION_ID,
    build_manifest_model_definition, build_model_definition, build_model_thinking_options,
    capabilities_from_entry, create_capabilities, custom_model_thinking, find_manifest_entry,
    format_model_label_from_id, is_listed_model, is_standard_first_party_id, manifest_entries,
    manifest_one_million_sibling, normalize_manifest_model_id, normalize_runtime_model_id,
    parse_family_version, register_catalog_model, resolve_manifest_catalog,
    supports_independent_ultracode, supports_ultracode_effort,
};

/// `CLAUDE_SETTINGS_MODEL_ENV_KEYS`, in the order the env rows are read.
const SETTINGS_MODEL_ENV_KEYS: [&str; 6] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

/// `FAST_MODE_ENV_BLOCKED_REASONS`.
const FAST_MODE_ENV_BLOCKED_REASONS: [&str; 2] = ["disabled_by_env", "not_first_party"];

/// `GENERIC_DEFAULT_LABEL_RE`: `default`, optionally with a parenthesised note.
static GENERIC_DEFAULT_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?i-u:default)(?:{ws}*\([^)]*\))?$",
        ws = js::JS_SPACE_CLASS
    ))
    .expect("generic default label pattern")
});

/// `GENERIC_BARE_FAMILY_LABEL_RE`: a bare family name, optionally after `claude`.
static GENERIC_BARE_FAMILY_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:(?i-u:claude){ws}+)?(?i-u:{families})$",
        ws = js::JS_SPACE_CLASS,
        families = MODEL_FAMILIES.join("|")
    ))
    .expect("generic bare family label pattern")
});

/// `DATED_FIRST_PARTY_SUFFIX_RE`. JS `.` skips the four line terminators.
static DATED_FIRST_PARTY_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\n\r\x{2028}\x{2029}]+)-[0-9]{8}((?i-u:\[1m\]))?$")
        .expect("dated first-party suffix pattern")
});

/// `FIRST_PARTY_API_BASE_URL_RE`.
static FIRST_PARTY_API_BASE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i-u:https://api\.anthropic\.com)/?$").expect("first-party base url pattern")
});

/// `EMPTY_CAPABILITIES`.
const EMPTY_CAPABILITIES: Capabilities = Capabilities {
    effort_levels: None,
    fallback_thinking_option_id: None,
    supports_thinking_disabled: false,
    supports_fast_mode: false,
    supports_ultracode: false,
    context_window_max_tokens: None,
};

/// `ClaudeSettingsCatalogInfo`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SettingsCatalogInfo {
    pub models: Vec<ModelDefinition>,
    pub has_custom_base_url: bool,
    pub has_restricted_model_picker: bool,
}

/// A discovered row after `dedupeDiscoveredRows` (`MergedDiscoveredRow`). `row` keeps the row's
/// fields, which `mergeDiscoveredRow` fills in; `overflow` is the merged flag.
#[derive(Debug, Clone)]
struct MergedRow {
    id: String,
    is_default: bool,
    overflow: bool,
    row: DiscoveredModel,
}

/// `CatalogSynthesisContext`.
struct SynthesisContext {
    claude_code_version: Option<String>,
    has_explicit_overflow: bool,
    has_capability_metadata: bool,
    is_first_party: bool,
    is_unrestricted_first_party: bool,
    is_built_in_alias_fallback: bool,
    allow_first_party_manifest_enrichment: bool,
    fast_mode_blocked_by_env: bool,
    independent_ultracode: bool,
    max_version_by_family: HashMap<String, (f64, f64)>,
    deduped_ids: HashSet<String>,
    normalized_discovered_manifest_ids: HashSet<String>,
    catalog: ResolvedCatalog,
}

/// `BuiltDiscoveredModel`.
struct BuiltDiscoveredModel {
    definition: ModelDefinition,
    capabilities: Capabilities,
}

/// Port of `createCustomClaudeModelCapabilities` (models.ts).
fn create_custom_capabilities(model_id: &str) -> Capabilities {
    let (effort_levels, supports_thinking_disabled) = custom_model_thinking(Some(model_id));
    create_capabilities(CapabilityInput {
        effort_levels: Some(effort_levels.to_vec()),
        default_thinking_option_id: None,
        supports_thinking_disabled,
        supports_fast_mode: false,
        context_window_max_tokens: resolve_context_window(Some(model_id), None),
    })
}

/// Port of `resolveConfiguredClaudeModelWithCapabilities` (models.ts). A row that already has
/// thinking options keeps them; otherwise the options come from the capabilities.
fn resolve_configured_with_capabilities(
    model: &ModelDefinition,
    independent_ultracode: bool,
) -> (ModelDefinition, Capabilities) {
    let capabilities = match find_manifest_entry(Some(&model.id), false) {
        Some(entry) => capabilities_from_entry(entry, None),
        None => create_custom_capabilities(&model.id),
    };
    if model.thinking_options.is_some() {
        return (model.clone(), capabilities);
    }
    let mut resolved = model.clone();
    if let Some(options) = build_model_thinking_options(&capabilities, independent_ultracode) {
        resolved.thinking_options = Some(options);
    }
    (resolved, capabilities)
}

/// Port of `resolveConfiguredClaudeModel` (models.ts). Ultracode is a thinking option of the
/// catalog when any of its rows lists it; then the configured model does not add it on its own.
pub(crate) fn resolve_configured_model(
    model: &ModelDefinition,
    catalog_models: &[ModelDefinition],
) -> ModelDefinition {
    let ultracode_is_thinking_option = catalog_models.iter().any(|row| {
        row.thinking_options.as_ref().is_some_and(|options| {
            options
                .iter()
                .any(|option| option.id == ULTRACODE_THINKING_OPTION_ID)
        })
    });
    resolve_configured_with_capabilities(model, !ultracode_is_thinking_option).0
}

/// Port of `resolveClaudeContextWindow` (models.ts). A `[1m]` suffix is one million tokens;
/// otherwise the manifest entry's window, else `fallback_tokens`.
fn resolve_context_window(model_id: Option<&str>, fallback_tokens: Option<u64>) -> Option<u64> {
    let trimmed = js::trim(model_id.unwrap_or(""));
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.to_lowercase().ends_with("[1m]") {
        return Some(1_000_000);
    }
    find_manifest_entry(Some(trimmed), true)
        .and_then(|entry| entry.context_window_max_tokens)
        .or(fallback_tokens)
}

/// Port of `resolveDiscoveredClaudeCatalog` (models.ts). `None` when discovery has no models,
/// so the caller falls back to manifest and settings.
pub(crate) fn resolve_discovered_catalog(
    discovery: &DiscoveryResult,
    is_custom_gateway_env: bool,
    has_restricted_settings: bool,
) -> Option<ResolvedCatalog> {
    if discovery.models.is_empty() {
        return None;
    }
    let deduped = dedupe_discovered_rows(&discovery.models);
    if deduped.is_empty() {
        return None;
    }

    let mut ctx = create_synthesis_context(
        discovery,
        is_custom_gateway_env,
        has_restricted_settings,
        &deduped,
    );

    for row in &deduped {
        let manifest_entry = find_manifest_entry(Some(&row.id), !ctx.is_first_party);
        if let Some(entry) = manifest_entry {
            ctx.normalized_discovered_manifest_ids
                .insert(entry.id.to_string());
        }

        let BuiltDiscoveredModel {
            definition,
            capabilities,
        } = build_discovered_model_definition(row, manifest_entry, &ctx);
        let compat_aliases: &[&str] = match manifest_entry {
            Some(entry) if ctx.allow_first_party_manifest_enrichment => entry.aliases,
            _ => &[],
        };
        register_catalog_model(
            &mut ctx.catalog,
            definition,
            capabilities.clone(),
            compat_aliases,
            &ctx.deduped_ids,
        );

        if let Some(entry) = manifest_entry
            && ctx.allow_first_party_manifest_enrichment
        {
            append_first_party_one_million_sibling(&capabilities, entry, &mut ctx);
        }
    }

    if ctx.is_built_in_alias_fallback {
        append_built_in_alias_manifest_fallback(&mut ctx);
    }

    Some(ctx.catalog)
}

/// Port of `createSynthesisContext` (models.ts).
fn create_synthesis_context(
    discovery: &DiscoveryResult,
    is_custom_gateway_env: bool,
    has_restricted_settings: bool,
    deduped: &[MergedRow],
) -> SynthesisContext {
    let claude_code_version = discovery.claude_code_version.clone();
    let has_explicit_overflow = discovery.models.iter().any(|row| row.overflow.is_some());
    let has_capability_metadata = discovery.models.iter().any(carries_capability_metadata);
    let is_first_party = discovery.api_provider.as_deref() == Some("firstParty");
    let all_standard_first_party_ids = deduped
        .iter()
        .all(|row| is_standard_first_party_id(&row.id));
    let is_unrestricted_first_party = is_first_party
        && !is_custom_gateway_env
        && !has_restricted_settings
        && all_standard_first_party_ids;
    let is_built_in_alias_fallback = is_unrestricted_first_party
        && !has_explicit_overflow
        && is_built_in_alias_only_discovery(&discovery.models);
    let max_version_by_family = if has_explicit_overflow {
        HashMap::new()
    } else {
        compute_max_version_by_family(deduped.iter().map(|row| row.id.as_str()))
    };
    let fast_mode_blocked_by_env = discovery
        .fast_mode_disabled_reason
        .as_deref()
        .is_some_and(|reason| FAST_MODE_ENV_BLOCKED_REASONS.contains(&reason));

    SynthesisContext {
        independent_ultracode: supports_independent_ultracode(claude_code_version.as_deref()),
        claude_code_version,
        has_explicit_overflow,
        has_capability_metadata,
        is_first_party,
        is_unrestricted_first_party,
        is_built_in_alias_fallback,
        allow_first_party_manifest_enrichment: is_unrestricted_first_party
            && (has_explicit_overflow || is_built_in_alias_fallback),
        fast_mode_blocked_by_env,
        max_version_by_family,
        deduped_ids: deduped.iter().map(|row| row.id.clone()).collect(),
        normalized_discovered_manifest_ids: HashSet::new(),
        catalog: ResolvedCatalog::default(),
    }
}

/// Port of `buildDiscoveredModelDefinition` (models.ts).
fn build_discovered_model_definition(
    row: &MergedRow,
    manifest_entry: Option<&ManifestEntry>,
    ctx: &SynthesisContext,
) -> BuiltDiscoveredModel {
    let capabilities = create_capabilities(CapabilityInput {
        effort_levels: resolve_row_effort_levels(row, ctx.has_capability_metadata, manifest_entry),
        default_thinking_option_id: manifest_entry
            .and_then(|entry| entry.default_thinking_option_id),
        supports_thinking_disabled: resolve_row_supports_thinking_disabled(
            row,
            ctx.has_capability_metadata,
            ctx.is_unrestricted_first_party,
            manifest_entry,
        ),
        supports_fast_mode: resolve_row_supports_fast_mode(
            row,
            ctx.has_capability_metadata,
            ctx.fast_mode_blocked_by_env,
            ctx.is_unrestricted_first_party,
            manifest_entry,
        ),
        context_window_max_tokens: resolve_context_window(Some(&row.id), None),
    });
    let aliases = match manifest_entry {
        Some(entry) if ctx.is_unrestricted_first_party => {
            collect_first_party_aliases(&row.id, entry.id, entry.aliases, &ctx.deduped_ids)
        }
        _ => Vec::new(),
    };
    let description: &str = if row.row.description.is_empty() {
        manifest_entry.map_or("", |entry| entry.description)
    } else {
        &row.row.description
    };
    let definition = build_model_definition(ModelDefinitionInput {
        id: &row.id,
        label: &resolve_discovered_label(row),
        description: Some(description),
        aliases: &aliases,
        is_default: row.is_default,
        legacy: resolve_row_legacy_flag(row, ctx.has_explicit_overflow, &ctx.max_version_by_family),
        capabilities: &capabilities,
        independent_ultracode: ctx.independent_ultracode,
    });
    BuiltDiscoveredModel {
        definition,
        capabilities,
    }
}

/// Port of `appendFirstPartyOneMillionSibling` (models.ts): the `[1m]` row of a first-party
/// base model that discovery did not list, with the base's capabilities and a 1M window.
fn append_first_party_one_million_sibling(
    base_capabilities: &Capabilities,
    base_entry: &ManifestEntry,
    ctx: &mut SynthesisContext,
) {
    let Some(sibling) = manifest_one_million_sibling(base_entry.id) else {
        return;
    };
    if ctx.deduped_ids.contains(sibling.id)
        || ctx.catalog.capabilities_by_id.contains_key(sibling.id)
    {
        return;
    }
    let sibling_capabilities = Capabilities {
        context_window_max_tokens: Some(1_000_000),
        ..base_capabilities.clone()
    };
    let definition = build_model_definition(ModelDefinitionInput {
        id: sibling.id,
        label: sibling.label,
        description: Some(sibling.description),
        aliases: &[],
        is_default: false,
        legacy: true,
        capabilities: &sibling_capabilities,
        independent_ultracode: ctx.independent_ultracode,
    });
    register_catalog_model(
        &mut ctx.catalog,
        definition,
        sibling_capabilities,
        &[],
        &HashSet::new(),
    );
}

/// Port of `appendBuiltInAliasManifestFallback` (models.ts): the manifest rows the alias-only
/// discovery did not cover, marked legacy.
fn append_built_in_alias_manifest_fallback(ctx: &mut SynthesisContext) {
    for entry in manifest_entries(ctx.claude_code_version.as_deref()) {
        if ctx.catalog.capabilities_by_id.contains_key(entry.id)
            || ctx.normalized_discovered_manifest_ids.contains(entry.id)
            || is_newer_than_discovered_family(entry.id, &ctx.max_version_by_family)
        {
            continue;
        }
        let (definition, capabilities) = build_manifest_model_definition(
            entry,
            ctx.claude_code_version.as_deref(),
            false,
            true,
            Some(!ctx.fast_mode_blocked_by_env),
        );
        register_catalog_model(
            &mut ctx.catalog,
            definition,
            capabilities,
            entry.aliases,
            &ctx.deduped_ids,
        );
    }
}

/// Port of `resolveClaudeModelCapabilities` (models.ts). Configured models are not part of the
/// Rust catalog, so this has no configured-thinking step.
pub(crate) fn resolve_model_capabilities(
    model_id: Option<&str>,
    active: Option<&ResolvedCatalog>,
) -> Capabilities {
    resolve_reported_capabilities(model_id, active)
}

/// Port of `resolveReportedClaudeModelCapabilities` (models.ts).
fn resolve_reported_capabilities(
    model_id: Option<&str>,
    active: Option<&ResolvedCatalog>,
) -> Capabilities {
    let trimmed = js::trim(model_id.unwrap_or(""));
    if trimmed.is_empty() {
        return EMPTY_CAPABILITIES;
    }

    let models: &[ModelDefinition] = match active {
        Some(catalog) => &catalog.models,
        None => &[],
    };
    if let Some(catalog_model) = find_catalog_model(trimmed, models)
        && let Some(capabilities) =
            active.and_then(|catalog| catalog.capabilities_by_id.get(&catalog_model.id))
    {
        return Capabilities {
            context_window_max_tokens: resolve_context_window(
                Some(trimmed),
                capabilities.context_window_max_tokens,
            ),
            ..capabilities.clone()
        };
    }

    if let Some(entry) = find_manifest_entry(Some(trimmed), false) {
        return capabilities_from_entry(entry, None);
    }
    match find_manifest_entry(Some(trimmed), true) {
        None => create_custom_capabilities(trimmed),
        Some(runtime_entry) => Capabilities {
            effort_levels: None,
            fallback_thinking_option_id: None,
            supports_thinking_disabled: false,
            supports_fast_mode: false,
            supports_ultracode: supports_ultracode_effort(runtime_entry.effort_levels),
            context_window_max_tokens: resolve_context_window(
                Some(trimmed),
                runtime_entry.context_window_max_tokens,
            ),
        },
    }
}

/// Port of `resolveClaudeCatalogRuntimeModelId` (models.ts). A runtime id is matched to a
/// catalog row first, so Bedrock, Vertex, gateway and day-0 ids keep their exact spelling.
pub(crate) fn resolve_catalog_runtime_model_id(
    runtime_model: Option<&str>,
    catalog_models: &[ModelDefinition],
) -> Option<String> {
    let trimmed = js::trim(runtime_model.unwrap_or(""));
    if trimmed.is_empty() {
        return None;
    }
    match find_catalog_model(trimmed, catalog_models) {
        Some(model) => Some(model.id.clone()),
        None => normalize_runtime_model_id(Some(trimmed)),
    }
}

/// Port of `resolveClaudeFallbackCatalog` (models.ts), reading settings from `config_dir`.
pub(crate) fn resolve_fallback_catalog(
    config_dir: &Path,
    claude_code_version: Option<&str>,
) -> ResolvedCatalog {
    fallback_catalog_with_settings(claude_code_version, &read_settings_catalog_info(config_dir))
}

/// The body of `resolveClaudeFallbackCatalog` after the settings read.
fn fallback_catalog_with_settings(
    claude_code_version: Option<&str>,
    settings: &SettingsCatalogInfo,
) -> ResolvedCatalog {
    let mut catalog = resolve_manifest_catalog(claude_code_version);
    for model in &settings.models {
        match catalog
            .models
            .iter()
            .position(|candidate| candidate.id == model.id)
        {
            Some(index) => {
                // Only an unselectable compatibility row is re-enabled. TS spreads the settings
                // row over it (`{ ...existing, ...model, isSelectable: true }`), so the label and
                // description come from the settings row; `compat: None` is the selectable state.
                let existing = &mut catalog.models[index];
                if existing.compat.is_some() {
                    existing.label = model.label.clone();
                    existing.description = model.description.clone();
                    existing.compat = None;
                }
            }
            None => {
                let (resolved, capabilities) = resolve_configured_with_capabilities(
                    model,
                    supports_independent_ultracode(claude_code_version),
                );
                register_catalog_model(&mut catalog, resolved, capabilities, &[], &HashSet::new());
            }
        }
    }
    catalog
}

/// Port of `readClaudeSettingsCatalogInfo` (models.ts). A missing or unparsable file gives the
/// empty info. The file is decoded lossily, which is what Node's `utf8` read does too.
pub(crate) fn read_settings_catalog_info(config_dir: &Path) -> SettingsCatalogInfo {
    let Ok(bytes) = std::fs::read(config_dir.join("settings.json")) else {
        return SettingsCatalogInfo::default();
    };
    match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
        Ok(parsed) => settings_catalog_info_from_value(&parsed),
        Err(_) => SettingsCatalogInfo::default(),
    }
}

/// The part of `readClaudeSettingsCatalogInfo` after `JSON.parse`.
pub(crate) fn settings_catalog_info_from_value(parsed: &Value) -> SettingsCatalogInfo {
    let Some(settings) = parsed.as_object() else {
        return SettingsCatalogInfo::default();
    };
    let mut models = Vec::new();
    add_settings_model(&mut models, settings.get("model"), "model");

    let has_available_models = settings
        .get("availableModels")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let has_replaced_picker = settings
        .get("modelPicker")
        .and_then(Value::as_object)
        .and_then(|picker| picker.get("replaceBuiltInOptions"))
        .and_then(Value::as_bool)
        == Some(true);
    let has_restricted_model_picker = has_available_models
        || settings
            .get("enforceAvailableModels")
            .and_then(Value::as_bool)
            == Some(true)
        || has_replaced_picker;

    // A missing `env`, or one that is not an object, reads no env rows and no base URL.
    let Some(env) = settings.get("env").and_then(Value::as_object) else {
        return SettingsCatalogInfo {
            models,
            has_custom_base_url: false,
            has_restricted_model_picker,
        };
    };
    for key in SETTINGS_MODEL_ENV_KEYS {
        add_settings_model(&mut models, env.get(key), &format!("env.{key}"));
    }
    SettingsCatalogInfo {
        models,
        has_custom_base_url: is_custom_anthropic_base_url(
            env.get("ANTHROPIC_BASE_URL").and_then(Value::as_str),
        ),
        has_restricted_model_picker,
    }
}

/// Port of `isCustomAnthropicBaseUrl` (models.ts): any non-empty URL other than the first-party
/// API root.
pub(crate) fn is_custom_anthropic_base_url(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };
    let trimmed = js::trim(value);
    !trimmed.is_empty() && !FIRST_PARTY_API_BASE_URL.is_match(trimmed)
}

/// Port of `addSettingsModel` (models.ts). A settings row is the id, labelled with itself.
fn add_settings_model(
    models: &mut Vec<ModelDefinition>,
    value: Option<&Value>,
    settings_key: &str,
) {
    let Some(id) = value.and_then(Value::as_str).map(js::trim) else {
        return;
    };
    if id.is_empty() || models.iter().any(|model| model.id == id) {
        return;
    }
    models.push(ModelDefinition {
        id: id.to_string(),
        label: id.to_string(),
        description: Some(format!("From Claude settings.json {settings_key}")),
        aliases: Vec::new(),
        context_window_max_tokens: None,
        thinking_options: None,
        default_thinking_option_id: None,
        supports_fast_mode: false,
        is_default: false,
        legacy: false,
        compat: None,
    });
}

/// Port of `dedupeDiscoveredRows` (models.ts). The first `default` row names the default; with
/// none, the first merged row is the default.
fn dedupe_discovered_rows(rows: &[DiscoveredModel]) -> Vec<MergedRow> {
    let mut merged: Vec<MergedRow> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    let mut explicit_default_id: Option<String> = None;

    for row in rows {
        let id = js::trim(row.resolved_model.as_deref().unwrap_or(&row.value)).to_string();
        if id.is_empty() {
            continue;
        }
        let is_default_row = row.value == "default";
        if is_default_row && explicit_default_id.is_none() {
            explicit_default_id = Some(id.clone());
        }
        match index_by_id.entry(id.clone()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(merged.len());
                merged.push(MergedRow {
                    id,
                    is_default: is_default_row,
                    overflow: row.overflow == Some(true),
                    row: row.clone(),
                });
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                merge_discovered_row(&mut merged[*slot.get()], row, is_default_row);
            }
        }
    }

    if explicit_default_id.is_none()
        && let Some(first) = merged.first_mut()
    {
        first.is_default = true;
    }
    merged
}

/// Port of `mergeDiscoveredRow` (models.ts).
fn merge_discovered_row(existing: &mut MergedRow, row: &DiscoveredModel, is_default_row: bool) {
    if is_default_row {
        existing.is_default = true;
    }
    if row.overflow != Some(true) {
        existing.overflow = false;
    }
    if is_generic_display_name(&existing.row.display_name)
        && !is_generic_display_name(&row.display_name)
    {
        existing.row.display_name = row.display_name.clone();
        if !row.description.is_empty() {
            existing.row.description = row.description.clone();
        }
    } else if existing.row.description.is_empty() && !row.description.is_empty() {
        existing.row.description = row.description.clone();
    }
    fill_capability_metadata(&mut existing.row, row);
}

/// `DISCOVERED_CAPABILITY_KEYS`, as fields: each one the existing row lacks is taken from `row`.
fn fill_capability_metadata(existing: &mut DiscoveredModel, row: &DiscoveredModel) {
    if existing.supports_effort.is_none() {
        existing.supports_effort = row.supports_effort;
    }
    if existing.supported_effort_levels.is_none() {
        existing.supported_effort_levels = row.supported_effort_levels.clone();
    }
    if existing.supports_adaptive_thinking.is_none() {
        existing.supports_adaptive_thinking = row.supports_adaptive_thinking;
    }
    if existing.supports_fast_mode.is_none() {
        existing.supports_fast_mode = row.supports_fast_mode;
    }
    if existing.supports_auto_mode.is_none() {
        existing.supports_auto_mode = row.supports_auto_mode;
    }
    if existing.supports_thinking_off.is_none() {
        existing.supports_thinking_off = row.supports_thinking_off;
    }
}

/// Port of `rowCarriesCapabilityMetadata` (models.ts), over the six `DISCOVERED_CAPABILITY_KEYS`.
fn carries_capability_metadata(row: &DiscoveredModel) -> bool {
    row.supports_effort.is_some()
        || row.supported_effort_levels.is_some()
        || row.supports_adaptive_thinking.is_some()
        || row.supports_fast_mode.is_some()
        || row.supports_auto_mode.is_some()
        || row.supports_thinking_off.is_some()
}

/// Port of `isBuiltInAliasOnlyDiscovery` (models.ts). It reads the raw rows, duplicates included.
fn is_built_in_alias_only_discovery(rows: &[DiscoveredModel]) -> bool {
    if rows.is_empty() {
        return false;
    }
    let mut values: HashSet<&str> = HashSet::new();
    for row in rows {
        let is_standard_alias =
            row.value == "default" || MODEL_FAMILIES.contains(&row.value.as_str());
        if !is_standard_alias {
            return false;
        }
        values.insert(row.value.as_str());
    }
    // An unrestricted built-in alias response always advertises the three core families.
    values.contains("opus") && values.contains("sonnet") && values.contains("haiku")
}

/// Port of `isGenericDisplayName` (models.ts).
fn is_generic_display_name(display_name: &str) -> bool {
    let trimmed = js::trim(display_name);
    trimmed.is_empty()
        || GENERIC_DEFAULT_LABEL.is_match(trimmed)
        || GENERIC_BARE_FAMILY_LABEL.is_match(trimmed)
}

/// Port of `resolveDiscoveredLabel` (models.ts).
fn resolve_discovered_label(row: &MergedRow) -> String {
    if !is_generic_display_name(&row.row.display_name) {
        return row.row.display_name.clone();
    }
    format_model_label_from_id(&row.id).unwrap_or_else(|| {
        if row.row.display_name.is_empty() {
            row.id.clone()
        } else {
            row.row.display_name.clone()
        }
    })
}

/// Port of `computeMaxVersionByFamily` (models.ts): the highest `(major, minor)` per family.
fn compute_max_version_by_family<'a>(
    ids: impl Iterator<Item = &'a str>,
) -> HashMap<String, (f64, f64)> {
    let mut max_by_family: HashMap<String, (f64, f64)> = HashMap::new();
    for id in ids {
        let Some(parsed) = parse_family_version(id) else {
            continue;
        };
        let candidate = (parsed.major, parsed.minor.unwrap_or(0.0));
        let current = max_by_family.get(&parsed.family).copied();
        if current
            .is_none_or(|current| compare_family_version(candidate, current) == Ordering::Greater)
        {
            max_by_family.insert(parsed.family, candidate);
        }
    }
    max_by_family
}

/// Port of `compareFamilyVersion` (models.ts), as an ordering of `(major, minor)` pairs.
fn compare_family_version(left: (f64, f64), right: (f64, f64)) -> Ordering {
    let order = if left.0 != right.0 {
        left.0.partial_cmp(&right.0)
    } else {
        left.1.partial_cmp(&right.1)
    };
    order.unwrap_or(Ordering::Equal)
}

/// Port of `resolveRowLegacyFlag` (models.ts). With explicit overflow the row's own flag decides;
/// otherwise a row is legacy when a newer version of its family was discovered.
fn resolve_row_legacy_flag(
    row: &MergedRow,
    has_explicit_overflow: bool,
    max_version_by_family: &HashMap<String, (f64, f64)>,
) -> bool {
    if row.is_default {
        return false;
    }
    if has_explicit_overflow {
        return row.overflow;
    }
    let Some(parsed) = parse_family_version(&row.id) else {
        return false;
    };
    let Some(&max_version) = max_version_by_family.get(&parsed.family) else {
        return false;
    };
    compare_family_version((parsed.major, parsed.minor.unwrap_or(0.0)), max_version)
        == Ordering::Less
}

/// Port of `isNewerThanDiscoveredFamily` (models.ts).
fn is_newer_than_discovered_family(
    manifest_id: &str,
    discovered_max_by_family: &HashMap<String, (f64, f64)>,
) -> bool {
    let Some(parsed) = parse_family_version(manifest_id) else {
        return false;
    };
    let Some(&discovered_max) = discovered_max_by_family.get(&parsed.family) else {
        return false;
    };
    compare_family_version((parsed.major, parsed.minor.unwrap_or(0.0)), discovered_max)
        == Ordering::Greater
}

/// Port of `resolveRowEffortLevels` (models.ts).
fn resolve_row_effort_levels(
    row: &MergedRow,
    has_capability_metadata: bool,
    manifest_entry: Option<&ManifestEntry>,
) -> Option<Vec<Effort>> {
    if let Some(levels) = row
        .row
        .supported_effort_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        return Some(levels.clone());
    }
    if row.row.supports_effort == Some(false) {
        return None;
    }
    // Next to rows that report capabilities, reporting no levels means none for a listed model,
    // and for any row that reports on Thinking Off.
    if has_capability_metadata
        && (row.row.supports_thinking_off.is_some() || is_listed_model(Some(&row.id)))
    {
        return None;
    }
    match manifest_entry.and_then(|entry| entry.effort_levels) {
        Some(levels) => Some(levels.to_vec()),
        None => Some(custom_model_thinking(Some(&row.id)).0.to_vec()),
    }
}

/// Port of `resolveRowSupportsThinkingDisabled` (models.ts).
fn resolve_row_supports_thinking_disabled(
    row: &MergedRow,
    has_capability_metadata: bool,
    is_unrestricted_first_party: bool,
    manifest_entry: Option<&ManifestEntry>,
) -> bool {
    if let Some(supports) = row.row.supports_thinking_off {
        return supports;
    }
    // A row that reports its effort levels without Thinking Off does not take it.
    let reports_no_levels = row
        .row
        .supported_effort_levels
        .as_ref()
        .is_none_or(|levels| levels.is_empty());
    if reports_no_levels && custom_model_thinking(Some(&row.id)).1 {
        return true;
    }
    if !has_capability_metadata {
        return is_unrestricted_first_party
            && manifest_entry.is_some_and(|entry| entry.supports_thinking_disabled);
    }
    false
}

/// Port of `resolveRowSupportsFastMode` (models.ts).
fn resolve_row_supports_fast_mode(
    row: &MergedRow,
    has_capability_metadata: bool,
    fast_mode_blocked_by_env: bool,
    is_unrestricted_first_party: bool,
    manifest_entry: Option<&ManifestEntry>,
) -> bool {
    if fast_mode_blocked_by_env {
        return false;
    }
    if has_capability_metadata {
        return row.row.supports_fast_mode == Some(true);
    }
    is_unrestricted_first_party && manifest_entry.is_some_and(|entry| entry.supports_fast_mode)
}

/// Port of `collectFirstPartyAliases` (models.ts): the manifest's aliases and its id, minus the
/// row's own id and any id another row already has.
fn collect_first_party_aliases(
    row_id: &str,
    manifest_id: &str,
    manifest_aliases: &[&str],
    deduped_ids: &HashSet<String>,
) -> Vec<String> {
    let mut aliases: Vec<String> = Vec::new();
    for &alias in manifest_aliases {
        if alias != row_id && !deduped_ids.contains(alias) && !aliases.iter().any(|a| a == alias) {
            aliases.push(alias.to_string());
        }
    }
    if manifest_id != row_id
        && !deduped_ids.contains(manifest_id)
        && !aliases.iter().any(|a| a == manifest_id)
    {
        aliases.push(manifest_id.to_string());
    }
    aliases
}

/// Port of `findCatalogModel` (models.ts). Only first-party ids normalise to a manifest id here,
/// so a provider-prefixed gateway id never takes a first-party row's capabilities.
fn find_catalog_model<'a>(
    trimmed_model_id: &str,
    catalog_models: &'a [ModelDefinition],
) -> Option<&'a ModelDefinition> {
    if catalog_models.is_empty() {
        return None;
    }
    if let Some(exact) = catalog_models
        .iter()
        .find(|model| model.id == trimmed_model_id)
    {
        return Some(exact);
    }
    if let Some(by_alias) = catalog_models
        .iter()
        .find(|model| model.aliases.iter().any(|alias| alias == trimmed_model_id))
    {
        return Some(by_alias);
    }
    if let Some(undated) = strip_dated_first_party_suffix(trimmed_model_id)
        && let Some(by_undated) = catalog_models
            .iter()
            .find(|model| model.id == undated || model.aliases.contains(&undated))
    {
        return Some(by_undated);
    }
    let normalized = normalize_manifest_model_id(Some(trimmed_model_id))?;
    catalog_models
        .iter()
        .find(|model| model.id == normalized || model.aliases.contains(&normalized))
}

/// Port of `stripDatedFirstPartySuffix` (models.ts): `claude-x-20250101[1m]` becomes
/// `claude-x[1m]`.
fn strip_dated_first_party_suffix(model_id: &str) -> Option<String> {
    if !is_standard_first_party_id(model_id) {
        return None;
    }
    let captures = DATED_FIRST_PARTY_SUFFIX.captures(model_id)?;
    Some(format!(
        "{}{}",
        &captures[1],
        captures.get(2).map_or("", |suffix| suffix.as_str())
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Map, json};

    use super::super::discovery::parse_initialization_result;
    use super::super::manifest::model_definition_json;
    use super::*;

    // The golden JSON below was produced by running the TypeScript functions (models.ts and
    // model-manifest.ts) with node on the inputs each case carries. Keys with an undefined value
    // are absent, as JSON.stringify writes them. `isSelectable: true` is dropped from the goldens:
    // readers treat an absent value and `true` alike (`!== false`), and the Rust row is
    // selectable by having no `compat`.
    // Golden values from the TypeScript catalog (models.ts) run with node on the same inputs.
    const DISCOVERY_CASES: &str = r##"[{"name":"alias_only_fallback","raw":{"models":[{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Opus 5.5 for most work","supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"]},{"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet","description":"Sonnet for daily work","supportsEffort":true,"supportedEffortLevels":["low","medium","high","max"]},{"value":"haiku","resolvedModel":"claude-haiku-4-5","displayName":"Haiku","description":"","supportsEffort":false},{"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus","description":"","supportsThinkingOff":true}],"claude_code_version":"2.1.200","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-5-5","label":"Opus 5.5","description":"Opus 5.5 for most work","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"medium","isDefault":true},{"provider":"claude","id":"claude-sonnet-5-5","label":"Sonnet 5.5","description":"Sonnet for daily work","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"},{"provider":"claude","id":"claude-haiku-4-5","label":"Haiku 4.5","description":"Haiku 4.5 · Previous release","contextWindowMaxTokens":200000},{"provider":"claude","id":"claude-fable-5-1","label":"Fable 5.1","description":"Fable 5.1 · Previous release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-fable-5","label":"Fable 5","description":"Fable 5 · Previous release","aliases":["claude-fable-5[1m]"],"contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-fable-5[1m]","label":"Fable 5","description":"Fable 5 · Previous release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true,"isSelectable":false},{"provider":"claude","id":"claude-opus-4-8[1m]","label":"Opus 4.8 1M","description":"Opus 4.8 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-sonnet-5","label":"Sonnet 5","description":"Sonnet 5 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-sonnet-5[1m]","label":"Sonnet 5 1M","description":"Sonnet 5 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-opus-4-7[1m]","label":"Opus 4.7 1M","description":"Opus 4.7 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-7","label":"Opus 4.7","description":"Opus 4.7 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-6[1m]","label":"Opus 4.6 1M","description":"Opus 4.6 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-6","label":"Opus 4.6","description":"Opus 4.6 · Most capable for complex work","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-sonnet-4-6[1m]","label":"Sonnet 4.6 1M","description":"Sonnet 4.6 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-sonnet-4-6","label":"Sonnet 4.6","description":"Sonnet 4.6 · Best for everyday tasks","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true}],"capabilities":{"claude-opus-5-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-sonnet-5-5":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-haiku-4-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-fable-5-1":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-fable-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-fable-5[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-5[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-7[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-7":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-opus-4-6[1m]":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-opus-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-sonnet-4-6[1m]":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-sonnet-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["my-gw-model",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-future-9-0",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-haiku-4-5[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-sonnet-5-6[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5-1",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["default",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","claude-opus-4-8"],["my-gw-model",null],["claude-future-9-0",null],["claude-haiku-4-5[1m]","claude-haiku-4-5"],["claude-sonnet-5-6[1m]","claude-sonnet-5-6"],["claude-fable-5[1m]","claude-fable-5[1m]"],["claude-fable-5-1","claude-fable-5-1"],["default",null]],"configured":[["claude-haiku-5-5",{"provider":"claude","id":"claude-haiku-5-5","label":"claude-haiku-5-5","description":"From Claude settings.json env.ANTHROPIC_MODEL","thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}]}],["my-gw-model",{"provider":"claude","id":"my-gw-model","label":"my-gw-model","description":"From Claude settings.json env.ANTHROPIC_MODEL","thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}]}]]},{"name":"overflow_one_million","raw":{"models":[{"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default (recommended)","description":"","overflow":false,"supportsEffort":true,"supportedEffortLevels":["low","high","xhigh"]},{"value":"claude-opus-4-8","displayName":"Opus 4.8","description":"Previous Opus","overflow":true},{"value":"claude-fable-5","displayName":"Fable 5","description":"","overflow":true},{"value":"claude-sonnet-4-6","displayName":"Sonnet 4.6","description":"","overflow":true},{"value":"claude-sonnet-4-6","displayName":"Sonnet","description":"Merged description"}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-5-6","label":"Opus 5.6","description":"Opus 5.6 · Latest release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}}],"defaultThinkingOptionId":"high","isDefault":true},{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Previous Opus","contextWindowMaxTokens":200000,"legacy":true},{"provider":"claude","id":"claude-opus-4-8[1m]","label":"Opus 4.8 1M","description":"Opus 4.8 with 1M context window","contextWindowMaxTokens":1000000,"legacy":true},{"provider":"claude","id":"claude-fable-5","label":"Fable 5","description":"Fable 5 · Previous release","aliases":["claude-fable-5[1m]"],"contextWindowMaxTokens":1000000,"legacy":true},{"provider":"claude","id":"claude-fable-5[1m]","label":"Fable 5","description":"Fable 5 · Previous release","contextWindowMaxTokens":1000000,"legacy":true,"isSelectable":false},{"provider":"claude","id":"claude-sonnet-4-6","label":"Sonnet 4.6","description":"Merged description","contextWindowMaxTokens":200000},{"provider":"claude","id":"claude-sonnet-4-6[1m]","label":"Sonnet 4.6 1M","description":"Sonnet 4.6 with 1M context window","contextWindowMaxTokens":1000000,"legacy":true}],"capabilities":{"claude-opus-5-6":{"effortLevels":["low","high","xhigh"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-opus-4-8[1m]":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-fable-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-fable-5[1m]":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-sonnet-4-6":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-sonnet-4-6[1m]":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","high","xhigh"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","high","xhigh"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","high","xhigh"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["my-gw-model",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-future-9-0",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-haiku-4-5[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-5-6[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-fable-5-1",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["default",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","claude-opus-4-8"],["my-gw-model",null],["claude-future-9-0",null],["claude-haiku-4-5[1m]","claude-haiku-4-5"],["claude-sonnet-5-6[1m]","claude-sonnet-5-6"],["claude-fable-5[1m]","claude-fable-5[1m]"],["claude-fable-5-1","claude-fable-5-1"],["default",null]],"configured":[["my-gw-model",{"provider":"claude","id":"my-gw-model","label":"my-gw-model","description":"From Claude settings.json env.ANTHROPIC_MODEL","thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}]}],["claude-opus-5-6",{"provider":"claude","id":"claude-opus-5-6","label":"claude-opus-5-6","description":"From Claude settings.json env.ANTHROPIC_MODEL","thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}]}],["claude-haiku-4-5",{"provider":"claude","id":"claude-haiku-4-5","label":"claude-haiku-4-5","description":"From Claude settings.json env.ANTHROPIC_MODEL"}]]},{"name":"restricted_settings","raw":{"models":[{"value":"opus","resolvedModel":"claude-opus-4-8","displayName":"Opus 4.8","description":"Restricted"},{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"sonnet","description":""},{"value":"haiku","resolvedModel":"claude-haiku-4-5","displayName":"Haiku 4.5","description":""},{"value":"claude-opus-4-6","displayName":"","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":true,"expected":{"models":[{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Restricted","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","isDefault":true},{"provider":"claude","id":"claude-sonnet-5-6","label":"Sonnet 5.6","description":"Sonnet 5.6 · Best for everyday tasks","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"},{"provider":"claude","id":"claude-haiku-4-5","label":"Haiku 4.5","description":"Haiku 4.5 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high"},{"provider":"claude","id":"claude-opus-4-6","label":"Opus 4.6","description":"Opus 4.6 · Most capable for complex work","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true}],"capabilities":{"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-5-6":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-haiku-4-5":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-opus-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}}},"caps":[],"runtime":[],"configured":[]},{"name":"custom_gateway_alias_rows","raw":{"models":[{"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default","description":"","supportsFastMode":true,"supportsThinkingOff":false,"supportedEffortLevels":["low","medium","high","xhigh","max"]},{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"Sonnet","description":"","supportsFastMode":false},{"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku","description":""},{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":true,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-5-6","label":"Opus 5.6","description":"Opus 5.6 · Latest release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium","metadata":{"supportsFastMode":true},"isDefault":true},{"provider":"claude","id":"claude-sonnet-5-6","label":"Sonnet 5.6","description":"Sonnet 5.6 · Best for everyday tasks","contextWindowMaxTokens":1000000},{"provider":"claude","id":"claude-haiku-5-5","label":"Haiku 5.5","description":"Haiku 5.5 · Fastest for quick answers","contextWindowMaxTokens":1000000}],"capabilities":{"claude-opus-5-6":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-sonnet-5-6":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-haiku-5-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}}},"caps":[],"runtime":[],"configured":[]},{"name":"bedrock_prefixed_ids","raw":{"models":[{"value":"opus","resolvedModel":"us.anthropic.claude-opus-4-8-v1","displayName":"Default","description":""},{"value":"sonnet","resolvedModel":"global.anthropic.claude-sonnet-5-6-v1","displayName":"sonnet","description":""},{"value":"claude-opus-4-8[1m]","displayName":"Opus 4.8 (1M context)","description":"Long context"}],"claude_code_version":"2.1.357","account":{"apiProvider":"bedrock"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"us.anthropic.claude-opus-4-8-v1","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","isDefault":true},{"provider":"claude","id":"global.anthropic.claude-sonnet-5-6-v1","label":"Sonnet 5.6","description":"Sonnet 5.6 · Best for everyday tasks","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"},{"provider":"claude","id":"claude-opus-4-8[1m]","label":"Opus 4.8 (1M context)","description":"Long context","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high"}],"capabilities":{"us.anthropic.claude-opus-4-8-v1":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000},"global.anthropic.claude-sonnet-5-6-v1":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["my-gw-model",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-future-9-0",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-haiku-4-5[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-5-6[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5-1",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["default",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","us.anthropic.claude-opus-4-8-v1"],["my-gw-model",null],["claude-future-9-0",null],["claude-haiku-4-5[1m]","claude-haiku-4-5"],["claude-sonnet-5-6[1m]","claude-sonnet-5-6"],["claude-fable-5[1m]","claude-fable-5"],["claude-fable-5-1","claude-fable-5-1"],["default",null]],"configured":[]},{"name":"fast_mode_blocked_by_env","raw":{"models":[{"value":"opus","resolvedModel":"claude-opus-4-8","displayName":"Opus 4.8","description":"","supportsFastMode":true},{"value":"haiku","resolvedModel":"claude-haiku-4-5","displayName":"Haiku 4.5","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"},"fast_mode_disabled_reason":"disabled_by_env"},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"isDefault":true},{"provider":"claude","id":"claude-haiku-4-5","label":"Haiku 4.5","description":"Haiku 4.5 · Previous release","contextWindowMaxTokens":200000}],"capabilities":{"claude-opus-4-8":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-haiku-4-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}}},"caps":[],"runtime":[],"configured":[]},{"name":"unrestricted_manifest_flags","raw":{"models":[{"value":"opus","resolvedModel":"claude-opus-4-8","displayName":"Opus 4.8","description":""},{"value":"claude-fable-5-2","displayName":"Fable 5.2","description":""},{"value":"claude-haiku-5-5","displayName":"Haiku 5.5","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"isDefault":true},{"provider":"claude","id":"claude-fable-5-2","label":"Fable 5.2","description":"Fable 5.2 · Most powerful model","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium","metadata":{"supportsFastMode":true}},{"provider":"claude","id":"claude-haiku-5-5","label":"Haiku 5.5","description":"Haiku 5.5 · Fastest for quick answers","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"}],"capabilities":{"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-fable-5-2":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-haiku-5-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}}},"caps":[],"runtime":[],"configured":[]},{"name":"not_first_party_blocks_manifest_fast_mode","raw":{"models":[{"value":"opus","resolvedModel":"claude-opus-4-8","displayName":"Opus 4.8","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"},"fast_mode_disabled_reason":"not_first_party"},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","isDefault":true}],"capabilities":{"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}}},"caps":[],"runtime":[],"configured":[]},{"name":"unknown_models_and_metadata","raw":{"models":[{"value":"my-custom-model","displayName":"My Custom","description":"custom"},{"value":"claude-opus-5-6","displayName":"Opus","description":"","supportsEffort":false},{"value":"claude-sonnet-5-6","displayName":"Sonnet 5.6","description":"","supportedEffortLevels":["low","high"],"supportsThinkingOff":false},{"value":"claude-haiku-5-5","displayName":"Haiku","description":"","supportsEffort":true}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"my-custom-model","label":"My Custom","description":"custom","thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","isDefault":true},{"provider":"claude","id":"claude-opus-5-6","label":"Opus 5.6","description":"Opus 5.6 · Latest release","contextWindowMaxTokens":1000000},{"provider":"claude","id":"claude-sonnet-5-6","label":"Sonnet 5.6","description":"Sonnet 5.6 · Best for everyday tasks","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"high","label":"High","isDefault":true}],"defaultThinkingOptionId":"high"},{"provider":"claude","id":"claude-haiku-5-5","label":"Haiku 5.5","description":"Haiku 5.5 · Fastest for quick answers","contextWindowMaxTokens":1000000}],"capabilities":{"my-custom-model":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true},"claude-opus-5-6":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-sonnet-5-6":{"effortLevels":["low","high"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-haiku-5-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","claude-opus-4-8"]],"configured":[["my-gw-model",{"provider":"claude","id":"my-gw-model","label":"my-gw-model","description":"From Claude settings.json env.ANTHROPIC_MODEL","thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}]}]]},{"name":"label_edges","raw":{"models":[{"value":"x-a","resolvedModel":"claude-opus-5-6","displayName":"default (x)","description":""},{"value":"x-b","resolvedModel":"claude-haiku-4-5","displayName":"haiKu","description":""},{"value":"x-c","resolvedModel":"claude-fable-5","displayName":"Claude   Fable","description":""},{"value":"x-d","resolvedModel":"claude-sonnet-5-6","displayName":"  ","description":""},{"value":"x-e","resolvedModel":"claude-opus-4-8","displayName":"Opus","description":""},{"value":"x-f","resolvedModel":"claude-sonnet-4-6","displayName":"Sonnet 4.6","description":""},{"value":"x-g","resolvedModel":"claude-haiku-5-5","displayName":"default","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-5-6","label":"Opus 5.6","description":"Opus 5.6 · Latest release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium","isDefault":true},{"provider":"claude","id":"claude-haiku-4-5","label":"haiKu","description":"Haiku 4.5 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-fable-5","label":"Fable 5","description":"Fable 5 · Previous release","aliases":["claude-fable-5[1m]"],"contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high"},{"provider":"claude","id":"claude-sonnet-5-6","label":"Sonnet 5.6","description":"Sonnet 5.6 · Best for everyday tasks","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"},{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-sonnet-4-6","label":"Sonnet 4.6","description":"Sonnet 4.6 · Best for everyday tasks","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-haiku-5-5","label":"Haiku 5.5","description":"Haiku 5.5 · Fastest for quick answers","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","metadata":{"replacesThinkingOptionId":"ultracode"}},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"medium"}],"capabilities":{"claude-opus-5-6":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-haiku-4-5":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-fable-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-sonnet-5-6":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-haiku-5-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}}},"caps":[],"runtime":[],"configured":[]},{"name":"dedupe_merge","raw":{"models":[{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus","description":"","supportsEffort":true,"supportedEffortLevels":["low","high"]},{"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default (recommended)","description":"The default","supportsEffort":false,"supportsFastMode":true},{"value":"haiku","resolvedModel":"claude-haiku-5-5","displayName":"Haiku 5.5","description":"Fast"},{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"Sonnet","description":"","overflow":true,"supportsThinkingOff":true},{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"Sonnet 5.6","description":"Balanced","overflow":false,"supportedEffortLevels":["low","medium"],"supportsThinkingOff":false},{"value":"default","resolvedModel":"claude-haiku-5-5","displayName":"Default","description":""}],"claude_code_version":"2.1.357","account":{"apiProvider":"firstParty"}},"gateway":false,"restricted":false,"expected":{"models":[{"provider":"claude","id":"claude-opus-5-6","label":"Opus 5.6","description":"The default","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"high","label":"High","isDefault":true}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"isDefault":true},{"provider":"claude","id":"claude-haiku-5-5","label":"Haiku 5.5","description":"Fast","contextWindowMaxTokens":1000000,"isDefault":true},{"provider":"claude","id":"claude-sonnet-5-6","label":"Sonnet 5.6","description":"Balanced","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true}],"defaultThinkingOptionId":"medium"}],"capabilities":{"claude-opus-5-6":{"effortLevels":["low","high"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-haiku-5-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-sonnet-5-6":{"effortLevels":["low","medium"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","high"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","high"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","high"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"]],"configured":[]},{"name":"no_models","raw":{"models":[]},"gateway":false,"restricted":false,"expected":null,"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"]],"configured":[]}]"##;

    const NO_CATALOG_CASE: &str = r##"{"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["my-gw-model",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-future-9-0",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}],["claude-haiku-4-5[1m]",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-5-6[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-fable-5-1",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["default",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","claude-opus-4-8"],["my-gw-model",null],["claude-future-9-0",null],["claude-haiku-4-5[1m]","claude-haiku-4-5"],["claude-sonnet-5-6[1m]","claude-sonnet-5-6"],["claude-fable-5[1m]","claude-fable-5"],["claude-fable-5-1","claude-fable-5-1"],["default",null]]}"##;

    const SETTINGS_CASES: &str = r##"[{"name":"array_root","fixture":[1,2],"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"full","fixture":{"model":" claude-opus-5-6 ","availableModels":["a"],"enforceAvailableModels":false,"env":{"ANTHROPIC_MODEL":"my-gw-model","ANTHROPIC_SMALL_FAST_MODEL":"claude-haiku-5-5","ANTHROPIC_DEFAULT_FABLE_MODEL":"fable-x","ANTHROPIC_DEFAULT_OPUS_MODEL":"my-gw-model","ANTHROPIC_DEFAULT_SONNET_MODEL":42,"ANTHROPIC_DEFAULT_HAIKU_MODEL":"   ","ANTHROPIC_BASE_URL":"https://gw.example.com/v1"}},"expected":{"models":[{"provider":"claude","id":"claude-opus-5-6","label":"claude-opus-5-6","description":"From Claude settings.json model"},{"provider":"claude","id":"my-gw-model","label":"my-gw-model","description":"From Claude settings.json env.ANTHROPIC_MODEL"},{"provider":"claude","id":"claude-haiku-5-5","label":"claude-haiku-5-5","description":"From Claude settings.json env.ANTHROPIC_SMALL_FAST_MODEL"},{"provider":"claude","id":"fable-x","label":"fable-x","description":"From Claude settings.json env.ANTHROPIC_DEFAULT_FABLE_MODEL"}],"hasCustomBaseUrl":true,"hasRestrictedModelPicker":true}},{"name":"env_not_object","fixture":{"model":"x-model","env":"nope"},"expected":{"models":[{"provider":"claude","id":"x-model","label":"x-model","description":"From Claude settings.json model"}],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"env_null_replaced_picker","fixture":{"modelPicker":{"replaceBuiltInOptions":true},"env":null},"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":true}},{"name":"first_party_base_url_upper","fixture":{"env":{"ANTHROPIC_BASE_URL":"HTTPS://API.ANTHROPIC.COM/","ANTHROPIC_MODEL":"  claude-sonnet-5-6  "}},"expected":{"models":[{"provider":"claude","id":"claude-sonnet-5-6","label":"claude-sonnet-5-6","description":"From Claude settings.json env.ANTHROPIC_MODEL"}],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"string_flags_not_restricting","fixture":{"enforceAvailableModels":"true","availableModels":"x","modelPicker":{"replaceBuiltInOptions":"true"}},"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"enforce_empty_available","fixture":{"enforceAvailableModels":true,"availableModels":[]},"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":true}},{"name":"dedupe_and_blank","fixture":{"model":"same","env":{"ANTHROPIC_MODEL":"same","ANTHROPIC_SMALL_FAST_MODEL":"","ANTHROPIC_DEFAULT_FABLE_MODEL":"fable-x"}},"expected":{"models":[{"provider":"claude","id":"same","label":"same","description":"From Claude settings.json model"},{"provider":"claude","id":"fable-x","label":"fable-x","description":"From Claude settings.json env.ANTHROPIC_DEFAULT_FABLE_MODEL"}],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"non_string_values","fixture":{"model":5,"env":{"ANTHROPIC_MODEL":["x"]}},"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"first_party_base_url_no_slash","fixture":{"env":{"ANTHROPIC_BASE_URL":"https://api.anthropic.com"}},"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"invalid_json","fixture":null,"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}},{"name":"missing_dir","fixture":null,"expected":{"models":[],"hasCustomBaseUrl":false,"hasRestrictedModelPicker":false}}]"##;

    const FALLBACK_CASES: &str = r##"[{"name":"override_and_custom_2_1_200","version":"2.1.200","settings":{"model":"claude-opus-5-6","env":{"ANTHROPIC_DEFAULT_OPUS_MODEL":"claude-opus-4-8[1m]","ANTHROPIC_DEFAULT_SONNET_MODEL":"my-gw-model","ANTHROPIC_DEFAULT_HAIKU_MODEL":"claude-haiku-4-5","ANTHROPIC_MODEL":"claude-fable-5[1m]","ANTHROPIC_DEFAULT_FABLE_MODEL":"claude-sonnet-5-6[1m]"}},"expected":{"models":[{"provider":"claude","id":"claude-fable-5-1","label":"Fable 5.1","description":"Fable 5.1 · Previous release","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-fable-5","label":"Fable 5","description":"Fable 5 · Previous release","aliases":["claude-fable-5[1m]"],"contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-fable-5[1m]","label":"claude-fable-5[1m]","description":"From Claude settings.json env.ANTHROPIC_MODEL","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-opus-4-8[1m]","label":"Opus 4.8 1M","description":"Opus 4.8 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-8","label":"Opus 4.8","description":"Opus 4.8 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"isDefault":true},{"provider":"claude","id":"claude-sonnet-5","label":"Sonnet 5","description":"Sonnet 5 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-sonnet-5[1m]","label":"Sonnet 5 1M","description":"Sonnet 5 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-opus-4-7[1m]","label":"Opus 4.7 1M","description":"Opus 4.7 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-7","label":"Opus 4.7","description":"Opus 4.7 · Previous release","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-6[1m]","label":"Opus 4.6 1M","description":"Opus 4.6 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-opus-4-6","label":"Opus 4.6","description":"Opus 4.6 · Most capable for complex work","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","metadata":{"supportsFastMode":true},"legacy":true},{"provider":"claude","id":"claude-sonnet-4-6[1m]","label":"Sonnet 4.6 1M","description":"Sonnet 4.6 with 1M context window","contextWindowMaxTokens":1000000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-sonnet-4-6","label":"Sonnet 4.6","description":"Sonnet 4.6 · Best for everyday tasks","contextWindowMaxTokens":200000,"thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"max","label":"Max"}],"defaultThinkingOptionId":"high","legacy":true},{"provider":"claude","id":"claude-haiku-4-5","label":"Haiku 4.5","description":"Haiku 4.5 · Previous release","contextWindowMaxTokens":200000,"legacy":true},{"provider":"claude","id":"claude-opus-5-6","label":"claude-opus-5-6","description":"From Claude settings.json model","thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}]},{"provider":"claude","id":"claude-sonnet-5-6[1m]","label":"claude-sonnet-5-6[1m]","description":"From Claude settings.json env.ANTHROPIC_DEFAULT_FABLE_MODEL","thinkingOptions":[{"id":"low","label":"Low"},{"id":"medium","label":"Medium","isDefault":true},{"id":"high","label":"High"},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}]},{"provider":"claude","id":"my-gw-model","label":"my-gw-model","description":"From Claude settings.json env.ANTHROPIC_DEFAULT_SONNET_MODEL","thinkingOptions":[{"id":"off","label":"Off"},{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","isDefault":true},{"id":"xhigh","label":"Extra High"},{"id":"max","label":"Max"},{"id":"ultracode","label":"Ultra Code"}]}],"capabilities":{"claude-fable-5-1":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-fable-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-fable-5[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-8":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-5":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-sonnet-5[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-7[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-opus-4-7":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000},"claude-opus-4-6[1m]":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-opus-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-sonnet-4-6[1m]":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000},"claude-sonnet-4-6":{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-haiku-4-5":{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000},"claude-opus-5-6":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"claude-sonnet-5-6[1m]":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000},"my-gw-model":{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":true}}},"caps":[[null,{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["   ",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":false}],["claude-opus-5-6",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-5-6-20260101[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"medium","supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["claude-opus-4-8[1m]",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":1000000}],["Claude-Opus-4-8",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":200000}],["claude-sonnet-4-6-20250101[1m]",{"effortLevels":["low","medium","high","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":false,"supportsUltracode":false,"contextWindowMaxTokens":1000000}],["claude-opus-4-8-20260101",{"effortLevels":["low","medium","high","xhigh","max"],"fallbackThinkingOptionId":"high","supportsThinkingDisabled":true,"supportsFastMode":true,"supportsUltracode":true,"contextWindowMaxTokens":200000}],["us.anthropic.claude-opus-4-8-v1",{"supportsThinkingDisabled":false,"supportsFastMode":false,"supportsUltracode":true,"contextWindowMaxTokens":200000}]],"runtime":[[null,null],["",null],["   ",null],["claude-opus-5-6","claude-opus-5-6"],["claude-opus-5-6-20260101","claude-opus-5-6"],["claude-opus-5-6-20260101[1m]","claude-opus-5-6"],["claude-opus-4-8[1m]","claude-opus-4-8[1m]"],["Claude-Opus-4-8","claude-opus-4-8"],["claude-sonnet-4-6","claude-sonnet-4-6"],["claude-sonnet-4-6-20250101[1m]","claude-sonnet-4-6[1m]"],["claude-opus-4-8-20260101","claude-opus-4-8"],["us.anthropic.claude-opus-4-8-v1","claude-opus-4-8"]]}]"##;

    const BASE_URL_CASES: &str = r##"[[null,false],[5,false],["",false],["   ",false],["https://api.anthropic.com/",false],["https://API.anthropic.com",false],["https://api.anthropic.com/x",true],["http://api.anthropic.com",true],[" https://api.anthropic.com ",false],["https://api.anthropic.com/v1",true],["https://api.anthropic.com//",true]]"##;

    fn cases(text: &str) -> Vec<Value> {
        match serde_json::from_str::<Value>(text).expect("golden JSON") {
            Value::Array(items) => items,
            other => panic!("golden is not an array: {other}"),
        }
    }

    fn golden_object(text: &str) -> Value {
        serde_json::from_str(text).expect("golden JSON")
    }

    /// Golden `[input, expected]` pairs; a `null` input is `None`.
    fn pairs(value: &Value) -> Vec<(Option<&str>, Value)> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|pair| (pair[0].as_str(), pair[1].clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A catalog row as `JSON.stringify` writes it, from `model_definition_json`.
    fn wire_model(model: &ModelDefinition) -> Value {
        let mut value = model_definition_json(model);
        if let Value::Object(fields) = &mut value {
            fields.retain(|_, field| *field != json!({"$undefined": true}));
        }
        value
    }

    fn capabilities_json(capabilities: &Capabilities) -> Value {
        let mut out = Map::new();
        if let Some(levels) = &capabilities.effort_levels {
            let levels: Vec<&str> = levels.iter().map(|level| level.as_str()).collect();
            out.insert("effortLevels".into(), json!(levels));
        }
        if let Some(fallback) = capabilities.fallback_thinking_option_id {
            out.insert("fallbackThinkingOptionId".into(), json!(fallback.as_str()));
        }
        out.insert(
            "supportsThinkingDisabled".into(),
            json!(capabilities.supports_thinking_disabled),
        );
        out.insert(
            "supportsFastMode".into(),
            json!(capabilities.supports_fast_mode),
        );
        out.insert(
            "supportsUltracode".into(),
            json!(capabilities.supports_ultracode),
        );
        if let Some(tokens) = capabilities.context_window_max_tokens {
            out.insert("contextWindowMaxTokens".into(), json!(tokens));
        }
        Value::Object(out)
    }

    fn catalog_json(catalog: &ResolvedCatalog) -> Value {
        let capabilities: Map<String, Value> = catalog
            .capabilities_by_id
            .iter()
            .map(|(id, capabilities)| (id.clone(), capabilities_json(capabilities)))
            .collect();
        json!({
            "models": catalog.models.iter().map(wire_model).collect::<Vec<_>>(),
            "capabilities": capabilities,
        })
    }

    fn settings_info_json(info: &SettingsCatalogInfo) -> Value {
        json!({
            "models": info.models.iter().map(wire_model).collect::<Vec<_>>(),
            "hasCustomBaseUrl": info.has_custom_base_url,
            "hasRestrictedModelPicker": info.has_restricted_model_picker,
        })
    }

    fn models_of(catalog: Option<&ResolvedCatalog>) -> &[ModelDefinition] {
        match catalog {
            Some(catalog) => &catalog.models,
            None => &[],
        }
    }

    /// A settings-derived row for `resolveConfiguredClaudeModel`, as `addSettingsModel` builds it.
    fn configured_model(id: &str) -> ModelDefinition {
        ModelDefinition {
            id: id.into(),
            label: id.into(),
            description: Some("From Claude settings.json env.ANTHROPIC_MODEL".into()),
            aliases: Vec::new(),
            context_window_max_tokens: None,
            thinking_options: None,
            default_thinking_option_id: None,
            supports_fast_mode: false,
            is_default: false,
            legacy: false,
            compat: None,
        }
    }

    /// Port check: `resolveDiscoveredClaudeCatalog` and the capability and runtime lookups over its
    /// catalog, for every discovery case (overflow, alias-only, restricted settings, custom
    /// gateway, Bedrock ids, fast-mode env block, unknown models, label edges, duplicate merge).
    #[test]
    fn discovered_catalogs_match_typescript() {
        for case in cases(DISCOVERY_CASES) {
            let name = case["name"].as_str().expect("case name");
            let discovery = parse_initialization_result(&case["raw"]);
            let catalog = resolve_discovered_catalog(
                &discovery,
                case["gateway"] == true,
                case["restricted"] == true,
            );
            assert_eq!(
                catalog.as_ref().map_or(Value::Null, catalog_json),
                case["expected"],
                "{name}: catalog"
            );
            let models = models_of(catalog.as_ref());
            for (query, expected) in pairs(&case["caps"]) {
                let got = capabilities_json(&resolve_model_capabilities(query, catalog.as_ref()));
                assert_eq!(got, expected, "{name}: capabilities of {query:?}");
            }
            for (query, expected) in pairs(&case["runtime"]) {
                let got = json!(resolve_catalog_runtime_model_id(query, models));
                assert_eq!(got, expected, "{name}: runtime id of {query:?}");
            }
            for (id, expected) in pairs(&case["configured"]) {
                let id = id.expect("configured id");
                let got = wire_model(&resolve_configured_model(&configured_model(id), models));
                assert_eq!(got, expected, "{name}: configured {id}");
            }
        }
    }

    /// Port check: the capability and runtime lookups with no catalog at all, before discovery.
    #[test]
    fn queries_without_a_catalog_match_typescript() {
        let case = golden_object(NO_CATALOG_CASE);
        for (query, expected) in pairs(&case["caps"]) {
            let got = capabilities_json(&resolve_model_capabilities(query, None));
            assert_eq!(got, expected, "capabilities of {query:?} without a catalog");
        }
        for (query, expected) in pairs(&case["runtime"]) {
            let got = json!(resolve_catalog_runtime_model_id(query, &[]));
            assert_eq!(got, expected, "runtime id of {query:?} without a catalog");
        }
    }

    /// Port check: `readClaudeSettingsCatalogInfo` on each settings fixture, as parsed JSON.
    #[test]
    fn settings_info_matches_typescript() {
        for case in cases(SETTINGS_CASES) {
            let name = case["name"].as_str().expect("case name");
            let info = settings_catalog_info_from_value(&case["fixture"]);
            assert_eq!(settings_info_json(&info), case["expected"], "{name}");
        }
    }

    /// Port check: `resolveClaudeFallbackCatalog` over the manifest and parsed settings.
    #[test]
    fn fallback_catalog_matches_typescript() {
        for case in cases(FALLBACK_CASES) {
            let name = case["name"].as_str().expect("case name");
            let settings = settings_catalog_info_from_value(&case["settings"]);
            let catalog = fallback_catalog_with_settings(case["version"].as_str(), &settings);
            assert_eq!(catalog_json(&catalog), case["expected"], "{name}: catalog");
            for (query, expected) in pairs(&case["caps"]) {
                let got = capabilities_json(&resolve_model_capabilities(query, Some(&catalog)));
                assert_eq!(got, expected, "{name}: capabilities of {query:?}");
            }
            for (query, expected) in pairs(&case["runtime"]) {
                let got = json!(resolve_catalog_runtime_model_id(query, &catalog.models));
                assert_eq!(got, expected, "{name}: runtime id of {query:?}");
            }
        }
    }

    /// Port check: `isCustomAnthropicBaseUrl`.
    #[test]
    fn custom_base_url_matches_typescript() {
        for pair in cases(BASE_URL_CASES) {
            let got = is_custom_anthropic_base_url(pair[0].as_str());
            assert_eq!(got, pair[1] == true, "base url {}", pair[0]);
        }
    }

    /// The file half of `readClaudeSettingsCatalogInfo`: a missing file and an invalid file both
    /// read as empty, and a real file reads as its fixture. `resolve_fallback_catalog` reads the
    /// same file, so it is checked against the same fallback golden.
    #[test]
    fn settings_are_read_from_the_config_dir() {
        let dir = std::env::temp_dir().join(format!("paseo-claude-models-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp config dir");
        let named = |list: &str, name: &str| {
            cases(list)
                .into_iter()
                .find(|case| case["name"] == name)
                .unwrap_or_else(|| panic!("no golden case {name}"))
        };

        let missing = named(SETTINGS_CASES, "missing_dir");
        let got = settings_info_json(&read_settings_catalog_info(&dir));
        assert_eq!(got, missing["expected"], "no settings.json");

        fs::write(dir.join("settings.json"), "{ nope").expect("write settings");
        let invalid = named(SETTINGS_CASES, "invalid_json");
        let got = settings_info_json(&read_settings_catalog_info(&dir));
        assert_eq!(got, invalid["expected"], "invalid settings.json");

        let full = named(SETTINGS_CASES, "full");
        fs::write(dir.join("settings.json"), full["fixture"].to_string()).expect("write settings");
        let got = settings_info_json(&read_settings_catalog_info(&dir));
        assert_eq!(got, full["expected"], "settings.json fixture");

        let fallback = named(FALLBACK_CASES, "override_and_custom_2_1_200");
        fs::write(dir.join("settings.json"), fallback["settings"].to_string())
            .expect("write settings");
        let catalog = resolve_fallback_catalog(&dir, fallback["version"].as_str());
        assert_eq!(
            catalog_json(&catalog),
            fallback["expected"],
            "fallback from disk"
        );

        fs::remove_dir_all(&dir).expect("remove temp config dir");
    }

    /// A row whose resolved id trims to nothing is skipped (TS: null). Discovery drops a row with
    /// no `value`, so this builds the row directly.
    #[test]
    fn rows_without_an_id_leave_no_catalog() {
        let discovery = DiscoveryResult {
            models: vec![DiscoveredModel {
                value: "default".into(),
                resolved_model: Some(" ".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(resolve_discovered_catalog(&discovery, false, false).is_none());
    }
}
