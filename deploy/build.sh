#!/usr/bin/env bash
# The project's build and test: `sc-build deploy/build.sh`. Independent
# parts at once, each reported whatever the others do: lints, unit and API
# tests, the release binary with the test container's own program over it, and
# on x86_64 the aarch64 binary, cross-built as the component's image build does.
set -uo pipefail
cd "$(dirname "$0")/.."
deploy/check-stubs.sh || exit 1
python3 test/test_forge1.py || exit 1
test/build.sh || exit 1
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
deploy/test-apt.sh >"$logs/apt" 2>&1 &
apt=$!
cross=
if [ "$(uname -m)" = x86_64 ]; then
  CARGO_TARGET_DIR="$target/cross" deploy/cross-aarch64.sh >"$logs/aarch64" 2>&1 &
  cross=$!
fi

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
finish apt "$apt"
[ -z "$cross" ] || finish aarch64 "$cross"
exit "$failed"
