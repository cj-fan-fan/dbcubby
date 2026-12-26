#!/bin/sh
# `npm run tauri …` runs the Tauri CLI through this script; arguments pass through unchanged.
#
# Signing for `build` / `bundle` on macOS (docs/development.md "签名与钥匙串"):
#   1. APPLE_SIGNING_IDENTITY set: use it. If this machine's keychain does not have it, fall
#      back to ad-hoc signing with a notice instead of failing.
#   2. Otherwise, the first valid "Apple Development" identity in the keychain, if any.
#   3. Otherwise ad-hoc signing (bundle.macOS.signingIdentity = "-" in tauri.conf.json).
# Nothing machine-specific is written to tauri.conf.json, so every machine can build.
set -e

case "${1:-}" in
  build | bundle)
    if [ "$(uname -s)" = Darwin ]; then
      if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
        if [ "$APPLE_SIGNING_IDENTITY" != "-" ] &&
          ! security find-identity -p codesigning 2>/dev/null | grep -qF -- "$APPLE_SIGNING_IDENTITY"; then
          echo "提示：钥匙串里没有签名身份 \"$APPLE_SIGNING_IDENTITY\"，改用临时（ad-hoc）签名。" >&2
          unset APPLE_SIGNING_IDENTITY
        fi
      else
        # `  1) <SHA-1> "Apple Development: Name (TEAMID)"`. Sign by hash: after a renewal the
        # old and new certificates share the name, which codesign rejects as ambiguous.
        found=$(security find-identity -v -p codesigning 2>/dev/null |
          sed -n 's/^ *[0-9][0-9]*) \([0-9A-F]\{40\}\) "\(Apple Development: .*\)"$/\1 \2/p' | head -n 1)
        if [ -n "$found" ]; then
          echo "签名：使用钥匙串里的 ${found#* }" >&2
          APPLE_SIGNING_IDENTITY=${found%% *}
          export APPLE_SIGNING_IDENTITY
        else
          echo "提示：钥匙串里没有 Apple Development 证书，使用临时（ad-hoc）签名；重新打包后第一次读取钥匙串会再问一次（见 docs/development.md「签名与钥匙串」）。" >&2
        fi
      fi
    fi
    ;;
esac

# Tauri's own dmg target arranges the window through Finder AppleScript, which asks for
# Automation permission; CI=true skips that step. (`npm run release` does not use it.)
case " $* " in
  *dmg*) export CI=true ;;
esac

exec tauri "$@"
