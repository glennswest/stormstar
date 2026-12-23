//! A published version on disk: a whole rpm-md repository that never changes.
//!
//! Promotion moves a pointer between these directories, so what was tested is
//! byte for byte what Prod serves. Packages are hard links to the repository's
//! own copy.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rpm::PackageMetadata;

use super::rpmmd;
use super::signing::ChannelKey;

/// A package that goes into a version.
pub struct Member {
    pub source: PathBuf,
    /// Path under the repository's root.
    pub href: String,
    pub sha256: String,
    pub size: u64,
    pub file_time: i64,
}

/// Build the repository in `dir`, which must not exist, with the package
/// groups of `comps`. Nothing of it is left behind on an error.
pub fn build(dir: &Path, members: &[Member], comps: Option<&str>, key: &ChannelKey, revision: i64) -> Result<()> {
    let result = build_in(dir, members, comps, key, revision);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dir);
    }
    result
}

fn build_in(dir: &Path, members: &[Member], comps: Option<&str>, key: &ChannelKey, revision: i64) -> Result<()> {
    std::fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let repodata = dir.join("repodata");
    std::fs::create_dir(&repodata)?;

    let mut headers = Vec::with_capacity(members.len());
    for member in members {
        let target = dir.join(&member.href);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        link_or_copy(&member.source, &target)?;
        headers.push(
            PackageMetadata::open(&member.source)
                .with_context(|| format!("reading {}", member.source.display()))?,
        );
    }

    let entries: Vec<rpmmd::Entry<'_>> = members
        .iter()
        .zip(&headers)
        .map(|(m, metadata)| rpmmd::Entry {
            metadata,
            href: &m.href,
            sha256: &m.sha256,
            size: m.size,
            file_time: m.file_time,
        })
        .collect();
    let mut files = rpmmd::render(&entries)?;
    files.extend(comps.map(rpmmd::groups));
    for file in &files {
        write_synced(&repodata.join(&file.name), &file.data)?;
    }
    let repomd = rpmmd::repomd(&files, revision);
    write_synced(&repodata.join("repomd.xml"), repomd.as_bytes())?;
    write_synced(&repodata.join("repomd.xml.asc"), key.sign_detached(repomd.as_bytes())?.as_bytes())?;

    sync_dir(&repodata)?;
    sync_dir(dir)?;
    if let Some(parent) = dir.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Removes what it lists when dropped, unless that was cleared first.
#[derive(Default)]
pub struct Cleanup(pub Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        }
    }
}

pub fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
        std::fs::File::open(to)?.sync_all()?;
    }
    Ok(())
}

pub fn write_synced(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

pub fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}
