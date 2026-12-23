# Export format: `stormstar-export/1`

What StormStar hands to the public upstream (stormchannel#18). One export is
one architecture of one environment:

```
GET /api/v1/channels/storm-rust/export/prod/x86_64   → application/x-tar
```

The `X-Stormstar-Version` and `X-Stormstar-Serial` headers repeat the manifest.
A channel's first stream (`library`, or `dev`) cannot be exported: it has not
been promoted.

```
storm-rust/x86_64/export.json                      the manifest, first in the tar
storm-rust/x86_64/export.json.asc                  its signature
storm-rust/x86_64/RPM-GPG-KEY-storm-rust           the channel's public key
storm-rust/x86_64/Packages/<letter>/<file>.rpm
storm-rust/x86_64/repodata/repomd.xml
storm-rust/x86_64/repodata/repomd.xml.asc
storm-rust/x86_64/repodata/<sha256>-{primary,filelists,other}.xml.gz
storm-rust/x86_64/repodata/<sha256>-comps.xml      only when the channel has package groups
```

`storm-rust/x86_64/` is a whole dnf repository: served as it is, it installs.

## The manifest

```json
{
  "format": "stormstar-export/1",
  "channel": "storm-rust", "arch": "x86_64", "environment": "prod",
  "version": 7, "version_id": "<uuid>", "serial": 3,
  "published_at": "<RFC 3339>", "promoted_at": "<RFC 3339>",
  "signing_key": "<fingerprint, 40 hex digits>",
  "files": [{ "path": "Packages/k/ktest-host-0.6.0-1.noarch.rpm", "sha256": "…", "size": 12895 }],
  "packages": [{
    "name": "ktest-host", "epoch": "0", "version": "0.6.0", "release": "1", "arch": "noarch",
    "path": "Packages/k/ktest-host-0.6.0-1.noarch.rpm", "sha256": "…", "size": 12895,
    "source_repo": "glennswest/ktest", "source_commit": "<full commit>", "build_id": "…",
    "upload_sha256": "…", "uploaded_at": "<RFC 3339>", "signing_key": "…"
  }]
}
```

- Paths are relative to `<channel>/<arch>/`. `files` lists every file but the
  manifest, its signature and the key.
- `sha256` is of the file served, signed. `upload_sha256` is of the file the
  build made, before signing: the one to compare with the build's own record.
- `build_id` is left out when the uploader named none.
- Signatures are armored, detached OpenPGP over the exact bytes, by the
  channel's RSA key. The same key signs `repomd.xml` and every package.

## What a mirror does

1. Verify `export.json.asc` with the channel's key **pinned on its side**. The
   key in the tar is for serving to hosts, not for trusting the tar.
2. Refuse a `serial` not above the highest it accepted for that channel,
   architecture and environment. It rises with every promotion, also when the
   promotion goes back to an older `version`, so a replayed export is caught.
3. Check every file against `files`, and refuse any other path.
4. Store `Packages/` and the checksum-named `repodata/` files first, then
   `repomd.xml.asc` and `repomd.xml`. Only `repomd.xml*` ever changes under its
   name. Keep the metadata files of the version before for clients that read the older
   `repomd.xml`.

## APT export

The deb half uses `GET /api/v1/channels/storm-rust/deb/export/prod/x86_64`
and `aarch64`, with `format: stormstar-apt-export/1`. Its tar root is
`storm-rust/<arch>/apt/`, holding `export.json`, `export.json.asc`, the armored
`KEY.gpg`, `pool/main/<sha256>.deb`, and `dists/storm-rust/` with `Release`,
`Release.gpg`, and `main/binary-<amd64|arm64>/Packages[.gz]`. The manifest
contains the same channel, architecture, environment, version, serial,
signing-key fingerprint and file hashes, plus each deb's source repository,
commit, size, SHA-256, uploader and upload time.

The mirror pins the channel's public key, verifies `export.json.asc`, checks
every file against the manifest and refuses a non-increasing serial. It then
publishes the pool and Packages files before making the new `Release` and
`Release.gpg` visible together. APT verifies the detached Release signature;
debs themselves are checked against the hashes in signed metadata.
