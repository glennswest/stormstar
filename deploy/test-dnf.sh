#!/usr/bin/env bash
# The test container's suite without the container: `deploy/test-dnf.sh medium`.
# dnf installs into a root of its own, as root of a user namespace.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -x test/out/stormstar ] && [ -x test/out/stormdnf ] || test/build.sh
export STORMSTAR_BIN="$PWD/test/out/stormstar" STORMSTAR_RPMS="$PWD/test/out/rpms" STORMDNF_BIN="$PWD/test/out/stormdnf"
if [ "$(id -u)" = 0 ]; then
  python3 test/test.py "${1:-medium}"
else
  unshare --map-root-user --map-auto --mount python3 test/test.py "${1:-medium}"
fi
