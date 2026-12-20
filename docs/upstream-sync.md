# Upstream sync

The fork (`jakiejj/paseo`, remote `fork`) takes in `getpaseo/paseo` main (remote `origin` on bakery, `upstream` on the M2) by merging it into fork main every day. Merge, never rebase. Published main is cited by worktrees, deploy logs and upgrade history, so a rewrite breaks them. Never force-push main.

Keep merges small. A merge that waits a week touches 40-odd conflicted files; the fix is in what the fork keeps out of shared files, below.

## Cadence and mechanism

Bakery's `upstream-sync` schedule (`sch_78e14859ecbf2a3c`) runs at 04:00 Pacific.
The scheduled agent owns the merge, the [parity review](#continuous-parity), the RS
ports and their regression tests. Read this runbook from `main@fork` on every run.
Work in an [independent jj clone](#jj). The shared workspace blocks Git writes,
including the first fetch in `scripts/upstream-sync.sh`.

Inspect the job with `paseo-rs call schedule.list '{}' | jq '.schedules[] | select(.definition.name == "upstream-sync")'`.
Check `paseo-rs call schedule.logs '{"id":"sch_78e14859ecbf2a3c"}'` and follow the agent
ID in `detail`. A status of `sent` confirms dispatch only. Check the agent's result and
pending permission requests before counting a run as complete.

Bakery's GitHub token has the `workflow` scope, which pushing a merge that touches `.github/workflows/` needs. The M2's token does not, so the M2 cannot push that merge.

### Daily run

1. Fetch both heads and record their exact commit IDs. Check the last run for unfinished
   work. If another run is active, coordinate before updating the ledger or publishing.
2. [Inventory the range](#merge-decisions) and preview the merge. From the fork
   revision, run `scripts/upstream-triage.sh <fork-head> <upstream-head> --dry-run`.
   Review the incoming behavior before publishing. If a design decision blocks the merge,
   record the proposed range separately and continue with independent backlog work on
   clean fork main. Do the same backlog work when upstream is already merged.
3. On the resolved candidate, run `npm ci`, `npm run typecheck`, `npm run lint`,
   `npm run format:check`, `(cd rust && cargo check -p paseo-daemon)`,
   `bash scripts/ci/provider-parity.sh sync` and
   `PASEO_RS_CARGO_PROFILE=deploy npm run build:desktop:rs`.
   Fix failures before publishing. Report any remaining failure with its log path.
4. [Check for push races](#push-races). Verify the pushed revision on fork main.
   Reconcile the preview with `~/paseo-rs-upstream-triage.md` by upstream commit ID.
   Add missing rows once, preserve earlier decisions and keep unpublished proposals
   separate. Recover missed ranges from the original merge parents.
5. Report both heads, what landed, named checks, open counts before and after, and the
   next action for each blocker. Include decisions needed even when checks passed.

### Standalone Git checkout

Outside jj, `scripts/upstream-sync.sh --dry-run` runs the merge and checks in a detached
worktree. Without `--dry-run` it pushes clean merges and appends triage entries after
publication. It cannot perform the scheduled agent's review. Exit 0 means up to date
or successful, 2 means conflicts, 3 means a failed check and 4 means repeated push races.
Set `UPSTREAM_REMOTE` and `FORK_REMOTE` if the remote names differ.

## Continuous parity

Use upstream TypeScript as the executable reference for day-to-day work and every sync.
Check the [daemon ground rules](../rust/DAEMON-SPEC.md#ground-rules) and any recorded feature
decision before porting a change. Revisit the reason for a difference when upstream changes.
Run `bash scripts/ci/provider-parity.sh sync` from the candidate root after `npm ci`.
Run it on the final candidate after conflict resolution and again after a push race.

The check compares TS recordings with Rust replays, exercises the packaged Claude worker
and runs [shared scenarios](parity-scenarios.md) on isolated TS and RS daemons built from
the candidate. A pass covers the recorded cases. New behavior can still arrive in a clean merge.

Review each incoming range and work through older open entries every day. Prioritize
lifecycle and provider regressions. Take the oldest independent group through verification
even when a newer group is blocked. Use the original parent revisions if main has moved.

1. Read the changed TS tests and implementation together. Group the triage entries by
   observable behavior. Check shared lifecycle, protocol and client changes even when no
   provider file changed. Inspect related app changes and SDK lockfile updates in the merge
   diff too, since those can fall outside the triage list.
2. For changed behavior, cite the upstream test or add a reproduction. Extend a shared
   scenario for lifecycle changes or a [recording](parity-scenarios.md#provider-recordings)
   for provider decisions. Compare intermediate states, including cancellation and recovery.
   Inspect any changed TS expectation before refreshing it. Implement missing RS behavior,
   show the regression against the old implementation and rerun the check on the fix.
   Keep [transport decisions and live evidence](providers.md#paseo-rs-provider-transports)
   separate from scripted results.
3. Record the upstream revision, behavior, named test and RS change ID or existing coverage.
   Explain exclusions. Leave missing coverage open with an owner and next comparison.
   Include open items from earlier runs in the next review. When a field bug escapes, add
   its sanitized reproduction to the same check so future syncs exercise it.

## Merge decisions

Integrate upstream behavior and preserve the fork's features. The daily agent can resolve
and publish compatible changes after verification, regardless of the number of conflicts.
Inventory the range by observable behavior and compare both sides before resolving.
Use `git log --oneline fork/main..origin/main` and `git diff --stat fork/main...origin/main -- <area>`.

These combinations have standing approval. Exercise both sides of each affected row.

| Adopt from upstream                         | Preserve in the fork                              |
| ------------------------------------------- | ------------------------------------------------- |
| Sidebar grouping and rendering improvements | Favorites, Recent, From agents and project groups |
| Private local daemon transport              | RS remote host routing and reconnection           |
| Claude SDK in-process MCP tools             | RS background-work tracking and safe shutdown     |
| Compact attachments at every width          | Quoted replies and dictation                      |
| Mobile release changes                      | iFirst signing, renewal and deployment            |

Escalate only if satisfying one requirement would break another. Record the exact range,
the incompatible behaviors, the options and your recommendation. Check prior decisions
before asking again. Leave the conflicting change unpublished and continue independent work.
A failing check needs investigation even when the design is approved.

## Push races

The checks take about twenty minutes, and other work lands on fork main meanwhile. The script fetches fork main right before it pushes. If fork main moved, it starts over on the new head, up to three times.

When you merge by hand, push right after the checks. Fetch, merge the new fork main into your branch, re-run the checks for files that changed, and push as a fast-forward. Never force a merge onto main that is already pushed; if the push loses, redo the merge on top of the new main.

## Where fork-only code lives

Fork-only code goes where upstream never edits:

- `rust/` (the Rust daemon, crates, `rust/client-ts`, `rust/app-adapter`).
- `packages/app/src/rust-v2/` and `packages/app/src/i18n/resources/rust-v2.ts`.
- `*.rust.ts` / `*.rust.tsx` variants. Metro picks them for `APP_VARIANT=rust` (`packages/app/metro.config.cjs`).
- Plugin contributions (`docs/plugins.md`) instead of edits to upstream's switch statements.
- `docs/rs-deploy.md` for RS deploy notes.

A fork patch in a shared upstream file gets a tag on the line above it:

```ts
// FORK(rewind-undo): native rewind per provider. Upstream: none yet.
```

Find them with `rg "FORK\("`. Count today: zero. Tags turn the fork's footprint in shared files into a list. When upstream lands the same change, delete the tag and our copy and take upstream's, as with the Mermaid runtime and Metro inline requires in the June merge.

### Hot spots

These files produced most of the conflicts in the first merge.

| File group                                                            | Why it conflicts                                                                 | Move                                                                                                                                                                         |
| --------------------------------------------------------------------- | -------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `i18n/resources/*.ts` (9 locales)                                     | Each has an inline `rustHost` block next to `rustV2`.                            | Proposed: move `rustHost` into `rust-v2.ts` with `rustV2`, so a fork string edit touches one file.                                                                           |
| `command-center/tabs.ts`, `sections.ts`, `keyboard/route-shortcut.ts` | The fork adds tabs and routes into the same lists and switches upstream extends. | Proposed: fork-only tabs and shortcuts through the plugin contribution API.                                                                                                  |
| `components/markdown/*`, `link-menu/*`                                | Fork and upstream both changed link handling.                                    | Upstream's version wins when equivalent (done for Mermaid). Fork-only link actions get `FORK()` tags.                                                                        |
| `composer/index.tsx`                                                  | The `/btw` side chat sits inside the slash-command dispatch.                     | Proposed: contribute `/btw` as a slash command through the plugin API.                                                                                                       |
| `runtime/host-runtime.ts`, `client/node/transport.ts`                 | Shared transport and host lifecycle.                                             | Keep upstream's shape; the fork adds through `rust/app-adapter`.                                                                                                             |
| `desktop/src/main.ts`, `daemon/daemon-manager.ts`                     | Fork daemon handlers are passed in as overrides.                                 | Done in the June merge: `registerDaemonManager(overrides, options)` keeps both. Proposed: move Rust handlers into `rust-daemon-manager.ts` so `main.ts` changes by one line. |
| `docs/android.md`, `.github/workflows/ci.yml`                         | RS sections inside upstream's docs and CI.                                       | Proposed: move RS sections to `docs/rs-deploy.md`.                                                                                                                           |

Cheap moves are done in the June merge only where a conflict forced them, for example extracting `routeCommandCenterFiles` to stay under the lint complexity limit.

## Upstream first

A generic fix made in the fork goes to `getpaseo/paseo` as a PR. Keep the fork copy tagged until that PR merges. If upstream lands the same thing first, take upstream's version.

Before starting perf or infra work, check whether upstream already has it:

```bash
jj git fetch --remote origin -b main && git log --oneline fork/main..origin/main | grep -i '<area>'
```

In June, Mermaid lazy loading (upstream a923b4c4c, fork c5b8da37c) and cold-start module evaluation (upstream 1a5bd739a, fork 99e7cab34) landed on both sides. Keep one; the merge kept upstream's.

## jj

On bakery and in agent workspaces, jj is the working tool. Trunk is `main@fork`: `revset-aliases."trunk()" = "main@fork"`. Pushes go to `fork` (`git.push = "fork"`), fetches come from `fork` and `origin` (`git.fetch = ["fork", "origin"]`). Bookmarks under `origin` are immutable, so no jj command rewrites upstream history.

Start from a fresh clone so moving `@` cannot overwrite another session's work.
In a new clone, name the remotes explicitly. Capture the full IDs for triage before merging.

```bash
scratch=$(mktemp -d)
jj git clone --colocate --remote fork https://github.com/jakiejj/paseo.git "$scratch/paseo"
cd "$scratch/paseo"
jj git remote add origin https://github.com/getpaseo/paseo.git
jj git fetch --remote fork --remote origin -b main
jj log -r 'main@fork | main@origin' --no-graph -T 'commit_id ++ " " ++ bookmarks ++ "\n"'
jj new main@fork main@origin -m "Merge upstream getpaseo/paseo main into the fork"
jj st
```

Apply the [merge decisions](#merge-decisions). After the
[daily checks](#daily-run), inspect `jj st` and `jj diff` and publish the reviewed change
by ID with `jj bookmark set main -r <change-id>` and `jj git push --remote fork -b main`.
Keep unpublished work identifiable for the next run. Clean up only your own disposable clone
after verifying that no unique work remains.
