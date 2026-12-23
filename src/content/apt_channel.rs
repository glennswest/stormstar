//! Immutable APT repositories for packages produced by our own builds.
//! The signed Release file, package bytes and provenance advance together.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::channel::{check_kept, check_meta, check_streams, Error, Export, Incoming, UploadMeta, Uploaded};
use super::signing::ChannelKey;
use super::snapshot::{link_or_copy, Cleanup, sync_dir, write_synced};
use crate::config::Config;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebRecord {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub description: String,
    pub source_repo: String,
    pub source_commit: String,
    pub build_id: String,
    pub uploaded_by: String,
    pub uploaded_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Version {
    id: String,
    number: u32,
    packages: Vec<DebRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AptPromotion {
    pub version: u32,
    pub serial: u64,
    pub promoted_at: String,
    pub promoted_by: String,
}

/// Versions an environment still serves files of after a promotion.
const SERVED_BACK: usize = 4;

/// A deb that retention removed. Its name stays taken.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Retired {
    name: String,
    version: String,
    arch: String,
    source_commit: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    retired: Vec<Retired>,
    packages: Vec<DebRecord>,
    versions: Vec<Version>,
    promotions: BTreeMap<String, Vec<AptPromotion>>,
}

pub struct AptChannels {
    root: PathBuf,
    channels: Vec<AptChannel>,
    write: Mutex<()>,
}

struct AptChannel {
    name: String,
    arches: Vec<String>,
    /// In order; never empty. Uploads are published in the first.
    streams: Vec<String>,
    keep_builds: Option<u32>,
    key: ChannelKey,
}

#[derive(Serialize)]
pub struct AptView {
    pub channel: String,
    pub arch: String,
    pub signing_key: String,
    /// Stream → what it serves.
    #[serde(flatten)]
    pub streams: BTreeMap<String, Option<AptPromotion>>,
}

impl AptChannels {
    pub fn open(config: &Config) -> Result<Self> {
        let root = PathBuf::from(&config.data_dir).join("apt_channels");
        std::fs::create_dir_all(&root)?;
        let mut channels = Vec::new();
        for c in &config.channels {
            check_streams(&c.streams).with_context(|| format!("channel '{}'", c.name))?;
            let first = &c.streams[0];
            let path = c.signing_key_file.as_ref().map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&config.data_dir).join("keys").join(format!("{}.asc", c.name)));
            let key = ChannelKey::load_or_generate(&path, &c.name, c.key_bits)?;
            for arch in &c.arches {
                let dir = root.join(&c.name).join(arch);
                std::fs::create_dir_all(dir.join("versions"))?;
                let index = load(&dir)?;
                if index.versions.is_empty() {
                    let empty = Version { id: Uuid::new_v4().to_string(), number: 1, packages: Vec::new() };
                    stage(&dir, &c.name, arch, &empty, &key)?;
                    let mut index = Index::default();
                    index.versions.push(empty);
                    index.promotions.insert(first.clone(), vec![AptPromotion {
                        version: 1, serial: 1, promoted_at: chrono::Utc::now().to_rfc3339(), promoted_by: "stormstar".into(),
                    }]);
                    save(&dir, &index)?;
                } else {
                    anyhow::ensure!(
                        index.promotions.contains_key(first),
                        "channel '{}' was made with another first stream than '{first}': that cannot change", c.name
                    );
                    let mut index = index;
                    if retire(&mut index, first, c.keep_builds) { save(&dir, &index)?; }
                    if c.keep_builds.is_some() { sweep(&dir, &index); }
                }
            }
            channels.push(AptChannel { name: c.name.clone(), arches: c.arches.clone(), streams: c.streams.clone(), keep_builds: c.keep_builds, key });
        }
        Ok(Self { root, channels, write: Mutex::new(()) })
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.write.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn channel(&self, name: &str) -> std::result::Result<&AptChannel, Error> {
        self.channels.iter().find(|c| c.name == name)
            .ok_or_else(|| Error::NotFound(format!("no channel '{name}'")))
    }

    fn dir(&self, channel: &str, arch: &str) -> PathBuf {
        self.root.join(channel).join(arch)
    }

    /// Publish a build's debs to the first stream as one version of each
    /// architecture: every package is checked, and every version built, before
    /// any is served.
    pub fn upload(&self, channel: &str, files: &[Incoming], meta: &UploadMeta) -> std::result::Result<Uploaded<DebRecord>, Error> {
        let c = self.channel(channel)?;
        check_meta(meta)?;
        if files.is_empty() { return Err(Error::Invalid("no packages in the build".into())); }
        let mut arrived: Vec<(&Incoming, DebRecord)> = Vec::with_capacity(files.len());
        for incoming in files {
            let parsed = parse_deb(&incoming.file).map_err(|e| Error::Invalid(format!("invalid deb: {e:#}")))?;
            if !c.arches.iter().any(|arch| goes_to(&parsed.arch, arch)) {
                return Err(Error::Invalid(format!("architecture '{}' is not in channel '{channel}'", parsed.arch)));
            }
            let record = DebRecord {
                name: parsed.name, version: parsed.version, arch: parsed.arch,
                path: format!("pool/main/{}.deb", incoming.sha256), sha256: incoming.sha256.clone(),
                size: std::fs::metadata(&incoming.file)?.len(),
                description: parsed.description, source_repo: meta.source_repo.clone(),
                source_commit: meta.source_commit.clone(), build_id: meta.build_id.clone(),
                uploaded_by: meta.uploaded_by.clone(), uploaded_at: chrono::Utc::now().to_rfc3339(),
            };
            if arrived.iter().any(|(_, r)| r.name == record.name && r.version == record.version && r.arch == record.arch) {
                return Err(Error::Invalid(format!("{} {} {} is in the build twice", record.name, record.version, record.arch)));
            }
            arrived.push((incoming, record));
        }
        for arch in &c.arches {
            let names = arrived.iter().filter(|(_, r)| goes_to(&r.arch, arch)).map(|(_, r)| r.name.as_str());
            check_kept(names, c.keep_builds)?;
        }

        let _lock = self.lock();
        let mut library = BTreeMap::new();
        let mut states = Vec::new();
        for arch in &c.arches {
            let dir = self.dir(channel, arch);
            let mut wanted = arrived.iter().filter(|(_, r)| goes_to(&r.arch, arch)).peekable();
            if wanted.peek().is_none() { continue; }
            let index = load(&dir)?;
            let mut new = Vec::new();
            for (incoming, record) in wanted {
                let named = format!("{} {} {}", record.name, record.version, record.arch);
                match index.packages.iter().find(|p| p.name == record.name && p.version == record.version && p.arch == record.arch) {
                    Some(old) if old.sha256 == record.sha256 && old.source_commit == record.source_commit => {}
                    Some(_) => return Err(Error::Conflict(format!("{named} already exists with other bytes or commit"))),
                    None => {
                        if let Some(old) = index.retired.iter().find(|p| p.name == record.name && p.version == record.version && p.arch == record.arch) {
                            return Err(Error::Conflict(format!("{named} was here, from commit {}, and was retired: raise its version", old.source_commit)));
                        }
                        new.push((*incoming, record.clone()));
                    }
                }
            }
            library.insert(arch.clone(), index.versions.last().context("missing APT version")?.number);
            if !new.is_empty() { states.push((arch, dir, index, new)); }
        }

        let created = !states.is_empty();
        let mut staged = Vec::new();
        for (arch, dir, mut index, new) in states {
            let mut guard = Cleanup::default();
            for (incoming, record) in new {
                let dest = dir.join(&record.path);
                std::fs::create_dir_all(dest.parent().context("deb pool path")?)?;
                if !dest.exists() {
                    link_or_copy(&incoming.file, &dest)?;
                    guard.0.push(dest);
                }
                index.packages.push(record);
            }
            let version = Version {
                id: Uuid::new_v4().to_string(),
                number: index.versions.last().map_or(1, |v| v.number + 1),
                packages: newest(index.packages.clone(), c.keep_builds),
            };
            stage(&dir, channel, arch, &version, &c.key)?;
            guard.0.push(dir.join("versions").join(&version.id));
            library.insert(arch.clone(), version.number);
            let history = index.promotions.entry(c.streams[0].clone()).or_default();
            history.push(AptPromotion {
                version: version.number, serial: history.last().map_or(1, |p| p.serial + 1),
                promoted_at: chrono::Utc::now().to_rfc3339(), promoted_by: "stormstar".into(),
            });
            index.versions.push(version);
            retire(&mut index, &c.streams[0], c.keep_builds);
            staged.push((dir, index, guard));
        }
        for (dir, index, mut guard) in staged {
            save(&dir, &index)?;
            guard.0.clear();
            if c.keep_builds.is_some() { sweep(&dir, &index); }
        }
        Ok(Uploaded { created, packages: arrived.into_iter().map(|(_, r)| r).collect(), library })
    }

    pub fn promote(&self, channel: &str, to: &str, arch: Option<&str>, version: Option<u32>, by: &str)
        -> std::result::Result<BTreeMap<String, AptPromotion>, Error> {
        let c = self.channel(channel)?;
        let prior = match c.streams.iter().position(|s| s == to) {
            Some(0) => return Err(Error::Invalid(format!("{to} is what uploads publish to: promote to a later stream"))),
            Some(i) => &c.streams[i - 1],
            None => return Err(Error::NotFound(format!("no environment '{to}' in channel '{channel}': {}", c.streams.join(", ")))),
        };
        if version.is_some() && arch.is_none() {
            return Err(Error::Invalid("name the architecture when choosing a version".into()));
        }
        let targets: Vec<_> = c.arches.iter().filter(|a| arch.is_none_or(|v| v == *a)).collect();
        if targets.is_empty() { return Err(Error::NotFound("no such architecture".into())); }
        let _lock = self.lock();
        let mut states = Vec::new();
        for a in targets {
            let dir = self.dir(channel, a);
            let index = load(&dir)?;
            let chosen = index.promotions.get(prior).and_then(|history| match version {
                Some(v) => history.iter().rev().find(|p| p.version == v),
                None => history.last(),
            }).ok_or_else(|| Error::Conflict(format!("{a} version has not been in {prior}")))?.version;
            if !index.versions.iter().any(|v| v.number == chosen) {
                return Err(Error::Conflict(format!("{a} version {chosen} is no longer kept")));
            }
            states.push((a.clone(), dir, index, chosen));
        }
        let mut result = BTreeMap::new();
        for (arch, dir, mut index, chosen) in states {
            let history = index.promotions.entry(to.into()).or_default();
            let promotion = if let Some(last) = history.last().filter(|p| p.version == chosen) {
                last.clone()
            } else {
                let p = AptPromotion { version: chosen, serial: history.last().map_or(1, |p| p.serial + 1),
                    promoted_at: chrono::Utc::now().to_rfc3339(), promoted_by: by.into() };
                history.push(p.clone());
                retire(&mut index, &c.streams[0], c.keep_builds);
                save(&dir, &index)?;
                if c.keep_builds.is_some() { sweep(&dir, &index); }
                p
            };
            result.insert(arch, promotion);
        }
        Ok(result)
    }

    pub fn views(&self, channel: &str) -> std::result::Result<Vec<AptView>, Error> {
        let c = self.channel(channel)?;
        let mut out = Vec::new();
        for arch in &c.arches {
            let i = load(&self.dir(channel, arch))?;
            let streams = c.streams.iter()
                .map(|s| (s.clone(), i.promotions.get(s).and_then(|v| v.last()).cloned()))
                .collect();
            out.push(AptView { channel: channel.into(), arch: arch.clone(), signing_key: c.key.fingerprint().into(), streams });
        }
        Ok(out)
    }

    pub fn packages(&self, channel: &str, env: &str, arch: &str) -> std::result::Result<Vec<DebRecord>, Error> {
        let dir = self.checked_dir(channel, env, arch)?;
        let i = load(&dir)?;
        Ok(current(&i, env)?.packages.clone())
    }

    pub fn public_key(&self, channel: &str) -> std::result::Result<&str, Error> {
        Ok(self.channel(channel)?.key.public_armored())
    }

    pub fn export(&self, channel: &str, env: &str, arch: &str) -> std::result::Result<Export, Error> {
        let c = self.channel(channel)?;
        if env == c.streams[0] { return Err(Error::Invalid(format!("{env} is not promoted content: export a later stream"))); }
        let dir = self.checked_dir(channel, env, arch)?;
        let i = load(&dir)?;
        let version = current(&i, env)?;
        let serial = i.promotions.get(env).and_then(|p| p.last()).context("missing promotion")?.serial;
        let root = dir.join("versions").join(&version.id);
        let mut files = Vec::new();
        for p in &version.packages { files.push(p.path.clone()); }
        let dist = format!("dists/{channel}");
        let binary = format!("main/binary-{}/Packages", deb_arch(arch));
        for path in [format!("{dist}/{binary}"), format!("{dist}/{binary}.gz"), format!("{dist}/Release"), format!("{dist}/Release.gpg")] {
            files.push(path);
        }
        files.sort();
        #[derive(Serialize)]
        struct Entry { path: String, sha256: String, size: u64 }
        let listed: Vec<Entry> = files.iter().map(|path| -> Result<Entry> {
            let bytes = std::fs::read(root.join(path))?;
            Ok(Entry { path: path.clone(), sha256: hex::encode(Sha256::digest(&bytes)), size: bytes.len() as u64 })
        }).collect::<Result<_>>()?;
        let manifest = serde_json::json!({
            "format": "stormstar-apt-export/1", "channel": channel, "arch": arch,
            "environment": env, "version": version.number, "serial": serial,
            "signing_key": c.key.fingerprint(), "files": listed, "packages": version.packages,
        });
        let mut json = serde_json::to_vec_pretty(&manifest)?;
        json.push(b'\n');
        let signature = c.key.sign_detached(&json)?;
        let tmp = self.root.join(format!("{}.tar", Uuid::new_v4()));
        let out = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&tmp)?;
        std::fs::remove_file(&tmp)?;
        let mut tar = tar::Builder::new(std::io::BufWriter::new(out));
        let prefix = format!("{channel}/{arch}/apt");
        append(&mut tar, &format!("{prefix}/export.json"), &json)?;
        append(&mut tar, &format!("{prefix}/export.json.asc"), signature.as_bytes())?;
        append(&mut tar, &format!("{prefix}/KEY.gpg"), c.key.public_armored().as_bytes())?;
        for path in &files {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(std::fs::metadata(root.join(path))?.len());
            tar.append_data(&mut header, format!("{prefix}/{path}"), std::fs::File::open(root.join(path))?)?;
        }
        let mut file = tar.into_inner()?.into_inner().map_err(|e| e.into_error())?;
        let size = std::io::Seek::stream_position(&mut file)?;
        std::io::Seek::rewind(&mut file)?;
        Ok(Export { file, size, version: version.number, serial,
            file_name: format!("{channel}-{arch}-{env}-apt-{serial}.tar") })
    }

    pub fn resolve(&self, channel: &str, env: &str, arch: &str, path: &str) -> std::result::Result<PathBuf, Error> {
        let dir = self.checked_dir(channel, env, arch)?;
        if path.split('/').any(|s| s.is_empty() || s.starts_with('.') || s.contains('\\') || s.contains('\0')) {
            return Err(Error::NotFound("no such APT file".into()));
        }
        let i = load(&dir)?;
        let history = i.promotions.get(env).ok_or_else(|| Error::NotFound(format!("nothing in {env}")))?;
        history.iter().rev().take(SERVED_BACK).filter_map(|p| i.versions.iter().find(|v| v.number == p.version))
            .map(|v| dir.join("versions").join(&v.id).join(path))
            .find(|p| p.is_file()).ok_or_else(|| Error::NotFound(format!("no such APT file: {path}")))
    }

    fn checked_dir(&self, channel: &str, env: &str, arch: &str) -> std::result::Result<PathBuf, Error> {
        let c = self.channel(channel)?;
        if !c.arches.iter().any(|a| a == arch) || !c.streams.iter().any(|s| s == env) {
            return Err(Error::NotFound("no such APT channel path".into()));
        }
        Ok(self.dir(channel, arch))
    }
}

/// The newest `keep` builds of each package, by upload, in the order of Packages.
fn newest(mut packages: Vec<DebRecord>, keep: Option<u32>) -> Vec<DebRecord> {
    if let Some(keep) = keep {
        packages.sort_by_cached_key(|p| std::cmp::Reverse((chrono::DateTime::parse_from_rfc3339(&p.uploaded_at).ok(), p.version.clone())));
        let mut seen: HashMap<String, u32> = HashMap::new();
        packages.retain(|p| {
            let count = seen.entry(p.name.clone()).or_default();
            *count += 1;
            *count <= keep
        });
    }
    packages.sort_by(|a, b| (&a.name, &a.version, &a.arch).cmp(&(&b.name, &b.version, &b.arch)));
    packages
}

/// Drop the versions no stream serves or lately served, and the packages no
/// remaining version holds. True when it dropped any.
fn retire(index: &mut Index, first: &str, keep: Option<u32>) -> bool {
    let Some(keep) = keep else { return false };
    let mut kept = HashSet::new();
    for (stream, history) in &index.promotions {
        let back = if stream == first { SERVED_BACK.max(keep as usize) } else { SERVED_BACK };
        kept.extend(history.iter().rev().take(back).map(|p| p.version));
    }
    let before = index.versions.len();
    index.versions.retain(|v| kept.contains(&v.number));
    if index.versions.len() == before { return false; }
    let used: HashSet<&str> = index.versions.iter().flat_map(|v| &v.packages).map(|p| p.path.as_str()).collect();
    let (packages, gone): (Vec<_>, Vec<_>) =
        std::mem::take(&mut index.packages).into_iter().partition(|p| used.contains(p.path.as_str()));
    index.packages = packages;
    index.retired.extend(gone.into_iter().map(|p| Retired {
        name: p.name, version: p.version, arch: p.arch, source_commit: p.source_commit,
    }));
    true
}

/// Remove the version directories and pool files the saved index does not
/// name. What cannot be removed is logged and tried again the next time.
fn sweep(dir: &Path, index: &Index) {
    let versions: HashSet<&str> = index.versions.iter().map(|v| v.id.as_str()).collect();
    let pool: HashSet<&str> = index.packages.iter().filter_map(|p| p.path.strip_prefix("pool/main/")).collect();
    for (place, named) in [("versions", versions), ("pool/main", pool)] {
        let Ok(entries) = std::fs::read_dir(dir.join(place)) else { continue };
        for entry in entries.flatten().filter(|e| !e.file_name().to_str().is_some_and(|n| named.contains(n))) {
            let path = entry.path();
            let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            if let Err(e) = removed { tracing::error!("removing {}: {e}", path.display()); }
        }
    }
}

/// Whether a deb of architecture `deb` belongs in the repository for `arch`.
fn goes_to(deb: &str, arch: &str) -> bool { deb == "all" || deb == deb_arch(arch) }

fn deb_arch(arch: &str) -> &str { if arch == "x86_64" { "amd64" } else { "arm64" } }

fn append<W: std::io::Write>(tar: &mut tar::Builder<W>, path: &str, data: &[u8]) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(data.len() as u64);
    tar.append_data(&mut header, path, data)?;
    Ok(())
}

fn load(dir: &Path) -> Result<Index> {
    match std::fs::read(dir.join("index.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
        Err(e) => Err(e.into()),
    }
}

fn save(dir: &Path, index: &Index) -> Result<()> {
    let tmp = dir.join(format!("index-{}.tmp", Uuid::new_v4()));
    write_synced(&tmp, &serde_json::to_vec(index)?)?;
    std::fs::rename(tmp, dir.join("index.json"))?;
    sync_dir(dir)
}

fn current<'a>(i: &'a Index, env: &str) -> std::result::Result<&'a Version, Error> {
    let number = i.promotions.get(env).and_then(|p| p.last()).ok_or_else(|| Error::NotFound(format!("nothing in {env}")))?.version;
    i.versions.iter().find(|v| v.number == number).ok_or_else(|| Error::Internal(anyhow::anyhow!("APT version {number} is missing")))
}

fn stage(dir: &Path, channel: &str, arch: &str, version: &Version, key: &ChannelKey) -> Result<()> {
    let root = dir.join("versions").join(&version.id);
    std::fs::create_dir(&root)?;
    let result = (|| -> Result<()> {
        for package in &version.packages {
            let to = root.join(&package.path);
            std::fs::create_dir_all(to.parent().context("pool path")?)?;
            link_or_copy(&dir.join(&package.path), &to)?;
        }
        let binary = format!("main/binary-{}/Packages", deb_arch(arch));
        let dist = root.join("dists").join(channel);
        let packages_path = dist.join(&binary);
        std::fs::create_dir_all(packages_path.parent().context("Packages path")?)?;
        let mut text = String::new();
        for p in &version.packages {
            text.push_str(&format!("Package: {}\nVersion: {}\nArchitecture: {}\nFilename: {}\nSize: {}\nSHA256: {}\nDescription: {}\nX-Stormstar-Source-Repo: {}\nX-Stormstar-Source-Commit: {}\n\n",
                p.name, p.version, p.arch, p.path, p.size, p.sha256, p.description, p.source_repo, p.source_commit));
        }
        write_synced(&packages_path, text.as_bytes())?;
        use std::io::Write;
        let mut zip = GzEncoder::new(Vec::new(), Compression::default());
        zip.write_all(text.as_bytes())?;
        let compressed = zip.finish()?;
        write_synced(&packages_path.with_file_name("Packages.gz"), &compressed)?;
        let entries = [(binary.clone(), text.into_bytes()), (format!("{binary}.gz"), compressed)];
        let mut release = format!("Origin: StormStar\nLabel: {channel}\nSuite: {channel}\nCodename: {channel}\nArchitectures: {}\nComponents: main\nDate: {}\nSHA256:\n",
            deb_arch(arch), chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S UTC"));
        for (path, bytes) in &entries {
            release.push_str(&format!(" {} {} {}\n", hex::encode(Sha256::digest(bytes)), bytes.len(), path));
        }
        write_synced(&dist.join("Release"), release.as_bytes())?;
        write_synced(&dist.join("Release.gpg"), key.sign_detached(release.as_bytes())?.as_bytes())?;
        sync_dir(&dist)?;
        sync_dir(&root)?;
        Ok(())
    })();
    if result.is_err() { let _ = std::fs::remove_dir_all(&root); }
    result
}

struct ParsedDeb { name: String, version: String, arch: String, description: String }

fn parse_deb(path: &Path) -> Result<ParsedDeb> {
    let mut file = std::fs::File::open(path)?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == b"!<arch>\n", "missing ar archive header");
    let mut marker = false;
    let mut payload = false;
    let mut control = None;
    loop {
        let mut header = [0u8; 60];
        match file.read_exact(&mut header) {
            Ok(()) => {},
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        anyhow::ensure!(&header[58..] == b"`\n", "invalid ar member");
        let name = std::str::from_utf8(&header[..16])?.trim().trim_end_matches('/');
        let size: usize = std::str::from_utf8(&header[48..58])?.trim().parse()?;
        anyhow::ensure!(size <= 64 * 1024 * 1024, "ar member too large");
        let mut bytes = vec![0u8; size];
        file.read_exact(&mut bytes)?;
        if size % 2 == 1 { let mut pad = [0]; file.read_exact(&mut pad)?; }
        match name {
            "debian-binary" => { marker = bytes == b"2.0\n"; },
            "control.tar.gz" => { control = Some(bytes); },
            n if n.starts_with("data.tar.") => { payload = true; },
            _ => {},
        }
    }
    anyhow::ensure!(marker, "unsupported deb version");
    anyhow::ensure!(payload, "data.tar is missing");
    let control = control.context("control.tar.gz is missing")?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&control[..]));
    let mut fields = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() == Path::new("control") || entry.path()?.as_ref() == Path::new("./control") {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(':') { fields.insert(k.to_string(), v.trim().to_string()); }
            }
            break;
        }
    }
    let get = |name: &str| -> Result<String> {
        let value = fields.get(name).context(format!("{name} is missing"))?;
        anyhow::ensure!(!value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\'), "invalid {name}");
        Ok(value.clone())
    };
    let name = get("Package")?;
    let version = get("Version")?;
    let arch = get("Architecture")?;
    anyhow::ensure!(matches!(arch.as_str(), "amd64" | "arm64" | "all"), "unsupported architecture");
    let description = fields.get("Description").map(|v| v.trim()).filter(|v| !v.is_empty()).unwrap_or(&name).to_string();
    Ok(ParsedDeb { name, version, arch, description })
}
