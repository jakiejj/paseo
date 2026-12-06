# New daemon design

`DAEMON-SPEC.md` catalogs what Paseo does. This doc proposes how the new daemon should be shaped where Paseo's shape is accidental. Each section has the Paseo pattern, the proposal, why, and what it costs. Accept or reject each one; the spec's feature list still decides _what_ gets built.

Where the build differs from the proposal, a **Built:** note says how. [V2-SPEC.md](V2-SPEC.md) built the items this doc left for later versions, and its status lines say where v2 differs from its own proposal. [API.md](API.md) has the names and behavior as built.

## D1. One protocol shape: calls and subscriptions

**Status:** accepted 2026-11-29.

**Paseo:** 553 message types in three naming styles (247 `flat_snake`, 262 `dotted.request`, 42 `slash/style`). About ten separate subscription mechanisms, each with its own resync rules: `subscribe_terminals_request`, `subscribe_terminal_request`, `diff.subscribe`, `subscribe_checkout_diff`, `fs.file.subscribe`, `agent.timeline.set_subscription`, `session.events.set_subscription`, `creation.subscribe`, `workspace.setup.subscribe`, `plugin.rpc.subscribe`, `provider.installation.update.subscribe`, plus `subscription.release`. Timeline epochs, terminal snapshot/replay and directory-sync sequences are three answers to the same problem.

**Proposal:** two primitives on one connection.

```text
→ {"id":7,"call":"workspace.create","params":{…}}
← {"id":7,"ok":{…}}            | {"id":7,"err":{"code":"…","message":"…"}}

→ {"id":8,"sub":"agent.timeline","params":{"agent":"a_1"},"from":1234}
← {"id":8,"snapshot":{…},"seq":1240}        // or deltas from 1234 if still retained
← {"sub":8,"seq":1241,"delta":{…}}
→ {"id":9,"call":"unsub","params":{"sub":8}}
```

- Every topic follows one contract: subscribe with an optional `from` sequence, get either the missed deltas or a fresh snapshot, then live deltas. Reconnect is "resubscribe with your last seq", for every topic.
- Topics: `agents`, `agent.timeline`, `agent.permissions`, `workspaces`, `workspace.git`, `workspace.diff`, `workspace.files`, `terminals`, `terminal` (binary), `schedules`, `attention`.
  **Built:** the topics are `agents`, `agent.timeline`, `agent.queue`, `projects`, `workspaces`, `workspace.setup`, `workspace.setups`, `clone`, `git.status`, `forge.status`, `fs.file`, `terminals`, `terminal.output` (binary), `attention`, `threads`, `thread` and `hosts`. Pending permissions and diffs are calls (`agent.permissions`, `git.diff`); there are no schedules. Not every topic resumes from `from`: `agent.timeline` resumes with its own `since_rev`, `terminal.output` resumes from a byte offset while those bytes are still kept, and `git.status` and `fs.file` always start with a snapshot.
- Binary frames keep a one-byte channel header and belong to a subscription (terminal output, file chunks). **Built:** the header is a flags byte (compressed, end) and a 16-bit channel; channels carry terminal output and uploads (files, dictation audio), and file downloads are base64 calls.
- Names are `noun.verb`. One style, enforced by the method registry. **Built:** a debug assertion when a method or topic registers (`crates/core/src/registry.rs`).

**Why:** one resync path to get right instead of ten; the client gets one generic store ("subscription → state") instead of per-feature caches.

**Cost:** the forked app's data layer is rewritten (its UI components can stay).

### Encoding and compression

Most of the bytes are text: terminal output, file contents, diffs, and agent text. Text compresses 3–10x. Switching JSON for a binary format saves much less, so put the effort into compression.

- **Streaming compression on each channel.** The control channel and each terminal, file or diff stream get their own compressor. It lives for the whole connection and is flushed at every frame boundary (`ZSTD_e_flush`; deflate `Z_SYNC_FLUSH`). Small frames such as a 40-byte terminal chunk or a text delta then compress against everything sent before them on that channel. Per-message compression gains almost nothing on small frames because each frame starts with an empty dictionary.
- **zstd is the default codec.** Offer deflate as a fallback. The client lists what it can decode in `hello`, and the daemon picks one. Rust uses `zstd` and `flate2`. On the client, Hermes has no WASM: use `fzstd`/`fflate` in JS or a native decoder. The browser has a native deflate `DecompressionStream`. **Built:** the daemon picks zstd when offered, else raw deflate, else uncompressed frames. A parked deflate encoder needs no epilogue: after a sync flush a fresh encoder's blocks continue the same stream.
- **Keep JSON on the control channel.** With a shared stream context, repeated keys cost a few bits each, which removes most of the size gap between JSON and MessagePack. Keep FlatBuffers out: React copies every field into plain objects anyway, and MCP and the CLI need JSON. Revisit only if profiling shows parse time matters.
- **Resume ignores compression.** Sequence numbers and terminal byte offsets count uncompressed data. A reconnect starts fresh compressors, and `from` works the same way.
- **Memory cap.** Bound the window, e.g. zstd `windowLog=20` (1 MiB), and drop idle stream contexts after a timeout. Thousands of open terminals must not cost a MiB each. **Built:** a 128 KiB window at level 1, which compresses terminal output about as well for less than half the memory; an encoder idle for 30 s is parked (its frame ended and its state freed) and restarts on the channel's next frame. `crates/protocol/src/codec.rs` has the numbers; `paseo-bench codec-mem` measures them.
- **Decode natively on mobile.** Pure-JS zstd in Hermes is the one unknown cost; the app already ships native Rust (the ET tunnel SDK), so decode there or in a small native module and skip the question. Profile only if decode shows up on a phone. **Built:** the iOS and Android app decodes zstd in its `paseo-et-tunnel` native module and offers zstd first; web and Electron offer deflate and inflate with `fflate`. Clients still send text and uncompressed uploads.

**Later, if repaint-heavy terminals dominate:** have the daemon run the terminal emulator (`alacritty_terminal`) and send screen diffs, like mosh. This conflicts with "xterm owns the grid" in the app (`docs/terminal-rendering.md`), so leave it out of v1.

## D2. One method registry drives WebSocket, CLI and MCP

**Status:** accepted 2026-11-29.

**Paseo:** the WS dispatch (`session.ts`, 9.9k LOC), the MCP tools (`agent/tools/paseo-tools.ts`, 3.5k LOC) and the CLI commands each describe the same operations separately. Paseo already started a "transport-neutral tool catalog" to fix this.

**Proposal:** each operation is defined once:

```rust
#[method(name = "workspace.create", perm = Write, mcp = true, cli = "workspace create")]
async fn create_workspace(ctx: &Ctx, p: CreateWorkspace) -> Result<Workspace, Error>;
```

The registry generates the WS dispatch, MCP tool schemas (`schemars`), `clap` subcommands for the CLI, and TypeScript types for the client (`ts-rs` or JSON Schema). A feature that is compiled out disappears from all four.

**Built:** no macro; each crate registers its methods with a plain function call, and `schemars` gives the schemas that `rpc.list` and MCP serve. The CLI reaches every method through the generic `paseo call` and `paseo sub`; its other commands are hand-written aliases. TypeScript comes from the same schemas: `paseo-codegen ts` writes the types and method maps of `@paseo-rs/client` (`client-ts/`), and CI fails when the checked-in output is stale (README "Generated TypeScript client").

Each optional feature crate is an optional dependency of `crates/daemon` behind a Cargo feature of the same name, and `build()` in `crates/daemon/src/lib.rs` wraps its `init` and `start` in `#[cfg(feature = "…")]`. Its methods never register, so they vanish from `rpc.list`, MCP and `paseo call` (README "Smaller builds").

**Why:** one place per operation; agents, the CLI and the app can never drift apart.

**Cost:** a proc macro or a `macro_rules!` table to write up front.

## D3. State lives in SQLite with a change log

**Status:** accepted 2026-11-29, with these details:

- The timeline is ours; provider history files are only an import source (spec 2.19), never the resume path. Rewind and compaction are recorded as timeline events, not edits.
- Streaming text goes to subscribers from memory; SQLite gets one write per finished item, or a checkpoint about every second while streaming. **Built:** as proposed; each item also carries a per-agent `rev`, so clients resume the timeline with `since_rev` even after the change log is pruned, and streamed text goes out as append deltas.
- Terminal output stays in per-terminal ring buffers (optionally spilled to a file), resumed by byte offset. SQLite holds terminal metadata only.
- `changes` is pruned (about 24h, or N rows per topic); an older `from` gets a snapshot. **Built:** 24h and at most the newest 100k rows across all topics. There is one `pruned_through` watermark for the whole log, so a per-topic cap would need a watermark per topic.
- One global `seq` (the `changes` rowid). One writer task owns the connection; readers use a small pool. **Built:** one connection behind a mutex, used from the blocking pool.
- No migrations framework: `PRAGMA user_version` plus ordered SQL steps. Pre-1.0, wiping the database is allowed. **Built (V3 W2):** an upgrade keeps data. Each crate that owns tables keeps an ordered list of steps (`db::Migrations`) next to its `CREATE TABLE` setup; step 1 is the v3.0 baseline. Several crates share one file, so a `schema_migrations` row per crate counts its applied steps and `user_version` holds the file format (`db::FORMAT_VERSION`). The daemon applies every crate's missing steps in one transaction at start. A file from a newer build (higher format, or a crate ahead of its list) is refused, never written, so a downgrade cannot corrupt it. Files from before v3.0 are moved aside and the daemon starts empty; that was the last wipe. A schema change is a new step, never an edit to a released one: `crates/daemon/tests/migrations.lock` pins the schema each step produces.
- Owning timelines enables fork, handoff and shared threads (spec 2.20, 2.21, priority P1).

**Paseo:** one JSON file per agent, schedule and record; workspaces in one big JSON file with a two-phase transaction file for labels; agent timelines kept only in memory and rebuilt from each provider's own history on resume; unbounded `runs[]` arrays.

**Proposal:** one SQLite database (`rusqlite`, WAL) with tables for projects, workspaces, agents, timeline items, terminals metadata, schedules, runs, attention and push tokens. Every write also appends to a `changes(seq, topic, key, delta)` table. Subscriptions (D1) read snapshots from tables and deltas from `changes`. Config stays a TOML file.

**Why:**

- Transactions replace atomic-rename files, per-path mutexes and the label transaction file.
- The timeline is persisted in our own provider-neutral format, so resume does not depend on parsing each provider's history files (`~/.claude/projects/*.jsonl`, Codex rollouts). Timeline search becomes a query (FTS5).
- D1's `from` sequence comes for free.

**Cost:** losing "read the agent JSON with `cat`". Add a `debug dump` command instead. **Built:** `paseo debug dump [TABLE...]` opens `paseo.db` read-only and prints every table as JSON, secrets (hashes, keys, link secret) shown as `<redacted>`. Timeline search is an FTS5 index (`agent.search`). Terminal metadata has a `terminals` table, since terminals outlive the daemon in the pty-holder (D7).

## D4. Providers speak ACP; native adapters only where ACP falls short

**Status:** accepted 2026-11-29. Steering, file rewind, background-task control and full mid-session model switching are deferred to later versions, not dropped. Each comes back with a native adapter for the provider that offers it.

**Keep the door open in v1:**

- Each agent carries a capability set (`steer`, `rewind`, `background_tasks`, `set_model`, …) from its adapter. The app shows a control only when the agent has the capability, so a later native adapter lights up the UI with no app change.
- Reserve the methods now (`agent.steer`, `agent.rewind`, `agent.task.stop`) in the registry. In v1 they return the error code `unsupported`.
- The adapter interface is the ACP wire protocol itself: the agent runtime drives each adapter through the ACP client in `crates/agents/src/acp.rs` (`acp::Handler` for adapter-to-daemon requests, `Conn` for daemon-to-adapter calls). A Rust trait waits for the second, native adapter; it will be ACP-shaped with optional extension hooks, so a native adapter implements ACP's surface plus the extras instead of a second interface.
- v1 steering fallback: `agent.steer` returns `unsupported`; a message sent with `agent.prompt` during a turn is queued and sent when the turn ends.

**Built:** model, mode and other select options (thinking level) switch mid-session (`agent.set_model`, `agent.set_mode`, `agent.set_option`) through ACP session config options, or `session/set_model` / `session/set_mode` when the adapter has no such option, gated on the `set_model`, `set_mode` and `set_option` capabilities the session reports. v2 needed no native adapter: steering goes over ACP's steering extension, which `claude-agent-acp` and `codex-acp` support (`steer`); rewind is a fork at a rev, for every provider, and file restore is a separate checkpoint (V3). `agent.task.stop` still returns `unsupported`: the adapters publish the task ids it needs only to JetBrains AIR clients.

**Paseo:** a custom `AgentClient`/`AgentSession` interface with about 25 methods and six separate adapters totalling ~43k LOC (Claude 9.5k, Codex 11k, OpenCode 10k, ACP 5.5k, Pi 3.6k, OMP 3.8k).

**Proposal:** make the Agent Client Protocol the internal model. The daemon is an ACP client (`agent-client-protocol` crate). Claude Code and Codex run through their ACP adapters (`claude-agent-acp` and `codex-acp`, from `@agentclientprotocol`), as do Copilot, Gemini, Kimi, Kiro and others natively. **Built:** the ACP client is the daemon's own (`crates/agents/src/acp.rs`), not the crate. Timeline items are ACP `session/update` payloads plus a few daemon-owned kinds (user message, system notice, error).

Native adapters are a later, optional layer, added only for capabilities ACP lacks and you actually want:

| Capability                                                           | ACP today                        | Paseo gets it from                            |
| -------------------------------------------------------------------- | -------------------------------- | --------------------------------------------- |
| Prompt, stream, tool calls, permissions, modes, cancel, load session | Yes                              | —                                             |
| Steer a running turn                                                 | No                               | Codex `turn/steer`, Claude SDK                |
| Rewind files / fork                                                  | No                               | Claude `rewindFiles`, Codex `thread/rollback` |
| Background task control                                              | No                               | Claude `stopTask`                             |
| Model and thinking switches mid-session                              | Partial (session config options) | Each SDK                                      |

**Why:** one adapter instead of six; the highest-risk item in the spec (reimplementing the Claude SDK control protocol, §2.6) is avoided entirely. New agents arrive for free as they adopt ACP.

**Cost:** v1 has no steering, no file rewind and no background-task control (deferred, see Status). The ACP adapters for Claude and Codex are external Node processes. The daemon runs them from `PATH`, or else pinned versions through `npx` (`crates/agents/src/providers.rs` names the versions they were checked against).

## D5. A smaller domain model

**Status:** accepted 2026-11-29, as proposed and kept minimal:

- Worktree ownership lives in the database, not `.git/paseo/`. If the database is wiped, our worktrees become ordinary worktrees and are never auto-deleted.
- Every agent has a workspace; an agent started in a bare directory gets an implicit plain-directory project.
- One `attention` table and topic holds everything that wants you (finished, waiting, error, untrusted).
- No checkout sessions: the daemon creates and removes worktrees and never switches the main checkout's branch.
- Several agents may share a workspace. The daemon does not coordinate their edits, lock files or track which agent changed what. Isolation is a worktree, chosen when the agent is created.
- Workspaces outlive agents. Archiving an agent never touches its workspace; only archiving the workspace removes a worktree. Any agent, from any provider, can later be started in a workspace and continues from its files, uncommitted changes and branch. Carrying the previous agent's conversation over is a seeded `agent.create` (V1).

**Paseo:** Project, Workspace (three kinds: directory, local checkout, worktree), Worktree metadata in `.git/paseo/worktree.json`, Checkout sessions, labels, pins, attention, unread, background workspaces, kept-commit refs.

**Proposal:**

- **Project:** a git repository (or a plain directory).
- **Workspace:** a directory inside a project, either the main checkout or a worktree the daemon created. It has a branch, a title, an archived flag and an owner-created flag (so archive only deletes what we made).
- **Agent** and **Terminal** each belong to exactly one workspace.
- **Attention:** one table for "something wants you" (agent finished, permission pending, terminal needs input), used by the app badge, push and the CLI. Paseo has separate agent attention, terminal attention and unread state.

Labels, pins, kept-commit refs and background workspaces are left out until a need shows up.

**Built:** projects, workspaces (main checkout or daemon-made worktree, ownership in SQLite), one attention table and topic (`crates/core/src/attention.rs`), and agents and terminals each in one workspace. Archiving an agent leaves its workspace alone.

**Why:** Paseo's archive service alone is 952 LOC because of the kinds and ownership cases. Fewer kinds, fewer cases.

## D6. Auth: one token per caller, two kinds of caller

**Status:** accepted 2026-11-29.

**Paseo:** password with bcrypt, local credential file, nine permission scopes, principals, pairing invitations, Hub authority, Host allowlist and CORS.

**Proposal:** no users and no roles. Anyone who can reach the cluster (D11) with a valid token has full access; people sharing a cluster trust each other. Tokens exist so each caller can be identified and revoked.

- **Client tokens** (phone, CLI, browser): full access to every host in the cluster. One per device, named (`jakie's phone`), revocable on its own. An open ET session survives removing an SSH key, so revoking the token is what cuts a lost device off.
- **Agent tokens:** issued to each agent for MCP calls back into the cluster, scoped to its own workspace and its children (on any host). This is identity and a guardrail against a confused or prompt-injected agent, **not** a security boundary: the agent runs as the same OS user and can read any file the daemon can.
- **Loopback still needs a token.** Every local process and every browser page can reach `127.0.0.1`. The daemon also rejects foreign `Origin` headers (DNS rebinding).
- **Getting a token:** the CLI reads a 0600 file. **Built:** the CLI gets a token from the running daemon through a one-use bootstrap token and caches it in `cli-token` (0600); `paseo pair` prints a token as a QR code for the app. The phone issues its own over the SSH session it already uses to start ET (`paseo token issue --name …`). The browser UI uses a one-time URL code exchanged for a cookie.
- Prompts, answers and cancels record the caller's token name, so a shared cluster shows who sent what.
- `paseo token list|issue|revoke`. No expiry, no passwords, no pairing.

**Open:** if ET can forward to a Unix socket, the OS permission check could replace client tokens on that path. Check `et-tunnel-sdk`. **Built:** local callers already skip the token: the daemon also listens on `$PASEO_RS_HOME/paseo.sock` (mode 0600), and the CLI uses it when present. ET still forwards to TCP and needs a token.

**Why:** most of Paseo's permission machinery exists for the relay, the Hub and per-user scopes, which this design does not have.

## D7. One binary, no supervisor, a separate PTY holder only if wanted

**Status:** accepted 2026-11-29, simplified for a personal tool:

- One binary, run by systemd or launchd. Install with `cargo install` or a copied binary; no updater, no packaging pipeline. One daemon runs per home, held by a lock on `daemon.pid`, which `paseo daemon stop` signals.
- Every host runs the same build. On a version mismatch the handshake refuses the connection with "versions differ, update this host"; no compatibility ranges, no partial membership.
- No `pty-holder` in v1: restarting the daemon kills open terminals (agents are unaffected; their state is in SQLite). The holder is a later option if that becomes annoying, and since it would also run the same build, it needs no versioned protocol either. **Built (V6):** the holder exists, and its protocol is versioned after all, because updating the binary while a holder runs is the normal case. Its socket is `pty-<version>.sock`, so an old and a new holder run side by side after an upgrade, and the old one exits with its last terminal.

**Paseo:** supervisor process plus worker, IPC heartbeats, PID lock with heartbeat, detached terminal worker with its own versioned protocol and drain logic.

**Proposal:** one binary. `daemon run` runs in the foreground under systemd or launchd (`daemon install` writes the unit). If terminals must survive a daemon restart, run the same binary as `pty-holder`, a tiny process that owns PTYs and nothing else and speaks a frozen, minimal protocol over a Unix socket (create, write, resize, read-from-offset, kill). Keep the terminal emulator (snapshots) in the daemon, not the holder, so the holder almost never changes and never needs draining.

**Why:** Paseo's worker drain logic exists because the worker contains the emulator and changes with every release.

## D8. Extensions are external processes speaking the same API

**Status:** accepted 2026-11-29. No plugin runtime in v1; plugins come in a later version (see Later versions).

**Paseo:** an in-house plugin runtime: esbuild compilation, one Node child per plugin, about 40 IPC message types, hook points, client UI bundles, registries, managed git and npm installs (9.3k LOC).

**Proposal:** no plugin runtime in v1. Two extension points cover most of it:

- **Agent tools:** configure extra MCP servers per project; the daemon passes them to agents.
- **Automation:** any program can connect as a client (D1/D2) or run CLI commands.

Add lifecycle hooks later as shell commands in project config (`worktree.setup` already works this way). **Built (V11):** `[hooks]` in `.paseo/config.toml` (README "Lifecycle hooks"); there is still no plugin runtime.

## D9. Project config in the repo, TOML

**Status:** accepted 2026-11-29.

**Paseo:** `paseo.json` with mtime+size revision checks and a daemon RPC to edit it.

**Proposal:** `.<name>/config.toml` in the repo, edited as a file. The daemon watches it and reloads on change. **Built:** `.paseo/config.toml`, read fresh on every use instead of watched. No edit RPC; you, your editor or an agent edit it, and the app's config editor is deleted.

- v1 keys: `worktree.setup` and `worktree.teardown` (shell commands run when the daemon creates or removes a worktree), `scripts.<name>` (run in a terminal), `mcp.<name>` (extra MCP servers passed to agents, the D8 extension point).
- The file travels with the repo, so every host in the cluster gets the same config with no syncing.
- Per-host overrides (secrets, local paths, ports) live in the daemon's own TOML under `[projects."<path>"]`, never in the repo.
- **Built, not in the proposal:** a cloned repo's file can run any command, so its `worktree.*`, `scripts`, `mcp` and `hooks` sections stay off until you trust the project, and turn off again when they change (README "Trust").
- Dropped: `servicePorts` allocation (scripts read their port from the environment) and `metadataGeneration` (titles come from the agent).

## D10. Reuse the Paseo app's UI behind a new data layer

**Status:** accepted 2026-11-29, staged so the existing app source is used directly first:

1. **Stage 1, app source unchanged** ([app-adapter](app-adapter/README.md), built for v1: the Paseo RS APK, web and desktop builds run on it, and `test/real-daemon.smoke.test.ts` checks it against a live daemon): fork the app and replace only the inside of `@getpaseo/client` with an adapter that implements the methods and events the app uses on top of the new protocol. Methods for dropped features return `unsupported` and their UI is hidden behind a flag. The app runs against the new daemon with its data layer and UI untouched. The adapter is client code and temporary; the protocol never changes to make it easier.
2. **Stage 2, view models:** move the UI's types into `app/src/view-models/`, as in step 3 below.
3. **Stage 3, data layer:** replace `host-runtime`, `session-store`, `directory-sync` and `replica-cache` with the generic subscription store, one area at a time, deleting the matching adapter code as each area moves. The adapter is gone when stage 3 ends.

**Built (v2):** stages 2 and 3 are done for the data that comes from topics. `packages/app/src/view-models/` maps the generated `@paseo-rs/client` types, and one store keyed by `(host, topic, params)` (`packages/app/src/subscriptions/`) holds every topic in Rust builds, so the adapter holds no subscriptions. The adapter owns the connection and maps the app client interface to Rust RPCs. Shared host runtime, session store and replica cache remain because Paseo and Paseo RS share app sources; TypeScript-only transport modules have `.rust.ts` replacements. Set `APP_VARIANT=rust` to select the adapter and Rust modules.

The hardest part of stage 1 is emulating old resync behavior (timeline epochs, terminal snapshot/replay) from D1's `seq`. Where emulation gets ugly, move that area to stage 3 early instead.

**Goal:** reuse as much of the Expo app (iOS, Android, web, Electron) as possible without bending the daemon design to fit it.

**How the app is wired today** (measured in `packages/app/src`, 334k lines):

| Layer                          | Where                                                                                                                      | Coupling to the old protocol                                                                                                                           |
| ------------------------------ | -------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Transport and client           | `@getpaseo/client` (13.7k lines)                                                                                           | All of it                                                                                                                                              |
| Data layer                     | `runtime/host-runtime.ts` (116 KB), `stores/session-store.ts` (67 KB), `runtime/directory-sync/`, `runtime/replica-cache/` | Direct: 202 distinct client methods called from 111 files, 85 event listeners                                                                          |
| UI: components, screens, hooks | everything else                                                                                                            | Mostly through **types**: 407 type-only imports of `@getpaseo/protocol` against 72 value imports, two-thirds of them from `messages` and `agent-types` |

So the UI mostly needs the _shapes_ of agents, timeline items, workspaces and so on, not the wire messages.

**Proposal:**

1. **Rewrite the transport and client.** Generate it from D2's registry: `call()`, `subscribe()`, typed per method. It replaces `@getpaseo/client`.
2. **Rewrite the data layer as one generic subscription store.** A (host, topic) pair (D1, D11) maps to a store slice holding snapshot plus deltas. Frames are decompressed natively before they reach JS (D1). This replaces `host-runtime`, `session-store`, `directory-sync` and `replica-cache`, which together implement ten resync paths.
3. **Keep the UI, fed by app-owned view models.** Move the types the UI uses (agent, timeline item, workspace, terminal, schedule) out of `@getpaseo/protocol` into `app/src/view-models/`. The store maps wire types to view models. Where the new wire shape is the same, the mapping is the identity. Where it differs (ACP timeline updates under D4), the mapping lives in the client, not in the protocol.
4. **Delete the UI for concepts the new daemon doesn't have:** plugin slots, voice mode (dictation stays), relay pairing, Hub, workspace labels and pins, background workspaces, checkout sessions, the project-config editor (D9) and usage reports. Removing UI is cheap; keeping UI for removed concepts is how the old design leaks back in.
   - **Steer, rewind and background-task controls stay, gated on the agent's capabilities (D4).** Hidden in v1, they reappear when a native adapter reports the capability.
   - **Saved hosts become the cluster's member list (D11).** The app connects to one entry host, subscribes per host through it, and merges agents and attention across hosts in the store.
5. **Hook call sites:** the 111 files that call the client switch to the new generated methods. Most are one-line changes; any that encode old protocol quirks (epochs, resync) get deleted in favour of the generic store.

**The rule that keeps this from compromising the design:** the daemon and wire protocol never change shape to suit a component. If a component needs something the wire doesn't carry directly, derive it in the view-model mapping. If that mapping gets ugly, change the component.

**Cost:** rewriting the client and data layer (roughly the 13.7k-line client plus the ~10k-line runtime and stores), type churn across the ~330 files that import protocol types (mechanical once view models exist), and deleting dropped-feature UI. Screens, the composer, the timeline renderer, the terminal view (xterm), the diff and file views, navigation, theming and the Electron shell stay.

**Order:** do step 3 first, inside a fork of Paseo, while it still talks to the old daemon. Moving the types and putting a mapping layer in front of the current client is a refactor you can verify against the running app. Then swapping the transport and store for the new daemon touches only the layers below the view models.

## D11. Clusters: a set of hosts that act as one

**Status:** accepted 2026-11-29.

**Requirement (2026-11-29):** multi-host is a must. The app shows clusters, each a set of hosts; agents on one host create and drive agents on another host in the same cluster. Moving a workspace between hosts is wanted later, not in v1. No per-person permissions: reaching the cluster is enough.

**Paseo:** "connected hosts": each daemon keeps its own list of other daemons with their credentials, and routes client sessions through them. The app keeps a separate list of saved hosts. Two lists, per-link authority intersection, producer namespaces (`docs/connected-hosts.md`).

**Proposal:**

- **Membership is the only shared state.** The cluster record is a set of entries: members (`host_id, name, address`), links (`host_a, host_b`) and client tokens. Each entry carries the host that wrote it and a timestamp. Changes are rare and flood to every member over the links; each host ignores entries it has already seen. No consensus, no shared database.
- **Merging is per entry, removals stick.** Two hosts edit while they cannot reach each other, then reconnect: different entries never conflict (a token issued on A and a host joined on B both survive). Two writes to the same entry keep the newer one. A removal (revoked token, removed host) is a permanent tombstone that no later write undoes, so a revoked token can never come back through a stale copy.
- **Replication is behind a trait, so it can change later.** v1 implements last-write-wins; a consensus implementation (Raft via `openraft`) can replace it without touching callers. The trait:
  ```rust
  trait ClusterLog {
      async fn propose(&self, cmd: ClusterCmd) -> Result<Committed, ProposeError>; // Unavailable, Rejected
      fn state(&self) -> ClusterState;                         // committed view only
      fn watch(&self) -> watch::Receiver<ClusterState>;
  }
  ```
  Rules that keep the seam usable in v1: changes are typed commands (`AddMember`, `AddLink`, `IssueToken`, `Revoke`, …) applied by a deterministic `apply`, which is what Raft replicates; `propose` is async and may fail, and every caller (CLI, app) handles `Unavailable` even though last-write-wins never returns it; nothing reads uncommitted state. Consensus messages ride the same hop-routed links.
  The switch is a product change as well as a code change: Raft accepts writes only while a majority of voters is reachable. With laptops that sleep, make always-on servers the voters and other hosts non-voting learners.
- **Each host owns its own data.** Agents, workspaces, terminals and timelines stay in the SQLite of the host that runs them (D3). IDs are qualified by host (`h_laptop/a_12`). Nothing is replicated. **Built:** IDs are host-local and each message names its `host`; only agent references (`parent`, `created_by`) use `<host>/<agent id>`.
- **Hosts link only where you say, and calls hop.** A link runs over the transports a client uses (ET, Tailscale, LAN), authenticated by per-host key pairs exchanged at join. Joining creates one link to the member you joined through; `paseo cluster link A B` adds more. **Built:** links authenticate with a replicated client token per host (`link:<host id>`), and `paseo cluster link <address>` links this host to another member. Links are last-write-wins entries, so `cluster unlink` removes one and `cluster link` adds it back; only member and token removals are tombstones. Floods go out in commit order, one batch at a time per link, and a full anti-entropy exchange runs when a link comes up and every 5 minutes. A call for host C is forwarded hop by hop along the shortest path in the link graph, which every host knows from the cluster record. Each hop decrements a hop limit (8) to stop loops. A host that becomes unreachable drops out of routing until a path returns. Every hop adds latency, which matters for terminals: link hosts you use interactively directly.
- **Any member is an entry point.** The app connects to one reachable member per cluster and reaches the rest through it; it fails over to another member if that one drops. Every D1 call and subscription takes an optional `host`; the entry host forwards it along the path. The entry host routes but never aggregates. **Built:** the app adapter learns the members from `host.list`, rotates through them after 3 failed reconnects to the entry host, and moves back when a side probe reaches the entry host again (`app-adapter/README.md` "Failover").
- **Merging happens in the app.** The unified agent list and attention are the app subscribing to `agents` and `attention` on every host and merging. Resume stays per host (each host has its own `seq`), so D1 needs no vector clocks.
- **Delegation** is ordinary calls with `host` set: an agent on A calls `agent.create {host: "B", …}` over MCP. Its agent token's scope covers its children on any host.
- **Joining:** `paseo cluster create`, then `paseo cluster join <member address>` on the new host (over SSH/ET, which proves you control both). The app adds a cluster by connecting to any member. **Built:** `paseo cluster invite` on a member prints a one-time code (24 h), and `paseo cluster join <code>` uses it. `paseo cluster leave` has a neighbour remove this host and then forgets the cluster locally, so the host can create or join another cluster. Its id stays removed from the one it left.

**v1 scope:** the app connects to one cluster. No cluster list or switcher; adding hosts means joining them to that cluster. A host belongs to at most one cluster in any version. Supporting several clusters in the app later is a client change only. **Built (V10):** the app keeps a list of clusters and a switcher in the sidebar, with no daemon change.

**Later (not v1):** moving a workspace between hosts (push the branch, pull it on the other host, seed the new agent with 2.20). **Built (V8):** `workspace.move` streams a `git bundle` over the cluster link, so no shared remote is needed.

**Why:** one list instead of two, no authority intersection, no data replication, and hosts behind NAT or a bastion are reachable through any host that can reach them. A host that is down only hides its own agents.

**Cost:** the daemon needs a client for its own protocol to forward calls (shared with the CLI). The app's host list is replaced by the one cluster's member list.

## Later versions

Deferred from v1, not dropped. v1 kept the seams named here; [V2-SPEC.md](V2-SPEC.md) built on them.

| Item                                           | Seam kept in v1                                            | Source              | v2                                       |
| ---------------------------------------------- | ---------------------------------------------------------- | ------------------- | ---------------------------------------- |
| Steering, file rewind, background-task control | Agent capabilities; methods reserved, return `unsupported` | D4                  | V9, V3; `agent.task.stop` still deferred |
| Fork and handoff, shared threads (priority P1) | Daemon-owned timeline                                      | D3, spec 2.20, 2.21 | V1, V2                                   |
| Moving a workspace between hosts               | Host-qualified IDs                                         | D11                 | V8                                       |
| Consensus (Raft) for the cluster record        | `ClusterLog` trait                                         | D11                 | Still deferred                           |
| Several clusters in the app                    | Cluster ID on every host                                   | D11                 | V10                                      |
| `pty-holder` (terminals survive restart)       | Terminal output addressed by byte offset                   | D7                  | V6                                       |
| Plugins                                        | Everything is reachable through the D2 API                 | D8                  | V11 hooks instead                        |

## What stays as Paseo has it

These are already sound; borrow them as they are:

- Timeline coalescing window and paced reveal (`docs/agent-stream-performance.md`).
- Terminal output coalescing, backpressure by switching to a snapshot, size ownership (`claim`/`update`).
- Git through the `git` CLI with a rate-limited scheduler; worktree path and slug rules. **Built:** the scheduler is four lanes with their own concurrency caps plus a 64 spawns/s limit across them (API.md, workspaces).
- Forges through `gh`/`glab`/`tea`.
- Schedule semantics: skip missed slots, no overlap, run output capture.
- Service proxy hostname rules and health checks.

  **Built:** schedules and the service proxy are dropped (DAEMON-SPEC selection sheet). Forges came in v2 as GitHub through `gh` only (V7); GitLab and Gitea stay dropped.

- Managed process records with identity checks before killing.
- The push notification plan (suppress if focused, else in-app, else push). **Built:** ntfy posts unless a client watches the agent or terminal; there is no in-app step (README "Notifications").

## Effect on the spec

| Spec item              | With this design                                        |
| ---------------------- | ------------------------------------------------------- |
| 0.2 Transport          | D1 protocol, loopback + ET                              |
| 0.3 Auth               | D6                                                      |
| 0.5 Persistence        | D3 SQLite                                               |
| 2.1–2.5 Agents         | D3 timeline storage, D4 ACP                             |
| 2.6–2.11 Providers     | Replaced by ACP in v1; native adapters optional later   |
| 2.12 MCP server        | Generated from D2                                       |
| 3.1–3.4 Workspaces     | D5                                                      |
| 4.2 Terminal worker    | D7 `pty-holder`                                         |
| 7.4 Plugins, 7.6 Usage | D8: no plugin runtime; V11 lifecycle hooks              |
| 6.3 Connected hosts    | Replaced by D11 clusters (required)                     |
| 6.1 Relay, 6.4 Hub     | Not in this design                                      |
| Client                 | D10: Paseo app UI kept, client and data layer rewritten |
| Windows desktop        | Not in v1: the daemon builds for Linux and macOS only   |

Rough size of a v1 built this way (agents over ACP, workspaces, git, diffs, files, terminals, schedules, push, ET): 20–30k lines of Rust, against ~110k lines of TypeScript for the comparable Paseo preset.
