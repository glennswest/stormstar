# Mirrors: a distribution's packages, with or without the internet

StormStar on forge mirrors Fedora 43 x86_64, release and updates, so StormCOS
Lite installs Fedora packages from forge (#22). All of Fedora 43 is about
166 GiB. A mirror holds three things instead:

- **All metadata**, upstream's own files byte for byte: `primary`, `filelists`,
  groups, `updateinfo`. dnf resolves here just as it does at Fedora.
- **A base set, kept complete**: the groups and packages of the configuration
  and everything they may need. It installs with no internet.
- **Any other package from the first time it is asked for.** The request waits
  while it is fetched; after that it is here.

## The base set

The closure takes every package that could meet a dependency, not the one dnf
would pick today, and also what is recommended or supplemented. So whatever
dnf decides, starting from these packages, it finds here. It is made for the
release alone and for the release with its updates, so it holds with the
updates repository off too. On 2026-12-23 that was about 1,540 packages, 0.7 GiB.

- New metadata is served only when its whole base is here. If anything of it
  cannot be fetched or checked, the older state stays, whole, and the next try
  is after ten minutes.
- `/api/v1/mirrors` names what upstream does not have: `unknown` groups or
  packages, and requirements that no Fedora package meets (`unresolved`).
- Fedora 43 has no `@minimal-environment`, which is RHEL's name. Fedora's
  `@custom-environment` is that: `@core` alone.
- A group's optional packages are not in the base.

## What is trusted

A package is kept and served only if it has the checksum and size that the
metadata names, and a valid signature by the `gpg_key` of the configuration.
Hosts check that signature again (`gpgcheck=1`), against the same key.

Fedora does not sign `repomd.xml`, so for the metadata the HTTPS connection to
Fedora is what vouches: another URL than `https://` is refused at the start,
and hosts have `repo_gpgcheck=0`. Use StormStar over TLS.

## What is kept

Packages are not removed. One that Fedora has dropped from its updates still
answers under its path once it was fetched, so an image with pinned versions
can be made again. The metadata of the last three states is kept for hosts that
read an older `repomd.xml`.

`max_gib` stops the fetching on demand once that much is held (507, and an
error in the log); the base is exempt. `held_bytes` in `/api/v1/mirrors` says
how much there is.

## Set it up

[deploy/stormstar.toml](../deploy/stormstar.toml) has the mirror of forge.

```toml
[[mirrors]]
name = "fedora-43"
arches = ["x86_64"]
groups = ["core", "standard"]        # groups and environments
packages = ["strace"]                # and packages, by name
sync_hours = 6                       # default
max_gib = 40                         # default: no limit
gpg_key = """
-----BEGIN PGP PUBLIC KEY BLOCK-----
…
"""

[[mirrors.repos]]                    # the release first, then its updates
name = "fedora"
url = "https://dl.fedoraproject.org/pub/fedora/linux/releases/43/Everything/$basearch/os/"
more_urls = ["https://mirrors.kernel.org/fedora/releases/43/Everything/$basearch/os/"]
```

A download that breaks goes on from the byte it reached (`Range`), and gives up
only after four requests in a row to each source brought nothing new. A source
that stalls for 20 s, or does not have the file, is followed by the next of
`more_urls`. Metadata that arrived is kept for the next sync. Whatever the
source, every file has to have the checksum of the `repomd.xml`, and every package
Fedora's signature. The `repomd.xml` itself is not signed: whoever serves a URL
listed here is trusted for it. One of `more_urls` is not taken if its `repomd.xml`
is older than the one served.

The first sync starts with the server and takes the whole base; until then the
repositories answer 503. The server needs HTTPS to the upstream.

## Install from it

```bash
sudo curl -o /etc/yum.repos.d/fedora.repo https://stormstar.g8.lo/mirrors/fedora-43.repo
sudo dnf install htop
```

The file has `[fedora]` and `[updates]`, Fedora's own names, so it replaces
Fedora's two files. A large package fetched for the first time can take longer
than dnf waits for a first byte (30 s). The fetch goes on, and dnf's next try
finds it.

| Route | |
|---|---|
| `GET /mirrors/<name>.repo`, `/mirrors/<name>/RPM-GPG-KEY-<name>` | for dnf |
| `GET /mirrors/<name>/<repo>/<arch>/…` | the repository |
| `GET /api/v1/mirrors` | state: last sync and check, errors, base, bytes held |

`sc-build --wait deploy/test-fedora.sh` runs the shipped mirror against Fedora
and installs from it in a network namespace without a network.

The older repository sync (`stormstar repo`) keeps names and versions only. Its
metadata has no dependencies, so use a mirror for anything dnf installs from.

## With stormdnf

`deploy/test-fedora.sh` composes the packages of `deploy/stormstar.toml`, `coreutils` and `htop` from the mirror with `stormdnf`, without a network. As of `b19a9fd701`:

- Name `glibc-minimal-langpack` in the blueprint. Otherwise `lock` may pick `glibc-all-langpacks`, which `compose` refuses (stormdnf#20).
- In a plain user namespace `compose` stops with "Permission denied" if the machine has an IMA policy it may not read. A container's `/sys` has none (stormdnf#19).
