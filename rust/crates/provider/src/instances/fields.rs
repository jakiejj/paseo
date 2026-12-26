//! The settings form a provider declares, and which of its fields are visible. A port of the field
//! half of `packages/protocol/src/provider-config.ts` and of `internal/fields.ts`.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Directory,
    Text,
    Secret,
    Toggle,
    Select,
}

/// A field is shown only while the setting at `key` equals `equals` (any member of an array).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FieldVisibility {
    pub key: String,
    pub equals: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One setting a provider instance exposes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigField {
    #[serde(rename = "type")]
    pub kind: FieldKind,
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<FieldVisibility>,
    /// `text`, `secret` and `directory` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// `text` and `secret` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// What an unset field stands at: a boolean for `toggle`, an option's value for `select`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// `select` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<FieldOption>>,
}

impl ConfigField {
    pub fn new(kind: FieldKind, key: &str, label: &str) -> Self {
        Self {
            kind,
            key: key.into(),
            label: label.into(),
            description: None,
            visible_when: None,
            required: None,
            placeholder: None,
            default: None,
            options: None,
        }
    }

    pub fn describe(mut self, description: &str) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn visible_when(mut self, key: &str, equals: impl Into<Value>) -> Self {
        self.visible_when = Some(FieldVisibility {
            key: key.into(),
            equals: equals.into(),
        });
        self
    }

    pub fn required(mut self) -> Self {
        self.required = Some(true);
        self
    }

    pub fn default_value(mut self, value: impl Into<Value>) -> Self {
        self.default = Some(value.into());
        self
    }

    pub fn options(mut self, options: &[(&str, &str)]) -> Self {
        self.options = Some(
            options
                .iter()
                .map(|(value, label)| FieldOption {
                    value: (*value).into(),
                    label: (*label).into(),
                    description: None,
                })
                .collect(),
        );
        self
    }
}

/// What a client needs to render an instance's settings form. Carries no secret value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SettingsSnapshot {
    pub fields: Vec<ConfigField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_dir_path: Option<String>,
    /// Current non-secret values, keyed by field.
    pub values: Map<String, Value>,
    /// Whether each `secret` field has a stored value.
    pub secret_status: BTreeMap<String, bool>,
}

/// Saved values safe to show in provider settings. Defaults are applied separately.
pub fn public_settings(fields: &[ConfigField], stored: &Map<String, Value>) -> Map<String, Value> {
    let secret = |key: &str| {
        fields
            .iter()
            .any(|f| f.key == key && f.kind == FieldKind::Secret)
    };
    stored
        .iter()
        .filter(|(key, _)| fields.iter().any(|f| f.key == **key) && !secret(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// What each setting stands at: the stored value, else the field's declared default, else absent.
pub fn effective_settings(
    fields: &[ConfigField],
    settings: &Map<String, Value>,
) -> Map<String, Value> {
    let mut values: Map<String, Value> = fields
        .iter()
        .filter_map(|f| Some((f.key.clone(), f.default.clone()?)))
        .collect();
    values.extend(settings.clone());
    values
}

/// Structural equality with JavaScript's numbers: `1` and `1.0` are the same value.
fn equal_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal_json(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| equal_json(a, b)))
        }
        _ => a == b,
    }
}

/// The fields a form shows for these settings: those whose `visible_when` condition holds against
/// the effective values.
pub fn visible_fields<'a>(
    fields: &'a [ConfigField],
    settings: &Map<String, Value>,
) -> Vec<&'a ConfigField> {
    let values = effective_settings(fields, settings);
    let visible = |field: &ConfigField| {
        let Some(when) = &field.visible_when else {
            return true;
        };
        let Some(actual) = values.get(&when.key) else {
            return false;
        };
        match &when.equals {
            Value::Array(expected) => expected.iter().any(|e| equal_json(e, actual)),
            expected => equal_json(expected, actual),
        }
    };
    fields.iter().filter(|f| visible(f)).collect()
}

/// A stored secret is a non-empty string.
pub fn stored_secret<'a>(stored: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    stored
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// Only the secrets of visible secret fields: a hidden field's saved value never reaches hooks.
pub fn visible_secrets(
    fields: &[ConfigField],
    settings: &Map<String, Value>,
    stored: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    visible_fields(fields, settings)
        .into_iter()
        .filter(|f| f.kind == FieldKind::Secret)
        .filter_map(|f| Some((f.key.clone(), stored_secret(stored, &f.key)?.to_owned())))
        .collect()
}

/// The labels of the visible required secret fields that have no value. An instance cannot run
/// while there is one.
pub fn missing_required_secrets(
    fields: &[ConfigField],
    settings: &Map<String, Value>,
    secrets: &BTreeMap<String, String>,
) -> Vec<String> {
    visible_fields(fields, settings)
        .into_iter()
        .filter(|f| f.kind == FieldKind::Secret && f.required == Some(true))
        .filter(|f| stored_secret(secrets, &f.key).is_none())
        .map(|f| f.label.clone())
        .collect()
}

/// What the user reads when a launch is refused. Every surface shows this text as it is.
pub fn missing_secrets_message(provider: &str, labels: &[String]) -> String {
    let missing = match labels {
        [rest @ .., last] if rest.len() > 1 => format!("{}, and {last}", rest.join(", ")),
        labels => labels.join(" and "),
    };
    let pronoun = if labels.len() == 1 { "it" } else { "them" };
    format!("{provider} is missing its {missing}. Add {pronoun} in the provider's settings.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(fields: &[ConfigField], settings: Value) -> Vec<String> {
        let Value::Object(settings) = settings else {
            panic!("settings are an object")
        };
        visible_fields(fields, &settings)
            .into_iter()
            .map(|f| f.key.clone())
            .collect()
    }

    // messages.provider-instances.test.ts, "directory values and structural visibility".
    #[test]
    fn visibility_compares_structures() {
        let managed = json!({"mode": "managed"});
        let fields = [
            ConfigField::new(FieldKind::Toggle, "one", "One").visible_when("dir", managed.clone()),
            ConfigField::new(FieldKind::Toggle, "either", "Either")
                .visible_when("dir", json!([managed, {"mode": "custom", "path": "/y"}])),
        ];
        assert_eq!(
            keys(&fields, json!({"dir": {"mode": "managed"}})),
            ["one", "either"]
        );
        let other = json!({"dir": {"mode": "custom", "path": "/x"}});
        assert!(keys(&fields, other).is_empty());
        let reordered = json!({"dir": {"path": "/y", "mode": "custom"}});
        assert_eq!(keys(&fields, reordered), ["either"]);
    }

    // "matches the stored value, else the declared default, against one value or a list" and
    // "an unset field with no default matches nothing".
    #[test]
    fn visibility_falls_back_to_the_declared_default() {
        let mode = ConfigField::new(FieldKind::Select, "mode", "Mode");
        let secret = |key: &str, equals: Value| {
            ConfigField::new(FieldKind::Secret, key, key).visible_when("mode", equals)
        };
        let fields = [
            mode.clone().default_value("key"),
            secret("apiKey", json!("key")),
            secret("token", json!("token")),
            secret("either", json!(["key", "token"])),
        ];
        assert_eq!(keys(&fields, json!({})), ["mode", "apiKey", "either"]);
        assert_eq!(
            keys(&fields, json!({"mode": "token"})),
            ["mode", "token", "either"]
        );
        assert_eq!(
            keys(&[mode, secret("apiKey", json!("key"))], json!({})),
            ["mode"]
        );
        let toggle = ConfigField::new(FieldKind::Toggle, "mode", "Mode");
        assert_eq!(
            keys(&[toggle, secret("apiKey", json!(false))], json!({})),
            ["mode"]
        );
    }

    #[test]
    fn an_empty_value_is_not_a_secret_and_a_hidden_one_is_not_shown() {
        let fields = [
            ConfigField::new(FieldKind::Secret, "shown", "Shown").required(),
            ConfigField::new(FieldKind::Secret, "constructor", "Named like a property").required(),
            ConfigField::new(FieldKind::Secret, "hidden", "Hidden")
                .required()
                .visible_when("mode", "x"),
        ];
        let stored = BTreeMap::from([
            ("shown".to_string(), String::new()),
            ("hidden".to_string(), "s".to_string()),
        ]);
        assert!(visible_secrets(&fields, &Map::new(), &stored).is_empty());
        assert_eq!(
            missing_required_secrets(&fields, &Map::new(), &stored),
            ["Shown", "Named like a property"]
        );
    }

    #[test]
    fn a_refused_launch_names_the_provider_and_its_fields() {
        let message = |labels: &[&str]| {
            let labels: Vec<_> = labels.iter().map(|l| l.to_string()).collect();
            missing_secrets_message("Work", &labels)
        };
        assert_eq!(
            message(&["API key"]),
            "Work is missing its API key. Add it in the provider's settings."
        );
        assert_eq!(
            message(&["API key", "Token"]),
            "Work is missing its API key and Token. Add them in the provider's settings."
        );
        assert!(message(&["A", "B", "C"]).contains("its A, B, and C. Add them"));
    }
}
