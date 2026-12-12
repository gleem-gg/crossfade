//! VST plugin discovery.
//!
//! Linux: VST2/VST3 plugins are collected from the conventional folders
//! (plus `~/vst`, `$VST_PATH` and `$VST3_PATH`) and identified with Carla's
//! `carla-discovery-native` tool.
//!
//! Windows: VST3 plugins are collected from `Common Files\VST3`, the
//! per-user `Programs\Common\VST3` and `%VST3_PATH%`, and identified with
//! `crossfade-vsthost.exe --probe`.
//!
//! Either tool loads each binary in a throwaway process (a plugin that
//! crashes on load cannot take Crossfade with it) and reports the plugins
//! inside — essential for VST3 bundles that contain many plugins behind one
//! file. Results are cached in `vst-scan-v2.json` in the user cache folder,
//! keyed by path + mtime, so only new or changed binaries are probed on
//! later scans.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

use gtk::glib;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VstFormat {
    Vst2,
    Vst3,
}

impl VstFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            VstFormat::Vst2 => "vst2",
            VstFormat::Vst3 => "vst3",
        }
    }
}

/// One loadable plugin (a VST3 bundle yields one entry per contained
/// plugin, distinguished by `label`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VstEntry {
    pub path: String,
    pub format: VstFormat,
    /// Sub-plugin label inside the binary; empty for plain VST2 files.
    pub label: String,
    /// Carla selects sub-plugins in multi-plugin binaries (VST3 bundles,
    /// VST2 shells) by this id, not by label.
    pub unique_id: i64,
    pub name: String,
    pub audio_ins: u32,
    pub audio_outs: u32,
    /// Position among the plugins discovery found in the same binary, in
    /// the binary's own order. Derived on every scan, never cached.
    #[serde(skip)]
    pub class_index: usize,
}

impl VstEntry {
    /// Whether the plugin host can actually load this plugin. Carla 2.5
    /// always instantiates the first class of a multi-plugin VST3 bundle,
    /// whatever is requested (the host rejects the mismatch); the other
    /// classes are listed by discovery but unusable. crossfade-vsthost.exe
    /// (Windows) selects classes by their ID, so it loads every one.
    pub fn loadable(&self) -> bool {
        cfg!(windows)
            || self.format != VstFormat::Vst3
            || self.class_index == 0
            || carla_loads_any_vst3_class()
    }
}

/// The installed Carla's version ("2.5.10"), from its Python frontend.
pub fn carla_version() -> Option<String> {
    ["/usr/share/carla/carla_shared.py", "/usr/local/share/carla/carla_shared.py"]
        .iter()
        .find_map(|p| fs::read_to_string(p).ok())?
        .lines()
        .find_map(|l| {
            let v = l.trim().strip_prefix("VERSION")?.trim_start().strip_prefix('=')?;
            Some(v.trim().trim_matches('"').trim_matches('\'').to_string())
        })
        .filter(|v| !v.is_empty())
}

/// Whether Carla can select any class of a multi-plugin VST3 bundle.
/// Verified broken in 2.5.10 (every class loads as the first one); assumed
/// fixed from 2.6 on. Unknown versions count as broken.
fn carla_loads_any_vst3_class() -> bool {
    let Some(v) = carla_version() else {
        return false;
    };
    let mut parts = v.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(0)
    });
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    (major, minor) >= (2, 6)
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    /// binary path -> (mtime seconds, discovered plugins)
    entries: HashMap<String, (i64, Vec<VstEntry>)>,
}

fn cache_path() -> PathBuf {
    // v2: entries carry unique_id.
    glib::user_cache_dir().join("gleem-crossfade").join("vst-scan-v2.json")
}

#[cfg(target_os = "linux")]
fn discovery_tool() -> Option<PathBuf> {
    [
        "/usr/lib64/carla/carla-discovery-native",
        "/usr/lib/carla/carla-discovery-native",
        "/usr/lib/x86_64-linux-gnu/carla/carla-discovery-native",
        "/usr/local/lib/carla/carla-discovery-native",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.exists())
}

#[cfg(target_os = "linux")]
fn carla_backend_present() -> bool {
    ["/usr/share/carla/carla_backend.py", "/usr/local/share/carla/carla_backend.py"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// Whether VST hosting can work at all (used to hint at the missing
/// dependency in the UI).
#[cfg(target_os = "linux")]
pub fn available() -> bool {
    discovery_tool().is_some()
        && carla_backend_present()
        && glib::find_program_in_path("python3").is_some()
}

/// Whether VST hosting can work at all: the host ships with the app.
#[cfg(windows)]
pub fn available() -> bool {
    host_exe().is_some()
}

/// `crossfade-vsthost.exe`: next to the app, or `%CROSSFADE_VSTHOST%`
/// (development builds).
#[cfg(windows)]
pub fn host_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CROSSFADE_VSTHOST").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join("crossfade-vsthost.exe");
    p.is_file().then_some(p)
}

/// Where the picker looked, for its empty state.
#[cfg(target_os = "linux")]
pub const SEARCHED: &str =
    "Searched ~/vst, ~/.vst, ~/.vst3, the system vst/vst3 folders, and $VST_PATH/$VST3_PATH.";
#[cfg(windows)]
pub const SEARCHED: &str =
    "Searched Common Files\\VST3, your own Programs\\Common\\VST3 folder, and %VST3_PATH%.";

/// The folders searched, in order.
#[cfg(target_os = "linux")]
fn plugin_dirs() -> Vec<(PathBuf, VstFormat)> {
    let home = glib::home_dir();
    let mut dirs: Vec<(PathBuf, VstFormat)> = Vec::new();
    let mut push = |p: PathBuf, f: VstFormat| {
        if p.is_dir() && !dirs.iter().any(|(d, df)| *d == p && *df == f) {
            dirs.push((p, f));
        }
    };
    for (env_var, format) in [("VST_PATH", VstFormat::Vst2), ("VST3_PATH", VstFormat::Vst3)] {
        if let Ok(v) = std::env::var(env_var) {
            for part in v.split(':').filter(|s| !s.is_empty()) {
                push(PathBuf::from(part), format);
            }
        }
    }
    for name in ["vst", ".vst", ".lxvst"] {
        push(home.join(name), VstFormat::Vst2);
    }
    push(home.join(".vst3"), VstFormat::Vst3);
    for lib in ["/usr/lib64", "/usr/lib", "/usr/local/lib", "/usr/local/lib64"] {
        push(PathBuf::from(lib).join("vst"), VstFormat::Vst2);
        push(PathBuf::from(lib).join("lxvst"), VstFormat::Vst2);
        push(PathBuf::from(lib).join("vst3"), VstFormat::Vst3);
    }
    dirs
}

/// The folders searched, in order (VST3 only: the host has no VST2
/// support).
#[cfg(windows)]
fn plugin_dirs() -> Vec<(PathBuf, VstFormat)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Some(v) = std::env::var_os("VST3_PATH") {
        for part in std::env::split_paths(&v) {
            push(part);
        }
    }
    if let Some(common) = std::env::var_os("CommonProgramFiles") {
        push(PathBuf::from(common).join("VST3"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        push(PathBuf::from(local).join("Programs").join("Common").join("VST3"));
    }
    dirs.into_iter().map(|d| (d, VstFormat::Vst3)).collect()
}

/// Candidate `.vst3` bundles (folders) and single-file plugins, a few
/// vendor folder levels deep; bundles are not looked into.
#[cfg(windows)]
fn candidates() -> Vec<(String, VstFormat)> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<(String, VstFormat)>) {
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let is_vst3 = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("vst3"));
            if is_vst3 {
                out.push((path.display().to_string(), VstFormat::Vst3));
            } else if depth > 0 && path.is_dir() {
                walk(&path, depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    for (dir, _) in plugin_dirs() {
        walk(&dir, 3, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Candidate binaries: `.so` files for VST2, `.vst3` bundles (or files)
/// for VST3. One directory level deep, following the common layouts.
#[cfg(target_os = "linux")]
fn candidates() -> Vec<(String, VstFormat)> {
    let mut out = Vec::new();
    for (dir, format) in plugin_dirs() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let matches = match format {
                VstFormat::Vst2 => name.ends_with(".so"),
                VstFormat::Vst3 => name.ends_with(".vst3"),
            };
            if matches {
                out.push((path.display().to_string(), format));
            } else if path.is_dir() {
                // e.g. vendor subdirectories with .so files inside.
                if let Ok(sub) = fs::read_dir(&path) {
                    for e in sub.flatten() {
                        let n = e.file_name().to_string_lossy().to_string();
                        let ok = match format {
                            VstFormat::Vst2 => n.ends_with(".so"),
                            VstFormat::Vst3 => n.ends_with(".vst3"),
                        };
                        if ok {
                            out.push((e.path().display().to_string(), format));
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn mtime_of(path: &str) -> i64 {
    // A bundle folder's own time does not change when its binary is
    // updated in place; the binary's does.
    #[cfg(windows)]
    if let Some(stem) = Path::new(path).file_name()
        && Path::new(path).is_dir()
    {
        let binary = Path::new(path)
            .join("Contents")
            .join("x86_64-win")
            .join(stem);
        if binary.is_file() {
            return mtime_secs(&binary.display().to_string());
        }
    }
    mtime_secs(path)
}

fn mtime_secs(path: &str) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Probe one bundle with `crossfade-vsthost.exe --probe`.
#[cfg(windows)]
fn discover(tool: &Path, path: &str, format: VstFormat) -> Vec<VstEntry> {
    crate::audio::probe_vst(tool, path)
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            let name = v["name"].as_str()?.to_string();
            Some(VstEntry {
                path: path.to_string(),
                format,
                label: v["label"].as_str().unwrap_or_default().to_string(),
                unique_id: 0,
                name,
                audio_ins: v["audio_ins"].as_u64().unwrap_or(0) as u32,
                audio_outs: v["audio_outs"].as_u64().unwrap_or(0) as u32,
                class_index: 0,
            })
        })
        .collect()
}

/// Run carla-discovery-native on one binary and parse the plugins found.
#[cfg(target_os = "linux")]
fn discover(tool: &Path, path: &str, format: VstFormat) -> Vec<VstEntry> {
    let output = Command::new(tool)
        .arg(format.as_str())
        .arg(path)
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut plugins = Vec::new();
    let mut current: HashMap<&str, String> = HashMap::new();
    let mut in_block = false;
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("carla-discovery::") else {
            continue;
        };
        let Some((key, value)) = rest.split_once("::") else {
            continue;
        };
        match key {
            "init" => {
                in_block = true;
                current.clear();
            }
            "end" => {
                if in_block {
                    let name = current.get("name").cloned().unwrap_or_default();
                    let label = current.get("label").cloned().unwrap_or_default();
                    let unique_id: i64 = current
                        .get("uniqueId")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let ains: u32 = current
                        .get("audio.ins")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let aouts: u32 = current
                        .get("audio.outs")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    plugins.push(VstEntry {
                        path: path.to_string(),
                        format,
                        label,
                        unique_id,
                        name: if name.is_empty() {
                            Path::new(path)
                                .file_stem()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| path.to_string())
                        } else {
                            name
                        },
                        audio_ins: ains,
                        audio_outs: aouts,
                        class_index: plugins.len(),
                    });
                }
                in_block = false;
            }
            "name" => {
                current.insert("name", value.to_string());
            }
            "label" => {
                current.insert("label", value.to_string());
            }
            "uniqueId" => {
                current.insert("uniqueId", value.to_string());
            }
            "audio.ins" => {
                current.insert("audio.ins", value.to_string());
            }
            "audio.outs" => {
                current.insert("audio.outs", value.to_string());
            }
            _ => {}
        }
    }
    plugins
}

/// Scan all folders. Blocking; fast when the cache is warm (only new or
/// changed binaries are probed).
pub fn scan() -> Vec<VstEntry> {
    #[cfg(target_os = "linux")]
    let tool = discovery_tool();
    #[cfg(windows)]
    let tool = host_exe();
    let Some(tool) = tool else {
        return Vec::new();
    };
    let cpath = cache_path();
    let mut cache: CacheFile = fs::read_to_string(&cpath)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let candidates = candidates();
    let mut dirty = false;
    let mut result: Vec<VstEntry> = Vec::new();
    for (path, format) in &candidates {
        let mtime = mtime_of(path);
        let cached = cache
            .entries
            .get(path)
            .filter(|(t, _)| *t == mtime)
            .map(|(_, e)| e.clone());
        let entries = match cached {
            Some(e) => e,
            None => {
                let e = discover(&tool, path, *format);
                cache.entries.insert(path.clone(), (mtime, e.clone()));
                dirty = true;
                e
            }
        };
        result.extend(entries.into_iter().enumerate().map(|(i, mut e)| {
            e.class_index = i;
            e
        }));
    }
    // Drop cache rows for binaries that no longer exist.
    let live: std::collections::HashSet<&String> =
        candidates.iter().map(|(p, _)| p).collect();
    let before = cache.entries.len();
    cache.entries.retain(|p, _| live.contains(p));
    if dirty || cache.entries.len() != before {
        if let Some(dir) = cpath.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string(&cache) {
            let _ = fs::write(&cpath, s);
        }
    }

    // Effects only: something with an audio path through it.
    result.retain(|e| {
        (1..=2).contains(&e.audio_ins) && (1..=2).contains(&e.audio_outs)
    });
    result.sort_by_key(|a| a.name.to_lowercase());
    result
}
