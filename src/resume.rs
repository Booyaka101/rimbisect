//! Keep a bisect run on disk so a stopped run can continue where it left off.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Local;
use serde_json::{json, Map, Value};

use crate::errors::{RunError, StaleRun, UserError, VERSION};
use crate::install::Game;
use crate::modlist::{folder_mtime, LoadOrder};
use crate::signature::Criterion;
use crate::trial::{Launcher, Trial, UNRESOLVED};

pub const RUN_FILE: &str = "run.json";
pub const TRIALS_FILE: &str = "trials.jsonl";

pub struct Journal<'a, F: FnMut(&str)> {
    pub launcher: &'a mut dyn Launcher,
    pub run_dir: PathBuf,
    path: PathBuf,
    log: F,
    pending: VecDeque<Trial>,
    replayed: Vec<Trial>,
    not_loaded_saved: bool,
}

impl<'a, F: FnMut(&str)> Journal<'a, F> {
    pub fn new(launcher: &'a mut dyn Launcher, run_dir: PathBuf, mut log: F) -> Self {
        let path = run_dir.join(TRIALS_FILE);
        let mut recorded = read_trials(&path);
        while recorded
            .last()
            .map(|t| t.outcome == UNRESOLVED)
            .unwrap_or(false)
        {
            recorded.pop();
        }
        rewrite_trials(&path, &recorded);
        let max_num = recorded.iter().map(|t| t.number).max().unwrap_or(0);
        launcher.set_numbered(max_num);

        let state = read_opt(&run_dir);
        let not_loaded_saved = if let Some(Value::Array(arr)) = state.get("notLoadedAtFirst") {
            let set: HashSet<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            launcher.set_not_loaded_at_first(Some(set));
            true
        } else {
            false
        };

        if !recorded.is_empty() {
            log(&format!(
                "{} trials of this run are recorded and are not run again",
                recorded.len()
            ));
        }

        Self {
            launcher,
            run_dir,
            path,
            log,
            pending: recorded.into_iter().collect(),
            replayed: Vec::new(),
            not_loaded_saved,
        }
    }
}

impl<F: FnMut(&str)> Launcher for Journal<'_, F> {
    fn trials(&self) -> &[Trial] {
        self.launcher.trials()
    }

    fn trials_mut(&mut self) -> &mut Vec<Trial> {
        self.launcher.trials_mut()
    }

    fn numbered(&self) -> usize {
        self.launcher.numbered()
    }

    fn set_numbered(&mut self, n: usize) {
        self.launcher.set_numbered(n);
    }

    fn not_loaded_at_first(&self) -> Option<&HashSet<String>> {
        self.launcher.not_loaded_at_first()
    }

    fn set_not_loaded_at_first(&mut self, set: Option<HashSet<String>>) {
        self.launcher.set_not_loaded_at_first(set);
    }

    fn run(
        &mut self,
        mods: Vec<String>,
        label: &str,
        criterion: Option<&Criterion>,
    ) -> Result<Trial, RunError> {
        if let Some(front) = self.pending.front() {
            if front.mods == mods {
                let trial = self.pending.pop_front().unwrap();
                self.replayed.push(trial.clone());
                self.launcher.trials_mut().push(trial.clone());
                return Ok(trial);
            }
            (self.log)(&format!(
                "the search went another way than before; the {} recorded trials left are not used",
                self.pending.len()
            ));
            self.pending.clear();
            rewrite_trials(&self.path, &self.replayed);
        }

        let trial = self.launcher.run(mods, label, criterion)?;
        if let Ok(mut fh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = fh.write_all(trial_line(&trial).as_bytes());
        }
        if !self.not_loaded_saved {
            if let Some(set) = self.launcher.not_loaded_at_first() {
                let mut sorted: Vec<String> = set.iter().cloned().collect();
                sorted.sort();
                let mut fields = Map::new();
                fields.insert("notLoadedAtFirst".into(), json!(sorted));
                let _ = update(&self.run_dir, fields);
                self.not_loaded_saved = true;
            }
        }
        Ok(trial)
    }
}

fn trial_line(trial: &Trial) -> String {
    let mut s = serde_json::to_string(trial).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    s
}

fn rewrite_trials(path: &Path, trials: &[Trial]) {
    let mut buf = String::new();
    for t in trials {
        buf.push_str(&trial_line(t));
    }
    let _ = replace_atomic(path, &buf);
}

pub fn replace_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .map(|n| format!("{}.tmp", n.to_string_lossy()))
        .unwrap_or_else(|| "tmp".to_string());
    let temp = path.with_file_name(file_name);
    fs::write(&temp, text)?;
    fs::rename(&temp, path)?;
    Ok(())
}

pub fn read_trials(path: &Path) -> Vec<Trial> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let mut trials = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        let Ok(s) = std::str::from_utf8(line) else {
            continue;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(trial) = serde_json::from_str::<Trial>(trimmed) {
            trials.push(trial);
        }
    }
    trials
}

pub fn start(
    run_dir: &Path,
    saved_args: Value,
    game: &Game,
    config_path: &Path,
    order: &LoadOrder,
    changed: Option<&[String]>,
    changed_since: Option<&str>,
) -> Result<(), UserError> {
    let mut mods_map = Map::new();
    for pid in &order.order {
        mods_map.insert(pid.clone(), json!(folder_mtime(&order.mods[pid].folder)));
    }
    let state = json!({
        "started": Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        "version": VERSION,
        "args": saved_args,
        "game": game.version,
        "modsConfig": config_path.to_string_lossy(),
        "mods": Value::Object(mods_map),
        "changed": changed,
        "changedSince": changed_since,
        "finished": false,
    });
    write_state(run_dir, &state)
        .map_err(|err| UserError::new(format!("could not write run.json: {err}")))
}

pub fn update(run_dir: &Path, fields: Map<String, Value>) -> Result<(), UserError> {
    let mut state = load(run_dir)?;
    if let Some(obj) = state.as_object_mut() {
        for (k, v) in fields {
            obj.insert(k, v);
        }
    }
    write_state(run_dir, &state)
        .map_err(|err| UserError::new(format!("could not update run.json: {err}")))
}

pub fn to_json_indent1(value: &Value) -> String {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    if serde::Serialize::serialize(value, &mut ser).is_ok() {
        String::from_utf8(buf).unwrap_or_else(|_| "{}".to_string())
    } else {
        "{}".to_string()
    }
}

fn write_state(run_dir: &Path, state: &Value) -> std::io::Result<()> {
    replace_atomic(&run_dir.join(RUN_FILE), &to_json_indent1(state))
}

pub fn read_opt(run_dir: &Path) -> Value {
    fs::read_to_string(run_dir.join(RUN_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn load(run_dir: &Path) -> Result<Value, UserError> {
    let path = run_dir.join(RUN_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(UserError::new(format!(
                "{} is not a bisect run rimbisect can resume (no {RUN_FILE})",
                run_dir.display()
            )));
        }
        Err(err) => {
            return Err(UserError::new(format!(
                "could not read {}: {err}",
                path.display()
            )));
        }
    };
    let state: Value = serde_json::from_str(&text)
        .map_err(|err| UserError::new(format!("could not read {}: {err}", path.display())))?;
    let valid = state.as_object().is_some_and(|obj| {
        obj.get("args").is_some_and(Value::is_object)
            && obj.get("mods").is_some_and(Value::is_object)
            && obj.contains_key("game")
            && obj.contains_key("changed")
            && obj.contains_key("changedSince")
    });
    if !valid {
        return Err(UserError::new(format!(
            "could not read {}: parts of the run are missing",
            path.display()
        )));
    }
    Ok(state)
}

pub fn check_unchanged<F: FnMut(&str)>(
    state: &Value,
    game: &Game,
    order: &LoadOrder,
    warnings: &mut Vec<String>,
    mut log: F,
) -> Result<(), StaleRun> {
    let ver = state
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.2.0");
    if ver != VERSION {
        return Err(StaleRun(format!(
            "rimbisect was updated from {ver} to {VERSION} since this run started"
        )));
    }
    let state_game = state.get("game").and_then(Value::as_str).unwrap_or("");
    if state_game != game.version {
        return Err(StaleRun(format!(
            "the game was updated from {state_game} to {} since this run started",
            game.version
        )));
    }
    let saved = state
        .get("mods")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            StaleRun("the active mod list changed since this run started".to_string())
        })?;
    let saved_keys: Vec<&str> = saved.keys().map(String::as_str).collect();
    let cur_keys: Vec<&str> = order.order.iter().map(String::as_str).collect();
    if saved_keys != cur_keys {
        return Err(StaleRun(
            "the active mod list changed since this run started".to_string(),
        ));
    }
    let updated: Vec<&String> = order
        .order
        .iter()
        .filter(|pid| {
            let old = saved.get(*pid).and_then(Value::as_f64).unwrap_or(0.0);
            folder_mtime(&order.mods[*pid].folder) > old + 2.0
        })
        .collect();
    if !updated.is_empty() {
        let names = order.written(updated.iter().take(5).copied());
        let msg = format!(
            "{} mods have files newer than the start of this run ({}). Mods that write logs into their own folder do that; if one was updated instead, the trials run before may no longer hold and a new run is safer",
            updated.len(),
            names.join(", ")
        );
        log(&format!("warning: {msg}"));
        warnings.push(msg);
    }
    Ok(())
}

pub fn progress(run_dir: &Path) -> String {
    let state = read_opt(run_dir);
    let started_raw = state
        .get("started")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .replace('T', " ");
    let started: String = started_raw.chars().take(16).collect();
    let count = read_trials(&run_dir.join(TRIALS_FILE)).len();
    format!("started {started}, {count} trials done")
}

pub fn latest(runs: &Path) -> Option<(PathBuf, Value)> {
    if !runs.is_dir() {
        return None;
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(runs)
        .ok()?
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.join(RUN_FILE).is_file())
        .collect();
    dirs.sort();
    dirs.reverse();
    for dir in dirs {
        let state = read_opt(&dir);
        if state.as_object().is_some_and(|m| !m.is_empty()) {
            return Some((dir, state));
        }
    }
    None
}

pub fn latest_unfinished(runs: &Path) -> Option<PathBuf> {
    let (dir, state) = latest(runs)?;
    let finished = state
        .get("finished")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (!finished).then_some(dir)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RunSummary {
    pub name: String,
    pub path: String,
    pub started: String,
    pub status: String,
    pub finished: bool,
    pub trials: usize,
    pub total_seconds: f64,
    pub culprits: Vec<String>,
    pub size_bytes: u64,
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    stack.push(entry.path());
                } else {
                    total += meta.len();
                }
            }
        }
    }
    total
}

/// All runs under `runs_dir`, newest first.
pub fn list_runs(runs_dir: &Path) -> Vec<RunSummary> {
    if !runs_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.join(RUN_FILE).is_file())
        .collect();
    dirs.sort();
    dirs.reverse();

    let mut out = Vec::new();
    for dir in dirs {
        let state = read_opt(&dir);
        if state.as_object().is_none_or(|m| m.is_empty()) {
            continue;
        }
        let report_val = fs::read_to_string(dir.join("report.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let finished = state
            .get("finished")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let status = state
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| {
                report_val
                    .as_ref()
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
            })
            .unwrap_or(if finished { "finished" } else { "unfinished" })
            .to_string();
        let trials_vec = read_trials(&dir.join(TRIALS_FILE));
        let trials = report_val
            .as_ref()
            .and_then(|r| r.get("trials"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(trials_vec.len());
        let total_seconds = report_val
            .as_ref()
            .and_then(|r| r.get("totalSeconds"))
            .and_then(Value::as_f64)
            .unwrap_or_else(|| trials_vec.iter().map(|t| t.duration).sum());
        let culprits = report_val
            .as_ref()
            .and_then(|r| r.get("culprits"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("packageId").and_then(Value::as_str))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        out.push(RunSummary {
            name: dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: dir.to_string_lossy().into_owned(),
            started: state
                .get("started")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .replace('T', " "),
            status,
            finished,
            trials,
            total_seconds,
            culprits,
            size_bytes: dir_size(&dir),
        });
    }
    out
}

/// Remove finished runs beyond the `keep` newest finished ones. Never removes unfinished runs.
pub fn clean_runs(
    runs_dir: &Path,
    keep: usize,
    dry_run: bool,
) -> Result<Vec<RunSummary>, UserError> {
    let all = list_runs(runs_dir);
    let mut finished_seen = 0usize;
    let mut targets = Vec::new();
    for summary in all {
        if !summary.finished {
            continue;
        }
        finished_seen += 1;
        if finished_seen > keep {
            if !dry_run {
                fs::remove_dir_all(&summary.path).map_err(|err| {
                    UserError::new(format!("could not delete {}: {err}", summary.path))
                })?;
            }
            targets.push(summary);
        }
    }
    Ok(targets)
}
