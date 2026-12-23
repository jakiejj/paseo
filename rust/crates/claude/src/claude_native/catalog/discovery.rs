//! Port of the parsing half of `packages/server/src/server/agent/providers/claude/model-discovery.ts`:
//! the catalog metadata Claude Code reports in its `initialize` response. The process that
//! asks for it lives in `catalog.rs`. Pure: no `crate::` imports.

use serde_json::Value;

use super::js;
use super::manifest::Effort;

/// `DiscoveredClaudeModel`: one row of Claude Code's model list.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct DiscoveredModel {
    pub value: String,
    pub resolved_model: Option<String>,
    pub display_name: String,
    pub description: String,
    /// Untyped runtime field: Claude Code's previous-release overflow rows.
    pub overflow: Option<bool>,
    pub supports_effort: Option<bool>,
    pub supported_effort_levels: Option<Vec<Effort>>,
    pub supports_adaptive_thinking: Option<bool>,
    pub supports_fast_mode: Option<bool>,
    pub supports_auto_mode: Option<bool>,
    /// Untyped runtime field: whether thinking can be disabled.
    pub supports_thinking_off: Option<bool>,
}

/// `ClaudeDiscoveryResult`.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct DiscoveryResult {
    pub models: Vec<DiscoveredModel>,
    pub claude_code_version: Option<String>,
    pub api_provider: Option<String>,
    pub fast_mode_disabled_reason: Option<String>,
}

/// `parseClaudeInitializationResult`: validates Claude Code's `initializationResult()`
/// payload. Anything that is not an object yields no models.
pub(crate) fn parse_initialization_result(raw: &Value) -> DiscoveryResult {
    let Some(raw) = raw.as_object() else {
        return DiscoveryResult::default();
    };
    let models = raw
        .get("models")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(parse_model_row).collect())
        .unwrap_or_default();
    DiscoveryResult {
        models,
        claude_code_version: read_trimmed_string(raw.get("claude_code_version")),
        api_provider: raw
            .get("account")
            .and_then(Value::as_object)
            .and_then(|account| read_trimmed_string(account.get("apiProvider"))),
        fast_mode_disabled_reason: read_trimmed_string(raw.get("fast_mode_disabled_reason")),
    }
}

/// `parseDiscoveredModelRow`. A row without a `value` is dropped.
fn parse_model_row(raw: &Value) -> Option<DiscoveredModel> {
    let raw = raw.as_object()?;
    let value = read_trimmed_string(raw.get("value"))?;
    let display_name = raw
        .get("displayName")
        .and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or_default();
    let description = raw
        .get("description")
        .and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or_default();
    let boolean = |key: &str| raw.get(key).and_then(Value::as_bool);
    // Levels that are not effort levels are dropped; an empty list is no list.
    let supported_effort_levels = raw
        .get("supportedEffortLevels")
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(|level| level.as_str().and_then(Effort::parse))
                .collect::<Vec<_>>()
        })
        .filter(|levels| !levels.is_empty());
    Some(DiscoveredModel {
        value,
        resolved_model: read_trimmed_string(raw.get("resolvedModel")),
        display_name: display_name.to_string(),
        description: description.to_string(),
        overflow: boolean("overflow"),
        supports_effort: boolean("supportsEffort"),
        supported_effort_levels,
        supports_adaptive_thinking: boolean("supportsAdaptiveThinking"),
        supports_fast_mode: boolean("supportsFastMode"),
        supports_auto_mode: boolean("supportsAutoMode"),
        supports_thinking_off: boolean("supportsThinkingOff"),
    })
}

/// `readTrimmedString`: a string, trimmed, that is not empty.
fn read_trimmed_string(value: Option<&Value>) -> Option<String> {
    let trimmed = js::trim(value?.as_str()?);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn non_object_payload_has_no_models() {
        assert_eq!(
            parse_initialization_result(&json!(null)),
            DiscoveryResult::default()
        );
        assert_eq!(
            parse_initialization_result(&json!([1])),
            DiscoveryResult::default()
        );
    }

    #[test]
    fn rows_are_trimmed_and_typed_fields_kept_only_when_valid() {
        let result = parse_initialization_result(&json!({
            "claude_code_version": " 2.1.357 ",
            "account": {"apiProvider": "firstParty"},
            "fast_mode_disabled_reason": "  ",
            "models": [
                {"value": " opus ", "resolvedModel": "claude-opus-5-6", "displayName": " Opus ",
                 "description": "\u{FEFF}d\u{FEFF}", "overflow": true, "supportsEffort": "yes",
                 "supportedEffortLevels": ["low", "bogus", "xhigh"], "supportsThinkingOff": false},
                {"value": "  "},
                "not a row",
                {"displayName": "no value"},
                {"value": "haiku", "supportedEffortLevels": ["bogus"]}
            ]
        }));
        assert_eq!(result.claude_code_version.as_deref(), Some("2.1.357"));
        assert_eq!(result.api_provider.as_deref(), Some("firstParty"));
        assert_eq!(result.fast_mode_disabled_reason, None);
        assert_eq!(result.models.len(), 2);
        let opus = &result.models[0];
        assert_eq!(opus.value, "opus");
        assert_eq!(opus.resolved_model.as_deref(), Some("claude-opus-5-6"));
        assert_eq!(opus.display_name, "Opus");
        assert_eq!(opus.description, "d");
        assert_eq!(opus.overflow, Some(true));
        assert_eq!(opus.supports_effort, None);
        assert_eq!(
            opus.supported_effort_levels,
            Some(vec![Effort::Low, Effort::XHigh])
        );
        assert_eq!(opus.supports_thinking_off, Some(false));
        let haiku = &result.models[1];
        assert_eq!(haiku.supported_effort_levels, None);
        assert_eq!(haiku.display_name, "");
    }
}
