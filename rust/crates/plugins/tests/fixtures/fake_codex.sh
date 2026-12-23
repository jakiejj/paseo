#!/bin/sh
# A `codex` that answers the app-server protocol. Tests link to it from a folder of their own: the
# answer to `account/read` is that folder's `account_read` file, and so on. Logs each start.
dir=$(dirname "$0")
echo "$$ $CODEX_HOME $*" >>"$dir/starts.log"
[ -e "$dir/hang" ] && exec sleep 600
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p' | tr / _)
  [ -n "$id" ] || continue
  answer='"result":{}'
  [ -e "$dir/$method" ] && answer=$(cat "$dir/$method")
  echo '{"method":"some/notification","params":{}}'
  echo "{\"id\":$id,$answer}"
done
