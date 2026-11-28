//! Builds the full backup plan before any file is touched.
//!
//! The planner decides *everything* a run will do (CLAUDE.md); the copier only
//! executes [`Plan::actions`] in order. Inputs are the scanner result, the
//! manifest loaded from the destination and a few facts about the destination
//! (case sensitivity, free space). At the destination the planner only reads
//! metadata (`symlink_metadata`), never contents, so cloud "online-only" files
//! are not downloaded (spec 11.4). Source files are read only to hash them in
//! the hash comparison mode.
//!
//! See `docs/spec.md` ch.4, 7, 9 and 11.4 – 11.10.
//!
//! # Decision summary
//!
//! A metadata-free analysis pass (shared with [`plan_orphan_cleanup`]) runs
//! first:
//!
//! 1. Validate each scanned path like the manifest does (no `..`, not absolute,
//!    not in the management folder, ...) → error item if invalid. App temp names
//!    (`.x.<uuid>.gbtmp`) are errors too: the copier's cleanup would delete them.
//!    Windows-invalid names give a warning (whatever the destination OS).
//! 2. Decide encryption; the stored name is the path, plus `.age` when encrypted.
//! 3. Name conflicts among the new targets (files *and* empty folders, including
//!    folder prefixes): exact stored-name collisions, case-only collisions on a
//!    case-insensitive destination, and "file here vs folder here". Winner: the
//!    file already backed up under that name, then plain, then path order; the
//!    others are error items.
//! 4. Claims on manifest records, only for the *same logical file*: the record
//!    with the same path (including an encryption toggle); on a
//!    case-insensitive destination a record whose path differs only in case
//!    (case-only rename); with a rebuilt manifest, record `x.age` for an
//!    encrypted source `x` (when the source has no `x.age`). Claimed records are
//!    never deletions; their old copies go to `versions/`.
//! 5. Old records that are no longer scanned and sit where a new target needs a
//!    folder are moved into `versions/` (`MoveToVersions`, not a deletion, so
//!    not subject to the holds or the threshold).
//! 6. A target whose name is still held by a *different* file's backup waits:
//!    a `Warn` item while the old copy can still go away (sync mode, or it is
//!    being moved in this run), an `Error` in overwrite mode. A target where an
//!    old backed-up folder still has files is an `Error`, or a `Warn` when all
//!    of them are deleted in this run (the copier then removes the empty folder).
//!
//! Then each accepted target is compared with its record using destination
//! metadata (see [`plan`]). In sync mode the unclaimed, no-longer-scanned records
//! are deletions unless a [`DeletionHold`] applies. Records the scanner could not
//! read (an `Unreadable` skip, or inside one) are never deletions.
//!
//! # Contract with the copier
//!
//! The copier executes the actions in order and makes no decisions:
//!
//! - refuse to start unless [`Plan::verdict`] is `Proceed` (or the user
//!   confirmed a `NeedsConfirmation` plan);
//! - before an action, check that the destination still matches
//!   [`Action::expected_dest`] (and each [`VersionMove`]'s expected size and
//!   mtime); a mismatch is an error for that file, never a clobber;
//! - every rename into a final name is no-replace (`renameat2(RENAME_NOREPLACE)`
//!   on Linux, `renamex_np(RENAME_EXCL)` on macOS, `MoveFileExW` without
//!   `MOVEFILE_REPLACE_EXISTING` on Windows). An `Update` without versions
//!   first moves the current copy aside, so even its final rename does not
//!   replace (see `copier`);
//! - `versions/` and `deleted/` moves never replace: on a name collision add
//!   `-2`, `-3`, ... before the extension (11.7);
//! - a version / supersede move whose source is already gone at run time is
//!   skipped and logged, not an error;
//! - after adding a version, prune that file's versions beyond
//!   [`Plan::version_generations`] (always ≥ 1), touching only stamp-named files
//!   directly inside `versions/<path>/`;
//! - remove the `supersedes` records before inserting the new one; record the
//!   destination file's own size and mtime (`dest_size`, `dest_mtime_ns`) after
//!   writing, and on `RefreshRecord` take them from `expected_dest`;
//! - preserve the source mtime on every stored file, encrypted ones included;
//! - record the BLAKE3 of the *plaintext* bytes actually read when
//!   [`Plan::compare`] is `Hash` or the file is encrypted (11.4);
//! - after `MoveToDeleted`, remove parent folders that became empty (never the
//!   project folder itself, never the management folder);
//! - a write that fails (e.g. a Windows-invalid name) becomes an error, not a
//!   retry with another name.

mod names;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use unicode_normalization::UnicodeNormalization;

use crate::crypto::hashkey::{HashKey, is_keyed_hash};
use crate::dest::{is_temp_name, verbatim_path};
use crate::manifest::{Manifest, ManifestEntry, normalize_path};
use crate::scanner::{EntryKind, ScanEntry, ScanResult, SkipReason};

pub use names::{
    DELETED_DIR, ENCRYPTED_SUFFIX, VERSIONS_DIR, WindowsNameProblem, deleted_path, deleted_stamp,
    estimated_stored_size, extension, first_windows_name_problem, version_path, version_stamp,
    windows_name_problem,
};

/// Mtime tolerance (spec 11.5) between the destination and its record, and
/// for rebuilt records: FAT/exFAT precision, cloud and SMB drift.
pub const DEFAULT_MTIME_TOLERANCE_NS: i64 = 2_000_000_000;
/// Deletions above this share of the manifest need confirmation (spec 11.6).
pub const DEFAULT_DELETE_THRESHOLD_PERCENT: u32 = 30;
/// ... but only from this many deletions on (spec 11.6).
pub const DEFAULT_DELETE_MIN_COUNT: usize = 10;
/// Old versions kept per file (spec 9).
pub const DEFAULT_VERSION_GENERATIONS: u32 = 5;
/// Free space that must remain after the run (spec 9 / 11.5): 1 GiB.
pub const DEFAULT_MIN_FREE_BYTES: u64 = 1 << 30;

// ---------------------------------------------------------------- options

/// Backup mode (ch.4). The default is the one that never deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Sync,
    #[default]
    Overwrite,
}

/// How a source file is compared with its last backup (ch.4 / 11.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Compare {
    #[default]
    MtimeSize,
    Hash,
}

/// What to do when the destination copy is newer than the source (ch.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DestNewerPolicy {
    /// Overwrite; the destination copy is always kept in `versions/`.
    #[default]
    Overwrite,
    /// Do not copy; report a skip.
    WarnSkip,
}

/// Which files are stored encrypted (ch.9 / 11.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionPolicy {
    #[default]
    Off,
    SecretsOnly,
    All,
}

/// What started the run (11.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Manual,
    Schedule,
    Startup,
    Watch,
}

/// Settings of one backup setting that affect the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanOptions {
    pub mode: Mode,
    pub compare: Compare,
    /// Destination-vs-record mtimes (and rebuilt records) within this many
    /// nanoseconds are equal (inclusive). The source is compared with its
    /// record exactly.
    pub mtime_tolerance_ns: i64,
    pub dest_newer: DestNewerPolicy,
    /// Deletions strictly above this percentage of the manifest entries ...
    pub delete_threshold_percent: u32,
    /// ... and at least this many deletions need confirmation.
    pub delete_min_count: usize,
    /// Keep the overwritten copy in `versions/` on normal updates.
    pub versions: bool,
    /// Versions kept per file (≥ 1); the copier prunes older ones.
    pub version_generations: u32,
    pub encryption: EncryptionPolicy,
    pub free_space_check: bool,
    pub min_free_bytes: u64,
    /// Local key for the keyed hashes of encrypted entries (11.4). Never
    /// serialized. `None`: encrypted contents cannot be compared by hash and
    /// are copied again when a hash check would be needed.
    #[serde(skip)]
    pub hash_key: Option<HashKey>,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            compare: Compare::default(),
            mtime_tolerance_ns: DEFAULT_MTIME_TOLERANCE_NS,
            dest_newer: DestNewerPolicy::default(),
            delete_threshold_percent: DEFAULT_DELETE_THRESHOLD_PERCENT,
            delete_min_count: DEFAULT_DELETE_MIN_COUNT,
            versions: true,
            version_generations: DEFAULT_VERSION_GENERATIONS,
            encryption: EncryptionPolicy::default(),
            free_space_check: true,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            hash_key: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanOptionsError {
    #[error("version_generations must be at least 1")]
    ZeroGenerations,
    #[error("mtime_tolerance_ns must not be negative")]
    NegativeTolerance,
}

impl PlanOptions {
    /// The settings layer validates before saving; [`plan`] additionally
    /// clamps (generations to ≥ 1, tolerance to ≥ 0).
    pub fn validate(&self) -> Result<(), PlanOptionsError> {
        if self.version_generations == 0 {
            return Err(PlanOptionsError::ZeroGenerations);
        }
        if self.mtime_tolerance_ns < 0 {
            return Err(PlanOptionsError::NegativeTolerance);
        }
        Ok(())
    }
}

/// Facts about this run (kept apart from the settings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunContext {
    pub trigger: Trigger,
    pub run_id: String,
    /// Run start time, in the offset the folder names should use (normally the
    /// PC's local offset). Used for `versions/` and `deleted/` names.
    pub started_at: OffsetDateTime,
}

/// Facts about the destination, obtained by the caller.
#[derive(Debug, Clone, Copy)]
pub struct DestInfo<'a> {
    /// `<dest_root>/<project_name>`.
    pub project_dir: &'a Path,
    /// From `dest::probe_case_sensitive`.
    pub case_sensitive: bool,
    /// Free bytes on the destination volume, if the OS could tell.
    pub free_space: Option<u64>,
}

// ---------------------------------------------------------------- plan types

/// What was at an action's `stored_name` when planning. The copier verifies it
/// before acting (before any version move of that action).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExpectedDest {
    Absent,
    File { size: u64, mtime_ns: i64 },
}

/// One step for the copier. String paths ending in `_path` (`version_path`,
/// `deleted_path`) are relative to the management folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub op: Op,
    /// NFC source path relative to the root (the manifest `path`).
    pub path: String,
    /// Name at the destination, relative to the project folder (`/`-separated,
    /// as on disk: an existing record's name is kept even if not NFC).
    pub stored_name: String,
    /// Real on-disk source path (scanner `source_path`). `None` for operations
    /// on destination copies only.
    pub source_path: Option<PathBuf>,
    /// Source size / mtime as scanned (for record-only operations: as recorded).
    pub size: u64,
    pub mtime_ns: i64,
    /// BLAKE3 (hex) of the plaintext source if the planner computed it.
    pub hash: Option<String>,
    pub encrypted: bool,
    pub is_secret: bool,
    pub reason: ActionReason,
    /// Manifest paths whose records this action replaces (same logical file).
    pub supersedes: Vec<String>,
    /// State of `stored_name` at plan time.
    pub expected_dest: ExpectedDest,
}

/// A destination file moved into `versions/` before the new copy is renamed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionMove {
    /// Existing name at the destination (as on disk).
    pub stored_name: String,
    /// `versions/<path>/<YYYYMMDD-HHMMSS><ext>`; the copier adds `-2`... on a
    /// collision.
    pub version_path: String,
    /// The file as seen at plan time.
    pub expected_size: u64,
    pub expected_mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Op {
    /// Copy to `stored_name`; nothing is there.
    Add,
    /// Copy over / instead of existing destination files. `keep_version` is
    /// true iff `versions` is non-empty; each listed file is moved into
    /// `versions/` first (`stored_name` itself and/or older names of the same
    /// logical file).
    Update {
        keep_version: bool,
        versions: Vec<VersionMove>,
    },
    /// No copy; only update the manifest record (size, mtime, hash) — the
    /// content was proven equal by hash.
    RefreshRecord,
    /// Create the (ignored, empty) folder `stored_name` (11.2). Not recorded.
    CreateDir,
    /// Move an old backed-up file that blocks a folder needed by the next
    /// action into `version_path`, and drop its record. Not a deletion: the
    /// content is kept.
    MoveToVersions { version_path: String },
    /// Sync mode: move the destination copy to `deleted_path` and drop the record.
    MoveToDeleted { deleted_path: String },
    /// The destination copy is already gone; drop the record.
    ForgetRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionReason {
    /// Not backed up yet.
    New,
    /// Recorded in the manifest but the destination copy is gone.
    MissingAtDest,
    /// The source changed.
    Changed,
    /// Content equal (hash), metadata changed or hash not yet recorded.
    MetadataOnly,
    /// The destination copy changed since the last backup (not newer).
    DestChanged,
    /// The destination copy is newer than the source; overwritten by policy.
    DestNewer,
    /// A file not in the manifest is already at the destination.
    UnknownAtDest,
    /// The stored name changes (encryption turned on/off).
    EncryptionChanged,
    /// Takes over the record of the same logical file under another name
    /// (case-only rename, or rebuilt `x.age` for encrypted `x`).
    Supersedes,
    /// An ignored empty folder to create.
    EmptyDir,
    /// An old file sits where a new folder is needed (`MoveToVersions`).
    BlocksFolder,
    /// Sync mode: deleted at the source, or no longer backed up.
    NoLongerBackedUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemLevel {
    /// Not processed, not an error (shown in the preview, logged as `skip`).
    Skip,
    /// Processed (or retried on a later run), but the user should know.
    Warn,
    /// Not processed; counts as an error of the run.
    Error,
}

/// A per-file note that is not (only) an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub path: String,
    pub level: ItemLevel,
    pub issue: Issue,
    /// The path is a scanned file that looks like a secret (11.16). Files
    /// the scanner skipped are not matched and stay `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Issue {
    /// Reported by the scanner (links, presets, NFC collisions, ...). Skip.
    Scanner { reason: SkipReason, is_dir: bool },
    /// The destination copy is newer than the source. Skip (WarnSkip policy)
    /// or Warn (Overwrite policy; the copy is kept in `versions/`).
    DestNewer {
        dest_mtime_ns: i64,
        source_mtime_ns: i64,
    },
    /// Not usable on Windows (11.8). Warn; a failed write becomes an error.
    WindowsInvalidName {
        segment: String,
        problem: WindowsNameProblem,
    },
    /// Same name ignoring case as `with` on a case-insensitive destination. Error.
    CaseCollision { with: String },
    /// Same stored name as `with` (e.g. encrypted `x` and plain `x.age`). Error.
    StoredNameCollision { with: String, stored_name: String },
    /// One target needs `stored_name` as a file and `with` needs it as a
    /// folder (or the other way round). Error.
    PathConflict { with: String, stored_name: String },
    /// Path that the manifest cannot hold (escapes the folder, management
    /// folder, ...). Error.
    InvalidPath { message: String },
    /// Looks like an app temp file (`.x.<uuid>.gbtmp`). Error.
    ReservedTempName,
    /// The source could not be read for hashing. Error.
    SourceUnreadable { message: String },
    /// Something other than a file is at the destination name. Error.
    DestNotAFile,
    /// A file is at the destination where an empty folder should be. Error.
    DestOccupied,
    /// The destination metadata could not be read. Error.
    DestUnreadable { message: String },
    /// The destination name still holds the backup of another file
    /// (`held_by`). Warn: copied on a later run, once that copy is moved
    /// (sync-mode deletion, or a rename in this run). Error in overwrite mode
    /// when nothing will move it (use "Clean up files no longer in scope").
    NameHeldByOldFile { held_by: String },
    /// A folder is needed where a file that is still backed up (`held_by`)
    /// sits. Error.
    BlockedByOldFile { held_by: String },
    /// An old backed-up folder with files is where this file should go. Warn
    /// when all of them are deleted in this run (retried next run), Error
    /// otherwise.
    BlockedByOldFolder { count: usize },
}

/// Why deletions are suppressed entirely (11.6, ch.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeletionHold {
    /// The source folder does not exist or cannot be listed.
    SourceMissing,
    /// The source folder has nothing but `.git`.
    SourceEmpty,
    /// No Git repository was found in the target folder (11.2).
    NoRepositories,
    /// The scanner found no ignored file.
    NoIgnoredFiles,
    /// No `.gitignore` was found.
    NoGitignore,
    /// No manifest (first run, or lost before a rebuild).
    ManifestAbsent,
    /// The manifest was rebuilt from the destination (11.4).
    ManifestRebuilt,
    /// The scanner reported warnings (unreadable `.gitignore`, invalid lines,
    /// unresolved gitdir, ...): the ignored set may be incomplete. Only the
    /// warnings that belong to no repository (found while searching the
    /// target folder) count here; a repository's own warnings hold only its
    /// deletions ([`RepoHoldReason::ScanWarnings`]).
    ScanWarnings { count: usize },
}

/// Why the deletions of one repository of the target folder are held (11.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepoHoldReason {
    /// The repository was seen before (manifest `repos`) and is not found
    /// now (removed, moved, renamed, its `.git` gone, or not reachable).
    Missing,
    /// The repository was found but could not be scanned.
    Unreadable { message: String },
    /// Its scan found no ignored file.
    NoIgnoredFiles,
    /// It has no `.gitignore`.
    NoGitignore,
    /// Its scan reported warnings.
    ScanWarnings { count: u64 },
}

/// A repository whose deletion candidates are kept (11.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoHold {
    /// Path below the target folder (`""` = the target itself).
    pub path: String,
    pub reasons: Vec<RepoHoldReason>,
    /// Manifest records kept by this hold (not counted as deletions).
    pub held: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeletionCheck {
    /// Non-empty: no deletion action at all.
    pub holds: Vec<DeletionHold>,
    /// Deletion candidates: `MoveToDeleted` + `ForgetRecord` actions plus
    /// candidates that became error items. Used for the threshold.
    pub count: usize,
    /// The 30% denominator: manifest entries.
    pub manifest_count: usize,
    pub threshold_percent: u32,
    pub min_count: usize,
    pub exceeds_threshold: bool,
    /// Manifest paths kept because the scanner could not read them (or a
    /// parent folder).
    pub protected: Vec<String>,
    /// Repositories whose deletions are held (the other repositories'
    /// deletions go on, still subject to the threshold), sorted by path.
    #[serde(default)]
    pub held_repos: Vec<RepoHold>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SafetyReason {
    TooManyDeletions {
        deletions: usize,
        manifest_count: usize,
        threshold_percent: u32,
        min_count: usize,
    },
    InsufficientSpace {
        free_bytes: u64,
        bytes_to_write: u64,
        min_free_bytes: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Proceed,
    /// Manual runs only: show the preview and ask.
    NeedsConfirmation {
        reason: SafetyReason,
    },
    /// Do not run (non-manual run that would need confirmation, or not
    /// enough free space).
    Abort {
        reason: SafetyReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanNote {
    /// Free-space check is on but the free space is unknown; the run proceeds
    /// (writes go through temp files, so running out cannot corrupt copies).
    FreeSpaceUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanCounts {
    pub add: u64,
    pub update: u64,
    pub refresh: u64,
    pub create_dir: u64,
    /// `MoveToVersions`.
    pub retire: u64,
    /// `MoveToDeleted`.
    pub delete: u64,
    /// `ForgetRecord`.
    pub forget: u64,
    pub unchanged: u64,
    pub skip: u64,
    pub warn: u64,
    pub error: u64,
}

/// Everything a run will do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub run_id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    pub trigger: Trigger,
    pub mode: Mode,
    pub compare: Compare,
    /// No manifest yet (11.10). The orchestrator only allows manual runs.
    pub first_run: bool,
    /// Writes in path order (a `MoveToVersions` right before the write that
    /// needs it), then deletions in path order (11.5).
    pub actions: Vec<Action>,
    /// Skip / warn / error items, in path order.
    pub items: Vec<PlanItem>,
    pub counts: PlanCounts,
    /// Bytes `Add` + `Update` will write (encrypted sizes estimated).
    pub bytes_to_write: u64,
    pub deletion: DeletionCheck,
    pub verdict: Verdict,
    pub notes: Vec<PlanNote>,
    /// Secret-looking files with no manifest record yet (11.10).
    pub new_secrets: Vec<String>,
    /// ≥ 1.
    pub version_generations: u32,
    /// Repositories to record in the manifest (`Manifest::set_repos`): the
    /// ones scanned now, plus vanished ones that still own records (so that
    /// their files stay held until they come back).
    #[serde(default)]
    pub repos: Vec<String>,
    /// Stored names of the ignored empty folders this run keeps (whether
    /// they exist already or are created by a `CreateDir`). The copier never
    /// removes them when cleaning up empty parents after `MoveToDeleted`.
    #[serde(default)]
    pub empty_dirs: Vec<String>,
}

impl Plan {
    /// Sync-mode deletion actions.
    pub fn deletions(&self) -> impl Iterator<Item = &Action> {
        self.actions
            .iter()
            .filter(|a| a.reason == ActionReason::NoLongerBackedUp)
    }
}

/// Overwrite mode "Clean up files no longer in scope" (ch.4): what would be moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanCleanup {
    /// Non-empty: `actions` is empty.
    pub holds: Vec<DeletionHold>,
    /// `MoveToDeleted` / `ForgetRecord` actions for the user to confirm.
    pub actions: Vec<Action>,
    /// Orphans that cannot be moved (destination is a folder, unreadable).
    pub items: Vec<PlanItem>,
    pub protected: Vec<String>,
    /// Repositories whose orphans are not listed (same rules as sync).
    #[serde(default)]
    pub held_repos: Vec<RepoHold>,
}

// ---------------------------------------------------------------- helpers

/// BLAKE3 of a file, lowercase hex (the manifest `hash`).
pub fn hash_file(path: &Path) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// Identity of a destination name: NFC, and on a case-insensitive destination
/// each character replaced by its simple uppercase (when that is a single
/// character), which approximates the NTFS upcase table: `σ`/`Σ` are one name,
/// `ß`/`ẞ` and `i`/`İ` are not. Where it differs from NTFS it over-merges (the
/// safe direction: a spurious collision or wait, never an unnoticed
/// overwrite): final `ς` is folded with `Σ`, and the Kelvin sign is already
/// `K` after NFC.
pub fn dest_key(s: &str, case_sensitive: bool) -> String {
    let n = nfc(s);
    if case_sensitive {
        return n;
    }
    n.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

/// Proper folder prefixes of a `/`-separated name (`a/b/c` → `a`, `a/b`).
fn prefixes(s: &str) -> impl Iterator<Item = &str> {
    s.match_indices('/').map(|(i, _)| &s[..i])
}

fn mtime_differs(a: i64, b: i64, tol: i64) -> bool {
    (i128::from(a) - i128::from(b)).abs() > i128::from(tol)
}

fn system_time_ns(t: std::time::SystemTime) -> i64 {
    let ns = match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DestStat {
    Missing,
    File { size: u64, mtime_ns: i64 },
    Dir,
    Other,
    Error(String),
}

impl DestStat {
    fn expected(&self) -> ExpectedDest {
        match *self {
            DestStat::File { size, mtime_ns } => ExpectedDest::File { size, mtime_ns },
            _ => ExpectedDest::Absent,
        }
    }
}

/// `base` joined with a `/`-separated stored name, segment by segment (a
/// verbatim `\\?\` base does not accept `/`).
fn dest_path(base: &Path, stored_name: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for seg in stored_name.split('/') {
        p.push(seg);
    }
    p
}

/// Stats a destination name exactly as given (on-disk form, not re-normalized).
fn stat(base: &Path, stored_name: &str) -> DestStat {
    match fs::symlink_metadata(dest_path(base, stored_name)) {
        Ok(md) if md.is_file() => match md.modified() {
            Ok(t) => DestStat::File {
                size: md.len(),
                mtime_ns: system_time_ns(t),
            },
            Err(e) => DestStat::Error(format!("modification time unavailable: {e}")),
        },
        Ok(md) if md.is_dir() => DestStat::Dir,
        Ok(_) => DestStat::Other,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    // A name the OS rejects (e.g. `a<b` on Windows): nothing
                    // can be there; the write will fail and be reported.
                    | io::ErrorKind::InvalidFilename
            ) =>
        {
            DestStat::Missing
        }
        Err(e) => DestStat::Error(e.to_string()),
    }
}

enum SourceState {
    Missing,
    Empty,
    Present,
}

fn source_state(root: &Path) -> SourceState {
    match fs::read_dir(root) {
        Err(_) => SourceState::Missing,
        Ok(rd) => {
            let mut any = false;
            for e in rd {
                match e {
                    Ok(e) if e.file_name() == ".git" => {}
                    // An unreadable entry still means "not empty".
                    _ => {
                        any = true;
                        break;
                    }
                }
            }
            if any {
                SourceState::Present
            } else {
                SourceState::Empty
            }
        }
    }
}

/// Conditions under which nothing may be deleted (11.6, ch.4). Shared by sync
/// deletions and [`plan_orphan_cleanup`].
pub fn deletion_holds(scan: &ScanResult, manifest: Option<&Manifest>) -> Vec<DeletionHold> {
    let mut holds = Vec::new();
    match source_state(&scan.root) {
        SourceState::Missing => holds.push(DeletionHold::SourceMissing),
        SourceState::Empty => holds.push(DeletionHold::SourceEmpty),
        SourceState::Present => {}
    }
    if scan.repos.is_empty() {
        holds.push(DeletionHold::NoRepositories);
    }
    if !scan.entries.iter().any(|e| e.kind == EntryKind::File) {
        holds.push(DeletionHold::NoIgnoredFiles);
    }
    if !scan.gitignore_found {
        holds.push(DeletionHold::NoGitignore);
    }
    match manifest {
        None => holds.push(DeletionHold::ManifestAbsent),
        Some(m) if m.is_rebuilt() => holds.push(DeletionHold::ManifestRebuilt),
        Some(_) => {}
    }
    let target_warnings = scan.target_warning_count();
    if target_warnings > 0 {
        holds.push(DeletionHold::ScanWarnings {
            count: target_warnings,
        });
    }
    holds
}

/// The repositories of the target folder, for the per-repository holds
/// (11.6). Every record belongs to the repository with the longest matching
/// path prefix, among those scanned now and those in the manifest.
struct Repos {
    /// Known repository paths, longest first.
    known: Vec<String>,
    /// Hold reasons per repository (empty: not held).
    reasons: HashMap<String, Vec<RepoHoldReason>>,
    /// Scanned now.
    current: HashSet<String>,
}

/// Whether a repository of the manifest that is not found now is simply
/// part of a live repository again (11.6): its folder exists and lies in a
/// repository scanned now without any hold, and that scan walked it as an
/// ordinary folder (no skip, exclusion or unreadable entry covers it). Its
/// records then belong to that repository and follow its rules; holding
/// them as "missing" would keep them forever.
fn absorbed(scan: &ScanResult, path: &str, reasons: &HashMap<String, Vec<RepoHoldReason>>) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut abs = scan.root.clone();
    abs.extend(path.split('/'));
    if !abs.is_dir() {
        return false;
    }
    let Some(outer) = scan
        .repos
        .iter()
        .map(|r| nfc(&r.path))
        .filter(|r| r != path && under(path, r))
        .max_by_key(String::len)
    else {
        return false;
    };
    if reasons.get(&outer).is_none_or(|why| !why.is_empty()) {
        return false;
    }
    !scan
        .skipped
        .iter()
        .any(|s| s.is_dir && under(path, &nfc(&s.path)))
}

/// `path` is `repo` or below it (`""` contains everything).
fn under(path: &str, repo: &str) -> bool {
    repo.is_empty()
        || path == repo
        || (path.len() > repo.len()
            && path.starts_with(repo)
            && path[repo.len()..].starts_with('/'))
}

impl Repos {
    fn new(scan: &ScanResult, manifest: Option<&Manifest>) -> Self {
        let mut reasons: HashMap<String, Vec<RepoHoldReason>> = HashMap::new();
        let mut current = HashSet::new();
        for r in &scan.repos {
            let path = nfc(&r.path);
            let mut why = Vec::new();
            if let Some(message) = &r.error {
                why.push(RepoHoldReason::Unreadable {
                    message: message.clone(),
                });
            } else {
                if r.file_count == 0 {
                    why.push(RepoHoldReason::NoIgnoredFiles);
                }
                if !r.gitignore_found {
                    why.push(RepoHoldReason::NoGitignore);
                }
                if r.warning_count > 0 {
                    why.push(RepoHoldReason::ScanWarnings {
                        count: r.warning_count,
                    });
                }
            }
            current.insert(path.clone());
            reasons.insert(path, why);
        }
        if let Some(m) = manifest {
            for r in m.repos() {
                let path = nfc(&r);
                if current.contains(&path) || absorbed(scan, &path, &reasons) {
                    continue;
                }
                reasons.insert(path, vec![RepoHoldReason::Missing]);
            }
        }
        let mut known: Vec<String> = reasons.keys().cloned().collect();
        known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        Self {
            known,
            reasons,
            current,
        }
    }

    /// The repository a record belongs to.
    fn owner(&self, path: &str) -> Option<&str> {
        self.known
            .iter()
            .find(|r| under(path, r))
            .map(String::as_str)
    }

    /// The held repository a record belongs to, if any.
    fn held(&self, path: &str) -> Option<&str> {
        self.owner(path)
            .filter(|o| self.reasons.get(*o).is_some_and(|r| !r.is_empty()))
    }

    /// Per held repository, how many of `held` it keeps.
    fn summarize(&self, held: &[&ManifestEntry]) -> Vec<RepoHold> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for r in held {
            if let Some(o) = self.held(&r.path) {
                *counts.entry(o).or_default() += 1;
            }
        }
        let mut out: Vec<RepoHold> = counts
            .into_iter()
            .map(|(path, held)| RepoHold {
                path: path.to_string(),
                reasons: self.reasons.get(path).cloned().unwrap_or_default(),
                held,
            })
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// The list to record: the repositories scanned now, plus the vanished
    /// ones that still own a record that no live repository backs up now.
    fn to_record(&self, scan: &ScanResult, manifest: Option<&Manifest>) -> Vec<String> {
        let mut out: Vec<String> = self.current.iter().cloned().collect();
        if let Some(m) = manifest {
            let scanned: HashSet<String> = scan.entries.iter().map(|e| nfc(&e.path)).collect();
            let mut owning: HashSet<&str> = HashSet::new();
            for r in m.iter() {
                if scanned.contains(&r.path) {
                    continue;
                }
                if let Some(o) = self.owner(&r.path)
                    && !self.current.contains(o)
                {
                    owning.insert(o);
                }
            }
            out.extend(owning.into_iter().map(str::to_string));
        }
        out.sort();
        out
    }
}

fn is_protected(path: &str, unreadable: &[String]) -> bool {
    unreadable.iter().any(|u| {
        path == u
            || (path.len() > u.len()
                && path.starts_with(u.as_str())
                && path[u.len()..].starts_with('/'))
    })
}

// ---------------------------------------------------------------- analysis

/// A new destination name wanted by a scanned file or empty folder.
struct Target<'a> {
    entry: &'a ScanEntry,
    path: String,
    /// New stored name (NFC path, plus `.age` when encrypted).
    stored: String,
    encrypted: bool,
    is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// Same path.
    Own,
    /// Same logical file under another name.
    Sup,
    /// Blocks a folder; moved into versions/.
    Blocker,
}

/// Result of the metadata-free pass shared by [`plan`] and
/// [`plan_orphan_cleanup`].
struct Analysis<'a> {
    targets: Vec<Target<'a>>,
    accepted: Vec<bool>,
    own: Vec<Option<&'a ManifestEntry>>,
    sups: Vec<Vec<&'a ManifestEntry>>,
    blockers: Vec<Vec<&'a ManifestEntry>>,
    /// Unclaimed records no longer scanned (not protected, not held).
    deletions: Vec<&'a ManifestEntry>,
    protected: Vec<String>,
    /// Unclaimed records no longer scanned that belong to a held repository.
    held: Vec<&'a ManifestEntry>,
    items: Vec<PlanItem>,
}

fn item(items: &mut Vec<PlanItem>, path: &str, level: ItemLevel, issue: Issue) {
    items.push(PlanItem {
        path: path.to_string(),
        level,
        issue,
        is_secret: false,
    });
}

fn analyze<'a>(
    scan: &'a ScanResult,
    manifest: Option<&'a Manifest>,
    case_sensitive: bool,
    encryption: EncryptionPolicy,
    mode: Mode,
    deleting: bool,
    repos: Option<&Repos>,
) -> Analysis<'a> {
    let is_held = |path: &str| repos.is_some_and(|r| r.held(path).is_some());
    let key = |s: &str| dest_key(s, case_sensitive);
    let get = |path: &str| manifest.and_then(|m| m.get(path));
    let rebuilt = manifest.is_some_and(Manifest::is_rebuilt);
    let mut items = Vec::new();

    let scan_files: HashSet<String> = scan
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| nfc(&e.path))
        .collect();

    // 1. Targets.
    let mut targets: Vec<Target<'a>> = Vec::new();
    for e in &scan.entries {
        let path = match normalize_path(&e.path) {
            Ok(path) => path,
            Err(err) => {
                item(
                    &mut items,
                    &e.path,
                    ItemLevel::Error,
                    Issue::InvalidPath {
                        message: err.to_string(),
                    },
                );
                continue;
            }
        };
        let name = path.rsplit('/').next().unwrap_or(&path);
        if is_temp_name(name) {
            item(&mut items, &path, ItemLevel::Error, Issue::ReservedTempName);
            continue;
        }
        if let Some((segment, problem)) = first_windows_name_problem(&path) {
            item(
                &mut items,
                &path,
                ItemLevel::Warn,
                Issue::WindowsInvalidName { segment, problem },
            );
        }
        let is_dir = e.kind == EntryKind::EmptyDir;
        let encrypted = !is_dir
            && match encryption {
                EncryptionPolicy::Off => false,
                EncryptionPolicy::SecretsOnly => e.is_secret,
                EncryptionPolicy::All => true,
            };
        let stored = if encrypted {
            format!("{path}{ENCRYPTED_SUFFIX}")
        } else {
            path.clone()
        };
        targets.push(Target {
            entry: e,
            path,
            stored,
            encrypted,
            is_dir,
        });
    }
    let n = targets.len();

    // 2. Name conflicts among the targets.
    let backed_up =
        |t: &Target<'_>| !t.is_dir && get(&t.path).is_some_and(|r| nfc(&r.stored_name) == t.stored);
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        let (ta, tb) = (&targets[a], &targets[b]);
        (ta.is_dir, !backed_up(ta), ta.encrypted, &ta.path).cmp(&(
            tb.is_dir,
            !backed_up(tb),
            tb.encrypted,
            &tb.path,
        ))
    });
    let mut exact_files: HashMap<String, usize> = HashMap::new();
    let mut file_keys: HashMap<String, usize> = HashMap::new();
    let mut dir_keys: HashMap<String, usize> = HashMap::new();
    let mut accepted = vec![false; n];
    for i in order {
        let t = &targets[i];
        let k = key(&t.stored);
        let blocking_prefix = prefixes(&k).find_map(|p| file_keys.get(p).map(|&j| (j, p)));
        let conflict = if !t.is_dir {
            if let Some(&j) = exact_files.get(&nfc(&t.stored)) {
                Some(Issue::StoredNameCollision {
                    with: targets[j].path.clone(),
                    stored_name: t.stored.clone(),
                })
            } else if let Some(&j) = file_keys.get(&k) {
                Some(Issue::CaseCollision {
                    with: targets[j].path.clone(),
                })
            } else if let Some(&j) = dir_keys.get(&k) {
                Some(Issue::PathConflict {
                    with: targets[j].path.clone(),
                    stored_name: t.stored.clone(),
                })
            } else {
                blocking_prefix.map(|(j, p)| Issue::PathConflict {
                    with: targets[j].path.clone(),
                    stored_name: p.to_string(),
                })
            }
        } else if let Some(&j) = file_keys.get(&k) {
            Some(Issue::PathConflict {
                with: targets[j].path.clone(),
                stored_name: t.stored.clone(),
            })
        } else {
            blocking_prefix.map(|(j, p)| Issue::PathConflict {
                with: targets[j].path.clone(),
                stored_name: p.to_string(),
            })
        };
        if let Some(issue) = conflict {
            item(&mut items, &t.path, ItemLevel::Error, issue);
            continue;
        }
        accepted[i] = true;
        if t.is_dir {
            dir_keys.entry(k.clone()).or_insert(i);
        } else {
            exact_files.insert(nfc(&t.stored), i);
            file_keys.insert(k.clone(), i);
        }
        for p in prefixes(&k) {
            dir_keys.entry(p.to_string()).or_insert(i);
        }
    }

    // 3. Claims for the same logical file.
    let mut claims: HashMap<String, Claim> = HashMap::new();
    let mut own: Vec<Option<&ManifestEntry>> = vec![None; n];
    for (i, t) in targets.iter().enumerate() {
        if accepted[i] && !t.is_dir {
            own[i] = get(&t.path);
            if own[i].is_some() {
                claims.insert(t.path.clone(), Claim::Own);
            }
        }
    }
    let mut by_path_key: HashMap<String, Vec<&ManifestEntry>> = HashMap::new();
    let mut owner: HashMap<String, &ManifestEntry> = HashMap::new();
    let mut rec_dirs: HashMap<String, Vec<&ManifestEntry>> = HashMap::new();
    if let Some(m) = manifest {
        for r in m.iter() {
            if !scan_files.contains(&r.path) {
                by_path_key.entry(key(&r.path)).or_default().push(r);
            }
            let k = key(&r.stored_name);
            for p in prefixes(&k) {
                rec_dirs.entry(p.to_string()).or_default().push(r);
            }
            owner.entry(k).or_insert(r);
        }
    }
    let mut sups: Vec<Vec<&ManifestEntry>> = vec![Vec::new(); n];
    for (i, t) in targets.iter().enumerate() {
        if !accepted[i] || t.is_dir {
            continue;
        }
        let mut found: Vec<&ManifestEntry> = Vec::new();
        // (a) Case-only rename (a different file on a case-sensitive destination).
        if !case_sensitive && let Some(list) = by_path_key.get(&key(&t.path)) {
            found.extend(list.iter().filter(|r| r.path != t.path));
        }
        // (b) Rebuilt: `x.age` is the encrypted copy of `x`.
        if rebuilt
            && t.encrypted
            && let Some(list) = by_path_key.get(&key(&t.stored))
        {
            found.extend(list.iter().filter(|r| !r.encrypted));
        }
        for r in found {
            if !claims.contains_key(&r.path) {
                claims.insert(r.path.clone(), Claim::Sup);
                sups[i].push(r);
            }
        }
    }

    // 4. Old files where a target needs a folder.
    let mut blockers: Vec<Vec<&ManifestEntry>> = vec![Vec::new(); n];
    for i in 0..n {
        if !accepted[i] {
            continue;
        }
        let t = &targets[i];
        let k = key(&t.stored);
        let mut needed: Vec<&str> = prefixes(&k).collect();
        if t.is_dir {
            needed.push(&k);
        }
        for p in needed {
            let Some(&r) = owner.get(p) else { continue };
            if scan_files.contains(&r.path) {
                item(
                    &mut items,
                    &t.path,
                    ItemLevel::Error,
                    Issue::BlockedByOldFile {
                        held_by: r.path.clone(),
                    },
                );
                accepted[i] = false;
                break;
            }
            match claims.get(&r.path) {
                None => {
                    claims.insert(r.path.clone(), Claim::Blocker);
                    blockers[i].push(r);
                }
                Some(Claim::Blocker) => {} // moved by an earlier target
                Some(_) => {
                    item(
                        &mut items,
                        &t.path,
                        ItemLevel::Warn,
                        Issue::NameHeldByOldFile {
                            held_by: r.path.clone(),
                        },
                    );
                    accepted[i] = false;
                    break;
                }
            }
        }
    }

    let unreadable: Vec<String> = scan
        .skipped
        .iter()
        .filter(|s| matches!(s.reason, SkipReason::Unreadable { .. }))
        .map(|s| nfc(&s.path))
        .collect();
    let unclaimed_gone = |claims: &HashMap<String, Claim>| -> Vec<&'a ManifestEntry> {
        manifest
            .map(|m| {
                m.iter()
                    .filter(|r| !scan_files.contains(&r.path) && !claims.contains_key(&r.path))
                    .collect()
            })
            .unwrap_or_default()
    };
    let deleted_now: HashSet<&str> = if deleting {
        unclaimed_gone(&claims)
            .into_iter()
            .filter(|r| !is_protected(&r.path, &unreadable) && !is_held(&r.path))
            .map(|r| r.path.as_str())
            .collect()
    } else {
        HashSet::new()
    };

    // 5. Names still held by another file's backup.
    for i in 0..n {
        if !accepted[i] || targets[i].is_dir {
            continue;
        }
        let t = &targets[i];
        let k = key(&t.stored);
        let mut reject: Option<(ItemLevel, Issue)> = None;
        if let Some(&r) = owner.get(&k)
            && r.path != t.path
            && !sups[i].iter().any(|s| s.path == r.path)
        {
            let level = match claims.get(&r.path) {
                // Renamed / moved away in this run.
                Some(_) => ItemLevel::Warn,
                // Still backed up under this name and staying.
                None if scan_files.contains(&r.path) => ItemLevel::Error,
                // An old copy that sync mode can delete.
                None if mode == Mode::Sync => ItemLevel::Warn,
                None => ItemLevel::Error,
            };
            reject = Some((
                level,
                Issue::NameHeldByOldFile {
                    held_by: r.path.clone(),
                },
            ));
        } else if let Some(under) = rec_dirs.get(&k) {
            let all_deleted = under.iter().all(|r| deleted_now.contains(r.path.as_str()));
            let level = if all_deleted {
                ItemLevel::Warn
            } else {
                ItemLevel::Error
            };
            reject = Some((level, Issue::BlockedByOldFolder { count: under.len() }));
        }
        if let Some((level, issue)) = reject {
            item(&mut items, &t.path, level, issue);
            accepted[i] = false;
            // Its folder moves are not needed any more.
            for r in blockers[i].drain(..) {
                claims.remove(&r.path);
            }
        }
    }

    // 6. What is left: deletion candidates.
    let mut deletions = Vec::new();
    let mut protected = Vec::new();
    let mut held = Vec::new();
    for r in unclaimed_gone(&claims) {
        if is_protected(&r.path, &unreadable) {
            protected.push(r.path.clone());
        } else if is_held(&r.path) {
            held.push(r);
        } else {
            deletions.push(r);
        }
    }

    Analysis {
        targets,
        accepted,
        own,
        sups,
        blockers,
        deletions,
        protected,
        held,
        items,
    }
}

/// Deletion actions for `records` (sync deletions and orphan cleanup).
/// Returns (actions, items).
fn deletion_actions(
    records: &[&ManifestEntry],
    base: &Path,
    started_at: OffsetDateTime,
) -> (Vec<Action>, Vec<PlanItem>) {
    let mut actions = Vec::new();
    let mut items = Vec::new();
    for e in records {
        let d = stat(base, &e.stored_name);
        let op = match &d {
            DestStat::Missing => Op::ForgetRecord,
            DestStat::File { .. } => Op::MoveToDeleted {
                deleted_path: deleted_path(&e.stored_name, started_at),
            },
            DestStat::Dir | DestStat::Other => {
                item(&mut items, &e.path, ItemLevel::Error, Issue::DestNotAFile);
                continue;
            }
            DestStat::Error(message) => {
                item(
                    &mut items,
                    &e.path,
                    ItemLevel::Error,
                    Issue::DestUnreadable {
                        message: message.clone(),
                    },
                );
                continue;
            }
        };
        actions.push(record_action(
            e,
            op,
            ActionReason::NoLongerBackedUp,
            d.expected(),
        ));
    }
    (actions, items)
}

fn record_action(
    e: &ManifestEntry,
    op: Op,
    reason: ActionReason,
    expected_dest: ExpectedDest,
) -> Action {
    Action {
        op,
        path: e.path.clone(),
        stored_name: e.stored_name.clone(),
        source_path: None,
        size: e.size,
        mtime_ns: e.mtime_ns,
        hash: e.hash.clone(),
        encrypted: e.encrypted,
        is_secret: false,
        reason,
        supersedes: Vec::new(),
        expected_dest,
    }
}

/// Overwrite-mode helper "Clean up files no longer in scope" (ch.4): manifest records
/// no longer in the scan, for the user to confirm. Uses the same analysis as
/// [`plan`] (records taken over by a renamed file, or moved because they block
/// a folder, are not orphans) and the same holds: when any holds, nothing is
/// listed.
pub fn plan_orphan_cleanup(
    scan: &ScanResult,
    manifest: Option<&Manifest>,
    dest: &DestInfo<'_>,
    encryption: EncryptionPolicy,
    started_at: OffsetDateTime,
) -> OrphanCleanup {
    let holds = deletion_holds(scan, manifest);
    if !holds.is_empty() || manifest.is_none() {
        return OrphanCleanup {
            holds,
            actions: Vec::new(),
            items: Vec::new(),
            protected: Vec::new(),
            held_repos: Vec::new(),
        };
    }
    let repos = Repos::new(scan, manifest);
    let a = analyze(
        scan,
        manifest,
        dest.case_sensitive,
        encryption,
        Mode::Overwrite,
        false,
        Some(&repos),
    );
    let (actions, items) =
        deletion_actions(&a.deletions, &verbatim_path(dest.project_dir), started_at);
    OrphanCleanup {
        holds,
        actions,
        items,
        protected: a.protected,
        held_repos: repos.summarize(&a.held),
    }
}

// ---------------------------------------------------------------- plan

struct Planner<'a> {
    opts: &'a PlanOptions,
    base: PathBuf,
    case_sensitive: bool,
    rebuilt: bool,
    started_at: OffsetDateTime,
    tol: i64,
    items: Vec<PlanItem>,
    unchanged: u64,
    /// Keys of destination files already moved by an action of this plan.
    moved: HashSet<String>,
}

impl Planner<'_> {
    fn item(&mut self, path: &str, level: ItemLevel, issue: Issue) {
        item(&mut self.items, path, level, issue);
    }

    fn key(&self, s: &str) -> String {
        dest_key(s, self.case_sensitive)
    }

    /// `MoveToVersions` actions for the records blocking target `t`'s folders.
    /// `None` (with an error item) if a blocker cannot be inspected.
    fn blocker_moves(
        &mut self,
        t: &Target<'_>,
        blockers: &[&ManifestEntry],
    ) -> Option<Vec<Action>> {
        let mut out: Vec<Action> = Vec::new();
        for r in blockers {
            let k = self.key(&r.stored_name);
            if self.moved.contains(&k) {
                continue;
            }
            let d = stat(&self.base, &r.stored_name);
            let op = match &d {
                DestStat::File { .. } => Op::MoveToVersions {
                    version_path: version_path(&r.path, &r.stored_name, self.started_at),
                },
                DestStat::Missing => Op::ForgetRecord,
                DestStat::Dir | DestStat::Other => {
                    // A folder already: nothing blocks.
                    continue;
                }
                DestStat::Error(message) => {
                    let message = message.clone();
                    self.item(&t.path, ItemLevel::Error, Issue::DestUnreadable { message });
                    for a in &out {
                        self.moved.remove(&self.key(&a.stored_name));
                    }
                    return None;
                }
            };
            self.moved.insert(k);
            out.push(record_action(
                r,
                op,
                ActionReason::BlocksFolder,
                d.expected(),
            ));
        }
        Some(out)
    }

    /// Decides one accepted file target. `own` is the record with the same
    /// path, `sup` the records of the same logical file under other names.
    fn decide(
        &mut self,
        t: &Target<'_>,
        own: Option<&ManifestEntry>,
        sup: &[&ManifestEntry],
    ) -> Option<Action> {
        let src = t.entry;
        let same = own.filter(|r| nfc(&r.stored_name) == t.stored);
        // Keep the on-disk form of an existing name (e.g. NFD from a rebuild).
        let stored = same.map_or_else(|| t.stored.clone(), |r| r.stored_name.clone());
        let d = match stat(&self.base, &stored) {
            DestStat::Error(message) => {
                self.item(&t.path, ItemLevel::Error, Issue::DestUnreadable { message });
                return None;
            }
            DestStat::Dir | DestStat::Other => {
                self.item(&t.path, ItemLevel::Error, Issue::DestNotAFile);
                return None;
            }
            d => d,
        };

        // Destination names to move into versions/ first. Old names of this
        // logical file are always kept.
        let mut retire: Vec<String> = sup.iter().map(|s| s.stored_name.clone()).collect();
        let mut hash = None;
        let reason;
        let mut keep_current = false;

        match (own, same) {
            (Some(r), Some(_)) if sup.is_empty() => {
                let DestStat::File {
                    size: dsize,
                    mtime_ns: dmtime,
                } = d
                else {
                    return Some(self.action(
                        t,
                        &stored,
                        Op::Add,
                        ActionReason::MissingAtDest,
                        None,
                        &[],
                        ExpectedDest::Absent,
                    ));
                };
                let dest_changed = match (r.dest_size, r.dest_mtime_ns) {
                    (Some(ds), Some(dm)) => dsize != ds || mtime_differs(dmtime, dm, self.tol),
                    // A rebuilt record *is* the destination metadata.
                    _ if self.rebuilt => false,
                    // Older manifests: the copier preserves the source mtime,
                    // so a plain copy matches the record's size and mtime; an
                    // encrypted copy's size differs, compare its mtime only.
                    _ => {
                        (!r.encrypted && dsize != r.size)
                            || mtime_differs(dmtime, r.mtime_ns, self.tol)
                    }
                };
                let dest_newer = (dest_changed || self.rebuilt)
                    && i128::from(dmtime) - i128::from(src.mtime_ns) > i128::from(self.tol);
                if dest_newer {
                    let issue = Issue::DestNewer {
                        dest_mtime_ns: dmtime,
                        source_mtime_ns: src.mtime_ns,
                    };
                    match self.opts.dest_newer {
                        DestNewerPolicy::WarnSkip => {
                            self.item(&t.path, ItemLevel::Skip, issue);
                            return None;
                        }
                        DestNewerPolicy::Overwrite => {
                            self.item(&t.path, ItemLevel::Warn, issue);
                            reason = ActionReason::DestNewer;
                            retire.push(stored.clone());
                        }
                    }
                } else if dest_changed {
                    reason = ActionReason::DestChanged;
                    retire.push(stored.clone());
                } else {
                    // The source is compared with its record exactly; a
                    // rebuilt record holds destination metadata, so the
                    // tolerance applies there.
                    let meta_changed = src.size != r.size
                        || if self.rebuilt {
                            mtime_differs(src.mtime_ns, r.mtime_ns, self.tol)
                        } else {
                            src.mtime_ns != r.mtime_ns
                        };
                    // Encrypted entries hold keyed hashes (`k1:`), plain
                    // entries plain ones; a hash of the other kind is
                    // unknown and never compared (11.4).
                    let recorded = r.hash.as_ref().filter(|h| is_keyed_hash(h) == t.encrypted);
                    let changed = match self.opts.compare {
                        Compare::MtimeSize => meta_changed,
                        // Without the local key the content of an encrypted
                        // file cannot be checked: copy it again (safe side).
                        Compare::Hash
                            if (meta_changed || recorded.is_none())
                                && t.encrypted
                                && self.opts.hash_key.is_none() =>
                        {
                            true
                        }
                        Compare::Hash if meta_changed || recorded.is_none() => {
                            let hashed = match (&self.opts.hash_key, t.encrypted) {
                                (Some(k), true) => k.hash_file(&src.source_path),
                                _ => hash_file(&src.source_path),
                            };
                            match hashed {
                                Ok(h) => {
                                    let equal = match recorded {
                                        Some(old) => *old == h,
                                        // No recorded hash: equal metadata is
                                        // accepted and the hash recorded.
                                        None => !meta_changed,
                                    };
                                    if equal {
                                        return Some(self.action(
                                            t,
                                            &stored,
                                            Op::RefreshRecord,
                                            ActionReason::MetadataOnly,
                                            Some(h),
                                            &[],
                                            d.expected(),
                                        ));
                                    }
                                    hash = Some(h);
                                    true
                                }
                                Err(e) => {
                                    self.item(
                                        &t.path,
                                        ItemLevel::Error,
                                        Issue::SourceUnreadable {
                                            message: e.to_string(),
                                        },
                                    );
                                    return None;
                                }
                            }
                        }
                        Compare::Hash => false,
                    };
                    if !changed {
                        self.unchanged += 1;
                        return None;
                    }
                    reason = ActionReason::Changed;
                    // A rebuilt record cannot prove what the destination
                    // copy is: always keep it.
                    keep_current = self.opts.versions || self.rebuilt;
                }
            }
            (Some(r), _) => {
                if same.is_none() {
                    // Encryption toggled (or a rebuilt plain copy while
                    // encryption is on): the old name is kept in versions/.
                    retire.push(r.stored_name.clone());
                    reason = ActionReason::EncryptionChanged;
                } else {
                    keep_current = true;
                    reason = ActionReason::Supersedes;
                }
            }
            (None, _) => {
                reason = if sup.is_empty() {
                    ActionReason::New
                } else {
                    ActionReason::Supersedes
                };
            }
        }

        let mut reason = reason;
        if let DestStat::File { .. } = d {
            let k = self.key(&stored);
            if !retire.iter().any(|s| self.key(s) == k) {
                if same.is_some() {
                    if keep_current {
                        retire.push(stored.clone());
                    }
                } else {
                    // A file we have no record of (the analysis made sure
                    // no other record owns this name): keep it.
                    retire.push(stored.clone());
                    if reason == ActionReason::New {
                        reason = ActionReason::UnknownAtDest;
                    }
                }
            }
        }

        // Version moves, one per physical destination file.
        let mut versions = Vec::new();
        let mut keys = Vec::new();
        for s in &retire {
            let k = self.key(s);
            if keys.contains(&k) || self.moved.contains(&k) {
                continue;
            }
            let rd = if *s == stored {
                d.clone()
            } else {
                stat(&self.base, s)
            };
            match rd {
                DestStat::Missing => continue,
                DestStat::File { size, mtime_ns } => {
                    versions.push(VersionMove {
                        stored_name: s.clone(),
                        version_path: version_path(&t.path, s, self.started_at),
                        expected_size: size,
                        expected_mtime_ns: mtime_ns,
                    });
                    keys.push(k);
                }
                DestStat::Dir | DestStat::Other => {
                    self.item(&t.path, ItemLevel::Error, Issue::DestNotAFile);
                    return None;
                }
                DestStat::Error(message) => {
                    self.item(&t.path, ItemLevel::Error, Issue::DestUnreadable { message });
                    return None;
                }
            }
        }
        self.moved.extend(keys);
        let op = if d == DestStat::Missing && versions.is_empty() {
            Op::Add
        } else {
            Op::Update {
                keep_version: !versions.is_empty(),
                versions,
            }
        };
        let supersedes: Vec<String> = sup.iter().map(|s| s.path.clone()).collect();
        Some(self.action(t, &stored, op, reason, hash, &supersedes, d.expected()))
    }

    #[allow(clippy::too_many_arguments)]
    fn action(
        &self,
        t: &Target<'_>,
        stored: &str,
        op: Op,
        reason: ActionReason,
        hash: Option<String>,
        supersedes: &[String],
        expected_dest: ExpectedDest,
    ) -> Action {
        Action {
            op,
            path: t.path.clone(),
            stored_name: stored.to_string(),
            source_path: Some(t.entry.source_path.clone()),
            size: t.entry.size,
            mtime_ns: t.entry.mtime_ns,
            hash,
            encrypted: t.encrypted,
            is_secret: t.entry.is_secret,
            reason,
            supersedes: supersedes.to_vec(),
            expected_dest,
        }
    }
}

/// Builds the plan of one run.
///
/// Comparison of a scanned file with its record (same path, same stored
/// name), using the destination file's metadata (`symlink_metadata`):
///
/// - destination copy missing → `Add` (`MissingAtDest`);
/// - destination copy changed since the backup — its size or mtime (± the
///   tolerance) differs from the recorded `dest_size` / `dest_mtime_ns`
///   (older manifests: from the record's source size/mtime; encrypted: mtime
///   only) — and newer than the source beyond the tolerance → per
///   [`DestNewerPolicy`]: `Update` keeping the destination copy in `versions/`
///   (even with versions off), or a `Skip` item. Changed but not newer →
///   `Update` keeping the copy (`DestChanged`). For a rebuilt record without
///   destination metadata only "newer than the source" is checked;
/// - `MtimeSize`: source size or mtime differs from the record (exactly; a
///   rebuilt record ± the tolerance) → `Update` (kept in `versions/` if
///   versions are on, always for rebuilt records);
/// - `Hash`: when size/mtime changed or no hash is recorded, hash the source:
///   equal to the recorded hash → `RefreshRecord`; no recorded hash and equal
///   size/mtime → `RefreshRecord` (records the hash); otherwise `Update`.
///   Encrypted records hold the source metadata and a keyed hash (`k1:`,
///   [`PlanOptions::hash_key`]), so they are compared the same way and never
///   by destination size (11.4). A hash of the other kind counts as missing;
///   without the local key an encrypted file that needs a hash check is
///   copied again.
///
/// An encrypted source `x` takes over a rebuilt `x.age` (not when the source
/// itself has `x.age`, which is plain) and is always copied again, since
/// ciphertext cannot be compared.
pub fn plan(
    scan: &ScanResult,
    manifest: Option<&Manifest>,
    dest: &DestInfo<'_>,
    options: &PlanOptions,
    run: &RunContext,
) -> Plan {
    let holds = if options.mode == Mode::Sync {
        deletion_holds(scan, manifest)
    } else {
        Vec::new()
    };
    let deleting = options.mode == Mode::Sync && holds.is_empty() && manifest.is_some();
    let repos = Repos::new(scan, manifest);
    let a = analyze(
        scan,
        manifest,
        dest.case_sensitive,
        options.encryption,
        options.mode,
        deleting,
        deleting.then_some(&repos),
    );
    let mut p = Planner {
        opts: options,
        base: verbatim_path(dest.project_dir),
        case_sensitive: dest.case_sensitive,
        rebuilt: manifest.is_some_and(Manifest::is_rebuilt),
        started_at: run.started_at,
        tol: options.mtime_tolerance_ns.max(0),
        items: Vec::new(),
        unchanged: 0,
        moved: HashSet::new(),
    };

    for s in &scan.skipped {
        p.item(
            &s.path,
            ItemLevel::Skip,
            Issue::Scanner {
                reason: s.reason.clone(),
                is_dir: s.is_dir,
            },
        );
    }
    p.items.extend(a.items.iter().cloned());

    let get = |path: &str| manifest.and_then(|m| m.get(path));
    let mut writes: Vec<Action> = Vec::new();
    let mut new_secrets: Vec<String> = Vec::new();
    for (i, t) in a.targets.iter().enumerate() {
        if !t.is_dir && t.entry.is_secret && get(&t.path).is_none() {
            new_secrets.push(t.path.clone());
        }
        if !a.accepted[i] {
            continue;
        }
        let Some(pre) = p.blocker_moves(t, &a.blockers[i]) else {
            continue;
        };
        let blocked_before = !pre.is_empty();
        let main = if t.is_dir {
            match stat(&p.base, &t.stored) {
                DestStat::Missing => Some(p.action(
                    t,
                    &t.stored.clone(),
                    Op::CreateDir,
                    ActionReason::EmptyDir,
                    None,
                    &[],
                    ExpectedDest::Absent,
                )),
                DestStat::Dir => None,
                // Moved away by the preceding MoveToVersions.
                DestStat::File { .. } if blocked_before => Some(p.action(
                    t,
                    &t.stored.clone(),
                    Op::CreateDir,
                    ActionReason::EmptyDir,
                    None,
                    &[],
                    ExpectedDest::Absent,
                )),
                DestStat::File { .. } | DestStat::Other => {
                    p.item(&t.path, ItemLevel::Error, Issue::DestOccupied);
                    None
                }
                DestStat::Error(message) => {
                    p.item(&t.path, ItemLevel::Error, Issue::DestUnreadable { message });
                    None
                }
            }
        } else {
            p.decide(t, a.own[i], &a.sups[i])
        };
        // Folder moves only go with the write that needs them.
        if main.is_some() || t.is_dir {
            writes.extend(pre);
        } else {
            for r in &pre {
                p.moved.remove(&p.key(&r.stored_name));
            }
        }
        writes.extend(main);
    }

    // Deletions (sync mode only).
    let manifest_count = manifest.map_or(0, Manifest::len);
    let mut deletion = DeletionCheck {
        holds,
        manifest_count,
        threshold_percent: options.delete_threshold_percent,
        min_count: options.delete_min_count,
        ..Default::default()
    };
    let mut deletions = Vec::new();
    if deleting {
        let (acts, items) = deletion_actions(&a.deletions, &p.base, run.started_at);
        deletion.count = acts.len() + items.len();
        deletions = acts;
        p.items.extend(items);
        deletion.protected = a.protected.clone();
        deletion.held_repos = repos.summarize(&a.held);
        deletion.exceeds_threshold = deletion.count >= options.delete_min_count
            && (deletion.count as u128) * 100
                > u128::from(options.delete_threshold_percent) * (manifest_count as u128);
    }

    // Totals and verdict.
    let bytes_to_write: u64 = writes
        .iter()
        .filter(|a| matches!(a.op, Op::Add | Op::Update { .. }))
        .map(|a| estimated_stored_size(a.size, a.encrypted))
        .fold(0u64, u64::saturating_add);
    let mut notes = Vec::new();
    let mut verdict = Verdict::Proceed;
    if options.free_space_check {
        match dest.free_space {
            Some(free) if free < bytes_to_write.saturating_add(options.min_free_bytes) => {
                verdict = Verdict::Abort {
                    reason: SafetyReason::InsufficientSpace {
                        free_bytes: free,
                        bytes_to_write,
                        min_free_bytes: options.min_free_bytes,
                    },
                };
            }
            Some(_) => {}
            None => notes.push(PlanNote::FreeSpaceUnknown),
        }
    }
    if verdict == Verdict::Proceed && deletion.exceeds_threshold {
        let reason = SafetyReason::TooManyDeletions {
            deletions: deletion.count,
            manifest_count,
            threshold_percent: options.delete_threshold_percent,
            min_count: options.delete_min_count,
        };
        verdict = if run.trigger == Trigger::Manual {
            Verdict::NeedsConfirmation { reason }
        } else {
            Verdict::Abort { reason }
        };
    }

    let mut actions = writes;
    actions.extend(deletions);
    let mut items = p.items;
    items.sort_by(|a, b| a.path.cmp(&b.path));
    // Items of scanned files that look like secrets carry the flag too, so
    // that the log can show every secret-looking file of the run (11.12).
    let secret_paths: HashSet<&str> = a
        .targets
        .iter()
        .filter(|t| !t.is_dir && t.entry.is_secret)
        .flat_map(|t| [t.path.as_str(), t.entry.path.as_str()])
        .collect();
    if !secret_paths.is_empty() {
        for i in &mut items {
            i.is_secret = secret_paths.contains(i.path.as_str());
        }
    }

    let mut counts = PlanCounts {
        unchanged: p.unchanged,
        ..Default::default()
    };
    for a in &actions {
        match a.op {
            Op::Add => counts.add += 1,
            Op::Update { .. } => counts.update += 1,
            Op::RefreshRecord => counts.refresh += 1,
            Op::CreateDir => counts.create_dir += 1,
            Op::MoveToVersions { .. } => counts.retire += 1,
            Op::MoveToDeleted { .. } => counts.delete += 1,
            Op::ForgetRecord => counts.forget += 1,
        }
    }
    for i in &items {
        match i.level {
            ItemLevel::Skip => counts.skip += 1,
            ItemLevel::Warn => counts.warn += 1,
            ItemLevel::Error => counts.error += 1,
        }
    }

    Plan {
        run_id: run.run_id.clone(),
        started_at: run.started_at,
        trigger: run.trigger,
        mode: options.mode,
        compare: options.compare,
        first_run: manifest.is_none(),
        actions,
        items,
        counts,
        bytes_to_write,
        deletion,
        verdict,
        notes,
        new_secrets,
        version_generations: options.version_generations.max(1),
        repos: repos.to_record(scan, manifest),
        empty_dirs: a
            .targets
            .iter()
            .zip(&a.accepted)
            .filter(|(t, ok)| t.is_dir && **ok)
            .map(|(t, _)| t.stored.clone())
            .collect(),
    }
}
