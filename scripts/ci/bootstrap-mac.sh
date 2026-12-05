#!/bin/bash
# One-time bootstrap of a Mac whose daemon predates `daemon upgrade`: swap the app bundle with its
# daemon restarted from the new bundle, terminals kept (the pty-holder outlives the daemon). Runs as a
# launchd job (`launchctl submit`), so the restart cannot kill it. There is no trial: after this the
# host uses `paseo daemon upgrade` for every later build.
#
#   bootstrap-mac.sh <commit> <staged "Paseo RS.app">
#
# Rollback on failure: the previous bundle and the database snapshot are restored and the daemon restarts.
set -u
C=$1; NEW=$2
APP="/Applications/Paseo RS.app"
HOMEDIR="$HOME/.paseo-rs"
BACKUP="$HOMEDIR/Paseo RS.app.before-$C"
DB="$HOMEDIR/paseo.db"; DBBACKUP="$HOMEDIR/paseo.db.before-$C"
LOG="$HOMEDIR/deploy.log"
JOB="gui/$(id -u)/sh.paseo.rs.daemon"
SETTINGS="$HOME/Library/Application Support/Paseo RS/desktop-settings.json"
export PATH="/usr/bin:/bin:/usr/sbin:/sbin"
log() { echo "$(date '+%Y-%m-%dT%H:%M:%S%z') [bootstrap $C] $*" >>"$LOG"; }
daemon_pid() { head -1 "$HOMEDIR/daemon.pid" 2>/dev/null | tr -dc 0-9; }
healthy() { curl -fsS --max-time 2 http://127.0.0.1:7767/health >/dev/null 2>&1; }
app_running() { pgrep -x "Paseo RS" >/dev/null; }
setting() { /usr/bin/python3 -I - "$SETTINGS" "$1" <<'PY'
import json, os, sys
p, v = sys.argv[1], sys.argv[2] == "true"
d = json.load(open(p)); d["settings"].setdefault("daemon", {})["keepRunningAfterQuit"] = v
t = p + ".tmp.bootstrap"; open(t, "w").write(json.dumps(d, indent=2) + "\n"); os.replace(t, p)
PY
}
restore() { # the new bundle failed: put the previous one back and restart it
  log "ROLLBACK: $1"
  if [ -d "$BACKUP" ]; then rm -rf "$APP.failed-$C"; [ -d "$APP" ] && mv "$APP" "$APP.failed-$C"; mv "$BACKUP" "$APP"; fi
  if [ -f "$DBBACKUP" ]; then rm -f "$DB-wal" "$DB-shm"; cp "$DBBACKUP" "$DB"; fi
  launchctl kickstart -k "$JOB" >>"$LOG" 2>&1
  for _ in $(seq 60); do healthy && break; sleep 2; done
  /usr/bin/open "$APP"; log "rolled back; health=$(curl -s --max-time 2 http://127.0.0.1:7767/health)"
  exit 1
}
[ -d "$NEW" ] || { log "ABORT: staged bundle missing"; exit 1; }
[ -e "$BACKUP" ] && { log "ABORT: backup already exists"; exit 1; }
log "started; current daemon pid $(daemon_pid)"
setting true
launchctl kickstart -k "$JOB" >>"$LOG" 2>&1   # detach the daemon from the app's quit
for _ in $(seq 60); do healthy && break; sleep 2; done
/usr/bin/osascript -e 'tell application "Paseo RS" to quit' >>"$LOG" 2>&1
for _ in $(seq 60); do app_running || break; sleep 2; done
if app_running; then pkill -TERM -x "Paseo RS"; sleep 10; fi
setting false
healthy || { log "ABORT: daemon not healthy before the swap"; exit 1; }
mv "$APP" "$BACKUP" || { log "ABORT: move failed"; exit 1; }
ditto "$NEW" "$APP.incoming" && mv "$APP.incoming" "$APP" || restore "copying the bundle failed"
rm -f "$DBBACKUP"; sqlite3 "$DB" ".backup '$DBBACKUP'" || restore "database backup failed"
launchctl kickstart -k "$JOB" >>"$LOG" 2>&1
up=0
for _ in $(seq 150); do
  if healthy && "$APP/Contents/Resources/bin/paseo" daemon status >/dev/null 2>&1; then up=1; break; fi
  sleep 2
done
[ $up = 1 ] || restore "the new daemon was not healthy within 5 minutes"
/usr/bin/open "$APP"
log "SUCCESS: $C installed; daemon pid $(daemon_pid); previous bundle at $BACKUP"
