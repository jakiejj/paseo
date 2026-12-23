//! What a session's options mean: thinking levels, Ultracode, fast mode, and the model change that
//! reconciles them. Port of the option rules of `ClaudeAgentSession` (agent.ts: `setModel`,
//! `setThinkingOption`, `applyEffortToRunningQuery`, `applyOptions`, `resolveUltracodeSetting`,
//! `resolveFastModeSetting`, `resolveThinkingConfig`, `initializeLaunchedQuery`) and of the worker's
//! answers (rs-worker.ts `options` and `setOption`).
//!
//! The functions say what changes and what the running CLI must be told. The transport sends
//! those messages and decides when a new process is needed.

use serde_json::{Map, Value, json};

use super::js;
use super::manifest::{
    Capabilities, DISABLED_THINKING_OPTION_ID, Effort, ULTRACODE_THINKING_OPTION_ID,
};

/// The option state of one session: the fields of `ClaudeAgentSession.config` the options set,
/// plus what the worker reported last (`effort`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OptionState {
    /// `config.model`: `None` is Claude Code's default model.
    pub model: Option<String>,
    /// `lastOptionsModel`: the model of the last launch or change, or the one Claude reported
    /// since. The options shown follow it.
    pub last_model: Option<String>,
    /// `config.thinkingOptionId`: `None` is the default thinking.
    pub thinking: Option<String>,
    /// The worker's `effort`: what it last reported as the thinking level. It starts at
    /// `default` whatever the stored thinking level is.
    pub effort_seen: String,
    /// `providerOptions.fast_mode === true` (the worker's `fast`).
    pub fast_mode: bool,
    /// `providerOptions.ultracode`: `None` is unset.
    pub ultracode: Option<bool>,
    /// `supportsIndependentClaudeUltracode` of the installed Claude Code.
    pub independent_ultracode: bool,
}

/// A model change in progress: what `setModel` keeps to undo it, and what it still has to do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelChange {
    previous_model: Option<String>,
    previous_last_model: Option<String>,
    previous_thinking: Option<String>,
    previous_ultracode: Option<bool>,
    /// `reconciledThinking`: the thinking level the new model falls back to (`Some(None)` is the
    /// default). The next launch must start a new process for it.
    pub reconciled: Option<Option<String>>,
}

/// Port of `isClaudeThinkingOption`.
fn is_thinking_option(value: &str) -> bool {
    value == DISABLED_THINKING_OPTION_ID
        || value == ULTRACODE_THINKING_OPTION_ID
        || Effort::parse(value).is_some()
}

/// `assertClaudeThinkingOptionSupported`: Thinking Off needs a model that takes it.
fn assert_thinking_supported(
    model: Option<&str>,
    thinking: &str,
    caps: &Capabilities,
) -> Result<(), String> {
    if thinking != DISABLED_THINKING_OPTION_ID || caps.supports_thinking_disabled {
        return Ok(());
    }
    Err(format!(
        "Thinking option '{thinking}' is not available for model '{}'",
        model.unwrap_or("default")
    ))
}

impl OptionState {
    /// The state a session opens with (`ClaudeAgentSession` constructor): a stored Ultracode
    /// thinking level turns Ultracode on when the CLI has it as its own control.
    pub(crate) fn open(
        model: Option<String>,
        thinking: Option<String>,
        independent_ultracode: bool,
    ) -> OptionState {
        let ultracode = (independent_ultracode
            && thinking.as_deref() == Some(ULTRACODE_THINKING_OPTION_ID))
        .then_some(true);
        OptionState {
            model,
            last_model: None,
            thinking,
            effort_seen: "default".into(),
            fast_mode: false,
            ultracode,
            independent_ultracode,
        }
    }

    /// `getRuntimeInfo().model`.
    pub(crate) fn shown_model(&self) -> Option<&str> {
        self.last_model.as_deref().or(self.model.as_deref())
    }

    /// The model Claude reports at `init`, as the catalog resolves it (`resolveRuntimeModelId`).
    pub(crate) fn observe_runtime_model(&mut self, resolved: Option<String>) {
        if resolved.is_some() {
            self.last_model = resolved;
        } else if self.last_model.is_none() {
            self.last_model = self.model.clone();
        }
    }

    /// `resolveUltracodeSetting`: the ultracode flag the CLI should run with, `None` when unset.
    pub(crate) fn resolve_ultracode(&self, caps: &Capabilities) -> Option<bool> {
        let thinking = self.thinking.as_deref();
        if !self.independent_ultracode {
            if thinking == Some(ULTRACODE_THINKING_OPTION_ID) {
                return Some(true);
            }
            return self
                .ultracode
                .map(|ultracode| ultracode && thinking == Some("xhigh"));
        }
        let ultracode = self.ultracode?;
        if thinking == Some(ULTRACODE_THINKING_OPTION_ID) {
            return Some(ultracode);
        }
        Some(ultracode && caps.supports_ultracode)
    }

    /// `resolveFastModeSetting`: `None` when the model cannot take fast mode.
    pub(crate) fn resolve_fast_mode(&self, caps: &Capabilities) -> Option<bool> {
        caps.supports_fast_mode.then_some(self.fast_mode)
    }

    /// The `settings` a process is launched with (`buildCliOptions`), as `[key, value]` pairs in
    /// order. `None` when there are none.
    pub(crate) fn launch_settings(&self, caps: &Capabilities) -> Option<Value> {
        let mut settings = Vec::new();
        if let Some(fast) = self.resolve_fast_mode(caps) {
            settings.push(json!(["fastMode", fast]));
        }
        if let Some(ultracode) = self.resolve_ultracode(caps) {
            settings.push(json!(["ultracode", ultracode]));
        }
        (!settings.is_empty()).then_some(Value::Array(settings))
    }

    /// The flag settings a new CLI process gets once it starts (`initializeLaunchedQuery`), or
    /// `None` when there are none.
    pub(crate) fn startup_settings(&self, caps: &Capabilities) -> Option<Value> {
        let fast = self.resolve_fast_mode(caps);
        let ultracode = if self.independent_ultracode {
            self.resolve_ultracode(caps)
        } else {
            None
        };
        if fast.is_none() && ultracode.is_none() {
            return None;
        }
        let mut settings = Map::new();
        if let Some(fast) = fast {
            settings.insert("fastMode".into(), json!(fast));
        }
        if let Some(ultracode) = ultracode {
            settings.insert("ultracode".into(), json!(ultracode));
        }
        Some(Value::Object(settings))
    }

    /// `setThinkingOption` for the worker's `effort` and `thought_level` options. `caps` describe
    /// the current model; the caller applies the returned change.
    ///
    /// Returns the flag settings for a running CLI, or `None` when the next prompt must start a
    /// new process.
    pub(crate) fn set_thinking(
        &mut self,
        caps: &Capabilities,
        thinking_option_id: &str,
    ) -> Result<Option<Value>, String> {
        let normalized = (!js::trim(thinking_option_id).is_empty()).then_some(thinking_option_id);
        let previous = self.thinking.clone();
        match normalized {
            None | Some("default") => self.thinking = None,
            Some(id) if is_thinking_option(id) => {
                assert_thinking_supported(self.model.as_deref(), id, caps)?;
                self.thinking = Some(id.to_string());
                if id == ULTRACODE_THINKING_OPTION_ID && self.ultracode != Some(true) {
                    self.ultracode = Some(true);
                }
            }
            Some(id) => return Err(format!("Unknown thinking option: {id}")),
        }
        // Without Ultracode as its own control, leaving it switches the flag off, which restarts.
        if !self.independent_ultracode
            && normalized != Some(ULTRACODE_THINKING_OPTION_ID)
            && self.ultracode == Some(true)
        {
            self.ultracode = Some(false);
            return Ok(None);
        }
        Ok(self.live_effort_settings(previous.as_deref(), caps))
    }

    /// `applyEffortToRunningQuery`'s rule: a move between two effort levels changes only the
    /// effort, which a running CLI takes as flag settings. Any other move needs a new process.
    fn live_effort_settings(&self, previous: Option<&str>, caps: &Capabilities) -> Option<Value> {
        let previous_effort =
            if self.independent_ultracode && previous == Some(ULTRACODE_THINKING_OPTION_ID) {
                Some("xhigh")
            } else {
                previous
            };
        Effort::parse(previous_effort?)?;
        let effort = Effort::parse(self.thinking.as_deref()?)?;
        let mut settings = Map::new();
        settings.insert("effortLevel".into(), json!(effort.as_str()));
        if let Some(ultracode) = self.resolve_ultracode(caps) {
            settings.insert("ultracode".into(), json!(ultracode));
        }
        Some(Value::Object(settings))
    }

    /// The first half of `setModel`: the model changes, and a thinking level it cannot have is
    /// reconciled. `caps_of` reads a model's capabilities from the current catalog.
    pub(crate) fn begin_model_change(
        &mut self,
        model: Option<String>,
        caps_of: impl Fn(Option<&str>) -> Capabilities,
    ) -> ModelChange {
        let previous_ultracode = self.resolve_ultracode(&caps_of(self.model.as_deref()));
        let previous_thinking = self.thinking.clone();
        // `resolveReconciledThinkingOption`: Thinking Off needs a model that takes it.
        let mut reconciled = None;
        if self.thinking.as_deref() == Some(DISABLED_THINKING_OPTION_ID) {
            let caps = caps_of(model.as_deref());
            if !caps.supports_thinking_disabled {
                let fallback = caps
                    .fallback_thinking_option_id
                    .map(|level| level.as_str().to_string());
                self.thinking = fallback.clone();
                reconciled = Some(fallback);
            }
        }
        ModelChange {
            previous_model: std::mem::replace(&mut self.model, model),
            previous_last_model: self.last_model.clone(),
            previous_thinking,
            previous_ultracode,
            reconciled,
        }
    }

    /// Claude did not take the model: back to the one before.
    pub(crate) fn undo_model_change(&mut self, change: ModelChange) {
        self.model = change.previous_model;
        self.last_model = change.previous_last_model;
        self.thinking = change.previous_thinking;
    }

    /// Claude runs the new model. The worker reports a reconciled level as its `effort`
    /// (`thinking_option_changed`). Returns the ultracode setting to apply, when it changed.
    pub(crate) fn model_changed(
        &mut self,
        change: &ModelChange,
        caps: &Capabilities,
    ) -> Option<Value> {
        if let Some(thinking) = &change.reconciled {
            self.effort_seen = thinking.clone().unwrap_or_else(|| "default".into());
        }
        let ultracode = self.resolve_ultracode(caps);
        (ultracode != change.previous_ultracode && self.ultracode.is_some())
            .then(|| json!({"ultracode": ultracode.unwrap_or(false)}))
    }

    /// The fast-mode setting to apply after a model change, when fast mode is on.
    pub(crate) fn fast_mode_after_model_change(&self, caps: &Capabilities) -> Option<Value> {
        self.fast_mode
            .then(|| json!({"fastMode": caps.supports_fast_mode}))
    }

    /// `applyOptions({fast_mode})` for the worker's `fast-mode`: the flag settings for the change,
    /// or nothing when it does not change. Fails when the model cannot take fast mode.
    pub(crate) fn plan_fast_mode(
        &self,
        enabled: bool,
        caps: &Capabilities,
    ) -> Result<Option<Value>, String> {
        if enabled && !caps.supports_fast_mode {
            return Err(format!(
                "Claude fast mode is not available for model '{}'",
                self.model.as_deref().unwrap_or("default")
            ));
        }
        Ok((enabled != self.fast_mode).then(|| json!({"fastMode": enabled})))
    }

    /// The worker's `options` for the session: the thinking level it shows and the fast-mode
    /// control, with the levels of the current model.
    pub(crate) fn config_options(
        &self,
        levels: &[super::manifest::ThinkingOption],
        caps: &Capabilities,
    ) -> Value {
        // Ultracode shows as `xhigh` or as its own level, as `getRuntimeInfo` reports it.
        let reported = if self.independent_ultracode
            && self.thinking.as_deref() == Some(ULTRACODE_THINKING_OPTION_ID)
        {
            Some("xhigh")
        } else if !self.independent_ultracode
            && self.thinking.as_deref() == Some("xhigh")
            && self.ultracode == Some(true)
        {
            Some(ULTRACODE_THINKING_OPTION_ID)
        } else {
            None
        };
        let current_effort = reported.unwrap_or(self.effort_seen.as_str());
        let mut effort_options = vec![json!({"value": "default", "name": "Default"})];
        effort_options.extend(
            levels
                .iter()
                .map(|level| json!({"value": level.id, "name": level.label})),
        );
        let mut fast_options = Vec::new();
        if caps.supports_fast_mode {
            fast_options.push(json!({"value": "on", "name": "On"}));
        }
        fast_options.push(json!({"value": "off", "name": "Off"}));
        json!([
            {"id": "effort", "category": "thought_level", "name": "Thinking", "type": "select",
             "currentValue": current_effort, "options": effort_options},
            {"id": "fast-mode", "name": "Fast mode", "type": "select",
             "currentValue": if self.fast_mode { "on" } else { "off" }, "options": fast_options},
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::{CapabilityInput, ThinkingOption, create_capabilities};
    use super::*;

    /// Opus 5.6: effort levels with xhigh, no fast mode, no thinking off.
    fn opus() -> Capabilities {
        create_capabilities(CapabilityInput {
            effort_levels: Some(vec![
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ]),
            default_thinking_option_id: Some(Effort::Medium),
            supports_thinking_disabled: false,
            supports_fast_mode: false,
            context_window_max_tokens: Some(1_000_000),
        })
    }

    /// Opus 5: thinking off and fast mode.
    fn opus_five() -> Capabilities {
        Capabilities {
            supports_thinking_disabled: true,
            supports_fast_mode: true,
            ..opus()
        }
    }

    fn state(thinking: Option<&str>, independent: bool) -> OptionState {
        OptionState::open(
            Some("claude-opus-5-6".into()),
            thinking.map(String::from),
            independent,
        )
    }

    #[test]
    fn a_stored_ultracode_level_turns_ultracode_on_when_the_cli_has_it_as_a_control() {
        assert_eq!(state(Some("ultracode"), true).ultracode, Some(true));
        assert_eq!(state(Some("ultracode"), false).ultracode, None);
        assert_eq!(state(Some("medium"), true).effort_seen, "default");
    }

    #[test]
    fn startup_settings_carry_fast_mode_and_ultracode_only_when_they_apply() {
        let mut opts = state(None, true);
        assert_eq!(
            opts.startup_settings(&opus()),
            None,
            "no fast mode for this model, no ultracode set"
        );
        opts.fast_mode = true;
        assert_eq!(
            opts.startup_settings(&opus_five()),
            Some(json!({"fastMode": true}))
        );
        opts.ultracode = Some(false);
        assert_eq!(
            opts.startup_settings(&opus_five()),
            Some(json!({"fastMode": true, "ultracode": false}))
        );
        assert_eq!(
            opts.startup_settings(&opus()),
            Some(json!({"ultracode": false}))
        );
    }

    #[test]
    fn ultracode_resolves_per_cli_and_model() {
        let mut opts = state(Some("high"), true);
        assert_eq!(opts.resolve_ultracode(&opus()), None);
        opts.ultracode = Some(true);
        assert_eq!(opts.resolve_ultracode(&opus()), Some(true));
        assert_eq!(
            opts.resolve_ultracode(&create_capabilities(CapabilityInput::default())),
            Some(false)
        );
        let mut old = state(Some("xhigh"), false);
        old.ultracode = Some(true);
        assert_eq!(old.resolve_ultracode(&opus()), Some(true));
        old.thinking = Some("high".into());
        assert_eq!(old.resolve_ultracode(&opus()), Some(false));
    }

    #[test]
    fn a_move_between_effort_levels_is_applied_to_the_running_cli() {
        let mut opts = state(Some("medium"), true);
        let live = opts.set_thinking(&opus(), "high").unwrap();
        assert_eq!(live, Some(json!({"effortLevel": "high"})));
        // Leaving the default is not an effort level move: a new process starts.
        let mut from_default = state(None, true);
        assert_eq!(from_default.set_thinking(&opus(), "high").unwrap(), None);
        // So is switching thinking off.
        let mut to_off = state(Some("high"), true);
        assert_eq!(to_off.set_thinking(&opus_five(), "off").unwrap(), None);
    }

    #[test]
    fn set_thinking_refuses_unknown_levels_and_reports_them_as_the_worker_does() {
        let mut opts = state(None, true);
        assert_eq!(
            opts.set_thinking(&opus(), "turbo"),
            Err("Unknown thinking option: turbo".to_string())
        );
        assert_eq!(opts.set_thinking(&opus(), "default"), Ok(None));
        assert_eq!(opts.thinking, None);
    }

    #[test]
    fn leaving_ultracode_without_its_control_switches_the_flag_off_and_relaunches() {
        let mut opts = state(Some("ultracode"), false);
        opts.ultracode = Some(true);
        assert_eq!(opts.set_thinking(&opus(), "high").unwrap(), None);
        assert_eq!(opts.ultracode, Some(false));
    }

    #[test]
    fn launch_settings_carry_ultracode_even_without_its_own_control() {
        let old = state(Some("ultracode"), false);
        assert_eq!(
            old.launch_settings(&opus()),
            Some(json!([["ultracode", true]]))
        );
        assert_eq!(old.startup_settings(&opus()), None);
        let new = state(Some("ultracode"), true);
        assert_eq!(
            new.launch_settings(&opus_five()),
            Some(json!([["fastMode", false], ["ultracode", true]]))
        );
        assert_eq!(state(None, true).launch_settings(&opus()), None);
    }

    #[test]
    fn a_model_without_thinking_off_falls_back_until_the_change_is_undone() {
        let mut opts = state(Some("off"), true);
        opts.model = Some("claude-opus-5".into());
        opts.effort_seen = "off".into();
        let before = opts.clone();
        let change = opts.begin_model_change(Some("claude-opus-5-6".into()), |model| {
            if model == Some("claude-opus-5-6") {
                opus()
            } else {
                opus_five()
            }
        });
        assert_eq!(change.reconciled, Some(Some("medium".into())));
        assert_eq!(opts.thinking.as_deref(), Some("medium"));
        let mut undone = opts.clone();
        undone.undo_model_change(change.clone());
        assert_eq!(undone, before);
        assert_eq!(opts.model_changed(&change, &opus()), None);
        assert_eq!(opts.effort_seen, "medium");
    }

    #[test]
    fn fast_mode_is_planned_and_refused_by_model() {
        let opts = state(None, true);
        assert_eq!(
            opts.plan_fast_mode(true, &opus()),
            Err("Claude fast mode is not available for model 'claude-opus-5-6'".to_string())
        );
        assert_eq!(opts.plan_fast_mode(false, &opus()), Ok(None));
        assert_eq!(
            opts.plan_fast_mode(true, &opus_five()),
            Ok(Some(json!({"fastMode": true})))
        );
    }

    #[test]
    fn a_model_change_sends_fast_mode_only_while_it_is_on() {
        let mut opts = state(None, true);
        assert_eq!(opts.fast_mode_after_model_change(&opus()), None);
        opts.fast_mode = true;
        assert_eq!(
            opts.fast_mode_after_model_change(&opus()),
            Some(json!({"fastMode": false}))
        );
        assert_eq!(
            opts.fast_mode_after_model_change(&opus_five()),
            Some(json!({"fastMode": true}))
        );
    }

    #[test]
    fn a_model_change_sends_ultracode_only_when_it_resolves_differently() {
        let mut opts = state(Some("high"), true);
        opts.ultracode = Some(true);
        let none = || create_capabilities(CapabilityInput::default());
        let caps_of = |model: Option<&str>| if model.is_none() { none() } else { opus() };
        let change = opts.begin_model_change(None, caps_of);
        assert_eq!(
            opts.model_changed(&change, &none()),
            Some(json!({"ultracode": false}))
        );
        let change = opts.begin_model_change(None, caps_of);
        assert_eq!(opts.model_changed(&change, &none()), None);
    }

    #[test]
    fn the_shown_model_is_the_one_claude_reported() {
        let mut opts = state(None, true);
        assert_eq!(opts.shown_model(), Some("claude-opus-5-6"));
        opts.observe_runtime_model(Some("claude-fable-5-2".into()));
        opts.observe_runtime_model(None);
        assert_eq!(opts.shown_model(), Some("claude-fable-5-2"));
    }

    #[test]
    fn config_options_show_the_levels_and_the_reported_level() {
        let mut opts = state(Some("ultracode"), true);
        opts.ultracode = Some(true);
        opts.effort_seen = "ultracode".into();
        let levels = [ThinkingOption {
            id: "xhigh",
            label: "Extra High",
            is_default: false,
            replaces_thinking_option_id: Some("ultracode"),
        }];
        let value = opts.config_options(&levels, &opus_five());
        assert_eq!(value[0]["currentValue"], json!("xhigh"));
        assert_eq!(
            value[0]["options"][1],
            json!({"value": "xhigh", "name": "Extra High"})
        );
        assert_eq!(value[1]["currentValue"], json!("off"));
        assert_eq!(
            value[1]["options"],
            json!([{"value": "on", "name": "On"}, {"value": "off", "name": "Off"}])
        );
        assert_eq!(
            opts.config_options(&levels, &opus())[1]["options"],
            json!([{"value": "off", "name": "Off"}])
        );
    }
}
