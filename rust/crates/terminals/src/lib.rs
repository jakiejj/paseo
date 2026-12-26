//! PTY terminals, screen emulation, activity tracking and scripts (spec §4, 5.3). Method names: API.md.

mod activity;
mod activity_route;
pub mod agent_hooks;
pub mod holder;
mod holder_client;
pub mod holder_proto;
mod manager;
mod output;
mod procs;
mod reader;
mod screen;
mod session;
mod shell;
mod store;
mod workspace;

use futures::StreamExt;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use paseo_core::Permission;
use paseo_core::protocol::types::AttentionKind;
use paseo_core::protocol::types::Terminal;
use paseo_core::{
    ApiError, ApiResult, Ctx, Done, Empty, MethodOpts, Registry, attention, internal,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use holder_client::{HolderSettings, Launch, end_all as end_all_held};
use manager::{Cursor, ResizeIntent, Spec, TerminalsConfig};
pub use manager::{HolderStatus, Manager};
pub use store::MIGRATIONS;

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateParams {
    /// Existing workspace, or resolve it from an absolute cwd.
    #[serde(default)]
    workspace_id: Option<String>,
    /// Program to run instead of the login shell. Clients only.
    #[serde(default)]
    command: Option<String>,
    /// Clients only.
    #[serde(default)]
    args: Option<Vec<String>>,
    /// Absolute, or relative to the workspace. Defaults to the workspace
    /// directory. For agents it must be inside the workspace.
    #[serde(default)]
    cwd: Option<String>,
    /// Clients only.
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    /// 1 to 1000 (default 80).
    #[serde(default)]
    cols: Option<u16>,
    /// 1 to 500 (default 24).
    #[serde(default)]
    rows: Option<u16>,
    /// Trimmed, 1 to 200 characters. Without it the title follows the
    /// program's window title (OSC 0/2), else the program's name.
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct ListParams {
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct IdParams {
    id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RenameParams {
    id: String,
    /// New title; surrounding whitespace is trimmed.
    title: String,
}

/// Longest terminal title accepted in UTF-16 code units.
const MAX_TITLE: usize = 200;

/// A title trimmed, 1 to [`MAX_TITLE`] characters.
fn check_title(title: &str) -> ApiResult<String> {
    // ECMAScript trim includes the BOM and excludes NEXT LINE.
    let title =
        title.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    if title.is_empty() {
        return Err(ApiError::bad_request("Title is required"));
    }
    if title.encode_utf16().count() > MAX_TITLE {
        return Err(ApiError::bad_request("Title is too long"));
    }
    Ok(title.to_string())
}

#[derive(Debug, Deserialize, JsonSchema)]
struct InputParams {
    id: String,
    /// UTF-8 text sent as typed. The MCP tool decodes the escapes `\r` (Enter), `\n`, `\t`,
    /// `\\`, `\xHH` and `\uHHHH` (`\u0003` is Ctrl-C); a backslash before anything else is
    /// sent as is. Clients send raw keystrokes.
    data: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResizeParams {
    id: String,
    /// 1 to 1000.
    cols: u16,
    /// 1 to 500.
    rows: u16,
    /// `claim` (default) on focus or direct interaction takes the size;
    /// `update` on a layout change applies only from the client that claimed last.
    #[serde(default)]
    intent: ResizeIntent,
    /// Stable id of the resizing client (one per app pane or CLI attach), for `update`.
    #[serde(default)]
    client: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CaptureParams {
    id: String,
    /// History lines to include above the screen in `text` (default 0).
    #[serde(default)]
    scrollback: Option<usize>,
    /// First line of `lines`, an index into the whole buffer (history then
    /// screen); negative counts from the end. Default: the first line.
    #[serde(default)]
    start: Option<i64>,
    /// Last line of `lines` (inclusive), as `start`. Default: the last line.
    #[serde(default)]
    end: Option<i64>,
    /// Plain `lines` (default true); false keeps their SGR attributes.
    #[serde(default)]
    strip_ansi: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct CaptureResult {
    text: String,
    cols: u16,
    rows: u16,
    cursor: Cursor,
    /// Lines of the buffer; only when `start`, `end` or `strip_ansi` is given.
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<Vec<String>>,
    /// Lines in the whole buffer: history plus screen rows.
    total_lines: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WorkspaceParams {
    workspace_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct KillWorkspaceResult {
    /// Terminals stopped and forgotten.
    removed: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScriptParams {
    workspace_id: String,
    name: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ScriptInfo {
    name: String,
    command: String,
    /// The running instance, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_id: Option<String>,
}

fn default_shell() -> (String, Vec<String>) {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    (shell, vec!["-l".into()])
}

/// A script runs in the user's shell the way a terminal starts it (login),
/// and interactive, so the rc files a typed command would see (nvm, asdf,
/// aliases) apply. With `-c` the shell exits with the command's status, so
/// the terminal's exit is the script's. No shell integration: the marks are
/// printed by prompt hooks, and a `-c` shell never draws a prompt.
fn script_shell(command: &str) -> (String, Vec<String>) {
    let (shell, mut args) = default_shell();
    args.extend(["-i".into(), "-c".into(), command.into()]);
    (shell, args)
}

fn base_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

/// Programs whose first argument names what really runs.
const INTERPRETERS: &[&str] = &[
    "bash", "bun", "deno", "node", "nodejs", "python", "python3", "ruby", "sh", "tsx", "zsh",
];

/// Package manager entry scripts, by the name a person types.
const PACKAGE_MANAGERS: &[(&str, &str)] = &[
    ("bun.js", "bun"),
    ("npm-cli.js", "npm"),
    ("npx-cli.js", "npx"),
    ("pnpm.cjs", "pnpm"),
    ("pnpm.js", "pnpm"),
    ("yarn.cjs", "yarn"),
    ("yarn.js", "yarn"),
];

/// The default title: the program's name, humanized as the TS daemon does.
/// `env` and its `NAME=value` arguments are skipped, and an interpreter
/// running a script is named by the script (`node …/npm-cli.js` is `npm`).
fn title_of(program: &str, args: &[String]) -> String {
    let mut argv = std::iter::once(program).chain(args.iter().map(String::as_str));
    let mut first = argv.next().unwrap_or(program);
    while base_name(first) == "env" {
        let mut rest = argv.by_ref().skip_while(|a| {
            a.split_once('=').is_some_and(|(k, _)| {
                k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        });
        match rest.next() {
            Some(next) => first = next,
            None => return base_name(program).to_string(),
        }
    }
    let name = base_name(first);
    if INTERPRETERS.contains(&name)
        && let Some(script) = argv.next()
        && !script.starts_with('-')
    {
        let script = base_name(script);
        return PACKAGE_MANAGERS
            .iter()
            .find(|(file, _)| *file == script)
            .map_or(script, |(_, pm)| pm)
            .to_string();
    }
    name.to_string()
}

async fn create(
    m: &Arc<Manager>,
    caller: &paseo_core::Caller,
    p: CreateParams,
    palette: Option<(String, screen::Palette)>,
    id: Option<String>,
) -> ApiResult<(Terminal, String)> {
    let (workspace_id, cwd) =
        workspace::resolve(m, caller, p.workspace_id.as_deref(), p.cwd.as_deref()).await?;
    let cols = p.cols.unwrap_or(DEFAULT_COLS);
    let rows = p.rows.unwrap_or(DEFAULT_ROWS);
    manager::check_size(cols, rows)?;
    if caller.is_agent() && (p.command.is_some() || p.args.is_some() || p.env.is_some()) {
        tracing::warn!(caller = caller.name(), %workspace_id, "terminal.create: agent passed command, args or env");
        return Err(ApiError::forbidden(
            "command, args and env are for clients only; agents get the login shell",
        ));
    }
    let (program, args) = match p.command {
        Some(c) => (c, p.args.unwrap_or_default()),
        None => default_shell(),
    };
    let (title, auto_title) = match p.title {
        Some(t) => (check_title(&t)?, false),
        None => (title_of(&program, &args), true),
    };
    let mut env = p.env.unwrap_or_default();
    let wrapped = m
        .shell_dir
        .as_deref()
        .and_then(|dir| shell::wrap(dir, &program, &args, &mut env));
    let integrated = wrapped.is_some();
    let args = wrapped.unwrap_or(args);
    let launch_dir = cwd.to_string_lossy().into_owned();
    let term = m
        .spawn(Spec {
            id,
            workspace_id,
            palette,
            cwd,
            program,
            args,
            env,
            cols,
            rows,
            title,
            auto_title,
            script: None,
            integrated,
            account: caller.grant_account().map(str::to_owned),
        })
        .await?;
    Ok((term, launch_dir))
}

async fn script_start(
    m: &Arc<Manager>,
    caller: &paseo_core::Caller,
    p: ScriptParams,
) -> ApiResult<Terminal> {
    let _one_at_a_time = m.script_lock.lock().await;
    let ws = m.ctx().workspace(&p.workspace_id).await?;
    if ws.archived {
        return Err(ApiError::conflict("workspace is archived"));
    }
    if let Some(t) = m.find_script(&p.workspace_id, &p.name) {
        tracing::info!(script = %p.name, terminal_id = %t.id, workspace_id = %p.workspace_id, "script already running");
        return Ok(t.info());
    }
    let scripts = m.ctx().project_config(&p.workspace_id).await?.scripts;
    let script = scripts
        .get(&p.name)
        .ok_or_else(|| ApiError::not_found(format!("no script {}", p.name)))?;
    let (cwd, env) = (script.cwd.as_deref(), script.env.clone());
    let workspace_id = p.workspace_id.clone();
    let name = p.name.clone();
    let (program, args) = script_shell(script.command());
    let t = m
        .spawn(Spec {
            id: None,
            workspace_id: p.workspace_id.clone(),
            program,
            args,
            cwd: manager::resolve_cwd(&ws.path, cwd),
            env,
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            title: p.name.clone(),
            auto_title: false,
            script: Some(p.name),
            integrated: false,
            palette: None,
            account: caller.grant_account().map(str::to_owned),
        })
        .await?;
    tracing::info!(script = %name, terminal_id = %t.id, workspace_id = %workspace_id, "script started");
    Ok(t)
}

/// Register methods and topics, store the manager, install shell integration.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    reg.capability("terminal_create_cwd");
    let cfg: TerminalsConfig = ctx.config.section("terminals")?;
    let shell_dir = shell::install(ctx.config.home.join("shell-integration"))
        .inspect_err(|e| tracing::warn!("shell integration not installed: {e}"))
        .ok();
    store::init_schema(ctx)?;
    let mut holder = ctx
        .services
        .get::<HolderSettings>()
        .map(|h| (*h).clone())
        .unwrap_or_default();
    holder.linger = Duration::from_millis(cfg.holder_linger_ms);
    let hooks_on = cfg.agent_hooks;
    let m = Arc::new(Manager::new(ctx.clone(), cfg, shell_dir, holder));
    ctx.services.put(m.clone());
    let weak = Arc::downgrade(&m);
    ctx.auth.on_account_changed(Arc::new(move |change| {
        let weak = weak.clone();
        Box::pin(async move {
            if let Some(m) = weak.upgrade() {
                m.account_changed(&change).await;
            }
        })
    }));
    session::register(reg, &m);
    reg.http(activity_route::router(m.clone()));
    if hooks_on {
        reg.capability("terminal_agent_hooks");
    }
    let state_file = ctx.config.home.join("agent-hooks-installed");
    // Off the startup path: a slow home directory must not hold the daemon up.
    tokio::task::spawn_blocking(move || match agent_hooks::HookEnv::from_process() {
        Some(env) => agent_hooks::apply_setting(hooks_on, &env, &state_file),
        None => tracing::warn!("agent hooks: no home directory"),
    });

    let mm = m.clone();
    reg.method(
        "terminal.create",
        MethodOpts::agent(
            "Open a terminal in a workspace: login shell, or (clients only) `command` with `args` and `env`",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: CreateParams| {
            let m = mm.clone();
            async move { create(&m, &req.caller, p, None, None).await.map(|(t,_)| t) }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.list",
        MethodOpts::agent("List terminals, optionally for one workspace")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: ListParams| {
            let m = mm.clone();
            async move {
                let mut terminals = m.list(|t| {
                    p.workspace_id
                        .as_deref()
                        .is_none_or(|w| w == t.workspace_id)
                });
                req.ctx
                    .retain_in_scope(&req.caller, &mut terminals, |t| &t.workspace_id)
                    .await;
                ApiResult::Ok(terminals)
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.input",
        MethodOpts::agent("Send keys to a terminal (text with escapes, `\\r` is Enter)")
            .permission(Permission::WorkspaceWrite)
            .mcp()
            .ordered(),
        move |req, p: InputParams| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                m.input(t, p.data).await?;
                ApiResult::Ok(Done::ok())
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.rename",
        MethodOpts::client("Rename a terminal (its tab title)")
            .permission(Permission::WorkspaceWrite),
        move |req, p: RenameParams| {
            let m = mm.clone();
            async move {
                let title = check_title(&p.title)?;
                let t = m.get(&req.caller, &p.id).await?;
                m.rename(&t, title).await
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.resize",
        MethodOpts::client("Resize a terminal")
            .permission(Permission::WorkspaceWrite)
            .ordered(),
        move |req, p: ResizeParams| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                m.resize(t, p.cols, p.rows, p.intent, p.client).await
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.kill",
        MethodOpts::agent("Stop a terminal's process (kept in the list)")
            .permission(Permission::WorkspaceWrite)
            .mcp(),
        move |req, p: IdParams| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                m.kill(&t).await
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.remove",
        MethodOpts::client("Kill a terminal if running and forget it")
            .permission(Permission::WorkspaceWrite),
        move |req, p: IdParams| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                m.remove(t).await?;
                ApiResult::Ok(Done::ok())
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.kill_workspace",
        MethodOpts::internal("Kill and forget every terminal in a workspace (workspace archive)"),
        move |_req, p: WorkspaceParams| {
            let m = mm.clone();
            async move {
                let removed = m.kill_workspace(&p.workspace_id).await?;
                ApiResult::Ok(KillWorkspaceResult { removed })
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "terminal.capture",
        MethodOpts::agent(
            "Plain text of a terminal's screen plus `scrollback` history lines; with `start`/`end`/`strip_ansi`, also a range of `lines`",
        ).permission(Permission::WorkspaceRead)
        .mcp(),
        move |req, p: CaptureParams| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                let ranged = p.start.is_some() || p.end.is_some() || p.strip_ansi.is_some();
                let ansi = p.strip_ansi == Some(false);
                let ((c, lines, total_lines), info) = m.capture(&t, |s| {
                    let lines = ranged.then(|| s.lines(p.start, p.end, ansi));
                    (s.capture(p.scrollback.unwrap_or(0)), lines, s.total_lines())
                });
                let (row, col) = c.cursor;
                ApiResult::Ok(CaptureResult {
                    text: c.text,
                    cols: info.cols,
                    rows: info.rows,
                    cursor: Cursor { row, col },
                    lines,
                    total_lines,
                })
            }
        },
    );
    let mm = m.clone();
    reg.topic::<Empty, _, _>(
        manager::TOPIC,
        MethodOpts::client("Terminals: snapshot then upsert/remove deltas")
            .permission(Permission::WorkspaceRead),
        move |req| {
            let m = mm.clone();
            async move {
                let snap_m = m.clone();
                let snap = Box::pin(async move {
                    serde_json::to_value(snap_m.list(|_| true)).map_err(internal)
                });
                req.ctx
                    .changes
                    .subscribe(manager::TOPIC, Some(""), m.resume_from(req.from), snap)
                    .await
            }
        },
    );
    reg.topic_events::<Vec<Terminal>, paseo_core::protocol::CollectionChange<Terminal>>(
        manager::TOPIC,
    );
    let mm = m.clone();
    reg.topic::<IdParams, _, _>(
        "terminal.output",
        MethodOpts::client(
            "Terminal output (binary): snapshot {cols, rows, replay}, then raw bytes",
        )
        .permission(Permission::WorkspaceRead),
        move |req| {
            let m = mm.clone();
            async move {
                let p: IdParams = serde_json::from_value(req.params)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let t = m.get(&req.caller, &p.id).await?;
                m.subscribe_output(t, req.from).await
            }
        },
    );
    // Binary: the snapshot is JSON, the output is raw bytes on the
    // subscription's channel, described by `BinaryFrames`.
    reg.topic_events::<manager::OutputSnapshot, paseo_core::protocol::BinaryFrames>(
        "terminal.output",
    );

    // The terminal collection already carries each run and exit. Only the
    // trusted script inventory changes on a project edit or trust decision.
    reg.capability("workspace_scripts");
    reg.topic::<WorkspaceParams, _, _>(
        "workspace.scripts",
        MethodOpts::client("Trusted script names in a workspace")
            .permission(Permission::WorkspaceRead),
        |req| async move {
            let p: WorkspaceParams = serde_json::from_value(req.params)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let id = p.workspace_id;
            let ctx = req.ctx;
            ctx.check_workspace(&req.caller, &id).await?;
            let rx = ctx.events.subscribe();
            let workspace = ctx.workspace(&id).await?;
            let path = paseo_core::project_config::trust_key(Path::new(&workspace.path));
            let names = move || {
                let ctx = ctx.clone();
                let id = id.clone();
                async move {
                    Ok::<_, ApiError>(serde_json::json!(
                        ctx.project_config(&id)
                            .await?
                            .scripts
                            .keys()
                            .collect::<Vec<_>>()
                    ))
                }
            };
            let snapshot = names().await?;
            let events = futures::stream::unfold(
                (rx, 0u64, names, path),
                |(mut rx, seq, names, path)| async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) if ev.kind == "project.config.changed" && ev.data == path => {
                                break;
                            }
                            Ok(_) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                            Err(_) => return None,
                        }
                    }
                    let seq = seq + 1;
                    let event = match names().await {
                        Ok(delta) => paseo_core::SubEvent::Delta { seq, delta },
                        Err(_) => paseo_core::SubEvent::Resync,
                    };
                    Some((event, (rx, seq, names, path)))
                },
            )
            .boxed();
            Ok(paseo_core::Subscription {
                snapshot: Some(snapshot),
                seq: 0,
                binary: false,
                watch: None,
                events,
            })
        },
    );
    reg.topic_events::<Vec<String>, Vec<String>>("workspace.scripts");
    let mm = m.clone();
    reg.method(
        "script.list",
        MethodOpts::agent("Scripts from the project config with their running terminal")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: WorkspaceParams| {
            let m = mm.clone();
            async move {
                req.ctx
                    .check_workspace(&req.caller, &p.workspace_id)
                    .await?;
                let scripts = m.ctx().project_config(&p.workspace_id).await?.scripts;
                let scripts: Vec<ScriptInfo> = scripts
                    .iter()
                    .map(|(name, s)| ScriptInfo {
                        name: name.clone(),
                        command: s.command().into(),
                        terminal_id: m.find_script(&p.workspace_id, name).map(|t| t.id.clone()),
                    })
                    .collect();
                ApiResult::Ok(scripts)
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "script.start",
        MethodOpts::agent(
            "Run a project script in a terminal; returns the running one if already started",
        )
        .permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: ScriptParams| {
            let m = mm.clone();
            async move {
                req.ctx
                    .check_workspace(&req.caller, &p.workspace_id)
                    .await?;
                script_start(&m, &req.caller, p).await
            }
        },
    );
    let mm = m.clone();
    reg.method(
        "script.stop",
        MethodOpts::agent("Stop a running project script").permission(Permission::WorkspaceWrite).mcp(),
        move |req, p: ScriptParams| {
            let m = mm.clone();
            async move {
                req.ctx
                    .check_workspace(&req.caller, &p.workspace_id)
                    .await?;
                let t = m.find_script(&p.workspace_id, &p.name).ok_or_else(|| {
                    ApiError::not_found(format!("script {} is not running", p.name))
                })?;
                tracing::info!(script = %p.name, terminal_id = %t.id, workspace_id = %p.workspace_id, "script stop");
                m.kill(&t).await
            }
        },
    );
    Ok(())
}

/// Runs after every crate registered (registry installed): background tasks, restart recovery.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(m) = ctx.services.get::<Manager>() else {
        return Ok(());
    };
    // Activity tracking starts over for recovered terminals, so their
    // waiting items from the last run would never clear.
    attention::clear(ctx, None, None, Some(AttentionKind::TerminalWaiting)).await?;
    // Terminals the pty-holders kept across the restart (V6).
    match m.recover().await {
        Ok(0) => {}
        Ok(n) => tracing::info!("recovered {n} terminals from pty-holders"),
        Err(e) => tracing::warn!("recover terminals: {e:#}"),
    }
    let cancel = ctx.cancel.clone();
    let period = Duration::from_millis((m.cfg.idle_ms / 4).clamp(50, 1000));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        loop {
            // At shutdown the terminals stay with their holders (`Manager::detach`).
            tokio::select! {
                _ = cancel.cancelled() => {
                    m.detach();
                    break;
                }
                _ = tick.tick() => m.tick().await,
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::title_of;

    fn t(program: &str, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        title_of(program, &args)
    }

    #[test]
    fn titles_are_humanized() {
        assert_eq!(t("/bin/zsh", &["-l"]), "zsh");
        assert_eq!(t("sh", &["-c", "echo hi"]), "sh");
        assert_eq!(
            t("node", &["/usr/lib/node_modules/npm/bin/npm-cli.js", "i"]),
            "npm"
        );
        assert_eq!(t("/usr/bin/python3", &["./serve.py", "8080"]), "serve.py");
        assert_eq!(t("env", &["A=1", "_B=2", "node", "yarn.js"]), "yarn");
        assert_eq!(t("/usr/bin/env", &["A=1"]), "env");
        assert_eq!(t("vim", &["file"]), "vim");
    }
}
