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

## Remaining differences and manual checks

- The sheet shows selectable comment text and links. It does not render GitHub
  HTML or group replies by thread. Open the PR for additional pages.
- Check details require a job or check run ID in the URL. Other statuses link
  out. There is no daemon log cache. Search normalizes github.com issue and PR
  links. Enterprise links stay literal search text.
- Native layout, live GitHub permissions, automatic attachment of pasted links
  when no checkout remote is known, and a real auto-merge remain unverified.
  The archive-on-merge switch still controls the workspace watch independently.
