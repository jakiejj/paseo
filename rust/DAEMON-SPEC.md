# Paseo daemon: feature spec for a new Rust daemon

## Ground rules

This is a new project. Paseo is a source to borrow from, not a contract.

**Preserve upstream TypeScript behavior by default.** For a feature both products support,
use the upstream implementation and tests as the reference. Compare what users can do and
what they see, including intermediate states, errors, retries and recovery. A different
implementation alone is no reason to change those outcomes.

- Reuse upstream TS/TSX when practical. Implement the [shared app interfaces](DESIGN.md#d10-reuse-the-paseo-apps-ui-behind-a-new-data-layer) in Rust by default.
- Keep RS improvements. Add new functionality through separate capabilities or extensions.
  If a feature is unavailable, omit its capability and report unsupported when called.
- Change behavior only for a concrete reason, such as fixing a bug or respecting a different
  workspace model. Record the upstream behavior, what changes for users, why the change helps
  and how to verify it in the owning feature spec. Link the decision from the relevant
  [parity scenario](../docs/parity-scenarios.md). Treat unexplained differences as open parity gaps.

RS owns its protocol, storage, runtime and packaging. The original Paseo app need not connect
to RS. There is no requirement to support upstream wire messages, `$PASEO_HOME` files, PID files
or CLI packaging. Keep compatibility within each product as described in
[protocol compatibility](../docs/protocol-compatibility.md). Remote access goes over Eternal
Terminal (§6.6).

## Reading the feature inventory

This spec covers `packages/server` (about 210k LOC of TypeScript) and breaks it into features you can keep or drop. Each feature lists:

- its behavior,
- the WebSocket messages it owns,
- the state it persists,
- the external commands and services it uses,
- the upstream edge cases to check, with `file:line` references,
- what it depends on,
- its size in TypeScript,
- the proposed Rust design.

Paths are relative to `packages/server/src/server/` unless they start with `protocol/`, which means `packages/protocol/src/`. LOC counts exclude tests.

**How to pick:** tick `[x] KEEP` or `[x] DROP` on each feature, or name a preset from §10. Section 0 is required by every preset. Dropping a feature means:

- its code is not compiled in (one Cargo feature per feature), and
- the daemon's capability list omits it, so the client hides the UI.

**Built:** v1 has no Cargo features. Dropped features are not implemented at all and every implemented crate is a KEEP row, so there is nothing to compile out yet; DESIGN D2 records the design for when there is.

The selection sheet (§1) records what v1 builds. A **New design** note marks a decision that replaces Paseo's behavior, and a **Built:** note marks where the Rust daemon differs from a proposed Rust design. [DESIGN.md](DESIGN.md) owns the architecture and [API.md](API.md) the names and behavior as built.

---

## 0. Core (always required)

These parts make the daemon reachable from a client. Every preset needs all of them.

### 0.1 Process model and lifecycle

- **TypeScript today:**
  - A supervisor (`packages/server/scripts/supervisor.ts`) forks the worker (`daemon-worker.ts`).
  - They talk over IPC with `paseo:ready`, `paseo:shutdown`, `paseo:restart`, `paseo:supervisor-heartbeat` (every 1s) and `paseo:graceful-shutdown`. The supervisor hard-kills the worker after 10s.
- **PID lock:** the file `$PASEO_HOME/paseo.pid` holds `{pid,startedAt,hostname,uid,listen,serverId,desktopManaged,heartbeat,bootId}`. Its mtime is touched every 30s. Keep the idea (single instance, discoverable listen address and credential) and pick your own format.
- **RPCs:**
  - `restart_server_request`, `shutdown_server_request`
  - `daemon.update`, which runs `npm i -g @getpaseo/cli@latest`. Not borrowed; the new project ships its own binary.
- **Rust design:** one binary that is both daemon and CLI (`<name> daemon start`, `<name> hooks …`, client commands later). The supervisor becomes either an optional `paseo-daemon supervise` mode or nothing, letting systemd/launchd/Electron restart the daemon. Graceful shutdown uses `tokio::signal` plus a `CancellationToken` tree.
- **Built:** `paseo daemon run|stop|status|install`, no supervisor (DESIGN D7). The PID lock is an OS lock on `daemon.pid` with the pid and the listen address inside (the CLI uses that address while the lock is held, so `daemon run --listen` needs no matching `--url`), and no heartbeat; README "Running as a service" has the details. The shutdown and restart RPCs are after v1: `paseo daemon stop` stops the daemon with a local signal, and the service manager (systemd) restarts it.

### 0.2 HTTP and WebSocket transport

- **Listen forms:** `pipe`, `unix:`, port, `host:port`, or a comma-separated list. The default is `127.0.0.1:6767`. Tailscale is detected.
- **Middleware order** (bootstrap.ts):
  1. service proxy (§5.3)
  2. Host allowlist (DNS-rebinding guard, see SECURITY.md)
  3. CORS (`paseo://app` plus configured origins)
  4. `POST /api/terminal-activity` (§4.3)
  5. web UI (§6.5)
  6. bearer auth
  7. JSON routes
- **Routes:** `GET /api/health`, `GET /api/status`, `GET /api/files/download` (§3.9), `/public`, `POST /mcp/agents` (§2.10).
- **WebSocket `/ws`:**
  - maxPayload is 100MiB. An optional subprotocol `paseo.bearer.<token>` carries the token.
  - Top-level frames are `ping`, `hello`, `tunnel_hello` (§6.2), `recording_state` and `session{message}`. The daemon replies with `pong` and `hello.rejected`.
  - `hello` carries `{clientId, clientType, protocolVersion:1, auth{password|localCredential}, sessionPermissions, capabilities}`.
  - Close codes:

    | Code | Meaning             |
    | ---- | ------------------- |
    | 4001 | No hello within 15s |
    | 4002 | Bad hello           |
    | 4003 | Protocol            |
    | 4401 | Auth                |
    | 1001 | Going away          |

  - Sessions resume within 90s. The app lease is 45s. The outbound buffer cap is 8MiB.
  - Binary chunking uses opcode `0x31` (feature `binaryChunkingV1`).
  - Errors are `rpc_error{requestId,requestType,error,code}`.

- **Dispatch:** `session.ts` `handleMessage` (:2512) calls `dispatchInboundMessage` (:2780), which fans out to about 18 domain dispatchers.
  - Owned subscriptions use `subscription.release.request`. Session events use `session.events.set_subscription.request`.
  - Message receipts are persisted in `agent-requests/`, which makes create and send idempotent across reconnects.
- **`server_info.features`:** about 100 boolean flags (`websocket-server.ts:2120-2343`). In Rust, derive the set from enabled Cargo features plus runtime config. Borrow the idea as a short capability list in the hello reply, listing only compiled-in features; the client hides what is missing.
- **Requirement: the WebSocket runs over any byte stream.** A session must not care whether its bytes arrive over TCP, a Unix socket, a Windows pipe, the relay or an Eternal Terminal tunnel (§6.6). Accept on the `/ws` route for HTTP listeners, and expose a `serve_stream(impl AsyncRead + AsyncWrite)` entry point that runs `tokio_tungstenite::accept_async` on a raw stream. Everything above the WebSocket (hello, auth, sessions, binary frames) is shared. No feature may read the peer's socket address. "Is this caller local?" is decided by the listener the stream came in on, not by the remote IP, because an ET or SSH tunnel always arrives from loopback.
- **Rust design:**
  - Use `axum` with `tower-http` (CORS, trace) and axum's WebSocket support (`tokio-tungstenite`).
  - Each session is one actor task with an `mpsc` outbound queue and byte accounting.
  - Generate message types from the Zod schemas: `protocol/` → JSON Schema → `typify` → serde enums tagged on `type`. Prune it to the messages of the features you keep. Better still, write the Rust types by hand for the kept subset and generate TypeScript for the client from them (`ts-rs` or `schemars` → JSON Schema), so Rust owns the protocol.
  - Domain dispatchers are a `trait Domain { fn handles(&self, ty:&str)->bool; async fn handle(...) }` registry, compiled in per Cargo feature.
  - **Built:** DESIGN D1 and D2 replace the message types and dispatchers: one method registry, calls and subscriptions, Rust-owned types. The default listen address is `127.0.0.1:6866`. Session resume, the 8 MiB outbound cap and `0x31` chunking are gone; a reconnect resubscribes with `from`. Per-connection limits (calls in flight, open subscriptions) answer `limit_exceeded`. API.md "Wire behavior" has the numbers.
  - **Built:** `[server] listen` takes one address, a comma list or an array; `serve` binds each before serving any. Local clients (CLI, `pair`, MCP URLs) use the first. The hello timeout is `[server] hello_timeout_ms` (15s).
  - **Built:** `serve_stream` is after v1: every v1 listener is TCP (`serve`/`serve_on`), and ET and SSH tunnels arrive as loopback TCP. It comes with the first non-TCP listener (Unix socket, pipe or relay). No code derives locality from the peer address, so the rule above already holds.
- **LOC:** `websocket-server.ts` 3.7k, the session-dispatch part of `session.ts` about 3k, `bootstrap.ts` 2.2k.

### 0.3 Local authentication and permissions

- **Password:** optional, from `auth.password` or `PASEO_PASSWORD`, hashed with bcrypt at cost 12.
- **Local credential:** 32 random bytes in the file `local-credential` (mode 0600). The CLI and desktop app use it.
- **Permissions:**
  - `daemon.read`, `daemon.manage`, `tunnel.manage`, `access.manage`
  - `workspace.read`, `workspace.write`, `workspace.manage`
  - `automation.manage`, `hub.execute`
- **Message-to-permission map:** `operation-permissions.ts` (530 LOC). Port this as a static table.
- **Rust design:** use the `bcrypt` crate and `subtle` for constant-time comparison. Principals are an `Arc<Principal>` attached to the session.
- **Built:** DESIGN D6 replaces all of this: named client and agent tokens, no password, no permission scopes.

### 0.4 Config

- **Precedence:** CLI flag, then env, then `config.json`, then default.
- **Schema:** `PersistedConfigSchema` v1. Top-level keys are `daemon{listen,hostnames,mcp,git,cors,relay,auth,serviceProxy,usage,…}`, `app`, `worktrees`, `providers`, `agents`, `plugins`, `features`, `log`. Env vars are `PASEO_*`.
- **RPCs:** `get_daemon_config`, `set_daemon_config`, `daemon.config.reload`.
- **Rust design:** serde structs with `#[serde(default)]`. Use `#[serde(deny_unknown_fields)]` so typos fail loudly; there is no other writer to protect.
- **Built:** `$PASEO_RS_HOME/config.toml`, read by each crate for its own section. Every section struct has `deny_unknown_fields` and `Config::load` refuses top-level names outside `config::SECTIONS`, so a typo stops the daemon with an error naming the key. `listen` precedence: `daemon run --listen`, then `PASEO_LISTEN`, then the file, then `127.0.0.1:6866`; no other key has an env or flag override. README "config.toml" lists every section. The config RPCs are after v1: edit the file and restart the daemon; `notify.config.*` and `groq.key.*` cover the settings the app edits. Load layers with `figment` or by hand. Rename `PASEO_*` env vars and the home directory to the new project's name.

### 0.5 Persistence (`$PASEO_HOME`)

- **Layout:**

  | Path                                 | Contents                |
  | ------------------------------------ | ----------------------- |
  | `config.json`                        | Daemon config           |
  | `server-id`                          | `srv_` + 9 random bytes |
  | `daemon-keypair.json`                | Relay keypair           |
  | `paseo.pid`                          | PID lock                |
  | `local-credential`                   | Local credential        |
  | `daemon.log`                         | Log                     |
  | `push-tokens.json`                   | Push tokens             |
  | `finish-subscriptions.json`          | Finish subscriptions    |
  | `hosts.json`                         | Connected hosts         |
  | `hub-relationship.json`              | Hub enrollment          |
  | `agents/{cwd-with-dashes}/{id}.json` | Agent records           |
  | `schedules/{id}.json`                | Schedules               |
  | `projects/`                          | Projects and workspaces |
  | `runtime/managed-processes/`         | Managed process records |
  | `terminal-worker/`                   | Terminal worker records |
  | `plugins/`                           | Plugin installs         |
  | `plugin-settings/`                   | Plugin settings         |
  | `agent-requests/`                    | Message receipts        |
  | `creations/`                         | Creation records        |
  | `worktrees/`                         | Worktree checkouts      |
  | `models/local-speech/`               | Speech models           |

- **Write rules:** every write is atomic (write a temp file, then rename). Secret files are mode 0600.
- **Migrations:** there is one (backfill-workspace-id). Schemas are Zod and there is no migration framework (see `docs/data-model.md`).
- **Rust design:**
  - One `paseo-store` crate with `write_json_atomic` (`tempfile::NamedTempFile::persist`) and a per-path async mutex.
  - Use a fresh home directory. Nothing needs to read Paseo's files. Consider SQLite (`rusqlite`) for agents, schedules and runs instead of one JSON file per record; it removes the per-file locking and the unbounded `runs[]` problem (§5.1). Keep JSON for config.
- **Built:** SQLite for all state (DESIGN D3) and TOML for config, under `$PASEO_RS_HOME` (default `~/.paseo-rs`). Schema changes are additive only: each crate creates its tables with `CREATE TABLE IF NOT EXISTS` and adds missing columns at startup. Ordered, versioned steps are after v1, for the first change that is not additive.

### 0.6 Logging, status, diagnostics

- **Logging today:** pino writes JSON lines to `daemon.log`, rotated at 10MB with 3 files kept.
- **RPCs:**
  - `daemon.get_status`
  - `diagnostics`, which returns a plain-text report
  - `client_heartbeat`, which feeds presence (§5.5)
- **Rust design:** `tracing`, `tracing-subscriber` with a JSON layer, and `tracing-appender` or `file-rotate`. Keep pino-compatible field names (`level`, `time`, `msg`) if any tooling reads the log.
- **Built:** `tracing` writes text lines to `daemon.log` with its own size rotation (10 MiB, three old files kept). `daemon.status` (printed by `paseo daemon status`) reports version, uptime, pid, paths, counts and providers.

**Core size:** about 15-18k LOC of TypeScript. Expect about 6-8k LOC of Rust, excluding generated protocol types.

---

## 1. Selection sheet

Fill this in. The IDs refer to the sections below. "later" in the DROP column means deferred to a later version (DESIGN.md, Later versions). "Needs" lists hard dependencies. Size is TypeScript LOC.

| ID                                   | Feature                                                                                                                    | Needs                          | Size                                         | KEEP | DROP  |
| ------------------------------------ | -------------------------------------------------------------------------------------------------------------------------- | ------------------------------ | -------------------------------------------- | ---- | ----- |
| **2 Agents**                         |                                                                                                                            |                                |                                              |      |       |
| 2.1                                  | Agent manager and storage — _no refresh, detach or metadata methods; rename is `agent.rename`_                             | 0                              | 7k                                           | [x]  | [ ]   |
| 2.2                                  | Timeline — _get, page and the `agent.timeline` topic; search, prompt list and append after v1_                             | 2.1                            | 3k                                           | [x]  | [ ]   |
| 2.3                                  | Messaging: queue, steer, wait-for-finish — _each prompt its own turn, `agent.wait`; steer later (D4)_                      | 2.1                            | 2k                                           | [x]  | [ ]   |
| 2.4                                  | Permissions and live config (mode, model, thinking) — _mode and model; no thinking level_                                  | 2.1                            | 1.5k                                         | [x]  | [ ]   |
| 2.5                                  | Provider framework, catalog, installation — _catalog probed once per run; adapters run from `PATH` or `npx`, no installer_ | 2.1                            | 5.5k                                         | [x]  | [ ]   |
| 2.6                                  | Provider: Claude Code — _v1 via ACP adapter; native later_                                                                 | 2.5                            | 9.5k                                         | [ ]  | later |
| 2.7                                  | Provider: Codex — _v1 via ACP adapter; native later_                                                                       | 2.5                            | 11k                                          | [ ]  | later |
| 2.8a                                 | Provider: generic ACP                                                                                                      | 2.5                            | 4.7k                                         | [x]  | [ ]   |
| 2.8b                                 | ACP presets: Copilot, Cursor, Kimi, Kiro, Trae — _Antigravity maybe later_                                                 | 2.8a                           | 0.8k                                         | [ ]  | [x]   |
| 2.9                                  | Provider: OpenCode                                                                                                         | 2.5, 5.4                       | 10k                                          | [ ]  | [x]   |
| 2.10                                 | Provider: Pi                                                                                                               | 2.5                            | 3.6k                                         | [ ]  | [x]   |
| 2.11                                 | Provider: OMP                                                                                                              | 2.5                            | 3.8k                                         | [ ]  | [x]   |
| 2.12                                 | Paseo MCP server for agents                                                                                                | 2.1                            | 4k                                           | [x]  | [ ]   |
| 2.13                                 | Subagents: Paseo child agents and provider subagents — _child agents; provider subagents shown flat_                       | 2.1                            | 1.5k                                         | [x]  | [ ]   |
| 2.14                                 | Rewind and fork context — _later (D4)_                                                                                     | 2.6/2.7/…                      | 1.5k                                         | [ ]  | later |
| 2.15                                 | Background work — _back with native adapters (D4)_                                                                         | 2.1                            | 0.6k                                         | [ ]  | later |
| 2.16                                 | Skills install and selection                                                                                               | 2.1                            | 1k                                           | [x]  | [ ]   |
| 2.17                                 | Structured generation — _one Groq chat call, shares the dictation key_                                                     | Groq key                       | 1k                                           | [x]  | [ ]   |
| 2.18                                 | Restart recovery and idle cleanup                                                                                          | 2.1                            | 0.8k                                         | [x]  | [ ]   |
| 2.19                                 | Import of native provider sessions — _Claude and Codex_                                                                    | 2.5                            | 1.2k                                         | [x]  | [ ]   |
| 2.20                                 | Fork and handoff (**priority P1**, after v1) — _later, P1_                                                                 | 2.2, D3                        | new, ~0.5k Rust                              | [ ]  | later |
| 2.21                                 | Shared threads (**priority P1**, after v1) — _later, P1_                                                                   | 2.2, D3                        | new, ~1k Rust                                | [ ]  | later |
| **3 Workspaces, git, files**         |                                                                                                                            |                                |                                              |      |       |
| 3.1                                  | Projects: open, clone, icon, suggestions — _open folder + clone by URL; no icons, no repo search_                          | 0                              | 1.5k                                         | [x]  | [ ]   |
| 3.2                                  | `paseo.json` project config — _D9 TOML, gated by project trust_                                                            | 3.1                            | 0.7k                                         | [x]  | [ ]   |
| 3.3                                  | Workspaces: create, archive, pin, labels, attention — _D5 model; create is idempotent by `op`_                             | 3.1                            | 4.5k                                         | [x]  | [ ]   |
| 3.4                                  | Worktrees — _D5_                                                                                                           | 3.3, 3.5                       | 6.5k                                         | [x]  | [ ]   |
| 3.5                                  | Checkout: status and git mutations — _commit, push, pull, merge (optionally squash) buttons_                               | 0                              | 7k                                           | [x]  | [ ]   |
| 3.6                                  | Diffs and diff subscriptions — _`git.diff` call; clients refetch on `git.status` deltas_                                   | 3.5                            | 2.2k                                         | [x]  | [ ]   |
| 3.7                                  | Git observation (watchers, background fetch) — _watch .git; no background fetch_                                           | 3.5                            | 6k                                           | [x]  | [ ]   |
| 3.8a                                 | Forge: GitHub (`gh`) — _later version_                                                                                     | 3.5                            | 6k                                           | [ ]  | later |
| 3.8b                                 | Forge: GitLab (`glab`)                                                                                                     | 3.5                            | 4k                                           | [ ]  | [x]   |
| 3.8c                                 | Forge: Gitea (`tea`)                                                                                                       | 3.5                            | 3k                                           | [ ]  | [x]   |
| 3.8d                                 | Change-request watches and auto-archive on merge — _needs a forge_                                                         | 3.8\*, 3.3                     | 1k                                           | [ ]  | later |
| 3.9                                  | Files: explorer, read/write, upload, download                                                                              | 0                              | 3.9k                                         | [x]  | [ ]   |
| 3.10                                 | Directory suggestions — _`fs.suggest`: browse a path or search names under home_                                           | 0                              | 0.95k                                        | [x]  | [ ]   |
| 3.11                                 | Workspace auto-name (LLM picks the branch) — _via 2.17; title, and the branch only when it is a placeholder_               | 2.17, 3.3                      | 0.5k                                         | [x]  | [ ]   |
| **4 Terminals**                      |                                                                                                                            |                                |                                              |      |       |
| 4.1                                  | Terminals (PTY, headless mirror, binary stream)                                                                            | 0                              | 4.2k                                         | [x]  | [ ]   |
| 4.2                                  | Terminal worker (terminals survive restart) — _pty-holder, D7_                                                             | 4.1                            | 4.6k                                         | [ ]  | later |
| 4.3                                  | Terminal activity, shell integration, agent CLI hooks — _feeds attention; bash and zsh integration, agent CLI hooks_       | 4.1                            | 1.1k                                         | [x]  | [ ]   |
| **5 Automation**                     |                                                                                                                            |                                |                                              |      |       |
| 5.1                                  | Schedules (cron)                                                                                                           | 2.1 (3.3 for new-agent target) | 1.9k                                         | [ ]  | [x]   |
| 5.2                                  | Heartbeats (MCP-created schedules)                                                                                         | 5.1, 2.12, 2.15                | 0.2k                                         | [ ]  | [x]   |
| 5.3                                  | Workspace scripts, service proxy, ports, health — _scripts only; no service proxy or ports_                                | 4.1, 3.2                       | 2.4k                                         | [x]  | [ ]   |
| 5.4                                  | Managed processes (crash-safe child registry) — _internal; agent adapters, identity is start time + command line_          | 0                              | 0.5k                                         | [x]  | [ ]   |
| 5.5                                  | Push notifications and attention — _via ntfy, free; no Expo push_                                                          | 0 (sources: 2.1, 4.3)          | 0.5k                                         | [x]  | [ ]   |
| **6 Remote access**                  |                                                                                                                            |                                |                                              |      |       |
| 6.1                                  | Relay (E2EE remote access and pairing QR) — _`crates/relay`_                                                               | 0                              | 2.5k                                         | [ ]  | [x]   |
| 6.2                                  | Network tunnel (TCP over WebSocket)                                                                                        | 0, 0.3                         | 1.8k                                         | [ ]  | [x]   |
| 6.3                                  | Clusters (replaces connected hosts; see DESIGN.md D11)                                                                     | 0                              | new, ~3k Rust incl. client                   | [x]  | [ ]   |
| 6.4                                  | Hub enrollment and executions                                                                                              | 2.1                            | 1.6k                                         | [ ]  | [x]   |
| 6.5                                  | Bundled web UI serving — _browser access_                                                                                  | 0.2                            | 0.3k                                         | [x]  | [ ]   |
| 6.6                                  | Eternal Terminal transport (loopback daemon, remote access over ET) — _loopback TCP; `serve_stream` after v1_              | 0                              | ~0.3k daemon, client side in `et-tunnel-sdk` | [x]  | [ ]   |
| **7 Heavy optional**                 |                                                                                                                            |                                |                                              |      |       |
| 7.1                                  | Dictation (STT stream)                                                                                                     | 0                              | 4k                                           | [x]  | [ ]   |
| 7.2                                  | Voice mode (spoken agent, TTS, VAD, barge-in)                                                                              | 7.1, 2.1, 2.12                 | 4k                                           | [ ]  | [x]   |
| 7.3                                  | Local speech models (sherpa-onnx, model downloads)                                                                         | 7.1                            | 2k                                           | [ ]  | later |
| 7.4                                  | Plugins (JS runtime, sources, RPC, hooks) — _D8_                                                                           | many                           | 9.3k                                         | [ ]  | later |
| 7.5                                  | Browser tools (MCP to client browser host)                                                                                 | 2.12                           | 1.7k                                         | [ ]  | [x]   |
| 7.6                                  | Usage reports                                                                                                              | 7.4                            | 0.6k                                         | [ ]  | [x]   |
| **8 Dead or legacy (proposed DROP)** |                                                                                                                            |                                |                                              |      |       |
| 8.x                                  | See §8                                                                                                                     | —                              | ~1.5k                                        | [ ]  | [x]   |

---

## 2. Agents

### 2.1 Agent manager and storage

- **Behavior:**
  - Creates, resumes, refreshes, updates, archives, deletes, cancels, detaches and lists agents.
  - Runtime states are `initializing`, `idle`, `running` and `error`. On disk an agent can also be `closed`.
  - Each agent has a lifecycle lane that serializes its operations.
  - Delete takes a fence, so an in-flight operation cannot resurrect the agent.
  - Archive cascades to Paseo child agents, except a child that sits in another workspace or is open in a tab (`docs/agent-lifecycle.md`).
  - Internal agents (structured generation, §2.17) are never persisted.
- **WS messages:**
  - Create: `create_agent_request`, `agent.create.request`/`.response`/`.update`.
  - Fetch: `fetch_agents_request`/`_response`, `fetch_agent_request`/`_response`.
  - Lifecycle: `resume_agent_request`, `refresh_agent_request`, `update_agent_request`/`_response`, `archive_agent_request`, `delete_agent_request`, `cancel_agent_request`/`_response`, `agent.detach.request`/`.response`.
  - Metadata and attention: `agent.metadata.update.request`/`.response`, `clear_agent_attention`/`_response`.
  - Pushed to clients: `agent_update`, `agent_status`, `agent_list`, `agent_archived`, `agent_deleted`.
- **Persisted:** `agents/{cwd-with-dashes}/{id}.json`, schema `RAW_STORED_AGENT_SCHEMA` (`agent/agent-storage.ts:54-94`), plus `agent-requests/` receipts.
- **Gotchas:**
  - `agent/agent-manager.ts` is 6.9k LOC. Most of it is lane ordering and edge cases in archive, delete and resume. Port it as one actor per agent so there are no shared locks.
  - Labels (`paseo.parent-agent-id`, `paseo.schedule-id`, …) are an open string map other features query. Keep it generic. **Built:** no label map, after v1; agents have a typed `parent` field, and schedules, the other user, are dropped.
- **Rust design:** `AgentManager` holds `DashMap<AgentId, AgentHandle>`. Each `AgentHandle` owns an actor task with an `mpsc<Command>`. A `broadcast<AgentEvent>` fans out to sessions.
- **Built:** API.md "agents" lists the v1 methods. Refresh, detach and the metadata update are after v1: with the timeline in SQLite (DESIGN D3) there is no provider history to reload, and `agent.rename` covers the metadata the app edits. Archive has no open-in-tab exception, because the daemon does not know about tabs.

### 2.2 Timeline

- **Behavior:**
  - The timeline lives in memory and is rebuilt from provider history (`streamHistory`) on resume.
  - Assistant text deltas are coalesced in a 60ms window (`docs/agent-stream-performance.md`).
  - Item kinds: `user_message`, `assistant_message`, `reasoning`, `tool_call` (several detail variants), `todo`, `error`, `notification`, `compaction`, `plugin`.
  - Paging uses an epoch and a cursor, default limit 200. When the epoch changes, clients get `agent.timeline.replacement`.
- **WS messages:**
  - Reads: `fetch_agent_timeline_request`/`_response`, `fetch_agent_history_request`/`_response`.
  - Agent-scoped requests (each with a `.response`): `agent.timeline.set_subscription.request`, `agent.timeline.search.request`, `agent.timeline.list_prompts.request`, `agent.timeline.append.request`.
  - Pushed to clients: `agent_stream`, `timeline`.
- **Rust design:** use a `Vec<TimelineItem>` per agent with a monotonically increasing seq. The coalescer is a `tokio::time::interval` flush per agent.
- **Built:** the timeline is stored in SQLite (DESIGN D3). Epochs are replaced by a per-agent `rev`: clients resume with `since_rev` and page back with `agent.timeline.page`; `agent.timeline.get` serves MCP and the CLI. Assistant text is batched in the same 60ms window. Search, the prompt list and append are after v1: search waits for FTS5 (DESIGN D3), and the app's chat find and outline are their only users. API.md "agents" has the contract.

### 2.3 Messaging

- **Behavior:**
  - `send_agent_message` has three modes: queue, steer and interrupt. Queued messages flush after a 2s quiet window, capped at 10s.
  - `wait_for_finish` blocks until the agent is idle.
  - Agent subscriptions survive restarts in SQLite (`agent_subscriptions`; TS migrated them from `finish-subscriptions.json`).
  - Agent-to-agent messages are wrapped in a `<paseo-system>` envelope.
- **WS messages:** `send_agent_message`, `send_agent_message_request`/`_response`, `wait_for_finish_request`/`_response`.
- **Built:** each `agent.prompt` is its own turn, queued while one runs (`{queued, position}`); agent-to-agent prompts keep the `<paseo-system>` envelope. Durable agent subscriptions replace finish subscriptions as TS #13335 did: `agent.subscription.add/remove/list`, and `agent.create`'s `subscribe` (default on for an agent's attached child) and `detached`. Notices (`finished` once the target settles, `errored`, `was canceled`, `needs permission`, `was archived`) go into the subscriber's queue as `kind="agent-notification"` prompts; subscriptions live in SQLite on the target's host and a durable event listener delivers them across restarts. API.md "Agent subscriptions" has the rules. Differences from TS: a target awaits only the agents it subscribes to on its own host; notices always queue instead of steering; `send_agent_prompt` reports no subscription status; there is no `waitingOn` count on the agent; and a child that already replied with an agent message still sends its `finished` notice. After v1:
  - the 2s/10s merge window, which belongs to Paseo's agent-to-agent message delivery, not to prompts a person sends;
  - interrupt mode, because `agent.cancel` then `agent.prompt` does the same.

### 2.4 Permissions and live config

- **Behavior:**
  - Permission kinds: `tool`, `plan`, `question`, `mode`, `other`.
  - Clients can change the mode, model, thinking level and feature toggles while an agent runs.
  - The Codex mode-to-sandbox-policy table is at `agent/providers/codex-app-server-agent.ts:366-389`.
- **WS messages:**
  - Permissions: `agent_permission_request`, `agent_permission_response`, `agent_permission_resolved`, `permission_requested`, `permission_resolved`.
  - Live config: `set_agent_mode_request`, `set_agent_model_request`, `set_agent_thinking_request`, `set_agent_feature_request` (each with a `_response`), and `agent.config.apply.request`/`.response`.

### 2.5 Provider framework

- **Behavior:**
  - `AgentClient` is the per-provider factory. Its methods: `createSession`, `resumeSession`, `fetchCatalog`, `listImportableSessions`, `importSession`, `isAvailable`, `getDiagnostic`, `archiveNativeSession`.
  - `AgentSession` is one live conversation. Its methods: `run`, `startTurn`, `steerActiveTurn`, `subscribe`, `streamHistory`, `setMode`/`setModel`/`setThinkingOption`/`applyOptions`, `respondToPermission`, `interrupt`, `close`, `revert*`, `tryHandleOutOfBand`.
  - Stream events: `turn_*`, `timeline`, `permission_*`, `provider_subagent`, `background_work`.
  - A provider snapshot (models, modes, features) refreshes every 30 minutes.
  - Installation support: inspect, check for updates, and update with progress.
- **WS messages:**
  - Providers: `list_available_providers_request`, `list_provider_models_request`, `list_provider_modes_request`, `list_provider_features_request`, `provider.controls.list.request`, `provider_diagnostic_request` (each with a response).
  - Snapshot: `get_providers_snapshot_request`, `refresh_providers_snapshot_request` (each with a response), and the push message `providers_snapshot_update`.
  - Installation: `provider.installation.{inspect,check_updates,update,update.subscribe}.request`, plus `.update.progress` and `.update.cleared`.
- **Config:** `providers.*` in config.json, including custom providers and profiles (`docs/custom-providers.md`). **Built:** `[agents.providers.<id>]` with `extends` is another account of a provider, with its own sign-in folder and secrets, as in TS. Accounts added or edited in the app are kept in SQLite, over the file, instead of being written to it: an older daemon refuses a key it does not know, so a rollback would not start, and a rewrite would drop the user's comments. An account written in `config.toml` is therefore removed there, not in the app. The plugin SDK's instance hooks are not ported: only Claude and Codex have account settings.
- **Rust design:**

  ```rust
  #[async_trait] trait AgentClient { async fn create_session(&self, cfg) -> Result<Box<dyn AgentSession>>; … }
  #[async_trait] trait AgentSession { async fn start_turn(&self, prompt) -> Result<()>; fn events(&self) -> BoxStream<ProviderEvent>; … }
  ```

  Each provider sits behind a Cargo feature (`provider-claude`, `provider-codex`, …). All providers drive child processes with `tokio::process`.

- **Built:** every provider is an ACP adapter (DESIGN D4), so there are no per-provider traits or Cargo features. The catalog is probed once per daemon run, at startup and on `provider.list`; models and modes then follow each session as it reports them. A 30-minute refresh and a push topic are after v1: models change with adapter releases, and a release means restarting the adapter anyway. No diagnostic call: `daemon.status` `providers[].on_path` and the `unavailable` error a failed adapter spawn returns say what is missing.

### 2.6 Provider: Claude Code

- **TypeScript today:** about 9.5k LOC on `@anthropic-ai/claude-agent-sdk` `query()`. It uses:
  - Options: `canUseTool`, hooks (Stop, subagent effort), `includePartialMessages`, `settingSources`, `enableFileCheckpointing`, `mcpServers`, `pathToClaudeCodeExecutable`.
  - Query methods: `interrupt`, `setModel`, `setPermissionMode`, `applyFlagSettings`, `rewindFiles`, `stopTask`, `supportedCommands`, `supportedModels`.
  - `forkSession` for rewind. History comes from `~/.claude/projects/{cwd}/{id}.jsonl`.
- **Highest-risk item in the port.** There is no official Rust SDK. The Rust daemon has to run `claude --output-format stream-json --input-format stream-json --verbose …` and implement the SDK's stdin/stdout **control protocol** directly: `control_request`/`control_response` for `can_use_tool`, hook callbacks, `interrupt`, `set_model`, `set_permission_mode`, `rewind_files`, and in-process MCP servers.
- **Approach:**
  1. Record the TypeScript SDK's stdin/stdout with the real CLI.
  2. Write golden transcripts.
  3. Reimplement against them.
  4. Re-record on every CLI release.
- **Alternative:** keep a small Node sidecar that hosts the SDK and speaks JSON-RPC to Rust. That lowers the risk, but the daemon is then not pure Rust.

### 2.7 Provider: Codex

- **TypeScript today:** about 11k LOC. It runs `codex app-server`, which speaks JSON-RPC over JSONL on stdio.
  - Requests: `thread/start`, `thread/resume`, `thread/fork`, `thread/rollback`, `turn/start`, `turn/steer`, `turn/interrupt`, …
  - Approvals arrive as server-to-client requests.
  - MCP servers are passed through `config.mcp_servers`.
  - Rewind is conversation only.
- **Rust:** easy. Codex is written in Rust, so you can vendor its `codex-app-server-protocol` types if the license and version pinning work out, or generate them from its JSON Schema.

### 2.8 ACP family

- **2.8a Generic ACP** (`agent/providers/acp-agent.ts`, 4.7k LOC):
  - Messages: `initialize`, `session/new`, `session/load`, `session/prompt`, `session/cancel`, `session/update`, `session/request_permission`.
  - Rust: use the `agent-client-protocol` crate. **Built:** a small ACP client of our own (`crates/provider/src/acp.rs`), the only provider adapter in v1.
- **2.8b Presets:** Copilot, Cursor, Kimi, Kiro, Trae and user-defined ACP agents. These are mostly configuration plus quirks.

### 2.9 Provider: OpenCode

- **Behavior:** runs `opencode serve`, talks HTTP plus SSE, and installs a bridge plugin.
- **The rust-anything analyzer blocked this unit:** v2 materializes a JS plugin package at runtime, which counts as dynamic code. The Rust daemon would still have to write that JS file into OpenCode's plugin directory.
- **Needs:** 5.4 (managed processes) to reap `opencode serve`.
- **Rust:** `reqwest` plus `eventsource-stream`.

### 2.10 Provider: Pi / 2.11 Provider: OMP

- **Pi:** `pi --mode rpc` over JSONL. Rewind is conversation only.
- **OMP:** `omp --mode rpc-ui`. Rewind is conversation only.
- **Rust:** both are straightforward line-delimited JSON-RPC.

### 2.12 Paseo MCP server for agents

- **Behavior:**
  - Served at `POST /mcp/agents` over stateless streamable HTTP.
  - The caller is identified by `?callerAgentId=` plus a UUID capability token.
  - Tool groups: agents, permissions, providers, workspaces, scripts, terminals, schedules, heartbeats, change-request subscribe, `list_hosts`, and browser tools when enabled. The tools live in `agent/tools/paseo-tools.ts` (3.5k LOC).
- **This is what makes agents orchestrate other agents.** Each tool group is only exposed when its owning feature is kept.
- **Rust:** the `rmcp` crate with streamable-HTTP server transport, mounted in axum.
- **Built:** `crates/mcp` serves `POST /mcp` itself, with tools generated from the registry (DESIGN D2) and agent tokens instead of capability UUIDs. Tool names follow the method names, so they differ from Paseo's. There is no permissions tool group, on purpose: an agent must not approve permissions for its own children. `agent_permission_respond` is exposed but refused unless the user granted the caller that target agent (`paseo_core::grants`); setting another agent's mode is client-only (`crates/mcp/tests/http.rs` checks both).

### 2.13 Subagents

- **Two tracks:**
  - Paseo child agents, persisted and linked by the `paseo.parent-agent-id` label.
  - Provider-native subagents (Claude Task, Codex), kept in memory only.
- **WS messages:** `agent.provider_subagents.list.request`, `agent.provider_subagents.timeline.get.request`, `agent.provider_subagents.update`, `sub_agent`.

### 2.14 Rewind and fork context

- **Modes:** conversation, files, or both.

  | Provider       | Rewind support    |
  | -------------- | ----------------- |
  | Claude         | All three modes   |
  | Codex, Pi, OMP | Conversation only |
  | OpenCode       | Both              |

- **WS messages:** `agent.rewind.request`/`.response`, `agent.fork_context.request`/`.response`.

### 2.15 Background work

- **Behavior:** long-running work an agent owns, such as provider background tasks and heartbeats (§5.2).
- **WS messages:** `agent.background_work.list.request`, `agent.background_work.stop.request`, `agent.background_work.update`.

### 2.16 Skills

- **Behavior:** `orchestration-skills/` installs into `~/.agents/skills`, `~/.claude/skills`, `~/.gemini/config/skills` and `~/.codex/skills`.
- **WS messages:** `agent.skills.save_selection.request`, `agent.skills.import_legacy_selection.request`.
- **New design:** bundled skills plus `skill.add` from git, installed under a manifest so user edits survive. `~/.codex/skills` is not a target; Codex reads `~/.agents/skills`. README "Skills".

### 2.17 Structured generation

- **Behavior:** an internal, non-persisted agent on a cheap model (Haiku, gpt-5.4-mini, …) that returns JSON. Used for workspace auto-naming (3.11), metadata generation and PR text.
- **New design (decided 2026-11-29):** no agent session. One OpenAI-compatible chat-completion call with JSON output to Groq, using the same key and `[llm] url, model, api_key_env` config shape as dictation (7.1). Used for workspace auto-naming (3.11); PR text when forges return. Hidden when no host has a key. Branch names, diff summaries and PR text go to Groq. Switching to a provider-run model (Paseo's approach) later stays possible behind the same internal function.

### 2.18 Restart recovery and idle cleanup

- **Behavior:**
  - `agents.resumeOnStartup` resumes agents that were running and sends `resumePrompt` (default "Resume working.").
  - Idle agents are cleaned up after 1h.

### 2.19 Import native sessions

- **Behavior:** lists and adopts sessions started outside Paseo.
- **WS messages:** `fetch_recent_provider_sessions_request`, `import_agent_request`.
- **New design:** with D3 the daemon owns the timeline, so import is the only place provider history files are parsed. It also runs when the daemon notices a session was continued outside Paseo (the provider has turns the timeline lacks). Worth doing for Claude and Codex first.
- **Built:** `agent.sessions.list` reads Claude Code and Codex transcripts for a directory and `agent.import` adopts one. Detecting a session continued outside Paseo is after v1: it needs the daemon to watch each provider's session store. `agent.import` brings such a session in.

### 2.20 Fork and handoff (priority P1, after v1)

New; Paseo has no equivalent. Needs D3 (the daemon owns timelines).

- **Behavior:** `agent.fork` branches an agent at timeline item N into a new agent, on the same or a different provider. `agent.create` takes an optional `seed: {agent, upTo}` to start from another agent's transcript ("continue this work" across providers).
- **Limits:** the new agent receives the transcript as context, not the original's provider state (cache, tool state, compaction). Long timelines are trimmed or summarized to fit; 2.17 can do the summary.
- **Reading other agents** needs no new feature: the `agent.timeline` subscription is exposed over MCP (D2), so an advisor or parent agent reads it like the app does.

### 2.21 Shared threads (priority P1, after v1)

New; replaces Paseo's dropped `chat/*` (§8). Needs D3.

- **Behavior:** a daemon-owned thread that several agents and the user post into. Agents read and post through MCP; the app subscribes like any topic. A thread is coordination between agents, not one provider session: each agent keeps its own conversation.

---

## 3. Workspaces, git, files

Shared plumbing:

- **Git scheduler:** a process scheduler caps git at 64 spawns/s and concurrency 8, with high, normal and background lanes. It is configured by `PASEO_GIT_*`.
- **Rust:** shell out to `git` with `tokio::process` behind a `tokio::sync::Semaphore` per lane. Do not use `git2`/`gix` for mutations; behavior must match the CLI exactly (hooks, config, credential helpers).
- **Built:** four lanes instead of one concurrency cap: high 4, normal 4, background 2 and network 4 git processes at once, plus a 64 spawns/s token bucket across all lanes (`crates/workspaces/src/git.rs`). `PASEO_GIT_*` tuning is after v1; the caps and the rate are constants in that file. `git.status` stops at 5000 files. API.md "workspaces" has the numbers.

### 3.1 Projects

- **IDs:** `prj_<16hex>`, persisted in `projects/projects.json`. The projectKey is `remote:host/path#subdir:`.
- **WS messages:** `project.*`, `open_project`, `workspace.github.search_repositories`, `project.github.clone`.
- **Clone:** goes through a staging dir with a 5-minute timeout. **Built:** also staged, with progress on the `clone` topic.
- **Custom icon:** at most 512KB, square, at most 1024px. Stored as `projects/icons/<sha256>.bin`.
- **Suggestions:** projects active in the last 30 days, limit 20.
- **Built:** projects are keyed by canonical path, so two clones of one remote are two projects. Keying by remote is after v1.

### 3.2 `paseo.json` project config

- **WS messages:** `read_project_config`, `write_project_config`.
- **Revision and limits:** the revision is mtime plus size. A stale write is rejected with `stale_project_config`. Max size 256KB.
- **Schema:** `worktree.setup`, `worktree.teardown`, `worktree.servicePorts`, `scripts`, `metadataGeneration`.

### 3.3 Workspaces

- **IDs and storage:** `wks_<16hex>` in `projects/workspaces.json`.
- **Kinds:** `directory`, `local_checkout`, `worktree`.
- **Fields:** `pinnedAt`, `labels`, `metadata`, `untrustedSource`, `background`.
- **Labels:** stored in `projects/workspace-labels.json` and written with a two-phase transaction (`workspace-labels.transaction.json`).
- **Operations:**
  - create, with an idempotency key
  - archive (952 LOC): removes only Paseo-owned worktrees, runs teardown, and supports undo
  - recovery, pin, title, metadata, base branch
  - `clear_attention`, `mark_unread`
- **Built:** the D5 model: SQLite, no kinds, pins or labels. `workspace.create` takes an `op` idempotency key; a retry with the same `op` returns the first call's workspace. Archive undo and recovery of an archived worktree workspace are after v1: archive removes the worktree. `workspace.create {branch}` recreates a worktree for the branch, with a new id. API.md "workspaces".

### 3.4 Worktrees

- **Location:** `<worktrees.root, default $PASEO_HOME/worktrees>/<projectHash>/<slug>`. Metadata lives in `<git-common-dir>/paseo/worktree.json`.
- **Git commands:** `worktree add`, `worktree list --porcelain -z`, `worktree remove --force`, `worktree prune`. Kept commits are protected by `refs/paseo/kept-commits`.
- **Also:** fetching PR and fork branches with push-remote config, setup scripts, and service-port allocation.
- **Size:** `utils/worktree.ts` is 3.1k LOC. It is pure logic plus git, which makes it a good rust-anything unit.

### 3.5 Checkout and git mutations

- **Code:** `utils/checkout-git.ts` (5k) and `checkout-session.ts` (1.5k).
- **Operations:**
  - status
  - commit (`add -A`, then `commit -m`)
  - push and pull
  - merge: squash, aborting on conflict
  - merge from base
  - switch or rename branch
  - stash and discard
  - `validate_branch`, `branch_suggestions`, commit list
- **Rust:** port the parsers (porcelain v2, `log --format`) with rust-anything per function. They are leaf logic with recorded cases.
- **Built:** `git.merge` merges with `--no-edit` by default and squashes with `squash: true` (commit message `message`, else `Squash merge <branch>`); a conflict is aborted. There is no `validate_branch` call in v1: `workspace.create` and the branch rename call validate names. The porcelain v2 status and log parsers are covered by hand-written unit tests, not recorded cases. API.md "workspaces" lists the other git calls.

### 3.6 Diffs

- **WS messages:**
  - Current: `checkout.diff.get`, `diff.subscribe`, `checkout.commits.file_diff`.
  - **Subscriptions:** refcounted caches per checkout.

### 3.7 Git observation

- **Behavior:** refcounted watchers on `.git`, event rules, and background fetch.
- **Linux:** uses a custom non-recursive watcher because of inotify limits (`docs/file-observation.md`).
- **Rust:** the `notify` crate in non-recursive mode, with the same refcount and debounce.

### 3.8 Forges

- **Clients:**

  | Forge  | CLI    | Notes         |
  | ------ | ------ | ------------- |
  | GitHub | `gh`   |               |
  | GitLab | `glab` |               |
  | Gitea  | `tea`  | No auto-merge |

- **Features:** PR create, merge, status, timeline, checks, auto-merge and search. Status is polled every 20s while active and every 120s while idle.
- **3.8d Change-request watches:** used by MCP `subscribe_change_request`. Auto-archive on merge requires an open-to-merged transition and HEAD equal to the PR head.
- **Rust:** shell out to the forge CLIs as today. Port the JSON parsing per forge. See `docs/forge-providers.md`.

### 3.9 Files

- **Explorer and edits:** `fs.file.subscribe`, `fs.file.write`, `fs.entry.create`, `fs.entry.rename`, `fs.entry.duplicate`, `fs.entry.delete`.
- **Upload:** `file.upload`.
- **Download:** a `file_download_token` is redeemed at `GET /api/files/download?token=`. Tokens are single use with a 60s TTL.
- **Rust:** `ignore` for gitignore-aware listing, `notify` for subscriptions.
- **Built:** `file.download_token` keeps the same route but a 5 min TTL; `file.write`/`file.upload` take `if_mtime`.

### 3.10 Directory suggestions

- **Behavior:** directory autocomplete for the new-workspace flow. About 950 LOC.

### 3.11 Workspace auto-name

- **Behavior:** an LLM picks a branch name through §2.17, then the daemon runs `git branch -m`.
- **Built:** `workspace.autoname` sets the title from the first prompt and, once, renames a placeholder branch (a daemon worktree created with neither `branch` nor `title`) with `git branch -m`. A branch the caller named is never renamed, and the worktree directory keeps its name.

---

## 4. Terminals

### 4.1 Terminals

- **Behavior:**
  - The daemon hosts PTYs (shells or commands), each with a headless xterm mirror. Clients list terminals per workspace and subscribe to one through a binary slot (0-255).
  - On subscribe, a client picks a restore mode:

    | Mode               | What the client gets                                      |
    | ------------------ | --------------------------------------------------------- |
    | `live`             | No replay                                                 |
    | `visible-snapshot` | Visible screen plus scrollback, default 200 rows, max 500 |
    | `full-snapshot`    | Chunked replay of the full history                        |

  - Clients send input, resize and mouse events, and can capture text ranges.

- **WS messages:**
  - Listing and subscriptions: `subscribe_terminals_request`, `unsubscribe_terminals_request`, `list_terminals_request`/`_response`, `terminals_changed`.
  - Lifecycle: `create_terminal_request`/`_response`, `subscribe_terminal_request`/`_response`, `unsubscribe_terminal_request`, `kill_terminal_request`/`_response`, `terminal.rename.request`/`.response`, `terminal_stream_exit`.
  - Input and capture:
    - `terminal_input` carries `input{data}`, `resize{rows,cols,intent: claim|update}` or `mouse{row,col,button,action}`.
    - `capture_terminal_request{terminalId,start?,end?,stripAnsi=true}` returns `{lines,totalLines}`.
- **Binary frames** (`protocol/binary-frames/terminal.ts`): `[opcode][slot][payload]`.

  | Opcode | Frame       |
  | ------ | ----------- |
  | 0x01   | Output      |
  | 0x02   | Input       |
  | 0x03   | Resize      |
  | 0x04   | Snapshot    |
  | 0x06   | ReplayBegin |
  | 0x07   | ReplayData  |
  | 0x08   | ReplayEnd   |

- **Gotchas:**
  - **Coalescing:** 5ms leading and trailing throttle. A coalesced frame carries the last revision (`terminal/terminal-output-coalescer.ts:19`).
  - **Limits:** max frame 256KiB, client buffer threshold 4MiB, replay chunk 64KiB (`terminal/terminal-restore.ts:10,17`, `terminal/terminal-replay.ts:24`).
  - **Backpressure:**
    - Trigger: more than 256KiB sent since the last snapshot, while the client buffer is over 4MiB or unknown.
    - Response: resync with a snapshot (`terminal/terminal-session-controller.ts:952`).
    - The live tail is buffered up to 4MiB. Past that the daemon sends `terminal_stream_exit` (`:994`).
  - **Size ownership:** `claim` takes ownership and an `update` from a non-owner is ignored. A missing intent counts as a claim.
  - **Terminal environment:**
    - `TERM=xterm-256color`, `TERM_PROGRAM=kitty`.
    - `PASEO_TERMINAL_ID`, `PASEO_ACTIVITY_TOKEN`, `PASEO_TERMINAL_ACTIVITY_URL`, `PASEO_HOOK_CLI`.
    - The CLI directory is prepended to `PATH`.
    - zsh gets `ZDOTDIR` injection (`terminal/terminal.ts` ~380).
  - **Color queries:** OSC 10/11/12 get fixed answers (`terminal/terminal.ts:51`).
  - **Titles:** debounced by 150ms and humanized (`npm-cli.js` becomes `npm`).
  - **Exit info:** the last 12 lines or 16000 characters.
    - The client renders with xterm, so snapshots must be xterm-serialize compatible (`@xterm/addon-serialize`). See `docs/terminal-rendering.md` and `docs/terminal-performance.md`.
- **Rust design:**
  - `portable-pty` for the PTYs.
  - For the mirror, use `alacritty_terminal` or `wezterm-term`, with your own serializer that emits the escape sequences xterm-serialize would. Grapheme and emoji widths must match the client's `addon-unicode-graphemes` (feature `terminal-grapheme-widths`).
  - The serializer is the biggest fidelity risk in this group. Test it by feeding identical byte streams to both implementations and comparing the client-rendered grids.
- **Built:** one restore mode: every `terminal.output` subscribe gets a replay of screen and scrollback, then raw bytes. Backpressure is a `resync` once a subscriber falls `[terminals] output_buffer` bytes behind. Size ownership keeps `claim`/`update`. The daemon answers terminal queries (DSR, DA, OSC 10/11/12) itself, attached or not. The environment keeps `TERM_PROGRAM=kitty` and puts the daemon binary's directory first on `PATH`. OSC titles are cleaned and settle after 150ms, and `terminal.exited` carries the exit code, the signal and the last 12 lines (at most 16000 characters). Daemon shutdown hangs up every terminal. The mirror is `vt100` with a vendored patch (`vendor/vt100`) so grapheme widths match `addon-unicode-graphemes`: ZWJ sequences, skin tones and flag pairs take one wide cell, and a wide character that does not fit wraps the row. A cell holds 22 bytes, so a longer cluster loses its tail in the replay but keeps its width. The replay keeps the main screen and its scrollback under the alternate screen; a switch split across two output chunks is missed. `terminal.capture` takes the old `start`/`end`/`strip_ansi` range. API.md "terminals".

### 4.2 Terminal worker (terminals survive daemon restart)

- **TypeScript today:**
  - A detached Node process owns the PTYs, so terminals survive daemon restarts and upgrades.
  - The daemon starts it through a launcher that waits for "ready" on fd 3 (15s timeout), after which the worker is reparented.
  - The daemon and worker talk over a Unix socket or named pipe, with a hello/secret handshake. Frames are 4-byte length plus `v8.serialize`, protocol v6.
  - On startup the daemon classifies existing workers: adopt the same version, drain the previous one, kill older ones, and leave newer ones alone. At most 2 workers run at once.
- **Persisted:** `terminal-worker/<pid>.json` (0600) holds `{recordId,pid,bootId,protocolVersion,paseoVersion,socketPath,secret,terminals[]}`. The bundled runtime is copied to `terminal-worker/<ver>-<hash>/`.
- **Gotchas:**
  - Socket path budget: 103 bytes on macOS, 107 on Linux. Directories are tried in order: `$PASEO_HOME/terminal-worker/`, `$TMPDIR/paseo-<uid>/`, then `/tmp/paseo-<uid>/`.
  - Request timeout is 10s.
  - The worker keeps 10k history rows per terminal.
  - The reaper finds orphans by `PASEO_TERMINAL_ID` in the process env on Linux.
  - `daemon stop --keep-terminals` keeps terminals alive. See `docs/terminal-worker.md`.
- **Rust design:**
  - Run the same binary as `paseo-daemon terminal-worker`, framed with `bincode` or `postcard` over `interprocess` local sockets.
  - **If dropped:** terminals die whenever the daemon restarts, and the PTYs live inside the daemon process. That removes about 4.6k LOC and the hardest process-management code.

### 4.3 Terminal activity, shell integration, agent CLI hooks

- **Behavior:**
  - The activity state is `unknown`, `idle` or `working`, plus an attention reason, `finished` or `needs_input`.
  - Two sources feed it:
    - zsh integration emitting OSC 633 `A`/`B`/`C`/`D;<status>`;
    - agent CLIs inside a terminal calling `paseo hooks <agent> <event>`, which POSTs `{terminalId, token, state}` to `POST /api/terminal-activity` (loopback only, per-terminal token).
- **WS messages:** `terminal_attention_required`, `TerminalInfo.activity`, and `client_heartbeat.focusedTerminalId`, which clears attention.
- **External writes:** hook installers edit `~/.claude/settings.json`, `~/.codex/hooks.json` and the OpenCode plugins directory. They use markers and are idempotent. This only happens when `daemon.enableTerminalAgentHooks` is set, which is off by default.
- **State machine:** `activity/terminal-activity-tracker.ts`. Ctrl-C or Esc while working resets the state.
- **Built:** `bash` and `zsh` started with no arguments (or only `-l`) get OSC 633 hooks without touching the user's files; `Terminal.activity` is `idle`, `running` or `needs_input`. `TerminalWaiting` attention carries `reason`: `finished` on the `D` mark, `needs_input` on the quiet guess. Agent CLI hooks: `paseo hooks <agent> <event>`, `POST /api/terminal-activity` and the per-terminal env as TS; a hook report owns `activity` until the shell's next `A` mark. `needs-input` sets `activity` to `needs_input` (TS keeps it idle and raises attention). Installers run at startup from `[terminals] agent_hooks` in `config.toml` (TS: `daemon.enableTerminalAgentHooks`, toggled live); they write the TS daemon's exact entries and plugin, so both daemons share them, and turning the setting off removes them only if this daemon installed them and the TS setting is off. No live toggle and no RPC. API.md "terminals".

---

## 5. Automation

### 5.1 Schedules

- **Behavior:**
  - A cron or legacy `every` schedule delivers a prompt to one of two targets:
    - an existing agent: steered in as a system notification;
    - a new agent per run, in a directory or worktree workspace, archived afterwards by default.
  - A tick runs every 1s. Missed slots are skipped; there is no catch-up.
  - Schedules end when they reach `maxRuns`, when they pass `expiresAt`, or when the target agent is gone.
- **WS messages:** `schedule/{create,list,inspect,logs,pause,resume,delete,run-once,update}` plus `/response`. They require `automation.manage`. The same operations exist as MCP tools.
- **Built:** `schedule.{create,list,inspect,logs,pause,update,run_once,delete}`, each also an MCP tool (`schedule_list` and so on); `schedule.pause {paused: false}` is resume. RS has no `automation.manage`: agents reach the tools with their own token, see only workspace-target schedules (TS `new-agent`), and change only those in their workspace scope. API.md "extras" has the contract.
  - New-agent runs keep TS's `isolation` and `archiveOnFinish`. RS calls `worktree` isolation `jj`: each run gets a jj workspace from `workspace.create`. `local` runs share the target workspace instead of TS's per-run directory workspace, so only their agent is archived. A run's workspace and agent sit in `schedule_run_places`, a table of their own so a rolled-back daemon can still insert runs.
  - A run lasts its agent's turn for both targets, heartbeats included, and ends `succeeded` only when the timeline shows the run's turn ended. A prompt still queued (a paused queue) or a turn still running at `agent.wait`'s 10-minute limit leaves the run `sent`, outcome unknown; older builds recorded every agent-target delivery as `sent`. It fails, as on TS, when its agent's turn ends in error or stops on a permission or a question; it still counts toward `max_runs`. A workspace run whose turn ends `cancelled` also fails (`Scheduled agent <id> was canceled`), as TS fails a canceled new-agent run. TS does not check cancellation for an agent-target run, so a cancelled turn there still ends `succeeded`. A run a restart cut short is `interrupted`, with TS's error `Daemon restarted before the scheduled run completed`; TS records such a run as `failed`. That covers a run still `running` at startup and, for both targets, a run whose turn ends `interrupted` because the agent runtime restarted mid-turn. The outcome write only touches a `running` row, so a run the startup sweep marked keeps one status. TS's tick awaits each run in turn, so one long turn delays every other schedule; RS runs each in its own task, one at a time per schedule. An agent still busy when the run ends (waiting on a permission or a question) keeps its agent and workspace, which matches TS's running-agent archive check. An internal `workspace.archive` saves the jj change it can be recreated on. The TS uncommitted-changes check has no counterpart, so a refusal comes from the nested-checkout guard. After a restart, an interrupted `jj` run's workspace goes by the same rules, but an agent the holder kept running keeps it.
- **Persisted:** `schedules/<8hex>.json` holds `{id,name,prompt,cadence,target,status,createdAt,updatedAt,nextRunAt,lastRunAt,pausedAt,expiresAt,maxRuns,runs[]}`.
  - `runs[]` is unbounded. Cap it in Rust and note the difference.
- **Gotchas:**
  - Cron engine (`schedule/cron.ts`):
    - Day-of-month and day-of-week are ANDed if either is a wildcard, otherwise ORed.
    - Time zones go through Intl.
    - It searches up to 366 days ahead.
  - On startup, runs still marked running are set to failed with "Daemon restarted before the scheduled run completed".
  - `createOrReplace` is idempotent on name plus target.
- **Rust:**
  - Port `cron.ts` (128 LOC) with rust-anything. It is pure logic and a good first unit. Do not swap in `croner`: its DOM/DOW semantics differ, and the port must keep the behavior.
  - Time zones via `chrono-tz` or `jiff`.

### 5.2 Heartbeats

- **Behavior:** agent-target schedules created through MCP (`create_heartbeat`, `delete_heartbeat`). **Built:** `heartbeat_create` and `heartbeat_delete`, limited to the calling agent's own heartbeats; agent schedule tools never show heartbeats. They appear as background work in the "heartbeat" namespace, and stopping that work deletes the schedule.

### 5.3 Workspace scripts, service proxy, ports, health

- **Behavior:**
  - `paseo.json` `scripts.<name>: {type?:"service", command, port?}`. Starting one opens a terminal, waits for the shell, and types `command\r`. **Built:** v1 runs `$SHELL -l -i -c <command>` instead, so the user's rc files load and the shell exits with the command's status; typing into a live shell breaks on multi-line commands and gives no exit status.
  - Services also get:
    - an allocated port and an injected env (`PASEO_PORT`, `PASEO_URL`, `PASEO_SERVICE_<NAME>_PORT`/`_URL`, `HOST`);
    - a `<script>--<branch>--<project>.localhost` route through a Host-header reverse proxy (HTTP and WebSocket);
    - a TCP health monitor.
- **WS messages:** `workspace.script.{list,start,stop}.request`/`.response`, `start_workspace_script_request` (legacy), `script_status_update`.
- **Persisted:** none. Config comes from `paseo.json` and `daemon.serviceProxy{listen,publicBaseUrl}`.
- **Gotchas:**
  - **Hostname labels:** NFKD-normalized and slugified. Labels over 63 characters are truncated with `--<8hex sha256>`.
  - **Port script:** runs with a 10s timeout and 1KiB of output, and must print exactly one port.
  - **Health:** a 500ms connect probe every 3s, with a 5s grace period. Two failures mark the service unhealthy.
  - **Proxy:** strips hop-by-hop headers and sets X-Forwarded-\*. Errors are 502 or 404. See `docs/service-proxy.md`.
- **Rust:** `hyper` reverse proxy with upgrade support (`hyper-util`), `unicode-normalization`, `sha2`.

### 5.4 Managed processes

- **Behavior:** a crash-safe registry of daemon-spawned long-lived children, such as `opencode serve`. Each child gets a record `runtime/managed-processes/<id>.json` with identity `{commandLine, startedAt}` from `ps -o lstart`.
- **Startup reap:**
  - Process gone: remove the record.
  - Identity mismatch: remove the record without killing anything.
  - Identity matches: SIGTERM, wait 5s, SIGKILL.
- **Rust:** `sysinfo` for start time and command line, `nix` for signals. Comparing `ps lstart` strings across the TypeScript and Rust daemons needs a shared format, so store both.
- **Built:** `crates/provider/src/procs.rs` records each agent adapter in SQLite with identity = start time + command line, and re-reads the command line once the adapter answers its handshake (`#!/usr/bin/env node` and npm change it after spawn). The startup reap signals a group only when both match, or when the leader is gone but the group lives on (a pid that leads a live group is never reused).

### 5.5 Push notifications and attention

- **Behavior:**
  - Clients register Expo push tokens with a 48h lease and optional per-event preferences.
  - For each attention event, the daemon picks one outcome:
    - suppress it, if a present client is focused on the target;
    - notify the most recent present client in-app;
    - push to every token whose preferences allow it.
  - A client counts as present for 180s after its last activity (`agent-attention-policy.ts:3`).
- **WS messages:** `register_push_token`, `push.unregister.request`/`.response`, `client_heartbeat`, `agent_attention_required`, `terminal_attention_required`.
- **Persisted:** `push-tokens.json` (0600) holds `{subscriptions:[{token,expiresAt,preferences?}]}`.
- **External:** `POST https://exp.host/--/api/v2/push/send`, batched 100 per request, `priority:"high"`. `DeviceNotRegistered` revokes the token.
- **Gotcha:** notify at most once per unread-finish per agent (`websocket-server.ts:3207`).
- **New design (decided 2026-11-29): ntfy, free.** No Expo push, no Apple or Firebase credentials.
  - The daemon POSTs to ntfy when an agent finishes, needs a permission or fails, or a terminal waits for input, unless a client is watching it. The phone runs the free ntfy app (iOS and Android) subscribed to the topic.
  - Hosts in a cluster share one topic, kept in the cluster record. Anyone who knows it can read it: send titles only, never prompt text, code or paths.
  - Each notification carries a `Click` deep link into the app's routes (`paseo-rs://h/<host>/agent/<id>`, or the workspace with the terminal open) so tapping it opens the target.
  - **Built:** nothing is posted until you opt in (`notify.test` or `[notify] enabled`), and `notify.config.set` changes the topic, server and switch on every reachable host. README "Notifications (ntfy)" has the usage, API.md "extras" the rules.

---

## 6. Remote access

### 6.1 Relay

- **Behavior:**
  - The daemon connects out to `relay.paseo.sh:443`. The control socket is `/ws?serverId=&role=server&v=2`.
  - Each client gets an end-to-end encrypted channel: `Noise_NK_25519_ChaChaPoly_SHA256`, prologue `paseo-relay-e2ee/1`.
  - The legacy NaCl box mode is refused when `requireProtectedSecurity` is set.
  - Pairing offer: `{v:2,serverId,daemonPublicKeyB64,relay}`, shared as `https://app.paseo.sh/#offer=…` and as a QR code.
- **Built:** `crates/relay` and `crates/daemon/src/relay.rs`, protected mode only. The app opens one encrypted byte pipe per connection and runs the ordinary HTTP upgrade and WebSocket inside it, so a token never reaches the relay and sessions need no relay code. The offer adds `runtime: "rs"` and travels as `paseo-rs://pair#offer=…`, because the TypeScript app cannot drive this daemon.
- **WS messages:** `daemon.get_pairing_offer`.
- **Persisted:** `daemon-keypair.json` (RS: `relay-keypair.json`).
- **Spec:** `docs/relay-endpoint-security.md`, SECURITY.md.
- **Rust:** `snow` for Noise, `crypto_box` for legacy (or drop it and require protected mode), `qrcode`.
- **Not replaced by ET (§6.6).** ET needs an address the phone can reach, plus SSH. With the relay both sides dial out, so it reaches a host behind NAT or a firewall.

### 6.2 Network tunnel

- **Behavior:**
  - A client gets a single-use ticket: 30s TTL, at most 1024 outstanding.
  - It opens a second WebSocket and sends `tunnel_hello{ticket}`.
  - After that the socket carries a binary multiplexed TCP stream protocol: v1 with a 16-byte header, frames Open, Opened, Data, WindowUpdate, HalfClose, Close, Ping, Pong.
- **Limits:** 64KiB data payload, 512KiB stream window, 4MiB connection window, 256 streams. Connect timeout 15s, idle timeout 45s.
- **Destination policy:** blocks cloud metadata hosts and IPs, including IPv4-mapped IPv6 forms, and fails closed if any resolved address is blocked (`network-tunnel/internal/destination-policy.ts:111-160`).
- **Needs:** `workspace.write`.
- **Rust:** `tokio::net`, `hickory-resolver` or `tokio::net::lookup_host`, plus your own frame codec.

### 6.3 Connected hosts

Replaced by clusters (DESIGN D11; README "Clusters"). The notes below describe Paseo's connected hosts.

- **Behavior:**
  - The daemon keeps outbound connections to other Paseo daemons, added from connection strings.
  - It pins each remote's serverId and retries with backoff from 1.5s up to 30s.
  - Clients open "routes" that multiplex a full session to a remote host. Binary route frames use `0x30`.
  - Flow control is acknowledgement-based, with a 32MiB or 4096-frame in-flight cap (`connected-hosts/flow-control.ts:25`).
- **WS messages:**
  - Registry: `hosts.{list,add,update,remove}.request`, `hosts.changed`.
  - Links: `hosts.link.open.request`, `hosts.link.ack.request`.
  - Routes: `hosts.route.{open,close,frame}.request`, `hosts.route.closed`, `hosts.route.frame`.
- **Persisted:** `hosts.json` (0600), including connection secrets.
- **Cost:** a Rust **client** for the Paseo protocol, including relay E2EE, about 3-5k LOC more. See `docs/connected-hosts.md`.
- **ET targets:** the TypeScript daemon reaches `et://` hosts by spawning the `et` binary through a loopback proxy (`packages/client/src/node/et-tunnel.ts` on the ET branch). The Rust client can instead link `et-tunnel-sdk` and run the WebSocket over `Tunnel` directly, with no child process or proxy port. See §6.6.

### 6.4 Hub

- **Behavior:**
  - The daemon enrolls with a Paseo Hub through `POST /api/daemons/enroll`, using a one-time token and a sha256 verifier of a 32-byte secret.
  - It then holds an outbound WebSocket with headers `Bearer <secret>`, `x-paseo-daemon-id` and `x-paseo-session-protocol: 1`.
  - The Hub creates and controls "executions", which are agents.
  - Backoff starts at 500ms and doubles per attempt, capped at 30s, with ±25% jitter.
  - Close code 4403 revokes the relationship.
- **WS messages:** `hub.management.daemon.{connect,disconnect,get_status,permissions.update}.request`, `hub.execution.agent.{create,validate}.request`, `hub.execution.control.request`, `hub.execution.agent.{update,stream}`.
- **Persisted:** `hub-relationship.json`, a v2 state union of `pending`, `active`, `disconnecting` and `revoked`.
- See `public-docs/hub/security.md`.

### 6.5 Bundled web UI

- **Behavior:** serves the Expo web export from the daemon, used by Docker deployments (`docs/docker.md`).
- **Rust:** `tower-http::services::ServeDir`. **Built:** at `[server] web_root`, with gzip and long-lived caching for hashed files (README "The existing Paseo app").

### 6.6 Eternal Terminal transport

- **What it is:** clients reach the daemon through Eternal Terminal 7.1.1 or later. ET gives a byte stream that survives IP changes and short outages, authenticated and encrypted through SSH. The daemon's WebSocket protocol runs unchanged on top. This is how the ET branch works today (`docs/et-host-connections.md` on `paseo-bakery-et-idle-release`): `et --no-persist --port <etPort> [-p <sshPort>] -W 127.0.0.1:<daemonPort>`.
- **Address:** `et://user@host:2022?sshPort=2222&daemonPort=6767`. The parser lives in `packages/protocol/src/et-transport.ts` on that branch; port it with rust-anything as a leaf unit, it has to accept exactly what the app saves. **Built:** after v1, with a client that spawns `et` (below); v1 has no `et://` parser.
- **Daemon side:**
  - Nothing ET-specific runs in the daemon. The host runs the official `etserver` and the daemon listens on loopback only.
  - With ET as the only remote path, the daemon never binds a non-loopback address, so the Host allowlist, CORS and password matter less. SSH has already authenticated the user. Keep the local credential for the CLI, and keep the password as an option for shared machines.
  - Every ET client arrives from 127.0.0.1. Nothing may treat a loopback peer as trusted on that basis (§0.2). Today `POST /api/terminal-activity` trusts loopback callers; that stays acceptable only because it also checks the per-terminal token.
  - **Built:** ET and SSH reach the daemon's loopback TCP listener; every caller needs a token (DESIGN D6). `serve_stream` is after v1 (§0.2).
- **Client side:**
  - Desktop and CLI: spawn `et` as today, or link `et-tunnel-sdk` (Rust, `Tunnel::open(Config)`) once the client is Rust. **Built:** after v1 for the CLI and cluster links; v1 reaches the daemon through a manual `et -t` port forward to its loopback TCP listener (README).
  - Mobile: the `et-tunnel-sdk` Swift and Kotlin packages are built and verified, including in-process SSH bootstrap with host-key pinning. The app runs its existing WebSocket client over the tunnel's read/write calls. Mobile direct ET is v2 work on the ET branch, so the app needs this transport added either way.
  - Browser web and native Windows cannot use ET (browsers have no raw sockets; ET 7.1.1 rejects `-W` on Windows). Keep a plain WebSocket listener or the relay for them.
- **Reconnect logic stays.** ET recovers short outages without the WebSocket noticing. It does not cover:
  - a catch-up larger than the SDK cap (16 MiB default on mobile, 144 MiB maximum), which a busy terminal can exceed during an outage;
  - an `etserver` restart, or iOS suspending the app long enough to lose the session;
  - the `--no-persist` lifetime of the ET session.

  In all of these the client opens a new session, so the 90s session resume, timeline epochs and terminal snapshot resync in §0.2, §2.2 and §4.1 are still required. Size the WebSocket keepalive (app lease 45s) to outlast a typical ET recovery, or a resumable outage turns into a reconnect. The ET branch still has to measure this ("sleep/wake preserves the same WebSocket" is unchecked); use that measurement to set the lease.

- **Memory:** ET recovery is memory-heavy on the client (iPhone XS Max: peak memory from 34.6 to 69.2 MiB for a 12 MiB catch-up). Terminal output is the main source of catch-up bytes, so §4.1's backpressure and snapshot resync help keep catch-ups small.
- **Port forwarding:** the SDK opens one destination per ET session. A client that needs to reach a dev server can open a second ET tunnel to that port instead of using §6.2, at the cost of an SSH bootstrap per destination.
- **Not ET-native framing.** Running length-prefixed frames directly on the ET stream is possible now that no old client has to connect, but it saves only the HTTP upgrade and WebSocket framing and cuts off browsers and native Windows. Keep the WebSocket unless the new project targets neither.

---

## 7. Heavy optional features

### 7.1 Dictation

- **Behavior:** streams 16kHz mono PCM16 chunks with sequence numbers, sends back partials and a final transcript, and acks each chunk.
- **Finish timeout:** 10s base, plus 15s per pending segment, 1.5s per pending audio second and 250ms per missing sequence number, capped at 5 minutes (`dictation/dictation-stream-manager.ts:19-24`).
- **Providers:** OpenAI STT, or local (§7.3).
- **WS messages:** `dictation_stream_{start,chunk,finish,cancel}`, `dictation_stream_{ack,partial,final,error,finish_accepted}`.
- **Config:** `features.dictation`.
- **New design (decided 2026-11-29, engines 2026-12-19):**
  - The app streams audio to its entry host on a binary channel. On stop, the daemon transcribes the whole clip with the speech-to-text engine `features.dictation.stt` selects (`groq`, `local` or `openai`, as voice mode's engines), resampling PCM to its rate. The returned text is authoritative for Insert and Send. Settings, env variables, readiness and required local models follow TS (`speech-settings.ts`, `speech-runtime.ts`).
  - Default engine: Groq, a fork choice (TS defaults to `local`). Endpoint `https://api.groq.com/openai/v1/audio/transcriptions`, model `whisper-large-v3-turbo`; `[dictation] url, model, api_key_env` change them, and a value set there wins over the app.
  - On Groq, the key lives on any host in the cluster that has it; a host without a key forwards the clip to one that does (D11 routing). `dictation` is in the capability list while dictation is on and its engine can run here, or, on Groq, some host has a key.
  - Live preview uses short, overlapping windows of the recent PCM audio. It reuses the selected engine and its cluster routing. Preview requests are spaced out and stop when the upload ends, so a slow preview cannot hold up the final transcript. The client opts in at the start of the clip. See [the extras API](API.md#extras-paseo-extras).

### 7.2 Voice mode

- **Behavior:**
  - Turns one agent into a spoken assistant. The daemon:
    - injects a `<paseo_voice_mode>` block into the system prompt and reloads the session;
    - adds a `speak` tool;
    - runs VAD and STT;
    - prompts the agent with `<spoken-input>`;
    - sends TTS audio as base64 chunks, prefetching 2 segments of up to 260 characters;
    - interrupts the agent on barge-in.
- **WS messages:** `set_voice_mode`/`_response`, `voice_audio_chunk`, `voice_input_state`, `audio_output`, `audio_played`, `abort_request`, `transcription_result`, `activity_log`.
- **Providers:** OpenAI TTS (`tts-1`/`alloy`) or local Piper.

### 7.3 Local speech models

- **Behavior:** sherpa-onnx runs in a forked worker. STT models: Parakeet, Whisper, SenseVoice and others. TTS: Piper. VAD: Silero. Models are downloaded on demand into `models/local-speech/`.
- **WS messages:** `speech.local_models.{list,download,delete}.request`.
- **Rust:** `sherpa-rs`, run in-process or in a worker, plus `tar` and `flate2`/`bzip2` for archives. This pulls in a large native dependency (onnxruntime).

### 7.4 Plugins

- **Behavior:** trusted JS/TS plugins, compiled with esbuild and run as one Node child per plugin over about 40 IPC message types (`plugins/plugin-process-protocol.ts`). Plugins contribute hooks, agent tools, MCP servers, **agent providers** (Antigravity, Muse), **usage sources**, worktree managers, RPC, notifications, settings and client UI.
- **Persisted:** `plugins/sources.json`, `plugins/<id>/…`, `plugin-settings/<id>/<settingsId>.json`, and the config keys `plugins`, `pluginsEnabled`, `pluginRegistries`.
- **WS messages:** `plugin.{list,enable,disable,reload,remove,logs.get,catalog.get,registry.*,directory.*,source.*,rpc.invoke,rpc.subscribe}`, `plugin.rpc.event`, `plugin.rpc.closed`, `plugin.notification`, `plugin_catalog_changed`.
- **Rust:** the plugins are JS, so a Rust daemon still needs Node (or Bun) and esbuild on the host to run them. The daemon side (`tokio::process` plus a JSON IPC) is portable. The dependency on Node is not. See `docs/plugins.md`.
- **If dropped:** the Antigravity and Muse providers, the usage reports (§7.6) and all plugin UI are gone.

### 7.5 Browser tools

- **Behavior:**
  - A client registers as a browser host (`browser.host.register.request`).
  - Agent MCP tools `browser_*` (list_tabs, new_tab, snapshot, click, fill, navigate, screenshot, evaluate, …) are forwarded to that host as `browser.automation.execute.request`, with a 15s timeout.
  - Off unless `browserTools.enabled` is set.
- **Size:** 1.7k LOC. No server-side external dependencies.

### 7.6 Usage reports

- **Behavior:** provider quota and usage, computed by plugin usage sources (about 12 built-ins), cached for 5 minutes, and streamed incrementally.
- **WS messages:** `usage.list_reports.request`/`.update`/`.response`, and the legacy `provider.usage.list.request`.
- **Needs:** §7.4. Alternatively, port the few sources you care about (Claude, Codex) natively to Rust.

---

## 8. Not borrowed

With no backward compatibility, everything Paseo keeps only for old clients is not written:

- every `COMPAT(...)` site (`rg "COMPAT\(" packages/`), including the single terminal Restore frame, legacy push-token handling, `provider.usage.list.*` and the `open_in_editor` stub;
- superseded messages: `start_workspace_script_request`, `subscribe_checkout_diff`, the flat RPC names that have dotted replacements;
- dead protocol: `chat/*`, `loop/*`, and the unreferenced `tasks/` store;
- `every` schedule cadences (cron only), the NaCl box relay mode, `daemon.update` via npm;
- data migrations (backfill-workspace-id, legacy hub records, legacy push files);
- advertised-but-unused feature flags (`internalAgents`, `internalWorkspaces`).

---

## 9. Dependency graph

```
0 Core ─┬─ 2.1 Agent manager ─┬─ 2.2 Timeline, 2.3 Messaging, 2.4 Permissions
        │                     ├─ 2.5 Providers ─┬─ 2.6 Claude, 2.7 Codex, 2.8 ACP, 2.10 Pi, 2.11 OMP
        │                     │                 ├─ 2.9 OpenCode ── 5.4 Managed processes
        │                     │                 └─ 2.17 Structured gen ── 3.11 Auto-name
        │                     ├─ 2.12 MCP server ─┬─ 5.2 Heartbeats, 7.5 Browser tools
        │                     │                   └─ 7.2 Voice (speak tool)
        │                     ├─ 2.13 Subagents, 2.14 Rewind, 2.15 Background, 2.18 Recovery
        │                     └─ 5.1 Schedules, 6.4 Hub
        ├─ 3.1 Projects ── 3.2 paseo.json ── 3.3 Workspaces ── 3.4 Worktrees
        ├─ 3.5 Checkout ─┬─ 3.6 Diffs, 3.7 Git observation
        │                └─ 3.8 Forges ── 3.8d CR watches (+3.3)
        ├─ 3.9 Files, 3.10 Dir suggestions
        ├─ 4.1 Terminals ─┬─ 4.2 Worker, 4.3 Activity
        │                 └─ 5.3 Scripts / service proxy (+3.2)
        ├─ 5.5 Push  (fed by 2.1 attention and 4.3)
        ├─ 6.1 Relay ── 6.3 Connected hosts
        ├─ 6.2 Tunnel, 6.5 Web UI, 6.6 ET (no daemon deps; replaces 6.1 for SSH-reachable hosts)
        └─ 7.1 Dictation ─┬─ 7.2 Voice
                          └─ 7.3 Local speech
           7.4 Plugins ── 7.6 Usage, Antigravity/Muse providers
```

Cross-cutting notes:

- The app assumes a workspace exists for every agent. A daemon that keeps 2.x but drops 3.3 must still synthesize `directory` workspaces. Keep at least 3.1 and 3.3 with 2.1.
- 2.12 (MCP) exposes tools from every other feature. Each tool registers only when its owning feature is compiled in.

---

## 10. Presets

Size is TypeScript LOC; Rust is roughly 40-60% of that.

| Preset                    | Contents                                                                                                         | TS LOC | Remark                                                                                                                                    |
| ------------------------- | ---------------------------------------------------------------------------------------------------------------- | ------ | ----------------------------------------------------------------------------------------------------------------------------------------- |
| **P1 Minimal agent host** | 0, 2.1-2.5, one provider (2.7 Codex is easiest), 3.1, 3.3, 3.5, 3.6, 3.9                                         | ~45k   | Phone on the LAN or Tailscale; chat with agents, view diffs and files                                                                     |
| **P2 Daily driver**       | P1 + 2.6 Claude, 2.8a ACP, 2.12 MCP, 2.13, 2.14, 2.18, 3.2, 3.4, 3.7, 3.8a GitHub, 4.1, 4.3, 5.4, 5.5, 6.1 Relay | ~110k  | Covers what most users touch; terminals die on daemon restart                                                                             |
| **P3 Parity minus heavy** | P2 + remaining providers, 2.15-2.19, 3.8b-d, 3.10, 3.11, 4.2, 5.1-5.3, 6.2, 6.5                                  | ~150k  | Everything except voice, plugins, browser tools, hub and connected hosts                                                                  |
| **P4 Full**               | all except §8                                                                                                    | ~190k  | Plugins still need Node at runtime                                                                                                        |
| **P-ET Remote over ET**   | P2 with 6.1 Relay replaced by 6.6 ET; daemon bound to loopback; password optional                                | ~105k  | Remote access only over ET (and Tailscale/LAN for browsers). Needs `etserver` and SSH on the host, and the ET transport in the mobile app |

## 11. Suggested build order (any preset)

1. **Protocol crate:** Rust types for the kept messages, with TypeScript generated for the client.
2. **Reference transcripts (optional):** a recorder on top of Paseo's `daemon-e2e/test-utils` that captures WebSocket traffic from the TypeScript daemon. Use them to check behavior you borrowed (timeline paging, terminal replay, schedule runs), not as a byte-for-byte gate. `rust-anything app record` records HTTP only, so this part is custom.
3. **Core (§0):** hello, capabilities, auth, ping/pong over a loopback listener and over ET.
4. **Leaf units through rust-anything** (borrow the logic with recorded cases):
   - `schedule/cron.ts`
   - git porcelain parsers in `utils/checkout-git.ts`
   - worktree slug and path logic in `utils/worktree.ts`
   - hostname slugging in the service proxy
   - the destination policy
   - `terminal-capture`
   - the activity tracker
5. **Agent spine:** 2.1-2.5 with Codex first, using the simplest protocol. Then the other providers, with Claude last because it carries the most risk.
6. **The remaining features,** in dependency order.

Each feature is done when its tests pass and the client works against it on the platforms you target.
