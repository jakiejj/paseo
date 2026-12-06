#!/bin/bash
# Re-sign an unsigned PaseoRS.app from bakery and install it on one paired iPhone.
# Usage: sign-install.sh <profile-uuid> <udid> [revision] [sha256]
set -euo pipefail

PROFILE_UUID=${1:?profile UUID required}
UDID=${2:?device UDID required}
EXPECTED_REVISION=${3:-}
EXPECTED_SHA=${4:-}
BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
PROFILE="$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles/$PROFILE_UUID.mobileprovision"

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
[[ -f "$PROFILE" ]] || { echo "provisioning profile not found: $PROFILE_UUID" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/paseo-rs-sign-install.XXXXXXXX")
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"
scp -q "$BAKERY:$XFER_DIR/PaseoRS.app.tgz" PaseoRS.app.tgz
if [[ -n "$EXPECTED_SHA" ]]; then
  ACTUAL_SHA=$(shasum -a 256 PaseoRS.app.tgz | awk '{print $1}')
  [[ "$ACTUAL_SHA" = "$EXPECTED_SHA" ]] || { echo "archive checksum mismatch" >&2; exit 1; }
fi
tar xzf PaseoRS.app.tgz
APP="$WORK/PaseoRS.app"
[[ -d "$APP" ]] || { echo "PaseoRS.app is missing from the archive" >&2; exit 1; }
if [[ -n "$EXPECTED_REVISION" ]] && ! grep -aFq -- "$EXPECTED_REVISION" "$APP/main.jsbundle"; then
  echo "app bundle revision does not match $EXPECTED_REVISION" >&2
  exit 1
fi

cp "$PROFILE" "$APP/embedded.mobileprovision"
security cms -D -i "$PROFILE" > profile.plist
/usr/libexec/PlistBuddy -x -c 'Print :Entitlements' profile.plist > entitlements.plist
while IFS= read -r -d '' path; do
  codesign --force --sign "$IDENTITY" --timestamp=none "$path"
done < <(find "$APP" -depth \( -name '*.framework' -o -name '*.dylib' -o -name '*.appex' \) -print0)
codesign --force --sign "$IDENTITY" --timestamp=none --entitlements entitlements.plist "$APP"
codesign --verify --deep --strict "$APP"
xcrun devicectl device install app --device "$UDID" "$APP"
echo "installed PaseoRS revision ${EXPECTED_REVISION:-unknown} on $UDID"
