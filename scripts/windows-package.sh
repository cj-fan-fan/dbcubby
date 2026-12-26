#!/bin/sh
# The Windows installer, made on the Mac (docs/windows.md): x86_64-pc-windows-gnu, NSIS, not
# signed, no download mark. The steps of docs/windows.md, written down (1.17.0):
#
#   scripts/windows-package.sh [<commit>]      default: HEAD (commit first: the copy is of a commit)
#
# 1. `git archive` of the commit into a temporary folder (nothing uncommitted goes in);
# 2. `src-tauri/.build-info`: the build line 关于 DBCubby shows ("abc1234 2026-12-18"), worked
#    out here by build.rs's rule, which needs .git and the copy has none;
# 3. `crate-type` only `rlib`: GNU's linker can't export the cdylib (65,535 symbols at most);
# 4. `npm ci`, `npx tauri build --target x86_64-pc-windows-gnu`.
#
# With UPDATE_TEST_VERSION and UPDATE_TEST_OUT set (only by scripts/update-test.sh windows) it
# makes a test build instead: of the files as they are now, with that version, which updates from
# a server on this computer; it goes to that folder with UPDATE-TEST in its name.
#
# With UPDATE_CHECK_VERSION and UPDATE_CHECK_OUT set (only by scripts/update-check-build.sh): the
# commit, with that lower version, to try an update from GitHub; into that folder, with
# UPDATE-CHECK in its name.
#
# Needs `brew install nsis mingw-w64` and `rustup target add x86_64-pc-windows-gnu`. Compiled
# crates are kept in src-tauri/target/win-gnu for the next time. Prints where the installer is.
set -eu
cd "$(dirname "$0")/.."
ROOT=$PWD
REF=${1:-HEAD}
COMMIT=$(git rev-parse --verify "$REF^{commit}")

# build.rs's NOT_APP: changes here don't make another build. Keep the two lists the same
# (src/lib/buildInfo.test.ts compares them).
INFO=$(git log -1 --format='%h %cs' --abbrev=7 "$COMMIT" -- ':(top)' \
  ':(top,exclude)docs' \
  ':(top,exclude)*.md' \
  ':(top,exclude)examples' \
  ':(top,exclude)docker' \
  ':(top,exclude)docker-compose*.yml' \
  ':(top,exclude)scripts' \
  ':(top,exclude)src-tauri/tests')
[ -n "$INFO" ] || { echo "错误：算不出构建号（$COMMIT）" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/dbcubby-win.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
TEST_VERSION=${UPDATE_TEST_VERSION:-}
CHECK_VERSION=${UPDATE_CHECK_VERSION:-}
if [ -n "$TEST_VERSION" ]; then
  git ls-files -z -c -o --exclude-standard | tar --null -T - -cf - | tar -x -C "$WORK"
  INFO="$INFO UPDATE-TEST"
else
  git archive "$COMMIT" | tar -x -C "$WORK"
fi
printf '%s\n' "$INFO" > "$WORK/src-tauri/.build-info"
sed -i '' 's/^crate-type = .*/crate-type = ["rlib"]/' "$WORK/src-tauri/Cargo.toml"
grep -q '^crate-type = \["rlib"\]$' "$WORK/src-tauri/Cargo.toml" || { echo "错误：没改成 crate-type" >&2; exit 1; }

set -- --target x86_64-pc-windows-gnu
# Only the installer to publish is the official build (2.0.0, src-tauri/src/update/kind.rs); the
# two for trying updates are not, whatever this terminal has set. DBCUBBY_UPDATE_CHECK stays only
# for the one scripts/update-check-build.sh asks for: set with the others, the build stops.
unset DBCUBBY_OFFICIAL
[ -n "$CHECK_VERSION" ] || unset DBCUBBY_UPDATE_CHECK
if [ -z "$TEST_VERSION" ] && [ -z "$CHECK_VERSION" ]; then
  DBCUBBY_OFFICIAL=1
  export DBCUBBY_OFFICIAL
fi
if [ -n "$TEST_VERSION" ]; then
  set -- "$@" --features update-test --config "{\"version\":\"$TEST_VERSION\"}"
  export CARGO_TARGET_DIR="$ROOT/src-tauri/target/win-gnu-test"
elif [ -n "$CHECK_VERSION" ]; then
  set -- "$@" --config "{\"version\":\"$CHECK_VERSION\"}"
  export CARGO_TARGET_DIR="$UPDATE_CHECK_OUT/build"
else
  export CARGO_TARGET_DIR="$ROOT/src-tauri/target/win-gnu"
fi
. "$ROOT/scripts/hide-paths.sh"
hide_paths x86_64-pc-windows-gnu "$ROOT=/dbcubby" "$WORK=/dbcubby"
# The installer to publish: the license texts it carries (2.0.0, 开源组件) are made from the lock
# files of that commit as they are.
(cd "$WORK" && npm ci --no-audit --no-fund --prefer-offline >/dev/null \
  && { [ -z "${DBCUBBY_OFFICIAL:-}" ] || node scripts/third-party-notices.mjs --check; } \
  && npx tauri build "$@" -- --config "$HIDE")

# What hooks.nsh relies on in Tauri's own script. Not there any more after an update of Tauri:
# look at hooks.nsh again (docs/windows.md) and at an update in a virtual machine.
NSI="$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/nsis/x64/installer.nsi"
python3 -I - "$NSI" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8-sig").read()
pages = "".join(open(p, encoding="utf-8-sig").read() for p in __import__("glob").glob(sys.argv[1].rsplit("/", 1)[0] + "/**/*.nsh", recursive=True))
# NSIS doesn't mind tabs, more spaces or small letters in front of a third file.
files = len(re.findall(r"(?im)^[ \t]*File[ \t]", text))
if files != 2:
    sys.exit(f"错误：安装脚本里应该只有主程序和 WebView2Loader.dll 两个文件，现在是 {files} 个；hooks.nsh 要一起换")
def order(*parts):
    at = 0
    for p in parts:
        at = text.find(p, at)
        if at < 0:
            sys.exit(f"错误：Tauri 的安装脚本里找不到（或者顺序变了）：{p!r}\n见 src-tauri/windows/hooks.nsh 和 docs/windows.md")
        at += len(p)
order(r"Win\RestartManager.nsh", "hooks.nsh", "Var PassiveMode", "Var UpdateMode", "!insertmacro MUI_PAGE_WELCOME", "Page custom PageReinstall PageLeaveReinstall",
      "!insertmacro MUI_PAGE_DIRECTORY", "!insertmacro MUI_PAGE_INSTFILES", "!insertmacro NSIS_HOOK_PREFINISHPAGE", "!insertmacro MUI_PAGE_FINISH",
      "!define MUI_PAGE_CUSTOMFUNCTION_SHOW un.ConfirmShow", "!insertmacro MUI_UNPAGE_CONFIRM", "Function .onInit", "Section Install",
      "SetOutPath $INSTDIR", "!insertmacro NSIS_HOOK_PREINSTALL", '!insertmacro CheckIfAppIsRunning "$INSTDIR\\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"',
      'File "${MAINBINARYSRCPATH}"', '"/oname=WebView2Loader.dll"', "WriteUninstaller", "!insertmacro NSIS_HOOK_POSTINSTALL",
      "Function .onInstSuccess", '"/R"', "RunAsUser", "Section Uninstall", "!insertmacro NSIS_HOOK_PREUNINSTALL", "!insertmacro NSIS_HOOK_POSTUNINSTALL")
both = text + pages
for p in (r"\$\{If\} \$UpdateMode = 1\s+Goto reinst_done", r"\$\{If\} \$PassiveMode = 1\s+Call PageLeaveReinstall", r"Var DeleteAppDataCheckbox\b", r"Function SkipIfPassive\s+\$\{IfThen\} \$PassiveMode = 1",
          r"!insertmacro RestartManager_StartSession \$RestartManagerSession\s+\$\{If\} \$RestartManagerSession != \"\""):
    if not re.search(p, both):
        sys.exit(f"错误：Tauri 的安装脚本里找不到 {p}\n见 src-tauri/windows/hooks.nsh 和 docs/windows.md")
PY

VERSION=$(node -p "require('$WORK/src-tauri/tauri.conf.json').version")
VERSION=${TEST_VERSION:-${CHECK_VERSION:-$VERSION}}
NAME=$(node -p "require('$WORK/src-tauri/tauri.conf.json').productName")
SETUP="$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/bundle/nsis/${NAME}_${VERSION}_x64-setup.exe"
[ -f "$SETUP" ] || { echo "错误：没有找到 $SETUP" >&2; exit 1; }
# The program inside the installer can't be read from outside: looked at here, and noted beside the
# installer for scripts/update-sign.sh, with the installer's own hash and the commit (1.18.0).
PROGRAM="$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/db-client.exe"
if [ -n "$CHECK_VERSION" ]; then
  sh scripts/check-build.sh --update-check --version "$VERSION" "$PROGRAM"
  OUT="$UPDATE_CHECK_OUT/$NAME-UPDATE-CHECK_${VERSION}_x64-setup.exe"
  mv "$SETUP" "$OUT"
  echo "$OUT"
  exit
fi
[ -n "$TEST_VERSION" ] || sh scripts/check-build.sh --version "$VERSION" "$PROGRAM"
{
  echo "sha256=$(shasum -a 256 "$SETUP" | cut -d' ' -f1)"
  echo "mark=$(sh scripts/check-build.sh --print "$PROGRAM")"
  echo "commit=$COMMIT${TEST_VERSION:+-test}"
} >"$SETUP.build"
if [ -n "$TEST_VERSION" ]; then
  mkdir -p "$UPDATE_TEST_OUT"
  OUT="$UPDATE_TEST_OUT/$NAME-UPDATE-TEST_${VERSION}_x64-setup.exe"
  mv "$SETUP" "$OUT"
  mv "$SETUP.build" "$OUT.build"
  SETUP=$OUT
fi
echo "build: $INFO ($COMMIT)"
echo "$SETUP"
shasum -a 256 "$SETUP"
