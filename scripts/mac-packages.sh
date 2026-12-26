#!/bin/sh
# Both packages of one .app (1.18.0): the dmg people download and the .app.tar.gz the app updates
# itself from, made from the same folder and then compared file by file. An app signed with a
# certificate is refused: whose it is would go out with it.
#
#   scripts/mac-packages.sh <…/Name.app> <output folder> <file name without ending> <volume name> <commit>
#
# Beside them it leaves <…>.app.tar.gz.build for scripts/update-sign.sh: the hashes of both, what
# the program says about itself, and the commit, which has to be the Windows package's too. It isn't
# written, and the packages go, when the folder isn't that commit any more by then.
#
# The dmg is made with plain hdiutil from a staging folder. Tauri's own dmg target is not used:
# it cannot add the text file, and it lays out the window through Finder AppleScript, which
# asks for Automation permission.
set -eu
APP=$1
OUT=$2
FILE=$3
VOLUME=$4
COMMIT=$5
cd "$(dirname "$0")/.."

codesign --verify --deep --strict "$APP"
mkdir -p "$OUT"
DMG="$OUT/$FILE.dmg"
TAR="$OUT/$FILE.app.tar.gz"
rm -f "$DMG" "$TAR" "$TAR.build"

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/db-client-dmg.XXXXXX")
trap 'rm -rf "$STAGE" "$STAGE.dmg"' EXIT
ditto "$APP" "$STAGE/$(basename "$APP")"
ln -s /Applications "$STAGE/Applications"
cp "scripts/dmg/第一次打开请看.txt" "$STAGE/"
# ULFO: lzfse-compressed, read-only (macOS 10.11+; the app needs 12+). `create` can leave
# unused space in the compressed image (1.6.0: about 1 MiB that no chunk refers to); a
# `convert` of it writes only the chunks, same contents.
hdiutil create -quiet -volname "$VOLUME" -srcfolder "$STAGE" -fs HFS+ -format ULFO "$STAGE.dmg"
hdiutil convert -quiet "$STAGE.dmg" -format ULFO -o "$DMG"
hdiutil verify -quiet "$DMG"

# Without the name of the account it was made in, and without macOS's extra files.
COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata --uid 0 --gid 0 --uname "" --gname "" \
  -C "$(dirname "$APP")" -cf - "$(basename "$APP")" | gzip -9n >"$TAR"

cargo build --quiet --release --locked --manifest-path tools/update-signer/Cargo.toml --target-dir tools/update-signer/target
if ! tools/update-signer/target/release/update-signer same-app "$TAR" "$DMG"; then
  rm -f "$DMG" "$TAR"
  exit 1
fi
# Minutes have passed since release.sh looked: a file changed meanwhile may be in the packages and
# isn't in the commit they are said to be from. (`…-test`: made of whatever is there.)
case "$COMMIT" in
*-test) ;;
*)
  NOW=$(git rev-parse --verify 'HEAD^{commit}')
  CHANGED=$(git status --porcelain)
  if [ "$NOW" != "$COMMIT" ] || [ -n "$CHANGED" ]; then
    rm -f "$DMG" "$TAR"
    [ -z "$CHANGED" ] || printf '%s\n' "$CHANGED" >&2
    [ "$NOW" = "$COMMIT" ] || echo "开始时是提交 $COMMIT，现在是 $NOW" >&2
    echo "错误：打包的时候代码变了，打出来的包说不清是从哪个提交来的，已经删掉。不要动这个文件夹，重新打一次。" >&2
    exit 1
  fi
  ;;
esac
{
  echo "sha256=$(shasum -a 256 "$TAR" | cut -d' ' -f1)"
  echo "dmg-sha256=$(shasum -a 256 "$DMG" | cut -d' ' -f1)"
  echo "mark=$(sh scripts/check-build.sh --print "$APP/Contents/MacOS/db-client")"
  echo "commit=$COMMIT"
} >"$TAR.build"
