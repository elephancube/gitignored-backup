//! Restore from a backup destination (spec ch. 9 and 11.14).
//!
//! Three steps, mirroring planner / copier:
//!
//! 1. [`open_backup`]: read `backup.json` (any owner: backups of other PCs are
//!    restore-only for this one) and the manifest, falling back to a
//!    read-only listing of the destination when the manifest is missing or
//!    corrupt. Returns a tree model ([`OpenedBackup`]): the current files and,
//!    per file, the previous versions in `versions/` and the moved-aside
//!    copies in `deleted/`.
//! 2. [`plan_restore`] (or [`plan_bulk_restore`] for "restore everything after
//!    `git clone`"): decides, per selected file, where it goes and what to do
//!    ([`ItemAction`]), including whether an existing target is identical.
//! 3. [`execute_restore`]: carries out the plan with the user's answers to
//!    the conflicts ([`Decisions`]) and returns a serializable
//!    [`RestoreReport`]. Every item is re-derived from the opened backup and
//!    re-checked: a plan is never trusted on its own.
//!
//! Guarantees:
//!
//! - The destination is only read, never written (no lock, no identity
//!   repair, no manifest rebuild saved). Links at the destination are never
//!   followed (files are opened without following links and every folder on
//!   the way is checked) and the app's temp files there are ignored.
//! - Nothing at the restore target is ever deleted. A file that is
//!   overwritten (policy or decision "overwrite") is first renamed to
//!   `<stem>.before-restore-<YYYYMMDD-HHMMSS><ext>` next to it.
//! - Every file is written to `.<name>.<uuid>.restore.gbtmp` next to the
//!   target, fsynced, given its modified time and permissions, and renamed
//!   into place without replacing anything. Encrypted files are decrypted into
//!   that temp file and renamed only after the whole file authenticated.
//! - Nothing is written outside the target folder, through a link, or into a
//!   `.git` or management folder: names are checked as text (including
//!   Git's NTFS / HFS aliases) and every existing folder on the way is
//!   resolved to its real path (8.3 short names, junctions) and checked.

mod exec;
mod open;
mod plan;
#[cfg(test)]
mod tests;

use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use exec::{
    ConflictDecision, Decisions, ItemReport, RestoreContext, RestoreCounts, RestoreFatal,
    RestoreKey, RestoreOutcome, RestoreProgress, RestoreReport, RestoreStatus, RestoreWarning,
    execute_restore,
};
pub use open::{
    ActiveLock, FileNode, HistoryFile, ManifestStatus, OpenError, OpenWarning, OpenedBackup,
    StoredFile, open_backup,
};
pub use plan::{
    ItemAction, PlanCounts, PlanError, RestoreError, RestoreItem, RestorePlan, RestorePoint,
    SameBasis, Sameness, SelectedFile, Selection, TargetState, plan_bulk_restore, plan_restore,
};

use crate::dest::{META_DIR_NAME, TEMP_SUFFIX};

/// Marker of the name an overwritten local file is kept under:
/// `<stem>.before-restore-<YYYYMMDD-HHMMSS>[-N]<ext>`.
pub const BEFORE_RESTORE_MARKER: &str = ".before-restore-";

/// Infix of restore temp files: `.<name>.<32 hex>.restore.gbtmp`.
pub const RESTORE_TEMP_INFIX: &str = ".restore";

/// Modified times within this many nanoseconds count as equal (the 2 s
/// tolerance of spec 11.5).
pub const MTIME_TOLERANCE_NS: i64 = 2_000_000_000;

/// `base` joined with the `/`-separated relative path `rel`.
pub(crate) fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
    }
    p
}

/// Nanoseconds since the UNIX epoch (negative before it), clamped.
pub(crate) fn system_time_ns(t: SystemTime) -> i64 {
    let ns = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Inverse of [`system_time_ns`].
pub(crate) fn ns_to_system_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

pub(crate) fn mtime_ns_of(md: &Metadata) -> i64 {
    md.modified().map(system_time_ns).unwrap_or(0)
}

/// Opens `path` for reading without following a link at its last component
/// (`O_NOFOLLOW`; Windows `FILE_FLAG_OPEN_REPARSE_POINT`, so a link is
/// opened as itself and then refused by the caller's `is_file` check).
pub(crate) fn open_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = File::options();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(path)
}

/// Why a stored copy could not be opened.
pub(crate) enum SourceOpen {
    Missing,
    /// A link, or not a regular file, somewhere on the way.
    NotAFile(String),
    Io(io::Error),
}

/// Opens the stored copy `rel` below `base` (the project folder): every
/// folder on the way must be a real folder (no link or junction), the file
/// must be a regular file, it is opened without following links, and the
/// opened handle must be the file that was checked (same size and time).
pub(crate) fn open_source(base: &Path, rel: &str) -> Result<(File, Metadata), SourceOpen> {
    let segs: Vec<&str> = rel.split('/').collect();
    let mut p = base.to_path_buf();
    for seg in &segs[..segs.len().saturating_sub(1)] {
        p.push(seg);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(SourceOpen::NotAFile(format!("{seg} is a link")));
            }
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(SourceOpen::Missing),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(SourceOpen::Missing),
            Err(e) => return Err(SourceOpen::Io(e)),
        }
    }
    let path = join_rel(base, rel);
    let checked = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(SourceOpen::NotAFile("the stored copy is a link".into()));
        }
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err(SourceOpen::NotAFile("not a regular file".into())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(SourceOpen::Missing),
        Err(e) => return Err(SourceOpen::Io(e)),
    };
    let file = match open_nofollow(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(SourceOpen::Missing),
        Err(e) => return Err(SourceOpen::Io(e)),
    };
    let opened = file.metadata().map_err(SourceOpen::Io)?;
    if !opened.is_file()
        || opened.len() != checked.len()
        || mtime_ns_of(&opened) != mtime_ns_of(&checked)
    {
        return Err(SourceOpen::NotAFile(
            "the stored copy changed while it was opened".into(),
        ));
    }
    Ok((file, opened))
}

/// True when the regular file at `path` starts with an age v1 header. Never
/// follows a link; any error gives `false`.
pub(crate) fn looks_like_age_file(path: &Path) -> bool {
    use std::io::Read;
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {}
        _ => return false,
    }
    let Ok(mut f) = open_nofollow(path) else {
        return false;
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let want = crate::crypto::AGE_HEADER_PREFIX;
    let mut buf = vec![0u8; want.len()];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(m) => n += m,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    n == want.len() && buf == want
}

/// Code points HFS+ ignores in names (as Git's `is_hfs_dotgit` does): a name
/// with them inserted is the same name to the file system.
fn is_hfs_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
    )
}

/// True for a name component that is, or may be an alias of, `.git` or the
/// management folder: compared case-insensitively after removing HFS
/// ignorable code points, an NTFS stream suffix (`:...`) and trailing dots
/// and spaces; also Git's NTFS short-name form `git~N` (Git's
/// `is_ntfs_dotgit`).
pub(crate) fn is_protected_segment(seg: &str) -> bool {
    let cleaned: String = seg.chars().filter(|c| !is_hfs_ignorable(*c)).collect();
    let base = cleaned.split(':').next().unwrap_or("");
    let base = base.trim_end_matches(['.', ' ']).to_lowercase();
    if base == ".git" || base == META_DIR_NAME.to_lowercase() {
        return true;
    }
    match base.strip_prefix("git~") {
        Some(d) => !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// `.<name>.<32 hex>.restore.gbtmp`: where a restored file is written before
/// it is renamed into place. Long names are shortened (at a character
/// boundary) so the temp name stays below 255 units.
pub(crate) fn restore_temp_name(name: &str) -> String {
    let mut end = name.len().min(190);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        ".{}.{}{RESTORE_TEMP_INFIX}{TEMP_SUFFIX}",
        &name[..end],
        uuid::Uuid::new_v4().simple()
    )
}

/// True only for names made by [`restore_temp_name`].
pub(crate) fn is_restore_temp_name(name: &str) -> bool {
    let Some(inner) = name
        .strip_prefix('.')
        .and_then(|s| s.strip_suffix(TEMP_SUFFIX))
        .and_then(|s| s.strip_suffix(RESTORE_TEMP_INFIX))
    else {
        return false;
    };
    let Some((stem, id)) = inner.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The project and management folders are still readable (used to tell
/// "destination unreachable" from a single missing file).
pub(crate) fn dest_reachable(project_dir: &Path, meta_dir: &Path) -> Result<(), String> {
    fs::read_dir(project_dir).map_err(|e| e.to_string())?;
    match fs::metadata(meta_dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err("the management folder is not a folder".into()),
        Err(e) => Err(e.to_string()),
    }
}
