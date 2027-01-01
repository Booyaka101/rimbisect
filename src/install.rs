//! Find the RimWorld install, its Steam library, and the player's Config folder.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::errors::UserError;
use crate::win::{home_dir, process_running_system, resolve_path, steam_root_from_registry};
use crate::xml::decode_bytes;

pub const APP_ID: &str = "294100";
/// 1.6 and earlier run RimWorldWin64.exe on Unity; 1.7 on the Waylith engine runs RimWorld.exe.
/// Linux and macOS entries cover standard Steam builds and Waylith candidate names.
pub const EXE_NAMES: [&str; 6] = [
    "RimWorldWin64.exe",
    "RimWorld.exe",
    "RimWorldLinux",
    "RimWorld",
    "RimWorldMac.app/Contents/MacOS/RimWorldMac",
    "RimWorld.app/Contents/MacOS/RimWorld",
];

pub const STEAM_PROCESS_NAMES: &[&str] = if cfg!(windows) {
    &["steam.exe"]
} else if cfg!(target_os = "macos") {
    &["steam_osx"]
} else {
    &["steam"]
};

pub fn find_exe(root: &Path) -> Option<&'static str> {
    EXE_NAMES.into_iter().find(|name| root.join(name).is_file())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub root: PathBuf,
    /// Full string from Version.txt, e.g. "1.6.4871 rev590".
    pub version: String,
    /// Optional executable override used in integration tests.
    pub exe_override: Option<PathBuf>,
}

impl Game {
    pub fn new(root: PathBuf, version: impl Into<String>) -> Self {
        Self {
            root,
            version: version.into(),
            exe_override: None,
        }
    }

    pub fn exe(&self) -> PathBuf {
        if let Some(ref custom) = self.exe_override {
            return custom.clone();
        }
        self.root.join(find_exe(&self.root).unwrap_or(EXE_NAMES[0]))
    }

    /// 1.7 on the Waylith engine: -logFile is gone and the log always lands in
    /// Logs\Player.log under the player's config folder, truncated at every start.
    pub fn waylith(&self) -> bool {
        static VER_RE: OnceLock<Regex> = OnceLock::new();
        let re = VER_RE.get_or_init(|| Regex::new(r"^(\d+)\.(\d+)").unwrap());
        if let Some(caps) = re.captures(&self.version) {
            let major: u32 = caps[1].parse().unwrap_or(0);
            let minor: u32 = caps[2].parse().unwrap_or(0);
            return (major, minor) >= (1, 7);
        }
        self.root.join("RimWorld.exe").is_file()
    }

    /// "1.6", the key About.xml uses in <v1.6> blocks.
    pub fn short_version(&self) -> String {
        static SHORT_RE: OnceLock<Regex> = OnceLock::new();
        let re = SHORT_RE.get_or_init(|| Regex::new(r"^(\d+\.\d+)").unwrap());
        re.captures(&self.version)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| self.version.clone())
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.root.join("Mods")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("Data")
    }

    /// <library>/steamapps/workshop/content/294100 when the game sits in a Steam library.
    pub fn workshop_dir(&self) -> Option<PathBuf> {
        let common = self.root.parent()?;
        let steamapps = common.parent()?;
        let is_common = common
            .file_name()
            .map(|n| n.to_string_lossy().eq_ignore_ascii_case("common"))
            .unwrap_or(false);
        let is_steamapps = steamapps
            .file_name()
            .map(|n| n.to_string_lossy().eq_ignore_ascii_case("steamapps"))
            .unwrap_or(false);
        if is_common && is_steamapps {
            Some(steamapps.join("workshop").join("content").join(APP_ID))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VdfValue {
    Str(String),
    Map(BTreeMap<String, VdfValue>),
}

impl VdfValue {
    pub fn as_map(&self) -> Option<&BTreeMap<String, VdfValue>> {
        if let Self::Map(m) = self {
            Some(m)
        } else {
            None
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        if let Self::Str(s) = self {
            Some(s.as_str())
        } else {
            None
        }
    }
}

fn unescape_vdf(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(next @ ('\\' | '"')) => out.push(next),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Valve's KeyValues text format: quoted keys, quoted values, or nested `{ }` blocks.
pub fn parse_vdf(text: &str) -> BTreeMap<String, VdfValue> {
    static TOK_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOK_RE.get_or_init(|| Regex::new(r#""((?:[^"\\]|\\.)*)"|([{}])"#).unwrap());
    let mut stack: Vec<(String, BTreeMap<String, VdfValue>)> =
        vec![(String::new(), BTreeMap::new())];
    let mut pending_key: Option<String> = None;

    for caps in re.captures_iter(text) {
        if let Some(brace) = caps.get(2) {
            match brace.as_str() {
                "{" => {
                    let k = pending_key.take().unwrap_or_default();
                    stack.push((k, BTreeMap::new()));
                }
                "}" => {
                    if stack.len() > 1 {
                        let (k, child) = stack.pop().unwrap();
                        stack.last_mut().unwrap().1.insert(k, VdfValue::Map(child));
                    }
                    pending_key = None;
                }
                _ => {}
            }
        } else if let Some(quoted) = caps.get(1) {
            let val = quoted.as_str();
            if let Some(k) = pending_key.take() {
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .insert(k, VdfValue::Str(unescape_vdf(val)));
            } else {
                pending_key = Some(unescape_vdf(val));
            }
        }
    }

    while stack.len() > 1 {
        let (k, child) = stack.pop().unwrap();
        stack.last_mut().unwrap().1.insert(k, VdfValue::Map(child));
    }
    stack.pop().map(|(_, m)| m).unwrap_or_default()
}

pub fn steam_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(path) = steam_root_from_registry() {
            return Some(path);
        }
        let pf86 = std::env::var("ProgramFiles(x86)")
            .unwrap_or_else(|_| r"C:\Program Files (x86)".to_string());
        let default = PathBuf::from(pf86).join("Steam");
        default.is_dir().then_some(default)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = steam_root_from_registry();
        let default = home_dir()
            .join("Library")
            .join("Application Support")
            .join("Steam");
        default.is_dir().then_some(default)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = steam_root_from_registry();
        let home = home_dir();
        let candidates = [
            home.join(".local").join("share").join("Steam"),
            home.join(".steam").join("steam"),
            home.join(".var")
                .join("app")
                .join("com.valvesoftware.Steam")
                .join(".local")
                .join("share")
                .join("Steam"),
        ];
        candidates.into_iter().find(|p| p.is_dir())
    }
}

/// Library paths from libraryfolders.vdf, with libraries listing `app_id` first.
pub fn library_with_app(vdf_text: &str, app_id: &str) -> Vec<PathBuf> {
    let parsed = parse_vdf(vdf_text);
    let Some(folders) = parsed.get("libraryfolders").and_then(VdfValue::as_map) else {
        return Vec::new();
    };
    let mut having = Vec::new();
    let mut rest = Vec::new();
    for entry in folders.values() {
        let Some(map) = entry.as_map() else {
            continue;
        };
        let Some(path_str) = map.get("path").and_then(VdfValue::as_str) else {
            continue;
        };
        let path = PathBuf::from(path_str);
        let has_app = map
            .get("apps")
            .and_then(VdfValue::as_map)
            .map(|apps| apps.contains_key(app_id))
            .unwrap_or(false);
        if has_app {
            having.push(path);
        } else {
            rest.push(path);
        }
    }
    having.extend(rest);
    having
}

pub fn read_version(root: &Path) -> String {
    fs::read(root.join("Version.txt"))
        .map(|b| decode_bytes(&b).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn find_game(explicit: Option<&Path>) -> Result<Game, UserError> {
    if let Some(exp) = explicit {
        let root = resolve_path(exp);
        if find_exe(&root).is_none() {
            return Err(UserError::new(format!(
                "{} contains neither {} (RimWorld 1.6) nor {} (1.7). Pass the RimWorld install folder with --game.",
                root.display(),
                EXE_NAMES[0],
                EXE_NAMES[1]
            )));
        }
        let ver = read_version(&root);
        return Ok(Game::new(root, ver));
    }
    let Some(steam) = steam_root() else {
        return Err(UserError::new(
            "could not find Steam. Pass the RimWorld install folder with --game.",
        ));
    };
    let vdf = steam.join("steamapps").join("libraryfolders.vdf");
    let libraries = match fs::read(&vdf) {
        Ok(raw) => library_with_app(&decode_bytes(&raw), APP_ID),
        Err(_) => vec![steam],
    };
    for library in libraries {
        let root = library.join("steamapps").join("common").join("RimWorld");
        if find_exe(&root).is_some() {
            let ver = read_version(&root);
            return Ok(Game::new(root, ver));
        }
    }
    Err(UserError::new(format!(
        "RimWorld (app {APP_ID}) is not in any Steam library listed in {}. Pass the install folder with --game.",
        vdf.display()
    )))
}

pub fn default_config_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .join("Library")
            .join("Application Support")
            .join("RimWorld")
            .join("Config")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"));
        let unity = base
            .join("unity3d")
            .join("Ludeon Studios")
            .join("RimWorld by Ludeon Studios")
            .join("Config");
        let waylith = base
            .join("Ludeon Studios")
            .join("RimWorld by Ludeon Studios")
            .join("Config");
        if !unity.is_dir() && waylith.is_dir() {
            waylith
        } else {
            unity
        }
    }
    #[cfg(not(unix))]
    {
        home_dir()
            .join("AppData")
            .join("LocalLow")
            .join("Ludeon Studios")
            .join("RimWorld by Ludeon Studios")
            .join("Config")
    }
}

pub fn default_workdir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(home_dir)
            .join("rimbisect")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .join("Library")
            .join("Application Support")
            .join("rimbisect")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var("XDG_DATA_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".local").join("share"))
            .join("rimbisect")
    }
}

/// Where 1.7 writes its log: Logs/Player.log next to the player's Config folder.
pub fn default_player_log() -> PathBuf {
    default_config_dir()
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("Logs")
        .join("Player.log")
}

/// Candidate Player.log paths ordered newest-engine first for offline inspection.
pub fn candidate_player_logs(game: Option<&Game>) -> Vec<PathBuf> {
    let parent = default_config_dir()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let waylith = parent.join("Logs").join("Player.log");
    let unity = if cfg!(target_os = "macos") {
        home_dir()
            .join("Library")
            .join("Logs")
            .join("Ludeon Studios")
            .join("RimWorld by Ludeon Studios")
            .join("Player.log")
    } else {
        parent.join("Player.log")
    };
    if game.is_some_and(|g| !g.waylith()) {
        vec![unity, waylith]
    } else {
        vec![waylith, unity]
    }
}

pub fn process_running(image: &str) -> Option<bool> {
    process_running_system(image)
}
