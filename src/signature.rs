//! Turn logged errors into signatures and decide whether a trial reproduced one.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{json, Value};

const FRAMEWORK: [&str; 8] = [
    "System.",
    "UnityEngine.",
    "UnityStubs.",
    "Mono.",
    "Microsoft.",
    "Brutal.",
    "Waylith.",
    "Verse.Log.",
];

fn guid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap()
    })
}

fn hex_candidate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:0x[0-9a-f]+|[0-9a-f]{8,})\b").unwrap())
}

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?").unwrap())
}

fn frame_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*at\s+(?:\(wrapper [^)]*\)\s*)?([^(\s]+)").unwrap())
}

fn exception_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:[A-Za-z_]\w*\.)+\w*Exception\b").unwrap())
}

fn generic_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]]*\]").unwrap())
}

fn dmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"DMD<.*::([^>]+)>+").unwrap())
}

fn harmony_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^MonoMod\.Utils\.DynamicMethodDefinition\.|_Patch\d+$").unwrap())
}

fn ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\[Ref ([0-9A-F]+)\]( Duplicate stacktrace)?").unwrap())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace `(?<!\w)'[^'\n]*'(?!\w)|"[^"\n]*"` with `<Q>` without regex lookaround.
fn replace_quoted(input: &str) -> String {
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        if ch == '"' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].1 != '"' && chars[j].1 != '\n' {
                j += 1;
            }
            if j < chars.len() && chars[j].1 == '"' {
                out.push_str("<Q>");
                i = j + 1;
                continue;
            }
        } else if ch == '\'' {
            let prev_is_word = i > 0 && is_word_char(chars[i - 1].1);
            if !prev_is_word {
                let mut j = i + 1;
                while j < chars.len() && chars[j].1 != '\'' && chars[j].1 != '\n' {
                    j += 1;
                }
                if j < chars.len() && chars[j].1 == '\'' {
                    let next_is_word = j + 1 < chars.len() && is_word_char(chars[j + 1].1);
                    if !next_is_word {
                        out.push_str("<Q>");
                        i = j + 1;
                        continue;
                    }
                }
            }
        }
        let end = if i + 1 < chars.len() {
            chars[i + 1].0
        } else {
            input.len()
        };
        out.push_str(&input[byte_idx..end]);
        i += 1;
    }
    out
}

pub fn normalize(line: &str) -> String {
    let line = guid_re().replace_all(line, "<GUID>");
    let line = hex_candidate_re().replace_all(&line, |caps: &Captures<'_>| {
        let m = &caps[0];
        if m.starts_with("0x") || m.starts_with("0X") {
            "<HEX>".to_string()
        } else {
            let has_alpha = m.bytes().any(|b| b.is_ascii_alphabetic());
            let has_digit = m.bytes().any(|b| b.is_ascii_digit());
            if has_alpha && has_digit {
                "<HEX>".to_string()
            } else {
                m.to_string()
            }
        }
    });
    let line = replace_quoted(&line);
    let line = number_re().replace_all(&line, "<N>");
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_method(frame_target: &str) -> String {
    let no_gen = generic_re().replace_all(frame_target, "");
    let no_dmd = dmd_re().replace_all(&no_gen, "$1");
    let no_harm = harmony_re().replace_all(&no_dmd, "");
    let parts: Vec<&str> = no_harm.split('.').collect();
    let tail = if parts.len() >= 3 && parts[parts.len() - 2].is_empty() {
        parts[parts.len() - 3..].join(".")
    } else if parts.len() >= 2 {
        parts[parts.len() - 2..].join(".")
    } else {
        parts.join(".")
    };
    normalize(&tail)
}

pub fn signature_of(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let frames: Vec<&str> = lines[1..]
        .iter()
        .filter_map(|l| {
            frame_re()
                .captures(l)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
        })
        .collect();
    let chosen = frames
        .iter()
        .copied()
        .find(|f| !FRAMEWORK.iter().any(|pfx| f.starts_with(pfx)))
        .or_else(|| frames.first().copied());
    let Some(frame) = chosen else {
        return normalize(lines[0]);
    };
    let head = exception_re()
        .find(lines[0])
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| normalize(lines[0]));
    format!("{head} | {}", clean_method(frame))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorGroup {
    pub signature: String,
    pub example: String,
    pub count: usize,
}

impl ErrorGroup {
    pub fn headline(&self) -> String {
        self.example
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .unwrap_or_default()
    }
}

/// Group `(text, repeats)` pairs by signature: exceptions first, then most frequent, ties in log order.
pub fn group_errors(errors: &[(String, usize)]) -> Vec<ErrorGroup> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, ErrorGroup> = HashMap::new();
    let mut refs: HashMap<String, String> = HashMap::new();

    for (text, repeats) in errors {
        let cap = ref_re().captures(text);
        let is_dup = cap.as_ref().and_then(|c| c.get(2)).is_some();
        let ref_id = cap
            .as_ref()
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());

        let mut sig = if is_dup {
            ref_id
                .as_deref()
                .and_then(|id| refs.get(id))
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };
        if sig.is_empty() {
            sig = signature_of(text);
        }
        if let Some(id) = ref_id {
            if !is_dup {
                refs.insert(id, sig.clone());
            }
        }
        if sig.is_empty() {
            continue;
        }
        if let Some(group) = groups.get_mut(&sig) {
            group.count += repeats;
        } else {
            order.push(sig.clone());
            groups.insert(
                sig.clone(),
                ErrorGroup {
                    signature: sig,
                    example: text.clone(),
                    count: *repeats,
                },
            );
        }
    }

    let mut out: Vec<ErrorGroup> = order
        .into_iter()
        .filter_map(|sig| groups.remove(&sig))
        .collect();
    out.sort_by_key(|g| (!g.example.contains("Exception"), std::cmp::Reverse(g.count)));
    out
}

#[derive(Debug, Clone, Default)]
pub struct Criterion {
    pub signature: Option<String>,
    pub pattern: Option<Regex>,
    pub slower_than: Option<f64>,
    pub label: String,
}

impl Criterion {
    pub fn error_matches(&self, text: &str) -> bool {
        if let Some(ref sig) = self.signature {
            return signature_of(text) == *sig;
        }
        if let Some(ref re) = self.pattern {
            return re.is_match(text);
        }
        false
    }

    pub fn line_matches(&self, line: &str) -> bool {
        self.pattern
            .as_ref()
            .map(|re| re.is_match(line))
            .unwrap_or(false)
    }

    pub fn describe(&self) -> Value {
        if let Some(ref sig) = self.signature {
            return json!({
                "kind": "signature",
                "value": sig,
                "example": self.label,
            });
        }
        if let Some(ref re) = self.pattern {
            if !self.label.is_empty() {
                return json!({
                    "kind": "text",
                    "value": self.label,
                });
            }
            return json!({
                "kind": "regex",
                "value": re.as_str(),
            });
        }
        if let Some(secs) = self.slower_than {
            return json!({
                "kind": "slower_than",
                "value": clean_json_num(secs),
            });
        }
        json!({
            "kind": "crash",
            "value": Value::Null,
        })
    }
}

pub fn clean_json_num(v: f64) -> Value {
    if v.fract() == 0.0 && v.is_finite() && v >= (i64::MIN as f64) && v <= (i64::MAX as f64) {
        Value::Number((v as i64).into())
    } else {
        json!(v)
    }
}

/// Format a float like Python's `{x:g}` (stripping trailing `.0` for whole numbers).
pub fn fmt_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn waylith_error_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d+ +(?:ERROR|FATAL) +").unwrap()
    })
}

fn waylith_any_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d+ +(?:INFO|WARN|ERROR|FATAL|DEBUG|TRACE) +",
        )
        .unwrap()
    })
}

fn is_unity_error_start(line: &str) -> bool {
    line.starts_with("XML error:")
        || line.starts_with("Could not resolve cross-reference")
        || line.starts_with("Error while ")
        || line.starts_with("Caught exception")
        || line.starts_with("Root level exception")
        || line.starts_with("Exception ")
        || line.starts_with("NullReferenceException")
        || line.starts_with("ArgumentException")
        || line.starts_with("InvalidOperationException")
        || exception_re().is_match(line)
}

fn is_error_continuation(raw: &str, stripped: &str) -> bool {
    if raw.starts_with(' ') || raw.starts_with('\t') {
        return true;
    }
    stripped.starts_with("at ")
        || stripped.starts_with("--->")
        || stripped.starts_with("--- End of inner exception")
        || stripped.starts_with("[Ref ")
        || stripped.starts_with("Objects:")
}

/// Extract `(error_text, 1)` entries from a Unity 1.6 or Waylith 1.7 `Player.log`.
pub fn parse_player_log_errors(text: &str) -> Vec<(String, usize)> {
    let mut entries: Vec<(String, usize)> = Vec::new();
    let mut current: Vec<String> = Vec::new();

    let flush = |cur: &mut Vec<String>, out: &mut Vec<(String, usize)>| {
        if !cur.is_empty() {
            out.push((cur.join("\n"), 1));
            cur.clear();
        }
    };

    for raw in text.lines() {
        let stripped = crate::trial::strip_log_line(raw);
        let is_waylith_hdr = waylith_any_header_re().is_match(raw);
        if is_waylith_hdr {
            flush(&mut current, &mut entries);
            if (waylith_error_header_re().is_match(raw) || stripped.starts_with("XML error:"))
                && !stripped.starts_with(crate::trial::PROBE_LINE)
                && !stripped.trim().is_empty()
            {
                current.push(stripped);
            }
            continue;
        }
        if !current.is_empty() {
            if is_error_continuation(raw, &stripped) {
                if current.len() < 40 && !stripped.trim().is_empty() {
                    current.push(stripped);
                }
                continue;
            }
            flush(&mut current, &mut entries);
        }
        if !stripped.starts_with(crate::trial::PROBE_LINE) && is_unity_error_start(&stripped) {
            current.push(stripped);
        }
    }
    flush(&mut current, &mut entries);
    entries
}

/// Short literal snippet from an error headline suitable for `--match-text`.
pub fn suggested_match_text(headline: &str) -> String {
    let trimmed = headline.trim();
    let trimmed = trimmed
        .strip_prefix("XML error:")
        .map(str::trim)
        .unwrap_or(trimmed);
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 60 {
        return trimmed.to_string();
    }
    let slice: String = chars[..60].iter().collect();
    if let Some(pos) = slice.rfind(' ') {
        if pos >= 20 {
            return slice[..pos].trim_end().to_string();
        }
    }
    slice.trim_end().to_string()
}
