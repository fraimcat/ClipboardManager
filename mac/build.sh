#!/bin/sh
# Собирает target/ClipboardManager.app для процессора этого Mac, с --universal — для Apple Silicon и Intel сразу.
# Нужен Rust: https://rustup.rs
set -eu
cd "$(dirname "$0")/.."
if [ "${1:-}" = --universal ]; then
  cargo build --release --locked --target aarch64-apple-darwin --target x86_64-apple-darwin
  mkdir -p target/release
  lipo -create target/aarch64-apple-darwin/release/clipboard-manager target/x86_64-apple-darwin/release/clipboard-manager -output target/release/clipboard-manager
else
  cargo build --release --locked
fi

app=target/ClipboardManager.app/Contents
icons=target/icon.iconset
rm -rf target/ClipboardManager.app
mkdir -p "$app/MacOS" "$app/Resources" "$icons"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/icon.png --out "$icons/icon_${s}x$s.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) assets/icon.png --out "$icons/icon_${s}x$s@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$app/Resources/icon.icns"
cp mac/Info.plist "$app/Info.plist"
cp target/release/clipboard-manager "$app/MacOS/ClipboardManager"
codesign --force -s - target/ClipboardManager.app
echo "Готово: target/ClipboardManager.app"
