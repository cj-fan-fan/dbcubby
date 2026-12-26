#!/bin/sh
# A package with a lower version number and everything else as the official one has it — the
# public key, the address on GitHub — to try a real update from the real repository once, after a
# version was uploaded (1.18.0; docs/release-steps.md). Not for anybody else: it is the newer
# code with an older number on it.
#
#   scripts/update-check-build.sh mac <version>       …/DBCubby-UPDATE-CHECK_<version>_aarch64.zip
#   scripts/update-check-build.sh windows <version>   …/DBCubby-UPDATE-CHECK_<version>_x64-setup.exe
#
# Both in src-tauri/target/update-check, never where release.sh and windows-package.sh put theirs.
# The program says UPDATE-CHECK about itself (src-tauri/build.rs), so check-build.sh and the
# signing tool refuse it under any name; the signing tool also stops at a file with that name.
# Only from a commit, and only with the public key.
set -eu
WHAT=${1:-}
VERSION=${2:-}
cd "$(dirname "$0")/.."
PATH="$PWD/node_modules/.bin:$PATH"
OUT="$PWD/src-tauri/target/update-check"
case "$WHAT" in mac | windows) ;; *) sed -n '2,15p' "$0"; exit 1 ;; esac

stop() {
  echo "错误：$1" >&2
  exit 1
}
NOW=$(node -p "require('./src-tauri/tauri.conf.json').version")
printf '%s\n' "$VERSION" | grep -qE '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' || stop "版本号要写成 1.17.99 这样"
[ "$VERSION" != "$NOW" ] && [ "$(printf '%s\n%s\n' "$VERSION" "$NOW" | sort -V | head -n 1)" = "$VERSION" ] || stop "版本号要比现在的 $NOW 低，不然不会提示更新"
[ -s src-tauri/update-key.pub ] || stop "没有 src-tauri/update-key.pub（更新用的公钥），见 docs/release-steps.md"
CHANGED=$(git status --porcelain)
[ -z "$CHANGED" ] || stop "有没提交的改动。先提交，或者还原：
$CHANGED"

DBCUBBY_UPDATE_CHECK=1
export DBCUBBY_UPDATE_CHECK
unset DBCUBBY_OFFICIAL
mkdir -p "$OUT"
if [ "$WHAT" = windows ]; then
  UPDATE_CHECK_VERSION=$VERSION UPDATE_CHECK_OUT=$OUT sh scripts/windows-package.sh
  exit
fi
APPLE_SIGNING_IDENTITY=-
export APPLE_SIGNING_IDENTITY
. scripts/hide-paths.sh
hide_paths aarch64-apple-darwin "$PWD=/dbcubby"
CARGO_TARGET_DIR="$OUT/build" sh scripts/tauri.sh build --target aarch64-apple-darwin --bundles app --config "{\"version\":\"$VERSION\"}" -- --config "$HIDE"
APP="$OUT/build/aarch64-apple-darwin/release/bundle/macos/DBCubby.app"
sh scripts/check-build.sh --update-check --version "$VERSION" "$APP/Contents/MacOS/db-client"
ZIP="$OUT/DBCubby-UPDATE-CHECK_${VERSION}_aarch64.zip"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
echo "$ZIP"
