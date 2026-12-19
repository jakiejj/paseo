# Phase 5 GitHub pull requests and references

The TS reference is `packages/server/src/services/github-service.ts` and the
composer query in `packages/app/src/git/use-forge-search-query.ts`. The Rust
host uses the workspace bookmark for pull requests and the workspace repository
for issue and PR references. Repository discovery and cloning are separate.

## Focused checks

The generated client and corrected PR fixture are in development snapshot
`4ebdda6d1c46fdc28e5d0ce1ab43fd02d25fa740`.
Run these from the repository root. The commands use scripted GitHub responses
or a local test server. They require no live mutation.

```sh
paseo-build exec -- bash -c 'cd rust && cargo test -p paseo-forge --lib pr_sheet'
(cd packages/app && npx vitest run src/rust-v2/pull-request-sheet.test.tsx --bail=1)
(cd rust/app-adapter && npx vitest run test/adapter.test.ts -t 'composer search methods|without GitHub search' --bail=1)
```

- Both Rust fixtures passed. They cover comment ordering and pagination, inline reviews, log
  tails, annotations, rejected job URLs, enable and disable flags, stale heads,
  queue restrictions, search filtering and issue/PR ordering.
- The hook test passed. It covers old hosts, on-demand reads and refreshing auto-merge
  permissions. The adapter checks both picker transports and a host without
  search.
- Formatting and targeted app lint passed. The initial PR fixture requested
  an obsolete job. The corrected test reads the current rerun and verifies
  that the old URL is rejected.
- Combined client generation added five forge calls and the two MCP preference
  calls. The adapter suite, adapter lint and type checks are tracked in the
  combined Phase 5 run.

## Workspace entry points

Run the command and jj checks from `packages/app`.

```sh
npx vitest run src/command-center/workspace-contributions.test.ts src/rust-v2/jj/changes-panel.test.tsx --bail=1 -t 'keeps jj|keeps all PR|makes only the policy|heads the panel|offers Rebase|allows Fetch again|names the default push|snapshots on open'
```

All eight passed. The jj checks covered the bookmark and count, Rebase, Push
destination, Fetch after success or error, and live menu updates and release.
The command checks covered both builds and ran Archive and the TS primary action.

The jj status projection reports a Git checkout. That made legacy Commit and
Push commands appear in the command center even though the Rust header uses jj.
On RS the command center now retains Changes, Files and Archive and omits the
checkout commands and all three legacy PR tab destinations. The mounted
`useGitActions` hook reads `jj.status` and the adapter's empty
`checkoutPrStatus`. Its mutation callbacks run only on selection. The empty PR
result suppresses the launcher entry, automatic tab creation and timeline reads.
A restored legacy PR tab shows the empty state.

Temporary Node probes transpiled the actual app functions with TypeScript.
The panel handler list had five entries on TS and only Changes and Files on RS.
With stubbed data hooks, `useRustWorkspaceMenu` hid the PR entry without a
source, workspace or GitHub capability. Selecting it with all three supplied
opened the matching `PullRequestSheet`. The jsdom sheet cases drove
`forge.status` through the subscription store with mocked controls and
translation keys. Missing GitHub remotes and unavailable `gh` showed distinct
setup messages and hid the archive switch. An unpushed workspace offered Push
and showed the archive setting. All three passed across focused runs without
calling a mutation. The first unpushed fixture sent a null bookmark, which
failed wire parsing. The corrected fixture omits the field as the daemon does.

The RS tree override mounts `JjChangesPanel`. For all eight combinations of
compact, native and inline settings, the working diff rendered the diff-only
toolbar. The TS tree rendered the repository toolbar in all eight. That toolbar
owns the only BranchSwitcher caller, so RS offers no Git stash save, list or
pop and no checkout branch switch. The empty `stashList` response does not
describe a user's Git stash. Use jj History to inspect or restore operations.
Refresh, discard, the base branch picker and commit listing require absent
features. A restored commit diff shows `panels.diff.capabilityMissing`.

## Remaining differences and manual checks

- The sheet shows selectable comment text and links. It does not render GitHub
  HTML or group replies by thread. Open the PR for additional pages.
- Check details require a job or check run ID in the URL. Other statuses link
  out. There is no daemon log cache. Search normalizes github.com issue and PR
  links. Enterprise links stay literal search text.
- Native layout, live GitHub permissions, automatic attachment of pasted links
  when no checkout remote is known, and a real auto-merge remain unverified.
  The archive-on-merge switch still controls the workspace watch independently.
