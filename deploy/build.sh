#!/usr/bin/env bash
# The project's build and test: `sc-build deploy/build.sh`. The last step is
# the test container's own program, run here in a user namespace.
set -euo pipefail
cd "$(dirname "$0")/.."
deploy/check-stubs.sh
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
deploy/test-dnf.sh "${STORMSTAR_SUITE:-medium}"
