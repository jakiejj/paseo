#!/usr/bin/env bash
# Lists the upstream commits a sync brought in that touch the TS daemon, for RS triage. See
# docs/upstream-sync.md.
#
#   scripts/upstream-triage.sh <fork-head> <upstream-head> [--date YYYY-MM-DD] [--dry-run]
#
# Appends one `untriaged` line per commit to UPSTREAM_TRIAGE_FILE (default
# ~/paseo-rs-upstream-triage.md). --dry-run prints the lines instead. Writes nothing when the
# range has no daemon commit.
set -euo pipefail

DAEMON_PATHS=(packages/server packages/protocol packages/client)
repo="$(git rev-parse --show-toplevel)"
cd "$repo"
TRIAGE_FILE="${UPSTREAM_TRIAGE_FILE:-$HOME/paseo-rs-upstream-triage.md}"

from="${1:?fork head}"
to="${2:?upstream head}"
shift 2
DATE="$(date -u +%F)"
DRY_RUN=0
while [ $# -gt 0 ]; do
  case "$1" in
    --date) DATE="${2:?date}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    *) echo "unknown argument: $1" >&2; exit 64 ;;
  esac
done

# Tests and fixtures can be the first specification of a changed provider contract.
counts() {
  case "$1" in
    *.md | *.mdx) return 1 ;;
    packages/server/* | packages/protocol/* | packages/client/*) return 0 ;;
    *) return 1 ;;
  esac
}

# The area a changed file belongs to, by its path. The first match wins.
area_of() {
  case "$1" in
    */agent/providers/claude/*) echo claude-parity ;;
    */agent/providers/codex*) echo codex-parity ;;
    */schedule/*) echo schedule ;;
    *permission*) echo permissions ;;
    *timeline*) echo timeline ;;
    *workspace*) echo workspaces ;;
    *agent-manager* | */agent/* | */agent-*) echo agent ;;
    packages/protocol/*) echo protocol ;;
    packages/client/*) echo client ;;
    *session*) echo session ;;
    *) echo other ;;
  esac
}

# Process substitution hides Git failures from set -e. A failed read must not
# look like an empty range or a commit with no relevant files.
commits="$(git rev-list --reverse --no-merges "$from..$to" -- "${DAEMON_PATHS[@]}")"
lines=""
while read -r commit; do
  [ -n "$commit" ] || continue
  areas=""
  touches=0
  # The jj agent shim permits git show for read-only history inspection.
  files="$(git show --format= --name-only --no-renames --root "$commit")"
  while read -r file; do
    counts "$file" || continue
    touches=1
    areas="$areas $(area_of "$file")"
  done <<< "$files"
  [ "$touches" = 1 ] || continue
  area_list="$(printf '%s\n' $areas | sort -u | paste -sd, - | sed 's/,/, /g')"
  subject="$(git log -1 --format=%s "$commit")"
  case "$area_list" in
    *-parity*) echo "Provider parity review needed for ${commit:0:9} ($area_list): $subject" >&2 ;;
  esac
  lines="${lines}- ${DATE} \`$(git rev-parse --short=9 "$commit")\` ${subject} — areas: ${area_list} — untriaged"$'\n'
done <<< "$commits"

if [ -z "$lines" ]; then
  echo "upstream-triage: no daemon commits in $from..$to"
  exit 0
fi

if [ "$DRY_RUN" = 1 ]; then
  printf '%s' "$lines"
  exit 0
fi

if [ ! -s "$TRIAGE_FILE" ]; then
  cat > "$TRIAGE_FILE" <<'HEADER'
# Upstream daemon commits to triage

One line per upstream commit that touches the TS daemon (`packages/server`, `packages/protocol`,
`packages/client`), appended by `scripts/upstream-triage.sh` after each upstream sync pushes.
Include tests and fixtures. Exclude Markdown. Resolve each `untriaged` row using
the Continuous parity section of `docs/upstream-sync.md`.

HEADER
fi
printf '%s' "$lines" >> "$TRIAGE_FILE"
echo "upstream-triage: appended $(printf '%s' "$lines" | wc -l) line(s) to $TRIAGE_FILE"
