#!/usr/bin/env bash
# Merge upstream getpaseo/paseo main into the fork's main, check, and push. See docs/upstream-sync.md.
#
#   scripts/upstream-sync.sh [--dry-run]
#
# Remotes: UPSTREAM_REMOTE (default origin, the getpaseo repo) and FORK_REMOTE (default fork).
# After a push, scripts/upstream-triage.sh lists the daemon commits the merge brought in.
# Exit: 0 pushed or already up to date (dry run: merge and checks passed), 2 merge conflicts,
# 3 a check failed, 4 gave up after push races. Nothing is pushed unless every check passes.
set -euo pipefail

# Installed independently on each host. Let paseo-build validate nested permits.
build_phase() {
  if [ -x "$HOME/.local/bin/paseo-build" ]; then
    "$HOME/.local/bin/paseo-build" exec -- "$@"
  else
    "$@"
  fi
}


UPSTREAM_REMOTE="${UPSTREAM_REMOTE:-origin}"
FORK_REMOTE="${FORK_REMOTE:-fork}"
DRY_RUN=0
[ "${1:-}" = "--dry-run" ] && DRY_RUN=1

repo="$(git rev-parse --show-toplevel)"
logdir="$(mktemp -d "${TMPDIR:-/tmp}/upstream-sync-logs.XXXXXX")"
work=""
cleanup() {
  if [ -n "$work" ] && [ -d "$work" ]; then
    git -C "$repo" worktree remove --force "$work" 2>/dev/null || rm -rf "$work"
  fi
}
trap cleanup EXIT

say() { printf '%s\n' "upstream-sync: $*"; }

# Runs one check in the merge worktree; keeps its output in logdir and stops the run on failure.
check() {
  local name="$1"; shift
  if ( cd "$work" && build_phase "$@" ) > "$logdir/$name.log" 2>&1; then
    say "check ok: $name"
  else
    say "check FAILED: $name (log: $logdir/$name.log)"
    exit 3
  fi
}

git -C "$repo" fetch --quiet "$UPSTREAM_REMOTE" main
git -C "$repo" fetch --quiet "$FORK_REMOTE" main

for attempt in 1 2 3; do
  fork_head="$(git -C "$repo" rev-parse "$FORK_REMOTE/main")"
  upstream_head="$(git -C "$repo" rev-parse "$UPSTREAM_REMOTE/main")"
  if git -C "$repo" merge-base --is-ancestor "$upstream_head" "$fork_head"; then
    say "fork main already contains $UPSTREAM_REMOTE/main; nothing to merge"
    exit 0
  fi

  [ -n "$work" ] && cleanup
  work="$(mktemp -d "${TMPDIR:-/tmp}/upstream-sync-wt.XXXXXX")"
  rm -rf "$work"
  git -C "$repo" worktree add --quiet --detach "$work" "$fork_head"

  if ! ( cd "$work" && git merge --no-ff --no-edit -m "Merge upstream getpaseo/paseo main into the fork" "$upstream_head" ) > "$logdir/merge.log" 2>&1; then
    say "merge conflicts; not pushed. Conflicted files:"
    ( cd "$work" && git diff --name-only --diff-filter=U ) | sed 's/^/  /'
    ( cd "$work" && git merge --abort ) || true
    exit 2
  fi

  say "attempt $attempt: merged $UPSTREAM_REMOTE/main ${upstream_head:0:9} into $FORK_REMOTE/main ${fork_head:0:9}"
  check install npm ci
  check typecheck npm run typecheck
  check lint npm run lint
  check format npm run format:check
  check rust-check bash -c 'cd rust && cargo check -p paseo-daemon'
  check parity bash scripts/ci/provider-parity.sh sync
  check desktop-rs-build env PASEO_RS_CARGO_PROFILE=deploy npm run build:desktop:rs

  if [ "$DRY_RUN" = 1 ]; then
    say "dry run: checks passed; not pushing (merge commit $(git -C "$work" rev-parse --short HEAD))"
    exit 0
  fi

  # Push only if fork main did not move while the checks ran. A moved main means a new attempt.
  git -C "$repo" fetch --quiet "$FORK_REMOTE" main
  if [ "$(git -C "$repo" rev-parse "$FORK_REMOTE/main")" != "$fork_head" ]; then
    say "fork main moved during checks; retrying"
    continue
  fi
  if git -C "$work" push --quiet "$FORK_REMOTE" "HEAD:refs/heads/main"; then
    say "pushed $(git -C "$work" rev-parse --short HEAD) to $FORK_REMOTE/main"
    # Triage is bookkeeping after the push: a failure here does not fail the sync.
    (cd "$work" && scripts/upstream-triage.sh "$fork_head" "$upstream_head") ||
      say "triage append failed; daemon commits in $fork_head..$upstream_head are not listed"
    exit 0
  fi
  say "push rejected; retrying"
done

say "gave up after 3 attempts; fork main kept moving"
exit 4
