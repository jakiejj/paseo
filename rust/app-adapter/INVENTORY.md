# How the app talks to the daemon (v1 KEEP features)

The app never opens a socket itself. All daemon traffic goes through one `DaemonClient` per host,
from `@getpaseo/client/internal/daemon-client`. That is the seam this package replaces. 145 files in
`packages/app/src` import from `@getpaseo/client*`, but nearly all of them import types. The calls
below are what the core loop needs.

Paths are relative to `packages/app/src`.

## Imports

| Specifier                                                     | Files | Used for                                                                                |
| ------------------------------------------------------------- | ----- | --------------------------------------------------------------------------------------- |
| `@getpaseo/client/internal/daemon-client`                     | 133   | `DaemonClient`, its config, errors, and payload types                                   |
| `@getpaseo/client`                                            | 19    | `OwnedSubscription`, `SubscriptionObserver`, `DiffState`, `DiffEntry`, `createPaseoApi` |
| `@getpaseo/client/internal/daemon-client-transport-types`     | 2     | `WebSocketFactory`                                                                      |
| `@getpaseo/client/internal/daemon-client-websocket-transport` | 2     | `defaultWebSocketFactory`, `nativeWebSocketFactory`                                     |
| `@getpaseo/client/internal/hosts`                             | 1     | `createHostChannelTransport` (connected hosts routed through an origin)                 |

## Connection and hosts

| What                                                                                                 | Where                                           | Adapter                                                                                  |
| ---------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ---------------------------------------------------------------------------------------- |
| Build a client per saved host (direct, relay, desktop socket)                                        | `runtime/host-runtime.ts:605-650`               | `new DaemonClient({url, password, ...})`. The password carries the Rust client token     |
| Routed hosts (`createHostChannelTransport(origin, serverId, ...)`)                                   | `runtime/host-runtime.ts:608, 667-680`          | Shares the origin socket and sets `host` on every call and `sub`                         |
| Host directory                                                                                       | `runtime/host-runtime.ts:2780` (`observeHosts`) | `hosts` topic; without it (no cluster crate, which also owns `host.list`) only this host |
| `connect`, `subscribeConnectionStatus`, `getLastServerInfoMessage`, `lastError`, `authFailureReason` | `runtime/host-runtime.ts`                       | `hello`/`welcome`, then `host.info` mapped to `server_info`                              |

## Workspaces and agents lists

| What                                             | Where                                                                               | Adapter                                                                                                                      |
| ------------------------------------------------ | ----------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `observeWorkspaces(query)` -> `workspace_update` | `runtime/directory-sync/index.ts:636-660`                                           | Local mirrors of the `workspaces`, `projects`, `agents`, `attention` and `terminals` topics; status counts terminal activity |
| `observeAgents(query)` -> `agent_update`         | `runtime/directory-sync/index.ts:728-770`                                           | `agents` topic; upsert/remove deltas become `agent_update`                                                                   |
| `createWorkspace`                                | `screens/new-workspace-screen.tsx:392`, `components/workspace-setup-dialog.tsx:107` | `project.open` or `workspace.create` (`idempotencyKey` as its `op` param), then `agent.create`                               |
| `addProject`, `emptyProjects`                    | `hooks/use-open-project.ts`, `add-project-flow/`                                    | `project.open`; projects with no workspace are listed as `emptyProjects`                                                     |

## Agent loop

| What                                                                      | Where                                                                                 | Adapter                                                                                                                                                               |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `observeTimeline(agentIds, {cursors})` -> `agent_stream`                  | `contexts/session-context.tsx:300`                                                    | `agent.timeline` topic projected to seq rows (`src/timeline.ts`); `cursors` ignored (`timelineFreshnessCheck` is not advertised, so the app sends none)               |
| `fetchAgentTimeline`                                                      | `hooks/use-agent-initialization.ts:40`, `screens/workspace/workspace-screen.tsx:2227` | Pages over the projected rows; older pages from `agent.timeline.page`                                                                                                 |
| `observeEvents([...])`: attention, permission request/resolved, status    | `contexts/session-context.tsx:378-460`                                                | Events generated by the adapter, sent to every feed                                                                                                                   |
| Prompt (`sendAgentMessage`)                                               | `composer/index.tsx:1620-1700`                                                        | `agent.prompt`                                                                                                                                                        |
| Cancel                                                                    | `contexts/session-context.tsx:641`                                                    | `agent.cancel`                                                                                                                                                        |
| Pending permissions (`pendingPermissions`, request/resolved events)       | agent snapshots, `contexts/session-context.tsx`                                       | `agent.permissions`, refetched on blocked-status and permission-item changes                                                                                          |
| Permissions (`respondToPermissionAndWait`)                                | `agent-stream/view.tsx:1566-1596`                                                     | `agent.permission.respond` with the matching ACP option id, then waits (up to the timeout) until `agent.permissions` drops it and `agent_permission_resolved` is sent |
| `setAgentOptions`, `setAgentThinkingOption`; agents' `controls`/`options` | `composer/agent-controls/index.tsx`                                                   | `agent.options.list` (non-mode/model/thinking options), `agent.set_option`; codex: `agent.set_model` `m[effort]`                                                      |
| `importAgent`, `fetchRecentProviderSessions`                              | `components/import-session-sheet.tsx`                                                 | `agent.import`; `agent.sessions.list` per directory                                                                                                                   |
| `refreshAgent`                                                            | `hooks/use-unarchive-agent.ts`, workspace screen                                      | `agent.unarchive` when archived, else `agent.get`                                                                                                                     |
| `updateAgent` (rename), `deleteAgent`                                     | tab menu, agent history                                                               | `agent.rename` (labels dropped), `agent.delete`                                                                                                                       |
| `closeItems`                                                              | `screens/workspace/workspace-bulk-close.ts`                                           | `agent.archive` and `terminal.remove` per id                                                                                                                          |
| `fetchAgentHistory`                                                       | `hooks/use-agent-history.ts`                                                          | `agents` topic, archived included, one page; `search` filtered locally                                                                                                |
| Attention clear                                                           | `hooks/use-agent-attention-clear.ts:41`                                               | `attention.clear` for finished, error and terminal-waiting items; permissions and `project_untrusted` stay                                                            |

## Terminals

| What                                                     | Where                                                                                                | Adapter                                                                                                                          |
| -------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `observeTerminals` -> `terminals_changed`                | `data/push-router.ts:407`, `plugins/client-state/terminals.ts:82`                                    | `terminals` topic filtered by workspace                                                                                          |
| `listTerminals`, `createTerminal`                        | `screens/workspace/terminals/use-workspace-terminals.ts:96`, `screens/new-workspace-screen.tsx:1485` | `terminal.list`, `terminal.create`                                                                                               |
| `killTerminal`                                           | tab close, `use-workspace-script-actions.ts:109`                                                     | `terminal.remove`                                                                                                                |
| `observeTerminal` (replay + output), `sendTerminalInput` | `terminal/runtime/terminal-stream-controller.ts:75-80`                                               | `terminal.output` binary topic (resubscribed on `resync`); `terminal.input`; `terminal.resize` with `intent` and a per-client id |
| Terminal `activity`                                      | terminal tabs                                                                                        | `Terminal.activity` (`running`, `needs_input`); `terminal_waiting` attention at an idle prompt shows as finished                 |
| `captureTerminal`                                        | MCP-style capture                                                                                    | `terminal.capture` with 10000 lines of scrollback, sliced with the old inclusive/negative range                                  |

## Git

| What                                                      | Where                             | Adapter                                                                                                       |
| --------------------------------------------------------- | --------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `observeDiff`                                             | `data/push-router.ts:359`         | `git.diff` (params from `diffParams`), run again on each `git.status` delta                                   |
| `getCheckoutStatus`                                       | `git/checkout-status-cache.ts:17` | `git.status`                                                                                                  |
| `checkoutCommit` / `checkoutPush` / `checkoutPull`        | git actions UI                    | `git.commit` / `git.push` / `git.pull`                                                                        |
| `listCheckoutCommits`, `getCommitFileDiff`                | commits list                      | `git.status` + `git.log` (own commits via `since_base`), `git.commit.diff` cached                             |
| `stashSave`, `stashPop`                                   | branch switcher                   | `git.stash.save`, `git.stash.pop` (newest stash only)                                                         |
| `renameTerminal`                                          | terminal tab rename               | `terminal.rename`                                                                                             |
| `createProjectDirectory`                                  | add project, new folder           | `project.create`                                                                                              |
| `checkoutSwitchBranch`, `getBranchSuggestions`            | branch picker                     | `git.checkout`; `git.branches` with `origin/` stripped and local and remote merged                            |
| `setWorkspaceBaseBranch` (gated on `workspaceBaseBranch`) | base branch picker                | `workspace.set_base`; the picker's exact-mode suggestions keep `origin/` refs apart                           |
| `checkoutMerge`, `checkoutMergeFromBase`                  | git actions UI                    | `git.merge` (into the base's workspace, or the base into this one); `strategy: "squash"` sends `squash: true` |
| `checkoutRefresh`, `checkoutDiscardChanges`               | git actions UI, diff rows         | `git.fetch`, `git.discard`                                                                                    |

## Providers, files and scripts

| What                                                                                                                                                                | Adapter                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `getProvidersSnapshot`, `refreshProvidersSnapshot`, `listProviderModels`, `listProviderModes`, `listAvailableProviders`; agents' `availableModes`                   | `provider.list`, cached per client                                                                                                                                                                                   |
| `listDirectory`, `readFile`                                                                                                                                         | `file.list`, `file.read` with the path made workspace-relative (relative to `cwd`, absolute, or `~`; the deepest workspace containing it; outside every workspace is `forbidden`); `file.download` chunks past 5 MiB |
| `observeFile`, `writeFile`, `createFileEntry`, `renameFileEntry`, `duplicateFileEntry`, `deleteFileEntry`                                                           | `fs.file` topic, `file.write` with `if_mtime` (`file.upload` past 5 MiB), `fs.entry.*`                                                                                                                               |
| `requestDownloadToken`                                                                                                                                              | `file.download_token`                                                                                                                                                                                                |
| `uploadFile` (composer and terminal attachments)                                                                                                                    | `file.upload` without a workspace, then `file.upload.finish`                                                                                                                                                         |
| `getDaemonStatus`, `collectDiagnostics`                                                                                                                             | `daemon.status`                                                                                                                                                                                                      |
| `addProject`, `removeProject`, `cloneGithubProject`                                                                                                                 | `project.open`, `project.remove`, `project.clone`                                                                                                                                                                    |
| `getAgentSkillsStatus` and the skill actions                                                                                                                        | `skill.list`, `skill.select`, `skill.uninstall`                                                                                                                                                                      |
| `getNotifyConfig`, `setNotifyConfig`, `getNotifySubscribeUrl` (`rust-host/ntfy-section.tsx`, gated on `features.ntfyNotifications`); `registerPushToken` is a no-op | `notify.config.get`, `notify.config.set`, `notify.subscribe_url`                                                                                                                                                     |
| `getGroqKeyStatus`, `setGroqKey` (`rust-host/daemon-section.tsx`); `setGroqKey` re-reads `host.info` and re-sends server_info                                       | `groq.key.status`, `groq.key.set`                                                                                                                                                                                    |
| `getProjectTrustStatus`, `trustProject(path, {hash})`, `observeUntrustedProjects` (`rust-host/project-trust-callout-source.tsx`, gated on `features.projectTrust`)  | `project.trust.status`, `project.trust` with the reviewed `hash` (required); a trusted status clears leftover `project_untrusted`; `project_untrusted` items from the `attention` collection                         |
| `readProjectConfig`, `writeProjectConfig` (`project-settings-screen.tsx`, `worktree-setup-callout-source.tsx`)                                                      | `.paseo/config.toml` through `file.read` / `file.write`                                                                                                                                                              |
| `getDaemonConfig` (`new-workspace-screen.tsx`, `workspace-header-menu.tsx`, `settings/host-page.tsx`, provider settings)                                            | `provider.list` (cached): each listed provider enabled, MCP on, usage on with the `usage` capability, the rest off                                                                                                   |
| `patchDaemonConfig` (`mcp.injectIntoAgents` only, onboarding)                                                                                                       | none: a no-op, agents always get the MCP tools                                                                                                                                                                       |
| `getDirectorySuggestions`                                                                                                                                           | `file.search` with a `cwd`, `fs.suggest` without                                                                                                                                                                     |
| `listWorkspaceScripts`, `startWorkspaceScript(WithStatus)`, `stopWorkspaceScript`; `script_status_update`                                                           | `script.list`, `script.start`, `script.stop`; status from the `terminals` topic                                                                                                                                      |
| `observeWorkspaceSetup`, `fetchWorkspaceSetupStatus`, `runWorkspaceSetup` (`panels/setup-panel.tsx`); a workspace's `setupStatus`                                   | `workspace.setup` topic, `workspace.setup.status`, `workspace.setup.run`; `setupStatus` from the `workspace.setups` topic                                                                                            |

## Plugins and usage

| What                                                                                            | Where                                                                                         | Adapter                                                                                                                                                                                                                                                            |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `listUsageReports(options, onReport)`; `features.usageSources` and the config's `usage.enabled` | `usage/queries.ts:96`, `usage/setting.ts`                                                     | `usage.list {force?, ids?, agent_id?}`. Each `usage.report` event on the call (`{id, event, data}`) goes to `onReport`, then the answer's `reports` are returned; snake_case keys become camelCase. Both flags only while `host.info` lists the `usage` capability |
| `listPlugins`                                                                                   | `plugins/plugin-list.ts` (gated on `features.pluginManagement`, which the adapter leaves off) | `plugin.list`; `path` is empty, `ok` reads as `running`, `stopped` or disabled as `disabled`                                                                                                                                                                       |

## Dictation

| What                                             | Where                                                                      | Adapter                                                                                                                                             |
| ------------------------------------------------ | -------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `startDictationStream` / chunk / finish / cancel | `dictation/dictation-stream-sender.ts:22-30`, `hooks/use-dictation.ts:173` | `dictation.start` returns an upload channel. Chunks go as binary frames on that channel. Finish sends an `END` frame, then calls `dictation.finish` |

## Everything else

The old client has 254 public members (`src/old-methods.ts`). Left-out features the app reads
without a feature gate get empty answers from `src/absent.ts`: schedules, slash commands, forge PR
status (`no_remote`, so no sign-in prompt), worktree and stash lists, provider controls, the plugin
catalog and the legacy `listProviderUsage`. Members the adapter does not port are installed by `src/unsupported.ts`:

- `supports*` probes return `false`.
- `observe*` returns a subscription whose `ready` rejects.
- `send*` is a no-op.
- Every other member rejects with `DaemonRpcError("unsupported", "<name> is not supported by this host")`.

Voice, forge actions (PRs/issues), and the typed
`createPaseoApi` SDK namespaces fall here. `createPaseoApi(client)` returns an object whose `client`
is the adapter; every namespace call rejects as unsupported.
