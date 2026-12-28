//! Narrow a failing mod list down to the minimal set of mods the failure requires.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::errors::{Inconclusive, RunError, UserError};
use crate::modlist::{LoadOrder, STEAM_POSTFIX};
use crate::signature::Criterion;
use crate::trial::{Launcher, Trial, CRASH, FAIL, PASS, UNRESOLVED};

pub const CRASHED_AGAIN: &str = "crashed, again";

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_.\-]{2,}").unwrap())
}

/// Load and validate a `rimpatch --export-priors` JSON file (`schema_version: 1`).
pub fn load_priors(path: &Path) -> Result<Value, UserError> {
    let text = fs::read_to_string(path).map_err(|err| {
        UserError::new(format!(
            "--priors {}: could not read file ({err})",
            path.display()
        ))
    })?;
    let raw: Value = serde_json::from_str(&text).map_err(|err| {
        UserError::new(format!("--priors {}: invalid JSON ({err})", path.display()))
    })?;
    let Some(obj) = raw.as_object() else {
        return Err(UserError::new(format!(
            "--priors {}: expected a JSON object",
            path.display()
        )));
    };
    if let Some(version) = obj.get("schema_version") {
        if version.as_i64() != Some(1) {
            return Err(UserError::new(format!(
                "--priors {}: unsupported schema_version {version} (expected 1)",
                path.display()
            )));
        }
    }
    Ok(raw)
}

/// Combine Harmony stack-frame suspects and optional rimpatch priors into a ranked,
/// deduplicated list of candidate packageIds.
pub fn rank_suspects(
    candidates: &[String],
    probe_suspects: &[String],
    priors: Option<&Value>,
    error_texts: &[String],
) -> Vec<String> {
    let cand_set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
    if cand_set.is_empty() {
        return Vec::new();
    }

    let mut by_base: HashMap<String, Vec<String>> = HashMap::new();
    for pid in candidates {
        by_base.entry(pid.clone()).or_default().push(pid.clone());
        if let Some(base) = pid.strip_suffix(STEAM_POSTFIX) {
            by_base
                .entry(base.to_string())
                .or_default()
                .push(pid.clone());
        }
    }

    let mut ranked: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut add = |raw_pid: &str| {
        let key = raw_pid.trim().to_lowercase();
        if key.is_empty() {
            return;
        }
        if let Some(matches) = by_base.get(&key) {
            for matched in matches {
                if cand_set.contains(matched.as_str()) && seen.insert(matched.clone()) {
                    ranked.push(matched.clone());
                }
            }
        }
    };

    // Tier 1: live Harmony / exception stack-frame blame from the probe.
    for pid in probe_suspects {
        add(pid);
    }

    let Some(priors_obj) = priors.and_then(Value::as_object) else {
        return ranked;
    };

    // Tier 2: defs mentioned in failing error text matched against def_patchers / def_owners.
    let def_patchers = priors_obj.get("def_patchers").and_then(Value::as_object);
    let def_owners = priors_obj.get("def_owners").and_then(Value::as_object);
    if (def_patchers.is_some() || def_owners.is_some()) && !error_texts.is_empty() {
        let mut tokens: BTreeSet<String> = BTreeSet::new();
        for text in error_texts {
            for m in token_re().find_iter(text) {
                tokens.insert(m.as_str().to_string());
            }
        }
        let mut def_scores: HashMap<String, i64> = HashMap::new();
        let mut first_seen: HashMap<String, usize> = HashMap::new();
        let mut order_counter: usize = 0;

        for (mapping, weight) in [(def_patchers, 3i64), (def_owners, 2i64)] {
            let Some(map) = mapping else { continue };
            for def_name in &tokens {
                let Some(Value::Array(owners)) = map.get(def_name) else {
                    continue;
                };
                for owner_val in owners {
                    let Some(owner) = owner_val.as_str() else {
                        continue;
                    };
                    let key = owner.trim().to_lowercase();
                    if !by_base.contains_key(&key) {
                        continue;
                    }
                    *def_scores.entry(key.clone()).or_insert(0) += weight;
                    if let std::collections::hash_map::Entry::Vacant(e) = first_seen.entry(key) {
                        e.insert(order_counter);
                        order_counter += 1;
                    }
                }
            }
        }

        let mut scored_keys: Vec<String> = def_scores.keys().cloned().collect();
        scored_keys.sort_by(|a, b| {
            def_scores[b]
                .cmp(&def_scores[a])
                .then_with(|| first_seen[a].cmp(&first_seen[b]))
                .then_with(|| a.cmp(b))
        });
        for key in scored_keys {
            add(&key);
        }
    }

    // Tier 3: pre-ranked static suspects, finding counts, and duplicate-def owners.
    if let Some(Value::Array(static_suspects)) = priors_obj.get("suspect_package_ids") {
        for val in static_suspects {
            if let Some(pid) = val.as_str() {
                add(pid);
            }
        }
    }
    if let Some(Value::Object(finding_counts)) = priors_obj.get("finding_counts") {
        let mut ordered: Vec<(&str, f64)> = finding_counts
            .iter()
            .filter_map(|(k, v)| {
                let n = v.as_f64()?;
                (n > 0.0).then_some((k.as_str(), n))
            })
            .collect();
        ordered.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });
        for (pid, _) in ordered {
            add(pid);
        }
    }
    if let Some(Value::Array(dup_defs)) = priors_obj.get("duplicate_defs") {
        for entry in dup_defs {
            if let Some(Value::Array(owners)) = entry.get("owners") {
                for val in owners {
                    if let Some(pid) = val.as_str() {
                        add(pid);
                    }
                }
            }
        }
    }

    ranked
}

/// One trial, retried once on UNRESOLVED or (without `--crash-is-fail`) on CRASH.
pub fn run_answered<F>(
    launcher: &mut dyn Launcher,
    mods: Vec<String>,
    initial_label: &str,
    criterion: Option<&Criterion>,
    crash_is_fail: bool,
    log: &mut F,
) -> Result<Trial, RunError>
where
    F: FnMut(&str),
{
    let mut label = initial_label.to_string();
    let mut unresolved_count = 0usize;
    let mut crash_count = 0usize;
    loop {
        let trial = launcher.run(mods.clone(), &label, criterion)?;
        if trial.outcome == UNRESOLVED {
            unresolved_count += 1;
            label = "no answer, again".to_string();
        } else if trial.outcome == CRASH && !crash_is_fail && crash_count == 0 {
            crash_count += 1;
            label = CRASHED_AGAIN.to_string();
        } else {
            return Ok(trial);
        }
        log(&trial.line());
        if unresolved_count == 2 {
            let reason = trial
                .excerpt
                .lines()
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("no result");
            let log_ref = trial.log.as_deref().unwrap_or("-");
            return Err(RunError::Inconclusive(Inconclusive {
                message: format!(
                    "trial {} gave no answer twice on the same {} mods ({reason})",
                    trial.number,
                    trial.mod_count()
                ),
                advice: format!(
                    "Its mod list is in report.json and the game's log in {log_ref}; if it timed out, a longer --timeout may get through"
                ),
                trial_number: Some(trial.number),
            }));
        }
    }
}

enum FindOutcome {
    Found(HashSet<String>),
    Unconfirmed,
}

pub struct Search<'a, F: FnMut(&str)> {
    pub order: &'a LoadOrder,
    pub launcher: &'a mut dyn Launcher,
    pub criterion: &'a Criterion,
    pub keep: HashSet<String>,
    pub repeats: usize,
    pub crash_is_fail: bool,
    pub log: F,
    cache: HashMap<Vec<String>, bool>,
    seeded: HashSet<Vec<String>>,
    pub flaky: Vec<Value>,
    pub saw_pass: bool,
    pub base_fails: bool,
    baseline: HashSet<String>,
    pub groups: Vec<HashSet<String>>,
    pub excluded: HashSet<String>,
}

impl<'a, F: FnMut(&str)> Search<'a, F> {
    pub fn new(
        order: &'a LoadOrder,
        launcher: &'a mut dyn Launcher,
        criterion: &'a Criterion,
        keep: HashSet<String>,
        repeats: usize,
        crash_is_fail: bool,
        log: F,
    ) -> Self {
        Self {
            order,
            launcher,
            criterion,
            keep,
            repeats: repeats.max(1),
            crash_is_fail,
            log,
            cache: HashMap::new(),
            seeded: HashSet::new(),
            flaky: Vec::new(),
            saw_pass: false,
            base_fails: false,
            baseline: HashSet::new(),
            groups: Vec::new(),
            excluded: HashSet::new(),
        }
    }

    fn mods_for(&self, ids: &HashSet<String>) -> Vec<String> {
        let union: HashSet<&str> = ids
            .iter()
            .chain(self.keep.iter())
            .map(String::as_str)
            .collect();
        self.order.trial_list(union, &self.excluded)
    }

    fn key_for(&self, ids: &HashSet<String>) -> Vec<String> {
        let mut key = self.mods_for(ids);
        key.sort();
        key.dedup();
        key
    }

    pub fn record(&mut self, ids: &[String], failed: bool) {
        let set: HashSet<String> = ids.iter().cloned().collect();
        let key = self.key_for(&set);
        self.cache.insert(key, failed);
        self.start_from(&set);
        self.saw_pass |= !failed;
    }

    fn start_from(&mut self, ids: &HashSet<String>) {
        self.baseline = ids.clone();
        let key = self.key_for(ids);
        self.seeded.insert(key);
    }

    fn unseed(&mut self, ids: &HashSet<String>) -> bool {
        let key = self.key_for(ids);
        if !self.seeded.remove(&key) {
            return false;
        }
        self.cache.remove(&key);
        true
    }

    fn known(&self, ids: &HashSet<String>) -> Option<bool> {
        self.cache.get(&self.key_for(ids)).copied()
    }

    pub fn fails(&mut self, ids: &HashSet<String>, label: &str) -> Result<bool, RunError> {
        let mods = self.mods_for(ids);
        let mut key = mods.clone();
        key.sort();
        key.dedup();
        if let Some(&cached) = self.cache.get(&key) {
            return Ok(cached);
        }
        let mut outcomes: Vec<bool> = Vec::new();
        let mut runs: Vec<Trial> = Vec::new();
        while outcomes.len() < self.repeats && !outcomes.iter().any(|&b| b) {
            let trial = run_answered(
                self.launcher,
                mods.clone(),
                label,
                Some(self.criterion),
                self.crash_is_fail,
                &mut self.log,
            )?;
            (self.log)(&trial.line());
            let failed = trial.outcome == FAIL || (self.crash_is_fail && trial.outcome == CRASH);
            outcomes.push(failed);
            runs.push(trial);
        }
        let failed = outcomes.iter().any(|&b| b);
        let all_same = outcomes.iter().all(|&b| b == outcomes[0]);
        if !all_same {
            let mod_count = runs[0].mod_count();
            let numbers: Vec<usize> = runs.iter().map(|t| t.number).collect();
            let outs: Vec<&str> = runs.iter().map(|t| t.outcome.as_str()).collect();
            self.flaky.push(json!({
                "mods": mod_count,
                "trials": numbers,
                "outcomes": outs,
            }));
            (self.log)(&format!(
                "           flaky: the same {mod_count} mods passed and then failed"
            ));
        }
        self.cache.insert(key, failed);
        self.saw_pass |= runs.iter().any(|t| t.outcome == PASS);
        Ok(failed)
    }

    fn find_inner(
        &mut self,
        candidates: &[String],
        fixed: &HashSet<String>,
        verified: bool,
    ) -> Result<FindOutcome, RunError> {
        if candidates.len() == 1 {
            let mut single = fixed.clone();
            single.insert(candidates[0].clone());
            if !verified && !self.fails(&single, "bisect")? {
                return Ok(FindOutcome::Unconfirmed);
            }
            return Ok(FindOutcome::Found(
                self.through_dependencies(&candidates[0], fixed)?,
            ));
        }
        let half = candidates.len() / 2;
        let first = &candidates[..half];
        let second = &candidates[half..];

        let mut fixed_first = fixed.clone();
        fixed_first.extend(first.iter().cloned());
        if self.fails(&fixed_first, "bisect")? {
            return self.find_inner(first, fixed, true);
        }

        let mut fixed_second = fixed.clone();
        fixed_second.extend(second.iter().cloned());
        let mut second_fails = self.known(&fixed_second);
        if second_fails.is_none() && verified {
            match self.find_inner(second, fixed, false)? {
                FindOutcome::Found(found) => return Ok(FindOutcome::Found(found)),
                FindOutcome::Unconfirmed => {
                    second_fails = self.known(&fixed_second);
                }
            }
        }
        let second_fails = match second_fails {
            Some(v) => v,
            None => self.fails(&fixed_second, "bisect")?,
        };
        if second_fails {
            return self.find_inner(second, fixed, true);
        }
        if !verified {
            return Ok(FindOutcome::Unconfirmed);
        }
        if !fixed.is_empty() {
            self.recheck_baseline()?;
        }
        let needed_second = match self.find_inner(second, &fixed_first, true)? {
            FindOutcome::Found(s) => s,
            FindOutcome::Unconfirmed => unreachable!(),
        };
        let mut fixed_with_second = fixed.clone();
        fixed_with_second.extend(needed_second.iter().cloned());
        let needed_first = match self.find_inner(first, &fixed_with_second, true)? {
            FindOutcome::Found(s) => s,
            FindOutcome::Unconfirmed => unreachable!(),
        };
        let mut both = needed_first;
        both.extend(needed_second);
        Ok(FindOutcome::Found(both))
    }

    fn find(
        &mut self,
        candidates: &[String],
        fixed: &HashSet<String>,
    ) -> Result<HashSet<String>, RunError> {
        match self.find_inner(candidates, fixed, true)? {
            FindOutcome::Found(set) => Ok(set),
            FindOutcome::Unconfirmed => unreachable!(),
        }
    }

    fn recheck_baseline(&mut self) -> Result<(), RunError> {
        let base = self.baseline.clone();
        if self.unseed(&base) && !self.fails(&base, "first failing list again")? {
            return Err(RunError::Inconclusive(Inconclusive {
                message: "the error did not show again on the list the search started from"
                    .to_string(),
                advice: self.flaky_advice(),
                trial_number: None,
            }));
        }
        Ok(())
    }

    fn flaky_advice(&self) -> String {
        let more = self.repeats + 2;
        format!("It may not show up every time; --repeats {more} runs each passing list up to {more} times")
    }

    fn minimal(&mut self, mut found: HashSet<String>) -> Result<HashSet<String>, RunError> {
        let ordered: Vec<String> = self
            .order
            .order
            .iter()
            .filter(|p| found.contains(*p))
            .cloned()
            .collect();
        for pid in ordered {
            let mut rest = found.clone();
            rest.remove(&pid);
            if rest.is_empty() || self.key_for(&rest) == self.key_for(&found) {
                continue;
            }
            if self.known(&rest) == Some(false) {
                let key = self.key_for(&rest);
                self.cache.remove(&key);
            }
            if self.fails(&rest, "without one culprit")? {
                found = rest;
            }
        }
        Ok(found)
    }

    fn through_dependencies(
        &mut self,
        pid: &str,
        fixed: &HashSet<String>,
    ) -> Result<HashSet<String>, RunError> {
        let base_ids: HashSet<&str> = fixed
            .iter()
            .chain(self.keep.iter())
            .map(String::as_str)
            .collect();
        let already = self.order.closure(base_ids, &self.excluded);
        let pid_closure = self.order.closure([pid], &self.excluded);
        let pulled: Vec<String> = self
            .order
            .order
            .iter()
            .filter(|d| pid_closure.contains(*d) && !already.contains(*d) && d.as_str() != pid)
            .cloned()
            .collect();
        if !pulled.is_empty() && !self.order.closure(&pulled, &self.excluded).contains(pid) {
            let mut with_pulled = fixed.clone();
            with_pulled.extend(pulled.iter().cloned());
            if self.fails(&with_pulled, "dependency check")? {
                return self.find(&pulled, fixed);
            }
        }
        let mut single = HashSet::new();
        single.insert(pid.to_string());
        Ok(single)
    }

    fn try_suspects(
        &mut self,
        candidates: &[String],
        suspects: Option<&[String]>,
    ) -> Result<Option<HashSet<String>>, RunError> {
        let Some(suspects) = suspects else {
            return Ok(None);
        };
        if suspects.is_empty() || candidates.len() <= 1 {
            return Ok(None);
        }
        let cand_set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
        let mut ranked = Vec::new();
        let mut seen = HashSet::new();
        for pid in suspects {
            if cand_set.contains(pid.as_str()) && seen.insert(pid.clone()) {
                ranked.push(pid.clone());
            }
        }
        if ranked.is_empty() {
            return Ok(None);
        }

        let mut probe_sizes = vec![1usize];
        if ranked.len() > 1 {
            let k4 = ranked.len().min(4);
            if k4 < candidates.len() && !probe_sizes.contains(&k4) {
                probe_sizes.push(k4);
            }
        }
        if ranked.len() > 4 {
            let k8 = ranked.len().min(8);
            if k8 < candidates.len() / 2 && !probe_sizes.contains(&k8) {
                probe_sizes.push(k8);
            }
        }

        let empty = HashSet::new();
        for k in probe_sizes {
            let prefix: HashSet<String> = ranked[..k].iter().cloned().collect();
            let label = if k == 1 {
                "top suspect".to_string()
            } else {
                format!("top {k} suspects")
            };
            if self.fails(&prefix, &label)? {
                let ordered_prefix: Vec<String> = candidates
                    .iter()
                    .filter(|pid| prefix.contains(*pid))
                    .cloned()
                    .collect();
                return Ok(Some(self.find(&ordered_prefix, &empty)?));
            }
        }
        Ok(None)
    }

    pub fn locate(
        &mut self,
        candidates: &[String],
        changed: Option<&[String]>,
        suspects: Option<&[String]>,
    ) -> Result<HashSet<String>, RunError> {
        let empty = HashSet::new();
        let mut found: Option<HashSet<String>> = None;

        if let Some(changed_list) = changed.filter(|c| !c.is_empty()) {
            let mut removed: HashSet<String> = changed_list.iter().cloned().collect();
            removed.extend(self.order.dependents(changed_list));
            let unchanged: Vec<String> = candidates
                .iter()
                .filter(|c| !removed.contains(*c))
                .cloned()
                .collect();
            let recent: Vec<String> = candidates
                .iter()
                .filter(|c| removed.contains(*c))
                .cloned()
                .collect();
            let unchanged_set: HashSet<String> = unchanged.iter().cloned().collect();
            self.excluded.extend(removed.iter().cloned());
            let without = self.fails(&unchanged_set, "without changed mods")?;
            if without {
                (self.log)(&format!(
                    "the error reproduces without the {} changed mods; searching the rest",
                    recent.len()
                ));
                self.start_from(&unchanged_set);
                found = if unchanged.is_empty() {
                    Some(HashSet::new())
                } else {
                    match self.try_suspects(&unchanged, suspects)? {
                        Some(f) => Some(f),
                        None => Some(self.find(&unchanged, &empty)?),
                    }
                };
            }
            for r in &removed {
                self.excluded.remove(r);
            }
            if !without && !self.fails(&unchanged_set, "without changed mods")? {
                (self.log)(&format!(
                    "the error needs at least one of the {} changed mods",
                    recent.len()
                ));
                let mut f = self.find(&recent, &unchanged_set)?;
                if !unchanged.is_empty() && !self.fails(&f, "changed mods alone")? {
                    let more = self.find(&unchanged, &f)?;
                    f.extend(more);
                }
                found = Some(f);
            }
        }

        if found.is_none() {
            found = self.try_suspects(candidates, suspects)?;
        }
        let mut found = match found {
            Some(f) => f,
            None => {
                if candidates.is_empty() {
                    HashSet::new()
                } else {
                    self.find(candidates, &empty)?
                }
            }
        };

        if !self.saw_pass && self.fails(&empty, "base game only")? {
            return Ok(HashSet::new());
        }
        if found.len() > 1 {
            found = self.minimal(found)?;
        }
        self.unseed(&found);
        if !found.is_empty() && !self.fails(&found, "culprits alone")? {
            let ordered_found: Vec<&String> = self
                .order
                .order
                .iter()
                .filter(|pid| found.contains(*pid))
                .collect();
            let names = self.order.written(ordered_found);
            let preview: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
            let ellipsis = if names.len() > 5 { ", ..." } else { "" };
            return Err(RunError::Inconclusive(Inconclusive {
                message: format!(
                    "the mods the search narrowed down to ({}{}) do not show the error on their own",
                    preview.join(", "),
                    ellipsis
                ),
                advice: self.flaky_advice(),
                trial_number: None,
            }));
        }
        Ok(found)
    }

    pub fn locate_all(
        &mut self,
        initial_candidates: &[String],
        initial_changed: Option<&[String]>,
        suspects: Option<&[String]>,
    ) -> Result<Vec<HashSet<String>>, RunError> {
        let mut candidates = initial_candidates.to_vec();
        let mut changed: Option<Vec<String>> = initial_changed.map(|c| c.to_vec());
        loop {
            let found = self.locate(&candidates, changed.as_deref(), suspects)?;
            if found.is_empty() {
                self.base_fails = true;
                return Ok(self.groups.clone());
            }
            self.groups.push(found.clone());
            self.excluded.extend(found.iter().cloned());
            let deps = self.order.dependents(&self.excluded);
            self.excluded.extend(deps);
            candidates.retain(|c| !self.excluded.contains(c));
            let cand_set: HashSet<String> = candidates.iter().cloned().collect();
            if !self.fails(&cand_set, "without the culprits")? {
                return Ok(self.groups.clone());
            }
            self.start_from(&cand_set);
            let mut sorted_found: Vec<&str> = found.iter().map(String::as_str).collect();
            sorted_found.sort();
            (self.log)(&format!(
                "the error still happens without {}; searching the rest",
                sorted_found.join(", ")
            ));
            changed = None;
        }
    }
}
