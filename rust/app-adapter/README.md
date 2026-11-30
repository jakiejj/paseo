# app-adapter

A drop-in `@getpaseo/client` that speaks the Rust daemon protocol (`rust/API.md`). It lets the existing
Paseo app run against a Rust daemon without changing app source. `INVENTORY.md` lists the client
calls the app makes and what each one maps to.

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

| File                   | Owns                                                                                                                                                                                                          |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/connection.ts`    | One socket: hello/welcome offering deflate, calls with ids, subscriptions that resume with `from` and restart on `resync`, binary channel frames, uploads, the liveness probe, reconnect and cluster failover |
| `src/inflate.ts`       | Per-channel raw deflate decoders (`fflate`), reset when a channel changes hands                                                                                                                               |
| `src/mirror.ts`        | A refcounted local copy of one collection topic, shared by every old `observe*` call that reads it                                                                                                            |
| `src/timeline.ts`      | Projects the Rust timeline (items growing in place) onto the old seq'd `agent_stream` rows                                                                                                                    |
| `src/map.ts`           | Shape translation: Rust rows to old payloads                                                                                                                                                                  |
| `src/daemon-client.ts` | The `DaemonClient` surface                                                                                                                                                                                    |
| `src/absent.ts`        | Empty answers for left-out features the app reads without a feature gate (schedules, slash commands, forge (`no_remote`), plugins, usage)                                                                     |
| `src/unsupported.ts`   | Not-supported stubs for the rest of the old client's members                                                                                                                                                  |
| `src/old-client.ts`    | Types re-exported from the old client's generated declarations (`old-client-types/out`)                                                                                                                       |

## Point the app at the adapter

**Metro (native and web app).** `packages/app/metro.config.cjs` has an opt-in hook: with
`PASEO_RS_ADAPTER=1` its `resolveRequest` maps `@getpaseo/client` and the subpaths above to this
directory and adds it to `watchFolders`. `PASEO_RS_ADAPTER_DIR` overrides the directory. Unset, the
config is unchanged.

```bash
PASEO_RS_ADAPTER=1 EXPO_PUBLIC_LOCAL_DAEMON=localhost:<rust port> \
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
- timeline suffix projection and permissions
- terminal replay plus binary output and input
- deflate: compressed control and terminal frames, and a reconnect after an undecodable frame
- dictation uploads ending with `END`
- routed cluster hosts
- diff refresh
- not-supported errors
- request timeouts, reconnect after a server close, the liveness probe
- failover to another cluster member and back to the entry host
- providers, files, scripts and `script_status_update`, terminal activity and capture, branches
- git actions and merges, file writes with `if_mtime`, staged and workspace uploads, download
  tokens, `fs.entry.*`, clone, session listing and import
- agent refresh, rename, delete, bulk close and history; `daemon.status` and diagnostics
- a 4003 (token revoked) close as an auth failure
- timeline paging with `agent.timeline.page`, resume with `since_rev`, and `append` deltas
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

- **Timeline seqs and epochs are made up per client.** The Rust timeline is a collection, so the
  adapter numbers rows itself. A new client gets a new epoch, and the app refetches the tail. The
  first open loads the newest 200 items with `agent.timeline.page`, then subscribes with
  `since_rev`; scrolling up pages older items in below the first seq. An `append` delta that does
  not fit the text held for its item resubscribes with `since_rev`.
- **Timeline times are start times.** Items carry only `created_at`. Live text chunks are stamped
  with it plus the local time since the item appeared, and `turn_end` stretches the turn's last
  row to its own time, so the app's "Worked for" covers the whole turn.
- **Tool calls take the daemon's `detail`.** It is the app's `ToolCallDetail` with snake_case
  keys; the adapter camelCases the top-level keys and each `questions[]` entry's keys. `name` is
  `tool_name` when set, and a failed call's `error` is `{ message }`. Items without `detail` (older
  daemons) map by ACP `kind`: `edit`, `read`, `execute`, `search` and `fetch` become typed
  details, other kinds `unknown`. A permission uses its own `detail`, else the tool call it names;
  a `plan` detail makes it a plan request (`kind: "plan"`, `input.plan`) so the app shows the plan
  card. Question permissions stay `kind: "tool"` and show their text through the `plain_text`
  detail.
- **Pending permissions come from `agent.permissions`**, refetched when an agent becomes or stops
  being blocked and when a permission item changes.
- **Lists return one page.** Every `fetch*` returns the whole list with `hasMore: false`.
  `fetchAgentHistory` is the `agents` topic, archived included, filtered by `search` locally.
- **Agent labels are dropped.** `updateAgent` only renames (`agent.rename`). `refreshAgent`
  unarchives an archived agent and does nothing to a live one.
- **A worktree with no upstream compares against the workspace's `base`** (the ref it branched
  from, recorded by `workspace.create`). Workspaces without one fall back to `main`.
- **`agent_attention_required` has `shouldNotify: false`.** The Rust daemon sends its own push notifications.
- **`observeEvents` ignores its filter.** It delivers every adapter event, and the app's handlers filter by `type`.
- **Most `server_info.features` flags are off**, so the app hides the features they gate.
  `refreshServerInfo` in `src/daemon-client.ts` lists the ones that are on, each with the RPC behind it.
- **The provider snapshot is always expanded** (no `snapshotHash`), so the app keeps no body cache.
  `provider.list` is fetched once per client; `refreshProvidersSnapshot` fetches it again.
- **`getDirectorySuggestions` with a `cwd` returns files only** (`file.search`); without one it
  returns directories (`fs.suggest`).
- **Creation progress is two snapshots.** `createWorkspace` sends `workspace_ready` then `completed`
  (or `failed`) through `onEvent`; the app navigates on the first one that carries the workspace.
  `createAgent` sends one `completed`.
- **Terminal restore is always the visible snapshot.** `terminal-restore-modes` is on, and
  `observeTerminal` ignores `restore`; the app's size claim arrives as `terminal.resize`.
- **Scripts have no ports, health or proxy URLs.** A script is `running` while it has a terminal.
  `script_status_update` is derived from the `terminals` topic, only while an `observeEvents` feed is open.
- **Terminal activity comes from shell integration.** `Terminal.activity` `running` is `working`,
  `needs_input` is `attention`/`needs_input`; at a prompt, `terminal_waiting` attention shows as
  `attention`/`finished`. Without integration (no `activity`) only that attention shows. The old
  model has no exit code, so `last_exit_code` is not shown.
- **Branch suggestions** list a branch once whether it is local, remote or both.
- **Merge into base runs in the base's workspace.** `git.merge` merges into the workspace it is
  given, so `checkoutMerge` needs a workspace of the same project with the base checked out. Squash
  merges are refused.
- **Download tokens are the daemon's** (`file.download_token`, single use, 5 minutes). The app
  fetches `/api/files/download?token=…` from a direct host; hosts without one read the file over
  the socket (`file.read`, then 4 MiB `file.download` chunks).
- **Attachments are staged by the daemon.** `uploadFile` calls `file.upload` without a workspace;
  the attachment's `path` is the absolute path `file.upload.finish` returns.
- **Write conflicts are the daemon's.** `writeFile` sends `if_mtime`; a `conflict` answer becomes
  the old `conflict` result with the file's current version, or `missing`.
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
- **The project config is `.paseo/config.toml`.** `readProjectConfig` and `writeProjectConfig`
  map its worktree setup/teardown and scripts to the app's `paseo.json` shape over `file.read` and
  `file.write` (`if_mtime` = the revision); other TOML sections are kept. Script `type` and `port`
  are dropped.
- **Host settings are fixed.** `getDaemonConfig` builds the old config from `provider.list`: every
  listed provider is enabled, MCP tools always reach agents, and relay, browser tools, plugins,
  usage, terminal agent hooks and auto-archive are off. `resume_on_startup` and `idle_stop_secs`
  are left out (the daemon does not report them), so the app shows its defaults. Terminal profiles
  are the app's defaults for the providers `provider.list` reports available, so the menu does not
  offer CLIs that are not installed.
  `patchDaemonConfig` accepts only `mcp` (a no-op) and answers the same config; anything else is
  unsupported.
- **Worktree setup** is the daemon's per-command run. `workspace.setups` fills each workspace's
  `setupStatus` (`succeeded` → `completed`); `observeWorkspaceSetup` maps the `workspace.setup`
  topic to the panel's snapshot and `workspace_setup_progress` updates, leaving out commands that
  have not started. `runWorkspaceSetup` answers a refusal (`conflict`, `forbidden`) as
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
- **Agent options are the session's ACP select options** (`agent.options.list`, fetched once an
  agent has `set_option`). Mode, model and thinking (`thought_level`) options are left to their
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
