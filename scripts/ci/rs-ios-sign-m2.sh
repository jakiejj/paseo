#!/bin/bash
# Install each new RS build into the iPhone app slot not marked known-good.
set -euo pipefail

COMMAND=${1:-candidate}
if [[ "$COMMAND" =~ ^[A-Fa-f0-9]{9}$ ]]; then
  REVISION=$COMMAND
  COMMAND=candidate
else
  REVISION=${2:-}
fi
DRY_RUN=0
for arg in "$@"; do [[ "$arg" = "--dry-run" ]] && DRY_RUN=1; done

BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
UDID_IFIRST=${RS_CI_IOS_UDID_IFIRST:-00008110-00163D522E13601E}
TEAM_ID=${RS_CI_IOS_TEAM_ID:-82HNL64J77}
PROFILE_UUID_A=${RS_CI_IOS_PROFILE_UUID_A:-56709a32-0a92-4020-802d-d9a7281bfeff}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
DEVELOPER_DIR=${RS_CI_DEVELOPER_DIR:-/Applications/Xcode-16.2.0.app}
IOS_DIR=${RS_CI_M2_IOS_DIR:-$HOME/github/paseo-rs-v123/packages/app/ios}
SIGN_INSTALL=${RS_CI_SIGN_INSTALL:-$HOME/.ios-xfer/sign-install.sh}
PROFILE_FINDER=${RS_CI_PROFILE_FINDER:-$HOME/.local/libexec/paseo-rs/find-ios-profile.py}
STORE=${RS_CI_IOS_AB_STORE:-$HOME/.ios-xfer/ab-slots}
LOCK="$HOME/.ios-xfer/sign.lock"
LOG="$HOME/.ios-xfer/profile-renew.log"
KNOWN_GOOD="$STORE/known-good"

log() { printf '%s [m2-ios] %s\n' "$(date '+%F %T')" "$*"; }
is_slot() { [[ "$1" = A || "$1" = B ]]; }
bundle_id() { [[ "$1" = B ]] && printf 'sh.paseo.rs.b' || printf 'sh.paseo.rs'; }
slot_dir() { printf '%s/slot-%s' "$STORE" "$1"; }
slot_field() {
  local manifest
  manifest="$(slot_dir "$1")/manifest"
  [[ -f "$manifest" ]] || return 0
  sed -n "s/^$2=//p" "$manifest" | head -1
}
known_good() { cat "$KNOWN_GOOD" 2>/dev/null || printf A; }
inactive_slot() { [[ "$(known_good)" = A ]] && printf B || printf A; }

init_state() {
  mkdir -p "$STORE/slot-A" "$STORE/slot-B"
  if [[ ! -f "$KNOWN_GOOD" ]]; then
    # Existing installs use sh.paseo.rs, which is slot A. Seed its commit from the previous
    # install marker when available; the app itself stays installed and is never replaced here.
    legacy=$(cat "$HOME/.ios-xfer/last-installed-revision" 2>/dev/null || true)
    if [[ "$legacy" =~ ^[A-Fa-f0-9]{9}$ && ! -f "$(slot_dir A)/manifest" ]]; then
      cat > "$(slot_dir A)/manifest.tmp" <<EOF
slot=A
bundle_id=sh.paseo.rs
revision=$legacy
build_number=unknown
signed_app=on-device
EOF
      mv "$(slot_dir A)/manifest.tmp" "$(slot_dir A)/manifest"
    fi
    printf 'A\n' > "$KNOWN_GOOD.tmp"
    mv "$KNOWN_GOOD.tmp" "$KNOWN_GOOD"
  fi
}

profile_for_slot() {
  local slot=$1 preferred args=()
  preferred=$PROFILE_UUID_A
  [[ "$slot" = B ]] && preferred="${RS_CI_IOS_PROFILE_UUID_B:-}"
  args=(--team-id "$TEAM_ID" --bundle-id "$(bundle_id "$slot")" --preferred-uuid "$preferred" --udid "$UDID_IFIRST")
  python3 "$PROFILE_FINDER" "${args[@]}"
}

case "$COMMAND" in
  candidate|ifirst-a)
    if [[ "$COMMAND" = ifirst-a && "$UDID_IFIRST" != 00008110-00163D522E13601E ]]; then
      echo "ifirst-a requires the exact iFirst UDID" >&2; exit 2
    fi
    [[ "$REVISION" =~ ^[A-Fa-f0-9]{9}$ ]] || { echo "usage: $0 [candidate|ifirst-a] <9-char-revision> [--dry-run]" >&2; exit 2; }
    if [[ "$DRY_RUN" != 1 ]]; then
      mkdir -p "$HOME/.ios-xfer"
      if ! mkdir "$LOCK" 2>/dev/null; then
        owner=$(cat "$LOCK/pid" 2>/dev/null || true)
        if [[ -n "$owner" ]] && kill -0 "$owner" 2>/dev/null; then
          echo "another RS signing/install run is active"
          [[ "$COMMAND" != ifirst-a ]] || exit 1
          exit 0
        fi
        rm -rf "$LOCK"
        mkdir "$LOCK"
      fi
      echo $$ > "$LOCK/pid"
      trap 'rm -rf "$LOCK"' EXIT
      init_state
    fi
    good=$(known_good)
    is_slot "$good" || { echo "known-good slot record is invalid: $good" >&2; exit 1; }
    good_revision=$(slot_field "$good" revision)
    if [[ "$COMMAND" = candidate && "$good_revision" = "$REVISION" ]]; then
      log "revision $REVISION is already known-good in slot $good; no install needed"
      exit 0
    fi
    if [[ "$COMMAND" = ifirst-a ]]; then slot=A; else slot=$(inactive_slot); fi
    meta=$(ssh -o BatchMode=yes -o ConnectTimeout=15 "$BAKERY" \
      "cat \$HOME/$XFER_DIR/PaseoRS-$slot.app.meta") || {
      echo "cannot read bakery metadata for slot $slot" >&2; exit 1;
    }
    remote_slot=$(sed -n 's/^slot=//p' <<<"$meta" | head -1)
    remote_revision=$(sed -n 's/^revision=//p' <<<"$meta" | head -1)
    expected_build=$(sed -n 's/^build_number=//p' <<<"$meta" | head -1)
    archive_sha=$(sed -n 's/^sha256=//p' <<<"$meta" | head -1)
    [[ "$remote_slot" = "$slot" && "$remote_revision" = "$REVISION" ]] || {
      echo "bakery slot $slot has revision $remote_revision (slot $remote_slot); expected $REVISION" >&2; exit 1;
    }
    [[ "$archive_sha" =~ ^[A-Fa-f0-9]{64}$ ]] || { echo "invalid archive checksum metadata" >&2; exit 1; }
    [[ "$expected_build" =~ ^[1-9][0-9]{0,8}$ ]] || { echo "invalid archive build number metadata" >&2; exit 1; }
    if [[ "$(slot_field "$slot" revision)" = "$REVISION" && "$(slot_field "$slot" build_number)" = "$expected_build" ]]; then
      log "slot $slot already contains revision $REVISION; it remains pending until marked good"
      exit 0
    fi
    if [[ "$COMMAND" = ifirst-a ]]; then
      installed_build=$(slot_field A build_number)
      if [[ "$installed_build" =~ ^[1-9][0-9]{0,8}$ ]] && (( expected_build <= installed_build )); then
        echo "slot A build $expected_build is not newer than installed build $installed_build" >&2
        exit 1
      fi
    fi
    if [[ "$DRY_RUN" = 1 ]]; then
      log "DRY RUN ($COMMAND): known-good slot $good (${good_revision:-unknown}); install revision $REVISION (build $expected_build) into slot $slot ($(bundle_id "$slot")) on iFirst only"
      exit 0
    fi
    [[ -x "$SIGN_INSTALL" ]] || { echo "missing signer: $SIGN_INSTALL" >&2; exit 1; }
    [[ -f "$PROFILE_FINDER" ]] || { echo "missing profile finder: $PROFILE_FINDER" >&2; exit 1; }
    [[ -d "$IOS_DIR" ]] || { echo "missing Xcode project: $IOS_DIR" >&2; exit 1; }
    profile=$(profile_for_slot "$slot" 2>/dev/null || true)
    if [[ -z "$profile" ]]; then
      echo "no iOS development profile covers $(bundle_id "$slot") and iFirst. Register that bundle ID and create/install a team profile containing iFirst's UDID." >&2
      exit 1
    fi
    expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile")
    profile_uuid=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["uuid"])' "$profile")
    if (( expiry < $(date +%s) + 172800 )); then
      log "profile $profile_uuid for $(bundle_id "$slot") expires within 48 hours; refreshing it"
      [[ -d "$IOS_DIR/PaseoRS.xcworkspace" ]] || { echo "missing Xcode workspace: $IOS_DIR/PaseoRS.xcworkspace" >&2; exit 1; }
      if ! DEVELOPER_DIR="$DEVELOPER_DIR" xcodebuild -workspace "$IOS_DIR/PaseoRS.xcworkspace" \
        -scheme PaseoRS -configuration Release -destination "platform=iOS,id=$UDID_IFIRST" \
        -allowProvisioningUpdates -allowProvisioningDeviceRegistration "DEVELOPMENT_TEAM=$TEAM_ID" \
        "PRODUCT_BUNDLE_IDENTIFIER=$(bundle_id "$slot")" CODE_SIGN_STYLE=Automatic \
        "CODE_SIGN_IDENTITY=Apple Development" build >>"$LOG" 2>&1; then
        tail -40 "$LOG" >&2
        echo "Xcode could not refresh the profile for $(bundle_id "$slot")" >&2
        exit 1
      fi
      profile=$(profile_for_slot "$slot" 2>/dev/null || true)
      if [[ -z "$profile" ]]; then echo "refreshed profile for $(bundle_id "$slot") was not found" >&2; exit 1; fi
      expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile")
      profile_uuid=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["uuid"])' "$profile")
      if (( expiry < $(date +%s) + 172800 )); then echo "refreshed profile $profile_uuid still expires within 48 hours" >&2; exit 1; fi
    fi
    security find-identity -v -p codesigning | grep -Fq "$IDENTITY" || {
      echo "M2 signing identity $IDENTITY is unavailable" >&2; exit 1;
    }
    mkdir -p "$(slot_dir "$slot")"
    slot_app="$(slot_dir "$slot")/PaseoRS.app"
    stage_dir="$(slot_dir "$slot")/stage.$REVISION"
    staged_app="$stage_dir/PaseoRS.app"
    rm -rf "$stage_dir"
    mkdir -p "$stage_dir"
    "$SIGN_INSTALL" "$profile_uuid" "$UDID_IFIRST" "$REVISION" "$archive_sha" "$slot" \
      --save-app "$staged_app" --stage-only
    build_number=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$staged_app/Info.plist")
    [[ "$build_number" = "$expected_build" ]] || {
      echo "slot $slot archive has build $build_number, expected $expected_build" >&2; exit 1;
    }
    xcrun devicectl device install app --device "$UDID_IFIRST" "$staged_app"
    rm -rf "$slot_app"
    mv "$staged_app" "$slot_app"
    rmdir "$stage_dir"
    cat > "$(slot_dir "$slot")/manifest.tmp" <<EOF
slot=$slot
bundle_id=$(bundle_id "$slot")
revision=$REVISION
build_number=$build_number
profile_uuid=$profile_uuid
signed_app=$slot_app
EOF
    mv "$(slot_dir "$slot")/manifest.tmp" "$(slot_dir "$slot")/manifest"
    log "installed revision $REVISION (build $build_number) into slot $slot on iFirst; slot $good remains known-good"
    ;;
  mark-good)
    slot=${2:-}
    is_slot "$slot" || { echo "usage: $0 mark-good <A|B> [--dry-run]" >&2; exit 2; }
    revision=$(slot_field "$slot" revision)
    [[ -n "$revision" ]] || { echo "slot $slot has no recorded installed build" >&2; exit 1; }
    if [[ "$DRY_RUN" = 1 ]]; then
      log "DRY RUN: mark slot $slot revision $revision as known-good"
      exit 0
    fi
    mkdir -p "$STORE"
    printf '%s\n' "$slot" > "$KNOWN_GOOD.tmp"
    mv "$KNOWN_GOOD.tmp" "$KNOWN_GOOD"
    log "slot $slot revision $revision is now known-good; the next build will use slot $([[ "$slot" = A ]] && printf B || printf A)"
    ;;
  status)
    good=$(known_good)
    printf 'known-good: %s\n' "$good"
    for slot in A B; do
      revision=$(slot_field "$slot" revision)
      build_number=$(slot_field "$slot" build_number)
      printf 'slot %s (%s): %s (build %s)\n' "$slot" "$(bundle_id "$slot")" "${revision:-empty}" "${build_number:-unknown}"
    done
    ;;
  *) echo "usage: $0 [candidate|ifirst-a] <revision> [--dry-run] | mark-good <A|B> [--dry-run] | status" >&2; exit 2 ;;
esac
