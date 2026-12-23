//! Mirrors of a distribution's repositories, for hosts without the internet.
//!
//! The metadata is upstream's own, whole, so dnf resolves here as it does
//! there. Of the packages, a base set with everything it may need is kept
//! complete; any other is fetched when it is first asked for, and kept. Every
//! package is checked against the metadata's checksum and the distribution's
//! OpenPGP key before a byte of it is served.
//!
//! On disk, under `<data_dir>/mirrors/<name>`:
//!   packages/<aa>/<sha256>.rpm                  checked packages
//!   <arch>/<repository>/<sha256 of repomd.xml>/ upstream's metadata at one time
//!   <arch>/state.json                           which of those are served
//!   <arch>/index-<id>.tsv                       path → package, of what is served

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::closure::{self, Entry, Names};
use super::snapshot::Cleanup;
use super::{channel, comps, repodata, snapshot};
use crate::config::{Config, MirrorConfig, MirrorRepo};

/// Metadata versions served: a dnf that read an older `repomd.xml` can finish.
const SERVED_BACK: usize = 3;
/// Packages fetched at once for hosts that wait for them.
const ON_DEMAND: usize = 8;
const MAX_REPOMD: u64 = 16 << 20;
const MAX_METADATA: u64 = 4 << 30;
/// Waits before a request is made again: among hundreds, one is dropped.
const AGAIN: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(2), Duration::from_secs(8)];
/// After a sync that failed.
const RETRY: Duration = Duration::from_secs(600);

/// Why a file is not served.
#[derive(Debug)]
pub enum Error {
    NotFound(String),
    /// Nothing has been synced yet.
    NotReady(String),
    /// The upstream did not give it, or gave something else.
    Upstream(String),
    Full(String),
    Internal(anyhow::Error),
}

pub struct Mirrors(Vec<Arc<Mirror>>);

pub struct Mirror {
    config: MirrorConfig,
    dir: PathBuf,
    client: reqwest::Client,
    concurrency: usize,
    /// By architecture; none until the first sync.
    live: RwLock<HashMap<String, Arc<Live>>>,
    checks: Mutex<BTreeMap<String, Check>>,
    syncing: tokio::sync::Mutex<()>,
    /// One fetch at a time for one package.
    fetching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    on_demand: tokio::sync::Semaphore,
    held: AtomicU64,
}

/// What is served for an architecture. `state.json` is this.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    /// Repository → checksums of its `repomd.xml`, the current one first.
    snapshots: BTreeMap<String, Vec<String>>,
    /// What the base was asked to hold.
    wanted: BTreeSet<String>,
    index: String,
    synced_at: String,
    base: BaseView,
}

struct Live {
    state: State,
    /// Repository → path → package.
    index: HashMap<String, HashMap<String, Listed>>,
}

struct Listed {
    sha256: String,
    size: u64,
    /// No longer in the current metadata.
    gone: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaseView {
    pub packages: usize,
    pub bytes: u64,
    /// Groups and packages asked for that upstream does not have.
    pub unknown: Vec<String>,
    /// Requirements no package of upstream's meets.
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
struct Check {
    checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MirrorView {
    pub name: String,
    pub repos: Vec<String>,
    /// Every package held, of all architectures.
    pub held_bytes: u64,
    pub arches: Vec<MirrorArchView>,
}

#[derive(Debug, Serialize)]
pub struct MirrorArchView {
    pub arch: String,
    /// When what is served was made; none before the first sync.
    pub synced_at: Option<String>,
    /// When upstream was last asked, and what went wrong then.
    pub checked_at: Option<String>,
    pub error: Option<String>,
    /// Repository → checksum of the `repomd.xml` served.
    pub repomd: BTreeMap<String, String>,
    pub base: Option<BaseView>,
}

impl Mirrors {
    pub fn open(config: &Config) -> Result<Self> {
        let mut mirrors: Vec<Arc<Mirror>> = Vec::new();
        for mirror in &config.mirrors {
            anyhow::ensure!(mirrors.iter().all(|m| m.config.name != mirror.name), "mirror '{}' twice", mirror.name);
            let opened = Mirror::open(config, mirror).with_context(|| format!("mirror '{}'", mirror.name))?;
            mirrors.push(Arc::new(opened));
        }
        Ok(Self(mirrors))
    }

    pub fn get(&self, name: &str) -> Result<&Arc<Mirror>, Error> {
        self.0.iter().find(|m| m.config.name == name).ok_or_else(|| Error::NotFound(format!("no mirror '{name}'")))
    }

    pub fn views(&self) -> Vec<MirrorView> {
        self.0.iter().map(|m| m.view()).collect()
    }

    /// Keep every mirror current, until dropped.
    pub async fn run(self: Arc<Self>) {
        futures::future::join_all(self.0.iter().map(|m| m.keep_current())).await;
    }
}

impl Mirror {
    fn open(config: &Config, mirror: &MirrorConfig) -> Result<Self> {
        anyhow::ensure!(channel::is_channel_name(&mirror.name), "a mirror name is a-z, 0-9 and '-'");
        anyhow::ensure!(!mirror.repos.is_empty() && !mirror.arches.is_empty(), "no repositories or no architectures");
        anyhow::ensure!(mirror.sync_hours > 0, "sync_hours is at least 1");
        for arch in &mirror.arches {
            anyhow::ensure!(matches!(arch.as_str(), "x86_64" | "aarch64"), "architecture '{arch}'");
        }
        let mut secure = true;
        for (i, repo) in mirror.repos.iter().enumerate() {
            anyhow::ensure!(channel::is_channel_name(&repo.name), "a repository name is a-z, 0-9 and '-'");
            anyhow::ensure!(mirror.repos[..i].iter().all(|r| r.name != repo.name), "repository '{}' twice", repo.name);
            let url = reqwest::Url::parse(&repo.url).with_context(|| format!("the URL of '{}'", repo.name))?;
            // Fedora does not sign its metadata: the connection is what vouches for it.
            let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
            anyhow::ensure!(url.scheme() == "https" || local, "the URL of '{}' is not https", repo.name);
            anyhow::ensure!(url.password().is_none(), "the URL of '{}' has a password in it", repo.name);
            secure &= url.scheme() == "https";
        }
        rpm::signature::pgp::Verifier::load_from_asc(&mirror.gpg_key).context("gpg_key is not an armored key")?;
        let dir = Path::new(&config.data_dir).join("mirrors").join(&mirror.name);
        std::fs::create_dir_all(dir.join("packages"))?;
        let mut live = HashMap::new();
        for arch in &mirror.arches {
            std::fs::create_dir_all(dir.join(arch))?;
            if let Some(read) = Live::read(&dir.join(arch)).with_context(|| format!("what is held for {arch}"))? {
                live.insert(arch.clone(), Arc::new(read));
            }
        }
        let mut held = 0;
        for shard in std::fs::read_dir(dir.join("packages"))? {
            for file in std::fs::read_dir(shard?.path())? {
                let file = file?;
                if file.path().extension().is_some_and(|e| e == "part") {
                    std::fs::remove_file(file.path())?;
                } else {
                    held += file.metadata()?.len();
                }
            }
        }
        let client = reqwest::Client::builder()
            .https_only(secure)
            .user_agent("stormstar")
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            config: mirror.clone(),
            dir,
            client,
            concurrency: config.download_concurrency.max(1),
            live: RwLock::new(live),
            checks: Mutex::default(),
            syncing: tokio::sync::Mutex::default(),
            fetching: Mutex::default(),
            on_demand: tokio::sync::Semaphore::new(ON_DEMAND),
            held: AtomicU64::new(held),
        })
    }

    async fn keep_current(self: &Arc<Self>) {
        loop {
            let mut wait = Duration::from_secs(u64::from(self.config.sync_hours) * 3600);
            for arch in &self.config.arches {
                if let Err(e) = self.sync(arch).await {
                    tracing::error!("Mirror '{}': {arch}: {e:#}", self.config.name);
                    wait = wait.min(RETRY);
                }
            }
            tokio::time::sleep(wait).await;
        }
    }

    fn live(&self, arch: &str) -> Option<Arc<Live>> {
        self.live.read().unwrap_or_else(|e| e.into_inner()).get(arch).cloned()
    }

    fn package_path(&self, sha256: &str) -> PathBuf {
        self.dir.join("packages").join(&sha256[..2]).join(format!("{sha256}.rpm"))
    }

    fn url(&self, repo: &MirrorRepo, arch: &str, path: &str) -> String {
        format!("{}/{path}", repo.url.replace("$basearch", arch).trim_end_matches('/'))
    }

    // ── Sync ────────────────────────────────────────────────────────

    /// Bring an architecture to upstream's present state: false when it was
    /// there already. The new metadata is served once every package of the
    /// base is here, so the base is complete at any time. A failure leaves
    /// what is served as it was.
    pub async fn sync(self: &Arc<Self>, arch: &str) -> Result<bool> {
        let _one = self.syncing.lock().await;
        let result = self.sync_arch(arch).await;
        let check = Check {
            checked_at: chrono::Utc::now().to_rfc3339(),
            error: result.as_ref().err().map(|e| format!("{e:#}")),
        };
        self.checks.lock().unwrap_or_else(|e| e.into_inner()).insert(arch.to_string(), check);
        result
    }

    async fn sync_arch(self: &Arc<Self>, arch: &str) -> Result<bool> {
        let before = self.live(arch);
        let mut heads: Vec<(String, Vec<u8>)> = Vec::new();
        for repo in &self.config.repos {
            let repomd = self.fetch_small(&self.url(repo, arch, "repodata/repomd.xml")).await?;
            heads.push((hex::encode(Sha256::digest(&repomd)), repomd));
        }
        let wanted: BTreeSet<String> = self
            .config
            .groups
            .iter()
            .map(|g| format!("@{}", g.trim_start_matches('@')))
            .chain(self.config.packages.iter().cloned())
            .collect();
        let served = |repo: &MirrorRepo| Some(before.as_ref()?.state.snapshots.get(&repo.name)?.first()?.clone());
        let same = self.config.repos.iter().zip(&heads).all(|(repo, (sha256, _))| served(repo).as_ref() == Some(sha256));
        if same && before.as_ref().is_some_and(|b| b.state.wanted == wanted) {
            return Ok(false);
        }

        let mut dirs = Vec::new();
        for (repo, (sha256, repomd)) in self.config.repos.iter().zip(&heads) {
            let dir = self.dir.join(arch).join(&repo.name).join(sha256);
            if !dir.is_dir() {
                self.fetch_metadata(repo, arch, repomd, &dir)
                    .await
                    .with_context(|| format!("the metadata of '{}'", repo.name))?;
            }
            dirs.push(dir);
        }
        let plan = {
            let (dirs, arch, wanted) = (dirs.clone(), arch.to_string(), wanted.clone());
            tokio::task::spawn_blocking(move || Plan::make(&dirs, &arch, &wanted)).await??
        };

        // Fetch what the base lacks. One failure does not stop the others, so
        // the next attempt has less to do.
        let missing: Vec<(usize, Entry)> = plan
            .base
            .iter()
            .map(|(repo, entry)| (*repo, plan.entries[*repo][*entry].clone()))
            .filter(|(_, entry)| !self.package_path(&entry.sha256).is_file())
            .collect();
        tracing::info!(
            "Mirror '{}': {arch}: base of {} packages, {} to fetch",
            self.config.name, plan.base.len(), missing.len()
        );
        let results: Vec<Result<()>> = futures::stream::iter(missing)
            .map(|(repo, entry)| {
                let (this, arch) = (self.clone(), arch.to_string());
                async move {
                    this.fetch_package(repo, &arch, &entry).await.with_context(|| entry.href.clone())
                }
            })
            .buffer_unordered(self.concurrency)
            .collect()
            .await;
        let total = results.len();
        let mut failed = results.into_iter().filter_map(Result::err);
        if let Some(first) = failed.next() {
            return Err(first.context(format!("{} of {total} packages of the base failed; the first", failed.count() + 1)));
        }

        let this = self.clone();
        let arch = arch.to_string();
        tokio::task::spawn_blocking(move || this.serve(&arch, before.as_deref(), &heads, plan, wanted)).await??;
        Ok(true)
    }

    async fn fetch_small(&self, url: &str) -> Result<Vec<u8>> {
        for wait in AGAIN {
            match self.fetch_small_once(url).await {
                Err(e) if !is_final(&e) => tracing::warn!("Mirror '{}': {e:#}: again", self.config.name),
                done => return done,
            }
            tokio::time::sleep(wait).await;
        }
        self.fetch_small_once(url).await
    }

    async fn fetch_small_once(&self, url: &str) -> Result<Vec<u8>> {
        let response = self.client.get(url).send().await?.error_for_status()?;
        let mut out = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.try_next().await? {
            out.extend_from_slice(&chunk);
            anyhow::ensure!(out.len() as u64 <= MAX_REPOMD, "{url} is over {MAX_REPOMD} bytes");
        }
        Ok(out)
    }

    /// Every file a `repomd.xml` names, checked, and it: whole or not at all.
    async fn fetch_metadata(&self, repo: &MirrorRepo, arch: &str, repomd: &[u8], dir: &Path) -> Result<()> {
        let entries = repodata::parse_repomd(std::str::from_utf8(repomd)?)?;
        anyhow::ensure!(entries.iter().any(|e| e.data_type == "primary"), "its repomd.xml names no primary");
        let partial = dir.with_extension("part");
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(partial.join("repodata"))?;
        let mut guard = Cleanup(vec![partial.clone()]);
        for entry in &entries {
            let name = metadata_name(&entry.location).with_context(|| format!("its {} file", entry.data_type))?;
            let sha256 = entry.checksum.as_deref().unwrap_or_default().trim();
            anyhow::ensure!(closure::is_sha256(sha256), "the checksum of its {} is not a sha256", entry.data_type);
            let url = self.url(repo, arch, &entry.location);
            self.download(&url, &partial.join("repodata").join(name), sha256, MAX_METADATA).await?;
        }
        snapshot::write_synced(&partial.join("repodata/repomd.xml"), repomd)?;
        snapshot::sync_dir(&partial.join("repodata"))?;
        std::fs::rename(&partial, dir)?;
        guard.0.clear();
        Ok(())
    }

    /// Store what `url` answers at `path`, once it has this checksum.
    async fn download(&self, url: &str, path: &Path, sha256: &str, limit: u64) -> Result<u64> {
        for wait in AGAIN {
            match self.download_once(url, path, sha256, limit).await {
                Err(e) if !is_final(&e) => tracing::warn!("Mirror '{}': {e:#}: again", self.config.name),
                done => return done,
            }
            tokio::time::sleep(wait).await;
        }
        self.download_once(url, path, sha256, limit).await
    }

    async fn download_once(&self, url: &str, path: &Path, sha256: &str, limit: u64) -> Result<u64> {
        let response = self.client.get(url).send().await?.error_for_status()?;
        let mut file = tokio::fs::File::create(path).await?;
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = stream.try_next().await.with_context(|| url.to_string())? {
            size += chunk.len() as u64;
            anyhow::ensure!(size <= limit, "{url} is larger than the {limit} bytes it should be");
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        let found = hex::encode(hasher.finalize());
        anyhow::ensure!(found == sha256, "{url} has sha256 {found}, not {sha256}");
        Ok(size)
    }

    /// Fetch a package, unless it is here, and keep it once it is the one the
    /// metadata names and signed with the distribution's key.
    async fn fetch_package(&self, repo: usize, arch: &str, entry: &Entry) -> Result<()> {
        let path = self.package_path(&entry.sha256);
        let gate = {
            let mut fetching = self.fetching.lock().unwrap_or_else(|e| e.into_inner());
            fetching.entry(entry.sha256.clone()).or_default().clone()
        };
        let _one = gate.lock().await;
        let result = if path.is_file() { Ok(()) } else { self.fetch_new(repo, arch, entry, &path).await };
        // Whoever waits holds the gate already, and finds the file.
        self.fetching.lock().unwrap_or_else(|e| e.into_inner()).remove(&entry.sha256);
        result
    }

    async fn fetch_new(&self, repo: usize, arch: &str, entry: &Entry, path: &Path) -> Result<()> {
        let parent = path.parent().context("a package path has a directory")?;
        std::fs::create_dir_all(parent)?;
        let partial = parent.join(format!("{}.part", Uuid::new_v4()));
        let _guard = Cleanup(vec![partial.clone()]);
        let url = self.url(&self.config.repos[repo], arch, &entry.href);
        let size = self.download(&url, &partial, &entry.sha256, entry.size).await?;
        let (file, key) = (partial.clone(), self.config.gpg_key.clone());
        tokio::task::spawn_blocking(move || check_signature(&file, &key)).await??;
        std::fs::rename(&partial, path)?;
        snapshot::sync_dir(parent)?;
        self.held.fetch_add(size, Ordering::Relaxed);
        Ok(())
    }

    /// Switch an architecture to new metadata, and remove what nothing serves.
    fn serve(
        &self,
        arch: &str,
        before: Option<&Live>,
        heads: &[(String, Vec<u8>)],
        plan: Plan,
        wanted: BTreeSet<String>,
    ) -> Result<()> {
        let dir = self.dir.join(arch);
        let bytes = plan.base.iter().map(|(repo, entry)| plan.entries[*repo][*entry].size).sum();
        let base = BaseView {
            packages: plan.base.len(),
            bytes,
            unknown: plan.unknown,
            unresolved: plan.unresolved,
        };
        for unknown in &base.unknown {
            tracing::warn!("Mirror '{}': {arch}: upstream has no '{unknown}'", self.config.name);
        }
        let mut index = HashMap::new();
        let mut snapshots = BTreeMap::new();
        for ((repo, (sha256, _)), entries) in self.config.repos.iter().zip(heads).zip(plan.entries) {
            let mut listed: HashMap<String, Listed> = entries
                .into_iter()
                .map(|e| (e.href, Listed { sha256: e.sha256, size: e.size, gone: false }))
                .collect();
            // What is held stays there for one who pinned it, and what the
            // metadata before this named for a host still reading that.
            for (href, old) in before.and_then(|b| b.index.get(&repo.name)).into_iter().flatten() {
                if !listed.contains_key(href) && (!old.gone || self.package_path(&old.sha256).is_file()) {
                    listed.insert(href.clone(), Listed { sha256: old.sha256.clone(), size: old.size, gone: true });
                }
            }
            index.insert(repo.name.clone(), listed);
            let mut served = vec![sha256.clone()];
            let older = before.and_then(|b| b.state.snapshots.get(&repo.name)).into_iter().flatten();
            served.extend(older.filter(|s| *s != sha256).cloned());
            served.truncate(SERVED_BACK);
            snapshots.insert(repo.name.clone(), served);
        }
        let state = State {
            snapshots,
            wanted,
            index: format!("index-{}.tsv", Uuid::new_v4()),
            synced_at: chrono::Utc::now().to_rfc3339(),
            base,
        };
        tracing::info!(
            "Mirror '{}': {arch} is current: base of {} packages, {} MiB",
            self.config.name, state.base.packages, state.base.bytes >> 20
        );
        let live = Live { state, index };
        live.write(&dir)?;
        let old = self.live.write().unwrap_or_else(|e| e.into_inner()).insert(arch.to_string(), Arc::new(live));
        drop(old);
        if let Err(e) = self.tidy(arch) {
            tracing::error!("Mirror '{}': removing old metadata: {e:#}", self.config.name);
        }
        Ok(())
    }

    fn tidy(&self, arch: &str) -> Result<()> {
        let Some(live) = self.live(arch) else { return Ok(()) };
        for file in std::fs::read_dir(self.dir.join(arch))? {
            let path = file?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
            if name.starts_with("index-") && name != live.state.index {
                std::fs::remove_file(&path)?;
            }
            let Some(served) = live.state.snapshots.get(&name) else { continue };
            for snapshot in std::fs::read_dir(&path)? {
                let snapshot = snapshot?;
                if !served.iter().any(|s| snapshot.file_name() == s.as_str()) {
                    std::fs::remove_dir_all(snapshot.path())?;
                }
            }
        }
        Ok(())
    }

    // ── Serve ───────────────────────────────────────────────────────

    /// The file behind a path of a repository; a package that is not here is
    /// fetched first.
    pub async fn resolve(self: &Arc<Self>, repo: &str, arch: &str, path: &str) -> Result<PathBuf, Error> {
        let not_found = || Error::NotFound(format!("no such file: {path}"));
        let position = self.config.repos.iter().position(|r| r.name == repo).ok_or_else(not_found)?;
        if !self.config.arches.iter().any(|a| a == arch) {
            return Err(Error::NotFound(format!("mirror '{}' has no architecture '{arch}'", self.config.name)));
        }
        let live = self
            .live(arch)
            .ok_or_else(|| Error::NotReady(format!("mirror '{}' is still fetching its base", self.config.name)))?;
        if path.starts_with("repodata/") {
            let name = metadata_name(path).map_err(|_| not_found())?;
            let snapshots = live.state.snapshots.get(repo).ok_or_else(not_found)?;
            // Only the current repomd.xml; the files of the ones before too.
            let served = if name == "repomd.xml" { &snapshots[..1] } else { &snapshots[..] };
            return served
                .iter()
                .map(|s| self.dir.join(arch).join(repo).join(s).join("repodata").join(name))
                .find(|file| file.is_file())
                .ok_or_else(not_found);
        }
        let listed = live.index.get(repo).and_then(|index| index.get(path)).ok_or_else(not_found)?;
        let file = self.package_path(&listed.sha256);
        if file.is_file() {
            return Ok(file);
        }
        let held = self.held.load(Ordering::Relaxed);
        if self.config.max_gib.is_some_and(|max| held.saturating_add(listed.size) > max << 30) {
            tracing::error!("Mirror '{}' is full: {path} was not fetched", self.config.name);
            return Err(Error::Full(format!("mirror '{}' holds as much as it may: raise max_gib", self.config.name)));
        }
        let entry = Entry { href: path.to_string(), sha256: listed.sha256.clone(), size: listed.size };
        let (this, arch) = (self.clone(), arch.to_string());
        // A task of its own: a host that gives up finds the package next time.
        let fetched = tokio::spawn(async move {
            let _slot = this.on_demand.acquire().await?;
            this.fetch_package(position, &arch, &entry).await?;
            tracing::info!("Mirror '{}': fetched {}", this.config.name, entry.href);
            anyhow::Ok(())
        });
        match fetched.await {
            Ok(Ok(())) => Ok(file),
            Ok(Err(e)) => {
                tracing::error!("Mirror '{}': {path}: {e:#}", self.config.name);
                Err(Error::Upstream(format!("{path} is not held here, and upstream did not give it: {e:#}")))
            }
            Err(e) => Err(Error::Internal(e.into())),
        }
    }

    pub fn public_key(&self) -> &str {
        &self.config.gpg_key
    }

    /// The `.repo` file for all its repositories, for a server at `base`.
    pub fn repo_file(&self, base: &str) -> String {
        let mirror = &self.config.name;
        self.config
            .repos
            .iter()
            .map(|r| {
                format!(
                    "[{repo}]\nname={mirror} {repo} - $basearch\nbaseurl={base}/mirrors/{mirror}/{repo}/$basearch/\nenabled=1\ngpgcheck=1\nrepo_gpgcheck=0\ngpgkey={base}/mirrors/{mirror}/RPM-GPG-KEY-{mirror}\nmetadata_expire=3600\n",
                    repo = r.name
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn view(&self) -> MirrorView {
        let checks = self.checks.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let arches = self
            .config
            .arches
            .iter()
            .map(|arch| {
                let live = self.live(arch);
                let check = checks.get(arch);
                MirrorArchView {
                    arch: arch.clone(),
                    synced_at: live.as_ref().map(|l| l.state.synced_at.clone()),
                    checked_at: check.map(|c| c.checked_at.clone()),
                    error: check.and_then(|c| c.error.clone()),
                    repomd: live
                        .iter()
                        .flat_map(|l| &l.state.snapshots)
                        .filter_map(|(repo, s)| Some((repo.clone(), s.first()?.clone())))
                        .collect(),
                    base: live.as_ref().map(|l| l.state.base.clone()),
                }
            })
            .collect();
        MirrorView {
            name: self.config.name.clone(),
            repos: self.config.repos.iter().map(|r| r.name.clone()).collect(),
            held_bytes: self.held.load(Ordering::Relaxed),
            arches,
        }
    }
}

impl Live {
    fn read(dir: &Path) -> Result<Option<Self>> {
        let state: State = match std::fs::read(dir.join("state.json")) {
            Ok(data) => serde_json::from_slice(&data).context("state.json")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut index: HashMap<String, HashMap<String, Listed>> = HashMap::new();
        for line in BufReader::new(std::fs::File::open(dir.join(&state.index))?).lines() {
            let line = line?;
            let mut fields = line.splitn(5, '\t');
            let mut field = || fields.next().context("a line of the index is short");
            let (repo, sha256, size, gone, href) = (field()?, field()?, field()?, field()?, field()?);
            anyhow::ensure!(closure::is_sha256(sha256), "a line of the index has no checksum");
            index
                .entry(repo.to_string())
                .or_default()
                .insert(href.to_string(), Listed { sha256: sha256.into(), size: size.parse()?, gone: gone == "1" });
        }
        Ok(Some(Self { state, index }))
    }

    /// `state.json` last: it names the index that belongs to it.
    fn write(&self, dir: &Path) -> Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(dir.join(&self.state.index))?);
        for (repo, listed) in &self.index {
            for (href, l) in listed {
                writeln!(out, "{repo}\t{}\t{}\t{}\t{href}", l.sha256, l.size, u8::from(l.gone))?;
            }
        }
        out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        let partial = dir.join("state.json.part");
        snapshot::write_synced(&partial, &serde_json::to_vec_pretty(&self.state)?)?;
        std::fs::rename(&partial, dir.join("state.json"))?;
        snapshot::sync_dir(dir)
    }
}

/// What upstream's metadata says is there, and which of it is the base.
struct Plan {
    /// Of each repository, in the mirror's order.
    entries: Vec<Vec<Entry>>,
    base: BTreeSet<(usize, usize)>,
    unknown: Vec<String>,
    unresolved: Vec<String>,
}

impl Plan {
    fn make(dirs: &[PathBuf], arch: &str, wanted: &BTreeSet<String>) -> Result<Self> {
        let mut names = Names::default();
        let mut entries = Vec::new();
        let mut candidates = Vec::new();
        let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut environments: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for dir in dirs {
            let repomd = repodata::parse_repomd(&std::fs::read_to_string(dir.join("repodata/repomd.xml"))?)?;
            let open = |kind: &str| {
                repomd.iter().find(|e| e.data_type == kind).map(|e| open_xml(&dir.join(&e.location))).transpose()
            };
            let primary = open("primary")?.context("no primary")?;
            let (listed, packages) = closure::read_primary(primary, arch, &mut names)?;
            for entry in &listed {
                anyhow::ensure!(is_plain_path(&entry.href), "the location '{}' of a package", entry.href);
            }
            entries.push(listed);
            candidates.push(packages);
            if let Some(mut file) = open("group")? {
                let mut xml = String::new();
                file.read_to_string(&mut xml)?;
                let comps = comps::parse(&xml).map_err(|e| anyhow::anyhow!("its groups: {e}"))?;
                for group in comps.groups {
                    groups.entry(group.id).or_default().extend(group.installs);
                }
                for environment in comps.environments {
                    environments.entry(environment.id).or_default().extend(environment.groups);
                }
            }
        }

        let mut unknown = Vec::new();
        let mut roots = BTreeSet::new();
        for name in wanted {
            let Some(id) = name.strip_prefix('@') else {
                roots.insert(name.clone());
                continue;
            };
            let one = BTreeSet::from([id.to_string()]);
            let members = if groups.contains_key(id) { Some(&one) } else { environments.get(id) };
            match members {
                Some(members) => roots.extend(members.iter().filter_map(|g| groups.get(g)).flatten().cloned()),
                None => unknown.push(name.clone()),
            }
        }
        let base = closure::base(&candidates, &roots, &names);
        unknown.extend(base.unknown);
        Ok(Self { entries, base: base.packages, unknown, unresolved: base.unresolved })
    }
}

/// Whether the same request again would end the same: upstream answered that it
/// has no such file, or sent another one than it should. The connection, and a
/// server that is busy, are worth another try.
fn is_final(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<reqwest::Error>() {
        Some(e) => e.status().is_some_and(|s| s.is_client_error() && s != reqwest::StatusCode::TOO_MANY_REQUESTS),
        None => true,
    }
}

/// `repodata/<name>`, and nothing that leads elsewhere.
fn metadata_name(path: &str) -> Result<&str> {
    path.strip_prefix("repodata/")
        .filter(|name| !name.contains('/') && is_plain_path(name))
        .with_context(|| format!("'{path}' is not a file in repodata"))
}

fn is_plain_path(path: &str) -> bool {
    path.split('/').all(|part| !part.is_empty() && !part.starts_with('.'))
        && !path.contains(|c: char| c.is_control() || c == '\\')
}

/// Metadata as it was compressed, by its first bytes.
fn open_xml(path: &Path) -> Result<Box<dyn BufRead>> {
    let mut file = BufReader::new(std::fs::File::open(path).with_context(|| path.display().to_string())?);
    let start = file.fill_buf()?;
    Ok(if start.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Box::new(BufReader::with_capacity(1 << 17, zstd::stream::read::Decoder::with_buffer(file)?))
    } else if start.starts_with(&[0x1f, 0x8b]) {
        Box::new(BufReader::with_capacity(1 << 17, flate2::bufread::MultiGzDecoder::new(file)))
    } else {
        Box::new(file)
    })
}

/// The header's signature by `key`, and the payload's digest in that header.
fn check_signature(file: &Path, key: &str) -> Result<()> {
    // The parser asserts on some malformed headers.
    let checked = std::panic::catch_unwind(|| -> std::result::Result<(), rpm::Error> {
        let package = rpm::Package::open(file)?;
        package.verify_signature(rpm::signature::pgp::Verifier::load_from_asc(key)?)
    });
    match checked {
        Ok(result) => result.context("its signature"),
        Err(_) => anyhow::bail!("not a valid RPM"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_that_lead_elsewhere_are_refused() {
        assert_eq!(metadata_name("repodata/a-primary.xml.zst").unwrap(), "a-primary.xml.zst");
        for bad in ["a.xml", "repodata/", "repodata/../x", "repodata/a/b", "repodata/.x", "/repodata/x"] {
            assert!(metadata_name(bad).is_err(), "{bad}");
        }
        assert!(is_plain_path("Packages/b/bash-5.3-1.x86_64.rpm"));
        for bad in ["", "/etc/passwd", "a//b", "../a", "a/../b", "a\tb", "a\\b"] {
            assert!(!is_plain_path(bad), "{bad}");
        }
    }
}
