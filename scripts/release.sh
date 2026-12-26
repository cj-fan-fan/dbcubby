#!/bin/sh
# Release package for Apple Silicon (aarch64 only, not universal): `npm run release`.
#
#   src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/DBCubby_<version>_aarch64.dmg
#     DBCubby.app
#     Applications            → /Applications (drag the app onto it)
#     第一次打开请看.txt       first open and keychain prompts (docs/install.md has the full steps)
#   …/DBCubby_<version>_aarch64.app.tar.gz    what the app updates itself from (1.18.0)
#   …/DBCubby_<version>_aarch64.app.tar.gz.build   for scripts/update-sign.sh, not given out
#
# Both come from the same .app (scripts/mac-packages.sh). Only from a commit: with changes that
# aren't in one it stops, before building and again after it. Always signed ad hoc, whatever
# certificates this computer has. Needs the public key updates are signed with,
# src-tauri/update-key.pub: src-tauri/build.rs stops without it (docs/release-steps.md).
set -eu
cd "$(dirname "$0")/.."
# Also when run as `sh scripts/release.sh` (npm puts this on PATH itself).
PATH="$PWD/node_modules/.bin:$PATH"

TARGET=aarch64-apple-darwin
NAME=$(node -p "require('./src-tauri/tauri.conf.json').productName")
VERSION=$(node -p "require('./src-tauri/tauri.conf.json').version")
BUNDLE="src-tauri/target/$TARGET/release/bundle"
APP="$BUNDLE/macos/$NAME.app"
DMG_DIR="$BUNDLE/dmg"
DMG="$DMG_DIR/${NAME}_${VERSION}_aarch64.dmg"

# The Windows package is made of the commit (scripts/windows-package.sh): with changes the two
# wouldn't be the same program.
COMMIT=$(git rev-parse --verify 'HEAD^{commit}')
CHANGED=$(git status --porcelain)
if [ -n "$CHANGED" ]; then
  printf '%s\n' "$CHANGED" >&2
  echo "错误：有没提交的改动，不能打正式包。先提交，或者还原。" >&2
  exit 1
fi
# The license texts the program carries (2.0.0, 开源组件) are made from the lock files as they are.
node scripts/third-party-notices.mjs --check

# "-": ad hoc. Without it tauri.sh takes an "Apple Development" certificate when there is one, and
# that has the owner's name or address in it.
APPLE_SIGNING_IDENTITY=-
export APPLE_SIGNING_IDENTITY
# The official build (2.0.0, src-tauri/src/update/kind.rs): with the public key, updating from the
# public repository. Without this a build is self-built: no key, no updates.
DBCUBBY_OFFICIAL=1
export DBCUBBY_OFFICIAL
unset DBCUBBY_UPDATE_CHECK
. scripts/hide-paths.sh
hide_paths "$TARGET" "$PWD=/dbcubby"
sh scripts/tauri.sh build --target "$TARGET" --bundles app -- --config "$HIDE"

archs=$(lipo -archs "$APP/Contents/MacOS/db-client")
if [ "$archs" != arm64 ]; then
  echo "错误：可执行文件的架构是 “$archs”，应该只有 arm64。" >&2
  exit 1
fi
# The build that updates from the public repository, with our key; not a test build (1.18.0).
sh scripts/check-build.sh --version "$VERSION" "$APP/Contents/MacOS/db-client"
sh scripts/mac-packages.sh "$PWD/$APP" "$PWD/$DMG_DIR" "${NAME}_${VERSION}_aarch64" "$NAME $VERSION" "$COMMIT"

kib() { du -sk "$1" | cut -f1; }
echo
echo "提交    $COMMIT"
echo "架构    $archs"
echo ".app    $(kib "$APP") KiB  $PWD/$APP"
echo ".dmg    $(kib "$DMG") KiB  $PWD/$DMG"
echo "更新包  $(kib "${DMG%.dmg}.app.tar.gz") KiB  $PWD/${DMG%.dmg}.app.tar.gz"
