# Programs without the folders of the computer they were made on (1.18.0): error messages in them
# name source files, and those are below /Users/<account>. Read in by the packaging scripts;
# check-build.sh stops when there is still one.
#
#   hide_paths <target triple> [<folder>=<name>…]
#
# HIDE is what `tauri build` gets after `--`, for rustc: added to what a cargo configuration file
# has for this target (RUSTFLAGS would replace that, and is left out for the same reason: the same
# code gives the same package, whatever this terminal has set). C code (`__FILE__`) gets it by
# CFLAGS_<target>. The last name that fits counts, so the folders given win over $HOME.
hide_paths() {
  unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  TRIPLE=$1
  shift
  RUST=
  C=
  for pair in "$HOME=/home" "${CARGO_HOME:-$HOME/.cargo}=/cargo" "$@"; do
    RUST="$RUST${RUST:+, }\"--remap-path-prefix=$pair\""
    C="$C -ffile-prefix-map=$pair"
  done
  HIDE="target.$TRIPLE.rustflags=[$RUST]"
  export "CFLAGS_$(printf %s "$TRIPLE" | tr - _)=${CFLAGS:-}$C"
}
