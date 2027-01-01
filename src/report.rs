//! The run report: report.json for tools, report.txt for people.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use chrono::{Local, TimeZone};
use serde_json::{json, Map, Value};

use crate::errors::VERSION;
use crate::install::Game;
use crate::modlist::{folder_mtime, LoadOrder, OrderFix};
use crate::search::CRASHED_AGAIN;
use crate::signature::{Criterion, ErrorGroup};
use crate::trial::{round1, Trial, CRASH, FAIL, PASS, UNRESOLVED};

pub const FOUND: &str = "found";
pub const BASE_GAME_FAILS: &str = "base_game_fails";
pub const NOT_REPRODUCED: &str = "not_reproduced";
pub const INTERRUPTED: &str = "interrupted";
pub const CHECK_PASSED: &str = "check_passed";
pub const CHECK_FAILED: &str = "check_failed";
pub const INCONCLUSIVE: &str = "inconclusive";

pub const WORKSHOP_URL: &str = "https://steamcommunity.com/sharedfiles/filedetails/?id=";

fn summary_for(status: &str) -> &'static str {
    match status {
        FOUND => "found the mods that cause the error",
        BASE_GAME_FAILS => "the error happens with only the kept mods loaded (Core, DLCs, --keep and what they need); no removable mod causes it",
        NOT_REPRODUCED => "the full mod list did not reproduce the error, so there is nothing to narrow down",
        INTERRUPTED => "stopped before it finished; the trials so far are below",
        INCONCLUSIVE => "the search could not go on; the warning below says why",
        CHECK_PASSED => "the full mod list reached the map and quit cleanly",
        CHECK_FAILED => "the full mod list did not reach the map and quit cleanly",
        _ => "",
    }
}

pub fn iso_from_timestamp(timestamp: f64) -> Option<String> {
    if !timestamp.is_finite() || timestamp <= 0.0 {
        return None;
    }
    let secs = timestamp.floor() as i64;
    let dt = Local.timestamp_opt(secs, 0).single()?;
    Some(dt.format("%Y-%m-%dT%H:%M:%S").to_string())
}

pub fn describe_mod(order: &LoadOrder, pid: &str, game_version: &str) -> Map<String, Value> {
    let m = &order.mods[pid];
    let workshop_url = m.workshop_id.as_ref().map(|w| format!("{WORKSHOP_URL}{w}"));
    let supports_this = if m.supported_versions.is_empty() {
        Value::Null
    } else {
        Value::Bool(m.supported_versions.iter().any(|v| v == game_version))
    };
    let modified = if m.folder.is_dir() {
        iso_from_timestamp(folder_mtime(&m.folder))
    } else {
        None
    };
    let needed_by: Vec<Value> = order
        .dependents([pid])
        .into_iter()
        .map(|d| {
            json!({
                "name": order.mods[&d].name,
                "packageId": order.spelling.get(&d).cloned().unwrap_or(d),
            })
        })
        .collect();

    let mut obj = Map::new();
    obj.insert("name".into(), json!(m.name));
    obj.insert(
        "packageId".into(),
        json!(order.spelling.get(pid).map(String::as_str).unwrap_or(pid)),
    );
    obj.insert("workshopId".into(), json!(m.workshop_id));
    obj.insert("workshopUrl".into(), json!(workshop_url));
    obj.insert("supportedVersions".into(), json!(m.supported_versions));
    obj.insert("supportsThisVersion".into(), supports_this);
    obj.insert("folder".into(), json!(m.folder.to_string_lossy()));
    obj.insert("modified".into(), json!(modified));
    obj.insert("neededBy".into(), Value::Array(needed_by));
    obj
}

pub fn trial_record(trial: &Trial) -> Value {
    json!({
        "number": trial.number,
        "label": trial.label,
        "mods": trial.mod_count(),
        "outcome": trial.outcome,
        "seconds": trial.duration,
        "mapReadySeconds": trial.map_ready,
        "logResets": trial.log_resets,
        "gameTicks": trial.ticks,
        "notLoaded": trial.not_loaded,
        "closedWindows": trial.closed,
        "suspectPackageIds": trial.suspect_package_ids,
        "excerpt": if trial.excerpt.is_empty() { Value::Null } else { json!(trial.excerpt) },
        "log": trial.log,
        "modList": trial.mods,
    })
}

pub struct ReportParams<'a> {
    pub status: &'a str,
    pub run_dir: &'a Path,
    pub game: &'a Game,
    pub config_path: &'a Path,
    pub order: &'a LoadOrder,
    pub criterion: Option<&'a Criterion>,
    pub trials: &'a [Trial],
    pub searched: usize,
    pub causes: &'a [HashSet<String>],
    pub base_fails: bool,
    pub flaky: &'a [Value],
    pub changed: Option<&'a [String]>,
    pub changed_since: Option<&'a str>,
    pub suspects: &'a [String],
    pub order_fixes: &'a [OrderFix],
    pub errors: &'a [ErrorGroup],
    pub crash_is_fail: bool,
    pub settle: Option<f64>,
    pub save: Option<&'a str>,
    pub warnings: &'a [String],
}

pub fn build(p: &ReportParams<'_>) -> Value {
    let causes: Vec<Vec<String>> = p
        .causes
        .iter()
        .map(|group| {
            p.order
                .order
                .iter()
                .filter(|pid| group.contains(*pid))
                .cloned()
                .collect()
        })
        .collect();
    let ordered: Vec<String> = causes.iter().flatten().cloned().collect();
    let ordered_set: HashSet<&str> = ordered.iter().map(String::as_str).collect();
    let mut removed: Vec<String> = p
        .order
        .order
        .iter()
        .filter(|pid| ordered_set.contains(pid.as_str()))
        .cloned()
        .collect();
    removed.extend(p.order.dependents(&ordered));

    let fixed_path = if !ordered.is_empty() {
        let path = p.run_dir.join("ModsConfig.fixed.xml");
        let _ = fs::write(&path, p.order.fixed_config(&removed));
        Some(path)
    } else {
        None
    };

    let unresolved_count = p.trials.iter().filter(|t| t.outcome == UNRESOLVED).count();
    let crashed_twice = p
        .trials
        .iter()
        .filter(|t| t.outcome == CRASH && t.label == CRASHED_AGAIN)
        .count();

    let mut notes: Vec<String> = Vec::new();
    if causes.len() > 1 {
        notes.push(format!(
            "there are {} separate causes; the error only goes away when every one is removed",
            causes.len()
        ));
    }
    if causes.len() == 1 && ordered.len() > 1 {
        notes.push(
            "the error needs all of these mods loaded together; removing any one of them avoids it"
                .to_string(),
        );
    }
    if causes.len() > 1 {
        for (idx, group) in causes.iter().enumerate() {
            if group.len() > 1 {
                notes.push(format!(
                    "cause {} needs all of its mods loaded together; removing any one of them avoids that cause",
                    idx + 1
                ));
            }
        }
    }
    if p.base_fails && !causes.is_empty() {
        notes.push(
            "with these removed, the error still happens with only the kept mods loaded (Core, DLCs, --keep and what they need)"
                .to_string(),
        );
    }
    let hunting = p.status != CHECK_PASSED && p.status != CHECK_FAILED;
    if hunting && crashed_twice > 0 && !p.crash_is_fail {
        notes.push(format!(
            "{} crashed twice in a row and counted as not showing the error; crashes only count as the error with --crash-is-fail",
            count_word(crashed_twice, "trial")
        ));
    }
    if hunting && unresolved_count > 0 {
        notes.push(format!(
            "{} gave no answer; the reason is under each in the list below",
            count_word(unresolved_count, "trial")
        ));
    }
    if p.status == CHECK_PASSED && !p.errors.is_empty() {
        notes.push(format!(
            "it still logged {}, listed below; `rimbisect bisect --pick N` finds the mods behind error N",
            count_word(p.errors.len(), "distinct error")
        ));
    }
    let capped: Vec<String> = p
        .trials
        .iter()
        .filter(|t| t.log_resets > 0)
        .map(|t| t.number.to_string())
        .collect();
    if !capped.is_empty() {
        notes.push(format!(
            "RimWorld's 10,000 message limit was hit in trial{} {}; the probe switched logging back on, but anything logged while it was off is missing",
            if capped.len() > 1 { "s" } else { "" },
            capped.join(", ")
        ));
    }
    if let Some(settle) = p.settle.filter(|&s| s > 0.0) {
        let slow: Vec<String> = p
            .trials
            .iter()
            .filter(|t| {
                t.outcome == PASS
                    && t.ticks
                        .map(|tk| (tk as f64) < settle * 30.0)
                        .unwrap_or(false)
            })
            .map(|t| t.number.to_string())
            .collect();
        if !slow.is_empty() {
            notes.push(format!(
                "the game ran slowly in trial{} {} and got through less than half of --settle in game time; an error that takes a while to show could have been missed there",
                if slow.len() > 1 { "s" } else { "" },
                slow.join(", ")
            ));
        }
    }
    let closed_trials: Vec<String> = p
        .trials
        .iter()
        .filter(|t| !t.closed.is_empty())
        .map(|t| t.number.to_string())
        .collect();
    if !closed_trials.is_empty() {
        let windows: BTreeSet<&str> = p
            .trials
            .iter()
            .flat_map(|t| t.closed.iter())
            .map(|w| w.rsplit('.').next().unwrap_or(w.as_str()))
            .collect();
        let win_list: Vec<&str> = windows.into_iter().collect();
        notes.push(format!(
            "the probe closed windows that paused the game in trial{} {}: {}",
            if closed_trials.len() > 1 { "s" } else { "" },
            closed_trials.join(", "),
            win_list.join(", ")
        ));
    }
    if !p.order_fixes.is_empty() {
        notes.push(
            "a load-order fix was found below; reordering avoids the error without removing those mods"
                .to_string(),
        );
    }
    if !p.flaky.is_empty() {
        notes.push(
            "some mod lists gave different results on repeat runs; the result may be unreliable"
                .to_string(),
        );
    }

    let short_ver = p.game.short_version();
    let short_ver_ref = short_ver.as_str();
    let culprits: Vec<Value> = causes
        .iter()
        .enumerate()
        .flat_map(|(idx, group)| {
            let cause_num = idx + 1;
            group.iter().map(move |pid| {
                let mut desc = describe_mod(p.order, pid, short_ver_ref);
                desc.insert("cause".into(), json!(cause_num));
                Value::Object(desc)
            })
        })
        .collect();

    let order_fixes_json: Vec<Value> = p
        .order_fixes
        .iter()
        .map(|fix| {
            let rules: Vec<Value> = fix
                .rules
                .iter()
                .map(|(m, a)| {
                    json!({
                        "mod": p.order.spelling.get(m).unwrap_or(m),
                        "loadAfter": p.order.spelling.get(a).unwrap_or(a),
                    })
                })
                .collect();
            json!({
                "failingOrder": p.order.written(&fix.failing_order),
                "passingOrder": p.order.written(&fix.passing_order),
                "rules": rules,
                "conflicts": fix.conflicts,
                "xml": fix.xml,
                "trials": fix.trials,
            })
        })
        .collect();

    let changed_mods_val = match p.changed.filter(|c| !c.is_empty()) {
        Some(ch) => json!(p.order.written(ch)),
        None => Value::Null,
    };
    let changed_since_val = match p.changed.filter(|c| !c.is_empty()) {
        Some(_) => json!(p.changed_since),
        None => Value::Null,
    };
    let total_secs = round1(p.trials.iter().map(|t| t.duration).sum::<f64>());

    json!({
        "tool": format!("rimbisect {VERSION}"),
        "status": p.status,
        "summary": summary_for(p.status),
        "run": p.run_dir.to_string_lossy(),
        "game": {
            "folder": p.game.root.to_string_lossy(),
            "version": p.game.version,
            "shortVersion": short_ver,
        },
        "modsConfig": p.config_path.to_string_lossy(),
        "activeMods": p.order.order.len(),
        "searchedMods": p.searched,
        "save": p.save,
        "criterion": p.criterion.map(Criterion::describe),
        "changedMods": changed_mods_val,
        "changedSince": changed_since_val,
        "suspects": p.order.written(p.suspects),
        "orderFixes": order_fixes_json,
        "culprits": culprits,
        "fixedModsConfig": fixed_path.as_ref().map(|fp| fp.to_string_lossy().into_owned()),
        "removedFromFixed": p.order.written(&removed),
        "notes": notes,
        "trials": p.trials.iter().map(trial_record).collect::<Vec<_>>(),
        "totalSeconds": total_secs,
        "flaky": p.flaky,
        "errorsLogged": p.errors.iter().map(|g| json!({
            "count": g.count,
            "headline": g.headline(),
            "signature": g.signature,
        })).collect::<Vec<_>>(),
        "warnings": p.warnings,
    })
}

fn fmt_duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let minutes = total / 60;
    let secs = total % 60;
    let hours = minutes / 60;
    let mins = minutes % 60;
    if hours > 0 {
        format!("{hours}h{mins:02}m{secs:02}s")
    } else {
        format!("{mins}m{secs:02}s")
    }
}

pub fn render_text(report: &Value) -> String {
    let s = |v: &Value, k: &str| -> String {
        v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
    };
    let mut out = vec![
        format!("{}   {}", s(report, "tool"), s(report, "summary")),
        String::new(),
    ];
    let game = &report["game"];
    out.push(format!(
        "game        {} ({})",
        s(game, "folder"),
        s(game, "version")
    ));
    let searched_n = report["searchedMods"].as_u64().unwrap_or(0);
    let searched = if searched_n > 0 {
        format!(", {searched_n} searched")
    } else {
        String::new()
    };
    out.push(format!(
        "mod list    {} ({} active{})",
        s(report, "modsConfig"),
        report["activeMods"].as_u64().unwrap_or(0),
        searched
    ));
    if let Some(crit) = report.get("criterion").and_then(Value::as_object) {
        let kind = crit.get("kind").and_then(Value::as_str).unwrap_or("");
        let what = match kind {
            "signature" => crit
                .get("example")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .or_else(|| crit.get("value").and_then(Value::as_str))
                .unwrap_or("")
                .to_string(),
            "regex" => format!(
                "log matches /{}/",
                crit.get("value").and_then(Value::as_str).unwrap_or("")
            ),
            "text" => format!(
                "log contains \"{}\"",
                crit.get("value").and_then(Value::as_str).unwrap_or("")
            ),
            "slower_than" => {
                let val = crit.get("value").map(|v| v.to_string()).unwrap_or_default();
                format!("map not ready within {val}s")
            }
            "crash" => "the game crashes".to_string(),
            _ => String::new(),
        };
        let first_line = what.lines().next().unwrap_or("");
        out.push(format!("error       {first_line}"));
    }
    if let Some(save) = report.get("save").and_then(Value::as_str) {
        out.push(format!("save        {save}"));
    }
    if let Some(Value::Array(changed)) = report.get("changedMods") {
        if !changed.is_empty() {
            out.push(format!(
                "changed     {} {}",
                count_word(changed.len(), "mod"),
                s(report, "changedSince")
            ));
        }
    }
    out.push(format!("run folder  {}", s(report, "run")));

    let culprits = report["culprits"].as_array().cloned().unwrap_or_default();
    let distinct_causes: HashSet<u64> = culprits
        .iter()
        .filter_map(|c| c.get("cause").and_then(Value::as_u64))
        .collect();
    let several = distinct_causes.len() > 1;
    let short_ver = s(game, "shortVersion");
    for culprit in &culprits {
        let cause = if several {
            format!("CAUSE {}  ", culprit["cause"].as_u64().unwrap_or(1))
        } else {
            String::new()
        };
        out.push(String::new());
        out.push(format!(
            "{cause}CULPRIT  {}  ({})",
            s(culprit, "name"),
            s(culprit, "packageId")
        ));
        let ws = culprit
            .get("workshopUrl")
            .and_then(Value::as_str)
            .unwrap_or("-");
        out.push(format!("  workshop     {ws}"));
        if culprit.get("supportsThisVersion") == Some(&Value::Bool(false)) {
            let vers: Vec<&str> = culprit["supportedVersions"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            out.push(format!(
                "  versions     made for {}, not {short_ver}",
                vers.join(", ")
            ));
        }
        out.push(format!("  folder       {}", s(culprit, "folder")));
        let modified = culprit
            .get("modified")
            .and_then(Value::as_str)
            .unwrap_or("-");
        out.push(format!("  modified     {modified}"));
        if let Some(needed) = culprit.get("neededBy").and_then(Value::as_array) {
            if !needed.is_empty() {
                let names: Vec<&str> = needed
                    .iter()
                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                    .collect();
                out.push(format!(
                    "  needed by    {}: {}",
                    count_word(needed.len(), "active mod"),
                    names.join(", ")
                ));
            }
        }
    }

    if let Some(fixed) = report.get("fixedModsConfig").and_then(Value::as_str) {
        let removed_len = report["removedFromFixed"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0);
        out.push(String::new());
        out.push(format!(
            "Your mod list without {}:",
            count_word(removed_len, "mod")
        ));
        out.push(format!("  {fixed}"));
    }

    if let Some(fixes) = report.get("orderFixes").and_then(Value::as_array) {
        for fix in fixes {
            let failing: Vec<&str> = fix["failingOrder"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let passing: Vec<&str> = fix["passingOrder"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            out.push(String::new());
            out.push(
                "LOAD ORDER FIX  (reordering avoids the error without removing mods)".to_string(),
            );
            out.push(format!("  failing order: {}", failing.join(" -> ")));
            out.push(format!("  passing order: {}", passing.join(" -> ")));
            for line in s(fix, "xml").lines() {
                out.push(format!("  {line}"));
            }
            if let Some(conflicts) = fix.get("conflicts").and_then(Value::as_array) {
                for conflict in conflicts.iter().filter_map(Value::as_str) {
                    out.push(format!(
                        "  note: conflicts with existing About.xml rule: {conflict}"
                    ));
                }
            }
        }
    }

    if let Some(notes) = report.get("notes").and_then(Value::as_array) {
        for note in notes {
            if let Some(text) = note.as_str() {
                out.push(format!("note: {text}"));
            }
        }
    }

    let trials = report["trials"].as_array().cloned().unwrap_or_default();
    let total_secs = report["totalSeconds"].as_f64().unwrap_or(0.0);
    out.push(String::new());
    out.push(format!(
        "TRIALS  {}, {} total",
        count_word(trials.len(), "run"),
        fmt_duration(total_secs)
    ));
    out.push(String::new());
    out.push("   #  label                    mods  outcome        time".to_string());

    let mut shown: HashSet<String> = HashSet::new();
    for t in &trials {
        let num = t["number"].as_u64().unwrap_or(0);
        let label = s(t, "label");
        let mods_n = t["mods"].as_u64().unwrap_or(0);
        let outcome = s(t, "outcome");
        let secs = t["seconds"].as_f64().unwrap_or(0.0);
        out.push(format!(
            "{num:>4}  {label:<22} {mods_n:>6}  {outcome:<10} {secs:>7.1}s"
        ));
        if let Some(excerpt) = t.get("excerpt").and_then(Value::as_str) {
            if !excerpt.is_empty()
                && matches!(outcome.as_str(), FAIL | CRASH | UNRESOLVED)
                && shown.insert(excerpt.to_string())
            {
                let lines: Vec<&str> = excerpt.lines().collect();
                let picked: Vec<&str> = if outcome == CRASH && lines.len() > 6 {
                    let mut v = vec![lines[0]];
                    v.extend_from_slice(&lines[lines.len() - 5..]);
                    v
                } else {
                    lines.into_iter().take(6).collect()
                };
                for line in picked {
                    out.push(format!("          | {}", clip_width(line, 150)));
                }
            }
        }
    }

    if let Some(flaky) = report.get("flaky").and_then(Value::as_array) {
        if !flaky.is_empty() {
            out.push(String::new());
            out.push("FLAKY".to_string());
            for f in flaky {
                let mods_n = f["mods"].as_u64().unwrap_or(0);
                let nums = f["trials"].as_array().cloned().unwrap_or_default();
                let outs = f["outcomes"].as_array().cloned().unwrap_or_default();
                let pairs: Vec<String> = nums
                    .iter()
                    .zip(outs.iter())
                    .map(|(n, o)| {
                        format!("#{} {}", n.as_u64().unwrap_or(0), o.as_str().unwrap_or(""))
                    })
                    .collect();
                out.push(format!("  {mods_n} mods: {}", pairs.join(", ")));
            }
        }
    }

    if let Some(errors) = report.get("errorsLogged").and_then(Value::as_array) {
        if !errors.is_empty() {
            out.push(String::new());
            out.push(format!("ERRORS LOGGED  {} distinct", errors.len()));
            for (idx, e) in errors.iter().take(15).enumerate() {
                let count = e["count"].as_u64().unwrap_or(0);
                let headline = s(e, "headline");
                out.push(format!(
                    "  {:>4}. {:>5}x  {}",
                    idx + 1,
                    count,
                    clip_width(&headline, 150)
                ));
            }
            if errors.len() > 15 {
                out.push(format!(
                    "         ... {} more in report.json",
                    errors.len() - 15
                ));
            }
        }
    }

    if let Some(warnings) = report.get("warnings").and_then(Value::as_array) {
        if !warnings.is_empty() {
            out.push(String::new());
            out.push(format!("WARNINGS  {}", warnings.len()));
            for w in warnings {
                if let Some(text) = w.as_str() {
                    out.push(format!("  - {text}"));
                }
            }
        }
    }

    out.join("\n") + "\n"
}

fn count_word(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("{n} {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

fn clip_width(line: &str, width: usize) -> String {
    if line.chars().count() <= width {
        line.to_string()
    } else {
        let prefix: String = line.chars().take(width.saturating_sub(3)).collect();
        format!("{prefix}...")
    }
}

pub fn write_report(report: &Value, run_dir: &Path) -> String {
    let text = render_text(report);
    if let Ok(json_str) = serde_json::to_string_pretty(report) {
        let _ = fs::write(run_dir.join("report.json"), json_str);
    }
    let _ = fs::write(run_dir.join("report.txt"), &text);
    text
}
