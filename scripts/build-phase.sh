#!/usr/bin/env bash
# These steps must populate the developer's own checkout.
set -eu
if [[ -x "$HOME/.local/bin/paseo-build" ]]; then
  exec "$HOME/.local/bin/paseo-build" exec -- "$@"
fi
exec "$@"
