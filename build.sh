#!/bin/sh
# Build YaJarvis Bluetooth Speakers plugin for Yandex Station Mini 1 (YNDX-0004).
set -eu
cd "$(dirname "$0")"

target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$target_dir" dist
zig cc -target arm-linux-gnueabihf.2.17 -Os -s -Wall -Wextra \
    bridge/mini1_bsa_bridge.c -ldl -lpthread -o "$target_dir/mini1-bsa-bridge"

MINI1_BSA_BRIDGE_PATH="$target_dir/mini1-bsa-bridge" \
    cargo build --release --target aarch64-unknown-linux-musl

stage="$PWD/dist/stage"
rm -rf "$stage"
mkdir -p "$stage"
cp "$target_dir/aarch64-unknown-linux-musl/release/bt-speakers-mini1" "$stage/bt-speakers-mini1"
cp plugin.json icon.svg "$stage/"

rm -f dist/jarvis-plugin-arm64.zip
(cd "$stage" && zip -q "$PWD/../jarvis-plugin-arm64.zip" bt-speakers-mini1 plugin.json icon.svg)
rm -rf "$stage"
ls -lh dist/jarvis-plugin-arm64.zip
