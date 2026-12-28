//! Trials the search needs for N mods, measured on a synthetic dependency-checked game.
//!
//!     cargo run --release --example simulate -- 400

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rimbisect::about::{Dependency, Mod};
use rimbisect::errors::RunError;
use rimbisect::modlist::{LoadOrder, ModsConfig, CORE, PROBE_ID};
use rimbisect::search::Search;
use rimbisect::signature::{signature_of, Criterion};
use rimbisect::trial::{Launcher, Trial, FAIL, PASS};

const ERROR: &str =
    "Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)";

struct Lcg(u64);
impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
    fn gen_range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
    fn gen_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

struct SimGame {
    culprits: HashSet<String>,
    trials: Vec<Trial>,
    numbered: usize,
    not_loaded: Option<HashSet<String>>,
}

impl Launcher for SimGame {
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
        let loaded: HashSet<&str> = mods.iter().map(String::as_str).collect();
        let hit = self.culprits.iter().all(|c| loaded.contains(c.as_str()));
        let errors = if hit {
            vec![(ERROR.to_string(), 1)]
        } else {
            Vec::new()
        };
        let failed = criterion
            .map(|c| errors.iter().any(|(t, _)| c.error_matches(t)))
            .unwrap_or(false);
        self.numbered += 1;
        let mut trial = Trial::new(self.numbered, label, mods);
        trial.outcome = if failed { FAIL } else { PASS }.to_string();
        trial.duration = 1.0;
        trial.errors = errors;
        self.trials.push(trial.clone());
        Ok(trial)
    }
}

fn make_order(n: usize, deps: &HashMap<String, Vec<String>>) -> LoadOrder {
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
        let mod_deps = deps
            .get(&pid)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|d| Dependency {
                package_id: d,
                alternatives: Vec::new(),
                name: None,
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

fn measure(n: usize, culprits: HashSet<String>, deps: &HashMap<String, Vec<String>>) -> usize {
    let order = make_order(n, deps);
    let mut game = SimGame {
        culprits: culprits.clone(),
        trials: Vec::new(),
        numbered: 0,
        not_loaded: None,
    };
    let crit = Criterion {
        signature: Some(signature_of(ERROR)),
        ..Criterion::default()
    };
    let keep: HashSet<String> = [CORE.to_string()].into_iter().collect();
    let candidates: Vec<String> = order.order[1..].to_vec();
    let mut search = Search::new(&order, &mut game, &crit, keep, 1, false, |_| {});
    search.record(&candidates, true);
    let causes = search.locate_all(&candidates, None, None).unwrap();
    assert_eq!(causes, vec![culprits]);
    let count = game.trials.len();
    assert!(game
        .trials
        .iter()
        .all(|t| t.mods.last().map(String::as_str) == Some(PROBE_ID)));
    count
}

fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let mut rng = Lcg(294100);
    let ids: Vec<String> = (0..n).map(|i| format!("m{i:02}")).collect();
    let mut deps: HashMap<String, Vec<String>> = HashMap::new();
    let mut libraries: HashSet<String> = HashSet::new();
    for pid in ids.iter().skip(5) {
        if rng.gen_f64() < 0.3 {
            let lib = ids[rng.gen_range(5)].clone();
            libraries.insert(lib.clone());
            deps.insert(pid.clone(), vec![lib]);
        }
    }
    let plain: Vec<String> = ids
        .iter()
        .filter(|pid| !libraries.contains(*pid))
        .cloned()
        .collect();

    let singles: Vec<usize> = plain
        .iter()
        .map(|pid| measure(n, [pid.clone()].into_iter().collect(), &deps))
        .collect();
    let mut pairs = Vec::with_capacity(300);
    for _ in 0..300 {
        let a = rng.gen_range(plain.len());
        let mut b = rng.gen_range(plain.len() - 1);
        if b >= a {
            b += 1;
        }
        let set: HashSet<String> = [plain[a].clone(), plain[b].clone()].into_iter().collect();
        pairs.push(measure(n, set, &deps));
    }

    for (label, mut counts) in [("one culprit", singles), ("two mods together", pairs)] {
        counts.sort_unstable();
        let mean = counts.iter().sum::<usize>() as f64 / counts.len() as f64;
        let median = counts[counts.len() / 2];
        let max = *counts.last().unwrap_or(&0);
        println!(
            "{n} mods, {label}: mean {mean:.1}, median {median}, max {max} trials ({} cases)",
            counts.len()
        );
    }
}
