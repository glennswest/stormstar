//! `stormstar channel` and `stormstar token`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::{Config, Right, TokenConfig};

#[derive(Clone, Copy, clap::ValueEnum)]
enum Format { Rpm, Deb }

#[derive(Args)]
pub struct ChannelArgs {
    /// The server, e.g. https://stormstar.example:8443 (default: the configured listen address)
    #[arg(long, env = "STORMSTAR_URL", global = true)]
    url: Option<String>,
    /// File holding the bearer token, for upload, groups and promote
    #[arg(long, env = "STORMSTAR_TOKEN_FILE", global = true)]
    token_file: Option<PathBuf>,
    /// PEM certificate of the authority that signed the server's
    #[arg(long, env = "STORMSTAR_CA_FILE", global = true)]
    ca_file: Option<PathBuf>,
    #[command(subcommand)]
    action: ChannelAction,
}

#[derive(Subcommand)]
enum ChannelAction {
    /// Every channel, and the version each environment serves
    List,
    /// The packages an environment serves, with their source commits
    Packages {
        name: String, env: String, arch: String,
        #[arg(long, value_enum, default_value_t = Format::Rpm)]
        format: Format,
    },
    /// Publish a build's RPMs or debs to the channel's first stream (library, dev), as one version, all or none; RPMs are signed, debs get signed APT metadata
    Upload {
        name: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Repository the packages were built from, e.g. owner/name
        #[arg(long)]
        source_repo: String,
        /// The full commit they were built at
        #[arg(long)]
        source_commit: String,
        /// The build that made them
        #[arg(long, default_value = "")]
        build_id: String,
    },
    /// Replace the channel's package groups (`dnf install @group`) with those of a comps.xml, as a new version in its first stream
    Groups {
        name: String,
        comps: PathBuf,
        /// Repository the file is from, e.g. owner/name
        #[arg(long)]
        source_repo: String,
        /// The full commit it is from
        #[arg(long)]
        source_commit: String,
    },
    /// Move a later stream (test, prod, stable) to a version the one before it has served
    Promote {
        name: String,
        /// The stream to move, e.g. test, prod or stable
        #[arg(long)]
        to: String,
        /// One architecture (default: all)
        #[arg(long)]
        arch: Option<String>,
        /// An earlier version, to back one out (default: the newest)
        #[arg(long, requires = "arch")]
        version: Option<u32>,
        #[arg(long, value_enum, default_value_t = Format::Rpm)]
        format: Format,
    },
    /// Write what an environment serves as one tar, for the public upstream
    Export {
        name: String,
        env: String,
        arch: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, value_enum, default_value_t = Format::Rpm)]
        format: Format,
    },
}

pub async fn handle(config: &Config, args: ChannelArgs) -> Result<()> {
    let api = Api::new(config, &args)?;
    match args.action {
        ChannelAction::List => print(&api.get("channels").await?.json().await?),
        ChannelAction::Packages { name, env, arch, format } => {
            let path = match format {
                Format::Rpm => format!("channels/{name}/packages/{env}/{arch}"),
                Format::Deb => format!("channels/{name}/deb/packages/{env}/{arch}"),
            };
            print(&api.get(&path).await?.json().await?)
        }
        ChannelAction::Upload { name, files, source_repo, source_commit, build_id } => {
            let (debs, rpms): (Vec<_>, Vec<_>) =
                files.iter().partition(|f| f.extension().is_some_and(|ext| ext == "deb"));
            for (files, prefix, media) in [
                (rpms, "", "application/x-rpm"),
                (debs, "deb/", "application/vnd.debian.binary-package"),
            ] {
                let (route, media, data) = match files.as_slice() {
                    [] => continue,
                    [file] => {
                        let data = tokio::fs::read(file).await.with_context(|| file.display().to_string())?;
                        ("packages", media, data)
                    }
                    files => ("builds", "application/x-tar", bundle(files)?),
                };
                let sha256 = hex::encode(Sha256::digest(&data));
                let request = api
                    .http
                    .post(api.path(&format!("channels/{name}/{prefix}{route}")))
                    .query(&[
                        ("sha256", sha256.as_str()),
                        ("source_repo", &source_repo),
                        ("source_commit", &source_commit),
                        ("build_id", &build_id),
                    ])
                    .header("content-type", media)
                    .body(data);
                print(&api.send(request, true).await?.json().await?)?;
            }
            Ok(())
        }
        ChannelAction::Groups { name, comps, source_repo, source_commit } => {
            let data = tokio::fs::read(&comps).await.with_context(|| comps.display().to_string())?;
            let sha256 = hex::encode(Sha256::digest(&data));
            let request = api
                .http
                .post(api.path(&format!("channels/{name}/groups")))
                .query(&[
                    ("sha256", sha256.as_str()),
                    ("source_repo", &source_repo),
                    ("source_commit", &source_commit),
                ])
                .header("content-type", "application/xml")
                .body(data);
            print(&api.send(request, true).await?.json().await?)
        }
        ChannelAction::Promote { name, to, arch, version, format } => {
            let body = json!({ "to": to, "arch": arch, "version": version });
            let path = match format { Format::Rpm => format!("channels/{name}/promote"), Format::Deb => format!("channels/{name}/deb/promote") };
            let request = api.http.post(api.path(&path)).json(&body);
            print(&api.send(request, true).await?.json().await?)
        }
        ChannelAction::Export { name, env, arch, out, format } => {
            let path = match format { Format::Rpm => format!("channels/{name}/export/{env}/{arch}"), Format::Deb => format!("channels/{name}/deb/export/{env}/{arch}") };
            let response = api.get(&path).await?;
            save(response, &out).await?;
            println!("{}", out.display());
            Ok(())
        }
    }
}

pub fn token(name: String, can: Vec<Right>, channels: Vec<String>, source_repos: Vec<String>) -> Result<()> {
    #[derive(serde::Serialize)]
    struct Stanza {
        tokens: Vec<TokenConfig>,
    }
    let (token, sha256) = crate::auth::new_token();
    let stanza = Stanza { tokens: vec![TokenConfig { name, sha256, can, channels, source_repos }] };
    eprintln!("The token, shown once. Give it to its holder as a file:");
    println!("{token}");
    eprintln!("\nAdd this to the server's configuration:\n\n{}", toml::to_string(&stanza)?);
    Ok(())
}

struct Api {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Api {
    fn new(config: &Config, args: &ChannelArgs) -> Result<Self> {
        // Certificates are checked here, unlike the other commands: this one
        // sends a token.
        let mut http = reqwest::Client::builder();
        if let Some(ca) = &args.ca_file {
            let pem = std::fs::read(ca).with_context(|| ca.display().to_string())?;
            http = http.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        let base = match &args.url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => {
                let tls = config.tls.as_ref().is_some_and(|t| t.listen.is_none());
                format!("{}://{}", if tls { "https" } else { "http" }, config.listen)
            }
        };
        let token = match &args.token_file {
            Some(path) => Some(
                std::fs::read_to_string(path)
                    .with_context(|| path.display().to_string())?
                    .trim()
                    .to_string(),
            ),
            None => None,
        };
        Ok(Self { http: http.build()?, base, token })
    }

    fn path(&self, path: &str) -> String {
        format!("{}/api/v1/{path}", self.base)
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        self.send(self.http.get(self.path(path)), false).await
    }

    async fn send(&self, mut request: reqwest::RequestBuilder, authenticated: bool) -> Result<reqwest::Response> {
        if authenticated {
            let token = self.token.as_ref().context("--token-file (or STORMSTAR_TOKEN_FILE) is required")?;
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or(body);
            anyhow::bail!("{status}: {message}");
        }
        Ok(response)
    }
}

/// A build's packages as one tar.
fn bundle(files: &[&PathBuf]) -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    for file in files {
        let name = file.file_name().with_context(|| format!("{} is not a file", file.display()))?;
        tar.append_path_with_name(file, name).with_context(|| file.display().to_string())?;
    }
    Ok(tar.into_inner()?)
}

/// Whole or not at all: an export cut short must not look like one.
async fn save(response: reqwest::Response, out: &Path) -> Result<()> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let mut partial = out.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let mut file = tokio::fs::File::create(&partial).await.with_context(|| partial.display().to_string())?;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        file.write_all(&chunk?).await?;
    }
    file.sync_all().await?;
    tokio::fs::rename(&partial, out).await?;
    Ok(())
}

fn print(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
