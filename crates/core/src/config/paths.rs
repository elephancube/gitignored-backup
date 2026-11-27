//! Path comparison helpers.
//!
//! Containment ("is A inside B?") is decided on the physical identity of the
//! deepest existing ancestors (volume + file index on Windows, device + inode
//! elsewhere), so junctions, symlinks, `subst` drives, 8.3 names and UNC
//! loopback shares (`\\localhost\C$\...`) cannot hide a nesting. A lexical
//! comparison (case folding on Windows / macOS, NFC, trailing dots and spaces
//! on Windows, `\\?\` prefixes, local UNC hosts mapped to drives) is always
//! applied as well; the result is "inside" if either method says so.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

/// Windows and macOS volumes are normally case-insensitive (ch.7). Other
/// platforms are not supported by the app; they compare case-sensitively.
pub(super) const CASE_INSENSITIVE: bool = cfg!(any(windows, target_os = "macos"));

/// Removes a Windows verbatim / device prefix: `\\?\C:\x` -> `C:\x`,
/// `\\?\UNC\srv\share` -> `\\srv\share`, `\\.\C:\x` -> `C:\x`.
pub(super) fn strip_verbatim(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\\.\")) {
        rest.to_owned()
    } else {
        s.to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathKind {
    Drive,
    Unc,
    Other,
}

fn kind_of(path: &Path) -> PathKind {
    if !cfg!(windows) {
        return PathKind::Other;
    }
    let s = strip_verbatim(&path.to_string_lossy());
    let b = s.as_bytes();
    let sep = |c: u8| c == b'/' || c == b'\\';
    if b.len() >= 2 && sep(b[0]) && sep(b[1]) {
        PathKind::Unc
    } else if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        PathKind::Drive
    } else {
        PathKind::Other
    }
}

/// `C:foo` (relative to the current folder of drive C): not a usable
/// absolute location. Windows only; elsewhere `C:foo` is a plain file name.
pub(super) fn is_drive_relative(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let s = path.to_string_lossy();
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || !(b[2] == b'\\' || b[2] == b'/'))
}

/// Normalizes one path component for comparison.
fn norm_part(p: &str, fold: bool) -> Option<String> {
    let p = if cfg!(windows) {
        // Windows ignores trailing dots and spaces (`p.` is `p`).
        p.trim_end_matches(['.', ' '])
    } else {
        p
    };
    if p.is_empty() {
        return None;
    }
    Some(if fold {
        p.nfc().collect::<String>().to_lowercase()
    } else {
        p.to_owned()
    })
}

fn is_local_unc_host(host: &str) -> bool {
    let h = host.to_lowercase();
    if matches!(h.as_str(), "localhost" | "." | "127.0.0.1" | "::1") {
        return true;
    }
    std::env::var("COMPUTERNAME").is_ok_and(|n| !n.is_empty() && n.to_lowercase() == h)
}

/// Splits into components: `.` and empty parts dropped (so trailing
/// separators vanish), `..` folds the previous part. `\` is a separator on
/// Windows (and in `\\?\` paths). A UNC path to this PC's own administrative
/// drive share (`\\localhost\C$\x`) is rewritten to `c:`/`x`.
pub(super) fn lexical_parts(path: &Path, fold: bool) -> Vec<String> {
    let original = path.to_string_lossy();
    let verbatim = original.starts_with(r"\\?\") || original.starts_with(r"\\.\");
    let s = strip_verbatim(&original);
    let bs_sep = cfg!(windows) || verbatim;
    let is_sep = |c: char| c == '/' || (bs_sep && c == '\\');
    let unc = bs_sep && {
        let mut it = s.chars();
        matches!((it.next(), it.next()), (Some(a), Some(b)) if is_sep(a) && is_sep(b))
    };
    let mut out: Vec<String> = Vec::new();
    for part in s.split(is_sep) {
        match part {
            "" => {}
            // The host `.` (as in `\.\C$`) is the local machine.
            "." if unc && out.is_empty() => out.push(".".to_owned()),
            "." => {}
            ".." => {
                // Never pop a drive designator such as `c:`.
                if out.last().is_some_and(|l| !l.ends_with(':')) {
                    out.pop();
                }
            }
            p => out.extend(norm_part(p, fold)),
        }
    }
    if unc && out.len() >= 2 {
        let share = out[1].as_bytes();
        if is_local_unc_host(&out[0])
            && share.len() == 2
            && share[0].is_ascii_alphabetic()
            && share[1] == b'$'
        {
            let drive = format!("{}:", share[0] as char);
            out.splice(0..2, [drive]);
        }
    }
    out
}

/// Splits `path` into its deepest existing ancestor (canonicalized: symlinks,
/// junctions and 8.3 names resolved) and the lexical rest. If nothing exists,
/// returns the cleaned path and no tail, with `found == false`.
fn split_existing(path: &Path) -> (PathBuf, Vec<OsString>, bool) {
    let plain = PathBuf::from(strip_verbatim(&path.to_string_lossy()));
    let abs = if plain.is_absolute() {
        plain
    } else {
        std::env::current_dir()
            .map(|c| c.join(&plain))
            .unwrap_or(plain)
    };
    let mut clean = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    clean.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_))
                ) {
                    clean.pop();
                }
            }
            other => clean.push(other.as_os_str()),
        }
    }
    let mut existing = clean.clone();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&existing) {
            tail.reverse();
            return (canon, tail, true);
        }
        match existing.file_name().map(OsString::from) {
            Some(name) => {
                tail.push(name);
                existing.pop();
            }
            None => return (clean, Vec::new(), false),
        }
    }
}

/// Physical identity of a file or folder: (volume, file index) / (dev, ino).
type FileId = (u64, u64);

#[cfg(unix)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000; // needed to open folders
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    // SAFETY: `info` is a plain-data out parameter and the handle is valid for
    // the duration of the call (owned by `f`).
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut info) };
    (ok != 0).then(|| {
        (
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path) -> Option<FileId> {
    None
}

/// Result of a containment test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Within {
    Yes,
    No,
    /// Could not be decided: one side cannot be resolved physically and the
    /// two spellings are of different kinds (UNC vs drive letter).
    Uncertain,
}

/// A path resolved once (identities are plain numbers, no open handles), so
/// that many comparisons stay cheap.
pub(super) struct Resolved {
    /// Lexical key of the canonicalized path.
    pub lex: Vec<String>,
    /// Identities of the deepest existing ancestor (index 0) and all its
    /// ancestors. Empty if the identity could not be read.
    ids: Vec<FileId>,
    /// Normalized components below the deepest existing ancestor.
    tail: Vec<String>,
    kind: PathKind,
}

impl Resolved {
    pub(super) fn new(path: &Path, fold: bool) -> Self {
        let (base, tail_os, found) = split_existing(path);
        let mut full = base.clone();
        full.extend(&tail_os);
        let lex = lexical_parts(&full, fold);
        let tail = tail_os
            .iter()
            .filter_map(|c| norm_part(&c.to_string_lossy(), fold))
            .collect();
        let ids = if found && file_id(&base).is_some() {
            base.ancestors().filter_map(file_id).collect()
        } else {
            Vec::new()
        };
        Self {
            lex,
            ids,
            tail,
            kind: kind_of(path),
        }
    }

    /// Whether `self` is `outer` or lies below it.
    pub(super) fn within(&self, outer: &Resolved) -> Within {
        if is_within(&self.lex, &outer.lex) {
            return Within::Yes;
        }
        if !self.ids.is_empty() && !outer.ids.is_empty() {
            let physical = if outer.tail.is_empty() {
                self.ids.contains(&outer.ids[0])
            } else {
                // `outer` does not exist, so `self` can only be inside it by
                // sharing its deepest existing ancestor and its tail.
                self.ids[0] == outer.ids[0] && is_within(&self.tail, &outer.tail)
            };
            return if physical { Within::Yes } else { Within::No };
        }
        if self.kind != outer.kind && (self.kind == PathKind::Unc || outer.kind == PathKind::Unc) {
            Within::Uncertain
        } else {
            Within::No
        }
    }
}

/// Comparison key of a path (lexical, after canonicalizing what exists).
pub(super) fn key(path: &Path, fold: bool) -> Vec<String> {
    Resolved::new(path, fold).lex
}

/// `inner` is `outer` or lies below it.
pub(super) fn is_within(inner: &[String], outer: &[String]) -> bool {
    inner.len() >= outer.len() && inner[..outer.len()] == *outer
}

pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    key(a, CASE_INSENSITIVE) == key(b, CASE_INSENSITIVE)
}
