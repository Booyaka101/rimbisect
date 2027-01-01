//! Windows-specific OS integration (job objects, mutex lock, console title, Steam registry),
//! with clean cross-platform fallbacks so CI tests pass on Linux and macOS too.

use std::path::{Component, Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
use crate::errors::UserError;

/// Minimal SHA-1 hex digest for per-game mutex lock naming (no extra crate dependency).
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

/// Expand leading `~` and resolve to a clean absolute path without Windows `\\?\` verbatim prefixes.
pub fn resolve_path(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    if let Ok(canon) = std::fs::canonicalize(&expanded) {
        return strip_verbatim(canon);
    }
    let abs = if expanded.is_absolute() {
        expanded
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(expanded)
    } else {
        expanded
    };
    normalize_lexical(&abs)
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}

pub fn home_dir() -> PathBuf {
    if let Ok(p) = std::env::var("USERPROFILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("HOME") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(".")
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn path_as_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn lock_name(game_root: &Path) -> String {
    let lowered = game_root.to_string_lossy().to_lowercase();
    format!("Local\\rimbisect-{}", &sha1_hex(lowered.as_bytes())[..16])
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Windows job object holding the game and its children; closing the handle terminates them all.
#[derive(Clone)]
pub struct Job {
    handle: Arc<Mutex<Option<isize>>>,
}

impl Job {
    #[cfg(windows)]
    pub fn holding(pid: u32) -> Option<Self> {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        unsafe {
            let job: HANDLE = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let process: HANDLE = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            let ok = !process.is_null()
                && SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
                && AssignProcessToJobObject(job, process) != 0;
            if !process.is_null() {
                CloseHandle(process);
            }
            if !ok {
                CloseHandle(job);
                return None;
            }
            Some(Self {
                handle: Arc::new(Mutex::new(Some(job as isize))),
            })
        }
    }

    #[cfg(not(windows))]
    pub fn holding(_pid: u32) -> Option<Self> {
        None
    }

    pub fn close(&self) {
        let taken = self.handle.lock().ok().and_then(|mut guard| guard.take());
        #[cfg(windows)]
        if let Some(raw) = taken {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(
                    raw as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
        #[cfg(not(windows))]
        let _ = taken;
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if Arc::strong_count(&self.handle) == 1 {
            self.close();
        }
    }
}

pub fn kill_tree(child: &mut Child, job: Option<&Job>) {
    if let Some(j) = job {
        j.close();
    } else if child.try_wait().ok().flatten().is_none() {
        #[cfg(windows)]
        {
            let pid = child.id();
            let script = format!(
                "$all = Get-CimInstance Win32_Process; \
                 $queue = @($all | Where-Object ProcessId -eq {pid}); \
                 while ($queue) {{ \
                   $parent, $queue = $queue; \
                   $kids = @($all | Where-Object {{ $_.ParentProcessId -eq $parent.ProcessId -and $_.CreationDate -ge $parent.CreationDate }}); \
                   $kids.ProcessId; \
                   $queue = @($queue) + $kids \
                 }}"
            );
            let listed = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let _ = child.kill();
            for token in listed.split_whitespace() {
                if let Ok(desc_pid) = token.parse::<u32>() {
                    let _ = Command::new("taskkill")
                        .args(["/PID", &desc_pid.to_string(), "/F"])
                        .output();
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child.kill();
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub fn claim_game_lock(game_root: &Path) -> Result<(), crate::errors::UserError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        static CLAIMED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let set = CLAIMED.get_or_init(|| Mutex::new(HashSet::new()));
        let name = lock_name(game_root);
        let mut guard = set.lock().unwrap();
        if guard.contains(&name) {
            return Ok(());
        }
        let wide = to_wide_null(&name);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                return Ok(());
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return Err(UserError::new(
                    "another rimbisect is already running on this game. Let it finish or close it first.",
                ));
            }
        }
        guard.insert(name);
    }
    #[cfg(not(windows))]
    let _ = game_root;
    Ok(())
}

pub fn set_console_title(text: &str) {
    #[cfg(windows)]
    {
        use std::io::IsTerminal;
        if std::io::stderr().is_terminal() {
            let wide = to_wide_null(text);
            unsafe {
                windows_sys::Win32::System::Console::SetConsoleTitleW(wide.as_ptr());
            }
        }
    }
    #[cfg(not(windows))]
    let _ = text;
}

/// True when the native binary was double-clicked from Explorer (sole process in its console).
pub fn is_double_clicked() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            GetConsoleMode, GetConsoleProcessList, GetStdHandle, STD_INPUT_HANDLE,
        };
        unsafe {
            let mut mode: u32 = 0;
            let typing = GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut mode) != 0;
            let mut list = [0u32; 4];
            let count = GetConsoleProcessList(list.as_mut_ptr(), 4);
            typing && count == 1
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Read Steam install path from the Windows registry.
pub fn steam_root_from_registry() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
            HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
        };

        let locations = [
            (HKEY_CURRENT_USER, r"Software\Valve\Steam"),
            (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Valve\Steam"),
        ];
        for (hive, sub) in locations {
            let sub_w = to_wide_null(sub);
            let mut key: HKEY = std::ptr::null_mut();
            let rc = unsafe { RegOpenKeyExW(hive, sub_w.as_ptr(), 0, KEY_READ, &mut key) };
            if rc != 0 {
                continue;
            }
            for value_name in ["SteamPath", "InstallPath"] {
                let name_w = to_wide_null(value_name);
                let mut reg_type: u32 = 0;
                let mut byte_len: u32 = 0;
                let rc1 = unsafe {
                    RegQueryValueExW(
                        key,
                        name_w.as_ptr(),
                        std::ptr::null(),
                        &mut reg_type,
                        std::ptr::null_mut(),
                        &mut byte_len,
                    )
                };
                if rc1 != 0 || reg_type != REG_SZ || byte_len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
                let rc2 = unsafe {
                    RegQueryValueExW(
                        key,
                        name_w.as_ptr(),
                        std::ptr::null(),
                        &mut reg_type,
                        buf.as_mut_ptr().cast(),
                        &mut byte_len,
                    )
                };
                if rc2 == 0 {
                    let units = (byte_len as usize / 2).min(buf.len());
                    let slice = &buf[..units];
                    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                    let s = String::from_utf16_lossy(&slice[..end]);
                    let p = PathBuf::from(&s);
                    if !s.is_empty() && p.is_dir() {
                        unsafe { RegCloseKey(key) };
                        return Some(p);
                    }
                }
            }
            unsafe { RegCloseKey(key) };
        }
    }
    None
}

pub fn process_running_system(image: &str) -> Option<bool> {
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {image}"), "/NH"])
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
        Some(stdout.contains(&image.to_lowercase()))
    }
    #[cfg(unix)]
    {
        let name = Path::new(image)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(image);
        let status = std::process::Command::new("pgrep")
            .args(["-x", name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        Some(status.success())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = image;
        None
    }
}

/// Global hook invoked when the console window is closed (CTRL_CLOSE_EVENT / LOGOFF / SHUTDOWN).
type CloseHook = Box<dyn Fn() + Send + Sync>;

fn close_hook_slot() -> &'static Mutex<Option<CloseHook>> {
    static SLOT: OnceLock<Mutex<Option<CloseHook>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(event: u32) -> i32 {
    if matches!(event, 2 | 5 | 6) {
        if let Ok(guard) = close_hook_slot().lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }
    0
}

pub struct ConsoleCloseGuard;

impl ConsoleCloseGuard {
    pub fn register<F: Fn() + Send + Sync + 'static>(action: F) -> Self {
        if let Ok(mut guard) = close_hook_slot().lock() {
            *guard = Some(Box::new(action));
        }
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
                Some(console_ctrl_handler),
                1,
            );
        }
        Self
    }
}

impl Drop for ConsoleCloseGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
                Some(console_ctrl_handler),
                0,
            );
        }
        if let Ok(mut guard) = close_hook_slot().lock() {
            *guard = None;
        }
    }
}
