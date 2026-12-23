//! Port of `packages/server/src/server/agent/providers/claude/model-manifest.ts`: the Claude
//! model manifest and the rules that turn a row into thinking options and capabilities.
//!
//! `MANIFEST` copies `CLAUDE_MODEL_MANIFEST`, which is upstream code. After an upstream sync
//! that changes `model-manifest.ts`, regenerate the table; `manifest_matches_typescript` fails
//! until you do.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::js;

/// `ClaudeEffortLevel`, parsed at the boundary with `Effort::parse` (`isClaudeEffortLevel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    /// `CLAUDE_ALL_EFFORT_LEVELS`.
    pub(crate) const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    /// `isClaudeEffortLevel`.
    pub(crate) fn parse(value: &str) -> Option<Effort> {
        Self::ALL.into_iter().find(|level| level.as_str() == value)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// `CLAUDE_EFFORT_LABELS`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Effort::Low => "Low",
            Effort::Medium => "Medium",
            Effort::High => "High",
            Effort::XHigh => "Extra High",
            Effort::Max => "Max",
        }
    }
}

/// `CLAUDE_EFFORT_LEVELS.standard`.
pub(crate) const EFFORTS_STANDARD: &[Effort] =
    &[Effort::Low, Effort::Medium, Effort::High, Effort::Max];
/// `CLAUDE_EFFORT_LEVELS.xhigh`.
pub(crate) const EFFORTS_XHIGH: &[Effort] = &[
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::XHigh,
    Effort::Max,
];

/// `CLAUDE_DEFAULT_THINKING_OPTION_ID`.
pub(crate) const DEFAULT_THINKING_OPTION_ID: Effort = Effort::High;
/// `CLAUDE_DISABLED_THINKING_OPTION_ID`.
pub(crate) const DISABLED_THINKING_OPTION_ID: &str = "off";
/// `CLAUDE_ULTRACODE_THINKING_OPTION_ID`.
pub(crate) const ULTRACODE_THINKING_OPTION_ID: &str = "ultracode";

/// `CLAUDE_MODEL_FAMILIES`.
pub(crate) const MODEL_FAMILIES: [&str; 5] = ["mythos", "fable", "opus", "sonnet", "haiku"];
const FAMILY_LABELS: [(&str, &str); 5] = [
    ("mythos", "Mythos"),
    ("fable", "Fable"),
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
];

/// `CLAUDE_MCP_SERVERS_VIA_INITIALIZE_MIN_VERSION`.
pub(crate) const MCP_SERVERS_VIA_INITIALIZE_MIN_VERSION: &str = "2.1.326";

/// One row of `CLAUDE_MODEL_MANIFEST`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ManifestEntry {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub label: &'static str,
    pub description: &'static str,
    pub default_priority: Option<u32>,
    pub minimum_claude_code_version: Option<&'static str>,
    pub context_window_max_tokens: Option<u64>,
    pub effort_levels: Option<&'static [Effort]>,
    pub default_thinking_option_id: Option<Effort>,
    pub supports_thinking_disabled: bool,
    pub supports_fast_mode: bool,
    /// A previous release. Pickers fold it behind the current models.
    pub legacy: bool,
}

/// `CLAUDE_MODEL_MANIFEST`, in source order.
pub(crate) const MANIFEST: &[ManifestEntry] = &[
    ManifestEntry {
        id: "claude-opus-5-6",
        aliases: &[],
        label: "Opus 5.6",
        description: "Opus 5.6 · Latest release",
        default_priority: Some(4),
        minimum_claude_code_version: Some("2.1.354"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: false,
    },
    ManifestEntry {
        id: "claude-opus-5-5",
        aliases: &[],
        label: "Opus 5.5",
        description: "Opus 5.5 · Previous release",
        default_priority: Some(3),
        minimum_claude_code_version: Some("2.1.280"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-5",
        aliases: &[],
        label: "Opus 5",
        description: "Opus 5 · Previous release",
        default_priority: Some(2),
        minimum_claude_code_version: Some("2.1.219"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-fable-5-2",
        aliases: &[],
        label: "Fable 5.2",
        description: "Fable 5.2 · Most powerful model",
        default_priority: None,
        minimum_claude_code_version: Some("2.1.321"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: true,
        legacy: false,
    },
    ManifestEntry {
        id: "claude-fable-5-1",
        aliases: &[],
        label: "Fable 5.1",
        description: "Fable 5.1 · Previous release",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-fable-5",
        aliases: &["claude-fable-5[1m]"],
        label: "Fable 5",
        description: "Fable 5 · Previous release",
        default_priority: None,
        minimum_claude_code_version: Some("2.1.169"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-8[1m]",
        aliases: &[],
        label: "Opus 4.8 1M",
        description: "Opus 4.8 with 1M context window",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-8",
        aliases: &[],
        label: "Opus 4.8",
        description: "Opus 4.8 · Previous release",
        default_priority: Some(1),
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-sonnet-5-6",
        aliases: &[],
        label: "Sonnet 5.6",
        description: "Sonnet 5.6 · Best for everyday tasks",
        default_priority: None,
        minimum_claude_code_version: Some("2.1.354"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: false,
    },
    ManifestEntry {
        id: "claude-sonnet-5-5",
        aliases: &[],
        label: "Sonnet 5.5",
        description: "Sonnet 5.5 · Previous release",
        default_priority: None,
        minimum_claude_code_version: Some("2.1.284"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-sonnet-5",
        aliases: &[],
        label: "Sonnet 5",
        description: "Sonnet 5 · Previous release",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-sonnet-5[1m]",
        aliases: &[],
        label: "Sonnet 5 1M",
        description: "Sonnet 5 with 1M context window",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-7[1m]",
        aliases: &[],
        label: "Opus 4.7 1M",
        description: "Opus 4.7 with 1M context window",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-7",
        aliases: &[],
        label: "Opus 4.7",
        description: "Opus 4.7 · Previous release",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-6[1m]",
        aliases: &[],
        label: "Opus 4.6 1M",
        description: "Opus 4.6 with 1M context window",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_STANDARD),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-opus-4-6",
        aliases: &[],
        label: "Opus 4.6",
        description: "Opus 4.6 · Most capable for complex work",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: Some(EFFORTS_STANDARD),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: true,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-sonnet-4-6[1m]",
        aliases: &[],
        label: "Sonnet 4.6 1M",
        description: "Sonnet 4.6 with 1M context window",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_STANDARD),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-sonnet-4-6",
        aliases: &[],
        label: "Sonnet 4.6",
        description: "Sonnet 4.6 · Best for everyday tasks",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: Some(EFFORTS_STANDARD),
        default_thinking_option_id: None,
        supports_thinking_disabled: true,
        supports_fast_mode: false,
        legacy: true,
    },
    ManifestEntry {
        id: "claude-haiku-5-5",
        aliases: &[],
        label: "Haiku 5.5",
        description: "Haiku 5.5 · Fastest for quick answers",
        default_priority: None,
        minimum_claude_code_version: Some("2.1.293"),
        context_window_max_tokens: Some(1000000),
        effort_levels: Some(EFFORTS_XHIGH),
        default_thinking_option_id: Some(Effort::Medium),
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: false,
    },
    ManifestEntry {
        id: "claude-haiku-4-5",
        aliases: &[],
        label: "Haiku 4.5",
        description: "Haiku 4.5 · Previous release",
        default_priority: None,
        minimum_claude_code_version: None,
        context_window_max_tokens: Some(200000),
        effort_levels: None,
        default_thinking_option_id: None,
        supports_thinking_disabled: false,
        supports_fast_mode: false,
        legacy: true,
    },
];

/// `CLAUDE_SINGLE_SEGMENT_ID_RE`, `CLAUDE_MAJOR_MINOR_ID_RE` and the other ids' patterns. JS
/// `/i` without `u` folds ASCII letters only, and `\b`, `\d` and `\s` are ASCII here (`\s` is
/// spelled out), so each pattern says that: `(?i-u)`, `[0-9]`, `(?-u:\b)`.
fn family_pattern() -> String {
    MODEL_FAMILIES.join("|")
}

static SINGLE_SEGMENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i-u)^(?:claude[-_ ])?({})[-_ ]+([0-9]+)(?:\[1m\])?(?:[-_ ]+[0-9]{{8}})?(?:\[1m\])?$",
        family_pattern()
    ))
    .expect("single segment id pattern")
});

static MAJOR_MINOR_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i-u)^(?:claude[-_ ])?({})[-_ ]+([0-9]+)[-.]([0-9]+)(?:\[1m\])?(?:[-_ ]+[0-9]{{8}})?(?:\[1m\])?$",
        family_pattern()
    ))
    .expect("major minor id pattern")
});

static EMBEDDED_RUNTIME_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i-u)claude[-_ ](?:{})[-_ ]+[0-9]+(?:[-.][0-9]+)?",
        family_pattern()
    ))
    .expect("embedded runtime id pattern")
});

/// `CLAUDE_FAMILY_VERSION_RE`. Its lookahead after the minor version is dropped: the pattern
/// ends in `$`, so a match cannot continue past the minor version unless the lookahead holds.
static FAMILY_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i-u)(?:^|[./:])claude[-_ ]({})[-_ ]([0-9]+)(?:[-.]([0-9]{{1,2}}))?(?:(?:[-_ ]|@)[0-9]{{8}})?(?:[-_ ]v[0-9]+(?::[0-9]+)?)?(?:\[1m\])?$",
        family_pattern()
    ))
    .expect("family version pattern")
});

/// `STANDARD_FIRST_PARTY_CLAUDE_ID_RE`: case-sensitive, no `i` flag.
static STANDARD_FIRST_PARTY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^claude-(?:{})-[0-9]+(?:-[0-9]{{1,2}})?(?:-[0-9]{{8}})?(?:\[1m\])?$",
        family_pattern()
    ))
    .expect("standard first-party id pattern")
});

/// The `parseClaudeCodeVersion` patterns. The first one wants the `(Claude Code)` label.
/// The `(?i-u)` flag cannot hold the non-ASCII whitespace class, so the label's letters are
/// spelled out in both cases instead.
static CODE_VERSION_LABELLED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?-u:\b)([0-9]+)\.([0-9]+)\.([0-9]+){}+\([Cc][Ll][Aa][Uu][Dd][Ee] [Cc][Oo][Dd][Ee]\)",
        js::JS_SPACE_CLASS
    ))
    .expect("labelled code version pattern")
});

static CODE_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\b([0-9]+)\.([0-9]+)\.([0-9]+)\b").expect("code version pattern")
});

/// `ClaudeModelCapabilities`: what the picker and the session guards read for one model.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Capabilities {
    pub effort_levels: Option<Vec<Effort>>,
    pub fallback_thinking_option_id: Option<Effort>,
    pub supports_thinking_disabled: bool,
    pub supports_fast_mode: bool,
    pub supports_ultracode: bool,
    pub context_window_max_tokens: Option<u64>,
}

/// An `AgentSelectOption` of a Claude model (`{id, label, isDefault?, metadata?}`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ThinkingOption {
    pub id: &'static str,
    pub label: &'static str,
    pub is_default: bool,
    /// `metadata.replacesThinkingOptionId`: set on `xhigh` when Ultracode is its own control.
    pub replaces_thinking_option_id: Option<&'static str>,
}

/// An `AgentModelDefinition` for Claude, with only the fields the catalog reads or sends.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelDefinition {
    pub id: String,
    pub label: String,
    /// Omitted when empty, as in `buildClaudeModelDefinition`.
    pub description: Option<String>,
    pub aliases: Vec<String>,
    pub context_window_max_tokens: Option<u64>,
    pub thinking_options: Option<Vec<ThinkingOption>>,
    pub default_thinking_option_id: Option<Effort>,
    /// `metadata.supportsFastMode`.
    pub supports_fast_mode: bool,
    pub is_default: bool,
    pub legacy: bool,
    /// Set on a compatibility alias row (`buildClaudeCompatAliasDefinitions`).
    pub compat: Option<CompatOrigin>,
}

/// What a compatibility alias copied from its row: TS spreads the row, so the copy keeps the
/// row's key order and appends the keys the row lacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompatOrigin {
    pub had_aliases_key: bool,
    pub was_default: bool,
}

impl ModelDefinition {
    /// A row with an id and a label and nothing else: how `thinkingOptions` describes a model the
    /// catalog does not list (`{provider: "claude", id, label}`).
    pub(crate) fn bare(id: &str, label: &str) -> ModelDefinition {
        ModelDefinition {
            id: id.into(),
            label: label.into(),
            description: None,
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
}

/// The catalog a manifest or a discovery resolves to: its rows and each id's capabilities.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ResolvedCatalog {
    pub models: Vec<ModelDefinition>,
    pub capabilities_by_id: HashMap<String, Capabilities>,
}

/// `isClaudeManifestModelId`.
pub(crate) fn is_manifest_model_id(model_id: &str) -> bool {
    MANIFEST.iter().any(|model| model.id == model_id)
}

/// `getDefaultThinkingOptionId`.
fn default_thinking_option_id(model: &ManifestEntry) -> Effort {
    model
        .default_thinking_option_id
        .unwrap_or(DEFAULT_THINKING_OPTION_ID)
}

/// `buildClaudeThinkingOptions`: `None` without effort levels.
pub(crate) fn build_thinking_options(
    effort_levels: Option<&[Effort]>,
    supports_thinking_disabled: bool,
    default_thinking_option_id: Effort,
    independent_ultracode: bool,
) -> Option<Vec<ThinkingOption>> {
    let levels = effort_levels.filter(|levels| !levels.is_empty())?;
    let mut options = Vec::new();
    if supports_thinking_disabled {
        options.push(ThinkingOption {
            id: DISABLED_THINKING_OPTION_ID,
            label: "Off",
            is_default: false,
            replaces_thinking_option_id: None,
        });
    }
    for &level in levels {
        options.push(ThinkingOption {
            id: level.as_str(),
            label: level.label(),
            is_default: level == default_thinking_option_id,
            // COMPAT(claudeUltracodeThinkingOption): added in v0.17.0, remove after 2027-05-18.
            replaces_thinking_option_id: (independent_ultracode && level == Effort::XHigh)
                .then_some(ULTRACODE_THINKING_OPTION_ID),
        });
    }
    if !independent_ultracode && levels.contains(&Effort::XHigh) {
        options.push(ThinkingOption {
            id: ULTRACODE_THINKING_OPTION_ID,
            label: "Ultra Code",
            is_default: false,
            replaces_thinking_option_id: None,
        });
    }
    Some(options)
}

/// `getClaudeManifestEntries`.
pub(crate) fn manifest_entries(claude_code_version: Option<&str>) -> Vec<&'static ManifestEntry> {
    MANIFEST
        .iter()
        .filter(|model| is_model_available_in_claude_code(model, claude_code_version))
        .collect()
}

/// `findClaudeManifestEntry`.
pub(crate) fn find_manifest_entry(
    model_id: Option<&str>,
    allow_provider_prefix: bool,
) -> Option<&'static ManifestEntry> {
    let normalized = if allow_provider_prefix {
        normalize_runtime_model_id(model_id)
    } else {
        normalize_manifest_model_id(model_id)
    }?;
    MANIFEST.iter().find(|candidate| candidate.id == normalized)
}

/// `getClaudeManifestOneMillionSibling`.
pub(crate) fn manifest_one_million_sibling(base_model_id: &str) -> Option<&'static ManifestEntry> {
    if base_model_id.ends_with("[1m]") {
        return None;
    }
    let sibling_id = format!("{base_model_id}[1m]");
    MANIFEST.iter().find(|candidate| candidate.id == sibling_id)
}

/// `resolveDefaultThinkingOptionId`.
fn resolve_default_thinking_option_id(
    effort_levels: Option<&[Effort]>,
    preferred: Option<Effort>,
) -> Option<Effort> {
    let levels = effort_levels.filter(|levels| !levels.is_empty())?;
    if let Some(preferred) = preferred
        && levels.contains(&preferred)
    {
        return Some(preferred);
    }
    if levels.contains(&DEFAULT_THINKING_OPTION_ID) {
        return Some(DEFAULT_THINKING_OPTION_ID);
    }
    Some(levels[0])
}

/// `supportsClaudeUltracodeEffort`: `effortLevels?.includes("xhigh") === true`.
pub(crate) fn supports_ultracode_effort(effort_levels: Option<&[Effort]>) -> bool {
    effort_levels.is_some_and(|levels| levels.contains(&Effort::XHigh))
}

/// The input of `createClaudeModelCapabilities`.
#[derive(Debug, Clone, Default)]
pub(crate) struct CapabilityInput {
    pub effort_levels: Option<Vec<Effort>>,
    pub default_thinking_option_id: Option<Effort>,
    pub supports_thinking_disabled: bool,
    pub supports_fast_mode: bool,
    pub context_window_max_tokens: Option<u64>,
}

/// `createClaudeModelCapabilities`.
pub(crate) fn create_capabilities(input: CapabilityInput) -> Capabilities {
    let effort_levels = input.effort_levels.filter(|levels| !levels.is_empty());
    let fallback_thinking_option_id = resolve_default_thinking_option_id(
        effort_levels.as_deref(),
        input.default_thinking_option_id,
    );
    Capabilities {
        supports_ultracode: supports_ultracode_effort(effort_levels.as_deref()),
        effort_levels,
        fallback_thinking_option_id,
        supports_thinking_disabled: input.supports_thinking_disabled,
        supports_fast_mode: input.supports_fast_mode,
        context_window_max_tokens: input.context_window_max_tokens,
    }
}

/// `capabilitiesFromManifestEntry`. `allow_fast_mode` is `options.allowFastMode`: only `false`
/// turns fast mode off.
pub(crate) fn capabilities_from_entry(
    model: &ManifestEntry,
    allow_fast_mode: Option<bool>,
) -> Capabilities {
    create_capabilities(CapabilityInput {
        effort_levels: model.effort_levels.map(<[Effort]>::to_vec),
        default_thinking_option_id: Some(default_thinking_option_id(model)),
        supports_thinking_disabled: model.supports_thinking_disabled,
        supports_fast_mode: model.supports_fast_mode && allow_fast_mode != Some(false),
        context_window_max_tokens: model.context_window_max_tokens,
    })
}

/// `buildClaudeModelThinkingOptions`.
pub(crate) fn build_model_thinking_options(
    capabilities: &Capabilities,
    independent_ultracode: bool,
) -> Option<Vec<ThinkingOption>> {
    let default = capabilities.fallback_thinking_option_id?;
    build_thinking_options(
        capabilities.effort_levels.as_deref(),
        capabilities.supports_thinking_disabled,
        default,
        independent_ultracode,
    )
}

/// `BuildClaudeModelDefinitionInput`.
#[derive(Debug, Clone)]
pub(crate) struct ModelDefinitionInput<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub description: Option<&'a str>,
    pub aliases: &'a [String],
    pub is_default: bool,
    pub legacy: bool,
    pub capabilities: &'a Capabilities,
    pub independent_ultracode: bool,
}

/// `buildClaudeModelDefinition`.
pub(crate) fn build_model_definition(input: ModelDefinitionInput<'_>) -> ModelDefinition {
    let capabilities = input.capabilities;
    let thinking_options = build_model_thinking_options(capabilities, input.independent_ultracode);
    let has_thinking =
        thinking_options.is_some() && capabilities.fallback_thinking_option_id.is_some();
    let mut definition = ModelDefinition {
        id: input.id.into(),
        label: input.label.into(),
        description: input
            .description
            .filter(|d| !d.is_empty())
            .map(String::from),
        aliases: input.aliases.to_vec(),
        context_window_max_tokens: capabilities.context_window_max_tokens,
        thinking_options: if has_thinking { thinking_options } else { None },
        default_thinking_option_id: if has_thinking {
            capabilities.fallback_thinking_option_id
        } else {
            None
        },
        supports_fast_mode: capabilities.supports_fast_mode,
        is_default: false,
        legacy: false,
        compat: None,
    };
    if input.is_default {
        definition.is_default = true;
    } else if input.legacy {
        // An older Claude Code can default to a previous release; the default stays current.
        definition.legacy = true;
    }
    definition
}

/// `buildClaudeManifestModelDefinition`.
pub(crate) fn build_manifest_model_definition(
    model: &ManifestEntry,
    claude_code_version: Option<&str>,
    is_default: bool,
    force_legacy: bool,
    allow_fast_mode: Option<bool>,
) -> (ModelDefinition, Capabilities) {
    let capabilities = capabilities_from_entry(model, allow_fast_mode);
    let aliases: Vec<String> = model
        .aliases
        .iter()
        .map(|alias| (*alias).to_string())
        .collect();
    let definition = build_model_definition(ModelDefinitionInput {
        id: model.id,
        label: model.label,
        description: Some(model.description),
        aliases: &aliases,
        is_default,
        legacy: force_legacy || model.legacy,
        capabilities: &capabilities,
        independent_ultracode: supports_independent_ultracode(claude_code_version),
    });
    (definition, capabilities)
}

/// `buildClaudeCompatAliasDefinitions`: a copy of the row under each alias. The copy loses its
/// own aliases and default flag and is not selectable.
fn build_compat_alias_definitions(
    definition: &ModelDefinition,
    aliases: &[&str],
) -> Vec<ModelDefinition> {
    aliases
        .iter()
        .map(|alias| ModelDefinition {
            id: (*alias).to_string(),
            aliases: Vec::new(),
            is_default: false,
            compat: Some(CompatOrigin {
                had_aliases_key: !definition.aliases.is_empty(),
                was_default: definition.is_default,
            }),
            ..definition.clone()
        })
        .collect()
}

/// `registerClaudeCatalogModel`.
pub(crate) fn register_catalog_model(
    catalog: &mut ResolvedCatalog,
    definition: ModelDefinition,
    capabilities: Capabilities,
    compat_aliases: &[&str],
    skip_compat_ids: &HashSet<String>,
) {
    let compat = build_compat_alias_definitions(&definition, compat_aliases);
    catalog
        .capabilities_by_id
        .insert(definition.id.clone(), capabilities.clone());
    catalog.models.push(definition);
    for alias in compat {
        if !skip_compat_ids.contains(&alias.id)
            && !catalog.capabilities_by_id.contains_key(&alias.id)
        {
            catalog
                .capabilities_by_id
                .insert(alias.id.clone(), capabilities.clone());
            catalog.models.push(alias);
        }
    }
}

/// `resolveClaudeManifestCatalog`.
pub(crate) fn resolve_manifest_catalog(claude_code_version: Option<&str>) -> ResolvedCatalog {
    let available = manifest_entries(claude_code_version);
    // The first row with the highest positive priority; a row without one is never the default.
    let mut default_index = None;
    let mut default_priority = 0;
    for (index, candidate) in available.iter().enumerate() {
        let priority = candidate.default_priority.unwrap_or(0);
        if priority > default_priority {
            default_index = Some(index);
            default_priority = priority;
        }
    }
    let mut catalog = ResolvedCatalog::default();
    for (index, model) in available.iter().enumerate() {
        let (definition, capabilities) = build_manifest_model_definition(
            model,
            claude_code_version,
            default_index == Some(index),
            false,
            None,
        );
        register_catalog_model(
            &mut catalog,
            definition,
            capabilities,
            model.aliases,
            &HashSet::new(),
        );
    }
    catalog
}

/// `getClaudeManifestModels`.
pub(crate) fn manifest_models(claude_code_version: Option<&str>) -> Vec<ModelDefinition> {
    resolve_manifest_catalog(claude_code_version).models
}

/// `isModelAvailableInClaudeCode`.
fn is_model_available_in_claude_code(
    model: &ManifestEntry,
    claude_code_version: Option<&str>,
) -> bool {
    match (model.minimum_claude_code_version, claude_code_version) {
        (Some(minimum), Some(version)) => version_at_least(version, minimum),
        _ => true,
    }
}

/// `compareVersions(left, right) >= 0`. An unparseable version compares as lower.
fn version_at_least(left: &str, right: &str) -> bool {
    let (Some(left), Some(right)) = (parse_code_version(left), parse_code_version(right)) else {
        return false;
    };
    for index in 0..3 {
        let difference = left[index] - right[index];
        if difference != 0.0 {
            return difference > 0.0;
        }
    }
    true
}

/// `parseClaudeCodeVersion`: the `(Claude Code)` label wins over a bare version.
pub(crate) fn parse_code_version(value: &str) -> Option<[f64; 3]> {
    let captures = CODE_VERSION_LABELLED
        .captures(value)
        .or_else(|| CODE_VERSION.captures(value))?;
    let number = |index: usize| captures[index].parse::<f64>().unwrap_or(f64::NAN);
    Some([number(1), number(2), number(3)])
}

/// Whether the output names Claude Code (`/\d+\.\d+\.\d+\s+\(Claude Code\)/i`).
pub(crate) fn names_claude_code(raw: &str) -> bool {
    CODE_VERSION_LABELLED.is_match(raw)
}

/// `supportsIndependentClaudeUltracode`: without a version, assume it.
pub(crate) fn supports_independent_ultracode(version: Option<&str>) -> bool {
    version.is_none_or(|version| version_at_least(version, "2.1.284"))
}

/// `supportsClaudeMcpServersViaInitialize`: without a version, allow it.
pub(crate) fn supports_mcp_servers_via_initialize(version: Option<&str>) -> bool {
    version.is_none_or(|version| version_at_least(version, MCP_SERVERS_VIA_INITIALIZE_MIN_VERSION))
}

/// `normalizeClaudeManifestModelId`: a first-party id or alias as a manifest id.
pub(crate) fn normalize_manifest_model_id(value: Option<&str>) -> Option<String> {
    let trimmed = js::trim(value.unwrap_or(""));
    if trimmed.is_empty() {
        return None;
    }
    if is_manifest_model_id(trimmed) {
        return Some(trimmed.to_string());
    }
    let has_one_million = trimmed.to_lowercase().contains("[1m]");
    if let Some(captures) = SINGLE_SEGMENT_ID.captures(trimmed) {
        return normalize_single_segment(&captures[1], &captures[2], has_one_million);
    }
    let captures = MAJOR_MINOR_ID.captures(trimmed)?;
    normalize_major_minor(&captures[1], &captures[2], &captures[3], has_one_million)
}

/// `normalizeSingleSegmentClaudeModelId`.
fn normalize_single_segment(family: &str, major: &str, has_one_million: bool) -> Option<String> {
    let family = family.to_lowercase();
    let suffix = if has_one_million { "[1m]" } else { "" };
    [
        format!("claude-{family}-{major}{suffix}"),
        format!("claude-{family}-{major}"),
    ]
    .into_iter()
    .find(|candidate| is_manifest_model_id(candidate))
}

/// `normalizeMajorMinorClaudeModelId`.
fn normalize_major_minor(
    family: &str,
    major: &str,
    minor: &str,
    has_one_million: bool,
) -> Option<String> {
    let family = family.to_lowercase();
    let suffix = if has_one_million { "[1m]" } else { "" };
    [
        format!("claude-{family}-{major}-{minor}{suffix}"),
        format!("claude-{family}-{major}-{minor}"),
    ]
    .into_iter()
    .find(|candidate| is_manifest_model_id(candidate))
}

/// `normalizeClaudeRuntimeModelId`: a runtime id, with provider prefixes, as a manifest id.
pub(crate) fn normalize_runtime_model_id(value: Option<&str>) -> Option<String> {
    if let Some(normalized) = normalize_manifest_model_id(value) {
        return Some(normalized);
    }
    let value = value?;
    // Keep the numeric suffix, so the manifest decides whether it dates a release.
    let runtime_id = EMBEDDED_RUNTIME_ID.find(value)?.as_str();
    let candidate = if value.to_lowercase().contains("[1m]") {
        format!("{runtime_id}[1m]")
    } else {
        runtime_id.to_string()
    };
    normalize_manifest_model_id(Some(&candidate))
}

/// `isListedClaudeModel`: the manifest knows the model, behind a provider prefix too.
pub(crate) fn is_listed_model(model_id: Option<&str>) -> bool {
    find_manifest_entry(model_id, true).is_some()
}

/// `getClaudeCustomModelThinking`: effort levels and Thinking Off for a model the manifest does
/// not know at all (everything, Claude Code rejects what it cannot run) or only by prefix.
pub(crate) fn custom_model_thinking(model_id: Option<&str>) -> (&'static [Effort], bool) {
    match find_manifest_entry(model_id, true) {
        None => (&Effort::ALL, true),
        Some(entry) => (
            if supports_ultracode_effort(entry.effort_levels) {
                EFFORTS_XHIGH
            } else {
                EFFORTS_STANDARD
            },
            false,
        ),
    }
}

/// `parseClaudeFamilyVersion`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FamilyVersion {
    pub family: String,
    pub major: f64,
    pub minor: Option<f64>,
    pub has_one_million_suffix: bool,
}

pub(crate) fn parse_family_version(id: &str) -> Option<FamilyVersion> {
    let trimmed = js::trim(id);
    if trimmed.is_empty() {
        return None;
    }
    let captures = FAMILY_VERSION.captures(trimmed)?;
    Some(FamilyVersion {
        family: captures[1].to_lowercase(),
        major: captures[2].parse().unwrap_or(f64::NAN),
        minor: captures
            .get(3)
            .map(|minor| minor.as_str().parse().unwrap_or(f64::NAN)),
        has_one_million_suffix: trimmed.to_lowercase().ends_with("[1m]"),
    })
}

/// `formatClaudeModelLabelFromId`.
pub(crate) fn format_model_label_from_id(id: &str) -> Option<String> {
    let parsed = parse_family_version(id)?;
    let family_label = FAMILY_LABELS
        .iter()
        .find(|(family, _)| *family == parsed.family)
        .map(|(_, label)| *label)?;
    let version = match parsed.minor {
        Some(minor) => format!(
            "{}.{}",
            js::number_string(parsed.major),
            js::number_string(minor)
        ),
        None => js::number_string(parsed.major),
    };
    Some(if parsed.has_one_million_suffix {
        format!("{family_label} {version} 1M")
    } else {
        format!("{family_label} {version}")
    })
}

/// `isStandardFirstPartyClaudeId`.
pub(crate) fn is_standard_first_party_id(id: &str) -> bool {
    STANDARD_FIRST_PARTY_ID.is_match(js::trim(id))
}

/// JSON of a thinking option, as the SDK's option list reads it.
pub(crate) fn thinking_option_json(option: &ThinkingOption) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(option.id));
    out.insert("label".into(), json!(option.label));
    if option.is_default {
        out.insert("isDefault".into(), json!(true));
    }
    if let Some(replaces) = option.replaces_thinking_option_id {
        out.insert(
            "metadata".into(),
            json!({"replacesThinkingOptionId": replaces}),
        );
    }
    Value::Object(out)
}

/// JSON of an `AgentModelDefinition` row, keys in the order `buildClaudeModelDefinition` and
/// the compatibility copies set them.
pub(crate) fn model_definition_json(model: &ModelDefinition) -> Value {
    // The bridge writes an undefined-valued key as this marker; TS keeps such keys on copies.
    let undefined = || json!({"$undefined": true});
    let mut out = Map::new();
    out.insert("provider".into(), json!("claude"));
    out.insert("id".into(), json!(model.id));
    out.insert("label".into(), json!(model.label));
    if let Some(description) = &model.description {
        out.insert("description".into(), json!(description));
    }
    match model.compat {
        Some(origin) if origin.had_aliases_key => {
            out.insert("aliases".into(), undefined());
        }
        None if !model.aliases.is_empty() => {
            out.insert("aliases".into(), json!(model.aliases));
        }
        _ => {}
    }
    if let Some(tokens) = model.context_window_max_tokens {
        out.insert("contextWindowMaxTokens".into(), json!(tokens));
    }
    if let Some(options) = &model.thinking_options {
        out.insert(
            "thinkingOptions".into(),
            Value::Array(options.iter().map(thinking_option_json).collect()),
        );
    }
    if let Some(default) = model.default_thinking_option_id {
        out.insert("defaultThinkingOptionId".into(), json!(default.as_str()));
    }
    if model.supports_fast_mode {
        out.insert("metadata".into(), json!({"supportsFastMode": true}));
    }
    match model.compat {
        Some(origin) => {
            if origin.was_default {
                out.insert("isDefault".into(), undefined());
            } else if model.legacy {
                out.insert("legacy".into(), json!(true));
            }
            if !origin.had_aliases_key {
                out.insert("aliases".into(), undefined());
            }
            if !origin.was_default {
                out.insert("isDefault".into(), undefined());
            }
            out.insert("isSelectable".into(), json!(false));
        }
        None => {
            if model.is_default {
                out.insert("isDefault".into(), json!(true));
            } else if model.legacy {
                out.insert("legacy".into(), json!(true));
            }
        }
    }
    Value::Object(out)
}

// The napi bridge's signatures (`rust-anything bridge`): the functions below are the JSON
// boundary of the pure functions above. They exist so the recorded TypeScript behavior can be
// diffed against this file.

pub fn supports_claude_ultracode_effort(
    effort_levels: Option<Vec<String>>,
) -> Result<bool, String> {
    Ok(effort_levels.is_some_and(|levels| levels.iter().any(|level| level == "xhigh")))
}

pub fn get_claude_manifest_models(
    claude_code_version: Option<String>,
) -> Result<Vec<Value>, String> {
    Ok(manifest_models(claude_code_version.as_deref())
        .iter()
        .map(model_definition_json)
        .collect())
}

pub fn parse_claude_code_version(value: String) -> Result<Option<Value>, String> {
    Ok(parse_code_version(&value).map(|parts| Value::Array(parts.map(json_number).to_vec())))
}

/// A JS number on the wire: whole numbers are written as integers.
fn json_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

pub fn supports_independent_claude_ultracode(version: Option<String>) -> Result<bool, String> {
    Ok(supports_independent_ultracode(version.as_deref()))
}

pub fn supports_claude_mcp_servers_via_initialize(version: Option<String>) -> Result<bool, String> {
    Ok(supports_mcp_servers_via_initialize(version.as_deref()))
}

pub fn is_claude_manifest_model_id(model_id: String) -> Result<bool, String> {
    Ok(is_manifest_model_id(&model_id))
}

pub fn normalize_claude_manifest_model_id(value: Option<String>) -> Result<Option<String>, String> {
    Ok(normalize_manifest_model_id(value.as_deref()))
}

pub fn normalize_claude_runtime_model_id(value: Option<String>) -> Result<Option<String>, String> {
    Ok(normalize_runtime_model_id(value.as_deref()))
}

pub fn is_listed_claude_model(model_id: Option<String>) -> Result<bool, String> {
    Ok(is_listed_model(model_id.as_deref()))
}

pub fn format_claude_model_label_from_id(id: String) -> Result<Option<String>, String> {
    Ok(format_model_label_from_id(&id))
}

pub fn is_standard_first_party_claude_id(id: String) -> Result<bool, String> {
    Ok(is_standard_first_party_id(&id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The manifest rows as `model-manifest.ts` writes them, read from the TypeScript source. A
    /// row is the text from its `{` line to its `},` line; keys are `name: value,` lines.
    fn typescript_rows() -> Vec<Vec<(String, String)>> {
        let source = include_str!(
            "../../../../../../packages/server/src/server/agent/providers/claude/model-manifest.ts"
        );
        let body = source
            .split("export const CLAUDE_MODEL_MANIFEST = [")
            .nth(1)
            .and_then(|rest| rest.split("] as const satisfies").next())
            .expect("manifest array in model-manifest.ts");
        let mut rows = Vec::new();
        let mut current: Option<Vec<(String, String)>> = None;
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed == "{" {
                current = Some(Vec::new());
            } else if trimmed == "}," {
                rows.extend(current.take());
            } else if let Some(row) = current.as_mut()
                && let Some((key, value)) = trimmed.trim_end_matches(',').split_once(": ")
                && !trimmed.starts_with("//")
            {
                row.push((key.to_string(), value.to_string()));
            }
        }
        rows
    }

    fn value<'a>(row: &'a [(String, String)], key: &str) -> Option<&'a str> {
        row.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn unquote(text: &str) -> String {
        text.trim_matches('"').to_string()
    }

    fn levels_name(levels: &str) -> Option<&'static [Effort]> {
        match levels {
            "CLAUDE_EFFORT_LEVELS.xhigh" => Some(EFFORTS_XHIGH),
            "CLAUDE_EFFORT_LEVELS.standard" => Some(EFFORTS_STANDARD),
            _ => None,
        }
    }

    /// Fails when the Rust table and `CLAUDE_MODEL_MANIFEST` differ, so an upstream sync that
    /// changes the manifest must regenerate `MANIFEST`.
    #[test]
    fn manifest_matches_typescript() {
        let rows = typescript_rows();
        assert_eq!(rows.len(), MANIFEST.len(), "row count");
        for (row, entry) in rows.iter().zip(MANIFEST) {
            let id = unquote(value(row, "id").expect("id"));
            assert_eq!(id, entry.id);
            assert_eq!(unquote(value(row, "label").expect("label")), entry.label);
            assert_eq!(
                unquote(value(row, "description").expect("description")),
                entry.description
            );
            let aliases: Vec<String> = value(row, "aliases")
                .map(|list| {
                    list.trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .map(|a| unquote(a.trim()))
                        .filter(|a| !a.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            assert_eq!(aliases, entry.aliases, "aliases of {id}");
            assert_eq!(
                value(row, "defaultPriority").map(|p| p.parse::<u32>().expect("priority")),
                entry.default_priority,
                "priority of {id}"
            );
            assert_eq!(
                value(row, "minimumClaudeCodeVersion")
                    .map(unquote)
                    .as_deref(),
                entry.minimum_claude_code_version,
                "minimum version of {id}"
            );
            assert_eq!(
                value(row, "contextWindowMaxTokens")
                    .map(|t| t.replace('_', "").parse::<u64>().expect("window")),
                entry.context_window_max_tokens,
                "window of {id}"
            );
            assert_eq!(
                value(row, "effortLevels").and_then(levels_name),
                entry.effort_levels,
                "levels of {id}"
            );
            assert_eq!(
                value(row, "defaultThinkingOptionId")
                    .map(unquote)
                    .as_deref()
                    .and_then(Effort::parse),
                entry.default_thinking_option_id,
                "default thinking of {id}"
            );
            assert_eq!(
                value(row, "supportsThinkingDisabled") == Some("true"),
                entry.supports_thinking_disabled,
                "thinking off of {id}"
            );
            assert_eq!(
                value(row, "supportsFastMode") == Some("true"),
                entry.supports_fast_mode,
                "fast mode of {id}"
            );
            assert_eq!(
                value(row, "legacy") == Some("true"),
                entry.legacy,
                "legacy of {id}"
            );
        }
    }

    /// The JSON boundary agrees with the typed functions it wraps.
    #[test]
    fn json_boundary_matches_the_typed_functions() {
        let models = get_claude_manifest_models(Some("2.1.357".into())).unwrap();
        assert_eq!(models.len(), manifest_models(Some("2.1.357")).len());
        assert_eq!(
            parse_claude_code_version("2.1.357 (Claude Code)".into()).unwrap(),
            Some(json!([2, 1, 357]))
        );
        assert_eq!(
            normalize_claude_manifest_model_id(Some("Opus-5-6".into())).unwrap(),
            Some("claude-opus-5-6".into())
        );
        assert_eq!(
            normalize_claude_runtime_model_id(Some("us.anthropic.claude-sonnet-5-6-v1:0".into()))
                .unwrap(),
            Some("claude-sonnet-5-6".into())
        );
        assert!(is_claude_manifest_model_id("claude-haiku-5-5".into()).unwrap());
        assert!(is_listed_claude_model(Some("openrouter/claude-haiku-5-5".into())).unwrap());
        assert_eq!(
            format_claude_model_label_from_id("claude-opus-5-6".into()).unwrap(),
            Some("Opus 5.6".into())
        );
        assert!(is_standard_first_party_claude_id("claude-sonnet-5-6".into()).unwrap());
        assert!(supports_claude_ultracode_effort(Some(vec!["xhigh".into()])).unwrap());
        assert!(!supports_independent_claude_ultracode(Some("2.1.283".into())).unwrap());
        assert!(!supports_claude_mcp_servers_via_initialize(Some("2.1.325".into())).unwrap());
    }

    #[test]
    fn effort_levels_parse_only_the_five_levels() {
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert_eq!(Effort::parse(level).map(Effort::as_str), Some(level));
        }
        assert_eq!(Effort::parse("off"), None);
        assert_eq!(Effort::parse("ultracode"), None);
        assert_eq!(Effort::parse("High"), None);
    }

    #[test]
    fn version_comparison_treats_unparseable_as_lower() {
        assert!(supports_independent_ultracode(None));
        assert!(supports_independent_ultracode(Some("2.1.284")));
        assert!(!supports_independent_ultracode(Some("2.1.283")));
        assert!(!supports_independent_ultracode(Some("not a version")));
        assert!(supports_mcp_servers_via_initialize(None));
        assert!(!supports_mcp_servers_via_initialize(Some("2.1.325")));
    }

    #[test]
    fn parses_only_labelled_or_bare_versions_as_the_typescript_does() {
        assert_eq!(
            parse_code_version("claude 2.1.357 (Claude Code)"),
            Some([2.0, 1.0, 357.0])
        );
        // The labelled version wins over an earlier bare one.
        assert_eq!(
            parse_code_version("wrapper 9.9.9 - 1.2.3 (Claude Code)"),
            Some([1.0, 2.0, 3.0])
        );
        assert_eq!(parse_code_version("version 1.2.3"), Some([1.0, 2.0, 3.0]));
        assert!(names_claude_code("2.1.357 (Claude Code)"));
        assert!(!names_claude_code("2.1.357"));
    }

    #[test]
    fn normalizes_ids_and_aliases() {
        assert_eq!(
            normalize_manifest_model_id(Some("  claude-opus-5-6 ")),
            Some("claude-opus-5-6".into())
        );
        assert_eq!(
            normalize_manifest_model_id(Some("Opus-5-6")),
            Some("claude-opus-5-6".into())
        );
        assert_eq!(
            normalize_manifest_model_id(Some("claude-opus-4-8-20250101[1m]")),
            Some("claude-opus-4-8[1m]".into())
        );
        // Fable 5 has only a 1M alias; the retired suffixed spelling normalizes to the row.
        assert_eq!(
            normalize_manifest_model_id(Some("claude-fable-5[1m]")),
            Some("claude-fable-5".into())
        );
        assert_eq!(normalize_manifest_model_id(Some("unknown-model")), None);
        assert_eq!(normalize_manifest_model_id(None), None);
        assert_eq!(
            normalize_runtime_model_id(Some("us.anthropic.claude-sonnet-5-6-v1:0")),
            Some("claude-sonnet-5-6".into())
        );
        assert!(is_listed_model(Some("openrouter/claude-haiku-5-5")));
        assert!(!is_listed_model(Some("gpt-5")));
    }

    #[test]
    fn labels_follow_the_id() {
        assert_eq!(
            format_model_label_from_id("claude-opus-5-6"),
            Some("Opus 5.6".into())
        );
        assert_eq!(
            format_model_label_from_id("claude-opus-4-8[1m]"),
            Some("Opus 4.8 1M".into())
        );
        assert_eq!(
            format_model_label_from_id("claude-haiku-3"),
            Some("Haiku 3".into())
        );
        assert_eq!(format_model_label_from_id("gpt-5"), None);
        assert!(is_standard_first_party_id("claude-sonnet-5-6"));
        assert!(!is_standard_first_party_id("Claude-sonnet-5-6"));
    }

    #[test]
    fn one_million_sibling_is_the_bracketed_id_only() {
        assert_eq!(
            manifest_one_million_sibling("claude-opus-4-8").map(|e| e.id),
            Some("claude-opus-4-8[1m]")
        );
        assert!(manifest_one_million_sibling("claude-opus-4-8[1m]").is_none());
        assert!(manifest_one_million_sibling("claude-haiku-4-5").is_none());
    }

    #[test]
    fn custom_models_get_every_level_unless_the_manifest_knows_them() {
        assert_eq!(
            custom_model_thinking(Some("my-model")),
            (&Effort::ALL[..], true)
        );
        assert_eq!(
            custom_model_thinking(Some("claude-opus-5-6")),
            (EFFORTS_XHIGH, false)
        );
        assert_eq!(
            custom_model_thinking(Some("claude-opus-4-6")),
            (EFFORTS_STANDARD, false)
        );
    }

    #[test]
    fn default_model_is_the_highest_positive_priority_first_row() {
        let catalog = resolve_manifest_catalog(Some("2.1.357"));
        let defaults: Vec<&str> = catalog
            .models
            .iter()
            .filter(|m| m.is_default)
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(defaults, vec!["claude-opus-5-6"]);
        let older = resolve_manifest_catalog(Some("2.1.100"));
        assert_eq!(
            older
                .models
                .iter()
                .filter(|m| m.is_default)
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["claude-opus-4-8"]
        );
    }

    #[test]
    fn compat_copies_keep_the_row_key_order_and_are_not_selectable() {
        let catalog = resolve_manifest_catalog(Some("2.1.357"));
        let copy = catalog
            .models
            .iter()
            .find(|m| m.id == "claude-fable-5[1m]")
            .expect("compat copy");
        assert!(copy.compat.is_some());
        let json = model_definition_json(copy);
        assert_eq!(json["aliases"], json!({"$undefined": true}));
        assert_eq!(json["isSelectable"], json!(false));
        assert_eq!(json["legacy"], json!(true));
    }
}
