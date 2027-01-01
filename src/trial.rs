//! Run RimWorld once on a given mod list and classify what happened.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::errors::{RunError, UserError};
use crate::install::{default_player_log, Game};
use crate::modlist::{ModsConfig, PROBE_FOLDER, PROBE_ID};
use crate::signature::{fmt_g, signature_of, Criterion};
use crate::win::{kill_tree, path_as_posix, resolve_path, Job};
use crate::xml::{decode_bytes, parse_xml, XmlNode};

pub const PASS: &str = "PASS";
pub const FAIL: &str = "FAIL";
pub const CRASH: &str = "CRASH";
pub const UNRESOLVED: &str = "UNRESOLVED";
pub const DONE_LINE: &str = "RIMBISECT_DONE";
pub const PROBE_LINE: &str = "RIMBISECT_";
pub const FALLBACK_LINES: [&str; 2] = [
    "Caught exception while loading play data",
    "Could not recover from errors loading play data",
];

pub const AUTOSTART: &str = "autostart.rws";
pub const SETTINGS_FOLDERS: [&str; 1] = ["HugsLib"];
/// Cap copied Waylith Player.log snapshots so frame-loop floods cannot exhaust disk space.
pub const MAX_LOG_COPY_BYTES: u64 = 64 * 1024 * 1024;

const PREF_OVERRIDES: [(&str, &str); 6] = [
    ("runInBackground", "True"),
    ("fullscreen", "False"),
    ("screenWidth", "1280"),
    ("screenHeight", "720"),
    ("volumeMaster", "0"),
    ("uiScale", "1"),
];

const SAVE_PREFS: [(&str, &str); 2] = [("devMode", "True"), ("pauseOnLoad", "False")];

pub const PROBE_ABOUT_XML: &[u8] = include_bytes!("../probe/About/About.xml");
pub const PROBE_DLL: &[u8] = include_bytes!("../probe/Assemblies/RimbisectProbe.dll");

fn waylith_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d+ +(?:INFO|WARN|ERROR|FATAL|DEBUG|TRACE) +(?:\[[^\]]*\] )?",
        )
        .unwrap()
    })
}

/// Strip the 1.7 Waylith timestamp/level/category prefix so markers match 1.6 and 1.7 alike.
pub fn strip_log_line(line: &str) -> String {
    if line.starts_with("20") {
        waylith_line_re().replace(line, "").into_owned()
    } else {
        line.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    pub number: usize,
    pub label: String,
    pub mods: Vec<String>,
    #[serde(default = "default_outcome")]
    pub outcome: String,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub map_ready: Option<f64>,
    #[serde(default)]
    pub excerpt: String,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub errors: Vec<(String, usize)>,
    #[serde(default)]
    pub log_resets: usize,
    #[serde(default)]
    pub ticks: Option<i64>,
    #[serde(default)]
    pub not_loaded: Vec<String>,
    #[serde(default)]
    pub closed: Vec<String>,
    #[serde(default)]
    pub suspect_package_ids: Vec<String>,
    #[serde(default)]
    pub error_suspects: HashMap<String, Vec<String>>,
}

fn default_outcome() -> String {
    UNRESOLVED.to_string()
}

impl Trial {
    pub fn new(number: usize, label: impl Into<String>, mods: Vec<String>) -> Self {
        Self {
            number,
            label: label.into(),
            mods,
            outcome: UNRESOLVED.to_string(),
            duration: 0.0,
            map_ready: None,
            excerpt: String::new(),
            log: None,
            errors: Vec::new(),
            log_resets: 0,
            ticks: None,
            not_loaded: Vec::new(),
            closed: Vec::new(),
            suspect_package_ids: Vec::new(),
            error_suspects: HashMap::new(),
        }
    }

    pub fn mod_count(&self) -> usize {
        self.mods.iter().filter(|m| m.as_str() != PROBE_ID).count()
    }

    /// Ranked suspect packageIds for errors matching `criterion`, or all recorded suspects.
    pub fn suspects_for(&self, criterion: Option<&Criterion>) -> Vec<String> {
        let Some(crit) = criterion else {
            return self.suspect_package_ids.clone();
        };
        let mut ranked = Vec::new();
        let mut seen = HashSet::new();
        if let Some(ref sig) = crit.signature {
            if let Some(pids) = self.error_suspects.get(sig) {
                for pid in pids {
                    if seen.insert(pid.clone()) {
                        ranked.push(pid.clone());
                    }
                }
            }
        }
        for (text, _) in &self.errors {
            if !crit.error_matches(text) {
                continue;
            }
            if let Some(pids) = self.error_suspects.get(&signature_of(text)) {
                for pid in pids {
                    if seen.insert(pid.clone()) {
                        ranked.push(pid.clone());
                    }
                }
            }
        }
        if ranked.is_empty() {
            self.suspect_package_ids.clone()
        } else {
            ranked
        }
    }

    pub fn line(&self) -> String {
        format!(
            "trial {:>3}  {:<22} {:>4} mods  {:<10} {:>6.1}s",
            self.number,
            self.label,
            self.mod_count(),
            self.outcome,
            self.duration
        )
    }
}

pub trait Launcher {
    fn trials(&self) -> &[Trial];
    fn trials_mut(&mut self) -> &mut Vec<Trial>;
    fn numbered(&self) -> usize;
    fn set_numbered(&mut self, n: usize);
    fn not_loaded_at_first(&self) -> Option<&HashSet<String>>;
    fn set_not_loaded_at_first(&mut self, set: Option<HashSet<String>>);
    fn run(
        &mut self,
        mods: Vec<String>,
        label: &str,
        criterion: Option<&Criterion>,
    ) -> Result<Trial, RunError>;
}

pub fn install_probe(game: &Game) -> Result<PathBuf, UserError> {
    let target = game.mods_dir().join(PROBE_FOLDER);
    let op = || -> std::io::Result<()> {
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        fs::create_dir_all(target.join("About"))?;
        fs::create_dir_all(target.join("Assemblies"))?;
        fs::write(target.join("About").join("About.xml"), PROBE_ABOUT_XML)?;
        fs::write(
            target.join("Assemblies").join("RimbisectProbe.dll"),
            PROBE_DLL,
        )?;
        Ok(())
    };
    op().map_err(|err| {
        UserError::new(format!(
            "could not copy the probe mod to {}: {err}. Check that RimWorld is closed and that you can write to its Mods folder.",
            target.display()
        ))
    })?;
    Ok(target)
}

pub fn remove_probe(game: &Game) {
    let _ = fs::remove_dir_all(game.mods_dir().join(PROBE_FOLDER));
}

/// Apply PREF_OVERRIDES and optional extra overrides to a copied Prefs.xml.
pub fn patch_prefs(path: &Path, extra: &[(&str, &str)]) -> std::io::Result<()> {
    let mut root = if path.is_file() {
        fs::read(path)
            .ok()
            .and_then(|raw| parse_xml(&decode_bytes(&raw), true).ok())
            .unwrap_or_else(|| XmlNode::new("PrefsData"))
    } else {
        XmlNode::new("PrefsData")
    };
    for &(tag, val) in PREF_OVERRIDES.iter().chain(extra.iter()) {
        root.set_or_add_child_text(tag, val);
    }
    fs::write(path, root.to_xml_document())
}

fn copy_dir_recursive(
    src: &Path,
    dst: &Path,
    skip_root_file: Option<&str>,
    is_root: bool,
) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_root {
            if let Some(skip) = skip_root_file {
                if name.to_string_lossy() == skip {
                    continue;
                }
            }
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&from, &to, skip_root_file, false)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Refresh `savedata/Config` from `real_config` (excluding ModsConfig.xml), plus HugsLib.
pub fn prepare_savedata(
    real_config: &Path,
    savedata: &Path,
    save: Option<&Path>,
) -> std::io::Result<PathBuf> {
    let config = savedata.join("Config");
    let _ = fs::remove_dir_all(savedata);
    if real_config.is_dir() {
        copy_dir_recursive(real_config, &config, Some("ModsConfig.xml"), true)?;
    } else {
        fs::create_dir_all(&config)?;
    }
    if let Some(parent) = real_config.parent() {
        for name in SETTINGS_FOLDERS {
            let src = parent.join(name);
            if src.is_dir() {
                copy_dir_recursive(&src, &savedata.join(name), None, false)?;
            }
        }
    }
    patch_prefs(
        &config.join("Prefs.xml"),
        if save.is_some() { &SAVE_PREFS } else { &[] },
    )?;
    if let Some(save_path) = save {
        let _ = fs::remove_file(config.join("DevModeDisabled"));
        let saves_dir = savedata.join("Saves");
        fs::create_dir_all(&saves_dir)?;
        fs::copy(save_path, saves_dir.join(AUTOSTART))?;
    }
    Ok(config)
}

/// New complete lines appended to a file since the last read.
pub struct Tail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    await_rewrite: bool,
}

impl Tail {
    pub fn new(path: PathBuf, from_end: bool) -> Self {
        let mut offset = 0;
        let mut await_rewrite = false;
        if from_end {
            if let Ok(meta) = fs::metadata(&path) {
                offset = meta.len();
                await_rewrite = true;
            }
        }
        Self {
            path,
            offset,
            partial: Vec::new(),
            await_rewrite,
        }
    }

    pub fn lines(&mut self, final_read: bool) -> Vec<String> {
        let mut data = Vec::new();
        if let Ok(mut fh) = File::open(&self.path) {
            if let Ok(size) = fh.seek(SeekFrom::End(0)) {
                if self.await_rewrite {
                    if size != self.offset {
                        self.offset = 0;
                        self.partial.clear();
                        self.await_rewrite = false;
                    }
                } else if size < self.offset {
                    self.offset = 0;
                    self.partial.clear();
                }
                if fh.seek(SeekFrom::Start(self.offset)).is_ok() {
                    let _ = fh.read_to_end(&mut data);
                }
            }
        }
        self.offset += data.len() as u64;
        let mut combined = std::mem::take(&mut self.partial);
        combined.extend_from_slice(&data);

        let mut complete = Vec::new();
        let mut start = 0;
        for (idx, &b) in combined.iter().enumerate() {
            if b == b'\n' {
                complete.push(combined[start..idx].to_vec());
                start = idx + 1;
            }
        }
        self.partial = combined[start..].to_vec();
        if final_read && !self.partial.is_empty() {
            complete.push(std::mem::take(&mut self.partial));
        }
        complete
            .into_iter()
            .map(|raw| {
                let s = String::from_utf8_lossy(&raw);
                s.trim_end_matches('\r').to_string()
            })
            .collect()
    }
}

#[derive(Clone, Default)]
pub struct StopHandle {
    pub stopped: Arc<AtomicBool>,
    pub interrupted: Arc<AtomicBool>,
    pub active_job: Arc<Mutex<Option<Job>>>,
}

impl StopHandle {
    fn signal(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.active_job.lock() {
            if let Some(ref job) = *guard {
                job.close();
            }
        }
    }

    pub fn stop(&self) {
        self.signal(&self.stopped);
    }

    pub fn interrupt(&self) {
        self.signal(&self.interrupted);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }
}

pub struct GameLauncher {
    pub game: Game,
    pub config: ModsConfig,
    pub run_dir: PathBuf,
    pub real_config_dir: PathBuf,
    pub savedata: PathBuf,
    pub settle: f64,
    pub timeout: f64,
    pub poll: Duration,
    pub save: Option<PathBuf>,
    pub player_log: Option<PathBuf>,
    pub log_quiet: f64,
    pub trials: Vec<Trial>,
    pub numbered: usize,
    pub not_loaded_at_first: Option<HashSet<String>>,
    pub stop_handle: StopHandle,
}

impl GameLauncher {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        game: Game,
        mut config: ModsConfig,
        run_dir: PathBuf,
        real_config_dir: PathBuf,
        settle: f64,
        timeout: f64,
        poll: Duration,
        save: Option<PathBuf>,
        stop_handle: StopHandle,
    ) -> Self {
        config.version = game.version.clone();
        let savedata = resolve_path(&run_dir.join("savedata"));
        let player_log = game.waylith().then(default_player_log);
        Self {
            game,
            config,
            run_dir,
            real_config_dir,
            savedata,
            settle,
            timeout,
            poll,
            save,
            player_log,
            log_quiet: 30.0,
            trials: Vec::new(),
            numbered: 0,
            not_loaded_at_first: None,
            stop_handle,
        }
    }

    fn check_loaded(&mut self, trial: &mut Trial, running: &[&str]) -> Option<String> {
        let running_set: HashSet<&str> = running.iter().copied().collect();
        trial.not_loaded = trial
            .mods
            .iter()
            .filter(|m| !running_set.contains(m.as_str()) && m.as_str() != PROBE_ID)
            .cloned()
            .collect();
        if self.not_loaded_at_first.is_none() {
            self.not_loaded_at_first = Some(trial.not_loaded.iter().cloned().collect());
            return None;
        }
        let baseline = self.not_loaded_at_first.as_ref().unwrap();
        let missing: Vec<&str> = trial
            .not_loaded
            .iter()
            .filter(|m| !baseline.contains(m.as_str()))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            return None;
        }
        let preview: Vec<&str> = missing.iter().copied().take(5).collect();
        Some(format!(
            "the game did not load {} of the mods it was given ({}); is Steam still running?",
            missing.len(),
            preview.join(", ")
        ))
    }
}

impl Launcher for GameLauncher {
    fn trials(&self) -> &[Trial] {
        &self.trials
    }

    fn trials_mut(&mut self) -> &mut Vec<Trial> {
        &mut self.trials
    }

    fn numbered(&self) -> usize {
        self.numbered
    }

    fn set_numbered(&mut self, n: usize) {
        self.numbered = n;
    }

    fn not_loaded_at_first(&self) -> Option<&HashSet<String>> {
        self.not_loaded_at_first.as_ref()
    }

    fn set_not_loaded_at_first(&mut self, set: Option<HashSet<String>>) {
        self.not_loaded_at_first = set;
    }

    fn run(
        &mut self,
        mods: Vec<String>,
        label: &str,
        criterion: Option<&Criterion>,
    ) -> Result<Trial, RunError> {
        if self.stop_handle.is_interrupted() {
            return Err(RunError::Interrupted);
        }
        self.numbered += 1;
        let mut trial = Trial::new(self.numbered, label, mods.clone());
        let stem = self.run_dir.join(format!("trial-{:02}", trial.number));
        let log_path = resolve_path(&stem.with_extension("log"));
        let events_path = resolve_path(&stem.with_extension("events.jsonl"));
        let _ = fs::remove_file(&log_path);
        let _ = fs::remove_file(&events_path);
        trial.log = Some(log_path.to_string_lossy().into_owned());

        if let Err(err) =
            prepare_savedata(&self.real_config_dir, &self.savedata, self.save.as_deref()).and_then(
                |_| {
                    fs::write(
                        self.savedata.join("Config").join("ModsConfig.xml"),
                        self.config.to_xml(Some(&mods)),
                    )
                },
            )
        {
            trial.excerpt = format!("could not refresh the copied Config folder: {err}");
            self.trials.push(trial.clone());
            return Ok(trial);
        }

        let live_log = self.player_log.clone().unwrap_or_else(|| log_path.clone());
        let mut cmd = Command::new(self.game.exe());
        cmd.arg(format!("-savedatafolder={}", path_as_posix(&self.savedata)));
        if self.save.is_none() {
            cmd.arg("-quicktest");
        }
        if self.player_log.is_none() {
            cmd.arg("-logFile").arg(&log_path);
        }
        cmd.current_dir(&self.game.root)
            .env("RIMBISECT_EVENTS", &events_path)
            .env("RIMBISECT_SETTLE", fmt_g(self.settle))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.save.is_some() {
            cmd.env("RIMBISECT_SAVE", "1");
        }

        let started = Instant::now();
        let started_wall = SystemTime::now();
        let mut child = cmd.spawn().map_err(|err| {
            RunError::User(UserError::new(format!(
                "could not launch {}: {err}",
                self.game.exe().display()
            )))
        })?;
        let job = Job::holding(child.id());
        if let Ok(mut slot) = self.stop_handle.active_job.lock() {
            *slot = job.clone();
        }

        let mut log_tail = Tail::new(live_log.clone(), self.player_log.is_some());
        let mut events_tail = Tail::new(events_path, false);
        let mut recent: Vec<String> = Vec::new();
        let mut done = false;
        let mut log_done = false;
        let mut loaded = false;
        let mut unloaded: Option<String> = None;
        let mut gave_up: Option<String> = None;

        let mut read_log = |final_read: bool,
                            trial: &mut Trial,
                            recent: &mut Vec<String>,
                            log_done: &mut bool,
                            gave_up: &mut Option<String>| {
            for raw in log_tail.lines(final_read) {
                let line = strip_log_line(&raw);
                if *log_done || line == DONE_LINE {
                    *log_done = true;
                    return;
                }
                if !line.trim_matches(['=', ' ', '\t']).is_empty() {
                    recent.push(raw);
                    if recent.len() > 40 {
                        let drop_count = recent.len() - 40;
                        recent.drain(0..drop_count);
                    }
                }
                if line.starts_with(PROBE_LINE) {
                    continue;
                }
                if FALLBACK_LINES.iter().any(|p| line.starts_with(p)) && gave_up.is_none() {
                    *gave_up = Some(
                        "the game could not load this mod list and fell back to Core alone"
                            .to_string(),
                    );
                }
                if let Some(crit) = criterion {
                    if trial.outcome != FAIL && crit.line_matches(&line) {
                        trial.outcome = FAIL.to_string();
                        trial.excerpt = line.chars().take(300).collect();
                    }
                }
            }
        };

        let mut was_interrupted = false;

        loop {
            if self.stop_handle.is_interrupted() {
                was_interrupted = true;
                break;
            }
            let elapsed = started.elapsed().as_secs_f64();
            let exit_status = child.try_wait().ok().flatten();
            let exited = exit_status.is_some();
            read_log(exited, &mut trial, &mut recent, &mut log_done, &mut gave_up);

            for raw in events_tail.lines(exited) {
                let Some(event) = parse_event(&raw) else {
                    continue;
                };
                let kind = event.get("event").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "error" => {
                        let text = event.get("text").map(json_to_text).unwrap_or_default();
                        let repeats =
                            event.get("repeats").and_then(Value::as_u64).unwrap_or(1) as usize;
                        trial.errors.push((text.clone(), repeats));
                        let event_suspects = parse_suspects(event.get("suspect_package_ids"));
                        if !event_suspects.is_empty() {
                            let sig = signature_of(&text);
                            let bucket = trial.error_suspects.entry(sig).or_default();
                            for pid in &event_suspects {
                                if !bucket.contains(pid) {
                                    bucket.push(pid.clone());
                                }
                                if criterion.is_none() && !trial.suspect_package_ids.contains(pid) {
                                    trial.suspect_package_ids.push(pid.clone());
                                }
                            }
                        }
                        if let Some(crit) = criterion {
                            if crit.error_matches(&text) {
                                for pid in &event_suspects {
                                    if !trial.suspect_package_ids.contains(pid) {
                                        trial.suspect_package_ids.push(pid.clone());
                                    }
                                }
                                if trial.outcome != FAIL {
                                    trial.outcome = FAIL.to_string();
                                    trial.excerpt = clip_multiline(&text, 8);
                                }
                            }
                        }
                    }
                    "started" => {
                        loaded = true;
                        if let Some(t) = event.get("text") {
                            let txt = json_to_text(t);
                            let running: Vec<&str> = txt.split('\n').collect();
                            unloaded = self.check_loaded(&mut trial, &running);
                        }
                    }
                    "map_ready" => {
                        if trial.map_ready.is_none() {
                            trial.map_ready = Some(round1(elapsed));
                        }
                    }
                    "done" => {
                        done = true;
                        let txt = event.get("text").map(json_to_text).unwrap_or_default();
                        trial.ticks = txt.parse::<i64>().ok();
                    }
                    "gave_up" => {
                        gave_up = Some(event.get("text").map(json_to_text).unwrap_or_default());
                    }
                    "log_reset" => {
                        trial.log_resets += 1;
                    }
                    "closed" => {
                        if let Some(t) = event.get("text") {
                            trial.closed.push(json_to_text(t));
                        }
                    }
                    _ => {}
                }
            }

            if let Some(reason) = unloaded.take() {
                trial.outcome = UNRESOLVED.to_string();
                trial.excerpt = reason;
                break;
            }
            if trial.outcome == FAIL && (loaded || exited) {
                break;
            }
            if let Some(slower) = criterion.and_then(|c| c.slower_than) {
                if trial.map_ready.is_none() && elapsed > slower {
                    trial.outcome = FAIL.to_string();
                    trial.excerpt = format!("map not ready after {}s", fmt_g(slower));
                    break;
                }
                if let Some(mr) = trial.map_ready {
                    trial.outcome = if mr > slower { FAIL } else { PASS }.to_string();
                    trial.excerpt = format!("map ready after {}s", fmt_g(mr));
                    break;
                }
            }
            if done {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !log_done && Instant::now() < deadline {
                    if self.stop_handle.is_interrupted() {
                        was_interrupted = true;
                        break;
                    }
                    let ex = child.try_wait().ok().flatten().is_some();
                    read_log(ex, &mut trial, &mut recent, &mut log_done, &mut gave_up);
                    if ex {
                        break;
                    }
                    std::thread::sleep(self.poll);
                }
                if !was_interrupted && trial.outcome != FAIL {
                    trial.outcome = PASS.to_string();
                }
                break;
            }
            if let Some(reason) = gave_up.take() {
                trial.outcome = CRASH.to_string();
                let mut lines = vec![reason];
                let start_idx = trial.errors.len().saturating_sub(3);
                for (text, _) in &trial.errors[start_idx..] {
                    if let Some(first) = text.lines().next() {
                        if !text.is_empty() {
                            lines.push(first.to_string());
                        }
                    }
                }
                trial.excerpt = lines.join("\n");
                break;
            }
            if let Some(status) = exit_status {
                trial.outcome = CRASH.to_string();
                let code = status.code().unwrap_or(1) as u32;
                let mut lines = vec![exit_line(code)];
                let start_idx = recent.len().saturating_sub(10);
                lines.extend(recent[start_idx..].iter().cloned());
                trial.excerpt = lines.join("\n");
                break;
            }
            if self.player_log.is_some()
                && elapsed > self.log_quiet
                && untouched_since(&live_log, started_wall)
            {
                trial.outcome = UNRESOLVED.to_string();
                trial.excerpt = format!(
                    "the game wrote nothing to {}; a game update may have moved its log",
                    live_log.display()
                );
                break;
            }
            if elapsed > self.timeout {
                trial.outcome = UNRESOLVED.to_string();
                let start_idx = recent.len().saturating_sub(10);
                trial.excerpt = format!(
                    "no result after {}s\n{}",
                    fmt_g(self.timeout),
                    recent[start_idx..].join("\n")
                );
                break;
            }
            if self.stop_handle.is_stopped() {
                break;
            }
            std::thread::sleep(self.poll);
        }

        trial.duration = round1(started.elapsed().as_secs_f64());
        if done && !was_interrupted {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                if self.stop_handle.is_interrupted() {
                    was_interrupted = true;
                    break;
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        kill_tree(&mut child, job.as_ref());
        if let Ok(mut slot) = self.stop_handle.active_job.lock() {
            *slot = None;
        }

        if let Some(ref plog) = self.player_log {
            if copy_log_capped(plog, &log_path, MAX_LOG_COPY_BYTES).is_err() {
                trial.log = Some(plog.to_string_lossy().into_owned());
            }
        }
        if was_interrupted {
            return Err(RunError::Interrupted);
        }
        if self.stop_handle.is_stopped() {
            trial.outcome = UNRESOLVED.to_string();
            trial.excerpt = "stopped".to_string();
        }
        self.trials.push(trial.clone());
        Ok(trial)
    }
}

fn json_to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_event(raw: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str::<Value>(raw).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn parse_suspects(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(s) = item.as_str() {
            let pid = s.trim().to_lowercase();
            if !pid.is_empty() && pid != PROBE_ID && !out.contains(&pid) {
                out.push(pid);
            }
        }
    }
    out
}

fn untouched_since(path: &Path, moment: SystemTime) -> bool {
    match fs::metadata(path).and_then(|m| m.modified()) {
        Ok(mtime) => {
            let m_secs = mtime
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let s_secs = moment
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            m_secs < s_secs
        }
        Err(_) => true,
    }
}

pub fn exit_line(code: u32) -> String {
    if code == 0xC000_0005 {
        return "the game crashed (access violation, 0xC0000005)".to_string();
    }
    if code >= 0x8000_0000 {
        format!("the game exited early with code {code:#010x}")
    } else {
        format!("the game exited early with code {code}")
    }
}

fn clip_multiline(text: &str, max_lines: usize) -> String {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .take(max_lines)
        .map(|l| l.chars().take(300).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Copy `src` to `dst`, keeping head + tail halves with a marker if `src` exceeds `max_bytes`.
pub fn copy_log_capped(src: &Path, dst: &Path, max_bytes: u64) -> std::io::Result<()> {
    let size = fs::metadata(src)?.len();
    if size <= max_bytes {
        fs::copy(src, dst)?;
        return Ok(());
    }
    let half = max_bytes / 2;
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let mut head = vec![0u8; half as usize];
    reader.read_exact(&mut head)?;
    writer.write_all(&head)?;
    let omitted = size.saturating_sub(half * 2);
    writeln!(
        writer,
        "\n[... rimbisect truncated {omitted} bytes from oversized log ({size} bytes total) ...]\n"
    )?;
    reader.seek(SeekFrom::Start(size.saturating_sub(half)))?;
    std::io::copy(&mut reader, &mut writer)?;
    Ok(())
}

pub fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
