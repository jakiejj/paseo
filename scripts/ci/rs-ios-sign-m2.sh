#!/bin/bash
# Sign each M1 build and install it on iFirst. Promotion to the other phones is explicit.
set -euo pipefail

COMMAND=${1:-candidate}
if [[ "$COMMAND" =~ ^[A-Fa-f0-9]{9}$ ]]; then
  REVISION=$COMMAND
  COMMAND=candidate
else
  REVISION=${2:-}
fi
DRY_RUN=0
for arg in "$@"; do [[ "$arg" = --dry-run ]] && DRY_RUN=1; done

BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
UDID_IFIRST=${RS_CI_IOS_UDID_IFIRST:-00008110-00163D522E13601E}
UDID_XSMAX=${RS_CI_IOS_UDID_XSMAX:-00008020-001431690AC3002E}
TEAM_ID=${RS_CI_IOS_TEAM_ID:-82HNL64J77}
PROFILE_UUID=${RS_CI_IOS_PROFILE_UUID:-56709a32-0a92-4020-802d-d9a7281bfeff}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
DEVELOPER_DIR=${RS_CI_DEVELOPER_DIR:-/Applications/Xcode-16.2.0.app}
IOS_DIR=${RS_CI_M2_IOS_DIR:-$HOME/github/paseo-rs-v123/packages/app/ios}
SIGN_INSTALL=${RS_CI_SIGN_INSTALL:-$HOME/.ios-xfer/sign-install.sh}
PROFILE_FINDER=${RS_CI_PROFILE_FINDER:-$HOME/.local/libexec/paseo-rs/find-ios-profile.py}
STORE=${RS_CI_IOS_STORE:-$HOME/.ios-xfer/signed-builds}
CANDIDATE="$STORE/candidate"
PHONES="$STORE/phones"
HOLD="$STORE/held-candidate"
LOCK="$HOME/.ios-xfer/sign.lock"
LOG="$HOME/.ios-xfer/profile-renew.log"
PHONE_IDS=("$UDID_IFIRST" "$UDID_XSMAX")

if [[ "$DRY_RUN" != 1 ]]; then
  mkdir -p "$HOME/.ios-xfer" "$STORE"
  if ! mkdir "$LOCK" 2>/dev/null; then
    owner=$(cat "$LOCK/pid" 2>/dev/null || true)
    if [[ -n "$owner" ]] && kill -0 "$owner" 2>/dev/null; then
      echo "another RS signing/install run is active"
      exit 0
    fi
    rm -rf "$LOCK"
    mkdir "$LOCK"
  fi
  echo $$ > "$LOCK/pid"
  trap 'rm -rf "$LOCK"' EXIT
fi

log() { printf '%s [m2-ios] %s\n' "$(date '+%F %T')" "$*"; }
dry() { [[ "$DRY_RUN" = 1 ]]; }
read_candidate() {
  [[ -f "$CANDIDATE/manifest" ]] || { echo "no signed iOS candidate is recorded" >&2; exit 1; }
  # Manifest values are generated locally and use restricted revision/hash/UUID formats.
  CANDIDATE_REVISION=$(sed -n 's/^revision=//p' "$CANDIDATE/manifest" | head -1)
  CANDIDATE_BUILD=$(sed -n 's/^build_number=//p' "$CANDIDATE/manifest" | head -1)
  CANDIDATE_SHA=$(sed -n 's/^archive_sha256=//p' "$CANDIDATE/manifest" | head -1)
  CANDIDATE_PROFILE=$(sed -n 's/^profile_uuid=//p' "$CANDIDATE/manifest" | head -1)
  CANDIDATE_APP=$(sed -n 's/^signed_app=//p' "$CANDIDATE/manifest" | head -1)
  [[ "$CANDIDATE_REVISION" =~ ^[A-Fa-f0-9]{9}$ && -d "$CANDIDATE_APP" ]] || {
    echo "candidate manifest is invalid or its signed app is missing" >&2; exit 1;
  }
}
phone_id() {
  case "$1" in
    iFirst|"$UDID_IFIRST") printf '%s' "$UDID_IFIRST" ;;
    JYVJ|XSMax|"$UDID_XSMAX") printf '%s' "$UDID_XSMAX" ;;
    *) echo "unknown phone '$1' (use iFirst, JYVJ, or a configured UDID)" >&2; exit 2 ;;
  esac
}
phone_dir() { printf '%s/%s' "$PHONES" "$1"; }
current_rev() { cat "$(phone_dir "$1")/current" 2>/dev/null || true; }
history_revs() { cat "$(phone_dir "$1")/rollback" 2>/dev/null || true; }
install_saved() {
  local udid=$1 revision=$2 app="$PHONES/$1/$2.app"
  [[ -d "$app" ]] || { echo "saved signed app for $udid revision $revision is missing" >&2; return 1; }
  if dry; then log "DRY RUN: install $app on $udid"; return 0; fi
  xcrun devicectl device install app --device "$udid" "$app"
}
record_install() {
  local udid=$1 revision=$2 previous=${3:-} dir="$PHONES/$1" tmp
  local count=0 rev
  mkdir -p "$dir"
  tmp=$(mktemp "$dir/rollback.XXXXXX")
  if [[ -n "$previous" && "$previous" != "$revision" ]]; then
    printf '%s\n' "$previous" >> "$tmp"
    count=1
  fi
  while IFS= read -r rev; do
    [[ -z "$rev" || "$rev" = "$revision" || "$rev" = "$previous" ]] && continue
    (( count < 2 )) || break
    printf '%s\n' "$rev" >> "$tmp"
    ((count+=1))
  done < <(history_revs "$udid")
  mv "$tmp" "$dir/rollback"
  printf '%s\n' "$revision" > "$dir/current.tmp"
  mv "$dir/current.tmp" "$dir/current"
}

case "$COMMAND" in
  candidate)
    [[ "$REVISION" =~ ^[A-Fa-f0-9]{9}$ ]] || { echo "usage: $0 [candidate] <9-char-revision> [--dry-run]" >&2; exit 2; }
    META=$(ssh -o BatchMode=yes -o ConnectTimeout=15 "$BAKERY" "cat \$HOME/$XFER_DIR/PaseoRS.app.meta") || {
      echo "cannot read M1 archive metadata" >&2; exit 1;
    }
    REMOTE_REVISION=$(sed -n 's/^revision=//p' <<<"$META" | head -1)
    ARCHIVE_SHA=$(sed -n 's/^sha256=//p' <<<"$META" | head -1)
    [[ "$REMOTE_REVISION" = "$REVISION" ]] || { echo "bakery archive is $REMOTE_REVISION; expected $REVISION" >&2; exit 1; }
    [[ "$ARCHIVE_SHA" =~ ^[A-Fa-f0-9]{64}$ ]] || { echo "invalid archive checksum metadata" >&2; exit 1; }
    if dry; then
      log "DRY RUN: sign candidate $REVISION and install only on iFirst ($UDID_IFIRST); leave other phones unchanged"
      exit 0
    fi
    if [[ "$(cat "$HOLD" 2>/dev/null || true)" = "$REVISION" ]]; then
      log "candidate $REVISION is held after an iFirst rollback; waiting for a newer build"
      exit 0
    fi
    [[ -x "$SIGN_INSTALL" ]] || { echo "missing signer: $SIGN_INSTALL" >&2; exit 1; }
    [[ -f "$PROFILE_FINDER" ]] || { echo "missing profile finder: $PROFILE_FINDER" >&2; exit 1; }
    [[ -d "$IOS_DIR" ]] || { echo "missing Xcode project: $IOS_DIR" >&2; exit 1; }
    # Provisioning profile is selected for both registered phones so this exact signed app can
    # later be promoted without re-signing. Profile refresh builds, but never installs, the app.
    find_profile() {
      local args=() udid preferred=${1:-$PROFILE_UUID}
      for udid in "${PHONE_IDS[@]}"; do args+=(--udid "$udid"); done
      python3 "$PROFILE_FINDER" --team-id "$TEAM_ID" --bundle-id sh.paseo.rs --preferred-uuid "$preferred" "${args[@]}"
    }
    profile=$(find_profile 2>/dev/null || true)
    expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile" 2>/dev/null || echo 0)
    profile_refreshed=0
    if (( expiry < $(date +%s) + 172800 )); then
      log "provisioning profile is missing or expires within 48 hours; refreshing it"
      workspace="$IOS_DIR/PaseoRS.xcworkspace"
      [[ -d "$workspace" ]] || { echo "missing Xcode workspace: $workspace" >&2; exit 1; }
      for udid in "${PHONE_IDS[@]}"; do
        if ! DEVELOPER_DIR="$DEVELOPER_DIR" xcodebuild -workspace "$workspace" -scheme PaseoRS \
          -configuration Release -destination "platform=iOS,id=$udid" -allowProvisioningUpdates \
          -allowProvisioningDeviceRegistration "DEVELOPMENT_TEAM=$TEAM_ID" CODE_SIGN_STYLE=Automatic \
          "CODE_SIGN_IDENTITY=Apple Development" build >>"$LOG" 2>&1; then
          tail -40 "$LOG" >&2; echo "Xcode could not refresh the RS provisioning profile" >&2; exit 1
        fi
      done
      profile=$(find_profile "" 2>/dev/null || true)
      expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile" 2>/dev/null || echo 0)
      if (( expiry < $(date +%s) + 172800 )); then echo "no refreshed profile covers both phones for at least 48 hours" >&2; exit 1; fi
      profile_refreshed=1
    fi
    PROFILE_UUID=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["uuid"])' "$profile")
    [[ "$PROFILE_UUID" =~ ^[A-Fa-f0-9-]{36}$ ]] || { echo "invalid selected profile UUID" >&2; exit 1; }
    security find-identity -v -p codesigning | grep -Fq "$IDENTITY" || { echo "M2 signing identity $IDENTITY is unavailable" >&2; exit 1; }
    mkdir -p "$STORE/candidates/$REVISION" "$PHONES/$UDID_IFIRST" "$CANDIDATE"
    signed_app="$STORE/candidates/$REVISION/PaseoRS.app"
    previous_ifirst=$(current_rev "$UDID_IFIRST")
    if [[ "$previous_ifirst" = "$REVISION" && "$profile_refreshed" = 0 ]]; then
      log "candidate $REVISION is already installed on iFirst with a valid profile"
      exit 0
    fi
    if [[ -z "$previous_ifirst" ]]; then
      log "no previous signed iFirst app is recorded; rollback history starts with this managed install"
    fi
    "$SIGN_INSTALL" "$PROFILE_UUID" "$UDID_IFIRST" "$REVISION" "$ARCHIVE_SHA" --save-app "$signed_app" --stage-only
    [[ -d "$signed_app" ]] || { echo "signer did not save signed app at $signed_app" >&2; exit 1; }
    build_number=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$signed_app/Info.plist")
    mkdir -p "$PHONES/$UDID_IFIRST"
    rm -rf "$PHONES/$UDID_IFIRST/$REVISION.app"
    ditto "$signed_app" "$PHONES/$UDID_IFIRST/$REVISION.app"
    install_saved "$UDID_IFIRST" "$REVISION"
    cp "$PHONES/$UDID_IFIRST/$REVISION.app/Info.plist" "$STORE/candidates/$REVISION/Info.plist"
    cat > "$CANDIDATE/manifest.tmp" <<EOF
revision=$REVISION
build_number=$build_number
archive_sha256=$ARCHIVE_SHA
profile_uuid=$PROFILE_UUID
signed_app=$signed_app
EOF
    mv "$CANDIDATE/manifest.tmp" "$CANDIDATE/manifest"
    # Record only after the archived signed app has been installed successfully.
    record_install "$UDID_IFIRST" "$REVISION" "$previous_ifirst"
    if [[ -f "$HOLD" && "$(cat "$HOLD")" != "$REVISION" ]]; then rm -f "$HOLD"; fi
    log "candidate $REVISION (build $build_number, $signed_app) installed on iFirst only"
    ;;
  promote)
    read_candidate
    for udid in "$UDID_XSMAX"; do
      previous=$(current_rev "$udid")
      if dry; then
        log "DRY RUN: promote candidate $CANDIDATE_REVISION (build $CANDIDATE_BUILD) to $udid; retain current and two rollback builds"
        continue
      fi
      mkdir -p "$PHONES/$udid"
      rm -rf "$PHONES/$udid/$CANDIDATE_REVISION.app"
      ditto "$CANDIDATE_APP" "$PHONES/$udid/$CANDIDATE_REVISION.app"
      install_saved "$udid" "$CANDIDATE_REVISION"
      record_install "$udid" "$CANDIDATE_REVISION" "$previous"
      log "promoted candidate $CANDIDATE_REVISION to $udid"
    done
    ;;
  rollback)
    [[ -n "$REVISION" ]] || { echo "usage: $0 rollback <iFirst|JYVJ|UDID> [--dry-run]" >&2; exit 2; }
    udid=$(phone_id "$REVISION")
    dir=$(phone_dir "$udid")
    current=$(current_rev "$udid")
    target=$(history_revs "$udid" | head -1)
    [[ -n "$target" ]] || { echo "no previous signed build is retained for $REVISION" >&2; exit 1; }
    if dry; then log "DRY RUN: rollback $REVISION from ${current:-unknown} to $target using $dir/$target.app"; exit 0; fi
    install_saved "$udid" "$target"
    remaining=$(history_revs "$udid" | tail -n +2 | head -1)
    tmp=$(mktemp "$dir/rollback.XXXXXX")
    [[ -z "$remaining" ]] || printf '%s\n' "$remaining" > "$tmp"
    mv "$tmp" "$dir/rollback"
    printf '%s\n' "$target" > "$dir/current.tmp"; mv "$dir/current.tmp" "$dir/current"
    if [[ "$udid" = "$UDID_IFIRST" && -f "$CANDIDATE/manifest" ]]; then
      held=$(sed -n 's/^revision=//p' "$CANDIDATE/manifest" | head -1)
      [[ "$held" =~ ^[A-Fa-f0-9]{9}$ ]] && printf '%s\n' "$held" > "$HOLD"
    fi
    log "rolled $REVISION back from $current to $target"
    ;;
  *) echo "usage: $0 [candidate] <revision> [--dry-run] | promote [--dry-run] | rollback <iFirst|JYVJ|UDID> [--dry-run]" >&2; exit 2 ;;
esac
