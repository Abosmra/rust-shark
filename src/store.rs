//! Saved profiles (%APPDATA%\RustShark\config.json) and import from the
//! official app's pro.data.

use crate::keys;
use crate::protocol::{Binding, Macro, MacroEvent, Profile};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub profiles: Vec<Profile>,
    pub active: usize,
    /// Set once the official macro library (macro.data) has been merged in.
    #[serde(default)]
    pub library_imported: bool,
    /// Macro editor: give every newly recorded/added action this delay.
    #[serde(default = "yes")]
    pub use_default_delay: bool,
    #[serde(default = "ten")]
    pub default_delay: u16,
    /// Send every change to the mouse right away. When off, changes wait for "Save".
    #[serde(default = "yes")]
    pub auto_save: bool,
    /// Closing the window keeps Rust Shark running in the system tray.
    #[serde(default)]
    pub close_to_tray: bool,
    /// When started with Windows, stay in the system tray instead of opening the window.
    #[serde(default)]
    pub start_minimized: bool,
    /// Show the black X6 in pictures (Home, Buttons, Lighting) instead of the white one.
    #[serde(default)]
    pub black_mouse: bool,
    /// Last window position and size (logical points), so it reopens where you left it.
    #[serde(default)]
    pub window: Option<[f32; 4]>,
    /// Look for a newer release on GitHub at startup.
    #[serde(default = "yes")]
    pub check_updates: bool,
    /// Keep automatic backups (startup and before deletes/resets/imports/restores).
    #[serde(default = "yes")]
    pub auto_backup: bool,
    /// Show a warning toast when mouse battery drops to 20% or below.
    #[serde(default = "yes")]
    pub low_battery_alert: bool,
    /// UI language (defaults to Windows UI language on first run).
    #[serde(default = "crate::i18n::system_default")]
    pub language: crate::i18n::Lang,
    /// Settings were sent (or are due) but the mouse hasn't confirmed them yet. Still set
    /// at startup = the last run ended before a write finished, so send everything again.
    #[serde(default)]
    pub mouse_unsynced: bool,
}

impl Config {
    fn new(profiles: Vec<Profile>) -> Self {
        Config {
            profiles,
            active: 0,
            library_imported: false,
            use_default_delay: true,
            default_delay: 10,
            auto_save: true,
            close_to_tray: false,
            start_minimized: false,
            black_mouse: false,
            window: None,
            check_updates: true,
            auto_backup: true,
            low_battery_alert: true,
            language: crate::i18n::system_default(),
            mouse_unsynced: false,
        }
    }
}

/// Saved window rect `[x, y, w, h]`, read without loading the whole config.
pub fn saved_window() -> Option<[f32; 4]> {
    let s = std::fs::read_to_string(config_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    serde_json::from_value(v.get("window")?.clone()).ok()
}

static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// There is a settings file on disk that couldn't be read or set aside: it must become
/// config.json.bad before anything may be saved over it.
static UNREAD_FILE: AtomicBool = AtomicBool::new(false);

/// Move an unreadable settings file out of the way; true once nothing is left to lose.
fn set_aside(path: &Path) -> bool {
    let ok = match std::fs::rename(path, path.with_extension("json.bad")) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    UNREAD_FILE.store(!ok, Ordering::SeqCst);
    ok
}

/// The settings file's bytes, or None if there is none. A file that is only briefly
/// locked (antivirus, backup or sync tools) is retried for up to a second.
fn read_config(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut tries = 0;
    loop {
        match std::fs::read(path) {
            Ok(b) => return Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if tries >= 10 => return Err(e),
            Err(_) => tries += 1,
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Save only which profile is active (just sent to the mouse), leaving the rest of the file as it is
/// (for the tray, which switches profiles while the app isn't running frames).
pub fn save_active(idx: usize) {
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if UNREAD_FILE.load(Ordering::SeqCst) {
        return;
    }
    let p = config_path();
    let Ok(s) = std::fs::read_to_string(&p) else { return };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&s) else { return };
    if idx >= v["profiles"].as_array().map_or(0, |a| a.len()) {
        return;
    }
    v["active"] = idx.into();
    v["mouse_unsynced"] = true.into(); // cleared once the mouse confirms the switch
    if let Ok(out) = serde_json::to_string_pretty(&v) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// `start_minimized` without loading (and possibly importing/migrating) the whole config.
pub fn start_minimized_setting() -> bool {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["start_minimized"].as_bool())
        .unwrap_or(false)
}

fn yes() -> bool {
    true
}
fn ten() -> u16 {
    10
}

fn appdata() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    // Test hook: SHARK_CONFIG points at a throwaway settings file (worst-case UI testing).
    if let Some(p) = std::env::var_os("SHARK_CONFIG") {
        return PathBuf::from(p);
    }
    let path = appdata().join("RustShark").join("config.json");
    // Carry settings over from the app's earlier name ("Shark Control").
    let old = appdata().join("SharkControl").join("config.json");
    if !path.exists() && old.exists() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::copy(&old, &path);
    }
    path
}

pub fn official_data_path() -> PathBuf {
    appdata().join("Attack SharkX6Mouse").join("ms_1").join("pro.data")
}

pub fn official_library_path() -> PathBuf {
    appdata().join("Attack SharkX6Mouse").join("ms_1").join("macro.data")
}

/// The official Macro Manager library: 240-byte records of
/// [name: UTF-16, 26 chars][count: u32 @0x34][events @0x38: code, 1=down/2=up, delay u16].
pub fn import_official_library() -> Vec<Macro> {
    let Ok(d) = std::fs::read(official_library_path()) else { return Vec::new() };
    d.as_chunks::<0xF0>().0.iter()
        .filter_map(|r| {
            let name = utf16_at(r, 0, 26);
            if name.is_empty() {
                return None;
            }
            let count = (u32_at(r, 0x34)? as usize).min((0xF0 - 0x38) / 4);
            let events = (0..count)
                .map(|k| {
                    let e = 0x38 + k * 4;
                    MacroEvent { code: r[e], down: r[e + 1] == 1, delay_ms: u16_at(r, e + 2).unwrap_or(10).max(1) }
                })
                .collect();
            let mut m = Macro { name, events, repeat: 0, loops: 1, kind: 2 };
            m.sanitize();
            Some(m)
        })
        .collect()
}

/// Add macros whose names aren't in the profile yet.
pub fn merge_macros(p: &mut Profile, lib: &[Macro]) -> usize {
    let mut added = 0;
    for m in lib {
        if !p.macros.iter().any(|x| x.name == m.name) {
            p.macros.push(m.clone());
            added += 1;
        }
    }
    added
}

impl Config {
    /// Saved config, else your settings imported from the official app, else defaults.
    pub fn load() -> (Config, &'static str) {
        let (mut cfg, how) = Self::load_inner();
        if !cfg.library_imported {
            let lib = import_official_library();
            for p in cfg.profiles.iter_mut() {
                merge_macros(p, &lib);
            }
            cfg.library_imported = true;
            cfg.save();
            if !lib.is_empty() && how == "loaded" {
                return (cfg, "library");
            }
        }
        if UNREAD_FILE.load(Ordering::SeqCst) {
            return (cfg, "unreadable");
        }
        (cfg, how)
    }

    fn load_inner() -> (Config, &'static str) {
        let path = config_path();
        let recovered = match read_config(&path) {
            Ok(None) => false,
            Ok(Some(bytes)) => match serde_json::from_slice::<Config>(&bytes) {
                Ok(mut c) if !c.profiles.is_empty() => {
                    for p in &mut c.profiles {
                        p.sanitize();
                    }
                    let active = c.active.min(c.profiles.len() - 1);
                    return (Config { active, ..c }, "loaded");
                }
                // unreadable: keep it as config.json.bad so the next save can't destroy it
                _ => {
                    set_aside(&path);
                    true
                }
            },
            // still locked or not permitted: `save` sets it aside before writing
            Err(_) => {
                UNREAD_FILE.store(true, Ordering::SeqCst);
                true
            }
        };
        match import_official() {
            Some(profiles) => (Config::new(profiles), if recovered { "recovered" } else { "imported" }),
            None => (Config::new(vec![Profile::default()]), if recovered { "recovered" } else { "default" }),
        }
    }

    pub fn save(&self) {
        let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let p = config_path();
        if UNREAD_FILE.load(Ordering::SeqCst) && !set_aside(&p) {
            return; // still locked: never overwrite settings that couldn't be read
        }
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }

    /// Copy of these settings in `backups\`, named `<unix secs>-<why>.json`; the oldest
    /// beyond `KEEP_BACKUPS` are deleted. Skipped when identical to the newest one.
    pub fn snapshot(&self, why: &str) {
        if !self.auto_backup {
            return;
        }
        // without the window position and sync state: those aren't changes worth a backup
        let Ok(json) = serde_json::to_string_pretty(&Config { window: None, mouse_unsynced: false, ..self.clone() }) else { return };
        let dir = backups_dir();
        let list = list_backups();
        if list.first().and_then(|b| std::fs::read_to_string(&b.path).ok()).as_deref() == Some(json.as_str()) {
            return;
        }
        let _ = std::fs::create_dir_all(&dir);
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let _ = std::fs::write(dir.join(format!("{secs}-{why}.json")), json);
        for old in list.iter().skip(KEEP_BACKUPS - 1) {
            let _ = std::fs::remove_file(&old.path);
        }
    }

    /// Settings from a backup file. None if it isn't a Rust Shark backup.
    pub fn from_file(path: &std::path::Path) -> Option<Config> {
        let mut c: Config = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        if c.profiles.is_empty() {
            return None;
        }
        for p in &mut c.profiles {
            p.sanitize();
        }
        Some(Config { active: c.active.min(c.profiles.len() - 1), ..c })
    }

    pub fn profile(&self) -> &Profile {
        &self.profiles[self.active]
    }
    pub fn profile_mut(&mut self) -> &mut Profile {
        &mut self.profiles[self.active]
    }
}

/// Automatic backups kept in `backups\` (newest first; older ones are deleted).
pub const KEEP_BACKUPS: usize = 20;

pub fn backups_dir() -> PathBuf {
    config_path().with_file_name("backups")
}

pub struct Backup {
    pub path: PathBuf,
    /// Unix seconds when it was made.
    pub at: u64,
    /// What it was made before, e.g. "startup", "delete-profile".
    pub why: String,
}

/// Automatic backups, newest first.
pub fn list_backups() -> Vec<Backup> {
    let mut v: Vec<Backup> = std::fs::read_dir(backups_dir())
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let path = e.ok()?.path();
            let (at, why) = path.file_stem()?.to_str()?.split_once('-')?;
            Some(Backup { at: at.parse().ok()?, why: why.to_string(), path })
        })
        .collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.at));
    v
}

fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}
fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}
fn byte_at(d: &[u8], o: usize) -> u8 {
    d.get(o).copied().unwrap_or(0)
}
fn rgb_at(d: &[u8], o: usize) -> [u8; 3] {
    [byte_at(d, o), byte_at(d, o + 1), byte_at(d, o + 2)]
}
fn utf16_at(d: &[u8], o: usize, max_chars: usize) -> String {
    let mut v = Vec::new();
    for i in 0..max_chars {
        match u16_at(d, o + i * 2) {
            Some(0) | None => break,
            Some(c) => v.push(c),
        }
    }
    String::from_utf16_lossy(&v)
}

/// Profile records in pro.data use the same layout as the official app's
/// in-memory settings struct (field offsets decoded from Mouse.exe).
fn looks_like_profile(d: &[u8], b: usize) -> bool {
    let ok = |o: usize, lo: u32, hi: u32| u32_at(d, b + o).is_some_and(|v| v >= lo && v <= hi);
    let name = utf16_at(d, b, 24);
    !name.is_empty()
        && name.chars().all(|c| !c.is_control())
        && ok(0x8C4, 1, 520)
        && ok(0x934, 0, 7)
        && ok(0x938, 0, 3)
        && ok(0x94C, 0, 11)
        && ok(0x930, 1, 60)
        && ok(0x92C, 1, 60)
        && ok(0x958, 2, 25)
        && ok(0x924, 1, 8)
        && (0..8).all(|i| ok(0x904 + i * 4, 0, 1))
}

fn read_profile(d: &[u8], b: usize) -> Profile {
    let g = |o: usize| u32_at(d, b + o).unwrap_or(0);
    let mut p = Profile::default();
    p.name = utf16_at(d, b, 24);
    for i in 0..8 {
        p.dpi_units[i] = g(0x8C4 + i * 4).min(520) as u16;
        p.dpi_colors[i] = rgb_at(d, b + 0x960 + i * 4);
    }
    p.dpi_mask = (0..8).fold(0u8, |m, i| if g(0x904 + i * 4) == 1 { m | (1 << i) } else { m });
    if p.dpi_mask == 0 {
        p.dpi_mask = 0x3F;
    }
    p.active_dpi = g(0x934) as u8;
    p.polling = [8u8, 4, 2, 1][g(0x938).min(3) as usize];
    p.ripple = g(0x940) == 1;
    p.angle_snap = g(0x944) == 1;
    p.motion_sync = g(0x948) == 1;
    p.light_mode = g(0x94C) as u8;
    p.light_brightness = g(0x924) as u8;
    p.light_speed = (g(0x928) as u8).clamp(4, 8);
    p.deep_sleep_min = g(0x92C) as u8;
    p.sleep_half_min = g(0x930) as u8;
    p.key_response = g(0x958) as u8;
    p.light_color = rgb_at(d, b + 0x95C);

    for slot in 0..18 {
        let m = b + 0x9A0 + slot * 0x4F8;
        let Some(fid) = d.get(m + 1).copied() else { break };
        p.buttons[slot] = match fid {
            16 => Binding::Shortcut { mods: byte_at(d, m + 7), key: byte_at(d, m + 3) },
            17 => {
                let count = u16_at(d, m + 0x44).unwrap_or(0) as usize;
                let events = (0..count.min(crate::protocol::MAX_MACRO_EVENTS))
                    .filter_map(|k| {
                        let e = m + 0x440 + k * 4;
                        Some(MacroEvent {
                            code: *d.get(e)?,
                            down: *d.get(e + 1)? == 1,
                            delay_ms: u16_at(d, e + 2)?,
                        })
                    })
                    .collect();
                p.macros.push(Macro {
                    name: {
                        let n = utf16_at(d, m + 0x10, 24);
                        if n.is_empty() { format!("Macro {}", p.macros.len() + 1) } else { n }
                    },
                    events,
                    repeat: byte_at(d, m + 0x43C).min(2),
                    loops: byte_at(d, m + 0x40).max(1),
                    kind: byte_at(d, m + 0x0C),
                });
                Binding::Macro(p.macros.len() - 1)
            }
            id => match keys::FUNCTION_IDS.iter().find(|f| f.0 == id) {
                Some(f) => Binding::Code(f.1),
                None => p.buttons[slot],
            },
        };
    }
    p.sanitize();
    p
}

pub fn import_official() -> Option<Vec<Profile>> {
    let d = std::fs::read(official_data_path()).ok()?;
    let mut out = Vec::new();
    let mut b = 0;
    while b + 0x9A0 + 18 * 0x4F8 <= d.len() {
        if looks_like_profile(&d, b) {
            out.push(read_profile(&d, b));
            b += 0x9A0 + 18 * 0x4F8;
        } else {
            b += 4;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

pub fn export_profile(path: &std::path::Path, profile: &Profile) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(profile)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

pub fn import_profile(path: &std::path::Path) -> Result<Profile, String> {
    let s = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut p: Profile = serde_json::from_str(&s).map_err(|e| e.to_string())?;
    p.sanitize();
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_pro_data_does_not_panic() {
        let mut buf = vec![0u8; 0x9A0 + 0x50];
        // slot 0: fid = 17 (macro) at m + 1, with truncated macro payload
        buf[0x9A0 + 1] = 17;
        let p = read_profile(&buf, 0);
        assert_eq!(p.name, "Profile");
        assert_eq!(p.polling, 8);
    }

    #[test]
    fn profile_export_import_roundtrip_and_sanitize() {
        let dir = std::env::temp_dir().join(format!("rust-shark-pr-profile-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profile.json");
        let mut p = Profile::default();
        p.name = "  My Gaming Profile With Extra Long Name  ".into();
        p.polling = 77; // invalid, should sanitize to 1
        export_profile(&path, &p).unwrap();
        let loaded = import_profile(&path).unwrap();
        assert_eq!(loaded.name.chars().count(), 24);
        assert_eq!(loaded.polling, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
