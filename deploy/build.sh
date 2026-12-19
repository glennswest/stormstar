#!/usr/bin/env bash
# The project's build and test: `sc-build deploy/build.sh`. Two independent
# halves at once: lints and unit tests (debug), and the release binary with the
# test container's own program over it.
set -uo pipefail
cd "$(dirname "$0")/.."
deploy/check-stubs.sh || exit 1
log=$(mktemp)
trap 'rm -f "$log"' EXIT
deploy/test-dnf.sh "${STORMSTAR_SUITE:-medium}" >"$log" 2>&1 &
dnf=$!
units=0
{ cargo clippy --locked --all-targets -- -D warnings && cargo test --locked; } || units=$?
suite=0
wait "$dnf" || suite=$?
echo "== release build and dnf suite"
cat "$log"
echo "== lints and unit tests: exit $units; dnf suite: exit $suite"
[ "$units" = 0 ] && [ "$suite" = 0 ]
