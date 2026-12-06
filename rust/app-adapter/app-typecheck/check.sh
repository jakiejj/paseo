#!/usr/bin/env bash
# Typechecks packages/app/src against the adapter and prints only the errors
# the adapter adds. The app has no node_modules here, so most of its imports
# are `any` (ambient.d.ts) and the raw run is noisy; the baseline is the same
# run with @getpaseo/client pointing at the old client (packages/client/src).
# Usage: ./check.sh [--rebaseline]
set -euo pipefail
cd "$(dirname "$0")"
# The repo root's tsc: the adapter has no node_modules of its own in the workspace checkout.
TSC=../../../node_modules/.bin/tsc
IGNORE='TS(2709|2347|2503|2694|2591|2315|2578)'
filter() { grep -E 'error TS' | grep -Ev "$IGNORE" | grep -v '^\.\./\.\./\.\./packages/client/' | sort -u; }

if [[ "${1:-}" == "--rebaseline" || ! -f .baseline.txt ]]; then
  sed -e 's#"\.\./src/index\.ts"#"../../../packages/client/src/index.ts"#' \
      -e 's#"\.\./src/daemon-client\.ts"#"../../../packages/client/src/daemon-client.ts"#' \
      -e 's#"\.\./src/transport-types\.ts"#"../../../packages/client/src/daemon-client-transport-types.ts"#' \
      -e 's#"\.\./src/websocket-transport\.ts"#"../../../packages/client/src/daemon-client-websocket-transport.ts"#' \
      -e 's#"\.\./src/hosts\.ts"#"../../../packages/client/src/hosts.ts"#' \
      -e 's#src/runtime/frame-codecs\.rust\.ts#src/runtime/frame-codecs.ts#' \
      tsconfig.json > tsconfig.baseline.json
  ($TSC -p tsconfig.baseline.json || true) | filter > .baseline.txt
  rm -f tsconfig.baseline.json
fi
($TSC -p tsconfig.json || true) | filter > .current.txt
# Compare by location and code: the message text names types, which differ
# between the two clients even when the app code is equally (in)valid.
key() { sed -E 's/(error TS[0-9]+):.*/\1/' "$1" | sort -u; }
comm -13 <(key .baseline.txt) <(key .current.txt) | grep -v '^\.\./src/' > .new-keys.txt || true
grep -F -f .new-keys.txt .current.txt || true
rm -f .new-keys.txt
