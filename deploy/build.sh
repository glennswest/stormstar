#!/usr/bin/env bash
# The project's build and test: `sc-build deploy/build.sh`. Three independent
# parts at once, each reported whatever the others do: lints, unit and API
# tests, and the release binary with the test container's own program over it.
set -uo pipefail
cd "$(dirname "$0")/.."
deploy/check-stubs.sh || exit 1
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT
target=${CARGO_TARGET_DIR:-$PWD/target}

# A target directory of its own: cargo locks one per profile.
CARGO_TARGET_DIR="$target/clippy" cargo clippy --locked --all-targets -- -D warnings >"$logs/lints" 2>&1 &
lints=$!
cargo test --locked --no-fail-fast >"$logs/tests" 2>&1 &
tests=$!
deploy/test-dnf.sh "${STORMSTAR_SUITE:-medium}" >"$logs/dnf" 2>&1 &
dnf=$!

failed=0
finish() {
  local code=0
  wait "$2" || code=$?
  echo "== $1"
  cat "$logs/$1"
  echo "== $1: exit $code"
  [ "$code" = 0 ] || failed=1
}
finish lints "$lints"
finish tests "$tests"
finish dnf "$dnf"
exit "$failed"
