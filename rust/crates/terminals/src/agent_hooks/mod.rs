//! Agent CLI hooks (spec 4.3, docs/terminal-activity.md "Hook reporting").
//!
//! An agent CLI running in a terminal (Claude Code, Codex, OpenCode) calls
//! `paseo hooks <agent> <event>` from its own hook config. The command maps
//! the event to a coarse state and POSTs `{terminalId, token, state}` to
//! the daemon that owns the terminal (`PASEO_TERMINAL_ACTIVITY_URL`).
//!
//! Every provider is one entry in [`PROVIDERS`]: its events, how an event
//! maps to a state, and where its hooks are installed. Adding a provider is
//! adding an entry; the CLI command and the installer are generic.
//!
//! Installed hooks are the TS daemon's, byte for byte: the same command
//! strings, markers and plugin file. Both daemons set `PASEO_HOOK_CLI` per
//! terminal, so one hook entry serves both, and whichever installs second
//! finds the file already current.

mod json;
pub mod opencode;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use json::{Json, Obj};

/// The daemon route hooks report to.
pub const ACTIVITY_PATH: &str = "/api/terminal-activity";

/// Terminal env the hook command reads.
pub const ENV_TERMINAL_ID: &str = "PASEO_TERMINAL_ID";
pub const ENV_TOKEN: &str = "PASEO_ACTIVITY_TOKEN";
pub const ENV_URL: &str = "PASEO_TERMINAL_ACTIVITY_URL";
pub const ENV_HOOK_CLI: &str = "PASEO_HOOK_CLI";

/// What a hook reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookState {
    Running,
    Idle,
    NeedsInput,
}

/// The hook's stdin, read only by events that need it.
pub trait HookInput {
    /// The whole input, or `None` when it is a terminal, unreadable or slow.
    fn read(&mut self) -> Option<String>;
}

impl HookInput for Option<String> {
    fn read(&mut self) -> Option<String> {
        self.take()
    }
}

pub struct Provider {
    pub id: &'static str,
    /// Events the installed config hooks.
    pub events: &'static [&'static str],
    resolve: fn(&str, &mut dyn HookInput) -> Option<HookState>,
    pub install: Install,
}

/// Where a provider's hooks live. The directory is `env_override` when set,
/// else `dir` under the home (or `$XDG_CONFIG_HOME`, default `~/.config`).
pub enum Install {
    /// Command hooks in a JSON config (`{hooks: {<event>: [{matcher, hooks: [...]}]}}`).
    /// Ours are the command hooks whose command contains `marker`.
    ConfigFile {
        dir: &'static str,
        file: &'static str,
        env_override: &'static str,
        marker: &'static str,
        /// Codex runs `commandWindows` on Windows.
        windows: bool,
    },
    /// A whole file we own.
    PluginFile {
        dir: &'static str,
        xdg: bool,
        file: &'static str,
        env_override: &'static str,
        source: &'static str,
    },
}

pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "claude",
        events: &[
            "UserPromptSubmit",
            "Stop",
            "StopFailure",
            "SessionEnd",
            "Notification",
            "PostToolUse",
        ],
        resolve: claude,
        install: Install::ConfigFile {
            dir: ".claude",
            file: "settings.json",
            env_override: "CLAUDE_CONFIG_DIR",
            marker: "hooks claude",
            windows: false,
        },
    },
    Provider {
        id: "codex",
        events: &[
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PermissionRequest",
            "Stop",
        ],
        resolve: codex,
        install: Install::ConfigFile {
            dir: ".codex",
            file: "hooks.json",
            env_override: "CODEX_HOME",
            marker: "hooks codex",
            windows: true,
        },
    },
    Provider {
        id: "opencode",
        events: &[
            "session.status.busy",
            "session.status.retry",
            "session.status.idle",
            "permission.asked",
            "permission.replied",
        ],
        resolve: opencode,
        install: Install::PluginFile {
            dir: "opencode",
            xdg: true,
            file: "plugins/paseo-terminal-activity.js",
            env_override: "OPENCODE_CONFIG_DIR",
            source: opencode::SOURCE,
        },
    },
];

fn claude(event: &str, input: &mut dyn HookInput) -> Option<HookState> {
    match event {
        // PostToolUse returns the terminal to working once a permission prompt is answered.
        "UserPromptSubmit" | "PostToolUse" => Some(HookState::Running),
        "Stop" | "StopFailure" | "SessionEnd" => Some(HookState::Idle),
        // Claude notifies for several reasons; the idle prompt and permission prompts
        // (dialogs and AskUserQuestion) wait on the user.
        "Notification" => {
            let raw = input.read()?;
            let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
            matches!(
                v.get("notification_type")?.as_str()?,
                "idle_prompt" | "permission_prompt"
            )
            .then_some(HookState::NeedsInput)
        }
        _ => None,
    }
}

fn codex(event: &str, _: &mut dyn HookInput) -> Option<HookState> {
    match event {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => Some(HookState::Running),
        "PermissionRequest" => Some(HookState::NeedsInput),
        "Stop" => Some(HookState::Idle),
        _ => None,
    }
}

fn opencode(event: &str, _: &mut dyn HookInput) -> Option<HookState> {
    match event {
        "session.status.busy" | "session.status.retry" | "permission.replied" => {
            Some(HookState::Running)
        }
        "session.status.idle" => Some(HookState::Idle),
        "permission.asked" => Some(HookState::NeedsInput),
        _ => None,
    }
}

pub fn provider(id: &str) -> Option<&'static Provider> {
    let id = id.to_ascii_lowercase();
    PROVIDERS.iter().find(|p| p.id == id)
}

/// The state `agent`'s `event` reports; `None` for unknown agents and
/// events, and for events the input rules out.
pub fn resolve(agent: &str, event: &str, input: &mut dyn HookInput) -> Option<HookState> {
    (provider(agent)?.resolve)(event, input)
}

// ---- `paseo hooks <agent> <event>` ----

/// How long the hook waits for the daemon, per step (connect, write, read).
const POST_TIMEOUT: Duration = Duration::from_millis(500);

/// Run `paseo hooks <agent> <event>`: report to the terminal's daemon.
/// Silent: missing env, unknown agents or events, bad input and an
/// unreachable daemon all do nothing, so a hook never breaks the agent.
/// Returns the daemon's HTTP status when a report was sent.
pub fn run_hook(
    env: impl Fn(&str) -> Option<String>,
    agent: &str,
    event: &str,
    input: &mut dyn HookInput,
) -> Option<u16> {
    let var = |k: &str| env(k).filter(|v| !v.is_empty());
    let terminal_id = var(ENV_TERMINAL_ID)?;
    let token = var(ENV_TOKEN)?;
    let url = var(ENV_URL)?;
    let state = resolve(agent, event, input)?;
    let body = serde_json::json!({ "terminalId": terminal_id, "token": token, "state": state });
    post(&url, &body.to_string())
}

/// POST JSON to an `http://host:port/path` URL; the response status.
pub fn post(url: &str, body: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, "/"),
    };
    let addr = authority.to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&addr, POST_TIMEOUT).ok()?;
    s.set_write_timeout(Some(POST_TIMEOUT)).ok()?;
    s.set_read_timeout(Some(POST_TIMEOUT)).ok()?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut head = [0u8; 64];
    let mut n = 0;
    while n < 12 {
        match s.read(&mut head[n..]).ok()? {
            0 => break,
            k => n += k,
        }
    }
    let line = std::str::from_utf8(&head[..n]).ok()?;
    line.split(' ').nth(1)?.parse().ok()
}

/// The hook's stdin: read once, on a thread, given at most `limit`. Agents
/// pipe a JSON object and close the pipe; a terminal (a person running the
/// command by hand) is never read.
pub struct Stdin {
    pub limit: Duration,
}

impl HookInput for Stdin {
    fn read(&mut self) -> Option<String> {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let ok = std::io::stdin().read_to_string(&mut s).is_ok();
            let _ = tx.send(ok.then_some(s));
        });
        rx.recv_timeout(self.limit).ok().flatten()
    }
}

// ---- installers ----

/// Where config files live: the home directory and the environment overrides.
#[derive(Debug, Clone)]
pub struct HookEnv {
    pub home: PathBuf,
    pub vars: BTreeMap<String, String>,
}

impl HookEnv {
    /// From this process; `None` without a home directory.
    pub fn from_process() -> Option<Self> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)?;
        let vars = [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "OPENCODE_CONFIG_DIR",
            "XDG_CONFIG_HOME",
            "PASEO_HOME",
        ]
        .into_iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
        .collect();
        Some(Self { home, vars })
    }

    fn var(&self, k: &str) -> Option<&str> {
        self.vars
            .get(k)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

impl Install {
    pub fn path(&self, env: &HookEnv) -> PathBuf {
        let (dir, xdg, file, env_override) = match self {
            Install::ConfigFile {
                dir,
                file,
                env_override,
                ..
            } => (dir, false, file, env_override),
            Install::PluginFile {
                dir,
                xdg,
                file,
                env_override,
                ..
            } => (dir, *xdg, file, env_override),
        };
        let base = match env.var(env_override) {
            Some(o) => PathBuf::from(o),
            None if xdg => env
                .var("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| env.home.join(".config"))
                .join(dir),
            None => env.home.join(dir),
        };
        base.join(file)
    }
}

/// The POSIX hook command: a no-op outside a Paseo terminal, else the CLI
/// that terminal's daemon named (`PASEO_HOOK_CLI`), else `paseo`.
pub fn shell_command(provider: &str, event: &str) -> String {
    format!(
        "if [ -n \"$PASEO_TERMINAL_ID\" ]; then \"${{PASEO_HOOK_CLI:-paseo}}\" hooks {provider} {event}; fi"
    )
}

/// The Windows (cmd) equivalent, for Codex's `commandWindows`.
pub fn windows_command(provider: &str, event: &str) -> String {
    let args = format!("hooks {provider} {event}");
    format!(
        "if defined PASEO_TERMINAL_ID (if defined PASEO_HOOK_CLI (\"%PASEO_HOOK_CLI%\" {args}) else (paseo {args})) else (exit /b 0)"
    )
}

/// Hook commands in `hook` that are ours.
fn is_ours(hook: &Obj, marker: &str, windows: bool) -> bool {
    let has = |k: &str| {
        hook.get(k)
            .and_then(Json::as_str)
            .is_some_and(|c| c.contains(marker))
    };
    has("command") || (windows && (has("commandWindows") || has("command_windows")))
}

/// `entries` (an event's matcher groups) without our hooks. As the TS
/// daemon: non-object entries and hooks go, and so does a group left with
/// no hooks, so both produce the same file.
fn without_ours(entries: Option<&Json>, marker: &str, windows: bool) -> Vec<Json> {
    let Some(Json::Arr(entries)) = entries else {
        return vec![];
    };
    entries
        .iter()
        .filter_map(Json::as_obj)
        .filter_map(|entry| {
            let hooks: Vec<Json> = match entry.get("hooks") {
                Some(Json::Arr(h)) => h
                    .iter()
                    .filter_map(Json::as_obj)
                    .filter(|h| !is_ours(h, marker, windows))
                    .cloned()
                    .map(Json::Obj)
                    .collect(),
                _ => vec![],
            };
            if hooks.is_empty() {
                return None;
            }
            let mut entry = entry.clone();
            entry.set("hooks", Json::Arr(hooks));
            Some(Json::Obj(entry))
        })
        .collect()
}

/// `config` with our hooks for every event of `p` (`add`), or with none.
fn edit_config(config: Json, p: &Provider, add: bool) -> Json {
    let Install::ConfigFile {
        marker, windows, ..
    } = &p.install
    else {
        return config;
    };
    let mut config = match config {
        Json::Obj(o) => o,
        _ => Obj::default(),
    };
    let mut hooks = match config.get("hooks") {
        Some(Json::Obj(h)) => h.clone(),
        _ => Obj::default(),
    };
    for event in p.events {
        let mut entries = without_ours(hooks.get(event), marker, *windows);
        if add {
            let mut hook = Obj::from([
                ("type", Json::str("command")),
                ("command", Json::Str(shell_command(p.id, event))),
            ]);
            if *windows {
                hook.set("commandWindows", Json::Str(windows_command(p.id, event)));
            }
            hook.set("timeout", Json::Num(10.into()));
            entries.push(Json::Obj(Obj::from([
                ("matcher", Json::str("")),
                ("hooks", Json::Arr(vec![Json::Obj(hook)])),
            ])));
        }
        if entries.is_empty() {
            hooks.remove(event);
        } else {
            hooks.set(event, Json::Arr(entries));
        }
    }
    config.set("hooks", Json::Obj(hooks));
    Json::Obj(config)
}

/// What an install or uninstall did to one file.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub path: PathBuf,
    pub changed: bool,
}

/// Install `p`'s hooks. Idempotent: an up-to-date file is not rewritten.
pub fn install(p: &Provider, env: &HookEnv) -> std::io::Result<Outcome> {
    let path = p.install.path(env);
    let current = read_optional(&path)?;
    let next = match &p.install {
        Install::PluginFile { source, .. } => with_newline(source),
        Install::ConfigFile { .. } => {
            let config = match &current {
                Some(raw) => Json::parse(raw).map_err(|e| invalid(&path, e))?,
                None => Json::Obj(Obj::default()),
            };
            edit_config(config, p, true).pretty()
        }
    };
    write_if_changed(path, current, next)
}

/// Remove `p`'s hooks: our marked commands, or our plugin file. Other hooks
/// stay; a missing file stays missing.
pub fn uninstall(p: &Provider, env: &HookEnv) -> std::io::Result<Outcome> {
    let path = p.install.path(env);
    let Some(current) = read_optional(&path)? else {
        return Ok(Outcome {
            path,
            changed: false,
        });
    };
    match &p.install {
        Install::PluginFile { .. } => {
            std::fs::remove_file(&path)?;
            Ok(Outcome {
                path,
                changed: true,
            })
        }
        Install::ConfigFile { .. } => {
            let config = Json::parse(&current).map_err(|e| invalid(&path, e))?;
            let next = edit_config(config, p, false).pretty();
            write_if_changed(path, Some(current), next)
        }
    }
}

fn invalid(path: &Path, e: serde_json::Error) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("{}: {e}", path.display()),
    )
}

fn read_optional(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn with_newline(s: &str) -> String {
    if s.ends_with('\n') {
        s.to_string()
    } else {
        format!("{s}\n")
    }
}

/// Write `next` atomically (0600, as the TS daemon) unless the file already
/// holds it. A symlinked config (dotfile managers) is written through, so
/// the link stays.
fn write_if_changed(
    path: PathBuf,
    current: Option<String>,
    next: String,
) -> std::io::Result<Outcome> {
    if current.as_deref().map(with_newline).as_deref() == Some(next.as_str()) {
        return Ok(Outcome {
            path,
            changed: false,
        });
    }
    let target = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    paseo_core::fsutil::write_private(&target, next.as_bytes())?;
    Ok(Outcome {
        path,
        changed: true,
    })
}

/// Bring the agent configs in line with `[terminals] agent_hooks` at
/// startup. On: install every provider and remember that in `state_file`.
/// Off: if this daemon installed them before, remove ours, unless the TS
/// daemon (same hooks, same marker) has its own setting on; then leave them.
/// A failure is logged and skips that provider only.
pub fn apply_setting(enabled: bool, env: &HookEnv, state_file: &Path) {
    if enabled {
        for p in PROVIDERS {
            match install(p, env) {
                Ok(o) if o.changed => {
                    tracing::info!(provider = p.id, path = %o.path.display(), "agent hooks installed")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(provider = p.id, "agent hooks not installed: {e}"),
            }
        }
        if let Err(e) = std::fs::write(state_file, "installed\n") {
            tracing::warn!("agent hooks state {}: {e}", state_file.display());
        }
        return;
    }
    if !state_file.exists() {
        // Never installed by this daemon: someone else's hooks, leave them.
        return;
    }
    if ts_daemon_wants_hooks(env) {
        tracing::info!(
            "agent hooks left installed: the TS daemon's enableTerminalAgentHooks is on"
        );
    } else {
        for p in PROVIDERS {
            match uninstall(p, env) {
                Ok(o) if o.changed => {
                    tracing::info!(provider = p.id, path = %o.path.display(), "agent hooks removed")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(provider = p.id, "agent hooks not removed: {e}"),
            }
        }
    }
    let _ = std::fs::remove_file(state_file);
}

/// The TS daemon's `daemon.enableTerminalAgentHooks`, from
/// `$PASEO_HOME/config.json` (default `~/.paseo`).
pub fn ts_daemon_wants_hooks(env: &HookEnv) -> bool {
    let home = match env.var("PASEO_HOME") {
        Some(h) => match h.strip_prefix("~/") {
            Some(rest) => env.home.join(rest),
            None if h == "~" => env.home.clone(),
            None => PathBuf::from(h),
        },
        None => env.home.join(".paseo"),
    };
    std::fs::read_to_string(home.join("config.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("daemon")?.get("enableTerminalAgentHooks")?.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests;
