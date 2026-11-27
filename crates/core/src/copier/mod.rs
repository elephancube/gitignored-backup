//! Executes a [`Plan`] exactly: copies via temp file and rename.
//!
//! The planner decides everything (CLAUDE.md); the copier makes no decision of
//! its own. It runs [`Plan::actions`] in order and, before touching anything,
//! re-checks that the destination is still what the planner saw. When it is
//! not, that file is an error; nothing is ever overwritten "to make it work".
//!
//! See `docs/spec.md` ch.4, 7 (Other safeguards), 9, 11.3 – 11.9 and 11.13, and the
//! "Contract with the copier" in [`crate::planner`].
//!
//! # How the contract is enforced
//!
//! - **Verdict**: [`execute`] refuses an `Abort` plan, and a
//!   `NeedsConfirmation` plan unless [`CopyContext::confirmed`] is set. A
//!   refused run touches nothing.
//! - **Context**: the meta dir must be `<project>/.gitignored-backup`, both
//!   must be real folders (not links), and the lock must still be held.
//! - **Expected destination**: before an action, its `stored_name` is
//!   `symlink_metadata`-ed (verbatim path on Windows, on-disk name) and must
//!   equal [`Action::expected_dest`] exactly; each [`VersionMove`] source must
//!   equal its expected size / mtime (or be gone, then that move is skipped).
//!   Writes check again right before the version moves and the final rename.
//! - **Paths**: every `stored_name` is validated like a manifest name (no
//!   `..`, not absolute, not in the management folder, ...); `version_path` /
//!   `deleted_path` must stay under `versions/` / `deleted/` of the meta dir.
//!   Every existing ancestor folder must be a real folder, not a symlink or
//!   junction (so nothing is written or moved outside the project folder). On
//!   Windows, names with characters that would address an alternate data
//!   stream or are invalid (`<>:"|?*`) are refused, and a short (8.3) name that
//!   aliases the management folder is refused.
//! - **Writes** (`Add` / `Update`): the source is streamed into
//!   `.<name>.<uuid>.gbtmp` next to the target (BLAKE3 of the plaintext is
//!   computed on the fly when [`Plan::compare`] is `Hash` or the file is
//!   encrypted), the mtime is set to the source mtime, the file is fsynced,
//!   the Unix permission bits are applied; then the version moves run and the
//!   temp file is renamed into place. That rename is no-replace (see
//!   `fsops`) unless the action is an `Update` whose target is still the very
//!   file the planner saw and is not being moved to `versions/` (versions
//!   off): only then is the target replaced. The Windows read-only attribute
//!   is set after the final rename. Sharing violations on Windows are retried
//!   like `dest::atomic_write` does.
//! - **Source problems**: locked / access denied → `Skipped` (counted as an
//!   error of the run, ch.7 "locked files are skipped and recorded in the log"),
//!   vanished → `Skipped`, other read errors → `Failed`. A source whose size or
//!   mtime changed while it was copied → `Failed(SourceChangedDuringCopy)`.
//!   The temp file is always removed: no partial output.
//! - **Moves** to `versions/` and `deleted/` are no-replace; on a collision
//!   `-2`, `-3`, ... is inserted before the extension (11.7). A move whose
//!   source is already gone is skipped and logged, not an error.
//! - **Pruning**: after version moves, only stamp-named files
//!   (`YYYYMMDD-HHMMSS[-N][.ext]`) directly inside `versions/<path>/` are
//!   considered; the oldest beyond [`Plan::version_generations`] are deleted,
//!   never a version moved by the current action.
//! - **Empty folders** left by `MoveToDeleted` are removed with `remove_dir`
//!   (which only removes empty folders), never the project folder, never the
//!   management folder.
//! - **Manifest**: updated after each successful action (`dest_size` /
//!   `dest_mtime_ns` from a stat after the final rename, or from
//!   `expected_dest` for `RefreshRecord`), saved via [`Checkpointer`] and at the
//!   end (also after a cancel). Every save is preceded by a check that the
//!   destination is reachable and that the lock file on disk is still ours;
//!   otherwise nothing is saved and the run fails (a small window between
//!   that check and the rename of the manifest remains).
//! - **Unreachable destination**: a destination name is believed absent only
//!   while the project folder and the management folder can still be listed.
//!   Otherwise (NAS / cloud / drive gone: Windows errors 3, 53, 64, 67, 1231,
//!   ..., unmounted volumes) the run stops at once as "failed"
//!   ([`FatalError::DestinationUnreachable`]) before any record is dropped.
//! - **Cancellation**: checked between actions, every [`TICK_BYTES`] inside a
//!   copy and every [`HYGIENE_CHECK_ENTRIES`] entries of the start-up walk; the
//!   current temp file is removed.
//! - **Lock**: a heartbeat at the start, then every [`HEARTBEAT_INTERVAL`] by
//!   the monotonic *or* the wall clock (the monotonic clock may stand still
//!   while macOS sleeps); `Lost` aborts the run at once, other errors are
//!   retried [`HEARTBEAT_ATTEMPTS`] times before aborting.
//! - **In-place update** (versions off): the current copy is first moved
//!   aside (no-replace) to `.<name>.<uuid>.aside.gbtmp`, checked, then the temp
//!   file is renamed in (no-replace) and the aside file deleted; on failure the
//!   aside file is moved back. A leftover aside file is restored by the
//!   start-up hygiene when its original name is free, deleted otherwise.
//! - **Start-up hygiene**: [`dest::cleanup_temp_files`] for the meta dir, and
//!   removal of this copier's temp files (exact patterns only) in the project
//!   tree outside the meta dir.
//!
//! # Known rare case
//!
//! The version folder of a file `a` (`versions/a/`) also holds the version
//! folders of files below a folder `a/` (`versions/a/<name>/`), so a version
//! `versions/a/<stamp>` and the folder of a source file `a/<stamp>` can meet.
//! Moves are no-replace, so this fails safely (an error or a suffixed name);
//! nothing is overwritten.

pub(crate) mod fsops;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use unicode_normalization::UnicodeNormalization;

pub use crate::crypto::{Encryptor, NoEncryptor};
use crate::dest::{
    self, Clock, LockError, LockGuard, META_DIR_NAME, RENAME_RETRY_BUDGET, SystemClock,
    is_meta_dir_name, retry_sharing, verbatim_path,
};
use crate::manifest::{
    CHECKPOINT_CHANGES, CHECKPOINT_SECS, Checkpointer, Manifest, ManifestEntry, MonotonicClock,
    StdMonotonicClock, normalize_path, validate_stored_name,
};
use crate::planner::{
    Action, Compare, DELETED_DIR, ENCRYPTED_SUFFIX, ExpectedDest, Op, Plan, SafetyReason,
    VERSIONS_DIR, Verdict, VersionMove, extension,
};

/// Heartbeat the destination lock this often while working (spec 11.3).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
/// Attempts of a heartbeat that fails with a transient error before the run
/// is aborted.
pub const HEARTBEAT_ATTEMPTS: u32 = 3;
/// Inside a copy, cancellation, progress and the heartbeat are checked every
/// this many bytes read.
pub const TICK_BYTES: u64 = 1 << 20;
const COPY_BUF_MAX: usize = 1 << 20;
const COPY_BUF_MIN: usize = 8 << 10;
/// Highest collision suffix tried for `versions/` and `deleted/` names.
const MAX_SUFFIX: u32 = 10_000;
/// The start-up walk checks cancellation and the heartbeat every this many
/// entries.
pub const HYGIENE_CHECK_ENTRIES: u64 = 1_000;
/// Mtime difference (ns) above which a stored file is reported with
/// [`ActionNote::MtimeNotPreserved`] (the 2 s tolerance of spec 11.5).
const MTIME_NOTE_TOLERANCE_NS: i64 = 2_000_000_000;

// ---------------------------------------------------------------- context

/// Everything [`execute`] needs besides the plan and the manifest.
pub struct CopyContext<'a> {
    /// `<dest_root>/<project_name>`.
    pub project_dir: &'a Path,
    /// `<project_dir>/.gitignored-backup`.
    pub meta_dir: &'a Path,
    /// The destination lock, held for the whole run.
    pub lock: &'a mut LockGuard,
    /// Set to stop the run (checked between actions and inside copies).
    pub cancel: Arc<AtomicBool>,
    /// Called when an action starts and every [`TICK_BYTES`] inside copies.
    pub progress: Option<&'a mut dyn FnMut(Progress<'_>)>,
    /// Called once per attempted action, right after its outcome is known, so
    /// that the orchestrator can stream the run log. Actions that were never
    /// attempted (`NotRun`) are not reported here.
    pub on_action: Option<&'a mut dyn FnMut(&ActionReport)>,
    /// Used for actions with `encrypted == true`.
    pub encryptor: &'a dyn Encryptor,
    /// Key of the keyed hash recorded for encrypted files (11.4). `None`:
    /// encrypted files get no hash in the manifest (never a plain one).
    pub hash_key: Option<&'a crate::crypto::HashKey>,
    /// Wall clock: lock heartbeat time, manifest `updated_at`, report times.
    pub clock: &'a dyn Clock,
    /// Monotonic clock: heartbeat interval and manifest checkpoints.
    pub monotonic: &'a dyn MonotonicClock,
    /// The user confirmed a `NeedsConfirmation` plan (manual runs, 11.6).
    pub confirmed: bool,
    pub heartbeat_interval: Duration,
    /// Manifest checkpoint: save after this many changes ...
    pub checkpoint_changes: u32,
    /// ... or this long after the last save (spec 11.4: 1,000 / 30 s).
    pub checkpoint_interval: Duration,
    /// Test seam: runs after a temp file was written, before the source is
    /// checked for changes and before anything is renamed.
    #[cfg(test)]
    pub(crate) after_copy: Option<CopyHook<'a>>,
    /// Test seam: runs right before the final rename of a write, after the
    /// last check of the destination.
    #[cfg(test)]
    pub(crate) before_rename: Option<CopyHook<'a>>,
}

impl<'a> CopyContext<'a> {
    /// A context with the system clocks, no progress callback, a fresh
    /// cancellation flag and the spec defaults.
    pub fn new(
        project_dir: &'a Path,
        meta_dir: &'a Path,
        lock: &'a mut LockGuard,
        encryptor: &'a dyn Encryptor,
    ) -> Self {
        Self {
            project_dir,
            meta_dir,
            lock,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            on_action: None,
            encryptor,
            hash_key: None,
            clock: &SystemClock,
            monotonic: &StdMonotonicClock,
            confirmed: false,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            checkpoint_changes: CHECKPOINT_CHANGES,
            checkpoint_interval: Duration::from_secs(CHECKPOINT_SECS),
            #[cfg(test)]
            after_copy: None,
            #[cfg(test)]
            before_rename: None,
        }
    }
}

#[cfg(test)]
pub(crate) type CopyHook<'a> = Box<dyn FnMut(&Action) + 'a>;

/// Progress of a run, passed to [`CopyContext::progress`].
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    /// Manifest path of the current action.
    pub path: &'a str,
    pub op: OpKind,
    /// Plaintext bytes read so far / to read in total (`Add` + `Update`).
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub actions_done: usize,
    pub actions_total: usize,
}

// ---------------------------------------------------------------- report

/// Final state of a run (spec 11.9). "skipped" (not started at all) is decided
/// by the caller before planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Success: no errors.
    Success,
    /// Partial failure: at least one error (failed action, locked / unreadable source,
    /// error item of the plan), the rest was processed.
    PartialFailure,
    /// Failed: the run could not be carried out (not enough space, lock lost,
    /// manifest not saved, bad context).
    Failed,
    /// Aborted: cancelled by the user, or stopped by the deletion threshold.
    Cancelled,
}

/// Kind of an action, for the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Add,
    Update,
    RefreshRecord,
    CreateDir,
    MoveToVersions,
    MoveToDeleted,
    ForgetRecord,
}

impl From<&Op> for OpKind {
    fn from(op: &Op) -> Self {
        match op {
            Op::Add => Self::Add,
            Op::Update { .. } => Self::Update,
            Op::RefreshRecord => Self::RefreshRecord,
            Op::CreateDir => Self::CreateDir,
            Op::MoveToVersions { .. } => Self::MoveToVersions,
            Op::MoveToDeleted { .. } => Self::MoveToDeleted,
            Op::ForgetRecord => Self::ForgetRecord,
        }
    }
}

/// Why the run did not start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Refusal {
    /// The plan's verdict is `Abort`.
    Abort { reason: SafetyReason },
    /// The plan needs confirmation and [`CopyContext::confirmed`] is false.
    NotConfirmed { reason: SafetyReason },
}

/// An error that stopped the whole run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FatalError {
    #[error("invalid copy context: {message}")]
    InvalidContext { message: String },
    #[error("the destination lock is not held")]
    LockNotHeld,
    #[error("the destination lock was lost")]
    LockLost,
    #[error("the lock heartbeat failed: {message}")]
    HeartbeatFailed { message: String },
    #[error("the manifest could not be saved: {message}")]
    ManifestSave { message: String },
    /// The project or management folder can no longer be read (NAS
    /// disconnected, cloud client stopped, drive removed).
    #[error("the destination became unreachable: {message}")]
    DestinationUnreachable { message: String },
}

/// What was found at a destination name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DestState {
    Absent,
    File {
        size: u64,
        mtime_ns: i64,
    },
    Dir,
    /// A symlink or another special file.
    Other,
    Unreadable {
        message: String,
    },
}

/// Why an action failed. Nothing was overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CopyError {
    #[error("invalid action: {message}")]
    InvalidAction { message: String },
    #[error("invalid destination path {name:?}: {message}")]
    InvalidPath { name: String, message: String },
    /// Not usable at the destination ("name not usable at the destination", 11.8).
    #[error("name not usable at the destination: {segment:?}")]
    InvalidNameOnDest { segment: String },
    #[error("{name:?} changed at the destination since the plan was made")]
    DestChangedSincePlan {
        name: String,
        expected: ExpectedDest,
        found: DestState,
    },
    /// The no-replace rename found a file at the final name.
    #[error("{name:?} appeared at the destination; not overwritten")]
    DestOccupied { name: String },
    #[error("the source changed while it was copied")]
    SourceChangedDuringCopy,
    #[error("the source could not be read: {message}")]
    SourceRead { message: String },
    #[error("encryption failed: {message}")]
    Encryption { message: String },
    #[error("writing the destination failed: {message}")]
    Write { message: String },
    #[error("moving {from:?} to {to:?} failed: {message}")]
    Move {
        from: String,
        to: String,
        message: String,
    },
    #[error("updating the manifest failed: {message}")]
    Manifest { message: String },
}

/// Why an action was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkipReason {
    /// The source is locked by another program (ch.7). Counts as an error.
    SourceLocked { message: String },
    /// The source cannot be opened (permissions). Counts as an error.
    SourceAccessDenied { message: String },
    /// The source no longer exists; the next run will notice.
    SourceVanished,
    /// `RefreshRecord`: the source changed after it was hashed; the record is
    /// left as it was and the next run compares again.
    SourceChangedSincePlan,
    /// The destination copy to move is already gone; only the record was
    /// dropped (what `ForgetRecord` would do).
    AlreadyGone,
    /// The run was cancelled during this action.
    Cancelled,
    /// The run was aborted (lock lost) during this action.
    RunAborted,
}

impl SkipReason {
    /// Whether this skip makes the run a partial failure (11.9: locked files).
    pub fn is_error(&self) -> bool {
        matches!(
            self,
            SkipReason::SourceLocked { .. } | SkipReason::SourceAccessDenied { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Skipped {
        reason: SkipReason,
    },
    Failed {
        error: CopyError,
    },
    /// Not attempted: the run was refused, cancelled or aborted before it.
    NotRun,
}

/// Something worth logging about an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionNote {
    /// A destination file (`from`, project-relative) was moved to `to`
    /// (relative to the management folder, collision suffix included).
    Moved {
        from: String,
        to: String,
    },
    /// A version move was skipped: its source was already gone.
    MoveSourceGone {
        stored_name: String,
    },
    /// Old versions deleted by pruning (relative to the management folder).
    VersionsPruned {
        removed: Vec<String>,
    },
    PruneFailed {
        message: String,
    },
    /// Empty parent folders removed after `MoveToDeleted` (project-relative).
    EmptyFoldersRemoved {
        folders: Vec<String>,
    },
    /// The Unix permission bits could not be applied.
    PermissionsNotPreserved {
        message: String,
    },
    /// The Windows read-only attribute could not be set.
    ReadOnlyNotSet {
        message: String,
    },
    /// The stored file could not be stat'ed after writing; `dest_size` /
    /// `dest_mtime_ns` were not recorded.
    DestMetadataUnavailable {
        message: String,
    },
    /// `CreateDir`: the folder already existed.
    FolderAlreadyExists,
    /// `ForgetRecord` / move: there was no manifest record to remove.
    RecordNotFound,
    /// The stored file's mtime differs from the source's by more than 2 s
    /// (the destination file system did not keep it).
    MtimeNotPreserved {
        source_mtime_ns: i64,
        dest_mtime_ns: i64,
    },
    /// In-place update: the previous copy (moved aside) could not be deleted;
    /// the start-up hygiene of the next run removes it.
    AsideNotRemoved {
        message: String,
    },
}

/// Result of one action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReport {
    /// Index in [`Plan::actions`].
    pub index: usize,
    pub op: OpKind,
    /// Manifest path (NFC).
    pub path: String,
    /// Destination name (project-relative).
    pub stored_name: String,
    /// Source size (plaintext).
    pub size: u64,
    pub encrypted: bool,
    pub outcome: Outcome,
    /// Bytes written to the destination (ciphertext size when encrypted).
    pub bytes_written: u64,
    pub notes: Vec<ActionNote>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RunCounts {
    pub added: u64,
    pub updated: u64,
    pub refreshed: u64,
    pub dirs_created: u64,
    pub moved_to_versions: u64,
    pub moved_to_deleted: u64,
    pub forgotten: u64,
    pub skipped: u64,
    pub failed: u64,
    pub not_run: u64,
    /// `Error` items of the plan (not processed; errors of the run).
    pub plan_errors: u64,
    /// `failed` + skips that count as errors + `plan_errors`.
    pub errors: u64,
}

/// A problem that did not stop the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunWarning {
    /// Start-up removal of temp files failed somewhere.
    CleanupFailed { path: String, message: String },
    /// A periodic manifest save failed (retried at the next checkpoint).
    CheckpointFailed { message: String },
    /// The manifest was not saved because the lock is no longer ours.
    ManifestNotSaved { reason: String },
}

/// Everything a run did, for the logger (spec 6 / 11.12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
    pub status: RunStatus,
    /// Stopped through [`CopyContext::cancel`].
    pub cancelled: bool,
    pub refused: Option<Refusal>,
    pub fatal: Option<FatalError>,
    /// One entry per plan action, in plan order.
    pub actions: Vec<ActionReport>,
    pub counts: RunCounts,
    /// Bytes written to the destination.
    pub bytes_written: u64,
    /// Leftover temp files removed at start-up.
    pub temp_files_removed: u64,
    /// The manifest on disk reflects every change of this run.
    pub manifest_saved: bool,
    pub warnings: Vec<RunWarning>,
}

impl RunReport {
    fn new(plan: &Plan, started_at: OffsetDateTime) -> Self {
        let plan_errors = plan.counts.error;
        Self {
            run_id: plan.run_id.clone(),
            started_at,
            finished_at: started_at,
            status: RunStatus::Success,
            cancelled: false,
            refused: None,
            fatal: None,
            actions: Vec::with_capacity(plan.actions.len()),
            counts: RunCounts {
                plan_errors,
                ..Default::default()
            },
            bytes_written: 0,
            temp_files_removed: 0,
            manifest_saved: true,
            warnings: Vec::new(),
        }
    }

    fn push(
        &mut self,
        index: usize,
        a: &Action,
        outcome: Outcome,
        bytes: u64,
        notes: Vec<ActionNote>,
    ) {
        let c = &mut self.counts;
        match &outcome {
            Outcome::Done => match a.op {
                Op::Add => c.added += 1,
                Op::Update { .. } => c.updated += 1,
                Op::RefreshRecord => c.refreshed += 1,
                Op::CreateDir => c.dirs_created += 1,
                Op::MoveToVersions { .. } => c.moved_to_versions += 1,
                Op::MoveToDeleted { .. } => c.moved_to_deleted += 1,
                Op::ForgetRecord => c.forgotten += 1,
            },
            Outcome::Skipped { .. } => c.skipped += 1,
            Outcome::Failed { .. } => c.failed += 1,
            Outcome::NotRun => c.not_run += 1,
        }
        self.bytes_written = self.bytes_written.saturating_add(bytes);
        self.actions.push(ActionReport {
            index,
            op: OpKind::from(&a.op),
            path: a.path.clone(),
            stored_name: a.stored_name.clone(),
            size: a.size,
            encrypted: a.encrypted,
            outcome,
            bytes_written: bytes,
            notes,
        });
    }

    fn finish(mut self, plan: &Plan, now: OffsetDateTime) -> Self {
        for (i, a) in plan.actions.iter().enumerate().skip(self.actions.len()) {
            self.push(i, a, Outcome::NotRun, 0, Vec::new());
        }
        let skip_errors = self
            .actions
            .iter()
            .filter(|r| matches!(&r.outcome, Outcome::Skipped { reason } if reason.is_error()))
            .count() as u64;
        self.counts.errors = self.counts.failed + skip_errors + self.counts.plan_errors;
        self.status = match (&self.refused, &self.fatal) {
            (
                Some(Refusal::Abort {
                    reason: SafetyReason::InsufficientSpace { .. },
                }),
                _,
            ) => RunStatus::Failed,
            (Some(_), _) => RunStatus::Cancelled,
            (None, Some(_)) => RunStatus::Failed,
            (None, None) if self.cancelled => RunStatus::Cancelled,
            (None, None) if self.counts.errors > 0 => RunStatus::PartialFailure,
            (None, None) => RunStatus::Success,
        };
        self.finished_at = now;
        self
    }
}

// ---------------------------------------------------------------- execute

/// Executes `plan` against the destination described by `ctx`, updating
/// `manifest` (which must be the one the plan was made from) and saving it to
/// the meta dir. See the module docs for the guarantees.
pub fn execute(plan: &Plan, manifest: &mut Manifest, ctx: &mut CopyContext<'_>) -> RunReport {
    let mut report = RunReport::new(plan, ctx.clock.now());
    match &plan.verdict {
        Verdict::Proceed => {}
        Verdict::NeedsConfirmation { .. } if ctx.confirmed => {}
        Verdict::NeedsConfirmation { reason } => {
            report.refused = Some(Refusal::NotConfirmed {
                reason: reason.clone(),
            });
            return report.finish(plan, ctx.clock.now());
        }
        Verdict::Abort { reason } => {
            report.refused = Some(Refusal::Abort {
                reason: reason.clone(),
            });
            return report.finish(plan, ctx.clock.now());
        }
    }
    let (base, meta) = match check_context(ctx) {
        Ok(dirs) => dirs,
        Err(fatal) => {
            report.fatal = Some(fatal);
            return report.finish(plan, ctx.clock.now());
        }
    };
    let monotonic = MonoRef(ctx.monotonic);
    let mut ex = Exec {
        plan,
        manifest,
        base,
        meta,
        ckpt: Checkpointer::with_limits(monotonic, ctx.checkpoint_changes, ctx.checkpoint_interval),
        last_heartbeat: ctx.monotonic.now(),
        last_heartbeat_wall: ctx.clock.now(),
        verified: HashSet::new(),
        keep_dirs: plan
            .empty_dirs
            .iter()
            .cloned()
            .chain(
                plan.actions
                    .iter()
                    .filter(|a| a.op == Op::CreateDir)
                    .map(|a| a.stored_name.clone()),
            )
            .map(|s| loose_key(&s))
            .collect(),
        stop: None,
        bytes_done: 0,
        bytes_total: plan
            .actions
            .iter()
            .filter(|a| matches!(a.op, Op::Add | Op::Update { .. }))
            .map(|a| a.size)
            .fold(0u64, u64::saturating_add),
        actions_done: 0,
        report,
        ctx,
    };
    // Make sure the lock is still ours (and fresh) before touching anything.
    match ex.heartbeat() {
        Ok(()) => {
            ex.hygiene();
            if ex.stop.is_none() {
                ex.run();
            }
        }
        Err(f) => ex.stop = Some(Stop::Fatal(f)),
    }
    ex.finish()
}

/// Verbatim project and meta dirs, after checking the context.
fn check_context(ctx: &CopyContext<'_>) -> Result<(PathBuf, PathBuf), FatalError> {
    let base = verbatim_path(ctx.project_dir);
    let meta = verbatim_path(ctx.meta_dir);
    let bad = |message: String| Err(FatalError::InvalidContext { message });
    if meta != base.join(META_DIR_NAME) {
        return bad(format!(
            "meta dir {} is not {META_DIR_NAME} inside the project dir {}",
            ctx.meta_dir.display(),
            ctx.project_dir.display()
        ));
    }
    for (what, dir) in [("project dir", &base), ("meta dir", &meta)] {
        match fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return bad(format!("the {what} is not a real folder")),
            Err(e) => return bad(format!("the {what} cannot be read: {e}")),
        }
    }
    if verbatim_path(ctx.lock.meta_dir()) != meta {
        return bad("the lock belongs to another destination".into());
    }
    match ctx.lock.is_held() {
        Ok(true) => Ok((base, meta)),
        _ => Err(FatalError::LockNotHeld),
    }
}

struct MonoRef<'a>(&'a dyn MonotonicClock);

impl MonotonicClock for MonoRef<'_> {
    fn now(&self) -> Instant {
        self.0.now()
    }
}

enum Stop {
    Cancelled,
    Fatal(FatalError),
}

/// Why an action did not complete.
enum Fail {
    Skip(SkipReason),
    Error(CopyError),
    /// Cancelled or aborted (see `Exec::stop`).
    Stop,
}

impl From<CopyError> for Fail {
    fn from(e: CopyError) -> Self {
        Fail::Error(e)
    }
}

type Res<T> = Result<T, Fail>;

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn system_time_ns(t: SystemTime) -> i64 {
    let ns = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// `base` joined with a `/`-separated relative name, segment by segment (a
/// verbatim `\\?\` base does not accept `/`).
fn join(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
    }
    p
}

fn dest_state(path: &Path) -> DestState {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => match m.modified() {
            Ok(t) => DestState::File {
                size: m.len(),
                mtime_ns: system_time_ns(t),
            },
            Err(e) => DestState::Unreadable {
                message: e.to_string(),
            },
        },
        Ok(m) if m.is_dir() => DestState::Dir,
        Ok(_) => DestState::Other,
        // Network / device errors that may be reported as "not found".
        Err(e) if is_unreachable_error(&e) => DestState::Unreadable {
            message: e.to_string(),
        },
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidFilename
            ) =>
        {
            DestState::Absent
        }
        Err(e) => DestState::Unreadable {
            message: e.to_string(),
        },
    }
}

/// OS errors that mean "the volume or share is gone", not "no such file".
fn is_unreachable_error(e: &io::Error) -> bool {
    // Windows: ERROR_INVALID_DRIVE, ERROR_NOT_READY, ERROR_REM_NOT_LIST,
    // ERROR_BAD_NETPATH, ERROR_NETWORK_BUSY, ERROR_DEV_NOT_EXIST,
    // ERROR_UNEXP_NET_ERR, ERROR_NETNAME_DELETED, ERROR_BAD_NET_NAME,
    // ERROR_NO_NETWORK, ERROR_NETWORK_UNREACHABLE, ERROR_HOST_UNREACHABLE,
    // ERROR_NOT_CONNECTED.
    #[cfg(windows)]
    let os = matches!(
        e.raw_os_error(),
        Some(15 | 21 | 51 | 53 | 54 | 55 | 59 | 64 | 67 | 1222 | 1231 | 1232 | 2250)
    );
    #[cfg(unix)]
    let os = matches!(
        e.raw_os_error(),
        Some(libc::ENXIO | libc::ENODEV | libc::ESTALE | libc::ENOTCONN | libc::EHOSTDOWN)
    );
    #[cfg(not(any(windows, unix)))]
    let os = false;
    os || matches!(
        e.kind(),
        io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NotConnected
            | io::ErrorKind::StaleNetworkFileHandle
            | io::ErrorKind::TimedOut
    )
}

fn state_matches(expected: ExpectedDest, found: &DestState) -> bool {
    match (expected, found) {
        (ExpectedDest::Absent, DestState::Absent) => true,
        (
            ExpectedDest::File { size, mtime_ns },
            DestState::File {
                size: s,
                mtime_ns: m,
            },
        ) => size == *s && mtime_ns == *m,
        _ => false,
    }
}

/// `rel` with `-n` inserted before the extension of its last segment
/// (`versions/a/20261126-083000.json` → `.../20261126-083000-2.json`,
/// `deleted/x/.env` → `deleted/x/.env-2`).
fn with_suffix(rel: &str, n: u32) -> String {
    let ext = extension(rel);
    let stem = &rel[..rel.len() - ext.len()];
    format!("{stem}-{n}{ext}")
}

/// The `n`-th candidate for a move to `rel` under `top`. In `versions/` the
/// file name is the stamp, so `-n` goes into it ([`with_suffix`]). In
/// `deleted/` the file keeps its stored name and the run folder gets the
/// suffix instead (`deleted/<stamp>/a/x.env` → `deleted/<stamp>-2/a/x.env`),
/// so a moved-aside name is never altered (restore reads them literally).
fn collision_candidate(rel: &str, top: &str, n: u32) -> String {
    if n == 1 {
        return rel.to_string();
    }
    if top == DELETED_DIR {
        let mut segs = rel.splitn(3, '/');
        if let (Some(d), Some(run), Some(rest)) = (segs.next(), segs.next(), segs.next()) {
            return format!("{d}/{run}-{n}/{rest}");
        }
    }
    with_suffix(rel, n)
}

/// Sort key of a version file name `YYYYMMDD-HHMMSS[-N][.ext]` (N ≥ 2, no
/// leading zero; `.ext` without further dots, as produced by
/// `planner::version_path` and [`with_suffix`]); `None` for anything else.
fn parse_version_name(name: &str) -> Option<(&str, u32)> {
    let b = name.as_bytes();
    if b.len() < 15
        || !b[..8].iter().all(u8::is_ascii_digit)
        || b[8] != b'-'
        || !b[9..15].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let stamp = &name[..15];
    let mut rest = &name[15..];
    let mut n = 1;
    if let Some(r) = rest.strip_prefix('-') {
        let digits = r.find('.').unwrap_or(r.len());
        let d = &r[..digits];
        if d.is_empty() || d.starts_with('0') || !d.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        n = d.parse().ok().filter(|&n| n >= 2)?;
        rest = &r[digits..];
    }
    if rest.is_empty() || (rest.starts_with('.') && !rest[1..].contains('.')) {
        Some((stamp, n))
    } else {
        None
    }
}

/// Case-insensitive identity for "is this the same name" checks (over-merges,
/// which only makes the copier more careful).
fn loose_key(s: &str) -> String {
    nfc(s).to_lowercase()
}

/// Source open / read errors.
fn source_fail(e: &io::Error) -> Fail {
    let message = e.to_string();
    let locked = match e.raw_os_error() {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        Some(32 | 33) if cfg!(windows) => true,
        _ => e.kind() == io::ErrorKind::ResourceBusy,
    };
    if locked {
        return Fail::Skip(SkipReason::SourceLocked { message });
    }
    match e.kind() {
        io::ErrorKind::NotFound => Fail::Skip(SkipReason::SourceVanished),
        io::ErrorKind::PermissionDenied => Fail::Skip(SkipReason::SourceAccessDenied { message }),
        _ => Fail::Error(CopyError::SourceRead { message }),
    }
}

fn write_err(e: &io::Error) -> Fail {
    Fail::Error(CopyError::Write {
        message: e.to_string(),
    })
}

/// Put an aside copy back at `target` (no-replace). If something took the
/// name meanwhile, keep the aside copy under a name the hygiene never deletes
/// (`.<name>.kept-<uuid>`), so no content is lost.
fn restore_aside(aside: &Path, target: &Path, notes: &mut Vec<ActionNote>) {
    if retry_sharing(RENAME_RETRY_BUDGET, || {
        fsops::rename_noreplace(aside, target)
    })
    .is_ok()
    {
        return;
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kept = target.with_file_name(format!(
        ".{}.kept-{}",
        name.chars().take(150).collect::<String>(),
        uuid::Uuid::new_v4().simple()
    ));
    let message = match fsops::rename_noreplace(aside, &kept) {
        Ok(()) => format!("the previous copy was kept as {}", kept.display()),
        Err(e) => format!("the previous copy stays at {}: {e}", aside.display()),
    };
    notes.push(ActionNote::AsideNotRemoved { message });
}

/// A temp file that is removed on drop unless disarmed.
struct TempFile {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fsops::remove_file_force(&self.path);
        }
    }
}

/// A finished temp file.
struct Written {
    tmp: TempFile,
    size: u64,
    mtime_ns: i64,
    hash: Option<String>,
    bytes_written: u64,
    /// Windows: the source has the read-only attribute.
    readonly: bool,
    perm_note: Option<String>,
}

/// Reader over the source: counts and hashes the bytes and calls `tick`
/// every [`TICK_BYTES`]; a `false` from `tick` stops the copy.
struct TickReader<'r> {
    inner: &'r mut File,
    hasher: Option<blake3::Hasher>,
    bytes: u64,
    since: u64,
    tick: &'r mut dyn FnMut(u64) -> bool,
    read_error: Option<io::Error>,
}

impl Read for TickReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match self.inner.read(buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) => {
                let kind = e.kind();
                self.read_error = Some(e);
                return Err(io::Error::new(kind, "reading the source failed"));
            }
        };
        if let Some(h) = &mut self.hasher {
            h.update(&buf[..n]);
        }
        self.bytes += n as u64;
        self.since += n as u64;
        if self.since >= TICK_BYTES || n == 0 {
            let s = std::mem::take(&mut self.since);
            if !(self.tick)(s) {
                return Err(io::Error::other("stopped"));
            }
        }
        Ok(n)
    }
}

/// Writer over the temp file: counts bytes and keeps the first error.
struct CountWriter<'w> {
    inner: &'w mut File,
    bytes: u64,
    error: Option<io::Error>,
}

impl Write for CountWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.write(buf) {
            Ok(n) => {
                self.bytes += n as u64;
                Ok(n)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(e),
            Err(e) => {
                let kind = e.kind();
                self.error = Some(e);
                Err(io::Error::new(kind, "writing the destination failed"))
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn plain_copy(reader: &mut dyn Read, writer: &mut dyn Write, buf_len: usize) -> io::Result<()> {
    let mut buf = vec![0u8; buf_len];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
    }
}

enum Moved {
    To(String),
    Gone,
}

struct Exec<'s, 'a, 'p> {
    plan: &'p Plan,
    manifest: &'p mut Manifest,
    ctx: &'s mut CopyContext<'a>,
    /// Verbatim project dir.
    base: PathBuf,
    /// Verbatim meta dir.
    meta: PathBuf,
    ckpt: Checkpointer<MonoRef<'a>>,
    /// Time of the last heartbeat, by the monotonic and by the wall clock (the
    /// monotonic clock may not advance while macOS sleeps).
    last_heartbeat: Instant,
    last_heartbeat_wall: OffsetDateTime,
    /// Folders known to be real folders (not links) in this run.
    verified: HashSet<PathBuf>,
    /// Empty folders the plan keeps (never removed as "empty parents").
    keep_dirs: HashSet<String>,
    stop: Option<Stop>,
    bytes_done: u64,
    bytes_total: u64,
    actions_done: usize,
    report: RunReport,
}

impl Exec<'_, '_, '_> {
    fn run(&mut self) {
        let plan = self.plan;
        for (i, a) in plan.actions.iter().enumerate() {
            if self.stop.is_none() && self.ctx.cancel.load(Ordering::SeqCst) {
                self.stop = Some(Stop::Cancelled);
            }
            if self.stop.is_none()
                && let Err(f) = self.maybe_heartbeat()
            {
                self.stop = Some(Stop::Fatal(f));
            }
            if self.stop.is_some() {
                break;
            }
            self.emit_progress(&a.path, OpKind::from(&a.op));
            let mut notes = Vec::new();
            let (outcome, bytes) = match self.act(a, &mut notes) {
                Ok(bytes) => (Outcome::Done, bytes),
                Err(Fail::Skip(reason)) => (Outcome::Skipped { reason }, 0),
                Err(Fail::Error(error)) => (Outcome::Failed { error }, 0),
                Err(Fail::Stop) => {
                    let reason = match self.stop {
                        Some(Stop::Fatal(_)) => SkipReason::RunAborted,
                        _ => SkipReason::Cancelled,
                    };
                    (Outcome::Skipped { reason }, 0)
                }
            };
            // Safety net: an error may mean that the destination went away.
            if matches!(outcome, Outcome::Failed { .. } | Outcome::Skipped { .. })
                && self.stop.is_none()
                && let Err(message) = self.reachable()
            {
                self.stop = Some(Stop::Fatal(FatalError::DestinationUnreachable { message }));
            }
            self.report.push(i, a, outcome, bytes, notes);
            if let (Some(cb), Some(last)) =
                (self.ctx.on_action.as_mut(), self.report.actions.last())
            {
                cb(last);
            }
            self.actions_done += 1;
            if self.stop.is_none() {
                self.checkpoint();
            }
        }
    }

    fn finish(mut self) -> RunReport {
        match self.stop.take() {
            Some(Stop::Cancelled) => self.report.cancelled = true,
            Some(Stop::Fatal(f)) => self.report.fatal = Some(f),
            None => {}
        }
        if self.ckpt.pending_changes() > 0 {
            let refusal = match &self.report.fatal {
                Some(FatalError::LockLost) => Some(FatalError::LockLost.to_string()),
                _ => match self.may_save() {
                    Ok(()) => None,
                    Err(f) => {
                        let reason = f.to_string();
                        if self.report.fatal.is_none() {
                            self.report.fatal = Some(f);
                        }
                        Some(reason)
                    }
                },
            };
            if let Some(reason) = refusal {
                self.report.manifest_saved = false;
                self.report
                    .warnings
                    .push(RunWarning::ManifestNotSaved { reason });
            } else if let Err(e) = self.manifest.save_at(&self.meta, self.ctx.clock.now()) {
                self.report.manifest_saved = false;
                if self.report.fatal.is_none() {
                    self.report.fatal = Some(FatalError::ManifestSave {
                        message: e.to_string(),
                    });
                }
            } else {
                self.ckpt.mark_saved();
            }
        }
        let now = self.ctx.clock.now();
        self.report.finish(self.plan, now)
    }

    // ------------------------------------------------------------ plumbing

    fn emit_progress(&mut self, path: &str, op: OpKind) {
        if let Some(cb) = self.ctx.progress.as_mut() {
            cb(Progress {
                path,
                op,
                bytes_done: self.bytes_done,
                bytes_total: self.bytes_total,
                actions_done: self.actions_done,
                actions_total: self.plan.actions.len(),
            });
        }
    }

    /// Called from inside copies; `false` stops the copy.
    fn tick(&mut self, path: &str, op: OpKind, n: u64) -> bool {
        self.bytes_done = self.bytes_done.saturating_add(n);
        self.emit_progress(path, op);
        self.keep_going()
    }

    /// Cancellation and heartbeat check; `false` (with `stop` set) to stop.
    fn keep_going(&mut self) -> bool {
        if self.ctx.cancel.load(Ordering::SeqCst) {
            self.stop = Some(Stop::Cancelled);
            return false;
        }
        if let Err(f) = self.maybe_heartbeat() {
            self.stop = Some(Stop::Fatal(f));
            return false;
        }
        true
    }

    /// Heartbeat when the monotonic or the wall clock says the interval is
    /// over (in either direction: a wall clock set back also triggers one).
    fn maybe_heartbeat(&mut self) -> Result<(), FatalError> {
        let mono = self
            .ctx
            .monotonic
            .now()
            .saturating_duration_since(self.last_heartbeat);
        let wall = (self.ctx.clock.now() - self.last_heartbeat_wall).unsigned_abs();
        if mono < self.ctx.heartbeat_interval && wall < self.ctx.heartbeat_interval {
            return Ok(());
        }
        self.heartbeat()
    }

    /// Send a heartbeat now: `Lost` aborts at once, other errors after retries.
    fn heartbeat(&mut self) -> Result<(), FatalError> {
        let mut message = String::new();
        for attempt in 0..HEARTBEAT_ATTEMPTS {
            match self.ctx.lock.heartbeat(self.ctx.clock) {
                Ok(()) => {
                    self.last_heartbeat = self.ctx.monotonic.now();
                    self.last_heartbeat_wall = self.ctx.clock.now();
                    return Ok(());
                }
                Err(LockError::Lost) => return Err(FatalError::LockLost),
                Err(e) => {
                    message = e.to_string();
                    if attempt + 1 < HEARTBEAT_ATTEMPTS {
                        std::thread::sleep(Duration::from_millis(200 * u64::from(attempt + 1)));
                    }
                }
            }
        }
        if let Err(m) = self.reachable() {
            return Err(FatalError::DestinationUnreachable { message: m });
        }
        Err(FatalError::HeartbeatFailed { message })
    }

    /// The project folder and the management folder can still be listed.
    fn reachable(&self) -> Result<(), String> {
        for dir in [&self.base, &self.meta] {
            match fs::symlink_metadata(dir) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(format!("{} is not a folder", dir.display())),
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
            if let Err(e) = fs::read_dir(dir) {
                return Err(format!("{}: {e}", dir.display()));
            }
        }
        Ok(())
    }

    /// The manifest may be written only while the destination is reachable
    /// and the lock file (read from disk) still carries our `lock_id`.
    fn may_save(&self) -> Result<(), FatalError> {
        if let Err(message) = self.reachable() {
            return Err(FatalError::DestinationUnreachable { message });
        }
        match self.ctx.lock.is_held() {
            Ok(true) => Ok(()),
            Ok(false) => Err(FatalError::LockLost),
            Err(e) => Err(FatalError::HeartbeatFailed {
                message: e.to_string(),
            }),
        }
    }

    /// State of a destination name. "Absent" (and "unreadable") is only
    /// believed while the destination itself is reachable; otherwise the run
    /// stops (fatal), so that no record is dropped because of a NAS, cloud or
    /// drive outage.
    fn state(&mut self, path: &Path) -> Res<DestState> {
        let s = dest_state(path);
        if matches!(s, DestState::Absent | DestState::Unreadable { .. })
            && let Err(message) = self.reachable()
        {
            if self.stop.is_none() {
                self.stop = Some(Stop::Fatal(FatalError::DestinationUnreachable { message }));
            }
            return Err(Fail::Stop);
        }
        Ok(s)
    }

    fn change(&mut self) {
        self.ckpt.record_change();
    }

    fn checkpoint(&mut self) {
        if !self.ckpt.should_save() {
            return;
        }
        match self.may_save() {
            Ok(()) => {}
            Err(f @ (FatalError::LockLost | FatalError::DestinationUnreachable { .. })) => {
                self.stop = Some(Stop::Fatal(f));
                return;
            }
            Err(f) => {
                self.report.warnings.push(RunWarning::CheckpointFailed {
                    message: f.to_string(),
                });
                return;
            }
        }
        match self.manifest.save_at(&self.meta, self.ctx.clock.now()) {
            Ok(()) => self.ckpt.mark_saved(),
            Err(e) => self.report.warnings.push(RunWarning::CheckpointFailed {
                message: e.to_string(),
            }),
        }
    }

    /// Start-up hygiene (spec 11.5): leftovers in the meta dir, and this
    /// copier's temp files (exact patterns) in the project tree outside it.
    /// An aside file of an interrupted in-place update is put back when its
    /// original name is free, and deleted only when the original exists.
    fn hygiene(&mut self) {
        match dest::cleanup_temp_files(&self.meta) {
            Ok(n) => self.report.temp_files_removed += n as u64,
            Err(e) => self.report.warnings.push(RunWarning::CleanupFailed {
                path: META_DIR_NAME.into(),
                message: e.to_string(),
            }),
        }
        let warn = |r: &mut RunReport, p: &Path, e: &io::Error| {
            r.warnings.push(RunWarning::CleanupFailed {
                path: p.display().to_string(),
                message: e.to_string(),
            })
        };
        let mut seen: u64 = 0;
        let mut stack = vec![self.base.clone()];
        while let Some(dir) = stack.pop() {
            let listing = match fs::read_dir(&dir) {
                Ok(l) => l,
                Err(e) => {
                    warn(&mut self.report, &dir, &e);
                    continue;
                }
            };
            for entry in listing {
                seen += 1;
                if seen.is_multiple_of(HYGIENE_CHECK_ENTRIES) && !self.keep_going() {
                    return;
                }
                let Ok(entry) = entry else { continue };
                let Ok(ft) = entry.file_type() else { continue };
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if !(dir == self.base && is_meta_dir_name(name)) {
                        stack.push(entry.path());
                    }
                } else if ft.is_file() && fsops::is_copier_temp_name(name) {
                    let p = entry.path();
                    match fsops::remove_file_force(&p) {
                        Ok(()) => self.report.temp_files_removed += 1,
                        Err(e) => warn(&mut self.report, &p, &e),
                    }
                } else if ft.is_file()
                    && let Some(original) = fsops::aside_original_name(name)
                {
                    let p = entry.path();
                    let orig = dir.join(original);
                    let r = match fs::symlink_metadata(&orig) {
                        // The new copy is in place: the aside copy is stale.
                        Ok(_) => fsops::remove_file_force(&p),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            fsops::rename_noreplace(&p, &orig)
                        }
                        Err(e) => Err(e),
                    };
                    match r {
                        Ok(()) => self.report.temp_files_removed += 1,
                        Err(e) => warn(&mut self.report, &p, &e),
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ paths

    fn check_segments(name: &str) -> Result<(), CopyError> {
        #[cfg(windows)]
        for seg in name.split('/') {
            if crate::planner::windows_name_problem(seg)
                == Some(crate::planner::WindowsNameProblem::InvalidCharacter)
            {
                return Err(CopyError::InvalidNameOnDest {
                    segment: seg.to_string(),
                });
            }
        }
        let _ = name;
        Ok(())
    }

    /// Project-relative destination name → verbatim path, validated.
    fn project_path(&self, stored: &str) -> Result<PathBuf, CopyError> {
        validate_stored_name(stored).map_err(|e| CopyError::InvalidPath {
            name: stored.to_string(),
            message: e.to_string(),
        })?;
        Self::check_segments(stored)?;
        #[cfg(windows)]
        self.check_short_name_alias(stored)?;
        Ok(join(&self.base, stored))
    }

    /// Windows: `GITIGN~1`-style short names could address the management
    /// folder. Only names with `~` are checked (by canonical path).
    #[cfg(windows)]
    fn check_short_name_alias(&self, stored: &str) -> Result<(), CopyError> {
        let first = stored.split('/').next().unwrap_or(stored);
        if !first.contains('~') {
            return Ok(());
        }
        let p = self.base.join(first);
        if let (Ok(a), Ok(b)) = (fs::canonicalize(&p), fs::canonicalize(&self.meta))
            && a.as_os_str().to_string_lossy().to_lowercase()
                == b.as_os_str().to_string_lossy().to_lowercase()
        {
            return Err(CopyError::InvalidPath {
                name: stored.to_string(),
                message: "refers to the management folder".into(),
            });
        }
        Ok(())
    }

    /// Meta-relative `versions/...` or `deleted/...` name → verbatim path.
    fn meta_path(&self, rel: &str, top: &str) -> Result<PathBuf, CopyError> {
        let bad = |message: &str| CopyError::InvalidPath {
            name: rel.to_string(),
            message: message.to_string(),
        };
        validate_stored_name(rel).map_err(|e| bad(&e.to_string()))?;
        let mut segs = rel.split('/');
        if segs.next() != Some(top) || segs.next().is_none() {
            return Err(bad(&format!("must be inside {top}/")));
        }
        Self::check_segments(rel)?;
        Ok(join(&self.meta, rel))
    }

    /// Check that every existing ancestor folder of `rel` under `root` is a
    /// real folder (not a link, not a file). With `create`, missing ones are
    /// created; returns the folders created. Without `create`, stops at the
    /// first missing one.
    fn ensure_dirs(
        &mut self,
        root: &Path,
        rel: &str,
        create: bool,
    ) -> Result<Vec<PathBuf>, CopyError> {
        let mut created = Vec::new();
        let segs: Vec<&str> = rel.split('/').collect();
        let mut p = root.to_path_buf();
        for (i, seg) in segs[..segs.len().saturating_sub(1)].iter().enumerate() {
            p.push(seg);
            if self.verified.contains(&p) {
                continue;
            }
            let bad = |message: String| CopyError::InvalidPath {
                name: rel.to_string(),
                message,
            };
            let prefix = segs[..=i].join("/");
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(bad(format!("{prefix:?} is a link, not a folder")));
                }
                Ok(_) => return Err(bad(format!("{prefix:?} is not a folder"))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(created);
                    }
                    match fs::create_dir(&p) {
                        Ok(()) => created.push(p.clone()),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            match fs::symlink_metadata(&p) {
                                Ok(m) if m.is_dir() => {}
                                _ => return Err(bad(format!("{prefix:?} is not a folder"))),
                            }
                        }
                        Err(e) => {
                            return Err(CopyError::Write {
                                message: format!("creating {prefix:?}: {e}"),
                            });
                        }
                    }
                }
                Err(e) => return Err(bad(format!("{prefix:?} cannot be read: {e}"))),
            }
            self.verified.insert(p.clone());
        }
        Ok(created)
    }

    /// Remove folders created for an action that then failed (only if empty).
    fn undo_dirs(&mut self, created: Vec<PathBuf>) {
        for d in created.into_iter().rev() {
            if fs::remove_dir(&d).is_ok() {
                self.verified.remove(&d);
            }
        }
    }

    /// The destination `stored` must still be in the `expected` state.
    fn verify(&mut self, stored: &str, target: &Path, expected: ExpectedDest) -> Res<()> {
        let base = self.base.clone();
        self.ensure_dirs(&base, stored, false)?;
        let found = self.state(target)?;
        if state_matches(expected, &found) {
            Ok(())
        } else {
            Err(Fail::Error(CopyError::DestChangedSincePlan {
                name: stored.to_string(),
                expected,
                found,
            }))
        }
    }

    /// A move source must be the file the planner saw, or gone (`Ok(false)`).
    fn verify_move_source(
        &mut self,
        stored: &str,
        from: &Path,
        size: u64,
        mtime_ns: i64,
    ) -> Res<bool> {
        let expected = ExpectedDest::File { size, mtime_ns };
        let base = self.base.clone();
        self.ensure_dirs(&base, stored, false)?;
        match self.state(from)? {
            DestState::Absent => Ok(false),
            found if state_matches(expected, &found) => Ok(true),
            found => Err(Fail::Error(CopyError::DestChangedSincePlan {
                name: stored.to_string(),
                expected,
                found,
            })),
        }
    }

    /// Move the destination file `stored` (at `from`, verified) to the meta
    /// path `rel` under `top`, adding `-2`, `-3`, ... on collisions (to the
    /// version file name, or to the `deleted/` run folder; see
    /// [`collision_candidate`]).
    fn move_into(&mut self, stored: &str, from: &Path, rel: &str, top: &str) -> Res<Moved> {
        self.meta_path(rel, top)?;
        let meta = self.meta.clone();
        self.ensure_dirs(&meta, rel, true)?;
        for n in 1..=MAX_SUFFIX {
            let cand = collision_candidate(rel, top, n);
            if n > 1 && top == DELETED_DIR {
                self.meta_path(&cand, top)?;
                self.ensure_dirs(&meta, &cand, true)?;
            }
            let to = join(&self.meta, &cand);
            match retry_sharing(RENAME_RETRY_BUDGET, || fsops::rename_noreplace(from, &to)) {
                Ok(()) => return Ok(Moved::To(cand)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    if self.state(from)? == DestState::Absent {
                        return Ok(Moved::Gone);
                    }
                    return Err(Fail::Error(CopyError::Move {
                        from: stored.to_string(),
                        to: cand,
                        message: e.to_string(),
                    }));
                }
            }
        }
        Err(Fail::Error(CopyError::Move {
            from: stored.to_string(),
            to: rel.to_string(),
            message: "no free name".into(),
        }))
    }

    /// Delete the oldest stamp-named versions beyond the plan's generations in
    /// the folder of `version_rel`, never one of `keep`.
    fn prune(&mut self, dir_rel: &str, keep: &[String], notes: &mut Vec<ActionNote>) {
        let dir = join(&self.meta, dir_rel);
        let generations = self.plan.version_generations.max(1) as usize;
        let result = (|| -> io::Result<Vec<String>> {
            let mut found: Vec<(String, u32, String)> = Vec::new();
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if let Some((stamp, n)) = parse_version_name(name) {
                    found.push((stamp.to_string(), n, name.to_string()));
                }
            }
            // Newest first.
            found.sort_by(|a, b| (&b.0, b.1).cmp(&(&a.0, a.1)));
            let is_kept = |name: &str| keep.iter().any(|k| k.rsplit('/').next() == Some(name));
            let protected = found.iter().filter(|f| is_kept(&f.2)).count();
            let mut room = generations.saturating_sub(protected);
            let mut removed = Vec::new();
            for (_, _, name) in &found {
                if is_kept(name) {
                    continue;
                }
                if room > 0 {
                    room -= 1;
                    continue;
                }
                fsops::remove_file_force(&dir.join(name))?;
                removed.push(format!("{dir_rel}/{name}"));
            }
            Ok(removed)
        })();
        match result {
            Ok(removed) if removed.is_empty() => {}
            Ok(removed) => notes.push(ActionNote::VersionsPruned { removed }),
            Err(e) => notes.push(ActionNote::PruneFailed {
                message: e.to_string(),
            }),
        }
    }

    // ------------------------------------------------------------ actions

    fn act(&mut self, a: &Action, notes: &mut Vec<ActionNote>) -> Res<u64> {
        match &a.op {
            Op::Add => self.write(a, &[], notes),
            Op::Update { versions, .. } => self.write(a, versions, notes),
            Op::RefreshRecord => self.refresh(a).map(|()| 0),
            Op::CreateDir => self.create_dir(a, notes).map(|()| 0),
            Op::MoveToVersions { version_path } => self
                .retire(a, version_path, VERSIONS_DIR, notes)
                .map(|()| 0),
            Op::MoveToDeleted { deleted_path } => {
                self.retire(a, deleted_path, DELETED_DIR, notes).map(|()| 0)
            }
            Op::ForgetRecord => self.forget(a, notes).map(|()| 0),
        }
    }

    fn invalid(message: impl Into<String>) -> Fail {
        Fail::Error(CopyError::InvalidAction {
            message: message.into(),
        })
    }

    /// The record this action would write must be valid for the manifest.
    fn check_record_shape(a: &Action) -> Res<()> {
        let path = normalize_path(&a.path).map_err(|e| Self::invalid(e.to_string()))?;
        let want = if a.encrypted {
            format!("{path}{ENCRYPTED_SUFFIX}")
        } else {
            path.clone()
        };
        if path != a.path || nfc(&a.stored_name) != want {
            return Err(Self::invalid(format!(
                "stored name {:?} does not match path {:?}",
                a.stored_name, a.path
            )));
        }
        Ok(())
    }

    /// The manifest record of `a.path`, if any, must be for `a.stored_name`.
    fn check_record_owner(&self, a: &Action) -> Res<()> {
        match self.manifest.get(&a.path) {
            Some(r) if r.stored_name != a.stored_name => Err(Self::invalid(format!(
                "the manifest records {:?} for {:?}, the plan {:?}",
                r.stored_name, a.path, a.stored_name
            ))),
            _ => Ok(()),
        }
    }

    /// `Add` / `Update`.
    fn write(
        &mut self,
        a: &Action,
        versions: &[VersionMove],
        notes: &mut Vec<ActionNote>,
    ) -> Res<u64> {
        let is_update = matches!(a.op, Op::Update { .. });
        if !is_update && a.expected_dest != ExpectedDest::Absent {
            return Err(Self::invalid("Add expects an absent destination"));
        }
        let Some(src) = a.source_path.as_deref() else {
            return Err(Self::invalid("no source path"));
        };
        Self::check_record_shape(a)?;
        let target = self.project_path(&a.stored_name)?;
        let mut moves = Vec::with_capacity(versions.len());
        for v in versions {
            let from = self.project_path(&v.stored_name)?;
            self.meta_path(&v.version_path, VERSIONS_DIR)?;
            moves.push((v, from));
        }
        self.verify(&a.stored_name, &target, a.expected_dest)?;
        for (v, from) in &moves {
            self.verify_move_source(&v.stored_name, from, v.expected_size, v.expected_mtime_ns)?;
        }
        let base = self.base.clone();
        let created = self.ensure_dirs(&base, &a.stored_name, true)?;
        let r = self.write_inner(a, src, &target, &moves, notes);
        if r.is_err() {
            self.undo_dirs(created);
        }
        r
    }

    fn write_inner(
        &mut self,
        a: &Action,
        src: &Path,
        target: &Path,
        moves: &[(&VersionMove, PathBuf)],
        notes: &mut Vec<ActionNote>,
    ) -> Res<u64> {
        let is_update = matches!(a.op, Op::Update { .. });
        let mut w = self.write_temp(a, src, target)?;
        if let Some(message) = w.perm_note.take() {
            notes.push(ActionNote::PermissionsNotPreserved { message });
        }

        // The destination may have changed while copying.
        self.verify(&a.stored_name, target, a.expected_dest)?;
        for (v, from) in moves {
            self.verify_move_source(&v.stored_name, from, v.expected_size, v.expected_mtime_ns)?;
        }

        // Version moves (no-replace), then pruning.
        let mut moved_target = false;
        let mut moved: Vec<String> = Vec::new();
        for (v, from) in moves {
            match self.move_into(&v.stored_name, from, &v.version_path, VERSIONS_DIR)? {
                Moved::To(to) => {
                    if loose_key(&v.stored_name) == loose_key(&a.stored_name) {
                        moved_target = true;
                    }
                    notes.push(ActionNote::Moved {
                        from: v.stored_name.clone(),
                        to: to.clone(),
                    });
                    moved.push(to);
                }
                Moved::Gone => notes.push(ActionNote::MoveSourceGone {
                    stored_name: v.stored_name.clone(),
                }),
            }
        }
        let mut dirs: Vec<&str> = moved
            .iter()
            .filter_map(|m| m.rsplit_once('/').map(|(d, _)| d))
            .collect();
        dirs.dedup();
        for d in dirs {
            self.prune(d, &moved, notes);
        }

        // Final rename, always no-replace. An Update whose target is still
        // exactly the file the planner saw (and was not moved to versions/,
        // i.e. versions are off) first moves that file aside.
        let found = self.state(target)?;
        let in_place = match &found {
            DestState::Absent => false,
            f if is_update
                && !moved_target
                && matches!(a.expected_dest, ExpectedDest::File { .. })
                && state_matches(a.expected_dest, f) =>
            {
                true
            }
            _ => {
                return Err(Fail::Error(CopyError::DestOccupied {
                    name: a.stored_name.clone(),
                }));
            }
        };
        let aside = if in_place {
            Some(self.move_aside(a, target)?)
        } else {
            None
        };
        #[cfg(test)]
        if let Some(hook) = self.ctx.before_rename.as_mut() {
            hook(a);
        }
        let result = retry_sharing(RENAME_RETRY_BUDGET, || {
            fsops::rename_noreplace(&w.tmp.path, target)
        });
        if let Err(e) = result {
            if let Some(aside) = &aside {
                restore_aside(aside, target, notes);
            }
            return Err(if e.kind() == io::ErrorKind::AlreadyExists {
                Fail::Error(CopyError::DestOccupied {
                    name: a.stored_name.clone(),
                })
            } else {
                write_err(&e)
            });
        }
        w.tmp.armed = false;
        dest::sync_parent_dir(target);
        if let Some(aside) = aside
            && let Err(e) = fsops::remove_file_force(&aside)
        {
            notes.push(ActionNote::AsideNotRemoved {
                message: e.to_string(),
            });
        }

        if w.readonly
            && let Err(e) = fsops::set_readonly(target)
        {
            notes.push(ActionNote::ReadOnlyNotSet {
                message: e.to_string(),
            });
        }
        // The file is in place: record what is there even if a later stat
        // fails (then without dest_*).
        let dest_meta = match dest_state(target) {
            DestState::File { size, mtime_ns } => Some((size, mtime_ns)),
            other => {
                notes.push(ActionNote::DestMetadataUnavailable {
                    message: format!("{other:?}"),
                });
                None
            }
        };
        if let Some((_, m)) = dest_meta
            && (i128::from(m) - i128::from(w.mtime_ns)).abs() > i128::from(MTIME_NOTE_TOLERANCE_NS)
        {
            notes.push(ActionNote::MtimeNotPreserved {
                source_mtime_ns: w.mtime_ns,
                dest_mtime_ns: m,
            });
        }

        // Manifest: drop superseded records, insert the new one.
        let first_backup = self
            .manifest
            .get(&a.path)
            .map(|r| r.first_backup.clone())
            .or_else(|| {
                a.supersedes
                    .iter()
                    .find_map(|s| self.manifest.get(s).map(|r| r.first_backup.clone()))
            })
            .unwrap_or_else(|| self.plan.run_id.clone());
        for s in &a.supersedes {
            if self.manifest.remove(s).is_some() {
                self.change();
            }
        }
        let entry = ManifestEntry {
            path: a.path.clone(),
            size: w.size,
            mtime_ns: w.mtime_ns,
            hash: w.hash.take(),
            stored_name: a.stored_name.clone(),
            encrypted: a.encrypted,
            first_backup,
            last_backup: self.plan.run_id.clone(),
            dest_size: dest_meta.map(|m| m.0),
            dest_mtime_ns: dest_meta.map(|m| m.1),
        };
        self.manifest.insert(entry).map_err(|e| {
            Fail::Error(CopyError::Manifest {
                message: e.to_string(),
            })
        })?;
        self.change();
        Ok(w.bytes_written)
    }

    /// In-place update: move the current copy at `target` aside (no-replace)
    /// and check that it is the file the planner saw; if not, put it back.
    fn move_aside(&mut self, a: &Action, target: &Path) -> Res<PathBuf> {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let aside = target.with_file_name(fsops::aside_name_for(&name));
        retry_sharing(RENAME_RETRY_BUDGET, || {
            fsops::rename_noreplace(target, &aside)
        })
        .map_err(|e| {
            Fail::Error(CopyError::Move {
                from: a.stored_name.clone(),
                to: aside.display().to_string(),
                message: e.to_string(),
            })
        })?;
        let found = dest_state(&aside);
        if !state_matches(a.expected_dest, &found) {
            let mut notes = Vec::new();
            restore_aside(&aside, target, &mut notes);
            return Err(Fail::Error(CopyError::DestChangedSincePlan {
                name: a.stored_name.clone(),
                expected: a.expected_dest,
                found,
            }));
        }
        Ok(aside)
    }

    /// Stream the source into a new temp file next to `target`.
    fn write_temp(&mut self, a: &Action, src_path: &Path, target: &Path) -> Res<Written> {
        let mut src = File::open(src_path).map_err(|e| source_fail(&e))?;
        let pre = src.metadata().map_err(|e| source_fail(&e))?;
        if !pre.is_file() {
            return Err(Fail::Error(CopyError::SourceRead {
                message: "not a regular file".into(),
            }));
        }
        let pre_mtime = pre.modified().map_err(|e| source_fail(&e))?;
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp_path = target.with_file_name(fsops::temp_name_for(&name));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|e| write_err(&e))?;
        let tmp = TempFile {
            path: tmp_path,
            armed: true,
        };

        // Encrypted files: keyed hash only (no plaintext hash ever reaches
        // the destination manifest); none without the local key.
        let initial_hasher = match (a.encrypted, self.ctx.hash_key) {
            (true, Some(k)) => Some(k.hasher()),
            (true, None) => None,
            (false, _) => (self.plan.compare == Compare::Hash).then(blake3::Hasher::new),
        };
        let enc = self.ctx.encryptor;
        let buf_len = usize::try_from(pre.len())
            .unwrap_or(COPY_BUF_MAX)
            .saturating_add(1)
            .clamp(COPY_BUF_MIN, COPY_BUF_MAX);
        let op = OpKind::from(&a.op);
        let path = a.path.as_str();
        let (res, bytes_read, hasher, read_error, bytes_written, write_error) = {
            let mut tick = |n: u64| self.tick(path, op, n);
            let mut reader = TickReader {
                inner: &mut src,
                hasher: initial_hasher,
                bytes: 0,
                since: 0,
                tick: &mut tick,
                read_error: None,
            };
            let mut writer = CountWriter {
                inner: &mut file,
                bytes: 0,
                error: None,
            };
            let res = if a.encrypted {
                let mut bw = BufWriter::with_capacity(COPY_BUF_MAX, &mut writer);
                let r = enc.encrypt(&mut reader, &mut bw);
                let r = r.and_then(|()| bw.flush());
                drop(bw);
                r
            } else {
                plain_copy(&mut reader, &mut writer, buf_len)
            };
            (
                res,
                reader.bytes,
                reader.hasher,
                reader.read_error,
                writer.bytes,
                writer.error,
            )
        };
        if let Err(e) = res {
            if self.stop.is_some() {
                return Err(Fail::Stop);
            }
            if let Some(re) = read_error {
                return Err(match source_fail(&re) {
                    // Vanished or locked half-way: still no partial output.
                    f @ Fail::Skip(_) => f,
                    _ => Fail::Error(CopyError::SourceRead {
                        message: re.to_string(),
                    }),
                });
            }
            if let Some(we) = write_error {
                return Err(write_err(&we));
            }
            return Err(Fail::Error(if a.encrypted {
                CopyError::Encryption {
                    message: e.to_string(),
                }
            } else {
                CopyError::Write {
                    message: e.to_string(),
                }
            }));
        }
        // Anything left to read means the encryptor stopped early or the
        // source grew.
        let mut probe = [0u8; 1];
        let extra = src.read(&mut probe).map_err(|e| source_fail(&e))?;
        if extra > 0 && bytes_read < pre.len() {
            return Err(Fail::Error(CopyError::Encryption {
                message: "the encryptor did not read the whole file".into(),
            }));
        }
        if extra > 0 || bytes_read != pre.len() {
            return Err(Fail::Error(CopyError::SourceChangedDuringCopy));
        }

        // Data first, then the mtime (a later flush must not touch it).
        file.sync_all().map_err(|e| write_err(&e))?;
        file.set_modified(pre_mtime).map_err(|e| write_err(&e))?;
        file.sync_all().map_err(|e| write_err(&e))?;
        drop(file);

        #[cfg(test)]
        if let Some(hook) = self.ctx.after_copy.as_mut() {
            hook(a);
        }

        // Unchanged during the copy: same size and mtime through the handle
        // and through the path (not replaced by another file).
        let same = |m: &fs::Metadata| m.len() == pre.len() && m.modified().ok() == Some(pre_mtime);
        let by_handle = src.metadata().map(|m| same(&m)).unwrap_or(false);
        let by_path = match fs::symlink_metadata(src_path) {
            Ok(m) => m.is_file() && same(&m),
            // Deleted while it was copied: picked up by the next run.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(Fail::Skip(SkipReason::SourceVanished));
            }
            Err(_) => false,
        };
        if !by_handle || !by_path {
            return Err(Fail::Error(CopyError::SourceChangedDuringCopy));
        }

        #[allow(unused_mut)]
        let mut perm_note = None;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = pre.permissions().mode() & 0o777;
            if let Err(e) = fs::set_permissions(&tmp.path, fs::Permissions::from_mode(mode)) {
                perm_note = Some(e.to_string());
            }
        }
        let readonly = cfg!(windows) && pre.permissions().readonly();

        Ok(Written {
            tmp,
            size: pre.len(),
            mtime_ns: system_time_ns(pre_mtime),
            hash: hasher.map(|h| {
                let h = h.finalize();
                if a.encrypted {
                    crate::crypto::HashKey::format(&h)
                } else {
                    h.to_hex().to_string()
                }
            }),
            bytes_written,
            readonly,
            perm_note,
        })
    }

    fn refresh(&mut self, a: &Action) -> Res<()> {
        let ExpectedDest::File { size, mtime_ns } = a.expected_dest else {
            return Err(Self::invalid("RefreshRecord expects a destination file"));
        };
        let target = self.project_path(&a.stored_name)?;
        self.verify(&a.stored_name, &target, a.expected_dest)?;
        self.check_record_owner(a)?;
        let Some(record) = self.manifest.get(&a.path).cloned() else {
            return Err(Fail::Error(CopyError::Manifest {
                message: "no record to refresh".into(),
            }));
        };
        // The source must still be what the planner hashed.
        if let Some(src) = a.source_path.as_deref() {
            match fs::symlink_metadata(src) {
                Ok(m)
                    if m.is_file()
                        && m.len() == a.size
                        && m.modified().map(system_time_ns).ok() == Some(a.mtime_ns) => {}
                Ok(_) => return Err(Fail::Skip(SkipReason::SourceChangedSincePlan)),
                Err(e) => return Err(source_fail(&e)),
            }
        }
        let entry = ManifestEntry {
            size: a.size,
            mtime_ns: a.mtime_ns,
            hash: a.hash.clone().or(record.hash.clone()),
            dest_size: Some(size),
            dest_mtime_ns: Some(mtime_ns),
            ..record
        };
        self.manifest.insert(entry).map_err(|e| {
            Fail::Error(CopyError::Manifest {
                message: e.to_string(),
            })
        })?;
        self.change();
        Ok(())
    }

    fn create_dir(&mut self, a: &Action, notes: &mut Vec<ActionNote>) -> Res<()> {
        if a.expected_dest != ExpectedDest::Absent {
            return Err(Self::invalid("CreateDir expects an absent destination"));
        }
        let target = self.project_path(&a.stored_name)?;
        let base = self.base.clone();
        self.ensure_dirs(&base, &a.stored_name, false)?;
        match self.state(&target)? {
            DestState::Absent => {}
            DestState::Dir => {
                notes.push(ActionNote::FolderAlreadyExists);
                return Ok(());
            }
            found => {
                return Err(Fail::Error(CopyError::DestChangedSincePlan {
                    name: a.stored_name.clone(),
                    expected: a.expected_dest,
                    found,
                }));
            }
        }
        let created = self.ensure_dirs(&base, &a.stored_name, true)?;
        match fs::create_dir(&target) {
            Ok(()) => Ok(()),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && dest_state(&target) == DestState::Dir =>
            {
                notes.push(ActionNote::FolderAlreadyExists);
                Ok(())
            }
            Err(e) => {
                self.undo_dirs(created);
                Err(write_err(&e))
            }
        }
    }

    /// `MoveToVersions` / `MoveToDeleted`.
    fn retire(&mut self, a: &Action, rel: &str, top: &str, notes: &mut Vec<ActionNote>) -> Res<()> {
        let ExpectedDest::File { size, mtime_ns } = a.expected_dest else {
            return Err(Self::invalid("a move expects a destination file"));
        };
        let from = self.project_path(&a.stored_name)?;
        self.meta_path(rel, top)?;
        self.check_record_owner(a)?;
        let present = self.verify_move_source(&a.stored_name, &from, size, mtime_ns)?;
        let moved = if present {
            self.move_into(&a.stored_name, &from, rel, top)?
        } else {
            Moved::Gone
        };
        if self.manifest.remove(&a.path).is_some() {
            self.change();
        } else {
            notes.push(ActionNote::RecordNotFound);
        }
        let to = match moved {
            Moved::Gone => return Err(Fail::Skip(SkipReason::AlreadyGone)),
            Moved::To(to) => to,
        };
        notes.push(ActionNote::Moved {
            from: a.stored_name.clone(),
            to: to.clone(),
        });
        if top == VERSIONS_DIR {
            if let Some((dir, _)) = to.rsplit_once('/') {
                self.prune(dir, std::slice::from_ref(&to), notes);
            }
        } else {
            let removed = self.remove_empty_parents(&a.stored_name);
            if !removed.is_empty() {
                notes.push(ActionNote::EmptyFoldersRemoved { folders: removed });
            }
        }
        Ok(())
    }

    /// Remove the parent folders of `stored` that are now empty, deepest
    /// first, never the project folder itself (the first segment is never the
    /// management folder: `project_path` validated it), and never an empty
    /// folder that the plan keeps as a backed-up empty folder.
    fn remove_empty_parents(&mut self, stored: &str) -> Vec<String> {
        let segs: Vec<&str> = stored.split('/').collect();
        let mut removed = Vec::new();
        for k in (1..segs.len()).rev() {
            let rel = segs[..k].join("/");
            if (k == 1 && is_meta_dir_name(&rel)) || self.keep_dirs.contains(&loose_key(&rel)) {
                break;
            }
            let p = join(&self.base, &rel);
            if fs::remove_dir(&p).is_err() {
                break;
            }
            self.verified.remove(&p);
            removed.push(rel);
        }
        removed
    }

    fn forget(&mut self, a: &Action, notes: &mut Vec<ActionNote>) -> Res<()> {
        if a.expected_dest != ExpectedDest::Absent {
            return Err(Self::invalid("ForgetRecord expects an absent destination"));
        }
        let target = self.project_path(&a.stored_name)?;
        self.check_record_owner(a)?;
        self.verify(&a.stored_name, &target, a.expected_dest)?;
        if self.manifest.remove(&a.path).is_some() {
            self.change();
        } else {
            notes.push(ActionNote::RecordNotFound);
        }
        Ok(())
    }
}
