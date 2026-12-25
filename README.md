# StormStar

Lightweight RPM and APT content management for edge deployments. Single static Rust binary providing repository management for both YUM (RPM) and APT (Deb) ecosystems, content views, lifecycle environments, host registration, and errata tracking — no external database or runtime dependencies.

## Features

- **Channels of our own packages**: authenticated RPM and deb upload with source commit and sha256, signed repository metadata, Library → Test → Prod or `dev` → `stable` streams for each channel, a build's packages published as one version, package groups (comps), old development builds removed, and signed exports for the public upstream ([docs/channels.md](docs/channels.md), [export format](docs/export-format.md))
- **RPM repository sync** from upstream mirrors (repomd.xml, primary.xml.gz, updateinfo.xml)
- **APT (Deb) repository sync** from upstream mirrors (Release, Packages.gz per component/arch)
- Standalone errata sync — re-fetch errata across all synced RPM repos independently
- Content views with include/exclude filters (name, arch, version glob matching) — works for both RPM and deb
- Lifecycle environments (Library → Dev → Test → Prod) with immutable, versioned RPM and APT content view snapshots. Publishing advances Library; each later environment changes only on promotion
- Host registration with activation keys (usage limits, auto-key generation)
- Errata tracking (security, bugfix, enhancement) with CVE mapping (RPM repos)
- **Yum-compatible HTTP repo serving** (Pulp-compatible URL layout at `/pulp/repos/`)
- **APT-compatible HTTP repo serving** (dists/pool layout at `/pulp/deb/`)
- Repository metadata API responses omit stored upstream credentials; sync continues to use them
- Web UI with HTMX interactivity (Dracula dark theme, content type selection, type badges)
- **Mirrors of a distribution**: full metadata, a base set that installs without the internet, and every other package from its first use, signatures checked ([docs/mirrors.md](docs/mirrors.md))
- CLI management (channel, token, repo, cv, env, host, key, errata commands) with deb-specific flags
- Embedded database (native_db/redb — zero external dependencies)
- TLS via rustls (no OpenSSL dependency), beside or instead of plain HTTP
- Static musl binary — single file deployment, ~15 MB stripped

## Quick Start

```bash
# Build
cargo build --release

# Run server (default: 0.0.0.0:8585)
./target/release/stormstar serve

# Run with custom config
./target/release/stormstar -c /path/to/stormstar.toml serve
```

Access the web UI at `http://localhost:8585/`

StormCOS builds the x86_64 and aarch64 golden from this repository. The
component config is [deploy/stormstar.toml](deploy/stormstar.toml); data belongs
on its kept `stormstar-data` volume. The forge1 pod deployment program is
[deploy/forge1.py](deploy/forge1.py). It takes a digest pinned image, a forge CA
signed TLS pair for forge1's IP, an upload token file for each project that
publishes, and a promotion token file.
It applies the Namespace, PVC, Secret, ConfigMap, Deployment and Service through
forge1's apiserver.

## Architecture

```
┌─────────────────────────────────────────────────────┐
│                    StormStar                         │
├───────────┬──────────┬──────────┬───────────────────┤
│  Web UI   │ REST API │   CLI    │  Content Serving  │
│  (HTMX)   │ (axum)   │ (clap)  │  (yum+apt compat) │
├───────────┴──────────┴──────────┴───────────────────┤
│              Content Engine                          │
│  repo sync · errata sync · view compose · lifecycle │
├─────────────────────────────────────────────────────┤
│              Host Management                         │
│  registration · inventory · activation keys          │
├─────────────────────────────────────────────────────┤
│              Embedded Database (native_db/redb)      │
│  18 models · zero external dependencies              │
└─────────────────────────────────────────────────────┘
```

## Web UI

The web UI runs at the root URL (`/`) with 7 pages:

| Page | URL | Features |
|------|-----|----------|
| Dashboard | `/` | Stat cards (clickable), system overview |
| Repositories | `/ui/repos` | Create, delete, sync, status badges |
| Content Views | `/ui/views` | Create, delete, publish versions |
| Environments | `/ui/envs` | Create, delete, position chain |
| Hosts | `/ui/hosts` | Delete, errata badges, package counts |
| Errata | `/ui/errata` | Sync all, type/severity breakdown |
| Activation Keys | `/ui/keys` | Create, delete, usage tracking |

All actions use HTMX for inline interactivity — no full page reloads.

## CLI

```bash
# Repository management (YUM/RPM)
stormstar repo list
stormstar repo create --product-id <id> --name "CentOS Base" --url "https://mirror.centos.org/..."
stormstar repo sync <repo-id>
stormstar repo delete <repo-id>

# Repository management (APT/Deb)
stormstar repo create --product-id <id> --name "Ubuntu Jammy" \
  --url "http://archive.ubuntu.com/ubuntu" \
  --content-type deb --codename jammy --components "main,universe" --architectures "amd64,arm64"

# Content views
stormstar cv list
stormstar cv create --org-id <id> --name "Base OS"
stormstar cv publish <cv-id>
stormstar cv promote <cv-id> --version 1 --env <env-id>

# Lifecycle environments
stormstar env list
stormstar env create --org-id <id> --name "Development" --prior <library-id>

# Host management
stormstar host list
stormstar host register --key <activation-key> --hostname server1.example.com
stormstar host errata <host-id>

# Errata
stormstar errata list
stormstar errata sync

# Activation keys
stormstar key list
stormstar key create --org-id <id> --name "dev-key" --env <env-id> --cv <cv-id>
```

### Channels

```bash
stormstar token --name ci --can upload > ci.token
stormstar channel --url https://stormstar.example:8443 --token-file ci.token \
  upload storm-rust a.rpm b.rpm --source-repo owner/name --source-commit <full commit>
stormstar channel promote storm-rust --to test
stormstar channel export storm-rust prod x86_64 --out storm-rust.tar
```

The channels are `storm-rust`, and for development `baseos`, `appstream`, `stormkernel`, `stormdesk`,
`sqlair` and `benchmark`. On forge1 a host's repository file is
`https://stormstar.g8.lo/channels/<channel>/<stream>.repo` and the
channel's key `https://stormstar.g8.lo/channels/<channel>/RPM-GPG-KEY-<channel>`.
Until #28 is applied there, use `stormstar.storm1.g8.lo` for the name.

## API

All endpoints under `/api/v1/`:

| Resource | Endpoints |
|----------|-----------|
| Health | `GET /health` |
| Channels | see [docs/channels.md](docs/channels.md) |
| Mirrors | see [docs/mirrors.md](docs/mirrors.md) |
| Organizations | `GET/POST /organizations`, `GET/PUT/DELETE /organizations/:id` |
| Products | `GET/POST /products`, `GET/PUT/DELETE /products/:id` |
| Repositories | `GET/POST /repos`, `GET/PUT/DELETE /repos/:id`, `POST /repos/:id/sync`, `GET /repos/:id/packages` |
| Content Views | `GET/POST /content_views`, `GET/PUT/DELETE /content_views/:id`, `POST /content_views/:id/publish`, `POST /content_views/:id/promote` |
| Environments | `GET/POST /environments`, `GET/PUT/DELETE /environments/:id` |
| Hosts | `GET/POST /hosts`, `GET/PUT/DELETE /hosts/:id`, `POST /hosts/register` |
| Errata | `GET /errata?repo_id=&erratum_type=&severity=`, `GET /errata/:id`, `POST /errata/sync` |
| Activation Keys | `GET/POST /activation_keys`, `GET/PUT/DELETE /activation_keys/:id` |
| Sync Plans | `GET/POST /sync_plans`, `GET/PUT/DELETE /sync_plans/:id` |

## Repository Serving

### YUM (RPM) Repos

Synced RPM repos are served at Pulp-compatible URLs:

```
/pulp/repos/<org>/<env>/<cv>/custom/<product>/<repo>/repodata/repomd.xml
/pulp/repos/<org>/<env>/<cv>/custom/<product>/<repo>/Packages/<letter>/<filename>.rpm
```

### APT (Deb) Repos

Synced deb repos are served with standard APT layout:

```
/pulp/deb/<org>/<env>/<cv>/custom/<product>/<repo>/dists/<codename>/Release
/pulp/deb/<org>/<env>/<cv>/custom/<product>/<repo>/dists/<codename>/InRelease
/pulp/deb/<org>/<env>/<cv>/custom/<product>/<repo>/dists/<codename>/<component>/binary-<arch>/Packages
/pulp/deb/<org>/<env>/<cv>/custom/<product>/<repo>/dists/<codename>/<component>/binary-<arch>/Packages.gz
/pulp/deb/<org>/<env>/<cv>/custom/<product>/<repo>/pool/<component>/<prefix>/<source>/<filename>.deb
```

Configure on Debian/Ubuntu hosts:
```bash
echo "deb http://stormstar:8585/pulp/deb/myorg/production/base_os/custom/ubuntu/jammy_main jammy main" \
  > /etc/apt/sources.list.d/stormstar.list
```

Packages are proxied on-demand from the upstream repository.

## Configuration

```toml
listen = "0.0.0.0:8585"
data_dir = "/data/stormstar"
organization = "MyOrg"
log_level = "info"

[tls]
cert = "/path/to/cert.pem"
key = "/path/to/key.pem"
# listen = "0.0.0.0:8443"   # TLS here, plain HTTP on the address above
```

Channels and tokens: [docs/channels.md](docs/channels.md). Every option:
[config/stormstar.example.toml](config/stormstar.example.toml).

## Build and test

```bash
deploy/build.sh              # stub check, clippy, cargo test, then the dnf suite
deploy/test-dnf.sh short     # only the dnf suite: short, medium or long
```

`cargo test` covers parsing and generation of both metadata formats, the
database, and channels over HTTP. The dnf suite (`test/`, also the component's
test container) starts a server, uploads, promotes, and installs with `dnf`
into an empty root for x86_64 and for aarch64. `deploy/build.sh` runs `medium`.

## Image

On forge, StormStar is the `stormstar` component of stormcentral's registry,
built for x86_64 and aarch64 with `stormcentral component build stormstar`.
`deploy/stormstar.toml` is its configuration; its data volume is
`/var/lib/stormstar`.

## License

MIT
