//! Minimal XML tree parsing and writing for RimWorld config and About.xml files.

use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

#[derive(Debug, Clone, Default)]
pub struct XmlNode {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    pub fn new(tag: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            attrs: Vec::new(),
            text: String::new(),
            children: Vec::new(),
        }
    }

    pub fn find(&self, tag: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    pub fn find_mut(&mut self, tag: &str) -> Option<&mut XmlNode> {
        self.children.iter_mut().find(|c| c.tag == tag)
    }

    pub fn find_all<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a XmlNode> + 'a {
        self.children.iter().filter(move |c| c.tag == tag)
    }

    pub fn find_text(&self, tag: &str) -> Option<&str> {
        self.find(tag).map(|c| c.text.as_str())
    }

    pub fn inner_text(&self) -> String {
        let mut out = self.text.clone();
        for child in &self.children {
            out.push_str(&child.inner_text());
        }
        out
    }

    pub fn set_or_add_child_text(&mut self, tag: &str, value: &str) {
        if let Some(child) = self.find_mut(tag) {
            child.attrs.clear();
            child.text = value.to_string();
            child.children.clear();
        } else {
            let mut node = XmlNode::new(tag);
            node.text = value.to_string();
            self.children.push(node);
        }
    }

    pub fn normalize_tags(&mut self, map: &dyn Fn(&str) -> Option<&'static str>) {
        if let Some(canon) = map(&self.tag.to_ascii_lowercase()) {
            self.tag = canon.to_string();
        }
        for child in &mut self.children {
            child.normalize_tags(map);
        }
    }

    pub fn to_xml_document(&self) -> String {
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        write_node(self, &mut out);
        out
    }
}

fn write_node(node: &XmlNode, out: &mut String) {
    out.push('<');
    out.push_str(&node.tag);
    for (k, v) in &node.attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(&escape_xml_attr(v));
        out.push('"');
    }
    if node.children.is_empty() && node.text.is_empty() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    if !node.text.is_empty() {
        out.push_str(&escape_xml(&node.text));
    }
    for child in &node.children {
        write_node(child, out);
    }
    out.push_str("</");
    out.push_str(&node.tag);
    out.push('>');
}

fn escape_xml_attr(input: &str) -> String {
    escape_xml(input).replace('"', "&quot;")
}

pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Decode raw XML bytes the way .NET File.ReadAllText / Python BOM sniffing does.
pub fn decode_bytes(raw: &[u8]) -> String {
    if raw.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return decode_utf32(&raw[4..], true);
    }
    if raw.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return decode_utf32(&raw[4..], false);
    }
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&raw[3..]).into_owned();
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&raw[2..], true);
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&raw[2..], false);
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if little_endian {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    let mut out: String = char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if bytes.len() % 2 != 0 {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    out
}

fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks_exact(4) {
        let code = if little_endian {
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        };
        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    if bytes.len() % 4 != 0 {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    out
}

fn build_node(e: &BytesStart<'_>, recover: bool) -> Result<XmlNode, String> {
    let mut node = XmlNode::new(String::from_utf8_lossy(e.name().as_ref()).into_owned());
    for attr in e.attributes() {
        match attr {
            Ok(a) => {
                let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
                let raw_val = String::from_utf8_lossy(a.value.as_ref()).into_owned();
                let val = match unescape(&raw_val) {
                    Ok(s) => s.into_owned(),
                    Err(err) => {
                        if recover {
                            raw_val
                        } else {
                            return Err(err.to_string());
                        }
                    }
                };
                node.attrs.push((key, val));
            }
            Err(err) => {
                if !recover {
                    return Err(err.to_string());
                }
            }
        }
    }
    Ok(node)
}

/// Parse an XML string into a root XmlNode. When `recover` is false, invalid tags or
/// unescaped `&` entities return Err, matching RimWorld / lxml strict About.xml parsing.
pub fn parse_xml(input: &str, recover: bool) -> Result<XmlNode, String> {
    let mut reader = Reader::from_str(input);
    reader.config_mut().check_end_names = !recover;
    reader.config_mut().trim_text(false);

    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let node = build_node(&e, recover)?;
                stack.push(node);
            }
            Ok(Event::Empty(e)) => {
                let node = build_node(&e, recover)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else if root.is_none() {
                    root = Some(node);
                } else if !recover {
                    return Err("extra content at end of document".to_string());
                }
            }
            Ok(Event::End(e)) => {
                let end_tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if recover {
                    if let Some(pos) = stack.iter().rposition(|n| n.tag == end_tag) {
                        while stack.len() > pos {
                            let finished = stack.pop().unwrap();
                            if let Some(parent) = stack.last_mut() {
                                parent.children.push(finished);
                            } else {
                                root = Some(finished);
                            }
                        }
                    }
                } else if let Some(finished) = stack.pop() {
                    if finished.tag != end_tag {
                        return Err(format!("mismatched closing tag </{end_tag}>"));
                    }
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(finished);
                    } else if root.is_none() {
                        root = Some(finished);
                    } else {
                        return Err("extra content at end of document".to_string());
                    }
                } else {
                    return Err(format!("unexpected closing tag </{end_tag}>"));
                }
            }
            Ok(Event::Text(e)) => {
                let raw = std::str::from_utf8(e.as_ref()).map_err(|err| err.to_string())?;
                let decoded = match unescape(raw) {
                    Ok(s) => s.into_owned(),
                    Err(err) => {
                        if recover {
                            raw.to_string()
                        } else {
                            return Err(err.to_string());
                        }
                    }
                };
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&decoded);
                } else if !recover && !decoded.trim().is_empty() {
                    return Err("text outside root element".to_string());
                }
            }
            Ok(Event::CData(e)) => {
                let decoded = String::from_utf8_lossy(e.as_ref());
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&decoded);
                }
            }
            Ok(Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_)) => {}
            Ok(Event::Eof) => break,
            Err(err) => {
                if recover {
                    break;
                }
                return Err(err.to_string());
            }
        }
    }

    if recover {
        while let Some(finished) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(finished);
            } else {
                root = Some(finished);
            }
        }
    } else if !stack.is_empty() {
        return Err("unclosed XML element".to_string());
    }

    root.ok_or_else(|| "empty XML document".to_string())
}
