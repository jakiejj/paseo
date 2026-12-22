#!/bin/sh
# Cargo's runner (.cargo/config.toml). An agent's shell puts guarded jj and git
# shims on PATH and points zsh and bash at its own startup files. Tests make
# throwaway repositories and shells, so they need the real ones. Programs started
# with `cargo run` keep the agent's environment, guards included.
case $1 in
*/deps/* | */build/*/out/*) ;;
*) exec "$@" ;;
esac
if [ -n "${PASEO_AGENT_SHIMS-}" ]; then
  path=
  rest=$PATH:
  while [ -n "$rest" ]; do
    dir=${rest%%:*}
    rest=${rest#*:}
    [ "$dir" = "$PASEO_AGENT_SHIMS" ] || path=${path:+$path:}$dir
  done
  PATH=$path
  unset PASEO_AGENT_ID PASEO_AGENT_SHIMS PASEO_GIT_REAL PASEO_JJ_REAL PASEO_JJ_AGENT
fi
case ${ZDOTDIR-} in */.agent-shell) unset ZDOTDIR PASEO_USER_ZDOTDIR ;; esac
case ${BASH_ENV-} in */.agent-shell/*) unset BASH_ENV PASEO_USER_BASH_ENV ;; esac
exec "$@"
