# New daemon design

[DAEMON-SPEC.md](DAEMON-SPEC.md) records the original feature selection. D1–D11 record the accepted v1 decisions. Read the **Built** notes for changes since then and [API.md](API.md) for the current wire contract. [V2-SPEC.md](V2-SPEC.md) and [V3-SPEC.md](V3-SPEC.md) track delivery by version.

## D1. One protocol shape: calls and subscriptions

**Status:** accepted 2026-11-29.

**Paseo:** 553 message types in three naming styles (247 `flat_snake`, 262 `dotted.request`, 42 `slash/style`). About ten separate subscription mechanisms, each with its own resync rules: `subscribe_terminals_request`, `subscribe_terminal_request`, `diff.subscribe`, `subscribe_checkout_diff`, `fs.file.subscribe`, `agent.timeline.set_subscription`, `session.events.set_subscription`, `creation.subscribe`, `workspace.setup.subscribe`, `plugin.rpc.subscribe`, `provider.installation.update.subscribe`, plus `subscription.release`. Timeline epochs, terminal snapshot/replay and directory-sync sequences are three answers to the same problem.

**Proposal:** two primitives on one connection.

```text
→ {"id":7,"call":"workspace.create","params":{…}}
← {"id":7,"ok":{…}}            | {"id":7,"err":{"code":"…","message":"…"}}

→ {"id":8,"sub":"agent.timeline","params":{"id":"a_1","since_rev":1234}}
← {"id":8,"snapshot":{…},"seq":1240}
← {"sub":8,"seq":1241,"delta":{…}}
→ {"unsub":8}
```

**Built:** The envelope is shared. Choose the resume cursor by what survives a disconnect (see [API.md](API.md)).

- Collections backed by the shared change log resume with `from` (D3).
- For `agent.timeline`, merge newer rows and the streaming item using the timeline's durable `since_rev`. The envelope's `seq` can repeat or skip.
- `terminal.output` resumes by byte offset while the holder retains those bytes. The daemon rebuilds a vt100 mirror on reconnect to the holder and can send an ANSI snapshot. Screen diffs remain deferred.
- A fresh subscription to `jj.status` or `fs.file` starts with a snapshot. Fetch permissions and diffs with `agent.permissions` and `jj.diff`.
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

- The daemon owns the [client timeline](API.md#agents-paseo-agents). Clients can resume it without reading provider history files. The provider may still need its own session history to continue a conversation (D4).
- Streaming text goes to subscribers from memory; SQLite gets one write per finished item, or a checkpoint about every second while streaming. **Built:** as proposed; each item also carries a per-agent `rev`, so clients resume the timeline with `since_rev` even after the change log is pruned, and streamed text goes out as append deltas.
- Terminal output stays in per-terminal ring buffers (optionally spilled to a file), resumed by byte offset. SQLite holds terminal metadata only.
- **Built:** The shared log retains up to 24 hours and 100,000 rows across topics. Resume requires `pruned_through ≤ from ≤ committed`. Send a fresh snapshot for an older cursor or one ahead of the database after a reset. A single pruning watermark works because all topics lose the same prefix of the log.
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

## D4. Choose the transport per provider

**Status:** accepted 2026-11-29. The v1 proposal used ACP for every provider and reserved methods for missing controls.

**Paseo:** each provider implements the same `AgentClient` and `AgentSession` interfaces through its own adapter.

**Built:** The Rust runtime owns the queue, lifecycle decisions and durable timeline. It uses an ACP-shaped interface internally. The transport must expose enough information to decide when a session can stop. A provider can finish a turn with background work still running or a completion message still on its way.

- Native Rust clients drive the `claude` CLI and `codex app-server` directly. Keep ACP for providers that supply the required events through it. See [provider transports](../docs/providers.md#paseo-rs-provider-transports) for the parity checks and [build and install](README.md#build-and-install) for overrides.
- Gate controls on the agent's reported capabilities. Steering changes the running turn. A prompt queued during that turn waits for its end. Sessions can also expose model, mode and thinking options.
- With `background_tasks`, list work with `agent.tasks`. Respect each task’s `can_stop` flag before offering `agent.task.stop`. For example, only the agent can stop a Claude background MCP call. An unavailable inventory gives the runtime no evidence that the session is idle.
- Rewind keeps the agent ID and retires later timeline items in place. The provider can fork its session or start from the retained transcript. File restore is optional because a [jj checkpoint](../docs/jj.md) covers the workspace, which other agents can share.

The shared **Host → Daemon** controls follow the runtime's `idle_runtime_cleanup` capability. The runtime owns [cleanup settings](README.md#idle-agents) so a host daemon replacement can reconnect to a holder that still runs the previous build. Force release bypasses provider vetoes and pending deliveries after the idle period. Active turns, pending approvals and working descendants still block release. The hook runs only when a sweep releases the final runtime.

**Cost:** Provider-specific decisions need [replay and live comparisons](../docs/parity-scenarios.md) as the TypeScript providers change.

## D5. A smaller domain model

**Status:** accepted 2026-11-29. The original v1 constraints were as follows.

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

**Built:** Each agent and terminal belongs to one workspace. Archiving an agent leaves the workspace intact. Projects use [Jujutsu or plain directories](../docs/jj.md). Agents sharing a checkout share the working-copy change. The shim serializes jj commands and offers advisory file claims. Use a separate jj workspace when edits need isolation.

**Why:** Paseo's archive service alone is 952 LOC because of the kinds and ownership cases. Fewer kinds, fewer cases.

## D6. Caller identity and scope

**Status:** accepted 2026-11-29.

**Paseo:** password with bcrypt, local credential file, nine permission scopes, principals, pairing invitations, Hub authority, Host allowlist and CORS.

**Proposal:** no users and no roles. Anyone who can reach the cluster (D11) with a valid token has full access; people sharing a cluster trust each other. Tokens exist so each caller can be identified and revoked.

- **Client tokens** (phone, CLI, browser): full access to every host in the cluster. One per device, named (`jakie's phone`), revocable on its own. An open ET session survives removing an SSH key, so revoking the token is what cuts a lost device off.
- **Agent tokens** identify the caller on MCP requests. Workspace scope includes the agent's own workspace, workspaces it created and those containing its descendants across hosts. Any agent may list every workspace and agent, create workspaces in any project, start agents in any workspace, and read, prompt and steer any other agent across hosts, and add any agent to a thread. Only descendants can be cancelled, renamed, archived or deleted, except that an agent may archive itself and stop an agent the user asked it to stop. An agent answers another agent's permission requests only when the user has granted it that agent (`permission.grant.create`), and the grant ends with the granted agent's session. These checks guard against mistakes because the agent still runs as the same OS user.
- **Cluster peers** authenticate as `Caller::Peer` on host links (D11). Forwarded agent calls retain the original agent's scope.
- **Loopback still needs a token.** Every local process and every browser page can reach `127.0.0.1`. The daemon also rejects foreign `Origin` headers (DNS rebinding).
- **Getting a token:** the CLI reads a 0600 file. **Built:** the CLI gets a token from the running daemon through a one-use bootstrap token and caches it in `cli-token` (0600); `paseo pair` prints a token as a QR code for the app. The phone issues its own over the SSH session it already uses to start ET (`paseo token issue --name …`). The browser UI uses a one-time URL code exchanged for a cookie.
- Prompts, answers and cancels record the caller's token name, so a shared cluster shows who sent what.
- `paseo token list|issue|revoke`. No expiry, no passwords, no pairing.

**Open:** if ET can forward to a Unix socket, the OS permission check could replace client tokens on that path. Check `et-tunnel-sdk`. **Built:** local callers already skip the token: the daemon also listens on `$PASEO_RS_HOME/paseo.sock` (mode 0600), and the CLI uses it when present. ET still forwards to TCP and needs a token.

**Why:** most of Paseo's permission machinery exists for the relay, the Hub and per-user scopes, which this design does not have.

## D7. One binary with separate owners for live sessions

**Status:** accepted 2026-11-29. The v1 proposal ran a single foreground daemon under systemd or launchd and required every host to upgrade together.

**Paseo:** a supervisor manages a worker, and a detached terminal worker owns PTYs.

**Built:** The same binary can run as the host daemon, PTY holder or agent session holder. Keep the process that owns a live connection alive across a host daemon replacement. SQLite can recover records after a restart but cannot restore an open PTY or a provider's in-flight request.

- **Terminals.** The PTY holder owns the shell and retained output. The daemon reconnects by byte offset. Versioned sockets let old holders serve their existing terminals while a new holder accepts new ones.
- **Agents.** In a home marked and enabled for the [agent session holder](../docs/agent-session-holder.md), the holder owns the runtime in D4. The host daemon owns client access, authorization, workspaces and cluster routing. Unmarked homes run agents in the daemon process until an upgrade transfers ownership. Once marked, the home refuses startup with the holder disabled.
- **Upgrades.** Compatible builds can coexist in a cluster while hosts upgrade one at a time. During a [daemon upgrade](../docs/rs-deploy.md), the old daemon stays available to take back control if the candidate fails its trial.

**Cost:** A replacement must check compatibility with the processes it inherits. Reconnecting two runtimes to the same agent would give both authority to answer approvals and advance its queue.

## D8. Project hooks, API clients and Rust plugins

**Status:** accepted 2026-11-29. No plugin runtime in v1; plugins come in a later version (see Later versions).

**Paseo:** an in-house plugin runtime: esbuild compilation, one Node child per plugin, about 40 IPC message types, hook points, client UI bundles, registries, managed git and npm installs (9.3k LOC).

**Proposal:** no plugin runtime in v1. Two extension points cover most of it:

- **Agent tools:** configure extra MCP servers per project; the daemon passes them to agents.
- **Automation:** any program can connect as a client (D1/D2) or run CLI commands.

**Built:** Project shell hooks live in [`.paseo/config.toml`](README.md#lifecycle-hooks) and follow project trust (D9). For contributions such as quota sources and providers, the daemon also supports [Rust plugins](PLUGINS-SPEC.md). Built-ins compile into the daemon. External binaries use a separate newline-delimited JSON-RPC protocol over stdio so a crash stays in the child process and the daemon needs no stable Rust library ABI. See [plugin configuration](README.md#plugins).

## D9. Project config in the repo, TOML

**Status:** accepted 2026-11-29.

**Paseo:** `paseo.json` with mtime+size revision checks and a daemon RPC to edit it.

**Proposal:** Keep shared project settings in the repository and machine-specific overrides on the host.

**Built:** The daemon reads `.paseo/config.toml` on each use. The shared project settings editor reads and writes the repo file through [revision-checked calls](API.md). Host overrides stay out of the editor so saving settings cannot copy local secrets into the repo. Each checkout follows its own revision of the file. Put local paths, ports and secrets in the host's `[projects."<path>"]` table. Host values win when the two files overlap.

- [Project trust](README.md#trust) belongs to a directory on a host. A clone carries the commands but no approval to run them. Changing setup, teardown, scripts, MCP servers or hooks invalidates the approval for those sections together. Host overrides remain trusted.
- [Build pool recipes](../docs/rs-ci.md#concurrent-builds) still live under `buildPool` in `paseo.json`. Configure them separately from daemon project scripts.

## D10. Reuse the Paseo app's UI behind a new data layer

**Current implementation.** The [V2 implementation](V2-SPEC.md#v4-app-stages-2-and-3-generated-client-types)
kept a [TypeScript client](app-adapter/README.md) inside the RS app. It connects directly to the
Rust daemon. The [interface inventory](app-adapter/INVENTORY.md) records where that client
translates calls, combines results or makes extra requests.

**Target.** Implement shared operations in Rust so the app can use the upstream TS/TSX path
directly. Follow the [daemon ground rules](DAEMON-SPEC.md#ground-rules). Keep the RS transport
and generate typed bindings from the daemon's schemas where practical. The client should
send requests, manage the connection and deliver results. Keep feature decisions in the daemon.

- **Commands.** Start from the inputs, results and errors the shared caller expects. When they
  differ from the RS API, change the Rust handler or add a compatible operation. Preserve existing
  callers during rollout. For example, let Rust resolve a working directory and file path against
  its workspace registry. Fetching the workspace list in TypeScript for that lookup costs a round
  trip and can race a workspace move.
- **Live data.** Keep RS topic subscriptions in the app subscription store. Map snapshots and
  deltas to the shared view models. Preserve resume and ordering guarantees, such as terminal
  replay from the emulator's last byte offset. A matching snapshot alone cannot establish parity.
- **RS extensions.** Keep a separate component or `.rust.ts` / `.rust.tsx` module when the
  interaction or data lifecycle differs. For example, jj bookmarks and changes need their
  own actions, but Fetch, Push and Rebase can share Git's pending, success and retry feedback.

### Migration and acceptance

1. Start with file commands, editable project settings and marking attention read. Each normal
   operation takes one request. Large files can stream. Return the revision with each write and
   the current revision on a conflict. Keep the check and write together in the filesystem owner.
   Resolve paths and check workspace scope on the host. Apply a whole read selection in one
   transaction and leave prompts that require action pending.
2. Follow the [Phase 2 tasks](app-adapter/INVENTORY.md#phase-2-tasks) for project cloning
   and terminal commands. Keep RS-only choices explicit.
3. Review live subscriptions separately. Exercise initial load, deltas, disconnect, resume,
   deletion and out-of-order delivery before retiring a separate store or screen.
   Extend the shared [host update flow](app-adapter/INVENTORY.md#39-host-update-notifications)
   to cover upgrades started on another cluster member.
4. Follow the [Phase 4 tasks](app-adapter/INVENTORY.md#phase-4-tasks) to verify shared
   behavior on live providers and devices, then keep regressions covered during upstream sync.

Track each shared caller, native method, capability and remaining difference in the [interface inventory](app-adapter/INVENTORY.md#native-commands).
Use generated request and result types. Test the handler and the shared app path, including
rejection, retry and request count. Retire the duplicate implementation in the same change.
A Rust method that chains the old RPCs still leaves two implementations to maintain. Call the
owning service directly and keep a single decision about scope, state transitions and errors.
A missing capability should prompt a host update. Keep existing RS callers working during rollout.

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
  Keep commands typed (`AddMember`, `AddLink`, `IssueToken`, `Revoke`, …) and apply them deterministically. Publish a change to readers, watchers and neighbours only after the local transaction commits. Callers must handle `Unavailable` on a storage failure even with last-write-wins. A future consensus implementation can use the same error for loss of quorum and send consensus messages over the existing links.
  The switch is a product change as well as a code change: Raft accepts writes only while a majority of voters is reachable. With laptops that sleep, make always-on servers the voters and other hosts non-voting learners.
- **Each host owns its own data.** Agents, workspaces, terminals and timelines stay in the SQLite of the host that runs them (D3). IDs are qualified by host (`h_laptop/a_12`). Nothing is replicated. **Built:** IDs are host-local and each message names its `host`; only agent references (`parent`, `created_by`) use `<host>/<agent id>`.
- **Hosts link only where you say, and calls hop.** A link runs over the transports a client uses (ET, Tailscale, LAN), authenticated by per-host key pairs exchanged at join. Joining creates one link to the member you joined through; `paseo cluster link A B` adds more. **Built:** links authenticate with a replicated client token per host (`link:<host id>`), and `paseo cluster link <address>` links this host to another member. Links are last-write-wins entries, so `cluster unlink` removes one and `cluster link` adds it back; only member and token removals are tombstones. Floods go out in commit order, one batch at a time per link, and a full anti-entropy exchange runs when a link comes up and every 5 minutes. Configured links describe intent. Routing ranks live paths by measured latency within the hop limit. A local link needs an active connection, and both endpoints of a remote link must report each other. These reports travel separately from the replicated record so an outage leaves the configured link intact. A hop limit of eight bounds loops. A fast path through an intermediate host can beat a slow direct link.
- **Any member is an entry point.** The app connects to one reachable member per cluster and reaches the rest through it; it fails over to another member if that one drops. Every D1 call and subscription takes an optional `host`; the entry host forwards it along the path. The entry host routes but never aggregates. **Built:** the app adapter learns the members from `host.list`, rotates through them after 3 failed reconnects to the entry host, and moves back when a side probe reaches the entry host again (`app-adapter/README.md` "Failover").
- **Merging happens in the app.** The unified agent list and attention are the app subscribing to `agents` and `attention` on every host and merging. Resume stays per host (each host has its own `seq`), so D1 needs no vector clocks.
- **Delegation** is ordinary calls with `host` set: an agent on A calls `agent.create {host: "B", …}` over MCP. Its agent token's scope covers its children on any host.
- **Joining:** `paseo cluster create`, then `paseo cluster join <member address>` on the new host (over SSH/ET, which proves you control both). The app adds a cluster by connecting to any member. **Built:** `paseo cluster invite` on a member prints a one-time code (24 h), and `paseo cluster join <code>` uses it. `paseo cluster leave` has a neighbour remove this host and then forgets the cluster locally, so the host can create or join another cluster. Its id stays removed from the one it left.

**v1 scope:** the app connects to one cluster. No cluster list or switcher; adding hosts means joining them to that cluster. A host belongs to at most one cluster in any version. Supporting several clusters in the app later is a client change only. **Built (V10):** the app keeps a list of clusters and a switcher in the sidebar, with no daemon change.

**Built (V8, W10):** `workspace.move` transfers the jj stack `trunk()..@` over the cluster as a Git bundle. Working-copy changes and change IDs survive the move. Agents stay on the source by default. With `agents: "handoff"`, the source checks for active agents before bundling and hands off conversations after the workspace arrives.

**Why:** one list instead of two, no authority intersection, no data replication, and hosts behind NAT or a bastion are reachable through any host that can reach them. A host that is down only hides its own agents.

**Cost:** the daemon needs a client for its own protocol to forward calls (shared with the CLI). The app's host list is replaced by the one cluster's member list.

## Later versions

These v1 decisions left room for later work. V numbers refer to the v2 spec and W numbers to the v3 spec.

| Item                                           | Seam kept in v1                                            | Source              | Outcome                         |
| ---------------------------------------------- | ---------------------------------------------------------- | ------------------- | ------------------------------- |
| Steering, file rewind, background-task control | Agent capabilities; methods reserved, return `unsupported` | D4                  | V9, V3 and W6 (see D4)          |
| Fork and handoff, shared threads (priority P1) | Daemon-owned timeline                                      | D3, spec 2.20, 2.21 | V1, V2                          |
| Moving a workspace between hosts               | Host-qualified IDs                                         | D11                 | V8                              |
| Consensus (Raft) for the cluster record        | `ClusterLog` trait                                         | D11                 | Still deferred                  |
| Several clusters in the app                    | Cluster ID on every host                                   | D11                 | V10                             |
| `pty-holder` (terminals survive restart)       | Terminal output addressed by byte offset                   | D7                  | V6                              |
| Plugins                                        | Everything is reachable through the D2 API                 | D8                  | V11 hooks and Rust plugins (D8) |

## What stays as Paseo has it

These are already sound; borrow them as they are:

- Timeline coalescing window and paced reveal (`docs/agent-stream-performance.md`).
- Terminal output coalescing, backpressure by switching to a snapshot, size ownership (`claim`/`update`).
- Version control through a CLI. **Built:** RS uses jj (D5).
- Forges through `gh`/`glab`/`tea`.
- Schedule semantics: skip missed slots, no overlap, run output capture.
- Service proxy hostname rules and health checks.

  **Built:** schedules and the service proxy are dropped (DAEMON-SPEC selection sheet). Forges came in v2 as GitHub through `gh` only (V7); GitLab and Gitea stay dropped.

- Managed process records with identity checks before killing.
- The push notification plan (suppress if focused, else in-app, else push). **Built:** ntfy posts unless a client watches the agent or terminal; there is no in-app step (README "Notifications").

## Effect on the spec

| Spec item              | With this design                                      |
| ---------------------- | ----------------------------------------------------- |
| 0.2 Transport          | D1 protocol, loopback + ET                            |
| 0.3 Auth               | D6                                                    |
| 0.5 Persistence        | D3 SQLite                                             |
| 2.1–2.5 Agents         | D3 timeline storage, D4 provider transports           |
| 2.6–2.11 Providers     | D4 provider transports                                |
| 2.12 MCP server        | Generated from D2                                     |
| 3.1–3.4 Workspaces     | D5                                                    |
| 4.2 Terminal worker    | D7 `pty-holder`                                       |
| 7.4 Plugins, 7.6 Usage | D8 hooks and Rust plugins                             |
| 6.3 Connected hosts    | Replaced by D11 clusters (required)                   |
| 6.4 Hub                | Not in this design                                    |
| Client                 | D10: shared app, Rust operations and RS topic store   |
| Windows desktop        | Not in v1: the daemon builds for Linux and macOS only |

Rough size of a v1 built this way (agents over ACP, workspaces, git, diffs, files, terminals, schedules, push, ET): 20–30k lines of Rust, against ~110k lines of TypeScript for the comparable Paseo preset.
