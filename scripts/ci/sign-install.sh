#!/bin/bash
# Re-sign one unsigned A/B Paseo RS app from bakery and install it on one iPhone.
# Usage: sign-install.sh <profile-uuid> <udid> <revision> <sha256> <A|B> [options]
set -euo pipefail

PROFILE_UUID=${1:?profile UUID required}
UDID=${2:?device UDID required}
EXPECTED_REVISION=${3:-}
EXPECTED_SHA=${4:-}
SLOT=${5:-A}
SAVE_APP=""
DRY_RUN=0
STAGE_ONLY=0
for ((i=6; i<=$#; i++)); do
  arg=${!i}
  case "$arg" in
    --save-app) next=$((i + 1)); SAVE_APP=${!next:-}; ((i+=1)) ;;
    --dry-run) DRY_RUN=1 ;;
    --stage-only) STAGE_ONLY=1 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done
BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
TEAM_ID=${RS_CI_IOS_TEAM_ID:-82HNL64J77}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
PROFILE="$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles/$PROFILE_UUID.mobileprovision"
if [[ "$SLOT" = "B" ]]; then
  BUNDLE_ID=sh.paseo.rs.b
elif [[ "$SLOT" = "A" ]]; then
  BUNDLE_ID=sh.paseo.rs
else
  echo "slot must be A or B" >&2
  exit 2
fi

[[ "$PROFILE_UUID" =~ ^[A-Fa-f0-9-]{36}$ ]] || { echo "invalid profile UUID" >&2; exit 2; }
[[ "$UDID" =~ ^[A-Fa-f0-9-]{20,40}$ ]] || { echo "invalid device UDID" >&2; exit 2; }
if [[ -n "$EXPECTED_REVISION" && ! "$EXPECTED_REVISION" =~ ^[A-Fa-f0-9]{7,40}$ ]]; then
  echo "invalid build revision" >&2
  exit 2
fi
if [[ -n "$EXPECTED_SHA" && ! "$EXPECTED_SHA" =~ ^[A-Fa-f0-9]{64}$ ]]; then
  echo "invalid archive checksum" >&2
  exit 2
fi
if [[ "$DRY_RUN" = 1 ]]; then
  echo "DRY RUN: sign slot $SLOT ($BUNDLE_ID), revision ${EXPECTED_REVISION:-unknown}, and install on $UDID"
  [[ -z "$SAVE_APP" ]] || echo "DRY RUN: save signed app to $SAVE_APP"
  [[ "$STAGE_ONLY" = 0 ]] || echo "DRY RUN: stage only; skip device install"
  exit 0
fi
[[ -f "$PROFILE" ]] || { echo "provisioning profile not found: $PROFILE_UUID" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/paseo-rs-sign-install.XXXXXXXX")
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"
scp -q "$BAKERY:$XFER_DIR/PaseoRS-$SLOT.app.tgz" PaseoRS.app.tgz
if [[ -n "$EXPECTED_SHA" ]]; then
  ACTUAL_SHA=$(shasum -a 256 PaseoRS.app.tgz | awk '{print $1}')
  [[ "$ACTUAL_SHA" = "$EXPECTED_SHA" ]] || { echo "archive checksum mismatch" >&2; exit 1; }
fi
tar xzf PaseoRS.app.tgz
APP="$WORK/PaseoRS.app"
[[ -d "$APP" ]] || { echo "PaseoRS.app is missing from the archive" >&2; exit 1; }
ACTUAL_BUNDLE_ID=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP/Info.plist")
[[ "$ACTUAL_BUNDLE_ID" = "$BUNDLE_ID" ]] || {
  echo "slot $SLOT archive has bundle ID $ACTUAL_BUNDLE_ID; expected $BUNDLE_ID" >&2
  exit 1
}
if [[ -n "$EXPECTED_REVISION" ]] && ! grep -aFq -- "$EXPECTED_REVISION" "$APP/main.jsbundle"; then
  echo "app bundle revision does not match $EXPECTED_REVISION" >&2
  exit 1
fi

cp "$PROFILE" "$APP/embedded.mobileprovision"
security cms -D -i "$PROFILE" > profile.plist
/usr/libexec/PlistBuddy -c 'Print :Entitlements:application-identifier' profile.plist > app-id.txt
PROFILE_APP_ID=$(cat app-id.txt)
[[ "$PROFILE_APP_ID" = "$TEAM_ID.$BUNDLE_ID" || "$PROFILE_APP_ID" = "$TEAM_ID.*" ]] || {
  echo "provisioning profile $PROFILE_UUID covers $PROFILE_APP_ID, not $BUNDLE_ID" >&2
  exit 1
}
/usr/libexec/PlistBuddy -x -c 'Print :Entitlements' profile.plist > entitlements.plist
while IFS= read -r -d '' path; do
  codesign --force --sign "$IDENTITY" --timestamp=none "$path"
done < <(find "$APP" -depth \( -name '*.framework' -o -name '*.dylib' -o -name '*.appex' \) -print0)
codesign --force --sign "$IDENTITY" --timestamp=none --entitlements entitlements.plist "$APP"
codesign --verify --deep --strict "$APP"
if [[ -n "$SAVE_APP" ]]; then
  mkdir -p "$(dirname "$SAVE_APP")"
  rm -rf "$SAVE_APP"
  ditto "$APP" "$SAVE_APP"
fi
if [[ "$STAGE_ONLY" = 1 ]]; then
  [[ -n "$SAVE_APP" ]] || { echo "--stage-only requires --save-app" >&2; exit 2; }
  echo "staged PaseoRS revision ${EXPECTED_REVISION:-unknown} at $SAVE_APP"
  exit 0
fi
xcrun devicectl device install app --device "$UDID" "$APP"
echo "installed PaseoRS revision ${EXPECTED_REVISION:-unknown} on $UDID"
