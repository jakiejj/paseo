#!/usr/bin/env bash
# Install the RS CI timer on this host. The PATH each timer runs with is taken from the tools
# this shell finds (npm, cargo, node) at install time, so no version is written by hand.
#
#   scripts/ci/install.sh m2      launchd agent and iOS signer (macOS)
#   scripts/ci/install.sh m1      daemon CI and separate iOS launchd agents (macOS)
#   scripts/ci/install.sh bakery  systemd user timer paseo-rs-ci.timer (Linux)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROLE=${1:?m2 | bakery}
# Directories of the tools the loop needs, deduplicated, in the order the shell finds them.
tool_path() {
  local d out=""
  for t in npm node cargo git jj; do
    d=$(command -v "$t" 2>/dev/null) || continue
    # Only absolute paths: a bare name (a builtin) would put the current directory on PATH.
    case "$d" in /*) d=$(dirname "$d") ;; *) continue ;; esac
    case ":$out:" in *":$d:"*) ;; *) out="${out:+$out:}$d" ;; esac
  done
  # Tool managers' directories are not on a non-login shell's PATH: add the newest nvm node and cargo.
  for extra in "$(ls -d "$HOME"/.nvm/versions/node/*/bin 2>/dev/null | sort -V | tail -1)" "$HOME/.cargo/bin"; do
    [ -n "$extra" ] && [ -d "$extra" ] || continue
    case ":$out:" in *":$extra:"*) ;; *) out="${out:+$out:}$extra" ;; esac
  done
  echo "$out:$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin"
}
install -m 755 "$HERE/../rs-ci.sh" "$HOME/.local/bin/rs-ci.sh"
if [ "$ROLE" = m1 ] || [ "$ROLE" = m2 ]; then
  install -m 755 "$HERE/../../rust/scripts/paseo-rs-deploy-mac" "$HOME/.local/bin/paseo-rs-deploy-mac"
fi
P=$(tool_path)
case $ROLE in
  m2)
    mkdir -p "$HOME/.ios-xfer" "$HOME/.local/libexec/paseo-rs"
    install -m 755 "$HERE/rs-ios-sign.sh" "$HOME/.local/bin/paseo-rs-ios-sign-m2"
    install -m 755 "$HERE/sign-install.sh" "$HOME/.ios-xfer/sign-install.sh"
    install -m 644 "$HERE/find-ios-profile.py" "$HOME/.local/libexec/paseo-rs/find-ios-profile.py"
    PLIST="$HOME/Library/LaunchAgents/sh.paseo.rs.ci-m2.plist"
    sed -e "s#__HOME__#$HOME#g" -e "s#<key>PATH</key><string>[^<]*</string>#<key>PATH</key><string>$P</string>#" \
      "$HERE/sh.paseo.rs.ci-m2.plist" > "$PLIST"
    plutil -lint "$PLIST" >/dev/null
    launchctl bootout "gui/$(id -u)/sh.paseo.rs.ci-m2" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    # Daily check that renews iFirst's installed slot profiles only when under 48 hours remain.
    # LaunchAgents run in the Aqua session, whose login keychain Xcode signing needs.
    PROFILE_PLIST="$HOME/Library/LaunchAgents/sh.paseo.rs.ios-profile-m2.plist"
    mkdir -p "$HOME/.paseo-rs/ci"
    sed -e "s#__HOME__#$HOME#g" "$HERE/sh.paseo.rs.ios-profile-m2.plist" > "$PROFILE_PLIST"
    plutil -lint "$PROFILE_PLIST" >/dev/null
    launchctl bootout "gui/$(id -u)/sh.paseo.rs.ios-profile-m2" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PROFILE_PLIST"
    echo "m2: launchd sh.paseo.rs.ci-m2 installed with PATH $P; daily sh.paseo.rs.ios-profile-m2 installed" ;;
  m1)
    PLIST="$HOME/Library/LaunchAgents/sh.paseo.rs.ci-m1.plist"
    IOS_PLIST="$HOME/Library/LaunchAgents/sh.paseo.rs.ci-m1-ios.plist"
    REPO=$(cd "$HERE/../.." && pwd)
    STATE="$HOME/.paseo-rs/ci"
    mkdir -p "$HOME/.ios-xfer" "$HOME/.local/libexec/paseo-rs"
    install -m 755 "$HERE/rs-ios-sign.sh" "$HOME/.local/bin/paseo-rs-ios-sign"
    install -m 755 "$HERE/sign-install.sh" "$HOME/.ios-xfer/sign-install.sh"
    install -m 644 "$HERE/find-ios-profile.py" "$HOME/.local/libexec/paseo-rs/find-ios-profile.py"
    if [[ ${RS_CI_IOS_MODE+x} ]]; then
      IOS_MODE=$RS_CI_IOS_MODE
    elif [[ -f "$IOS_PLIST" ]]; then
      IOS_MODE=$(/usr/bin/python3 -I - "$IOS_PLIST" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as f:
    print(plistlib.load(f).get("EnvironmentVariables", {}).get("RS_CI_IOS_MODE", "ab"))
PY
)
    else
      IOS_MODE=ab
    fi
    [[ "$IOS_MODE" = ab || "$IOS_MODE" = ifirst-a ]] || { echo "invalid RS_CI_IOS_MODE" >&2; exit 2; }
    install -m 755 "$HERE/rs-ios-m1.sh" "$HOME/.local/bin/rs-ios-m1.sh"
    # The M1 role takes the M2's passed bundle over LAN; the template ships disabled.
    /usr/bin/python3 -I - "$HERE/sh.paseo.rs.ci-m1.plist" "$PLIST" "$HOME" "$P" "$REPO" <<'PY'
import plistlib, sys
src, dst, home, path, repo = sys.argv[1:]
d = plistlib.load(open(src, "rb"))
d.pop("Disabled", None)
d["RunAtLoad"] = True
d["ProgramArguments"] = [a.replace("__HOME__", home) for a in d["ProgramArguments"]]
d["StandardOutPath"] = d["StandardErrorPath"] = d["StandardOutPath"].replace("__HOME__", home)
d["EnvironmentVariables"] = {"HOME": home, "PATH": path, "RS_CI_REPO": repo}
plistlib.dump(d, open(dst, "wb"))
PY
    /usr/bin/python3 -I - "$HERE/sh.paseo.rs.ci-m1-ios.plist" "$IOS_PLIST" "$HOME" "$P" "$REPO" "$STATE" "$IOS_MODE" <<'PY'
import plistlib, sys
src, dst, home, path, repo, state, ios_mode = sys.argv[1:]
d = plistlib.load(open(src, "rb"))
replace = {"__HOME__": home, "__REPO__": repo, "__STATE__": state}
d["ProgramArguments"] = [next((s.replace(k, v) for k, v in replace.items() if k in s), s)
                          for s in d["ProgramArguments"]]
d["StandardOutPath"] = d["StandardErrorPath"] = d["StandardOutPath"].replace("__HOME__", home)
d["EnvironmentVariables"] = {"HOME": home, "PATH": path, "RS_CI_REPO": repo, "RS_CI_IOS_MODE": ios_mode}
plistlib.dump(d, open(dst, "wb"))
PY
    plutil -lint "$PLIST" >/dev/null
    plutil -lint "$IOS_PLIST" >/dev/null
    launchctl bootout "gui/$(id -u)/sh.paseo.rs.ci-m1-ios" 2>/dev/null || true
    launchctl bootout "gui/$(id -u)/sh.paseo.rs.ci-m1" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$IOS_PLIST"
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    echo "m1: launchd sh.paseo.rs.ci-m1 and sh.paseo.rs.ci-m1-ios installed with PATH $P" ;;
  bakery)
    install -m 755 "$HERE/../../rust/scripts/paseo-rs-deploy-linux" "$HOME/.local/bin/paseo-rs-deploy"
    UNIT="$HOME/.config/systemd/user"
    mkdir -p "$UNIT/paseo-rs-ci.service.d"
    install -m 644 "$HERE/paseo-rs-ci.timer" "$UNIT/paseo-rs-ci.timer"
    install -m 644 "$HERE/paseo-rs-ci.service" "$UNIT/paseo-rs-ci.service"
    printf '[Service]\nEnvironment=PATH=%s\n' "$P" > "$UNIT/paseo-rs-ci.service.d/path.conf"
    install -m 755 "$HERE/../upstream-watch.sh" "$HOME/.local/bin/upstream-watch.sh"
    for unit in paseo-upstream-watch paseo-upstream-daily; do
      mkdir -p "$UNIT/$unit.service.d"
      install -m 644 "$HERE/$unit.timer" "$HERE/$unit.service" "$UNIT/"
      cp "$UNIT/paseo-rs-ci.service.d/path.conf" "$UNIT/$unit.service.d/path.conf"
    done
    systemctl --user daemon-reload
    systemctl --user enable --now paseo-rs-ci.timer paseo-upstream-watch.timer paseo-upstream-daily.timer
    echo "bakery: paseo-rs-ci and paseo-upstream timers installed with PATH $P" ;;
  *) echo "unknown role $ROLE" >&2; exit 2 ;;
esac
