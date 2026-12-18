# Phase 5 project and workspace actions

The [TypeScript workspace cases](../../packages/server/src/server/session.workspaces.test.ts)
and [project discovery](../../packages/server/src/server/project-suggestions.ts)
supply the reference. The [daemon spec](../../rust/DAEMON-SPEC.md#31-projects)
and [jj decisions](../jj.md) limit which folders RS can open.

| Shared action         | RS check                                                                                                                                                                                                                                                              | Remaining difference                                                                                                                             |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| Edit project name     | Rename trims input and publishes a project upsert. Reset with null or whitespace restores the stored name. A fresh list and live project and workspace descriptors show the same override.                                                                            | A rename stays local to the selected host. Existing clients see the effective name.                                                              |
| Mark workspace unread | The newest eligible read root gets attention. The test skips a running agent, a same-workspace child and a permission request, accepts a child with a parent elsewhere, restores both error and finished badges, and checks read clearing and the no-candidate error. | The daemon reads agent state from the runtime before its attention transaction. Agent-state changes concurrent with the request were not tested. |
| Suggest projects      | The daemon groups recent sessions by canonical root and excludes open projects, missing directories and Git folders without jj. The adapter maps dates, provider errors and request IDs.                                                                              | RS scans local Claude Code and Codex transcripts. Other providers lack discovery here. A secondary jj workspace counts toward its main checkout. |

The [selection table](../../rust/DAEMON-SPEC.md) excludes icons and repository
search. The clone tab checks `workspaceGithubRepositorySearch` and accepts a
URL or owner/repo on RS. Project settings check `projectCustomIcon` separately
from name edits. Neither capability is advertised.

## 5.3 Device sessions and activity

[SessionProvider](../../packages/app/src/contexts/session-context.tsx) mounts
heartbeat and Expo registration only for TS. The sole production caller of
`sendHeartbeat` is the activity tracker. RS now skips its focus subscriptions,
native and web input listeners, 5-second Electron idle poll and 15-second
heartbeat. App visibility, local activity reporting and socket liveness retain
their independent owners. The [notification decision](../../rust/DAEMON-SPEC.md#55-push-notifications-and-attention)
uses ntfy. [The RS notifier](../../rust/crates/extras/src/notify.rs) checks
watched terminals and whether agent attention remains after a grace period.

The [shared Devices schema](../../packages/protocol/src/daemon-clients.ts)
has no focus or idle fields. The adapter maps `daemon.clients.list` and the
`daemon.clients` topic through the same session projection and generated
`ClientSession` type. RS lists individual connections and has no separate
internal-session filter. The adapter test compares a snapshot from each
path and checks current-session identity.

## Reproduce

On 2026-12-18, `packages/app/src/view-models/workspace.test.ts` passed 20/20
tests, covering workspace actions and archive list projection. The adapter
suite passed 160/160, including archive capability gating and cursor behavior.
The Rust workspace archive test and five focused archive projection tests also
passed; see [archive evidence](phase5-archives.md). The app tests use the shared
test WebSocket and view model; no live populated-host pass was run.

Run the focused checks from the repository root.

```sh
(cd rust && paseo-build exec -- cargo test -p paseo-workspaces --lib project_actions)
(cd rust && paseo-build exec -- cargo test -p paseo-agents --test lifecycle sessions_list_reads_provider_transcripts)
(cd packages/app && paseo-build exec -- npx vitest run src/view-models/workspace.test.ts --bail=1)
paseo-build exec -- npx vitest run --root rust/app-adapter test/adapter.test.ts --bail=1
```

These checks exercise isolated registries, temporary transcript folders, a
test WebSocket server and the app view model. They do not cover a live
populated-host integration or live provider accounts.
