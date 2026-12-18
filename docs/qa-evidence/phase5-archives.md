# Phase 5 archive heads and paging

The TypeScript reference is [the archive readers](../../packages/server/src/server/archive/internal/) and [history search](../../packages/server/src/server/agent-history-search.ts). RS already publishes archived rows on the agent, workspace and project directory topics. The app shares those subscriptions with the directory while an archive head is held.

The adapter enables `archiveHeads` and `archivedAgentsFilter` together on hosts advertising `archive_heads`. An older host can still serve the first workspace page through `workspace_archive_list`. Sending it a cursor would repeat that page.

Use the timestamp and id of the last row to continue. A workspace restored between pages no longer appears in the archive, so a lookup by id alone would lose the boundary. For legacy workspaces the effective timestamp is the creation time returned by [the archive RPC](../../rust/API.md). RS uses an archived agent's `updated_at` as its archive time. The adapter requests the workspace's archived agents in one call and pages that result locally. Each additional page reads those rows again.

## Focused checks

The Rust workspace test `archive_list_orders_limits_and_matches`, all 160 tests in `adapter.test.ts`, the adapter typecheck and all five tests in `open-archive.rust.test.ts` passed. Metro resolved all 200 archive-related targets. Two populated-host probes passed, covering four and 101 archived agents and workspaces. The integrated Rust check passed on `32f1f3a8`; final typecheck passed on `cf470eb6` and lint on `40ac5b91`. After extracting the adapter history helpers, the 10 archive and history tests also passed. The Rust client types were regenerated with `paseo-codegen ts`.

- [Workspace archive list](../../rust/crates/workspaces/src/tests.rs) exercises paging with a timestamp tie, restoration of the boundary workspace, search, the final page and legacy archive times.
- [Adapter](../../rust/app-adapter/test/adapter.test.ts) exercises the old host gate, millisecond precision, cancellation, title-only fuzzy search, exclusion of subagents, a missing boundary agent and malformed cursors.
- [App projection](../../packages/app/src/sync/open-archive.rust.test.ts) covers 101 tied records, truncation at 50 agent titles, project removal, row identity, shared topic ownership, reconnection, release and retry.

## Populated Rust daemon

Two temporary Node probes passed against daemon build `2612181757-67e6637a` on December 18, 2026. Each started a separate loopback daemon with a fresh home, a colocated jj repository and idle agents using the fake ACP provider. The probes used the [adapter](../../rust/app-adapter/src/daemon-client.ts), [subscription store](../../packages/app/src/subscriptions/store.ts), [host sync store](../../packages/app/src/sync/host-store.ts) and [RS archive projection](../../packages/app/src/sync/open-archive.rust.ts). The harness supplied the connected client and host key directly. It did not render a screen, run provider turns or test cluster routing.

Both heads started empty. Each probe created and archived agents in the main workspace, then created and archived additional workspaces. The live head ids and millisecond timestamps matched the write results sorted newest first. Both pages returned the expected ids in order.

| Rows archived per kind | Live head per kind        | First page per kind | Next page after restoring the last row of page one |
| ---------------------- | ------------------------- | ------------------- | -------------------------------------------------- |
| 4                      | 4, complete               | 3                   | 1, final                                           |
| 101                    | 100, older rows available | 100                 | 1, final                                           |

In both runs the live heads removed the restored rows. In the larger run each head became complete at 100 rows. Workspace timestamps ranged from `2026-12-19T02:22:20.469Z` to `2026-12-19T02:23:07.655Z`. Restoring the newest workspace also brought back its agent, confirmed through `agent.list` with `archived: false`. After shutdown, the larger fixture database contained 99 archived workspaces and 100 archived agents, plus three active workspaces and two active agents.
