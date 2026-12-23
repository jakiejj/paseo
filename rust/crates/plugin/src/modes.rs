//! Which mode a new agent starts in, and how much an agent may grant another one. The rules of
//! TS `create-agent-mode.ts`, over what the providers' plugins declare about their modes
//! ([`crate::ProviderPlugin::mode_permission`]).

use serde::{Deserialize, Serialize};

/// What a mode lets an agent do unasked, least first (TS `AGENT_MODE_PERMISSION_TIERS`).
/// `color_tier` is only how a mode looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    /// Reads and plans.
    Planning,
    /// Asks before it changes anything.
    Safe,
    /// Does some work, such as file edits, unasked.
    Moderate,
    /// Never asks.
    Dangerous,
}

impl PermissionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Safe => "safe",
            Self::Moderate => "moderate",
            Self::Dangerous => "dangerous",
        }
    }
}

/// A provider's own statement about one of its modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModePermission {
    pub tier: PermissionTier,
    /// The provider's no-prompt mode: work nobody watches runs in it (TS `isUnattended`).
    pub unattended: bool,
}

impl ModePermission {
    pub const PLANNING: Self = Self::attended(PermissionTier::Planning);
    pub const SAFE: Self = Self::attended(PermissionTier::Safe);
    pub const MODERATE: Self = Self::attended(PermissionTier::Moderate);
    pub const UNATTENDED: Self = Self {
        tier: PermissionTier::Dangerous,
        unattended: true,
    };

    pub const fn attended(tier: PermissionTier) -> Self {
        Self {
            tier,
            unattended: false,
        }
    }
}

/// A mode a provider offers. `permission` is `None` for one its plugin does not describe, and for
/// every mode of a provider without a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedMode {
    pub id: String,
    pub permission: Option<ModePermission>,
}

/// A provider's mode and what it allows (TS `AgentModePrivilege`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModePrivilege {
    pub provider: String,
    /// `None`: no mode is known, or the provider has none.
    pub mode: Option<String>,
    /// `None`: unclassified.
    pub permission: Option<ModePermission>,
}

impl ModePrivilege {
    pub fn unattended(&self) -> bool {
        self.permission.is_some_and(|p| p.unattended)
    }

    fn label(&self) -> &str {
        self.mode.as_deref().unwrap_or("<default>")
    }
}

/// [`resolve`]'s input (TS `ResolveCreateAgentModeInput`).
#[derive(Debug, Clone, Copy)]
pub struct NewMode<'a> {
    pub requested: Option<&'a str>,
    pub provider: &'a str,
    /// The agent that creates this one.
    pub parent: Option<&'a ModePrivilege>,
    /// Nobody watches the new agent, as in a scheduled run.
    pub unattended: bool,
    /// `None`: not known. An explicit mode then passes unchecked. Empty: the provider has none.
    pub offered: Option<&'a [OfferedMode]>,
}

/// The mode a new agent starts in, `None` for the provider's own default (TS
/// `resolveAndValidateCreateAgentMode`). It does not say whether an agent may grant that mode:
/// check [`check_ceiling`] too.
pub fn resolve(new: NewMode<'_>) -> Result<Option<String>, String> {
    let NewMode {
        requested,
        provider,
        parent,
        offered,
        ..
    } = new;
    let listed = || match offered {
        None => "unknown".to_owned(),
        Some([]) => "(none)".to_owned(),
        Some(modes) => modes
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    if let Some(mode) = requested {
        if offered.is_some_and(|modes| !modes.iter().any(|m| m.id == mode)) {
            return Err(format!(
                "Invalid mode '{mode}' for provider '{provider}'. Available modes: {}",
                listed()
            ));
        }
        return Ok(Some(mode.to_owned()));
    }
    let for_unattended = || {
        offered?
            .iter()
            .find(|m| m.permission.is_some_and(|p| p.unattended))
            .map(|m| m.id.clone())
    };
    let Some(parent) = parent else {
        return Ok(new.unattended.then(for_unattended).flatten());
    };
    if parent.provider == provider {
        return Ok(parent.mode.clone());
    }
    if (new.unattended || parent.unattended())
        && let Some(mode) = for_unattended()
    {
        return Ok(Some(mode));
    }
    if offered.is_some_and(<[_]>::is_empty) {
        return Ok(None);
    }
    Err(format!(
        "cannot inherit mode '{}' from caller (provider '{}') for new agent (provider '{provider}'). Pass an explicit mode. Available modes for '{provider}': {}",
        parent.mode.as_deref().unwrap_or("<none>"),
        parent.provider,
        listed()
    ))
}

/// Whether an agent in `caller` may start or schedule an agent in `target` (TS
/// `checkModeCeiling`). TS applies it only to an agent that changes its own mode, and leaves what
/// an agent creates to its harness. Here an agent cannot pass on more than it has.
pub fn check_ceiling(caller: &ModePrivilege, target: &ModePrivilege) -> Result<(), String> {
    if caller.unattended() {
        return Ok(());
    }
    if target.unattended() {
        return Err(format!(
            "Agent caller in mode '{}' ({}) cannot use unattended mode '{}' ({})",
            caller.label(),
            caller.provider,
            target.label(),
            target.provider
        ));
    }
    if target.mode.is_none() || (caller.provider == target.provider && caller.mode == target.mode) {
        return Ok(());
    }
    match (caller.permission, target.permission) {
        (Some(has), Some(wants)) if wants.tier <= has.tier => Ok(()),
        (Some(_), Some(_)) => Err(format!(
            "Agent caller in mode '{}' ({}) cannot use more permissive mode '{}' ({})",
            caller.label(),
            caller.provider,
            target.label(),
            target.provider
        )),
        _ => Err(format!(
            "Agent caller in constrained mode '{}' ({}) cannot use unclassified mode '{}' ({})",
            caller.label(),
            caller.provider,
            target.label(),
            target.provider
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(modes: &[(&str, Option<ModePermission>)]) -> Vec<OfferedMode> {
        modes
            .iter()
            .map(|(id, permission)| OfferedMode {
                id: (*id).into(),
                permission: *permission,
            })
            .collect()
    }

    fn codex() -> Vec<OfferedMode> {
        offer(&[
            ("auto", Some(ModePermission::MODERATE)),
            ("full-access", Some(ModePermission::UNATTENDED)),
        ])
    }

    fn opencode() -> Vec<OfferedMode> {
        offer(&[
            ("build", Some(ModePermission::MODERATE)),
            ("plan", Some(ModePermission::PLANNING)),
        ])
    }

    fn privilege(
        provider: &str,
        mode: Option<&str>,
        permission: Option<ModePermission>,
    ) -> ModePrivilege {
        ModePrivilege {
            provider: provider.into(),
            mode: mode.map(Into::into),
            permission,
        }
    }

    fn bypass() -> ModePrivilege {
        privilege(
            "claude",
            Some("bypassPermissions"),
            Some(ModePermission::UNATTENDED),
        )
    }

    fn new<'a>(provider: &'a str, offered: Option<&'a [OfferedMode]>) -> NewMode<'a> {
        NewMode {
            requested: None,
            provider,
            parent: None,
            unattended: false,
            offered,
        }
    }

    // TS `create-agent-mode.test.ts`, `resolveAndValidateCreateAgentMode`.
    #[test]
    fn an_explicit_mode_is_checked_against_the_offered_ones() {
        let modes = opencode();
        let ask = |mode| {
            resolve(NewMode {
                requested: Some(mode),
                ..new("opencode", Some(&modes))
            })
        };
        assert_eq!(ask("plan"), Ok(Some("plan".into())));
        assert_eq!(
            ask("bypassPermissions"),
            Err("Invalid mode 'bypassPermissions' for provider 'opencode'. Available modes: build, plan".into())
        );
        let unknown = NewMode {
            requested: Some("default"),
            ..new("zai-custom", None)
        };
        assert_eq!(resolve(unknown), Ok(Some("default".into())));
        // It wins over an unattended parent's.
        let (parent, modes) = (bypass(), codex());
        let explicit = NewMode {
            requested: Some("auto"),
            parent: Some(&parent),
            ..new("codex", Some(&modes))
        };
        assert_eq!(resolve(explicit), Ok(Some("auto".into())));
    }

    #[test]
    fn without_a_caller_only_unattended_work_gets_a_mode() {
        let (modes, attended) = (codex(), opencode());
        assert_eq!(resolve(new("codex", Some(&modes))), Ok(None));
        let run = |provider, offered| {
            resolve(NewMode {
                unattended: true,
                ..new(provider, offered)
            })
        };
        assert_eq!(run("codex", Some(&modes)), Ok(Some("full-access".into())));
        // Nothing to pick: the provider's default.
        assert_eq!(run("opencode", Some(&attended)), Ok(None));
        assert_eq!(run("custom", None), Ok(None));
    }

    #[test]
    fn a_child_on_the_same_provider_takes_the_callers_mode() {
        let parent = bypass();
        let child = |parent| {
            resolve(NewMode {
                parent: Some(parent),
                ..new("claude", None)
            })
        };
        assert_eq!(child(&parent), Ok(Some("bypassPermissions".into())));
        assert_eq!(child(&privilege("claude", None, None)), Ok(None));
    }

    #[test]
    fn a_child_on_another_provider_inherits_only_unattended() {
        let child = |provider, parent: &ModePrivilege, offered| {
            resolve(NewMode {
                parent: Some(parent),
                ..new(provider, offered)
            })
        };
        let (codex, opencode) = (codex(), opencode());
        assert_eq!(
            child("codex", &bypass(), Some(&codex)),
            Ok(Some("full-access".into()))
        );
        // The target has no unattended mode, or its modes are unknown.
        assert_eq!(
            child("opencode", &bypass(), Some(&opencode)),
            Err("cannot inherit mode 'bypassPermissions' from caller (provider 'claude') for new agent (provider 'opencode'). Pass an explicit mode. Available modes for 'opencode': build, plan".into())
        );
        assert!(
            child("zai-custom", &bypass(), None)
                .is_err_and(|e| e.contains("Available modes for 'zai-custom': unknown"))
        );
        // The caller is not unattended.
        for parent in [
            privilege("claude", Some("default"), Some(ModePermission::SAFE)),
            privilege("opencode", None, None),
        ] {
            assert!(child("codex", &parent, Some(&codex)).is_err(), "{parent:?}");
        }
        // The target has no modes at all.
        for parent in [bypass(), privilege("codex", Some("auto"), None)] {
            assert_eq!(child("pi", &parent, Some(&[])), Ok(None));
        }
    }

    // TS `agent-caller-policy.test.ts`, "stops a constrained caller …", and "ranks self mode …".
    #[test]
    fn a_caller_passes_on_no_more_than_it_has() {
        let of = |provider: &str, mode: &str, p| privilege(provider, Some(mode), p);
        let plan = of("claude", "plan", Some(ModePermission::PLANNING));
        let ask = of("claude", "default", Some(ModePermission::SAFE));
        let auto = of("claude", "auto", Some(ModePermission::MODERATE));
        let codex_auto = of("codex", "auto", Some(ModePermission::MODERATE));
        let full = of("codex", "full-access", Some(ModePermission::UNATTENDED));
        let never_asks = of(
            "custom",
            "auto",
            Some(ModePermission::attended(PermissionTier::Dangerous)),
        );
        let unclassified = of("custom", "review", None);
        let other = of("custom", "yolo", None);

        for (caller, target, why) in [
            (&plan, &ask, "more permissive"),
            (&ask, &auto, "more permissive"),
            (&ask, &codex_auto, "more permissive"),
            (&codex_auto, &never_asks, "more permissive"),
            (&auto, &bypass(), "unattended"),
            (&codex_auto, &full, "unattended"),
            // The top tier alone does not make a caller unattended.
            (&never_asks, &full, "unattended"),
            (&unclassified, &full, "unattended"),
            (&auto, &unclassified, "unclassified"),
            (&unclassified, &plan, "unclassified"),
            (&unclassified, &other, "unclassified"),
            // The same id on another provider is another mode.
            (&of("a", "x", None), &of("b", "x", None), "unclassified"),
        ] {
            let got = check_ceiling(caller, target);
            assert!(
                got.as_ref().is_err_and(|e| e.contains(why)),
                "{caller:?} {target:?} {got:?}"
            );
        }
        for (caller, target) in [
            (&ask, &plan),
            (&auto, &codex_auto),
            (&codex_auto, &ask),
            (&unclassified, &unclassified),
            (&plan, &privilege("pi", None, None)),
            (&bypass(), &full),
            (&bypass(), &other),
        ] {
            assert_eq!(
                check_ceiling(caller, target),
                Ok(()),
                "{caller:?} {target:?}"
            );
        }
    }
}
