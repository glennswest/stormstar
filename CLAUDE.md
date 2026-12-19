# CLAUDE.md — stormstar

RPM and APT content management (a small Satellite), one static Rust binary.
It runs on forge and is the **source of truth for our own packages** (#9): the
Cloudflare store (stormchannel) mirrors what is promoted here, and nothing is
published there from anywhere else.

## Version
Current: **0.6.1**. The one location is `Cargo.toml` (the binary and the health
route read `CARGO_PKG_VERSION`), plus `Cargo.lock` and this line.

## Layout
- `src/content/channel.rs`, `apt_channel.rs`: the RPM and APT channels: upload, sign, publish, promote, export.
- `src/content/snapshot.rs`, `rpmmd.rs`: an immutable, signed repository on disk per published version.
- `src/content/signing.rs`: the channel's OpenPGP key. `src/auth.rs`: API tokens and the guard on channel-managed objects.
- `src/content/{repo,download,deb,errata}.rs`: upstream sync. `src/content/ordinary.rs`: ordinary view snapshots. `src/content/serve.rs`: HTTP repositories.
- `docs/channels.md`: operation. `docs/export-format.md`: the hand-off to stormchannel.
- `test/`: the dnf and apt test containers (stormcentral `docs/test-standard.md`).

## Build and test
`SC_BUILD_LARGE=1 sc-build --wait deploy/build.sh`: the stub check, then clippy
with warnings denied, `cargo test`, the test programs with real `dnf` and `apt`
installs for both architectures, and the aarch64 binary cross-built.
There is no toolchain on the session VM.

Database models are encoded with bincode: a field added to an existing model makes
old rows unreadable, whatever `#[serde(default)]` says. Add a new model instead.

## Work plan
### Batch #14, #15
- [x] #14: publish immutable ordinary RPM/APT snapshots, move Library pointer, serve the requested environment's promoted version
- [x] #15: redact upstream credentials from repository API responses, retaining them for sync
- [ ] One batch build and test round, then request the component image

### Batch #10, #9, #11, #13
- [x] #10: remove retired packaging, add service config, probes, two-architecture build and test containers
- [x] #9: RPM and deb uploads, signing, promotion and exports for both architectures
- [ ] #9/#10: complete the batch build, test round and component image
- [x] #11: forge1 apiserver deployment program with digest, PVC, TLS and scoped accounts
- [ ] #11: apply it when the forge CA pair, apiserver credential and image digest are available; verify channel URLs
- [ ] #13: console plugin and CRD controllers depend on work in stormconsole; retain the working local UI until those routes exist
