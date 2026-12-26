#!/bin/sh
# Builds that update from a server on this computer, to test updating end to end (1.18.0). They
# have a key, an address and a certificate of the test's own (`--features update-test`), say
# 更新测试版 in 关于 and in the update window, and are never given to anybody: check-build.sh and
# update-sign.sh refuse them. Everything is made in a folder below /tmp; nothing here touches the
# owner's keychain, the real key, or the outputs of release.sh.
#
#   scripts/update-test.sh prepare <dir>              certificates, a test key in a keychain file
#       (again, in a new folder, after a change to tools/update-signer: only the program that made
#        the test key may read it. The packages have to be built again then.)
#   scripts/update-test.sh mac <dir> <version>        an app and its packages in <dir>/site/v<version>
#   scripts/update-test.sh windows <dir> <version>    an installer, there too (brew: nsis, mingw-w64)
#   scripts/update-test.sh sign <dir> <version> [mac-arm64|windows-x64]
#   scripts/update-test.sh serve <dir>                https://localhost:$PORT, like GitHub
#
# The Mac build is an app of its own (DBCubby-UPDATE-TEST, dev.dbcubby.updatetest): it has its own
# data folder and keychain item. It may be updated in <dir>/Applications. The Windows build keeps
# the real name, to be installed over older versions: only for a virtual machine.
set -eu
PORT=${PORT:-38443}
cd "$(dirname "$0")/.."
WHAT=${1:-}
DIR=${2:-}
VERSION=${3:-}
case "$DIR" in
  /tmp/?* | /private/tmp/?*) ;;
  *) sed -n '2,19p' "$0"; exit 1 ;;
esac
mkdir -p "$DIR"
DIR=$(cd "$DIR" && pwd -P)
NAME=DBCubby-UPDATE-TEST

key() { cat "$DIR/test.pub"; }

settings() {
  unset DBCUBBY_OFFICIAL DBCUBBY_UPDATE_CHECK
  DBCUBBY_TEST_KEY=$(key)
  DBCUBBY_TEST_BASE="https://localhost:$PORT/cj-fan-fan/dbcubby"
  DBCUBBY_TEST_CA="$DIR/ca.pem"
  DBCUBBY_TEST_FOLDER="$DIR/Applications"
  export DBCUBBY_TEST_KEY DBCUBBY_TEST_BASE DBCUBBY_TEST_CA DBCUBBY_TEST_FOLDER
}

case "$WHAT" in
  prepare)
    mkdir -p "$DIR/Applications" "$DIR/site"
    cd "$DIR"
    printf '[req]\ndistinguished_name=dn\nx509_extensions=ca\nprompt=no\n[dn]\nCN=DBCubby update test\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n' >ca.cnf
    printf 'subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\n' >leaf.cnf
    {
      openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 60 -config ca.cnf
      openssl req -new -newkey rsa:2048 -nodes -keyout leaf.key -out leaf.csr -subj /CN=localhost -config ca.cnf
      openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out leaf.pem -days 60 -extfile leaf.cnf
    } 2>/dev/null
    rm -f ca.key ca.srl leaf.csr ca.cnf leaf.cnf
    chmod 600 leaf.key
    cd - >/dev/null
    scripts/update-key.sh create --test-keychain "$DIR/test.keychain-db" | grep '^RW' >"$DIR/test.pub"
    echo "$DIR: $(key)"
    ;;
  mac)
    settings
    CONFIG=$(printf '{"version":"%s","productName":"%s","identifier":"dev.dbcubby.updatetest"}' "$VERSION" "$NAME")
    . scripts/hide-paths.sh
    hide_paths aarch64-apple-darwin "$PWD=/dbcubby"
    CARGO_TARGET_DIR="$PWD/src-tauri/target/update-test" npx tauri build --features update-test --bundles app --config "$CONFIG" -- --config "$HIDE"
    sh scripts/mac-packages.sh "$PWD/src-tauri/target/update-test/release/bundle/macos/$NAME.app" "$DIR/site/v$VERSION" "${NAME}_${VERSION}_aarch64" "$NAME $VERSION" "$(git rev-parse HEAD)-test"
    ls -l "$DIR/site/v$VERSION"
    ;;
  windows)
    settings
    UPDATE_TEST_VERSION=$VERSION UPDATE_TEST_OUT="$DIR/site/v$VERSION" sh scripts/windows-package.sh
    ;;
  sign)
    OUT="$DIR/site/v$VERSION"
    [ -f "$OUT/notes.zh.txt" ] || printf '测试用的更新说明 %s\n\n- 第一条\n- 第二条：<b>不是粗体</b>，https://example.com 点不了\n' "$VERSION" >"$OUT/notes.zh.txt"
    [ -f "$OUT/notes.en.txt" ] || printf 'Test release notes %s\n\n- First\n- Second: <b>not bold</b>, https://example.com can’t be clicked\n' "$VERSION" >"$OUT/notes.en.txt"
    set -- --test-keychain "$DIR/test.keychain-db" --test-key "$(key)" "$OUT" ${4:+--test-only "$4"}
    scripts/update-sign.sh "$@"
    ;;
  serve) exec python3 -I scripts/update-test/server.py "$DIR" "$PORT" ;;
  *) sed -n '2,19p' "$0"; exit 1 ;;
esac
