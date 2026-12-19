# CLAUDE.md — stormstar

RPM and APT content management (a small Satellite), one static Rust binary.
It runs on forge and is the **source of truth for our own packages** (#9): the
Cloudflare store (stormchannel) mirrors what is promoted here, and nothing is
published there from anywhere else.

## Version
Current: **0.6.0**. The one location is `Cargo.toml` (the binary and the health
route read `CARGO_PKG_VERSION`), plus `Cargo.lock` and this line.

## Layout
- `src/content/channel.rs`: the channels: upload, sign, publish, promote, export.
- `src/content/snapshot.rs`, `rpmmd.rs`: an immutable, signed repository on disk per published version.
- `src/content/signing.rs`: the channel's OpenPGP key. `src/auth.rs`: API tokens and the guard on channel-managed objects.
- `src/content/{repo,download,deb,errata}.rs`: upstream sync. `src/content/serve.rs`: HTTP repositories.
- `docs/channels.md`: operation. `docs/export-format.md`: the hand-off to stormchannel.
- `test/`: the test container (stormcentral `docs/test-standard.md`).

## Build and test
`SC_BUILD_LARGE=1 sc-build --wait deploy/build.sh`: the stub check, then at once clippy
with warnings denied, `cargo test`, the test container's program with real `dnf`
installs for both architectures, and the aarch64 binary cross-built.
There is no toolchain on the session VM.

Database models are encoded with bincode: a field added to an existing model makes
old rows unreadable, whatever `#[serde(default)]` says. Add a new model instead.

## Work plan
### #9 storm-rust channel (P1)
- [ ] upload API: token, source commit, sha256, signing, new repomd per upload
- [ ] `storm-rust` per architecture, Library → Test → Prod, `.repo` for dnf
- [ ] export for stormchannel, format documented and posted on stormchannel#18
- [ ] component image for x86_64 and aarch64 (registry entry is the master's)
- [ ] test container: upload, promote, `dnf install` on both architectures
- [ ] one build, one test round
