//! The one compact label under a subagent's title. Port of
//! `subagents/presentation.ts`, with the model names it shows
//! (`findClaudeModel` in models.ts). Pure.

use super::catalog::manifest::{MANIFEST, normalize_runtime_model_id};
use super::js;

/// `ClaudeSubagentPresentationFacts`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Facts {
    pub(crate) title: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) total_tokens: Option<f64>,
}

/// Port of `buildClaudeSubagentSubtitle` (presentation.ts).
pub(crate) fn subtitle(facts: &Facts) -> Option<String> {
    let parts: Vec<String> = [
        read_part(facts.title.as_deref()).map(String::from),
        format_model(facts.model.as_deref()),
        format_effort(facts.effort.as_deref()),
        format_tokens(facts.total_tokens),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Port of `readPart` (presentation.ts).
fn read_part(value: Option<&str>) -> Option<&str> {
    value.map(js::trim).filter(|v| !v.is_empty())
}

/// Port of `formatModel` (presentation.ts).
fn format_model(model: Option<&str>) -> Option<String> {
    let normalized = read_part(model)?;
    Some(find_model_label(normalized).unwrap_or(normalized).into())
}

/// Port of `formatEffort` (presentation.ts).
fn format_effort(effort: Option<&str>) -> Option<String> {
    let normalized = read_part(effort)?;
    if normalized == "xhigh" {
        return Some("Extra High".into());
    }
    let words: Vec<String> = normalized
        .split(|c| c == '-' || c == '_' || js::is_space(c))
        .filter(|w| !w.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                // `charAt(0)` of an astral character is half of it, which has no upper case.
                Some(c) if (c as u32) < 0x1_0000 => c.to_uppercase().chain(chars).collect(),
                _ => word.into(),
            }
        })
        .collect();
    Some(words.join(" "))
}

/// Port of `formatTokens` (presentation.ts).
fn format_tokens(total: Option<f64>) -> Option<String> {
    // `totalTokens <= 0` is false for NaN, which is shown.
    let total = total.filter(|t| t.is_nan() || *t > 0.0)?;
    Some(if total < 1000.0 {
        format!("{} tokens", js::number(js::round(total)))
    } else {
        format!("{}k tokens", js::number(js::round(total / 100.0) / 10.0))
    })
}

/// The label of `findClaudeModel(id)` (models.ts).
fn find_model_label(id: &str) -> Option<&'static str> {
    let id = normalize_runtime_model_id(Some(id))?;
    MANIFEST.iter().find(|m| m.id == id).map(|m| m.label)
}

/// Port of `resolveObservedClaudeModelId` (models.ts): the manifest's id for a
/// model Claude Code reported, or the reported id when the manifest does not
/// know it. `None` for a placeholder or an empty value.
pub(crate) fn resolve_observed_model(value: &str) -> Option<String> {
    let trimmed = js::trim(value);
    if trimmed.is_empty() || trimmed == "<synthetic>" {
        return None;
    }
    Some(normalize_runtime_model_id(Some(trimmed)).unwrap_or_else(|| trimmed.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(title: &str, model: &str, effort: &str, tokens: f64) -> Facts {
        Facts {
            title: Some(title.into()),
            model: Some(model.into()),
            effort: Some(effort.into()),
            total_tokens: Some(tokens),
        }
    }

    /// presentation.test.ts
    #[test]
    fn builds_one_subtitle_from_the_observed_facts() {
        assert_eq!(
            subtitle(&facts("general-purpose", "claude-opus-5", "high", 16_484.0)).as_deref(),
            Some("general-purpose · Opus 5 · High · 16.5k tokens")
        );
        assert_eq!(
            subtitle(&facts("Explore", "", " ", 0.0)).as_deref(),
            Some("Explore")
        );
        assert_eq!(subtitle(&Facts::default()), None);
        assert_eq!(
            subtitle(&facts("", "glm-5.1", "xhigh", 999.5)).as_deref(),
            Some("glm-5.1 · Extra High · 1000 tokens")
        );
        assert_eq!(
            subtitle(&facts("", "", "very_high-effort", 1000.0)).as_deref(),
            Some("Very High Effort · 1k tokens")
        );
    }

    #[test]
    fn names_models_as_the_manifest_does() {
        for (id, label) in [
            ("claude-opus-4-8[1m]", "Opus 4.8 1M"),
            ("claude-opus-4-8-20260101", "Opus 4.8"),
            ("claude-fable-5[1m]", "Fable 5"),
            ("Claude Sonnet 5", "Sonnet 5"),
            ("haiku-4.5", "Haiku 4.5"),
            ("us.anthropic.claude-opus-5-20260101-v1:0", "Opus 5"),
            ("us.anthropic.claude-opus-5-5-20260101-v1:0", "Opus 5.5"),
            ("claude-opus-4-20250514", "claude-opus-4-20250514"),
            ("claude-opus-5-", "Opus 5"),
        ] {
            let shown = subtitle(&Facts {
                model: Some(id.into()),
                ..Facts::default()
            });
            assert_eq!(shown.as_deref(), Some(label), "{id}");
        }
        assert_eq!(resolve_observed_model("<synthetic>"), None);
        assert_eq!(
            resolve_observed_model(" glm-5.1 ").as_deref(),
            Some("glm-5.1")
        );
    }
}
