# CLAUDE.md — stormstar

RPM and APT content management (a small Satellite), one static Rust binary.
It runs on forge and is the **source of truth for our own packages** (#9): the
Cloudflare store (stormchannel) mirrors what is promoted here, and nothing is
published there from anywhere else.

## Version
Current: **0.11.0**. The one location is `Cargo.toml` (the binary and the health
route read `CARGO_PKG_VERSION`), plus `Cargo.lock` and this line.

## Layout
- `src/content/channel.rs`, `apt_channel.rs`: the RPM and APT channels: upload, sign, publish, promote, export.
- `src/content/snapshot.rs`, `rpmmd.rs`: an immutable, signed repository on disk per published version.
- `src/content/comps.rs`: package groups, checked. A channel's current ones are its `ChannelGroups` row; each version has its own copy.
- `src/content/mirror.rs`: mirrors of a distribution (#22), in files under `<data_dir>/mirrors`, no database rows. `closure.rs`: what a base set may need. `fetch.rs`: downloads that resume.
- `src/content/signing.rs`: the channel's OpenPGP key. `src/auth.rs`: API tokens and the guard on channel-managed objects.
- `src/content/{repo,download,deb,errata}.rs`: upstream sync. `src/content/ordinary.rs`: ordinary view snapshots. `src/content/serve.rs`: HTTP repositories.
- `docs/channels.md`: operation. `docs/mirrors.md`: the Fedora mirror. `docs/export-format.md`: the hand-off to stormchannel.
- `test/`: the dnf and apt test containers (stormcentral `docs/test-standard.md`).

## Build and test
`SC_BUILD_LARGE=1 sc-build --wait deploy/build.sh`: the stub check, then clippy
with warnings denied, `cargo test`, the test programs with real `dnf` and `apt`
installs for both architectures, and the aarch64 binary cross-built.
There is no toolchain on the session VM.

Database models are encoded with bincode: a field added to an existing model makes
old rows unreadable, whatever `#[serde(default)]` says. Add a new model instead.

## Work plan
### #36: channel `benchmark` (stormcos-lite#62)
- [x] The channel, the rights of `stormcos-lite`'s token, tests and docs
- [x] One build and test round (passed at `cf20205`), then request the component image
- [x] Component image `golden-stormstar-ccfaf4bc78f6` (x86_64)
- [ ] On forge1, applied by stormcentral (stormcentral#2474); then `deploy/test-forge1.sh` reads it

### #30: a mirror's downloads resume
- [x] `Range` from the byte reached, metadata kept between syncs, a 20 s stall limit, `more_urls` tried in turn
- [x] One build and test round and `deploy/test-fedora.sh` (both passed at `b0b33ae`; neither needs forge)
- [x] Component image `golden-stormstar-85623237d272` (x86_64)
- [ ] stormcentral puts it on forge1 (stormcentral#2474), with v0.11.0 and its `deploy/stormstar.toml` in place of its own URLs

### #28: stormstar.g8.lo by a Route on forge1
- [x] Two passthrough Routes in `deploy/forge1.py`, the certificate checked for each name, the new name in the repository files
- [ ] A certificate of the forge CA with both names, then applied by stormcentral, which holds forge1's credential
- [ ] Proof from a Lite VM: `curl` with the forge CA, `dnf repolist` with stormdnf's new `storm.repo`; then `deploy/test-forge1.sh` on the new name

### #22: Fedora mirror (owner: the middle path)
- [x] All metadata, a complete base set, the rest on demand, signatures checked on every fetch; Fedora 43 in `deploy/stormstar.toml`
- [x] One build and test round (passed at `9e4899a`) and `deploy/test-fedora.sh` (passed at `ecbab87`), then request the component image
- [x] On forge1: synced, `dnf` and `stormdnf` install from it (`deploy/test-forge1.sh`, passed at `fcf5ee5`)
- [ ] The owner's proof: the same from StormCOS Lite with StormKernel first

### #20: retention and whole-build uploads
- [x] `keep_builds` per channel, crash-safe removal, retired names stay taken; a build's packages as one version (RPM and deb)
- [x] One build and test round (passed at `af721ad`), then request the component image

### #19: stormkernel, stormdesk and sqlair channels
- [x] Streams per channel (`dev` → `stable`), project tokens held to their sources, the three channels in `deploy/stormstar.toml`, `deploy/forge1.py` with a token a project
- [x] One build and test round (passed at `5b6a646`), then request the component image
- [x] Channels `baseos` and `appstream` (they replace the `lite` of an earlier comment) and package groups (comps), for images composed with `--installroot` (stormcos-lite#40)
- [x] One build and test round of these (passed at `5564d35`), then request the component image
- [x] On forge1 at `https://stormstar.storm1.g8.lo`, v0.10.0, applied by stormcentral with its own `deploy.py` (stormcentral#2302)
- [x] `stormdnf` in the test suite, from each development channel
- [x] One build and test round of it (passed at `e168684`)
- [x] `deploy/test-forge1.sh`: `dnf` and `stormdnf` install from `baseos` and `appstream` on forge1 (passed at `7bf2c62`)
- [x] stormkernel has uploaded, and a module installs and loads on the Lite live ISO (stormkernel#812, closed)
- [x] `deploy/test-forge1.sh` installs from `stormkernel` (`dnf`, `stormdnf`) and `stormdesk` (`dnf`), passed at `bd30970`
- [ ] `stormdesk` with `stormdnf`: refused until stormdnf#24 translates `xkeyboard-config`'s script; then raise the pin in `test/stormdnf.sh`
- [ ] Proof on forge1, once each project has uploaded (left: stormdesk#80, sqlair#318): Fedora's `dnf`, and `stormdnf` on a Lite VM (stormdnf#12), install from each channel

### Batch #14, #15
- [x] #14: publish immutable ordinary RPM/APT snapshots, move Library pointer, serve the requested environment's promoted version
- [x] #15: redact upstream credentials from repository API responses, retaining them for sync
- [ ] One batch build and test round, then request the component image

### Batch #10, #9, #11, #13
- [x] #10: remove retired packaging, add service config, probes, two-architecture build and test containers
- [x] #9: RPM and deb uploads, signing, promotion and exports for both architectures
- [x] #9/#10: batch build and test round; component config, probe and 64G data volume set in the registry (stormcentral#2301)
- [x] #9/#10: the x86_64 component image, v0.10.1
- [ ] #9/#10: the aarch64 image: its build does not start (stormcentral#2449)
- [x] #11: forge1 apiserver deployment program with digest, PVC, TLS and scoped accounts
- [x] #11: on forge1 since v0.9.0, applied by stormcentral with its own program; channel URLs verified by `deploy/test-forge1.sh`
- [ ] #13: console plugin and CRD controllers depend on work in stormconsole; retain the working local UI until those routes exist
