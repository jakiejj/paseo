#!/bin/bash
# Exercise the installed wrapper's bundle path without starting an upgrade.
set -euo pipefail
wrapper=${1:-$(dirname "$0")/paseo-rs-deploy-mac}
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export PASEO_DEPLOY_WORK="$scratch/work" PASEO_RS_HOME="$scratch"
export PASEO_DEPLOY_APP="$scratch/missing.app"
source_app="$scratch/Fixture.app"
mkdir -p "$source_app/Contents"
file="$source_app/Contents/program"
printf original > "$file"
chmod 755 "$file"
ln -s program "$source_app/Contents/link"
xattr -w sh.paseo.fixture value "$file"
chmod +a "everyone allow read" "$file"

stage() {
  # Missing live binary stops the wrapper immediately after staging.
  if bash "$wrapper" "$1" >"$scratch/output" 2>&1; then exit 1; fi
  grep -q 'predates daemon upgrade' "$scratch/output" || { cat "$scratch/output" >&2; exit 1; }
  grep "^staged bundle via" "$scratch/deploy.log" | tail -1 >&2
  sed -n 's/^staged bundle via .*: //p' "$scratch/deploy.log" | tail -1
}
first=$(stage "$source_app")
grep -q 'via APFS clonefile:' "$scratch/deploy.log"
staged="$first/Paseo RS.app/Contents"
test -x "$staged/program"
test "$(readlink "$staged/link")" = program
test "$(xattr -p sh.paseo.fixture "$staged/program")" = value
ls -le "$staged/program" | grep -q 'everyone allow read'
printf changed > "$staged/program"
test "$(cat "$file")" = original
chmod 2755 "$file"
second=$(stage "$source_app")
grep -q 'via ditto (bundle contains set-ID files)' "$scratch/deploy.log"
test "$first" != "$second"
# Non-root ditto can also clear set-ID bits. Match its actual mode.
ditto "$source_app" "$scratch/reference.app"
test "$(stat -f %p "$scratch/reference.app/Contents/program")" = "$(stat -f %p "$second/Paseo RS.app/Contents/program")"
test "$(cat "$staged/program")" = changed
if [ -n "${2:-}" ]; then
  third=$(stage "$2")
  grep -Fq "via APFS clonefile: $third" "$scratch/deploy.log"
  cmp "$2/Contents/Resources/bin/paseo" "$third/Paseo RS.app/Contents/Resources/bin/paseo"
  "$third/Paseo RS.app/Contents/Resources/bin/paseo" --version
fi
