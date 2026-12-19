# Phase 5 client boundaries

## Caller and resolution review

On 2026-12-18 I scanned imports in `packages/app/src` with TypeScript's
`preProcessFile`, normalized relative and `@/` paths, and checked value uses
in the callers below. Every [override](../../rust/app-adapter/INVENTORY.md#rs-overrides)
has both a base file and a production caller using the unsuffixed name. Type-only
imports from a sibling base file disappear at bundle time. No override pair
can be deleted wholesale on evidence of disuse.

| App caller under `packages/app/src`                                                          | Binding and ownership                                                                                                                                                                                                                                                                                     |
| -------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `panels/agent-tracks.tsx` via `background-work/index.tsx`                                    | `createHostBackgroundWorkModel` supplies list and observation on TS or replacement task snapshots on RS. Keep the model's stop action and host permission check common.                                                                                                                                   |
| `file-panels/file/hook.ts`                                                                   | `createDaemonFileSession` owns file observation. RS must reacquire a deleted file. Both RS reads and subscriptions use the adapter's `file-wire.ts` for MIME, kind and time conversion.                                                                                                                   |
| `data/push-router.ts`                                                                        | `observeCheckoutDiff` tracks a TS stream or refreshes a jj diff on operation changes. `observeTerminalDirectory` shares the router but has a separate lifetime.                                                                                                                                           |
| `git/checkout-status-cache.ts`, `git/worktree-archive-warning.ts`, `git/use-working-diff.ts` | `readCheckoutStatus` settles and releases after one result. `useCheckoutStatusQuery` stays live. Both RS paths already use `watchCheckoutStatus` and the shared cache.                                                                                                                                    |
| `screens/workspace/workspace-screen.tsx`, `panels/diff-panel.tsx`, `i18n/resources/en.ts`    | `WorkspaceActions`, `changesTreePanelOverride` and `usesJj` select actions, a tree and terms independently. TS's null tree lets the Git panel render.                                                                                                                                                     |
| `panels/setup-panel.tsx`                                                                     | `useWorkspaceSetupSnapshot` selects the same store entry. TS progress events and RS setup plus workspace metadata have different cleanup and error handling.                                                                                                                                              |
| `runtime/directory-sync/index.ts`                                                            | `createAgentFeed` and `createWorkspaceFeed` return null on TS to select the legacy client. The corresponding RS factories hold the topics. `createScriptStatusSource` gives the same owner TS events and list results or RS inventory and terminal changes. Keep the legacy import boundary for TS calls. |
| `runtime/host-runtime.ts`, `utils/test-daemon-connection.ts`                                 | Both request `appFrameCodecConfig`. RS negotiates compression inside its transport. Only the runtime needs `observeHostDirectory` for route changes and `createStoreTimelineOwner` for the replica. RS history and live revisions have separate cursors.                                                  |
| `runtime/replica-cache/index.ts`                                                             | `clearLegacyReplicaCache` clears TS storage. The RS no-op prevents the TS cleanup module from loading.                                                                                                                                                                                                    |
| `sync/host-store.ts`                                                                         | `openArchive` delegates TS resources to client sync. RS joins held directory topics for archive heads only. The host store still owns capability checks, foreground activity and detachment.                                                                                                              |
| `screens/workspace/terminals/use-workspace-terminals.ts`, `components/terminal-pane.tsx`     | `listTerminalDirectory` reads the inventory. `TerminalStreamController` owns attachment and resumption. Identical exit status fields do not imply interchangeable TS stream and RS byte cursors.                                                                                                          |

[Metro](../../packages/app/metro.config.cjs) tries local `.rust.*` first when
`APP_VARIANT=rust` or `PASEO_RS_ADAPTER=1`, then the normal platform chain,
including the custom web overlay. Its five client redirects match the
[adapter exports](../../rust/app-adapter/package.json). The extra
`internal/daemon-client-core` import belongs to `src/test/sync-host.ts`.
The [comparison config](../../rust/app-adapter/app-typecheck/tsconfig.json)
maps all five client entries but only explicitly redirects the local
`@/runtime/frame-codecs` alias. Its filtered diagnostic diff cannot prove
that Metro selected all 20 variants. The resolver checks below cover module selection. Screen coverage remains a separate check.

## Adapter ownership and dynamic callers

Use the [member audit](phase5-features.md) for the disposition of individual
methods and SDK namespaces. A search for direct calls misses these bindings.

- `runtime/host-runtime.ts` passes a transport factory carrying
  `Symbol.for("paseo.app-adapter.route")` from `hosts.ts`. The constructor
  extracts the origin and destination. Keep the marker and the throwing
  factory body. The factory rejects attempts to open a second transport for a routed host.
- `rust-host/adapter-build.ts`, `rust-host/et/zstd.ts`, `subscriptions/source.ts`
  and `rust-host/client.ts` read `RUST_DAEMON_ADAPTER`, `registerZstdDecoder`,
  `rustTopicSource` and the `RUST_HOST_METHODS` names through reflection.
  ET also re-exports the adapter's base64 helpers. The host wrapper parses
  replies. Method presence alone cannot establish host support.
- `plugins/server-channel.ts` binds observations to the current client and
  forwards other keys through `Reflect.get` and `Reflect.apply`. It and
  `screens/settings/connected-hosts-section.tsx` construct `createPaseoApi`.
  Keep SDK handle, promise and subscription failure shapes distinct.
  `nativePluginManagement` enables native settings separately from
  `pluginManagement`. Catalog sync reads `getPluginCatalog` before filtering
  plugin management. Removing that empty result would change startup behavior.
- The adapter installs empty answers first, then fills missing prototype
  members from `OLD_CLIENT_METHODS`. The [adapter test](../../rust/app-adapter/test/adapter.test.ts)
  compares those keys with `keyof OldDaemonClient` and checks runtime presence.
  Keep the list even for methods with no direct app call. Desktop automation
  registers a browser host, Git PR queries call `checkoutPrStatus`, and branch
  switching calls `stashList`. Their empty answers remain parity questions.

The facade delegates commands, files and schedules to `client-commands.ts`,
`files.ts` and `schedules.ts`. `subagents.ts` maps polled records while the
facade owns timing and event delivery. `connection.ts` owns transport state
and decoding. Keep wire conversion in `map.ts` and validation at input
boundaries. The generated RS `Methods` and `Topics` in
[api.ts](../../rust/client-ts/src/generated/api.ts) describe current payloads.
The app's [schema check](../../packages/app/src/subscriptions/wire.ts)
requires generated values to parse and permits broader input for version
drift. Removing those parsers or narrowing older optional fields would lose
[compatibility](../protocol-compatibility.md). Retain capability checks for
usage, project operations and provider features when sharing UI actions.

## Generated client contracts

The RS adapter now takes transport and owned subscription types from
[the TS transport](../../packages/client/src/daemon-client-transport-types.ts)
and [subscription contracts](../../packages/client/src/connection/owned.ts)
through [its declaration build](../../rust/app-adapter/old-client-types/tsconfig.gen.json).
The previous transport copy had already missed the optional `local` flag.
Keep the adapter entry points. Metro and both typecheck configurations resolve
them by name. Type-only exports let both builds use one declaration without
loading the TS client at runtime. RS still needs its own subscription producer
for snapshot delivery, errors and release on RS connections.

### Drift found by the RS app typecheck

The app comparison initially reported 20 diagnostics across archive stores,
image acquisition, branch suggestions and the agent directory even though
the adapter typecheck passed. The shared call sites exposed these differences.

- The app imports `ArchivedAgentHead`, `ArchivedWorkspaceHead` and
  `ARCHIVE_HEAD_LIMIT` before it learns a host's features. Both clients now
  re-export the same [protocol descriptors](../../packages/protocol/src/sync/resources.ts).
  All eight Metro configurations resolved this subpath from the adapter to
  `packages/protocol/dist/sync/resources.js`. Its only runtime dependency is
  `descriptor.js`, so it introduces no client import cycle.
- RS hosts advertising `archive_heads` support both live heads and older
  workspace pages. The [app projection](../../packages/app/src/sync/open-archive.rust.ts)
  shares the directory's holds. Workspaces must use the same timestamp and
  ID order as the daemon's exclusive cursor, including `created_at` for old
  records. A truncated title list requires host search even when every
  workspace fits in the head. [Archive search](../../packages/app/src/archived-workspaces/internal/host-search.ts)
  keeps recent listings on older hosts with `workspaceArchiveList` alone.
  The adapter forwards cancellation and rejects unsupported cursors so that
  paging cannot repeat the first page indefinitely.
- The [base branch picker](../../packages/app/src/git/workspace-base-branch-picker.tsx)
  needs exact Git refs and a setter. RS leaves `workspaceBaseBranch` off and
  returns an error for explicit `refMode: "exact"`. New workspaces still use
  local and remote jj bookmarks.
- [Image acquisition](../../packages/app/src/assistant-image/file-acquisition.ts)
  now sees the shared conditional read type. RS reads current bytes. Without
  a revision validator it cannot report a cache hit.
- The adapter now imports `FetchAgentsEntry`, fetch options and the single
  agent result from the TS declarations. History and single-agent reads keep
  rows with missing workspaces and return null placement. Search skips missing
  project fields. The [live directory](../../packages/app/src/view-models/agent.test.ts)
  has a separate tested convention for a workspace still missing from the
  feed. It temporarily groups the agent by workspace ID until the next join.

## Project updates

[DirectorySync](../../packages/app/src/runtime/directory-sync/index.ts) only
needs `project.update` when the client supplies no workspace feed. The
[RS feed](../../packages/app/src/runtime/directory-sync/workspace-feed.rust.ts)
holds `projects` alongside `workspaces` and rebuilds the directory when either
changes. The previous RS observer returned a handle that never delivered
anything. The remaining legacy entry point now rejects accidental use like
the other TS directory calls. TS continues to buffer project updates during
workspace hydration.

## Phase 5.3 changes and remaining checks

- [x] Reuse the TS transport and owned-subscription declaration sources in the
      RS adapter and keep only the RS subscription producer for RS snapshot delivery.
- [x] Keep the TS observer as the `DirectorySync` fallback. The RS workspace
      feed supplies project changes. The two focused directory tests cover buffered TS hydration and no duplicate RS
      subscription.
- [x] Remove the synthetic `listProviderUsage` answer. The RS app uses
      [`listUsageReports`](../../packages/app/src/usage/queries.ts) and the SDK rejects `providers.listUsage`. The legacy
      name now follows the ordinary unsupported path. Keep the TS fallback in
      [DaemonClientCore](../../packages/client/src/daemon-client-core.ts) for older hosts.
- [x] Move background work host binding, stop dispatch and both compatibility
      gates into [host-shared.ts](../../packages/app/src/background-work/host-shared.ts).
      TS retains observation and list calls. RS still checks agent membership
      and maps `can_stop` for each task. Importing values from `./host` inside
      `host.rust.ts` resolved back to itself in the first resolver probe.
- [x] Confirm the affected compatibility cases with focused and integrated checks.

## Checks

On 2026-12-18, a focused Node probe called the app's Metro
`resolver.resolveRequest` with filesystem lookup, package exports enabled
and normalized absolute local stems. Default and `APP_VARIANT=rust` modes ran
for iOS, Android, web and Electron web. All 200 targets matched the expected
file across 20 override pairs and five client entry points in eight
configurations. TS web and Electron select `runtime/frame-codecs.web.ts`; RS
selects `runtime/frame-codecs.rust.ts` on all four platforms. Relative value
imports from the 20 RS modules did not resolve back to their importer. This
probe skips Expo alias expansion and does not start a bundle or render a screen.

The [archive projection tests](../../packages/app/src/sync/open-archive.rust.test.ts)
passed 5/5. They cover an older host with no capability, time and ID ordering,
truncation, project removal, stable rows on unrelated deltas, interrupted and
resumed snapshots, foreground release and retry of a failed shared hold.

The two focused directory tests passed. They cover buffered TS project updates
and the RS feed without an extra project subscription. Background work tests
passed 5/5 across the two host implementations. The adapter suite passed
160/160, including the built-in plugin mapping. The focused archive and history
rerun passed 10/10 after refactoring. Plugin browser tests passed 2/2 in Chrome.

After the PR fixture changes, 11 focused PR, command-center and jj cases passed,
and the [RS app comparison](../../rust/app-adapter/app-typecheck/check.sh) was
clean. This compares filtered diagnostics and does not build the app. Root
typecheck passed on `27bfe090`, and lint passed on `7af780aa`. The Rust check
passed on `32f1f3a8`. Provider parity passed
40/40 shared scenarios on `4ebdda6d`, before the workspace archive head
changes. The projection and archive checks above cover those changes.

```sh
(cd rust/app-adapter && paseo-build exec -- npm run typecheck)
paseo-build exec -- bash rust/app-adapter/app-typecheck/check.sh --rebaseline
(cd packages/app && paseo-build exec -- npx vitest run src/sync/open-archive.rust.test.ts --bail=1)
(cd packages/app && paseo-build exec -- npx vitest run src/runtime/directory-sync/index.test.ts --bail=1 -t 'project updates to the workspace feed|buffers workspace and project updates')
```
