#!/bin/sh
# The app icon, from the two drawings in assets/ (safe to run again: same input, same files):
#   assets/dbcubby.svg        128 px and up
#   assets/dbcubby-small.svg  64 px and below (fewer details, thicker lines)
# Writes src-tauri/icons/ (icon.icns, icon.ico and the PNGs tauri.conf.json lists) and
# src/assets/dbcubby.png (the empty page and the first-launch question, shown at 56 px).
# The PNGs are drawn from the SVG at each size, not scaled down from one big picture. Uses the
# Tauri CLI (npm install first), macOS's iconutil and python3; no other tool.
set -eu
cd "$(dirname "$0")/.."
TMP=$(mktemp -d -t dbcubby-icons)
trap 'rm -rf "$TMP"' EXIT
node_modules/.bin/tauri icon assets/dbcubby-small.svg -o "$TMP/small" -p 16 -p 24 -p 32 -p 48 -p 64 >/dev/null
node_modules/.bin/tauri icon assets/dbcubby.svg -o "$TMP/big" -p 128 -p 256 -p 512 -p 1024 >/dev/null

# <points>[@2x] → pixels: the drawing follows the pixels, so 32x32@2x (64 px) is the small one.
#
# No 16x16 and 32x32 for non-Retina displays, on purpose. Since macOS 26 the system puts an icon
# on a gray tile when it doesn't take its shape for the standard one; measured on macOS 27.2, it
# does that to every 1x 16 / 32 px picture in an .icns, whatever its margins, corners or storage
# (tried: margins 0-3 px, hard edges, ARGB / il32). Without them it scales the 128 px picture
# down, with no tile. The other sizes are drawn as they are. docs/architecture.md, 「图标」.
SET="$TMP/icon.iconset"
mkdir "$SET"
cp "$TMP/small/32x32.png" "$SET/icon_16x16@2x.png"
cp "$TMP/small/64x64.png" "$SET/icon_32x32@2x.png"
cp "$TMP/big/128x128.png" "$SET/icon_128x128.png"
cp "$TMP/big/256x256.png" "$SET/icon_128x128@2x.png"
cp "$TMP/big/256x256.png" "$SET/icon_256x256.png"
cp "$TMP/big/512x512.png" "$SET/icon_256x256@2x.png"
cp "$TMP/big/512x512.png" "$SET/icon_512x512.png"
cp "$TMP/big/1024x1024.png" "$SET/icon_512x512@2x.png"
iconutil -c icns "$SET" -o src-tauri/icons/icon.icns

# Windows: the same drawings, PNG pictures in one .ico (Windows 10 and later read PNG at every
# size). 32 px first: Tauri takes the first one for the window.
python3 -I - "$TMP" src-tauri/icons/icon.ico <<'PY'
import struct, sys
tmp, out = sys.argv[1:]
sizes = [(32, "small"), (16, "small"), (24, "small"), (48, "small"), (64, "small"), (128, "big"), (256, "big")]
pics = [open(f"{tmp}/{d}/{n}x{n}.png", "rb").read() for n, d in sizes]
at = 6 + 16 * len(pics)
head = struct.pack("<HHH", 0, 1, len(pics))
for (n, _), p in zip(sizes, pics):
    head += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(p), at)
    at += len(p)
open(out, "wb").write(head + b"".join(pics))
PY

cp "$TMP/small/32x32.png" src-tauri/icons/32x32.png
cp "$TMP/big/128x128.png" src-tauri/icons/128x128.png
cp "$TMP/big/256x256.png" "src-tauri/icons/128x128@2x.png"
cp "$TMP/big/512x512.png" src-tauri/icons/icon.png
mkdir -p src/assets
cp "$TMP/big/256x256.png" src/assets/dbcubby.png
ls -l src-tauri/icons src/assets/dbcubby.png
