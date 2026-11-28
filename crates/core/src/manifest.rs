//! Manifest of backed-up files stored at the destination (`<meta>/manifest.json`).
//! See docs/spec.md 11.4 and 11.8.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::dest::{
    Clock, FORMAT_VERSION, MANIFEST_FILE_NAME, META_DIR_NAME, SystemClock, atomic_write,
    is_meta_dir_name, is_temp_name, verbatim_path,
};

/// Save every this many changes ...
pub const CHECKPOINT_CHANGES: u32 = 1_000;
/// ... or after this many seconds since the last save.
pub const CHECKPOINT_SECS: u64 = 30;
/// OS junk files that `rebuild_from_dest` never records (compared case-insensitively).
pub const JUNK_FILE_NAMES: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("manifest.json is corrupt: {0}")]
    Corrupt(#[from] serde_json::Error),
    #[error("unsupported manifest format version {0}")]
    UnsupportedFormat(u32),
    #[error("manifest backup_id mismatch: expected {expected}, found {found}")]
    BackupIdMismatch { expected: Uuid, found: Uuid },
    #[error("invalid manifest path {path:?}: {reason}")]
    InvalidPath { path: String, reason: &'static str },
    #[error("invalid stored_name {stored_name:?}: {reason}")]
    InvalidStoredName {
        stored_name: String,
        reason: &'static str,
    },
    #[error(
        "stored_name {stored_name:?} does not match path {path:?} (must be the path, or the path + \".age\" when encrypted)"
    )]
    StoredNameMismatch { path: String, stored_name: String },
    #[error("stored_name {stored_name:?} is already used by {existing_path:?}")]
    DuplicateStoredName {
        stored_name: String,
        existing_path: String,
    },
    #[error("duplicate path {0:?} in manifest.json")]
    DuplicatePath(String),
}

pub type Result<T> = std::result::Result<T, ManifestError>;

/// Rules shared by `path` and `stored_name`: `/` separated, not absolute, no empty /
/// `.` / `..` segments, no backslashes, no NUL, no drive prefix, and a first segment
/// that is not the management folder (case-insensitive).
fn check_relative(s: &str) -> std::result::Result<(), &'static str> {
    if s.is_empty() {
        return Err("empty");
    }
    if s.contains('\\') {
        return Err("contains backslash");
    }
    if s.contains('\0') {
        return Err("contains NUL");
    }
    if s.starts_with('/') {
        return Err("absolute");
    }
    for (i, seg) in s.split('/').enumerate() {
        match seg {
            "" => return Err("empty segment"),
            "." | ".." => return Err("dot segment"),
            _ => {}
        }
        if i == 0 {
            let b = seg.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return Err("drive prefix");
            }
            if is_meta_dir_name(seg) {
                return Err("inside the management folder");
            }
        }
    }
    Ok(())
}

/// Normalize a relative source path to NFC and validate it (see `check_relative`).
pub fn normalize_path(path: &str) -> Result<String> {
    let nfc: String = path.nfc().collect();
    check_relative(&nfc).map_err(|reason| ManifestError::InvalidPath {
        path: path.to_string(),
        reason,
    })?;
    Ok(nfc)
}

/// Validate a `stored_name` (the on-disk name relative to the project folder) with the
/// same rules as paths, without normalizing it.
pub fn validate_stored_name(stored_name: &str) -> Result<()> {
    check_relative(stored_name).map_err(|reason| ManifestError::InvalidStoredName {
        stored_name: stored_name.to_string(),
        reason,
    })
}

/// One backed-up file (spec 11.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub path: String,
    /// Source size / mtime at the last backup.
    pub size: u64,
    pub mtime_ns: i64,
    /// BLAKE3 (hex) of the source (plaintext, also for encrypted files).
    pub hash: Option<String>,
    pub stored_name: String,
    pub encrypted: bool,
    pub first_backup: String,
    pub last_backup: String,
    /// Size / mtime of the destination file itself, as stat'ed by the copier
    /// right after writing it (or by `rebuild_from_dest`). The planner uses
    /// them to tell whether the destination copy changed. Absent in older
    /// manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_mtime_ns: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct ManifestFile {
    format: u32,
    backup_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(default)]
    rebuilt: bool,
    /// Repositories (paths below the target folder) of the last run; absent
    /// in 1.0 manifests (= only the target folder itself, `""`). An empty
    /// list (every repository forgotten) is kept as `[]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repos: Option<Vec<String>>,
    entries: Vec<ManifestEntry>,
}

/// In-memory manifest keyed by NFC path (BTreeMap: deterministic output).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    backup_id: Uuid,
    entries: BTreeMap<String, ManifestEntry>,
    /// NFC stored_name -> path, to keep stored names unique.
    stored: BTreeMap<String, String>,
    rebuilt: bool,
    /// See [`Manifest::repos`]; `None`: absent (1.0 or rebuilt).
    repos: Option<Vec<String>>,
}

impl Manifest {
    pub fn new(backup_id: Uuid) -> Self {
        Self {
            backup_id,
            entries: BTreeMap::new(),
            stored: BTreeMap::new(),
            rebuilt: false,
            repos: None,
        }
    }

    /// The repositories of the target folder (paths below it, NFC; `""` is
    /// the target itself) that the last run saw, plus those that vanished
    /// while their files are still recorded (11.4, 11.6). Each entry belongs
    /// to the repository with the longest matching path prefix. A manifest
    /// without the list (1.0, or rebuilt) means the target folder itself:
    /// `[""]`.
    pub fn repos(&self) -> Vec<String> {
        self.repos.clone().unwrap_or_else(|| vec![String::new()])
    }

    /// Replaces the repository list (sorted, duplicates removed). An empty
    /// list means no repository is known (not the 1.0 default).
    pub fn set_repos(&mut self, mut repos: Vec<String>) {
        repos.sort();
        repos.dedup();
        self.repos = Some(repos);
    }

    /// "Forget this repository" (11.6): drops `path` from [`repos`]
    /// (Self::repos), so its records no longer belong to a vanished
    /// repository and follow the normal deletion rules. Returns whether it
    /// was in the list.
    pub fn forget_repo(&mut self, path: &str) -> bool {
        let mut repos = self.repos();
        let before = repos.len();
        repos.retain(|r| r != path);
        let changed = repos.len() != before;
        if changed {
            self.set_repos(repos);
        }
        changed
    }

    pub fn backup_id(&self) -> Uuid {
        self.backup_id
    }

    /// True if built by `rebuild_from_dest`: the planner must not delete anything (spec
    /// 11.6). Persisted in manifest.json (`"rebuilt": true`) until `mark_trusted`.
    pub fn is_rebuilt(&self) -> bool {
        self.rebuilt
    }

    /// Clear the rebuilt flag. The orchestrator calls this only after a run completed
    /// (then saves the manifest).
    pub fn mark_trusted(&mut self) {
        self.rebuilt = false;
    }

    /// Insert or replace an entry. The path is NFC-normalized and validated; the
    /// `stored_name` is validated, must equal the path (or the path + `.age` when
    /// `encrypted`) up to NFC normalization, and must not be used by another path.
    /// Returns the previous entry for that path.
    pub fn insert(&mut self, mut entry: ManifestEntry) -> Result<Option<ManifestEntry>> {
        entry.path = normalize_path(&entry.path)?;
        validate_stored_name(&entry.stored_name)?;
        let stored_key: String = entry.stored_name.nfc().collect();
        let expected = if entry.encrypted {
            format!("{}.age", entry.path)
        } else {
            entry.path.clone()
        };
        if stored_key != expected {
            return Err(ManifestError::StoredNameMismatch {
                path: entry.path,
                stored_name: entry.stored_name,
            });
        }
        if let Some(existing) = self.stored.get(&stored_key)
            && *existing != entry.path
        {
            return Err(ManifestError::DuplicateStoredName {
                stored_name: entry.stored_name,
                existing_path: existing.clone(),
            });
        }
        let path = entry.path.clone();
        let prev = self.entries.insert(path.clone(), entry);
        if let Some(p) = &prev {
            self.stored.remove(&p.stored_name.nfc().collect::<String>());
        }
        self.stored.insert(stored_key, path);
        Ok(prev)
    }

    /// Lookup by path (normalized before lookup; invalid paths give `None`).
    pub fn get(&self, path: &str) -> Option<&ManifestEntry> {
        self.entries.get(&normalize_path(path).ok()?)
    }

    pub fn remove(&mut self, path: &str) -> Option<ManifestEntry> {
        let e = self.entries.remove(&normalize_path(path).ok()?)?;
        self.stored.remove(&e.stored_name.nfc().collect::<String>());
        Some(e)
    }

    /// Entries in path order.
    pub fn iter(&self) -> impl Iterator<Item = &ManifestEntry> {
        self.entries.values()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Atomically save to `<meta_dir>/manifest.json` using the system clock.
    pub fn save(&self, meta_dir: &Path) -> Result<()> {
        self.save_at(meta_dir, SystemClock.now())
    }

    /// Like `save` with an explicit `updated_at`.
    pub fn save_at(&self, meta_dir: &Path, now: OffsetDateTime) -> Result<()> {
        let file = ManifestFile {
            format: FORMAT_VERSION,
            backup_id: self.backup_id,
            updated_at: now,
            rebuilt: self.rebuilt,
            repos: self.repos.clone(),
            entries: self.entries.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file)?;
        atomic_write(&meta_dir.join(MANIFEST_FILE_NAME), &bytes)?;
        Ok(())
    }

    /// Load `<meta_dir>/manifest.json`. `Ok(None)` if absent. Corrupt content is
    /// `ManifestError::Corrupt`; a different `backup_id` is `BackupIdMismatch`; every
    /// entry is validated as in `insert`, and duplicate paths are rejected.
    pub fn load(meta_dir: &Path, expected_backup_id: Uuid) -> Result<Option<Manifest>> {
        let bytes = match fs::read(meta_dir.join(MANIFEST_FILE_NAME)) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let file: ManifestFile = serde_json::from_slice(&bytes)?;
        if file.format != FORMAT_VERSION {
            return Err(ManifestError::UnsupportedFormat(file.format));
        }
        if file.backup_id != expected_backup_id {
            return Err(ManifestError::BackupIdMismatch {
                expected: expected_backup_id,
                found: file.backup_id,
            });
        }
        let mut m = Manifest::new(file.backup_id);
        m.rebuilt = file.rebuilt;
        if let Some(repos) = file.repos {
            m.set_repos(repos);
        }
        for e in file.entries {
            if let Some(prev) = m.insert(e)? {
                return Err(ManifestError::DuplicatePath(prev.path));
            }
        }
        Ok(Some(m))
    }
}

// ---------------------------------------------------------------- checkpointer

/// Injectable monotonic time source (not affected by wall-clock changes).
pub trait MonotonicClock {
    fn now(&self) -> Instant;
}

/// `Instant::now()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StdMonotonicClock;

impl MonotonicClock for StdMonotonicClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Decides when the caller should save the manifest: every 1,000 changes, or 30 s
/// after the last save if there are unsaved changes. Uses a monotonic clock.
#[derive(Debug)]
pub struct Checkpointer<C: MonotonicClock = StdMonotonicClock> {
    clock: C,
    max_changes: u32,
    max_age: Duration,
    pending: u32,
    last_save: Instant,
}

impl Checkpointer<StdMonotonicClock> {
    pub fn new() -> Self {
        Self::with_clock(StdMonotonicClock)
    }
}

impl Default for Checkpointer<StdMonotonicClock> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: MonotonicClock> Checkpointer<C> {
    pub fn with_clock(clock: C) -> Self {
        Self::with_limits(
            clock,
            CHECKPOINT_CHANGES,
            Duration::from_secs(CHECKPOINT_SECS),
        )
    }

    pub fn with_limits(clock: C, max_changes: u32, max_age: Duration) -> Self {
        let last_save = clock.now();
        Self {
            clock,
            max_changes,
            max_age,
            pending: 0,
            last_save,
        }
    }

    /// Record one change (insert / update / remove).
    pub fn record_change(&mut self) {
        self.pending = self.pending.saturating_add(1);
    }

    /// Whether the caller should save now.
    pub fn should_save(&self) -> bool {
        self.pending > 0
            && (self.pending >= self.max_changes
                || self.clock.now().saturating_duration_since(self.last_save) >= self.max_age)
    }

    /// Call after a successful save.
    pub fn mark_saved(&mut self) {
        self.pending = 0;
        self.last_save = self.clock.now();
    }

    pub fn pending_changes(&self) -> u32 {
        self.pending
    }
}

// ---------------------------------------------------------------- rebuild

/// Something `rebuild_from_dest` skipped. The rebuild itself goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildWarning {
    /// A folder (or a folder listing) could not be read; its contents are missing.
    UnreadableDir { path: PathBuf, error: String },
    /// A file's type or metadata could not be read.
    UnreadableEntry { path: PathBuf, error: String },
    /// A name that is not valid Unicode.
    NonUtf8Name { path: PathBuf },
    /// A name the manifest cannot hold (e.g. a case variant of the management folder).
    InvalidName { stored_name: String, reason: String },
    /// Two on-disk names normalize to the same NFC path; the first (in byte order of
    /// the walk) is kept.
    NfcCollision { kept: String, skipped: String },
}

/// Result of `rebuild_from_dest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebuilt {
    pub manifest: Manifest,
    pub warnings: Vec<RebuildWarning>,
}

/// Rebuild a manifest from destination metadata only (spec 11.4): walks `project_dir`
/// (as a `\\?\` path on Windows), never reads file contents. Skipped: the top-level
/// management folder, symlinks, `.gbtmp` temp files and OS junk files
/// ([`JUNK_FILE_NAMES`]). Every file is recorded as found: `path` = NFC of its
/// `stored_name`, `encrypted = false`, `hash = None` — encryption is NOT guessed from a
/// `.age` suffix; the planner reconciles against the source and the settings. Every
/// entry gets `run_id` as first/last backup. The result is marked rebuilt.
///
/// Only a failure to list `project_dir` itself is an error; unreadable subfolders,
/// invalid names and NFC collisions become warnings.
pub fn rebuild_from_dest(project_dir: &Path, backup_id: Uuid, run_id: &str) -> Result<Rebuilt> {
    let root = verbatim_path(project_dir);
    let top = fs::read_dir(&root)?;
    let mut out = Rebuilt {
        manifest: Manifest::new(backup_id),
        warnings: Vec::new(),
    };
    out.manifest.rebuilt = true;
    walk(top, &root, "", &mut out, run_id);
    Ok(out)
}

fn is_junk(name: &str) -> bool {
    JUNK_FILE_NAMES.iter().any(|j| j.eq_ignore_ascii_case(name))
}

fn walk(listing: fs::ReadDir, dir: &Path, rel: &str, out: &mut Rebuilt, run_id: &str) {
    let mut entries = Vec::new();
    for entry in listing {
        match entry {
            Ok(e) => entries.push(e),
            Err(e) => out.warnings.push(RebuildWarning::UnreadableDir {
                path: dir.to_path_buf(),
                error: e.to_string(),
            }),
        }
    }
    // Deterministic order (which of two NFC twins is kept must not depend on the OS).
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let full = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            out.warnings
                .push(RebuildWarning::NonUtf8Name { path: full });
            continue;
        };
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(e) => {
                out.warnings.push(RebuildWarning::UnreadableEntry {
                    path: full,
                    error: e.to_string(),
                });
                continue;
            }
        };
        if ft.is_symlink() {
            continue;
        }
        let stored = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if ft.is_dir() {
            if rel.is_empty() && is_meta_dir_name(&name) {
                if name != META_DIR_NAME {
                    out.warnings.push(RebuildWarning::InvalidName {
                        stored_name: stored,
                        reason: "case variant of the management folder".into(),
                    });
                }
                continue;
            }
            match fs::read_dir(&full) {
                Ok(listing) => walk(listing, &full, &stored, out, run_id),
                Err(e) => out.warnings.push(RebuildWarning::UnreadableDir {
                    path: full,
                    error: e.to_string(),
                }),
            }
        } else if ft.is_file() {
            if is_temp_name(&name) || is_junk(&name) {
                continue;
            }
            let md = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    out.warnings.push(RebuildWarning::UnreadableEntry {
                        path: full,
                        error: e.to_string(),
                    });
                    continue;
                }
            };
            let path: String = stored.nfc().collect();
            if let Some(kept) = out.manifest.entries.get(&path) {
                out.warnings.push(RebuildWarning::NfcCollision {
                    kept: kept.stored_name.clone(),
                    skipped: stored,
                });
                continue;
            }
            let mtime_ns = md.modified().map(system_time_to_ns).unwrap_or(0);
            let e = ManifestEntry {
                path,
                size: md.len(),
                mtime_ns,
                dest_size: Some(md.len()),
                dest_mtime_ns: md.modified().is_ok().then_some(mtime_ns),
                hash: None,
                stored_name: stored.clone(),
                encrypted: false,
                first_backup: run_id.to_string(),
                last_backup: run_id.to_string(),
            };
            if let Err(err) = out.manifest.insert(e) {
                out.warnings.push(RebuildWarning::InvalidName {
                    stored_name: stored,
                    reason: err.to_string(),
                });
            }
        }
    }
}

fn system_time_to_ns(t: std::time::SystemTime) -> i64 {
    let ns = match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeMono(Cell<Instant>);
    impl FakeMono {
        fn advance(&self, secs: u64) {
            self.0.set(self.0.get() + Duration::from_secs(secs));
        }
    }
    impl MonotonicClock for &FakeMono {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }

    fn entry(path: &str) -> ManifestEntry {
        ManifestEntry {
            path: path.into(),
            size: 3,
            mtime_ns: 1_700_000_000_123_456_789,
            hash: Some("abc".into()),
            stored_name: path.into(),
            encrypted: false,
            first_backup: "r1".into(),
            last_backup: "r2".into(),
            dest_size: None,
            dest_mtime_ns: None,
        }
    }

    fn encrypted(path: &str) -> ManifestEntry {
        let mut e = entry(path);
        e.stored_name = format!("{path}.age");
        e.encrypted = true;
        e
    }

    fn file_json(id: Uuid, entries: &str) -> String {
        format!(
            r#"{{"format":1,"backup_id":"{id}","updated_at":"2026-01-01T00:00:00Z","entries":[{entries}]}}"#
        )
    }

    fn json_entry(path: &str, stored: &str) -> String {
        format!(
            r#"{{"path":"{path}","size":1,"mtime_ns":0,"hash":null,"stored_name":"{stored}","encrypted":false,"first_backup":"r","last_backup":"r"}}"#
        )
    }

    #[test]
    fn dest_metadata_fields_are_optional_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        // Older manifest without dest_size / dest_mtime_ns.
        fs::write(
            dir.path().join(MANIFEST_FILE_NAME),
            file_json(id, &json_entry("a", "a")),
        )
        .unwrap();
        let m = Manifest::load(dir.path(), id).unwrap().unwrap();
        let e = m.get("a").unwrap();
        assert_eq!((e.dest_size, e.dest_mtime_ns), (None, None));
        // With them.
        let mut m = Manifest::new(id);
        m.insert(ManifestEntry {
            dest_size: Some(7),
            dest_mtime_ns: Some(-5),
            ..entry("b")
        })
        .unwrap();
        m.save(dir.path()).unwrap();
        let raw = fs::read_to_string(dir.path().join(MANIFEST_FILE_NAME)).unwrap();
        assert!(raw.contains("\"dest_size\": 7"));
        let back = Manifest::load(dir.path(), id).unwrap().unwrap();
        assert_eq!(back.get("b").unwrap().dest_mtime_ns, Some(-5));
        // Not written when absent.
        let mut m = Manifest::new(id);
        m.insert(entry("c")).unwrap();
        m.save(dir.path()).unwrap();
        let raw = fs::read_to_string(dir.path().join(MANIFEST_FILE_NAME)).unwrap();
        assert!(!raw.contains("dest_size"));
    }

    #[test]
    fn rebuild_records_destination_metadata() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f"), "abc").unwrap();
        let r = rebuild_from_dest(dir.path(), Uuid::new_v4(), "r").unwrap();
        let e = r.manifest.get("f").unwrap();
        assert_eq!(e.dest_size, Some(3));
        assert_eq!(e.dest_mtime_ns, Some(e.mtime_ns));
    }

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        assert!(Manifest::load(dir.path(), id).unwrap().is_none());
        let mut m = Manifest::new(id);
        m.insert(entry("b/two.txt")).unwrap();
        m.insert(entry("a.txt")).unwrap();
        let mut enc = encrypted("s.env");
        enc.hash = None;
        m.insert(enc).unwrap();
        m.save(dir.path()).unwrap();
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["manifest.json"]);

        let l = Manifest::load(dir.path(), id).unwrap().unwrap();
        assert_eq!(l, m);
        assert!(!l.is_rebuilt());
        assert_eq!(l.len(), 3);
        let paths: Vec<_> = l.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt", "b/two.txt", "s.env"]);
        assert_eq!(l.get("a.txt").unwrap().mtime_ns, 1_700_000_000_123_456_789);
        l.save(dir.path()).unwrap();
        let mut l = l;
        assert!(l.remove("a.txt").is_some());
        assert!(l.remove("a.txt").is_none());
        assert_eq!(l.len(), 2);
        // The removed entry's stored_name is free again.
        l.insert(entry("a.txt")).unwrap();
    }

    #[test]
    fn nfc_normalization() {
        let mut m = Manifest::new(Uuid::new_v4());
        let nfd = "he\u{0301}llo/\u{304b}\u{3099}.txt"; // e+acute, ka+dakuten (NFD)
        let nfc = "h\u{00e9}llo/\u{304c}.txt";
        m.insert(entry(nfd)).unwrap();
        let e = m.iter().next().unwrap();
        assert_eq!(e.path, nfc);
        // stored_name is the on-disk name and is kept as given.
        assert_eq!(e.stored_name, nfd);
        assert!(m.get(nfc).is_some());
        assert!(m.get(nfd).is_some());
        // inserting the NFC twin replaces (same stored key after NFC)
        assert!(m.insert(entry(nfc)).unwrap().is_some());
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn invalid_paths_rejected() {
        let mut m = Manifest::new(Uuid::new_v4());
        for p in [
            "",
            "/abs",
            "../x",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "a\\b",
            "C:/x",
            "c:x",
            "a/..",
            "a\0b",
            ".gitignored-backup/x",
            ".GITIGNORED-BACKUP/backup.json",
            ".gitignored-backup./x",
            ".gitignored-backup",
        ] {
            assert!(
                matches!(m.insert(entry(p)), Err(ManifestError::InvalidPath { .. })),
                "{p:?}"
            );
        }
        assert!(m.is_empty());
        assert!(m.insert(entry("a/b..c/.hidden")).is_ok());
        // A nested folder with the meta name is user data.
        assert!(m.insert(entry("sub/.gitignored-backup/f")).is_ok());
    }

    #[test]
    fn stored_name_validation_and_match() {
        let mut m = Manifest::new(Uuid::new_v4());
        for s in [
            "",
            "../x",
            "/x",
            "C:/x",
            "a\\x",
            "a\0x",
            "a//x",
            ".gitignored-backup/x",
            ".GitIgnored-Backup/x",
        ] {
            let mut e = entry("x");
            e.stored_name = s.into();
            assert!(
                matches!(m.insert(e), Err(ManifestError::InvalidStoredName { .. })),
                "{s:?}"
            );
        }
        // stored_name must be the path, or path + ".age" when encrypted.
        for (stored, enc) in [("y", false), ("x.age", false), ("x", true), ("x.bin", true)] {
            let mut e = entry("x");
            e.stored_name = stored.into();
            e.encrypted = enc;
            assert!(
                matches!(m.insert(e), Err(ManifestError::StoredNameMismatch { .. })),
                "{stored:?} {enc}"
            );
        }
        assert!(m.is_empty());
        m.insert(encrypted("x")).unwrap();
        // NFD stored name for an NFC path is accepted (Mac on-disk names).
        let mut e = entry("caf\u{00e9}");
        e.stored_name = "cafe\u{0301}".into();
        m.insert(e).unwrap();
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn stored_name_must_be_unique() {
        let mut m = Manifest::new(Uuid::new_v4());
        // An unencrypted user file "x.age" and an encrypted "x" both want "x.age".
        m.insert(entry("x.age")).unwrap();
        match m.insert(encrypted("x")) {
            Err(ManifestError::DuplicateStoredName {
                stored_name,
                existing_path,
            }) => {
                assert_eq!(stored_name, "x.age");
                assert_eq!(existing_path, "x.age");
            }
            r => panic!("{r:?}"),
        }
        assert_eq!(m.len(), 1);
        assert!(m.get("x").is_none());
        // Re-inserting the same path is a replacement, not a conflict.
        m.insert(entry("x.age")).unwrap();
        // Switching "x.age" to encrypted frees "x.age" and takes "x.age.age".
        m.insert(encrypted("x.age")).unwrap();
        m.insert(encrypted("x")).unwrap();
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn load_validates_entries() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let p = dir.path().join(MANIFEST_FILE_NAME);
        let cases = [
            (json_entry("../x", "x"), "path"),
            (json_entry("x", "../x"), "stored"),
            (json_entry("x", "y"), "mismatch"),
            (
                json_entry(".gitignored-backup/lock", ".gitignored-backup/lock"),
                "meta",
            ),
            (
                format!("{},{}", json_entry("a", "a"), json_entry("a", "a")),
                "dup",
            ),
            (
                format!(
                    "{},{}",
                    json_entry("caf\u{00e9}", "caf\u{00e9}"),
                    json_entry("cafe\u{0301}", "cafe\u{0301}")
                ),
                "nfc dup",
            ),
        ];
        for (entries, what) in cases {
            fs::write(&p, file_json(id, &entries)).unwrap();
            let r = Manifest::load(dir.path(), id);
            let ok = match what {
                "path" | "meta" => matches!(r, Err(ManifestError::InvalidPath { .. })),
                "stored" => matches!(r, Err(ManifestError::InvalidStoredName { .. })),
                "mismatch" => matches!(r, Err(ManifestError::StoredNameMismatch { .. })),
                _ => matches!(r, Err(ManifestError::DuplicatePath(_))),
            };
            assert!(ok, "{what}: {r:?}");
        }
        // A file without the "rebuilt" key loads as not rebuilt.
        fs::write(&p, file_json(id, &json_entry("a", "a"))).unwrap();
        assert!(
            !Manifest::load(dir.path(), id)
                .unwrap()
                .unwrap()
                .is_rebuilt()
        );
    }

    #[test]
    fn repos_round_trip_and_legacy_default() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let p = dir.path().join(MANIFEST_FILE_NAME);
        // A 1.0 manifest has no "repos": the target folder itself.
        fs::write(&p, file_json(id, &json_entry("a", "a"))).unwrap();
        let mut m = Manifest::load(dir.path(), id).unwrap().unwrap();
        assert_eq!(m.repos(), [""]);
        // Saving it unchanged does not add the key.
        m.save(dir.path()).unwrap();
        assert!(!fs::read_to_string(&p).unwrap().contains("\"repos\""));

        m.set_repos(vec![
            "web/app".into(),
            String::new(),
            "api".into(),
            "api".into(),
        ]);
        assert_eq!(m.repos(), ["", "api", "web/app"]);
        m.save(dir.path()).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"repos\""), "{text}");
        let mut l = Manifest::load(dir.path(), id).unwrap().unwrap();
        assert_eq!(l.repos(), ["", "api", "web/app"]);
        assert_eq!(l.len(), 1);

        // Forgetting keeps an explicit (possibly empty) list.
        assert!(l.forget_repo("api"));
        assert!(!l.forget_repo("api"));
        assert!(l.forget_repo(""));
        assert!(l.forget_repo("web/app"));
        assert!(l.repos().is_empty());
        l.save(dir.path()).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"repos\": []"), "{text}");
        assert!(
            Manifest::load(dir.path(), id)
                .unwrap()
                .unwrap()
                .repos()
                .is_empty()
        );
    }

    #[test]
    fn backup_id_mismatch_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        Manifest::new(id).save(dir.path()).unwrap();
        assert!(matches!(
            Manifest::load(dir.path(), Uuid::new_v4()),
            Err(ManifestError::BackupIdMismatch { expected: _, found }) if found == id
        ));
        fs::write(dir.path().join(MANIFEST_FILE_NAME), "{ truncated").unwrap();
        assert!(matches!(
            Manifest::load(dir.path(), id),
            Err(ManifestError::Corrupt(_))
        ));
    }

    #[test]
    fn rebuilt_flag_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let src = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a"), "1").unwrap();
        let m = rebuild_from_dest(src.path(), id, "r").unwrap().manifest;
        assert!(m.is_rebuilt());
        m.save(dir.path()).unwrap();
        let text = fs::read_to_string(dir.path().join(MANIFEST_FILE_NAME)).unwrap();
        assert!(text.contains("\"rebuilt\": true"), "{text}");
        // An interrupted rebuilt run stays rebuilt after reload.
        let mut l = Manifest::load(dir.path(), id).unwrap().unwrap();
        assert!(l.is_rebuilt());
        assert_eq!(l, m);
        // Only an explicit mark_trusted (after a completed run) clears it.
        l.mark_trusted();
        l.save(dir.path()).unwrap();
        assert!(
            !Manifest::load(dir.path(), id)
                .unwrap()
                .unwrap()
                .is_rebuilt()
        );
    }

    #[test]
    fn checkpointer_thresholds() {
        let clock = FakeMono(Cell::new(Instant::now()));
        let mut c = Checkpointer::with_clock(&clock);
        // time alone with no changes never triggers
        clock.advance(3600);
        assert!(!c.should_save());
        c.mark_saved();
        for _ in 0..999 {
            c.record_change();
        }
        assert!(!c.should_save());
        c.record_change();
        assert!(c.should_save());
        c.mark_saved();
        assert!(!c.should_save());
        // time threshold
        c.record_change();
        clock.advance(29);
        assert!(!c.should_save());
        clock.advance(1);
        assert!(c.should_save());
        c.mark_saved();
        assert_eq!(c.pending_changes(), 0);
        assert!(!c.should_save());
        // The real clock works too.
        let mut real = Checkpointer::new();
        real.record_change();
        assert!(!real.should_save());
    }

    #[test]
    fn rebuild_records_names_as_found() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join(META_DIR_NAME).join("versions")).unwrap();
        fs::write(p.join(META_DIR_NAME).join("backup.json"), "{}").unwrap();
        fs::write(p.join("a.txt"), "hello").unwrap();
        // `x` and `x.age` side by side, and a user's own `.age` file.
        fs::write(p.join("x"), "1").unwrap();
        fs::write(p.join("x.age"), "22").unwrap();
        fs::create_dir_all(p.join("sub/deep")).unwrap();
        fs::write(p.join("sub/deep/key.age"), "xx").unwrap();
        fs::write(p.join("sub/.x.0123.gbtmp"), "tmp").unwrap();
        for junk in [".DS_Store", "Thumbs.db", "desktop.ini"] {
            fs::write(p.join("sub").join(junk), "j").unwrap();
        }
        fs::write(p.join("thumbs.DB"), "j").unwrap();
        // a nested dir with the meta name is user data, not skipped
        fs::create_dir_all(p.join("sub").join(META_DIR_NAME)).unwrap();
        fs::write(p.join("sub").join(META_DIR_NAME).join("f"), "1").unwrap();

        let id = Uuid::new_v4();
        let r = rebuild_from_dest(p, id, "run-9").unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let m = r.manifest;
        assert!(m.is_rebuilt());
        assert_eq!(m.backup_id(), id);
        let paths: Vec<_> = m.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "a.txt",
                "sub/.gitignored-backup/f",
                "sub/deep/key.age",
                "x",
                "x.age"
            ]
        );
        for e in m.iter() {
            assert_eq!(e.stored_name, e.path);
            assert!(!e.encrypted);
            assert_eq!(e.hash, None);
            assert_eq!(e.first_backup, "run-9");
            assert_eq!(e.last_backup, "run-9");
        }
        let a = m.get("a.txt").unwrap();
        assert_eq!(a.size, 5);
        assert!(a.mtime_ns > 0);
        assert_eq!(m.get("x.age").unwrap().size, 2);
    }

    /// NFC/NFD twins can coexist on NTFS (APFS treats them as the same name).
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn rebuild_nfc_collision_keeps_first() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let nfc = "caf\u{00e9}";
        let nfd = "cafe\u{0301}";
        fs::write(p.join(nfc), "nfc").unwrap();
        fs::write(p.join(nfd), "nfd!").unwrap();
        let both = fs::read_dir(p).unwrap().count() == 2;
        #[cfg(windows)]
        assert!(both, "NTFS keeps NFC and NFD names apart");
        if !both {
            return; // normalization-insensitive filesystem
        }
        let r = rebuild_from_dest(p, Uuid::new_v4(), "r").unwrap();
        assert_eq!(r.manifest.len(), 1);
        // Byte order: "cafe\u{301}" < "caf\u{e9}", so the NFD name is kept.
        let e = r.manifest.get(nfc).unwrap();
        assert_eq!(e.stored_name, nfd);
        assert_eq!(e.size, 4);
        assert_eq!(
            r.warnings,
            vec![RebuildWarning::NfcCollision {
                kept: nfd.into(),
                skipped: nfc.into()
            }]
        );
    }

    #[test]
    fn rebuild_unreadable_subfolder_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("a"), "1").unwrap();
        fs::create_dir(p.join("locked")).unwrap();
        fs::write(p.join("locked").join("b"), "2").unwrap();
        fs::write(p.join("z"), "3").unwrap();

        #[cfg(windows)]
        let _hold = {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_BACKUP_SEMANTICS opens a directory; share mode 0 blocks listing.
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(0x0200_0000)
                .open(p.join("locked"))
                .unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        }
        let listable = fs::read_dir(p.join("locked")).is_ok();
        let r = rebuild_from_dest(p, Uuid::new_v4(), "r").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        assert!(!listable, "an exclusively opened folder cannot be listed");
        if listable {
            return; // running as root: permissions are not enforced
        }
        let paths: Vec<_> = r.manifest.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a", "z"]);
        assert!(
            matches!(&r.warnings[..], [RebuildWarning::UnreadableDir { path, .. }] if path.ends_with("locked")),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn rebuild_missing_root_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            rebuild_from_dest(&dir.path().join("none"), Uuid::new_v4(), "r"),
            Err(ManifestError::Io(_))
        ));
    }

    /// Paths longer than 260 characters work (verbatim paths on Windows).
    #[test]
    fn rebuild_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let seg = "d".repeat(60);
        let rel: Vec<&str> = std::iter::repeat_n(seg.as_str(), 6).collect();
        let deep = verbatim_path(dir.path()).join(rel.join(std::path::MAIN_SEPARATOR_STR));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("f.txt"), "x").unwrap();
        let r = rebuild_from_dest(dir.path(), Uuid::new_v4(), "r").unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let want = format!("{}/f.txt", rel.join("/"));
        assert!(want.len() > 300);
        assert!(r.manifest.get(&want).is_some());
    }
}
