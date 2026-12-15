# Upstream sync

The fork (`jakiejj/paseo`, remote `fork`) takes in `getpaseo/paseo` main (remote `origin` on bakery, `upstream` on the M2) by merging it into fork main every day. Merge, never rebase. Published main is cited by worktrees, deploy logs and upgrade history, so a rewrite breaks them. Never force-push main.

Keep merges small. A merge that waits a week touches 40-odd conflicted files; the fix is in what the fork keeps out of shared files, below.

## Cadence and mechanism

A Paseo schedule on bakery runs `scripts/upstream-sync.sh` daily. Bakery's GitHub token has the `workflow` scope, which pushing a merge that touches `.github/workflows/` needs. The M2's token does not, so the M2 cannot push that merge.

The script runs in a detached worktree of fork main, so the checkout's branch and working tree stay untouched:

1. Fetch `origin` and `fork`. If fork main already contains upstream main, stop (exit 0).
2. `git merge --no-ff` upstream main into the worktree.
3. Run `npm ci`, typecheck, lint, `format:check`, `cargo check -p paseo-daemon`, and the RS desktop build (`PASEO_RS_CARGO_PROFILE=deploy`).
4. Push `HEAD:main` to fork as a plain push. Nothing is forced.
5. After a successful push, `scripts/upstream-triage.sh` appends the upstream commits in the merge
   that touch the TS daemon to `~/paseo-rs-upstream-triage.md` (`UPSTREAM_TRIAGE_FILE` overrides it).
   Each line is marked `untriaged` until someone decides the RS outcome. Tests, docs and helper
   files are left out; a sync with no daemon commit appends nothing. A failure here is logged and
   does not change the sync's exit code.

For `claude-parity` and `codex-parity`, check the [provider decision](providers.md#paseo-rs-provider-transports)
before closing the entry. Record the upstream behavior that changed, the RS change ID and
the [parity test](parity-scenarios.md#provider-recordings) that covers it. If the change
doesn't apply to RS, record why. A passing replay covers only the events already recorded.

Exit codes:

| Exit | Meaning                                    | What happens next                                                                                                                                                                            |
| ---- | ------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 0    | Up to date, or pushed                      | Nothing                                                                                                                                                                                      |
| 2    | Merge conflicts                            | Nothing pushed. The script prints the conflicted files; the scheduled run reports them. Inventory, then resolve or ask for review ([Review before a big merge](#review-before-a-big-merge)). |
| 3    | A check failed                             | Nothing pushed. The log path is printed.                                                                                                                                                     |
| 4    | Fork main moved three times during the run | Nothing pushed. Run again.                                                                                                                                                                   |

To list a range without the sync, run `scripts/upstream-triage.sh <fork-head> <upstream-head> --dry-run`.
Run it by hand with `scripts/upstream-sync.sh --dry-run` to get merge and checks without a push. Set `UPSTREAM_REMOTE` and `FORK_REMOTE` if the remote names differ.

## Review before a big merge

After every fetch that brings new upstream commits, inventory them before you resolve anything. Group the commits by feature, not by commit: user-visible features, fixes, protocol changes, and TS daemon changes that need an RS decision. For each group, say whether it touches an area the fork changed. `git log --oneline fork/main..origin/main` lists the range; `git diff --stat fork/main...origin/main -- <area>` sizes a group.

Then try the merge without committing to it (`jj new main@fork main@origin`, or `scripts/upstream-sync.sh --dry-run`) and list the conflicted files.

A merge is big when any of these hold:

- Upstream redesigned something the fork also changed, so a resolution has to pick one design or combine them. The sidebar in December was one: upstream's Pinned / Workspaces / Archived sections against the fork's Favorites → Recent → by project.
- A fork feature would be dropped or rewritten to fit upstream's new structure.
- More than about ten conflicted files in one area.

For a big merge, stop before resolving. Send the user the inventory, the conflicted files grouped by area, and for each design conflict the choices and the one you recommend. Resolve after they decide. Small conflicts (imports, adjacent additions, renamed props) need no review: resolve them, run the checks and push.

The scheduled run follows the same rule. On exit 2 it reports the inventory with the conflicts, and the merge waits for review when it is big.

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
git fetch origin && git log --oneline fork/main..origin/main | grep -i '<area>'
```

In June, Mermaid lazy loading (upstream a923b4c4c, fork c5b8da37c) and cold-start module evaluation (upstream 1a5bd739a, fork 99e7cab34) landed on both sides. Keep one; the merge kept upstream's.

## jj

On bakery and in agent workspaces, jj is the working tool. Trunk is `main@fork`: `revset-aliases."trunk()" = "main@fork"`. Pushes go to `fork` (`git.push = "fork"`), fetches come from `fork` and `origin` (`git.fetch = ["fork", "origin"]`). Bookmarks under `origin` are immutable, so no jj command rewrites upstream history.

An agent workspace cannot use `git worktree`. Do the merge in jj:

```bash
jj git fetch                                   # fork and origin
jj new main@fork main@origin -m "Merge upstream getpaseo/paseo main into the fork"
jj st                                          # conflicted files; resolve, then jj squash
jj bookmark set main -r @                      # a merge that contains fork main: fast-forward
jj git push -b main                           # plain push; never --force
```

Write the commit message with the attribution trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

Status: the June merge was a git merge. The jj steps above are written from the jj configuration, not yet run end to end on this repo.

## Schedule

Schedule id and the command to inspect it: recorded in the June 2026 status line below once created. Check it with `paseo schedule ls` on bakery.

Status line: not yet created. Bakery's sshd refused connections during the June merge.
