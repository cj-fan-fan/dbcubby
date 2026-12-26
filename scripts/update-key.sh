#!/bin/sh
# 更新签名密钥（1.18.0）。发布的人在自己的“终端”里运行，步骤见 docs/release-steps.md。
#
#   scripts/update-key.sh create         生成密钥和口令，存进“登录”钥匙串，只打印公钥
#   scripts/update-key.sh public         再打印一次公钥
#   scripts/update-key.sh copy-backup    把密钥复制到剪贴板，好存进密码管理器；回车或 60 秒后清掉
#   scripts/update-key.sh check-backup   核对密码管理器里的备份能不能用，不改任何东西
#   scripts/update-key.sh restore        从备份恢复到钥匙串
#   scripts/update-key.sh retire         要换密钥时：把钥匙串里旧的那把改名留着
#
# 真正做事的是 tools/update-signer（先在这里编译，见 update-tool.sh）。私钥和口令只在它的内存里：
# 不出现在命令行参数、屏幕、日志和文件里。没有终端就不做。
set -eu
. "$(dirname "$0")/update-tool.sh"
update_tool "$@"
