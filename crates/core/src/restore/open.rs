//! Opening a backup for restore: identity, manifest (or a read-only listing)
//! and the history in `versions/` and `deleted/` (spec 11.4, 11.7, 11.14).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::Serialize;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

use super::{MTIME_TOLERANCE_NS, join_rel, looks_like_age_file, mtime_ns_of};
use crate::crypto::{IDENTITY_BACKUP_FILE, IDENTITY_FILE};
use crate::dest::{
    self, BackupIdentity as DestIdentity, DestError, LOCK_FILE_NAME, LOCK_STALE_SECS, LockInfo,
    META_DIR_NAME, is_temp_name, verbatim_path,
};
use crate::manifest::{
    JUNK_FILE_NAMES, Manifest, ManifestEntry, normalize_path, rebuild_from_dest,
};
use crate::planner::{DELETED_DIR, ENCRYPTED_SUFFIX, VERSIONS_DIR, extension};

/// Largest lock file read to tell whether a backup is running.
const MAX_LOCK_BYTES: u64 = 64 * 1024;

/// Why a backup could not be opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpenError {
    /// The project or management folder (or `backup.json`) cannot be read:
    /// NAS disconnected, cloud client stopped, permissions ...
    #[error("the backup cannot be read: {message}")]
    Unreachable { message: String },
    /// No `backup.json`: not a backup made by this app.
    #[error("not a backup folder (no .gitignored-backup/backup.json)")]
    NotABackup,
    /// `backup.json` could be read but is invalid.
    #[error("backup.json is invalid: {message}")]
    Corrupt { message: String },
}

/// Where the list of current files came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManifestStatus {
    /// `manifest.json` was read.
    Loaded,
    /// `manifest.json` was missing or invalid; the current files were listed
    /// from the destination (read-only, nothing saved). Sizes are those of
    /// the stored files, and `.age` files are taken as encrypted only when
    /// they start with an age header.
    Listed { reason: String },
}

/// Something `open_backup` skipped; the rest is usable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpenWarning {
    /// A folder under the destination could not be listed.
    UnreadableDir { path: String, error: String },
    /// A name that cannot be restored (not UTF-8, invalid as a path, ...).
    InvalidName { name: String, reason: String },
    /// A note from listing the destination without a manifest.
    Listing { detail: String },
}

/// A backup run that seems to be in progress (a fresh lock file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveLock {
    pub host: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
}

/// The current copy of a file (from the manifest, or from the listing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredFile {
    /// Name at the destination, relative to the project folder (as on disk).
    pub stored_name: String,
    /// Name to write at the restore target, relative to it: the stored name
    /// without `.age` (the original on-disk spelling, not re-normalized).
    pub target_name: String,
    /// Plaintext size of the source when it was backed up, if known.
    pub size: Option<u64>,
    /// Modified time the restored file gets (the source's, ns).
    pub mtime_ns: i64,
    pub encrypted: bool,
    /// Manifest hash (`k1:` keyed for encrypted files), if recorded.
    pub hash: Option<String>,
    /// Size of the stored file; `None` when it is missing or not a regular
    /// file at the destination (then it cannot be restored).
    pub stored_size: Option<u64>,
    /// Modified time of the stored file itself.
    pub stored_mtime_ns: Option<i64>,
    /// The stored file differs from what the manifest recorded for it
    /// (`dest_size` / `dest_mtime_ns`, 2 s tolerance), e.g. after an
    /// interrupted run: the record's size and time are not trusted (`size` is
    /// `None`, `mtime_ns` is the stored file's).
    pub stale: bool,
    /// Set when `encrypted` was inferred (listing without a manifest: an
    /// `.age` name with an age header): the name to restore the stored file
    /// under, as it is, if it turns out not to be this backup's encryption.
    pub plain_name: Option<String>,
}

/// A previous version (`versions/`) or a moved-aside copy (`deleted/`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryFile {
    /// Identifier for [`super::RestorePoint`], unique per file: for versions
    /// the file name (`YYYYMMDD-HHMMSS[-N][.ext]`), for moved-aside copies
    /// `<run folder>/<file name>` (`YYYY-MM-DD_HHMMSS[-N]/x.env.age`).
    pub id: String,
    /// Order within the same second (the `-N` of the version name or of the
    /// run folder; 1 without one).
    pub seq: u32,
    /// See [`StoredFile::plain_name`].
    pub plain_name: Option<String>,
    /// The stamp as local date and time (`YYYY-MM-DDTHH:MM:SS`, no offset:
    /// stamps are the PC's local time).
    pub taken_at: String,
    /// Path of the stored copy relative to the management folder.
    pub rel_path: String,
    /// Name to write at the restore target (see [`StoredFile::target_name`]).
    pub target_name: String,
    pub stored_size: u64,
    /// Modified time of the stored copy (the copier gives stored files the
    /// source's modified time and moves keep it).
    pub mtime_ns: i64,
    pub encrypted: bool,
}

/// One file of the tree: its current copy and its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileNode {
    /// NFC path relative to the target folder (the manifest `path`).
    pub path: String,
    pub current: Option<StoredFile>,
    /// Newest first.
    pub versions: Vec<HistoryFile>,
    /// Newest first.
    pub deleted: Vec<HistoryFile>,
}

/// An opened backup: everything the restore UI shows.
#[derive(Debug, Clone, Serialize)]
pub struct OpenedBackup {
    /// `<dest_root>/<project_name>`.
    pub project_dir: PathBuf,
    /// `<project_dir>/.gitignored-backup`.
    pub meta_dir: PathBuf,
    /// `backup.json`. `owner_id` may be another PC's.
    pub identity: DestIdentity,
    /// The recipient pinned in the local setting, if any; unlocking for
    /// restore must match it.
    pub pinned_recipient: Option<String>,
    pub manifest: ManifestStatus,
    /// An identity file exists (encrypted files can be restored with the
    /// passphrase).
    pub encryption_set_up: bool,
    /// A backup run seemed to be in progress when the backup was opened.
    pub backup_in_progress: Option<ActiveLock>,
    pub warnings: Vec<OpenWarning>,
    /// Sorted by path.
    pub files: Vec<FileNode>,
}

impl OpenedBackup {
    /// The node for `path` (NFC-normalized before lookup).
    pub fn file(&self, path: &str) -> Option<&FileNode> {
        let path = normalize_path(path).ok()?;
        self.files
            .binary_search_by(|f| f.path.as_str().cmp(&path))
            .ok()
            .map(|i| &self.files[i])
    }

    /// Whether any current file is encrypted.
    pub fn has_encrypted_files(&self) -> bool {
        self.files
            .iter()
            .any(|f| f.current.as_ref().is_some_and(|c| c.encrypted))
    }
}

/// Open the backup in `project_dir` (`<dest_root>/<project_name>`) for
/// restore. Reads only: nothing at the destination is written, the lock is
/// not taken. `pinned_recipient` is the recipient pinned in the local setting
/// (when there is one), checked when the identity is unlocked.
pub fn open_backup(
    project_dir: &Path,
    pinned_recipient: Option<&str>,
) -> Result<OpenedBackup, OpenError> {
    let meta_dir = project_dir.join(META_DIR_NAME);
    let unreachable = |e: &dyn std::fmt::Display| OpenError::Unreachable {
        message: e.to_string(),
    };
    match fs::metadata(project_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(OpenError::NotABackup),
        Err(e) => return Err(unreachable(&e)),
    }
    let identity = match dest::read_identity(&meta_dir) {
        Ok(Some(id)) => id,
        Ok(None) => return Err(OpenError::NotABackup),
        Err(DestError::Io(e)) => return Err(unreachable(&e)),
        Err(e) => {
            return Err(OpenError::Corrupt {
                message: e.to_string(),
            });
        }
    };

    let mut warnings = Vec::new();
    let (manifest, status) =
        load_or_list(project_dir, &meta_dir, identity.backup_id, &mut warnings)?;
    let verbatim_project = verbatim_path(project_dir);
    let verbatim_meta = verbatim_path(&meta_dir);

    let mut nodes: BTreeMap<String, FileNode> = BTreeMap::new();
    let listed = !matches!(status, ManifestStatus::Loaded) || manifest.is_rebuilt();
    for e in manifest.iter() {
        let current = current_copy(e, &verbatim_project, listed);
        let path = if current.encrypted == e.encrypted {
            e.path.clone()
        } else {
            // A listed `x.age` recognized as encrypted: its path is `x`.
            match normalize_path(&current.target_name) {
                Ok(p) => p,
                Err(err) => {
                    warnings.push(OpenWarning::InvalidName {
                        name: e.stored_name.clone(),
                        reason: err.to_string(),
                    });
                    continue;
                }
            }
        };
        if nodes.contains_key(&path) {
            // `x` and an encrypted-looking `x.age` both listed: keep the first.
            warnings.push(OpenWarning::InvalidName {
                name: e.stored_name.clone(),
                reason: format!("another stored file is already restored as {path:?}"),
            });
            continue;
        }
        nodes.insert(
            path.clone(),
            FileNode {
                path,
                current: Some(current),
                versions: Vec::new(),
                deleted: Vec::new(),
            },
        );
    }

    let mut history = History {
        nodes: &mut nodes,
        warnings: &mut warnings,
    };
    history.scan_versions(&verbatim_meta.join(VERSIONS_DIR));
    history.scan_deleted(&verbatim_meta.join(DELETED_DIR));

    let mut files: Vec<FileNode> = nodes.into_values().collect();
    for f in &mut files {
        f.versions
            .sort_by_key(|h| std::cmp::Reverse(history_key(h)));
        f.deleted.sort_by_key(|h| std::cmp::Reverse(history_key(h)));
    }

    let encryption_set_up = [IDENTITY_FILE, IDENTITY_BACKUP_FILE]
        .iter()
        .any(|n| fs::symlink_metadata(meta_dir.join(n)).is_ok_and(|m| m.is_file()));

    Ok(OpenedBackup {
        project_dir: project_dir.to_path_buf(),
        meta_dir: meta_dir.clone(),
        identity,
        pinned_recipient: pinned_recipient.map(str::to_owned),
        manifest: status,
        encryption_set_up,
        backup_in_progress: active_lock(&meta_dir, OffsetDateTime::now_utc()),
        warnings,
        files,
    })
}

/// Sort key of a history entry: stamp time, then collision number, then id.
fn history_key(h: &HistoryFile) -> (String, u32, String) {
    (h.taken_at.clone(), h.seq, h.id.clone())
}

/// The manifest, or a read-only listing of the destination.
fn load_or_list(
    project_dir: &Path,
    meta_dir: &Path,
    backup_id: Uuid,
    warnings: &mut Vec<OpenWarning>,
) -> Result<(Manifest, ManifestStatus), OpenError> {
    use crate::manifest::ManifestError as E;
    let reason = match Manifest::load(meta_dir, backup_id) {
        Ok(Some(m)) => return Ok((m, ManifestStatus::Loaded)),
        Ok(None) => "manifest.json is missing".to_string(),
        // An I/O error is not corruption (spec 11.3): the destination is
        // probably not reachable right now.
        Err(E::Io(e)) => {
            return Err(OpenError::Unreachable {
                message: e.to_string(),
            });
        }
        Err(e) => e.to_string(),
    };
    let rebuilt = rebuild_from_dest(project_dir, backup_id, "restore").map_err(|e| {
        OpenError::Unreachable {
            message: e.to_string(),
        }
    })?;
    warnings.extend(rebuilt.warnings.into_iter().map(|w| OpenWarning::Listing {
        detail: format!("{w:?}"),
    }));
    Ok((rebuilt.manifest, ManifestStatus::Listed { reason }))
}

/// The current copy of a manifest entry, with the stored file's metadata.
/// For a listed (or rebuilt) entry, an unencrypted `x.age` that starts with an
/// age header is taken as the encrypted copy of `x`.
fn current_copy(e: &ManifestEntry, project: &Path, listed: bool) -> StoredFile {
    let stored_path = join_rel(project, &e.stored_name);
    let md = fs::symlink_metadata(&stored_path)
        .ok()
        .filter(|m| m.is_file());
    let stored_mtime_ns = md.as_ref().map(mtime_ns_of);
    let mut encrypted = e.encrypted;
    let mut size = Some(e.size);
    let mut mtime_ns = e.mtime_ns;
    let mut plain_name = None;
    let mut stale = false;
    if listed && !encrypted {
        // Listed sizes / times are the stored file's own.
        if let Some(m) = &md {
            mtime_ns = mtime_ns_of(m);
            size = Some(m.len());
        }
        if e.stored_name.ends_with(ENCRYPTED_SUFFIX)
            && e.stored_name.len() > ENCRYPTED_SUFFIX.len()
            && looks_like_age_file(&stored_path)
        {
            encrypted = true;
            size = None;
            plain_name = Some(e.stored_name.clone());
        }
    } else if let Some(m) = &md {
        // The stored file must still be the one the record describes.
        let size_differs = e.dest_size.is_some_and(|s| s != m.len());
        let time_differs = e.dest_mtime_ns.is_some_and(|t| {
            t.saturating_sub(mtime_ns_of(m)).unsigned_abs() > MTIME_TOLERANCE_NS.unsigned_abs()
        });
        if size_differs || time_differs {
            stale = true;
            size = if encrypted { None } else { Some(m.len()) };
            mtime_ns = mtime_ns_of(m);
        }
    }
    let target_name = if encrypted {
        e.stored_name
            .strip_suffix(ENCRYPTED_SUFFIX)
            .unwrap_or(&e.stored_name)
            .to_string()
    } else {
        e.stored_name.clone()
    };
    StoredFile {
        stored_name: e.stored_name.clone(),
        target_name,
        size,
        mtime_ns,
        encrypted,
        // A stale record's hash describes another file.
        hash: if stale { None } else { e.hash.clone() },
        stored_size: md.map(|m| m.len()),
        stored_mtime_ns,
        stale,
        plain_name,
    }
}

/// A fresh lock file (heartbeat within [`LOCK_STALE_SECS`]): a backup run is
/// probably writing right now. Read only.
fn active_lock(meta_dir: &Path, now: OffsetDateTime) -> Option<ActiveLock> {
    let path = meta_dir.join(LOCK_FILE_NAME);
    let md = fs::symlink_metadata(&path).ok()?;
    if !md.is_file() || md.len() > MAX_LOCK_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .ok()?
        .take(MAX_LOCK_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let info: LockInfo = serde_json::from_slice(&bytes).ok()?;
    let age = (now - info.heartbeat_at).whole_seconds();
    (age < LOCK_STALE_SECS && age > -LOCK_STALE_SECS).then_some(ActiveLock {
        host: info.host,
        started_at: info.started_at,
    })
}

pub(crate) fn backup_in_progress(meta_dir: &Path) -> Option<ActiveLock> {
    active_lock(meta_dir, OffsetDateTime::now_utc())
}

fn is_junk(name: &str) -> bool {
    JUNK_FILE_NAMES.iter().any(|j| j.eq_ignore_ascii_case(name))
}

/// The UTF-8 entries of a folder, sorted, without links (never followed),
/// temp files or OS junk files. `None` (with a warning) when it cannot be
/// listed; a missing folder gives an empty list.
fn list_dir(
    dir: &Path,
    shown: &str,
    warnings: &mut Vec<OpenWarning>,
) -> Option<Vec<(String, fs::FileType, PathBuf)>> {
    let iter = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(e) => {
            warnings.push(OpenWarning::UnreadableDir {
                path: shown.to_string(),
                error: e.to_string(),
            });
            return None;
        }
    };
    let mut out = Vec::new();
    for entry in iter {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warnings.push(OpenWarning::UnreadableDir {
                    path: shown.to_string(),
                    error: e.to_string(),
                });
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            warnings.push(OpenWarning::InvalidName {
                name: entry.file_name().to_string_lossy().into_owned(),
                reason: "not valid Unicode".into(),
            });
            continue;
        };
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || (ft.is_file() && (is_temp_name(&name) || is_junk(&name))) {
            continue;
        }
        out.push((name, ft, entry.path()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Some(out)
}

/// `YYYYMMDD-HHMMSS` -> date and time.
pub(crate) fn parse_version_stamp(s: &str) -> Option<PrimitiveDateTime> {
    let b = s.as_bytes();
    if b.len() != 15 || b[8] != b'-' {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    make_time(
        digits(0..4)?,
        digits(4..6)?,
        digits(6..8)?,
        digits(9..11)?,
        digits(11..13)?,
        digits(13..15)?,
    )
}

/// `YYYY-MM-DD_HHMMSS` -> date and time.
pub(crate) fn parse_deleted_stamp(s: &str) -> Option<PrimitiveDateTime> {
    let b = s.as_bytes();
    if b.len() != 17 || b[4] != b'-' || b[7] != b'-' || b[10] != b'_' {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    make_time(
        digits(0..4)?,
        digits(5..7)?,
        digits(8..10)?,
        digits(11..13)?,
        digits(13..15)?,
        digits(15..17)?,
    )
}

fn make_time(y: u32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<PrimitiveDateTime> {
    let month = Month::try_from(u8::try_from(mo).ok()?).ok()?;
    let date =
        Date::from_calendar_date(i32::try_from(y).ok()?, month, u8::try_from(d).ok()?).ok()?;
    let time = Time::from_hms(
        u8::try_from(h).ok()?,
        u8::try_from(mi).ok()?,
        u8::try_from(s).ok()?,
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, time))
}

fn format_local(t: PrimitiveDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// A `-N` collision suffix (N 竕･ 2, no leading zero) at the end of `s`:
/// `(s without it, N)`.
fn split_suffix(s: &str) -> Option<(&str, u32)> {
    let (stem, d) = s.rsplit_once('-')?;
    if d.is_empty() || d.starts_with('0') || !d.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: u32 = d.parse().ok()?;
    (n >= 2).then_some((stem, n))
}

/// A version file name `YYYYMMDD-HHMMSS[-N][.ext]` (as made by
/// `planner::version_path` and the copier's collision suffix):
/// `(stamp, N, ext)`.
pub(crate) fn parse_version_name(name: &str) -> Option<(&str, u32, &str)> {
    if name.len() < 15 || !name.is_char_boundary(15) {
        return None;
    }
    let (stamp, rest) = name.split_at(15);
    parse_version_stamp(stamp)?;
    let (n, ext) = match rest.strip_prefix('-') {
        Some(r) => {
            let digits = r.find('.').unwrap_or(r.len());
            let (_, n) = split_suffix(&format!("x-{}", &r[..digits]))?;
            (n, &r[digits..])
        }
        None => (1, rest),
    };
    (ext.is_empty() || (ext.starts_with('.') && !ext[1..].contains('.') && ext.len() > 1))
        .then_some((stamp, n, ext))
}

/// A `deleted/` run folder name: `YYYY-MM-DD_HHMMSS`, or `YYYY-MM-DD_HHMMSS-N`
/// (N ≥ 2) when an earlier run of the same second already used a name (spec
/// 11.7): `(time, N)`.
pub(crate) fn parse_run_folder(name: &str) -> Option<(PrimitiveDateTime, u32)> {
    if let Some(t) = parse_deleted_stamp(name) {
        return Some((t, 1));
    }
    let (stamp, n) = split_suffix(name)?;
    Some((parse_deleted_stamp(stamp)?, n))
}

struct History<'a> {
    nodes: &'a mut BTreeMap<String, FileNode>,
    warnings: &'a mut Vec<OpenWarning>,
}

impl History<'_> {
    fn node(&mut self, path: &str) -> &mut FileNode {
        self.nodes
            .entry(path.to_string())
            .or_insert_with(|| FileNode {
                path: path.to_string(),
                current: None,
                versions: Vec::new(),
                deleted: Vec::new(),
            })
    }

    /// The on-disk spelling to restore `path` under: the current copy's if
    /// there is one, else `fallback`.
    fn target_name_for(&self, path: &str, fallback: &str) -> String {
        self.nodes
            .get(path)
            .and_then(|n| n.current.as_ref())
            .map(|c| c.target_name.clone())
            .unwrap_or_else(|| fallback.to_string())
    }

    fn invalid(&mut self, name: &str, reason: impl Into<String>) {
        self.warnings.push(OpenWarning::InvalidName {
            name: name.to_string(),
            reason: reason.into(),
        });
    }

    /// `versions/<path>/<stamp>[-N]<ext>`: every folder below `versions/`
    /// may hold the versions of the file with its relative path (and, in the
    /// rare case of spec 11.5, the folders of files below a folder of the same
    /// name).
    fn scan_versions(&mut self, root: &Path) {
        let mut stack = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, rel)) = stack.pop() {
            let shown = if rel.is_empty() {
                VERSIONS_DIR.to_string()
            } else {
                format!("{VERSIONS_DIR}/{rel}")
            };
            let Some(entries) = list_dir(&dir, &shown, self.warnings) else {
                continue;
            };
            for (name, ft, full) in entries {
                if ft.is_dir() {
                    let sub = if rel.is_empty() {
                        name
                    } else {
                        format!("{rel}/{name}")
                    };
                    stack.push((full, sub));
                    continue;
                }
                if !ft.is_file() || rel.is_empty() {
                    continue;
                }
                let Some((stamp, n, ext)) = parse_version_name(&name) else {
                    continue;
                };
                let Some(taken) = parse_version_stamp(stamp) else {
                    continue;
                };
                let path = match normalize_path(&rel) {
                    Ok(p) => p,
                    Err(e) => {
                        self.invalid(&format!("{shown}/{name}"), e.to_string());
                        continue;
                    }
                };
                // The extension comes from the stored name: `.age` for an
                // encrypted copy. Only a source that itself ends in `.age` is
                // ambiguous; then the header decides (inferred).
                let ambiguous = extension(&path) == ENCRYPTED_SUFFIX;
                let encrypted =
                    ext == ENCRYPTED_SUFFIX && (!ambiguous || looks_like_age_file(&full));
                let Ok(md) = fs::symlink_metadata(&full) else {
                    continue;
                };
                let target_name = self.target_name_for(&path, &rel);
                let plain_name = (encrypted && ambiguous).then(|| target_name.clone());
                self.node(&path).versions.push(HistoryFile {
                    id: name.clone(),
                    seq: n,
                    plain_name,
                    taken_at: format_local(taken),
                    rel_path: format!("{shown}/{name}"),
                    target_name,
                    stored_size: md.len(),
                    mtime_ns: mtime_ns_of(&md),
                    encrypted,
                });
            }
        }
    }

    /// `deleted/<YYYY-MM-DD_HHMMSS>[-N]/<stored_name>`. Names below a run
    /// folder are taken literally (the copier never alters them; a collision
    /// goes to a sibling run folder `-N`).
    fn scan_deleted(&mut self, root: &Path) {
        let Some(runs) = list_dir(root, DELETED_DIR, self.warnings) else {
            return;
        };
        for (run, ft, full) in runs {
            if !ft.is_dir() {
                continue;
            }
            let Some((taken, seq)) = parse_run_folder(&run) else {
                continue;
            };
            let mut stack = vec![(full, String::new())];
            while let Some((dir, rel)) = stack.pop() {
                let shown = if rel.is_empty() {
                    format!("{DELETED_DIR}/{run}")
                } else {
                    format!("{DELETED_DIR}/{run}/{rel}")
                };
                let Some(entries) = list_dir(&dir, &shown, self.warnings) else {
                    continue;
                };
                for (name, ft, full) in entries {
                    let stored = if rel.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel}/{name}")
                    };
                    if ft.is_dir() {
                        stack.push((full, stored));
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }
                    let rel_path = format!("{shown}/{name}");
                    // Without a manifest record, `x.age` is the encrypted copy
                    // of `x` only when it starts with an age header (inferred).
                    let encrypted = stored.len() > ENCRYPTED_SUFFIX.len()
                        && stored.ends_with(ENCRYPTED_SUFFIX)
                        && looks_like_age_file(&full);
                    let target = if encrypted {
                        stored[..stored.len() - ENCRYPTED_SUFFIX.len()].to_string()
                    } else {
                        stored.clone()
                    };
                    let path = match normalize_path(&target) {
                        Ok(p) => p,
                        Err(e) => {
                            self.invalid(&rel_path, e.to_string());
                            continue;
                        }
                    };
                    let Ok(md) = fs::symlink_metadata(&full) else {
                        continue;
                    };
                    let target_name = self.target_name_for(&path, &target);
                    self.node(&path).deleted.push(HistoryFile {
                        id: format!("{run}/{name}"),
                        seq,
                        plain_name: encrypted.then(|| stored.clone()),
                        taken_at: format_local(taken),
                        rel_path,
                        target_name,
                        stored_size: md.len(),
                        mtime_ns: mtime_ns_of(&md),
                        encrypted,
                    });
                }
            }
        }
    }
}
