# How the app talks to the Rust daemon

The app never opens a socket itself. All daemon traffic goes through one `DaemonClient` per host,
from `@getpaseo/client/internal/daemon-client`. That is the seam this package replaces. Topics and
the v2 screens use the same connection through `rustTopicSource()`; rows marked "not in the
adapter" are the app's own. 145 files in
`packages/app/src` import from `@getpaseo/client*`, but nearly all of them import types. The calls
below are what the core loop needs.

Paths are relative to `packages/app/src`.

## Native commands

Follow [D10](../DESIGN.md#migration-and-acceptance) for the migration order. The client checks
the destination host's capabilities before sending these operations.

| Capability             | Previous client work                                                                 | Native operation                                                                                                                                                           |
| ---------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `native_file_targets`  | List workspaces, select a root, convert paths and fetch metadata after writes        | Send `cwd` to file and entry commands. The host selects the workspace and returns write metadata. Large transfers retain the binary upload and chunked download protocols. |
| `project_config_edit`  | Resolve a workspace, read TOML, merge settings, write and read back                  | `project.config.read` or `project.config.write` returns the editor payload including the revision.                                                                         |
| `attention_mark_read`  | Clear two kinds per agent or list all attention and clear each matching item         | `attention.mark_read` accepts the entire selection.                                                                                                                        |
| `terminal_create_cwd`  | Resolve the workspace in the client before creating a terminal                       | `terminal.create` accepts a working directory. The host finds the deepest active workspace when the caller omits its ID.                                                   |
| `project_clone_github` | Expand repository shorthand, construct the checkout path and derive project identity | `project.clone.github` takes the shared clone inputs and returns the project descriptor and checkout path.                                                                 |

Open files subscribe to `fs.file` with `cwd` and `path`. Conditional reads still return fresh content
because RS uses modification times. Terminal creation seeds the directory from the response
so a new tab stays visible until the topic catches up. The app keeps its resize client ID and sends
`terminal.remove` to close a tab. Cloning uses the request ID for the optional `clone` progress
subscription. The CLI can still pass a full destination to `project.clone`.

## Phase 3 tasks

Planned. Start with 3.1 as the first end-to-end case. Use its fixtures to establish 3.2.
Then split 3.3–3.9 by data owner. Agree on agent and workspace IDs, event ordering and
deletion semantics before integrating the feeds. Finish with 3.10. Follow
[D10](../DESIGN.md#migration-and-acceptance) and the
[parity scenarios](../../docs/parity-scenarios.md) throughout.

### 3.1 Restore the context window meter

The shared composer reads `agent.lastUsage`. Keep the existing meter and its “No context data” state.

- [ ] Trace a Codex `thread/tokenUsage/updated` event through the Rust provider, agent
      store and app replica. Compare the same event with
      `packages/server/src/server/agent/providers/codex-app-server-agent.ts`. Use the
      last turn's total tokens and the model's reported context limit. Cumulative session
      totals and account quotas cannot measure current context occupancy.
- [ ] Persist the latest valid usage for the agent session. Include it in agent snapshots
      and live updates so the shared composer receives `contextWindowUsedTokens` and
      `contextWindowMaxTokens` without polling. Keep both fields optional. Verify that
      unrelated updates preserve usage and a new session cannot inherit stale values.
- [ ] Replay matching TS and RS cases for initial load, a later turn, compaction, reconnect
      and daemon restart. Verify the displayed count and percentage can decrease after
      compaction. Check that a provider with no usable count or limit still shows
      “No context data” and that another agent's updates never change the selected meter.

### 3.2 Establish live update tests

- [ ] Capture the same user actions on TS and RS. Compare the visible state after each
      action, including loading, empty, stale, missing and denied states. Record requests,
      subscriptions and bytes transferred for initial load, one change and reconnect.
- [ ] In the existing subscription tests, replay a snapshot, duplicate and late deltas,
      a sequence gap, resumed delivery and a forced fresh snapshot. A late event must
      never undo a newer value or resurrect a deleted item. Retain the last usable view
      through a temporary disconnect where the shared UI does so.
- [ ] Open two consumers of the same host, topic and parameters. Verify one subscription,
      continued delivery after the first closes and release after the last closes. Switch
      hosts with overlapping IDs and verify old callbacks cannot update the new host.

### 3.3 Supply agent status and controls

- [ ] Trace `runtime/directory-sync/agent-feed.rust.ts` and `rust-agent-extras.ts` for
      turn start time, activity, model, mode, options, session metrics and cost. Compare
      the composer, elapsed timer and agent row against TS on start, cancel, finish,
      model change and resume. Keep account limits separate from session metrics.
- [ ] Have the Rust agent owner publish changes to per-session values. Share provider
      choices across agents on the same host. Keep expensive details on demand. Opening
      a directory must not issue one options or history request per agent.
- [ ] Change an option from another device. Verify both clients converge without a local
      command callback. An unrelated status change must not reload provider metadata.
      Remove each superseded lookup and cache when its native source passes these cases.

### 3.4 Deliver permissions and attention

- [ ] Give the authorized client enough information to render a pending request, including
      its stable ID, agent, tool and review details. Exercise multiple simultaneous requests
      while the agent remains blocked. Avoid scanning timeline pages to reconstruct a prompt.
- [ ] Approve or deny on one device while another is offline. Verify the resolved prompt
      disappears on both, a second response cannot execute the action again and a newer
      request stays visible. Check host and agent scope before exposing tool details.
- [ ] Verify Phase 1 mark-read updates the agent and workspace badges through live data.
      Preserve pending permissions and trust prompts. A late badge update must not restore
      a resolved prompt or cause a second notification.

### 3.5 Reconcile workspaces, setup and scripts

- [ ] Compare `runtime/directory-sync/workspace-feed.rust.ts` with the shared sidebar for
      project grouping, workspace title, active agents, attention, archive and restore.
      Deliver project, workspace and agent changes in different orders. Preserve selection
      and avoid duplicate rows. Follow [project identity](../../docs/project-identity.md).
- [ ] Check `panels/use-workspace-setup-snapshot.rust.ts` against the directory summary
      through setup start, failure, retry and completion. A late result from the prior run
      must not replace the retry. Reopening the panel must recover the current run.
- [ ] Replace repeated `script.list` calls in `runtime/directory-sync/script-status-source.rust.ts`
      with authoritative script state or changes from the owning service. Cover a script
      edit, start, exit, restart and terminal removal. Updating one script must not refresh
      every workspace. A normal terminal change must trigger zero script reads.

### 3.6 Preserve chat history and streaming

- [ ] Exercise `timeline/store-timeline-owner.rust.ts` against the
      [timeline invariants](../../docs/timeline-sync.md). Open mid-turn, page older history
      while text streams, disconnect during a tool call and resume after completion.
      Verify text, tool results and prompt order with no gaps or duplicate items.
- [ ] Test rewind, replacement history and a delayed page from the previous revision.
      Retired items must stay gone. Keep streaming work bounded to the changing portion
      of the transcript. Measure a long chat and reject full-history reads per delta.
- [ ] Reuse the shared timeline owner where ordering and recovery agree. Retain RS paging
      and revision handling where needed. Keep a single writer to the visible transcript.

### 3.7 Preserve terminal directory and output

- [ ] Build on Phase 2 create and close tests. Exercise `terminal/directory.rust.ts`
      with two panels, a remote rename, a script exit and a reconnect during close.
      Verify focus, activity and terminal identity survive either response/delta order.
- [ ] Test `terminal/runtime/terminal-stream-controller.rust.ts` with split UTF-8 bytes,
      interrupted output and an expired replay offset. Resume from the emulator's consumed
      byte offset or restore from a fresh snapshot when required. Check the final grid,
      input modes and size ownership against uninterrupted playback.
- [ ] Measure first output and input echo against the
      [terminal performance baseline](../../docs/terminal-performance.md). Keep binary
      transport and replay semantics when sharing UI code. Avoid a second output stream.

### 3.8 Verify file, Git and jj observations

- [ ] Exercise `file-panels/file/daemon-session.rust.ts` with an external edit, conflict,
      delete, recreate and reconnect. Two panels on one target must converge without
      workspace discovery. Preserve unsaved edits and distinguish missing from denied.
- [ ] Trace `git/use-status-query.rust.ts` and `git/checkout-diff-observation.rust.ts`.
      Change the selected checkout while a diff is in flight. Verify the old result
      cannot overwrite the new tree. Coalesce duplicate invalidations and check that an
      unrelated repository change causes zero diff reads.
- [ ] Compare shared Git status and diff presentation on Git and colocated repositories.
      Keep jj changes, bookmarks and operation history explicit. Verify that a jj operation
      refreshes the relevant view even when the Git branch name stays unchanged.

### 3.9 Host update notifications

Keep one update flow in **Settings → Hosts → [host]**. A notification opens that host's
update details, even if you reached it through another member.

#### Shared behavior

- [ ] Pin the TS behavior in `screens/settings/host-page.tsx` and
      `screens/settings/daemon-lifecycle.ts`. Preserve the version mismatch check, desktop
      management guidance, confirmation, progress, reconnect and failure states. For a
      self-update, verify the same server ID, a replacement worker and the requested
      version before reporting success. Keep the desktop app updater separate.
- [ ] When a host offers a newer build, show **Update available** once per host and
      target. A version mismatch alone can mean the app is older. Keep the host name,
      current version and offered version visible. Dismissing the notice leaves the
      update in Settings. Suppress the extra notice for a local Mac already showing
      its countdown.
- [ ] Keep tracking the attempt when you leave Settings. Use the same state for the host
      card and the notification. Show the host name, previous and target versions and
      **View host**. Show progress in place. On completion show the confirmed build or
      explain what failed and which build is still running, when known. Avoid a second
      alert when the host card already shows the result.
- [ ] Show an in-app notice while Paseo is active and a Mac notification when it is in
      the background. Keep the result in Settings if notifications are disabled.
      Test a direct TS host and a standalone RS host before adding routed cases.

#### RS cluster extension

- [ ] Include reachable members without a direct app session. Extend the existing
      `runtime/host-discovery.rust.ts` projection of the `hosts` topic. Use the destination's
      stable ID across direct and routed connections. A version change is a reason to
      reconcile. The cluster's `update_required` compares package versions among peers.
      It cannot tell you a release is available or a trial passed. RS builds can share
      a package version, so show both build labels and compare revisions.
- [ ] Check the destination's capability and authority before offering an action. Use
      the release feed for supported self-updates. A holder-managed host rejects
      `daemon.update.apply`. Follow its [upgrade](../../docs/rs-deploy.md) instead.
      Opening a notice must never start `cluster.update` or bypass the destination's
      [local countdown and postponement](../../docs/rs-ci.md#hosts).
- [ ] Include upgrades started outside the app. Use the destination's `daemon.status`
      build and `last_upgrade` as evidence. Deliver attempt changes through the existing
      host feed so a verdict arrives even when the trial and installed revision match.
      Reconcile on reconnect or a gap. Avoid polling every member. During a trial show
      **Updating**. Announce **Updated** only after a matching pass and running build.
      Distinguish a failed trial, an aborted attempt and a confirmed rollback. Show
      actual provider holder replacement or reuse when recorded. Keep unknown outcomes
      unconfirmed.
- [ ] Remember the last confirmed attempt per destination across app restarts. Seed the
      first snapshot silently. Test an offline update, identical builds on two hosts,
      duplicate routes, entry-host failover, late events, a trial that hands back and a
      rollback to a previously seen revision. Verify one result per host and attempt,
      no alert for a plain reconnect and no cross-host actions. Exercise older members
      without verdict data and record RS-only cases in the [parity scenarios](../../docs/parity-scenarios.md).

### 3.10 Integrate and retire duplicate paths

- [ ] Test `runtime/host-discovery.rust.ts` with a standalone host, a routed member and
      entry-host failover. Check destination capabilities and subscription identity after
      reconnect. A sequence number from one host must never resume another host's stream.
- [ ] Inventory every remaining `.rust.ts` and `.rust.tsx` override. For each, name the
      shared replacement and delete the duplicate, or record the RS behavior that still
      needs it. Remove obsolete client calls and caches in the same change. Do not add
      a second translation layer or require the original app to connect to RS.
- [ ] Regenerate bindings for changed schemas. Verify old peers can parse additive fields
      and gate unavailable features on the destination host. Run focused handler, replica
      and UI tests, then replay the shared cases on isolated TS and RS daemons. Compare
      the 3.2 measurements, document remaining gaps and run integrated lint and typecheck.

## Imports

| Specifier                                                     | Files | Used for                                                                                |
| ------------------------------------------------------------- | ----- | --------------------------------------------------------------------------------------- |
| `@getpaseo/client/internal/daemon-client`                     | 133   | `DaemonClient`, its config, errors, and payload types                                   |
| `@getpaseo/client`                                            | 19    | `OwnedSubscription`, `SubscriptionObserver`, `DiffState`, `DiffEntry`, `createPaseoApi` |
| `@getpaseo/client/internal/daemon-client-transport-types`     | 2     | `WebSocketFactory`                                                                      |
| `@getpaseo/client/internal/daemon-client-websocket-transport` | 2     | `defaultWebSocketFactory`, `nativeWebSocketFactory`                                     |
| `@getpaseo/client/internal/hosts`                             | 1     | `createHostChannelTransport` (connected hosts routed through an origin)                 |

## Connection and hosts

| What                                                                                                 | Where                                                               | Adapter                                                                                                                                             |
| ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| Build a client per saved host (direct, relay, desktop socket)                                        | `runtime/host-runtime.ts:605-650`                                   | `new DaemonClient({url, password, ...})`. The password carries the Rust client token                                                                |
| Routed hosts (`createHostChannelTransport(origin, serverId, ...)`)                                   | `runtime/host-runtime.ts:608, 667-680`                              | Shares the origin socket and sets `host` on every call and `sub`                                                                                    |
| Host directory (was `observeHosts`)                                                                  | `runtime/host-discovery.rust.ts`, used by `runtime/host-runtime.ts` | Not in the adapter: a private subscription store holds the `hosts` topic; without it (no cluster crate, which also owns `host.list`) only this host |
| `connect`, `subscribeConnectionStatus`, `getLastServerInfoMessage`, `lastError`, `authFailureReason` | `runtime/host-runtime.ts`                                           | `hello`/`welcome`, then `host.info` mapped to `server_info`                                                                                         |

## Workspaces and agents lists

| What                                                             | Where                                                                               | Adapter                                                                                                                                                                                                                                      |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Workspace directory (was `observeWorkspaces`, `fetchWorkspaces`) | `runtime/directory-sync/workspace-feed.rust.ts`                                     | Not in the adapter: the app's subscription store holds `workspaces`, `projects`, `agents`, `attention`, `terminals` and `workspace.setups` through `view-models/workspace.ts`                                                                |
| Agents directory                                                 | `runtime/directory-sync/agent-feed.rust.ts`                                         | Not in the adapter: the app's subscription store holds `agents`, `attention`, `workspaces` and `projects` via `rustTopicSource()`; `runtime/directory-sync/rust-agent-extras.ts` adds permissions, prompt time, modes and options with calls |
| `createWorkspace`                                                | `screens/new-workspace-screen.tsx:392`, `components/workspace-setup-dialog.tsx:107` | `workspace.create_local` or `workspace.create` (`idempotencyKey` as its `op` param), then `agent.create`                                                                                                                                     |
| `addProject`, `emptyProjects`                                    | `hooks/use-open-project.ts`, `add-project-flow/`                                    | `project.open`; projects with no workspace are listed as `emptyProjects`                                                                                                                                                                     |

## Agent loop

| What                                                                      | Where                                                                                 | Adapter                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `observeTimeline(agentIds, {cursors})` -> `agent_stream`                  | `contexts/session-context.tsx:300`                                                    | Not supported: Rust builds hold `agent.timeline {id}` in the subscription store (`timeline/store-timeline-owner.rust.ts`), which replaces the viewed-timeline owner                                                                                            |
| `fetchAgentTimeline`                                                      | `hooks/use-agent-initialization.ts:40`, `screens/workspace/workspace-screen.tsx:2227` | Not supported: `HostRuntimeStore.fetchAgentTimeline` goes to the store owner, which pages older items with `agent.timeline.page`                                                                                                                               |
| `observeEvents([...])`: attention, status                                 | `contexts/session-context.tsx:378-460`                                                | Events generated by the adapter, sent to every feed; permission request/resolved are not sent (see pending permissions)                                                                                                                                        |
| Prompt (`sendAgentMessage`)                                               | `composer/index.tsx:1620-1700`                                                        | `agent.prompt`                                                                                                                                                                                                                                                 |
| Cancel                                                                    | `contexts/session-context.tsx:641`                                                    | `agent.cancel`                                                                                                                                                                                                                                                 |
| Pending permissions (`pendingPermissions`)                                | agent snapshots, `contexts/session-context.tsx`                                       | Not in the adapter: `rust-agent-extras.ts` calls `agent.permissions` on blocked-status changes, tool detail from `agent.timeline.page`, mapped by `view-models/permission.ts`; `replaceAgents` fills the session's pending map. No `agent_permission_*` events |
| Permissions (`respondToPermissionAndWait`)                                | `agent-stream/view.tsx:1566-1596`                                                     | `agent.permissions {id}` for the row, `agent.permission.respond` with the matching ACP option id (questions: `submit` with `answers` keyed by the row's question `field`), then polls `agent.permissions` until it is gone (up to the timeout)                 |
| `setAgentOptions`, `setAgentThinkingOption`; agents' `controls`/`options` | `composer/agent-controls/index.tsx`                                                   | `agent.set_option`; codex: `agent.set_model` `m[effort]`. The options are the app's: `rust-agent-extras.ts` calls `agent.options.list` and again after each set (`TopicSource.onCalled`)                                                                       |
| `importAgent`, `fetchRecentProviderSessions`                              | `components/import-session-sheet.tsx`                                                 | `agent.import`; `agent.sessions.list` per non-archived workspace from `workspace.list`                                                                                                                                                                         |
| `refreshAgent`                                                            | `hooks/use-unarchive-agent.ts`, workspace screen                                      | `agent.unarchive` when archived, else `agent.get`                                                                                                                                                                                                              |
| `updateAgent` (rename), `deleteAgent`                                     | tab menu, agent history                                                               | `agent.rename` (labels dropped), `agent.delete`                                                                                                                                                                                                                |
| `closeItems`                                                              | `screens/workspace/workspace-bulk-close.ts`                                           | `agent.archive` and `terminal.remove` per id                                                                                                                                                                                                                   |
| `fetchAgentHistory`                                                       | `hooks/use-agent-history.ts`                                                          | `agent.list`, `workspace.list`, `project.list`, archived included, one page; `search` filtered locally                                                                                                                                                         |
| `clearAgentAttention`                                                     | `hooks/clear-agent-attention.ts`                                                      | `attention.mark_read` with agent IDs or, for `clearWorkspaceAttention`, workspace IDs                                                                                                                                                                          |
| Background work                                                           | `background-work/host.rust.ts`, `plugins/server-channel.ts`                           | The app shares `agent.tasks {id}` snapshots and replacement deltas through the store. Stop uses `agent.task.stop` only with `can_stop: true`. Plugins retain the adapter list and observe APIs.                                                                |

## Terminals

| What                                                                    | Where                                                                                                                     | Adapter                                                                                                                                              |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| Terminal list (was `observeTerminals`, `listTerminals`)                 | `terminal/directory.rust.ts`, used by `data/push-router.ts`, `plugins/client-state/terminals.ts`, terminal tabs and panel | App: `terminals`, `workspaces`, `attention` topics through `view-models/terminal.ts`; not in the adapter                                             |
| `createTerminal`, `killTerminal`, `sendTerminalInput`, `renameTerminal` | `terminal/commands.ts`                                                                                                    | `terminal.create`, `terminal.remove`, `terminal.input`, `terminal.resize`, `terminal.rename`                                                         |
| Terminal stream (was `observeTerminal`)                                 | `terminal/runtime/terminal-stream-controller.rust.ts`                                                                     | App: `terminal.output` through `rustTopicSource()`, resumed with `from` at the emulator's byte offset; not in the adapter                            |
| Terminal `activity`                                                     | terminal tabs                                                                                                             | App: `view-models/terminal.ts` maps `Terminal.activity` (`running`, `needs_input`); `terminal_waiting` attention at an idle prompt shows as finished |
| `captureTerminal`                                                       | no app call site                                                                                                          | Not supported                                                                                                                                        |

## jj

The workspace's version control is jj ([docs/jj.md](../../docs/jj.md)). The app reads `jj.*` itself
over `rustTopicSource()` (`packages/app/src/rust-v2/hooks.ts`); the adapter maps none of the old
checkout actions.

| What                                                                                                                                                                                                                                                           | Where                                                                                          | Adapter                                                                                                                                                   |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Diff (was `observeDiff`)                                                                                                                                                                                                                                       | `git/checkout-diff-observation.rust.ts` via `data/push-router.ts`                              | Not in the adapter: `jj.diff` from the app, run again on each delta of the store's `jj.status` topic; mapped by `view-models/git-diff.ts`                 |
| Checkout status of a mounted checkout                                                                                                                                                                                                                          | `git/use-status-query.rust.ts`                                                                 | App: the workspace's `jj.status` topic through `view-models/git-status.ts`; not in the adapter                                                            |
| One-shot checkout status (was `getCheckoutStatus`)                                                                                                                                                                                                             | `git/checkout-status-read.rust.ts` (`checkout-status-cache.ts`, `worktree-archive-warning.ts`) | Not in the adapter: the store's `jj.status` topic, held until live                                                                                        |
| `createProjectDirectory`                                                                                                                                                                                                                                       | add project, new folder                                                                        | `project.create`                                                                                                                                          |
| `getBranchSuggestions`                                                                                                                                                                                                                                         | new-workspace ref picker                                                                       | `jj.bookmarks`: local bookmarks, then remote ones as `name@remote`                                                                                        |
| `createWorkspace` (worktree source)                                                                                                                                                                                                                            | new workspace                                                                                  | `workspace.create {on, bookmark}`: `on` is the ref picked, `bookmark` the new branch name, or the local bookmark checked out                              |
| `checkoutCommit`, `checkoutPush`, `checkoutPull`, `checkoutMerge`, `checkoutMergeFromBase`, `checkoutRefresh`, `checkoutDiscardChanges`, `checkoutSwitchBranch`, `stashSave`, `stashPop`, `listCheckoutCommits`, `getCommitFileDiff`, `setWorkspaceBaseBranch` | git actions, commits list, branch and base pickers                                             | Not supported. Their feature flags (`commitsList`, `checkoutRefresh`, `checkoutDiscardChanges`, `workspaceBaseBranch`) are off; the jj views replace them |

## Providers, files and scripts

| What                                                                                                                                                                | Adapter                                                                                                                                                                                                                                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `getProvidersSnapshot`, `refreshProvidersSnapshot`, `listProviderModels`, `listProviderModes`, `listAvailableProviders`; agents' `availableModes`                   | `provider.list`, cached per client                                                                                                                                                                                                                                              |
| Workspace files (`host-files/operations.ts`)                                                                                                                        | `src/files.ts` sends `cwd` and `path` directly to file and entry commands                                                                                                                                                                                                       |
| Open files (`file-panels/file/daemon-session.rust.ts`)                                                                                                              | Not in the adapter: the app's subscription store holds the `fs.file` topic; a `not_found` close is `missing` and the store reopens it                                                                                                                                           |
| `uploadFile` (`attachments/upload.ts`)                                                                                                                              | Stage attachments via `file.upload` and `file.upload.finish` on the connection’s binary channel.                                                                                                                                                                                |
| `getDaemonStatus`, `collectDiagnostics`                                                                                                                             | `daemon.status`                                                                                                                                                                                                                                                                 |
| `addProject`, `removeProject`, `cloneGithubProject`                                                                                                                 | `project.open`, `project.remove`, `project.clone.github` from `hooks/clone-project.ts`. The app follows the `clone` topic.                                                                                                                                                      |
| `getAgentSkillsStatus` and the skill actions                                                                                                                        | `skill.list`, `skill.select`, `skill.uninstall`                                                                                                                                                                                                                                 |
| `getNotifyConfig`, `setNotifyConfig`, `getNotifySubscribeUrl` (`rust-host/ntfy-section.tsx`, gated on `features.ntfyNotifications`); `registerPushToken` is a no-op | `notify.config.get`, `notify.config.set`, `notify.subscribe_url`                                                                                                                                                                                                                |
| `getGroqKeyStatus`, `setGroqKey` (`rust-host/daemon-section.tsx`); `setGroqKey` re-reads `host.info` and re-sends server_info                                       | `groq.key.status`, `groq.key.set`                                                                                                                                                                                                                                               |
| `getProjectTrustStatus`, `trustProject(path, {hash})` (`rust-host/project-trust-callout-source.tsx`, gated on `features.projectTrust`)                              | `project.trust.status`, `project.trust` with the reviewed `hash` (required); a trusted status clears leftover `project_untrusted`; the untrusted list is `project_untrusted` items of the store's `attention` topic (`rust-host/use-untrusted-projects.ts`), not in the adapter |
| `readProjectConfig`, `writeProjectConfig`                                                                                                                           | `project.config.read` and `project.config.write`                                                                                                                                                                                                                                |
| `getDaemonConfig` (workspace and host settings)                                                                                                                     | `provider.list` and `provider.profiles.list`; usage on with the `usage` capability.                                                                                                                                                                                             |
| `patchDaemonConfig` (Agent profiles and onboarding)                                                                                                                 | `provider.profiles.replace`; MCP injection is always enabled.                                                                                                                                                                                                                   |
| `applyAgentConfig` (profile picker on a running agent)                                                                                                              | `agent.config.apply`.                                                                                                                                                                                                                                                           |
| `getDirectorySuggestions`                                                                                                                                           | `file.search` with a working directory, `fs.suggest` without one                                                                                                                                                                                                                |
| `startWorkspaceScript`; script status (was `listWorkspaceScripts`, `script_status_update`) in `runtime/directory-sync/script-status-source.rust.ts`                 | `script.start`; the app joins `script.list` with the store's `terminals` topic. `listWorkspaceScripts`, `startWorkspaceScriptWithStatus` and `stopWorkspaceScript` are not supported                                                                                            |
| `runWorkspaceSetup` (`panels/setup-panel.tsx`); a workspace's `setupStatus`; the setup snapshot (was `observeWorkspaceSetup`, `fetchWorkspaceSetupStatus`)          | `workspace.setup.run`; `setupStatus` from the `workspace.setups` topic; the snapshot is not in the adapter: `panels/use-workspace-setup-snapshot.rust.ts` holds the `workspace.setup` topic (`view-models/workspace-setup.ts`)                                                  |

## v2 screens

`rust-v2/` (fork, handoff and rewind, the prompt queue, threads, checkpoints, pull requests, moving
a workspace, archive undo) call the daemon through `rust-v2/source.ts` (`useRustSource`,
`callRust`) and hold topics in the subscription store. None of it is in the adapter. On the
TypeScript daemon the source is null and these surfaces are hidden. The cluster list (`clusters/`)
keeps each cluster's entry host as a saved host in `runtime/host-runtime.ts`.

## Plugins and usage

| What                                                                                            | Where                                                                                         | Adapter                                                                                                                                                                                                                                                            |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `listUsageReports(options, onReport)`; `features.usageSources` and the config's `usage.enabled` | `usage/queries.ts:96`, `usage/setting.ts`                                                     | `usage.list {force?, ids?, agent_id?}`. Each `usage.report` event on the call (`{id, event, data}`) goes to `onReport`, then the answer's `reports` are returned; snake_case keys become camelCase. Both flags only while `host.info` lists the `usage` capability |
| `listPlugins`                                                                                   | `plugins/plugin-list.ts` (gated on `features.pluginManagement`, which the adapter leaves off) | `plugin.list`; `path` is empty, `ok` reads as `running`, `stopped` or disabled as `disabled`                                                                                                                                                                       |

## Dictation

| What                                             | Where                                                                      | Adapter                                                                                                                                             |
| ------------------------------------------------ | -------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `startDictationStream` / chunk / finish / cancel | `dictation/dictation-stream-sender.ts:22-30`, `hooks/use-dictation.ts:173` | `dictation.start` returns an upload channel. Chunks go as binary frames on that channel. Finish sends an `END` frame, then calls `dictation.finish` |

## Voice mode

| What                                                                                    | Where                                                                        | Adapter                                                                                                                                                                                                                                                                                                                                                                           |
| --------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `setVoiceMode(enabled, agentId)`                                                        | `voice/voice-runtime.ts`, `contexts/session-context.tsx`                     | One `voice.start {agent, host?}` call on the entry host (its upload channel is on this socket). Its first event, `started`, answers the old `set_voice_mode_response`; later events (`voice_input_state`, `transcription_result`, `audio_output`, `activity_log`) are dispatched as the old messages. Disabling calls `voice.stop`. A refusal throws `"<message> (<reasonCode>)"` |
| `sendVoiceAudioChunk` / `audioPlayed` / `abortRequest`                                  | `voice/voice-runtime.ts`                                                     | Binary frames on the session's channel / `voice.played {session, id}` / `voice.abort {session}`                                                                                                                                                                                                                                                                                   |
| `capabilities.voice.voice`, `features.speechSettings`                                   | `utils/server-info-capabilities.ts`, `screens/settings/voice/voice-page.tsx` | `speech.readiness` on the entry host (`realtimeVoice`); the flag while `host.info` lists `speech`                                                                                                                                                                                                                                                                                 |
| `features.groqTextToSpeech`, `features.groqSpeechToText` (Rust-only)                    | `screens/settings/voice/voice-page.tsx`                                      | Set while `host.info` lists `speech.groq`: the Voice page offers Groq for voice mode speaking (`voiceMode.tts`) and listening (`voiceMode.stt`), on the host's Groq key (`groq.key.*`)                                                                                                                                                                                            |
| `getDaemonConfig` / `patchDaemonConfig` `features`, `envOverrides`; local speech models | `screens/settings/voice/`                                                    | `speech.settings.get` / `speech.settings.patch {patch}` (server_info re-sent after a patch); `speech.local_models.*`                                                                                                                                                                                                                                                              |

## Everything else

The old client has 254 public members (`src/old-methods.ts`). Left-out features the app reads
without a feature gate get empty answers from `src/absent.ts`: schedules, slash commands, forge PR
status (`no_remote`, so no sign-in prompt), worktree and stash lists, provider controls, the plugin
catalog and the legacy `listProviderUsage`. Members the adapter does not port are installed by `src/unsupported.ts`:

- `supports*` probes return `false`.
- `observe*` returns a subscription whose `ready` rejects.
- `send*` is a no-op.
- Every other member rejects with `DaemonRpcError("unsupported", "<name> is not supported by this host")`.

Forge actions (PRs/issues), and the typed
`createPaseoApi` SDK namespaces fall here. `createPaseoApi(client)` returns an object whose `client`
is the adapter; every namespace call rejects as unsupported.
