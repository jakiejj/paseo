use super::*;

/// What the TS daemon's installer writes for [`USER_CLAUDE`] (generated with
/// `installRegisteredAgentHooks` from packages/server).
const TS_CLAUDE: &str = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "say done"
          }
        ]
      },
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude Stop; fi",
            "timeout": 10
          }
        ]
      }
    ],
    "PreCompact": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "x"
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude UserPromptSubmit; fi",
            "timeout": 10
          }
        ]
      }
    ],
    "StopFailure": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude StopFailure; fi",
            "timeout": 10
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude SessionEnd; fi",
            "timeout": 10
          }
        ]
      }
    ],
    "Notification": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude Notification; fi",
            "timeout": 10
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks claude PostToolUse; fi",
            "timeout": 10
          }
        ]
      }
    ]
  },
  "env": {
    "A": "1"
  }
}
"#;

/// What the TS daemon writes to an empty `~/.codex/hooks.json`.
const TS_CODEX: &str = r#"{
  "hooks": {
    "UserPromptSubmit": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks codex UserPromptSubmit; fi",
            "commandWindows": "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" hooks codex UserPromptSubmit) else (paseo hooks codex UserPromptSubmit)) else (exit /b 0)",
            "timeout": 10
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks codex PreToolUse; fi",
            "commandWindows": "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" hooks codex PreToolUse) else (paseo hooks codex PreToolUse)) else (exit /b 0)",
            "timeout": 10
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks codex PostToolUse; fi",
            "commandWindows": "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" hooks codex PostToolUse) else (paseo hooks codex PostToolUse)) else (exit /b 0)",
            "timeout": 10
          }
        ]
      }
    ],
    "PermissionRequest": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks codex PermissionRequest; fi",
            "commandWindows": "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" hooks codex PermissionRequest) else (paseo hooks codex PermissionRequest)) else (exit /b 0)",
            "timeout": 10
          }
        ]
      }
    ],
    "Stop": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${PASEO_HOOK_CLI:-paseo}\" hooks codex Stop; fi",
            "commandWindows": "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" hooks codex Stop) else (paseo hooks codex Stop)) else (exit /b 0)",
            "timeout": 10
          }
        ]
      }
    ]
  }
}
"#;

const USER_CLAUDE: &str = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "say done"
          }
        ]
      }
    ],
    "PreCompact": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "x"
          }
        ]
      }
    ]
  },
  "env": {
    "A": "1"
  }
}"#;

fn env(home: &Path) -> HookEnv {
    HookEnv {
        home: home.to_path_buf(),
        vars: BTreeMap::new(),
    }
}

fn p(id: &str) -> &'static Provider {
    provider(id).expect("a provider")
}

fn no_input() -> Option<String> {
    None
}

#[test]
fn events_map_as_the_ts_tables() {
    let r = |agent: &str, event: &str| resolve(agent, event, &mut no_input());
    use HookState::*;
    assert_eq!(r("claude", "UserPromptSubmit"), Some(Running));
    for e in ["Stop", "StopFailure", "SessionEnd"] {
        assert_eq!(r("claude", e), Some(Idle));
    }
    assert_eq!(r("Claude", "Stop"), Some(Idle), "agent ids ignore case");
    assert_eq!(r("claude", "stop"), None, "events do not");
    assert_eq!(r("claude", "PreToolUse"), None);
    // An answered permission prompt returns the terminal to working.
    assert_eq!(r("claude", "PostToolUse"), Some(Running));
    for e in ["UserPromptSubmit", "PreToolUse", "PostToolUse"] {
        assert_eq!(r("codex", e), Some(Running));
    }
    assert_eq!(r("codex", "PermissionRequest"), Some(NeedsInput));
    assert_eq!(r("codex", "Stop"), Some(Idle));
    assert_eq!(r("opencode", "session.status.busy"), Some(Running));
    assert_eq!(r("opencode", "session.status.retry"), Some(Running));
    assert_eq!(r("opencode", "session.status.idle"), Some(Idle));
    assert_eq!(r("opencode", "permission.asked"), Some(NeedsInput));
    assert_eq!(r("opencode", "permission.replied"), Some(Running));
    assert_eq!(r("gemini", "Stop"), None);
}

#[test]
fn claude_notification_needs_the_idle_or_permission_prompt() {
    let n = |input: Option<&str>| resolve("claude", "Notification", &mut input.map(str::to_string));
    assert_eq!(
        n(Some(
            r#"{"notification_type":"idle_prompt","message":"waiting"}"#
        )),
        Some(HookState::NeedsInput)
    );
    // Permission dialogs and AskUserQuestion both arrive as permission_prompt.
    assert_eq!(
        n(Some(r#"{"notification_type":"permission_prompt"}"#)),
        Some(HookState::NeedsInput)
    );
    for t in ["elicitation_prompt", "elicitation_response", "auth_success"] {
        let raw = format!(r#"{{"notification_type":"{t}"}}"#);
        assert_eq!(n(Some(&raw)), None, "{t}");
    }
    assert_eq!(n(Some("not json")), None);
    assert_eq!(n(Some("[]")), None);
    assert_eq!(n(None), None);
}

#[test]
fn states_serialize_as_the_wire_names() {
    let s = serde_json::to_string(&[HookState::Running, HookState::Idle, HookState::NeedsInput]);
    assert_eq!(
        s.expect("serializes"),
        r#"["running","idle","needs-input"]"#
    );
}

#[test]
fn every_installed_event_resolves() {
    for p in PROVIDERS {
        for e in p.events {
            let input = Some(r#"{"notification_type":"idle_prompt"}"#.to_string());
            assert!(resolve(p.id, e, &mut { input }).is_some(), "{} {e}", p.id);
            // Commands are built unquoted: ids and events must be shell-safe.
            assert!(
                e.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'),
                "{e}"
            );
        }
    }
}

#[test]
fn hook_without_env_or_with_unknown_event_does_nothing() {
    let full = |k: &str| {
        Some(match k {
            ENV_TERMINAL_ID => "trm_1".to_string(),
            ENV_TOKEN => "t".to_string(),
            // Nothing listens on port 9 of a test machine; an unknown event never gets here.
            ENV_URL => "http://127.0.0.1:9/api/terminal-activity".to_string(),
            _ => return None,
        })
    };
    assert_eq!(run_hook(|_| None, "claude", "Stop", &mut no_input()), None);
    let no_token = |k: &str| (k != ENV_TOKEN).then(|| full(k)).flatten();
    assert_eq!(run_hook(no_token, "claude", "Stop", &mut no_input()), None);
    assert_eq!(run_hook(full, "claude", "Nope", &mut no_input()), None);
    assert_eq!(
        run_hook(full, "claude", "Stop", &mut no_input()),
        None,
        "refused connection"
    );
    assert_eq!(post("not a url", "{}"), None);
}

#[test]
fn claude_install_matches_the_ts_daemon_and_keeps_user_hooks() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    let path = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(path.parent().expect("a parent"))?;
    std::fs::write(&path, USER_CLAUDE)?;
    assert!(install(p("claude"), &e)?.changed);
    assert_eq!(std::fs::read_to_string(&path)?, TS_CLAUDE);
    // Idempotent, also over a file the TS daemon wrote.
    assert!(!install(p("claude"), &e)?.changed);
    assert_eq!(std::fs::read_to_string(&path)?, TS_CLAUDE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
    }
    // Uninstall leaves the user's hooks and keys, in order.
    assert!(uninstall(p("claude"), &e)?.changed);
    assert_eq!(
        std::fs::read_to_string(&path)?,
        Json::parse(USER_CLAUDE).expect("valid JSON").pretty()
    );
    assert!(!uninstall(p("claude"), &e)?.changed);
    Ok(())
}

#[test]
fn codex_install_matches_the_ts_daemon() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    assert!(install(p("codex"), &e)?.changed);
    let path = home.path().join(".codex/hooks.json");
    assert_eq!(std::fs::read_to_string(&path)?, TS_CODEX);
    assert!(!install(p("codex"), &e)?.changed);
    // A hook carrying the marker only in its Windows command is ours too.
    let mut v = Json::parse(&std::fs::read_to_string(&path)?).expect("valid JSON");
    if let Json::Obj(o) = &mut v {
        o.set(
            "hooks",
            Json::parse(r#"{"Stop":[{"hooks":[{"command_windows":"paseo hooks codex Stop"},{"command":"mine"}]}]}"#).expect("valid JSON"),
        );
    }
    std::fs::write(&path, v.pretty())?;
    uninstall(p("codex"), &e)?;
    assert_eq!(
        std::fs::read_to_string(&path)?,
        "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"command\": \"mine\"\n          }\n        ]\n      }\n    ]\n  }\n}\n"
    );
    Ok(())
}

#[test]
fn overrides_pick_the_config_directories() {
    let home = Path::new("/h");
    let mut e = env(home);
    assert_eq!(
        p("claude").install.path(&e),
        home.join(".claude/settings.json")
    );
    assert_eq!(p("codex").install.path(&e), home.join(".codex/hooks.json"));
    assert_eq!(
        p("opencode").install.path(&e),
        home.join(".config/opencode/plugins/paseo-terminal-activity.js")
    );
    e.vars.insert("XDG_CONFIG_HOME".into(), "/x".into());
    assert_eq!(
        p("opencode").install.path(&e),
        Path::new("/x/opencode/plugins/paseo-terminal-activity.js")
    );
    e.vars.insert("OPENCODE_CONFIG_DIR".into(), "/oc".into());
    e.vars.insert("CLAUDE_CONFIG_DIR".into(), "/cl".into());
    e.vars.insert("CODEX_HOME".into(), "/cx".into());
    assert_eq!(
        p("opencode").install.path(&e),
        Path::new("/oc/plugins/paseo-terminal-activity.js")
    );
    assert_eq!(p("claude").install.path(&e), Path::new("/cl/settings.json"));
    assert_eq!(p("codex").install.path(&e), Path::new("/cx/hooks.json"));
}

#[test]
fn opencode_plugin_is_written_once_and_removed() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    assert!(install(p("opencode"), &e)?.changed);
    let path = p("opencode").install.path(&e);
    assert_eq!(std::fs::read_to_string(&path)?, opencode::SOURCE);
    assert!(!install(p("opencode"), &e)?.changed);
    assert!(uninstall(p("opencode"), &e)?.changed);
    assert!(!path.exists());
    Ok(())
}

#[test]
fn a_config_that_is_not_json_is_left_alone() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    let path = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(path.parent().expect("a parent"))?;
    std::fs::write(&path, "{ oops")?;
    assert!(install(p("claude"), &e).is_err());
    assert_eq!(std::fs::read_to_string(&path)?, "{ oops");
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlinked_config_stays_a_symlink() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    let real = home.path().join("dotfiles-settings.json");
    std::fs::write(&real, "{}")?;
    std::fs::create_dir_all(home.path().join(".claude"))?;
    let link = home.path().join(".claude/settings.json");
    std::os::unix::fs::symlink(&real, &link)?;
    install(p("claude"), &e)?;
    assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert!(std::fs::read_to_string(&real)?.contains("hooks claude Stop"));
    Ok(())
}

#[test]
fn the_setting_installs_and_removes_only_what_this_daemon_installed() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let e = env(home.path());
    let state = home.path().join("agent-hooks-installed");
    let claude = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(claude.parent().expect("a parent"))?;
    std::fs::write(&claude, TS_CLAUDE)?;
    // Off, never installed here: the TS daemon's hooks stay.
    apply_setting(false, &e, &state);
    assert_eq!(std::fs::read_to_string(&claude)?, TS_CLAUDE);
    // On: nothing to change for Claude (identical entries), the rest installed.
    apply_setting(true, &e, &state);
    assert!(state.exists());
    assert_eq!(std::fs::read_to_string(&claude)?, TS_CLAUDE);
    assert!(home.path().join(".codex/hooks.json").exists());
    // Off while the TS daemon still wants them: left installed, forgotten here.
    std::fs::create_dir_all(home.path().join(".paseo"))?;
    std::fs::write(
        home.path().join(".paseo/config.json"),
        r#"{"daemon":{"enableTerminalAgentHooks":true}}"#,
    )?;
    apply_setting(false, &e, &state);
    assert!(!state.exists());
    assert_eq!(std::fs::read_to_string(&claude)?, TS_CLAUDE);
    // On, then off with the TS setting off: ours go, the user's stay.
    std::fs::write(
        home.path().join(".paseo/config.json"),
        r#"{"daemon":{"enableTerminalAgentHooks":false}}"#,
    )?;
    apply_setting(true, &e, &state);
    apply_setting(false, &e, &state);
    let left = std::fs::read_to_string(&claude)?;
    assert!(!left.contains("hooks claude"), "{left}");
    assert!(left.contains("say done"));
    assert!(!p("opencode").install.path(&e).exists());
    Ok(())
}

#[test]
fn ts_setting_follows_paseo_home() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let mut e = env(home.path());
    std::fs::create_dir_all(home.path().join("ts"))?;
    std::fs::write(
        home.path().join("ts/config.json"),
        r#"{"daemon":{"enableTerminalAgentHooks":true}}"#,
    )?;
    assert!(!ts_daemon_wants_hooks(&e));
    e.vars.insert("PASEO_HOME".into(), "~/ts".into());
    assert!(ts_daemon_wants_hooks(&e));
    Ok(())
}
