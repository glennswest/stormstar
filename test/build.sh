#!/usr/bin/env bash
# Builds what test/Containerfile copies: the static stormstar and the packages
# the suites upload. Runs on the build box, in the checkout.
set -euo pipefail
cd "$(dirname "$0")/.."
target="$(uname -m)-unknown-linux-musl"
rustup target list --installed | grep -qx "$target" || rustup target add "$target"
if ! command -v musl-gcc >/dev/null; then
  export "CC_${target//-/_}=gcc"
fi
cargo build --release --locked --target "$target" --bin stormstar --example mkrpm
built="${CARGO_TARGET_DIR:-target}/$target/release"
rm -rf test/out
mkdir -p test/out/rpms
mkdir -p test/out/debs
cp "$built/stormstar" test/out/
test/stormdnf.sh test/out
for version in 1.0.0 1.1.0; do
  for arch in x86_64 aarch64; do
    "$built/examples/mkrpm" storm-demo "$version" 1 "$arch" "test/out/rpms/storm-demo-$version-1.$arch.rpm"
  done
  # A second packager's headers, the one ktest-host is built with.
  if command -v nfpm >/dev/null; then
    out="test/out/rpms/storm-demo-host-$version-1.noarch.rpm"
    VERSION=$version nfpm package --config test/nfpm.yaml --packager rpm --target "$out"
  else
    "$built/examples/mkrpm" storm-demo-host "$version" 1 noarch "test/out/rpms/storm-demo-host-$version-1.noarch.rpm"
  fi
done
command -v nfpm >/dev/null || { echo 'nfpm is required for the APT channel test packages'; exit 1; }
for version in 1.0.0 1.1.0; do
  for arch in amd64 arm64; do
    config="test/out/nfpm-$arch.yaml"
    sed "s/PACKAGE_PATH/$arch/g" test/apt-nfpm.yaml > "$config"
    PACKAGE="storm-demo-$arch" ARCH="$arch" VERSION="$version" nfpm package \
      --config "$config" --packager deb \
      --target "test/out/debs/storm-demo-$arch-$version.deb"
  done
done
ls -l test/out test/out/rpms
