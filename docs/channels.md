# Channels: our own packages

StormStar on forge is the source of our RPMs. A **channel** is a signed rpm-md
repository per architecture, with its own lifecycle:

```
upload → Library → Test → Prod → export → stormchannel (the public upstream)
```

- A channel `storm-rust` has a repository and a content view for each
  architecture: `storm-rust-x86_64` and `storm-rust-aarch64`.
- An **upload** is signed with the channel's key and published at once as a new
  version in Library, with new metadata. A `noarch` package goes to every
  architecture in the same step.
- A **version** is a whole repository on disk that never changes
  (`<data_dir>/cv_versions/<id>`). Promotion moves an environment to it, so Prod
  serves the bytes that Test served.
- A package is **never replaced**. The same file from the same commit again
  changes nothing (a retry is safe); anything else under its name is refused
  with 409. Raise the release instead.

## Set it up

```toml
[[channels]]
name = "storm-rust"
arches = ["x86_64", "aarch64"]

[[tokens]]
name = "ci"
sha256 = "<from `stormstar token --name ci --can upload`>"
can = ["upload"]
```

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
stormstar channel list
```

An environment can only be given a version that the one before it has served.
Without `--arch`, every architecture moves or none does.

Without the CLI, the upload is the file as the body:

```bash
curl --fail-with-body -H @auth-header --data-binary @ktest-host.rpm \
  "$STORMSTAR_URL/api/v1/channels/storm-rust/packages?sha256=$(sha256sum ktest-host.rpm | cut -d' ' -f1)&source_repo=glennswest/ktest&source_commit=$(git rev-parse HEAD)"
```

## Install from it

```bash
sudo curl -o /etc/yum.repos.d/storm-rust.repo http://stormstar.example:8585/channels/storm-rust/prod.repo
sudo dnf install ktest-host
```

The same file serves both architectures (`$basearch`). Packages and metadata
are both checked against the channel's key. dnf shows the key's fingerprint the
first time: compare it with `signing_key` in `stormstar channel list`.
`test.repo` and `library.repo` follow the earlier environments.

## API

| Route | |
|---|---|
| `GET /api/v1/channels`, `/api/v1/channels/<name>` | versions and serials per architecture and environment, the key's fingerprint |
| `GET /api/v1/channels/<name>/packages/<env>/<arch>` | the packages served, each with source repository, commit and sha256 |
| `POST /api/v1/channels/<name>/packages?sha256=&source_repo=&source_commit=[&build_id=]` | upload (right `upload`): 201 new, 200 already there |
| `POST /api/v1/channels/<name>/promote` `{"to", "arch"?, "version"?}` | promote (right `promote`) |
| `GET /api/v1/channels/<name>/export/<env>/<arch>` | the export ([format](export-format.md)); not from Library |
| `GET /channels/<name>/<env>.repo`, `/channels/<name>/RPM-GPG-KEY-<name>` | for dnf |
| `GET /channels/<name>/<env>/<arch>/…` | the repository |
