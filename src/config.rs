//! TOML configuration parsing.

use serde::{Deserialize, Serialize};

/// Top-level configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,

    #[serde(default = "default_data_dir")]
    pub data_dir: String,

    #[serde(default)]
    pub tls: Option<TlsConfig>,

    #[serde(default)]
    pub organization: Option<String>,

    #[serde(default)]
    pub log_level: Option<String>,

    #[serde(default = "default_download_concurrency")]
    pub download_concurrency: usize,

    /// The URL hosts reach this server at, for the `.repo` files it hands out.
    /// Without it, the request's own Host header is used.
    #[serde(default)]
    pub public_url: Option<String>,

    /// Channels of our own packages.
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,

    /// Mirrors of a distribution's repositories.
    #[serde(default)]
    pub mirrors: Vec<MirrorConfig>,

    /// Who may upload and promote.
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,

    /// Largest upload, in MiB: a package, or a build's packages together.
    #[serde(default = "default_max_upload_mib")]
    pub max_upload_mib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsConfig {
    pub cert: String,
    pub key: String,
    /// Serve TLS here and plain HTTP on the top-level `listen`. Without it,
    /// `listen` itself is TLS.
    #[serde(default)]
    pub listen: Option<String>,
}

/// A channel: one repository per architecture, promoted from stream to stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelConfig {
    pub name: String,
    #[serde(default = "default_arches")]
    pub arches: Vec<String>,
    /// The streams a version goes through, in order. An upload is published in
    /// the first at once; each later one moves only on a promotion from the
    /// one before it.
    #[serde(default = "default_streams")]
    pub streams: Vec<String>,
    /// Builds of each package the first stream keeps, by upload; older ones are
    /// removed once no stream serves them. Default: every one.
    #[serde(default)]
    pub keep_builds: Option<u32>,
    /// The channel's armored OpenPGP secret key. Default:
    /// `<data_dir>/keys/<name>.asc`, made on the first start.
    #[serde(default)]
    pub signing_key_file: Option<String>,
    /// Size of a key made here.
    #[serde(default = "default_key_bits")]
    pub key_bits: u32,
}

/// A mirror of a distribution: its repositories' metadata whole, a base set of
/// packages kept complete, and any other package from the first time it is
/// asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorConfig {
    pub name: String,
    #[serde(default = "default_arches")]
    pub arches: Vec<String>,
    /// The armored OpenPGP public key every package must be signed with.
    pub gpg_key: String,
    /// Groups and environments of the base set.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Packages of the base set, by name.
    #[serde(default)]
    pub packages: Vec<String>,
    /// How often upstream is asked for changes.
    #[serde(default = "default_sync_hours")]
    pub sync_hours: u32,
    /// Fetch nothing beyond the base once this much is held. Default: no limit.
    #[serde(default)]
    pub max_gib: Option<u64>,
    /// The release first, then its updates.
    pub repos: Vec<MirrorRepo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MirrorRepo {
    pub name: String,
    /// Where its `repodata` is; `$basearch` stands for the architecture.
    pub url: String,
    /// Other places with the same files, each tried when the one before it
    /// does not give a file. https, as `url`: they vouch for the metadata too.
    #[serde(default)]
    pub more_urls: Vec<String>,
}

/// What a token may do.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Right {
    Upload,
    Promote,
    /// Replace a channel's package groups.
    Groups,
}

/// An API token. Only its hash is configured; `stormstar token` makes both.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    pub name: String,
    pub sha256: String,
    pub can: Vec<Right>,
    /// Channels it is good for; empty means all.
    #[serde(default)]
    pub channels: Vec<String>,
    /// Source repositories its uploads may name; empty means any. One ending
    /// in `*` admits every name that starts with what is before it.
    #[serde(default)]
    pub source_repos: Vec<String>,
}

fn default_streams() -> Vec<String> {
    ["library", "test", "prod"].map(str::to_string).to_vec()
}

fn default_arches() -> Vec<String> {
    vec!["x86_64".to_string(), "aarch64".to_string()]
}

fn default_sync_hours() -> u32 {
    6
}

fn default_key_bits() -> u32 {
    4096
}

fn default_max_upload_mib() -> u64 {
    1024
}

fn default_listen() -> String {
    "0.0.0.0:8585".to_string()
}

fn default_data_dir() -> String {
    "/data/stormstar".to_string()
}

fn default_download_concurrency() -> usize {
    4
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            data_dir: default_data_dir(),
            tls: None,
            organization: None,
            log_level: None,
            download_concurrency: default_download_concurrency(),
            public_url: None,
            channels: Vec::new(),
            mirrors: Vec::new(),
            tokens: Vec::new(),
            max_upload_mib: default_max_upload_mib(),
        }
    }
}

impl Config {
    pub fn from_file(path: &str) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read config '{}': {e}", path))?;
        let config: Config = toml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("failed to parse config '{}': {e}", path))?;
        Ok(config)
    }

    /// Ensure data directories exist.
    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        let dirs = [
            &self.data_dir,
            &format!("{}/db", self.data_dir),
            &format!("{}/packages", self.data_dir),
            &format!("{}/repos", self.data_dir),
            &format!("{}/cv_versions", self.data_dir),
            &format!("{}/environments", self.data_dir),
            &format!("{}/uploads", self.data_dir),
        ];
        for dir in dirs {
            std::fs::create_dir_all(dir)
                .map_err(|e| anyhow::anyhow!("failed to create dir '{}': {e}", dir))?;
        }
        Ok(())
    }
}
