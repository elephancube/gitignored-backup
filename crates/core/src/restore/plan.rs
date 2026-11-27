//! Planning a restore: target paths, existing files, conflicts (spec 11.14).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{
    MTIME_TOLERANCE_NS, OpenedBackup, SourceOpen, is_protected_segment, join_rel, mtime_ns_of,
    open_nofollow, open_source,
};
use crate::config::RestoreConflict;
use crate::crypto::{HashKey, is_keyed_hash};
use crate::dest::{META_DIR_NAME, is_temp_name, verbatim_path};
use crate::manifest::{normalize_path, validate_stored_name};
use crate::planner::{DELETED_DIR, VERSIONS_DIR};

/// Which copy of a file to restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestorePoint {
    /// The current copy (default).
    #[default]
    Latest,
    /// A previous version in `versions/` ([`super::HistoryFile::id`]).
    Version { id: String },
    /// A moved-aside copy in `deleted/` ([`super::HistoryFile::id`]).
    Deleted { id: String },
}

/// One selected file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedFile {
    /// Path as in the tree ([`super::FileNode::path`]).
    pub path: String,
    #[serde(default)]
    pub point: RestorePoint,
}

/// What to restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "files", rename_all = "snake_case")]
pub enum Selection {
    /// Every file that has a current copy, at its latest point (default).
    All,
    Files(Vec<SelectedFile>),
}

/// What was at the target when planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TargetState {
    Absent,
    File {
        size: u64,
        mtime_ns: i64,
    },
    Dir,
    /// A symbolic link or junction (never written through).
    Link,
    Other,
    Unreadable {
        message: String,
    },
}

/// How an existing target was found identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SameBasis {
    /// Same size and BLAKE3 of the contents (unencrypted copies).
    Hash,
    /// Same keyed hash as the manifest (encrypted copy, local hash key).
    KeyedHash,
    /// Same size as recorded and modified time within 2 s (encrypted copy
    /// without the local hash key: the contents are not decrypted for the
    /// comparison).
    Metadata,
}

/// Whether the existing target is the same as the copy to restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Sameness {
    /// Nothing to compare (no file at the target).
    NotApplicable,
    Identical {
        basis: SameBasis,
    },
    Differs,
    /// Cannot tell without decrypting (an encrypted previous version, an
    /// encrypted file whose metadata differs, or a stale record).
    Unknown,
}

/// Why one file cannot be restored. Nothing was written for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreError {
    #[error("not in this backup")]
    NotInBackup,
    #[error("no such copy of this file in the backup: {point:?}")]
    NoSuchPoint { point: RestorePoint },
    #[error("the plan item does not match the opened backup")]
    PlanMismatch,
    #[error("the backed-up copy is missing at the destination")]
    SourceMissing,
    #[error("the backed-up copy cannot be used: {message}")]
    SourceNotAFile { message: String },
    #[error("cannot read the backed-up copy: {message}")]
    SourceUnreadable { message: String },
    #[error("the backed-up copy changed since the plan was made")]
    SourceChanged,
    #[error("invalid path {name:?}: {reason}")]
    InvalidPath { name: String, reason: String },
    #[error("name not usable on this OS: {segment:?}")]
    InvalidNameOnTarget { segment: String },
    #[error("selected more than once (or differs only in case from another selection)")]
    DuplicateTarget,
    #[error("the target would be inside the backup destination")]
    InsideBackup,
    #[error("{name:?} resolves outside the restore folder")]
    OutsideTarget { name: String },
    #[error("{name:?} resolves to a .git or management folder")]
    ProtectedFolder { name: String },
    #[error("a folder is in the way: {name:?}")]
    TargetIsDir { name: String },
    #[error("a link (or special file) is in the way: {name:?}")]
    TargetIsLink { name: String },
    #[error("{name:?} is a link; restore never writes through links")]
    AncestorIsLink { name: String },
    #[error("{name:?} is not a folder")]
    AncestorNotDir { name: String },
    #[error("cannot read the restore target: {message}")]
    TargetUnreadable { message: String },
    #[error("the restore target changed since the plan was made; not overwritten")]
    TargetChanged,
    #[error("{name:?} already exists; the stored copy was not restored under that name")]
    PlainTargetExists { name: String },
    #[error("cannot create the folder {name:?}: {message}")]
    CreateDir { name: String, message: String },
    #[error("cannot write the file: {message}")]
    Write { message: String },
    #[error("cannot keep the existing file aside: {message}")]
    KeepOld { message: String },
    #[error("cannot decrypt: {message}")]
    Decrypt { message: String },
}

/// What the restore does with one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemAction {
    /// The target does not exist: write it.
    Write,
    /// The target exists and differs (or may differ), policy "overwrite":
    /// keep it as `<stem>.before-restore-<stamp><ext>`, then write.
    Replace,
    /// The target exists and is identical: nothing to do.
    SkipIdentical,
    /// The target exists and differs, policy "skip": left as it is.
    SkipByPolicy,
    /// The target exists and differs, policy "ask": needs a
    /// [`super::ConflictDecision`] (left as it is without one).
    Conflict,
    /// Cannot be restored.
    Error { error: RestoreError },
}

/// One file of a restore plan. [`super::execute_restore`] re-derives the
/// copy from the opened backup and refuses an item that does not match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreItem {
    /// NFC path of the file (the tree path).
    pub path: String,
    pub point: RestorePoint,
    /// The stored copy, relative to the project folder (`/`-separated).
    pub source: String,
    /// Where it goes, relative to the target folder (`/`-separated, original
    /// on-disk spelling).
    pub target_name: String,
    pub encrypted: bool,
    /// Set when `encrypted` was inferred: the name the stored file is
    /// restored under, as it is, if it is not this backup's encryption.
    pub plain_name: Option<String>,
    /// Plaintext size if known.
    pub size: Option<u64>,
    /// Size and modified time of the stored copy (checked again when
    /// restoring).
    pub stored_size: u64,
    pub stored_mtime_ns: i64,
    /// Modified time given to the restored file.
    pub mtime_ns: i64,
    pub target: TargetState,
    pub sameness: Sameness,
    pub action: ItemAction,
}

impl RestoreItem {
    /// Encrypted, and the encryption is known (not inferred): the passphrase
    /// is required to restore it.
    pub fn requires_key(&self) -> bool {
        self.encrypted && self.plain_name.is_none()
    }
}

/// Counts of a plan by action.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCounts {
    pub write: usize,
    pub replace: usize,
    pub skip_identical: usize,
    pub skip_by_policy: usize,
    pub conflict: usize,
    pub error: usize,
}

/// A restore plan (made by [`plan_restore`], carried out by
/// [`super::execute_restore`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePlan {
    pub project_dir: PathBuf,
    pub meta_dir: PathBuf,
    pub target_root: PathBuf,
    pub backup_id: Uuid,
    pub pinned_recipient: Option<String>,
    pub policy: RestoreConflict,
    pub items: Vec<RestoreItem>,
    pub counts: PlanCounts,
}

impl RestorePlan {
    /// Whether carrying out the plan needs the passphrase: a file whose
    /// encryption is known is to be written (or may be, after a conflict
    /// decision). Files whose encryption was only inferred never require it.
    pub fn needs_key(&self) -> bool {
        self.items.iter().any(|i| {
            i.requires_key()
                && matches!(
                    i.action,
                    ItemAction::Write | ItemAction::Replace | ItemAction::Conflict
                )
        })
    }

    /// Items that need a decision.
    pub fn conflicts(&self) -> impl Iterator<Item = &RestoreItem> {
        self.items
            .iter()
            .filter(|i| i.action == ItemAction::Conflict)
    }
}

/// Why no plan could be made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanError {
    #[error("the restore folder does not exist or is not a folder: {path}")]
    TargetRootNotDir { path: String },
    #[error("cannot read the restore folder: {message}")]
    TargetRootUnreadable { message: String },
    #[error("the restore folder is inside the backup destination")]
    TargetRootInsideBackup,
}

/// "Restore everything after `git clone`" (ch. 9): every current file at its
/// latest point into `target_root` (normally the original target folder);
/// identical existing files are skipped and any other existing file becomes a
/// conflict to decide.
pub fn plan_bulk_restore(
    backup: &OpenedBackup,
    target_root: &Path,
    hash_key: Option<&HashKey>,
) -> Result<RestorePlan, PlanError> {
    plan_restore(
        backup,
        &Selection::All,
        target_root,
        RestoreConflict::Confirm,
        hash_key,
    )
}

/// Plan restoring `selection` from `backup` into `target_root` (the original
/// target folder or any other existing folder), with the app's conflict
/// `policy` (11.14). `hash_key` is this PC's local hash key of the backup
/// setting, if any: with it an existing target can be compared with an
/// encrypted copy exactly (keyed hash) instead of by metadata.
///
/// Only reads: the target folder and the destination are not modified.
pub fn plan_restore(
    backup: &OpenedBackup,
    selection: &Selection,
    target_root: &Path,
    policy: RestoreConflict,
    hash_key: Option<&HashKey>,
) -> Result<RestorePlan, PlanError> {
    let guard = RealGuard::new(&backup.project_dir, target_root)?;
    let chosen: Vec<SelectedFile> = match selection {
        Selection::All => backup
            .files
            .iter()
            .filter(|f| f.current.is_some())
            .map(|f| SelectedFile {
                path: f.path.clone(),
                point: RestorePoint::Latest,
            })
            .collect(),
        Selection::Files(v) => v.clone(),
    };

    let mut ctx = PlanCtx {
        project: verbatim_path(&backup.project_dir),
        root: verbatim_path(target_root),
        hash_key,
        guard,
        checked_dirs: HashMap::new(),
    };
    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(chosen.len());
    for sel in chosen {
        let mut item = ctx.item(backup, &sel, policy);
        if !matches!(item.action, ItemAction::Error { .. })
            && !seen.insert(loose_key(&item.target_name))
        {
            item.action = ItemAction::Error {
                error: RestoreError::DuplicateTarget,
            };
        }
        items.push(item);
    }
    let mut counts = PlanCounts::default();
    for i in &items {
        match i.action {
            ItemAction::Write => counts.write += 1,
            ItemAction::Replace => counts.replace += 1,
            ItemAction::SkipIdentical => counts.skip_identical += 1,
            ItemAction::SkipByPolicy => counts.skip_by_policy += 1,
            ItemAction::Conflict => counts.conflict += 1,
            ItemAction::Error { .. } => counts.error += 1,
        }
    }
    Ok(RestorePlan {
        project_dir: backup.project_dir.clone(),
        meta_dir: backup.meta_dir.clone(),
        target_root: target_root.to_path_buf(),
        backup_id: backup.identity.backup_id,
        pinned_recipient: backup.pinned_recipient.clone(),
        policy,
        items,
        counts,
    })
}

/// Case- and normalization-insensitive key (over-merges, which only makes
/// duplicate detection stricter).
pub(crate) fn loose_key(s: &str) -> String {
    s.nfc().collect::<String>().to_lowercase()
}

/// Comparable form of a real (canonical) path: `/` separators, no verbatim
/// prefix, lowercase (over-merges on case-sensitive volumes, which is the
/// safe side here).
fn real_key(p: &Path) -> io::Result<String> {
    let c = fs::canonicalize(p)?;
    let mut s = c.to_string_lossy().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/UNC/") {
        s = format!("//{rest}");
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    Ok(s.to_lowercase())
}

/// Checks real paths, not name text: every existing folder (and file) on
/// the way to a target is resolved (8.3 short names, junctions, links,
/// case) and must stay below the real target folder, contain no `.git` or
/// management folder component, and not be inside the backup's project
/// folder.
#[derive(Debug, Clone)]
pub(crate) struct RealGuard {
    /// Real target folder, with a trailing `/`.
    root: String,
    /// Real project folder, with a trailing `/`.
    project: Option<String>,
}

impl RealGuard {
    pub(crate) fn new(project_dir: &Path, target_root: &Path) -> Result<Self, PlanError> {
        match fs::metadata(target_root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(PlanError::TargetRootNotDir {
                    path: target_root.display().to_string(),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(PlanError::TargetRootNotDir {
                    path: target_root.display().to_string(),
                });
            }
            Err(e) => {
                return Err(PlanError::TargetRootUnreadable {
                    message: e.to_string(),
                });
            }
        }
        let with_slash = |mut s: String| {
            if !s.ends_with('/') {
                s.push('/');
            }
            s
        };
        let root =
            real_key(target_root)
                .map(with_slash)
                .map_err(|e| PlanError::TargetRootUnreadable {
                    message: e.to_string(),
                })?;
        let project = real_key(project_dir).ok().map(with_slash);
        if project
            .as_ref()
            .is_some_and(|p| root.starts_with(p.as_str()))
        {
            return Err(PlanError::TargetRootInsideBackup);
        }
        Ok(Self { root, project })
    }

    /// Checks the existing folder or file `p` (shown as `shown`).
    pub(crate) fn check(&self, p: &Path, shown: &str) -> Result<(), RestoreError> {
        let k = real_key(p).map_err(|e| RestoreError::TargetUnreadable {
            message: e.to_string(),
        })?;
        let Some(rest) = k.strip_prefix(self.root.as_str()) else {
            return Err(RestoreError::OutsideTarget {
                name: shown.to_string(),
            });
        };
        if rest.split('/').any(is_protected_segment) {
            return Err(RestoreError::ProtectedFolder {
                name: shown.to_string(),
            });
        }
        if self
            .project
            .as_ref()
            .is_some_and(|proj| format!("{k}/").starts_with(proj.as_str()))
        {
            return Err(RestoreError::InsideBackup);
        }
        Ok(())
    }
}

/// Validates a target name (relative to the target folder) as text: the
/// manifest's path rules (relative, no `..`, no `\`, no drive), no `.git` or
/// management-folder component or alias of one ([`is_protected_segment`]:
/// a planted `.git/hooks/x`, `GIT~1/hooks/x` or `.g\u{200c}it/x` would run
/// code), not shaped like the app's temp files, and on Windows no
/// Windows-invalid name (11.8). Real paths are checked separately
/// ([`RealGuard`]).
pub(crate) fn validate_target_name(name: &str) -> Result<(), RestoreError> {
    let invalid = |reason: String| RestoreError::InvalidPath {
        name: name.to_string(),
        reason,
    };
    validate_stored_name(name).map_err(|e| invalid(e.to_string()))?;
    normalize_path(name).map_err(|e| invalid(e.to_string()))?;
    if name.split('/').any(is_protected_segment) {
        return Err(invalid(format!(
            "a .git or {META_DIR_NAME} folder (or an alias of one)"
        )));
    }
    if name.rsplit('/').next().is_some_and(is_temp_name) {
        return Err(invalid("looks like a temporary file of this app".into()));
    }
    #[cfg(windows)]
    if let Some((segment, _)) = crate::planner::first_windows_name_problem(name) {
        return Err(RestoreError::InvalidNameOnTarget { segment });
    }
    Ok(())
}

/// Validates the `source` of an item (relative to the project folder): a
/// current copy is a valid stored name outside the management folder; a
/// previous version / moved-aside copy is exactly
/// `.gitignored-backup/versions/...` / `.gitignored-backup/deleted/...`.
pub(crate) fn validate_source(source: &str, point: &RestorePoint) -> Result<(), RestoreError> {
    let bad = |reason: String| RestoreError::InvalidPath {
        name: source.to_string(),
        reason,
    };
    let top = match point {
        RestorePoint::Latest => {
            return validate_stored_name(source).map_err(|e| bad(e.to_string()));
        }
        RestorePoint::Version { .. } => VERSIONS_DIR,
        RestorePoint::Deleted { .. } => DELETED_DIR,
    };
    let rest = source
        .strip_prefix(META_DIR_NAME)
        .and_then(|r| r.strip_prefix('/'))
        .and_then(|r| r.strip_prefix(top))
        .and_then(|r| r.strip_prefix('/'))
        .ok_or_else(|| bad(format!("must be inside {META_DIR_NAME}/{top}/")))?;
    validate_stored_name(rest).map_err(|e| bad(e.to_string()))?;
    if !rest.contains('/') {
        return Err(bad("missing folder below the history folder".into()));
    }
    Ok(())
}

/// The state of `path` (never following a link).
pub(crate) fn target_state(path: &Path) -> TargetState {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => TargetState::Link,
        Ok(m) if m.is_dir() => TargetState::Dir,
        Ok(m) if m.is_file() => TargetState::File {
            size: m.len(),
            mtime_ns: mtime_ns_of(&m),
        },
        Ok(_) => TargetState::Other,
        Err(e) if e.kind() == io::ErrorKind::NotFound => TargetState::Absent,
        Err(e) => TargetState::Unreadable {
            message: e.to_string(),
        },
    }
}

fn blake3_reader(mut r: impl Read) -> io::Result<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(h.finalize()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
    }
}

/// The chosen copy of a selected file, derived from the opened backup only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub source: String,
    pub target_name: String,
    pub encrypted: bool,
    pub plain_name: Option<String>,
    pub size: Option<u64>,
    pub stored_size: u64,
    pub stored_mtime_ns: i64,
    pub mtime_ns: i64,
    /// Manifest hash (current copy only).
    pub hash: Option<String>,
}

impl Chosen {
    /// Whether `item` describes this copy (a plan is never trusted on its
    /// own: [`super::execute_restore`] compares every item with the backup).
    pub(crate) fn matches(&self, item: &RestoreItem) -> bool {
        self.source == item.source
            && self.target_name == item.target_name
            && self.encrypted == item.encrypted
            && self.plain_name == item.plain_name
            && self.stored_size == item.stored_size
            && self.stored_mtime_ns == item.stored_mtime_ns
            && self.mtime_ns == item.mtime_ns
    }
}

/// The copy of `path` at `point` in the opened backup (no file access).
pub(crate) fn resolve(
    backup: &OpenedBackup,
    path: &str,
    point: &RestorePoint,
) -> Result<Chosen, RestoreError> {
    let node = backup.file(path).ok_or(RestoreError::NotInBackup)?;
    let no_point = || RestoreError::NoSuchPoint {
        point: point.clone(),
    };
    match point {
        RestorePoint::Latest => {
            let c = node.current.as_ref().ok_or_else(no_point)?;
            let (Some(stored_size), Some(stored_mtime_ns)) = (c.stored_size, c.stored_mtime_ns)
            else {
                return Err(RestoreError::SourceMissing);
            };
            Ok(Chosen {
                source: c.stored_name.clone(),
                target_name: c.target_name.clone(),
                encrypted: c.encrypted,
                plain_name: c.plain_name.clone(),
                size: c.size,
                stored_size,
                stored_mtime_ns,
                mtime_ns: c.mtime_ns,
                hash: c.hash.clone(),
            })
        }
        RestorePoint::Version { id } | RestorePoint::Deleted { id } => {
            let list = if matches!(point, RestorePoint::Version { .. }) {
                &node.versions
            } else {
                &node.deleted
            };
            let h = list.iter().find(|h| h.id == *id).ok_or_else(no_point)?;
            Ok(Chosen {
                source: format!("{META_DIR_NAME}/{}", h.rel_path),
                target_name: h.target_name.clone(),
                encrypted: h.encrypted,
                plain_name: h.plain_name.clone(),
                size: (!h.encrypted).then_some(h.stored_size),
                stored_size: h.stored_size,
                stored_mtime_ns: h.mtime_ns,
                mtime_ns: h.mtime_ns,
                hash: None,
            })
        }
    }
}

struct PlanCtx<'a> {
    project: PathBuf,
    root: PathBuf,
    hash_key: Option<&'a HashKey>,
    guard: RealGuard,
    /// Ancestor checks already made (per folder, relative to the root).
    checked_dirs: HashMap<String, Result<bool, RestoreError>>,
}

impl PlanCtx<'_> {
    fn item(
        &mut self,
        backup: &OpenedBackup,
        sel: &SelectedFile,
        policy: RestoreConflict,
    ) -> RestoreItem {
        let path = normalize_path(&sel.path).unwrap_or_else(|_| sel.path.clone());
        let mut item = RestoreItem {
            path: path.clone(),
            point: sel.point.clone(),
            source: String::new(),
            target_name: path.clone(),
            encrypted: false,
            plain_name: None,
            size: None,
            stored_size: 0,
            stored_mtime_ns: 0,
            mtime_ns: 0,
            target: TargetState::Absent,
            sameness: Sameness::NotApplicable,
            action: ItemAction::Write,
        };
        let chosen = match resolve(backup, &path, &sel.point) {
            Ok(c) => c,
            Err(error) => {
                item.action = ItemAction::Error { error };
                return item;
            }
        };
        item.source = chosen.source.clone();
        item.target_name = chosen.target_name.clone();
        item.encrypted = chosen.encrypted;
        item.plain_name = chosen.plain_name.clone();
        item.size = chosen.size;
        item.stored_size = chosen.stored_size;
        item.stored_mtime_ns = chosen.stored_mtime_ns;
        item.mtime_ns = chosen.mtime_ns;

        if let Err(error) = self.check_target(&chosen, &sel.point) {
            item.action = ItemAction::Error { error };
            return item;
        }
        let target = join_rel(&self.root, &chosen.target_name);
        item.target = target_state(&target);
        let error = match &item.target {
            TargetState::Absent => return item,
            TargetState::File { .. } => self.guard.check(&target, &chosen.target_name).err(),
            TargetState::Dir => Some(RestoreError::TargetIsDir {
                name: chosen.target_name.clone(),
            }),
            TargetState::Link | TargetState::Other => Some(RestoreError::TargetIsLink {
                name: chosen.target_name.clone(),
            }),
            TargetState::Unreadable { message } => Some(RestoreError::TargetUnreadable {
                message: message.clone(),
            }),
        };
        if let Some(error) = error {
            item.action = ItemAction::Error { error };
            return item;
        }
        item.sameness = self.compare(&chosen, &target, &item.target);
        item.action = match (item.sameness, policy) {
            (Sameness::Identical { .. }, _) => ItemAction::SkipIdentical,
            (_, RestoreConflict::Confirm) => ItemAction::Conflict,
            (_, RestoreConflict::Overwrite) => ItemAction::Replace,
            (_, RestoreConflict::Skip) => ItemAction::SkipByPolicy,
        };
        item
    }

    /// Text checks of the names, the stored copy, then real-path checks of
    /// the existing folders on the way.
    fn check_target(&mut self, c: &Chosen, point: &RestorePoint) -> Result<(), RestoreError> {
        validate_source(&c.source, point)?;
        validate_target_name(&c.target_name)?;
        if let Some(p) = &c.plain_name {
            validate_target_name(p)?;
        }
        match open_source(&self.project, &c.source) {
            Ok((_, md)) if md.len() == c.stored_size && mtime_ns_of(&md) == c.stored_mtime_ns => {}
            Ok(_) => return Err(RestoreError::SourceChanged),
            Err(SourceOpen::Missing) => return Err(RestoreError::SourceMissing),
            Err(SourceOpen::NotAFile(message)) => {
                return Err(RestoreError::SourceNotAFile { message });
            }
            Err(SourceOpen::Io(e)) => {
                return Err(RestoreError::SourceUnreadable {
                    message: e.to_string(),
                });
            }
        }
        let segs: Vec<&str> = c.target_name.split('/').collect();
        let mut rel = String::new();
        for seg in &segs[..segs.len().saturating_sub(1)] {
            if !rel.is_empty() {
                rel.push('/');
            }
            rel.push_str(seg);
            let r = match self.checked_dirs.get(&rel) {
                Some(r) => r.clone(),
                None => {
                    let r = check_ancestor(&self.root, &rel, &self.guard);
                    self.checked_dirs.insert(rel.clone(), r.clone());
                    r
                }
            };
            // `Ok(false)`: missing, the rest will be created.
            if !r? {
                break;
            }
        }
        Ok(())
    }

    /// Compares an existing target file with the chosen copy.
    fn compare(&self, c: &Chosen, target: &Path, state: &TargetState) -> Sameness {
        let TargetState::File { size, mtime_ns } = *state else {
            return Sameness::Unknown;
        };
        if !c.encrypted {
            if size != c.stored_size {
                return Sameness::Differs;
            }
            let source = match open_source(&self.project, &c.source) {
                Ok((f, _)) => blake3_reader(f),
                Err(_) => return Sameness::Unknown,
            };
            let target = open_nofollow(target).and_then(blake3_reader);
            return match (target, source) {
                (Ok(a), Ok(b)) if a == b => Sameness::Identical {
                    basis: SameBasis::Hash,
                },
                (Ok(_), Ok(_)) => Sameness::Differs,
                _ => Sameness::Unknown,
            };
        }
        // Encrypted: never decrypted just to compare. Unknown plaintext size
        // (inferred, history, stale record): unknown.
        let Some(plain) = c.size else {
            return Sameness::Unknown;
        };
        if size != plain {
            return Sameness::Differs;
        }
        if let (Some(key), Some(h)) = (self.hash_key, c.hash.as_deref())
            && is_keyed_hash(h)
        {
            let mut hasher = key.hasher();
            let hashed = open_nofollow(target).and_then(|f| hasher.update_reader(f).map(|_| ()));
            return match hashed {
                Ok(()) if HashKey::format(&hasher.finalize()) == h => Sameness::Identical {
                    basis: SameBasis::KeyedHash,
                },
                Ok(()) => Sameness::Differs,
                Err(_) => Sameness::Unknown,
            };
        }
        if mtime_ns.saturating_sub(c.mtime_ns).unsigned_abs() <= MTIME_TOLERANCE_NS.unsigned_abs() {
            Sameness::Identical {
                basis: SameBasis::Metadata,
            }
        } else {
            Sameness::Unknown
        }
    }
}

/// Checks one existing ancestor `rel` of a target below `root`: a real
/// folder (not a link, junction or file) whose real path passes the
/// [`RealGuard`]. `Ok(false)` when it does not exist.
pub(crate) fn check_ancestor(
    root: &Path,
    rel: &str,
    guard: &RealGuard,
) -> Result<bool, RestoreError> {
    let p = join_rel(root, rel);
    match fs::symlink_metadata(&p) {
        Ok(m) if m.file_type().is_symlink() => Err(RestoreError::AncestorIsLink {
            name: rel.to_string(),
        }),
        Ok(m) if m.is_dir() => guard.check(&p, rel).map(|()| true),
        Ok(_) => Err(RestoreError::AncestorNotDir {
            name: rel.to_string(),
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(RestoreError::TargetUnreadable {
            message: e.to_string(),
        }),
    }
}
