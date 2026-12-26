#!/bin/sh
# Whether a finished program may be given to people (1.18.0): it says about itself that it updates
# from the public repository with the key in src-tauri/update-key.pub, and nothing of a test build
# is in it (src-tauri/src/update/config.rs writes that mark into every program). Only the packaging
# scripts make such a program (DBCUBBY_OFFICIAL=1, 2.0.0); any other build says self-built. And no folder of
# the computer it was made on (scripts/hide-paths.sh): the account's name is in those.
#
#   scripts/check-build.sh <program>           stops with an error when it isn't
#   scripts/check-build.sh --print <program>   prints the mark
#   scripts/check-build.sh --update-check <program>   the same check, for a program that is only for
#                                              trying an update (scripts/update-check-build.sh)
#   … --version <x.y.z> <program>              also: the program's version is that one (2.0.0; the
#                                              AI tool's side and the window use the same number)
set -eu
cd "$(dirname "$0")/.."
PRINT=
KIND=official
WANT=
while [ $# -gt 1 ]; do
  case "$1" in
    --print) PRINT=1 ;;
    --update-check) KIND=UPDATE-CHECK ;;
    --version) WANT=$2 && shift ;;
    *) break ;;
  esac
  shift
done
# Of any length, and one that doesn't end counts too. 1: not found; above: grep itself failed.
MARKS=$(LC_ALL=C grep -aoE 'dbcubby-update-build:[ -:<-~]*;?' "$1") || [ $? -eq 1 ]
MARKS=$(printf '%s' "$MARKS" | sort -u)
if [ -n "$PRINT" ]; then
  printf '%s\n' "$MARKS"
  exit
fi
KEY=$(cat src-tauri/update-key.pub 2>/dev/null || true)
[ -n "$KEY" ] || { echo "错误：没有 src-tauri/update-key.pub（更新用的公钥），见 docs/release-steps.md" >&2; exit 1; }
if [ "$MARKS" != "dbcubby-update-build:$KIND key=$KEY from=https://github.com/cj-fan-fan/dbcubby;" ]; then
  echo "错误：$1 不是用正式公钥编的$([ "$KIND" = official ] && echo 正式版 || echo 试更新用的包)。它自己写的是：${MARKS:-（没有标记）}" >&2
  exit 1
fi
if [ -n "$WANT" ]; then
  HAS=$(LC_ALL=C grep -aoE 'dbcubby-version:[0-9A-Za-z.+-]*;' "$1") || [ $? -eq 1 ]
  HAS=$(printf '%s' "$HAS" | sort -u)
  if [ "$HAS" != "dbcubby-version:$WANT;" ]; then
    echo "错误：$1 的版本号不是 ${WANT}。它自己写的是：${HAS:-（没有版本号）}" >&2
    exit 1
  fi
fi
PATHS=$(LC_ALL=C grep -aoE '/Users/[^/[:cntrl:]]+/[A-Za-z0-9_./@+-]*' "$1") || [ $? -eq 1 ]
if [ -n "$PATHS" ]; then
  echo "错误：$1 里有这台电脑上的路径，会把账户名带出去（共 $(printf '%s\n' "$PATHS" | wc -l | tr -d ' ') 处）。见 scripts/hide-paths.sh。前几个：" >&2
  printf '%s\n' "$PATHS" | sort -u | head -n 5 >&2
  exit 1
fi
