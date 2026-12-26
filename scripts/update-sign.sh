#!/bin/sh
# 给一版更新签名（1.18.0）。发布的人在自己的“终端”里运行，步骤见 docs/release-steps.md。不联网；
# 新电脑上第一次要先联网下载签名工具的依赖，到时会写明运行哪一条命令。
#
#   scripts/update-sign.sh <文件夹>          核对、签名、写出 latest.json、.minisig、SHA256SUMS.txt
#   scripts/update-sign.sh verify <文件夹>   核对签好的，或者上传以后重新下载的一套文件
#
# 文件夹里要有：DBCubby_<版本>_aarch64.app.tar.gz、DBCubby_<版本>_aarch64.dmg、
# DBCubby_<版本>_x64-setup.exe，前后两个的 .build（打包脚本写的），notes.zh.txt、notes.en.txt（更新说明）。
set -eu
. "$(dirname "$0")/update-tool.sh"
[ "${1:-}" = verify ] || set -- sign "$@"
update_tool "$@"
