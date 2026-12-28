//! Read a mod's About/About.xml the way RimWorld (Verse.ModMetaData) reads it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::xml::{decode_bytes, parse_xml, XmlNode};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Dependency {
    pub package_id: String,
    pub alternatives: Vec<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Mod {
    pub package_id: String,
    pub name: String,
    pub folder: PathBuf,
    pub workshop_id: Option<String>,
    pub official: bool,
    pub dependencies: Vec<Dependency>,
    pub load_after: Vec<String>,
    pub load_before: Vec<String>,
    pub incompatible_with: Vec<String>,
    pub supported_versions: Vec<String>,
    pub problem: Option<String>,
}

fn workshop_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d{6,})").unwrap())
}

fn canonical_tag(lower: &str) -> Option<&'static str> {
    match lower {
        "packageid" => Some("packageId"),
        "name" => Some("name"),
        "author" => Some("author"),
        "description" => Some("description"),
        "displayname" => Some("displayName"),
        "alternativepackageids" => Some("alternativePackageIds"),
        "supportedversions" => Some("supportedVersions"),
        "moddependencies" => Some("modDependencies"),
        "loadafter" => Some("loadAfter"),
        "forceloadafter" => Some("forceLoadAfter"),
        "loadbefore" => Some("loadBefore"),
        "forceloadbefore" => Some("forceLoadBefore"),
        "incompatiblewith" => Some("incompatibleWith"),
        "moddependenciesbyversion" => Some("modDependenciesByVersion"),
        "loadafterbyversion" => Some("loadAfterByVersion"),
        "forceloadafterbyversion" => Some("forceLoadAfterByVersion"),
        "loadbeforebyversion" => Some("loadBeforeByVersion"),
        "forceloadbeforebyversion" => Some("forceLoadBeforeByVersion"),
        "incompatiblewithbyversion" => Some("incompatibleWithByVersion"),
        _ => None,
    }
}

fn li_texts(node: &XmlNode) -> Vec<String> {
    node.find_all("li")
        .filter_map(|li| {
            let trimmed = li.text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .collect()
}

fn texts(node: &XmlNode, tag: &str) -> Option<Vec<String>> {
    node.find(tag).map(li_texts)
}

fn for_version<'a>(root: &'a XmlNode, tag: &str, version: &str) -> Option<&'a XmlNode> {
    let holder = root.find(&format!("{tag}ByVersion"))?;
    holder.find(&format!("v{version}"))
}

fn id_list(root: &XmlNode, tag: &str, version: &str) -> Vec<String> {
    let items = if let Some(versioned) = for_version(root, tag, version) {
        li_texts(versioned)
    } else {
        texts(root, tag).unwrap_or_default()
    };
    items.into_iter().map(|s| s.to_lowercase()).collect()
}

fn dependencies(root: &XmlNode, version: &str) -> Vec<Dependency> {
    let holder =
        for_version(root, "modDependencies", version).or_else(|| root.find("modDependencies"));
    let Some(holder) = holder else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for li in holder.find_all("li") {
        let pid = li
            .find_text("packageId")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if pid.is_empty() {
            continue;
        }
        let alternatives = texts(li, "alternativePackageIds")
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.to_lowercase())
            .collect();
        let name = li
            .find_text("displayName")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        out.push(Dependency {
            package_id: pid,
            alternatives,
            name,
        });
    }
    out
}

fn published_id(about_dir: &Path) -> Option<String> {
    let raw = fs::read(about_dir.join("PublishedFileId.txt")).ok()?;
    let text = decode_bytes(&raw);
    workshop_id_re()
        .captures(&text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// GenText.StableStringHash and ConvertToASCII, as ModMetaData.TryParsePackageId uses them.
pub fn made_up_id(author: &str, name: &str, description: &str) -> String {
    let mut text = String::from("none");
    if !description.is_empty() {
        let mut number: u32 = 23;
        for unit in description.encode_utf16() {
            number = number.wrapping_mul(31).wrapping_add(u32::from(unit));
        }
        let signed = number as i32;
        let digits = signed.to_string().replace('-', "");
        text = digits.chars().take(3).collect();
    }
    let to_ascii = |part: &str| -> String {
        part.encode_utf16()
            .map(|u| {
                if u < 0x80 && (u as u8 as char).is_ascii_alphanumeric() {
                    u as u8 as char
                } else {
                    ((u % 25) as u8 + 65) as char
                }
            })
            .collect()
    };
    let combined_author = format!("{author}{text}");
    format!("{}.{}", to_ascii(&combined_author), to_ascii(name)).to_lowercase()
}

fn read_root(path: &Path) -> Result<Option<XmlNode>, std::io::Error> {
    let raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let text = decode_bytes(&raw);
    let Ok(mut root) = parse_xml(&text, false) else {
        return Ok(None);
    };
    root.normalize_tags(&canonical_tag);
    Ok(Some(root))
}

fn inner(root: &XmlNode, tag: &str, default: &str) -> String {
    root.find(tag)
        .map(XmlNode::inner_text)
        .unwrap_or_else(|| default.to_string())
}

/// Parse About.xml, which may not exist; the game still loads such a folder as a mod.
pub fn parse_about(
    path: &Path,
    version: &str,
    workshop_id: Option<String>,
    official: bool,
) -> Result<Mod, std::io::Error> {
    let about_dir = path.parent().unwrap_or_else(|| Path::new(""));
    let folder = about_dir
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let folder_name = folder
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (root, mut problem) = match read_root(path)? {
        Some(node) => (node, None),
        None => {
            let msg = if path.exists() {
                "About.xml could not be read"
            } else {
                "there is no About/About.xml"
            };
            (XmlNode::new("ModMetaData"), Some(msg.to_string()))
        }
    };

    let raw_name = inner(&root, "name", "");
    let name = if raw_name.is_empty() {
        if workshop_id.is_some() {
            format!("Workshop mod {folder_name}")
        } else {
            folder_name.clone()
        }
    } else {
        raw_name
    };

    let mut package_id = inner(&root, "packageId", "").trim().to_lowercase();
    if package_id.is_empty() {
        let author = inner(&root, "author", "Anonymous");
        let description = inner(&root, "description", "No description provided.");
        package_id = made_up_id(&author, &name, &description);
        if problem.is_none() {
            problem = Some("About.xml has no packageId".to_string());
        }
    }

    let resolved_workshop = workshop_id.or_else(|| {
        published_id(about_dir).or_else(|| {
            let re = workshop_id_re();
            if let Some(m) = re.find(&folder_name) {
                if m.start() == 0 && m.end() == folder_name.len() {
                    return Some(folder_name.clone());
                }
            }
            None
        })
    });

    let mut load_after = id_list(&root, "loadAfter", version);
    load_after.extend(id_list(&root, "forceLoadAfter", version));
    let mut load_before = id_list(&root, "loadBefore", version);
    load_before.extend(id_list(&root, "forceLoadBefore", version));

    Ok(Mod {
        package_id,
        name: name.trim().to_string(),
        folder,
        workshop_id: resolved_workshop,
        official,
        dependencies: dependencies(&root, version),
        load_after,
        load_before,
        incompatible_with: id_list(&root, "incompatibleWith", version),
        supported_versions: texts(&root, "supportedVersions").unwrap_or_default(),
        problem,
    })
}
