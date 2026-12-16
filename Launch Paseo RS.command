#!/bin/bash
set -euo pipefail

export PATH="$PATH:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin"
cd -- "$(dirname -- "$0")"

if ! command -v npm >/dev/null; then
  echo "Install Node.js and npm to launch the Paseo RS web app." >&2
  exit 1
fi

if [[ -z "${PASEO_RS_BIN:-}" ]] && ! command -v paseo-rs >/dev/null; then
  export PASEO_RS_BIN="/Applications/Paseo RS.app/Contents/Resources/bin/paseo"
  if [[ ! -x "$PASEO_RS_BIN" ]]; then
    echo "Install Paseo RS.app or set PASEO_RS_BIN to the Rust daemon executable." >&2
    exit 1
  fi
fi

run_build() {
  if command -v paseo-build >/dev/null; then
    paseo-build exec -- "$@"
  else
    "$@"
  fi
}

if [[ ! -x node_modules/.bin/expo ]]; then
  run_build npm ci --prefer-offline
  run_build npm run build:app-deps
elif [[ ! -f packages/client/dist/index.js || ! -f packages/highlight/dist/index.js || ! -f packages/plugin/dist/index.js ]]; then
  run_build npm run build:app-deps
fi

exec node scripts/dev-app-rs.mjs --setup
