//! What an installation may need, from a repository's own `primary.xml`.
//!
//! Which of several providers dnf picks depends on what is installed already.
//! So this takes every one of them, and what is recommended and supplemented
//! too: whatever dnf decides, starting from these packages, is in the set.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::BufRead;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

/// A package's file, as its repository's metadata names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub href: String,
    pub sha256: String,
    pub size: u64,
}

/// The names in the metadata, each kept once: a distribution's say the same few
/// ten thousand a million times.
#[derive(Default)]
pub struct Names {
    ids: HashMap<Arc<str>, u32>,
    texts: Vec<Arc<str>>,
}

impl Names {
    fn id(&mut self, text: &str) -> u32 {
        if let Some(id) = self.ids.get(text) {
            return *id;
        }
        let id = self.texts.len() as u32;
        let text: Arc<str> = text.into();
        self.texts.push(text.clone());
        self.ids.insert(text, id);
        id
    }

    fn text(&self, id: u32) -> &str {
        &self.texts[id as usize]
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Evr {
    epoch: u32,
    version: Box<str>,
    release: Option<Box<str>>,
}

impl Evr {
    /// `[epoch:]version[-release]`
    fn parse(text: &str) -> Self {
        let (epoch, rest) = text.split_once(':').unwrap_or(("0", text));
        let (version, release) = match rest.rsplit_once('-') {
            Some((version, release)) => (version, Some(release.into())),
            None => (rest, None),
        };
        Self { epoch: epoch.parse().unwrap_or(0), version: version.into(), release }
    }

    /// A release that either side leaves out is not compared.
    fn compare(&self, other: &Self) -> Ordering {
        self.epoch.cmp(&other.epoch).then_with(|| compare_versions(&self.version, &other.version)).then_with(|| {
            match (&self.release, &other.release) {
                (Some(a), Some(b)) => compare_versions(a, b),
                _ => Ordering::Equal,
            }
        })
    }
}

/// rpm's `rpmvercmp`.
fn compare_versions(mut a: &str, mut b: &str) -> Ordering {
    fn segment(text: &str, digits: bool) -> (&str, &str) {
        let end = text
            .find(|c: char| if digits { !c.is_ascii_digit() } else { !c.is_ascii_alphabetic() })
            .unwrap_or(text.len());
        text.split_at(end)
    }
    let separator = |c: char| !c.is_ascii_alphanumeric() && c != '~' && c != '^';
    loop {
        a = a.trim_start_matches(separator);
        b = b.trim_start_matches(separator);
        match (a.strip_prefix('~'), b.strip_prefix('~')) {
            (Some(x), Some(y)) => {
                (a, b) = (x, y);
                continue;
            }
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            (None, None) => {}
        }
        match (a.strip_prefix('^'), b.strip_prefix('^')) {
            (Some(x), Some(y)) => {
                (a, b) = (x, y);
                continue;
            }
            (Some(_), None) => return if b.is_empty() { Ordering::Greater } else { Ordering::Less },
            (None, Some(_)) => return if a.is_empty() { Ordering::Less } else { Ordering::Greater },
            (None, None) => {}
        }
        if a.is_empty() || b.is_empty() {
            return a.len().min(1).cmp(&b.len().min(1));
        }
        let digits = a.starts_with(|c: char| c.is_ascii_digit());
        let (x, rest_a) = segment(a, digits);
        let (y, rest_b) = segment(b, digits);
        if y.is_empty() {
            return if digits { Ordering::Greater } else { Ordering::Less };
        }
        let order = if digits {
            let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            x.cmp(y)
        };
        if order != Ordering::Equal {
            return order;
        }
        (a, b) = (rest_a, rest_b);
    }
}

const LESS: u8 = 1;
const EQUAL: u8 = 2;
const GREATER: u8 = 4;

#[derive(Debug, Clone, PartialEq)]
struct Dep {
    name: u32,
    compare: Option<(u8, Evr)>,
}

impl Dep {
    /// Whether what `self` asks for and what `provide` offers overlap.
    fn is_met_by(&self, provide: &Dep) -> bool {
        let (Some((wanted, asked)), Some((offered, given))) = (&self.compare, &provide.compare) else { return true };
        match given.compare(asked) {
            Ordering::Less => offered & GREATER != 0 || wanted & LESS != 0,
            Ordering::Greater => offered & LESS != 0 || wanted & GREATER != 0,
            Ordering::Equal => wanted & offered != 0,
        }
    }
}

/// A dependency, plain or rich.
#[derive(Debug, Clone, PartialEq)]
enum Need {
    One(Dep),
    All(Vec<Need>),
    Any(Vec<Need>),
    /// `a if c else b` and `a unless c else b`: what `c` is does not matter to
    /// what may be needed.
    Either(Box<Need>, Option<Box<Need>>),
}

impl Need {
    /// Every plain dependency that may have to be met.
    fn each<'a>(&'a self, out: &mut Vec<&'a Dep>) {
        match self {
            Need::One(dep) => out.push(dep),
            Need::All(list) | Need::Any(list) => list.iter().for_each(|n| n.each(out)),
            Need::Either(a, b) => {
                a.each(out);
                if let Some(b) = b {
                    b.each(out);
                }
            }
        }
    }

    fn holds(&self, has: &dyn Fn(&Dep) -> bool) -> bool {
        match self {
            Need::One(dep) => has(dep),
            Need::All(list) => list.iter().all(|n| n.holds(has)),
            Need::Any(list) => list.iter().any(|n| n.holds(has)),
            Need::Either(a, b) => a.holds(has) || b.as_ref().is_some_and(|b| b.holds(has)),
        }
    }

    /// `(a >= 1 if (b or c) else d)`
    fn parse_rich(text: &str, names: &mut Names) -> Result<Self> {
        let mut rest = text.strip_prefix('(').context("no parenthesis")?;
        let need = Self::group(&mut rest, names, 0)?;
        anyhow::ensure!(rest.trim().is_empty(), "text after its end");
        Ok(need)
    }

    /// What is inside a parenthesis, and its end.
    fn group(rest: &mut &str, names: &mut Names, depth: usize) -> Result<Self> {
        anyhow::ensure!(depth < 32, "nested too deeply");
        let first = Self::operand(rest, names, depth)?;
        let mut list = vec![first];
        let mut operator = "";
        loop {
            *rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix(')') {
                *rest = after;
                return Ok(match operator {
                    "or" => Need::Any(list),
                    "" if list.len() == 1 => list.remove(0),
                    _ => Need::All(list),
                });
            }
            match word(rest) {
                same @ ("and" | "or" | "with") => {
                    operator = same;
                    list.push(Self::operand(rest, names, depth)?);
                }
                "without" => {
                    Self::operand(rest, names, depth)?;
                }
                "if" | "unless" => {
                    Self::operand(rest, names, depth)?;
                    *rest = rest.trim_start();
                    let other = match rest.strip_prefix("else ") {
                        Some(after) => {
                            *rest = after;
                            Some(Box::new(Self::operand(rest, names, depth)?))
                        }
                        None => None,
                    };
                    list = vec![Need::Either(Box::new(list.remove(0)), other)];
                }
                other => bail!("'{other}' is not an operator"),
            }
        }
    }

    fn operand(rest: &mut &str, names: &mut Names, depth: usize) -> Result<Self> {
        *rest = rest.trim_start();
        if let Some(inside) = rest.strip_prefix('(') {
            *rest = inside;
            return Self::group(rest, names, depth + 1);
        }
        let name = word(rest);
        anyhow::ensure!(!name.is_empty(), "a name is missing");
        let mut ahead = *rest;
        let operator = match word(&mut ahead) {
            "<" => LESS,
            "<=" => LESS | EQUAL,
            "=" => EQUAL,
            ">=" => GREATER | EQUAL,
            ">" => GREATER,
            _ => return Ok(Need::One(Dep { name: names.id(name), compare: None })),
        };
        let version = word(&mut ahead);
        anyhow::ensure!(!version.is_empty(), "a version is missing");
        *rest = ahead;
        Ok(Need::One(Dep { name: names.id(name), compare: Some((operator, Evr::parse(version))) }))
    }
}

/// The next word: up to a space, or to a parenthesis it did not open.
fn word<'a>(rest: &mut &'a str) -> &'a str {
    let text = rest.trim_start();
    let mut depth = 0;
    let end = text
        .find(|c: char| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' => {
                depth -= 1;
                depth < 0
            }
            c => c.is_whitespace(),
        })
        .unwrap_or(text.len());
    let (word, after) = text.split_at(end);
    *rest = after;
    word
}

/// A package that can be installed on the architecture asked for.
pub struct Candidate {
    /// Its place in the repository's list of entries.
    pub entry: usize,
    name: u32,
    noarch: bool,
    evr: Evr,
    provides: Vec<Dep>,
    requires: Vec<Need>,
    /// dnf takes these too unless told not to.
    recommends: Vec<Need>,
    supplements: Vec<Need>,
    files: Vec<u32>,
}

/// Every package's file in a `primary.xml`, and the packages for `arch`.
pub fn read_primary(xml: impl BufRead, arch: &str, names: &mut Names) -> Result<(Vec<Entry>, Vec<Candidate>)> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut candidates = Vec::new();
    let mut current: Option<Candidate> = None;
    let mut package_arch = String::new();
    let mut section = Vec::new();
    let mut text = String::new();
    loop {
        match reader.read_event_into(&mut buf).context("reading primary.xml")? {
            Event::Start(e) => {
                text.clear();
                let tag = e.local_name();
                if tag.as_ref() == b"package" {
                    entries.push(Entry { href: String::new(), sha256: String::new(), size: 0 });
                    package_arch.clear();
                    current = Some(Candidate {
                        entry: entries.len() - 1,
                        name: 0,
                        noarch: false,
                        evr: Evr::parse(""),
                        provides: Vec::new(),
                        requires: Vec::new(),
                        recommends: Vec::new(),
                        supplements: Vec::new(),
                        files: Vec::new(),
                    });
                }
                if let (Some(package), Some(entry)) = (&mut current, entries.last_mut()) {
                    match tag.as_ref() {
                        b"version" => package.evr = evr(&e)?.context("a package has no version")?,
                        b"size" => {
                            entry.size = attribute(&e, "package")?.context("no size")?.parse().context("a size")?;
                        }
                        b"location" => entry.href = attribute(&e, "href")?.context("no href")?,
                        b"checksum" => {
                            let kind = attribute(&e, "type")?.unwrap_or_default();
                            anyhow::ensure!(kind == "sha256", "a package's checksum is {kind}, not sha256");
                        }
                        b"provides" | b"requires" | b"recommends" | b"supplements" | b"conflicts" | b"obsoletes"
                        | b"suggests" | b"enhances" => section = tag.as_ref().to_vec(),
                        b"entry" if package_arch == arch || package_arch == "noarch" => {
                            let name = attribute(&e, "name")?.context("a dependency has no name")?;
                            let list = match section.as_slice() {
                                b"requires" => Some(&mut package.requires),
                                b"recommends" => Some(&mut package.recommends),
                                b"supplements" => Some(&mut package.supplements),
                                _ => None,
                            };
                            match list {
                                // rpm's own features are in no repository.
                                Some(_) if name.starts_with("rpmlib(") => {}
                                Some(list) if name.starts_with('(') => list.push(
                                    Need::parse_rich(&name, names)
                                        .with_context(|| format!("the dependency {name}"))?,
                                ),
                                Some(list) => list.push(Need::One(dep(&e, &name, names)?)),
                                None if section == b"provides" => {
                                    let provide = dep(&e, &name, names)?;
                                    package.provides.push(provide);
                                }
                                None => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::Text(t) => text.push_str(&t.unescape()?),
            Event::End(e) => {
                if let (Some(package), Some(entry)) = (&mut current, entries.last_mut()) {
                    match e.local_name().as_ref() {
                        b"name" => package.name = names.id(text.trim()),
                        b"arch" => {
                            package_arch = text.trim().to_string();
                            package.noarch = package_arch == "noarch";
                        }
                        b"checksum" => entry.sha256 = text.trim().to_string(),
                        b"file" if package_arch == arch || package.noarch => package.files.push(names.id(text.trim())),
                        b"package" => {
                            anyhow::ensure!(
                                !entry.href.is_empty() && is_sha256(&entry.sha256),
                                "package '{}' has no location or checksum",
                                names.text(package.name)
                            );
                            if package_arch == arch || package.noarch {
                                candidates.extend(current.take());
                            }
                            current = None;
                        }
                        _ => {}
                    }
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    anyhow::ensure!(current.is_none(), "primary.xml is cut short");
    Ok((entries, candidates))
}

pub fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn attribute(e: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    Ok(match e.try_get_attribute(name)? {
        Some(value) => Some(value.unescape_value()?.into_owned()),
        None => None,
    })
}

fn evr(e: &BytesStart<'_>) -> Result<Option<Evr>> {
    let Some(version) = attribute(e, "ver")? else { return Ok(None) };
    let epoch = attribute(e, "epoch")?.and_then(|e| e.parse().ok()).unwrap_or(0);
    Ok(Some(Evr { epoch, version: version.into(), release: attribute(e, "rel")?.map(Into::into) }))
}

fn dep(e: &BytesStart<'_>, name: &str, names: &mut Names) -> Result<Dep> {
    let operator = match attribute(e, "flags")?.as_deref() {
        None => None,
        Some("LT") => Some(LESS),
        Some("LE") => Some(LESS | EQUAL),
        Some("EQ") => Some(EQUAL),
        Some("GE") => Some(GREATER | EQUAL),
        Some("GT") => Some(GREATER),
        Some(other) => bail!("'{other}' is not a comparison"),
    };
    let compare = match operator {
        Some(operator) => evr(e)?.map(|evr| (operator, evr)),
        None => None,
    };
    Ok(Dep { name: names.id(name), compare })
}

/// The packages of a base set.
#[derive(Debug, Default, PartialEq)]
pub struct Base {
    /// (repository, entry) of each.
    pub packages: BTreeSet<(usize, usize)>,
    /// Asked for by name, and in no repository.
    pub unknown: Vec<String>,
    /// Required by a package of the set, and provided by none: that package
    /// cannot be installed, from upstream either.
    pub unresolved: Vec<String>,
}

/// `roots` and all they may need, from the first repository alone (a release),
/// and from it with each one after it (its updates), where the newest version
/// of a package is taken.
pub fn base(repositories: &[Vec<Candidate>], roots: &BTreeSet<String>, names: &Names) -> Base {
    let mut out = Base::default();
    for count in 1..=repositories.len() {
        let pool = Pool::new(&repositories[..count]);
        let found = pool.closure(roots, names);
        out.packages.extend(found.packages);
        (out.unknown, out.unresolved) = (found.unknown, found.unresolved);
    }
    out
}

fn take(i: usize, todo: &mut Vec<usize>, taken: &mut [bool]) {
    if !taken[i] {
        taken[i] = true;
        todo.push(i);
    }
}

struct Pool<'a> {
    packages: Vec<(usize, &'a Candidate)>,
    /// No newer version of it is in the pool.
    newest: Vec<bool>,
    provides: HashMap<u32, Vec<(usize, &'a Dep)>>,
    files: HashMap<u32, Vec<usize>>,
}

impl<'a> Pool<'a> {
    fn new(repositories: &'a [Vec<Candidate>]) -> Self {
        let packages: Vec<(usize, &Candidate)> =
            repositories.iter().enumerate().flat_map(|(r, list)| list.iter().map(move |p| (r, p))).collect();
        let mut best: HashMap<(u32, bool), &Evr> = HashMap::new();
        let mut provides: HashMap<u32, Vec<(usize, &Dep)>> = HashMap::new();
        let mut files: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, (_, p)) in packages.iter().enumerate() {
            let known = best.entry((p.name, p.noarch)).or_insert(&p.evr);
            if p.evr.compare(known) == Ordering::Greater {
                *known = &p.evr;
            }
            for provide in &p.provides {
                provides.entry(provide.name).or_default().push((i, provide));
            }
            for file in &p.files {
                files.entry(*file).or_default().push(i);
            }
        }
        let newest =
            packages.iter().map(|(_, p)| p.evr.compare(best[&(p.name, p.noarch)]) == Ordering::Equal).collect();
        Self { packages, newest, provides, files }
    }

    fn providers<'s>(&'s self, dep: &'s Dep) -> impl Iterator<Item = usize> + 's {
        let provided = self.provides.get(&dep.name).into_iter().flatten();
        let provided = provided.filter(|(_, provide)| dep.is_met_by(provide)).map(|(i, _)| *i);
        provided.chain(self.files.get(&dep.name).into_iter().flatten().copied())
    }

    fn closure(&self, roots: &BTreeSet<String>, names: &Names) -> Base {
        let mut out = Base::default();
        let mut taken = vec![false; self.packages.len()];
        let mut todo = Vec::new();
        for root in roots {
            let id = names.ids.get(root.as_str());
            let mut known = false;
            for (i, (_, p)) in self.packages.iter().enumerate() {
                if Some(&p.name) == id && self.newest[i] {
                    known = true;
                    take(i, &mut todo, &mut taken);
                }
            }
            if !known {
                out.unknown.push(root.clone());
            }
        }
        let mut unresolved = HashSet::new();
        loop {
            while let Some(i) = todo.pop() {
                let package = self.packages[i].1;
                for (strong, need) in
                    package.requires.iter().map(|n| (true, n)).chain(package.recommends.iter().map(|n| (false, n)))
                {
                    let mut deps = Vec::new();
                    need.each(&mut deps);
                    for dep in deps {
                        let all: Vec<usize> = self.providers(dep).collect();
                        // An older version only for one who wants just that.
                        let any_newest = all.iter().any(|i| self.newest[*i]);
                        for i in all.iter().filter(|i| self.newest[**i] || !any_newest) {
                            take(*i, &mut todo, &mut taken);
                        }
                        if all.is_empty() && strong && matches!(need, Need::One(_)) {
                            unresolved.insert((package.name, dep.name));
                        }
                    }
                }
            }
            for (i, (_, p)) in self.packages.iter().enumerate() {
                if !taken[i] && self.newest[i] && !p.supplements.is_empty() {
                    let has = |dep: &Dep| self.providers(dep).any(|i| taken[i]);
                    if p.supplements.iter().any(|n| n.holds(&has)) {
                        todo.push(i);
                    }
                }
            }
            if todo.is_empty() {
                break;
            }
            for i in &todo {
                taken[*i] = true;
            }
        }
        out.packages =
            (0..taken.len()).filter(|i| taken[*i]).map(|i| (self.packages[i].0, self.packages[i].1.entry)).collect();
        out.unresolved =
            unresolved.into_iter().map(|(p, d)| format!("{} needs {}", names.text(p), names.text(d))).collect();
        out.unresolved.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_rpm_does() {
        use Ordering::*;
        for (a, b, order) in [
            ("1.0", "1.0", Equal),
            ("1.0", "2.0", Less),
            ("2.0.1", "2.0", Greater),
            ("10", "9", Greater),
            ("1.05", "1.5", Equal),
            ("5.5p2", "5.5p10", Less),
            ("xyz10", "xyz10.1", Less),
            ("xyz.4", "8", Less),
            ("1.0a", "1.0", Greater),
            ("1.0~rc1", "1.0", Less),
            ("1.0~rc1", "1.0~rc2", Less),
            ("1.0^", "1.0", Greater),
            ("1.0^git1", "1.0.1", Less),
            ("1.0^git1~pre", "1.0^git1", Less),
            ("1_0", "1.0", Equal),
        ] {
            assert_eq!(compare_versions(a, b), order, "{a} {b}");
            assert_eq!(compare_versions(b, a), order.reverse(), "{b} {a}");
        }
    }

    #[test]
    fn a_range_is_met() {
        let dep = |op, text: &str| Dep { name: 0, compare: Some((op, Evr::parse(text))) };
        assert!(dep(GREATER | EQUAL, "1.0").is_met_by(&dep(EQUAL, "1.0-3")));
        assert!(!dep(GREATER, "1.0").is_met_by(&dep(EQUAL, "1.0-3")));
        assert!(dep(LESS, "2:1").is_met_by(&dep(EQUAL, "1:9")));
        assert!(!dep(EQUAL, "1.0-2").is_met_by(&dep(EQUAL, "1.0-3")));
        assert!(dep(EQUAL, "5").is_met_by(&dep(GREATER | EQUAL, "3")));
        assert!(dep(EQUAL, "5").is_met_by(&Dep { name: 0, compare: None }));
    }

    #[test]
    fn rich_dependencies_are_read() {
        let mut names = Names::default();
        let mut each = |text: &str| -> Vec<String> {
            let need = Need::parse_rich(text, &mut names).unwrap();
            let mut deps = Vec::new();
            need.each(&mut deps);
            deps.iter().map(|d| names.text(d.name).to_string()).collect()
        };
        assert_eq!(each("(gconv(x86-64) = 2.42-1 if redhat-rpm-config)"), ["gconv(x86-64)"]);
        assert_eq!(each("(a >= 1 if (b or c) else (d and e))"), ["a", "d", "e"]);
        assert_eq!(each("(python3dist(x) >= 1 with python3dist(x) < 2)"), ["python3dist(x)", "python3dist(x)"]);
        assert_eq!(each("(a without b)"), ["a"]);
        assert_eq!(each("((a or b) and c)"), ["a", "b", "c"]);
        for bad in ["(a", "(a and)", "(a xor b)", "()", "(a >= )", "(a) b"] {
            assert!(Need::parse_rich(bad, &mut names).is_err(), "{bad}");
        }
    }

    fn package(name: &str, arch: &str, version: &str, more: &str) -> String {
        format!(
            "<package type=\"rpm\"><name>{name}</name><arch>{arch}</arch><version epoch=\"0\" ver=\"{version}\" rel=\"1\"/>\
             <checksum type=\"sha256\" pkgid=\"YES\">{}</checksum><size package=\"7\"/><location href=\"{name}-{version}.{arch}.rpm\"/>\
             <format><rpm:provides><rpm:entry name=\"{name}\" flags=\"EQ\" epoch=\"0\" ver=\"{version}\" rel=\"1\"/></rpm:provides>{more}</format></package>",
            "a".repeat(64)
        )
    }

    fn needs(kind: &str, name: &str) -> String {
        format!("<rpm:{kind}><rpm:entry name=\"{name}\"/></rpm:{kind}>")
    }

    #[test]
    fn a_base_has_all_it_may_need() {
        let release = [
            package("root", "x86_64", "1", &(needs("requires", "mail") + &needs("recommends", "extra"))),
            package("postfix", "x86_64", "1", &needs("provides", "mail")),
            package("exim", "x86_64", "1", &(needs("provides", "mail") + &needs("requires", "/usr/bin/tool"))),
            package("exim", "i686", "1", &needs("provides", "mail")),
            package("tools", "noarch", "1", "<file>/usr/bin/tool</file>"),
            package("extra", "noarch", "1", &needs("requires", "nowhere")),
            package("plugin", "noarch", "1", &needs("supplements", "(root and exim)")),
            package("desktop", "noarch", "1", &needs("supplements", "(root and gnome)")),
            package("other", "x86_64", "1", ""),
        ];
        let updates = [package("root", "x86_64", "2", ""), package("new", "x86_64", "1", "")];
        let mut names = Names::default();
        let mut read = |packages: &[String]| {
            let xml = format!("<metadata xmlns:rpm=\"r\">{}</metadata>", packages.concat());
            read_primary(xml.as_bytes(), "x86_64", &mut names).unwrap()
        };
        let (entries, release) = read(&release);
        let (updated, updates) = read(&updates);
        assert_eq!((entries.len(), release.len()), (9, 8), "every file is listed, only what installs is a candidate");
        assert_eq!(entries[0], Entry { href: "root-1.x86_64.rpm".into(), sha256: "a".repeat(64), size: 7 });

        let roots = ["root", "new", "gone"].map(String::from).into();
        let found = base(&[release, updates], &roots, &names);
        let hrefs: Vec<&str> = found
            .packages
            .iter()
            .map(|(repo, entry)| [&entries, &updated][*repo][*entry].href.as_str())
            .collect();
        assert_eq!(
            hrefs,
            [
                "root-1.x86_64.rpm", "postfix-1.x86_64.rpm", "exim-1.x86_64.rpm", "tools-1.noarch.rpm",
                "extra-1.noarch.rpm", "plugin-1.noarch.rpm", "root-2.x86_64.rpm", "new-1.x86_64.rpm",
            ]
        );
        assert_eq!(found.unknown, ["gone"]);
        assert!(found.unresolved.is_empty(), "with updates nothing takes extra: {:?}", found.unresolved);
    }

    #[test]
    fn what_no_package_provides_is_named() {
        let xml = format!("<metadata xmlns:rpm=\"r\">{}</metadata>", package("a", "x86_64", "1", &needs("requires", "b")));
        let mut names = Names::default();
        let (_, list) = read_primary(xml.as_bytes(), "x86_64", &mut names).unwrap();
        let found = base(&[list], &["a".to_string()].into(), &names);
        assert_eq!(found.unresolved, ["a needs b"]);
        assert!(read_primary(&xml.as_bytes()[..200], "x86_64", &mut names).is_err());
    }
}
