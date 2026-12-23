//! Package groups: the `comps.xml` a channel's repositories carry.
//!
//! It is served as it was sent. This reads it to refuse what dnf would drop in
//! silence, or fail on, once it is signed and published.

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::Serialize;

/// Fedora's own is under 2 MiB.
pub const MAX_SIZE: u64 = 4 << 20;

#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub packages: Vec<String>,
}

/// The groups of a comps file, or why it is not one.
pub fn parse(xml: &str) -> Result<Vec<Group>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut groups: Vec<Group> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut translated = false;
    let mut seen_root = false;
    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(e) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if path.is_empty() {
                    if seen_root || tag != "comps" {
                        return Err(format!("its one root element is <comps>, not <{tag}>"));
                    }
                    seen_root = true;
                }
                path.push(tag);
                text.clear();
                match parts(&path).as_slice() {
                    ["comps", "group"] => groups.push(Group::default()),
                    ["comps", "group", "name"] => translated = e.attributes().next().is_some(),
                    ["comps", "group", "packagelist", "packagereq"] => check_type(&e)?,
                    _ => {}
                }
            }
            Event::End(_) => {
                let value = text.trim();
                if let Some(group) = groups.last_mut() {
                    match parts(&path).as_slice() {
                        ["comps", "group", "id"] => group.id = value.to_string(),
                        ["comps", "group", "name"] if !translated => group.name = value.to_string(),
                        ["comps", "group", "packagelist", "packagereq"] => {
                            if !is_name(value) {
                                return Err(format!("'{value}' in group '{}' is not a package name", group.id));
                            }
                            group.packages.push(value.to_string());
                        }
                        ["comps", "group"] if !is_name(&group.id) => {
                            return Err(format!("a group's id is '{}'", group.id));
                        }
                        _ => {}
                    }
                }
                path.pop();
                text.clear();
            }
            Event::Text(t) => {
                let t = t.unescape().map_err(|e| e.to_string())?;
                if path.is_empty() && !t.trim().is_empty() {
                    return Err("there is text outside <comps>".into());
                }
                text.push_str(&t);
            }
            Event::CData(t) => text.push_str(&String::from_utf8_lossy(&t)),
            // Naming the DTD is usual; declaring entities is not.
            Event::DocType(t) if t.contains(&b'[') => return Err("its DOCTYPE has declarations".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    if !seen_root || !path.is_empty() {
        return Err("it is cut short".into());
    }
    for (i, group) in groups.iter().enumerate() {
        if groups[..i].iter().any(|g| g.id == group.id) {
            return Err(format!("group '{}' is in it twice", group.id));
        }
    }
    Ok(groups)
}

fn parts(path: &[String]) -> Vec<&str> {
    path.iter().map(String::as_str).collect()
}

fn check_type(e: &BytesStart<'_>) -> Result<(), String> {
    let Some(kind) = e.try_get_attribute("type").map_err(|e| e.to_string())? else { return Ok(()) };
    match kind.value.as_ref() {
        b"mandatory" | b"default" | b"optional" | b"conditional" => Ok(()),
        other => Err(format!("a packagereq's type is '{}'", String::from_utf8_lossy(other))),
    }
}

fn is_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_read() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE comps PUBLIC "-//Red Hat, Inc.//DTD Comps info//EN" "comps.dtd">
<comps>
  <group>
    <id>lite-core</id>
    <name>Lite &amp; core</name>
    <name xml:lang="de">Kern</name>
    <packagelist>
      <packagereq type="mandatory">lite-init</packagereq>
      <packagereq>libstdc++</packagereq>
    </packagelist>
  </group>
  <group><id>empty</id><name>Empty</name><packagelist/></group>
  <environment><id>lite</id><name>Lite</name><grouplist><groupid>lite-core</groupid></grouplist></environment>
</comps>
"#;
        let groups = parse(xml).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!((groups[0].id.as_str(), groups[0].name.as_str()), ("lite-core", "Lite & core"));
        assert_eq!(groups[0].packages, ["lite-init", "libstdc++"]);
        assert!(groups[1].packages.is_empty());
        assert_eq!(parse("<comps/>").unwrap(), []);
    }

    #[test]
    fn what_is_not_comps_is_refused() {
        let group = |inner: &str| format!("<comps><group>{inner}</group></comps>");
        for bad in [
            String::new(),
            "text".into(),
            "<groups/>".into(),
            "<comps/><comps/>".into(),
            "<comps><group><id>a</id></group>".into(),
            "<comps><group></comps></group>".into(),
            "<!DOCTYPE comps [<!ENTITY a \"b\">]><comps/>".into(),
            group("<name>no id</name>"),
            group("<id>two words</id>"),
            group("<id>a</id><packagelist><packagereq/></packagelist>"),
            group("<id>a</id><packagelist><packagereq type=\"mandatry\">b</packagereq></packagelist>"),
            "<comps><group><id>a</id></group><group><id>a</id></group></comps>".into(),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }
}
