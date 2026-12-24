#!/bin/bash
# M1 signs and installs on iFirst. M2 can deliver the same signed A build.
set -euo pipefail

COMMAND=${1:-ifirst-a}
if [[ "$COMMAND" =~ ^[A-Fa-f0-9]{9}$ ]]; then
  REVISION=$COMMAND
  COMMAND=ifirst-a
else
  REVISION=${2:-}
fi
DRY_RUN=0
for arg in "$@"; do [[ "$arg" = "--dry-run" ]] && DRY_RUN=1; done

XFER_DIR="$HOME/.ios-xfer"
UDID_IFIRST=${RS_CI_IOS_UDID_IFIRST:-00008110-00163D522E13601E}
TEAM_ID=${RS_CI_IOS_TEAM_ID:-82HNL64J77}
PROFILE_UUID_A=${RS_CI_IOS_PROFILE_UUID_A:-56709a32-0a92-4020-802d-d9a7281bfeff}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
DEVELOPER_DIR=${RS_CI_DEVELOPER_DIR:-/Applications/Xcode-16.2.0.app}
SIGN_INSTALL=${RS_CI_SIGN_INSTALL:-$HOME/.ios-xfer/sign-install.sh}
PROFILE_FINDER=${RS_CI_PROFILE_FINDER:-$HOME/.local/libexec/paseo-rs/find-ios-profile.py}
STORE=${RS_CI_IOS_AB_STORE:-$HOME/.ios-xfer/ab-slots}
LOCK="$HOME/.ios-xfer/sign.lock"
LOG="$HOME/.ios-xfer/profile-renew.log"
KNOWN_GOOD="$STORE/known-good"

log() { printf '%s [ios-sign] %s\n' "$(date '+%F %T')" "$*"; }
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
  if [[ "$COMMAND" = candidate || "$COMMAND" = ifirst-a || "$COMMAND" = export-profile-* ]]; then
    args+=(--signing-identity "$IDENTITY")
  fi
  python3 "$PROFILE_FINDER" "${args[@]}"
}


profile_field() { python3 -c 'import json,sys; print(json.loads(sys.argv[1])[sys.argv[2]])' "$profile" "$1"; }

# Write a one-file SwiftUI app whose only purpose is to make Xcode fetch a fresh development
# profile. Building the real app needs whatever Swift tools its packages require; this does not.
write_renewal_project() {
  local dir=$1 bundle=$2
  mkdir -p "$dir/R.xcodeproj" "$dir/R"
  cat > "$dir/R/R.swift" <<'EOF'
import SwiftUI
@main struct R: App { var body: some Scene { WindowGroup { Text("R") } } }
EOF
  cat > "$dir/R.xcodeproj/project.pbxproj" <<EOF
// !\$*UTF8*\$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 56;
	objects = {
		A0000000000000000000000A = {isa = PBXBuildFile; fileRef = A0000000000000000000000B; };
		A0000000000000000000000B = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = R.swift; sourceTree = "<group>"; };
		A0000000000000000000000C = {isa = PBXFileReference; explicitFileType = wrapper.application; includeInIndex = 0; path = R.app; sourceTree = BUILT_PRODUCTS_DIR; };
		A0000000000000000000000D = {isa = PBXGroup; children = (A0000000000000000000000E, A0000000000000000000000F); sourceTree = "<group>"; };
		A0000000000000000000000E = {isa = PBXGroup; children = (A0000000000000000000000B); path = R; sourceTree = "<group>"; };
		A0000000000000000000000F = {isa = PBXGroup; children = (A0000000000000000000000C); name = Products; sourceTree = "<group>"; };
		A00000000000000000000010 = {isa = PBXSourcesBuildPhase; buildActionMask = 2147483647; files = (A0000000000000000000000A); runOnlyForDeploymentPostprocessing = 0; };
		A00000000000000000000011 = {isa = PBXNativeTarget; buildConfigurationList = A00000000000000000000014; buildPhases = (A00000000000000000000010); buildRules = (); dependencies = (); name = R; productName = R; productReference = A0000000000000000000000C; productType = "com.apple.product-type.application"; };
		A00000000000000000000012 = {isa = PBXProject; buildConfigurationList = A00000000000000000000013; compatibilityVersion = "Xcode 14.0"; developmentRegion = en; hasScannedForEncodings = 0; knownRegions = (en, Base); mainGroup = A0000000000000000000000D; productRefGroup = A0000000000000000000000F; projectDirPath = ""; projectRoot = ""; targets = (A00000000000000000000011); };
		A00000000000000000000013 = {isa = XCConfigurationList; buildConfigurations = (A00000000000000000000015); defaultConfigurationName = Debug; };
		A00000000000000000000014 = {isa = XCConfigurationList; buildConfigurations = (A00000000000000000000016); defaultConfigurationName = Debug; };
		A00000000000000000000015 = {isa = XCBuildConfiguration; buildSettings = {SDKROOT = iphoneos; IPHONEOS_DEPLOYMENT_TARGET = 16.0; SWIFT_VERSION = 5.0; }; name = Debug; };
		A00000000000000000000016 = {isa = XCBuildConfiguration; buildSettings = {CODE_SIGN_STYLE = Automatic; DEVELOPMENT_TEAM = $TEAM_ID; GENERATE_INFOPLIST_FILE = YES; INFOPLIST_KEY_UIApplicationSceneManifest_Generation = YES; INFOPLIST_KEY_UILaunchScreen_Generation = YES; PRODUCT_BUNDLE_IDENTIFIER = $bundle; PRODUCT_NAME = R; TARGETED_DEVICE_FAMILY = "1,2"; }; name = Debug; };
	};
	rootObject = A00000000000000000000012;
}
EOF
}

# Xcode renews a development profile when it builds an app with that bundle ID for the team,
# but automatic signing reuses any valid installed profile. Move the current profiles for the
# bundle aside first so Xcode must fetch a fresh one; put them back if no later one appears.
# Prefer the cabled device; the M2 can see iFirst even when it is attached to the M1. Without
# it, a generic iOS build still renews the profile with every device registered to the team.
# Summary lines go to $LOG; raw xcodebuild output goes to $XCODE_LOG (previous run kept as .1).
XCODE_LOG="$HOME/.ios-xfer/profile-renew-xcodebuild.log"
rlog() { log "$*"; mkdir -p "$(dirname "$LOG")"; log "$*" >> "$LOG"; }
renew_profile() {
  local slot=$1 bundle dir destination status=0 old old_uuid old_expiry backup found path n=0 new new_uuid new_expiry
  bundle=$(bundle_id "$slot")
  mkdir -p "$(dirname "$LOG")"
  # Keep the summary log small; older runs once wrote raw xcodebuild output here.
  if [[ -f "$LOG" ]] && (( $(wc -c < "$LOG") > 1048576 )); then mv "$LOG" "$LOG.old"; fi
  old=$(profile_for_slot "$slot" 2>/dev/null || true)
  old_uuid=none; old_expiry=0
  if [[ -n "$old" ]]; then
    old_uuid=$(profile="$old" profile_field uuid); old_expiry=$(profile="$old" profile_field expirationEpoch)
  fi
  dir=$(mktemp -d "${TMPDIR:-/tmp}/paseo-rs-profile.XXXXXX")
  write_renewal_project "$dir" "$bundle"
  if DEVELOPER_DIR="$DEVELOPER_DIR" xcrun devicectl device info details --device "$UDID_IFIRST" >/dev/null 2>&1; then
    destination="id=$UDID_IFIRST"
  else
    rlog "iFirst ($UDID_IFIRST) is not reachable; renewing with a generic iOS destination"
    destination="generic/platform=iOS"
  fi
  if [[ "$DRY_RUN" = 1 ]]; then
    log "DRY RUN: would move profile $old_uuid aside and build $dir/R.xcodeproj ($bundle, team $TEAM_ID) for $destination"
    rm -rf "$dir"
    return 0
  fi
  backup="$HOME/.ios-xfer/profile-backup/$bundle.$(date +%Y%m%d%H%M%S).$$"
  mkdir -p "$backup"
  while (( n < 20 )) && found=$(profile_for_slot "$slot" 2>/dev/null) && [[ -n "$found" ]]; do
    path=$(profile="$found" profile_field path)
    mv "$path" "$backup/" || break
    printf '%s\n' "$path" >> "$backup/origins"
    n=$((n + 1))
  done
  rlog "renewing $bundle: moved $n profile(s) (current $old_uuid, expires $(date -r "$old_expiry" '+%F %T %Z' 2>/dev/null || echo "$old_expiry")) to $backup; building throwaway project for $destination"
  [[ -f "$XCODE_LOG" ]] && mv "$XCODE_LOG" "$XCODE_LOG.1"
  (cd "$dir" && DEVELOPER_DIR="$DEVELOPER_DIR" xcodebuild -project R.xcodeproj -scheme R \
    -configuration Debug -destination "$destination" -derivedDataPath "$dir/dd" \
    -allowProvisioningUpdates -allowProvisioningDeviceRegistration build) >"$XCODE_LOG" 2>&1 || status=$?
  rm -rf "$dir"
  new=$(profile_for_slot "$slot" 2>/dev/null || true)
  new_uuid=none; new_expiry=0
  if [[ -n "$new" ]]; then
    new_uuid=$(profile="$new" profile_field uuid); new_expiry=$(profile="$new" profile_field expirationEpoch)
  fi
  if (( status == 0 && new_expiry > old_expiry )); then
    rlog "renewed $bundle: $old_uuid (expires $old_expiry) -> $new_uuid (expires $(date -r "$new_expiry" '+%F %T %Z' 2>/dev/null || echo "$new_expiry"), epoch $new_expiry); backup kept in $backup"
    return 0
  fi
  if [[ -f "$backup/origins" ]]; then
    while IFS= read -r path; do mv "$backup/$(basename "$path")" "$path"; done < "$backup/origins"
    rm -f "$backup/origins"
  fi
  rmdir "$backup" 2>/dev/null || true
  tail -40 "$XCODE_LOG" >&2
  if (( status != 0 )) && grep -Eqi 'no account|sign in with your apple id|no accounts|account.*(expired|not signed)' "$XCODE_LOG"; then
    echo "Xcode on this Mac has no usable Apple ID for team $TEAM_ID. In the Mac GUI session open $DEVELOPER_DIR, Settings > Accounts, sign in to the Apple ID for team $TEAM_ID, then rerun: $0 renew-profile $slot" >&2
  fi
  rlog "renewal of $bundle FAILED (xcodebuild exit $status, newest profile $new_uuid expires $new_expiry, not later than $old_expiry); restored $old_uuid. xcodebuild output: $XCODE_LOG"
  echo "Xcode could not refresh the profile for $bundle (log: $LOG)" >&2
  return 1
}

# Sets profile and profile_uuid for the slot, renewing first when fewer than 48 hours remain
# (or always, with force=1).
renew_profile_if_needed() {
  local slot=$1 force=${2:-0} expiry
  profile=$(profile_for_slot "$slot" 2>/dev/null || true)
  if [[ "$COMMAND" = ifirst-a || "$COMMAND" = candidate ]]; then
    if [[ -z "$profile" ]] || (( $(profile_field expirationEpoch) < $(date +%s) + 172800 )); then
      import_profile "$slot"
      profile=$(profile_for_slot "$slot")
    fi
    profile_uuid=$(profile_field uuid)
    return 0
  fi
  if [[ -z "$profile" ]]; then
    echo "no iOS development profile covers $(bundle_id "$slot") and iFirst. Register that bundle ID and create/install a team profile containing iFirst's UDID." >&2
    exit 1
  fi
  expiry=$(profile_field expirationEpoch)
  profile_uuid=$(profile_field uuid)
  if [[ "$force" != 1 ]] && (( expiry >= $(date +%s) + 172800 )); then return 0; fi
  [[ "$force" = 1 ]] || rlog "profile $profile_uuid for $(bundle_id "$slot") expires within 48 hours; refreshing it"
  renew_profile "$slot" || exit 1
  [[ "$DRY_RUN" != 1 ]] || return 0
  profile=$(profile_for_slot "$slot" 2>/dev/null || true)
  if [[ -z "$profile" ]]; then echo "refreshed profile for $(bundle_id "$slot") was not found" >&2; exit 1; fi
  expiry=$(profile_field expirationEpoch)
  profile_uuid=$(profile_field uuid)
  if (( expiry < $(date +%s) + 172800 )); then rlog "refreshed profile $profile_uuid still expires within 48 hours"; echo "refreshed profile $profile_uuid still expires within 48 hours" >&2; exit 1; fi
}

# M1 owns install state. A failed copy never blocks a local install, and retries
# send the same signed app until M2 acknowledges it.
peer() { "$HOME/.local/bin/rs-ci.sh" m1 "$@"; }
mirror_a() {
  local app=$1 dir archive sha
  dir=$(dirname "$app")
  archive="$dir/signed.tgz"
  if [[ ! -s "$archive" ]]; then
    tar -C "$dir" -czf "$archive.tmp" PaseoRS.app || return 1
    mv "$archive.tmp" "$archive" || return 1
  fi
  sha=$(shasum -a 256 "$archive" | awk '{print $1}') || return 1
  if [[ $(cat "$dir/mirrored" 2>/dev/null) != "$sha" ]]; then
    peer ios-store "$sha" < "$archive" || return 1
    printf '%s\n' "$sha" > "$dir/mirrored" || return 1
  fi
}

# M2 renews the profile in its signed-in Xcode session. Only the profile crosses
# the LAN. Validate team, device, app and expiry before installing it on M1.
import_profile() (
  local slot=$1
  set -e
  dir=$(mktemp -d "$XFER_DIR/profile.XXXXXXXX")
  trap 'rm -rf "$dir"' EXIT
  peer ios-profile "$slot" > "$dir/$slot.mobileprovision"
  profile=$(python3 "$PROFILE_FINDER" --profile-dir "$dir" --team-id "$TEAM_ID" --bundle-id "$(bundle_id "$slot")" --udid "$UDID_IFIRST" --signing-identity "$IDENTITY")
  uuid=$(profile_field uuid)
  # macOS's bash 3.2 does not apply `set -e` to [[ ]].
  [[ "$uuid" =~ ^[A-Fa-f0-9-]{36}$ && $(profile_field expirationEpoch) -ge $(( $(date +%s) + 172800 )) ]] || exit 1
  mkdir -p "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles"
  mv "$dir/$slot.mobileprovision" "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles/$uuid.mobileprovision"
)

case "$COMMAND" in
  export-profile-a|export-profile-b)
    slot=A
    [[ "$COMMAND" = export-profile-b ]] && slot=B
    profile=$(profile_for_slot "$slot")
    cat "$(profile_field path)"
    ;;
  ios-store|ios-install)
    [[ "$REVISION" =~ ^[a-f0-9]{64}$ && "$UDID_IFIRST" = 00008110-00163D522E13601E ]] || exit 2
    mkdir -p "$XFER_DIR"
    cache="$XFER_DIR/ifirst-a.tgz"
    work=$(mktemp -d "$XFER_DIR/incoming.XXXXXXXX")
    trap 'rm -rf "$work"' EXIT
    if [[ "$COMMAND" = ios-store ]]; then
      cat > "$work/app.tgz"
    else
      cp "$cache" "$work/app.tgz"
    fi
    [[ $(shasum -a 256 "$work/app.tgz" | awk '{print $1}') = "$REVISION" ]] || exit 1
    tar -C "$work" -xzf "$work/app.tgz"
    app="$work/PaseoRS.app"
    codesign --verify --deep --strict -R="identifier sh.paseo.rs and anchor apple generic and certificate leaf[subject.OU] = \"$TEAM_ID\"" "$app"
    [[ $(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Info.plist") = sh.paseo.rs ]] || exit 1
    if [[ "$COMMAND" = ios-store ]]; then
      mv "$work/app.tgz" "$cache"
    else
      xcrun devicectl device install app --device "$UDID_IFIRST" "$app"
    fi
    ;;
  candidate-slot)
    is_slot "$(known_good)" || { echo "invalid known-good slot" >&2; exit 1; }
    inactive_slot
    ;;
  candidate|ifirst-a)
    if [[ "$UDID_IFIRST" != 00008110-00163D522E13601E ]]; then
      echo "installation requires the exact iFirst UDID" >&2; exit 2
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
    meta=$(cat "$XFER_DIR/PaseoRS-$slot.app.meta") || {
      echo "cannot read local metadata for slot $slot" >&2; exit 1;
    }
    remote_slot=$(sed -n 's/^slot=//p' <<<"$meta" | head -1)
    remote_revision=$(sed -n 's/^revision=//p' <<<"$meta" | head -1)
    expected_build=$(sed -n 's/^build_number=//p' <<<"$meta" | head -1)
    archive_sha=$(sed -n 's/^sha256=//p' <<<"$meta" | head -1)
    [[ "$remote_slot" = "$slot" && "$remote_revision" = "$REVISION" ]] || {
      echo "local slot $slot has revision $remote_revision (slot $remote_slot); expected $REVISION" >&2; exit 1;
    }
    [[ "$archive_sha" =~ ^[A-Fa-f0-9]{64}$ ]] || { echo "invalid archive checksum metadata" >&2; exit 1; }
    [[ "$expected_build" =~ ^[1-9][0-9]{0,8}$ ]] || { echo "invalid archive build number metadata" >&2; exit 1; }
    if [[ "$(slot_field "$slot" revision)" = "$REVISION" && "$(slot_field "$slot" build_number)" = "$expected_build" ]]; then
      if [[ "$COMMAND" = ifirst-a && "$DRY_RUN" != 1 ]]; then
        mirror_a "$(slot_dir A)/PaseoRS.app" || { log "retrying LAN copy next tick"; exit 1; }
        log "slot A build $expected_build installed and mirrored"
        exit 0
      fi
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
    renew_profile_if_needed "$slot"
    security find-identity -v -p codesigning | grep -Fq "$IDENTITY" || {
      echo "Mac signing identity $IDENTITY is unavailable" >&2; exit 1;
    }
    mkdir -p "$(slot_dir "$slot")"
    slot_app="$(slot_dir "$slot")/PaseoRS.app"
    stage_dir="$(slot_dir "$slot")/pending"
    staged_app="$stage_dir/PaseoRS.app"
    # Keep the signed archive and M2 acknowledgement while the phone is away.
    if [[ ! -d "$staged_app" || $(cat "$stage_dir/source" 2>/dev/null) != "$archive_sha:$profile_uuid" ]]; then
      rm -rf "$stage_dir"
      mkdir -p "$stage_dir"
      "$SIGN_INSTALL" "$profile_uuid" "$UDID_IFIRST" "$REVISION" "$archive_sha" "$slot" \
        --save-app "$staged_app" --stage-only
      printf '%s\n' "$archive_sha:$profile_uuid" > "$stage_dir/source"
    fi
    build_number=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$staged_app/Info.plist")
    [[ "$build_number" = "$expected_build" ]] || {
      echo "slot $slot archive has build $build_number, expected $expected_build" >&2; exit 1;
    }
    if [[ "$COMMAND" = ifirst-a ]]; then
      mirror_a "$staged_app" || log "M2 unavailable, retrying LAN copy next tick"
    fi
    if ! xcrun devicectl device install app --device "$UDID_IFIRST" "$staged_app"; then
      [[ "$COMMAND" = ifirst-a && -s "$stage_dir/mirrored" ]] || exit 1
      peer ios-install "$(cat "$stage_dir/mirrored")"
    fi
    rm -rf "$slot_app"
    mv "$staged_app" "$slot_app"
    if [[ "$COMMAND" = ifirst-a ]]; then
      rm -f "$(slot_dir A)/signed.tgz" "$(slot_dir A)/mirrored"
      for file in signed.tgz mirrored; do
        [[ ! -e "$stage_dir/$file" ]] || mv "$stage_dir/$file" "$(slot_dir A)/$file"
      done
    fi
    rm -f "$stage_dir/signed.tgz.tmp" "$stage_dir/source"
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
    log "installed revision $REVISION (build $build_number) into slot $slot on iFirst"
    ;;
  renew-profiles)
    # Separate processes keep a failure in one slot from skipping the other.
    status=0
    for slot in A B; do
      /bin/bash "$0" renew-profile "$slot" "${@:2}" || status=1
    done
    exit "$status"
    ;;
  renew-profile)
    slot=${2:-A}
    is_slot "$slot" || { echo "usage: $0 renew-profile <A|B> [--dry-run] [--force]" >&2; exit 2; }
    [[ -f "$PROFILE_FINDER" ]] || { echo "missing profile finder: $PROFILE_FINDER" >&2; exit 1; }
    force=0
    [[ " $* " = *" --force "* ]] && force=1
    before=$(profile_for_slot "$slot" 2>/dev/null || true)
    renew_profile_if_needed "$slot" "$force"
    if [[ "$force" != 1 && "$profile" = "$before" ]]; then
      rlog "no renewal needed for $(bundle_id "$slot"): $profile_uuid expires $(date -r "$(profile_field expirationEpoch)" '+%F %T %Z' 2>/dev/null || profile_field expirationEpoch)"
    else
      log "profile for $(bundle_id "$slot"): $profile_uuid"
    fi
    ;;
  mark-good)
    [[ ! -d "$LOCK" ]] || { echo "signing in progress" >&2; exit 1; }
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
  *) echo "usage: $0 [candidate|ifirst-a] <revision> [--dry-run] | renew-profile <A|B> [--dry-run] [--force] | renew-profiles [--dry-run] | mark-good <A|B> [--dry-run] | status" >&2; exit 2 ;;
esac
