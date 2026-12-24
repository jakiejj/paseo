//! `paseo`: the daemon and its CLI. Generic `call`/`sub` reach every registered
//! method (D2); feature commands are thin aliases over them.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
mod usage_cli;

use paseo_core::client::{Client, ClientEvent};
use paseo_core::config::Config;
use paseo_daemon::attach::{End, write_out};
use paseo_daemon::render::{View, render};
use serde_json::{Value, json};

/// glibc malloc keeps freed memory in per-thread arenas, so RSS stays at its
/// peak; mimalloc returns it to the OS.
///
/// Not on macOS. There mimalloc is the one that keeps it: an agent streaming a
/// long message reallocates its text on one tokio worker and frees it on
/// another, and after `paseo-bench agent-stream` the daemon's physical
/// footprint was 105 MB with mimalloc and 33 MB with the system allocator
/// (idle 27 and 21 MB, `fanout` 79 and 46 MB; only `throughput`, 60 MB of
/// terminal output, was lower with mimalloc, 53 against 82 MB).
#[cfg(not(target_os = "macos"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// `--version` text: the same label the daemon reports over the wire.
fn cli_version() -> &'static str {
    static LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LABEL
        .get_or_init(paseo_core::protocol::build_label)
        .as_str()
}

#[derive(Parser)]
#[command(name = "paseo", version = cli_version(), about = "Paseo daemon and CLI")]
struct Cli {
    /// Daemon URL.
    #[arg(long, env = "PASEO_URL", global = true, hide_env_values = true)]
    url: Option<String>,
    /// Client token; defaults to one issued by the local daemon and cached in the home dir.
    #[arg(long, env = "PASEO_TOKEN", global = true, hide_env_values = true)]
    token: Option<String>,
    /// Target host in the cluster.
    #[arg(long, global = true)]
    host: Option<String>,
    /// Print results as JSON instead of tables and text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a local build in the host pool, independently of the daemon.
    #[cfg(unix)]
    Build(paseo_build::Args),
    /// Run, stop, inspect or install the daemon.
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// Manage client tokens.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Call any method and print its JSON result: `paseo call agent.list '{"archived":false}'`.
    Call {
        method: String,
        params: Option<String>,
    },
    /// Subscribe to a topic and print events as JSON lines (binary channels as raw bytes).
    Sub {
        topic: String,
        params: Option<String>,
        #[arg(long)]
        from: Option<u64>,
    },
    /// List every method and topic (`--json` adds the schemas).
    Methods,
    /// List agents (same as `paseo agent ls`).
    Ls {
        #[arg(short, long)]
        all: bool,
    },
    /// Start an agent (same as `paseo agent create`).
    Run(CreateArgs),
    /// Work with agents.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// Terminals.
    Terminal {
        #[command(subcommand)]
        cmd: TerminalCmd,
    },
    /// Attention items (finished agents, pending permissions, waiting terminals).
    Attention {
        #[command(subcommand)]
        cmd: Option<AttentionCmd>,
    },
    /// Hosts in the cluster with reachability (`host.list`).
    Hosts,
    /// Local feature and RPC use counts (docs/feature-usage.md).
    Usage {
        #[command(subcommand)]
        cmd: UsageCmd,
    },
    /// Create, join and link a cluster.
    Cluster {
        #[command(subcommand)]
        cmd: ClusterCmd,
    },
    /// This host: its name.
    Host {
        #[command(subcommand)]
        cmd: HostCmd,
    },
    /// Eternal Terminal: the embedded ET server's sessions.
    Et {
        #[command(subcommand)]
        cmd: EtCmd,
    },
    /// Issue a client token and print the app's direct-connection link and a QR code.
    Pair {
        /// Token name, one per device.
        #[arg(long, default_value = "phone")]
        name: String,
        /// Print an invitation link instead of a token: `owner` adds a device
        /// to the owner account; `operator` and `viewer` invite a new account
        /// with those permissions. Single use, valid 24 hours.
        #[arg(long, value_name = "PRESET", conflicts_with = "et",
              value_parser = ["owner", "operator", "viewer"])]
        invite: Option<String>,
        /// The invited account's name (with --invite operator or viewer).
        #[arg(long, requires = "invite")]
        label: Option<String>,
        /// host:port the phone dials (default: the configured listen address).
        /// With --et, the public host name (and optional ET port) to dial.
        #[arg(long)]
        address: Option<String>,
        /// Pair over Eternal Terminal: print a QR that opens the app's ET flow with
        /// this host's SSH host key pinned. No token is issued.
        #[arg(long)]
        et: bool,
        /// Login user for --et (default: $USER).
        #[arg(long, requires = "et")]
        user: Option<String>,
    },
    /// The relay route: reach this host through the relay from the phone.
    Relay {
        #[command(subcommand)]
        cmd: RelayCmd,
    },
    /// Skills installed into agent CLIs.
    Skill {
        #[command(subcommand)]
        cmd: SkillCmd,
    },
    /// Projects.
    Project {
        #[command(subcommand)]
        cmd: ProjectCmd,
    },
    /// Workspaces.
    Workspace {
        #[command(subcommand)]
        cmd: WorkspaceCmd,
    },
    /// Inspect local state without the daemon.
    Debug {
        #[command(subcommand)]
        cmd: DebugCmd,
    },
    /// The process that owns terminals across daemon restarts (started by the daemon).
    #[command(hide = true)]
    PtyHolder {
        #[arg(long)]
        socket: std::path::PathBuf,
        /// Stay up this long with only exited terminals and no daemon.
        #[arg(long)]
        linger_ms: Option<u64>,
    },
    /// The process that runs local speech models for voice mode (started by the daemon;
    /// handled in `main` before the runtime starts).
    #[command(hide = true)]
    SpeechWorker,
    /// Report an agent CLI's state to the terminal it runs in:
    /// `paseo hooks <claude|codex|opencode> <event>`. Run by the hooks the
    /// daemon installs (`[terminals] agent_hooks`); always exits 0.
    Hooks {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// `paseo hooks <agent> <event>`: silent, and before any config or
/// argument parsing that could fail, so a hook never breaks the agent.
fn run_hooks(args: &[String]) {
    if let [agent, event, ..] = args {
        let mut stdin = paseo_terminals::agent_hooks::Stdin {
            limit: std::time::Duration::from_millis(200),
        };
        paseo_terminals::agent_hooks::run_hook(|k| std::env::var(k).ok(), agent, event, &mut stdin);
    }
}

#[derive(Subcommand)]
enum DebugCmd {
    /// Print the SQLite state as JSON, one array of rows per table, secrets
    /// redacted. Reads the database file read-only; no daemon needed.
    Dump {
        /// Only these tables (default: all).
        tables: Vec<String>,
    },
}

#[derive(Subcommand)]
enum UsageCmd {
    /// Feature and RPC uses, most used first. `--unused` lists RPC methods with no use.
    Features {
        /// Only the last N days, like `30d`; all-time when omitted.
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        unused: bool,
        /// Sum across every reachable cluster host.
        #[arg(long)]
        all_hosts: bool,
    },
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// List active workspaces (`-a` adds archived ones).
    Ls {
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        project: Option<String>,
    },
    /// Create an empty managed directory, a shared directory workspace or a jj checkout.
    Create {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, value_parser = clap::builder::PossibleValuesParser::new([clap::builder::PossibleValue::new("managed"),clap::builder::PossibleValue::new("local"), clap::builder::PossibleValue::new("jj").alias("worktree")]))]
        isolation: Option<String>,
        /// Project or existing checkout directory.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Bookmark or revset of the change to start on (default: trunk()).
        #[arg(long)]
        on: Option<String>,
        /// Bookmark to push (default: from the title, else a random name).
        #[arg(long)]
        bookmark: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// The workspace cache rules (docs/workspace-caches.md) and the layer each came from.
    CacheRules {
        /// Include this project's `paseo.json` layer.
        #[arg(long)]
        project: Option<String>,
    },
    /// List nested checkouts inside a workspace, including orphaned Claude worktrees.
    Nested { id: String },
    /// Archive a workspace: its agents and terminals stop; a daemon-made one is
    /// forgotten by jj (its changes stay) and its directory removed.
    Archive { id: String },
}

#[derive(Subcommand)]
enum ProjectCmd {
    /// Open a directory as a project (a path inside a repo opens the repo's
    /// top level); prints the project and its Main workspace.
    Open {
        /// Default: the current dir.
        path: Option<PathBuf>,
    },
    /// List projects.
    Ls,
    /// Trust the commands in the project's `.paseo/config.toml` (setup,
    /// teardown, scripts, mcp) as they are now; a later change needs a new trust.
    Trust {
        /// The repo's top-level directory (default: current dir).
        path: Option<PathBuf>,
        /// Only show whether it is trusted.
        #[arg(long, conflicts_with = "revoke")]
        status: bool,
        /// Forget the trust.
        #[arg(long)]
        revoke: bool,
    },
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Run in the foreground (systemd/launchd run this). One per home dir.
    Run {
        /// host:port to listen on; repeat or comma-separate for several.
        /// Overrides PASEO_LISTEN and `[server] listen`.
        #[arg(long, value_delimiter = ',')]
        listen: Vec<String>,
        /// Also accept browsers from this exact `Origin`; repeat or comma-separate for several.
        /// Adds to `[server] allowed_origins` (the desktop app passes its own origin).
        #[arg(long = "allow-origin", value_delimiter = ',')]
        allow_origin: Vec<String>,
        /// Upgrade preflight mode: reach nothing outside the home dir (no
        /// agent resume, schedules, cluster, ET, forge polling or agent hooks).
        #[arg(long)]
        sandbox: bool,
        /// Attach a marked home to its holder without `[holder] enabled`
        /// (test builds only).
        #[cfg(all(unix, feature = "holder-fixture"))]
        #[arg(long, hide = true)]
        holder_fixture: bool,
        /// Start the home's agent holder when none owns its store, without
        /// `[holder] enabled` (test builds only).
        #[cfg(all(unix, feature = "holder-fixture"))]
        #[arg(long, hide = true, requires = "holder_fixture")]
        holder_fixture_start: bool,
        /// UpgradeStarted by an upgrade handover: the control socket is stdin.
        #[arg(long, hide = true)]
        handover: bool,
        /// UpgradeStarted by another daemon, not by the service.
        #[arg(long, hide = true)]
        child: bool,
        /// This daemon's stable binary path, once its upgrade passes.
        #[arg(long, hide = true)]
        exe: Option<PathBuf>,
    },
    /// Switch to a new daemon binary: preflight it in a sandbox, drain, hand
    /// over to it with the old daemon standing by, and after a trial
    /// (default 5 minutes) keep it, or go back to the old one. Agents keep
    /// working either way. See `last_upgrade` in `daemon status`.
    Upgrade {
        /// The new `paseo` binary, or a macOS app bundle holding it. Not
        /// needed with `--rollback`.
        candidate: Option<PathBuf>,
        /// Go back to the build the last pass replaced: its `.previous` copy
        /// (`<install>.previous`), run through the same trial.
        #[arg(long, conflicts_with = "candidate")]
        rollback: bool,
        /// The stable path to replace on a pass (default: the running
        /// daemon's binary, or the bundle holding it).
        #[arg(long)]
        install: Option<PathBuf>,
        /// A name for the build in the history, such as its commit.
        #[arg(long)]
        label: Option<String>,
        /// Override `[upgrade] trial_secs`.
        #[arg(long)]
        trial_secs: Option<u64>,
        #[arg(long)]
        skip_preflight: bool,
        /// Try a candidate an earlier attempt failed.
        #[arg(long)]
        force: bool,
        /// Wait for the outcome; exit 0 on a pass, 1 otherwise.
        #[arg(long)]
        wait: bool,
    },
    /// The upgrade history of this home (`upgrade/history.jsonl`), newest last.
    Upgrades {
        /// Wait for this attempt to finish; exit 0 on a pass, 1 otherwise.
        #[arg(long)]
        wait: Option<String>,
        /// How many attempts to show.
        #[arg(long, default_value_t = 10)]
        last: usize,
    },
    /// Follow the daemon across upgrades for the service manager (internal).
    #[command(hide = true)]
    Anchor,
    /// Check, without taking its controller lease, that this binary attaches
    /// to the home's agent session holder (internal, for upgrades).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderProbe,
    /// Say whether this binary can run this home in holder mode: its holder
    /// protocol and the `[holder]` config it reads (internal, checked before
    /// an upgrade's drain when the upgrade cuts the home over).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderCapable,
    /// Print the build this binary's holder reports (internal: an upgrade
    /// replaces an idle holder of another build).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderBuild,
    /// Run the home's agent session holder (internal; the fixture daemon
    /// starts it).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderRun,
    /// Diagnose the home's agent session holder without changing anything,
    /// and say whether starting the daemon again is safe (internal; fixture
    /// builds only).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderStatus,
    /// Stop the home's agent session holder (internal).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderStop {
        /// Wait this long for active turns to finish: `90`, `90s` or `2m`
        /// (default with a bare --wait: 30s; at most 5m).
        #[arg(
            long,
            value_name = "DUR",
            num_args = 0..=1,
            default_missing_value = "30s",
            value_parser = parse_stop_wait,
        )]
        wait: Option<u64>,
    },
    /// Restart the connected host's agent holder and verify the replacement.
    #[cfg(unix)]
    HolderRestart {
        /// Wait for running turns to finish before restarting (up to 5m).
        #[arg(long, value_name = "DUR", value_parser = parse_stop_wait)]
        wait: Option<u64>,
        /// Interrupt running turns and pending approvals instead of waiting.
        #[arg(long, conflicts_with = "wait")]
        force: bool,
    },
    /// Move this stopped home's agent store to the agent session holder
    /// (internal; an upgrade runs it when `[holder] enabled` is set).
    #[cfg(unix)]
    #[command(hide = true)]
    HolderCutover {
        /// Stop before publishing the ownership marker, as an interruption would.
        #[arg(long)]
        fail_before_marker: bool,
        /// Change nothing: say whether the home passes the cutover's fences
        /// now, as an upgrade checks before its drain. Safe on a running daemon.
        #[arg(long, conflicts_with = "fail_before_marker")]
        check: bool,
    },
    /// Show daemon diagnostics (`daemon.status`).
    Status,
    /// Save a bug-report bundle (`daemon.diagnostics`): log tail, config
    /// without secrets, version and features, as a `.tar.gz`.
    Diagnostics {
        /// File to write on this machine (default: `./<file_name>`).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Last lines of the daemon log to include.
        #[arg(long)]
        log_lines: Option<usize>,
    },
    /// Stop the daemon running for this home dir (SIGTERM via its pid file; Unix only).
    /// Terminals stay with their pty-holder unless `--kill-terminals`.
    Stop {
        /// Seconds to wait for it to exit.
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Also end every terminal the pty-holders keep, so no shell outlives the stop.
        #[arg(long)]
        kill_terminals: bool,
    },
    /// Write a systemd user unit (Linux) or launchd agent (macOS) that runs this binary.
    Install {
        /// Only print the unit; write nothing.
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand)]
enum EtCmd {
    /// Credential for one session on this host's embedded ET server (what an
    /// `et://` link fetches over SSH). Expires after a minute unused.
    Session,
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Issue a client token. Works without a running daemon.
    Issue {
        #[arg(long)]
        name: String,
        /// Print a one-time browser login URL instead of the token.
        #[arg(long)]
        web: bool,
    },
    /// List tokens, revoked ones included.
    #[command(alias = "ls")]
    List,
    /// Redeem an invitation for a fresh token on this home's daemon (or
    /// `--url`), and print the token. The desktop's LAN pairing hands it to
    /// the phone it approved.
    Redeem {
        /// The invitation secret (`paseo_inv_…`). From the environment so it
        /// stays out of the process list.
        #[arg(long, env = "PASEO_INVITE", hide_env_values = true)]
        invite: String,
        /// The token's name, one per device.
        #[arg(long)]
        name: String,
    },
    /// Revoke a token by id or name; its open connections close.
    Revoke {
        // Not `token`: that id is taken by the global `--token` flag, and clap
        // would read this positional as the CLI's own credential.
        #[arg(value_name = "TOKEN")]
        target: String,
    },
}

#[derive(clap::Args)]
struct CreateArgs {
    /// First prompt; without one the agent starts idle.
    prompt: Option<String>,
    #[arg(long, default_value = "claude")]
    provider: String,
    /// Directory to run in; its project's Main workspace is used (default: current dir).
    #[arg(long, conflicts_with = "workspace")]
    cwd: Option<PathBuf>,
    /// Workspace id to run in instead of `--cwd`.
    #[arg(long)]
    workspace: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    mode: Option<String>,
    #[arg(long)]
    title: Option<String>,
}

#[derive(Subcommand)]
enum AgentCmd {
    /// List agents.
    Ls {
        /// Include archived agents.
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Start an agent.
    Create(CreateArgs),
    /// Show an agent.
    Get { id: String },
    /// Send a prompt (queued while a turn runs).
    Prompt { id: String, text: String },
    /// Who sent a user message: the device, schedule or agent. Default the latest one.
    Origin {
        id: String,
        /// The `user_message` timeline item id.
        message: Option<String>,
    },
    /// Wait until the agent is no longer running; exits 1 if it still is at the timeout.
    Wait {
        id: String,
        /// Give up after this many seconds (default 600).
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Print the agent's timeline.
    Logs {
        id: String,
        /// Number of latest items.
        #[arg(long, short = 'n', default_value_t = 50)]
        limit: u64,
    },
    /// Cancel the running turn.
    Cancel { id: String },
    /// Stop the agent and archive it.
    Archive { id: String },
    /// List the session config options (thinking level, ...) and their choices.
    Options { id: String },
    /// Set a session config option: `paseo agent set-option agt_1 thought_level high`.
    SetOption {
        id: String,
        /// Option id or category.
        key: String,
        value: String,
    },
    /// Switch the agent's model.
    SetModel { id: String, model: String },
    /// Switch the agent's mode.
    SetMode { id: String, mode: String },
    /// Permission requests waiting for an answer (of one agent, or of all).
    Permissions { id: Option<String> },
    /// Answer a permission request: `paseo agent respond agt_1 <request> <option>`.
    Respond {
        id: String,
        request_id: String,
        option_id: String,
    },
    /// Claude Code and Codex sessions started outside Paseo in a directory.
    Sessions {
        /// Directory the sessions ran in (default: current dir).
        #[arg(long, conflicts_with = "workspace")]
        cwd: Option<PathBuf>,
        /// Workspace id whose directory to look in instead of `--cwd`.
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Adopt a session from `paseo agent sessions`, with its history.
    Import {
        session_id: String,
        #[arg(long, default_value = "claude")]
        provider: String,
        /// Directory the session ran in: the workspace path or a folder inside it. Its project's Main workspace is used (default: current dir).
        #[arg(long, conflicts_with = "workspace")]
        cwd: Option<PathBuf>,
        /// Workspace id to run in instead of `--cwd`.
        #[arg(long)]
        workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum TerminalCmd {
    /// List terminals.
    Ls {
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Start a terminal: the default shell, or the command after `--`.
    Create {
        /// Directory to run in; its project's Main workspace is used (default: current dir).
        #[arg(long, conflicts_with = "workspace")]
        cwd: Option<PathBuf>,
        /// Workspace id to run in instead of `--cwd`.
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// Command and its arguments, after `--`.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Kill a terminal's process; it stays listed as exited.
    Kill { id: String },
    /// Kill a terminal and everything it started, and forget it.
    #[command(alias = "remove")]
    Rm { id: String },
    /// Print a terminal's screen as text.
    Capture {
        id: String,
        #[arg(long, default_value_t = 0)]
        scrollback: u64,
    },
    /// Attach this terminal to it; Ctrl-] detaches.
    Attach { id: String },
}

#[derive(Subcommand)]
enum AttentionCmd {
    /// List attention items (the default).
    Ls,
    /// Clear an item by id, or every item for a target (agent or terminal id).
    Clear {
        id: Option<String>,
        #[arg(long)]
        target: Option<String>,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// List skills and their install state.
    Ls,
    /// Add a skill from a git repository (`skill.add`).
    Add {
        url: String,
        /// Subdirectory of the repo holding the skill.
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
}

/// This host's own settings.
#[derive(Subcommand)]
enum HostCmd {
    /// Rename this host: its `host_name` in config.toml, and its member record on every peer.
    Rename { name: String },
    /// Redeem an invitation link from `paseo pair --invite` and save the
    /// token it gives this machine, which `--url` then uses without `--token`.
    Add { link: String },
}

/// The relay route of this host.
#[derive(Subcommand)]
enum RelayCmd {
    /// Whether the relay route is enabled, and its connection state.
    Status,
    /// Turn the relay route on: saved in config.toml and applied without a restart.
    Enable,
    /// Turn the relay route off.
    Disable,
    /// Print a single-use pairing link and QR code for this host over the relay.
    /// Asks first when the relay is off.
    Pair {
        /// Turn the relay on without asking.
        #[arg(long)]
        enable: bool,
    },
}

#[derive(Subcommand)]
enum ClusterCmd {
    /// Create a cluster; this host becomes its first member.
    Create {
        name: String,
        /// Address other members dial to reach this host.
        #[arg(long)]
        address: Option<String>,
    },
    /// Print a one-time join code (valid 24h).
    Invite,
    /// Join a cluster with a code from `paseo cluster invite`.
    Join {
        code: String,
        /// Another route to the inviting host.
        #[arg(long)]
        address: Option<String>,
        /// Address the cluster should dial to reach this host.
        #[arg(long)]
        self_address: Option<String>,
    },
    /// Add a link from this host to another member.
    Link { address: String },
    /// Remove the link between `host` and `--peer` (default: this host).
    Unlink {
        // Positional names must not reuse the global flags' ids (url, token, host).
        #[arg(value_name = "HOST")]
        member: String,
        #[arg(long)]
        peer: Option<String>,
    },
    /// Remove a member for good.
    Remove {
        #[arg(value_name = "HOST")]
        member: String,
    },
    /// Leave the cluster and forget it on this host.
    Leave {
        #[arg(long)]
        force: bool,
    },
    /// Show the cluster record.
    Get,
}

fn main() {
    #[cfg(unix)]
    if let Some(result) = paseo_build::shims::dispatch() {
        std::process::exit(result.unwrap_or_else(|err| {
            eprintln!("paseo-build: {err:#}");
            1
        }));
    }
    // Invoked as an agent's `jj` or `git` shim (docs/jj.md): no runtime, no CLI.
    if let Some(code) = paseo_daemon::shim::dispatch() {
        std::process::exit(code);
    }
    // The speech worker (`paseo speech-worker`): stdio only, no runtime, no config.
    if std::env::args().nth(1).as_deref() == Some("speech-worker") {
        if let Err(e) = paseo_speech_local::worker::run() {
            eprintln!("speech worker: {e:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    #[cfg(unix)]
    if let Err(e) = paseo_daemon::open_files::raise_limit() {
        eprintln!("cannot raise the open file limit: {e}");
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let code = rt.block_on(async_main());
    // Exit here: `terminal attach` leaves a blocking stdin read the runtime
    // would otherwise wait for.
    std::process::exit(code);
}

async fn async_main() -> i32 {
    match real_main().await {
        Ok(code) => code,
        Err(e) if is_broken_pipe(&e) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

/// Print a line to stdout. `println!` panics when the reader went away
/// (`paseo methods | head`); this returns the error, which `main` treats as a
/// quiet exit.
fn out(s: &str) -> std::io::Result<()> {
    write_out(format!("{s}\n").as_bytes())
}

/// What a command printed, and how.
enum Output {
    /// A call result shown with this view (or as JSON with `--json`).
    Show(View, Value),
    /// Plain text; `--json` prints the value instead.
    Text(String, Value),
    /// Already printed.
    Done,
}

fn print_output(o: Output, as_json: bool) -> std::io::Result<()> {
    match o {
        Output::Show(_, v) | Output::Text(_, v) if as_json => {
            out(&serde_json::to_string_pretty(&v).unwrap_or_default())
        }
        Output::Show(view, v) => out(&render(view, &v)),
        Output::Text(text, _) => out(&text),
        Output::Done => Ok(()),
    }
}

/// A connected client plus the `--host` every call targets.
struct Api {
    client: Client,
    host: Option<String>,
}

impl Api {
    async fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        Ok(self.client.call(method, params, self.host.clone()).await?)
    }

    async fn show(&self, view: View, method: &str, params: Value) -> anyhow::Result<Output> {
        Ok(Output::Show(view, self.call(method, params).await?))
    }

    /// `dir` (default: the current directory) made absolute: the daemon
    /// resolves paths itself, not against the CLI's directory. With `--host`
    /// the path is on that host, so it must be given and absolute: the local
    /// directory means nothing there and is not sent.
    fn dir(&self, dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
        if let Some(host) = &self.host {
            return match dir {
                Some(d) if d.is_absolute() => Ok(d),
                _ => anyhow::bail!("with --host {host}, give an absolute path on that host"),
            };
        }
        let cwd = std::env::current_dir()?;
        Ok(match dir {
            Some(d) => cwd.join(d),
            None => cwd,
        })
    }
}

#[cfg(unix)]
async fn restart_holder_cli(
    cli: &Cli,
    config: &Config,
    wait_secs: u64,
    force: bool,
) -> anyhow::Result<Output> {
    use anyhow::Context;

    fn unavailable(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<paseo_core::ApiError>()
            .is_some_and(|error| error.code == paseo_protocol::error::code::UNAVAILABLE)
    }

    let api = Api {
        client: connect(cli, config).await?,
        host: cli.host.clone(),
    };
    let before = api.call("daemon.holder.status", json!({})).await?;
    let previous_pid = before["pid"].as_u64().context("missing agent holder PID")?;
    let host = before["host_id"]
        .as_str()
        .context("missing host identity")?;
    let start = api
        .call(
            "daemon.holder.restart",
            json!({"expected_pid": previous_pid, "wait_secs": wait_secs, "force": force}),
        )
        .await;
    if let Err(error) = start
        && !unavailable(&error)
    {
        return Err(error);
    }
    api.client.shutdown().await;

    let pid = tokio::time::timeout(Duration::from_secs(600), async {
        loop {
            if let Ok(client) = connect(cli, config).await {
                let api = Api {
                    client,
                    host: cli.host.clone(),
                };
                let status = api.call("daemon.holder.status", json!({})).await;
                api.client.shutdown().await;
                match status {
                    Ok(status) => {
                        anyhow::ensure!(
                            status["host_id"].as_str() == Some(host),
                            "host identity changed"
                        );
                        let pid = status["pid"].as_u64().context("missing agent holder PID")?;
                        if pid != previous_pid {
                            return Ok(pid);
                        }
                    }
                    Err(error) if unavailable(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .context("replacement agent holder could not be confirmed; check the host logs")??;
    Ok(Output::Text(
        format!("restarted agent holder (pid {previous_pid} → {pid})"),
        json!({ "previous_pid": previous_pid, "pid": pid }),
    ))
}

/// Take the pid file lock, waiting up to `wait` for another daemon (one
/// handing over) to let go of it.
async fn acquire_lock(
    config: &Config,
    wait: Duration,
) -> anyhow::Result<paseo_daemon::pidfile::PidLock> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match paseo_daemon::pidfile::acquire(&config.home, &config.server.listen.to_string()) {
            Ok(l) => return Ok(l),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// `paseo daemon run`: serve until stopped, and across upgrades stand by,
/// serve again after a failed one, or hand the pid to the anchor after a
/// passed one (`paseo_daemon::upgrade`).
async fn daemon_run(
    config: Config,
    process: paseo_daemon::upgrade::Process,
    handover: bool,
    args: Vec<String>,
) -> anyhow::Result<i32> {
    use paseo_daemon::RunEnd;
    #[cfg(unix)]
    let mut process = process;
    #[cfg(unix)]
    let mut handed_back = None;
    #[cfg(unix)]
    let (mut link, received) = if handover {
        let (l, r) = paseo_daemon::upgrade::handover::Link::connect()?;
        (Some(l), r)
    } else {
        (None, paseo_daemon::listeners::Received::default())
    };
    #[cfg(not(unix))]
    let received = {
        let _ = handover;
        paseo_daemon::listeners::Received::default()
    };
    // Lock before logging, so a second daemon never touches the log.
    let wait = if handover {
        Duration::from_secs(60)
    } else {
        Duration::ZERO
    };
    let mut lock = Some(acquire_lock(&config, wait).await?);
    paseo_daemon::logfile::init(&config.home)?;
    #[cfg(unix)]
    if !handover && !process.sandbox {
        paseo_daemon::upgrade::handover::recover_interrupted(&config.home);
    }
    let listeners = paseo_daemon::listeners::Listeners::open(&config, received)?;
    loop {
        tracing::info!(
            pid = std::process::id(),
            version = %paseo_core::protocol::build_label(),
            home = %config.home.display(),
            "starting"
        );
        let opts = paseo_daemon::RunOpts {
            process: process.clone(),
            listeners: Some(listeners.for_run()?),
            #[cfg(unix)]
            link: link.take(),
            #[cfg(unix)]
            handed_back: handed_back.clone(),
        };
        let end = paseo_daemon::run_with(config.clone(), opts).await;
        #[cfg(unix)]
        if handed_back.take().is_some()
            && let Err(e) = &end
        {
            paseo_daemon::upgrade::note_serve_again_failed(&config.home, e);
        }
        // The error also goes to the log: an upgrade candidate's stderr is the
        // standby's, which a service manager may not keep, and the standby
        // reads the reason from here (`upgrade::handover::exit_reason`).
        let end = end.inspect_err(|e| {
            tracing::error!("{}{e:#}", paseo_daemon::upgrade::handover::EXITED);
        })?;
        // Serving again after a handback attaches to the holder or fails closed.
        #[cfg(unix)]
        {
            process.holder_start = false;
        }
        match end {
            RunEnd::Stopped => {
                tracing::info!("stopped");
                listeners.remove_socket_file();
                #[cfg(unix)]
                paseo_daemon::upgrade::handover::record_clean_exit(&config.home);
                return Ok(0);
            }
            RunEnd::Restart(binary) => {
                tracing::info!("stopped");
                // The new binary takes the lock again under the same pid.
                drop(lock);
                return Ok(paseo_daemon::update::restart_into(&binary));
            }
            #[cfg(unix)]
            RunEnd::RestartHolder => {
                process.holder_start = true;
            }
            RunEnd::HandedBack => {
                tracing::info!("handed back to the standby");
                return Ok(0);
            }
            #[cfg(unix)]
            RunEnd::Handover(plan) => {
                use paseo_daemon::upgrade::handover::{Verdict, standby};
                tracing::info!(attempt = %plan.record.attempt, "standing by for the candidate");
                let installed = plan.install.installed_exe();
                let attempt = plan.record.attempt.clone();
                drop(lock.take());
                match standby(&config.home, *plan, &listeners, &args).await {
                    Verdict::Pass if process.child => return Ok(0),
                    Verdict::Pass => return Ok(exec_anchor(&config, &installed).await),
                    Verdict::Stop => return Ok(0),
                    Verdict::Fail => {
                        tracing::info!("serving again after the failed upgrade");
                        #[cfg(unix)]
                        {
                            handed_back = Some(attempt);
                        }
                        lock = Some(acquire_lock(&config, Duration::from_secs(60)).await?);
                    }
                }
            }
            #[cfg(not(unix))]
            RunEnd::Handover(_) => return Ok(0),
        }
    }
}

/// Become the anchor (see `paseo_daemon::upgrade::handover`), keeping this
/// pid: exec the installed binary, or run it here when that fails.
#[cfg(unix)]
async fn exec_anchor(config: &Config, installed: &std::path::Path) -> i32 {
    use std::os::unix::process::CommandExt as _;
    tracing::info!("the upgrade passed; this process becomes the anchor");
    let err = std::process::Command::new(installed)
        .args(["daemon", "anchor"])
        .exec();
    tracing::warn!(
        "exec {} daemon anchor: {err}; anchoring in place",
        installed.display()
    );
    paseo_daemon::upgrade::handover::anchor(&config.home).await
}

/// One line for an upgrade attempt.
fn describe(r: &paseo_daemon::upgrade::UpgradeRecord) -> String {
    let b = |b: &paseo_daemon::upgrade::DaemonBuild| {
        let sha: String = b.sha256.chars().take(12).collect();
        b.label
            .as_ref()
            .map_or(sha.clone(), |l| format!("{l} ({sha})"))
    };
    format!(
        "{} {:?}{} {} -> {}{}",
        r.attempt,
        r.outcome,
        if r.inconclusive {
            " (inconclusive)"
        } else {
            ""
        },
        b(&r.from),
        b(&r.to),
        r.reason
            .as_deref()
            .map(|x| format!(": {x}"))
            .unwrap_or_default()
    )
}

/// `daemon upgrade --wait`: follow the attempt in the local history.
/// After `daemon.upgrade.start` lost its connection: the record of attempt
/// `attempt` once the daemon appends it, waiting while the daemon runs and
/// makes progress (staging a large binary on a loaded host takes minutes).
/// Fails when the daemon exits, stalls, or never records it, as an older
/// daemon that ignores the chosen id does not.
async fn follow_started(
    home: &std::path::Path,
    attempt: &str,
) -> anyhow::Result<paseo_daemon::upgrade::UpgradeRecord> {
    let pid = paseo_daemon::pidfile::running(home)?;
    let mut progress = paseo_agents::holder::Progress::new(
        "the daemon staging the upgrade",
        pid,
        Some(home.join(paseo_daemon::logfile::LOG_FILE)),
        paseo_agents::holder::Patience::PROCESS,
    );
    loop {
        if let Some(r) = paseo_daemon::upgrade::history(home)
            .into_iter()
            .find(|r| r.attempt == attempt)
        {
            return Ok(r);
        }
        if progress.check()? == paseo_agents::holder::Seen::Gone {
            anyhow::bail!("the daemon exited before recording upgrade {attempt}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_upgrade(
    home: &std::path::Path,
    attempt: &str,
) -> anyhow::Result<paseo_daemon::upgrade::UpgradeRecord> {
    let mut last = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3 * 3600);
    loop {
        let rec = paseo_daemon::upgrade::history(home)
            .into_iter()
            .rev()
            .find(|r| r.attempt == attempt);
        if let Some(r) = rec {
            if last != Some(r.outcome) {
                eprintln!("{attempt}: {:?}", r.outcome);
                last = Some(r.outcome);
            }
            if r.outcome.finished() {
                return Ok(r);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("{attempt}: no outcome after 3 hours");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn real_main() -> anyhow::Result<i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("hooks") {
        run_hooks(&argv[1..]);
        return Ok(0);
    }
    // Prevent accidental device access before reading configuration or tokens.
    // Older jj provider sessions carry only the shim identity.
    if !matches!(argv.as_slice(), [flag] if matches!(flag.as_str(), "--version" | "--help" | "-V" | "-h"))
        && ["PASEO_AGENT_ID", paseo_jj::agents::ENV_AGENT]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        anyhow::bail!(
            "Paseo agents must use Paseo MCP tools for management (workspace_create, workspace_archive). Use paseo-build for builds."
        );
    }
    let cli = Cli::parse();
    let home = Config::home_dir();
    let mut config = Config::load(&home)?;
    // Talk to the running daemon where it actually listens (`--listen` may
    // differ from the config).
    if !matches!(
        &cli.cmd,
        Cmd::Daemon {
            cmd: DaemonCmd::Run { .. }
        }
    ) && let Some(listen) = paseo_daemon::pidfile::running_listen(&home)
    {
        config.server.listen = paseo_core::config::Listen::parse(&listen)?;
    }
    // Commands that work without a running daemon.
    let local = match &cli.cmd {
        #[cfg(unix)]
        Cmd::Build(args) => return paseo_build::run(args).await,
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderRestart { wait, force },
        } => Some(restart_holder_cli(&cli, &config, wait.unwrap_or(0), *force).await?),

        Cmd::Daemon {
            cmd: DaemonCmd::Anchor,
        } => {
            #[cfg(unix)]
            return Ok(paseo_daemon::upgrade::handover::anchor(&config.home).await);
            #[cfg(not(unix))]
            anyhow::bail!("the anchor needs a Unix host");
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderProbe,
        } => {
            let protocol = paseo_daemon::holder_probe(&config.home).await?;
            println!("{}{protocol}", paseo_daemon::upgrade::HOLDER_PROBE_OK);
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderBuild,
        } => {
            println!(
                "{}{}",
                paseo_daemon::upgrade::HOLDER_BUILD,
                paseo_agents::holder::build(Some(paseo_daemon::HOLDER_CODE))
            );
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderCapable,
        } => {
            println!(
                "{}",
                paseo_daemon::upgrade::holder_capable_line(
                    paseo_daemon::HolderConfig::load(&config.home)?.enabled
                )
            );
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd:
                DaemonCmd::HolderCutover {
                    fail_before_marker,
                    check,
                },
        } => {
            if *check {
                paseo_daemon::holder_cutover::check(&config.home)?;
                println!("holder-cutover check: ok");
                return Ok(0);
            }
            let report = paseo_daemon::holder_cutover::run(&config.home, *fail_before_marker)?;
            println!("holder-cutover {}", serde_json::to_string(&report)?);
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderStatus,
        } => {
            let status = paseo_daemon::holder_status::status(&config.home).await?;
            println!("holder-status {}", serde_json::to_string(&status)?);
            println!(
                "state: {} (retry: {:?})\n{}\n{}",
                status.state.label(),
                status.retry,
                status.summary,
                status.next
            );
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderRun,
        } => {
            paseo_daemon::holder_run(config).await?;
            return Ok(0);
        }
        #[cfg(unix)]
        Cmd::Daemon {
            cmd: DaemonCmd::HolderStop { wait },
        } => {
            paseo_daemon::holder_stop(&config.home, wait.unwrap_or(0)).await?;
            println!("agent holder stopped");
            return Ok(0);
        }
        Cmd::Daemon {
            cmd:
                DaemonCmd::Run {
                    listen,
                    allow_origin,
                    sandbox,
                    #[cfg(all(unix, feature = "holder-fixture"))]
                    holder_fixture,
                    #[cfg(all(unix, feature = "holder-fixture"))]
                    holder_fixture_start,
                    handover,
                    child,
                    exe,
                },
        } => {
            let mut config = config;
            if !listen.is_empty() {
                config.server.listen = paseo_core::config::Listen::parse(&listen.join(","))?;
            }
            for origin in allow_origin {
                if !config.server.allowed_origins.contains(origin) {
                    config.server.allowed_origins.push(origin.clone());
                }
            }
            // What a handover candidate gets besides the handover flags.
            let mut args = Vec::new();
            for l in listen {
                args.extend(["--listen".to_string(), l.clone()]);
            }
            for o in allow_origin {
                args.extend(["--allow-origin".to_string(), o.clone()]);
            }
            // The candidate attaches to the same holder; the upgrade probed it.
            #[cfg(all(unix, feature = "holder-fixture"))]
            if *holder_fixture {
                args.push("--holder-fixture".to_string());
            }
            #[cfg(all(unix, not(feature = "holder-fixture")))]
            let (holder_fixture, holder_fixture_start) = (&false, &false);
            // `[holder] enabled`, read from disk like the daemon reads it.
            #[cfg(unix)]
            let holder_enabled = paseo_daemon::HolderConfig::load(&config.home)?.enabled;
            let process = paseo_daemon::upgrade::Process {
                exe: exe.clone(),
                child: *child,
                sandbox: *sandbox,
                #[cfg(unix)]
                holder_fixture: *holder_fixture,
                // A handover candidate attaches to the running holder; only
                // the service's own start may start one.
                #[cfg(unix)]
                holder_start: (*holder_fixture_start || holder_enabled) && !*handover && !*sandbox,
                #[cfg(unix)]
                can_restart_holder: !*sandbox,
            };
            return daemon_run(config, process, *handover, args).await;
        }
        Cmd::Daemon {
            cmd: DaemonCmd::Install { print },
        } => Some(install(&config, *print)?),
        Cmd::Daemon {
            cmd: DaemonCmd::Upgrades { wait, last },
        } => {
            if let Some(attempt) = wait {
                let rec = wait_upgrade(&config.home, attempt).await?;
                let pass = rec.outcome == paseo_daemon::upgrade::UpgradeOutcome::Pass;
                print_output(
                    Output::Text(describe(&rec), serde_json::to_value(&rec)?),
                    cli.json,
                )?;
                return Ok(if pass { 0 } else { 1 });
            }
            let mut all = paseo_daemon::upgrade::history(&config.home);
            // The newest state of each attempt.
            let mut seen = std::collections::HashSet::new();
            all.reverse();
            all.retain(|r| seen.insert(r.attempt.clone()));
            all.truncate(*last);
            all.reverse();
            let text = all.iter().map(describe).collect::<Vec<_>>().join("\n");
            Some(Output::Text(text, serde_json::to_value(&all)?))
        }
        Cmd::Daemon {
            cmd:
                DaemonCmd::Stop {
                    timeout,
                    kill_terminals,
                },
        } => {
            let stopped =
                paseo_daemon::pidfile::stop(&config.home, Duration::from_secs(*timeout)).await?;
            let mut text = match stopped {
                Some(pid) => format!("stopped the daemon (pid {pid})"),
                None => format!("no daemon is running for {}", config.home.display()),
            };
            let mut out = json!({ "stopped": stopped });
            // After the daemon is gone, so it does not record the exits; its
            // next start forgets the rows whose terminals are gone.
            if *kill_terminals {
                let ended = paseo_terminals::end_all_held(
                    &config.home,
                    paseo_core::protocol::BUILD_VERSION,
                )
                .await;
                text.push_str(&format!("; ended {ended} terminal(s)"));
                out["terminals_ended"] = json!(ended);
            }
            Some(Output::Text(text, out))
        }
        Cmd::Token {
            cmd: TokenCmd::Redeem { invite, name },
        } => Some(token_redeem(&cli, &config, invite, name).await?),
        Cmd::Token {
            cmd: TokenCmd::Issue { name, web: false },
        } => {
            let token = issue_token(&cli, &config, name).await?;
            Some(Output::Text(token.clone(), json!({ "token": token })))
        }
        Cmd::Pair {
            name,
            address,
            et,
            user,
            invite: Some(preset),
            label,
        } if !*et => {
            let _ = (name, user);
            Some(pair_invite(&cli, &config, preset, label.as_deref(), address.as_deref()).await?)
        }
        Cmd::Pair {
            name,
            address,
            et,
            user,
            ..
        } => Some(if *et {
            pair_et(address.as_deref(), user.as_deref())?
        } else {
            pair(&cli, &config, name, address.as_deref()).await?
        }),
        Cmd::Host {
            cmd: HostCmd::Add { link },
        } => Some(host_add(&config, link).await?),
        Cmd::PtyHolder { socket, linger_ms } => {
            // stderr is `pty-holder.log` (the daemon opens it for us).
            let _ = tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init();
            let linger = linger_ms.map_or(paseo_terminals::holder::LINGER, Duration::from_millis);
            paseo_terminals::holder::run(socket, linger).await?;
            return Ok(0);
        }
        Cmd::Debug {
            cmd: DebugCmd::Dump { tables },
        } => {
            let dump = paseo_daemon::dump::dump(&config.home, tables)?;
            out(&serde_json::to_string_pretty(&dump)?)?;
            return Ok(0);
        }
        Cmd::Hooks { args } => {
            run_hooks(args);
            return Ok(0);
        }
        _ => None,
    };
    if let Some(o) = local {
        print_output(o, cli.json)?;
        return Ok(0);
    }
    let client = match connect(&cli, &config).await {
        Ok(c) => c,
        Err(e) => {
            if matches!(
                cli.cmd,
                Cmd::Daemon {
                    cmd: DaemonCmd::Status
                }
            ) && cli.url.is_none()
            {
                match paseo_daemon::pidfile::running(&config.home)? {
                    Some(pid) => anyhow::bail!("daemon (pid {pid}) does not answer: {e:#}"),
                    None => anyhow::bail!(
                        "no daemon is running for {}; start one with `paseo daemon run`",
                        config.home.display()
                    ),
                }
            }
            return Err(e);
        }
    };
    let base = web_base(&cli, &config);
    let api = Api {
        client,
        host: cli.host.clone(),
    };
    let r = dispatch(cli.cmd, cli.json, &api, &base).await;
    // `main` exits the process next; close the socket properly first.
    api.client.shutdown().await;
    r
}

/// Run a command that needs the daemon.
async fn dispatch(cmd: Cmd, as_json: bool, api: &Api, base: &str) -> anyhow::Result<i32> {
    // The top-level shortcuts are the `agent` commands.
    let cmd = match cmd {
        Cmd::Ls { all } => Cmd::Agent {
            cmd: AgentCmd::Ls {
                all,
                workspace: None,
            },
        },
        Cmd::Run(args) => Cmd::Agent {
            cmd: AgentCmd::Create(args),
        },
        cmd => cmd,
    };
    let mut code = 0;
    let output = match cmd {
        Cmd::Daemon {
            cmd: DaemonCmd::Status,
        } => api.show(View::Status, "daemon.status", Value::Null).await?,
        Cmd::Daemon {
            cmd:
                DaemonCmd::Upgrade {
                    candidate,
                    rollback,
                    install,
                    label,
                    trial_secs,
                    skip_preflight,
                    force,
                    wait,
                },
        } => {
            let abs = |p: &PathBuf| -> anyhow::Result<String> {
                Ok(std::path::absolute(p)?.display().to_string())
            };
            if candidate.is_none() && !rollback {
                anyhow::bail!("give a candidate, or --rollback");
            }
            // Ours, so the attempt can be followed in this host's history
            // when the reply is lost.
            let chosen = paseo_core::ids::new_id("upg");
            let started = api
                .call(
                    "daemon.upgrade.start",
                    json!({
                        "candidate": candidate.as_ref().map(abs).transpose()?,
                        "rollback": rollback,
                        "install": install.as_ref().map(abs).transpose()?,
                        "label": label,
                        "trial_secs": trial_secs,
                        "skip_preflight": skip_preflight,
                        "force": force,
                        "attempt": chosen,
                    }),
                )
                .await;
            let r = match started {
                Ok(r) => r,
                // The connection dropped while the daemon staged the
                // candidate (a loaded host can stall it past the idle
                // timeout); the upgrade goes on without us.
                Err(e)
                    if api.host.is_none()
                        && e.downcast_ref::<paseo_core::ApiError>().is_some_and(|e| {
                            e.code == paseo_protocol::error::code::UNAVAILABLE
                        }) =>
                {
                    eprintln!("{e:#}; following {chosen} in this host's upgrade history");
                    let record = follow_started(&Config::home_dir(), &chosen)
                        .await
                        .map_err(|f| f.context(format!("{e:#}")))?;
                    serde_json::json!({ "attempt": chosen, "record": record })
                }
                Err(e) => return Err(e),
            };
            let attempt = r["attempt"].as_str().unwrap_or_default().to_string();
            if wait {
                if api.host.is_some() {
                    anyhow::bail!("--wait follows this host's history; drop --host");
                }
                let rec = wait_upgrade(&Config::home_dir(), &attempt).await?;
                if rec.outcome != paseo_daemon::upgrade::UpgradeOutcome::Pass {
                    code = 1;
                }
                Output::Text(describe(&rec), serde_json::to_value(&rec)?)
            } else {
                Output::Text(
                    format!(
                        "{attempt}: started; follow it with `paseo daemon upgrades --wait {attempt}`"
                    ),
                    r,
                )
            }
        }
        Cmd::Daemon {
            cmd: DaemonCmd::Diagnostics { out, log_lines },
        } => {
            let r = api
                .call("daemon.diagnostics", json!({ "log_lines": log_lines }))
                .await?;
            let data = r["data"].as_str().unwrap_or_default();
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)?;
            let path = out.unwrap_or_else(|| {
                PathBuf::from(
                    r["file_name"]
                        .as_str()
                        .unwrap_or("paseo-diagnostics.tar.gz"),
                )
            });
            paseo_core::fsutil::write_private(&path, &bytes)?;
            let shown = path.display().to_string();
            Output::Text(
                format!("wrote {shown} ({} bytes)", bytes.len()),
                json!({ "path": shown, "bytes": bytes.len(), "files": r["files"] }),
            )
        }
        Cmd::Token {
            cmd: TokenCmd::Issue { name, .. },
        } => {
            let r = api.call("token.web_code", json!({ "name": name })).await?;
            let url = format!("{base}{}", r["path"].as_str().unwrap_or_default());
            if !as_json {
                // The login cookie belongs to this host only.
                eprintln!(
                    "Open this in the browser that runs the app. Its host must match the one \
                     the app connects to, or the login won't carry over."
                );
            }
            Output::Text(url.clone(), json!({ "url": url }))
        }
        Cmd::Token {
            cmd: TokenCmd::List,
        } => api.show(View::Tokens, "token.list", Value::Null).await?,
        Cmd::Token {
            cmd: TokenCmd::Revoke { target },
        } => {
            let r = api.call("token.revoke", json!({ "token": target })).await?;
            let n = r["revoked"].as_u64().unwrap_or(0);
            Output::Text(format!("revoked {target} ({n} token(s))"), r)
        }
        Cmd::Et {
            cmd: EtCmd::Session,
        } => {
            let r = api.call("et.session.create", Value::Null).await?;
            let text = format!(
                "{}/{} port {}",
                r["id"].as_str().unwrap_or_default(),
                r["passkey"].as_str().unwrap_or_default(),
                r["port"]
            );
            Output::Text(text, r)
        }
        Cmd::Call { method, params } => {
            api.show(View::Json, &method, parse_params(params)?).await?
        }
        Cmd::Methods => api.show(View::Methods, "rpc.list", Value::Null).await?,
        Cmd::Agent { cmd } => match cmd {
            AgentCmd::Ls { all, workspace } => {
                let archived = if all { Value::Null } else { json!(false) };
                let p = json!({ "archived": archived, "workspace_id": workspace });
                api.show(View::Agents, "agent.list", p).await?
            }
            AgentCmd::Create(a) => {
                let ws = workspace_for(api, a.workspace, a.cwd).await?;
                let p = json!({
                    "workspace_id": ws,
                    "provider": a.provider,
                    "prompt": a.prompt,
                    "model": a.model,
                    "mode": a.mode,
                    "title": a.title,
                });
                api.show(View::Agent, "agent.create", p).await?
            }
            AgentCmd::Get { id } => {
                api.show(View::Agent, "agent.get", json!({ "id": id }))
                    .await?
            }
            AgentCmd::Prompt { id, text } => {
                let p = json!({ "id": id, "text": text });
                api.show(View::Prompt, "agent.prompt", p).await?
            }
            AgentCmd::Origin { id, message } => {
                let p = json!({ "agent_id": id, "message_id": message });
                api.show(View::Json, "agent.origin", p).await?
            }
            AgentCmd::Wait { id, timeout } => {
                let mut p = json!({ "id": id });
                if let Some(s) = timeout {
                    p["timeout_ms"] = json!(s.saturating_mul(1000));
                }
                let agent = api.call("agent.wait", p).await?;
                if matches!(agent["status"].as_str(), Some("running" | "starting")) {
                    eprintln!("agent {id} is still {} after the timeout", agent["status"]);
                    code = 1;
                }
                Output::Show(View::Agent, agent)
            }
            AgentCmd::Logs { id, limit } => {
                let p = json!({ "id": id, "limit": limit });
                api.show(View::Timeline, "agent.timeline.get", p).await?
            }
            AgentCmd::Cancel { id } => {
                api.show(View::Agent, "agent.cancel", json!({ "id": id }))
                    .await?
            }
            AgentCmd::Archive { id } => {
                api.show(View::Agent, "agent.archive", json!({ "id": id }))
                    .await?
            }
            AgentCmd::Options { id } => {
                api.show(View::Options, "agent.options.list", json!({ "id": id }))
                    .await?
            }
            AgentCmd::SetOption { id, key, value } => {
                let p = json!({ "id": id, "key": key, "value": value });
                api.show(View::Agent, "agent.set_option", p).await?
            }
            AgentCmd::SetModel { id, model } => {
                let p = json!({ "id": id, "model": model });
                api.show(View::Agent, "agent.set_model", p).await?
            }
            AgentCmd::SetMode { id, mode } => {
                let p = json!({ "id": id, "mode": mode });
                api.show(View::Agent, "agent.set_mode", p).await?
            }
            AgentCmd::Permissions { id } => {
                let p = json!({ "id": id });
                api.show(View::Permissions, "agent.permissions", p).await?
            }
            AgentCmd::Respond {
                id,
                request_id,
                option_id,
            } => {
                let p = json!({ "id": id, "request_id": request_id, "option_id": option_id });
                let item = api.call("agent.permission.respond", p).await?;
                Output::Text(format!("answered {request_id} with {option_id}"), item)
            }
            AgentCmd::Sessions {
                cwd,
                workspace,
                provider,
                limit,
            } => {
                let mut p = json!({ "provider": provider, "limit": limit });
                match workspace {
                    Some(w) => p["workspace_id"] = json!(w),
                    None => p["cwd"] = json!(api.dir(cwd)?),
                }
                api.show(View::Sessions, "agent.sessions.list", p).await?
            }
            AgentCmd::Import {
                session_id,
                provider,
                cwd,
                workspace,
            } => {
                // An explicit `--cwd` may be a folder inside the workspace
                // the session ran in; the daemon checks it is.
                let folder = cwd.clone();
                let ws = workspace_for(api, workspace, cwd).await?;
                let mut p =
                    json!({ "provider": provider, "session_id": session_id, "workspace_id": ws });
                if let Some(folder) = folder {
                    p["cwd"] = json!(api.dir(Some(folder))?);
                }
                api.show(View::Agent, "agent.import", p).await?
            }
        },
        Cmd::Project { cmd } => match cmd {
            ProjectCmd::Trust {
                path,
                status,
                revoke,
            } => project_trust(api, api.dir(path)?, status, revoke).await?,
            ProjectCmd::Open { path } => {
                let r = api
                    .call("project.open", json!({ "path": api.dir(path)? }))
                    .await?;
                let text = format!(
                    "{}\nMain workspace: {}",
                    render(View::Projects, &json!([r["project"]])),
                    r["workspace"]["id"].as_str().unwrap_or("-")
                );
                Output::Text(text, r)
            }
            ProjectCmd::Ls => {
                api.show(View::Projects, "project.list", Value::Null)
                    .await?
            }
        },
        Cmd::Workspace { cmd } => match cmd {
            WorkspaceCmd::Ls { all, project } => {
                let p = json!({ "project_id": project, "archived": false });
                let mut list = api.call("workspace.list", p).await?;
                if all {
                    let p = json!({ "project_id": project, "archived": true });
                    let archived = api.call("workspace.list", p).await?;
                    if let (Some(a), Some(b)) = (list.as_array_mut(), archived.as_array()) {
                        a.extend(b.iter().cloned());
                    }
                }
                Output::Show(View::Workspaces, list)
            }
            WorkspaceCmd::Create {
                project,
                isolation,
                path,
                on,
                bookmark,
                title,
            } => {
                if isolation.as_deref() == Some("managed")
                    || (isolation.is_none() && project.is_none() && path.is_none())
                {
                    anyhow::ensure!(
                        project.is_none() && path.is_none() && on.is_none() && bookmark.is_none(),
                        "managed isolation cannot take --project, --path, --on or --bookmark"
                    );
                    api.show(
                        View::Workspace,
                        "workspace.create",
                        json!({"isolation":"managed","title":title}),
                    )
                    .await?
                } else if isolation.as_deref() == Some("local") {
                    anyhow::ensure!(
                        on.is_none() && bookmark.is_none(),
                        "--on and --bookmark require a new jj workspace"
                    );
                    let path =
                        api.dir(Some(path.ok_or_else(|| {
                            anyhow::anyhow!("--isolation local requires --path")
                        })?))?;
                    let p = json!({ "project_id": project, "path": path, "title": title });
                    api.show(View::Workspace, "workspace.create_local", p)
                        .await?
                } else {
                    let project_id = match (project, path) {
                        (Some(id), None) => json!(id),
                        (None, Some(dir)) => {
                            let opened = api
                                .call("project.open", json!({"path": api.dir(Some(dir))?}))
                                .await?;
                            opened["project"]["id"].clone()
                        }
                        _ => {
                            anyhow::bail!("give either --project or --path for a new jj workspace")
                        }
                    };
                    let p = json!({ "project_id": project_id, "on": on, "bookmark": bookmark, "title": title });
                    api.show(View::Workspace, "workspace.create", p).await?
                }
            }
            WorkspaceCmd::CacheRules { project } => {
                let p = json!({ "project_id": project });
                api.show(View::CacheRules, "workspace.cache_rules", p)
                    .await?
            }
            WorkspaceCmd::Nested { id } => {
                api.show(View::Json, "workspace.nested", json!({ "id": id }))
                    .await?
            }
            WorkspaceCmd::Archive { id } => {
                api.show(View::Workspace, "workspace.archive", json!({ "id": id }))
                    .await?
            }
        },
        Cmd::Terminal { cmd } => match cmd {
            TerminalCmd::Ls { workspace } => {
                let p = json!({ "workspace_id": workspace });
                api.show(View::Terminals, "terminal.list", p).await?
            }
            TerminalCmd::Create {
                cwd,
                workspace,
                title,
                command,
            } => {
                let ws = workspace_for(api, workspace, cwd).await?;
                let mut p = json!({ "workspace_id": ws, "title": title });
                if let Some((cmd, args)) = command.split_first() {
                    p["command"] = json!(cmd);
                    p["args"] = json!(args);
                }
                api.show(View::Terminal, "terminal.create", p).await?
            }
            TerminalCmd::Kill { id } => {
                api.show(View::Terminal, "terminal.kill", json!({ "id": id }))
                    .await?
            }
            TerminalCmd::Rm { id } => {
                let r = api.call("terminal.remove", json!({ "id": id })).await?;
                Output::Text(format!("removed {id}"), r)
            }
            TerminalCmd::Capture { id, scrollback } => {
                let p = json!({ "id": id, "scrollback": scrollback });
                api.show(View::Text, "terminal.capture", p).await?
            }
            TerminalCmd::Attach { id } => {
                code = attach(api, &id, as_json).await?;
                Output::Done
            }
        },
        Cmd::Attention { cmd } => match cmd.unwrap_or(AttentionCmd::Ls) {
            AttentionCmd::Ls => {
                api.show(View::Attention, "attention.list", Value::Null)
                    .await?
            }
            AttentionCmd::Clear { id, target } => {
                let p = json!({ "id": id, "target": target });
                let r = api.call("attention.clear", p).await?;
                let n = r["cleared"].as_u64().unwrap_or(0);
                Output::Text(format!("cleared {n} item(s)"), r)
            }
        },
        Cmd::Hosts => api.show(View::Hosts, "host.list", Value::Null).await?,
        Cmd::Relay { cmd } => match cmd {
            RelayCmd::Status => relay_state(api.call("relay.status.get", json!({})).await?),
            RelayCmd::Enable => relay_state(
                api.call("relay.enabled.set", json!({ "enabled": true }))
                    .await?,
            ),
            RelayCmd::Disable => relay_state(
                api.call("relay.enabled.set", json!({ "enabled": false }))
                    .await?,
            ),
            RelayCmd::Pair { enable } => relay_pair(api, enable, as_json).await?,
        },
        Cmd::Usage { cmd } => match cmd {
            UsageCmd::Features {
                since,
                unused,
                all_hosts,
            } => usage_cli::features(api, since, unused, all_hosts).await?,
        },
        Cmd::Skill { cmd } => match cmd {
            SkillCmd::Ls => api.show(View::Skills, "skill.list", Value::Null).await?,
            SkillCmd::Add { url, path, name } => {
                let p = json!({ "url": url, "path": path, "name": name });
                api.show(View::Skills, "skill.add", p).await?
            }
        },
        Cmd::Host { cmd } => {
            let HostCmd::Rename { name } = cmd else {
                return Ok(code); // `host add` is handled before connecting.
            };
            api.show(View::Json, "cluster.rename", json!({ "name": name }))
                .await?
        }
        Cmd::Cluster { cmd } => {
            let (method, p) = match cmd {
                ClusterCmd::Create { name, address } => (
                    "cluster.create",
                    json!({ "name": name, "address": address }),
                ),
                ClusterCmd::Invite => ("cluster.invite", json!({})),
                ClusterCmd::Join {
                    code,
                    address,
                    self_address,
                } => (
                    "cluster.join",
                    json!({ "code": code, "address": address, "self_address": self_address }),
                ),
                ClusterCmd::Link { address } => ("cluster.link", json!({ "address": address })),
                ClusterCmd::Unlink { member, peer } => {
                    ("cluster.unlink", json!({ "host": member, "peer": peer }))
                }
                ClusterCmd::Remove { member } => ("cluster.remove_host", json!({ "host": member })),
                ClusterCmd::Leave { force } => ("cluster.leave", json!({ "force": force })),
                ClusterCmd::Get => ("cluster.get", Value::Null),
            };
            api.show(View::Json, method, p).await?
        }
        Cmd::Sub {
            topic,
            params,
            from,
        } => {
            let mut sub = api
                .client
                .subscribe(&topic, parse_params(params)?, from, api.host.clone())
                .await?;
            out(&serde_json::to_string(&sub.first)?)?;
            while let Some(ev) = sub.events.recv().await {
                match ev {
                    ClientEvent::Msg(m) => {
                        out(&serde_json::to_string(&m)?)?;
                        if let Some(e) = &m.closed {
                            anyhow::bail!("subscription closed: {}: {}", e.code, e.message);
                        }
                        if m.resync == Some(true) {
                            anyhow::bail!("subscription fell behind; run it again");
                        }
                    }
                    ClientEvent::Bytes(b) => write_out(&b)?,
                }
            }
            match api.client.close_reason() {
                Some((4003, _)) => anyhow::bail!("token revoked"),
                Some((code, reason)) => {
                    anyhow::bail!("the daemon closed the connection ({code} {reason})")
                }
                None => anyhow::bail!("the daemon closed the connection"),
            }
        }
        #[cfg(unix)]
        Cmd::Build(_) => Output::Done,
        // Handled before connecting, or rewritten to `agent` commands.
        Cmd::Daemon { .. }
        | Cmd::Token {
            cmd: TokenCmd::Redeem { .. },
        }
        | Cmd::Pair { .. }
        | Cmd::Debug { .. }
        | Cmd::PtyHolder { .. }
        | Cmd::Hooks { .. }
        | Cmd::SpeechWorker
        | Cmd::Ls { .. }
        | Cmd::Run(_) => Output::Done,
    };
    print_output(output, as_json)?;
    Ok(code)
}

/// The workspace id given, or the Main workspace of the project at `cwd`
/// (default: the current directory), opening the project if needed.
async fn workspace_for(
    api: &Api,
    workspace: Option<String>,
    cwd: Option<PathBuf>,
) -> anyhow::Result<Value> {
    if let Some(w) = workspace {
        return Ok(json!(w));
    }
    let cwd = api.dir(cwd)?;
    let opened = api.call("project.open", json!({ "path": cwd })).await?;
    Ok(opened["workspace"]["id"].clone())
}

/// `project trust`: read the status, then trust the hash it returned, so
/// what gets trusted is what was printed.
async fn project_trust(
    api: &Api,
    path: PathBuf,
    status_only: bool,
    revoke: bool,
) -> anyhow::Result<Output> {
    let shown = path.display().to_string();
    if revoke {
        let r = api
            .call("project.trust", json!({ "path": path, "revoke": true }))
            .await?;
        return Ok(Output::Text(format!("forgot the trust for {shown}"), r));
    }
    let status = api
        .call("project.trust.status", json!({ "path": path }))
        .await?;
    let sections = status["sections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let trusted = status["trusted"] == Value::Bool(true);
    if status["hash"].is_null() {
        let text = format!("{shown}: .paseo/config.toml has no commands to trust");
        return Ok(Output::Text(text, status));
    }
    if status_only || trusted {
        let state = if trusted { "trusted" } else { "not trusted" };
        return Ok(Output::Text(
            format!("{shown}: {state} ({sections})"),
            status,
        ));
    }
    let p = json!({ "path": path, "hash": status["hash"] });
    let r = api.call("project.trust", p).await?;
    Ok(Output::Text(format!("trusted {shown}: {sections}"), r))
}

/// `terminal attach`: returns the exit code.
async fn attach(api: &Api, id: &str, as_json: bool) -> anyhow::Result<i32> {
    match paseo_daemon::attach::attach(&api.client, api.host.clone(), id).await? {
        End::Detached => {
            let list = api.call("terminal.list", Value::Null).await.ok();
            let state = list
                .as_ref()
                .and_then(|l| l.as_array()?.iter().find(|t| t["id"] == id))
                .map(|t| {
                    if t["running"] == Value::Bool(true) {
                        "still running".to_string()
                    } else {
                        format!("exited {}", t["exit_code"])
                    }
                })
                .unwrap_or_else(|| "gone".into());
            eprintln!("\r\ndetached from {id} ({state})");
            if as_json {
                out(&json!({ "detached": true }).to_string())?;
            }
            Ok(0)
        }
        End::Closed(why) => {
            eprintln!("\r\n{why}");
            if as_json {
                out(&json!({ "detached": false, "reason": why }).to_string())?;
            }
            Ok(1)
        }
    }
}

/// Issue a client token through the running daemon (so the cluster hears
/// about it), or straight into the database when none answers.
async fn issue_token(cli: &Cli, config: &Config, name: &str) -> anyhow::Result<String> {
    // `--url et://…`: run `paseo token issue` on that host over SSH.
    if let Some(url) = cli.url.as_deref().filter(|u| paseo_daemon::et::is_et(u))
        && cli.host.is_none()
    {
        return paseo_daemon::et::issue_token(config, url, name).await;
    }
    match connect(cli, config).await {
        Ok(client) => {
            let r = client
                .call("token.issue", json!({ "name": name }), cli.host.clone())
                .await;
            client.shutdown().await;
            Ok(r?["token"].as_str().unwrap_or_default().to_string())
        }
        Err(e) => {
            eprintln!(
                "daemon not reachable ({e:#}); issued locally, \
                 it replicates when the daemon starts"
            );
            paseo_daemon::issue_local_token(config, name).await
        }
    }
}

/// `pair --et`: a `paseo-et` QR and link for `et://<user>@<address>`, carrying
/// the host's SSH Ed25519 public key. Nothing secret goes in the payload.
fn pair_et(address: Option<&str>, user: Option<&str>) -> anyhow::Result<Output> {
    use paseo_daemon::pair;
    let address = address.ok_or_else(|| {
        anyhow::anyhow!(
            "--et needs --address <public host name>, the name the phone dials and whose SSH host key it pins"
        )
    })?;
    let user = match user {
        Some(u) => u.to_string(),
        None => std::env::var("USER")
            .map_err(|_| anyhow::anyhow!("no --user given and $USER is not set"))?,
    };
    let et_address = pair::et_address(&user, address)?;
    let host_key = pair::read_host_key(std::path::Path::new(pair::SSHD_ED25519_PUB))?;
    let uri = pair::et_uri(&et_address, &host_key)?;
    let text = format!(
        "{}\nScan the QR code with the Paseo app (Add host > Scan QR code), or open this \
         link on the phone:\n  {uri}\n\
         The app then shows a public key. Add it to ~/.ssh/authorized_keys on {address} \
         yourself, then tap Connect.",
        pair::qr(&uri)?
    );
    let json = json!({
        "address": et_address,
        "host_key": host_key,
        "uri": uri,
    });
    Ok(Output::Text(text, json))
}

async fn pair(
    cli: &Cli,
    config: &Config,
    name: &str,
    address: Option<&str>,
) -> anyhow::Result<Output> {
    use paseo_daemon::pair;
    let address = address
        .unwrap_or(config.server.listen.primary())
        .to_string();
    let (host, _) = pair::split_address(&address)?;
    let token = issue_token(cli, config, name).await?;
    let uri = pair::uri(&address, &token)?;
    let link = pair::app_link(&uri);
    if pair::is_local_only(&host) {
        eprintln!(
            "warning: {address} is only reachable from this machine. Forward it (ET, \
             `ssh -L`) and use the forwarded address on the phone, or pass \
             --address with a LAN or Tailscale name; the daemon must listen there too."
        );
    }
    let text = format!(
        "{}\nToken '{name}' issued. Scan the QR code with the Paseo app, or open this \
         link on the phone:\n  {link}\n\
         Or in the app: Add host > Direct connection, host and port {address}, \
         password the token:\n  {token}",
        pair::qr(&uri)?
    );
    let json = json!({
        "name": name,
        "token": token,
        "address": address,
        "uri": uri,
        "link": link,
        "url": format!("ws://{address}/ws"),
    });
    Ok(Output::Text(text, json))
}

/// `pair --invite <preset>`: an invitation on this daemon and the app's
/// direct link carrying it (`?invite=`). No token exists until it is redeemed.
async fn pair_invite(
    cli: &Cli,
    config: &Config,
    preset: &str,
    label: Option<&str>,
    address: Option<&str>,
) -> anyhow::Result<Output> {
    use paseo_daemon::pair;
    let address = address
        .unwrap_or(config.server.listen.primary())
        .to_string();
    let (host, _) = pair::split_address(&address)?;
    let params = if preset == "owner" {
        json!({ "targetKind": "existing_account", "targetAccountId": paseo_core::auth::OWNER_ACCOUNT })
    } else {
        let permissions = paseo_core::permissions::preset(preset)
            .ok_or_else(|| anyhow::anyhow!("unknown preset {preset}"))?;
        let mut name = preset.to_string();
        name[..1].make_ascii_uppercase();
        json!({
            "targetKind": "new_account",
            "targetLabel": label.unwrap_or(&name),
            "targetPermissions": permissions,
        })
    };
    let client = connect(cli, config).await?;
    let created = client
        .call("access.invitation.create", params, cli.host.clone())
        .await;
    client.shutdown().await;
    let created = created?;
    let secret = created["token"].as_str().unwrap_or_default();
    let uri = pair::invite_uri(&address, secret)?;
    let link = pair::app_link(&uri);
    if pair::is_local_only(&host) {
        eprintln!(
            "warning: {address} is only reachable from this machine. Pass --address with a \
             LAN or Tailscale name; the daemon must listen there too."
        );
    }
    let text = format!(
        "{}\nInvitation ({preset}) created; it works once and expires {}. Scan the QR code \
         with the Paseo app, or open this link on the device:\n  {link}\n\
         From another machine: paseo host add '{uri}'",
        pair::qr(&uri)?,
        created["invitation"]["expiresAt"]
            .as_str()
            .unwrap_or("in 24 hours"),
    );
    let json = json!({
        "invitation": created["invitation"],
        "invite": secret,
        "address": address,
        "uri": uri,
        "link": link,
    });
    Ok(Output::Text(text, json))
}

/// `relay status|enable|disable`: the route's state in one line (`--json` prints the result).
fn relay_state(v: Value) -> Output {
    let enabled = v["enabled"].as_bool().unwrap_or(false);
    let mut text = format!(
        "relay {} ({}, {})",
        if enabled { "enabled" } else { "disabled" },
        v["state"].as_str().unwrap_or("unknown"),
        v["endpoint"].as_str().unwrap_or_default(),
    );
    if let Some(error) = v["error"].as_str() {
        text.push_str(&format!("\nerror: {error}"));
    }
    Output::Text(text, v)
}

/// A question needs a person on both ends, and `--json` output has to stay JSON.
fn can_ask(as_json: bool) -> bool {
    use std::io::IsTerminal;
    !as_json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// TS `confirmRelayPairing`: off unless the user says yes.
fn confirm_relay_pairing() -> std::io::Result<bool> {
    use std::io::Write;
    let mut err = std::io::stderr();
    write!(
        err,
        "Your connection is end-to-end encrypted. The relay cannot read your code or messages.\n\
         Enable relay to pair a device? [y/N] "
    )?;
    err.flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(is_yes(&answer))
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `relay pair`: a single-use offer for this host over the relay, as the link
/// the app opens and a QR code of it. No token is issued here.
async fn relay_pair(api: &Api, enable: bool, as_json: bool) -> anyhow::Result<Output> {
    use paseo_daemon::pair;
    let status = api.call("relay.status.get", json!({})).await?;
    if status["enabled"] != true {
        if !enable && !(can_ask(as_json) && confirm_relay_pairing()?) {
            anyhow::bail!(
                "the relay is off for this host; run `paseo relay pair --enable` to turn it on and pair"
            );
        }
        api.call("relay.enabled.set", json!({ "enabled": true }))
            .await?;
    }
    let offer = api.call("relay.offer.create", json!({})).await?;
    let url = offer["url"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the daemon returned no pairing link"))?;
    let text = format!(
        "{}\nRelay pairing link, single use, expires {}. Scan the QR code with the Paseo app, \
         or open this link on the phone:\n  {url}",
        pair::qr(url)?,
        offer["expiresAt"].as_str().unwrap_or("in 24 hours"),
    );
    Ok(Output::Text(text, offer))
}

/// `token redeem`: choose a token and redeem `invite` for it, the hello
/// naming the device `name`.
async fn token_redeem(
    cli: &Cli,
    config: &Config,
    invite: &str,
    name: &str,
) -> anyhow::Result<Output> {
    paseo_core::client::set_identity(
        Some(config.reported_version()),
        paseo_protocol::ClientInfo {
            name: Some(name.to_string()),
            ..Default::default()
        },
    );
    let url = ws_url(cli, config);
    let token = format!("psk_{}", paseo_core::ids::secret(24));
    let client = Client::redeem(&url, invite, &token).await?;
    let status = client.call("access.status.get", json!({}), None).await;
    client.shutdown().await;
    let account = status?["currentAccount"]["id"].clone();
    Ok(Output::Text(
        token.clone(),
        json!({ "token": token, "name": name, "accountId": account }),
    ))
}

/// `host add <link>`: choose a token, redeem the link's invitation for it,
/// and save it for the link's address.
async fn host_add(config: &Config, link: &str) -> anyhow::Result<Output> {
    let (address, invite) = paseo_daemon::pair::parse_invite_link(link)?;
    let url = format!("ws://{address}/ws");
    let token = format!("psk_{}", paseo_core::ids::secret(24));
    // Saved first: if the welcome is lost after the daemon redeemed the
    // invitation, the saved token already works. A refusal puts back what
    // was saved before.
    let before = paseo_daemon::remotes::token(config, &url)?;
    paseo_daemon::remotes::save(config, &url, &token)?;
    let client = match Client::redeem(&url, &invite, &token).await {
        Ok(c) => c,
        Err(e) => {
            if paseo_core::client::is_unauthorized(&e) {
                match before {
                    Some(t) => paseo_daemon::remotes::save(config, &url, &t)?,
                    None => paseo_daemon::remotes::forget(config, &url)?,
                }
            }
            return Err(e.context(format!("redeeming the invitation at {url}")));
        }
    };
    let status = client.call("access.status.get", json!({}), None).await;
    client.shutdown().await;
    let account = status?["currentAccount"].clone();
    let text = format!(
        "Added {address} as {} ({}). Use it with --url {url}",
        account["label"].as_str().unwrap_or_default(),
        account["id"].as_str().unwrap_or_default(),
    );
    Ok(Output::Text(
        text,
        json!({ "url": url, "account": account }),
    ))
}

fn install(config: &Config, print: bool) -> anyhow::Result<Output> {
    use paseo_daemon::service::{UnitSpec, unit_for_os};
    let user_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    let spec = UnitSpec {
        exe: std::env::current_exe()?.canonicalize()?,
        path_env: std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
        paseo_home: Config::home_env().map(|_| config.home.clone()),
        log_file: config.home.join("launchd.log"),
    };
    let unit = unit_for_os(&spec, &user_home)?;
    if print {
        write_out(unit.contents.as_bytes())?;
        eprintln!(
            "\n# install at {}, then:\n{}",
            unit.path.display(),
            unit.enable
        );
        return Ok(Output::Done);
    }
    if let Some(dir) = unit.path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let existed = unit.path.exists();
    std::fs::write(&unit.path, &unit.contents)?;
    Ok(Output::Text(
        format!(
            "{} {}\nEnable it with:\n{}",
            if existed { "Replaced" } else { "Wrote" },
            unit.path.display(),
            unit.enable
        ),
        json!({ "path": unit.path, "replaced": existed, "enable": unit.enable }),
    ))
}

/// `holder-stop --wait`: seconds, with an optional `s` or `m` suffix.
#[cfg(unix)]
fn parse_stop_wait(text: &str) -> Result<u64, String> {
    let (number, scale) = match text.strip_suffix('m') {
        Some(minutes) => (minutes, 60),
        None => (text.strip_suffix('s').unwrap_or(text), 1),
    };
    let max = paseo_agents::holder::MAX_STOP_WAIT_SECS;
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|secs| (1..=max).contains(secs))
        .ok_or_else(|| format!("expected a duration from 1s to {max}s, like 30s or 2m"))
}

fn parse_params(p: Option<String>) -> anyhow::Result<Value> {
    Ok(match p {
        Some(s) => serde_json::from_str(&s)?,
        None => Value::Null,
    })
}

fn ws_url(cli: &Cli, config: &Config) -> String {
    cli.url
        .clone()
        .unwrap_or_else(|| format!("ws://{}/ws", config.server.listen.primary()))
}

/// The daemon's address for a browser login: `--url` or the listen address,
/// with `localhost` for a loopback or unspecified IP. The login cookie is per
/// host and the app rewrites loopback IPs to `localhost`, so a `127.0.0.1`
/// link would set a cookie the app never sends.
fn web_base(cli: &Cli, config: &Config) -> String {
    let (scheme, authority) = match &cli.url {
        Some(url) => {
            let (scheme, rest) = match url.split_once("://") {
                Some(("wss" | "https", rest)) => ("https", rest),
                Some((_, rest)) => ("http", rest),
                None => ("http", url.as_str()),
            };
            (scheme, rest.split('/').next().unwrap_or(rest))
        }
        None => ("http", config.server.listen.primary()),
    };
    let local = |host: &str| {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
    };
    match paseo_daemon::pair::split_address(authority) {
        Ok((host, port)) if local(&host) => format!("{scheme}://localhost:{port}"),
        _ => format!("{scheme}://{authority}"),
    }
}

async fn connect(cli: &Cli, config: &Config) -> anyhow::Result<Client> {
    // Prompts sent from here record this machine as a `cli` device (`agent origin`).
    paseo_core::client::set_identity(
        Some(config.reported_version()),
        paseo_protocol::ClientInfo {
            name: Some(config.host_name()),
            kind: Some("cli".into()),
            platform: Some(std::env::consts::OS.into()),
            ..Default::default()
        },
    );
    // `et://`: over an ET tunnel, token issued over SSH unless given.
    if let Some(url) = cli.url.as_deref().filter(|u| paseo_daemon::et::is_et(u)) {
        return paseo_daemon::et::connect(config, url, cli.token.as_deref()).await;
    }
    // This home's daemon over its local socket: no token. An explicit
    // `--url` or `--token` means TCP.
    if cli.url.is_none()
        && cli.token.is_none()
        && let Some(c) = paseo_daemon::local_connect(config).await
    {
        return Ok(c);
    }
    let url = ws_url(cli, config);
    match &cli.token {
        Some(t) => Client::connect(&url, t).await,
        None => match paseo_daemon::remotes::token(config, &url)? {
            // A host this machine joined with `host add`.
            Some(t) => Client::connect(&url, &t).await,
            None => paseo_daemon::cli_connect(config, &url).await,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn workspace_isolation_uses_jj_terminology() -> anyhow::Result<()> {
        let args = ["paseo", "workspace", "create"];
        Cli::try_parse_from(args)?;
        Cli::try_parse_from(args.into_iter().chain(["--isolation", "managed"]))?;
        for value in ["jj", "local", "worktree"] {
            Cli::try_parse_from(
                args.into_iter()
                    .chain(["--project", "p", "--isolation", value]),
            )?;
        }
        let help = Cli::try_parse_from(args.into_iter().chain(["--help"]))
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("--isolation") && help.contains("jj") && !help.contains("worktree"));
        Ok(())
    }

    #[test]
    fn agent_origin_takes_an_optional_message() -> anyhow::Result<()> {
        let cli = Cli::try_parse_from(["paseo", "agent", "origin", "agt_1", "itm_1"])?;
        assert!(matches!(
            cli.cmd,
            Cmd::Agent { cmd: AgentCmd::Origin { ref id, message: Some(ref m) } }
                if id == "agt_1" && m == "itm_1"
        ));
        let cli = Cli::try_parse_from(["paseo", "agent", "origin", "agt_1"])?;
        assert!(matches!(
            cli.cmd,
            Cmd::Agent {
                cmd: AgentCmd::Origin { message: None, .. }
            }
        ));
        Ok(())
    }

    /// Positional args named like a global flag would be read as that flag.
    #[test]
    fn positionals_do_not_shadow_global_flags() -> anyhow::Result<()> {
        let cli = Cli::try_parse_from(["paseo", "token", "revoke", "smoke"])?;
        assert!(cli.token.is_none());
        assert!(
            matches!(cli.cmd, Cmd::Token { cmd: TokenCmd::Revoke { ref target } } if target == "smoke")
        );
        let cli = Cli::try_parse_from(["paseo", "cluster", "remove", "hst_b"])?;
        assert!(cli.host.is_none());
        assert!(
            matches!(cli.cmd, Cmd::Cluster { cmd: ClusterCmd::Remove { ref member } } if member == "hst_b")
        );
        let cli = Cli::try_parse_from(["paseo", "cluster", "unlink", "hst_b"])?;
        assert!(cli.host.is_none());
        Cli::command().debug_assert();
        Ok(())
    }

    /// The login cookie is per host: loopback listens print `localhost`.
    #[test]
    fn web_login_uses_the_listen_host() -> anyhow::Result<()> {
        let mut config = Config::default();
        let cli = Cli::try_parse_from(["paseo", "daemon", "status"])?;
        for (listen, base) in [
            ("127.0.0.1:7767", "http://localhost:7767"),
            ("0.0.0.0:7767", "http://localhost:7767"),
            ("[::1]:7767", "http://localhost:7767"),
            ("192.168.1.5:7767", "http://192.168.1.5:7767"),
            ("box.lan:7767", "http://box.lan:7767"),
        ] {
            config.server.listen = listen.into();
            assert_eq!(web_base(&cli, &config), base, "{listen}");
        }
        for (url, base) in [
            ("ws://127.0.0.1:9/ws", "http://localhost:9"),
            ("ws://[::1]:9/ws", "http://localhost:9"),
            ("ws://box.lan:9/ws", "http://box.lan:9"),
            (
                "wss://paseo.example.com:443/ws",
                "https://paseo.example.com:443",
            ),
        ] {
            let cli = Cli::try_parse_from(["paseo", "--url", url, "daemon", "status"])?;
            assert_eq!(web_base(&cli, &config), base, "{url}");
        }
        Ok(())
    }

    #[test]
    fn json_flag_works_anywhere() -> anyhow::Result<()> {
        for args in [
            &["paseo", "--json", "agent", "ls"][..],
            &["paseo", "agent", "ls", "--json"],
            &["paseo", "terminal", "ls", "--json"],
            &["paseo", "attention", "--json"],
            &["paseo", "agent", "logs", "agt_1", "--json"],
            &["paseo", "daemon", "stop", "--json"],
        ] {
            assert!(Cli::try_parse_from(args)?.json, "{args:?}");
        }
        let cli = Cli::try_parse_from(["paseo", "agent", "create", "hi", "--provider", "codex"])?;
        assert!(
            matches!(cli.cmd, Cmd::Agent { cmd: AgentCmd::Create(ref a) } if a.prompt.as_deref() == Some("hi") && a.provider == "codex")
        );
        assert!(
            Cli::try_parse_from(["paseo", "agent", "create", "--cwd", ".", "--workspace", "w"])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn relay_commands_parse() -> anyhow::Result<()> {
        for verb in ["status", "enable", "disable", "pair"] {
            let cli = Cli::try_parse_from(["paseo", "relay", verb])?;
            assert!(matches!(cli.cmd, Cmd::Relay { .. }), "{verb}");
        }
        assert!(Cli::try_parse_from(["paseo", "relay"]).is_err());
        assert!(Cli::try_parse_from(["paseo", "relay", "pair", "--enable"]).is_ok());
        Ok(())
    }

    #[test]
    fn only_a_yes_turns_the_relay_on() {
        for yes in ["y\n", "Yes\r\n", " Y "] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "yep\n"] {
            assert!(!is_yes(no), "{no:?}");
        }
        assert!(!can_ask(true));
    }

    #[test]
    fn broken_pipe_is_quiet() {
        let e = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(is_broken_pipe(&e.context("printing")));
        assert!(!is_broken_pipe(&anyhow::anyhow!("other")));
    }
}
