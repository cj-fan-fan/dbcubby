# update-key.sh 和 update-sign.sh 共用的部分（1.18.0）：先核对自己，再编译签名工具
# （tools/update-signer），再运行它。由那两个脚本读进来，不单独运行。
#
# - 签名工具和这几个脚本要是提交过的、没有改动，不是就停下；打印它们最后一次改动的提交号，
#   可以和自己核对过的那一次提交对一下。防的是弄错（改了一半、停在别的分支），防不住已经控制了这台电脑的人。
# - 每次在新的临时文件夹里从头编译，不联网，不带这个终端里的 RUST…、CARGO_…、DYLD_… 变量。
# - 从一开始就不显示键盘输入的内容，到最后先清掉再恢复：密钥备份贴早了、贴多了，也不会显示在屏幕
#   上，不会被终端当成命令记进历史。工具自己也这样做（src/keyboard.rs），这里管的是它运行以前。
# - 这期间 Ctrl+Z、Ctrl+\ 不起作用（工具运行时也一样），要停就按 Ctrl+C。停到后台的话，这时粘贴的
#   就到了命令行里，再回来时终端又会显示键盘输入的内容。
#
# 带 --test-keychain 的是测试：有改动也编，编在 tools/update-signer/target 里（那把测试密钥只有
# 生成它的那个程序能读）。工具这时只打开给它的那个钥匙串文件。

ROOT=$(cd "$(dirname "$0")/.." && pwd -P)
TOOL=$ROOT/tools/update-signer
KEYBOARD=
WORK=

stop() {
  echo "错误：$1" >&2
  exit 1
}

# 只带这几个变量。
clean() {
  env -i HOME="$HOME" PATH="$PATH" TMPDIR="${TMPDIR:-/tmp}" TERM="${TERM:-dumb}" LANG="${LANG:-}" \
    ${CARGO_HOME:+CARGO_HOME="$CARGO_HOME"} ${RUSTUP_HOME:+RUSTUP_HOME="$RUSTUP_HOME"} "$@"
}

tidy() {
  [ -z "$WORK" ] || rm -rf "$WORK"
  if [ -n "$KEYBOARD" ]; then
    # 0.3 秒没有新的字，才算没有了。
    stty -icanon min 0 time 3
    while [ "$(dd bs=1024 count=1 2>/dev/null | wc -c)" -gt 0 ]; do :; done
    stty "$KEYBOARD"
  fi
}

# 没有提交的改动；没有就什么都不打印。
changes() {
  clean git -C "$ROOT" status --porcelain --untracked-files=all -- ':(glob)scripts/update-*.sh' tools/update-signer \
    src-tauri/src/update/verify.rs src-tauri/update-key.pub
}

# 核对自己（正式模式）。
check_self() {
  CHANGED=$(changes) || stop "这里不是完整的 git 工作区，没法核对签名工具是不是核对过的那一份"
  if [ -n "$CHANGED" ]; then
    echo "$CHANGED" >&2
    stop "上面这些文件有没提交的改动，和核对过的不一样，没有运行。先提交，或者还原"
  fi
  echo "签名工具的代码：提交 $(clean git -C "$ROOT" log -1 --format='%h（%cs）' --abbrev=12 -- ':(glob)scripts/update-*.sh' tools/update-signer src-tauri/src/update/verify.rs)，没有改动。请和你核对过的那一次提交对一下。"
}

# 编译到 $1，不联网。依赖只查这台电脑要的：cargo fetch 不带 --target 时要所有平台的（Windows 的也要），
# 只编过本机程序的电脑上没有那些，会被当成缺依赖。取不到本机是什么平台时照旧查全部。
build() {
  command -v cargo >/dev/null || PATH="$PATH:$HOME/.cargo/bin"
  command -v cargo >/dev/null || stop "这台电脑上没有 Rust（找不到 cargo）。先照 https://rustup.rs 的说明装好"
  HOST=$(clean rustc -vV 2>/dev/null | sed -n 's/^host: //p')
  FETCH="cargo fetch --locked --manifest-path '$TOOL/Cargo.toml'"
  [ -z "$HOST" ] || FETCH="$FETCH --target $HOST"
  if ! (cd "$TOOL" && clean cargo fetch --quiet --locked --offline ${HOST:+--target "$HOST"}) 2>/dev/null; then
    stop "这台电脑上还没有签名工具要用的依赖。请联网运行一次下面这条，再重新来：
  $FETCH
下载的内容会和 Cargo.lock 里写的核对；签名工具自己始终不联网"
  fi
  (cd "$TOOL" && clean cargo build --quiet --release --locked --offline --target-dir "$1") || stop "签名工具没有编出来"
  [ -x "$1/release/update-signer" ] || stop "没有找到编出来的签名工具（~/.cargo/config.toml 里改过输出的位置？）"
}

update_tool() {
  trap tidy EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 131' QUIT
  trap 'exit 143' TERM
  if [ -t 0 ]; then
    KEYBOARD=$(stty -g)
    stty -echo susp undef dsusp undef quit undef status undef
  fi
  for a in "$@"; do
    if [ "$a" = --test-keychain ]; then
      build "$TOOL/target"
      clean "$TOOL/target/release/update-signer" "$@"
      return
    fi
  done
  check_self
  echo "正在编译签名工具。出现提示以前，请先不要输入或粘贴…"
  WORK=$(mktemp -d "${TMPDIR:-/tmp}/dbcubby-signer.XXXXXX")
  build "$WORK"
  clean "$WORK/release/update-signer" "$@"
}
