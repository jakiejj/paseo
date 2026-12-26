#!/usr/bin/env bash
# Continuous build and deploy of Paseo RS on one host. Run by a timer (launchd on the Macs,
# a systemd user timer on bakery), never by an agent. See docs/rs-ci.md.
#
#   rs-ci.sh <m2|bakery|m1> [run|status|rollback]
#
#   run       (default) fetch the configured main branch; if it moved, build the newest commit and deploy it
#             with `paseo daemon upgrade`, then wait for the verdict and record it.
#   status    this host's commit, verdict and age; `status` on bakery also lists the Macs
#             from their state files when they are reachable over ssh (RS_CI_PEERS).
#   rollback  `paseo daemon upgrade --rollback` on this host (the previous build, same trial).
set -uo pipefail

# Installed independently on each host. Let paseo-build validate nested permits.
# Deploy priority queues ahead of agent builds; set it per call so the daemon
# this script starts never inherits it.
# Under CI, RS_CI_PHASE names a symlink: the first build step that holds its permit, or the
# upgrade, points it at "started"; CI points it at "cancel" to drop a queued run for a newer
# main. Creating a symlink is atomic, so one side wins, and a cancelled run builds nothing.
CLAIM_STARTED='[ -z "${RS_CI_PHASE:-}" ] || { ln -s started "$RS_CI_PHASE" 2>/dev/null; [ "$(readlink "$RS_CI_PHASE")" = started ] || exit 75; }; exec "$@"'
build_phase() {
  if [ -x "$HOME/.local/bin/paseo-build" ]; then
    PASEO_BUILD_PRIORITY=deploy "$HOME/.local/bin/paseo-build" exec -- /bin/bash -c "$CLAIM_STARTED" claim "$@"
  else
    /bin/bash -c "$CLAIM_STARTED" claim "$@"
  fi
}


ROLE=${1:?role: m2 | bakery | m1}
CMD=${2:-run}
REPO=${RS_CI_REPO:-$HOME/github/paseo}
REMOTE=${RS_CI_REMOTE:-fork}
STATE=${RS_CI_STATE:-$HOME/.paseo-rs/ci}
MIN_GAP=${RS_CI_MIN_GAP:-1800}        # at most one deploy per host per 30 min
MAX_FAILS=3                           # consecutive failures before deploys pause
LOG=$STATE/rs-ci.log
mkdir -p "$STATE"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:$HOME/.local/bin:$PATH"

case $ROLE in
  m2)     PASEO=${RS_CI_PASEO:-/Applications/Paseo RS.app/Contents/Resources/bin/paseo}
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy-mac ;;
  bakery) PASEO=${RS_CI_PASEO:-$HOME/.local/bin/paseo-rs}
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy ;;
  m1)     PASEO=${RS_CI_PASEO:-/Applications/Paseo RS.app/Contents/Resources/bin/paseo}
          DEPLOY=$HOME/.local/bin/paseo-rs-deploy-mac ;;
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

# Mac desktop archives stay on the producing Mac. Resolve Bonjour once per
# connection and pin SSH to the directly connected Wi-Fi/Ethernet interface.
BUNDLES=.paseo-rs/ci/mac-bundles
KEEP_BUNDLES=2
peer_ssh() {
  local peer address route_info iface source
  case "$ROLE" in
    m1) peer=m2.local ;;
    m2) peer=m1.local ;;
    *) return 1 ;;
  esac
  address=$(dscacheutil -q host -a name "$peer" | awk '/^ip_address: / {print $2; exit}') || return 1
  [[ "$address" =~ ^(10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)[0-9.]+$ ]] || return 1
  route_info=$(route -n get "$address") || return 1
  [[ "$route_info" != *GATEWAY* && "$route_info" != *gateway:* ]] || return 1
  iface=$(awk '/interface:/ {print $2}' <<<"$route_info")
  [[ "$iface" =~ ^en[0-9]+$ ]] || return 1
  source=$(ipconfig getifaddr "$iface") || return 1
  [ -n "$source" ] && [ "$source" != "$address" ] || return 1
  # Ignore host aliases, jump hosts and multiplexed connections. Require an
  # already trusted host key for the peer's name, including after DHCP changes.
  # Only the signed iFirst archive is streamed on stdin.
  local stdin_flag=-n
  if [ "$CMD" = ios-store ]; then stdin_flag=; fi
  ssh -4 $stdin_flag -F /dev/null -b "$source" -o "HostName=$address" -o "HostKeyAlias=$peer" -o StrictHostKeyChecking=yes \
    -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=10 -o ServerAliveCountMax=2 \
    "$peer" "$@"
}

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

# The label carries eight digits of the nine-digit revision used for the archive.
matches_revision() {
  local label
  label=$("$1" --version 2>/dev/null) || return 1
  [[ "$label" = *-"$2" ]] || [[ "$label" = *-"${2:0:8}" ]]
}

# The checksum appears only after the complete archive. Keep the two newest
# passed builds locally, even when the other Mac is asleep.
publish_bundle() (
  set -e
  local c=$1 app="${PASEO_DEPLOY_APP:-/Applications/Paseo RS.app}" root="$HOME/$BUNDLES" tmp sha
  matches_revision "$app/Contents/Resources/bin/paseo" "$c" || { log "installed bundle does not match $c"; exit 1; }
  mkdir -p "$root"
  tmp=$(mktemp -d "$root/.pending.XXXXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  ditto -c -k --sequesterRsrc --keepParent "$app" "$tmp/bundle.zip"
  sha=$(shasum -a 256 "$tmp/bundle.zip" | cut -d' ' -f1)
  [[ "$sha" =~ ^[a-f0-9]{64}$ ]] || exit 1
  echo "$sha" > "$tmp/sha256"
  rm -rf "$root/$c"
  mv "$tmp" "$root/$c"
  (cd "$root" && ls -1t | grep -E '^[a-f0-9]{9}$' | tail -n +$((KEEP_BUNDLES+1)) |
    while read -r rev; do rm -rf "$rev"; done)
  log "cached passed Mac bundle $c ($sha) for direct LAN reuse"
)

# A failed pull keeps nothing: the next try starts over, and may be for another commit.
pull_bundle() {
  fetch_bundle "$1" || { rm -rf "$STATE/pull-$1"; return 1; }
}
fetch_bundle() {
  local c=$1 sha dir attempt
  sha=$(peer_ssh "cat \$HOME/$BUNDLES/$c/sha256" 2>/dev/null) || return 1
  [[ "$sha" =~ ^[a-f0-9]{64}$ ]] || return 1
  dir="$STATE/pull-$c"; rm -rf "$dir"; mkdir -p "$dir"
  local try rc links
  for attempt in 1 2; do
    for try in $(seq 1 "$FETCH_TRIES"); do
      with_deadline "$FETCH_CAP" peer_ssh "cat \$HOME/$BUNDLES/$c/bundle.zip" > "$dir/bundle.zip"
      rc=$?
      [ "$rc" = 0 ] && break
      log "download of $c failed (try $try/$FETCH_TRIES, rc=$rc$([ "$rc" = 124 ] && echo ", over ${FETCH_CAP}s"))"
      [ "$try" = "$FETCH_TRIES" ] && return 1
      sleep "$((try * 10))"
    done
    [ "$(shasum -a 256 "$dir/bundle.zip" | cut -d' ' -f1)" = "$sha" ] && break
    log "sha256 mismatch for $c (download $attempt)"
    [ "$attempt" = 2 ] && return 1
  done
  ditto -x -k "$dir/bundle.zip" "$dir/x" || return 1
  local bin="$dir/x/Paseo RS.app/Contents/Resources/bin/paseo"
  # Only system libraries: a Homebrew dylib would exist on the builder, not on this Mac.
  lipo "$bin" -verify_arch arm64 || return 1
  links=$(otool -L "$bin") || return 1
  if [ -n "$(echo "$links" | tail -n +2 | grep -v "^[[:space:]]*/usr/lib/\|^[[:space:]]*/System/")" ]; then
    log "bundle $c links libraries outside the system"; return 1
  fi
  matches_revision "$bin" "$c" || { log "bundle revision mismatch for $c"; return 1; }
  rm -f "$dir/bundle.zip"
  echo "$dir/x/Paseo RS.app"
}

# The commit a build label (`<stamp>-<8 or 9 digits>`) names, in full. Fails when it names none here.
label_commit() {
  [[ "$1" =~ -([a-f0-9]{8,9})$ ]] || return 1
  git -C "$REPO" rev-parse --verify -q "${BASH_REMATCH[1]}^{commit}"
}
installed_commit() { label_commit "$("$PASEO" --version 2>/dev/null | awk 'NR==1 {print $2}')"; }
# The commit of the web app bakery serves (packages/app/build-env.cjs stamps it).
web_commit() {
  label_commit "-$(sed -n 's/.*"snapshotRevision":"\([a-f0-9]*\)".*/\1/p' "${PASEO_RS_HOME:-$HOME/.paseo-rs}/web/build-label.js" 2>/dev/null)"
}

# Whether what one surface ships differs between two commits. Surfaces: linux (the bakery daemon),
# web (the web app bakery serves), mac (the desktop bundle: daemon, renderer, main process), ios.
# Prints the first paths that matter. Returns 10 only when nothing does: a path no rule knows, or
# any error, counts as a change, so a gap in these rules costs a build and never drops one.
affected() { # surface from to
  python3 -I - "$REPO" "$@" <<'PY'
import re, subprocess, sys

repo, surface, old, new = sys.argv[1:]

def git(*args):
    return subprocess.run(["git", "-C", repo, *args], stdout=subprocess.PIPE, check=True).stdout.decode("utf-8", "replace")

DAEMON = {"linux", "mac"}
APP = {"web", "mac", "ios"}
# The first match decides. Paths are relative to the repo root.
RULES = [(re.compile(pattern), surfaces) for pattern, surfaces in [
    # Tests and their fixtures.
    (r".*\.(test|spec|e2e)\.[cm]?[jt]sx?$", set()),
    (r"rust/crates/[^/]+/(tests|benches)/", set()),
    (r"rust/crates/[^/]+/src/(.*/)?tests(\.rs$|/)", set()),
    (r"rust/app-adapter/test/", set()),
    (r"packages/[^/]+/(tests?|e2e|maestro|perf|test-stubs|\.vitest-attachments)/", set()),
    (r"packages/.*/(__tests__|__snapshots__|test-utils)/", set()),
    (r"packages/server/src/server/parity/", set()),
    (r"(packages/[^/]+|rust/app-adapter)/(vitest|playwright)(\.[^/]+)?\.config\.ts$", set()),
    # Docs, assets for stores and the site, and tooling that runs outside a build.
    (r"[^/]*\.md$|rust/[^/]*\.md$|packages/([^/]+/)+(README|CHANGELOG)\.md$", set()),
    (r"(docs|public-docs|assets|fastlane|docker|nix|plugin-examples|skills|\.github|\.claude|\.agents)/", set()),
    (r"(flake\.(nix|lock)|knip\.json|lefthook\.yml|paseo\.json|\.ox[a-z]+rc\.json|vitest\.config\.ts|\.gitignore|\.dockerignore|LICENSE)$", set()),
    (r"packages/(website|cli)/|packages/app/(gpui|fastlane|\.eas)/", set()),
    # Installed by hand (scripts/ci/install.sh), so a build does not carry them.
    (r"scripts/(ci/|rs-ci\.sh$|upstream-)|rust/scripts/", set()),
    (r"scripts/(oxlint|test-support)/", set()),
    # The daemon.
    (r"rust/(app-adapter|client-ts)/", APP),
    (r"rust/crates/(bench|codegen)/|rust/compat-gateway/", set()),
    (r"rust/crates/lan/", DAEMON | {"ios"}),
    (r"plugins/claude-usage-source/icon\.svg$", DAEMON),
    # The iOS app links only paseo-lan, so it takes a dependency bump with its next build.
    (r"rust/", DAEMON),
    (r"plugins/", set()),
    # The apps.
    (r"scripts/build-desktop-rs\.mjs$|packages/(desktop|server)/", {"mac"}),
    (r"scripts/build-ios-device\.mjs$", {"ios"}),
    (r"scripts/build-(apk|ios-simulator)\.mjs$", set()),
    (r"packages/(app/modules/[^/]+|expo-two-way-audio|react-native-enriched-markdown)/android/", set()),
    (r"packages/(app/modules/[^/]+|expo-two-way-audio|react-native-enriched-markdown)/ios/", {"ios"}),
    (r"packages/app/.*\.android\.[jt]sx?$", set()),
    (r"packages/app/.*\.(ios|native)\.[jt]sx?$", {"ios"}),
    (r"packages/app/.*\.electron\.[jt]sx?$", {"mac"}),
    (r"packages/app/.*\.web\.[jt]sx?$", {"web", "mac"}),
    (r"packages/|patches/|package(-lock)?\.json$|scripts/(apply-rs-web-icons|generate-rs-icons)\.mjs$", APP),
]]

def ships(path):
    return next((surface in surfaces for rule, surfaces in RULES if rule.match(path)), True)

# Rust keeps unit tests and per-OS code inside the source file. Drop the items this surface never
# compiles before comparing. Only an item that opens a block and closes it at its own indentation
# (as rustfmt writes it) is dropped; anything else stays and counts.
OTHER_OS = {"linux": r'target_os = "macos"|not\(target_os = "linux"\)',
            "mac": r'target_os = "linux"|not\(target_os = "macos"\)'}.get(surface, r"test")
ITEM = re.compile(
    r"^(?P<i> *)#\[cfg\((?:test|all\(test, [^\]\n]*\)|" + OTHER_OS + r")\)\]\n"
    r"(?P=i)(?:pub(?:\([^)\n]*\))? )?(?:(?:async|unsafe|const) )*(?:fn|mod|impl|struct|enum)\b[^\n]*\{\n"
    r".*?^(?P=i)\}\n", re.M | re.S)

def same_rust(path):
    before, after = (ITEM.sub("", git("show", f"{rev}:{path}")) for rev in (old, new))
    return before == after

hits = []
fields = git("diff", "--name-status", "--no-renames", "-z", old, new).split("\0")
for status, path in zip(fields[::2], fields[1::2]):
    if ships(path) and not (status == "M" and path.endswith(".rs") and same_rust(path)):
        hits.append(path)
if not hits:
    sys.exit(10)
print(" ".join(hits[:3]) + (f" and {len(hits) - 3} more" if len(hits) > 3 else ""))
PY
}
unaffected() { affected "$@" >/dev/null 2>&1; [ $? = 10 ]; }

# M2 deploys at most every 30 minutes, so it rarely has a bundle for main's tip. When it has none,
# M1 takes the newest one M2 still publishes that lies between M1's installed build and the tip.
# Prints those revisions newest first; prints nothing when the installed revision is unknown.
older_bundles() { # tip
  local tip=$1 installed listing rev
  installed=$(installed_commit) || return 0
  listing=$(peer_ssh "ls -1 \$HOME/$BUNDLES" 2>/dev/null) || return 0
  while IFS= read -r rev; do
    [[ "$rev" =~ ^[a-f0-9]{9}$ ]] || continue
    [ "$rev" != "$tip" ] && [ ! -e "$STATE/skipped.$rev" ] || continue
    if grep -qx "$rev" "$STATE/skipped" 2>/dev/null; then continue; fi
    git -C "$REPO" rev-parse --verify -q "$rev^{commit}" >/dev/null || continue
    git -C "$REPO" merge-base --is-ancestor "$rev" "$tip" || continue
    git -C "$REPO" merge-base --is-ancestor "$installed" "$rev" || continue
    [ "$(git -C "$REPO" rev-parse "$rev^{commit}")" != "$installed" ] || continue
    # A descendant has more ancestors, so the newest sorts first.
    echo "$(git -C "$REPO" rev-list --count "$rev") $rev"
  done <<<"$listing" | sort -rn | cut -d' ' -f2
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

# A bare osascript process cannot reliably request Notification Center permission.
install_mac_alert() (
  set -e
  mkdir -p "$HOME/Applications"
  tmp=$(mktemp -d "$HOME/Applications/.ci-alert.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  app="$tmp/Paseo CI.app"
  osacompile -o "$app" -e 'set msg to system attribute "RS_CI_ALERT"' \
    -e 'if msg is not "" then display notification msg with title "Paseo CI" sound name "Basso"'
  /usr/libexec/PlistBuddy -c 'Add :LSUIElement bool true' "$app/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c 'Add :CFBundleIdentifier string local.paseo.ci-alert' "$app/Contents/Info.plist"
  codesign --force --sign - "$app"
  mv "$app" "$HOME/Applications/"
)

mac_alert() {
  [ "$ROLE" != bakery ] || return 0
  local app="$HOME/Applications/Paseo CI.app"
  if [ ! -d "$app" ]; then
    install_mac_alert
    if [ $? != 0 ]; then log "could not install Paseo CI notifications"; return 0; fi
  fi
  open -gn --env "RS_CI_ALERT=$ROLE: $1" "$app" || log "could not launch Paseo CI notification"
}

mac_update_impact() {
  local home_dir=${PASEO_RS_HOME:-$HOME/.paseo-rs} live target version
  echo "Daemon — Updates and briefly disconnects clients. Paseo RS relaunches on success."
  if [ -L "$home_dir/agent-store.owner" ]; then
    # Compare the running holder with the pinned source, not the installed CLI,
    # which can be newer than a busy holder.
    live=$("$PASEO" daemon holder-status 2>/dev/null | sed -nE 's/^holder-status .*"protocol":([0-9]+).*/\1/p')
    target=$(git -C "$REPO" show "$TARGET:rust/crates/agents/src/runtime/holder.rs" 2>/dev/null |
      sed -nE 's/^pub const PROTOCOL: u32 = ([0-9]+);.*/\1/p')
    if [[ ! "$live" =~ ^[0-9]+$ || ! "$target" =~ ^[0-9]+$ ]]; then
      echo "⚠ Agent holder may restart. Protocol compatibility is unknown. Active work may be interrupted."
    elif [ "$live" = "$target" ]; then
      echo "Provider holder — Updates when idle. If agents stay busy, the current holder and active turns keep running."
    else
      echo "⚠ Agent holder restart required (protocol $live → $target). Unfinished turns, pending approvals and background tasks may be interrupted."
    fi
  else
    echo "Agents — The daemon waits for running turns to finish. Turns still running at the deadline are interrupted."
  fi
  version=$(git -C "$REPO" show "$TARGET:rust/Cargo.toml" 2>/dev/null |
    sed -nE 's/^version = "([0-9A-Za-z.+-]+)"$/\1/p' | head -1)
  if [ -n "$version" ] && [ -S "$home_dir/pty-$version.sock" ]; then
    echo "Terminal holder — Reuses v$version. Shells and jobs keep running."
  elif [ -n "$version" ]; then
    echo "Terminal holder — New terminals use v$version. Existing shells and jobs keep running on their current holders."
  else
    echo "Terminal holder — Existing shells and jobs keep running on their current holders."
  fi
}

# Nobody can see or answer the prompt: the display is asleep, the screen is locked, or this user's
# session is not on the console (login window, another user). The panel's own check runs in a
# launchd process, where it missed a locked screen; these read the shell-visible state instead.
# Any read that fails counts as attended, so the prompt still decides.
mac_unattended() {
  local state
  state=$(pmset -g systemstate 2>/dev/null)
  if [[ "$state" = *"Capabilities are:"* && "$state" != *"Capabilities are:"*Graphics* ]]; then
    echo "display asleep"; return 0
  fi
  ioreg -n Root -d1 -a 2>/dev/null | python3 -I -c '
import os, plistlib, sys
try:
    users = plistlib.loads(sys.stdin.buffer.read()).get("IOConsoleUsers") or []
except Exception:
    sys.exit(1)
mine = [u for u in users if u.get("kCGSSessionUserIDKey") == os.getuid()]
if not any(u.get("kCGSSessionOnConsoleKey") for u in mine):
    print("session not on the console")
elif any(u.get("CGSSessionScreenIsLocked") for u in mine):
    print("screen locked")
else:
    sys.exit(1)
'
}

confirm_mac_update() {
  local current stamp next range notes choice why
  if why=$(mac_unattended); then
    log "$TARGET unattended: updating without prompt ($why)"
    return 0
  fi
  current=$("$PASEO" --version 2>/dev/null | awk 'NR==1 {print $2}') || current=
  stamp=$(TZ=America/Los_Angeles git -C "$REPO" log -1 --format=%cd --date=format-local:%y%m%d%H%M "$TARGET" 2>/dev/null)
  next=$TARGET
  if [[ "$stamp" =~ ^[0-9]{10}$ ]]; then next="$stamp-${TARGET:0:8}"; fi
  range=$TARGET
  if [[ "$current" =~ -([a-f0-9]{8,9})$ ]]; then
    range="${BASH_REMATCH[1]}..$TARGET"
  fi
  notes=$(git -C "$REPO" log --first-parent -6 --format='• %s' "$range" 2>/dev/null | cut -c1-110)
  local marker="${PASEO_RS_HOME:-$HOME/.paseo-rs}/update-countdown"
  touch "$marker" || return 1
  choice=$(osascript -l JavaScript - "${current:-Unknown}" "$next" "${notes:-Change summary unavailable.}" "$(mac_update_impact)" "$marker" <<'JXA'
ObjC.import("AppKit");
ObjC.import("CoreGraphics");
function run(args) {
  const app = $.NSApplication.sharedApplication;
  app.setActivationPolicy($.NSApplicationActivationPolicyAccessory);
  // Promote only warnings from the impact report, never text from commit subjects.
  const impact = args[3].split("\n");
  const warningIndex = impact.findIndex(line => line.startsWith("⚠ "));
  const warning = warningIndex < 0 ? "" : impact.splice(warningIndex, 1)[0];
  const details = $.NSTextField.wrappingLabelWithString(
    "Current: " + args[0] + "\nNew: " + args[1] + "\n\n" + impact.join("\n") + "\n\nRecent changes\n" + args[2]
  );
  details.preferredMaxLayoutWidth = 500;
  const height = Math.ceil(details.intrinsicContentSize.height);
  details.frame = $.NSMakeRect(20, 94, 500, height);
  const banner = warning ? $.NSTextField.wrappingLabelWithString(warning) : null;
  let bannerHeight = 0;
  if (banner) {
    banner.font = $.NSFont.boldSystemFontOfSize(15);
    banner.textColor = $.NSColor.systemRedColor;
    banner.preferredMaxLayoutWidth = 500;
    bannerHeight = Math.ceil(banner.intrinsicContentSize.height) + 12;
    banner.frame = $.NSMakeRect(20, height + 106, 500, bannerHeight - 12);
  }
  const panel = $.NSPanel.alloc.initWithContentRectStyleMaskBackingDefer(
    $.NSMakeRect(0, 0, 540, height + bannerHeight + 114),
    $.NSWindowStyleMaskTitled | $.NSWindowStyleMaskNonactivatingPanel,
    $.NSBackingStoreBuffered, false
  );
  panel.title = "Paseo RS update";
  panel.becomesKeyOnlyIfNeeded = true;
  panel.hidesOnDeactivate = false;
  panel.level = $.NSFloatingWindowLevel;
  panel.collectionBehavior = $.NSWindowCollectionBehaviorCanJoinAllSpaces |
    $.NSWindowCollectionBehaviorFullScreenAuxiliary;
  if (banner) panel.contentView.addSubview(banner);
  panel.contentView.addSubview(details);
  const countdown = $.NSTextField.labelWithString("");
  countdown.frame = $.NSMakeRect(20, 56, 500, 22);
  countdown.font = $.NSFont.boldSystemFontOfSize(13);
  panel.contentView.addSubview(countdown);
  let outcome;
  ObjC.registerSubclass({
    name: "PaseoUpdateActions",
    methods: {
      "choose:": {
        types: ["void", ["id"]],
        implementation: function(sender) {
          // JXA can bridge NSInteger tags as strings.
          outcome = Number(sender.tag) === 1 ? "Update now" : "Not now";
        }
      }
    }
  });
  const actions = $.PaseoUpdateActions.alloc.init;
  function button(title, tag, x, primary = false) {
    const control = $.NSButton.buttonWithTitleTargetAction(title, actions, "choose:");
    control.tag = tag;
    control.frame = $.NSMakeRect(x, 12, 134, 32);
    if (primary) {
      // The panel never becomes key, so a tinted bezel renders gray. Paint the
      // fill on a layer so the primary action stays blue.
      control.frame = $.NSMakeRect(x + 6, 16, 122, 24);
      control.bordered = false;
      control.wantsLayer = true;
      control.layer.backgroundColor = $.NSColor.systemBlueColor.CGColor;
      control.layer.cornerRadius = 6;
      control.font = $.NSFont.boldSystemFontOfSize(13);
      control.contentTintColor = $.NSColor.whiteColor;
    }
    panel.contentView.addSubview(control);
  }
  button("Not now", 0, 250);
  button("Update now", 1, 390, true);
  let seconds = 10;
  function render(paused = false) {
    countdown.stringValue = paused
      ? "Countdown paused while this prompt is focused or hovered"
      : "Updating automatically in " + seconds + (seconds === 1 ? " second" : " seconds");
  }
  function pointerIsOverPanel() {
    const mouse = $.NSEvent?.mouseLocation;
    const frame = panel.frame;
    if (!mouse || !frame) return false;
    const origin = frame.origin;
    const size = frame.size;
    return mouse.x >= origin.x && mouse.x <= origin.x + size.width &&
      mouse.y >= origin.y && mouse.y <= origin.y + size.height;
  }
  // Nobody can see a prompt on a locked, asleep or switched-out session, so the update proceeds.
  function away() {
    const session = ObjC.deepUnwrap(ObjC.castRefToObject($.CGSessionCopyCurrentDictionary()));
    return !session || !session.kCGSSessionOnConsoleKey || session.CGSSessionScreenIsLocked ||
      $.CGDisplayIsAsleep($.CGMainDisplayID());
  }
  function visible() {
    return panel.occlusionState & $.NSWindowOcclusionStateVisible;
  }
  render();
  panel.center;
  panel.orderFrontRegardless;
  let previous = Date.now();
  try {
    // Dispatch clicks without running a modal session or making the panel key.
    while (!outcome) {
      const remaining = previous + 1000 - Date.now();
      if (remaining > 0) {
        const event = app.nextEventMatchingMaskUntilDateInModeDequeue(
          // JXA rounds the 64-bit NSEventMaskAny and loses the mouse bits.
          0xffffffff, $.NSDate.dateWithTimeIntervalSinceNow(remaining / 1000),
          $.NSDefaultRunLoopMode, true
        );
        if (!event.isNil()) app.sendEvent(event);
        app.updateWindows;
        continue;
      }
      if (!$.NSFileManager.defaultManager.fileExistsAtPath(args[4])) return "Cancelled";
      const now = Date.now();
      if (away()) return "Away";
      if (!visible() || now - previous > 2000) return "Hidden";
      previous = now;
      if (panel.isKeyWindow || pointerIsOverPanel()) {
        render(true);
        continue;
      }
      if (--seconds === 0) return "Automatic";
      render();
    }
    return outcome;
  } finally {
    panel.orderOut(null);
  }
}
JXA
  ) || choice=
  # A request can land between the final timer tick and the shell waking up.
  if ! rm "$marker" 2>/dev/null; then choice=Cancelled; fi
  case "$choice" in
    "Update now"|Automatic|Away) log "$TARGET update confirmed: $choice"; return 0 ;;
    *) log "$TARGET countdown stopped: ${choice:-dialog unavailable}; retry next tick" ;;
  esac
  return 1
}

notify_failure() { # pause reason, local summary, ntfy details
  local summary="$2 ($TARGET)"
  if [ "$FAILS" -ge "$MAX_FAILS" ]; then
    echo "$(date +%s) $1" > "$STATE/paused"
    summary="Deployments paused after $FAILS failures. $summary"
  fi
  mac_alert "$summary"
  if [ "$1" = trials ]; then ntfy_verdict "$3"; else ntfy "$3"; fi
  if [ "$FAILS" -ge "$MAX_FAILS" ]; then ntfy "paused deploys on $ROLE after $FAILS failures"; fi
}

# A rollback or failed trial can leave an older daemon serving. It has no
# upgrade notifications, so keep the previous CI delivery in that case.
ntfy_verdict() {
  # A timeout is a CI alert, not a verdict recorded by the daemon.
  if [ "${VERDICT:-}" != timeout ] && python3 -I - "$PASEO" <<'PYTHON'
import json, os, subprocess, sys, time

# After a handback the verdict can be visible before the socket reopens.
for attempt in range(3):
    try:
        raw = subprocess.check_output([sys.argv[1], "call", "notify.config.get", "{}"],
                                      stderr=subprocess.DEVNULL, timeout=3)
        cfg = json.loads(raw)
        if not cfg.get("upgrade_verdicts"):
            sys.exit(1)
        topic = os.environ.get("RS_CI_NTFY")
        if not topic or (cfg["enabled"] and cfg["subscribe_url"] == "https://ntfy.sh/" + topic):
            sys.exit(0)
        sys.exit(1)
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, AttributeError):
        if attempt < 2:
            time.sleep(1)
sys.exit(1)
PYTHON
  then
    return 0
  fi
  ntfy "$1"
}

ntfy() { # CI alerts outside a daemon trial can still use the cluster topic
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
  # An update that waits for an answer asks on every tick. One pass per pair of builds is enough.
  [ "$(get tested)" != "$c ${BASE:-}" ] || return 0
  [ -d "$dir/src/.git" ] || git clone -q --no-checkout "$REPO" "$dir/src" || { echo "clone failed"; return 1; }
  git -C "$dir/src" fetch -q "$REPO" "$c" 2>/dev/null || git -C "$dir/src" fetch -q origin || { echo "fetch failed"; return 1; }
  git -C "$dir/src" checkout -q --detach "$c" || { echo "checkout failed"; return 1; }
  # Provider parity shares this target and builds without a label, so a label here would recompile every crate.
  bin=$(cd "$dir/src/rust" && unset PASEO_BUILD_REVISION PASEO_BUILD_STAMP && CARGO_TARGET_DIR="$dir/target" build_phase nice cargo test -p paseo-daemon --test upgrade \
    --no-run --message-format=json,json-render-diagnostics 2>>"$LOG" | python3 -I -c '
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
  if grep -q '^test holder_upgrades_from_the_previous_build \.\.\. ok$' <<<"$out"; then
    put tested "$c ${BASE:-}"
    return 0
  fi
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

# `affected <linux|web|mac|ios> <from> <to>`: 0 and the paths that matter, or 10 when none do.
# rs-ios-m1.sh asks this too.
if [ "$CMD" = affected ]; then affected "${3:?surface}" "${4:?from}" "${5:?to}"; exit $?; fi

case "$CMD" in
  ios-profile|ios-store|ios-install)
    [[ "$ROLE" = m1 ]] || exit 2
    if [[ "$CMD" = ios-profile ]]; then
      case "${3-A}" in
        A) peer_ssh '~/.local/bin/paseo-rs-ios-sign-m2 export-profile-a' ;;
        B) peer_ssh '~/.local/bin/paseo-rs-ios-sign-m2 export-profile-b' ;;
        *) exit 2 ;;
      esac
    else
      [[ "${3:-}" =~ ^[a-f0-9]{64}$ ]] || exit 2
      peer_ssh "~/.local/bin/paseo-rs-ios-sign-m2 $CMD $3"
    fi
    exit $?
    ;;
esac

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
  [ "$rc" = 0 ] || mac_alert "Rollback failed"
  ntfy_verdict "rollback $([ $rc = 0 ] && echo passed || echo failed) on $ROLE"
  exit $rc
fi

# ---- run ----
[ "$CMD" = run ] || { echo "unknown CI command: $CMD" >&2; exit 2; }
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
# A run killed after a successor reclaimed the lock must leave the successor's lock alone.
trap '[ -z "${WATCHER:-}" ] || kill "$WATCHER" 2>/dev/null
  [ "$(cat "$STATE/lock/pid" 2>/dev/null)" != $$ ] || rm -rf "$STATE/lock"' EXIT
PHASE=$STATE/lock/phase
unset RS_CI_PHASE
# Bundles left by a run that was killed or stopped early. No run reuses them, and the lock means
# none is in use.
rm -rf "$STATE"/pull-*
# The daemon leaves this when agents have run an old build for hours and its notifications are off.
OLD_HOLDER=${PASEO_RS_HOME:-$HOME/.paseo-rs}/upgrade/old-holder-alert
if [ -s "$OLD_HOLDER" ]; then ntfy "$(cat "$OLD_HOLDER")"; rm -f "$OLD_HOLDER"; fi
if [ -e "$STATE/paused" ]; then log "deploys paused ($(cat "$STATE/paused")); building only"; PAUSED=1; else PAUSED=0; fi
if [ "$ROLE" = m1 ]; then
  IOS_CI="$REPO/scripts/ci/rs-ios-m1.sh"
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
fi
if [ "$ROLE" != bakery ]; then
  jj -R "$REPO" git fetch --remote "$REMOTE" -b main || { log "fetch failed"; exit 0; }
else
  git -C "$REPO" fetch -q "$REMOTE" || { log "fetch failed"; exit 0; }
fi
# The build's revision comes from jj, the same way every other build names itself
# (scripts/build-revision.mjs). Builds read it from PASEO_BUILD_REVISION, so the daemon, the
# app and the verdict all carry one string.
TARGET=$(jj -R "$REPO" log -r "main@$REMOTE" --no-graph -T 'commit_id.short(9)' 2>/dev/null)
[ -n "$TARGET" ] || { log "jj could not name $REMOTE/main; not building"; exit 0; }
if [ "$ROLE" != bakery ]; then
  [[ "$TARGET" =~ ^[a-f0-9]{9}$ ]] || { log "invalid Mac revision"; exit 1; }
  [ ! -e "$STATE/skipped.$TARGET" ] || exit 0
  # M1 installations from before the common loop only recorded "pulled".
  if [ "$ROLE" = m1 ] && [ ! -s "$STATE/seen" ] && [ "$(get pulled)" = "$TARGET" ]; then
    put seen "$TARGET"
    exit 0
  fi
fi
export PASEO_BUILD_REVISION=$TARGET
SEEN=$(get seen)
if [ "$TARGET" = "$SEEN" ]; then exit 0; fi
put seen "$TARGET"   # newest only: a commit that moved on before its build starts is skipped
if [ "$(get skipped | grep -c "^$TARGET\$")" -gt 0 ]; then log "$TARGET was skipped before"; exit 0; fi

# Build only when main changed something this host ships since the build it runs. The comparison
# starts at the installed build, so changes behind a skipped, failed or deferred commit still count.
WEB_ONLY=0
if BASE=$(installed_commit) && [ -n "$BASE" ]; then
  SURFACE=mac
  [ "$ROLE" != bakery ] || SURFACE=linux
  if unaffected "$SURFACE" "$BASE" "$TARGET"; then
    if [ "$ROLE" = bakery ] && ! { WEB_BASE=$(web_commit) && unaffected web "$WEB_BASE" "$TARGET"; }; then
      WEB_ONLY=1
    else
      log "$TARGET changes nothing $ROLE ships since ${BASE:0:9}; not building"
      exit 0
    fi
  fi
fi

# At most one deploy per 30 min: a newer commit waits for the gap to pass.
LAST_DEPLOY=$(get last_deploy_at || echo 0)
if [ $(( $(date +%s) - ${LAST_DEPLOY:-0} )) -lt "$MIN_GAP" ]; then
  log "$TARGET waits: the last deploy was under 30 min ago"
  put seen "$SEEN"
  exit 0
fi
[ "$PAUSED" = 0 ] || { log "$TARGET not built: deploys paused"; put seen "$SEEN"; exit 0; }

# A commit whose upgrade the daemon refused, or whose build ran out of disk, is tried again once the
# gap has passed since then.
refused_recently() {
  [[ "$(get "verdict.$TARGET" | cut -d' ' -f1)" =~ ^(refused|no-space)$ ]] \
    && [ $(( $(date +%s) - $(get refused_at || echo 0) )) -lt "$MIN_GAP" ]
}
if refused_recently; then
  put seen "$SEEN"
  exit 0
fi

# Timer ticks never overlap, so the run itself watches main while it is queued, that is before its
# first build step holds a pool permit (build_phase) or the upgrade starts. When main moves past
# TARGET, it claims the phase as "cancel", stops its queued work and starts over on the new main.
# M1 deploys M2's bundles, and a newer main does not give it a newer bundle, so it never cancels.
kill_tree() { # pid, pid whose subtree to spare
  local p
  for p in $(pgrep -P "$1"); do
    [ "$p" != "$2" ] || continue
    kill_tree "$p" "$2"
    kill -TERM "$p" 2>/dev/null
  done
}
watch_main() { # run pid
  local self tip full
  self=$(exec sh -c 'echo $PPID')
  full=$(git -C "$REPO" rev-parse --verify -q "$TARGET^{commit}") || return 0
  while [ ! -L "$PHASE" ] && kill -0 "$1" 2>/dev/null; do
    sleep "${RS_CI_WATCH_SECS:-60}"
    tip=$(git -C "$REPO" ls-remote "$REMOTE" refs/heads/main 2>/dev/null | awk '{print $1; exit}')
    [[ "$tip" =~ ^[a-f0-9]{40}$ ]] && [ "$tip" != "$full" ] || continue
    # A main moved back to an ancestor is not newer.
    ! git -C "$REPO" merge-base --is-ancestor "$tip" "$full" 2>/dev/null || continue
    ln -s cancel "$PHASE" 2>/dev/null
    [ "$(readlink "$PHASE")" = cancel ] || return 0
    echo "${tip:0:9}" > "$STATE/lock/newer"
    kill_tree "$1" "$self"
    return 0
  done
}
# Called after each step a cancel can interrupt. Not a failure: no skip, no count, no alert, and
# the deploy gap is unchanged.
restart_if_cancelled() {
  [ "$(readlink "$PHASE" 2>/dev/null)" = cancel ] || return 0
  log "cancelled queued $TARGET for $(cat "$STATE/lock/newer" 2>/dev/null)"
  rm -rf "$STATE/pull-$TARGET"
  put seen "$SEEN"
  wait "$WATCHER" 2>/dev/null
  rm -rf "$STATE/lock"
  trap - EXIT
  exec "$BASH" "$0" "$ROLE" run
}
if [ "$ROLE" != m1 ]; then
  export RS_CI_PHASE=$PHASE
  watch_main $$ & WATCHER=$!
fi

log_size() { wc -c < "$1" 2>/dev/null || echo 0; }
# A full disk is not the commit's fault: it is not skipped, does not count toward the pause, and is
# tried again after the gap. One alert per commit.
stop_if_disk_full() { # log, its size before the step
  tail -c +"$(( ${2:-0} + 1 ))" "$1" 2>/dev/null | grep -qE 'ENOSPC|[Nn]o space left on device' || return 0
  log "$TARGET: the disk filled up during the build; trying again after the gap"
  if [ "$(get "verdict.$TARGET" | cut -d' ' -f1)" != no-space ]; then
    mac_alert "Disk full, build stopped ($TARGET)"
    ntfy "disk full on $ROLE: the build of $TARGET stopped and will be tried again"
  fi
  record "$TARGET" no-space "the disk filled up during the build"
  date +%s > "$STATE/refused_at"
  put seen "$SEEN"
  exit 1
}
# The commit cannot take over this home's holder: skipped and counted like a failed trial, with
# the live daemon untouched.
require_holder_test() {
  local why at
  at=$(log_size "$LOG")
  if why=$(holder_upgrade_test "$TARGET"); then restart_if_cancelled; return 0; fi
  restart_if_cancelled
  stop_if_disk_full "$LOG" "$at"
  log "$TARGET: the holder upgrade test failed: $why"
  put seen "$TARGET"
  echo "$TARGET" >> "$STATE/skipped"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  record "$TARGET" test-failed "$why"
  notify_failure test "Holder upgrade test failed" "holder upgrade test failed for $TARGET on $ROLE: $why"
  exit 1
}
build_failed() {
  local ends
  log "deploy wrapper failed; see $DEPLOY_LOG"
  stop_if_disk_full "$DEPLOY_LOG" "$DEPLOY_LOG_AT"
  ends=$(failure_summary "$DEPLOY_LOG_AT")
  put seen "$TARGET"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  echo "$TARGET" >> "$STATE/skipped"
  record "$TARGET" build-failed "$ends"
  notify_failure build "Build failed" "build failed $TARGET on $ROLE: $ends"
  exit 1
}

# M2 builds before it asks, so "Update now" installs a finished app. The build waits in the deploy
# wrapper's stage until it is installed or a newer one replaces it. $STATE/built names it:
# "<revision> <time> <app>".
built_app() { # revision
  local rev at app
  read -r rev at app 2>/dev/null < "$STATE/built" || return 1
  [ "$rev" = "$1" ] && [ -d "$app" ] || return 1
  echo "$app"
}
drop_built() {
  local rev at app
  read -r rev at app 2>/dev/null < "$STATE/built" || return 0
  case "$app" in */stage-*/"Paseo RS.app") rm -rf "$(dirname "$app")" ;; esac
  rm -f "$STATE/built"
}
# Main can move every few minutes while an update goes unanswered. One build per gap is enough.
built_recently() {
  local rev at app
  read -r rev at app 2>/dev/null < "$STATE/built" || return 1
  [ $(( $(date +%s) - ${at:-0} )) -lt "$MIN_GAP" ]
}

INPUT=$TARGET
BUILT_HERE=0
if [ "$ROLE" != bakery ]; then
  export PASEO_DEPLOY_REMOTE="${PASEO_DEPLOY_REMOTE:-$REMOTE}"
  export PASEO_DEPLOY_REPO="${PASEO_DEPLOY_REPO:-$REPO}"
  if bundle=$(pull_bundle "$TARGET"); then
    INPUT=$bundle
  elif [ "$ROLE" = m1 ]; then
    # M1 only deploys a verified desktop bundle. Without one for the tip, it deploys an older one
    # and records that revision, so the tip stays new for the next tick.
    for rev in $(older_bundles "$TARGET"); do
      if bundle=$(pull_bundle "$rev"); then
        log "no passed Mac bundle for $TARGET yet; deploying the older $rev"
        TARGET=$rev INPUT=$bundle
        export PASEO_BUILD_REVISION=$TARGET
        break
      fi
    done
    if [ "$INPUT" = "$TARGET" ]; then
      # Retry even if main stays put.
      log "waiting for a passed Mac bundle for $TARGET from M2"
      put seen "$SEEN"
      exit 0
    fi
    if refused_recently; then rm -rf "$STATE/pull-$TARGET"; put seen "$SEEN"; exit 0; fi
  elif bundle=$(built_app "$TARGET"); then
    INPUT=$bundle BUILT_HERE=1
  elif built_recently; then
    log "$TARGET waits: the last build is under 30 min old and not installed"
    put seen "$SEEN"
    exit 0
  fi
  # Keep the target eligible if the build, prompt or login session is interrupted.
  put seen "$SEEN"
  require_holder_test
  if [ "$INPUT" = "$TARGET" ]; then
    drop_built
    log "building $TARGET"
    DEPLOY_LOG_AT=$(deploy_log_size)
    OUT=$("$DEPLOY" --build "$TARGET" 2>>"$LOG"); rc=$?
    restart_if_cancelled
    [ "$rc" = 0 ] && INPUT=$(marker_reason BUILT "$OUT") && [ -d "$INPUT" ] || build_failed
    BUILT_HERE=1
    put built "$TARGET $(date +%s) $INPUT"
  fi
  if ! confirm_mac_update; then
    restart_if_cancelled
    rm -rf "$STATE/pull-$TARGET"
    exit 0
  fi
  put seen "$TARGET"
fi

if [ "$WEB_ONLY" = 0 ]; then update_providers "$TARGET"; fi
restart_if_cancelled
if [ "$ROLE" = bakery ] && [ "$WEB_ONLY" = 0 ]; then require_holder_test; fi

if [ "$WEB_ONLY" = 1 ]; then
  log "building the web app only for $TARGET: the daemon is unchanged since ${BASE:0:9}"
elif [ "$BUILT_HERE" = 1 ]; then
  log "deploying the finished build of $TARGET"
elif [ "$INPUT" = "$TARGET" ]; then
  log "building $TARGET"
else
  log "deploying bundle $TARGET from the other Mac over LAN"
fi
# A wrapper from before RS_CI_PHASE could start its build unseen: treat the run as started.
if [ -n "${RS_CI_PHASE:-}" ] && ! grep -q RS_CI_PHASE "$DEPLOY" 2>/dev/null; then
  /bin/bash -c "$CLAIM_STARTED" claim true
fi
restart_if_cancelled
DEPLOY_LOG_AT=$(deploy_log_size)
if [ "$WEB_ONLY" = 1 ]; then
  OUT=$("$DEPLOY" --web "$TARGET" 2>>"$LOG"); rc=$?
else
  OUT=$("$DEPLOY" "$INPUT" 2>>"$LOG"); rc=$?
fi
restart_if_cancelled
# The wrapper stages its own APFS clone for the trial.
if [ "$ROLE" != bakery ]; then rm -rf "$STATE/pull-$TARGET"; fi
if [ "$rc" = 4 ] && WHY=$(marker_reason SKIPPED "$OUT"); then
  log "skipping previously failed candidate $TARGET: $WHY"
  drop_built
  put "skipped.$TARGET" "$WHY"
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
  [ "$ROLE" = m1 ] && exit 0
  exit 1
fi
if [ $rc != 0 ]; then build_failed; fi

if [ "$WEB_ONLY" = 1 ]; then
  # No daemon upgrade, so no trial to wait for.
  date +%s > "$STATE/last_deploy_at"
  put fails 0
  record "$TARGET" pass "web app only"
  log "$TARGET: web app deployed; the daemon keeps running ${BASE:0:9}"
  exit 0
fi

ATTEMPT=$(marker_attempt "$OUT") || { log "no ATTEMPT line from the deploy; not waiting"; mac_alert "Missing upgrade ID ($TARGET)"; ntfy "no upgrade id from $ROLE deploy of $TARGET"; exit 1; }
date +%s > "$STATE/last_deploy_at"
record "$TARGET" trial "$ATTEMPT"

VERDICT=$(wait_attempt "$ATTEMPT")
if [ "$VERDICT" = pass ]; then
  put fails 0
  record "$TARGET" pass "$ATTEMPT"
  ntfy_verdict "passed $TARGET on $ROLE ($ATTEMPT)"
  if [ "$ROLE" != bakery ]; then
    if [ "$BUILT_HERE" = 1 ]; then
      drop_built
      publish_bundle "$TARGET"
      if [ $? -ne 0 ]; then log "failed to cache $TARGET for the other Mac"; fi
    else
      put pulled "$TARGET"
    fi
  fi
elif [ "$VERDICT" = inconclusive ]; then
  # The trial's canary found no provider that could run a turn (no quota, signed out, rate
  # limited). The commit is not at fault: it is not skipped, does not count toward the pause, and
  # is tried again once the gap since this deploy has passed. One alert per commit.
  REASON=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-300)
  log "$TARGET: the trial was inconclusive: $REASON"
  [ "$(get "verdict.$TARGET" | cut -d' ' -f1)" = inconclusive ] || ntfy_verdict "inconclusive trial of $TARGET on $ROLE: $REASON"
  record "$TARGET" inconclusive "$REASON"
  put seen "$SEEN"
else
  REASON=$("$PASEO" daemon upgrades --last 1 2>/dev/null | tail -1 | cut -c1-300)
  drop_built
  echo "$TARGET" >> "$STATE/skipped"
  FAILS=$(( $(get fails || echo 0) + 1 )); put fails "$FAILS"
  record "$TARGET" fail "$REASON"
  notify_failure trials "Upgrade trial failed" "failed $TARGET on $ROLE: $REASON"
fi
exit 0
