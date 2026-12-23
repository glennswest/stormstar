//! Channels: the repositories of our own packages.
//!
//! A channel has a repository and a content view per architecture. An upload
//! is signed with the channel's key and published at once as a new version in
//! the channel's first stream (Library, or dev); a person or a pipeline
//! promotes a version to each later one (Test and then Prod, or stable).
//! See docs/channels.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Context;
use native_db::Database;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::comps::{self, Group};
use super::signing::ChannelKey;
use super::snapshot::{self, Cleanup, Member};
use crate::config::{ChannelConfig, Config};
use crate::db::models::*;

/// The lifecycle environments of the server, in order. A channel's streams are
/// these unless it configures its own.
const ENVIRONMENTS: [&str; 3] = ["Library", "Test", "Prod"];
/// Where uploads are recorded as published from, and by.
const STORMSTAR: &str = "stormstar";
/// Versions an environment still serves files of after a promotion, so a dnf
/// that read the older `repomd.xml` can finish.
const SERVED_BACK: usize = 4;

/// Why a channel operation did not happen.
#[derive(Debug)]
pub enum Error {
    NotFound(String),
    Invalid(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Self {
        Error::Internal(e.into())
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Every row of a model, in either kind of transaction.
macro_rules! rows {
    ($tx:expr, $model:ty) => {
        $tx.scan().primary::<$model>()?.all()?.collect::<std::result::Result<Vec<$model>, _>>()
    };
}

/// The promotions of a content view into an environment, oldest first.
macro_rules! promotions {
    ($tx:expr, $cv:expr, $env:expr) => {
        $tx.scan()
            .primary::<Promotion>()?
            .start_with(Promotion::prefix($cv, $env))?
            .collect::<std::result::Result<Vec<Promotion>, _>>()
    };
}

pub struct Channels {
    db: Arc<Database<'static>>,
    data_dir: PathBuf,
    channels: Vec<Channel>,
    /// The lifecycle environments that have a row, for the streams named so.
    environments: Vec<Environment>,
    managed: HashSet<String>,
    /// One writer at a time: a version is made from the one before it.
    write: Mutex<()>,
}

struct Channel {
    name: String,
    key: ChannelKey,
    arches: Vec<ChannelArch>,
    /// In order; never empty. Uploads are published in the first.
    streams: Vec<Environment>,
    keep_builds: Option<u32>,
}

impl Channel {
    fn stream(&self, label: &str) -> Result<(usize, &Environment)> {
        self.streams.iter().enumerate().find(|(_, s)| s.label == label).ok_or_else(|| {
            let names: Vec<&str> = self.streams.iter().map(|s| s.label.as_str()).collect();
            Error::NotFound(format!("no environment '{label}' in channel '{}': {}", self.name, names.join(", ")))
        })
    }
}

struct ChannelArch {
    arch: String,
    repo_id: String,
    cv_id: String,
}

#[derive(Clone)]
struct Environment {
    /// What promotions are recorded under: the lifecycle environment's id, or
    /// `stream-<label>` for a stream of a channel's own. Those have no
    /// lifecycle environment: ordinary content views do not go through them.
    id: String,
    label: String,
}

/// A file as it was sent. It is removed when this is dropped.
pub struct Incoming {
    pub file: PathBuf,
    /// Lowercase hex, already checked against the bytes.
    pub sha256: String,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Most packages one build may hold.
const MAX_BUILD: usize = 4096;

impl Incoming {
    /// The packages of a build that was sent as one tar, beside it.
    pub fn unpack(&self) -> Result<Vec<Incoming>> {
        use std::io::{Read, Write};

        let invalid = |e: std::io::Error| Error::Invalid(format!("not a tar of packages: {e}"));
        let mut archive = tar::Archive::new(std::fs::File::open(&self.file)?);
        let mut out = Vec::new();
        for entry in archive.entries().map_err(invalid)? {
            let mut entry = entry.map_err(invalid)?;
            match entry.header().entry_type() {
                tar::EntryType::Regular => {}
                tar::EntryType::Directory => continue,
                other => return Err(Error::Invalid(format!("a build is a tar of plain files, not {other:?}"))),
            }
            if out.len() == MAX_BUILD {
                return Err(Error::Invalid(format!("a build may hold at most {MAX_BUILD} packages")));
            }
            // Its name says nothing that the package does not.
            let mut package =
                Incoming { file: self.file.with_file_name(format!("{}.part", Uuid::new_v4())), sha256: String::new() };
            let mut file = std::fs::File::create(&package.file)?;
            let mut hasher = Sha256::new();
            let mut left = entry.size();
            let mut buffer = vec![0; 1 << 16];
            while left > 0 {
                let n = entry.read(&mut buffer).map_err(invalid)?;
                if n == 0 {
                    return Err(Error::Invalid("the build's tar is cut short".into()));
                }
                hasher.update(&buffer[..n]);
                file.write_all(&buffer[..n])?;
                left = left.saturating_sub(n as u64);
            }
            package.sha256 = hex::encode(hasher.finalize());
            out.push(package);
        }
        Ok(out)
    }
}

/// What the uploader says about a build's packages.
#[derive(Debug, Clone)]
pub struct UploadMeta {
    pub source_repo: String,
    pub source_commit: String,
    pub build_id: String,
    pub uploaded_by: String,
}

/// A package in a channel, with where it came from.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PackageView {
    pub name: String,
    pub epoch: String,
    pub version: String,
    pub release: String,
    pub arch: String,
    /// Path under the repository's root.
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub source_repo: String,
    pub source_commit: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub build_id: String,
    pub upload_sha256: String,
    pub uploaded_at: String,
    pub signing_key: String,
}

/// What an upload published: every package of it, in one version.
#[derive(Debug, Serialize)]
pub struct Uploaded<T> {
    /// False when all of it was already in every architecture.
    pub created: bool,
    pub packages: Vec<T>,
    /// Architecture → the version in the channel's first stream that holds it.
    pub library: BTreeMap<String, u32>,
}

/// What an upload of package groups published.
#[derive(Debug, Serialize)]
pub struct Grouped {
    /// False when the channel had these bytes already.
    pub created: bool,
    pub sha256: String,
    pub groups: Vec<Group>,
    /// Packages the groups name that the channel has none of: another
    /// repository's, or a mistake.
    pub not_in_channel: Vec<String>,
    /// Architecture → the version in the channel's first stream.
    pub library: BTreeMap<String, u32>,
}

/// Where the groups of a channel's first stream come from.
#[derive(Debug, Serialize)]
pub struct GroupsView {
    pub sha256: String,
    pub source_repo: String,
    pub source_commit: String,
    pub uploaded_by: String,
    pub uploaded_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentView {
    pub environment: String,
    pub version: u32,
    pub version_id: String,
    pub serial: u64,
    pub packages: u64,
    pub promoted_at: String,
    pub promoted_by: String,
}

#[derive(Debug, Serialize)]
pub struct ArchView {
    pub arch: String,
    pub latest_version: u32,
    pub environments: Vec<EnvironmentView>,
}

#[derive(Debug, Serialize)]
pub struct ChannelView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_builds: Option<u32>,
    pub signing_key: String,
    pub environments: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<GroupsView>,
    pub arches: Vec<ArchView>,
}

#[derive(Debug, Serialize)]
pub struct Promoted {
    pub arch: String,
    pub environment: String,
    pub version: u32,
    pub serial: u64,
    /// False when the environment already served this version.
    pub changed: bool,
}

/// A file of an export, as its manifest lists it.
#[derive(Debug, Serialize)]
struct ExportFile {
    path: String,
    sha256: String,
    size: u64,
}

/// `export.json`. docs/export-format.md is the contract with stormchannel.
#[derive(Debug, Serialize)]
struct ExportManifest<'a> {
    format: &'static str,
    channel: &'a str,
    arch: &'a str,
    environment: &'a str,
    version: u32,
    version_id: &'a str,
    serial: u64,
    published_at: &'a str,
    promoted_at: &'a str,
    signing_key: &'a str,
    files: Vec<ExportFile>,
    packages: Vec<PackageView>,
}

/// An export ready to be read.
pub struct Export {
    /// Already unlinked: the space goes when this is closed.
    pub file: std::fs::File,
    pub size: u64,
    pub version: u32,
    pub serial: u64,
    pub file_name: String,
}

/// A version whose files are on disk and whose rows are not written yet.
struct Staged {
    version: ContentViewVersion,
    dir: PathBuf,
}

/// A package of an upload on its way into the channel.
struct Arrived<'a> {
    incoming: &'a Incoming,
    package: Package,
    /// Indexes of the channel's architectures it goes to.
    targets: Vec<usize>,
    /// Those that do not hold it.
    missing: Vec<usize>,
    /// The package where it is held.
    present: Option<(Package, PackageProvenance)>,
}

impl Channels {
    /// Open the configured channels, making what is missing: the key, the
    /// environments, a repository and content view per architecture, and an
    /// empty first version, so dnf can use a channel before its first upload.
    pub fn open(db: Arc<Database<'static>>, config: &Config) -> anyhow::Result<Self> {
        let data_dir = PathBuf::from(&config.data_dir);
        let mut this = Self {
            db,
            data_dir,
            channels: Vec::new(),
            environments: Vec::new(),
            managed: HashSet::new(),
            write: Mutex::new(()),
        };
        if config.channels.is_empty() {
            return Ok(this);
        }
        let organization = config.organization.as_deref().unwrap_or("Default");
        let org_id = this.ensure_environments(organization)?;
        for channel in &config.channels {
            let opened = this
                .open_channel(channel, &org_id)
                .with_context(|| format!("channel '{}'", channel.name))?;
            this.channels.push(opened);
        }
        this.publish_first_versions().map_err(|e| match e {
            Error::Internal(e) => e,
            other => anyhow::anyhow!("{other:?}"),
        })?;
        Ok(this)
    }

    fn ensure_environments(&mut self, organization: &str) -> anyhow::Result<String> {
        let rw = self.db.rw_transaction()?;
        let orgs: Vec<Organization> = rows!(rw, Organization)?;
        let org_id = match orgs.into_iter().find(|o| o.name == organization) {
            Some(org) => org.id,
            None => {
                let label = organization.to_lowercase().replace(' ', "_");
                let org = Organization::new(organization, &label);
                let id = org.id.clone();
                rw.insert(org)?;
                id
            }
        };
        let mut existing: Vec<LifecycleEnvironment> = rows!(rw, LifecycleEnvironment)?;
        let mut prior: Option<String> = None;
        for (position, name) in ENVIRONMENTS.iter().enumerate() {
            let env = match existing.iter().position(|e| e.name == *name) {
                Some(i) => existing.swap_remove(i),
                None => {
                    let env = LifecycleEnvironment::new(&org_id, name, position as u32, prior.as_deref());
                    rw.insert(env.clone())?;
                    env
                }
            };
            prior = Some(env.id.clone());
            self.managed.insert(env.id.clone());
            self.environments.push(Environment { id: env.id, label: name.to_lowercase() });
        }
        rw.commit()?;
        self.managed.insert(org_id.clone());
        Ok(org_id)
    }

    fn open_channel(&mut self, config: &ChannelConfig, org_id: &str) -> anyhow::Result<Channel> {
        anyhow::ensure!(is_channel_name(&config.name), "a channel name is a-z, 0-9 and '-'");
        anyhow::ensure!(
            self.channels.iter().all(|c| c.name != config.name),
            "configured twice"
        );
        anyhow::ensure!(!config.arches.is_empty(), "no architectures");
        for (i, arch) in config.arches.iter().enumerate() {
            anyhow::ensure!(
                matches!(arch.as_str(), "x86_64" | "aarch64"),
                "architecture '{arch}' is not x86_64 or aarch64"
            );
            anyhow::ensure!(!config.arches[..i].contains(arch), "architecture '{arch}' listed twice");
        }
        check_streams(&config.streams)?;
        anyhow::ensure!(config.keep_builds != Some(0), "keep_builds is at least 1");
        let streams = config
            .streams
            .iter()
            .map(|label| match self.environments.iter().find(|e| e.label == *label) {
                Some(environment) => environment.clone(),
                None => Environment { id: format!("stream-{label}"), label: label.clone() },
            })
            .collect();
        let key_path = match &config.signing_key_file {
            Some(path) => {
                let path = PathBuf::from(path);
                // A configured key that is missing is a mistake, not a first start.
                anyhow::ensure!(path.exists(), "signing_key_file {} does not exist", path.display());
                path
            }
            None => self.data_dir.join("keys").join(format!("{}.asc", config.name)),
        };
        let key = ChannelKey::load_or_generate(&key_path, &config.name, config.key_bits)?;

        let rw = self.db.rw_transaction()?;
        let products: Vec<Product> = rows!(rw, Product)?;
        let product_id = match products.into_iter().find(|p| p.name == config.name) {
            Some(product) => product.id,
            None => {
                let product = Product::new(org_id, &config.name, &config.name);
                let id = product.id.clone();
                rw.insert(product)?;
                id
            }
        };
        self.managed.insert(product_id.clone());

        let repos: Vec<Repository> = rows!(rw, Repository)?;
        let views: Vec<ContentView> = rows!(rw, ContentView)?;
        let mut arches = Vec::new();
        for arch in &config.arches {
            let name = format!("{}-{arch}", config.name);
            let repo_id = match repos.iter().find(|r| r.product_id == product_id && r.name == name) {
                Some(repo) => {
                    anyhow::ensure!(repo.url.is_empty(), "repository '{name}' mirrors an upstream");
                    repo.id.clone()
                }
                None => {
                    let mut repo = Repository::new(&product_id, &name, "");
                    repo.arch = arch.clone();
                    let id = repo.id.clone();
                    rw.insert(repo)?;
                    id
                }
            };
            let cv_id = match views.iter().find(|v| v.name == name) {
                Some(view) => {
                    anyhow::ensure!(
                        view.repo_ids == [repo_id.clone()],
                        "content view '{name}' holds other repositories"
                    );
                    view.id.clone()
                }
                None => {
                    let mut view = ContentView::new(org_id, &name);
                    view.repo_ids = vec![repo_id.clone()];
                    let id = view.id.clone();
                    rw.insert(view)?;
                    id
                }
            };
            self.managed.insert(repo_id.clone());
            self.managed.insert(cv_id.clone());
            arches.push(ChannelArch { arch: arch.clone(), repo_id, cv_id });
        }
        rw.commit()?;
        tracing::info!("Channel '{}' ({}), key {}", config.name, config.arches.join(", "), key.fingerprint());
        Ok(Channel { name: config.name.clone(), key, arches, streams, keep_builds: config.keep_builds })
    }

    fn publish_first_versions(&self) -> Result<()> {
        let _lock = self.lock();
        for channel in &self.channels {
            let groups = self.groups(channel)?;
            for arch in &channel.arches {
                let view = self.view(&arch.cv_id)?;
                if view.latest_version == 0 {
                    let staged = self.stage(channel, arch, &view, &[], groups.as_ref())?;
                    let mut guard = Cleanup(vec![staged.dir.clone()]);
                    let rw = self.db.rw_transaction()?;
                    self.record(&rw, channel, arch, staged.version)?;
                    rw.commit()?;
                    guard.0.clear();
                } else {
                    let r = self.db.r_transaction()?;
                    let first = &channel.streams[0];
                    if promotions!(r, &arch.cv_id, &first.id)?.is_empty() {
                        return Err(Error::Internal(anyhow::anyhow!(
                            "channel '{}' was made with another first stream than '{}': that cannot change",
                            channel.name, first.label
                        )));
                    }
                }
            }
            self.tidy(channel);
        }
        Ok(())
    }

    /// A panic while holding the lock leaves nothing half written: rows are
    /// one transaction, and files without rows are not served.
    fn lock(&self) -> MutexGuard<'_, ()> {
        self.write.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The ids of the objects channels are made of. Only channel operations
    /// may change them.
    pub fn managed(&self) -> &HashSet<String> {
        &self.managed
    }

    fn channel(&self, name: &str) -> Result<&Channel> {
        self.channels
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| Error::NotFound(format!("no channel '{name}'")))
    }

    fn view(&self, cv_id: &str) -> Result<ContentView> {
        let r = self.db.r_transaction()?;
        r.get()
            .primary::<ContentView>(cv_id.to_string())?
            .ok_or_else(|| Error::NotFound(format!("content view {cv_id} is gone")))
    }

    fn version_dir(&self, version_id: &str) -> PathBuf {
        self.data_dir.join("cv_versions").join(version_id)
    }

    fn repo_dir(&self, repo_id: &str) -> PathBuf {
        self.data_dir.join("repos").join(repo_id)
    }

    /// The packages of a repository with their provenance, by file name.
    fn packages(&self, repo_id: &str) -> Result<Vec<(Package, PackageProvenance)>> {
        let r = self.db.r_transaction()?;
        let all: Vec<Package> = rows!(r, Package)?;
        let mut out = Vec::new();
        for package in all.into_iter().filter(|p| p.repo_id == repo_id) {
            let provenance = r
                .get()
                .primary::<PackageProvenance>(package.id.clone())?
                .with_context(|| format!("{} has no provenance", package.nevra()))?;
            out.push((package, provenance));
        }
        out.sort_by_key(|(p, _)| p.filename());
        Ok(out)
    }

    // ── Upload ──────────────────────────────────────────────────────

    /// Sign a build's RPMs and publish them to the first stream, as one version
    /// of each architecture: all of them, or none. A noarch package goes to
    /// every architecture. A package is never replaced: the same upload again
    /// changes nothing, other bytes under its name are refused.
    pub fn upload(&self, channel: &str, files: &[Incoming], meta: &UploadMeta) -> Result<Uploaded<PackageView>> {
        let channel = self.channel(channel)?;
        check_meta(meta)?;
        if files.is_empty() {
            return Err(Error::Invalid("no packages in the build".into()));
        }
        let mut arrived: Vec<Arrived<'_>> = Vec::with_capacity(files.len());
        let mut names = HashSet::new();
        for incoming in files {
            let package = describe(&parse_rpm(&incoming.file)?)?;
            if !names.insert(package.filename()) {
                return Err(Error::Invalid(format!("{} is in the build twice", package.filename())));
            }
            let targets: Vec<usize> = (0..channel.arches.len())
                .filter(|i| package.arch == "noarch" || channel.arches[*i].arch == package.arch)
                .collect();
            if targets.is_empty() {
                return Err(Error::Invalid(format!(
                    "architecture '{}' is not in channel '{}'",
                    package.arch, channel.name
                )));
            }
            arrived.push(Arrived { incoming, package, targets, missing: Vec::new(), present: None });
        }
        for i in 0..channel.arches.len() {
            let names = arrived.iter().filter(|a| a.targets.contains(&i)).map(|a| a.package.name.as_str());
            check_kept(names, channel.keep_builds)?;
        }

        let _lock = self.lock();
        for (i, arch) in channel.arches.iter().enumerate() {
            let held: HashMap<String, (Package, PackageProvenance)> =
                self.packages(&arch.repo_id)?.into_iter().map(|held| (held.0.filename(), held)).collect();
            let r = self.db.r_transaction()?;
            for a in arrived.iter_mut().filter(|a| a.targets.contains(&i)) {
                let filename = a.package.filename();
                let refused = match held.get(&filename) {
                    Some((p, from))
                        if from.upload_sha256 == a.incoming.sha256 && from.source_commit == meta.source_commit =>
                    {
                        a.present = Some((p.clone(), from.clone()));
                        continue;
                    }
                    Some((_, from)) => format!(
                        "is already in '{}' for {}, from commit {} with sha256 {}",
                        channel.name, arch.arch, from.source_commit, from.upload_sha256
                    ),
                    None => {
                        let key = RetiredPackage::key(&arch.repo_id, &filename);
                        match r.get().primary::<RetiredPackage>(key)? {
                            Some(old) => format!(
                                "was in '{}' for {}, from commit {}, and was retired",
                                channel.name, arch.arch, old.source_commit
                            ),
                            None => {
                                a.missing.push(i);
                                continue;
                            }
                        }
                    }
                };
                return Err(Error::Conflict(format!(
                    "{filename} {refused}: a package is never replaced, raise its release"
                )));
            }
        }

        let created = arrived.iter().any(|a| !a.missing.is_empty());
        if created {
            self.add(channel, &mut arrived, meta)?;
            self.tidy(channel);
        }
        let mut library = BTreeMap::new();
        for (i, arch) in channel.arches.iter().enumerate() {
            if arrived.iter().any(|a| a.targets.contains(&i)) {
                library.insert(arch.arch.clone(), self.view(&arch.cv_id)?.latest_version);
            }
        }
        let packages = arrived
            .iter()
            .map(|a| a.present.as_ref().map(|(p, from)| package_view(p, from)))
            .collect::<Option<Vec<_>>>()
            .context("no architecture took a package")?;
        Ok(Uploaded { created, packages, library })
    }

    /// Sign one RPM into a file of its own, and say so in its row.
    fn sign(&self, channel: &Channel, incoming: &Incoming, package: &mut Package) -> Result<PathBuf> {
        let mut rpm = parse_rpm(&incoming.file)?;
        channel.key.sign_rpm(&mut rpm)?;
        rpm.verify_signature(rpm::signature::pgp::Verifier::load_from_asc(channel.key.public_armored())?)
            .context("checking the signature just made")?;
        let mut signed = Vec::new();
        rpm.write(&mut signed)?;
        package.sha256 = hex::encode(Sha256::digest(&signed));
        package.size = signed.len() as u64;
        let path = self.data_dir.join("uploads").join(format!("{}.signed", Uuid::new_v4()));
        snapshot::write_synced(&path, &signed)?;
        Ok(path)
    }

    /// Put each package in the repositories that miss it and publish each
    /// one's new version, in one transaction.
    fn add(&self, channel: &Channel, arrived: &mut [Arrived<'_>], meta: &UploadMeta) -> Result<()> {
        let mut signed = Cleanup::default();
        let mut guard = Cleanup::default();
        let mut added: Vec<Vec<(Package, PackageProvenance)>> = channel.arches.iter().map(|_| Vec::new()).collect();
        for a in arrived.iter_mut().filter(|a| !a.missing.is_empty()) {
            let source = match &a.present {
                // An architecture was added to the channel since: the same signed file.
                Some((p, _)) => {
                    a.package.sha256 = p.sha256.clone();
                    a.package.size = p.size;
                    self.repo_dir(&p.repo_id).join(&p.local_path)
                }
                None => {
                    let path = self.sign(channel, a.incoming, &mut a.package)?;
                    signed.0.push(path.clone());
                    path
                }
            };
            let upload_size = std::fs::metadata(&a.incoming.file)?.len();
            for i in &a.missing {
                let repo_id = &channel.arches[*i].repo_id;
                let mut package = a.package.clone();
                package.id = Uuid::new_v4().to_string();
                package.repo_id = repo_id.clone();
                package.download_size = package.size;
                let dest = self.repo_dir(repo_id).join(&package.local_path);
                let parent = dest.parent().context("a package path has a directory")?;
                std::fs::create_dir_all(parent)?;
                // What an interrupted upload left has no row, and is not linked to.
                let _ = std::fs::remove_file(&dest);
                snapshot::link_or_copy(&source, &dest)?;
                guard.0.push(dest.clone());
                snapshot::sync_dir(parent)?;
                let provenance = PackageProvenance {
                    id: package.id.clone(),
                    repo_id: repo_id.clone(),
                    source_repo: meta.source_repo.clone(),
                    source_commit: meta.source_commit.clone(),
                    build_id: meta.build_id.clone(),
                    upload_sha256: a.incoming.sha256.clone(),
                    upload_size,
                    sha256: package.sha256.clone(),
                    signing_key: channel.key.fingerprint().to_string(),
                    uploaded_by: meta.uploaded_by.clone(),
                    uploaded_at: package.created_at.clone(),
                };
                a.present = Some((package.clone(), provenance.clone()));
                added[*i].push((package, provenance));
            }
        }

        let groups = self.groups(channel)?;
        let mut staged = Vec::new();
        for (target, packages) in channel.arches.iter().zip(added).filter(|(_, packages)| !packages.is_empty()) {
            let view = self.view(&target.cv_id)?;
            let version = self.stage(channel, target, &view, &packages, groups.as_ref())?;
            guard.0.push(version.dir.clone());
            staged.push((target, packages, version));
        }

        let rw = self.db.rw_transaction()?;
        for (target, packages, version) in staged {
            let old = rw
                .get()
                .primary::<Repository>(target.repo_id.clone())?
                .context("the channel's repository is gone")?;
            let mut repo = old.clone();
            for (package, provenance) in packages {
                repo.package_count += 1;
                repo.downloaded_package_count += 1;
                repo.total_size_bytes += package.size;
                repo.downloaded_size_bytes += package.size;
                rw.insert(package)?;
                rw.insert(provenance)?;
            }
            rw.update(old, repo)?;
            self.record(&rw, channel, target, version.version)?;
        }
        rw.commit()?;
        guard.0.clear();
        for a in arrived.iter().filter(|a| !a.missing.is_empty()) {
            tracing::info!(
                "Channel '{}': {} from {}@{} by '{}'",
                channel.name, a.package.filename(), meta.source_repo, meta.source_commit, meta.uploaded_by
            );
        }
        Ok(())
    }

    // ── Groups ──────────────────────────────────────────────────────

    fn groups(&self, channel: &Channel) -> Result<Option<ChannelGroups>> {
        Ok(self.db.r_transaction()?.get().primary::<ChannelGroups>(channel.name.clone())?)
    }

    /// Replace the channel's package groups and publish a version with them in
    /// every architecture's first stream. They stay in each version after it,
    /// and reach a later stream as packages do: with the version.
    pub fn set_groups(&self, channel: &str, file: &Incoming, meta: &UploadMeta) -> Result<Grouped> {
        let channel = self.channel(channel)?;
        check_meta(meta)?;
        if std::fs::metadata(&file.file)?.len() > comps::MAX_SIZE {
            return Err(Error::Invalid(format!("a comps file may be at most {} bytes", comps::MAX_SIZE)));
        }
        let invalid = |e: String| Error::Invalid(format!("not a usable comps file: {e}"));
        let xml = String::from_utf8(std::fs::read(&file.file)?).map_err(|e| invalid(e.to_string()))?;
        let groups = comps::parse(&xml).map_err(invalid)?.groups;

        let _lock = self.lock();
        let old = self.groups(channel)?;
        let created = old.as_ref().is_none_or(|old| old.sha256 != file.sha256);
        if created {
            let new = ChannelGroups {
                channel: channel.name.clone(),
                comps: xml,
                sha256: file.sha256.clone(),
                source_repo: meta.source_repo.clone(),
                source_commit: meta.source_commit.clone(),
                build_id: meta.build_id.clone(),
                uploaded_by: meta.uploaded_by.clone(),
                uploaded_at: chrono::Utc::now().to_rfc3339(),
            };
            let mut guard = Cleanup::default();
            let mut staged = Vec::new();
            for arch in &channel.arches {
                let version = self.stage(channel, arch, &self.view(&arch.cv_id)?, &[], Some(&new))?;
                guard.0.push(version.dir);
                staged.push((arch, version.version));
            }
            let rw = self.db.rw_transaction()?;
            for (arch, version) in staged {
                self.record(&rw, channel, arch, version)?;
            }
            match old {
                Some(old) => rw.update(old, new)?,
                None => rw.insert(new)?,
            }
            rw.commit()?;
            guard.0.clear();
            tracing::info!(
                "Channel '{}': {} groups from {}@{} by '{}'",
                channel.name, groups.len(), meta.source_repo, meta.source_commit, meta.uploaded_by
            );
            self.tidy(channel);
        }

        let mut held = HashSet::new();
        let mut library = BTreeMap::new();
        for arch in &channel.arches {
            held.extend(self.packages(&arch.repo_id)?.into_iter().map(|(p, _)| p.name));
            library.insert(arch.arch.clone(), self.view(&arch.cv_id)?.latest_version);
        }
        let named: BTreeSet<&String> = groups.iter().flat_map(|g| &g.packages).collect();
        let not_in_channel = named.into_iter().filter(|name| !held.contains(*name)).cloned().collect();
        Ok(Grouped { created, sha256: file.sha256.clone(), groups, not_in_channel, library })
    }

    // ── Publish ─────────────────────────────────────────────────────

    /// Build the next version of an architecture on disk: what its repository
    /// holds and `extra`, as far as the channel keeps them, with its groups.
    fn stage(
        &self,
        channel: &Channel,
        arch: &ChannelArch,
        view: &ContentView,
        extra: &[(Package, PackageProvenance)],
        groups: Option<&ChannelGroups>,
    ) -> Result<Staged> {
        let held = self.packages(&arch.repo_id)?;
        let repo_dir = self.repo_dir(&arch.repo_id);
        let members: Vec<Member> = newest(held.iter().chain(extra).map(|(p, _)| p), channel.keep_builds)
            .into_iter()
            .map(|p| Member {
                source: repo_dir.join(&p.local_path),
                href: p.local_path.clone(),
                sha256: p.sha256.clone(),
                size: p.size,
                file_time: chrono::DateTime::parse_from_rfc3339(&p.created_at).map_or(0, |t| t.timestamp()),
            })
            .collect();
        let version = ContentViewVersion {
            id: Uuid::new_v4().to_string(),
            cv_id: view.id.clone(),
            version: view.latest_version + 1,
            package_count: members.len() as u64,
            errata_count: 0,
            repo_ids: view.repo_ids.clone(),
            published_at: chrono::Utc::now().to_rfc3339(),
        };
        let dir = self.version_dir(&version.id);
        let comps = groups.map(|g| g.comps.as_str());
        snapshot::build(&dir, &members, comps, &channel.key, chrono::Utc::now().timestamp())?;
        Ok(Staged { version, dir })
    }

    /// Write a staged version's rows: the version, its view, and its arrival
    /// in the channel's first stream.
    fn record(
        &self,
        rw: &native_db::transaction::RwTransaction<'_>,
        channel: &Channel,
        arch: &ChannelArch,
        version: ContentViewVersion,
    ) -> Result<()> {
        let old = rw
            .get()
            .primary::<ContentView>(arch.cv_id.clone())?
            .context("the channel's content view is gone")?;
        let mut view = old.clone();
        view.latest_version = version.version;
        rw.update(old, view)?;
        let first = &channel.streams[0];
        let serial = promotions!(rw, &arch.cv_id, &first.id)?.last().map_or(0, |p| p.serial) + 1;
        rw.insert(Promotion::new(&arch.cv_id, &first.id, serial, &version, STORMSTAR))?;
        rw.insert(version)?;
        Ok(())
    }

    // ── Retention ───────────────────────────────────────────────────

    /// Remove what the channel no longer keeps. The work before it is done
    /// and stays done: a failure here is logged, and the next upload,
    /// promotion or start tries again. The caller holds the lock.
    fn tidy(&self, channel: &Channel) {
        if let Err(e) = self.retire(channel).and_then(|()| self.remove_pending()) {
            tracing::error!("Channel '{}': removing old builds: {e:?}", channel.name);
        }
    }

    /// Drop the rows of the versions no stream serves or lately served, and of
    /// the packages no remaining version holds.
    fn retire(&self, channel: &Channel) -> Result<()> {
        let Some(keep) = channel.keep_builds else { return Ok(()) };
        for arch in &channel.arches {
            let rw = self.db.rw_transaction()?;
            // Every stream there are promotions into, configured now or not.
            let history: Vec<Promotion> = rw
                .scan()
                .primary::<Promotion>()?
                .start_with(format!("{}:", arch.cv_id))?
                .collect::<std::result::Result<_, _>>()?;
            let mut served: HashMap<&str, usize> = HashMap::new();
            let mut kept = HashSet::new();
            for promotion in history.iter().rev() {
                let back = if promotion.env_id == channel.streams[0].id {
                    SERVED_BACK.max(keep as usize)
                } else {
                    SERVED_BACK
                };
                let count = served.entry(&promotion.env_id).or_default();
                *count += 1;
                if *count <= back {
                    kept.insert(promotion.version_id.clone());
                }
            }

            let versions: Vec<ContentViewVersion> = rows!(rw, ContentViewVersion)?;
            let (kept, dropped): (Vec<_>, Vec<_>) =
                versions.into_iter().filter(|v| v.cv_id == arch.cv_id).partition(|v| kept.contains(&v.id));
            if dropped.is_empty() {
                continue;
            }
            let dirs: Vec<PathBuf> = kept.iter().map(|v| self.version_dir(&v.id)).collect();
            // Without its files nobody can say what a version needs.
            if let Some(gone) = dirs.iter().find(|d| !d.is_dir()) {
                return Err(Error::Internal(anyhow::anyhow!("{} is missing", gone.display())));
            }
            let versions = dropped.len();
            for version in dropped {
                rw.insert(PendingRemoval { path: format!("cv_versions/{}", version.id) })?;
                rw.remove(version)?;
            }

            let packages: Vec<Package> = rows!(rw, Package)?;
            let (mut count, mut size, mut retired) = (0, 0, 0);
            'packages: for package in packages.into_iter().filter(|p| p.repo_id == arch.repo_id) {
                for dir in &dirs {
                    if dir.join(&package.local_path).try_exists()? {
                        count += 1;
                        size += package.size;
                        continue 'packages;
                    }
                }
                let from = rw
                    .get()
                    .primary::<PackageProvenance>(package.id.clone())?
                    .with_context(|| format!("{} has no provenance", package.nevra()))?;
                rw.insert(RetiredPackage {
                    id: RetiredPackage::key(&arch.repo_id, &package.filename()),
                    source_commit: from.source_commit.clone(),
                    upload_sha256: from.upload_sha256.clone(),
                    retired_at: chrono::Utc::now().to_rfc3339(),
                })?;
                rw.insert(PendingRemoval { path: format!("repos/{}/{}", arch.repo_id, package.local_path) })?;
                rw.remove(from)?;
                rw.remove(package)?;
                retired += 1;
            }
            let old = rw
                .get()
                .primary::<Repository>(arch.repo_id.clone())?
                .context("the channel's repository is gone")?;
            let mut repo = old.clone();
            repo.package_count = count;
            repo.downloaded_package_count = count;
            repo.total_size_bytes = size;
            repo.downloaded_size_bytes = size;
            rw.update(old, repo)?;
            rw.commit()?;
            tracing::info!("Channel '{}': {} retired {versions} versions, {retired} packages", channel.name, arch.arch);
        }
        Ok(())
    }

    /// Remove the files whose rows are gone.
    fn remove_pending(&self) -> Result<()> {
        let pending: Vec<PendingRemoval> = {
            let r = self.db.r_transaction()?;
            rows!(r, PendingRemoval)?
        };
        for removal in &pending {
            let path = self.data_dir.join(&removal.path);
            let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            match removed {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(Error::Internal(anyhow::anyhow!("{}: {e}", path.display())));
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            let rw = self.db.rw_transaction()?;
            for removal in pending {
                rw.remove(removal)?;
            }
            rw.commit()?;
        }
        Ok(())
    }

    // ── Promote ─────────────────────────────────────────────────────

    /// Move `to` to a version the environment before it has served: its
    /// current one, or the one named (which is how a bad version is backed
    /// out). Without `arch`, every architecture moves, or none does.
    pub fn promote(
        &self,
        channel: &str,
        to: &str,
        arch: Option<&str>,
        version: Option<u32>,
        by: &str,
    ) -> Result<Vec<Promoted>> {
        let channel = self.channel(channel)?;
        let (position, target) = channel.stream(to)?;
        let Some(prior) = position.checked_sub(1).map(|i| &channel.streams[i]) else {
            return Err(Error::Invalid(format!("{to} is what uploads publish to: promote to a later stream")));
        };
        if version.is_some() && arch.is_none() {
            return Err(Error::Invalid("versions are per architecture: name the arch with the version".into()));
        }
        let arches: Vec<&ChannelArch> =
            channel.arches.iter().filter(|a| arch.is_none_or(|want| a.arch == want)).collect();
        if arches.is_empty() {
            return Err(Error::NotFound(format!(
                "channel '{}' has no architecture '{}'",
                channel.name,
                arch.unwrap_or_default()
            )));
        }

        let _lock = self.lock();
        let rw = self.db.rw_transaction()?;
        let mut out = Vec::new();
        for a in arches {
            let before = promotions!(rw, &a.cv_id, &prior.id)?;
            let chosen = match version {
                None => before.last(),
                Some(v) => before.iter().rev().find(|p| p.version == v),
            };
            let Some(chosen) = chosen else {
                return Err(Error::Conflict(match version {
                    Some(v) => format!("{} version {v} has not been in {}", a.arch, prior.label),
                    None => format!("{} has nothing in {}", a.arch, prior.label),
                }));
            };
            let current = promotions!(rw, &a.cv_id, &target.id)?.pop();
            let serial = match &current {
                Some(c) if c.version_id == chosen.version_id => {
                    out.push(Promoted {
                        arch: a.arch.clone(),
                        environment: target.label.clone(),
                        version: c.version,
                        serial: c.serial,
                        changed: false,
                    });
                    continue;
                }
                Some(c) => c.serial + 1,
                None => 1,
            };
            let row = rw
                .get()
                .primary::<ContentViewVersion>(chosen.version_id.clone())?
                .ok_or_else(|| {
                    Error::Conflict(format!("{} version {} is no longer kept", a.arch, chosen.version))
                })?;
            rw.insert(Promotion::new(&a.cv_id, &target.id, serial, &row, by))?;
            out.push(Promoted {
                arch: a.arch.clone(),
                environment: target.label.clone(),
                version: row.version,
                serial,
                changed: true,
            });
        }
        rw.commit()?;
        for p in out.iter().filter(|p| p.changed) {
            tracing::info!(
                "Channel '{}': {} version {} is in {} (serial {}), by '{by}'",
                channel.name, p.arch, p.version, p.environment, p.serial
            );
        }
        self.tidy(channel);
        Ok(out)
    }

    // ── Read ────────────────────────────────────────────────────────

    pub fn list(&self) -> Result<Vec<ChannelView>> {
        self.channels.iter().map(|c| self.describe_channel(c)).collect()
    }

    pub fn show(&self, channel: &str) -> Result<ChannelView> {
        self.describe_channel(self.channel(channel)?)
    }

    fn describe_channel(&self, channel: &Channel) -> Result<ChannelView> {
        let r = self.db.r_transaction()?;
        let mut arches = Vec::new();
        for a in &channel.arches {
            let mut environments = Vec::new();
            for env in &channel.streams {
                let Some(p) = promotions!(r, &a.cv_id, &env.id)?.pop() else { continue };
                let packages = r
                    .get()
                    .primary::<ContentViewVersion>(p.version_id.clone())?
                    .map_or(0, |v| v.package_count);
                environments.push(EnvironmentView {
                    environment: env.label.clone(),
                    version: p.version,
                    version_id: p.version_id,
                    serial: p.serial,
                    packages,
                    promoted_at: p.promoted_at,
                    promoted_by: p.promoted_by,
                });
            }
            arches.push(ArchView {
                arch: a.arch.clone(),
                latest_version: self.view(&a.cv_id)?.latest_version,
                environments,
            });
        }
        Ok(ChannelView {
            name: channel.name.clone(),
            keep_builds: channel.keep_builds,
            signing_key: channel.key.fingerprint().to_string(),
            environments: channel.streams.iter().map(|e| e.label.clone()).collect(),
            groups: self.groups(channel)?.map(|g| GroupsView {
                sha256: g.sha256,
                source_repo: g.source_repo,
                source_commit: g.source_commit,
                uploaded_by: g.uploaded_by,
                uploaded_at: g.uploaded_at,
            }),
            arches,
        })
    }

    /// The packages an environment serves, with their provenance.
    pub fn contents(&self, channel: &str, env: &str, arch: &str) -> Result<Vec<PackageView>> {
        let channel = self.channel(channel)?;
        let (_, env) = channel.stream(env)?;
        let arch = find_arch(channel, arch)?;
        let current = self.current(arch, env)?;
        self.version_packages(arch, &current.version_id)
    }

    fn current(&self, arch: &ChannelArch, env: &Environment) -> Result<Promotion> {
        let r = self.db.r_transaction()?;
        promotions!(r, &arch.cv_id, &env.id)?
            .pop()
            .ok_or_else(|| Error::NotFound(format!("nothing has been promoted to {} for {}", env.label, arch.arch)))
    }

    /// A version's packages: those of the repository whose file the version has.
    fn version_packages(&self, arch: &ChannelArch, version_id: &str) -> Result<Vec<PackageView>> {
        let dir = self.version_dir(version_id);
        Ok(self
            .packages(&arch.repo_id)?
            .iter()
            .filter(|(p, _)| dir.join(&p.local_path).is_file())
            .map(|(p, from)| package_view(p, from))
            .collect())
    }

    pub fn public_key(&self, channel: &str) -> Result<&str> {
        Ok(self.channel(channel)?.key.public_armored())
    }

    /// The `.repo` file for an environment, for a server reached at `base`.
    pub fn repo_file(&self, channel: &str, env: &str, base: &str) -> Result<String> {
        let channel = self.channel(channel)?;
        let (position, env) = channel.stream(env)?;
        let name = &channel.name;
        // The last stream is the one to live on: it has the channel's own name.
        let id = if position + 1 == channel.streams.len() { name.clone() } else { format!("{name}-{}", env.label) };
        Ok(format!(
            "[{id}]\nname={name} ({env}) - $basearch\nbaseurl={base}/channels/{name}/{env}/$basearch/\nenabled=1\ngpgcheck=1\nrepo_gpgcheck=1\ngpgkey={base}/channels/{name}/RPM-GPG-KEY-{name}\nmetadata_expire=300\n",
            env = env.label
        ))
    }

    /// The file behind a path an environment serves. Files of the few versions
    /// before the current one are still found, under their own names.
    pub fn resolve(&self, channel: &str, env: &str, arch: &str, path: &str) -> Result<PathBuf> {
        let channel = self.channel(channel)?;
        let (_, env) = channel.stream(env)?;
        let arch = find_arch(channel, arch)?;
        let not_found = || Error::NotFound(format!("no such file: {path}"));
        // Only plain names: no "..", no empty segment, nothing hidden.
        if path.split('/').any(|s| s.is_empty() || s.starts_with('.') || s.contains('\\') || s.contains('\0')) {
            return Err(not_found());
        }
        let r = self.db.r_transaction()?;
        let history = promotions!(r, &arch.cv_id, &env.id)?;
        history
            .iter()
            .rev()
            .take(SERVED_BACK)
            .map(|p| self.version_dir(&p.version_id).join(path))
            .find(|file| file.is_file())
            .ok_or_else(not_found)
    }

    // ── Export ──────────────────────────────────────────────────────

    /// What an environment serves as one tar for the public upstream:
    /// the signed repository, its provenance and a signed manifest of both.
    pub fn export(&self, channel: &str, env: &str, arch: &str) -> Result<Export> {
        let channel = self.channel(channel)?;
        let (position, env) = channel.stream(env)?;
        if position == 0 {
            return Err(Error::Invalid(format!("{} is not promoted content: export a later stream", env.label)));
        }
        let arch = find_arch(channel, arch)?;
        let current = self.current(arch, env)?;
        let version = {
            let r = self.db.r_transaction()?;
            r.get()
                .primary::<ContentViewVersion>(current.version_id.clone())?
                .context("the version's row is gone")?
        };
        let dir = self.version_dir(&version.id);
        let mut paths = Vec::new();
        walk(&dir, &dir, &mut paths)?;
        paths.sort();
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let (sha256, size) = hash_file(&dir.join(&path))?;
            files.push(ExportFile { path, sha256, size });
        }
        let packages = self.version_packages(arch, &version.id)?;
        for package in &packages {
            // Never hand out bytes that are not the ones recorded at upload.
            let listed = files.iter().find(|f| f.path == package.path);
            if listed.is_none_or(|f| f.sha256 != package.sha256) {
                return Err(Error::Internal(anyhow::anyhow!(
                    "{} in version {} is not the file that was signed", package.path, version.version
                )));
            }
        }
        let manifest = ExportManifest {
            format: "stormstar-export/1",
            channel: &channel.name,
            arch: &arch.arch,
            environment: &env.label,
            version: version.version,
            version_id: &version.id,
            serial: current.serial,
            published_at: &version.published_at,
            promoted_at: &current.promoted_at,
            signing_key: channel.key.fingerprint(),
            files,
            packages,
        };
        let mut json = serde_json::to_vec_pretty(&manifest)?;
        json.push(b'\n');
        let signature = channel.key.sign_detached(&json)?;

        let root = format!("{}/{}", channel.name, arch.arch);
        let mtime = chrono::DateTime::parse_from_rfc3339(&version.published_at)
            .map_or(0, |t| t.timestamp().max(0) as u64);
        let tar_path = self.data_dir.join("uploads").join(format!("{}.tar", Uuid::new_v4()));
        let out = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&tar_path)?;
        std::fs::remove_file(&tar_path)?;
        let mut tar = tar::Builder::new(std::io::BufWriter::new(out));
        // The manifest first: a reader can check every file as it arrives.
        append(&mut tar, &format!("{root}/export.json"), &json, mtime)?;
        append(&mut tar, &format!("{root}/export.json.asc"), signature.as_bytes(), mtime)?;
        let key_name = format!("{root}/RPM-GPG-KEY-{}", channel.name);
        append(&mut tar, &key_name, channel.key.public_armored().as_bytes(), mtime)?;
        for f in &manifest.files {
            let mut header = tar_header(f.size, mtime);
            let reader = std::fs::File::open(dir.join(&f.path))?;
            tar.append_data(&mut header, format!("{root}/{}", f.path), reader)?;
        }
        let mut file = tar.into_inner()?.into_inner().map_err(|e| e.into_error())?;
        let size = std::io::Seek::stream_position(&mut file)?;
        std::io::Seek::rewind(&mut file)?;
        Ok(Export {
            file,
            size,
            version: version.version,
            serial: current.serial,
            file_name: format!("{}-{}-{}-{}.tar", channel.name, arch.arch, env.label, current.serial),
        })
    }
}

fn find_arch<'a>(channel: &'a Channel, arch: &str) -> Result<&'a ChannelArch> {
    channel
        .arches
        .iter()
        .find(|a| a.arch == arch)
        .ok_or_else(|| Error::NotFound(format!("channel '{}' has no architecture '{arch}'", channel.name)))
}

/// The newest `keep` builds of each package, by upload.
fn newest<'a>(packages: impl Iterator<Item = &'a Package>, keep: Option<u32>) -> Vec<&'a Package> {
    let mut all: Vec<&Package> = packages.collect();
    if let Some(keep) = keep {
        let uploaded = |p: &Package| chrono::DateTime::parse_from_rfc3339(&p.created_at).ok();
        all.sort_by_cached_key(|p| std::cmp::Reverse((uploaded(p), p.filename())));
        let mut seen: HashMap<&str, u32> = HashMap::new();
        all.retain(|p| {
            let count = seen.entry(&p.name).or_default();
            *count += 1;
            *count <= keep
        });
        all.sort_by_cached_key(|p| p.filename());
    }
    all
}

/// Refuse a build with more versions of a package than its channel keeps:
/// some of them would be gone at once.
pub(crate) fn check_kept<'a>(names: impl Iterator<Item = &'a str>, keep: Option<u32>) -> Result<()> {
    let Some(keep) = keep else { return Ok(()) };
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for name in names {
        let count = seen.entry(name).or_default();
        *count += 1;
        if *count > keep {
            return Err(Error::Invalid(format!("more than {keep} of '{name}' in one build: the channel keeps {keep}")));
        }
    }
    Ok(())
}

pub(crate) fn is_channel_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Streams are parts of URLs and repository ids, so named as channels are.
pub(crate) fn check_streams(streams: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!streams.is_empty(), "no streams");
    for (i, stream) in streams.iter().enumerate() {
        anyhow::ensure!(is_channel_name(stream), "a stream name is a-z, 0-9 and '-', not '{stream}'");
        // They stand beside the streams in the APT view.
        anyhow::ensure!(!matches!(stream.as_str(), "channel" | "arch"), "a stream cannot be named '{stream}'");
        anyhow::ensure!(!streams[..i].contains(stream), "stream '{stream}' listed twice");
    }
    Ok(())
}

pub(crate) fn check_meta(meta: &UploadMeta) -> Result<()> {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !(matches!(meta.source_commit.len(), 40 | 64) && hex(&meta.source_commit)) {
        return Err(Error::Invalid("the source commit is the full 40 (or 64) lowercase hex digits".into()));
    }
    let plain = |s: &str| s.len() <= 256 && s.bytes().all(|b| b.is_ascii_graphic());
    if meta.source_repo.is_empty() || !plain(&meta.source_repo) {
        return Err(Error::Invalid("the source repository is missing or not a plain name or URL".into()));
    }
    // It is handed on to the public upstream with the package.
    if meta.source_repo.contains('@') {
        return Err(Error::Invalid("the source repository must not carry credentials".into()));
    }
    if !plain(&meta.build_id) {
        return Err(Error::Invalid("the build id is not plain text".into()));
    }
    Ok(())
}

/// Read an uploaded RPM and check the digests it carries.
fn parse_rpm(file: &Path) -> Result<rpm::Package> {
    // The parser asserts on some malformed headers; an upload must not take
    // the request's thread with it.
    let parsed = std::panic::catch_unwind(|| -> std::result::Result<rpm::Package, rpm::Error> {
        let package = rpm::Package::open(file)?;
        package.verify_digests()?;
        Ok(package)
    });
    match parsed {
        Ok(Ok(package)) => Ok(package),
        Ok(Err(e)) => Err(Error::Invalid(format!("not a valid RPM: {e}"))),
        Err(_) => Err(Error::Invalid("not a valid RPM".into())),
    }
}

/// The package's row, without the fields that depend on where it goes.
fn describe(rpm: &rpm::Package) -> Result<Package> {
    let m = &rpm.metadata;
    if m.is_source_package() {
        return Err(Error::Invalid("a source RPM is not installable content".into()));
    }
    let invalid = |e: rpm::Error| Error::Invalid(format!("the RPM's header: {e}"));
    let mut package = Package {
        id: String::new(),
        repo_id: String::new(),
        name: m.get_name().map_err(invalid)?.to_string(),
        epoch: m.get_epoch().unwrap_or(0).to_string(),
        version: m.get_version().map_err(invalid)?.to_string(),
        release: m.get_release().map_err(invalid)?.to_string(),
        arch: m.get_arch().map_err(invalid)?.to_string(),
        summary: m.get_summary().unwrap_or_default().to_string(),
        sha256: String::new(),
        size: 0,
        location_href: String::new(),
        downloaded: true,
        local_path: String::new(),
        download_size: 0,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    // These become a file name and a URL.
    for part in [&package.name, &package.version, &package.release, &package.arch] {
        let fits = !part.is_empty()
            && !part.starts_with('.')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+~^-".contains(&b));
        if !fits {
            return Err(Error::Invalid(format!("'{part}' cannot be part of a package's file name")));
        }
    }
    package.local_path = super::download::rpm_local_path(&package);
    package.location_href = package.local_path.clone();
    Ok(package)
}

fn package_view(p: &Package, from: &PackageProvenance) -> PackageView {
    PackageView {
        name: p.name.clone(),
        epoch: p.epoch.clone(),
        version: p.version.clone(),
        release: p.release.clone(),
        arch: p.arch.clone(),
        path: p.local_path.clone(),
        sha256: p.sha256.clone(),
        size: p.size,
        source_repo: from.source_repo.clone(),
        source_commit: from.source_commit.clone(),
        build_id: from.build_id.clone(),
        upload_sha256: from.upload_sha256.clone(),
        uploaded_at: from.uploaded_at.clone(),
        signing_key: from.signing_key.clone(),
    }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(root, &path, out)?;
        } else {
            let relative = path.strip_prefix(root)?.to_str().context("a file name is not UTF-8")?;
            out.push(relative.to_string());
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> anyhow::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let size = std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok((hex::encode(hasher.finalize()), size))
}

fn tar_header(size: u64, mtime: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_mtime(mtime);
    header
}

fn append<W: std::io::Write>(tar: &mut tar::Builder<W>, path: &str, data: &[u8], mtime: u64) -> anyhow::Result<()> {
    let mut header = tar_header(data.len() as u64, mtime);
    tar.append_data(&mut header, path, data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(commit: &str, repo: &str) -> UploadMeta {
        UploadMeta {
            source_repo: repo.into(),
            source_commit: commit.into(),
            build_id: String::new(),
            uploaded_by: "t".into(),
        }
    }

    #[test]
    fn provenance_is_checked() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        assert!(check_meta(&meta(commit, "glennswest/ktest")).is_ok());
        assert!(check_meta(&meta(&commit[..12], "glennswest/ktest")).is_err());
        assert!(check_meta(&meta(&commit.to_uppercase(), "glennswest/ktest")).is_err());
        assert!(check_meta(&meta(commit, "")).is_err());
        assert!(check_meta(&meta(commit, "https://user:pw@host/x")).is_err());
    }

    #[test]
    fn stream_lists() {
        let check = |names: &[&str]| check_streams(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert!(check(&["dev", "stable"]).is_ok());
        assert!(check(&["library", "test", "prod"]).is_ok());
        let refused: [&[&str]; 5] = [&[], &["dev", "dev"], &["Dev"], &["a/b"], &["arch"]];
        for bad in refused {
            assert!(check(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_build_fits_what_its_channel_keeps() {
        let names = ["kernel", "module", "kernel"];
        assert!(check_kept(names.into_iter(), None).is_ok());
        assert!(check_kept(names.into_iter(), Some(2)).is_ok());
        assert!(check_kept(names.into_iter(), Some(1)).is_err());
    }

    #[test]
    fn channel_names() {
        assert!(is_channel_name("storm-rust"));
        for bad in ["", "-x", "Storm", "a/b", "..", "a b"] {
            assert!(!is_channel_name(bad), "{bad}");
        }
    }
}
