#!/bin/sh
# 1.17.0 → 1.16.0 with the real 1.16.0 app (macOS): a MySQL restore killed at each step of its
# swap, then 1.16.0 opened on that data folder, then 1.17.0 again
# (src-tauri/tests/downgrade_1_16.rs). MariaDB and MySQL 5.7 swap in two steps; 1.16.0 must
# leave the user's table alone (it doesn't see the swap's records), and 1.17.0 puts the table
# back or finishes the restore (killed right after the second rename: it keeps the old table and
# says so; the test then drops it as the owner would). MySQL 8.0 (one RENAME) once, as before; and one control case
# with the records where 1.16.0 reads them, which shows it dropping the user's table then.
#
# Usage: scripts/downgrade-1.16.0.sh [dmg]   (default ~/Downloads/DBCubby_1.16.0_aarch64.dmg)
# Needs TEST_MARIADB_URL, TEST_MYSQL57_URL, TEST_MYSQL_ROOT_URL (root URLs; each case makes a
# database v117_dg_… and a user v117dg_… without a password, and drops them).
# DBC_DG_CASES="VAR:step[:control] …" picks the cases.
#
# The dmg itself is only copied: the copy is mounted read-only, the app copied out of it into a
# temporary directory and run from there, each case with its own temporary home (HOME and
# CFFIXED_USER_HOME: its own data folder, preferences, no login keychain). It is started the way
# 1.16.0 starts itself for an agent (`open -g -j … --args --agent-background`: no window, not
# brought forward), and quit with SIGTERM once its start-up cleanup (60 s after start) is done.
set -eu
DMG=${1:-$HOME/Downloads/DBCubby_1.16.0_aarch64.dmg}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
CASES=${DBC_DG_CASES:-"TEST_MARIADB_URL:locked TEST_MARIADB_URL:two_steps_recorded TEST_MARIADB_URL:first_renamed TEST_MARIADB_URL:renamed TEST_MARIADB_URL:old_dropped TEST_MYSQL57_URL:locked TEST_MYSQL57_URL:two_steps_recorded TEST_MYSQL57_URL:first_renamed TEST_MYSQL57_URL:renamed TEST_MYSQL57_URL:old_dropped TEST_MYSQL_ROOT_URL:renamed TEST_MARIADB_URL:first_renamed:control"}
REAL="$HOME/Library/Application Support/dev.dbclient.desktop/connections.json"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

WORK=$(mktemp -d -t dbc-downgrade)
WORK=$(cd "$WORK" && pwd -P)
APP="$WORK/DBCubby.app"
BIN="$APP/Contents/MacOS/db-client"
PID=
finish() {
  if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then kill -TERM "$PID" 2>/dev/null || true; sleep 2; kill -KILL "$PID" 2>/dev/null || true; fi
  [ -d "$WORK/mnt" ] && hdiutil detach "$WORK/mnt" >/dev/null 2>&1 || true
  [ -d "$APP" ] && "$LSREGISTER" -u "$APP" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap finish EXIT INT TERM

before=$(shasum "$REAL" 2>/dev/null | cut -d' ' -f1 || echo none)

# The copy is mounted, not the dmg (mounting can write attributes to the image file).
cp "$DMG" "$WORK/x.dmg"
mkdir "$WORK/mnt"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$WORK/mnt" "$WORK/x.dmg" >/dev/null
ditto "$WORK/mnt/DBCubby.app" "$APP"
hdiutil detach "$WORK/mnt" >/dev/null
rmdir "$WORK/mnt"
rm "$WORK/x.dmg"
version=$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "$APP/Contents/Info.plist")
[ "$version" = 1.16.0 ] || { echo "not 1.16.0: $version" >&2; exit 1; }
if xattr -r "$APP" | grep -q com.apple.quarantine; then echo "the copy is quarantined" >&2; exit 1; fi
echo "1.16.0 app copied out of the dmg (read-only mount of a copy)"

cd "$ROOT/src-tauri"
cargo test -q --test downgrade_1_16 --no-run 2>/dev/null
t() { cargo test -q --test downgrade_1_16 "$1" -- --ignored --exact --nocapture --test-threads=1 2>&1 | grep -E "^(prepared|TEST_|thread|test result: FAILED)|panicked" || true; }

front_pid() { lsappinfo info -only pid "$(lsappinfo front)" 2>/dev/null | sed -n 's/.*"pid"=\([0-9]*\).*/\1/p'; }

start_app() {
  home=$1
  was=$(lsappinfo front)
  open -g -j -n -a "$APP" --env "HOME=$home" --env "CFFIXED_USER_HOME=$home" --stdout "$home/app.out" --stderr "$home/app.err" --args --agent-background
  PID=
  i=0
  while [ -z "$PID" ] && [ $i -lt 100 ]; do PID=$(pgrep -x -f "$BIN --agent-background" || true); i=$((i + 1)); sleep 0.1; done
  [ -n "$PID" ] || { echo "1.16.0 didn't start" >&2; return 1; }
  # Its own data folder: the app's lock is the one in the temporary home, nothing in the real one.
  lock="$home/Library/Application Support/dev.dbclient.desktop/app.lock"
  i=0
  until lsof -p "$PID" -Fn 2>/dev/null | grep -qxF "n$lock"; do
    i=$((i + 1)); [ $i -lt 100 ] || { echo "1.16.0 doesn't hold $lock" >&2; return 1; }; sleep 0.1
  done
  if lsof -p "$PID" -Fn 2>/dev/null | grep -qF "n$HOME/Library/Application Support/dev.dbclient.desktop/"; then echo "1.16.0 opened the real data folder" >&2; return 1; fi
  if [ "$(front_pid)" = "$PID" ]; then
    echo "  (1.16.0 came forward; putting back the app that was in front)"
    open -a "$(lsappinfo info -only bundlepath "$was" | sed -n 's/.*"=\"\(.*\)\"/\1/p')" || true
  fi
}

stop_app() {
  kill -TERM "$PID"
  i=0
  while kill -0 "$PID" 2>/dev/null && [ $i -lt 100 ]; do i=$((i + 1)); sleep 0.1; done
  if kill -0 "$PID" 2>/dev/null; then echo "  (didn't quit on SIGTERM; killed)"; kill -KILL "$PID"; fi
  PID=
}

n=0
failed=0
for c in $CASES; do
  n=$((n + 1))
  var=${c%%:*}; rest=${c#*:}; at=${rest%%:*}; control=0
  [ "$rest" != "$at" ] && control=1
  home="$WORK/home$n"
  mkdir -p "$home"
  export DBC_DG_HOME="$home" DBC_DG_VAR="$var" DBC_DG_AT="$at" DBC_DG_CONTROL="$control"
  echo "== $n. $var killed at $at$( [ $control = 1 ] && echo ' (control: records where 1.16.0 reads)')"
  t dg_prepare
  [ -f "$home/dg.json" ] && grep -q '"swaps_sha1"' "$home/dg.json" || { echo "  prepare failed"; failed=$((failed + 1)); continue; }
  conn=$(sed -n 's/.*"conn":"\([^"]*\)".*/\1/p' "$home/dg.json")
  left="$home/Library/Application Support/dev.dbclient.desktop/backups/own/$conn.leftovers.json"
  started=$(date +%s)
  start_app "$home"
  # Its cleanup runs 60 s after start; done when the decoy's record is gone.
  while grep -q __dbc_restore_dddddddddd "$left" 2>/dev/null && [ $(($(date +%s) - started)) -lt 180 ]; do sleep 1; done
  sleep 2
  echo "  1.16.0 ran $(($(date +%s) - started)) s (pid $PID)"
  stop_app
  out=$(t dg_verify)
  echo "$out" | sed 's/^/  /'
  echo "$out" | grep -q "panicked\|FAILED" && failed=$((failed + 1))
done

after=$(shasum "$REAL" 2>/dev/null | cut -d' ' -f1 || echo none)
[ "$before" = "$after" ] || { echo "the real connections.json changed" >&2; exit 1; }
echo "real connections.json unchanged ($after)"
[ $failed = 0 ] || { echo "downgrade 1.16.0: $failed of $n failed" >&2; exit 1; }
echo "downgrade 1.16.0: $n cases ok"
