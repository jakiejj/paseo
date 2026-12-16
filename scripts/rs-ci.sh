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

# Installed independently on each host. Let paseo-build validate nested permits.
build_phase() {
  if [ -x "$HOME/.local/bin/paseo-build" ]; then
    "$HOME/.local/bin/paseo-build" exec -- "$@"
  else
    "$@"
  fi
}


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
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy-mac ;;   # takes the M2's passed bundle via bakery
  *) echo "unknown role $ROLE" >&2; exit 2 ;;
esac
DEPLOY=${RS_CI_DEPLOY:-$DEPLOY}

log() { echo "$(date '+%F %T') [$ROLE] $*" | tee -a "$LOG" >&2; }
# The deploy wrappers (rust/scripts/paseo-rs-deploy-*) send build output here, not to stderr, so a
# build error is only in this file. rs-ci.log holds just the wrappers' own progress lines.
DEPLOY_LOG=${RS_CI_DEPLOY_LOG:-${PASEO_RS_HOME:-$HOME/.paseo-rs}/deploy.log}
deploy_log_size() { wc -c < "$DEPLOY_LOG" 2>/dev/null | tr -d ' ' || echo 0; }
# The first error lines this deploy appended to the deploy log (the cause, not the cascade after
# it); rs-ci.log's tail when the deploy log has none.
failure_summary() { # deploy-log size before the deploy
  local ends
  ends=$(tail -c +"$(( ${1:-0} + 1 ))" "$DEPLOY_LOG" 2>/dev/null | grep -iE "error|failed" | head -3)
  [ -n "$ends" ] || ends=$(tail -40 "$LOG" | grep -iE "error|failed" | tail -3)
  tr '\n' ' ' <<<"$ends" | cut -c1-300
}

BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
BUNDLES=.paseo-rs/ci/bundles
KEEP_BUNDLES=2
# Every ssh to bakery fails fast on a dead link instead of hanging the run (it hung for hours twice).
BAKERY_SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)
bssh() { ssh "${BAKERY_SSH_OPTS[@]}" "$@"; }
FETCH_CAP=${RS_CI_FETCH_CAP:-600}     # wall-clock seconds for one bundle download
FETCH_TRIES=${RS_CI_FETCH_TRIES:-3}

# Run a command with a wall-clock cap (macOS has no timeout(1)). Returns 124 when it was killed.
with_deadline() { # seconds cmd...
  local secs=$1 p w rc flag; shift
  flag=$(mktemp "${TMPDIR:-/tmp}/rs-ci-deadline.XXXXXX")
  "$@" & p=$!
  # The command may be a function, so $p can be a subshell: signal its children (the ssh) too.
  ( sleep "$secs"; echo fired > "$flag"
    pkill -TERM -P "$p" 2>/dev/null; kill -TERM "$p" 2>/dev/null; sleep 5
    pkill -KILL -P "$p" 2>/dev/null; kill -KILL "$p" 2>/dev/null ) 2>/dev/null & w=$!
  wait "$p"; rc=$?
  # Stop the watchdog before its sleep, or the woken watchdog would mark the run as timed out.
  local kids; kids=$(pgrep -P "$w" 2>/dev/null)
  kill "$w" 2>/dev/null; wait "$w" 2>/dev/null
  [ -n "$kids" ] && kill $kids 2>/dev/null
  [ -s "$flag" ] && rc=124
  rm -f "$flag"
  return "$rc"
}

# M2: after a pass, put the installed bundle on bakery. The M1 never sees a partial file: the
# upload goes to a temp name, bakery checks its sha256, and only then is it renamed into place.
publish_bundle() { # commit
  local c=$1 app="/Applications/Paseo RS.app" z="$STATE/bundle.zip"
  [ -d "$app" ] || { log "no installed bundle to publish"; return 1; }
  ditto -c -k --sequesterRsrc --keepParent "$app" "$z" || return 1
  local sha tmp attempt rc
  sha=$(shasum -a 256 "$z" | cut -d' ' -f1) || { rm -f "$z"; return 1; }
  tmp="bundle.zip.part.$$"
  for attempt in 1 2 3; do
    bssh "$BAKERY" \
      "set -e; d=\$HOME/$BUNDLES/$c; mkdir -p \$d; cat > \$d/$tmp" < "$z" 2>>"$LOG"
    rc=$?
    [ "$rc" = 0 ] && break
    log "upload of $c attempt $attempt failed (ssh exit $rc)"
    # SSH uses 255 for transport failures. Reopen the connection and overwrite the partial file.
    [ "$rc" = 255 ] && [ "$attempt" != 3 ] || break
    sleep "$((attempt * 5))"
  done
  if [ "$rc" != 0 ]; then
    bssh "$BAKERY" \
      "rm -f \$HOME/$BUNDLES/$c/$tmp" 2>>"$LOG" || true
    log "upload of $c failed; nothing published"
    rm -f "$z"
    return 1
  fi
  bssh "$BAKERY" "set -e; d=\$HOME/$BUNDLES/$c; [ \"\$(sha256sum \$d/$tmp | cut -d' ' -f1)\" = $sha ] || { rm -f \$d/$tmp; exit 3; }; echo $sha > \$d/sha256.part; mv \$d/sha256.part \$d/sha256; mv \$d/$tmp \$d/bundle.zip; echo $c > \$HOME/$BUNDLES/latest.part; mv \$HOME/$BUNDLES/latest.part \$HOME/$BUNDLES/latest; cd \$HOME/$BUNDLES && ls -1t | grep -v '^latest$' | tail -n +$((KEEP_BUNDLES+1)) | xargs -r rm -rf" 2>>"$LOG" \
    || { log "bakery did not verify the upload of $c; nothing published"; rm -f "$z"; return 1; }
  rm -f "$z"
  log "published $c ($sha) to bakery"
}

# M1: take the newest bundle bakery holds, check it, and print the app path. Exit 2 for an
# installed bundle and 3 for a skipped bundle. Retry a checksum mismatch once.
pull_bundle() {
  local c sha dir attempt
  c=$(bssh "$BAKERY" "cat \$HOME/$BUNDLES/latest" 2>/dev/null) || { log "no bundle on bakery"; return 1; }
  [ -n "$c" ] || return 1
  [ "$c" = "$(get pulled)" ] && return 2
  [ -e "$STATE/skipped.$c" ] && return 3
  sha=$(bssh "$BAKERY" "cat \$HOME/$BUNDLES/$c/sha256") || return 1
  dir="$STATE/pull-$c"; rm -rf "$dir"; mkdir -p "$dir"
  local mismatches=0 try rc
  for attempt in 1 2; do
    for try in $(seq 1 "$FETCH_TRIES"); do
      with_deadline "$FETCH_CAP" bssh "$BAKERY" "cat \$HOME/$BUNDLES/$c/bundle.zip" > "$dir/bundle.zip"
      rc=$?
      [ "$rc" = 0 ] && break
      log "download of $c failed (try $try/$FETCH_TRIES, rc=$rc$([ "$rc" = 124 ] && echo ", over ${FETCH_CAP}s"))"
      [ "$try" = "$FETCH_TRIES" ] && return 1
      sleep "$((try * 10))"
    done
    [ "$(shasum -a 256 "$dir/bundle.zip" | cut -d' ' -f1)" = "$sha" ] && break
    mismatches=$((mismatches + 1))
    log "sha256 mismatch for $c (download $attempt)"
    [ "$mismatches" = 2 ] && { put "skipped.$c" "sha256 mismatch twice"; return 1; }
  done
  ditto -x -k "$dir/bundle.zip" "$dir/x" || return 1
  local bin="$dir/x/Paseo RS.app/Contents/Resources/bin/paseo"
  # Only system libraries: a Homebrew dylib would exist on the builder, not on this Mac.
  if [ -n "$(otool -L "$bin" | tail -n +2 | grep -v "^[[:space:]]*/usr/lib/\|^[[:space:]]*/System/")" ]; then
    log "bundle $c links libraries outside the system"; return 1
  fi
  echo "$dir/x/Paseo RS.app"
}

# The upgrade id comes only from the deploy's marker line ("ATTEMPT <id> <label>"); any other
# output is build noise and is never parsed. Prints the id, fails when there is no marker.
marker_attempt() {
  local id
  id=$(grep '^ATTEMPT ' <<<"$1" | tail -1 | awk '{print $2}')
  [[ "$id" =~ ^upg_[0-9a-f]+$ ]] || return 1
  echo "$id"
}

# Deployment failure markers carry the kind, commit and reason.
marker_reason() {
  local line
  line=$(grep "^$1 " <<<"$2" | tail -1) || return 1
  [ -n "$line" ] || return 1
  cut -d' ' -f3- <<<"$line"
}

# Waits for an attempt's final outcome by reading the local history (this host's file). Prints the
# outcome, "inconclusive" for a fail whose canary found no provider that could run a turn (not the
# build's fault), or "timeout" after RS_CI_WAIT_SECS (default 3h). Never waits on a guessed id.
wait_attempt() {
  local id=$1 limit=${RS_CI_WAIT_SECS:-10800} deadline out
  deadline=$(( $(date +%s) + limit ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    out=$(python3 -I -c '
import json, sys
last = None
for line in open(sys.argv[1]):
    try: r = json.loads(line)
    except ValueError: continue
    if r.get("attempt") == sys.argv[2]: last = r
if last and last.get("outcome") == "fail" and last.get("inconclusive"):
    print("inconclusive")
elif last and last.get("outcome") in ("pass", "fail", "aborted", "preflight_failed"):
    print(last["outcome"])
' "$HOME/.paseo-rs/upgrade/history.jsonl" "$id" 2>/dev/null)
    if [ -n "$out" ]; then echo "$out"; return 0; fi
    sleep 15
  done
  echo timeout
  return 1
}

ntfy() { # one message per verdict; the topic comes from the cluster record
  local topic=${RS_CI_NTFY:-}
  [ -n "$topic" ] || topic=$("$PASEO" cluster get 2>/dev/null | sed -n 's/.*"ntfy_topic": *"\([^"]*\)".*/\1/p' | head -1)
  [ -n "$topic" ] || { log "no ntfy topic; not notified: $1"; return 0; }
  curl -fsS -m 10 -H "Title: Paseo RS $ROLE" -d "$1" "https://ntfy.sh/$topic" >/dev/null 2>&1 || log "ntfy failed"
}

# On a home cut over to the agent session holder, before the deploy: the commit's upgrade test
# deploys it onto a throwaway holder home that the installed build cut over
# (`holder_upgrades_from_the_previous_build`, docs/rs-deploy.md#holder-protocol-bumps). A build
# that can neither attach to nor replace the running holder fails here, not after the live drain.
# Its own clone and target under RS_CI_TEST_DIR; the live home is never touched. Prints the
# test's last lines on a failure.
# `timeout SECS CMD...` where macOS has no coreutils: Homebrew's gtimeout, else perl, whose alarm
# outlives the exec and kills CMD with SIGALRM after SECS.
run_timeout() { # secs cmd...
  local secs=$1; shift
  if command -v timeout >/dev/null 2>&1; then timeout "$secs" "$@"
  elif command -v gtimeout >/dev/null 2>&1; then gtimeout "$secs" "$@"
  else perl -e 'alarm shift; exec @ARGV or die "exec $ARGV[0]: $!\n"' "$secs" "$@"
  fi
}

# Use the live daemon's PATH, provider settings and per-provider update lock.
# Keep updates outside the build permit. An updater outage must not block a fix.
update_providers() {
  log "$1: checking provider CLIs before deployment"
  python3 -I -u - "$PASEO" <<'PY' 2>&1 | while IFS= read -r line; do log "$1: $line"; done
import json, subprocess, sys

def call(method, timeout=30, **params):
    result = subprocess.run(
        [sys.argv[1], "call", method, json.dumps(params)],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        timeout=timeout, check=True,
    )
    return json.loads(result.stdout)

def inspect(provider):
    return call("provider.installation.inspect.request", provider=provider, refresh=True)

errors = (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError, AttributeError)
try:
    enabled = [row["id"] for row in call("provider.list") if row.get("enabled")]
except errors as exc:
    print(f"provider list unavailable ({type(exc).__name__}), continuing")
    sys.exit(0)

for provider in enabled:
    step = "inspection"
    try:
        info = inspect(provider)
        before = info.get("inspection") or {}
        if not info.get("can_update") or before.get("status") != "installed":
            continue
        version = before.get("version") or "unknown"
        print(f"{provider}: updating from {version}")
        step = "update"
        call("provider.installation.update.request", timeout=200, provider=provider)
        step = "version check"
        after = inspect(provider).get("inspection") or {}
        if after.get("status") != "installed":
            raise ValueError()
        print(f"{provider}: {version} -> {after.get('version') or 'unknown'}")
    except errors as exc:
        print(f"{provider}: {step} failed ({type(exc).__name__}), continuing")
PY
  if [ $? -ne 0 ]; then log "$1: provider check failed, continuing"; fi
}

holder_upgrade_test() { # commit
  local c=$1 dir=${RS_CI_TEST_DIR:-$STATE/holder-test} live=${PASEO_RS_HOME:-$HOME/.paseo-rs} bin out
  [ -L "$live/agent-store.owner" ] || return 0
  [ -d "$dir/src/.git" ] || git clone -q --no-checkout "$REPO" "$dir/src" || { echo "clone failed"; return 1; }
  git -C "$dir/src" fetch -q "$REPO" "$c" 2>/dev/null || git -C "$dir/src" fetch -q origin || { echo "fetch failed"; return 1; }
  git -C "$dir/src" checkout -q --detach "$c" || { echo "checkout failed"; return 1; }
  bin=$(cd "$dir/src/rust" && CARGO_TARGET_DIR="$dir/target" build_phase nice cargo test -p paseo-daemon --test upgrade \
    --no-run --message-format=json 2>>"$LOG" | python3 -I -c '
import json, sys
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "upgrade" and m.get("executable"):
        print(m["executable"])
') || { echo "the upgrade tests did not build"; return 1; }
  [ -n "$bin" ] || { echo "the upgrade tests did not build"; return 1; }
  # A commit from before the test has nothing to run.
  grep -qa holder_upgrades_from_the_previous_build "$bin" || return 0
  out=$(cd "$dir/src/rust/crates/daemon" && run_timeout 1800 env PASEO_UPGRADE_FROM="$PASEO" \
    "$bin" holder_upgrades_from_the_previous_build 2>&1)
  grep -q '^test holder_upgrades_from_the_previous_build \.\.\. ok$' <<<"$out" && return 0
  tail -5 <<<"$out" | tr '\n' ' ' | cut -c1-300
  return 1
}

get() { cat "$STATE/$1" 2>/dev/null; }
put() { printf '%s\n' "$2" > "$STATE/$1.tmp" && mv "$STATE/$1.tmp" "$STATE/$1"; }

# LABEL is the build's version label (`<YYMMDDHHMM>-<revision>`, from the binary's --version), set
# once the deploy wrapper has built it. Display only: state stays keyed by the commit. A verdict names the commit and the label it was for.
record() { # commit verdict detail
  put last "$1 $2 ${LABEL:--} $(date +%s) $3"
  put "verdict.$1" "$2 ${LABEL:--} $(date +%s) $3"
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
# One run at a time. The lock records the owner's pid; a lock whose pid is gone (a killed run) is reclaimed.
# A live owner older than STALE_AFTER is assumed hung: kill it (and its process group) and go on.
STALE_AFTER=${RS_CI_STALE_AFTER:-2700}
if ! mkdir "$STATE/lock" 2>/dev/null; then
  owner=$(cat "$STATE/lock/pid" 2>/dev/null)
  if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then
    since=$(stat -c %Y "$STATE/lock/pid" 2>/dev/null || stat -f %m "$STATE/lock/pid" 2>/dev/null || echo 0)
    age=$(( $(date +%s) - since ))
    [ "$age" -lt "$STALE_AFTER" ] && exit 0
    log "killing stale run pid $owner (lock ${age}s old, cap ${STALE_AFTER}s)"
    pgid=$(ps -o pgid= -p "$owner" 2>/dev/null | tr -d ' ')
    if [ -n "$pgid" ] && [ "$pgid" = "$owner" ] && [ "$pgid" != "$(ps -o pgid= -p $$ | tr -d ' ')" ]; then
      kill -TERM -- "-$pgid" 2>/dev/null
    else
      pkill -TERM -P "$owner" 2>/dev/null; kill -TERM "$owner" 2>/dev/null
    fi
    sleep 3; kill -0 "$owner" 2>/dev/null && kill -KILL "$owner" 2>/dev/null
  fi
  log "reclaiming a lock left by pid ${owner:-unknown}"
  rm -rf "$STATE/lock"; mkdir "$STATE/lock" || exit 0
fi
echo $$ > "$STATE/lock/pid"
trap 'rm -rf "$STATE/lock"' EXIT
if [ -e "$STATE/paused" ]; then log "deploys paused ($(cat "$STATE/paused")); building only"; PAUSED=1; else PAUSED=0; fi
if [ "$ROLE" = m1 ]; then
  IOS_CI="$REPO/scripts/ci/rs-ios-m1.sh"
  out=$(pull_bundle); rc=$?
  # A launchd job kills background children when its process exits. Run the iOS helper under its
  # own LaunchAgent so long builds survive the daemon loop's return and timer ticks can retry.
  if [ -x "$IOS_CI" ] && [ -f "$HOME/Library/LaunchAgents/sh.paseo.rs.ci-m1-ios.plist" ]; then
    if launchctl kickstart "gui/$(id -u)/sh.paseo.rs.ci-m1-ios" 2>/dev/null; then
      log "requested iOS build/sign/install in its own launchd job"
    else
      log "could not start the M1 iOS CI LaunchAgent"
    fi
  elif [ -x "$IOS_CI" ]; then
    log "M1 iOS CI LaunchAgent is missing; run scripts/ci/install.sh m1"
  else
    log "M1 iOS CI helper is missing: $IOS_CI"
  fi
  if [ $rc = 2 ]; then log "newest bundle is already deployed"; exit 0; fi
  if [ $rc = 3 ]; then log "newest bundle was skipped before"; exit 0; fi
  if [ $rc != 0 ]; then log "no bundle to take now"; exit 0; fi
  c=$(bssh "$BAKERY" "cat \$HOME/$BUNDLES/latest")
  # An inconclusive trial is tried again once the gap has passed.
  if [ "$(get "verdict.$c" | cut -d' ' -f1)" = inconclusive ] \
    && [ $(( $(date +%s) - $(get last_deploy_at || echo 0) )) -lt "$MIN_GAP" ]; then
    exit 0
  fi
  update_providers "$c"
  log "deploying bundle $c from bakery"
  # The bundle was built from $c, so its build revision is $c.
  export PASEO_BUILD_REVISION=$c
  OUT=$("$DEPLOY" "$out" 2>>"$LOG"); rc=$?
  if [ "$rc" = 4 ] && WHY=$(marker_reason SKIPPED "$OUT"); then
    log "skipping previously failed bundle $c: $WHY"
    put "skipped.$c" "$WHY"
    record "$c" skipped "$WHY"
  elif [ "$rc" = 3 ] && WHY=$(marker_reason REFUSED "$OUT"); then
    # Not a bad bundle: the next tick tries it again.
    [ "$(get "verdict.$c" | cut -d' ' -f1)" = refused ] || ntfy "M1 daemon refused bundle $c: $WHY"
    record "$c" refused "$WHY"
  elif [ $rc = 0 ] && ATT=$(marker_attempt "$OUT"); then
    date +%s > "$STATE/last_deploy_at"; record "$c" trial "$ATT"
    V=$(wait_attempt "$ATT")
    if [ "$V" = pass ]; then
      put pulled "$c"; record "$c" pass "$ATT"; ntfy "M1 passed bundle $c ($ATT)"
    elif [ "$V" = inconclusive ]; then
      # No canary provider could run a turn: not a bad bundle; tried again after the gap.
      WHY=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-200)
      [ "$(get "verdict.$c" | cut -d' ' -f1)" = inconclusive ] || ntfy "M1 trial of bundle $c was inconclusive: $WHY"
      record "$c" inconclusive "$WHY"
    else
      record "$c" fail "$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-200)"; ntfy "M1 failed bundle $c"
    fi
  else
    record "$c" build-failed "deploy wrapper failed"; ntfy "M1 could not deploy bundle $c"
  fi
  exit 0
fi

git -C "$REPO" fetch -q fork || { log "fetch failed"; exit 0; }
# The build's revision comes from jj, the same way every other build names itself
# (scripts/build-revision.mjs). Builds read it from PASEO_BUILD_REVISION, so the daemon, the
# app and the verdict all carry one string.
TARGET=$(jj -R "$REPO" log -r 'main@fork' --no-graph -T 'commit_id.short(9)' 2>/dev/null)
[ -n "$TARGET" ] || { log "jj could not name fork/main; not building"; exit 0; }
export PASEO_BUILD_REVISION=$TARGET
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
[ "$PAUSED" = 0 ] || { log "$TARGET not built: deploys paused"; put seen "$SEEN"; exit 0; }

# A commit whose upgrade the daemon refused is tried again once the gap has passed since then.
if [ "$(get "verdict.$TARGET" | cut -d' ' -f1)" = refused ] \
  && [ $(( $(date +%s) - $(get refused_at || echo 0) )) -lt "$MIN_GAP" ]; then
  put seen "$SEEN"
  exit 0
fi

update_providers "$TARGET"
if ! WHY=$(holder_upgrade_test "$TARGET"); then
  # The commit cannot take over this home's holder: skipped and counted like a failed trial, with
  # the live daemon untouched.
  log "$TARGET: the holder upgrade test failed: $WHY"
  echo "$TARGET" >> "$STATE/skipped"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  record "$TARGET" test-failed "$WHY"
  ntfy "holder upgrade test failed for $TARGET on $ROLE: $WHY"
  [ "$FAILS" -ge "$MAX_FAILS" ] && { echo "$(date +%s) test" > "$STATE/paused"; ntfy "paused deploys on $ROLE after $FAILS failures"; }
  exit 1
fi

log "building $TARGET"
DEPLOY_LOG_AT=$(deploy_log_size)
OUT=$("$DEPLOY" "$TARGET" 2>>"$LOG"); rc=$?
if [ "$rc" = 4 ] && WHY=$(marker_reason SKIPPED "$OUT"); then
  log "skipping previously failed candidate $TARGET: $WHY"
  echo "$TARGET" >> "$STATE/skipped"
  record "$TARGET" skipped "$WHY"
  exit 0
fi
if [ "$rc" = 3 ] && WHY=$(marker_reason REFUSED "$OUT"); then
  # Built, but the daemon would not start the upgrade (a conflict such as the canary on a holder
  # home, or a config it rejects). The commit is not at fault: it is not skipped, does not count
  # toward the pause, and is tried again after the gap. One alert per commit.
  log "$TARGET: the daemon refused to start the upgrade: $WHY"
  [ "$(get "verdict.$TARGET" | cut -d' ' -f1)" = refused ] || ntfy "daemon refused the upgrade to $TARGET on $ROLE: $WHY"
  record "$TARGET" refused "$WHY"
  date +%s > "$STATE/refused_at"
  put seen "$SEEN"
  exit 1
fi
if [ $rc != 0 ]; then
  log "deploy wrapper failed; see $DEPLOY_LOG"
  # The deploy wrapper builds, then starts the upgrade. A build failure ends here.
  ENDS=$(failure_summary "$DEPLOY_LOG_AT")
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  echo "$TARGET" >> "$STATE/skipped"
  record "$TARGET" build-failed "$ENDS"
  ntfy "build failed $TARGET on $ROLE: $ENDS"
  [ "$FAILS" -ge "$MAX_FAILS" ] && { echo "$(date +%s) build" > "$STATE/paused"; ntfy "paused deploys on $ROLE after $FAILS failures"; }
  exit 1
fi

ATTEMPT=$(marker_attempt "$OUT") || { log "no ATTEMPT line from the deploy; not waiting"; ntfy "no upgrade id from $ROLE deploy of $TARGET"; exit 1; }
date +%s > "$STATE/last_deploy_at"
record "$TARGET" trial "$ATTEMPT"

VERDICT=$(wait_attempt "$ATTEMPT")
if [ "$VERDICT" = pass ]; then
  put fails 0
  record "$TARGET" pass "$ATTEMPT"
  ntfy "passed $TARGET on $ROLE ($ATTEMPT)"
  [ "$ROLE" = m2 ] && publish_bundle "$TARGET"
elif [ "$VERDICT" = inconclusive ]; then
  # The trial's canary found no provider that could run a turn (no quota, signed out, rate
  # limited). The commit is not at fault: it is not skipped, does not count toward the pause, and
  # is tried again once the gap since this deploy has passed. One alert per commit.
  REASON=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-300)
  log "$TARGET: the trial was inconclusive: $REASON"
  [ "$(get "verdict.$TARGET" | cut -d' ' -f1)" = inconclusive ] || ntfy "inconclusive trial of $TARGET on $ROLE: $REASON"
  record "$TARGET" inconclusive "$REASON"
  put seen "$SEEN"
else
  REASON=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-300)
  echo "$TARGET" >> "$STATE/skipped"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  record "$TARGET" fail "$REASON"
  ntfy "failed $TARGET on $ROLE: $REASON"
  [ "$FAILS" -ge "$MAX_FAILS" ] && { echo "$(date +%s) trials" > "$STATE/paused"; ntfy "paused deploys on $ROLE after $FAILS failures"; }
fi
exit 0
