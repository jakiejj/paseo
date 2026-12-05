#!/usr/bin/env bash
# Continuous build and deploy of Paseo RS on one host. Run by a timer (launchd on the Macs,
# a systemd user timer on bakery), never by an agent. See docs/rs-ci.md.
#
#   rs-ci.sh <m2|bakery|m1> [run|status|rollback]
#
#   run       (default) fetch fork/main; if it moved, build the newest commit and deploy it
#             with `paseo daemon upgrade`, then wait for the verdict and record it.
#   status    this host's commit, verdict and age; `status` on bakery also lists the Macs
#             from their state files when they are reachable over ssh (RS_CI_PEERS).
#   rollback  `paseo daemon upgrade --rollback` on this host (the previous build, same trial).
set -uo pipefail

ROLE=${1:?role: m2 | bakery | m1}
CMD=${2:-run}
REPO=${RS_CI_REPO:-$HOME/github/paseo}
STATE=${RS_CI_STATE:-$HOME/.paseo-rs/ci}
MIN_GAP=${RS_CI_MIN_GAP:-1800}        # at most one deploy per host per 30 min
MAX_FAILS=3                           # consecutive failures before deploys pause
LOG=$STATE/rs-ci.log
mkdir -p "$STATE"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$HOME/.local/bin:$PATH"

case $ROLE in
  m2)     PASEO=${RS_CI_PASEO:-/Applications/Paseo RS.app/Contents/Resources/bin/paseo}
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy-mac ;;
  bakery) PASEO=${RS_CI_PASEO:-$HOME/.local/bin/paseo-rs}
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy ;;
  m1)     PASEO=${RS_CI_PASEO:-/Applications/Paseo RS.app/Contents/Resources/bin/paseo}
          DEPLOY=; ;;   # disabled: the M1 gets the M2's bundle; see docs/rs-ci.md
  *) echo "unknown role $ROLE" >&2; exit 2 ;;
esac

log() { echo "$(date '+%F %T') [$ROLE] $*" | tee -a "$LOG" >&2; }

ntfy() { # one message per verdict; the topic comes from the cluster record
  local topic=${RS_CI_NTFY:-}
  [ -n "$topic" ] || topic=$("$PASEO" cluster get 2>/dev/null | sed -n 's/.*"ntfy_topic": *"\([^"]*\)".*/\1/p' | head -1)
  [ -n "$topic" ] || { log "no ntfy topic; not notified: $1"; return 0; }
  curl -fsS -m 10 -H "Title: Paseo RS $ROLE" -d "$1" "https://ntfy.sh/$topic" >/dev/null 2>&1 || log "ntfy failed"
}

get() { cat "$STATE/$1" 2>/dev/null; }
put() { printf '%s\n' "$2" > "$STATE/$1.tmp" && mv "$STATE/$1.tmp" "$STATE/$1"; }

record() { # commit verdict detail
  put last "$1 $2 $(date +%s) $3"
  put "verdict.$1" "$2 $(date +%s) $3"
}

if [ "$CMD" = status ]; then
  echo "[$ROLE] last: $(get last || echo none)"
  "$PASEO" daemon upgrades --last 3 2>/dev/null | sed 's/^/  /'
  if [ "$ROLE" = bakery ] && [ -n "${RS_CI_PEERS:-}" ]; then
    for peer in $RS_CI_PEERS; do
      echo "[$peer]"; ssh -o ConnectTimeout=5 "$peer" "cat \$HOME/.paseo-rs/ci/last 2>/dev/null || echo none" 2>&1 | sed 's/^/  /'
    done
  fi
  exit 0
fi

if [ "$CMD" = rollback ]; then
  [ -n "$DEPLOY" ] || { echo "the m1 role is disabled" >&2; exit 2; }
  "$PASEO" daemon upgrade --rollback --wait ${RS_CI_ROLLBACK_INSTALL:+--install "$RS_CI_ROLLBACK_INSTALL"} >>"$LOG" 2>&1
  rc=$?
  log "rollback finished rc=$rc"
  ntfy "rollback $([ $rc = 0 ] && echo passed || echo failed) on $ROLE"
  exit $rc
fi

# ---- run ----
# One run at a time: a running build or trial holds the lock (mkdir is atomic on macOS and Linux).
if ! mkdir "$STATE/lock" 2>/dev/null; then
  # A lock older than 4 hours is left by a killed run.
  if [ -n "$(find "$STATE/lock" -maxdepth 0 -mmin +240 2>/dev/null)" ]; then rm -rf "$STATE/lock"; mkdir "$STATE/lock"; else exit 0; fi
fi
trap 'rm -rf "$STATE/lock"' EXIT
if [ -e "$STATE/paused" ]; then log "deploys paused ($(cat "$STATE/paused")); building only"; PAUSED=1; else PAUSED=0; fi
[ "$ROLE" = m1 ] && { log "m1 role is disabled until the host joins the RS cluster"; exit 0; }

git -C "$REPO" fetch -q fork || { log "fetch failed"; exit 0; }
TARGET=$(git -C "$REPO" rev-parse --short=9 fork/main)
SEEN=$(get seen)
if [ "$TARGET" = "$SEEN" ]; then exit 0; fi
put seen "$TARGET"   # newest only: a commit that moved on before its build starts is skipped
if [ "$(get skipped | grep -c "^$TARGET\$")" -gt 0 ]; then log "$TARGET was skipped before"; exit 0; fi

# At most one deploy per 30 min: a newer commit waits for the gap to pass.
LAST_DEPLOY=$(get last_deploy_at || echo 0)
if [ $(( $(date +%s) - ${LAST_DEPLOY:-0} )) -lt "$MIN_GAP" ]; then
  log "$TARGET waits: the last deploy was under 30 min ago"
  put seen "$SEEN"
  exit 0
fi
[ "$PAUSED" = 0 ] || { log "$TARGET not built: deploys paused"; exit 0; }

log "building $TARGET"
if ! "$DEPLOY" "$TARGET" >>"$LOG" 2>&1; then
  # The deploy wrapper builds, then starts the upgrade. A build failure ends here.
  ENDS=$(tail -40 "$LOG" | grep -iE "error|failed" | tail -3 | tr '\n' ' ' | cut -c1-300)
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  echo "$TARGET" >> "$STATE/skipped"
  record "$TARGET" build-failed "$ENDS"
  ntfy "build failed $TARGET on $ROLE: $ENDS"
  [ "$FAILS" -ge "$MAX_FAILS" ] && { echo "$(date +%s) build" > "$STATE/paused"; ntfy "paused deploys on $ROLE after $FAILS failures"; }
  exit 1
fi

ATTEMPT=$("$PASEO" daemon upgrades --last 1 2>/dev/null | awk '{print $1}' | head -1)
[ -n "$ATTEMPT" ] || { log "no attempt found after deploy"; exit 1; }
date +%s > "$STATE/last_deploy_at"
record "$TARGET" trial "$ATTEMPT"

if "$PASEO" daemon upgrades --wait "$ATTEMPT" >>"$LOG" 2>&1; then
  put fails 0
  record "$TARGET" pass "$ATTEMPT"
  ntfy "passed $TARGET on $ROLE ($ATTEMPT)"
else
  REASON=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-300)
  echo "$TARGET" >> "$STATE/skipped"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  record "$TARGET" fail "$REASON"
  ntfy "failed $TARGET on $ROLE: $REASON"
  [ "$FAILS" -ge "$MAX_FAILS" ] && { echo "$(date +%s) trials" > "$STATE/paused"; ntfy "paused deploys on $ROLE after $FAILS failures"; }
fi
exit 0
