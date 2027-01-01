use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::json;
use tempfile::tempdir;

use rimbisect::about::{parse_about, Dependency, Mod};
use rimbisect::errors::RunError;
use rimbisect::install::{
    default_config_dir, default_player_log, find_exe, find_game, library_with_app, parse_vdf, Game,
};
use rimbisect::modlist::{
    apply_load_after, debug_load_order, format_load_after_xml, read_mods_config, scan_mods,
    LoadOrder, ModsConfig, CORE, PROBE_ID,
};
use rimbisect::report::{self, ReportParams};
use rimbisect::search::{load_priors, rank_suspects, Search};
use rimbisect::signature::{group_errors, normalize, signature_of, Criterion, ErrorGroup};
use rimbisect::trial::{
    strip_log_line, Launcher, Tail, Trial, CRASH, DONE_LINE, FAIL, PASS, UNRESOLVED,
};

const ERROR: &str =
    "Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)";

fn default_criterion() -> Criterion {
    Criterion {
        signature: Some(signature_of(ERROR)),
        ..Criterion::default()
    }
}

fn write_about(dir: &Path, folder: &str, xml: &str, published: Option<&str>) -> PathBuf {
    let about = dir.join(folder).join("About");
    fs::create_dir_all(&about).unwrap();
    fs::write(about.join("About.xml"), xml).unwrap();
    if let Some(p) = published {
        fs::write(about.join("PublishedFileId.txt"), p).unwrap();
    }
    about.join("About.xml")
}

fn write_mod(folder: &Path, package_id: &str, deps: &[&str]) {
    let about = folder.join("About");
    fs::create_dir_all(&about).unwrap();
    let dep_xml: String = deps
        .iter()
        .map(|d| format!("<li><packageId>{d}</packageId></li>"))
        .collect();
    fs::write(
        about.join("About.xml"),
        format!(
            "<ModMetaData><name>Mod {package_id}</name><packageId>{package_id}</packageId>\
             <modDependencies>{dep_xml}</modDependencies></ModMetaData>"
        ),
    )
    .unwrap();
}

fn make_order(n: usize, deps: &[(&str, &[&str])]) -> LoadOrder {
    let dep_map: HashMap<&str, &[&str]> = deps.iter().copied().collect();
    let mut mods = HashMap::new();
    mods.insert(
        CORE.to_string(),
        Mod {
            package_id: CORE.to_string(),
            name: "Core".to_string(),
            folder: PathBuf::from("Data/Core"),
            workshop_id: None,
            official: true,
            dependencies: Vec::new(),
            load_after: Vec::new(),
            load_before: Vec::new(),
            incompatible_with: Vec::new(),
            supported_versions: Vec::new(),
            problem: None,
        },
    );
    let mut active = vec![CORE.to_string()];
    for i in 0..n {
        let pid = format!("m{i:02}");
        let mod_deps = dep_map
            .get(pid.as_str())
            .copied()
            .unwrap_or(&[])
            .iter()
            .map(|spec| {
                let mut parts = spec.split('|');
                let primary = parts.next().unwrap().to_string();
                let alts: Vec<String> = parts.map(String::from).collect();
                Dependency {
                    package_id: primary,
                    alternatives: alts,
                    name: None,
                }
            })
            .collect();
        mods.insert(
            pid.clone(),
            Mod {
                package_id: pid.clone(),
                name: format!("Mod {pid}"),
                folder: PathBuf::from("Mods").join(&pid),
                workshop_id: None,
                official: false,
                dependencies: mod_deps,
                load_after: Vec::new(),
                load_before: Vec::new(),
                incompatible_with: Vec::new(),
                supported_versions: Vec::new(),
                problem: None,
            },
        );
        active.push(pid);
    }
    let config = ModsConfig {
        version: "1.6.4871 rev590".to_string(),
        active,
        known_expansions: Vec::new(),
    };
    let mut warnings = Vec::new();
    LoadOrder::build(config, mods, &mut warnings).unwrap()
}

#[derive(Clone, Copy)]
enum SimResult {
    Pass,
    Fail,
    Crash,
    Unresolved,
}

struct FakeGame<'a, F: FnMut(&HashSet<String>) -> SimResult> {
    order: Option<&'a LoadOrder>,
    rule: F,
    runs: Vec<Vec<String>>,
    trials: Vec<Trial>,
    numbered: usize,
    not_loaded: Option<HashSet<String>>,
}

impl<'a, F: FnMut(&HashSet<String>) -> SimResult> FakeGame<'a, F> {
    fn new(order: Option<&'a LoadOrder>, rule: F) -> Self {
        Self {
            order,
            rule,
            runs: Vec::new(),
            trials: Vec::new(),
            numbered: 0,
            not_loaded: None,
        }
    }
}

impl<F: FnMut(&HashSet<String>) -> SimResult> Launcher for FakeGame<'_, F> {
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
        self.not_loaded.as_ref()
    }
    fn set_not_loaded_at_first(&mut self, set: Option<HashSet<String>>) {
        self.not_loaded = set;
    }
    fn run(
        &mut self,
        mods: Vec<String>,
        label: &str,
        criterion: Option<&Criterion>,
    ) -> Result<Trial, RunError> {
        assert_eq!(mods.last().map(String::as_str), Some(PROBE_ID));
        let loaded: HashSet<String> = mods.iter().cloned().collect();
        if let Some(order) = self.order {
            for pid in &mods[..mods.len() - 1] {
                for dep in &order.mods[pid].dependencies {
                    let ok = loaded.contains(&dep.package_id)
                        || dep.alternatives.iter().any(|a| loaded.contains(a));
                    assert!(ok, "{pid} loaded without {}", dep.package_id);
                }
            }
            let positions: Vec<usize> = mods[..mods.len() - 1]
                .iter()
                .map(|pid| order.order.iter().position(|x| x == pid).unwrap())
                .collect();
            let mut sorted = positions.clone();
            sorted.sort_unstable();
            assert_eq!(
                positions, sorted,
                "trial lists must keep the player's order"
            );
        }
        self.runs.push(mods.clone());
        let hit = (self.rule)(&loaded);
        let errors = match hit {
            SimResult::Fail | SimResult::Crash => vec![(ERROR.to_string(), 1)],
            SimResult::Pass | SimResult::Unresolved => Vec::new(),
        };
        let failed = criterion
            .map(|c| errors.iter().any(|(t, _)| c.error_matches(t)))
            .unwrap_or(false);
        let outcome = match hit {
            SimResult::Crash => CRASH,
            SimResult::Unresolved => UNRESOLVED,
            SimResult::Fail if failed => FAIL,
            _ => PASS,
        };
        self.numbered += 1;
        let mut trial = Trial::new(self.numbered, label, mods);
        trial.outcome = outcome.to_string();
        trial.duration = 1.0;
        trial.errors = errors;
        self.trials.push(trial.clone());
        Ok(trial)
    }
}

#[test]
fn about_parsing_edge_cases() {
    let dir = tempdir().unwrap();
    let path = write_about(
        dir.path(),
        "1234567890",
        "<ModMetaData>
          <name>Some Mod</name><packageId>Author.SomeMod</packageId>
          <supportedVersions><li>1.5</li><li>1.6</li></supportedVersions>
          <modDependencies><li><packageId>brrainz.Harmony</packageId><displayName>Harmony</displayName></li></modDependencies>
          <loadAfter><li>Ludeon.RimWorld</li></loadAfter>
          <forceLoadBefore><li>Other.Mod</li></forceLoadBefore>
        </ModMetaData>",
        None,
    );
    let m = parse_about(&path, "1.6", None, false).unwrap();
    assert_eq!(m.package_id, "author.somemod");
    assert_eq!(m.name, "Some Mod");
    assert_eq!(m.dependencies[0].package_id, "brrainz.harmony");
    assert_eq!(m.dependencies[0].name.as_deref(), Some("Harmony"));
    assert_eq!(m.load_after, vec!["ludeon.rimworld"]);
    assert_eq!(m.load_before, vec!["other.mod"]);
    assert_eq!(m.supported_versions, vec!["1.5", "1.6"]);
    assert_eq!(m.workshop_id.as_deref(), Some("1234567890"));

    // Versioned list replaces base list
    let vpath = write_about(
        dir.path(),
        "ver",
        "<ModMetaData><packageId>a.b</packageId>
          <modDependencies><li><packageId>old.dep</packageId></li></modDependencies>
          <modDependenciesByVersion><v1.6><li><packageId>new.dep</packageId></li></v1.6></modDependenciesByVersion>
          <loadAfter><li>x.y</li></loadAfter>
          <loadAfterByVersion><v1.5><li>only.for.fifteen</li></v1.5></loadAfterByVersion>
        </ModMetaData>",
        None,
    );
    let m16 = parse_about(&vpath, "1.6", None, false).unwrap();
    assert_eq!(m16.dependencies[0].package_id, "new.dep");
    assert_eq!(m16.load_after, vec!["x.y"]);
    let m15 = parse_about(&vpath, "1.5", None, false).unwrap();
    assert_eq!(m15.dependencies[0].package_id, "old.dep");

    // Broken XML & missing packageId & missing About.xml
    let broken = write_about(
        dir.path(),
        "Guns Mod",
        "<ModMetaData><name>Guns & Roses</name><packageId>g.r</packageId></ModMetaData>",
        None,
    );
    let mb = parse_about(&broken, "1.6", None, false).unwrap();
    assert_eq!(
        (mb.package_id.as_str(), mb.name.as_str()),
        ("anonymous189.gunshmod", "Guns Mod")
    );
    assert!(mb.problem.as_deref().unwrap().contains("could not be read"));

    let nopid = write_about(
        dir.path(),
        "Old",
        "<ModMetaData><name>Old Mod</name><author>Bob</author><description>Adds things.</description></ModMetaData>",
        None,
    );
    let mn = parse_about(&nopid, "1.6", None, false).unwrap();
    assert_eq!(
        (mn.package_id.as_str(), mn.name.as_str()),
        ("bob104.oldhmod", "Old Mod")
    );
    assert!(mn.problem.as_deref().unwrap().contains("no packageId"));

    fs::create_dir_all(dir.path().join("Loose").join("About")).unwrap();
    let loose = parse_about(
        &dir.path().join("Loose").join("About").join("About.xml"),
        "1.6",
        None,
        false,
    )
    .unwrap();
    assert_eq!(loose.package_id, "anonymous189.loose");

    // Encoding edge cases (cp1252, UTF-16 BOM, UTF-8 BOM with UTF-16 XML decl)
    let enc_path = write_about(dir.path(), "Enc", "", None);
    let mut cp1252 = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><ModMetaData><name>Caf".to_vec();
    cp1252.push(0xE9);
    cp1252.extend_from_slice(b"</name><packageId>bob.cafe</packageId></ModMetaData>");
    fs::write(&enc_path, &cp1252).unwrap();
    assert_eq!(
        parse_about(&enc_path, "1.6", None, false)
            .unwrap()
            .package_id,
        "bob.cafe"
    );

    let wide_str = "<?xml version=\"1.0\" encoding=\"utf-16\"?><ModMetaData><packageId>bob.wide</packageId></ModMetaData>";
    let mut utf16 = vec![0xFFu8, 0xFE];
    for u in wide_str.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    fs::write(&enc_path, &utf16).unwrap();
    assert_eq!(
        parse_about(&enc_path, "1.6", None, false)
            .unwrap()
            .package_id,
        "bob.wide"
    );

    fs::write(
        &enc_path,
        b"\xef\xbb\xbf<?xml version=\"1.0\" encoding=\"utf-16\"?><ModMetaData><packageId>bob.bom</packageId></ModMetaData>",
    )
    .unwrap();
    assert_eq!(
        parse_about(&enc_path, "1.6", None, false)
            .unwrap()
            .package_id,
        "bob.bom"
    );

    // Case-insensitive tags and PublishedFileId
    let case_p = write_about(
        dir.path(),
        "My Mod",
        "<ModMetaData><PackageId>Bob.Case</PackageId><ModDependencies><li><packageID>bob.lib</packageID></li></ModDependencies></ModMetaData>",
        Some("987654321\n"),
    );
    let mc = parse_about(&case_p, "1.6", None, false).unwrap();
    assert_eq!(mc.package_id, "bob.case");
    assert!(mc.problem.is_none());
    assert_eq!(mc.dependencies[0].package_id, "bob.lib");
    assert_eq!(mc.workshop_id.as_deref(), Some("987654321"));
}

#[test]
fn install_and_vdf_detection() {
    let dir = tempdir().unwrap();
    assert_eq!(find_exe(dir.path()), None);
    fs::write(dir.path().join("RimWorld.exe"), "").unwrap();
    assert_eq!(find_exe(dir.path()), Some("RimWorld.exe"));
    fs::write(dir.path().join("Version.txt"), "1.7.4976 rev1043").unwrap();
    let g17 = find_game(Some(dir.path())).unwrap();
    assert!(g17.waylith());
    assert_eq!(g17.short_version(), "1.7");

    fs::write(dir.path().join("RimWorldWin64.exe"), "").unwrap();
    assert_eq!(find_exe(dir.path()), Some("RimWorldWin64.exe"));
    assert!(!Game::new(dir.path().to_path_buf(), "1.6.4871 rev590").waylith());
    assert!(Game::new(dir.path().to_path_buf(), "2.0.0 rev1").waylith());

    let empty = tempdir().unwrap();
    let err = find_game(Some(empty.path())).unwrap_err();
    assert!(err.0.contains("RimWorldWin64.exe") && err.0.contains("RimWorld.exe"));

    let log = default_player_log();
    assert_eq!(log.file_name().unwrap(), "Player.log");
    assert_eq!(log.parent().unwrap().file_name().unwrap(), "Logs");
    assert_eq!(
        log.parent().unwrap().parent().unwrap(),
        default_config_dir().parent().unwrap()
    );

    let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"  "C:\\Program Files (x86)\\Steam"
        "apps" { "228980" "123" }
    }
    "1"
    {
        "path"  "D:\\SteamLibrary"
        "apps" { "294100" "456" }
    }
}
"#;
    let parsed = parse_vdf(vdf);
    assert_eq!(
        parsed["libraryfolders"].as_map().unwrap()["1"]
            .as_map()
            .unwrap()["path"]
            .as_str(),
        Some(r"D:\SteamLibrary")
    );
    let escaped = parse_vdf(r#""k" "a\\\"b\\c""#);
    assert_eq!(escaped["k"].as_str(), Some("a\\\"b\\c"));
    let libs = library_with_app(vdf, "294100");
    assert_eq!(
        libs,
        vec![
            PathBuf::from(r"D:\SteamLibrary"),
            PathBuf::from(r"C:\Program Files (x86)\Steam")
        ]
    );
}

#[test]
fn modlist_scan_closure_and_errors() {
    let dir = tempdir().unwrap();
    let root = dir
        .path()
        .join("Steam Library")
        .join("steamapps")
        .join("common")
        .join("RimWorld");
    write_mod(&root.join("Data").join("Core"), "Ludeon.RimWorld", &[]);
    write_mod(
        &root.join("Data").join("Biotech"),
        "Ludeon.RimWorld.Biotech",
        &[],
    );
    write_mod(&root.join("Mods").join("Local Copy"), "Author.Shared", &[]);
    write_mod(&root.join("Mods").join("Second Copy"), "author.shared", &[]);
    fs::create_dir_all(root.join("Mods").join("No About").join("About")).unwrap();
    write_mod(
        &root.join("Mods").join("Needs Lib"),
        "author.needslib",
        &["author.lib"],
    );
    write_mod(
        &root.join("Mods").join("rimbisect-probe"),
        "rimbisect.probe",
        &[],
    );
    let ws = dir
        .path()
        .join("Steam Library")
        .join("steamapps")
        .join("workshop")
        .join("content")
        .join("294100");
    write_mod(&ws.join("1111111111"), "author.shared", &[]);
    write_mod(&ws.join("2222222222"), "author.lib", &[]);
    write_mod(&ws.join("3333333333"), "author.lib", &[]);

    let game = Game::new(root, "1.6.4871 rev590");
    let mut warnings = Vec::new();
    let mods = scan_mods(&game, &mut warnings);
    assert_eq!(
        mods["author.shared"].folder.file_name().unwrap(),
        "Local Copy"
    );
    assert_eq!(
        mods["author.shared_steam"].workshop_id.as_deref(),
        Some("1111111111")
    );
    assert_eq!(
        mods["author.lib"].workshop_id.as_deref(),
        Some("2222222222")
    );
    assert!(mods[CORE].official);
    assert!(!mods.contains_key(PROBE_ID));
    assert_eq!(
        mods["anonymous189.nohabout"].folder.file_name().unwrap(),
        "No About"
    );

    // Steam fallback when local copy removed
    let cfg_path = dir.path().join("ModsConfig.xml");
    fs::write(
        &cfg_path,
        "<ModsConfigData><version>1.6</version><activeMods><li>Ludeon.RimWorld</li><li>Author.Lib_steam</li></activeMods></ModsConfigData>",
    )
    .unwrap();
    let cfg = read_mods_config(&cfg_path).unwrap();
    let mut w2 = Vec::new();
    let order = LoadOrder::build(cfg, mods, &mut w2).unwrap();
    assert_eq!(order.order, vec![CORE, "author.lib"]);
    assert!(w2.is_empty());
    assert!(!order
        .fixed_config(["author.lib"])
        .contains("Author.Lib_steam"));

    // Closure & dependents & alternatives
    let ord = make_order(
        8,
        &[("m03", &["m01"]), ("m05", &["m03"]), ("m06", &["m01"])],
    );
    let empty = HashSet::new();
    assert_eq!(
        ord.closure(["m05"], &empty),
        ["m05", "m03", "m01"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    assert_eq!(ord.dependents(["m01"]), vec!["m03", "m05", "m06"]);
    assert_eq!(
        ord.trial_list(["m05", CORE], &empty),
        vec![CORE, "m01", "m03", "m05", PROBE_ID]
    );

    let alt = make_order(4, &[("m03", &["m00|m01"])]);
    assert_eq!(
        alt.closure(["m03"], &empty),
        ["m03", "m00", "m01"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    assert!(alt.dependents(["m00"]).is_empty());
    assert_eq!(alt.dependents(["m00", "m01"]), vec!["m03"]);
}

#[test]
fn signatures_harmony_and_waylith_fixtures() {
    let line = "Exception ticking Pawn_123 (at 0x1F3A) in 'Some Map' id 6f1c2a3b-0c1d-4e5f-8a9b-0c1d2e3f4a5b hash deadbeef01 after 2.5 s";
    assert_eq!(
        normalize(line),
        "Exception ticking Pawn_<N> (at <HEX>) in <Q> id <GUID> hash <HEX> after <N> s"
    );
    assert_eq!(
        normalize("Can't find Pawn's bed 'Bed_12'"),
        "Can't find Pawn's bed <Q>"
    );

    let head = "Exception ticking Pawn: System.NullReferenceException: Object reference not set\n";
    let plain = format!("{head}  at Verse.Pawn.Tick () [0x0001c] in <c5b2f7a8>:0");
    let wrapped = format!(
        "{head}  at (wrapper dynamic-method) Verse.Pawn.Verse.Pawn.Tick_Patch1(Verse.Pawn)"
    );
    let monomod = format!("{head}  at (wrapper dynamic-method) MonoMod.Utils.DynamicMethodDefinition.Verse.Pawn.Tick_Patch3(Verse.Pawn)");
    let dmd = format!(
        "{head}  at Verse.Pawn.DMD<DMD<Tick_Patch2>?-1201524736::Tick_Patch2> (Verse.Pawn )"
    );
    assert_eq!(signature_of(&plain), signature_of(&wrapped));
    assert_eq!(signature_of(&plain), signature_of(&monomod));
    assert_eq!(signature_of(&plain), signature_of(&dmd));
    assert!(signature_of(&plain).ends_with("| Pawn.Tick"));

    // Duplicate stacktrace reference joining
    let orig = "Ironhead threw exception in WorkGiver HaulCorpses: System.NullReferenceException: Object reference\n[Ref 58FDB5E6]\n  at Verse.AI.PathGrid.Cost (Verse.IntVec3 loc)\n";
    let dup = "Ironhead threw exception in WorkGiver HaulGeneral: System.NullReferenceException: Object reference\n[Ref 58FDB5E6] Duplicate stacktrace, see ref for original";
    let grouped = group_errors(&[(orig.to_string(), 1), (dup.to_string(), 3)]);
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].count, 4);

    // Real 1.7 Waylith fixtures
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");
    let clean_raw = fs::read_to_string(fixtures.join("player17-clean.log")).unwrap();
    let clean_stripped: Vec<String> = clean_raw.lines().map(strip_log_line).collect();
    assert!(!clean_raw.lines().any(|l| l == DONE_LINE));
    let mr_idx = clean_stripped
        .iter()
        .position(|l| l == "RIMBISECT_MAP_READY")
        .unwrap();
    let done_idx = clean_stripped.iter().position(|l| l == DONE_LINE).unwrap();
    assert!(mr_idx < done_idx);

    let err_raw = fs::read_to_string(fixtures.join("player17-erroring.log")).unwrap();
    let err_stripped: Vec<String> = err_raw.lines().map(strip_log_line).collect();
    let xml_line = err_stripped
        .iter()
        .find(|l| l.starts_with("XML error:"))
        .unwrap();
    assert!(xml_line.contains("<rimbisectNoSuchField>1</rimbisectNoSuchField>"));
    assert!(err_stripped.iter().any(|l| l == DONE_LINE));

    let regex_crit = Criterion {
        pattern: Some(Regex::new("NoSuchField").unwrap()),
        ..Criterion::default()
    };
    assert!(regex_crit.line_matches(xml_line));

    // Waylith 1.7 engine and Verse.Log wrapper frames are skipped in signatures
    let waylith_err = "\
Lib.Harmony could not be initialized: System.PlatformNotSupportedException: CoreCLR 10
    at Brutal.Logging.LogCategory.Error(String message) [0x0]
    at Verse.Log.Error(String text) [0x1C]
    at Microsoft.Extensions.Logging.Logger.Log(String text) [0x0]
    at Waylith.Graphics.GraphicsDevice.CreateInstance() [0x0]
    at HarmonyMod.Main..cctor() [0x1BC]";
    assert_eq!(
        signature_of(waylith_err),
        "System.PlatformNotSupportedException | Main..cctor"
    );
    let ctor_err = "Bad mod: System.NullReferenceException: boom\n    at XmlExtensions.XmlMod..ctor(ModContentPack content)";
    assert_eq!(
        signature_of(ctor_err),
        "System.NullReferenceException | XmlMod..ctor"
    );
}

#[test]
fn search_algorithms_and_prior_guidance() {
    let crit = default_criterion();
    let keep: HashSet<String> = [CORE.to_string()].into_iter().collect();

    // Single culprit m33 in <= 7 trials
    let order = make_order(64, &[("m10", &["m05"])]);
    let cands: Vec<String> = order.order[1..].to_vec();
    let mut game = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m33") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search = Search::new(&order, &mut game, &crit, keep.clone(), 1, false, |_| {});
    search.record(&cands, true);
    assert_eq!(
        search.locate(&cands, None, None).unwrap(),
        ["m33".to_string()].into_iter().collect()
    );
    assert!(game.runs.len() <= 7);

    // Pair m12 + m40 in <= 20 trials
    let mut game_pair = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m12") && mods.contains("m40") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search_pair = Search::new(
        &order,
        &mut game_pair,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_pair.record(&cands, true);
    let found_pair = search_pair.locate(&cands, None, None).unwrap();
    assert_eq!(
        found_pair,
        ["m12", "m40"].into_iter().map(String::from).collect()
    );
    assert!(game_pair.runs.len() <= 20);

    // Three-way interaction
    let mut game_trio = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m03") && mods.contains("m30") && mods.contains("m60") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search_trio = Search::new(
        &order,
        &mut game_trio,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_trio.record(&cands, true);
    assert_eq!(
        search_trio.locate(&cands, None, None).unwrap(),
        ["m03", "m30", "m60"]
            .into_iter()
            .map(String::from)
            .collect()
    );

    // Dependency blamed (m05) rather than dependent (m10), even when m10 is top suspect
    let mut game_dep = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m05") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search_dep = Search::new(&order, &mut game_dep, &crit, keep.clone(), 1, false, |_| {});
    search_dep.record(&cands, true);
    let top_s = vec!["m10".to_string()];
    assert_eq!(
        search_dep.locate(&cands, None, Some(&top_s)).unwrap(),
        ["m05".to_string()].into_iter().collect()
    );

    // Harmony suspect rank 1 drastically reduces trials
    let mut game_guided = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m33") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search_guided = Search::new(
        &order,
        &mut game_guided,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_guided.record(&cands, true);
    let susp = vec!["m33".to_string(), "m10".to_string(), "m20".to_string()];
    assert_eq!(
        search_guided.locate(&cands, None, Some(&susp)).unwrap(),
        ["m33".to_string()].into_iter().collect()
    );
    assert!(game_guided.runs.len() <= 2);

    // Non-repeating baseline stops early as Inconclusive
    let mut game_flaky = FakeGame::new(Some(&order), |_| SimResult::Pass);
    let mut search_flaky = Search::new(
        &order,
        &mut game_flaky,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_flaky.record(&cands, true);
    let err = search_flaky.locate_all(&cands, None, None).unwrap_err();
    match err {
        RunError::Inconclusive(inc) => {
            assert!(inc.message.contains("did not show again"));
            assert!(inc.advice.contains("--repeats"));
        }
        other => panic!("expected Inconclusive, got {other:?}"),
    }
    assert!(game_flaky.runs.len() <= 15);

    // Double UNRESOLVED stops as Inconclusive
    let mut game_unres = FakeGame::new(Some(&order), |mods| {
        if mods.len() < 40 {
            SimResult::Unresolved
        } else if mods.contains("m33") {
            SimResult::Fail
        } else {
            SimResult::Pass
        }
    });
    let mut search_unres = Search::new(
        &order,
        &mut game_unres,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_unres.record(&cands, true);
    match search_unres.locate_all(&cands, None, None).unwrap_err() {
        RunError::Inconclusive(inc) => assert!(inc.message.contains("gave no answer twice")),
        other => panic!("expected Inconclusive, got {other:?}"),
    }

    // Repeating crash does not count as pass; base_fails detected cleanly
    let mut game_crash = FakeGame::new(Some(&order), |mods| {
        if mods.contains("m20") && !mods.contains("m40") {
            SimResult::Crash
        } else {
            SimResult::Fail
        }
    });
    let mut search_crash = Search::new(
        &order,
        &mut game_crash,
        &crit,
        keep.clone(),
        1,
        false,
        |_| {},
    );
    search_crash.record(&cands, true);
    let crash_causes = search_crash.locate_all(&cands, None, None).unwrap();
    assert!(crash_causes.is_empty() && search_crash.base_fails);
    assert!(game_crash.runs.len() <= 20);

    // Priors ranking tiers
    let dir = tempdir().unwrap();
    let pfile = dir.path().join("priors.json");
    fs::write(
        &pfile,
        serde_json::to_string(&json!({
            "schema_version": 1,
            "producer": "rimpatch",
            "def_owners": {"Widget_12": ["m02"]},
            "def_patchers": {"Widget_12": ["m03"]},
            "finding_counts": {"m04": 3},
            "duplicate_defs": [{"def_type": "ThingDef", "def_name": "Dup", "owners": ["m05"]}],
            "suspect_package_ids": ["m04", "m05"],
        }))
        .unwrap(),
    )
    .unwrap();
    let priors = load_priors(&pfile).unwrap();
    let ranked = rank_suspects(
        &["m01", "m02", "m03_steam", "m04", "m05"].map(String::from),
        &["m01".to_string()],
        Some(&priors),
        &[ERROR.to_string()],
    );
    assert_eq!(ranked, vec!["m01", "m03_steam", "m02", "m04", "m05"]);
}

#[test]
fn topological_load_order_ddmin() {
    let order = make_order(6, &[]);
    let keep: HashSet<String> = [CORE.to_string()].into_iter().collect();
    let empty = HashSet::new();

    // 3-mod reduces to 1 minimal rule
    let subset3: HashSet<String> = ["m01", "m02", "m03"]
        .into_iter()
        .map(String::from)
        .collect();
    let fix3 = debug_load_order(
        &order,
        &subset3,
        |mods| -> Result<bool, ()> {
            let p1 = mods.iter().position(|x| x == "m01").unwrap();
            let p3 = mods.iter().position(|x| x == "m03").unwrap();
            Ok(p1 < p3)
        },
        &keep,
        &empty,
        4,
    )
    .unwrap()
    .unwrap();
    assert_eq!(fix3.rules, vec![("m01".to_string(), "m03".to_string())]);
    let applied = apply_load_after(&fix3.failing_order, &fix3.rules).unwrap();
    assert!(applied.iter().position(|x| x == "m03") < applied.iter().position(|x| x == "m01"));

    // 4-mod emits 2 minimal rules
    let subset4: HashSet<String> = ["m01", "m02", "m03", "m04"]
        .into_iter()
        .map(String::from)
        .collect();
    let fix4 = debug_load_order(
        &order,
        &subset4,
        |mods| -> Result<bool, ()> {
            let p1 = mods.iter().position(|x| x == "m01").unwrap();
            let p2 = mods.iter().position(|x| x == "m02").unwrap();
            let p3 = mods.iter().position(|x| x == "m03").unwrap();
            let p4 = mods.iter().position(|x| x == "m04").unwrap();
            Ok(p1 < p2 || p3 < p4)
        },
        &keep,
        &empty,
        4,
    )
    .unwrap()
    .unwrap();
    let rules_set: HashSet<(String, String)> = fix4.rules.into_iter().collect();
    assert_eq!(
        rules_set,
        [("m01", "m02"), ("m03", "m04")]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    );

    // Hard dep prevents swap
    let dep_order = make_order(6, &[("m02", &["m01"])]);
    let subset2: HashSet<String> = ["m01", "m02"].into_iter().map(String::from).collect();
    let none_fix = debug_load_order(
        &dep_order,
        &subset2,
        |mods| -> Result<bool, ()> {
            Ok(mods.iter().position(|x| x == "m01") < mods.iter().position(|x| x == "m02"))
        },
        &keep,
        &empty,
        4,
    )
    .unwrap();
    assert!(none_fix.is_none());

    // Cycle detection & XML formatting
    assert!(apply_load_after(
        &["a".to_string(), "b".to_string()],
        &[
            ("a".to_string(), "b".to_string()),
            ("b".to_string(), "a".to_string())
        ]
    )
    .is_none());
    let sp: HashMap<String, String> = [("a", "Author.A"), ("b", "Author.B")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    assert!(
        format_load_after_xml(&[("a".to_string(), "b".to_string())], Some(&sp))
            .contains("<li>Author.B</li>")
    );

    // Detect conflicting About.xml loadBefore/loadAfter rules
    let mut conflict_order = make_order(4, &[]);
    conflict_order
        .mods
        .get_mut("m01")
        .unwrap()
        .load_before
        .push("m03".to_string());
    conflict_order
        .mods
        .get_mut("m03")
        .unwrap()
        .load_after
        .push("m01".to_string());
    let conflict_fix = debug_load_order(
        &conflict_order,
        &subset3,
        |mods| -> Result<bool, ()> {
            let p1 = mods.iter().position(|x| x == "m01").unwrap();
            let p3 = mods.iter().position(|x| x == "m03").unwrap();
            Ok(p1 < p3)
        },
        &keep,
        &empty,
        4,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        conflict_fix.conflicts,
        vec![
            "m01 declares <loadBefore>m03</loadBefore>".to_string(),
            "m03 declares <loadAfter>m01</loadAfter>".to_string(),
        ]
    );
}

#[test]
fn report_notes_and_tail_rewrite() {
    let dir = tempdir().unwrap();
    let mut order = make_order(4, &[]);
    order.mods.get_mut("m01").unwrap().workshop_id = Some("2009463077".to_string());
    order.mods.get_mut("m01").unwrap().supported_versions =
        vec!["1.4".to_string(), "1.5".to_string()];

    let mut t1 = Trial::new(1, "baseline", vec![]);
    t1.outcome = PASS.to_string();
    t1.log_resets = 1;
    t1.ticks = Some(1200);
    t1.closed = vec!["Mod.Dialog_Welcome".to_string()];

    let mut t2 = Trial::new(2, "bisect", vec![]);
    t2.outcome = PASS.to_string();
    t2.ticks = Some(90);

    let causes = vec![["m01".to_string()].into_iter().collect()];
    let order_fixes = vec![rimbisect::modlist::OrderFix {
        failing_order: vec!["m01".to_string(), "m03".to_string()],
        passing_order: vec!["m03".to_string(), "m01".to_string()],
        rules: vec![("m01".to_string(), "m03".to_string())],
        conflicts: vec!["m01 declares <loadBefore>m03</loadBefore>".to_string()],
        xml: "<!-- About/About.xml for m01 -->\n<loadAfter>\n  <li>m03</li>\n</loadAfter>"
            .to_string(),
        trials: 1,
    }];
    let data = report::build(&ReportParams {
        status: report::FOUND,
        run_dir: dir.path(),
        game: &Game::new(PathBuf::from("RimWorld"), "1.6.4871 rev590"),
        config_path: Path::new("ModsConfig.xml"),
        order: &order,
        criterion: None,
        trials: &[t1, t2],
        searched: 4,
        causes: &causes,
        base_fails: true,
        flaky: &[],
        changed: None,
        changed_since: None,
        suspects: &[],
        order_fixes: &order_fixes,
        errors: &[ErrorGroup {
            signature: "sig".to_string(),
            example: "Could not find X".to_string(),
            count: 3,
        }],
        crash_is_fail: false,
        settle: Some(20.0),
        save: None,
        warnings: &[],
    });
    let notes: Vec<&str> = data["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(notes
        .iter()
        .any(|n| n.contains("message limit was hit in trial 1")));
    assert!(notes.iter().any(|n| n.contains("ran slowly in trial 2")));
    assert!(notes.iter().any(|n| n.contains("Dialog_Welcome")));
    assert!(notes
        .iter()
        .any(|n| n.contains("load-order fix was found below")));
    assert!(notes
        .iter()
        .any(|n| n.contains("still happens with only the kept mods loaded")));
    let txt = report::render_text(&data);
    assert!(txt.contains("https://steamcommunity.com/sharedfiles/filedetails/?id=2009463077"));
    assert!(txt.contains("made for 1.4, 1.5, not 1.6"));
    assert!(txt.contains(
        "conflicts with existing About.xml rule: m01 declares <loadBefore>m03</loadBefore>"
    ));
    assert_eq!(
        data["orderFixes"][0]["conflicts"][0],
        "m01 declares <loadBefore>m03</loadBefore>"
    );

    // Tail rewrite and shrink handling
    let log_file = dir.path().join("Player.log");
    fs::write(&log_file, "old one\nold two\n").unwrap();
    let mut tail = Tail::new(log_file.clone(), true);
    assert!(tail.lines(false).is_empty());
    fs::write(&log_file, "new one\nnew two\nnew three\n").unwrap();
    assert_eq!(tail.lines(false), vec!["new one", "new two", "new three"]);
    fs::write(&log_file, "shrunk\n").unwrap();
    assert_eq!(tail.lines(false), vec!["shrunk"]);
}

#[test]
fn prefs_preserves_attributes_and_strict_xml_rejects_extra_root() {
    let dir = tempdir().unwrap();
    let prefs = dir.path().join("Prefs.xml");
    fs::write(
        &prefs,
        "<PrefsData><preferredNames IsNull=\"True\" /><uiScale IsNull=\"True\" /><langFolderName>English</langFolderName></PrefsData>",
    )
    .unwrap();
    rimbisect::trial::patch_prefs(&prefs, &[]).unwrap();
    let out = fs::read_to_string(&prefs).unwrap();
    assert!(out.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"));
    assert!(out.contains("<preferredNames IsNull=\"True\"/>"));
    assert!(out.contains("<uiScale>1</uiScale>"));
    assert!(!out.contains("<uiScale IsNull"));
    assert!(out.contains("<langFolderName>English</langFolderName>"));

    assert!(rimbisect::xml::parse_xml("<a/><b/>", false).is_err());
    assert!(rimbisect::report::iso_from_timestamp(f64::NAN).is_none());
    assert!(rimbisect::report::iso_from_timestamp(-5.0).is_none());
}

#[test]
fn journal_replays_drops_corrupt_tail_and_checks_staleness() {
    use rimbisect::resume::{self, Journal};

    let dir = tempdir().unwrap();
    let run_dir = dir.path().join("run1");
    fs::create_dir_all(&run_dir).unwrap();
    let order = make_order(4, &[]);
    let game = Game::new(dir.path().to_path_buf(), "1.6.4871 rev590");
    resume::start(
        &run_dir,
        json!({"timeout": 20, "repeats": 1}),
        &game,
        Path::new("ModsConfig.xml"),
        &order,
        None,
        None,
    )
    .unwrap();

    let mut t1 = Trial::new(
        1,
        "baseline",
        vec![CORE.to_string(), "m00".to_string(), PROBE_ID.to_string()],
    );
    t1.outcome = FAIL.to_string();
    let mut t2 = Trial::new(
        2,
        "bisect",
        vec![CORE.to_string(), "m01".to_string(), PROBE_ID.to_string()],
    );
    t2.outcome = UNRESOLVED.to_string();

    // Write valid t1, trailing UNRESOLVED t2, and a truncated UTF-8 tail line.
    let mut raw = serde_json::to_string(&t1).unwrap();
    raw.push('\n');
    raw.push_str(&serde_json::to_string(&t2).unwrap());
    raw.push('\n');
    raw.push_str("{\"number\": 3, \"label\": \"cut off");
    fs::write(run_dir.join(resume::TRIALS_FILE), raw).unwrap();

    let mut fake = FakeGame::new(None, |_| SimResult::Pass);
    let mut logs = Vec::new();
    {
        let mut journal = Journal::new(&mut fake, run_dir.clone(), |m| logs.push(m.to_string()));
        // Replay t1 without calling fake
        let r1 = journal.run(t1.mods.clone(), "baseline", None).unwrap();
        assert_eq!(r1.number, 1);
        assert_eq!(r1.outcome, FAIL);
        // Divergent mod list invokes fake and appends trial #2
        let r2 = journal
            .run(
                vec![CORE.to_string(), "m02".to_string(), PROBE_ID.to_string()],
                "bisect",
                None,
            )
            .unwrap();
        assert_eq!(r2.number, 2);
    }
    assert!(logs
        .iter()
        .any(|l| l.contains("1 trials of this run are recorded")));
    assert_eq!(
        resume::read_trials(&run_dir.join(resume::TRIALS_FILE)).len(),
        2
    );

    // Check stale detection on version, game, and mod list changes
    let mut state = resume::load(&run_dir).unwrap();
    let mut warnings = Vec::new();
    assert!(resume::check_unchanged(&state, &game, &order, &mut warnings, |_| {}).is_ok());

    state["game"] = json!("1.7.0");
    assert!(resume::check_unchanged(&state, &game, &order, &mut warnings, |_| {}).is_err());

    let mut state_v = resume::load(&run_dir).unwrap();
    state_v["version"] = json!("0.1.0");
    assert!(resume::check_unchanged(&state_v, &game, &order, &mut warnings, |_| {}).is_err());
}

#[test]
fn log_cap_diagnostics_offline_errors_and_run_cleanup() {
    use rimbisect::resume::{clean_runs, list_runs};
    use rimbisect::signature::{parse_player_log_errors, suggested_match_text};
    use rimbisect::trial::copy_log_capped;

    let dir = tempdir().unwrap();

    // 1. copy_log_capped preserves head + tail with truncation marker
    let big = dir.path().join("big.log");
    let capped = dir.path().join("capped.log");
    let content = format!("{}{}{}", "A".repeat(100), "M".repeat(200), "Z".repeat(100));
    fs::write(&big, &content).unwrap();
    copy_log_capped(&big, &capped, 100).unwrap();
    let out = fs::read_to_string(&capped).unwrap();
    assert!(out.starts_with(&"A".repeat(50)));
    assert!(out.contains("truncated 300 bytes"));
    assert!(out.ends_with(&"Z".repeat(50)));

    // Small file copies unchanged
    let small = dir.path().join("small.log");
    let small_copy = dir.path().join("small-copy.log");
    fs::write(&small, "hello").unwrap();
    copy_log_capped(&small, &small_copy, 100).unwrap();
    assert_eq!(fs::read_to_string(&small_copy).unwrap(), "hello");

    // 2. parse_player_log_errors works on the real 1.7 Waylith fixture and 1.6 Unity lines
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");
    let err_raw = fs::read_to_string(fixtures.join("player17-erroring.log")).unwrap();
    let parsed_17 = parse_player_log_errors(&err_raw);
    let grouped_17 = group_errors(&parsed_17);
    assert!(!grouped_17.is_empty());
    assert!(
        grouped_17
            .iter()
            .any(|g| g.headline().contains("Harmony")
                || g.headline().contains("rimbisectNoSuchField"))
    );

    let unity_log = "Mono path[0] = 'foo'\nXML error: <badField>1</badField> doesn't correspond to any field in type ThingDef\nSystem.NullReferenceException: Object reference not set\n  at MyMod.Foo.Bar ()\n";
    let grouped_16 = group_errors(&parse_player_log_errors(unity_log));
    assert_eq!(grouped_16.len(), 2);
    assert_eq!(
        suggested_match_text("XML error: <badField>1</badField> doesn't correspond"),
        "<badField>1</badField> doesn't correspond"
    );

    // 3. LoadOrder::diagnostics reports outdated supportedVersions and soft load-order inversions
    let mut order = make_order(3, &[]);
    order.mods.get_mut("m00").unwrap().supported_versions = vec!["1.5".to_string()];
    order
        .mods
        .get_mut("m00")
        .unwrap()
        .load_after
        .push("m02".to_string());
    order
        .mods
        .get_mut("m02")
        .unwrap()
        .load_before
        .push("m00".to_string());
    let diags = order.diagnostics("1.7");
    assert!(diags.iter().any(|d| d.contains("supportedVersions 1.5")));
    assert!(diags.iter().any(|d| d.contains("declares loadAfter")));
    assert_eq!(
        diags
            .iter()
            .filter(|d| d.contains("loadAfter") || d.contains("loadBefore"))
            .count(),
        1
    );

    // 4. list_runs and clean_runs keep unfinished runs and newest N finished runs
    let runs_dir = dir.path().join("runs");
    let mk = |name: &str, finished: bool, status: &str| {
        let p = runs_dir.join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("run.json"),
            serde_json::to_string(&json!({
                "started": "2027-01-01T00:00:00",
                "finished": finished,
                "status": status,
                "args": {},
                "mods": {},
                "game": "1.7",
                "changed": null,
                "changedSince": null
            }))
            .unwrap(),
        )
        .unwrap();
        p
    };
    let old_fin = mk("2027-01-01_00-00-01", true, "found");
    let mid_fin = mk("2027-01-01_00-00-02", true, "found");
    let new_fin = mk("2027-01-01_00-00-03", true, "found");
    let active = mk("2027-01-01_00-00-00", false, "unfinished");

    assert_eq!(list_runs(&runs_dir).len(), 4);
    let preview = clean_runs(&runs_dir, 2, true).unwrap();
    assert_eq!(preview.len(), 1);
    assert_eq!(preview[0].name, "2027-01-01_00-00-01");
    assert!(old_fin.exists());

    let deleted = clean_runs(&runs_dir, 2, false).unwrap();
    assert_eq!(deleted.len(), 1);
    assert!(!old_fin.exists());
    assert!(mid_fin.exists());
    assert!(new_fin.exists());
    assert!(active.exists());
}
