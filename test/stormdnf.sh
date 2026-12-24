#!/usr/bin/env bash
# The static stormdnf the suites install with, at one pinned commit:
# `test/stormdnf.sh OUTDIR`.
set -euo pipefail
cd "$(dirname "$0")/.."
STORMDNF=b19a9fd701939457678ba953be2384a39f08fb98
mkdir -p "$1"
out=$(cd "$1" && pwd)
rm -rf tmp/stormdnf
git clone --quiet https://github.com/glennswest/stormdnf.git tmp/stormdnf
git -C tmp/stormdnf checkout --quiet --detach "$STORMDNF"
(cd tmp/stormdnf && CARGO_TARGET_DIR="$PWD/target" deploy/build-static.sh "$PWD/out")
install -m 755 tmp/stormdnf/out/stormdnf "$out/stormdnf"
