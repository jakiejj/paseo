#!/bin/bash
# Sign the current unsigned M1 archive on the M2 and install it on both iPhones.
set -euo pipefail

REVISION=${1:?revision required}
[[ "$REVISION" =~ ^[A-Fa-f0-9]{9}$ ]] || { echo "invalid revision" >&2; exit 2; }

BAKERY=${RS_CI_BAKERY:-jakie@bakery.entercontinuum.ai}
XFER_DIR=${RS_CI_XFER_DIR:-.ios-xfer}
UDIDS=(
  "${RS_CI_IOS_UDID_XSMAX:-00008020-001431690AC3002E}"
  "${RS_CI_IOS_UDID_IFIRST:-00008110-00163D522E13601E}"
)
TEAM_ID=${RS_CI_IOS_TEAM_ID:-82HNL64J77}
PROFILE_UUID=${RS_CI_IOS_PROFILE_UUID:-56709a32-0a92-4020-802d-d9a7281bfeff}
IDENTITY=${RS_CI_IOS_SIGNING_IDENTITY:-403AF9D5998C138C86448DB4F54F9E2029ED3D1C}
DEVELOPER_DIR=${RS_CI_DEVELOPER_DIR:-/Applications/Xcode-16.2.0.app}
IOS_DIR=${RS_CI_M2_IOS_DIR:-$HOME/github/paseo-rs-v123/packages/app/ios}
SIGN_INSTALL=${RS_CI_SIGN_INSTALL:-$HOME/.ios-xfer/sign-install.sh}
PROFILE_FINDER=${RS_CI_PROFILE_FINDER:-$HOME/.local/libexec/paseo-rs/find-ios-profile.py}
STATE="$HOME/.ios-xfer/last-installed-revision"
LOCK="$HOME/.ios-xfer/sign.lock"
LOG="$HOME/.ios-xfer/profile-renew.log"

mkdir -p "$HOME/.ios-xfer"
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

[[ -x "$SIGN_INSTALL" ]] || { echo "missing signer: $SIGN_INSTALL" >&2; exit 1; }
[[ -f "$PROFILE_FINDER" ]] || { echo "missing profile finder: $PROFILE_FINDER" >&2; exit 1; }
[[ -d "$IOS_DIR" ]] || { echo "missing Xcode project: $IOS_DIR" >&2; exit 1; }

META=$(ssh -o BatchMode=yes -o ConnectTimeout=15 "$BAKERY" \
  "cat \$HOME/$XFER_DIR/PaseoRS.app.meta") || { echo "cannot read M1 archive metadata" >&2; exit 1; }
REMOTE_REVISION=$(sed -n 's/^revision=//p' <<<"$META" | head -1)
ARCHIVE_SHA=$(sed -n 's/^sha256=//p' <<<"$META" | head -1)
[[ "$REMOTE_REVISION" = "$REVISION" ]] || {
  echo "bakery archive is $REMOTE_REVISION; expected $REVISION" >&2
  exit 1
}
[[ "$ARCHIVE_SHA" =~ ^[A-Fa-f0-9]{64}$ ]] || { echo "invalid archive checksum metadata" >&2; exit 1; }

# The finder accepts repeated --udid options; expand them as separate arguments.
find_profile() {
  local args=() udid preferred=${1:-$PROFILE_UUID}
  for udid in "${UDIDS[@]}"; do args+=(--udid "$udid"); done
  python3 "$PROFILE_FINDER" --team-id "$TEAM_ID" --bundle-id sh.paseo.rs \
    --preferred-uuid "$preferred" "${args[@]}"
}

profile=$(find_profile 2>/dev/null || true)
expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile" 2>/dev/null || echo 0)
now=$(date +%s)
renew=0
if (( expiry < now + 172800 )); then renew=1; fi

if [[ "$(cat "$STATE" 2>/dev/null || true)" = "$REVISION" && "$renew" = 0 ]]; then
  echo "RS iOS revision $REVISION is already installed on both phones"
  exit 0
fi

if [[ "$renew" = 1 ]]; then
  echo "RS iOS provisioning profile is missing or expires within 48 hours; refreshing it"
  workspace="$IOS_DIR/PaseoRS.xcworkspace"
  [[ -d "$workspace" ]] || { echo "missing Xcode workspace: $workspace" >&2; exit 1; }
  for udid in "${UDIDS[@]}"; do
    if ! DEVELOPER_DIR="$DEVELOPER_DIR" xcodebuild \
      -workspace "$workspace" -scheme PaseoRS -configuration Release \
      -destination "platform=iOS,id=$udid" \
      -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
      "DEVELOPMENT_TEAM=$TEAM_ID" CODE_SIGN_STYLE=Automatic \
      "CODE_SIGN_IDENTITY=Apple Development" build >>"$LOG" 2>&1; then
      tail -40 "$LOG" >&2
      echo "Xcode could not refresh the RS provisioning profile" >&2
      exit 1
    fi
  done
  # Pick the newest matching profile after Xcode renews it; the old UUID may still be installed.
  profile=$(find_profile "" 2>/dev/null || true)
  expiry=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expirationEpoch"])' "$profile" 2>/dev/null || echo 0)
  now=$(date +%s)
  if (( expiry < now + 172800 )); then
    echo "no refreshed profile covers both iPhones for at least 48 hours" >&2
    exit 1
  fi
fi

PROFILE_UUID=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["uuid"])' "$profile")
[[ "$PROFILE_UUID" =~ ^[A-Fa-f0-9-]{36}$ ]] || { echo "invalid selected profile UUID" >&2; exit 1; }
security find-identity -v -p codesigning | grep -Fq "$IDENTITY" || {
  echo "M2 signing identity $IDENTITY is unavailable" >&2
  exit 1
}

for udid in "${UDIDS[@]}"; do
  "$SIGN_INSTALL" "$PROFILE_UUID" "$udid" "$REVISION" "$ARCHIVE_SHA"
done
printf '%s\n' "$REVISION" > "$STATE.tmp"
mv "$STATE.tmp" "$STATE"
echo "RS iOS revision $REVISION installed on both phones with profile $PROFILE_UUID"
