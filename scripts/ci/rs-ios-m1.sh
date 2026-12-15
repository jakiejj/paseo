#!/bin/bash
# Build unsigned Paseo RS A and B apps for each new fork/main revision and publish both to bakery.
set -euo pipefail

# Installed independently on each host. Let paseo-build validate nested permits.
build_phase() {
  if [ -x "$HOME/.local/bin/paseo-build" ]; then
    "$HOME/.local/bin/paseo-build" exec -- "$@"
  else
    "$@"
  fi
}


REPO=${1:?repository path required}
STATE=${2:?CI state path required}
BAKERY=${3:?bakery ssh target required}
# Fail fast on a dead link instead of hanging the job.
BAKERY_SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)
M2_PASEO_HOST=${RS_CI_M2_PASEO_HOST:-hst_c68851c209d1acc6}
PASEO_CLI=${RS_CI_PASEO_CLI:-}
SDK_REVISION=${RS_CI_ET_SDK_REVISION:-1652021}
SDK_SOURCE=${RS_CI_ET_SDK_SOURCE:-$HOME/github/et-tunnel-sdk}
SDK_ROOT=${ET_TUNNEL_SDK:-$HOME/.cache/paseo-rs/et-sdk-$SDK_REVISION}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
MODE=${RS_CI_IOS_MODE:-ab}
case "$MODE" in
  ab) slots=(A B); signer_mode=candidate ;;
  ifirst-a) slots=(A); signer_mode=ifirst-a ;;
  *) echo "invalid RS_CI_IOS_MODE: $MODE" >&2; exit 2 ;;
esac
DRY_RUN=0
[[ "${4:-}" = "--dry-run" ]] && DRY_RUN=1
[[ "$SDK_REVISION" =~ ^[A-Fa-f0-9]{7,40}$ ]] || { echo "invalid ET SDK revision" >&2; exit 2; }
[[ "$BAKERY" =~ ^[A-Za-z0-9._@:-]+$ ]] || { echo "invalid bakery SSH target" >&2; exit 2; }
[[ "$XFER_DIR" =~ ^[A-Za-z0-9._/-]+$ ]] || { echo "invalid transfer directory" >&2; exit 2; }

LOCK="$STATE/ios.lock"
BUILD_COUNTER="$STATE/ios-last-build-number"
# The last build number used before CI started allocating its own numbers.
LEGACY_BUILD_NUMBER=19002999

read_build_counter() {
  local number=$LEGACY_BUILD_NUMBER
  if [[ -e "$BUILD_COUNTER" ]]; then
    number=$(cat "$BUILD_COUNTER") || return 1
    if [[ ! "$number" =~ ^[1-9][0-9]{0,8}$ ]] || (( number < LEGACY_BUILD_NUMBER )); then
      echo "invalid iOS build counter: $BUILD_COUNTER" >&2
      return 1
    fi
  fi
  printf '%s\n' "$number"
}

next_build_number() {
  local last
  last=$(read_build_counter) || return 1
  if (( last >= 999999999 )); then
    echo "iOS build counter exhausted: $BUILD_COUNTER" >&2
    return 1
  fi
  printf '%s\n' "$((last + 1))"
}
tmp=""
SIGN_TERMINAL_ID=""
cleanup() {
  [[ -z "$tmp" ]] || rm -f "$tmp" "$tmp.meta"
  if [[ -n "$SIGN_TERMINAL_ID" && -n "$PASEO_CLI" ]]; then
    "$PASEO_CLI" --host "$M2_PASEO_HOST" terminal rm "$SIGN_TERMINAL_ID" >/dev/null 2>&1 || true
  fi
  rm -rf "$LOCK"
}
if [[ "$DRY_RUN" != 1 ]]; then
  mkdir -p "$STATE"
  if ! mkdir "$LOCK" 2>/dev/null; then
    owner=$(cat "$LOCK/pid" 2>/dev/null || true)
    if [[ -n "$owner" ]] && kill -0 "$owner" 2>/dev/null; then exit 0; fi
    rm -rf "$LOCK"
    mkdir "$LOCK"
  fi
  echo $$ > "$LOCK/pid"
  trap cleanup EXIT
fi

export PATH="$HOME/.cargo/bin:/opt/homebrew/opt/python@3.11/libexec/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$HOME/.local/bin:$PATH"

if [[ -z "$PASEO_CLI" ]]; then
  PASEO_CLI=$(command -v paseo-rs || true)
fi
if [[ -z "$PASEO_CLI" ]]; then
  PASEO_CLI="/Applications/Paseo RS.app/Contents/Resources/bin/paseo"
fi
JJ=${RS_CI_JJ:-$(command -v jj || true)}

log() { printf '%s [m1-ios] %s\n' "$(date '+%F %T')" "$*"; }
[[ -x "$PASEO_CLI" ]] || { log "Paseo CLI not found: $PASEO_CLI"; exit 1; }
[[ -x "$JJ" ]] || { log "jj not found: $JJ"; exit 1; }

"$JJ" -R "$REPO" git fetch --remote fork
TARGET=$("$JJ" -R "$REPO" log -r 'main@fork' --no-graph -T 'commit_id.short(9)')
[[ "$TARGET" =~ ^[A-Fa-f0-9]{9}$ ]] || { log "jj returned an invalid fork/main revision"; exit 1; }
log "target is $TARGET"
if [[ "$DRY_RUN" = 1 ]]; then
  next=$(next_build_number)
  for slot in "${slots[@]}"; do
    (( next <= 999999999 )) || { log "iOS build counter exhausted"; exit 1; }
    log "DRY RUN: if rebuilding $TARGET, slot $slot gets build $next"
    next=$((next + 1))
  done
  log "DRY RUN: hand off to M2 $signer_mode for iFirst only"
  exit 0
fi

need_build=0
for slot in "${slots[@]}"; do
  remote_meta=$(ssh "${BAKERY_SSH_OPTS[@]}" "$BAKERY" \
    "cat \$HOME/$XFER_DIR/PaseoRS-$slot.app.meta" 2>/dev/null || true)
  remote_slot=$(sed -n 's/^slot=//p' <<<"$remote_meta" | head -1)
  remote_revision=$(sed -n 's/^revision=//p' <<<"$remote_meta" | head -1)
  remote_build=$(sed -n 's/^build_number=//p' <<<"$remote_meta" | head -1)
  remote_sha=$(sed -n 's/^sha256=//p' <<<"$remote_meta" | head -1)
  archive_sha=$(ssh "${BAKERY_SSH_OPTS[@]}" "$BAKERY" \
    "sha256sum \$HOME/$XFER_DIR/PaseoRS-$slot.app.tgz 2>/dev/null | awk '{print \$1}'" 2>/dev/null || true)
  if [[ "$remote_slot" != "$slot" || "$remote_revision" != "$TARGET" || \
    ! "$remote_build" =~ ^[1-9][0-9]{0,8}$ || ! "$remote_sha" =~ ^[A-Fa-f0-9]{64}$ || "$remote_sha" != "$archive_sha" ]]; then
    need_build=1
  fi
done

if [[ "$need_build" = 1 ]]; then
  log "building unsigned Paseo RS slot(s) ${slots[*]} for $TARGET"

  # Keep one build checkout so node_modules and the npm lockfile cache are reused. The main
  # checkout is shared by agents, so advance only this dedicated jj clone.
  BUILD_REPO="$STATE/ios-build"
  if [[ ! -d "$BUILD_REPO/.jj" ]]; then
    jj git clone --remote fork --branch main https://github.com/jakiejj/paseo.git "$BUILD_REPO"
  fi
  jj -R "$BUILD_REPO" git fetch --remote fork
  BUILD_REVISION=$(jj -R "$BUILD_REPO" log -r 'main@fork' --no-graph -T 'commit_id.short(9)')
  if [[ "$BUILD_REVISION" != "$TARGET" ]]; then
    log "build clone fetched $BUILD_REVISION, expected $TARGET; retry next run"
    exit 1
  fi
  jj -R "$BUILD_REPO" new main@fork
  # Remove clones left by earlier versions of this CI helper.
  for old in "$STATE"/ios-build-?????????; do
    [[ -d "$old" && "${old##*/}" =~ ^ios-build-[A-Fa-f0-9]{9}$ ]] || continue
    rm -rf "$old"
  done

  lock_sha=$(shasum -a 256 "$BUILD_REPO/package-lock.json" | awk '{print $1}')
  lock_state="$STATE/ios-npm-lock-sha256"
  if [[ ! -x "$BUILD_REPO/node_modules/.bin/expo" || "$(cat "$lock_state" 2>/dev/null || true)" != "$lock_sha" ]]; then
    (cd "$BUILD_REPO" && build_phase npm ci)
    printf '%s\n' "$lock_sha" > "$lock_state.tmp"
    mv "$lock_state.tmp" "$lock_state"
  fi

  if [[ ! -d "$SDK_ROOT/.git" ]]; then
    [[ -d "$SDK_SOURCE/.git" ]] || { log "ET SDK source is missing: $SDK_SOURCE"; exit 1; }
    mkdir -p "$(dirname "$SDK_ROOT")"
    git -C "$SDK_SOURCE" cat-file -e "$SDK_REVISION^{commit}" 2>/dev/null || \
      git -C "$SDK_SOURCE" fetch -q origin main
    git clone -q "$SDK_SOURCE" "$SDK_ROOT"
  fi
  if [[ "$SDK_ROOT" = "$SDK_SOURCE" ]]; then
    log "ET_TUNNEL_SDK must point to a clone, not the source checkout"
    exit 1
  fi
  git -C "$SDK_ROOT" cat-file -e "$SDK_REVISION^{commit}" 2>/dev/null || \
    git -C "$SDK_ROOT" fetch -q origin main
  git -C "$SDK_ROOT" checkout -q --detach "$SDK_REVISION"

  cargo_bin=$(rustup which cargo --toolchain 1.97.1 2>/dev/null || true)
  [[ -n "$cargo_bin" ]] || rustup toolchain install 1.97.1 --profile minimal \
    -t aarch64-apple-ios -t aarch64-apple-ios-sim
  cargo_bin=$(rustup which cargo --toolchain 1.97.1)
  export PATH="$(dirname "$cargo_bin"):$PATH"
  python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' || {
    log "ET SDK notices generation requires Python 3.11 or newer"; exit 1;
  }
  rustup target add --toolchain 1.97.1 aarch64-apple-ios aarch64-apple-ios-sim >/dev/null
  device_lib="$SDK_ROOT/mobile/swift/Artifacts/CETTunnel.xcframework/ios-arm64/libet_tunnel.a"
  sim_lib="$SDK_ROOT/mobile/swift/Artifacts/CETTunnel.xcframework/ios-arm64-simulator/libet_tunnel.a"
  if [[ ! -s "$device_lib" || ! -s "$sim_lib" ]]; then
    cargo fetch --locked --manifest-path "$SDK_ROOT/Cargo.toml"
    sodium=$(find "$HOME/.cargo/registry/cache" -name libsodium-sys-0.2.7.crate -print -quit)
    [[ -n "$sodium" ]] || { log "cargo fetch did not provide libsodium-sys-0.2.7.crate"; exit 1; }
    (
      cd "$SDK_ROOT"
      ET_EMBEDDED_SSH=1 build_phase mobile/swift/scripts/build-xcframework.sh "$sodium"
    )
  fi
  [[ -s "$device_lib" && -s "$sim_lib" ]] || {
    log "ET SDK build did not produce the iOS device library"; exit 1;
  }
  [[ -f "$SDK_ROOT/mobile/swift/Sources/ETTunnel/SSHBootstrap.swift" ]] || {
    log "ET SDK revision lacks SSHBootstrap.swift"; exit 1;
  }

  ssh "${BAKERY_SSH_OPTS[@]}" "$BAKERY" "mkdir -p \$HOME/$XFER_DIR"
  for slot in "${slots[@]}"; do
    build_number=$(next_build_number)
    # Reserve under ios.lock before building so even a failed attempt never reuses a number.
    printf '%s\n' "$build_number" > "$BUILD_COUNTER.tmp"
    mv "$BUILD_COUNTER.tmp" "$BUILD_COUNTER"
    log "building slot $slot revision $TARGET as build $build_number"
    (
      cd "$BUILD_REPO"
      ET_TUNNEL_SDK="$SDK_ROOT" PASEO_BUILD_REVISION="$TARGET" PASEO_RS_SLOT="$slot" \
        PASEO_RS_IOS_BUILD_NUMBER="$build_number" IOS_UNSIGNED=1 IOS_PERSONAL_TEAM=1 build_phase npm run build:ios-device:rs
    )
    products="$BUILD_REPO/packages/app/ios/build/Build/Products/Release-iphoneos"
    app="PaseoRS$slot.app"
    [[ -d "$products/$app" ]] || { log "unsigned slot $slot PaseoRS.app was not built"; exit 1; }
    built_slot=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$products/$app/Info.plist")
    expected_slot=sh.paseo.rs
    [[ "$slot" != B ]] || expected_slot=sh.paseo.rs.b
    [[ "$built_slot" = "$expected_slot" ]] || { log "slot $slot built bundle ID $built_slot, expected $expected_slot"; exit 1; }
    built_number=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$products/$app/Info.plist")
    [[ "$built_number" = "$build_number" ]] || {
      log "slot $slot built CFBundleVersion $built_number, expected $build_number"; exit 1;
    }
    tmp=$(mktemp "${TMPDIR:-/tmp}/PaseoRS-$slot.app.XXXXXXXX")
    (cd "$products" && tar -s ",^$app,PaseoRS.app," -czf "$tmp" "$app")
    local_sha=$(shasum -a 256 "$tmp" | awk '{print $1}')
    remote_part="$XFER_DIR/PaseoRS-$slot.app.tgz.part.$TARGET"
    scp -q "${BAKERY_SSH_OPTS[@]}" "$tmp" "$BAKERY:$remote_part"
    ssh "${BAKERY_SSH_OPTS[@]}" "$BAKERY" "mv \$HOME/$remote_part \$HOME/$XFER_DIR/PaseoRS-$slot.app.tgz"
    meta="$tmp.meta"
    printf 'slot=%s\nrevision=%s\nbuild_number=%s\nsha256=%s\n' "$slot" "$TARGET" "$build_number" "$local_sha" > "$meta"
    scp -q "${BAKERY_SSH_OPTS[@]}" "$meta" "$BAKERY:$XFER_DIR/PaseoRS-$slot.app.meta.part.$TARGET"
    ssh "${BAKERY_SSH_OPTS[@]}" "$BAKERY" \
      "mv \$HOME/$XFER_DIR/PaseoRS-$slot.app.meta.part.$TARGET \$HOME/$XFER_DIR/PaseoRS-$slot.app.meta"
    rm -f "$tmp" "$meta"
    tmp=""
    log "published slot $slot revision $TARGET ($local_sha) to bakery"
  done
else
  log "bakery already has unsigned slot(s) ${slots[*]} for $TARGET"
fi

run_m2_signer() {
  local remote_command create_output deadline capture_json capture_lines exit_code terminal_id
  [[ -x "$PASEO_CLI" ]] || { log "Paseo CLI not found: $PASEO_CLI"; return 1; }

  # codesign needs the M2 login keychain, which is available in its GUI session but not over SSH.
  remote_command="RS_CI_BAKERY='$BAKERY' RS_CI_XFER_DIR='$XFER_DIR' ~/.local/bin/paseo-rs-ios-sign-m2 '$signer_mode' '$TARGET'; rc=\$?; echo EXIT=\$rc; exit 0"
  if ! create_output=$("$PASEO_CLI" --host "$M2_PASEO_HOST" terminal create --json \
    --cwd /Users/macuser --title "iOS A/B $TARGET" -- /bin/zsh -lc "$remote_command"); then
    log "could not start the M2 signer through Paseo; will retry on the next CI run"
    return 1
  fi
  terminal_id=$(python3 -c '
import json, sys
data = json.load(sys.stdin)
if isinstance(data, list):
    data = data[0] if data else {}
if isinstance(data, dict) and isinstance(data.get("data"), dict):
    data = data["data"]
print(data.get("id") or data.get("terminalId") or "")
' <<<"$create_output")
  if [[ -z "$terminal_id" ]]; then
    log "Paseo did not return an M2 terminal ID; will retry on the next CI run"
    return 1
  fi
  SIGN_TERMINAL_ID=$terminal_id

  deadline=$((SECONDS + ${RS_CI_M2_TERMINAL_TIMEOUT:-1800}))
  exit_code=""
  capture_lines=""
  while (( SECONDS < deadline )); do
    if capture_json=$("$PASEO_CLI" --host "$M2_PASEO_HOST" terminal capture "$terminal_id" --json 2>/dev/null); then
      if capture_lines=$(python3 -c '
import json, sys
data = json.load(sys.stdin)
lines = data.get("lines")
if lines is None:
    lines = data.get("text", "").splitlines()
print("\n".join(lines))
' <<<"$capture_json" 2>/dev/null); then
        exit_code=$(python3 -c '
import re, sys
matches = re.findall(r"(?m)^EXIT=(\d+)\s*$", sys.stdin.read())
print(matches[-1] if matches else "")
' <<<"$capture_lines")
        [[ -n "$exit_code" ]] && break
      fi
    fi
    sleep 3
  done

  if [[ -z "$exit_code" ]]; then
    log "timed out waiting for M2 signer terminal $terminal_id; will retry on the next CI run"
    return 1
  fi
  while IFS= read -r line; do log "M2 signer: $line"; done <<<"$(tail -40 <<<"$capture_lines")"
  if ! "$PASEO_CLI" --host "$M2_PASEO_HOST" terminal rm "$terminal_id" >/dev/null 2>&1; then
    log "could not remove M2 signer terminal $terminal_id"
    return 1
  fi
  SIGN_TERMINAL_ID=""
  [[ "$exit_code" = 0 ]] || { log "M2 signer exited $exit_code; will retry on the next CI run"; return 1; }
  return 0
}

if ! run_m2_signer; then
  exit 1
fi
log "M2 processed A/B build $TARGET on iFirst; other phones were not touched"
