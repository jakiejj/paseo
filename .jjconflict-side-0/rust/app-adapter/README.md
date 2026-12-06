# app-adapter

A drop-in `@getpaseo/client` that speaks the Rust daemon protocol (`rust/API.md`). It owns the
connection and maps the old client's calls, so the app's code written against the TypeScript daemon
keeps working. It holds no subscriptions: the app reads every topic through its own subscription
store (`packages/app/src/subscriptions`), which reaches the connection through `rustTopicSource()`
and parses with the types generated in `@paseo-rs/client` (`rust/client-ts`). App files ending in
`.rust.ts` are the Rust builds' side of a seam. `INVENTORY.md` lists the client calls the app makes
and what each one maps to.

The package is named `@getpaseo/client` and exports the same subpaths the app imports:

| Subpath                                        | File                         |
| ---------------------------------------------- | ---------------------------- |
| `.`                                            | `src/index.ts`               |
| `./internal/daemon-client`                     | `src/daemon-client.ts`       |
| `./internal/daemon-client-transport-types`     | `src/transport-types.ts`     |
| `./internal/daemon-client-websocket-transport` | `src/websocket-transport.ts` |
| `./internal/hosts`                             | `src/hosts.ts`               |

It imports `@getpaseo/protocol/*` types only, resolved from `packages/protocol/src`.

## Layout

| File                   | Owns                                                                                                                                                                                                                                           |
| ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/connection.ts`    | One socket: hello/welcome offering deflate (and zstd with a native decoder), calls with ids, subscriptions that resume with `from` and restart on `resync`, binary channel frames, uploads, the liveness probe, reconnect and cluster failover |
| `src/inflate.ts`       | Per-channel decoders, reset when a channel changes hands: raw deflate (`fflate`), and zstd once the app registers its native decoder                                                                                                           |
| `src/map.ts`           | Shape translation: Rust rows to old payloads                                                                                                                                                                                                   |
| `src/daemon-client.ts` | The `DaemonClient` surface, plus `rustTopicSource()` (raw `call` and `subscribe` on the connection) and `rustFileUpload()` for the app                                                                                                         |
| `src/absent.ts`        | Empty answers for left-out features the app reads without a feature gate (schedules, slash commands, forge (`no_remote`), plugins, usage)                                                                                                      |
| `src/unsupported.ts`   | Not-supported stubs for the rest of the old client's members                                                                                                                                                                                   |
| `src/old-client.ts`    | Types re-exported from the old client's generated declarations (`old-client-types/out`)                                                                                                                                                        |
| `src/wire.ts`          | The envelope and frame shapes the connection speaks                                                                                                                                                                                            |

## Point the app at the adapter

**Metro (native and web app).** `packages/app/metro.config.cjs` selects this adapter for
`APP_VARIANT=rust`; its `resolveRequest` maps `@getpaseo/client` and the subpaths above to this
directory and adds it to `watchFolders`. `PASEO_RS_ADAPTER_DIR` overrides the directory. Other app
variants use the TypeScript daemon client.

```bash
APP_VARIANT=rust EXPO_PUBLIC_LOCAL_DAEMON=localhost:<rust port> \
  npx expo start --web --port 8091   # from packages/app
```

Set `EXPO_PUBLIC_LOCAL_DAEMON`, or the app's startup probe hits `localhost:6767`. Connect with
**Direct connection**, host `localhost`, the daemon port, and the `psk_` token as the password. The
daemon's `allowed_origins` must list the Expo origin (`http://localhost:8091`).

**Workspace link.** Re-point the symlink npm created for the workspace:

```bash
ln -sfn ../../rust/app-adapter node_modules/@getpaseo/client
```

`npm install` puts the original link back.

**webpack / Vite** (Electron renderer or other bundlers): alias `@getpaseo/client` to this directory.
The `exports` map resolves the subpaths.

**TypeScript.** `app-typecheck/check.sh` typechecks `packages/app` with `@getpaseo/client` pointed at
this directory and prints only errors the old client does not also produce. Empty output means no
drift. The first run (or `--rebaseline`) builds `.baseline.txt` against `packages/client/src`; a run
takes about a minute.

The adapter's payload types come from the old client. `npm run gen:old-types` writes its declarations
to `old-client-types/out` (the 31 errors it prints are strictness noise in the old sources; it emits
anyway). `npm run typecheck` runs it first; the output is gitignored.

## Run against a local Rust daemon

The Rust daemon keeps its state in `~/.paseo-rs` (override with `PASEO_RS_HOME`) and listens on
`127.0.0.1:7767` (`[server] listen` in `config.toml`). It does not touch `~/.paseo` or port 6767.

```bash
cd rust
export PASEO_RS_HOME=$(mktemp -d)
cargo run -p paseo-daemon -- daemon run           # or the built `paseo daemon run`
paseo token issue --name phone                    # prints a client token
```

In the app, add a direct host `ws://127.0.0.1:7767/ws` and put the token in the password field. The
adapter sends it as `?token=` and as an `Authorization: Bearer` header.

For the web app in a browser, run `paseo token issue --name browser --web`. It prints a one-time
login URL that trades the code for a cookie, and the browser sends that cookie on the WebSocket
upgrade, so you leave the password empty.

The desktop app passes `localCredential` instead: the adapter calls it before every connection
attempt, and a token it returns wins over the password. See "Desktop app (Paseo RS)" in
[../README.md](../README.md).

## Test

```bash
npm install                 # inside rust/app-adapter only
npm run typecheck           # generates old-client-types/out, then tsc
npm test
```

`test/fake-server.ts` is an in-process stand-in for the daemon's `/ws` endpoint on port 0. The tests
cover:

- calls
- auth failure
- collection subscriptions with deltas
- `from` resume after a dropped socket
- resync
- pending permissions, with the tool detail from the permission item
- `terminal.output` snapshots, binary output with byte-offset seqs, `from` resume, and input
- deflate: compressed control and terminal frames, and a reconnect after an undecodable frame
- dictation uploads ending with `END`
- routed cluster hosts
- diff refresh
- not-supported errors
- request timeouts, reconnect after a server close, the liveness probe
- failover to another cluster member and back to the entry host
- providers, files, `script.start`, terminal capture, branches
- git actions and merges, file writes with `if_mtime`, staged and workspace uploads, download
  tokens, `fs.entry.*`, clone, session listing and import
- agent refresh, rename, delete, bulk close and history; `daemon.status` and diagnostics
- a 4003 (token revoked) close as an auth failure
- terminal size intents and the client id, and `resync` on `terminal.output`
- `notify.*`, `project.trust*`, and that released observers close every daemon subscription

### Smoke test against a real daemon

`test/real-daemon.smoke.test.ts` runs when these are set. Use a throwaway home and a random port,
never 6767:

```bash
export PASEO_RS_HOME=$(mktemp -d) PORT=$((20000 + RANDOM % 20000))
printf '[server]\nlisten = "127.0.0.1:%s"\n' $PORT > $PASEO_RS_HOME/config.toml
PASEO_RS_SMOKE_TOKEN=$(paseo token issue --name smoke | tail -1)
paseo daemon run &
PASEO_RS_SMOKE_URL=ws://127.0.0.1:$PORT/ws PASEO_RS_SMOKE_TOKEN=$PASEO_RS_SMOKE_TOKEN \
  PASEO_RS_SMOKE_REPO=/path/to/a/git/repo ./node_modules/.bin/vitest run test/real-daemon.smoke.test.ts
```

## Liveness

The daemon pings every 20s and drops a socket that moves no bytes for 45s; browsers answer those
pings without the page seeing them. So the adapter probes with `host.info` every 10s (15s timeout).
A probe with no answer closes the socket and reconnects; its round trip is
`getLastLivenessRttMs()`. Any close other than an auth failure or `version_mismatch` reconnects with
backoff, including the daemon's idle close and 4001 (no `hello` in 15s). `livenessHeartbeat: false`
turns the probe off. A call that times out rejects with `DaemonConnectionError` code
`DAEMON_REQUEST_TIMEOUT`, as the old client did. A close with 4003 (token revoked) is an auth
failure (`incorrect_password`) and does not reconnect.

## Failover

The configured URL is the entry host. When its welcome names a cluster, the adapter calls
`host.list` after every welcome and keeps the addresses of the other members that host reports as
reachable. After 3 failed reconnects to the entry host, attempts rotate through those members and
back to the entry host, with the same token: client tokens are replicated to every member (D6, D11).

On a member, messages without `host` still go to the entry host, routed through the member, so the
origin client keeps its identity (`server_info.serverId`) and its data while the entry host is
reachable from the member. Subscriptions start over with a fresh snapshot, since seqs are per host.
Every 30s the adapter dials the entry host on the side; when it answers with a welcome, the socket
moves back once no call is in flight. It waits up to 15s for calls to settle, then tries again on
the next probe, so a switch back drops no call. The `connected`
status carries `host` (the host on the socket) and `entryHost`; they differ while failed over.
`failover: false` on `Connection` turns this off.

## Known differences from the old daemon

- **The app reads agent timelines from its subscription store** (`packages/app/src/subscriptions/timeline.ts`, `packages/app/src/timeline/store-timeline-owner.rust.ts`). `observeTimeline` and `fetchAgentTimeline` are not supported, and no `agent_stream` is sent.
- **Permission cards take the daemon's tool `detail`** (the app's `packages/app/src/view-models/permission.ts`). A new pending permission's item, and the tool call it names, come from the agent's latest `agent.timeline.page`; one raised further back shows only its title and options. A permission uses its own `detail`, else the tool call's; items without `detail` (older daemons) map by ACP `kind`: `edit`, `read`, `execute`, `search` and `fetch` become typed details, other kinds `unknown`. A `plan` detail makes it a plan request (`kind: "plan"`, `input.plan`) so the app shows the plan card. Question permissions stay `kind: "tool"` and show their text through the `plain_text` detail.
- **Pending permissions come from `agent.permissions`**, which the app
  (`packages/app/src/runtime/directory-sync/rust-agent-extras.ts`) refetches when an agent becomes
  or stops being blocked. The adapter sends no `agent_permission_request`/`resolved` events, and
  its agent snapshots (`fetchAgent`, `fetchAgentHistory`) carry no permissions, options or modes.
  `respondToPermission` reads the row with `agent.permissions {id}`; question answers are keyed by
  the row's question `field`.
- **Lists return one page.** Every `fetch*` returns the whole list with `hasMore: false`.
  `fetchAgentHistory` is `agent.list` (archived included) with `workspace.list` and `project.list`,
  filtered by `search` locally.
- **Agent labels are dropped.** `updateAgent` only renames (`agent.rename`). `refreshAgent`
  unarchives an archived agent and does nothing to a live one.
- **A worktree with no upstream compares against the workspace's `base`** (the ref it branched
  from, recorded by `workspace.create`). Workspaces without one fall back to `main`.
- **The app reads agents and attention from its subscription store** (`packages/app/src/runtime/directory-sync/agent-feed.rust.ts`), through `rustTopicSource()`. `observeAgents`, `fetchAgents` and `clearAgentAttention` are not supported, and no `agent_update` or `agent_attention_required` is sent; the Rust daemon sends its own push notifications. The app's `rust-agent-extras.ts` reads what the topics lack with calls: pending permissions, the prompt time, provider modes and session options. The adapter holds no topic subscriptions for agents; `rustTopicSource().onCalled` tells the app about each successful call, so it refetches options after `agent.set_option`.
- **`observeEvents` ignores its filter.** It delivers every adapter event, and the app's handlers filter by `type`.
- **Most `server_info.features` flags are off**, so the app hides the features they gate.
  `refreshServerInfo` in `src/daemon-client.ts` lists the ones that are on, each with the RPC behind it.
- **The provider snapshot is always expanded** (no `snapshotHash`), so the app keeps no body cache.
  `provider.list` is fetched once per client; `refreshProvidersSnapshot` fetches it again.
- **Path suggestions are the app's** (`packages/app/src/host-files/directory-suggestions.rust.ts`).
  With a `cwd` they are files only (`file.search`); without one, directories (`fs.suggest`).
  `getDirectorySuggestions` is not supported.
- **Creation progress is two snapshots.** `createWorkspace` sends `workspace_ready` then `completed`
  (or `failed`) through `onEvent`; the app navigates on the first one that carries the workspace.
  `createAgent` sends one `completed`.
- **The app reads terminals from its subscription store and `terminal.output` itself.** The list is
  the `terminals`, `workspaces` and `attention` topics (`packages/app/src/terminal/directory.rust.ts`);
  the pane's stream subscribes to `terminal.output` through `rustTopicSource()`
  (`packages/app/src/terminal/runtime/terminal-stream-controller.rust.ts`). `observeTerminals`,
  `listTerminals`, `observeTerminal` and `subscribeTerminal` are not supported.
- **The app sends terminal commands itself** (`packages/app/src/terminal/commands.rust.ts`):
  `terminal.create`, `terminal.input`, `terminal.resize` (with `intent` and one client id per app
  run), `terminal.remove` and `terminal.rename`. `createTerminal`, `sendTerminalInput`,
  `killTerminal`, `renameTerminal` and `captureTerminal` are not supported.
- **`terminal.output` resumes by byte offset.** Its seq counts output bytes: the connection adds each
  binary payload's inflated length, so a reconnect resubscribes with `from` and gets only the missing
  bytes while the daemon still keeps them. The pane keeps the offset with its emulator and passes it
  as `from` when it attaches again; otherwise a fresh snapshot replays the screen. Restore is always
  that snapshot (`terminal-restore-modes` is on); the size claim arrives as `terminal.resize`.
- **The app reads scripts and hosts itself.** Script status is `script.list` joined with the store's
  `terminals` topic (`packages/app/src/runtime/directory-sync/script-status-source.rust.ts`); a script
  is `running` while it has a terminal and has no ports, health or proxy URLs. The host directory is
  the `hosts` topic (`packages/app/src/runtime/host-discovery.rust.ts`), and untrusted projects are
  `project_untrusted` items of the store's `attention` topic
  (`packages/app/src/rust-host/use-untrusted-projects.ts`). `listWorkspaceScripts`,
  `startWorkspaceScriptWithStatus`, `stopWorkspaceScript` and `observeHosts` are not supported, and no
  `script_status_update` is sent. `startWorkspaceScript` is `script.start`.
- **Terminal activity comes from shell integration** (mapped in `packages/app/src/view-models/terminal.ts`). `Terminal.activity` `running` is `working`,
  `needs_input` is `attention`/`needs_input`; at a prompt, `terminal_waiting` attention shows as
  `attention`/`finished`. Without integration (no `activity`) only that attention shows. The old
  model has no exit code, so `last_exit_code` is not shown.
- **Branch suggestions** list a branch once whether it is local, remote or both.
- **Merge into base runs in the base's workspace.** `git.merge` merges into the workspace it is
  given, so `checkoutMerge` needs a workspace of the same project with the base checked out. Squash
  merges are refused.
- **Workspace files are the app's** (`packages/app/src/host-files`, `fs.file` in the subscription
  store). The adapter keeps only the upload channel, as `rustFileUpload()` for writes past 5 MiB.
- **Attachments are staged by the daemon.** The app (`packages/app/src/attachments/upload.rust.ts`)
  sends `file.upload` without a workspace through `rustFileUpload()`; the attachment's `path` is the
  absolute path `file.upload.finish` returns. `uploadFile` is not supported.
- **Session import lists Claude Code and Codex sessions** (`agent.sessions.list`). Without a
  `cwd` the adapter lists every workspace directory; `query` and `since` filter locally.
- **Diagnostics are `daemon.status`.** `getDaemonStatus` and `collectDiagnostics` read it;
  `daemonDiagnostics` is on, `daemonStatusRpc` (pairing) stays off.
- **Push notifications are the daemon's** (`notify.*`, ntfy). `registerPushToken` and
  `unregisterPushToken` do nothing. `getNotifyConfig`, `setNotifyConfig` and
  `getNotifySubscribeUrl` wrap `notify.*` for `rust-host/ntfy-section.tsx`.
- **The Groq key is per host** (`groq.key.*`). `getGroqKeyStatus` and `setGroqKey` wrap it; a key
  in config.toml answers `conflict`. `setGroqKey` re-reads `host.info` so the app's dictation
  availability follows the key.
- **Killing a terminal removes it** (`terminal.remove`). `terminal.kill` keeps the exited
  terminal listed, and the old kill dropped it.
- **The project config is `.paseo/config.toml`, read and written by the app**
  (`packages/app/src/project-config/operations.rust.ts`, TOML mapping in `toml.ts`). It maps worktree
  setup/teardown and scripts to the app's `paseo.json` shape over `file.read` and `file.write`
  (`if_mtime` = the revision); other TOML sections are kept. Script `type` and `port` are dropped.
  `readProjectConfig` and `writeProjectConfig` are not supported.
- **Host settings are fixed.** `getDaemonConfig` builds the old config from `provider.list`: every
  listed provider is enabled, MCP tools always reach agents, and relay, browser tools, plugins,
  usage, terminal agent hooks and auto-archive are off. `resume_on_startup` and `idle_stop_secs`
  are left out (the daemon does not report them), so the app shows its defaults. Terminal profiles
  are the app's defaults for the providers `provider.list` reports available, so the menu does not
  offer CLIs that are not installed.
  `patchDaemonConfig` accepts only `mcp` (a no-op) and answers the same config; anything else is
  unsupported.
- **The app reads workspaces, projects and checkout status from its subscription store.** The
  workspace directory is the `workspaces`, `projects`, `agents`, `attention`, `terminals` and
  `workspace.setups` topics (`packages/app/src/runtime/directory-sync/workspace-feed.rust.ts`,
  mapped by `packages/app/src/view-models/workspace.ts`); a mounted checkout status is the
  workspace's `git.status` topic (`packages/app/src/git/use-status-query.rust.ts`, mapped by
  `packages/app/src/view-models/git-status.ts`). `observeWorkspaces` and `fetchWorkspaces` are
  not supported, and no `workspace_update` is sent. One-shot status reads
  (`packages/app/src/git/checkout-status-read.rust.ts`) and the diff
  (`packages/app/src/git/checkout-diff-observation.rust.ts`, `git.diff` again on each `git.status`
  delta) are the app's too; `getCheckoutStatus` and `observeDiff` are not supported. Cloning
  follows the `clone` topic from the app (`packages/app/src/hooks/clone-project.rust.ts`), so
  `cloneGithubProject` is not supported.
- **Worktree setup** is the daemon's per-command run. The app's workspace feed fills each
  workspace's `setupStatus` from `workspace.setups` (`succeeded` → `completed`); the setup panel
  holds the `workspace.setup` topic itself (`packages/app/src/panels/use-workspace-setup-snapshot.rust.ts`,
  mapped by `packages/app/src/view-models/workspace-setup.ts`), leaving out commands that have not
  started. `observeWorkspaceSetup` and `fetchWorkspaceSetupStatus` are not supported. `runWorkspaceSetup` answers a refusal (`conflict`, `forbidden`) as
  `{started: false, error}`. The daemon never reports `blocked`.
- **Stashes are newest-only.** `stashSave` is `git.stash.save` with the old
  `paseo-auto-stash: <branch>` message. The daemon has no stash list, so `stashList` answers empty
  and `stashPop` restores only index 0 (`git.stash.pop`); a conflict rejects with
  `MERGE_CONFLICT` naming the conflicted files.
- **Commits come from `git.log`.** `listCheckoutCommits` lists the workspace's own commits
  (`since_base`) and then up to 10 base commits, with each commit's files from `git.commit.diff`
  (cached, 50 commits). `isOnRemote` is approximate: when the branch tracks an upstream, the first
  `ahead` commits are unpushed; otherwise the workspace's own commits are. `getCommitFileDiff`
  reads the same cache.
- **Ahead/behind is against the base.** `git.status`'s `base` fills `aheadBehind`; the upstream
  counts fill `aheadOfOrigin`/`behindOfOrigin`, and `upstream_gone` makes `upstreamState: "gone"`.
- **The base branch** is `workspace.set_base`, with `refs/heads/` or `refs/remotes/` stripped. The
  picker's `refMode: "exact"` suggestions list local names and remote refs (`origin/main`) apart.
- **Project trust** wraps `project.trust.status` and `project.trust`. `trustProject` needs the
  `hash` the user reviewed. A status read that says trusted clears the project's leftover
  `project_untrusted` attention, so the trust callout goes away.
- **The workspace status counts terminals.** A running command is `running`, a prompt is
  `needs_input`, and `terminal_waiting` is `attention`. `project_untrusted` does not light the row.
- **Mark as read clears finished, error and terminal-waiting attention.** Pending permissions and
  `project_untrusted` stay.
- **Agent options are the session's ACP select options** (`agent.options.list`, fetched by the app
  once an agent has `set_option`, and again after each set). Mode, model and thinking (`thought_level`) options are left to their
  own pickers; the rest become select `controls`, with `current` as `options`. The agent's
  `thinkingOptionId` is the `thought_level` option's `current`. `setAgentOptions` and
  `setAgentThinkingOption` call `agent.set_option`; ACP has no reset, so `null` is unsupported.
- **Models carry their thinking levels.** `provider.list`'s `Choice` fields (`description`,
  `is_default`, `thinking_options`, `default_thinking_option_id`) fill the model and mode pickers.
  codex-acp lists one model per effort (`gpt-5[high]`); the adapter shows one model with the
  efforts as thinking levels, splits an agent's model into `model` and `thinkingOptionId`, and
  joins them again for `agent.create`, `agent.set_model` and `setAgentThinkingOption`.
- **The model `default` is shown as no model**, so the app labels it "Default".
- **Closing a client ends its subscriptions**, also a cluster member's on the origin's socket.
