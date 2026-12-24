#!/bin/bash
# Build, sign and install the selected iFirst slot in the M1 login session.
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
SIGNER="$HOME/.local/bin/paseo-rs-ios-sign"
export RS_CI_DEVELOPER_DIR=${RS_CI_DEVELOPER_DIR:-$(xcode-select -p)}
SDK_REVISION=${RS_CI_ET_SDK_REVISION:-1652021}
SDK_SOURCE=${RS_CI_ET_SDK_SOURCE:-$HOME/github/et-tunnel-sdk}
SDK_ROOT=${ET_TUNNEL_SDK:-$HOME/.cache/paseo-rs/et-sdk-$SDK_REVISION}
XFER_DIR="$HOME/.ios-xfer"
MODE=${RS_CI_IOS_MODE:-}
if [[ -z "$MODE" ]]; then
  IOS_PLIST="$HOME/Library/LaunchAgents/sh.paseo.rs.ci-m1-ios.plist"
  if [[ -f "$IOS_PLIST" ]]; then
    MODE=$(/usr/bin/python3 -I - "$IOS_PLIST" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    print(plistlib.load(f).get("EnvironmentVariables", {}).get("RS_CI_IOS_MODE", "ab"))
PY
)
  else
    MODE=ab
  fi
fi
case "$MODE" in
  ab) slot=$("$SIGNER" candidate-slot); signer_mode=candidate ;;
  ifirst-a) slot=A; signer_mode=ifirst-a ;;
  *) echo "invalid RS_CI_IOS_MODE: $MODE" >&2; exit 2 ;;
esac
DRY_RUN=0
[[ "${3:-}" = "--dry-run" ]] && DRY_RUN=1
[[ "$SDK_REVISION" =~ ^[A-Fa-f0-9]{7,40}$ ]] || { echo "invalid ET SDK revision" >&2; exit 2; }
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
cleanup() {
  [[ -z "$tmp" ]] || rm -f "$tmp" "$tmp.meta"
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

JJ=${RS_CI_JJ:-$(command -v jj || true)}

log() { printf '%s [m1-ios] %s\n' "$(date '+%F %T')" "$*"; }
[[ -x "$JJ" ]] || { log "jj not found: $JJ"; exit 1; }

"$JJ" -R "$REPO" git fetch --remote fork
TARGET=$("$JJ" -R "$REPO" log -r 'main@fork' --no-graph -T 'commit_id.short(9)')
[[ "$TARGET" =~ ^[A-Fa-f0-9]{9}$ ]] || { log "jj returned an invalid fork/main revision"; exit 1; }
log "target is $TARGET"
if [[ "$DRY_RUN" = 1 ]]; then
  next=$(next_build_number)
  log "DRY RUN: if rebuilding $TARGET, slot $slot gets build $next for iFirst"
  exit 0
fi

base="$XFER_DIR/PaseoRS-$slot.app"
archive_ready() { # revision
  [[ -s "$base.tgz" && -s "$base.meta" ]] &&
    grep -qx "revision=$1" "$base.meta" &&
    grep -qx "slot=$slot" "$base.meta" &&
    grep -Eq '^build_number=[1-9][0-9]{0,8}$' "$base.meta" &&
    grep -qx "sha256=$(shasum -a 256 "$base.tgz" | awk '{print $1}')" "$base.meta"
}
# Whether the app built from a revision is the app main would build (rs-ci.sh `affected`). Only its
# exit status 10 says so.
same_app() { # revision
  local rc=0
  [[ "$1" =~ ^[A-Fa-f0-9]{9}$ ]] || return 1
  RS_CI_REPO="$REPO" RS_CI_STATE="$STATE" "$HOME/.local/bin/rs-ci.sh" m1 affected ios "$1" "$TARGET" >/dev/null 2>&1 || rc=$?
  (( rc == 10 ))
}
built=$(sed -n 's/^revision=//p' "$base.meta" 2>/dev/null | head -1 || true)
good=""
if [[ "$MODE" = ab ]]; then
  good=$("$SIGNER" status | awk '$1 == "known-good:" {g = $2} $1 == "slot" && $2 == g {print $4}')
fi
if [[ "$built" != "$TARGET" ]] && archive_ready "$built" && same_app "$built"; then
  # Keep signing and installing the build we have until the phone takes it.
  log "$TARGET changes nothing in the iOS app since $built"
  TARGET=$built
elif [[ "$good" = "$TARGET" ]] || same_app "$good"; then
  log "$TARGET changes nothing in the iOS app since known-good $good; not building"
  exit 0
fi
if archive_ready "$TARGET"; then
  log "reusing slot $slot for $TARGET"
else
  log "building unsigned Paseo RS slot $slot for $TARGET"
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
  if [[ $(git -C "$SDK_ROOT" rev-parse HEAD) != $(git -C "$SDK_ROOT" rev-parse "$SDK_REVISION^{commit}") ]]; then
    git -C "$SDK_ROOT" checkout -q --detach "$SDK_REVISION"
  fi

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

  mkdir -p "$XFER_DIR"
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
  tmp=$(mktemp "$base.XXXXXXXX")
  (cd "$products" && tar -s ",^$app,PaseoRS.app," -czf "$tmp" "$app")
  local_sha=$(shasum -a 256 "$tmp" | awk '{print $1}')
  printf 'slot=%s\nrevision=%s\nbuild_number=%s\nsha256=%s\n' "$slot" "$TARGET" "$build_number" "$local_sha" > "$tmp.meta"
  mv "$tmp" "$base.tgz"
  mv "$tmp.meta" "$base.meta"
  tmp=""
fi

"$SIGNER" "$signer_mode" "$TARGET"
