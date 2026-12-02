#!/usr/bin/env bash
# Rich-editor acceptance checks in a disposable headless LibreWolf.
#
# No installed extension, no native host, no operator profile and no desktop:
# this starts the browser the plugin targets against a temporary profile and
# temp HOME, then drives the shipped page-code generators with Marionette.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../../.." && pwd)
bin=${LIBREWOLF_BIN:-$(command -v librewolf || command -v firefox || true)}
if [ -z "${bin:-}" ]; then
  echo "run.sh: neither librewolf nor firefox is on PATH; set LIBREWOLF_BIN" >&2
  exit 2
fi

tmp=$(mktemp -d)
profile=$tmp/profile
mkdir -p "$profile" "$tmp/home" "$tmp/tmp"
# A port nobody else is promised, so a live browser's debugger cannot be touched.
port=${LW_MARIONETTE_PORT:-$((2900 + RANDOM % 90))}
cat > "$profile/user.js" <<EOF
user_pref("marionette.port", $port);
user_pref("marionette.enabled", true);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage", "about:blank");
user_pref("browser.startup.page", 0);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("app.update.auto", false);
user_pref("app.update.enabled", false);
user_pref("extensions.autoDisableScopes", 15);
user_pref("extensions.enabledScopes", 0);
EOF

cleanup() {
  if [ -n "${pid:-}" ] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    for _ in $(seq 1 40); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
    kill -9 "$pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

log=$tmp/browser.log
HOME=$tmp/home XDG_CONFIG_HOME=$tmp/home/.config XDG_CACHE_HOME=$tmp/home/.cache \
XDG_DATA_HOME=$tmp/home/.local/share XDG_STATE_HOME=$tmp/home/.local/state \
MOZ_HEADLESS=1 TMPDIR=$tmp/tmp \
setsid "$bin" --headless --marionette --no-remote --profile "$profile" about:blank \
  >"$log" 2>&1 &
pid=$!

ready=0
for _ in $(seq 1 100); do
  if python3 - "$port" <<'PY' >/dev/null 2>&1
import socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), 0.2)
s.close()
PY
  then
    ready=1
    break
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "run.sh: the browser exited before Marionette was ready:" >&2
    tail -30 "$log" >&2 || true
    exit 3
  fi
  sleep 0.2
done
if [ "$ready" != 1 ]; then
  echo "run.sh: Marionette did not open on 127.0.0.1:$port within 20s:" >&2
  tail -30 "$log" >&2 || true
  exit 3
fi

HOME=$tmp/home XDG_CONFIG_HOME=$tmp/home/.config XDG_CACHE_HOME=$tmp/home/.cache \
XDG_DATA_HOME=$tmp/home/.local/share XDG_STATE_HOME=$tmp/home/.local/state \
TMPDIR=$tmp/tmp LW_MARIONETTE_PORT=$port NODE=${NODE:-node} \
  python3 "$here/harness.py"
