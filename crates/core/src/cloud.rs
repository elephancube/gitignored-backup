//! Cloud sync folder detection (spec 11.16): is a destination inside a
//! folder managed by a sync client (Google Drive, Dropbox, OneDrive, iCloud
//! Drive)? Used only to warn that secrets would be stored in plain text in
//! the cloud; it never changes what a run does.
//!
//! Detection only reads local facts: environment variables, Dropbox's
//! `info.json`, the folder layout under the home folder and, on Windows, the
//! volume name of the drive. [`detect_in`] is the pure rule, [`detect`] feeds
//! it from the OS.

use std::path::{Component, Path, PathBuf, Prefix};

use serde::Serialize;

/// The sync service a folder belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudService {
    GoogleDrive,
    Dropbox,
    OneDrive,
    ICloudDrive,
    /// Under `~/Library/CloudStorage/` (another File Provider client).
    Other,
}

/// The local facts the rule looks at.
#[derive(Debug, Clone, Default)]
pub struct CloudEnv {
    pub home: Option<PathBuf>,
    /// macOS layout (`~/Library/CloudStorage`, `~/Library/Mobile Documents`).
    pub macos: bool,
    /// Windows layout (`%USERPROFILE%\iCloudDrive`, OneDrive variables).
    pub windows: bool,
    /// `OneDrive` / `OneDriveCommercial` (Windows).
    pub onedrive_dirs: Vec<PathBuf>,
    /// Folders named in Dropbox's `info.json`.
    pub dropbox_dirs: Vec<PathBuf>,
}

/// Lower-cased normal components (Windows and macOS file systems are
/// case-insensitive by default; a false match only shows a warning).
fn parts(p: &Path) -> Vec<String> {
    p.components()
        .filter_map(|c| match c {
            Component::Prefix(x) => Some(prefix_key(x.kind())),
            Component::Normal(x) => Some(x.to_string_lossy().to_lowercase()),
            Component::RootDir | Component::CurDir | Component::ParentDir => None,
        })
        .collect()
}

/// A drive or share prefix without the verbatim form (`\\?\C:` = `C:`).
fn prefix_key(p: Prefix<'_>) -> String {
    match p {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", char::from(d)),
        Prefix::UNC(a, b) | Prefix::VerbatimUNC(a, b) => {
            format!(r"\\{}\{}", a.to_string_lossy(), b.to_string_lossy())
        }
        Prefix::Verbatim(x) | Prefix::DeviceNS(x) => x.to_string_lossy().into_owned(),
    }
    .to_lowercase()
}

fn within(path: &[String], dir: &Path) -> bool {
    let d = parts(dir);
    !d.is_empty() && path.len() >= d.len() && path[..d.len()] == d[..]
}

/// The service `path` belongs to, by the rules of 11.16. `volume_name`
/// gives the volume label of the drive holding the path (Windows: Google
/// Drive mounts as a drive labelled "Google Drive").
pub fn detect_in(
    path: &Path,
    env: &CloudEnv,
    volume_name: impl Fn(&Path) -> Option<String>,
) -> Option<CloudService> {
    let p = parts(path);
    if env
        .dropbox_dirs
        .iter()
        .any(|d| !d.as_os_str().is_empty() && within(&p, d))
    {
        return Some(CloudService::Dropbox);
    }
    if let Some(home) = &env.home {
        if env.macos {
            let storage = home.join("Library").join("CloudStorage");
            if within(&p, &storage) {
                let first = p.get(parts(&storage).len()).map(String::as_str);
                return Some(match first {
                    Some(n) if n.starts_with("googledrive-") => CloudService::GoogleDrive,
                    Some(n) if n.starts_with("onedrive-") => CloudService::OneDrive,
                    Some(n) if n.starts_with("dropbox") => CloudService::Dropbox,
                    _ => CloudService::Other,
                });
            }
            if within(&p, &home.join("Library").join("Mobile Documents")) {
                return Some(CloudService::ICloudDrive);
            }
        }
        if env.windows && within(&p, &home.join("iCloudDrive")) {
            return Some(CloudService::ICloudDrive);
        }
        // Heuristics for clients that report nothing we read: the legacy
        // default folders under the home folder (Dropbox and OneDrive before
        // File Provider, Google Drive's mirror mode "My Drive" and the old
        // Backup and Sync "Google Drive"). A false match only shows a
        // warning.
        let legacy = [
            ("Dropbox", CloudService::Dropbox),
            ("OneDrive", CloudService::OneDrive),
            ("My Drive", CloudService::GoogleDrive),
            ("Google Drive", CloudService::GoogleDrive),
        ];
        for (name, service) in legacy {
            if within(&p, &home.join(name)) {
                return Some(service);
            }
        }
    }
    if env
        .onedrive_dirs
        .iter()
        .any(|d| !d.as_os_str().is_empty() && within(&p, d))
    {
        return Some(CloudService::OneDrive);
    }
    if env.windows
        && !is_unc(path)
        && volume_name(path).is_some_and(|n| n.trim().eq_ignore_ascii_case("google drive"))
    {
        return Some(CloudService::GoogleDrive);
    }
    None
}

/// Folders listed in a Dropbox `info.json` (`{"personal": {"path": ...},
/// "business": {...}}`). Unreadable or unexpected content gives none.
pub fn dropbox_paths(info_json: &str) -> Vec<PathBuf> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(info_json)
    else {
        return Vec::new();
    };
    map.values()
        .filter_map(|v| v.get("path").and_then(|p| p.as_str()))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// A network path (`\\server\share`, also in the verbatim form): never
/// resolved or queried, so that an unreachable server cannot block.
pub fn is_unc(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    )
}

/// The real path of a local folder (links, short names, case), or the path
/// as it is when it does not exist or is a network path.
fn resolve(p: PathBuf) -> PathBuf {
    if is_unc(&p) {
        return p;
    }
    std::fs::canonicalize(&p).unwrap_or(p)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Reads at most 64 KiB of a small JSON file.
fn read_small(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut s = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

impl CloudEnv {
    /// The facts of this PC.
    pub fn from_os() -> Self {
        let windows = cfg!(windows);
        let macos = cfg!(target_os = "macos");
        let home = if windows {
            env_path("USERPROFILE")
        } else {
            env_path("HOME")
        };
        let mut infos = Vec::new();
        if windows {
            for var in ["LOCALAPPDATA", "APPDATA"] {
                if let Some(d) = env_path(var) {
                    infos.push(d.join("Dropbox").join("info.json"));
                }
            }
        } else if let Some(h) = &home {
            infos.push(h.join(".dropbox").join("info.json"));
        }
        let dropbox_dirs: Vec<PathBuf> = infos
            .iter()
            .filter_map(|p| read_small(p))
            .flat_map(|s| dropbox_paths(&s))
            .collect();
        let onedrive_dirs: Vec<PathBuf> = if windows {
            ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
                .iter()
                .filter_map(|v| env_path(v))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            home: home.map(resolve),
            macos,
            windows,
            onedrive_dirs: onedrive_dirs.into_iter().map(resolve).collect(),
            dropbox_dirs: dropbox_dirs.into_iter().map(resolve).collect(),
        }
    }
}

/// The service the folder `path` belongs to, on this PC. The path is
/// resolved first when it exists (links, short names); network paths are
/// compared as they are and the volume is not queried for them.
pub fn detect(path: &Path) -> Option<CloudService> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let real = resolve(path.to_path_buf());
    detect_in(&real, &CloudEnv::from_os(), volume_name)
}

#[cfg(windows)]
fn volume_name(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    // The root of the path: `C:\` or `\\server\share\`.
    let mut root = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => root.push(c.as_os_str()),
            _ => break,
        }
    }
    if root.as_os_str().is_empty() {
        return None;
    }
    let mut s = root.as_os_str().to_os_string();
    if !s.to_string_lossy().ends_with('\\') {
        s.push("\\");
    }
    let wide: Vec<u16> = s.encode_wide().chain(Some(0)).collect();
    let mut name = [0u16; 261];
    // SAFETY: `wide` is NUL-terminated; `name` is a writable buffer of the
    // given length; the other out-pointers are null (not requested).
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            name.as_mut_ptr(),
            name.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]))
}

#[cfg(not(windows))]
fn volume_name(_path: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(home: &str) -> CloudEnv {
        CloudEnv {
            home: Some(PathBuf::from(home)),
            macos: true,
            ..CloudEnv::default()
        }
    }

    fn none(_: &Path) -> Option<String> {
        None
    }

    #[test]
    fn macos_cloud_storage_folders() {
        let env = mac("/Users/a");
        let d = |p: &str| detect_in(Path::new(p), &env, none);
        assert_eq!(
            d("/Users/a/Library/CloudStorage/GoogleDrive-a@example.com/My Drive/b"),
            Some(CloudService::GoogleDrive)
        );
        assert_eq!(
            d("/Users/a/Library/CloudStorage/OneDrive-Personal/x"),
            Some(CloudService::OneDrive)
        );
        assert_eq!(
            d("/Users/a/Library/CloudStorage/Box-Box/x"),
            Some(CloudService::Other)
        );
        assert_eq!(
            d("/Users/a/Library/Mobile Documents/com~apple~CloudDocs/x"),
            Some(CloudService::ICloudDrive)
        );
        assert_eq!(d("/Users/a/backup"), None);
        assert_eq!(d("/Users/a/Library/CloudStorageX/y"), None);
    }

    #[test]
    fn windows_folders_and_volume_name() {
        let env = CloudEnv {
            home: Some(PathBuf::from(r"C:\Users\a")),
            windows: true,
            onedrive_dirs: vec![PathBuf::from(r"C:\Users\a\OneDrive")],
            ..CloudEnv::default()
        };
        let gd = |p: &Path| p.starts_with("G:\\").then(|| "Google Drive".to_string());
        if cfg!(windows) {
            assert_eq!(
                detect_in(Path::new(r"c:\users\A\onedrive\backup"), &env, none),
                Some(CloudService::OneDrive)
            );
            assert_eq!(
                detect_in(Path::new(r"C:\Users\a\iCloudDrive\b"), &env, none),
                Some(CloudService::ICloudDrive)
            );
            assert_eq!(
                detect_in(Path::new(r"G:\My Drive\backup"), &env, gd),
                Some(CloudService::GoogleDrive)
            );
            assert_eq!(detect_in(Path::new(r"D:\backup"), &env, gd), None);
            // canonicalize() gives the verbatim form.
            assert_eq!(
                detect_in(Path::new(r"\\?\C:\Users\a\OneDrive\b"), &env, none),
                Some(CloudService::OneDrive)
            );
            assert_eq!(
                detect_in(Path::new(r"C:\Users\a\OneDriveOld\b"), &env, none),
                None
            );
        }
    }

    #[test]
    fn dropbox_info_json() {
        let info = r#"{"personal": {"path": "/Users/a/Dropbox", "host": 1},
                       "business": {"path": "/Users/a/Dropbox (Team)"}}"#;
        let dirs = dropbox_paths(info);
        assert_eq!(dirs.len(), 2);
        let env = CloudEnv {
            dropbox_dirs: dirs,
            ..CloudEnv::default()
        };
        assert_eq!(
            detect_in(Path::new("/Users/a/Dropbox/backup"), &env, none),
            Some(CloudService::Dropbox)
        );
        assert_eq!(
            detect_in(Path::new("/Users/a/Dropbox (Team)/x"), &env, none),
            Some(CloudService::Dropbox)
        );
        assert_eq!(detect_in(Path::new("/Users/a/Dropbox2"), &env, none), None);
        assert!(dropbox_paths("not json").is_empty());
        assert!(dropbox_paths(r#"{"personal": {"path": 3}}"#).is_empty());
    }

    #[test]
    fn legacy_home_folders_are_cloud() {
        let env = CloudEnv {
            home: Some(PathBuf::from("/home/a")),
            ..CloudEnv::default()
        };
        let d = |p: &str| detect_in(Path::new(p), &env, none);
        assert_eq!(d("/home/a/Dropbox/b"), Some(CloudService::Dropbox));
        assert_eq!(d("/home/a/OneDrive/b"), Some(CloudService::OneDrive));
        assert_eq!(d("/home/a/My Drive/b"), Some(CloudService::GoogleDrive));
        assert_eq!(d("/home/a/Google Drive"), Some(CloudService::GoogleDrive));
        assert_eq!(d("/home/a/Dropbox2/b"), None);
        assert_eq!(d("/home/a/src/Dropbox"), None);
    }

    #[test]
    fn network_paths_are_not_queried() {
        if cfg!(windows) {
            let env = CloudEnv {
                windows: true,
                ..CloudEnv::default()
            };
            let asked = std::cell::Cell::new(false);
            let probe = |_: &Path| {
                asked.set(true);
                Some("Google Drive".to_string())
            };
            assert!(is_unc(Path::new(r"\\server\share\x")));
            assert!(is_unc(Path::new(r"\\?\UNC\server\share\x")));
            assert!(!is_unc(Path::new(r"C:\x")));
            assert_eq!(detect_in(Path::new(r"\\server\share\x"), &env, probe), None);
            assert!(!asked.get());
        }
    }

    #[test]
    fn empty_path_is_not_cloud() {
        assert_eq!(detect(Path::new("")), None);
    }
}
