#!/usr/bin/env bash
# Hourly: merge new upstream commits into the fork's `upstream-sync` branch and typecheck. Daily:
# start the agent that reviews that branch. Never touches fork main. See docs/upstream-sync.md.
#
#   scripts/upstream-watch.sh [hourly|daily]
#
# Exit: 0 nothing to do, merged, or handed to an agent; 1 the watch itself failed (ntfy sent).
set -euo pipefail

MODE="${1:-hourly}"
case "$MODE" in hourly | daily) ;; *) echo "usage: $0 [hourly|daily]" >&2; exit 64 ;; esac

STATE="${UPSTREAM_WATCH_STATE:-$HOME/.paseo-rs/upstream-watch}"
FORK_URL="${UPSTREAM_WATCH_FORK:-https://github.com/jakiejj/paseo.git}"
UPSTREAM_URL="${UPSTREAM_WATCH_UPSTREAM:-https://github.com/getpaseo/paseo.git}"
PASEO="${UPSTREAM_WATCH_PASEO:-$HOME/.local/bin/paseo-rs}"
BUILD="${UPSTREAM_WATCH_BUILD:-$HOME/.local/bin/paseo-build}"
AGENT_HOURS="${UPSTREAM_WATCH_AGENT_HOURS:-3}"
BRANCH=upstream-sync
REPO="$STATE/repo"

mkdir -p "$STATE"
log() { echo "$(date '+%F %T') [$MODE] $*" | tee -a "$STATE/watch.log"; }

alert() {
  log "ALERT: $1"
  local topic="${RS_CI_NTFY:-}"
  [ -n "$topic" ] || topic=$("$PASEO" cluster get 2>/dev/null | sed -n 's/.*"ntfy_topic": *"\([^"]*\)".*/\1/p' | head -1) || true
  [ -n "$topic" ] || { log "no ntfy topic; not notified"; return 0; }
  curl -fsS -m 10 -H "Title: Upstream sync" -d "$1" "https://ntfy.sh/$topic" >/dev/null 2>&1 || log "ntfy failed"
}
WHY="failed; see $STATE/watch.log"
trap '[ $? -eq 0 ] || alert "upstream $MODE check $WHY"' EXIT
# systemd's time limit arrives as SIGTERM.
trap 'WHY="hit its time limit"; exit 1' TERM

exec 9> "$STATE/lock"
flock -n 9 || { log "another check is running"; exit 0; }

# Ends the check while the last agent still works, or waits on a person. Alerts once if it waits
# or runs long. Call it as a plain command: inside `&&` or `if`, bash ignores its failures.
stop_if_agent_works() {
  local id started status age
  [ -s "$STATE/agent" ] || return 0
  read -r id started < "$STATE/agent"
  # An unreachable daemon must not lead to a second agent, so this fails the check.
  status=$("$PASEO" call agent.list '{"archived":null}' | python3 -I -c '
import json, sys
data = json.load(sys.stdin)
agents = data["agents"] if isinstance(data, dict) else data
agent = next((a for a in agents if a["id"] == sys.argv[1] and not a.get("archived")), None)
# An agent goes idle between turns while its checks run in the background.
print("gone" if not agent else "running" if agent["status"] == "idle" and agent.get("background_tasks") else agent["status"])' "$id")
  case "$status" in running | blocked | starting) ;; *) return 0 ;; esac
  age=$(($(date +%s) - started))
  if [ "$(cat "$STATE/alerted" 2>/dev/null)" != "$id" ]; then
    if [ "$status" = blocked ]; then
      alert "upstream agent $id is waiting for you"; echo "$id" > "$STATE/alerted"
    elif [ "$age" -gt $((AGENT_HOURS * 3600)) ]; then
      alert "upstream agent $id has run over $AGENT_HOURS hours"; echo "$id" > "$STATE/alerted"
    fi
  fi
  log "agent $id is $status; not starting another"
  exit 0
}

# Started directly, not by a Paseo schedule: those agents are background agents, which the app
# hides, and they take the default mode, which stops at the first approval prompt.
start_agent() { # title, prompt
  local id
  id=$("$PASEO" run --json --provider claude --mode auto --title "$1" --cwd "${UPSTREAM_WATCH_CWD:-$HOME/github/paseo}" "$2" |
    grep -oE 'agt_[0-9a-f]+' | head -1)
  [ -n "$id" ]
  echo "$id $(date +%s)" > "$STATE/agent"
  log "started agent $id: $1"
}

RULES="Work in a fresh clone of $FORK_URL on branch $BRANCH, with $UPSTREAM_URL as the upstream remote. Follow docs/upstream-sync.md. Push only to $BRANCH, as a fast-forward. Never push main, force-push, deploy, or restart a service."

if [ "$MODE" = daily ]; then
  stop_if_agent_works
  start_agent "upstream-sync daily" "Do the daily upstream review. $RULES First merge fork main and upstream main into the branch if they are ahead. Then do the daily run in the runbook: parity review, RS ports with tests, the full checks, and the triage ledger. If the branch has nothing that main lacks, work on the ledger's open entries instead. When the checks pass, tell the user what the batch contains and ask for approval to land it on main, which deploys it. Once it is on main, finish with the runbook's last step: delete this clone's own rust/target."
  exit 0
fi

if [ ! -d "$REPO/.git" ]; then
  git clone --quiet "$FORK_URL" "$REPO"
  git -C "$REPO" remote add upstream "$UPSTREAM_URL"
fi
cd "$REPO"
git fetch --quiet --prune origin
git fetch --quiet --no-tags upstream main

upstream=$(git rev-parse upstream/main)
if git merge-base --is-ancestor "$upstream" origin/main; then
  log "main has upstream ${upstream:0:9}"; exit 0
fi
base=origin/main
if git rev-parse -q --verify "origin/$BRANCH" >/dev/null; then
  # A resolved conflict lives on the branch, so build on it until main contains it.
  git merge-base --is-ancestor "origin/$BRANCH" origin/main || base="origin/$BRANCH"
  if git merge-base --is-ancestor "$upstream" "origin/$BRANCH"; then
    log "$BRANCH has upstream ${upstream:0:9}"; exit 0
  fi
fi
# An agent may be pushing to the branch.
stop_if_agent_works
[ "$(cat "$STATE/handed" 2>/dev/null)" != "$upstream" ] || {
  log "upstream ${upstream:0:9} was already given to an agent"; exit 0
}

hand_over() { # what went wrong
  log "$1"
  start_agent "upstream-sync fix" "The hourly check could not take upstream ${upstream:0:9}: $1. $RULES Fix only that: merge fork main and upstream main into the branch, resolve the conflicts or type errors, run npm run typecheck and (cd rust && cargo check -p paseo-daemon), and push the branch. Leave RS ports and the full checks to the daily run."
  echo "$upstream" > "$STATE/handed"
  exit 0
}

git merge --abort 2>/dev/null || true
git checkout --quiet --force --detach "$base"
for ref in origin/main "$upstream"; do
  if ! git merge --no-edit -m "Merge $([ "$ref" = origin/main ] && echo "fork main" || echo "upstream getpaseo/paseo main") into $BRANCH" "$ref" > "$STATE/merge.log" 2>&1; then
    files=$(git diff --name-only --diff-filter=U | wc -l)
    # Without a conflicted file the merge failed for a reason an agent cannot fix.
    [ "$files" -gt 0 ]
    git merge --abort
    hand_over "$files files conflict"
  fi
done

"$BUILD" exec -- npm ci > "$STATE/install.log" 2>&1
# Typecheck reads the built declarations. Either step failing on new code is the agent's to fix.
for step in build:server typecheck; do
  if ! "$BUILD" exec -- npm run "$step" > "$STATE/${step/:/-}.log" 2>&1; then
    hand_over "npm run $step failed (log: $STATE/${step/:/-}.log)"
  fi
done

git push --quiet origin "HEAD:refs/heads/$BRANCH"
log "merged upstream ${upstream:0:9} into $BRANCH as $(git rev-parse --short HEAD)"
