# Channels: our own packages

StormStar on forge is the source of our RPMs and debs. A **channel** has signed
rpm-md and APT repositories per architecture, each with its own lifecycle:

```
upload → Library → Test → Prod → export → stormchannel (the public upstream)
```

- The RPM half of `storm-rust` has a repository and a content view for each
  architecture: `storm-rust-x86_64` and `storm-rust-aarch64`. The APT half
  keeps its own immutable version and promotion history per architecture.
- An RPM upload is signed with the channel's key and published at once as a new
  version in Library, with new metadata. A `noarch` RPM goes to every
  architecture in the same step. A deb upload publishes signed APT Release
  metadata and an immutable version; an `all` deb goes to both architectures.
- A **version** is a whole repository on disk that never changes
  (`<data_dir>/cv_versions/<id>`). Promotion moves an environment to it, so Prod
  serves the bytes that Test served.
- A package is **never replaced**. The same file from the same commit again
  changes nothing (a retry is safe); anything else under its name is refused
  with 409. Raise the release instead.

## The channels

| Channel | For | Architectures | Streams |
|---|---|---|---|
| `storm-rust` | the packages stormchannel publishes | x86_64, aarch64 | `library` → `test` → `prod` |
| `stormkernel` | the kernel and its signed modules | x86_64 | `dev` → `stable` |
| `stormdesk` | the desktop and its apps | x86_64 | `dev` → `stable` |
| `sqlair` | SQLAir's library, CLI and tools | x86_64 | `dev` → `stable` |
| `baseos` | StormCOS Lite's core: init, shell and core userland, stormdnf, SSH | x86_64 | `dev` → `stable` |
| `appstream` | what is layered on it: admin tools, hwutils, cloud-init | x86_64 | `dev` → `stable` |
| `benchmark` | test suites and measuring tools: LTP, gVisor's syscall tests, fio (stormcos-lite#62) | x86_64 | `dev` → `stable` |

They are configured in [deploy/stormstar.toml](../deploy/stormstar.toml), which
the image and the forge1 pod both use. A channel's **streams** are its
environments, in order: an upload is in the first at once (so every passing
build that uploads is in `dev`), and each later one moves only on a promotion.
Library, Test and Prod below are `storm-rust`'s; in a channel with `dev` and
`stable`, read `dev` for Library and `stable` for Prod. The first stream of a
channel cannot be changed once the channel exists: the start is refused.

### What is kept

`keep_builds = K` on a channel (the development channels: 10, `benchmark`: 3) bounds
what its first stream holds. A new version there has the newest K uploads of
each package name. The versions kept are the first stream's last K (at least
4) and the last 4 of each later stream, so a version `stable` serves, or could
be asked for by a client that read the one before, stays whole. Every other
version is removed after an upload or promotion, and so is each package that no
remaining version holds.

- A version that is gone cannot be promoted: 409.
- A removed package's name stays taken. The same name again is refused with
  409, as for a package still there.
- A name that carries the version (`kernel-7.4.0`) is a new package each time,
  and is never removed. Put the version in the version field.
- **A pinned version can go.** An image manifest that names an exact version finds
  it only while a kept version holds it. Pin what `stable` serves, and move the
  pins with it; an image that must be rebuilt later needs its own copy of its RPMs.
- Without `keep_builds`, as in `storm-rust`, nothing is ever removed.

## Set it up

```toml
[[channels]]
name = "storm-rust"
arches = ["x86_64", "aarch64"]

[[channels]]
name = "sqlair"
arches = ["x86_64"]
streams = ["dev", "stable"]          # default: library, test, prod
keep_builds = 10                     # default: every build

[[tokens]]
name = "sqlair"
sha256 = "<from `stormstar token --name sqlair --can upload`>"
can = ["upload"]
channels = ["sqlair"]                # default: all
source_repos = ["glennswest/sqlair"] # default: any; "owner/prefix*" admits all that start so
```

Give each project a token of its own, held to its channel and to the source
repositories its packages may name: an upload that names another is refused
with 403. `stormstar token` takes `--channels` and `--source-repos` for them.

`stormstar token` prints the token on stdout, once, and the stanza on stderr.
The server only ever knows the hash. Keep `upload` and `promote` in different
tokens: what a build can do is then limited to Library.

**The signing key** is RSA, made on the first start at
`<data_dir>/keys/<channel>.asc` (mode 0600), or read from `signing_key_file`.
Back it up: hosts that trust it refuse packages signed by another. A file
named in `signing_key_file` that does not exist stops the start.

**Send tokens over TLS** (`[tls]`). With `tls.listen` set, TLS has its own
address and dnf can go on reading over plain HTTP, where the signatures protect
the content.

A channel's repository, view and environments cannot be changed through the
management API or the web UI, which ask for no token: those answer 403.

## Upload, promote

```bash
export STORMSTAR_URL=https://stormstar.example:8443 STORMSTAR_TOKEN_FILE=ci.token
stormstar channel upload storm-rust ktest-host.rpm \
  --source-repo glennswest/ktest --source-commit "$(git rev-parse HEAD)"
stormstar channel promote storm-rust --to test        # what Library has
stormstar channel promote storm-rust --to prod        # what Test has
stormstar channel promote storm-rust --to prod --arch x86_64 --version 7   # back out
stormstar channel upload storm-rust sqlair_1.0.0_amd64.deb \
  --source-repo glennswest/sqlair --source-commit "$(git rev-parse HEAD)"
stormstar channel promote storm-rust --format deb --to test
stormstar channel promote storm-rust --format deb --to prod
stormstar channel list
```

A project's build, after it passes, and the promotion of what it uploaded:

```bash
stormstar channel upload stormkernel stormkernel-*.rpm \
  --source-repo glennswest/stormkernel --source-commit "$(git rev-parse HEAD)" --build-id "$BUILD"
stormstar channel promote stormkernel --to stable
```

**Several files in one `upload` are one build**: they are published together, as
one version of each architecture, or none of them is. (RPMs and debs are two
repositories: a mix is one build of each.) The limit `max_upload_mib` is then
for all of them together. Each answer names every package, its commit and its sha256, as sent
(`upload_sha256`) and as served, signed (`sha256`).

An environment can only be given a version that the one before it has served.
Without `--arch`, every architecture moves or none does.

Without the CLI, the upload is the file as the body:

```bash
curl --fail-with-body -H @auth-header --data-binary @ktest-host.rpm \
  "$STORMSTAR_URL/api/v1/channels/storm-rust/packages?sha256=$(sha256sum ktest-host.rpm | cut -d' ' -f1)&source_repo=glennswest/ktest&source_commit=$(git rev-parse HEAD)"
```

## Package groups

A channel's repositories carry its groups, as Fedora's comps, so `dnf install
@core` and `--installroot` with a group work from the channel alone:

```bash
stormstar channel groups baseos comps.xml \
  --source-repo glennswest/stormcos-lite --source-commit "$(git rev-parse HEAD)"
```

```xml
<comps>
  <group>
    <id>core</id>
    <name>Core</name>
    <description>Boots to a shell</description>
    <default>true</default>
    <uservisible>true</uservisible>
    <packagelist>
      <packagereq type="mandatory">stormshell</packagereq>
    </packagelist>
  </group>
</comps>
```

- The file is the whole channel's and replaces the one before; `<comps/>` clears
  it. It is published at once as a new version in the first stream, stays in
  every version after it, and reaches `stable` with a promotion, together with
  the packages of that version. Upload the packages first, then the groups.
- It needs the right `groups`, apart from `upload`: several projects fill
  `baseos` and `appstream`, one (stormcos-lite) says what their groups are.
- Environments (`@minimal-environment`) work too. It is served byte for byte, under the signed `repomd.xml`. A file that is not
  comps, or has a group without an id, an id twice or an unknown `packagereq`
  type, is refused with 400.
- A group may name a package of another repository (Fedora's glibc). The answer
  lists those in `not_in_channel`: check it for spelling mistakes.

## Install from it

```bash
sudo curl -o /etc/yum.repos.d/storm-rust.repo http://stormstar.example:8585/channels/storm-rust/prod.repo
sudo dnf install ktest-host
```

The same file serves both architectures (`$basearch`). Packages and metadata
are both checked against the channel's key. dnf shows the key's fingerprint the
first time: compare it with `signing_key` in `stormstar channel list`.
`test.repo` and `library.repo` follow the earlier environments.

For `stormkernel`, `stormdesk`, `sqlair`, `baseos`, `appstream` and `benchmark` the files are `dev.repo` (the
repository id `stormkernel-dev`) and `stable.repo` (`stormkernel`):

```bash
sudo curl -o /etc/yum.repos.d/stormkernel-dev.repo http://stormstar.example:8585/channels/stormkernel/dev.repo
sudo dnf --refresh install stormkernel-module-ahci
```

Each channel's key is at `/channels/<name>/RPM-GPG-KEY-<name>`, the address for
`gpgkey=`; it stays the same over restarts and upgrades. `stable` answers 404
until the first promotion.

## Install debs from it

APT reads a separate repository for each architecture. The channel's armored
public key is at `/apt/channels/storm-rust/KEY.gpg`. Save that key as an `.asc`
file in `/usr/share/keyrings/`, and configure the forge CA in the host's TLS
trust store. On forge1, after its deployment is applied, the prod source for
an amd64 host is:

```
deb [arch=amd64 signed-by=/usr/share/keyrings/storm-rust.asc] https://stormstar.g8.lo/apt/channels/storm-rust/prod/x86_64 storm-rust main
```

For arm64, change `arch=arm64` and the URL's last segment to `aarch64`.
`apt-get update` checks `Release.gpg` against that key, and the Release file
checks Packages and its package hashes. Use `--format deb` for package lists,
promotion and export in `stormstar channel`.

The forge1 RPM file URL, once deployed, is
`https://stormstar.g8.lo/channels/storm-rust/prod.repo`; its key is
`https://stormstar.g8.lo/channels/storm-rust/RPM-GPG-KEY-storm-rust`.
The other channels are beside it, e.g.
`https://stormstar.g8.lo/channels/stormkernel/dev.repo`.

`deploy/forge1.py` takes an upload token for each project that publishes
(`--upload-token stormkernel=FILE`, and the same for `stormdesk`, `sqlair` and
`stormcentral-build`, which is `storm-rust`'s; for `baseos` and
`appstream`: `stormcos-lite`, `stormshell`, `stormshell-admin`, `stormdnf`,
`tinycloudinit` and `hwutils`) and one promotion
token, `stormstar-release`, for every channel. `stormkernel`'s and
`stormcos-lite`'s may also set their channels' groups; `stormcos-lite`'s is for
`benchmark` too. A project can be added
later: run it again with all the tokens. It writes only their hashes.

It serves two names, `stormstar.g8.lo` and `stormstar.storm1.g8.lo`, by an
OpenShift Route each (#28). The router passes TLS through, so the certificate of
`--tls-cert` is the one clients see: it needs both names and 192.168.31.203, and
the forge CA's signature. The repository files have the first name. Until #28 is
applied on forge1, only `https://stormstar.storm1.g8.lo` answers with a
certificate for its name.

## API

| Route | |
|---|---|
| `GET /api/v1/channels`, `/api/v1/channels/<name>` | versions and serials per architecture and environment, the key's fingerprint |
| `GET /api/v1/channels/<name>/packages/<env>/<arch>` | the packages served, each with source repository, commit and sha256 |
| `POST /api/v1/channels/<name>/packages?sha256=&source_repo=&source_commit=[&build_id=]` | upload (right `upload`): 201 new, 200 already there |
| `POST /api/v1/channels/<name>/promote` `{"to", "arch"?, "version"?}` | promote (right `promote`) |
| `GET /api/v1/channels/<name>/export/<env>/<arch>` | the export ([format](export-format.md)); not from Library |
| `POST /api/v1/channels/<name>/deb/packages?sha256=&source_repo=&source_commit=[&build_id=]` | deb upload (right `upload`) |
| `POST /api/v1/channels/<name>/builds?…`, `/deb/builds?…` | the same query, the body a tar of a build's packages and `sha256` that of the tar: one version, or none. The answer has `packages`, a list |
| `POST /api/v1/channels/<name>/groups?…` | the same query, the body a comps file (right `groups`): 201 new, 200 the same as now |
| `GET /api/v1/channels/<name>/deb`, `/deb/packages/<env>/<arch>` | APT versions and packages |
| `POST /api/v1/channels/<name>/deb/promote` | APT promotion (right `promote`) |
| `GET /api/v1/channels/<name>/deb/export/<env>/<arch>` | signed APT export |
| `GET /apt/channels/<name>/KEY.gpg`, `/apt/channels/<name>/<env>/<arch>/…` | APT key and repository |
| `GET /channels/<name>/<env>.repo`, `/channels/<name>/RPM-GPG-KEY-<name>` | for dnf |
| `GET /channels/<name>/<env>/<arch>/…` | the repository |
