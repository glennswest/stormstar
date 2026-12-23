//! rpm-md metadata made from the packages themselves.
//!
//! `repodata.rs` renders what a sync kept of an upstream's metadata: names and
//! versions. A repository of our own needs all of it (provides, requires, file
//! lists) or dnf cannot resolve a dependency, so this reads each RPM's header.

use std::fmt::Write as _;
use std::io::Write as _;

use anyhow::{Context, Result};
use flate2::{Compression, GzBuilder};
use rpm::{Dependency, DependencyFlags, FileFlags, FileMode, PackageMetadata};
use sha2::{Digest, Sha256};

/// One package as the metadata names it.
pub struct Entry<'a> {
    pub metadata: &'a PackageMetadata,
    /// Path under the repository's root.
    pub href: &'a str,
    pub sha256: &'a str,
    pub size: u64,
    /// Seconds since the epoch.
    pub file_time: i64,
}

/// A rendered metadata file.
pub struct MetadataFile {
    pub kind: &'static str,
    /// `<sha256>-<kind>.xml.gz`, or `<sha256>-comps.xml`: a name is never used for other bytes, so a
    /// client holding an older `repomd.xml` cannot read a mix of two versions.
    pub name: String,
    pub data: Vec<u8>,
    sha256: String,
    /// Checksum and size of what is compressed in it.
    open: Option<(String, usize)>,
}

const COMMON: &str = "http://linux.duke.edu/metadata/common";
const RPM_NS: &str = "http://linux.duke.edu/metadata/rpm";

/// Render primary, filelists and other.
pub fn render(entries: &[Entry<'_>]) -> Result<Vec<MetadataFile>> {
    let count = entries.len();
    let mut primary = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<metadata xmlns=\"{COMMON}\" xmlns:rpm=\"{RPM_NS}\" packages=\"{count}\">\n"
    );
    let mut filelists = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<filelists xmlns=\"http://linux.duke.edu/metadata/filelists\" packages=\"{count}\">\n"
    );
    let mut other = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<otherdata xmlns=\"http://linux.duke.edu/metadata/other\" packages=\"{count}\">\n"
    );
    for entry in entries {
        package(entry, &mut primary, &mut filelists, &mut other)
            .with_context(|| format!("metadata of {}", entry.href))?;
    }
    primary.push_str("</metadata>\n");
    filelists.push_str("</filelists>\n");
    other.push_str("</otherdata>\n");
    Ok(vec![
        compress("primary", &primary)?,
        compress("filelists", &filelists)?,
        compress("other", &other)?,
    ])
}

/// `repomd.xml` over `files`.
pub fn repomd(files: &[MetadataFile], revision: i64) -> String {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<repomd xmlns=\"http://linux.duke.edu/metadata/repo\" xmlns:rpm=\"{RPM_NS}\">\n  <revision>{revision}</revision>\n"
    );
    for f in files {
        let (checksum, size) = match &f.open {
            Some((sha256, size)) => (
                format!("    <open-checksum type=\"sha256\">{sha256}</open-checksum>\n"),
                format!("    <open-size>{size}</open-size>\n"),
            ),
            None => Default::default(),
        };
        let _ = write!(
            out,
            "  <data type=\"{}\">\n    <checksum type=\"sha256\">{}</checksum>\n{checksum}    <location href=\"repodata/{}\"/>\n    <timestamp>{revision}</timestamp>\n    <size>{}</size>\n{size}  </data>\n",
            f.kind, f.sha256, f.name, f.data.len()
        );
    }
    out.push_str("</repomd>\n");
    out
}

/// The package groups, as they were sent. Not compressed: every dnf reads
/// `group` so.
pub fn groups(comps: &str) -> MetadataFile {
    let sha256 = hex::encode(Sha256::digest(comps.as_bytes()));
    MetadataFile {
        kind: "group",
        name: format!("{sha256}-comps.xml"),
        sha256,
        open: None,
        data: comps.as_bytes().to_vec(),
    }
}

fn compress(kind: &'static str, xml: &str) -> Result<MetadataFile> {
    // No mtime in the gzip header: the same packages give the same bytes.
    let mut gz = GzBuilder::new().mtime(0).write(Vec::new(), Compression::default());
    gz.write_all(xml.as_bytes())?;
    let data = gz.finish()?;
    let sha256 = hex::encode(Sha256::digest(&data));
    Ok(MetadataFile {
        kind,
        name: format!("{sha256}-{kind}.xml.gz"),
        sha256,
        open: Some((hex::encode(Sha256::digest(xml.as_bytes())), xml.len())),
        data,
    })
}

fn package(entry: &Entry<'_>, primary: &mut String, filelists: &mut String, other: &mut String) -> Result<()> {
    let m = entry.metadata;
    let name = x(m.get_name()?);
    let arch = x(m.get_arch()?);
    let version = format!(
        "<version epoch=\"{}\" ver=\"{}\" rel=\"{}\"/>",
        m.get_epoch().unwrap_or(0),
        x(m.get_version()?),
        x(m.get_release()?)
    );
    let pkgid = entry.sha256;
    let files = files(m)?;
    let offsets = m.get_package_segment_offsets();

    let _ = write!(
        primary,
        "<package type=\"rpm\">\n  <name>{name}</name>\n  <arch>{arch}</arch>\n  {version}\n  <checksum type=\"sha256\" pkgid=\"YES\">{pkgid}</checksum>\n  <summary>{}</summary>\n  <description>{}</description>\n  <packager>{}</packager>\n  <url>{}</url>\n  <time file=\"{}\" build=\"{}\"/>\n  <size package=\"{}\" installed=\"{}\" archive=\"0\"/>\n  <location href=\"{}\"/>\n  <format>\n    <rpm:license>{}</rpm:license>\n    <rpm:vendor>{}</rpm:vendor>\n    <rpm:group>{}</rpm:group>\n    <rpm:buildhost>{}</rpm:buildhost>\n    <rpm:sourcerpm>{}</rpm:sourcerpm>\n    <rpm:header-range start=\"{}\" end=\"{}\"/>\n",
        x(m.get_summary().unwrap_or_default()),
        x(m.get_description().unwrap_or_default()),
        x(m.get_packager().unwrap_or_default()),
        x(m.get_url().unwrap_or_default()),
        entry.file_time,
        m.get_build_time().unwrap_or(0),
        entry.size,
        m.get_installed_size().unwrap_or(0),
        x(entry.href),
        x(m.get_license().unwrap_or_default()),
        x(m.get_vendor().unwrap_or_default()),
        x(m.get_group().unwrap_or_default()),
        x(m.get_build_host().unwrap_or_default()),
        x(m.get_source_rpm().unwrap_or_default()),
        offsets.header,
        offsets.payload,
    );
    dependencies(primary, "provides", &m.get_provides()?);
    dependencies(primary, "requires", &m.get_requires()?);
    dependencies(primary, "conflicts", &m.get_conflicts()?);
    dependencies(primary, "obsoletes", &m.get_obsoletes()?);
    dependencies(primary, "recommends", &m.get_recommends()?);
    dependencies(primary, "suggests", &m.get_suggests()?);
    dependencies(primary, "supplements", &m.get_supplements()?);
    dependencies(primary, "enhances", &m.get_enhances()?);
    for file in files.iter().filter(|f| is_primary_file(&f.path)) {
        let _ = writeln!(primary, "    {}", file.xml());
    }
    primary.push_str("  </format>\n</package>\n");

    let head = format!("<package pkgid=\"{pkgid}\" name=\"{name}\" arch=\"{arch}\">\n  {version}\n");
    filelists.push_str(&head);
    for file in &files {
        let _ = writeln!(filelists, "  {}", file.xml());
    }
    filelists.push_str("</package>\n");

    other.push_str(&head);
    // Newest first in the header; createrepo keeps ten, oldest of them first.
    let changelog = m.get_changelog_entries()?;
    for c in changelog.iter().take(10).rev() {
        let _ = writeln!(
            other,
            "  <changelog author=\"{}\" date=\"{}\">{}</changelog>",
            x(&c.name), c.timestamp, x(&c.description)
        );
    }
    other.push_str("</package>\n");
    Ok(())
}

/// Files that dnf looks up without fetching the file lists.
fn is_primary_file(path: &str) -> bool {
    path.starts_with("/etc/") || path.contains("bin/") || path == "/usr/lib/sendmail"
}

struct File {
    path: String,
    kind: Option<&'static str>,
}

impl File {
    fn xml(&self) -> String {
        match self.kind {
            Some(kind) => format!("<file type=\"{kind}\">{}</file>", x(&self.path)),
            None => format!("<file>{}</file>", x(&self.path)),
        }
    }
}

fn files(m: &PackageMetadata) -> Result<Vec<File>> {
    Ok(m.get_file_entries()?
        .into_iter()
        .map(|f| File {
            kind: if matches!(f.mode, FileMode::Dir { .. }) {
                Some("dir")
            } else if f.flags.contains(FileFlags::GHOST) {
                Some("ghost")
            } else {
                None
            },
            path: f.path.to_string_lossy().into_owned(),
        })
        .collect())
}

fn dependencies(out: &mut String, tag: &str, deps: &[Dependency]) {
    let mut seen = std::collections::HashSet::new();
    let mut body = String::new();
    for dep in deps {
        // rpm's own feature requirements are not in any repository.
        if dep.flags.contains(DependencyFlags::RPMLIB) || dep.name.starts_with("rpmlib(") {
            continue;
        }
        let mut line = format!("      <rpm:entry name=\"{}\"", x(&dep.name));
        if let Some(op) = comparison(dep.flags) {
            let (epoch, version, release) = split_evr(&dep.version);
            let _ = write!(line, " flags=\"{op}\" epoch=\"{}\" ver=\"{}\"", x(epoch), x(version));
            if let Some(release) = release {
                let _ = write!(line, " rel=\"{}\"", x(release));
            }
        }
        if tag == "requires" && dep.flags.intersects(DependencyFlags::SCRIPT_PRE | DependencyFlags::SCRIPT_POST) {
            line.push_str(" pre=\"1\"");
        }
        line.push_str("/>\n");
        if seen.insert(line.clone()) {
            body.push_str(&line);
        }
    }
    if !body.is_empty() {
        let _ = write!(out, "    <rpm:{tag}>\n{body}    </rpm:{tag}>\n");
    }
}

fn comparison(flags: DependencyFlags) -> Option<&'static str> {
    let less = flags.contains(DependencyFlags::LESS);
    let greater = flags.contains(DependencyFlags::GREATER);
    let equal = flags.contains(DependencyFlags::EQUAL);
    match (less, greater, equal) {
        (true, false, false) => Some("LT"),
        (true, false, true) => Some("LE"),
        (false, true, false) => Some("GT"),
        (false, true, true) => Some("GE"),
        (false, false, true) => Some("EQ"),
        _ => None,
    }
}

/// `[epoch:]version[-release]`; no epoch reads as 0, as createrepo writes it.
fn split_evr(evr: &str) -> (&str, &str, Option<&str>) {
    let (epoch, rest) = evr.split_once(':').unwrap_or(("0", evr));
    match rest.rsplit_once('-') {
        Some((version, release)) => (epoch, version, Some(release)),
        None => (epoch, rest, None),
    }
}

/// Escape for XML text and attributes, without the control characters XML 1.0
/// cannot carry at all.
fn x(text: &str) -> String {
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    quick_xml::escape::escape(clean.as_str()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evr_parts() {
        assert_eq!(split_evr("1.2"), ("0", "1.2", None));
        assert_eq!(split_evr("1.2-3.fc44"), ("0", "1.2", Some("3.fc44")));
        assert_eq!(split_evr("2:1.2-3"), ("2", "1.2", Some("3")));
    }

    #[test]
    fn comparisons() {
        assert_eq!(comparison(DependencyFlags::ANY), None);
        assert_eq!(comparison(DependencyFlags::GE), Some("GE"));
        assert_eq!(comparison(DependencyFlags::LESS), Some("LT"));
        assert_eq!(comparison(DependencyFlags::EQUAL | DependencyFlags::FIND_PROVIDES), Some("EQ"));
    }

    #[test]
    fn escapes() {
        assert_eq!(x("a<b>&\"c\"\u{1}"), "a&lt;b&gt;&amp;&quot;c&quot;");
    }

    #[test]
    fn the_same_xml_gives_the_same_file() {
        let a = compress("primary", "<a/>").unwrap();
        let b = compress("primary", "<a/>").unwrap();
        assert_eq!(a.name, b.name);
        assert_eq!(a.data, b.data);
    }
}
