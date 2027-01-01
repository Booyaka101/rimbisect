use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};
use tempfile::tempdir;

use rimbisect::install::Game;
use rimbisect::modlist::{ModsConfig, CORE, PROBE_FOLDER, PROBE_ID};
use rimbisect::signature::{signature_of, Criterion};
use rimbisect::trial::{
    prepare_savedata, GameLauncher, Launcher, StopHandle, CRASH, FAIL, PASS, UNRESOLVED,
};

const ERROR: &str =
    "Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)";

const FAKE_RIMWORLD_RS: &str = r#"
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn extract_active_mods(savedata: &str) -> Vec<String> {
    let text = fs::read_to_string(PathBuf::from(savedata).join("Config").join("ModsConfig.xml"))
        .unwrap_or_default();
    let mut mods = Vec::new();
    let mut rest = text.as_str();
    if let Some(pos) = rest.find("<activeMods>") {
        rest = &rest[pos + "<activeMods>".len()..];
    }
    if let Some(end) = rest.find("</activeMods>") {
        rest = &rest[..end];
    }
    while let Some(s) = rest.find("<li>") {
        rest = &rest[s + 4..];
        if let Some(e) = rest.find("</li>") {
            mods.push(rest[..e].trim().to_ascii_lowercase());
            rest = &rest[e + 5..];
        } else {
            break;
        }
    }
    mods
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit(events: &mut fs::File, kind: &str, text: Option<&str>, suspects: &[&str]) {
    let mut line = format!("{{\"event\":{}", json_escape(kind));
    if let Some(t) = text {
        line.push_str(&format!(",\"text\":{}", json_escape(t)));
    }
    if !suspects.is_empty() {
        line.push_str(",\"suspect_package_ids\":[");
        for (i, s) in suspects.iter().enumerate() {
            if i > 0 { line.push(','); }
            line.push_str(&json_escape(s));
        }
        line.push(']');
    }
    line.push_str("}\n");
    let _ = events.write_all(line.as_bytes());
    let _ = events.flush();
}

fn say(log: &mut fs::File, waylith: bool, line: &str) {
    if waylith {
        let level = if line.starts_with("XML error") || line.starts_with("Crash") { "ERROR" } else { " INFO" };
        let _ = writeln!(log, "2026-10-13 12:00:00.000 {} [Verse] {}", level, line);
    } else {
        let _ = writeln!(log, "{}", line);
    }
    let _ = log.flush();
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut log_file = None;
    let mut savedata = String::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "-logFile" && i + 1 < args.len() {
            log_file = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(rest) = args[i].strip_prefix("-savedatafolder=") {
            savedata = rest.to_string();
        }
        i += 1;
    }
    let waylith = log_file.is_none();
    let log_path = log_file.unwrap_or_else(|| env::var("FAKE_PLAYER_LOG").unwrap());
    let mut log = if waylith {
        OpenOptions::new().create(true).write(true).truncate(true).open(&log_path).unwrap()
    } else {
        OpenOptions::new().create(true).append(true).open(&log_path).unwrap()
    };
    let mut events = OpenOptions::new().create(true).append(true).open(env::var("RIMBISECT_EVENTS").unwrap()).unwrap();
    let mods = extract_active_mods(&savedata);
    let mod_set: HashSet<&str> = mods.iter().map(|s| s.as_str()).collect();
    let scenario = env::var("FAKE_SCENARIO").unwrap_or_else(|_| "pass".to_string());

    say(&mut log, waylith, "Mono path[0] = 'fake'");
    let running = env::var("FAKE_RUNNING").ok();
    emit(&mut events, "started", Some(&running.unwrap_or_else(|| mods.join("\n"))), &[]);

    match scenario.as_str() {
        "pass" => {
            emit(&mut events, "error", Some("Some unrelated error"), &[]);
            emit(&mut events, "log_reset", None, &[]);
            emit(&mut events, "map_ready", None, &[]);
            say(&mut log, waylith, "RIMBISECT_MAP_READY");
            emit(&mut events, "closed", Some("HugsLib.News.Dialog_UpdateFeatures"), &[]);
            emit(&mut events, "done", Some("1200"), &[]);
            say(&mut log, waylith, "RIMBISECT_DONE");
        }
        "harmony_blame" => {
            emit(&mut events, "error", Some("Unrelated startup warning"), &["author.unrelated"]);
            emit(
                &mut events,
                "error",
                Some("Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)"),
                &["Author.Culprit", "author.secondary"],
            );
            thread::sleep(Duration::from_secs(30));
        }
        "logline" => {
            say(&mut log, waylith, "XML error: <rimbisectNoSuchField>1</rimbisectNoSuchField> doesn't correspond to any field");
            thread::sleep(Duration::from_secs(30));
        }
        "exit" => {
            say(&mut log, waylith, "Crash!!!");
            say(&mut log, waylith, "=================================================================");
            say(&mut log, waylith, "\tManaged Stacktrace:");
            std::process::exit(1);
        }
        "gave_up" => {
            emit(&mut events, "error", Some("Exception from asynchronous event: boom\n  at Some.Frame ()"), &[]);
            emit(&mut events, "gave_up", Some("Error generating map: boom"), &[]);
            thread::sleep(Duration::from_secs(30));
        }
        "fallback" => {
            say(&mut log, waylith, "Caught exception while loading play data but there are active mods other than Core.");
            thread::sleep(Duration::from_secs(30));
        }
        "hang" => {
            thread::sleep(Duration::from_secs(30));
        }
        "bisect_m04_m08_order" => {
            let p4 = mods.iter().position(|m| m == "m04");
            let p8 = mods.iter().position(|m| m == "m08");
            if let (Some(a), Some(b)) = (p4, p8) {
                if a < b {
                    emit(
                        &mut events,
                        "error",
                        Some("Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)"),
                        &["m04", "m08"],
                    );
                }
            }
            emit(&mut events, "map_ready", None, &[]);
            emit(&mut events, "done", Some("1200"), &[]);
            say(&mut log, waylith, "RIMBISECT_DONE");
        }
        "bisect_m05" => {
            if mod_set.contains("m05") {
                emit(
                    &mut events,
                    "error",
                    Some("Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)"),
                    &[],
                );
            }
            emit(&mut events, "map_ready", None, &[]);
            emit(&mut events, "done", Some("1200"), &[]);
            say(&mut log, waylith, "RIMBISECT_DONE");
        }
        _ => {
            emit(&mut events, "map_ready", None, &[]);
            emit(&mut events, "done", Some("1200"), &[]);
            say(&mut log, waylith, "RIMBISECT_DONE");
        }
    }
}
"#;

fn fake_rimworld_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("rimbisect-test-fake-game");
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("fake_rimworld.rs");
        let bin = dir.join(if cfg!(windows) {
            "fake_rimworld_test.exe"
        } else {
            "fake_rimworld_test"
        });
        fs::write(&src, FAKE_RIMWORLD_RS).unwrap();
        let status = Command::new("rustc")
            .args([src.to_str().unwrap(), "-o", bin.to_str().unwrap()])
            .status()
            .expect("rustc must be available during cargo test");
        assert!(status.success(), "failed to compile fake_rimworld helper");
        bin
    })
}

fn copy_fake_exe(dest: &Path) {
    fs::copy(fake_rimworld_bin(), dest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(dest).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dest, perms).unwrap();
    }
}

fn write_mod(folder: &Path, pid: &str) {
    let about = folder.join("About");
    fs::create_dir_all(&about).unwrap();
    fs::write(
        about.join("About.xml"),
        format!("<ModMetaData><name>Mod {pid}</name><packageId>{pid}</packageId></ModMetaData>"),
    )
    .unwrap();
}

fn game_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[test]
fn launcher_handles_pass_harmony_crash_gave_up_fallback_and_timeout() {
    let _guard = game_test_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempdir().unwrap();
    let root = dir.path().join("RimWorld");
    fs::create_dir_all(&root).unwrap();
    let exe = root.join("RimWorldWin64.exe");
    copy_fake_exe(&exe);

    let real_cfg = dir.path().join("Config");
    fs::create_dir_all(&real_cfg).unwrap();
    fs::write(real_cfg.join("ModsConfig.xml"), "original").unwrap();
    fs::write(
        real_cfg.join("Prefs.xml"),
        "<PrefsData><runInBackground>False</runInBackground></PrefsData>",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("HugsLib")).unwrap();
    fs::write(dir.path().join("HugsLib").join("ModSettings.xml"), "hugs").unwrap();

    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();

    let crit = Criterion {
        signature: Some(signature_of(ERROR)),
        ..Criterion::default()
    };

    let make_launcher = |timeout: f64| {
        GameLauncher::new(
            Game::new(root.clone(), "1.6.4871 rev590"),
            ModsConfig {
                version: "1.5".to_string(),
                active: Vec::new(),
                known_expansions: Vec::new(),
            },
            run_dir.clone(),
            real_cfg.clone(),
            1.0,
            timeout,
            Duration::from_millis(40),
            None,
            StopHandle::default(),
        )
    };

    let mods = vec![
        CORE.to_string(),
        "author.culprit".to_string(),
        PROBE_ID.to_string(),
    ];

    // Pass scenario + isolated savedata verification
    std::env::set_var("FAKE_SCENARIO", "pass");
    let mut l = make_launcher(20.0);
    let t_pass = l.run(mods.clone(), "pass", Some(&crit)).unwrap();
    assert_eq!(t_pass.outcome, PASS);
    assert_eq!(t_pass.log_resets, 1);
    assert_eq!(t_pass.ticks, Some(1200));
    assert_eq!(t_pass.closed, vec!["HugsLib.News.Dialog_UpdateFeatures"]);
    assert_eq!(
        fs::read_to_string(real_cfg.join("ModsConfig.xml")).unwrap(),
        "original"
    );
    assert!(
        fs::read_to_string(l.savedata.join("Config").join("Prefs.xml"))
            .unwrap()
            .contains("<runInBackground>True</runInBackground>")
    );
    assert_eq!(
        fs::read_to_string(l.savedata.join("HugsLib").join("ModSettings.xml")).unwrap(),
        "hugs"
    );

    // Harmony blame filtering
    std::env::set_var("FAKE_SCENARIO", "harmony_blame");
    let t_harm = l.run(mods.clone(), "harmony", Some(&crit)).unwrap();
    assert_eq!(t_harm.outcome, FAIL);
    assert_eq!(
        t_harm.suspect_package_ids,
        vec!["author.culprit", "author.secondary"]
    );
    assert_eq!(
        t_harm.suspects_for(Some(&crit)),
        vec!["author.culprit", "author.secondary"]
    );

    // Early exit -> CRASH
    std::env::set_var("FAKE_SCENARIO", "exit");
    let t_exit = l.run(mods.clone(), "exit", Some(&crit)).unwrap();
    assert_eq!(t_exit.outcome, CRASH);
    assert!(t_exit.excerpt.contains("the game exited early with code 1"));

    // Gave up -> CRASH
    std::env::set_var("FAKE_SCENARIO", "gave_up");
    let t_gu = l.run(mods.clone(), "gave_up", Some(&crit)).unwrap();
    assert_eq!(t_gu.outcome, CRASH);
    assert!(t_gu.excerpt.contains("Error generating map: boom"));

    // Fallback -> CRASH
    std::env::set_var("FAKE_SCENARIO", "fallback");
    let t_fb = l.run(mods.clone(), "fallback", Some(&crit)).unwrap();
    assert_eq!(t_fb.outcome, CRASH);
    assert!(t_fb.excerpt.contains("fell back to Core alone"));

    // Logline regex match
    std::env::set_var("FAKE_SCENARIO", "logline");
    let log_crit = Criterion {
        pattern: Some(Regex::new("rimbisectNoSuchField").unwrap()),
        ..Criterion::default()
    };
    let t_ll = l.run(mods.clone(), "logline", Some(&log_crit)).unwrap();
    assert_eq!(t_ll.outcome, FAIL);
    assert!(t_ll.excerpt.contains("XML error"));

    // Timeout -> UNRESOLVED
    std::env::set_var("FAKE_SCENARIO", "hang");
    let mut l_short = make_launcher(0.5);
    let t_to = l_short.run(mods, "hang", Some(&crit)).unwrap();
    assert_eq!(t_to.outcome, UNRESOLVED);
    assert!(t_to.excerpt.contains("no result after 0.5s"));

    // Refreshing savedata removes stale files written by previous trial
    fs::write(l.savedata.join("Config").join("Mod_Stale.xml"), "stale").unwrap();
    prepare_savedata(&real_cfg, &l.savedata, None).unwrap();
    assert!(!l.savedata.join("Config").join("Mod_Stale.xml").exists());
}

#[test]
fn cli_end_to_end_bisect_priors_check_order_and_probe_cleanup() {
    let _guard = game_test_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempdir().unwrap();
    let root = dir.path().join("RimWorld");
    fs::create_dir_all(&root).unwrap();
    copy_fake_exe(&root.join("RimWorldWin64.exe"));
    fs::write(root.join("Version.txt"), "1.6.4871 rev590\n").unwrap();
    write_mod(&root.join("Data").join("Core"), "Ludeon.RimWorld");
    for i in 0..10 {
        write_mod(
            &root.join("Mods").join(format!("m{i:02}")),
            &format!("m{i:02}"),
        );
    }

    let profile = dir.path().join("Profile");
    let cfg_dir = profile
        .join("AppData")
        .join("LocalLow")
        .join("Ludeon Studios")
        .join("RimWorld by Ludeon Studios")
        .join("Config");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(cfg_dir.join("Prefs.xml"), "<PrefsData />").unwrap();
    let mut items = String::from("<li>Ludeon.RimWorld</li>");
    for i in 0..10 {
        items.push_str(&format!("<li>m{i:02}</li>"));
    }
    let cfg_path = cfg_dir.join("ModsConfig.xml");
    fs::write(
        &cfg_path,
        format!("<ModsConfigData><version>1.6</version><activeMods>{items}</activeMods><knownExpansions /></ModsConfigData>"),
    )
    .unwrap();

    let priors_path = dir.path().join("priors.json");
    fs::write(
        &priors_path,
        serde_json::to_string(&json!({
            "schema_version": 1,
            "producer": "rimpatch",
            "def_patchers": {"Widget_12": ["m04", "m08"]},
            "suspect_package_ids": ["m04", "m08"]
        }))
        .unwrap(),
    )
    .unwrap();

    let work = dir.path().join("work");
    let bin = env!("CARGO_BIN_EXE_rimbisect");

    // 1. --version
    let ver_out = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver_out.status.success());
    assert!(String::from_utf8_lossy(&ver_out.stdout).starts_with("rimbisect "));

    // 2. mods --json
    let mods_out = Command::new(bin)
        .args([
            "mods",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(mods_out.status.success());
    let mods_json: Value = serde_json::from_slice(&mods_out.stdout).unwrap();
    assert_eq!(mods_json["mods"].as_array().unwrap().len(), 11);

    // 3. bisect with --priors and --check-order
    let out = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            work.to_str().unwrap(),
            "--match",
            "cross-reference",
            "--priors",
            priors_path.to_str().unwrap(),
            "--check-order",
            "--json",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .env("FAKE_SCENARIO", "bisect_m04_m08_order")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bisect failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["status"], "found");
    let culprits: Vec<&str> = rep["culprits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["packageId"].as_str().unwrap())
        .collect();
    assert_eq!(culprits, vec!["m04", "m08"]);
    assert_eq!(rep["orderFixes"].as_array().unwrap().len(), 1);
    assert_eq!(rep["orderFixes"][0]["rules"][0]["mod"], "m04");
    assert_eq!(rep["orderFixes"][0]["rules"][0]["loadAfter"], "m08");
    // Probe cleaned up after session
    assert!(!root.join("Mods").join(PROBE_FOLDER).exists());

    // 4. Resume flow: bisect without --pick stops with exit 2 after baseline; resume --pick 1 replays trial 1
    let work_resume = dir.path().join("work-resume");
    let first = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            work_resume.to_str().unwrap(),
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .env("FAKE_SCENARIO", "bisect_m05")
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&first.stderr).contains("--pick N"));

    let resumed = Command::new(bin)
        .args([
            "resume",
            "--workdir",
            work_resume.to_str().unwrap(),
            "--pick",
            "1",
            "--json",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .env("FAKE_SCENARIO", "bisect_m05")
        .output()
        .unwrap();
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(String::from_utf8_lossy(&resumed.stderr).contains("1 trials of this run are recorded"));
    let rep2: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(rep2["status"], "found");
    assert_eq!(rep2["culprits"][0]["packageId"], "m05");

    // Resuming an already-finished run fails cleanly with exit 2
    let again = Command::new(bin)
        .args(["resume", "--workdir", work_resume.to_str().unwrap()])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&again.stderr).contains("no unfinished run"));

    // 5. --suspects prioritizes nominated mods ahead of binary halving
    let work_suspects = dir.path().join("work-suspects");
    let susp_out = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            work_suspects.to_str().unwrap(),
            "--match-text",
            "Widget_12",
            "--suspects",
            "m05,Ludeon.RimWorld",
            "--json",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .env("FAKE_SCENARIO", "bisect_m05")
        .output()
        .unwrap();
    assert!(
        susp_out.status.success(),
        "suspects bisect failed: {}",
        String::from_utf8_lossy(&susp_out.stderr)
    );
    let susp_rep: Value = serde_json::from_slice(&susp_out.stdout).unwrap();
    assert_eq!(susp_rep["status"], "found");
    assert_eq!(susp_rep["culprits"][0]["packageId"], "m05");
    let susp_trials = susp_rep["trials"].as_array().unwrap();
    assert_eq!(susp_trials[1]["label"], "top suspect");
    assert!(susp_trials.len() <= 4);
    assert!(susp_rep["warnings"].as_array().unwrap().iter().any(|w| w
        .as_str()
        .unwrap_or("")
        .contains("ignored kept or official")));

    // 6. NOT_REPRODUCED includes logged errors so users can adjust --match/--match-text
    let work_nomatch = dir.path().join("work-nomatch");
    let nm_out = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            work_nomatch.to_str().unwrap(),
            "--match-text",
            "does_not_exist_anywhere",
            "--json",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .env("FAKE_SCENARIO", "bisect_m05")
        .output()
        .unwrap();
    assert_eq!(nm_out.status.code(), Some(1));
    let nm_rep: Value = serde_json::from_slice(&nm_out.stdout).unwrap();
    assert_eq!(nm_rep["status"], "not_reproduced");
    assert_eq!(nm_rep["errorsLogged"].as_array().unwrap().len(), 1);

    // 7. Unknown --suspects fails with usage error exit 2
    let bad_susp = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--suspects",
            "author.missing",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .output()
        .unwrap();
    assert_eq!(bad_susp.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_susp.stderr).contains("--suspects author.missing"));

    // 8. Resume validates --timeout strictly on unresolved inconclusive runs
    let inc_dir = work_nomatch.join("runs").join("inconclusive-timeout");
    fs::create_dir_all(&inc_dir).unwrap();
    let mut mod_times = serde_json::Map::new();
    mod_times.insert("ludeon.rimworld".into(), json!(0.0));
    for i in 0..10 {
        mod_times.insert(format!("m{i:02}"), json!(0.0));
    }
    fs::write(
        inc_dir.join("run.json"),
        serde_json::to_string(&json!({
            "started": "2027-01-01T00:00:00",
            "version": env!("CARGO_PKG_VERSION"),
            "args": {
                "game": root.to_string_lossy(),
                "config": cfg_path.to_string_lossy(),
                "json": true,
                "workdir": work_nomatch.to_string_lossy(),
                "match": null,
                "match_text": "Widget_12",
                "slower_than": null,
                "save": null,
                "settle": 20,
                "timeout": 10,
                "pick": null,
                "keep": [],
                "suspects": [],
                "since": null,
                "ignore_last_good": false,
                "repeats": 1,
                "crash_is_fail": false,
                "priors": null,
                "check_order": false
            },
            "game": "1.6.4871 rev590",
            "modsConfig": cfg_path.to_string_lossy(),
            "mods": mod_times,
            "changed": null,
            "changedSince": null,
            "finished": true,
            "status": "inconclusive"
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        inc_dir.join("trials.jsonl"),
        format!(
            "{}\n",
            json!({
                "number": 1,
                "label": "baseline",
                "mods": ["ludeon.rimworld", "m05", "rimbisect.probe"],
                "outcome": "UNRESOLVED",
                "duration": 600.0
            })
        ),
    )
    .unwrap();
    let lower_to = Command::new(bin)
        .args(["resume", inc_dir.to_str().unwrap(), "--timeout", "5"])
        .output()
        .unwrap();
    assert_eq!(lower_to.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&lower_to.stderr).contains("--timeout can only go up"));

    let same_to = Command::new(bin)
        .args(["resume", inc_dir.to_str().unwrap(), "--timeout", "10"])
        .output()
        .unwrap();
    assert_eq!(same_to.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&same_to.stderr).contains("--timeout higher than 10"));

    // 9. bisect --dry-run prints plan without launching RimWorld or creating a run folder
    let work_dry = dir.path().join("work-dry");
    let dry_out = Command::new(bin)
        .args([
            "bisect",
            "--game",
            root.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            work_dry.to_str().unwrap(),
            "--suspects",
            "m05",
            "--match-text",
            "Widget_12",
            "--dry-run",
            "--json",
        ])
        .env("USERPROFILE", &profile)
        .env("HOME", &profile)
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_rep: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_rep["dryRun"], true);
    assert_eq!(dry_rep["searchedMods"], 10);
    assert_eq!(dry_rep["suspects"][0], "m05");
    assert!(!work_dry.join("runs").exists());

    // 10. runs & clean subcommands inspect and prune finished runs cleanly
    let runs_out = Command::new(bin)
        .args([
            "runs",
            "--workdir",
            work_nomatch.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(runs_out.status.success());
    let runs_json: Value = serde_json::from_slice(&runs_out.stdout).unwrap();
    assert_eq!(runs_json.as_array().unwrap().len(), 2);

    let clean_out = Command::new(bin)
        .args([
            "clean",
            "--workdir",
            work_nomatch.to_str().unwrap(),
            "--keep",
            "1",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(clean_out.status.success());
    let clean_json: Value = serde_json::from_slice(&clean_out.stdout).unwrap();
    assert_eq!(clean_json["removed"].as_array().unwrap().len(), 1);

    // 11. errors subcommand inspects the real 1.7 Waylith log offline
    let fixture_log = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("player17-erroring.log");
    let err_out = Command::new(bin)
        .args(["errors", fixture_log.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        err_out.status.success(),
        "errors failed: {}",
        String::from_utf8_lossy(&err_out.stderr)
    );
    let err_json: Value = serde_json::from_slice(&err_out.stdout).unwrap();
    assert!(!err_json["errors"].as_array().unwrap().is_empty());
}

#[test]
fn launcher_stop_handle_and_waylith_quiet_log() {
    let _guard = game_test_lock().lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempdir().unwrap();
    let root = dir.path().join("RimWorld17");
    fs::create_dir_all(&root).unwrap();
    copy_fake_exe(&root.join("RimWorld.exe"));
    let real_cfg = dir.path().join("Config");
    fs::create_dir_all(&real_cfg).unwrap();
    fs::write(real_cfg.join("Prefs.xml"), "<PrefsData />").unwrap();
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();

    // StopHandle::stop() mid-trial produces UNRESOLVED ("stopped"), not CRASH
    std::env::set_var("FAKE_SCENARIO", "hang");
    std::env::set_var("FAKE_PLAYER_LOG", dir.path().join("moved.log"));
    let stop_handle = StopHandle::default();
    let stopper_clone = stop_handle.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        stopper_clone.stop();
    });
    let mut launcher = GameLauncher::new(
        Game::new(root.clone(), "1.6.4871 rev590"),
        ModsConfig {
            version: "1.6".to_string(),
            active: Vec::new(),
            known_expansions: Vec::new(),
        },
        run_dir.clone(),
        real_cfg.clone(),
        1.0,
        20.0,
        Duration::from_millis(40),
        None,
        stop_handle,
    );
    launcher.game.exe_override = Some(root.join("RimWorld.exe"));
    let t = launcher
        .run(vec![CORE.to_string(), PROBE_ID.to_string()], "hang", None)
        .unwrap();
    handle.join().unwrap();
    assert_eq!(t.outcome, UNRESOLVED);
    assert_eq!(t.excerpt, "stopped");

    // Waylith 1.7 log_quiet gives up early when Player.log stays untouched
    let untouched = dir.path().join("Logs").join("Player.log");
    let mut w_launcher = GameLauncher::new(
        Game::new(root, "1.7.4976 rev1043"),
        ModsConfig {
            version: "1.7".to_string(),
            active: Vec::new(),
            known_expansions: Vec::new(),
        },
        run_dir,
        real_cfg,
        1.0,
        20.0,
        Duration::from_millis(40),
        None,
        StopHandle::default(),
    );
    w_launcher.player_log = Some(untouched);
    w_launcher.log_quiet = 0.4;
    let tw = w_launcher
        .run(vec![CORE.to_string(), PROBE_ID.to_string()], "quiet", None)
        .unwrap();
    assert_eq!(tw.outcome, UNRESOLVED);
    assert!(
        tw.excerpt.contains("wrote nothing to") && tw.excerpt.contains("may have moved its log")
    );
    assert!(tw.duration < 10.0);
}
