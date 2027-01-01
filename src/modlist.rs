//! Installed mods, the player's load order, and dependency-safe subsets of it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::about::{parse_about, Dependency, Mod};
use crate::errors::UserError;
use crate::install::Game;
use crate::xml::{decode_bytes, escape_xml, parse_xml};

pub const CORE: &str = "ludeon.rimworld";
pub const PROBE_ID: &str = "rimbisect.probe";
pub const PROBE_FOLDER: &str = "rimbisect-probe";
pub const STEAM_POSTFIX: &str = "_steam";

fn read_mod(
    folder: &Path,
    version: &str,
    warnings: &mut Vec<String>,
    workshop_id: Option<String>,
    official: bool,
) -> Option<Mod> {
    let about_path = folder.join("About").join("About.xml");
    match parse_about(&about_path, version, workshop_id, official) {
        Ok(m) => {
            if let Some(ref prob) = m.problem {
                warnings.push(format!(
                    "{}: {}; the game calls it {}, and so does rimbisect",
                    folder.display(),
                    prob,
                    m.package_id
                ));
            }
            Some(m)
        }
        Err(err) => {
            warnings.push(format!(
                "skipped {}: could not read About.xml ({err})",
                folder.display()
            ));
            None
        }
    }
}

fn subfolders(path: Option<&Path>) -> Vec<PathBuf> {
    let Some(dir) = path else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.is_dir())
        .collect();
    folders.sort_by(|a, b| {
        let an = a
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let bn = b
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        an.cmp(&bn)
    });
    folders
}

fn twice_warning(package_id: &str, first: &Path, second: &Path) -> String {
    format!(
        "{package_id} is installed twice ({} and {}); the game ignores the second copy and so does rimbisect",
        first.display(),
        second.display()
    )
}

/// Every installed mod by lowercased packageId, matching RimWorld's duplicate/steam rules.
pub fn scan_mods(game: &Game, warnings: &mut Vec<String>) -> HashMap<String, Mod> {
    let version = game.short_version();
    let mut mods: HashMap<String, Mod> = HashMap::new();
    let mut workshop_seen: HashMap<String, PathBuf> = HashMap::new();

    for folder in subfolders(Some(&game.data_dir())) {
        if let Some(m) = read_mod(&folder, &version, warnings, None, true) {
            mods.insert(m.package_id.clone(), m);
        }
    }

    for folder in subfolders(Some(&game.mods_dir())) {
        if folder
            .file_name()
            .map(|n| n.to_string_lossy() == PROBE_FOLDER)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(m) = read_mod(&folder, &version, warnings, None, false) else {
            continue;
        };
        if let Some(existing) = mods.get(&m.package_id) {
            warnings.push(twice_warning(&m.package_id, &existing.folder, &folder));
            continue;
        }
        mods.insert(m.package_id.clone(), m);
    }

    let workshop_dir = game.workshop_dir();
    for folder in subfolders(workshop_dir.as_deref()) {
        let wid = folder.file_name().map(|n| n.to_string_lossy().into_owned());
        let Some(mut m) = read_mod(&folder, &version, warnings, wid, false) else {
            continue;
        };
        if let Some(existing_ws) = workshop_seen.get(&m.package_id) {
            warnings.push(twice_warning(&m.package_id, existing_ws, &folder));
            continue;
        }
        workshop_seen.insert(m.package_id.clone(), folder.clone());
        if let Some(local) = mods.get(&m.package_id) {
            warnings.push(format!(
                "{} is both a local mod ({}) and a workshop mod ({}); the local copy is {}, the workshop copy {}{}",
                m.package_id,
                local.folder.display(),
                folder.display(),
                m.package_id,
                m.package_id,
                STEAM_POSTFIX
            ));
            m.package_id.push_str(STEAM_POSTFIX);
        }
        mods.insert(m.package_id.clone(), m);
    }

    mods
}

#[derive(Debug, Clone)]
pub struct ModsConfig {
    pub version: String,
    pub active: Vec<String>,
    pub known_expansions: Vec<String>,
}

impl ModsConfig {
    pub fn to_xml(&self, active_override: Option<&[String]>) -> String {
        let active = active_override.unwrap_or(&self.active);
        let fmt_items = |values: &[String]| -> String {
            let mut out = String::new();
            for v in values {
                out.push_str("    <li>");
                out.push_str(&escape_xml(v));
                out.push_str("</li>\n");
            }
            out
        };
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ModsConfigData>\n  <version>{}</version>\n  <activeMods>\n{}  </activeMods>\n  <knownExpansions>\n{}  </knownExpansions>\n</ModsConfigData>\n",
            escape_xml(&self.version),
            fmt_items(active),
            fmt_items(&self.known_expansions)
        )
    }
}

pub fn read_mods_config(path: &Path) -> Result<ModsConfig, UserError> {
    if !path.is_file() {
        return Err(UserError::new(format!(
            "no ModsConfig.xml at {}. Start RimWorld once and quit from the main menu so it writes one, or pass the right file with --config.",
            path.display()
        )));
    }
    let raw = fs::read(path).map_err(|err| {
        UserError::new(format!(
            "could not read {}: {err}. If it is the game's own, start RimWorld once and quit from the main menu so it is written again.",
            path.display()
        ))
    })?;
    let text = decode_bytes(&raw);
    let root = parse_xml(&text, true).map_err(|err| {
        UserError::new(format!(
            "could not read {}: {err}. If it is the game's own, start RimWorld once and quit from the main menu so it is written again.",
            path.display()
        ))
    })?;
    if root.find("activeMods").is_none() {
        return Err(UserError::new(format!(
            "{} has no <activeMods> list; is it a ModsConfig.xml? If it is the game's own, start RimWorld once and quit from the main menu so it is written again.",
            path.display()
        )));
    }
    let items = |tag: &str| -> Vec<String> {
        root.find(tag)
            .map(|holder| {
                holder
                    .find_all("li")
                    .filter_map(|li| {
                        let s = li.text.trim();
                        if s.is_empty() {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let version = root.find_text("version").unwrap_or("").trim().to_string();
    Ok(ModsConfig {
        version,
        active: items("activeMods"),
        known_expansions: items("knownExpansions"),
    })
}

/// Newest modification time (UNIX seconds) of any file or directory under `folder`.
pub fn folder_mtime(folder: &Path) -> f64 {
    let mut newest: f64 = 0.0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(current) = stack.pop() {
        if let Ok(meta) = fs::metadata(&current) {
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                    newest = newest.max(dur.as_secs_f64());
                }
            }
        }
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                        newest = newest.max(dur.as_secs_f64());
                    }
                }
                if meta.is_dir() {
                    stack.push(path);
                }
            }
        }
    }
    newest
}

/// The player's active mods, in order, restricted to what is installed.
#[derive(Debug, Clone)]
pub struct LoadOrder {
    pub config: ModsConfig,
    pub mods: HashMap<String, Mod>,
    pub order: Vec<String>,
    pub spelling: HashMap<String, String>,
    pub by_base_id: HashMap<String, Vec<String>>,
}

impl LoadOrder {
    pub fn build(
        config: ModsConfig,
        mods: HashMap<String, Mod>,
        warnings: &mut Vec<String>,
    ) -> Result<Self, UserError> {
        let mut lo = Self {
            config,
            mods,
            order: Vec::new(),
            spelling: HashMap::new(),
            by_base_id: HashMap::new(),
        };

        for entry in &lo.config.active {
            let mut key = entry.to_lowercase();
            if !lo.mods.contains_key(&key) {
                if let Some(stripped) = key.strip_suffix(STEAM_POSTFIX) {
                    if lo.mods.contains_key(stripped) {
                        key = stripped.to_string();
                    }
                }
            }
            if key == PROBE_ID || lo.spelling.contains_key(&key) {
                continue;
            }
            if !lo.mods.contains_key(&key) {
                warnings.push(format!(
                    "{entry} is in the active list but not installed; the game skips it and so does rimbisect"
                ));
                continue;
            }
            lo.order.push(key.clone());
            lo.spelling.insert(key, entry.clone());
        }

        if !lo.spelling.contains_key(CORE) {
            return Err(UserError::new(
                "the active mod list does not include Core (ludeon.rimworld); enable Core in the game's mod manager first",
            ));
        }

        for pid in &lo.order {
            let base = lo.strip_steam_if_local(pid).to_string();
            lo.by_base_id.entry(base).or_default().push(pid.clone());
        }

        for pid in &lo.order {
            let mod_info = &lo.mods[pid];
            for dep in &mod_info.dependencies {
                if lo.providers(dep).is_empty() {
                    let dep_name = dep.name.as_deref().unwrap_or(&dep.package_id);
                    warnings.push(format!(
                        "{} ({}) needs {} ({}), which is not in the active list; rimbisect will not add it",
                        mod_info.name, pid, dep_name, dep.package_id
                    ));
                }
            }
            for other in &mod_info.incompatible_with {
                if let Some(actives) = lo.by_base_id.get(other) {
                    for active in actives {
                        warnings.push(format!(
                            "{} ({}) says it is incompatible with {} ({}), and both are active",
                            mod_info.name, pid, lo.mods[active].name, active
                        ));
                    }
                }
            }
        }

        Ok(lo)
    }

    fn strip_steam_if_local<'a>(&'a self, pid: &'a str) -> &'a str {
        match pid.strip_suffix(STEAM_POSTFIX) {
            Some(stripped) if self.mods.contains_key(stripped) => stripped,
            _ => pid,
        }
    }

    pub fn providers(&self, dep: &Dependency) -> Vec<String> {
        let mut out = Vec::new();
        for option in std::iter::once(dep.package_id.as_str())
            .chain(dep.alternatives.iter().map(String::as_str))
        {
            if let Some(pids) = self.by_base_id.get(option) {
                out.extend(pids.iter().cloned());
            }
        }
        out
    }

    /// ids plus their hard dependencies, transitively, taken from the active list only.
    pub fn closure<I, S>(&self, ids: I, excluded: &HashSet<String>) -> HashSet<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out: HashSet<String> = ids
            .into_iter()
            .filter_map(|id| {
                let s = id.as_ref();
                self.spelling.contains_key(s).then(|| s.to_string())
            })
            .collect();
        let mut stack: Vec<String> = out.iter().cloned().collect();
        while let Some(current) = stack.pop() {
            for dep in &self.mods[&current].dependencies {
                let options = self.providers(dep);
                let allowed: Vec<String> = options
                    .iter()
                    .filter(|p| !excluded.contains(p.as_str()))
                    .cloned()
                    .collect();
                let chosen = if allowed.is_empty() { options } else { allowed };
                for pid in chosen {
                    if out.insert(pid.clone()) {
                        stack.push(pid);
                    }
                }
            }
        }
        out
    }

    /// Active mods that stop loading if `ids` are removed, in load order.
    pub fn dependents<I, S>(&self, ids: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let initial: HashSet<String> = ids.into_iter().map(|s| s.as_ref().to_string()).collect();
        let mut gone = initial.clone();
        let mut changed = true;
        while changed {
            changed = false;
            let remaining: HashSet<&str> = self
                .order
                .iter()
                .map(String::as_str)
                .filter(|pid| !gone.contains(*pid))
                .collect();
            for pid in &self.order {
                if gone.contains(pid) {
                    continue;
                }
                for dep in &self.mods[pid].dependencies {
                    let options = self.providers(dep);
                    if !options.is_empty()
                        && !options.iter().any(|opt| remaining.contains(opt.as_str()))
                    {
                        gone.insert(pid.clone());
                        changed = true;
                        break;
                    }
                }
            }
        }
        self.order
            .iter()
            .filter(|pid| gone.contains(*pid) && !initial.contains(*pid))
            .cloned()
            .collect()
    }

    pub fn official(&self) -> Vec<String> {
        self.order
            .iter()
            .filter(|pid| self.mods[*pid].official)
            .cloned()
            .collect()
    }

    /// Non-blocking diagnostics for `rimbisect mods`: outdated supportedVersions and soft load-order inversions.
    pub fn diagnostics(&self, short_version: &str) -> Vec<String> {
        let mut out = Vec::new();
        let pos: HashMap<&str, usize> = self
            .order
            .iter()
            .enumerate()
            .map(|(i, pid)| (pid.as_str(), i))
            .collect();
        let mut seen_order = HashSet::new();

        for pid in &self.order {
            let m = &self.mods[pid];
            if !m.official
                && !m.supported_versions.is_empty()
                && !m.supported_versions.iter().any(|v| v == short_version)
            {
                let label = self.spelling.get(pid).map(String::as_str).unwrap_or(pid);
                out.push(format!(
                    "{} ({label}) lists supportedVersions {} (game is {short_version})",
                    m.name,
                    m.supported_versions.join(", ")
                ));
            }
            let my_pos = pos[pid.as_str()];
            for target in &m.load_after {
                if let Some(actives) = self.by_base_id.get(target) {
                    for active in actives {
                        if active != pid
                            && pos[active.as_str()] > my_pos
                            && seen_order.insert((pid.clone(), active.clone()))
                        {
                            out.push(format!(
                                "{} ({}) declares loadAfter {} ({}), but loads before it",
                                m.name, pid, self.mods[active].name, active
                            ));
                        }
                    }
                }
            }
            for target in &m.load_before {
                if let Some(actives) = self.by_base_id.get(target) {
                    for active in actives {
                        if active != pid
                            && pos[active.as_str()] < my_pos
                            && seen_order.insert((active.clone(), pid.clone()))
                        {
                            out.push(format!(
                                "{} ({}) declares loadBefore {} ({}), but loads after it",
                                m.name, pid, self.mods[active].name, active
                            ));
                        }
                    }
                }
            }
        }
        out
    }

    /// Player's order filtered to closure(ids, excluded), with the probe last.
    pub fn trial_list<I, S>(&self, ids: I, excluded: &HashSet<String>) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let keep = self.closure(ids, excluded);
        let mut list: Vec<String> = self
            .order
            .iter()
            .filter(|pid| keep.contains(*pid))
            .cloned()
            .collect();
        list.push(PROBE_ID.to_string());
        list
    }

    /// Like trial_list(ids, excluded), reordering only the mods named in `subset_order`.
    pub fn reordered_trial_list<I, S>(
        &self,
        ids: I,
        subset_order: &[String],
        excluded: &HashSet<String>,
    ) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let base = self.trial_list(ids, excluded);
        let body = &base[..base.len().saturating_sub(1)];
        let body_set: HashSet<&str> = body.iter().map(String::as_str).collect();
        let subset_set: HashSet<&str> = subset_order.iter().map(String::as_str).collect();
        let ordered_subset: Vec<&String> = subset_order
            .iter()
            .filter(|pid| body_set.contains(pid.as_str()))
            .collect();
        let positions: Vec<usize> = body
            .iter()
            .enumerate()
            .filter_map(|(i, pid)| subset_set.contains(pid.as_str()).then_some(i))
            .collect();
        if positions.len() != ordered_subset.len() {
            return base;
        }
        let mut result = base.clone();
        for (idx, pid) in positions.into_iter().zip(ordered_subset) {
            result[idx] = pid.clone();
        }
        result
    }

    pub fn written<I, S>(&self, ids: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        ids.into_iter()
            .map(|pid| {
                let s = pid.as_ref();
                self.spelling
                    .get(s)
                    .cloned()
                    .unwrap_or_else(|| s.to_string())
            })
            .collect()
    }

    pub fn fixed_config<I, S>(&self, remove: I) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let gone: HashSet<String> = self
            .written(remove)
            .into_iter()
            .map(|e| e.to_lowercase())
            .collect();
        let kept: Vec<String> = self
            .config
            .active
            .iter()
            .filter(|e| !gone.contains(&e.to_lowercase()))
            .cloned()
            .collect();
        self.config.to_xml(Some(&kept))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderFix {
    pub failing_order: Vec<String>,
    pub passing_order: Vec<String>,
    pub rules: Vec<(String, String)>,
    pub conflicts: Vec<String>,
    pub xml: String,
    pub trials: usize,
}

fn rule_conflicts(order: &LoadOrder, rules: &[(String, String)]) -> Vec<String> {
    let mut conflicts = Vec::new();
    for (m, after_m) in rules {
        let m_label = order.spelling.get(m).map(String::as_str).unwrap_or(m);
        let after_label = order
            .spelling
            .get(after_m)
            .map(String::as_str)
            .unwrap_or(after_m);
        let m_base = order.strip_steam_if_local(m);
        let after_base = order.strip_steam_if_local(after_m);
        if order.mods.get(m).is_some_and(|info| {
            info.load_before
                .iter()
                .any(|x| x == after_m || x == after_base)
        }) {
            conflicts.push(format!(
                "{m_label} declares <loadBefore>{after_label}</loadBefore>"
            ));
        }
        if order
            .mods
            .get(after_m)
            .is_some_and(|info| info.load_after.iter().any(|x| x == m || x == m_base))
        {
            conflicts.push(format!(
                "{after_label} declares <loadAfter>{m_label}</loadAfter>"
            ));
        }
    }
    conflicts
}

/// Apply `(mod, after_mod)` loadAfter constraints to `base_order`, keeping items as close to
/// `base_order` as possible. Returns None if the constraints form a cycle.
pub fn apply_load_after(base_order: &[String], rules: &[(String, String)]) -> Option<Vec<String>> {
    let index: HashMap<&str, usize> = base_order
        .iter()
        .enumerate()
        .map(|(i, pid)| (pid.as_str(), i))
        .collect();
    let mut succ: HashMap<&str, HashSet<&str>> = base_order
        .iter()
        .map(|pid| (pid.as_str(), HashSet::new()))
        .collect();
    let mut indegree: HashMap<&str, usize> =
        base_order.iter().map(|pid| (pid.as_str(), 0)).collect();

    for (m, after_m) in rules {
        if !index.contains_key(m.as_str()) || !index.contains_key(after_m.as_str()) || m == after_m
        {
            continue;
        }
        if succ.get_mut(after_m.as_str()).unwrap().insert(m.as_str()) {
            *indegree.get_mut(m.as_str()).unwrap() += 1;
        }
    }

    let mut ready: BinaryHeap<Reverse<(usize, &str)>> = base_order
        .iter()
        .filter(|pid| indegree[pid.as_str()] == 0)
        .map(|pid| Reverse((index[pid.as_str()], pid.as_str())))
        .collect();
    let mut result = Vec::with_capacity(base_order.len());
    while let Some(Reverse((_, current))) = ready.pop() {
        result.push(current.to_string());
        for &nxt in &succ[current] {
            let deg = indegree.get_mut(nxt).unwrap();
            *deg -= 1;
            if *deg == 0 {
                ready.push(Reverse((index[nxt], nxt)));
            }
        }
    }
    (result.len() == base_order.len()).then_some(result)
}

/// Render minimal About.xml `<loadAfter>` snippets grouped by target mod.
pub fn format_load_after_xml(
    rules: &[(String, String)],
    spelling: Option<&HashMap<String, String>>,
) -> String {
    let mut grouped: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (m, after_m) in rules {
        let targets = grouped.entry(m.as_str()).or_default();
        if !targets.contains(&after_m.as_str()) {
            targets.push(after_m.as_str());
        }
    }
    let mut blocks = Vec::new();
    for (m, deps) in grouped {
        let mod_label = spelling
            .and_then(|sp| sp.get(m))
            .map(String::as_str)
            .unwrap_or(m);
        let mut items = String::new();
        for dep in deps {
            let dep_label = spelling
                .and_then(|sp| sp.get(dep))
                .map(String::as_str)
                .unwrap_or(dep);
            items.push_str("  <li>");
            items.push_str(&escape_xml(dep_label));
            items.push_str("</li>\n");
        }
        blocks.push(format!(
            "<!-- About/About.xml for {mod_label} -->\n<loadAfter>\n{items}</loadAfter>"
        ));
    }
    blocks.join("\n")
}

fn internal_dep_edges(order: &LoadOrder, subset: &[String]) -> HashSet<(String, String)> {
    let subset_set: HashSet<&str> = subset.iter().map(String::as_str).collect();
    let mut edges = HashSet::new();
    for pid in subset {
        let Some(m) = order.mods.get(pid) else {
            continue;
        };
        for dep in &m.dependencies {
            let providers = order.providers(dep);
            if providers.len() == 1
                && subset_set.contains(providers[0].as_str())
                && providers[0] != *pid
            {
                edges.insert((pid.clone(), providers[0].clone()));
            }
        }
    }
    edges
}

fn respects_edges(perm: &[String], edges: &HashSet<(String, String)>) -> bool {
    let pos: HashMap<&str, usize> = perm
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_str(), i))
        .collect();
    edges.iter().all(
        |(m, dep)| match (pos.get(dep.as_str()), pos.get(m.as_str())) {
            (Some(dp), Some(mp)) => dp < mp,
            _ => true,
        },
    )
}

/// Topological swap delta-debugger on failing subsets |S| <= max_subset.
pub fn debug_load_order<F, E>(
    order: &LoadOrder,
    subset: &HashSet<String>,
    mut fails_order: F,
    keep: &HashSet<String>,
    excluded: &HashSet<String>,
    max_subset: usize,
) -> Result<Option<OrderFix>, E>
where
    F: FnMut(Vec<String>) -> Result<bool, E>,
{
    let orig: Vec<String> = order
        .order
        .iter()
        .filter(|pid| subset.contains(*pid))
        .cloned()
        .collect();
    if orig.len() < 2 || orig.len() > max_subset {
        return Ok(None);
    }
    let dep_edges = internal_dep_edges(order, &orig);
    let mut ids: HashSet<String> = orig.iter().cloned().collect();
    ids.extend(keep.iter().cloned());

    let mut cache: HashMap<Vec<String>, bool> = HashMap::new();
    cache.insert(orig.clone(), true);
    let mut trials: usize = 0;

    let mut fails = |perm: &[String]| -> Result<bool, E> {
        if let Some(&cached) = cache.get(perm) {
            return Ok(cached);
        }
        trials += 1;
        let mod_list = order.reordered_trial_list(&ids, perm, excluded);
        let res = fails_order(mod_list)?;
        cache.insert(perm.to_vec(), res);
        Ok(res)
    };

    // Phase 1: BFS over adjacent swaps to find a minimum-swap passing order.
    let mut visited: HashSet<Vec<String>> = HashSet::new();
    visited.insert(orig.clone());
    let mut queue: VecDeque<Vec<String>> = VecDeque::new();
    queue.push_back(orig.clone());
    let mut passing: Option<Vec<String>> = None;

    while let Some(current) = queue.pop_front() {
        if passing.is_some() {
            break;
        }
        for i in 0..current.len() - 1 {
            let mut nxt = current.clone();
            nxt.swap(i, i + 1);
            if visited.contains(&nxt) || !respects_edges(&nxt, &dep_edges) {
                continue;
            }
            visited.insert(nxt.clone());
            if !fails(&nxt)? {
                passing = Some(nxt);
                break;
            }
            queue.push_back(nxt);
        }
    }

    let Some(mut passing) = passing else {
        return Ok(None);
    };

    // Phase 2: Extract inversions and delta-debug to a 1-minimal rule set.
    let mut rules: Vec<(String, String)> = Vec::new();
    for (i, a) in orig.iter().enumerate() {
        for b in &orig[i + 1..] {
            let pos_a = passing.iter().position(|x| x == a).unwrap();
            let pos_b = passing.iter().position(|x| x == b).unwrap();
            if pos_a > pos_b {
                rules.push((a.clone(), b.clone()));
            }
        }
    }

    let mut changed = true;
    while changed && rules.len() > 1 {
        changed = false;
        for idx in 0..rules.len() {
            let mut reduced = rules.clone();
            reduced.remove(idx);
            let Some(candidate) = apply_load_after(&orig, &reduced) else {
                continue;
            };
            if !respects_edges(&candidate, &dep_edges) {
                continue;
            }
            if !fails(&candidate)? {
                rules = reduced;
                passing = candidate;
                changed = true;
                break;
            }
        }
    }

    let conflicts = rule_conflicts(order, &rules);
    let xml = format_load_after_xml(&rules, Some(&order.spelling));
    Ok(Some(OrderFix {
        failing_order: orig,
        passing_order: passing,
        rules,
        conflicts,
        xml,
        trials,
    }))
}
