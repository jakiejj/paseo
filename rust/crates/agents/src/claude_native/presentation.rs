//! The one compact label under a subagent's title. Port of
//! `subagents/presentation.ts`, with the model names it shows
//! (`findClaudeModel` in models.ts, over model-manifest.ts). Pure.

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

const FAMILIES: [&str; 5] = ["mythos", "fable", "opus", "sonnet", "haiku"];

/// `CLAUDE_MODEL_MANIFEST` (model-manifest.ts): each model's id and label.
const MANIFEST: [(&str, &str); 20] = [
    ("claude-opus-5-6", "Opus 5.6"),
    ("claude-opus-5-5", "Opus 5.5"),
    ("claude-opus-5", "Opus 5"),
    ("claude-fable-5-2", "Fable 5.2"),
    ("claude-fable-5-1", "Fable 5.1"),
    ("claude-fable-5", "Fable 5"),
    ("claude-opus-4-8[1m]", "Opus 4.8 1M"),
    ("claude-opus-4-8", "Opus 4.8"),
    ("claude-sonnet-5-6", "Sonnet 5.6"),
    ("claude-sonnet-5-5", "Sonnet 5.5"),
    ("claude-sonnet-5", "Sonnet 5"),
    ("claude-sonnet-5[1m]", "Sonnet 5 1M"),
    ("claude-opus-4-7[1m]", "Opus 4.7 1M"),
    ("claude-opus-4-7", "Opus 4.7"),
    ("claude-opus-4-6[1m]", "Opus 4.6 1M"),
    ("claude-opus-4-6", "Opus 4.6"),
    ("claude-sonnet-4-6[1m]", "Sonnet 4.6 1M"),
    ("claude-sonnet-4-6", "Sonnet 4.6"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-haiku-4-5", "Haiku 4.5"),
];

fn manifest(id: &str) -> Option<(&'static str, &'static str)> {
    MANIFEST.into_iter().find(|(known, _)| *known == id)
}

/// The label of `findClaudeModel(id)` (models.ts).
fn find_model_label(id: &str) -> Option<&'static str> {
    normalize_runtime_model(id).map(|(_, label)| label)
}

/// Port of `resolveObservedClaudeModelId` (models.ts): the manifest's id for a
/// model Claude Code reported, or the reported id when the manifest does not
/// know it. `None` for a placeholder or an empty value.
pub(crate) fn resolve_observed_model(value: &str) -> Option<String> {
    let trimmed = js::trim(value);
    if trimmed.is_empty() || trimmed == "<synthetic>" {
        return None;
    }
    Some(
        normalize_runtime_model(trimmed)
            .map_or(trimmed, |(id, _)| id)
            .into(),
    )
}

/// Port of `normalizeClaudeRuntimeModelId` (model-manifest.ts).
fn normalize_runtime_model(value: &str) -> Option<(&'static str, &'static str)> {
    normalize_manifest_model(value).or_else(|| {
        let mut id = embedded_runtime_id(value)?.to_string();
        if value.to_ascii_lowercase().contains("[1m]") {
            id.push_str("[1m]");
        }
        normalize_manifest_model(&id)
    })
}

/// Port of `normalizeClaudeManifestModelId` (model-manifest.ts), with
/// `normalizeSingleSegmentClaudeModelId` and `normalizeMajorMinorClaudeModelId`.
fn normalize_manifest_model(value: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = js::trim(value);
    if let Some(known) = manifest(trimmed) {
        return Some(known);
    }
    let lower = trimmed.to_ascii_lowercase();
    let named = strip_claude(&lower).unwrap_or(&lower);
    let (family, rest) = family_version(named)?;
    let (major, rest) = digits(rest)?;
    let version = if version_tail(rest) {
        major.to_string()
    } else {
        let (minor, rest) = digits(rest.strip_prefix(['-', '.'])?)?;
        if !version_tail(rest) {
            return None;
        }
        format!("{major}-{minor}")
    };
    let id = format!("claude-{family}-{version}");
    lower
        .contains("[1m]")
        .then(|| manifest(&format!("{id}[1m]")))
        .flatten()
        .or_else(|| manifest(&id))
}

fn is_separator(c: char) -> bool {
    matches!(c, '-' | '_' | ' ')
}

/// `claude[-_ ]`
fn strip_claude(s: &str) -> Option<&str> {
    s.strip_prefix("claude")?.strip_prefix(is_separator)
}

/// `(family)[-_ ]+`
fn family_version(s: &str) -> Option<(&'static str, &str)> {
    let family = FAMILIES.into_iter().find(|f| s.starts_with(f))?;
    let rest = &s[family.len()..];
    let version = rest.trim_start_matches(is_separator);
    (version.len() < rest.len()).then_some((family, version))
}

/// `(\d+)`
fn digits(s: &str) -> Option<(&str, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    (end > 0).then(|| s.split_at(end))
}

/// `(?:\[1m\])?(?:[-_ ]+\d{8})?(?:\[1m\])?$`
fn version_tail(s: &str) -> bool {
    let s = s.strip_prefix("[1m]").unwrap_or(s);
    let date = s.trim_start_matches(is_separator);
    let s = match digits(date) {
        Some((d, rest)) if d.len() == 8 && date.len() < s.len() => rest,
        _ => s,
    };
    s.is_empty() || s == "[1m]"
}

/// `CLAUDE_EMBEDDED_RUNTIME_ID_RE` (model-manifest.ts), such as the name in a Bedrock id.
fn embedded_runtime_id(value: &str) -> Option<&str> {
    let lower = value.to_ascii_lowercase();
    lower.match_indices("claude").find_map(|(start, _)| {
        let (_, version) = family_version(strip_claude(&lower[start..])?)?;
        let (_, mut rest) = digits(version)?;
        if let Some((_, after)) = rest.strip_prefix(['-', '.']).and_then(digits) {
            rest = after;
        }
        Some(&value[start..value.len() - rest.len()])
    })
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
