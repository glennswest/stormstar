#!/usr/bin/env bash
# The static aarch64 binary, cross-built on x86_64 with cargo-zigbuild.
set -euo pipefail
cd "$(dirname "$0")/.."
target=aarch64-unknown-linux-musl
rustup target list --installed | grep -qx "$target" || rustup target add "$target"
cargo zigbuild --release --locked --target "$target" --bin stormstar
binary="${CARGO_TARGET_DIR:-target}/$target/release/stormstar"
# ELF e_machine, bytes 18-19: 0xb7 is AArch64.
[ "$(od -An -tx1 -j18 -N2 "$binary" | tr -d ' ')" = b700 ] || { echo "$binary is not an aarch64 ELF"; exit 1; }
if readelf -l "$binary" | grep -q INTERP; then echo "$binary is not static"; exit 1; fi
ls -l "$binary"
