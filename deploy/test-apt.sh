#!/usr/bin/env bash
# The APT half of the one batch test round, in a Debian test container.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v podman >/dev/null || { echo 'podman is required for the APT test container'; exit 1; }
[ -x test/out/stormstar ] || { echo 'run test/build.sh first'; exit 1; }
[ -n "$(find test/out/debs -name '*.deb' -print -quit)" ] || { echo 'no deb test packages'; exit 1; }
mkdir -p tmp
image="localhost/stormstar-apt-test:$(git rev-parse --short HEAD)"
TMPDIR="$PWD/tmp" podman build --format docker -f test/apt.Containerfile -t "$image" .
TMPDIR="$PWD/tmp" podman run --rm --network host "$image" python3 /test
