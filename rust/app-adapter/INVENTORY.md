# How the app talks to the Rust daemon

The app never opens a socket itself. All daemon traffic goes through one `DaemonClient` per host,
from `@getpaseo/client/internal/daemon-client`. That is the seam this package replaces. Topics and
the v2 screens use the same connection through `rustTopicSource()`; rows marked "not in the
adapter" are the app's own. 256 files in
`packages/app/src` import from `@getpaseo/client*`, but nearly all of them import types. The calls
below are what the core loop needs.

Paths are relative to `packages/app/src`.

## Native commands

Follow [D10](../DESIGN.md#migration-and-acceptance) for the migration order. The client checks
the destination host's capabilities before sending these operations.

| Capability                  | Previous client work                                                                 | Native operation                                                                                                                                                                                                       |
| --------------------------- | ------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `native_file_targets`       | List workspaces, select a root, convert paths and fetch metadata after writes        | Send `cwd` to file and entry commands. The host selects the workspace and returns write metadata. Large transfers retain the binary upload and chunked download protocols.                                             |
| `project_config_edit`       | Resolve a workspace, read TOML, merge settings, write and read back                  | `project.config.read` or `project.config.write` returns the editor payload including the revision.                                                                                                                     |
| `attention_mark_read`       | Clear two kinds per agent or list all attention and clear each matching item         | `attention.mark_read` accepts the entire selection.                                                                                                                                                                    |
| `terminal_session_commands` | Construct descriptors, trim titles and infer close success                           | `terminal.session.create`, `terminal.session.rename` and `terminal.session.close` return shared responses. The create result can include `createdTerminal` to seed the directory.                                      |
| `terminal_palette`          | Ignore initial and live colors                                                       | Pass `defaultColors` and `client` on create. `terminal.palette` uses the same client for palette ownership.                                                                                                            |
| `terminal_create_cwd`       | Resolve the workspace in the client before creating a terminal                       | `terminal.session.create` also requires this capability. The host finds the deepest active workspace when the caller omits its ID.                                                                                     |
| `project_clone_github`      | Expand repository shorthand, construct the checkout path and derive project identity | `project.clone.github` takes the shared clone inputs and returns the project descriptor and checkout path.                                                                                                             |
| `agent_directory_live`      | Read options and permission details per agent, then poll for resolution              | The `agents` topic carries `AgentDirectoryRow`. Send one `agent.permission.decide` for the selected request.                                                                                                           |
| `workspace_scripts`         | Re-fetch configured scripts when script status changes                               | Subscribe to `workspace.scripts {workspace_id}` for trusted names. Join with the shared `terminals` collection for running IDs and exit codes.                                                                         |
| `native_plugin_management`  | Discover installed native plugins and manage their lifecycle from host settings      | `plugin.list`, `plugin.enable`, `plugin.disable`, `plugin.reload`, and `plugin.logs`; separate from the JS catalog's `pluginManagement` feature.                                                                       |
| `archive_heads`             | Fetch the latest archive head, then page older workspaces                            | Derive archive heads from held `agents`, `workspaces`, and `projects` topics. Page through `workspace.archive.list` with an exclusive `(archived_at, workspace_id)` cursor. Older hosts can fetch only the first page. |

Open files subscribe to `fs.file` with `cwd` and `path`. Conditional reads still return fresh content
because RS uses modification times. Terminal creation seeds the directory from the response
so a new tab stays visible until the topic catches up. The app keeps its resize client ID and sends
`terminal.session.close` to close a tab. Cloning uses the request ID for the optional `clone` progress
subscription. The CLI can still pass a full destination to `project.clone`.

## Phase 2 tasks

See the [native command table](#native-commands) for shipped interfaces and
[parity scenarios](../../docs/parity-scenarios.md#project-clone-and-terminal-commands) for
intentional differences. Live subscription changes belong to [Phase 3](#phase-3-tasks).

### 2.1 Pin the shared behavior

`adapter.test.ts` exercises both mixed-version directions over the same WebSocket. The
destination's `host.info` determines the supported calls. The tests check request counts,
unsupported mutations, domain errors and disconnects. The helper fixtures in
`hooks/clone-project.rust.test.ts` and `terminal/commands.rust.test.ts` exercise caller-supplied
and generated IDs, explicit retries and responses shaped like the shared TS messages.

- [x] Add cases to the existing suites for `hooks/clone-project.ts` and `terminal/commands.ts`.
      Use the request and response schemas in `packages/protocol/src/messages.ts` and the
      behavior in `packages/server/src/server/session.ts` and
      `packages/server/src/terminal/terminal-session-controller.ts`. Capture success,
      domain failure, disconnect and retry separately. Check supplied and generated request IDs.
- [x] Define additive RS inputs and result types alongside the owning handlers. Keep existing
      RS CLI, agent and app calls valid. Use a distinct method when a result would break an
      existing caller. Both forms must call the same underlying service directly.
- [x] Check `project_clone_github` and `terminal_create_cwd` on the destination host.
      Gate optional input features
      independently. Test direct and routed hosts, including a mixed-version pair. An old
      host must prompt an update before any unsupported mutation.

### 2.2 Clone a project

The Rust `github_clone` tests serve a local HTTP repository and verify a conflict, a failed
transfer, redacted credentials, cleanup and a successful retry into the same destination.
`adapter.test.ts` rejects mismatched failure IDs and preserves the resolved checkout path.
The app fixture keeps two clones active on one host, finishes them in reverse order and
checks each progress stream closes independently. It also exercises refusal and timeout of
the optional progress subscription.

- [x] Accept the shared clone request in `project.clone.github` and return a project descriptor.
- [x] In `rust/crates/workspaces/src/clone.rs`, verify `repo`, `cloneProtocol`, the parent
      `targetDirectory` and a correlation ID. Resolve the repository and final directory once.
      Preserve the existing RS `project.clone` form where `dir` is the final destination.
      Test HTTPS and SSH shorthand, full URLs, scp-style addresses, trailing separators,
      `~`, filesystem root, invalid names, path escape and an occupied destination.
- [x] Reuse staging, cleanup, credential redaction and project registration. Return normalized
      repo, checkout path, project descriptor and error in the shared result. Use the same
      [project identity](../../docs/project-identity.md) as project open. Keep RS workspace
      details additive. On failure return a null project and retain the checkout path if
      already resolved. Verify a failed clone leaves no partial checkout and retry succeeds.
- [x] Keep the bounded wait for the progress subscription. Use the same ID for progress
      and completion. Test concurrent clones, progress unavailable, timeout and unsubscribe
      on every exit. Assert one clone request and zero discovery or descriptor lookups.

### 2.3 Create a terminal

`shared_terminal_session_launch_and_close` runs a PTY in a subdirectory, checks `pwd`,
`stty size` and `COLORFGBG`, and rejects a failed spawn and agent-backed launch. A second
check uses a cloned checkout in the [isolated smoke test](README.md#smoke-test-against-a-real-daemon).
The workspace service test follows a symlink past an archived root to the deepest active
workspace. Ties at that path prefer the oldest row, then its insertion order.
`terminal/directory.rust.test.ts` holds focus through an immediate refresh and preserves the
newer title when the directory changes before the create reply.

- [x] Let `terminal.create` resolve `cwd` on the host and remove the client workspace lookup.
- [x] In `rust/crates/terminals`, honor an explicit active workspace ID. Otherwise use the
      workspace service to resolve the owning active workspace from `cwd`. Verify caller
      scope before spawn. Test nested roots, archived and missing workspaces, denied paths,
      symlinks and ambiguous ownership. Keep existing agent restrictions.
- [x] Pass the requested working directory through to the PTY. Check the actual directory
      and returned directory agree, including a subdirectory with an explicit workspace ID.
      Cover name, command, arguments, initial dimensions and default colors. Reject
      agent-backed creation as TS does. A failed spawn returns a null terminal and error.
- [x] Return the shared terminal descriptor and enough RS data for the held directory to
      show it before the promise resolves. Test both orders of response and topic delta.
      An immediate refresh must keep the tab focused without duplicating it or overwriting
      newer state. Assert one create and no workspace, home-directory or terminal lookup.

### 2.4 Rename and close a terminal

The native launch test checks blank, 200- and 201-unit titles, unknown IDs, exit before
removal and output stream closure. The legacy kill case closes an already exited process.
A failed database deletion reports `success: false` and retains the exited tab for a retry.

- [x] Validate titles in the terminal owner. Match TS trimming, empty titles, the 200 UTF-16
      code unit boundary and missing IDs. Verify the response and directory agree.
- [x] Use the remove lifecycle for app close. Preserve RS kill-and-retain for existing callers.
      Check exit delivery, stream teardown, directory removal and completion ordering for
      running, exited, missing and repeated closes. Match the TS success flag on manager
      failure. Each rename or close takes one request without a refresh.

### 2.5 Send input and resize

The adapter test holds back the input reply, then verifies a second send, an ordered resize
and independent claims across a reconnect. The native size and palette tests check competing
owners. Raw mouse messages remain unsupported. See [the mouse comparison](#44-remaining-feature-gaps-p1)
for xterm reporting through ordinary input.

- [x] Keep ordered, fire-and-forget input and stable client identity. Test Unicode, escapes,
      disconnects and two clients competing for size. Only the current owner's layout update
      may resize the PTY. Keep one send per input with no state lookup or acknowledgement wait.
- [x] Check initial and live palette changes separately from mouse messages.
      Check support in the PTY and emulator before advertising it. Test mouse events,
      first-byte colors and palette ownership across focus changes where supported. Gate
      missing features explicitly and record follow-up work. Do not claim parity for them.

### 2.6 Integrate and verify

Code generation and check mode agreed. The smoke test cloned a disposable repository, saw
progress from pending to done, rejected a second clone into the same directory and checked
the file contents. The PTY launched there, received Unicode input and resize, and closed twice.
Integrated Rust checks, lint and typecheck passed. The final clone fixture passed its focused
tests, lint and app typecheck.

- [x] Remove client URL construction, project identity derivation and `file-target.ts`.
- [x] Finish moving terminal descriptor construction and title validation out of
      `rust/app-adapter/src/client-commands.ts`. Regenerate `rust/client-ts` bindings
      and run the generator's check mode.
- [x] Run focused Rust handler tests, shared helper tests and adapter request-count tests.
      Extend `rust/app-adapter/test/real-daemon.smoke.test.ts` against an isolated daemon
      with a disposable repository and a real PTY. Verify progress cleanup, the actual
      checkout and terminal lifecycle. Run lint and typecheck on the integrated snapshot.
- [x] Update the [native command table](#native-commands) and [API](../API.md) with shipped
      capabilities and limits. Record intentional differences under the
      [parity rules](../../docs/parity-scenarios.md) before closing each task.

## Phase 3 tasks

Checked items have focused evidence. Open items include partially covered behavior.
Use [D10](../DESIGN.md#migration-and-acceptance) and the
[parity scenarios](../../docs/parity-scenarios.md) for acceptance.

### 3.1 Restore the context window meter

The shared composer reads `agent.lastUsage`. Keep the existing meter and its “No context data” state.
The shared Codex fixture follows 6,000 → 8,000 → 2,500 tokens and rejects another thread.
The native restart test reads the final count back from the restored directory.
`runtime/directory-sync/agent-feed.rust.test.ts` checks 60% → 80% → 25% through reconnect.

- [x] Trace a Codex `thread/tokenUsage/updated` event through the Rust provider, agent
      store and app replica. Compare the same event with
      `packages/server/src/server/agent/providers/codex-app-server-agent.ts`. Use the
      last turn's total tokens and the model's reported context limit. Cumulative session
      totals and account quotas cannot measure current context occupancy.
- [x] Persist the latest valid usage for the agent session. Include it in agent snapshots
      and live updates so the shared composer receives `contextWindowUsedTokens` and
      `contextWindowMaxTokens` without polling. Keep both fields optional. Verify that
      unrelated updates preserve usage and a new session cannot inherit stale values.
- [x] Replay matching TS and RS cases for initial load, a later turn, compaction, reconnect
      and daemon restart. Verify the displayed count and percentage can decrease after
      compaction. Check that a provider with no usable count or limit still shows
      “No context data” and that another agent's updates never change the selected meter.

### 3.2 Establish live update tests

Isolated terminal directories, WebSocket payload bytes summed in both directions. Exclude
handshake, hello and frame overhead. Observe for 200 ms after creating `Test`. TS watches
`observeTerminals` by working directory. RS shares `terminals`, `workspaces` and `attention`.
Both retained the terminal ID and name on a fresh connection without a `from` cursor.

| Action               | TS bytes | RS bytes | RPCs per host | New TS / RS subscriptions |
| -------------------- | -------: | -------: | ------------: | ------------------------: |
| Open empty directory |      377 |      433 |             0 |                     1 / 3 |
| Create Test          |      839 |      448 |             1 |                     0 / 0 |
| Reconnect            |      595 |      577 |             0 |                     1 / 3 |

The store tests cover sharing, source replacement, stale reads and rejection. Sequence numbers
can skip entries belonging to unrelated topics. The adapter handles duplicate or delayed
change-log deltas. Timeline recovery uses revisions and terminal recovery uses byte offsets.

- [x] Capture the same user actions on TS and RS. Compare the visible state after each
      action, including loading, empty, stale, missing and denied states. Record requests,
      subscriptions and bytes transferred for initial load, one change and reconnect.
- [x] In the existing subscription tests, replay a snapshot, duplicate and late deltas,
      a sequence gap, resumed delivery and a forced fresh snapshot. A late event must
      never undo a newer value or resurrect a deleted item. Retain the last usable view
      through a temporary disconnect where the shared UI does so.
- [x] Open two consumers of the same host, topic and parameters. Verify one subscription,
      continued delivery after the first closes and release after the last closes. Switch
      hosts with overlapping IDs and verify old callbacks cannot update the new host.

### 3.3 Supply agent status and controls

`agent-feed.rust.test.ts` opens 100 agents with one provider read. The native lifecycle tests
change thinking level and recover options after restart. The old `rust-agent-extras.ts` lookup
path is gone. The app fixture compares projected fields with the TS snapshot mapper and
simulates changes from a second client.

- [x] Trace `runtime/directory-sync/agent-feed.rust.ts` and the `agents` topic for
      turn start time, activity, model, mode, options, session metrics and cost. Compare
      the composer, elapsed timer and agent row against TS on start, cancel, finish,
      model change and resume. Keep account limits separate from session metrics.
- [x] Have the Rust agent owner publish changes to per-session values. Share provider
      choices across agents on the same host. Keep expensive details on demand. Opening
      a directory must not issue one options or history request per agent.
- [x] Change an option from another device. Verify both clients converge without a local
      command callback. An unrelated status change must not reload provider metadata.
      Remove each superseded lookup and cache when its native source passes these cases.

### 3.4 Deliver permissions and attention

The native `permission_round_trip` test covers client scope, duplicate refusal and resume.
The app feed test keeps a newer prompt through a late attention update. The adapter test
checks one call per answer including rejection. The native overlap case keeps a second request
blocked through reconnect and the app feed retains trust after a badge removal.
`question_form_round_trip` exercises the native form.

- [x] Give the authorized client enough information to render a pending request, including
      its stable ID, agent, tool and review details. Exercise multiple simultaneous requests
      while the agent remains blocked. Avoid scanning timeline pages to reconstruct a prompt.
- [x] Approve or deny on one device while another is offline. Verify the resolved prompt
      disappears on both, a second response cannot execute the action again and a newer
      request stays visible. Check host and agent scope before exposing tool details.
- [x] Verify Phase 1 mark-read updates the agent and workspace badges through live data.
      Preserve pending permissions and trust prompts. A late badge update must not restore
      a resolved prompt or cause a second notification.

### 3.5 Reconcile workspaces, setup and scripts

`workspace-feed.rust.test.ts` covers late placement, archive, restore and setup retry.
Both setup feeds carry `started_at` so an old completion cannot replace the retry.
`script-status-source.rust.test.ts` exercises two workspaces with zero script RPCs.
`scripts_start_stop` checks the daemon inventory before and after trust. Editor saves and
trust changes invalidate the affected checkout. External config edits need a fresh subscription.

- [x] Compare `runtime/directory-sync/workspace-feed.rust.ts` with the shared sidebar for
      project grouping, workspace title, active agents, attention, archive and restore.
      Deliver project, workspace and agent changes in different orders. Preserve selection
      and avoid duplicate rows. Follow [project identity](../../docs/project-identity.md).
- [x] Check `panels/use-workspace-setup-snapshot.rust.ts` against the directory summary
      through setup start, failure, retry and completion. A late result from the prior run
      must not replace the retry. Reopening the panel must recover the current run.
- [x] Replace per-terminal script-list polling in `runtime/directory-sync/script-status-source.rust.ts`
      with the owning `workspace.scripts` feed and shared terminal state. Cover a script
      edit, start, exit, restart and terminal removal. Updating one script must not refresh
      every workspace. A normal terminal change triggers zero script-list reads.

### 3.6 Preserve chat history and streaming

`subscriptions/timeline.test.ts` and `timeline/store-timeline-owner.rust.test.ts` cover
`since_rev` resume, mid-tool reconnect and rewind during pagination. The append test starts
with 5,000 settled rows and checks projection work across 50 frames.

- [x] Exercise `timeline/store-timeline-owner.rust.ts` against the
      [timeline invariants](../../docs/timeline-sync.md). Open mid-turn, page older history
      while text streams, disconnect during a tool call and resume after completion.
      Verify text, tool results and prompt order with no gaps or duplicate items.
- [x] Test rewind, replacement history and a delayed page from the previous revision.
      Retired items must stay gone. Keep streaming work bounded to the changing portion
      of the transcript. Measure a long chat and reject full-history reads per delta.
- [x] Reuse the shared timeline owner where ordering and recovery agree. Retain RS paging
      and revision handling where needed. Keep a single writer to the visible transcript.

### 3.7 Preserve terminal directory and output

On the same isolated runs, attach to first replay took 22.55 ms on TS and 3.65 ms on RS.
The L0 echo benchmark received all 100 samples per host. TS median/p95 was 3.80/9.30 ms,
RS 2.01/7.64 ms. Both p95s on this shared machine exceeded the historical healthy p95 of about 3.3 ms.
The headless emulator tests compare the grid and modes after split UTF-8, resume and
expired offsets.

- [x] Build on Phase 2 create and close tests. Exercise `terminal/directory.rust.ts`
      with two panels, a remote rename, a script exit and a reconnect during close.
      Verify focus, activity and terminal identity survive either response/delta order.
- [x] Test `terminal/runtime/terminal-stream-controller.rust.ts` with split UTF-8 bytes,
      interrupted output and an expired replay offset. Resume from the emulator's consumed
      byte offset or restore from a fresh snapshot when required. Check the final grid,
      input modes and size ownership against uninterrupted playback.
- [x] Measure first output and input echo against the
      [terminal performance baseline](../../docs/terminal-performance.md). Keep binary
      transport and replay semantics when sharing UI code. Avoid a second output stream.

### 3.8 Verify file, Git and jj observations

The file session, checkout status and diff observation tests use scripted topic sources.
They compare Git-era and colocated status payloads. A separate live Git host was not exercised.

- [x] Exercise `file-panels/file/daemon-session.rust.ts` with an external edit, conflict,
      delete, recreate and reconnect. Two panels on one target must converge without
      workspace discovery. Preserve unsaved edits and distinguish missing from denied.
- [x] Trace `git/use-status-query.rust.ts` and `git/checkout-diff-observation.rust.ts`.
      Change the selected checkout while a diff is in flight. Verify the old result
      cannot overwrite the new tree. Coalesce duplicate invalidations and check that an
      unrelated repository change causes zero diff reads.
- [x] Compare shared Git status and diff presentation on Git and colocated repositories.
      Keep jj changes, bookmarks and operation history explicit. Verify that a jj operation
      refreshes the relevant view even when the Git branch name stays unchanged.

### 3.9 Host update notifications

Keep one update flow in **Settings → Hosts → [host]**. A notification opens that host's
update details, even if you reached it through another member.

The cluster test `another_version_links_and_shows_update_required` follows the verdict marker
on a standalone subscription and over three hops. `runtime/host-updates.test.ts` exercises
attempt identity and persisted notices. `notification-open/model.test.ts` checks the destination
daemon route. The mounted `host-page.test.tsx` checks release offers for direct TS and standalone
RS hosts, progress across navigation, **View host**, OS notification payloads and disabled
notifications. See [device checks](#43-host-updates-on-devices-p1) for Mac, paired iPhone,
simulator and daemon notification results.

#### Shared behavior

- [x] Pin the TS behavior in `screens/settings/host-page.tsx` and
      `screens/settings/daemon-lifecycle.ts`. Preserve the version mismatch check, desktop
      management guidance, confirmation, progress, reconnect and failure states. For a
      self-update, verify the same server ID, a replacement worker and the requested
      version before reporting success. An older RS worker can keep its PID across exec
      and omit its instance ID. In that case require a changed running binary digest.
      Keep the desktop app updater separate.
- [x] When a host offers a newer build, show **Update available** once per host and
      target. A version mismatch alone can mean the app is older. Keep the host name,
      current version and offered version visible. Dismissing the notice leaves the
      update in Settings. Suppress the extra notice for a local Mac already showing
      its countdown.
- [x] Keep tracking the attempt when you leave Settings. Use the same state for the host
      card and the notification. Show the host name, previous and target versions and
      **View host**. Show progress in place. On completion show the confirmed build or
      explain what failed and which build is still running, when known. Avoid a second
      alert when the host card already shows the result.
- [x] Show an in-app notice while Paseo is active and a Mac notification when it is in
      the background. Replace the same host's progress notice with its result.
      Keep the result in Settings if notifications are disabled.
      Test a direct TS host and a standalone RS host before adding routed cases.

#### RS cluster extension

- [x] Include reachable members without a direct app session. Extend the existing
      `runtime/host-discovery.rust.ts` projection of the `hosts` topic. Use the destination's
      stable ID across direct and routed connections. A version change is a reason to
      reconcile. The cluster's `update_required` compares package versions among peers.
      It cannot tell you a release is available or a trial passed. RS builds can share
      a package version, so show both build labels and compare revisions.
- [x] Check the destination's capability and authority before offering an action. Use
      the release feed for supported self-updates. A holder-managed host rejects
      `daemon.update.apply`. Follow its [upgrade](../../docs/rs-deploy.md) instead.
      Opening a notice must never start `cluster.update` or bypass the destination's
      [local countdown and postponement](../../docs/rs-ci.md#hosts).
- [x] Include upgrades started outside the app. Use the destination's `daemon.status`
      build and `last_upgrade` as evidence. Deliver attempt changes through the existing
      host feed so a verdict arrives even when the trial and installed revision match.
      Reconcile on reconnect or a gap. Avoid polling every member. During a trial show
      **Updating**. Announce **Updated** only after a matching pass and running build.
      Distinguish a failed trial, an aborted attempt and a confirmed rollback. Show
      actual provider holder replacement or reuse when recorded. Keep unknown outcomes
      unconfirmed.
- [x] Remember the last confirmed attempt per destination across app restarts. Seed the
      first snapshot silently. Test an offline update, identical builds on two hosts,
      duplicate routes, entry-host failover, late events, a trial that hands back and a
      rollback to a previously seen revision. Verify one result per host and attempt,
      no alert for a plain reconnect and no cross-host actions. Exercise older members
      without verdict data and record RS-only cases in the [parity scenarios](../../docs/parity-scenarios.md).

### 3.10 Integrate and retire duplicate paths

`runtime/host-discovery.rust.test.ts` checks a standalone snapshot, routed changes and
failover from sequence 500 to 2. The adapter test refreshes destination features after a
revision change without reconnecting the entry.

Bindings regenerated for the changed schemas. The `wire.ts` parsers at `6920acf2` accepted
expanded agent, choice, pending permission, setup summary and host rows. The current parsers
accepted the same fixtures after those older parsers stripped the new fields. The live agent
directory and workspace script topics require destination capabilities.

The integrated run passed Rust checks, lint, typecheck and all 38 shared TS/RS parity cases.
The socket tests cover interrupted and resumed delivery through the app store. The host
discovery fixture replaces the source explicitly. The two-server `resilience.test.ts` case follows
three failed reconnects, automatic rotation to another member and the return probe. Discovery
follows the socket, while explicit destinations and entry-scoped requests keep their identity.

- [x] Test `runtime/host-discovery.rust.ts` with a standalone host, a routed member and
      entry-host failover. Check destination capabilities and subscription identity after
      reconnect. A sequence number from one host must never resume another host's stream.
- [x] Inventory every remaining `.rust.ts` and `.rust.tsx` override. For each, name the
      shared replacement and delete the duplicate, or record the RS behavior that still
      needs it. Remove obsolete client calls and caches in the same change. Do not add
      a second translation layer or require the original app to connect to RS.
- [x] Regenerate bindings for changed schemas. Verify old peers can parse additive fields
      and gate unavailable features on the destination host. Run focused handler, replica
      and UI tests, then replay the shared cases on isolated TS and RS daemons. Compare
      the 3.2 measurements, document remaining gaps and run integrated lint and typecheck.

## Phase 4 tasks

All 13 checks passed within the scopes below. The [TS reference and recorded exceptions](../DAEMON-SPEC.md#ground-rules)
apply to shared behavior. RS holder and cluster checks cover RS extensions.

### 4.1 Live provider parity (P0)

[Live checks](../../docs/qa-evidence/phase4-providers.md) covered both providers on both daemons.
Codex exposed simultaneous approvals on both hosts and a session grant only on RS.
Claude retained an exact Bash rule on both hosts. A single agent serialized its
approvals. Two foreground subagents in one parent session produced simultaneous
requests on each daemon. Answering the second first applied only the allowed write.

- [x] Run the same controlled tasks on isolated TS and RS daemons with live Claude and
      Codex, matching provider versions, model, settings and initial repository state.
      Compare tool calls, streaming, context usage, cancellation, failure and resume by
      observable state transitions. Allow variation in generated text.
- [x] Exercise allow, deny, session grants, two approvals answered out of order and a
      disconnect while answering. Verify the provider honors the next matching request
      and each decision takes effect once. Follow the [provider transport decisions](../../docs/providers.md#paseo-rs-provider-transports).
- [x] Reduce each unexplained difference to a shared scenario or sanitized recording.
      Show the failure before the fix and replay it afterward. Repeat the live case for
      behavior that depends on the provider.

### 4.2 Recovery under load (P0)

[Recovery evidence](../../docs/qa-evidence/phase4-recovery.md) covers disconnected paging on both
daemons and an RS restart with pending work, entry failover and return.

- [x] Interrupt a stream during history catch-up, append turns while disconnected and
      reconnect. Restart the isolated daemon with a pending approval and queued work.
      Check the final timeline against an authoritative fetch, including order, IDs,
      terminal states, pending requests and duplicate tool side effects.
- [x] On RS, fail over the entry host during a routed session, then restore it. Verify
      destination identity, capabilities, subscription cursors and terminal output offsets.
      Confirm no cross-host delivery, lost output or repeated mutations. Record the time
      to recover and any user action required.

### 4.3 Host updates on devices (P1)

[Device checks](../../docs/qa-evidence/phase4-devices.md) covered the live Mac countdown
and deferral, local CLI installs and a simulator-initiated update with failure and retry.
The paired physical iPhone used a QA build preconfigured with the disposable host.
Its saved attempts stayed complete across reopen. The simulator verified the host page
and both warm and cold links.

[Mac notifications](../../docs/qa-evidence/phase4-mac.md) reached Notification Center.
Two real progress banner clicks opened the correct host. The final verdict replaced
progress once, with no stale countdown on reopen. The verdict click was simulated.
[Daemon notifications](../../docs/qa-evidence/phase4-notifications.md) reached a local
HTTP receiver. Delivery through ntfy to a phone and a physical notification tap
remain unverified.

- [x] Run [3.9](#39-host-update-notifications) on a Mac and a paired mobile device with
      the app foregrounded, backgrounded and reopened. Cover local and remote initiation,
      countdown, deferral, installation, failure and retry on disposable hosts.
- [x] Capture notification delivery and tap routing. Verify the correct host, one current
      prompt per update and no stale countdown after completion. Record OS versions,
      notification permissions and any delivery restrictions in the [QA evidence](../../docs/qa.md).

### 4.4 Remaining feature gaps (P1)

[Mouse checks](../../docs/qa-evidence/phase4-mouse.md) distinguish xterm-generated SGR
bytes from unsupported raw messages. Both routed PTYs and an older RS host accepted
the encoded input after resize. Keep the raw capability off.

- [x] Start with raw terminal mouse input from [2.5](#25-send-input-and-resize). Compare
      TS and RS with mouse reporting on and off. Test press, motion and release after
      resize, and confirm selection and scrolling still work outside reporting mode.
- [x] Verify delivery through the emulator and a real PTY before advertising support.
      Check old and routed hosts. Keep unavailable features gated. Give each remaining
      difference a reproduction, a disposition and a verification case.

### 4.5 Upstream regression coverage (P1)

The [regression map and negative control](../../docs/qa-evidence/phase4-recovery.md)
cover the unattended cases separately from live providers and devices.

- [x] Extend the existing [continuous parity checks](../../docs/upstream-sync.md#continuous-parity)
      with the deterministic cases from 4.1–4.4. Map incoming changes in shared behavior
      to a test, a recording or a documented exception. Keep account and device requirements
      out of the unattended suite.
- [x] Demonstrate that a deliberate mismatch fails the candidate check and identifies
      the case, destination and first divergent state. Remove the mismatch and verify
      the final candidate passes. Report skipped coverage separately from passes.

### 4.6 Performance baseline (P2)

The [Linux baseline](../../docs/qa-evidence/phase4-performance.md) uses eight matched
pairs. Timings end at decoded client state and exclude painting. The budgets guide
manual review. Automated thresholds stay off.

- [x] Repeat the [3.2 workloads](#32-establish-live-update-tests) on both daemons with
      matched hardware, fixtures and network conditions. Include cold and warm starts,
      large timelines, terminal bursts and reconnects.
- [x] Record sample counts, RPC and byte counts, median and p95 user-visible latency,
      CPU time and peak resident memory. Separate daemon and client costs. Repeat noisy
      runs and set regression budgets from measured variation. Link reproducible regressions
      to an owning operation before enabling automated thresholds.

## Phase 5 tasks

Use the [TS reference and recorded exceptions](../DAEMON-SPEC.md#ground-rules).
For each completed check, link the tested revisions, reproduction commands, results
and remaining differences here. Leave unverified work open.

### 5.1 Timeline performance

See the [timeline evidence](../../docs/qa-evidence/phase5-history.md) and
[rendering evidence](../../docs/qa-evidence/phase5-rendering.md) for focused
checks and the eight paired performance runs. The results are recorded there.

The [Phase 4 benchmark](../../docs/qa-evidence/phase4-performance.md) measured RS
p95 of 114.29 ms for `timeline` and 160.01 ms for `pages`. The provisional targets
are **58 ms** and **68 ms** respectively, based on the TS measurements. Review
these against repeat runs and report any miss with the measured cause.

- [x] Profile `agent.timeline.get` and `agent.timeline.page` from history lookup
      through projection, serialization, transfer and client decode. Measure rows,
      bytes, calls and time per stage. Remove repeated reads and projection work.
- [x] Repeat the original walk and add a matched fixture with identical projected
      rows, payloads and 32-row limits. Aim for **at most four calls** only on the
      matched four-page fixture. Account for the extra RS tool and plan rows in
      the original 14-call walk. Verify every row in order across page boundaries.
- [x] Trace reconciliation in `timeline/store-timeline-owner.rust.ts` and the
      shared [timeline replica](../../docs/timeline-sync.md). Reduce redundant
      merges and renders. Exercise older-page loads during streaming, replay and
      rewind. Check revisions, row identity, scroll position and final contents
      against authoritative history, including retired rows. See the linked
      [history](../../docs/qa-evidence/phase5-history.md) and
      [rendering](../../docs/qa-evidence/phase5-rendering.md) evidence.
- [x] Repeat the eight paired runs with the Phase 4 sampling and resource metrics.
      Report before and after median and p95 for both workloads. Separately trace
      the app from opening history to visible rows and from requesting older rows
      to a stable viewport. Record render counts and frame times on the same build
      configuration and hardware. Keep paint out of the decoded-state timings.
      Update the linked [history](../../docs/qa-evidence/phase5-history.md) and
      [rendering](../../docs/qa-evidence/phase5-rendering.md) evidence with those
      measurements.

### 5.2 Feature completeness

See the [client parity audit](../../docs/qa-evidence/phase5-features.md) and its
linked archive, project, provider, plugin, history, and rendering evidence. The audit
accounts for all 283 public client members: 141 adapter class members, four
empty answers and 138 unsupported fallbacks. Ten RS extensions are listed
separately. The adapter probe covered all 138 effective fallbacks and four
empty answers and observed no unexpected wire writes; the populated-host archive
probes also verified actual archive writes and database state. The headless
Chrome run and focused plugin and forge tests verify additional user-visible
outcomes. See the [feature audit](../../docs/qa-evidence/phase5-features.md),
[plugin evidence](../../docs/qa-evidence/phase5-plugins.md),
[forge evidence](../../docs/qa-evidence/phase5-forge.md) and
[archive evidence](../../docs/qa-evidence/phase5-archives.md).

- [x] Reconcile the current TS public client and SDK namespaces with
      `src/old-methods.ts`, adapter implementations, RS commands and topics, and
      app callers in both builds. Include gated and unreachable paths, subscriptions,
      sends and features missing from either surface. Publish counts and a per-member
      mapping that accounts for every entry, including native replacements. See the
      [member audit](../../docs/qa-evidence/phase5-features.md).
- [x] Inspect `src/unsupported.ts`, `src/absent.ts`, the `src/index.ts` namespace
      proxy and inline fallbacks in the adapter, app and daemon. Trace rejected
      calls, false probes, silent no-ops, swallowed errors and empty or synthetic
      successes. Test with populated data and observe actual effects of writes.
      The fallback probe covers all effective fallback results and no-wire
      behavior; populated-host archive probes checked actual writes and persisted
      database state. See the linked audit and archive evidence.
- [x] Give each difference a reproduction and disposition. Link the equivalent
      implementation or the design decision for an intentional difference, such
      as jj-specific actions. A missing implementation or disabled probe alone
      does not establish an exception. Keep unresolved differences open. See the
      per-member dispositions and concrete open cases in the linked audit.
- [ ] Implement every confirmed shared gap through the daemon, adapter and app.
      Verify results, effects, live updates and failure behavior against TS with
      [shared scenarios](../../docs/parity-scenarios.md) and focused app checks.
      Reconcile the inventory below with the final audit. Account for every
      remaining unsupported or empty path and verify its user-visible behavior.
      The populated Chrome run verifies current host, device, project, workspace,
      agent, terminal and file UI outcomes. Plugin tests verify empty-catalog
      readiness, native controls and browser-handler outcomes; forge tests verify
      no-remote and restored-PR states. The 11 focused PR, command-center and jj
      cases passed, and the RS app comparison is clean. Phase 4 recovery and
      provider scenarios, plus Phase 5 history, script and archive tests, cover
      their named behaviors.
      Remaining user-visible checks are live GitHub permission changes and a real
      auto-merge, automatic pasted-link attachment without a checkout remote,
      concurrent agent-state changes during Mark as unread, and rendered archive
      screens. The provider runs use scripted fixtures; live vendor sessions are
      outside this app parity check.
      TS CLI and external SDK calls have no RS app caller; MCP and desktop proxy
      calls are out-of-app. The disabled JS plugin gallery and browser automation
      are intentional RS limits with their empty or no-op results verified. Root
      typecheck passed on `27bfe090` and lint on `7af780aa`. See
      [feature outcomes](../../docs/qa-evidence/phase5-features.md#populated-web-host),
      [forge limits](../../docs/qa-evidence/phase5-forge.md#remaining-differences-and-manual-checks),
      [project limits](../../docs/qa-evidence/phase5-projects.md) and
      [plugin limits](../../docs/qa-evidence/phase5-plugins.md#legacy-app-surfaces).

### 5.3 Architecture cleanup

The [cleanup evidence](../../docs/qa-evidence/phase5-cleanup.md) records caller
ownership for the RS override pairs, generated-client contract reuse,
project-update ownership and completed background-work consolidation. Archive
heads now have a shared sync owner; see [archive evidence](../../docs/qa-evidence/phase5-archives.md).

- [x] Trace the [RS overrides](#rs-overrides), adapter wrappers, legacy client
      surface and parallel TS and RS implementations to their callers. Identify
      the owner of each shared behavior and the contract requiring each split.
      See the caller and resolution review in [cleanup evidence](../../docs/qa-evidence/phase5-cleanup.md#caller-and-resolution-review).
- [x] Consolidate duplicate behavior under that owner. Remove redundant adapters,
      dead code and obsolete compatibility paths after checking generated and
      dynamic callers, platform resolution and [version compatibility](../../docs/protocol-compatibility.md).
      Preserve required wire contracts and host capability gates. Completed
      consolidations are listed in [cleanup evidence](../../docs/qa-evidence/phase5-cleanup.md#phase-53-changes-and-remaining-checks).
- [x] Update the override and command tables. Link removed paths to their surviving
      owner or evidence of disuse. Verify both app resolutions, affected behavior
      and retained compatibility cases with focused checks, typecheck and lint.
      Metro resolution passed 200/200; adapter tests passed 160/160; five archive
      projection tests passed; adapter and app typechecks passed. The Rust check
      passed on `32f1f3a8`; final typecheck passed on `27bfe090` and lint on
      `7af780aa`. See [archive evidence](../../docs/qa-evidence/phase5-archives.md)
      and [cleanup evidence](../../docs/qa-evidence/phase5-cleanup.md#checks).

## RS overrides

The app resolves these modules only for RS. Keep shared screens and actions above the
boundary. Remove the override once both builds share the listed contract.

| RS override module                                    | Shared owner and RS-only contract                                                                                                                          |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `background-work/host.rust.ts`                        | Shared background-work consumers use replacement `agent.tasks` snapshots; stop requires `can_stop`.                                                        |
| `file-panels/file/daemon-session.rust.ts`             | Shared file panel owns presentation; RS uses `fs.file` and reopens a deleted file when it returns.                                                         |
| `git/checkout-diff-observation.rust.ts`               | Shared checkout diff view; RS refreshes `jj.diff` from operation changes without a TS diff stream.                                                         |
| `git/checkout-status-read.rust.ts`                    | Shared status consumers; RS borrows live `jj.status` for one-shot reads.                                                                                   |
| `git/use-status-query.rust.ts`                        | Shared checkout query cache; RS populates it from `jj.status`.                                                                                             |
| `git/workspace-actions.rust.tsx`                      | Shared workspace actions; RS adds jj actions beside archive.                                                                                               |
| `i18n/workspace-terms.rust.ts`                        | Shared workspace labels; RS selects jj workspace and bookmark terms.                                                                                       |
| `panels/diff-panel-tree.rust.tsx`                     | Shared diff panel shell; RS renders jj changes in place of Git staging.                                                                                    |
| `panels/use-workspace-setup-snapshot.rust.ts`         | Shared setup panel; RS combines live setup logs and workspace metadata.                                                                                    |
| `runtime/directory-sync/agent-feed.rust.ts`           | Shared directory store; RS joins agent, attention and placement feeds.                                                                                     |
| `runtime/directory-sync/legacy-client.rust.ts`        | Shared directory orchestration; prevents TS-only directory RPCs from entering the RS bundle.                                                               |
| `runtime/directory-sync/script-status-source.rust.ts` | Shared script status store; RS holds inventories only for demanded workspaces and reuses terminal state.                                                   |
| `runtime/directory-sync/workspace-feed.rust.ts`       | Shared workspace directory; RS composes it from six topics.                                                                                                |
| `runtime/frame-codecs.rust.ts`                        | Shared client lifecycle; codec negotiation stays with the RS transport.                                                                                    |
| `runtime/host-discovery.rust.ts`                      | Shared host runtime; RS keeps entry subscriptions stable while learning cluster identities.                                                                |
| `runtime/replica-cache/legacy-cleanup.rust.ts`        | Shared replica-cache owner; RS skips cleanup for TS-only replica storage.                                                                                  |
| `sync/open-archive.rust.ts`                           | Shared sync registry owns archive snapshots; RS derives heads from held directory topics and pages older workspaces through the gated archive-list cursor. |
| `terminal/directory.rust.ts`                          | Shared terminal directory; RS joins terminal collection with workspace paths and attention.                                                                |
| `terminal/runtime/terminal-stream-controller.rust.ts` | Shared terminal view; RS resumes binary output at the emulator's consumed byte offset.                                                                     |
| `timeline/store-timeline-owner.rust.ts`               | Shared timeline replica; RS resumes by revision and pages history independently of live delivery.                                                          |

## Imports

| Specifier                                                     | Files | Used for                                                                                |
| ------------------------------------------------------------- | ----- | --------------------------------------------------------------------------------------- |
| `@getpaseo/client/internal/daemon-client`                     | 225   | `DaemonClient`, its config, errors, and payload types                                   |
| `@getpaseo/client`                                            | 57    | `OwnedSubscription`, `SubscriptionObserver`, `DiffState`, `DiffEntry`, `createPaseoApi` |
| `@getpaseo/client/internal/daemon-client-transport-types`     | 6     | `WebSocketFactory`                                                                      |
| `@getpaseo/client/internal/daemon-client-websocket-transport` | 3     | `defaultWebSocketFactory`, `nativeWebSocketFactory`                                     |
| `@getpaseo/client/internal/hosts`                             | 1     | `createHostChannelTransport` (connected hosts routed through an origin)                 |

## Connection and hosts

| What                                                                                                 | Where                                                               | Adapter                                                                                                                                                                                                                                                                                           |
| ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Build a client per saved host (direct, relay, desktop socket)                                        | `runtime/host-runtime.ts:605-650`                                   | `new DaemonClient({url, password, ...})`. The password carries the Rust client token                                                                                                                                                                                                              |
| Routed hosts (`createHostChannelTransport(origin, serverId, ...)`)                                   | `runtime/host-runtime.ts:608, 667-680`                              | Shares the origin socket and sets `host` on every call and `sub`                                                                                                                                                                                                                                  |
| Host directory (was `observeHosts`)                                                                  | `runtime/host-discovery.rust.ts`, used by `runtime/host-runtime.ts` | The entry’s `hosts` topic includes itself and reachable routes. A build or `upgrade_marker` change invalidates the destination’s status, even on a same-build trial verdict.                                                                                                                      |
| `connect`, `subscribeConnectionStatus`, `getLastServerInfoMessage`, `lastError`, `authFailureReason` | `runtime/host-runtime.ts`                                           | `hello`/`welcome`, then `host.info` mapped to `server_info`                                                                                                                                                                                                                                       |
| Host updates                                                                                         | `runtime/host-update-notices.tsx`, `screens/settings/host-page.tsx` | Read destination `daemon.status` for `instance`, build digest and `last_upgrade`. Only offer `daemon.update.apply` when the destination’s `daemon.update.check` reports `available`, `latest` and `can_apply`. A local Mac countdown owns its prompt. Opening a notice never updates the cluster. |

## Workspaces and agents lists

| What                                                             | Where                                                                               | Adapter                                                                                                                                                                                                 |
| ---------------------------------------------------------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Workspace directory (was `observeWorkspaces`, `fetchWorkspaces`) | `runtime/directory-sync/workspace-feed.rust.ts`                                     | Not in the adapter: the app's subscription store holds `workspaces`, `projects`, `agents`, `attention`, `terminals` and `workspace.setups` through `view-models/workspace.ts`                           |
| Agents directory                                                 | `runtime/directory-sync/agent-feed.rust.ts`                                         | The store holds `agents`, `attention`, `workspaces` and `projects`. Agent rows include `last_usage`, session metrics, controls and pending requests. Share `provider.list {probe:false}` across agents. |
| Open archive                                                     | `sync/open-archive.rust.ts`, called by `sync/host-store.ts`                         | RS archive heads derive from held directory topics; older pages use the archive-list cursor. See [archive evidence](../../docs/qa-evidence/phase5-archives.md).                                         |
| `createWorkspace`                                                | `screens/new-workspace-screen.tsx:392`, `components/workspace-setup-dialog.tsx:107` | `workspace.create_local` or `workspace.create` (`idempotencyKey` as its `op` param), then `agent.create`                                                                                                |
| `addProject`, `emptyProjects`                                    | `hooks/use-open-project.ts`, `add-project-flow/`                                    | `project.open`; projects with no workspace are listed as `emptyProjects`                                                                                                                                |

## Agent loop

| What                                                                      | Where                                                                                 | Adapter                                                                                                                                                                                         |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `observeTimeline(agentIds, {cursors})` -> `agent_stream`                  | `contexts/session-context.tsx:300`                                                    | Not supported: Rust builds hold `agent.timeline {id}` in the subscription store (`timeline/store-timeline-owner.rust.ts`), which replaces the viewed-timeline owner                             |
| `fetchAgentTimeline`                                                      | `hooks/use-agent-initialization.ts:40`, `screens/workspace/workspace-screen.tsx:2227` | Not supported: `HostRuntimeStore.fetchAgentTimeline` goes to the store owner, which pages older items with `agent.timeline.page`                                                                |
| `observeEvents([...])`: attention, status                                 | `contexts/session-context.tsx:378-460`                                                | Events generated by the adapter, sent to every feed; permission request/resolved are not sent (see pending permissions)                                                                         |
| Prompt (`sendAgentMessage`)                                               | `composer/index.tsx:1620-1700`                                                        | `agent.prompt`                                                                                                                                                                                  |
| Cancel                                                                    | `contexts/session-context.tsx:641`                                                    | `agent.cancel`                                                                                                                                                                                  |
| Pending permissions (`pendingPermissions`)                                | agent snapshots, `contexts/session-context.tsx`                                       | Use the authorized directory row’s `pending_permissions[].review`. Resolution replaces the pending set without a timeline scan.                                                                 |
| Permissions (`respondToPermissionAndWait`)                                | `agent-stream/view.tsx:1566-1596`                                                     | `agent.permission.decide` accepts the request ID and decision. CLI callers can still use `agent.permission.respond`.                                                                            |
| `setAgentOptions`, `setAgentThinkingOption`; agents' `controls`/`options` | `composer/agent-controls/index.tsx`                                                   | `agent.set_option` or Codex `agent.set_model`. The `agents` topic delivers controls after local and remote changes.                                                                             |
| `importAgent`, `fetchRecentProviderSessions`                              | `components/import-session-sheet.tsx`                                                 | `agent.import`; `agent.sessions.list` per non-archived workspace from `workspace.list`                                                                                                          |
| `refreshAgent`                                                            | `hooks/use-unarchive-agent.ts`, workspace screen                                      | `agent.unarchive` when archived, else `agent.get`                                                                                                                                               |
| `updateAgent` (rename), `deleteAgent`                                     | tab menu, agent history                                                               | `agent.rename` (labels dropped), `agent.delete`                                                                                                                                                 |
| `closeItems`                                                              | `screens/workspace/workspace-bulk-close.ts`                                           | `agent.archive` and `terminal.session.close` per id                                                                                                                                             |
| `fetchAgentHistory`                                                       | `hooks/use-agent-history.ts`                                                          | `agent.list`, `workspace.list`, `project.list`, archived included, one page; `search` filtered locally                                                                                          |
| `clearAgentAttention`                                                     | `hooks/clear-agent-attention.ts`                                                      | `attention.mark_read` with agent IDs or, for `clearWorkspaceAttention`, workspace IDs                                                                                                           |
| Background work                                                           | `background-work/host.rust.ts`, `plugins/server-channel.ts`                           | The app shares `agent.tasks {id}` snapshots and replacement deltas through the store. Stop uses `agent.task.stop` only with `can_stop: true`. Plugins retain the adapter list and observe APIs. |

## Terminals

| What                                                                    | Where                                                                                                                     | Adapter                                                                                                                                              |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| Terminal list (was `observeTerminals`, `listTerminals`)                 | `terminal/directory.rust.ts`, used by `data/push-router.ts`, `plugins/client-state/terminals.ts`, terminal tabs and panel | App: `terminals`, `workspaces`, `attention` topics through `view-models/terminal.ts`; not in the adapter                                             |
| `createTerminal`, `killTerminal`, `sendTerminalInput`, `renameTerminal` | `terminal/commands.ts`                                                                                                    | `terminal.session.create`, `terminal.session.close`, `terminal.input`, `terminal.resize`, `terminal.palette`, `terminal.session.rename`              |
| Terminal stream (was `observeTerminal`)                                 | `terminal/runtime/terminal-stream-controller.rust.ts`                                                                     | App: `terminal.output` through `rustTopicSource()`, resumed with `from` at the emulator's byte offset; not in the adapter                            |
| Terminal `activity`                                                     | terminal tabs                                                                                                             | App: `view-models/terminal.ts` maps `Terminal.activity` (`running`, `needs_input`); `terminal_waiting` attention at an idle prompt shows as finished |
| `captureTerminal`                                                       | no app call site                                                                                                          | Not supported                                                                                                                                        |

## jj

The workspace's version control is jj ([docs/jj.md](../../docs/jj.md)). The app reads `jj.*` itself
over `rustTopicSource()` (`packages/app/src/rust-v2/hooks.ts`); the adapter maps none of the old
checkout actions.

| What                                                                                                                                                                                                                                                           | Where                                                                                          | Adapter                                                                                                                                                   |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Diff (was `observeDiff`)                                                                                                                                                                                                                                       | `git/checkout-diff-observation.rust.ts` via `data/push-router.ts`                              | One `jj.diff` read per distinct workspace and operation on `jj.status`. Coalesce superseded reads and discard results for a replaced checkout.            |
| Checkout status of a mounted checkout                                                                                                                                                                                                                          | `git/use-status-query.rust.ts`                                                                 | App: the workspace's `jj.status` topic through `view-models/git-status.ts`; not in the adapter                                                            |
| One-shot checkout status (was `getCheckoutStatus`)                                                                                                                                                                                                             | `git/checkout-status-read.rust.ts` (`checkout-status-cache.ts`, `worktree-archive-warning.ts`) | Not in the adapter: the store's `jj.status` topic, held until live                                                                                        |
| `createProjectDirectory`                                                                                                                                                                                                                                       | add project, new folder                                                                        | `project.create`                                                                                                                                          |
| `getBranchSuggestions`                                                                                                                                                                                                                                         | new-workspace ref picker                                                                       | `jj.bookmarks`: local bookmarks, then remote ones as `name@remote`                                                                                        |
| `createWorkspace` (worktree source)                                                                                                                                                                                                                            | new workspace                                                                                  | `workspace.create {on, bookmark}`: `on` is the ref picked, `bookmark` the new branch name, or the local bookmark checked out                              |
| `checkoutCommit`, `checkoutPush`, `checkoutPull`, `checkoutMerge`, `checkoutMergeFromBase`, `checkoutRefresh`, `checkoutDiscardChanges`, `checkoutSwitchBranch`, `stashSave`, `stashPop`, `listCheckoutCommits`, `getCommitFileDiff`, `setWorkspaceBaseBranch` | git actions, commits list, branch and base pickers                                             | Not supported. Their feature flags (`commitsList`, `checkoutRefresh`, `checkoutDiscardChanges`, `workspaceBaseBranch`) are off; the jj views replace them |

## Providers, files and scripts

| What                                                                                                                                                                          | Adapter                                                                                                                                                                                                                                                                         |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `getProvidersSnapshot`, `refreshProvidersSnapshot`, `listProviderModels`, `listProviderModes`, `listAvailableProviders`; agents' `availableModes`                             | `provider.list`, cached per client                                                                                                                                                                                                                                              |
| Workspace files (`host-files/operations.ts`)                                                                                                                                  | `src/files.ts` sends `cwd` and `path` directly to file and entry commands                                                                                                                                                                                                       |
| Open files (`file-panels/file/daemon-session.rust.ts`)                                                                                                                        | Not in the adapter: the app's subscription store holds the `fs.file` topic; a `not_found` close is `missing` and the store reopens it                                                                                                                                           |
| `uploadFile` (`attachments/upload.ts`)                                                                                                                                        | Stage attachments via `file.upload` and `file.upload.finish` on the connection’s binary channel.                                                                                                                                                                                |
| `getDaemonStatus`, `collectDiagnostics`                                                                                                                                       | `daemon.status`                                                                                                                                                                                                                                                                 |
| `addProject`, `removeProject`, `cloneGithubProject`                                                                                                                           | `project.open`, `project.remove`, `project.clone.github` from `hooks/clone-project.ts`. The app follows the `clone` topic.                                                                                                                                                      |
| `getAgentSkillsStatus` and the skill actions                                                                                                                                  | `skill.list`, `skill.select`, `skill.uninstall`                                                                                                                                                                                                                                 |
| `getNotifyConfig`, `setNotifyConfig`, `getNotifySubscribeUrl` (`rust-host/ntfy-section.tsx`, gated on `features.ntfyNotifications`); `registerPushToken` is a no-op           | `notify.config.get`, `notify.config.set`, `notify.subscribe_url`                                                                                                                                                                                                                |
| `getGroqKeyStatus`, `setGroqKey` (`rust-host/daemon-section.tsx`); `setGroqKey` re-reads `host.info` and re-sends server_info                                                 | `groq.key.status`, `groq.key.set`                                                                                                                                                                                                                                               |
| `getProjectTrustStatus`, `trustProject(path, {hash})` (`rust-host/project-trust-callout-source.tsx`, gated on `features.projectTrust`)                                        | `project.trust.status`, `project.trust` with the reviewed `hash` (required); a trusted status clears leftover `project_untrusted`; the untrusted list is `project_untrusted` items of the store's `attention` topic (`rust-host/use-untrusted-projects.ts`), not in the adapter |
| `createPermissionGrant`, `listPermissionGrants`, `revokePermissionGrant` (`permission-grants/`, gated on `features.permissionGrants` from the `permission_grants` capability) | `permission.grant.create`, `permission.grant.list`, `permission.grant.revoke`, called on the granted agent's host                                                                                                                                                               |
| `readProjectConfig`, `writeProjectConfig`                                                                                                                                     | `project.config.read` and `project.config.write`                                                                                                                                                                                                                                |
| `getDaemonConfig` (workspace and host settings)                                                                                                                               | `provider.list`, `provider.profiles.list` and `daemon.mcp_injection.get` when `mcp_injection_preference` is advertised; usage on with the `usage` capability.                                                                                                                   |
| `patchDaemonConfig` (Agent profiles, onboarding and host settings)                                                                                                            | `provider.profiles.replace`; `daemon.mcp_injection.set` when `mcp_injection_preference` is advertised. Older hosts keep the enabled default and reject MCP preference changes.                                                                                                  |
| `applyAgentConfig` (profile picker on a running agent)                                                                                                                        | `agent.config.apply`.                                                                                                                                                                                                                                                           |
| `getDirectorySuggestions`                                                                                                                                                     | `file.search` with a working directory, `fs.suggest` without one                                                                                                                                                                                                                |
| `startWorkspaceScript`; script status (was `listWorkspaceScripts`, `script_status_update`) in `runtime/directory-sync/script-status-source.rust.ts`                           | `script.start` starts a terminal. See `workspace_scripts` above. A normal terminal change makes no script requests.                                                                                                                                                             |
| `runWorkspaceSetup` (`panels/setup-panel.tsx`); a workspace's `setupStatus`; the setup snapshot (was `observeWorkspaceSetup`, `fetchWorkspaceSetupStatus`)                    | `workspace.setup.run`; `setupStatus` from the `workspace.setups` topic; the snapshot is not in the adapter: `panels/use-workspace-setup-snapshot.rust.ts` holds the `workspace.setup` topic (`view-models/workspace-setup.ts`)                                                  |

## v2 screens

`rust-v2/` (fork, handoff and rewind, the prompt queue, threads, checkpoints, pull requests, moving
a workspace, archive undo) call the daemon through `rust-v2/source.ts` (`useRustSource`,
`callRust`) and hold topics in the subscription store. None of it is in the adapter. On the
TypeScript daemon the source is null and these surfaces are hidden. The cluster list (`clusters/`)
keeps each cluster's entry host as a saved host in `runtime/host-runtime.ts`.

## Plugins and usage

| What                                                                                            | Where                                                                                                                       | Adapter                                                                                                                                                                                                                                                            |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `listUsageReports(options, onReport)`; `features.usageSources` and the config's `usage.enabled` | `usage/queries.ts:96`, `usage/setting.ts`                                                                                   | `usage.list {force?, ids?, agent_id?}`. Each `usage.report` event on the call (`{id, event, data}`) goes to `onReport`, then the answer's `reports` are returned; snake_case keys become camelCase. Both flags only while `host.info` lists the `usage` capability |
| `listPlugins`                                                                                   | `plugins/plugin-list.ts` (JS catalog gate `pluginManagement` remains off for RS; native list uses `nativePluginManagement`) | `plugin.list`; `path` is empty. Native `ok`, `failed`, or `stopped` is retained as `nativeStatus`; shared status preserves `enabled` and `failed` meanings.                                                                                                        |
| `enablePlugin`, `disablePlugin`, `reloadPlugin`, `getPluginLogs`                                | `rust-host/daemon-section.tsx`, gated on `nativePluginManagement`                                                           | `plugin.enable`, `plugin.disable`, `plugin.reload`, `plugin.logs`; lifecycle calls fetch fresh `plugin.list` state. Logs are rendered as text.                                                                                                                     |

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
| `features.groqTextToSpeech`, `features.groqSpeechToText` (Rust-only)                    | `screens/settings/voice/voice-page.tsx`                                      | Set while `host.info` lists `speech.groq`: the Voice page offers Groq for dictation (`dictation.stt`) and voice mode speaking (`voiceMode.tts`) and listening (`voiceMode.stt`), on the host's Groq key (`groq.key.*`)                                                                                                                                                            |
| `getDaemonConfig` / `patchDaemonConfig` `features`, `envOverrides`; local speech models | `screens/settings/voice/`                                                    | `speech.settings.get` / `speech.settings.patch {patch}` (server_info re-sent after a patch); `speech.local_models.*`                                                                                                                                                                                                                                                              |

## Remaining client surface

Use the [Phase 5 parity audit](../../docs/qa-evidence/phase5-features.md) for the
current 283-member reconciliation, grouped into implemented members, empty
answers, and fallbacks. That audit owns the per-member disposition and names
the app surface, native replacement, feature gate, or design decision.

The remaining generic adapter behavior lives in `src/absent.ts`,
`src/unsupported.ts`, and the proxy builder in `src/index.ts`. Keep those
mechanics in code and update the parity audit when a member changes disposition.
The typed `createPaseoApi` adapter delegates its supported methods and rejects
unsupported namespaces; the TS CLI and external SDK continue using the TS
client.

One live consolidation candidate remains in DirectorySync: TS hosts still use
`observeProjectUpdates`, while RS gets project changes through
`runtime/directory-sync/workspace-feed.rust.ts`. Keep the TS fallback until the
host-feed contract supports both builds; then remove the legacy observer and
its selector together. The verified switch and tests are in
[cleanup evidence](../../docs/qa-evidence/phase5-cleanup.md#project-updates).
