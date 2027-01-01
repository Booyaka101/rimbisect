//! Command line entry point and subcommand orchestration.

use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use clap::{Args, Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::errors::{RunError, StaleRun, UserError, VERSION};
use crate::install::{
    candidate_player_logs, default_config_dir, default_workdir, find_game, process_running, Game,
    EXE_NAMES, STEAM_PROCESS_NAMES,
};
use crate::modlist::{
    debug_load_order, folder_mtime, read_mods_config, scan_mods, LoadOrder, ModsConfig, OrderFix,
    PROBE_FOLDER,
};
use crate::report::{self, ReportParams};
use crate::resume::{self, Journal};
use crate::search::{load_priors, rank_suspects, run_answered, Search};
use crate::signature::{
    clean_json_num, fmt_g, group_errors, parse_player_log_errors, suggested_match_text, Criterion,
    ErrorGroup,
};
use crate::trial::{
    install_probe, remove_probe, GameLauncher, Launcher, StopHandle, Trial, CRASH, FAIL, PASS,
    UNRESOLVED,
};
use crate::win::{
    claim_game_lock, is_double_clicked, resolve_path, set_console_title, ConsoleCloseGuard,
};

const LONG_RUN_SECS: f64 = 300.0;
const SAVE_COPY: &str = "save.rws";
const NEED_PICK: &str =
    "pick one of the errors above with --pick N, or pass --match-text with a piece of it";

fn parse_pos_f64(text: &str) -> Result<f64, String> {
    let val: f64 = text
        .parse()
        .map_err(|_| format!("not a number: '{text}'"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("has to be more than 0, not {text}"));
    }
    Ok(val)
}

fn parse_pos_usize(text: &str) -> Result<usize, String> {
    let val: i64 = text
        .parse()
        .map_err(|_| format!("not a whole number: '{text}'"))?;
    if val <= 0 {
        return Err(format!("has to be more than 0, not {text}"));
    }
    Ok(val as usize)
}

#[derive(Parser, Debug)]
#[command(
    name = "rimbisect",
    version = VERSION,
    about = "Find the RimWorld mod, or combination of mods, behind an error.",
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the game on halves of your mod list until the culprit is found
    Bisect(BisectArgs),
    /// Run the full list once and, if it gets through, save it as the last good one
    Check(CheckArgs),
    /// Go on with a bisect run that was stopped, without running its finished trials again
    Resume(ResumeArgs),
    /// Show the active mod list as rimbisect reads it, with warnings
    Mods(CommonArgs),
    /// List recorded bisect runs newest first
    Runs(RunsArgs),
    /// Delete old finished run folders while keeping unfinished runs and the newest N finished
    Clean(CleanArgs),
    /// Read a Player.log offline and group its errors with suggested --match-text hints
    Errors(ErrorsArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct CommonArgs {
    /// RimWorld install folder (default: found through Steam)
    #[arg(long, value_name = "PATH")]
    pub game: Option<PathBuf>,
    /// ModsConfig.xml to test (default: the game's own). Only read, never written.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct TrialArgs {
    /// Where runs and last-good.json go (default: %LOCALAPPDATA%\rimbisect)
    #[arg(long, value_name = "PATH")]
    pub workdir: Option<PathBuf>,
    /// A trial fails when an error or log line matches REGEX
    #[arg(long = "match", value_name = "REGEX", conflicts_with_all = ["match_text", "slower_than"])]
    pub match_regex: Option<String>,
    /// A trial fails when an error or log line contains TEXT, taken literally
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["match_regex", "slower_than"])]
    pub match_text: Option<String>,
    /// A trial fails when the map takes longer than SECONDS to be ready
    #[arg(long, value_parser = parse_pos_f64, value_name = "SECONDS", conflicts_with_all = ["match_regex", "match_text"])]
    pub slower_than: Option<f64>,
    /// Load this save instead of starting a new colony: a name from your Saves folder or a .rws file. Only copied, never written.
    #[arg(long, value_name = "NAME")]
    pub save: Option<String>,
    /// Game seconds to keep the map running before quitting (default 20)
    #[arg(long, value_parser = parse_pos_f64, default_value_t = 20.0, value_name = "SECONDS")]
    pub settle: f64,
    /// Give up on a trial after this many minutes (default 20)
    #[arg(long, value_parser = parse_pos_f64, default_value_t = 20.0, value_name = "MINUTES")]
    pub timeout: f64,
}

impl Default for TrialArgs {
    fn default() -> Self {
        Self {
            workdir: None,
            match_regex: None,
            match_text: None,
            slower_than: None,
            save: None,
            settle: 20.0,
            timeout: 20.0,
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct BisectArgs {
    #[command(flatten)]
    pub common: CommonArgs,
    #[command(flatten)]
    pub trial: TrialArgs,
    /// Hunt error N from the full list's errors without asking
    #[arg(long, value_parser = parse_pos_usize, value_name = "N")]
    pub pick: Option<usize>,
    /// PackageIds to load in every trial (Core and DLCs always are)
    #[arg(long, value_name = "ID[,ID]")]
    pub keep: Vec<String>,
    /// PackageIds to test ahead of binary halving (falls back to all candidates if innocent)
    #[arg(long, value_name = "ID[,ID]")]
    pub suspects: Vec<String>,
    /// First try the list without mods changed after DATE, like 2026-09-01 or 2026-09-01T18:30
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,
    /// Do not try the mods changed since the last good run first
    #[arg(long)]
    pub ignore_last_good: bool,
    /// Run a passing list up to N times before trusting it, for errors that come and go
    #[arg(long, value_parser = parse_pos_usize, default_value_t = 1, value_name = "N")]
    pub repeats: usize,
    /// Count a crash, an early exit or a map that fails to generate as the error
    #[arg(long)]
    pub crash_is_fail: bool,
    /// Def-owner and patch-target priors JSON exported by `rimpatch --export-priors`
    #[arg(long, value_name = "JSON")]
    pub priors: Option<PathBuf>,
    /// For multi-mod causes of 2 to 4 mods, test load-order swaps and emit minimal loadAfter XML
    #[arg(long)]
    pub check_order: bool,
    /// Validate inputs and show the search plan without launching RimWorld
    #[arg(long)]
    pub dry_run: bool,
}

impl Default for BisectArgs {
    fn default() -> Self {
        Self {
            common: CommonArgs::default(),
            trial: TrialArgs::default(),
            pick: None,
            keep: Vec::new(),
            suspects: Vec::new(),
            since: None,
            ignore_last_good: false,
            repeats: 1,
            crash_is_fail: false,
            priors: None,
            check_order: false,
            dry_run: false,
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct CheckArgs {
    #[command(flatten)]
    pub common: CommonArgs,
    #[command(flatten)]
    pub trial: TrialArgs,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ResumeArgs {
    /// The run's folder (default: the latest unfinished run)
    #[arg(value_name = "RUN_FOLDER")]
    pub run: Option<PathBuf>,
    /// Where to look for runs (default: %LOCALAPPDATA%\rimbisect)
    #[arg(long, value_name = "PATH")]
    pub workdir: Option<PathBuf>,
    /// The error to hunt, when the run stopped before one was picked
    #[arg(long, value_parser = parse_pos_usize, value_name = "N")]
    pub pick: Option<usize>,
    /// Change the run's --repeats
    #[arg(long, value_parser = parse_pos_usize, value_name = "N")]
    pub repeats: Option<usize>,
    /// Change the run's --timeout
    #[arg(long, value_parser = parse_pos_f64, value_name = "MINUTES")]
    pub timeout: Option<f64>,
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct RunsArgs {
    /// Where to look for runs (default: platform data dir)
    #[arg(long, value_name = "PATH")]
    pub workdir: Option<PathBuf>,
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CleanArgs {
    /// Number of newest finished runs to keep (default 5)
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub keep: usize,
    /// Where to look for runs (default: platform data dir)
    #[arg(long, value_name = "PATH")]
    pub workdir: Option<PathBuf>,
    /// Show which runs would be deleted without removing them
    #[arg(long)]
    pub dry_run: bool,
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ErrorsArgs {
    /// Path to Player.log (default: newest detected RimWorld Player.log)
    #[arg(value_name = "LOG_FILE")]
    pub log: Option<PathBuf>,
    /// RimWorld install folder used to choose 1.6 vs 1.7 default log path
    #[arg(long, value_name = "PATH")]
    pub game: Option<PathBuf>,
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedArgs {
    game: Option<String>,
    config: Option<String>,
    json: bool,
    workdir: String,
    #[serde(rename = "match")]
    match_regex: Option<String>,
    match_text: Option<String>,
    slower_than: Option<f64>,
    save: Option<String>,
    settle: Value,
    timeout: Value,
    pick: Option<usize>,
    keep: Vec<String>,
    #[serde(default)]
    suspects: Vec<String>,
    since: Option<String>,
    ignore_last_good: bool,
    repeats: usize,
    crash_is_fail: bool,
    priors: Option<String>,
    check_order: bool,
}

impl BisectArgs {
    fn to_saved_json(&self, workdir: &Path) -> Value {
        let saved = SavedArgs {
            game: self
                .common
                .game
                .as_deref()
                .map(|p| resolve_path(p).to_string_lossy().into_owned()),
            config: self
                .common
                .config
                .as_deref()
                .map(|p| resolve_path(p).to_string_lossy().into_owned()),
            json: self.common.json,
            workdir: workdir.to_string_lossy().into_owned(),
            match_regex: self.trial.match_regex.clone(),
            match_text: self.trial.match_text.clone(),
            slower_than: self.trial.slower_than,
            save: self.trial.save.clone(),
            settle: clean_json_num(self.trial.settle),
            timeout: clean_json_num(self.trial.timeout),
            pick: self.pick,
            keep: self.keep.clone(),
            suspects: self.suspects.clone(),
            since: self.since.clone(),
            ignore_last_good: self.ignore_last_good,
            repeats: self.repeats,
            crash_is_fail: self.crash_is_fail,
            priors: self
                .priors
                .as_deref()
                .map(|p| resolve_path(p).to_string_lossy().into_owned()),
            check_order: self.check_order,
        };
        serde_json::to_value(saved).unwrap_or_else(|_| json!({}))
    }

    fn apply_saved_state(&mut self, state: &Value) {
        let Some(obj) = state.get("args").and_then(Value::as_object) else {
            return;
        };
        if let Some(v) = obj.get("game") {
            self.common.game = v.as_str().map(PathBuf::from);
        }
        if let Some(v) = obj.get("config") {
            self.common.config = v.as_str().map(PathBuf::from);
        }
        if let Some(v) = obj.get("json").and_then(Value::as_bool) {
            self.common.json = v;
        }
        if let Some(v) = obj.get("workdir") {
            self.trial.workdir = v.as_str().map(PathBuf::from);
        }
        if let Some(v) = obj.get("match") {
            self.trial.match_regex = v.as_str().map(String::from);
        }
        if let Some(v) = obj.get("match_text") {
            self.trial.match_text = v.as_str().map(String::from);
        }
        if let Some(v) = obj.get("slower_than") {
            self.trial.slower_than = v.as_f64();
        }
        if let Some(v) = obj.get("save") {
            self.trial.save = v.as_str().map(String::from);
        }
        if let Some(v) = obj.get("settle").and_then(Value::as_f64) {
            self.trial.settle = v;
        }
        if let Some(v) = obj.get("timeout").and_then(Value::as_f64) {
            self.trial.timeout = v;
        }
        if let Some(v) = obj.get("pick") {
            self.pick = v.as_u64().map(|n| n as usize);
        }
        if let Some(arr) = obj.get("keep").and_then(Value::as_array) {
            self.keep = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
        }
        if let Some(arr) = obj.get("suspects").and_then(Value::as_array) {
            self.suspects = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
        }
        if let Some(v) = obj.get("since") {
            self.since = v.as_str().map(String::from);
        }
        if let Some(v) = obj.get("ignore_last_good").and_then(Value::as_bool) {
            self.ignore_last_good = v;
        }
        if let Some(v) = obj.get("repeats").and_then(Value::as_u64) {
            self.repeats = v as usize;
        }
        if let Some(v) = obj.get("crash_is_fail").and_then(Value::as_bool) {
            self.crash_is_fail = v;
        }
        if let Some(v) = obj.get("priors") {
            self.priors = v.as_str().map(PathBuf::from);
        }
        if let Some(v) = obj.get("check_order").and_then(Value::as_bool) {
            self.check_order = v;
        }
    }
}

pub struct Setup {
    pub game: Game,
    pub config_path: PathBuf,
    pub config: ModsConfig,
    pub order: LoadOrder,
    pub workdir: PathBuf,
    pub warnings: Vec<String>,
}

fn log_err(message: &str) {
    let mut stderr = io::stderr();
    let _ = writeln!(stderr, "{message}");
    let _ = stderr.flush();
}

fn resolve_workdir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return resolve_path(p);
    }
    resolve_path(&default_workdir())
}

pub fn load_setup(common: &CommonArgs, workdir_arg: Option<&Path>) -> Result<Setup, UserError> {
    let game = find_game(common.game.as_deref())?;
    let raw_config = common
        .config
        .clone()
        .unwrap_or_else(|| default_config_dir().join("ModsConfig.xml"));
    let config_path = resolve_path(&raw_config);
    if let Some(ref cfg_arg) = common.config {
        if !config_path.is_file() {
            return Err(UserError::new(format!(
                "--config {}: no such file",
                cfg_arg.display()
            )));
        }
    }
    let config = read_mods_config(&config_path)?;
    let mut warnings = Vec::new();
    let mods = scan_mods(&game, &mut warnings);
    let order = LoadOrder::build(config.clone(), mods, &mut warnings)?;
    let workdir = resolve_workdir(workdir_arg);
    Ok(Setup {
        game,
        config_path,
        config,
        order,
        workdir,
        warnings,
    })
}

fn preflight(setup: &Setup) -> Result<(), UserError> {
    if EXE_NAMES.iter().any(|name| {
        let base = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        process_running(base) == Some(true)
    }) {
        return Err(UserError::new(
            "RimWorld is already running. Close it first; rimbisect starts and stops the game itself.",
        ));
    }
    if let Some(ref workshop) = setup.game.workshop_dir() {
        let steam_missing = !STEAM_PROCESS_NAMES.is_empty()
            && STEAM_PROCESS_NAMES
                .iter()
                .all(|name| process_running(name) == Some(false));
        if steam_missing {
            let count = setup
                .order
                .order
                .iter()
                .filter(|pid| setup.order.mods[*pid].folder.parent() == Some(workshop.as_path()))
                .count();
            if count > 0 {
                return Err(UserError::new(format!(
                    "Steam is not running, and without it the game does not load your {count} Workshop mods. Start Steam and run rimbisect again."
                )));
            }
        }
    }
    claim_game_lock(&setup.game.root)?;
    Ok(())
}

struct SessionGuard {
    game: Game,
    savedata: PathBuf,
    _close_guard: ConsoleCloseGuard,
}

impl SessionGuard {
    fn enter(game: &Game, savedata: &Path, stop_handle: StopHandle) -> Result<Self, UserError> {
        let close_game = game.clone();
        let close_savedata = savedata.to_path_buf();
        let close_guard = ConsoleCloseGuard::register(move || {
            stop_handle.stop();
            remove_probe(&close_game);
            let _ = fs::remove_dir_all(&close_savedata);
        });
        install_probe(game)?;
        Ok(Self {
            game: game.clone(),
            savedata: savedata.to_path_buf(),
            _close_guard: close_guard,
        })
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        remove_probe(&self.game);
        let _ = fs::remove_dir_all(&self.savedata);
        let probe_dir = self.game.mods_dir().join(PROBE_FOLDER);
        if probe_dir.exists() {
            log_err(&format!(
                "warning: could not delete {}; delete it before you play",
                probe_dir.display()
            ));
        }
    }
}

fn new_run_dir(workdir: &Path) -> Result<PathBuf, UserError> {
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let runs = workdir.join("runs");
    let mut run_dir = runs.join(&stamp);
    let mut suffix = 1usize;
    while run_dir.exists() {
        suffix += 1;
        run_dir = runs.join(format!("{stamp}-{suffix}"));
    }
    if run_dir.to_string_lossy().contains('=') {
        return Err(UserError::new(format!(
            "the run folder {} contains '=', which RimWorld's -savedatafolder= cannot take. Pick another with --workdir.",
            run_dir.display()
        )));
    }
    fs::create_dir_all(&run_dir).map_err(|err| {
        UserError::new(format!(
            "could not create the run folder {}: {err}. Pick another with --workdir.",
            run_dir.display()
        ))
    })?;
    Ok(run_dir)
}

fn resolve_save_file(save_opt: &mut Option<String>) -> Result<Option<PathBuf>, UserError> {
    let Some(ref raw_name) = save_opt.clone() else {
        return Ok(None);
    };
    let saves = default_config_dir()
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("Saves");
    let candidates = [
        crate::win::expand_tilde(Path::new(raw_name)),
        saves.join(raw_name),
        saves.join(format!("{raw_name}.rws")),
    ];
    for path in candidates {
        if path.is_file() {
            let resolved = resolve_path(&path);
            *save_opt = Some(resolved.to_string_lossy().into_owned());
            return Ok(Some(resolved));
        }
    }
    let mut found: Vec<(f64, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&saves) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("rws") {
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                let stem = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                found.push((mtime, stem));
            }
        }
    }
    found.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let names = if found.is_empty() {
        "none".to_string()
    } else {
        found
            .iter()
            .take(10)
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(UserError::new(format!(
        "--save {raw_name}: no such save. The newest in {}: {names}",
        saves.display()
    )))
}

fn copy_save(save: Option<&Path>, run_dir: &Path) -> Result<(), UserError> {
    if let Some(src) = save {
        fs::copy(src, run_dir.join(SAVE_COPY)).map_err(|err| {
            UserError::new(format!(
                "could not copy {} to the run folder: {err}",
                src.display()
            ))
        })?;
    }
    Ok(())
}

fn build_criterion(trial: &TrialArgs) -> Result<Option<Criterion>, UserError> {
    if trial.match_text.as_deref() == Some("") || trial.match_regex.as_deref() == Some("") {
        return Err(UserError::new(
            "--match and --match-text need some text; an empty one matches every line",
        ));
    }
    if let Some(ref txt) = trial.match_text {
        let re = Regex::new(&regex::escape(txt)).unwrap();
        return Ok(Some(Criterion {
            signature: None,
            pattern: Some(re),
            slower_than: None,
            label: txt.clone(),
        }));
    }
    if let Some(ref pat) = trial.match_regex {
        let re = Regex::new(pat).map_err(|err| {
            UserError::new(format!(
                "--match is not a valid regular expression: {err}; use --match-text to match the text as it is"
            ))
        })?;
        return Ok(Some(Criterion {
            signature: None,
            pattern: Some(re),
            slower_than: None,
            label: String::new(),
        }));
    }
    if let Some(secs) = trial.slower_than {
        return Ok(Some(Criterion {
            signature: None,
            pattern: None,
            slower_than: Some(secs),
            label: String::new(),
        }));
    }
    Ok(None)
}

fn parse_since(since_opt: Option<&str>) -> Result<Option<f64>, UserError> {
    let Some(raw) = since_opt else {
        return Ok(None);
    };
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(Some(dt.timestamp() as f64));
    }
    let normalized = raw.replace(' ', "T");
    let naive = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M"))
        .or_else(|_| {
            NaiveDate::parse_from_str(raw, "%Y-%m-%d").map(|d| d.and_hms_opt(0, 0, 0).unwrap())
        })
        .map_err(|_| {
            UserError::new(format!(
                "--since takes a date like 2026-09-01 or 2026-09-01T18:30, not '{raw}'"
            ))
        })?;
    let dt = Local
        .from_local_datetime(&naive)
        .earliest()
        .ok_or_else(|| {
            UserError::new(format!(
                "--since takes a date like 2026-09-01 or 2026-09-01T18:30, not '{raw}'"
            ))
        })?;
    Ok(Some(dt.timestamp() as f64))
}

fn parse_active_ids(setup: &Setup, raw: &[String], flag: &str) -> Result<Vec<String>, UserError> {
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(',') {
            let pid = part.trim().to_lowercase();
            if pid.is_empty() {
                continue;
            }
            if !setup.order.spelling.contains_key(&pid) {
                return Err(UserError::new(format!(
                    "{flag} {pid}: not in the active mod list. `rimbisect mods` lists the packageIds."
                )));
            }
            if !out.contains(&pid) {
                out.push(pid);
            }
        }
    }
    Ok(out)
}

fn parse_keep(setup: &Setup, extra: &[String]) -> Result<HashSet<String>, UserError> {
    let mut keep: HashSet<String> = setup.order.official().into_iter().collect();
    keep.extend(parse_active_ids(setup, extra, "--keep")?);
    Ok(keep)
}

fn last_good_path(setup: &Setup) -> PathBuf {
    setup.workdir.join("last-good.json")
}

fn detect_changed(
    setup: &mut Setup,
    candidates: &[String],
    args: &BisectArgs,
) -> Result<(Option<Vec<String>>, Option<String>), UserError> {
    let since = parse_since(args.since.as_deref())?;
    let (changed, source) = if let Some(ts) = since {
        let list: Vec<String> = candidates
            .iter()
            .filter(|p| folder_mtime(&setup.order.mods[*p].folder) > ts)
            .cloned()
            .collect();
        (
            list,
            format!("since {}", args.since.as_deref().unwrap_or("")),
        )
    } else {
        let path = last_good_path(setup);
        if args.ignore_last_good || !path.is_file() {
            return Ok((None, None));
        }
        let parsed = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|txt| serde_json::from_str::<Value>(&txt).map_err(|e| e.to_string()))
            .and_then(|val| {
                let mods = val
                    .get("mods")
                    .and_then(Value::as_object)
                    .ok_or_else(|| "missing mods".to_string())?;
                let mut map = std::collections::HashMap::new();
                for (k, v) in mods {
                    let t = v
                        .as_f64()
                        .ok_or_else(|| "folder times are not numbers".to_string())?;
                    map.insert(k.clone(), t);
                }
                Ok(map)
            });
        let saved = match parsed {
            Ok(m) => m,
            Err(err) => {
                setup
                    .warnings
                    .push(format!("ignored {}: {err}", path.display()));
                return Ok((None, None));
            }
        };
        let list: Vec<String> = candidates
            .iter()
            .filter(|p| match saved.get(*p) {
                Some(&old) => folder_mtime(&setup.order.mods[*p].folder) > old + 2.0,
                None => true,
            })
            .cloned()
            .collect();
        (list, "since the last good run".to_string())
    };
    log_err(&format!(
        "{} of {} mods changed {source}",
        changed.len(),
        candidates.len()
    ));
    if changed.is_empty() || changed.len() == candidates.len() {
        return Ok((None, None));
    }
    Ok((Some(changed), Some(source)))
}

fn save_last_good(setup: &Setup) -> Result<PathBuf, UserError> {
    let path = last_good_path(setup);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| UserError::new(format!("could not create {}: {e}", parent.display())))?;
    }
    let mut mods_map = Map::new();
    for pid in &setup.order.order {
        mods_map.insert(
            pid.clone(),
            json!(folder_mtime(&setup.order.mods[pid].folder)),
        );
    }
    let data = json!({
        "saved": Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        "modsConfig": setup.config_path.to_string_lossy(),
        "mods": Value::Object(mods_map),
    });
    let text = resume::to_json_indent1(&data);
    fs::write(&path, text)
        .map_err(|e| UserError::new(format!("could not write {}: {e}", path.display())))?;
    Ok(path)
}

fn show_groups(numbered: &[(usize, &ErrorGroup)]) {
    for &(i, group) in numbered.iter().take(30) {
        let head: String = group.headline().chars().take(140).collect();
        log_err(&format!("  {:>4}. {:>5}x  {head}", i, group.count));
    }
    if numbered.len() > 30 {
        log_err(&format!(
            "        ... and {} more; type a piece of an error's text to find it",
            numbered.len() - 30
        ));
    }
}

fn read_line_prompt(prompt: &str) -> Result<String, io::Error> {
    let mut stdout = io::stdout();
    write!(stdout, "{prompt}")?;
    stdout.flush()?;
    let mut buf = String::new();
    let n = io::stdin().read_line(&mut buf)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
    }
    Ok(buf.trim().to_string())
}

fn pick_error(
    groups: &[ErrorGroup],
    pick: Option<usize>,
) -> Result<(usize, ErrorGroup), UserError> {
    log_err("\nErrors logged by the full mod list, exceptions first:\n");
    let numbered: Vec<(usize, &ErrorGroup)> =
        groups.iter().enumerate().map(|(i, g)| (i + 1, g)).collect();
    show_groups(&numbered);
    if let Some(n) = pick {
        if n < 1 || n > groups.len() {
            return Err(UserError::new(format!(
                "--pick {n}: pick a number between 1 and {}",
                groups.len()
            )));
        }
        return Ok((n, groups[n - 1].clone()));
    }
    if !io::stdin().is_terminal() {
        return Err(UserError::new(NEED_PICK));
    }
    loop {
        let answer = read_line_prompt(
            "\nWhich error should rimbisect hunt? A number, or a piece of its text: ",
        )
        .map_err(|_| UserError::new(NEED_PICK))?;
        if let Ok(num) = answer.parse::<usize>() {
            if num >= 1 && num <= groups.len() {
                return Ok((num, groups[num - 1].clone()));
            }
        }
        let lower = answer.to_lowercase();
        let found: Vec<(usize, &ErrorGroup)> = if lower.is_empty() {
            Vec::new()
        } else {
            groups
                .iter()
                .enumerate()
                .filter(|(_, g)| g.example.to_lowercase().contains(&lower))
                .map(|(i, g)| (i + 1, g))
                .collect()
        };
        if found.len() == 1 {
            let (idx, g) = found[0];
            let head: String = g.headline().chars().take(140).collect();
            log_err(&format!("  {idx:>4}. {head}"));
            return Ok((idx, g.clone()));
        }
        if !found.is_empty() {
            log_err(&format!("\n{} errors contain that:\n", found.len()));
            show_groups(&found);
        } else if !answer.is_empty() {
            log_err("no error contains that");
        }
    }
}

fn reproduced(trial: &Trial, crash_is_fail: bool) -> bool {
    trial.outcome == FAIL || (crash_is_fail && trial.outcome == CRASH)
}

fn warn_not_loaded(trial: &Trial, setup: &mut Setup) {
    if !trial.not_loaded.is_empty() {
        let names = setup.order.written(trial.not_loaded.iter().take(10));
        setup.warnings.push(format!(
            "the game did not load {} of the active mods even with the full list ({}), so they are not tested",
            trial.not_loaded.len(),
            names.join(", ")
        ));
    }
}

fn finish_run(run_dir: &Path, status: &str) {
    let mut fields = Map::new();
    fields.insert("finished".into(), json!(true));
    fields.insert("status".into(), json!(status));
    let _ = resume::update(run_dir, fields);
    if status != report::INCONCLUSIVE {
        let _ = fs::remove_file(run_dir.join(SAVE_COPY));
    }
}

struct ReportContext<'a> {
    run_dir: &'a Path,
    searched: usize,
    crash_is_fail: bool,
    settle: Option<f64>,
    save: Option<&'a str>,
    as_json: bool,
}

#[derive(Default)]
struct ReportOutcome<'a> {
    criterion: Option<&'a Criterion>,
    trials: &'a [Trial],
    causes: &'a [HashSet<String>],
    base_fails: bool,
    flaky: &'a [Value],
    changed: Option<&'a [String]>,
    changed_since: Option<&'a str>,
    suspects: &'a [String],
    order_fixes: &'a [OrderFix],
    errors: &'a [ErrorGroup],
}

impl ReportContext<'_> {
    fn emit(&self, setup: &Setup, status: &str, out: ReportOutcome<'_>) {
        let rep = report::build(&ReportParams {
            status,
            run_dir: self.run_dir,
            game: &setup.game,
            config_path: &setup.config_path,
            order: &setup.order,
            criterion: out.criterion,
            trials: out.trials,
            searched: self.searched,
            causes: out.causes,
            base_fails: out.base_fails,
            flaky: out.flaky,
            changed: out.changed,
            changed_since: out.changed_since,
            suspects: out.suspects,
            order_fixes: out.order_fixes,
            errors: out.errors,
            crash_is_fail: self.crash_is_fail,
            settle: self.settle,
            save: self.save,
            warnings: &setup.warnings,
        });
        emit_report(&rep, self.run_dir, self.as_json);
    }
}

fn emit_report(data: &Value, run_dir: &Path, as_json: bool) {
    let text = report::write_report(data, run_dir);
    if as_json {
        if let Ok(s) = serde_json::to_string_pretty(data) {
            println!("{s}");
        }
    } else {
        print!("{text}");
        log_err(&format!(
            "\nThe report is saved in {}",
            run_dir.join("report.txt").display()
        ));
    }
}

fn run_baseline(
    journal: &mut dyn Launcher,
    setup: &Setup,
    criterion: Option<&Criterion>,
    args: &BisectArgs,
) -> Result<Trial, RunError> {
    let empty = HashSet::new();
    let mods = setup.order.trial_list(&setup.order.order, &empty);
    let mut logger = |msg: &str| log_err(msg);
    let mut trial = run_answered(
        journal,
        mods.clone(),
        "baseline",
        criterion,
        args.crash_is_fail,
        &mut logger,
    )?;
    if criterion.is_none() {
        return Ok(trial);
    }
    log_err(&trial.line());
    for _ in 1..args.repeats {
        if reproduced(&trial, args.crash_is_fail) {
            break;
        }
        trial = run_answered(
            journal,
            mods.clone(),
            "baseline again",
            criterion,
            args.crash_is_fail,
            &mut logger,
        )?;
        log_err(&trial.line());
    }
    Ok(trial)
}

fn resolve_hunted(
    baseline: &mut Trial,
    criterion: Option<Criterion>,
    args: &mut BisectArgs,
) -> Result<Option<Criterion>, UserError> {
    if let Some(crit) = criterion {
        return Ok(reproduced(baseline, args.crash_is_fail).then_some(crit));
    }
    if args.crash_is_fail && args.pick.is_none() {
        return Ok((baseline.outcome == CRASH).then(Criterion::default));
    }
    let groups = group_errors(&baseline.errors);
    if groups.is_empty() {
        return Ok(None);
    }
    let (picked_idx, chosen) = pick_error(&groups, args.pick)?;
    args.pick = Some(picked_idx);
    baseline.outcome = FAIL.to_string();
    baseline.excerpt = chosen.example.clone();
    Ok(Some(Criterion {
        signature: Some(chosen.signature.clone()),
        pattern: None,
        slower_than: None,
        label: chosen.headline(),
    }))
}

fn cmd_bisect(
    mut args: BisectArgs,
    resumed: Option<(PathBuf, Value)>,
    stop_handle: StopHandle,
) -> Result<i32, RunError> {
    let mut setup = load_setup(&args.common, args.trial.workdir.as_deref())?;
    if let Some((_, ref state)) = resumed {
        resume::check_unchanged(
            state,
            &setup.game,
            &setup.order,
            &mut setup.warnings,
            log_err,
        )?;
    }
    let keep = parse_keep(&setup, &args.keep)?;
    let empty_excl = HashSet::new();
    let kept = setup.order.closure(&keep, &empty_excl);
    let candidates: Vec<String> = setup
        .order
        .order
        .iter()
        .filter(|pid| !kept.contains(*pid))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Err(RunError::User(UserError::new(
            "every active mod is kept (Core, DLCs, --keep and what they need); there is nothing to search",
        )));
    }
    let user_suspects = parse_active_ids(&setup, &args.suspects, "--suspects")?;
    let cand_set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
    let unsearchable: Vec<&String> = user_suspects
        .iter()
        .filter(|pid| !cand_set.contains(pid.as_str()))
        .collect();
    if !unsearchable.is_empty() {
        let names = setup.order.written(unsearchable);
        setup.warnings.push(format!(
            "--suspects ignored kept or official mod(s): {}",
            names.join(", ")
        ));
    }
    let initial_criterion = build_criterion(&args.trial)?;
    if args.pick.is_some() && initial_criterion.is_some() {
        return Err(RunError::User(UserError::new(
            "--pick chooses from the errors of the full list; leave it out with --match, --match-text or --slower-than",
        )));
    }
    let _ = parse_since(args.since.as_deref())?;
    let priors = match args.priors.as_deref() {
        Some(p) => Some(load_priors(p)?),
        None => None,
    };
    let save = if resumed.is_some() {
        None
    } else {
        resolve_save_file(&mut args.trial.save)?
    };
    if args.dry_run && resumed.is_none() {
        let (changed, changed_since) = detect_changed(&mut setup, &candidates, &args)?;
        let error_hints: Vec<String> = args
            .trial
            .match_text
            .iter()
            .chain(args.trial.match_regex.iter())
            .cloned()
            .collect();
        let ranked = rank_suspects(&candidates, &user_suspects, priors.as_ref(), &error_hints);
        let steps = if candidates.len() > 1 {
            (candidates.len() as f64).log2().ceil() as usize
        } else {
            0
        };
        let single_est = steps + 3;
        let pair_est = 2 * steps + 6;
        if args.common.json {
            let payload = json!({
                "dryRun": true,
                "game": {
                    "folder": setup.game.root.to_string_lossy(),
                    "version": setup.game.version,
                },
                "modsConfig": setup.config_path.to_string_lossy(),
                "activeMods": setup.order.order.len(),
                "keptMods": setup.order.written(&kept),
                "searchedMods": candidates.len(),
                "changedMods": changed.as_deref().map(|c| setup.order.written(c)),
                "changedSince": changed_since,
                "suspects": setup.order.written(&ranked),
                "save": save.as_ref().map(|p| p.to_string_lossy().into_owned()),
                "estimatedTrials": {
                    "single": single_est,
                    "pair": pair_est,
                },
                "warnings": setup.warnings,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            println!("rimbisect {VERSION} dry run (RimWorld was not launched)");
            println!(
                "game        {} ({})",
                setup.game.root.display(),
                setup.game.version
            );
            println!(
                "mod list    {} ({} active, {} kept, {} searched)",
                setup.config_path.display(),
                setup.order.order.len(),
                kept.len(),
                candidates.len()
            );
            if let Some(ref ch) = changed {
                println!(
                    "changed     {} {}",
                    ch.len(),
                    changed_since.as_deref().unwrap_or("")
                );
            }
            if !ranked.is_empty() {
                let preview = setup.order.written(ranked.iter().take(10));
                println!("suspects    {}", preview.join(", "));
            }
            if let Some(ref sp) = save {
                println!("save        {}", sp.display());
            }
            println!("estimate    ~{single_est} trials (single culprit), ~{pair_est} (two mods together)");
            if !setup.warnings.is_empty() {
                println!("\nwarnings:");
                for w in &setup.warnings {
                    println!("  - {w}");
                }
            }
        }
        return Ok(0);
    }
    preflight(&setup)?;
    log_err(&format!(
        "rimbisect {VERSION}: {} active mods, {} to search",
        setup.order.order.len(),
        candidates.len()
    ));

    let (run_dir, changed, changed_since) = if let Some((dir, state)) = resumed {
        let ch = state.get("changed").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect::<Vec<_>>()
        });
        let cs = state
            .get("changedSince")
            .and_then(Value::as_str)
            .map(String::from);
        if args.trial.save.is_some() && !dir.join(SAVE_COPY).is_file() {
            return Err(RunError::Stale(StaleRun(format!(
                "the copy of the save in {} is gone",
                dir.display()
            ))));
        }
        if state
            .get("finished")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let mut fields = Map::new();
            fields.insert("finished".into(), json!(false));
            fields.insert("status".into(), Value::Null);
            resume::update(&dir, fields)?;
        }
        (dir, ch, cs)
    } else {
        let (ch, cs) = detect_changed(&mut setup, &candidates, &args)?;
        let dir = new_run_dir(&setup.workdir)?;
        copy_save(save.as_deref(), &dir)?;
        resume::start(
            &dir,
            args.to_saved_json(&setup.workdir),
            &setup.game,
            &setup.config_path,
            &setup.order,
            ch.as_deref(),
            cs.as_deref(),
        )?;
        (dir, ch, cs)
    };

    log_err(&format!("run folder {}", run_dir.display()));
    let save_copy = args.trial.save.as_ref().map(|_| run_dir.join(SAVE_COPY));
    let mut launcher = GameLauncher::new(
        setup.game.clone(),
        setup.config.clone(),
        run_dir.clone(),
        default_config_dir(),
        args.trial.settle,
        args.trial.timeout * 60.0,
        Duration::from_millis(250),
        save_copy,
        stop_handle.clone(),
    );

    let mut active_criterion: Option<Criterion> = initial_criterion.clone();
    let mut suspects: Vec<String> = Vec::new();
    let mut order_fixes: Vec<OrderFix> = Vec::new();
    let mut causes: Vec<HashSet<String>> = Vec::new();
    let mut base_fails = false;
    let mut flaky: Vec<Value> = Vec::new();

    let session_result: Result<Option<i32>, RunError> = (|| {
        let _session = SessionGuard::enter(&setup.game, &launcher.savedata, stop_handle.clone())?;
        let mut journal = Journal::new(&mut launcher, run_dir.clone(), log_err);
        let mut baseline = run_baseline(&mut journal, &setup, initial_criterion.as_ref(), &args)?;
        warn_not_loaded(&baseline, &mut setup);
        let hunted = resolve_hunted(&mut baseline, initial_criterion.clone(), &mut args)?;
        // Reflect updated outcome/excerpt on the stored baseline trial in launcher.trials
        if let Some(last) = journal.trials_mut().last_mut() {
            if last.number == baseline.number {
                last.outcome = baseline.outcome.clone();
                last.excerpt = baseline.excerpt.clone();
            }
        }
        let mut arg_update = Map::new();
        arg_update.insert("args".into(), args.to_saved_json(&setup.workdir));
        let _ = resume::update(&run_dir, arg_update);
        if initial_criterion.is_none() {
            log_err(&baseline.line());
        }
        let Some(crit) = hunted else {
            let what = if initial_criterion.is_some() {
                "the error"
            } else if args.crash_is_fail && args.pick.is_none() {
                "a crash"
            } else {
                "any error"
            };
            setup.warnings.push(format!(
                "the full mod list did not reproduce {what} (baseline outcome {})",
                baseline.outcome
            ));
            let logged = group_errors(&baseline.errors);
            ReportContext {
                run_dir: &run_dir,
                searched: candidates.len(),
                crash_is_fail: args.crash_is_fail,
                settle: Some(args.trial.settle),
                save: args.trial.save.as_deref(),
                as_json: args.common.json,
            }
            .emit(
                &setup,
                report::NOT_REPRODUCED,
                ReportOutcome {
                    criterion: initial_criterion.as_ref(),
                    trials: journal.trials(),
                    changed_since: changed_since.as_deref(),
                    errors: &logged,
                    ..ReportOutcome::default()
                },
            );
            finish_run(&run_dir, report::NOT_REPRODUCED);
            return Ok(Some(1));
        };

        active_criterion = Some(crit.clone());
        let mut error_texts: Vec<String> = baseline
            .errors
            .iter()
            .filter(|(t, _)| crit.error_matches(t))
            .map(|(t, _)| t.clone())
            .collect();
        if error_texts.is_empty() && !baseline.excerpt.is_empty() {
            error_texts.push(baseline.excerpt.clone());
        }
        let mut seed_suspects = user_suspects.clone();
        seed_suspects.extend(baseline.suspects_for(Some(&crit)));
        suspects = rank_suspects(&candidates, &seed_suspects, priors.as_ref(), &error_texts);
        let steps = if candidates.len() > 1 {
            (candidates.len() as f64).log2().ceil() as usize
        } else {
            0
        };

        let baseline_count = journal.trials().len();
        let make_title = move |trial_count: usize| {
            set_console_title(&format!(
                "rimbisect: {} of about {} to {} trials",
                trial_count,
                steps + 4,
                2 * steps + 7
            ));
        };
        log_err(&format!(
            "the full list took {:.0}s; expect about {} more trials for a single culprit, {} for two mods that only fail together",
            baseline.duration,
            steps + 3,
            2 * steps + 6
        ));
        make_title(baseline_count);
        if !suspects.is_empty() {
            let preview = setup.order.written(suspects.iter().take(5));
            log_err(&format!(
                "prioritizing {} ranked suspect(s) first: {}",
                suspects.len(),
                preview.join(", ")
            ));
            make_title(baseline_count);
        }

        let mut search_trial_counter = baseline_count;
        let search_res = {
            let mut search = Search::new(
                &setup.order,
                &mut journal,
                &crit,
                keep.clone(),
                args.repeats,
                args.crash_is_fail,
                |msg| {
                    log_err(msg);
                    if msg.starts_with("trial ") {
                        search_trial_counter += 1;
                    }
                    make_title(search_trial_counter);
                },
            );
            search.record(&candidates, true);
            let res = search.locate_all(&candidates, changed.as_deref(), Some(&suspects));
            causes = search.groups.clone();
            base_fails = search.base_fails;
            flaky = search.flaky.clone();
            res
        };
        let found_causes = search_res?;
        causes = found_causes;

        if args.check_order && !causes.is_empty() {
            let repeats = args.repeats.max(1);
            let crash_is_fail = args.crash_is_fail;
            let empty_ex = HashSet::new();
            for group in &causes {
                if (2..=4).contains(&group.len()) {
                    let fix = debug_load_order(
                        &setup.order,
                        group,
                        |mods_list| -> Result<bool, RunError> {
                            let mut outcomes = Vec::new();
                            while outcomes.len() < repeats && !outcomes.iter().any(|&b| b) {
                                let mut progress_log = |msg: &str| {
                                    log_err(msg);
                                    if msg.starts_with("trial ") {
                                        search_trial_counter += 1;
                                    }
                                    make_title(search_trial_counter);
                                };
                                let trial = run_answered(
                                    &mut journal,
                                    mods_list.clone(),
                                    "load order swap",
                                    Some(&crit),
                                    crash_is_fail,
                                    &mut progress_log,
                                )?;
                                progress_log(&trial.line());
                                outcomes.push(
                                    trial.outcome == FAIL
                                        || (crash_is_fail && trial.outcome == CRASH),
                                );
                            }
                            Ok(outcomes.iter().any(|&b| b))
                        },
                        &keep,
                        &empty_ex,
                        4,
                    )?;
                    if let Some(f) = fix {
                        order_fixes.push(f);
                    }
                }
            }
        }
        Ok(None)
    })();

    let ctx = ReportContext {
        run_dir: &run_dir,
        searched: candidates.len(),
        crash_is_fail: args.crash_is_fail,
        settle: Some(args.trial.settle),
        save: args.trial.save.as_deref(),
        as_json: args.common.json,
    };
    match session_result {
        Ok(Some(code)) => Ok(code),
        Ok(None) => {
            let status = if !causes.is_empty() {
                report::FOUND
            } else {
                report::BASE_GAME_FAILS
            };
            ctx.emit(
                &setup,
                status,
                ReportOutcome {
                    criterion: active_criterion.as_ref(),
                    trials: &launcher.trials,
                    causes: &causes,
                    base_fails,
                    flaky: &flaky,
                    changed: changed.as_deref(),
                    changed_since: changed_since.as_deref(),
                    suspects: &suspects,
                    order_fixes: &order_fixes,
                    errors: &[],
                },
            );
            finish_run(&run_dir, status);
            Ok(if !causes.is_empty() { 0 } else { 1 })
        }
        Err(RunError::Interrupted) => {
            log_err("interrupted; the game has been closed. `rimbisect resume` goes on from here.");
            ctx.emit(
                &setup,
                report::INTERRUPTED,
                ReportOutcome {
                    criterion: active_criterion.as_ref(),
                    trials: &launcher.trials,
                    causes: &causes,
                    flaky: &flaky,
                    changed: changed.as_deref(),
                    changed_since: changed_since.as_deref(),
                    suspects: &suspects,
                    order_fixes: &order_fixes,
                    ..ReportOutcome::default()
                },
            );
            Ok(130)
        }
        Err(RunError::Inconclusive(exc)) => {
            log_err(&format!("stopping: {}", exc.message));
            setup
                .warnings
                .push(format!("{}. {}", exc.message, exc.advice));
            ctx.emit(
                &setup,
                report::INCONCLUSIVE,
                ReportOutcome {
                    criterion: active_criterion.as_ref(),
                    trials: &launcher.trials,
                    causes: &causes,
                    flaky: &flaky,
                    changed: changed.as_deref(),
                    changed_since: changed_since.as_deref(),
                    suspects: &suspects,
                    order_fixes: &order_fixes,
                    ..ReportOutcome::default()
                },
            );
            finish_run(&run_dir, report::INCONCLUSIVE);
            Ok(1)
        }
        Err(other) => Err(other),
    }
}

fn cmd_check(mut args: CheckArgs, stop_handle: StopHandle) -> Result<i32, RunError> {
    let mut setup = load_setup(&args.common, args.trial.workdir.as_deref())?;
    let criterion = build_criterion(&args.trial)?;
    let save = resolve_save_file(&mut args.trial.save)?;
    preflight(&setup)?;
    let run_dir = new_run_dir(&setup.workdir)?;
    copy_save(save.as_deref(), &run_dir)?;
    let save_copy = args.trial.save.as_ref().map(|_| run_dir.join(SAVE_COPY));
    let mut launcher = GameLauncher::new(
        setup.game.clone(),
        setup.config.clone(),
        run_dir.clone(),
        default_config_dir(),
        args.trial.settle,
        args.trial.timeout * 60.0,
        Duration::from_millis(250),
        save_copy,
        stop_handle.clone(),
    );
    log_err(&format!(
        "rimbisect {VERSION}: one trial with all {} active mods",
        setup.order.order.len()
    ));

    let empty = HashSet::new();
    let mods = setup.order.trial_list(&setup.order.order, &empty);
    let trial_res = {
        let _session = SessionGuard::enter(&setup.game, &launcher.savedata, stop_handle)?;
        let res = launcher.run(mods, "check", criterion.as_ref());
        let _ = fs::remove_file(run_dir.join(SAVE_COPY));
        res
    };

    let trial = match trial_res {
        Ok(t) => t,
        Err(RunError::Interrupted) => {
            log_err("interrupted; the game has been closed");
            ReportContext {
                run_dir: &run_dir,
                searched: 0,
                crash_is_fail: false,
                settle: Some(args.trial.settle),
                save: args.trial.save.as_deref(),
                as_json: args.common.json,
            }
            .emit(
                &setup,
                report::INTERRUPTED,
                ReportOutcome {
                    criterion: criterion.as_ref(),
                    trials: &launcher.trials,
                    ..ReportOutcome::default()
                },
            );
            return Ok(130);
        }
        Err(other) => return Err(other),
    };

    log_err(&trial.line());
    warn_not_loaded(&trial, &mut setup);
    let passed = trial.outcome == PASS;
    if passed {
        let lg = save_last_good(&setup)?;
        log_err(&format!(
            "saved this mod list as the last good one: {}",
            lg.display()
        ));
    }
    let status = if passed {
        report::CHECK_PASSED
    } else {
        report::CHECK_FAILED
    };
    let grouped = group_errors(&trial.errors);
    ReportContext {
        run_dir: &run_dir,
        searched: 0,
        crash_is_fail: false,
        settle: Some(args.trial.settle),
        save: args.trial.save.as_deref(),
        as_json: args.common.json,
    }
    .emit(
        &setup,
        status,
        ReportOutcome {
            criterion: criterion.as_ref(),
            trials: &launcher.trials,
            errors: &grouped,
            ..ReportOutcome::default()
        },
    );
    Ok(if passed { 0 } else { 1 })
}

fn cmd_resume(args: ResumeArgs, stop_handle: StopHandle) -> Result<i32, RunError> {
    let runs = resolve_workdir(args.workdir.as_deref()).join("runs");
    let run_dir = match args.run.as_deref() {
        Some(p) => resolve_path(p),
        None => resume::latest_unfinished(&runs).ok_or_else(|| {
            UserError::new(format!(
                "there is no unfinished run in {} to resume",
                runs.display()
            ))
        })?,
    };
    resume_run(run_dir, args, stop_handle).map_err(|err| match err {
        RunError::Stale(stale) => RunError::User(UserError::new(format!(
            "{stale}, so it cannot go on. Start a new one with `rimbisect bisect`."
        ))),
        other => other,
    })
}

fn resume_run(
    run_dir: PathBuf,
    args: ResumeArgs,
    stop_handle: StopHandle,
) -> Result<i32, RunError> {
    let state = resume::load(&run_dir)?;
    let retry = args.repeats.is_some() || args.timeout.is_some();
    let finished = state
        .get("finished")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = state.get("status").and_then(Value::as_str);
    if finished {
        if status != Some(report::INCONCLUSIVE) {
            return Err(RunError::User(UserError::new(format!(
                "the run in {} is finished; its report is in {}",
                run_dir.display(),
                run_dir.join("report.txt").display()
            ))));
        }
        if !retry {
            return Err(RunError::User(UserError::new(format!(
                "the run in {} stopped without an answer; {} says why. Resume it with --repeats or --timeout to try again from there.",
                run_dir.display(),
                run_dir.join("report.txt").display()
            ))));
        }
    }

    let mut saved = BisectArgs::default();
    saved.apply_saved_state(&state);
    if let Some(req_repeats) = args.repeats {
        if req_repeats < saved.repeats {
            return Err(RunError::User(UserError::new(format!(
                "this run already runs each passing list up to {} times; --repeats can only go up",
                saved.repeats
            ))));
        }
    }
    if let Some(req_timeout) = args.timeout {
        if req_timeout < saved.trial.timeout {
            return Err(RunError::User(UserError::new(format!(
                "this run already gives each trial up to {} minutes; --timeout can only go up",
                fmt_g(saved.trial.timeout)
            ))));
        }
    }
    let trials = resume::read_trials(&run_dir.join(resume::TRIALS_FILE));
    let more = args.repeats.is_some_and(|r| r > saved.repeats);
    let longer = args.timeout.is_some_and(|t| t > saved.trial.timeout);
    let last_unresolved = trials
        .last()
        .map(|t| t.outcome == UNRESOLVED)
        .unwrap_or(true);
    if finished && !more {
        if !last_unresolved {
            return Err(RunError::User(UserError::new(format!(
                "the same options would stop this run the same way; resume it with --repeats higher than {}",
                saved.repeats
            ))));
        }
        if !longer {
            return Err(RunError::User(UserError::new(format!(
                "the same options would stop this run the same way; resume it with --timeout higher than {} or --repeats higher than {}",
                fmt_g(saved.trial.timeout),
                saved.repeats
            ))));
        }
    }
    if let Some(req_pick) = args.pick {
        if let Some(existing) = saved.pick {
            if existing != req_pick {
                return Err(RunError::User(UserError::new(format!(
                    "this run already hunts error {existing} of the full list; start a new run to hunt another"
                ))));
            }
        }
    }
    if let Some(p) = args.pick {
        saved.pick = Some(p);
    }
    if let Some(r) = args.repeats {
        saved.repeats = r;
    }
    if let Some(t) = args.timeout {
        saved.trial.timeout = t;
    }
    saved.common.json = saved.common.json || args.json;

    let started = state.get("started").and_then(Value::as_str).unwrap_or("?");
    log_err(&format!("resuming the run started {started}"));
    cmd_bisect(saved, Some((run_dir, state)), stop_handle)
}

fn cmd_mods(args: CommonArgs) -> Result<i32, RunError> {
    let mut setup = load_setup(&args, None)?;
    setup
        .warnings
        .extend(setup.order.diagnostics(&setup.game.short_version()));
    let workshop = setup.game.workshop_dir();
    let mut rows: Vec<Value> = Vec::new();
    for pid in &setup.order.order {
        let m = &setup.order.mods[pid];
        let source = if m.official {
            "official"
        } else if workshop
            .as_deref()
            .is_some_and(|ws| m.folder.parent() == Some(ws))
        {
            "workshop"
        } else {
            "local"
        };
        let deps: Vec<&str> = m
            .dependencies
            .iter()
            .map(|d| d.package_id.as_str())
            .collect();
        rows.push(json!({
            "packageId": setup.order.spelling[pid],
            "name": m.name,
            "source": source,
            "workshopId": m.workshop_id,
            "folder": m.folder.to_string_lossy(),
            "dependencies": deps,
        }));
    }
    if args.json {
        let payload = json!({
            "game": {
                "folder": setup.game.root.to_string_lossy(),
                "version": setup.game.version,
            },
            "modsConfig": setup.config_path.to_string_lossy(),
            "mods": rows,
            "warnings": setup.warnings,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(0);
    }
    println!("{} ({})", setup.game.root.display(), setup.game.version);
    println!(
        "{}: {} active mods\n",
        setup.config_path.display(),
        rows.len()
    );
    println!(
        "{:>4}  {:<45} {:<9} {:<11} name",
        "#", "packageId", "source", "workshop"
    );
    for (idx, row) in rows.iter().enumerate() {
        let pid = row["packageId"].as_str().unwrap_or("");
        let src = row["source"].as_str().unwrap_or("");
        let ws = row["workshopId"].as_str().unwrap_or("-");
        let name = row["name"].as_str().unwrap_or("");
        println!("{:>4}  {pid:<45} {src:<9} {ws:<11} {name}", idx + 1);
    }
    if !setup.warnings.is_empty() {
        println!("\n{} warning(s):", setup.warnings.len());
        for w in &setup.warnings {
            println!("  - {w}");
        }
    }
    Ok(0)
}

fn ask_guided(prompt: &str) -> Result<String, UserError> {
    read_line_prompt(prompt)
        .map(|s| s.trim_matches('"').to_string())
        .map_err(|_| UserError::new("no answer to read"))
}

fn guided_offer(runs: &Path) -> Option<(PathBuf, String, ResumeArgs)> {
    let (run_dir, state) = resume::latest(runs)?;
    let mut options = ResumeArgs::default();
    if !state
        .get("finished")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Some((
            run_dir.clone(),
            format!(
                "There is an unfinished run ({}). Go on with it?",
                resume::progress(&run_dir)
            ),
            options,
        ));
    }
    if state.get("status").and_then(Value::as_str) != Some(report::INCONCLUSIVE) {
        return None;
    }
    let saved = state.get("args")?;
    let trials = resume::read_trials(&run_dir.join(resume::TRIALS_FILE));
    let how = if trials
        .last()
        .map(|t| t.outcome == UNRESOLVED)
        .unwrap_or(false)
    {
        let next_t = saved.get("timeout").and_then(Value::as_f64).unwrap_or(20.0) * 2.0;
        options.timeout = Some(next_t);
        format!("giving each trial up to {} minutes", fmt_g(next_t))
    } else {
        let next_r = saved.get("repeats").and_then(Value::as_u64).unwrap_or(1) as usize + 2;
        options.repeats = Some(next_r);
        format!("running each passing list up to {next_r} times")
    };
    Some((
        run_dir.clone(),
        format!(
            "The last run stopped without an answer ({} says why). Try again from there, {how}?",
            run_dir.join("report.txt").display()
        ),
        options,
    ))
}

fn guided_end(code: i32, run_dir: &Path) -> i32 {
    if code == 0 {
        if let Ok(txt) = fs::read_to_string(run_dir.join("report.json")) {
            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                if let Some(culprits) = val.get("culprits").and_then(Value::as_array) {
                    let names: Vec<&str> = culprits
                        .iter()
                        .filter_map(|c| c.get("name").and_then(Value::as_str))
                        .collect();
                    let pronoun = if culprits.len() == 1 { "it" } else { "them" };
                    log_err(&format!(
                        "\nrimbisect found {}. To play without the error, turn {pronoun} off in the game's Mods screen.",
                        names.join(", ")
                    ));
                }
            }
        }
    }
    code
}

fn cmd_guided(stop_handle: StopHandle) -> Result<i32, RunError> {
    log_err(&format!(
        "rimbisect {VERSION} finds the mod behind a RimWorld error. It starts the game on smaller\n\
         and smaller parts of your mod list, which takes from a few minutes to an hour. You can use\n\
         the computer meanwhile, but leave the game windows it opens alone. Ctrl+C stops it, and\n\
         opening rimbisect again goes on from there.\n"
    ));
    let runs = resolve_workdir(None).join("runs");
    if let Some((dir, question, options)) = guided_offer(&runs) {
        if ask_guided(&format!("{question} [Y/n] "))?.to_lowercase() != "n" {
            match resume_run(dir.clone(), options, stop_handle.clone()) {
                Ok(code) => return Ok(guided_end(code, &dir)),
                Err(RunError::Stale(exc)) => {
                    log_err(&format!("{exc}, so a new run starts.\n"));
                }
                Err(other) => return Err(other),
            }
        }
    }
    let mut bisect = BisectArgs::default();
    loop {
        match find_game(bisect.common.game.as_deref()) {
            Ok(_) => break,
            Err(exc) => {
                log_err(&exc.0);
                let answer = ask_guided(
                    "Paste the RimWorld folder, the one with RimWorldWin64.exe or RimWorld.exe in it: ",
                )?;
                bisect.common.game = Some(PathBuf::from(answer));
            }
        }
    }
    preflight(&load_setup(
        &bisect.common,
        bisect.trial.workdir.as_deref(),
    )?)?;
    loop {
        let ans = ask_guided(
            "Load a save instead of starting a new colony? Type its name, or press Enter: ",
        )?;
        bisect.trial.save = (!ans.is_empty()).then_some(ans);
        match resolve_save_file(&mut bisect.trial.save) {
            Ok(_) => break,
            Err(exc) => log_err(&exc.0),
        }
    }
    let code = cmd_bisect(bisect.clone(), None, stop_handle)?;
    if let Some((latest_dir, _)) = resume::latest(&runs) {
        return Ok(guided_end(code, &latest_dir));
    }
    Ok(code)
}

fn fmt_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn cmd_runs(args: RunsArgs) -> Result<i32, RunError> {
    let runs_dir = resolve_workdir(args.workdir.as_deref()).join("runs");
    let runs = resume::list_runs(&runs_dir);
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&runs).unwrap_or_else(|_| "[]".to_string())
        );
        return Ok(0);
    }
    if runs.is_empty() {
        println!("no runs found in {}", runs_dir.display());
        return Ok(0);
    }
    println!(
        "{:<22} {:<15} {:>6} {:>9}  culprits",
        "run", "status", "trials", "size"
    );
    for r in &runs {
        let culp = if r.culprits.is_empty() {
            "-".to_string()
        } else {
            r.culprits.join(", ")
        };
        println!(
            "{:<22} {:<15} {:>6} {:>9}  {culp}",
            r.name,
            r.status,
            r.trials,
            fmt_bytes(r.size_bytes)
        );
    }
    Ok(0)
}

fn cmd_clean(args: CleanArgs) -> Result<i32, RunError> {
    let runs_dir = resolve_workdir(args.workdir.as_deref()).join("runs");
    let removed = resume::clean_runs(&runs_dir, args.keep, args.dry_run)?;
    let bytes: u64 = removed.iter().map(|r| r.size_bytes).sum();
    if args.json {
        let payload = json!({
            "dryRun": args.dry_run,
            "keep": args.keep,
            "removed": removed,
            "reclaimedBytes": bytes,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(0);
    }
    if removed.is_empty() {
        println!(
            "nothing to clean in {} (keeping {})",
            runs_dir.display(),
            args.keep
        );
        return Ok(0);
    }
    let verb = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };
    println!("{verb} {} run(s) ({}):", removed.len(), fmt_bytes(bytes));
    for r in &removed {
        println!("  {} ({}, {})", r.name, r.status, fmt_bytes(r.size_bytes));
    }
    Ok(0)
}

fn cmd_errors(args: ErrorsArgs) -> Result<i32, RunError> {
    let log_path = if let Some(ref p) = args.log {
        resolve_path(p)
    } else {
        let game = find_game(args.game.as_deref()).ok();
        candidate_player_logs(game.as_ref())
            .into_iter()
            .find(|p| p.is_file())
            .ok_or_else(|| {
                UserError::new("could not find Player.log; pass the log file path explicitly")
            })?
    };
    let raw = fs::read(&log_path)
        .map_err(|err| UserError::new(format!("could not read {}: {err}", log_path.display())))?;
    let text = crate::xml::decode_bytes(&raw);
    let entries = parse_player_log_errors(&text);
    let groups = group_errors(&entries);
    if args.json {
        let items: Vec<Value> = groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let headline = g.headline();
                json!({
                    "index": i + 1,
                    "count": g.count,
                    "signature": g.signature,
                    "headline": headline,
                    "matchText": suggested_match_text(&headline),
                })
            })
            .collect();
        let payload = json!({
            "log": log_path.to_string_lossy(),
            "errors": items,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(0);
    }
    println!("{}: {} distinct error(s)", log_path.display(), groups.len());
    for (i, g) in groups.iter().take(30).enumerate() {
        let headline = g.headline();
        let short: String = headline.chars().take(140).collect();
        println!("  {:>4}. {:>5}x  {short}", i + 1, g.count);
        println!(
            "        hint: rimbisect bisect --match-text \"{}\"",
            suggested_match_text(&headline).replace('"', "\\\"")
        );
    }
    if groups.len() > 30 {
        println!(
            "  ... and {} more (use --json to view all)",
            groups.len() - 30
        );
    }
    Ok(0)
}

fn dispatch(cmd: Command, stop_handle: StopHandle) -> Result<i32, RunError> {
    match cmd {
        Command::Bisect(args) => cmd_bisect(args, None, stop_handle),
        Command::Check(args) => cmd_check(args, stop_handle),
        Command::Resume(args) => cmd_resume(args, stop_handle),
        Command::Mods(args) => cmd_mods(args),
        Command::Runs(args) => cmd_runs(args),
        Command::Clean(args) => cmd_clean(args),
        Command::Errors(args) => cmd_errors(args),
    }
}

pub fn run_main() -> i32 {
    let stop_handle = StopHandle::default();
    let ctrlc_handle = stop_handle.clone();
    let _ = ctrlc::set_handler(move || {
        ctrlc_handle.interrupt();
    });

    let started = Instant::now();
    let raw_args: Vec<String> = std::env::args().collect();
    let guided = raw_args.len() == 1 && is_double_clicked();

    let result = if guided {
        cmd_guided(stop_handle.clone())
    } else {
        let cli = match Cli::try_parse_from(&raw_args) {
            Ok(c) => c,
            Err(err) => {
                let _ = err.print();
                return err.exit_code();
            }
        };
        dispatch(cli.command, stop_handle.clone())
    };

    let code = match result {
        Ok(c) => c,
        Err(RunError::User(exc)) => {
            log_err(&format!("rimbisect: error: {exc}"));
            2
        }
        Err(RunError::Stale(exc)) => {
            log_err(&format!("rimbisect: error: {exc}"));
            2
        }
        Err(RunError::Interrupted) => {
            log_err("rimbisect: interrupted");
            130
        }
        Err(RunError::Inconclusive(exc)) => {
            log_err(&format!("rimbisect: error: {}", exc.message));
            1
        }
    };

    if started.elapsed().as_secs_f64() > LONG_RUN_SECS && io::stderr().is_terminal() {
        let mut stderr = io::stderr();
        let _ = write!(stderr, "\x07");
        let _ = stderr.flush();
    }
    if guided && !stop_handle.interrupted.load(Ordering::SeqCst) {
        let _ = read_line_prompt("\nPress Enter to close this window.");
    }
    code
}
