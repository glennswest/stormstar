//! Immutable published repositories for ordinary content views.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use flate2::{write::GzEncoder, Compression};
use native_db::Database;
use sha2::{Digest, Sha256};
use std::io::Write;

use crate::db::models::{ContentView, ContentViewVersion, LifecycleEnvironment, Organization, Package, Product, Repository};

use super::{deb, repodata, snapshot};

pub fn version_dir(data_dir: &str, version_id: &str) -> PathBuf {
    Path::new(data_dir).join("cv_versions").join(version_id)
}

/// Build all repository files before the version is made visible in the DB.
pub fn build(data_dir: &str, version: &ContentViewVersion, packages: &[Package], repos: &[Repository]) -> Result<()> {
    let dir = version_dir(data_dir, &version.id);
    let result = build_in(data_dir, &dir, version, packages, repos);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

fn build_in(data_dir: &str, dir: &Path, version: &ContentViewVersion, packages: &[Package], repos: &[Repository]) -> Result<()> {
    std::fs::create_dir(dir)?;
    for repo_id in &version.repo_ids {
        let repo = repos.iter().find(|r| r.id == *repo_id).context("selected repository is gone")?;
        let root = dir.join(&repo.id);
        std::fs::create_dir(&root)?;
        let selected: Vec<Package> = packages.iter().filter(|p| p.repo_id == repo.id).cloned().collect();
        for pkg in &selected {
            let href = if repo.content_type == "deb" {
                super::download::deb_local_path(pkg)
            } else {
                super::download::rpm_local_path(pkg)
            };
            let relative = safe_relative(&href)?;
            let source_path = if pkg.local_path.is_empty() { &href } else { &pkg.local_path };
            let source = Path::new(data_dir).join("repos").join(&repo.id).join(safe_relative(source_path)?);
            let bytes = std::fs::read(&source).with_context(|| format!("{} must be downloaded before publishing", pkg.nevra()))?;
            if bytes.len() as u64 != pkg.size || pkg.sha256.is_empty() || hex::encode(Sha256::digest(&bytes)) != pkg.sha256 {
                bail!("{} fails the published size or SHA256 check", pkg.nevra());
            }
            let target = root.join(relative);
            std::fs::create_dir_all(target.parent().context("package has no parent")?)?;
            // A copy prevents an in-place edit of the sync cache from changing a published version.
            snapshot::write_synced(&target, &bytes)?;
        }
        if repo.content_type == "deb" {
            let codename = repo.codename.as_deref().unwrap_or("stable");
            let components = csv(repo.components.as_deref().unwrap_or("main"));
            let arches = csv(repo.architectures.as_deref().unwrap_or("amd64"));
            let mut entries = Vec::new();
            for component in &components {
                for arch in &arches {
                    let selected: Vec<Package> = selected.iter().filter(|p| p.arch == *arch || p.arch == "all").cloned().collect();
                    let text = deb::generate_packages(&selected, component);
                    let relative = format!("dists/{codename}/{component}/binary-{arch}/Packages");
                    write(&root, &relative, text.as_bytes())?;
                    write(&root, &format!("{relative}.gz"), &gzip(text.as_bytes())?)?;
                    entries.push((format!("{component}/binary-{arch}/Packages"), text.into_bytes()));
                }
            }
            let release = deb::generate_release(codename, &arches, &components, &entries);
            write(&root, &format!("dists/{codename}/Release"), release.as_bytes())?;
        } else {
            let primary = repodata::generate_primary(&selected);
            write(&root, "repodata/primary.xml.gz", &gzip(primary.as_bytes())?)?;
            write(&root, "repodata/repomd.xml", repodata::generate_repomd(&selected).as_bytes())?;
        }
        snapshot::sync_dir(&root)?;
    }
    snapshot::sync_dir(dir)?;
    Ok(())
}

fn csv(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn write(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let path = root.join(safe_relative(relative)?);
    std::fs::create_dir_all(path.parent().context("metadata has no parent")?)?;
    snapshot::write_synced(&path, bytes)
}

fn safe_relative(path: &str) -> Result<PathBuf> {
    let parsed = Path::new(path);
    if parsed.components().all(|c| matches!(c, Component::Normal(_))) && !path.is_empty() && !path.contains('\\') {
        Ok(parsed.to_path_buf())
    } else {
        bail!("invalid repository path")
    }
}

pub struct RepoLocation<'a> {
    pub org: &'a str,
    pub env: &'a str,
    pub cv: &'a str,
    pub product: &'a str,
    pub repo: &'a str,
}

/// Resolve exactly the version promoted to the named environment and view.
pub fn resolve(db: &Database<'static>, data_dir: &str, location: RepoLocation<'_>, file: &str) -> Result<PathBuf> {
    let r = db.r_transaction()?;
    let orgs: Vec<Organization> = r.scan().primary()?.all()?.collect::<Result<_, _>>()?;
    let organization = orgs.iter().find(|o| o.label == location.org).context("organization not found")?;
    let cvs: Vec<ContentView> = r.scan().primary()?.all()?.collect::<Result<_, _>>()?;
    let view = cvs.iter().find(|v| v.org_id == organization.id && v.label == location.cv).context("content view not found")?;
    let envs: Vec<LifecycleEnvironment> = r.scan().primary()?.all()?.collect::<Result<_, _>>()?;
    let environment = envs.iter().find(|e| e.org_id == organization.id && e.label == location.env).context("environment not found")?;
    let version_id = environment.cv_version_id.as_ref().context("environment has no published version")?;
    let version: ContentViewVersion = r.get().primary(version_id.clone())?.context("version not found")?;
    if version.cv_id != view.id { bail!("content view is not promoted to this environment"); }
    let products: Vec<Product> = r.scan().primary()?.all()?.collect::<Result<_, _>>()?;
    let product = products.iter().find(|p| p.org_id == organization.id && p.label == location.product).context("product not found")?;
    let repos: Vec<Repository> = r.scan().primary()?.all()?.collect::<Result<_, _>>()?;
    let repository = repos.iter().find(|x| x.product_id == product.id && x.label == location.repo && version.repo_ids.contains(&x.id) && !x.url.is_empty()).context("repository not in published view")?;
    let path = version_dir(data_dir, &version.id).join(&repository.id).join(safe_relative(file)?);
    if !path.is_file() { bail!("published file not found"); }
    Ok(path)
}
