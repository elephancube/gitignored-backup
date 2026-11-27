//! Carrying out a restore plan (spec 11.14).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use unicode_normalization::UnicodeNormalization;

use super::open::backup_in_progress;
use super::plan::{
    PlanError, RealGuard, check_ancestor, resolve, target_state, validate_source,
    validate_target_name,
};
use super::{
    BEFORE_RESTORE_MARKER, ItemAction, OpenedBackup, RestoreError, RestoreItem, RestorePlan,
    RestorePoint, SourceOpen, TargetState, dest_reachable, is_restore_temp_name, join_rel,
    mtime_ns_of, ns_to_system_time, open_source, restore_temp_name,
};
use crate::copier::fsops;
use crate::crypto::{
    self, BackupIdentity, DecryptError, IdentityError, SecretString, check_identity_for_backup,
    unlock_identity_read_only,
};
use crate::dest::{self, RENAME_RETRY_BUDGET, retry_sharing, sync_parent_dir, verbatim_path};
use crate::planner::{extension, version_stamp};
use crate::scanner::{self, GlobalExcludes, PresetToggles, ScanOptions, SecretMatcher};

/// Copy buffer for unencrypted files; progress and cancellation are checked
/// after every read.
const COPY_BUF: usize = 256 * 1024;
/// Highest `-N` tried for `<stem>.before-restore-<stamp>-N<ext>`.
const MAX_KEEP_SUFFIX: u32 = 1_000;

/// The answer to a [`ItemAction::Conflict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictDecision {
    /// Keep the local file as `<stem>.before-restore-<stamp><ext>` and
    /// restore.
    Overwrite,
    /// Leave the local file as it is.
    Skip,
}

/// Answers to the conflicts of a plan. A conflict without an answer is left
/// as it is ([`RestoreOutcome::SkippedUndecided`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decisions {
    /// Applies to every conflict without its own answer ("apply to all").
    #[serde(default)]
    pub all: Option<ConflictDecision>,
    /// Per tree path.
    #[serde(default)]
    pub per_path: BTreeMap<String, ConflictDecision>,
}

impl Decisions {
    /// No answers: every conflict is left as it is.
    pub fn none() -> Self {
        Self::default()
    }

    /// The same answer for every conflict.
    pub fn all(d: ConflictDecision) -> Self {
        Self {
            all: Some(d),
            per_path: BTreeMap::new(),
        }
    }

    pub fn for_path(&self, path: &str) -> Option<ConflictDecision> {
        self.per_path.get(path).copied().or(self.all)
    }
}

/// How encrypted files are decrypted.
pub enum RestoreKey {
    /// Unlocks the backup's identity once (read-only: the managed folder is
    /// not repaired by a restore).
    Passphrase(SecretString),
    /// An identity unlocked earlier; it is checked against the pin and
    /// `recipient.txt`.
    Identity(Box<BackupIdentity>),
}

impl std::fmt::Debug for RestoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Passphrase(_) => f.write_str("Passphrase([REDACTED])"),
            Self::Identity(id) => f.debug_tuple("Identity").field(id).finish(),
        }
    }
}

/// Progress, passed to [`RestoreContext::progress`] when a file starts and
/// after every chunk read.
#[derive(Debug, Clone, Copy)]
pub struct RestoreProgress<'a> {
    pub path: &'a str,
    /// Bytes of stored copies read so far / in total (files to write).
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Index of the current item / number of items of the plan.
    pub items_done: usize,
    pub items_total: usize,
}

/// Everything [`execute_restore`] needs besides the backup and the plan.
pub struct RestoreContext<'a> {
    /// Needed only when an encrypted file is to be written.
    pub key: Option<RestoreKey>,
    /// Set to stop (checked between files and inside copies).
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<&'a mut dyn FnMut(RestoreProgress<'_>)>,
    /// Time used in `<stem>.before-restore-<YYYYMMDD-HHMMSS><ext>`, in the
    /// offset the name should use (normally the PC's local offset).
    pub now: OffsetDateTime,
    /// Extra secret patterns of the setting (11.16): restored secrets get at
    /// most owner-only permissions on Mac.
    pub extra_secret_patterns: Vec<String>,
    /// How the target's ignore rules are read to check that files kept aside
    /// are ignored by Git (default: Git's rules, no presets).
    pub ignore_scan: ScanOptions,
}

impl RestoreContext<'_> {
    /// No key, a fresh cancellation flag, no progress callback, the current
    /// time in UTC (callers set [`RestoreContext::now`] to local time).
    pub fn new() -> Self {
        Self {
            key: None,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            now: OffsetDateTime::now_utc(),
            extra_secret_patterns: Vec::new(),
            ignore_scan: ScanOptions {
                global_excludes: GlobalExcludes::Auto,
                presets: PresetToggles::all(false),
                ..Default::default()
            },
        }
    }
}

impl Default for RestoreContext<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Final state of a restore (like 11.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreStatus {
    /// No errors.
    Success,
    /// Some files failed (or could not be planned); the rest was done.
    PartialFailure,
    /// The restore could not be carried out (see [`RestoreReport::fatal`]).
    Failed,
    /// Stopped by the user.
    Cancelled,
}

/// An error that stopped the whole restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreFatal {
    #[error("the passphrase is needed to restore encrypted files")]
    PassphraseRequired,
    #[error("wrong passphrase")]
    WrongPassphrase,
    #[error("the backup's encryption key does not match the key pinned in the settings")]
    RecipientMismatch,
    #[error("encryption is not set up for this backup (no identity file)")]
    EncryptionNotSetUp,
    #[error("cannot unlock the backup's key: {message}")]
    Identity { message: String },
    #[error("the backup destination cannot be read: {message}")]
    DestinationUnreachable { message: String },
    #[error("the backup is not the one the plan was made for: {message}")]
    BackupChanged { message: String },
    #[error("the plan was not made for this backup")]
    PlanMismatch,
    #[error("the restore folder does not exist: {path}")]
    TargetRootMissing { path: String },
    #[error("the restore folder cannot be used: {message}")]
    TargetRootInvalid { message: String },
}

/// What happened to one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreOutcome {
    /// Written (the target did not exist).
    Restored,
    /// Written; the local file that was there is kept as `path` (relative to
    /// the target folder).
    KeptOldAs {
        path: String,
    },
    SkippedIdentical,
    /// Existing file left as it is (policy or decision "skip").
    SkippedByPolicy,
    /// A conflict without a decision: existing file left as it is.
    SkippedUndecided,
    Failed {
        error: RestoreError,
    },
    /// Not attempted (cancelled or stopped by a fatal error).
    NotRun,
}

/// Report line of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemReport {
    pub path: String,
    pub point: RestorePoint,
    /// Where it was (or would have been) written.
    pub target_name: String,
    pub encrypted: bool,
    pub outcome: RestoreOutcome,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreCounts {
    /// Files written (including those that kept the old file aside).
    pub restored: usize,
    /// Of those, how many kept a local file as `.before-restore-*`.
    pub kept_old: usize,
    pub skipped_identical: usize,
    pub skipped_by_policy: usize,
    pub skipped_undecided: usize,
    pub failed: usize,
    pub not_run: usize,
}

/// A problem that did not stop the restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreWarning {
    /// A backup run seemed to be writing to the destination; the restored
    /// files are those that were there when they were read.
    BackupInProgress {
        host: String,
        #[serde(with = "time::serde::rfc3339")]
        started_at: OffsetDateTime,
    },
    MtimeNotSet {
        path: String,
        message: String,
    },
    PermissionsNotSet {
        path: String,
        message: String,
    },
    /// Writing failed after the local file was moved aside, and it could not
    /// be moved back: it is still kept under `kept_as`.
    OldNotMovedBack {
        path: String,
        kept_as: String,
    },
    /// A file the restore left in the work tree (a kept-aside local file, or
    /// a temp file that could not be removed) is not ignored by Git: it could
    /// be committed by mistake. `path` is relative to the target folder. The
    /// UI shows it prominently ("do not commit this").
    KeptFileNotIgnored {
        path: String,
    },
    /// A `.age` copy whose encryption was only inferred is not this backup's
    /// encryption (or no passphrase was given for it): the stored file was
    /// restored as it is, under `target_name`.
    RestoredAsStored {
        path: String,
        target_name: String,
    },
    /// A temp file left by an earlier, interrupted restore was removed.
    LeftoverTempRemoved {
        path: String,
    },
}

/// Result of [`execute_restore`]. Serializable for the UI and the logger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub status: RestoreStatus,
    pub fatal: Option<RestoreFatal>,
    pub items: Vec<ItemReport>,
    pub counts: RestoreCounts,
    /// Plaintext bytes written to the target.
    pub bytes_written: u64,
    pub warnings: Vec<RestoreWarning>,
    pub cancelled: bool,
}

impl RestoreReport {
    /// The report line of `path` (first match).
    pub fn item(&self, path: &str) -> Option<&ItemReport> {
        self.items.iter().find(|i| i.path == path)
    }
}

/// What the run does with one item, after the decisions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Todo {
    Write,
    Replace,
    Nothing,
}

/// Stops the whole run.
enum Stop {
    Fatal(RestoreFatal),
    Cancelled,
}

/// Carry out `plan` (made from `backup`) with the answers to its conflicts.
/// Reads the destination only. Never deletes or replaces a file at the
/// target: a file that is overwritten is first renamed to
/// `<stem>.before-restore-<stamp><ext>`.
///
/// The plan is not trusted: it must belong to `backup`, and every item is
/// re-derived from `backup` (stored copy, target name, encryption) and
/// refused when it differs; names, the stored copy and the real paths on the
/// way are checked again right before writing.
///
/// When a file whose encryption is known is to be written, the identity is
/// unlocked (or the given identity checked) before anything is written: a
/// missing or wrong passphrase, or a key that does not match the pin, fails
/// the restore with nothing written.
pub fn execute_restore(
    backup: &OpenedBackup,
    plan: &RestorePlan,
    decisions: &Decisions,
    ctx: &mut RestoreContext<'_>,
) -> RestoreReport {
    let mut todo = Vec::with_capacity(plan.items.len());
    let mut items = Vec::with_capacity(plan.items.len());
    for i in &plan.items {
        let (t, outcome) = match &i.action {
            ItemAction::Write => (Todo::Write, RestoreOutcome::NotRun),
            ItemAction::Replace => (Todo::Replace, RestoreOutcome::NotRun),
            ItemAction::Conflict => match decisions.for_path(&i.path) {
                Some(ConflictDecision::Overwrite) => (Todo::Replace, RestoreOutcome::NotRun),
                Some(ConflictDecision::Skip) => (Todo::Nothing, RestoreOutcome::SkippedByPolicy),
                None => (Todo::Nothing, RestoreOutcome::SkippedUndecided),
            },
            ItemAction::SkipIdentical => (Todo::Nothing, RestoreOutcome::SkippedIdentical),
            ItemAction::SkipByPolicy => (Todo::Nothing, RestoreOutcome::SkippedByPolicy),
            ItemAction::Error { error } => (
                Todo::Nothing,
                RestoreOutcome::Failed {
                    error: error.clone(),
                },
            ),
        };
        todo.push(t);
        items.push(ItemReport {
            path: i.path.clone(),
            point: i.point.clone(),
            target_name: i.target_name.clone(),
            encrypted: i.encrypted,
            outcome,
            bytes_written: 0,
        });
    }
    let bytes_total = plan
        .items
        .iter()
        .zip(&todo)
        .filter(|(_, t)| **t != Todo::Nothing)
        .map(|(i, _)| i.stored_size)
        .sum();
    let secrets = SecretMatcher::new(&ctx.extra_secret_patterns)
        .or_else(|_| SecretMatcher::new(&[]))
        .ok();
    let mut run = Run {
        backup,
        plan,
        project: verbatim_path(&backup.project_dir),
        meta: verbatim_path(&backup.meta_dir),
        root: verbatim_path(&plan.target_root),
        guard: None,
        identity: None,
        cancel: ctx.cancel.clone(),
        progress: ctx.progress.take(),
        now: ctx.now,
        secrets,
        umask: process_umask(),
        bytes_done: 0,
        bytes_total,
        warnings: Vec::new(),
        cleaned_dirs: HashSet::new(),
        left_behind: Vec::new(),
    };
    let to_write: Vec<&RestoreItem> = plan
        .items
        .iter()
        .zip(&todo)
        .filter(|(_, t)| **t != Todo::Nothing)
        .map(|(i, _)| i)
        .collect();
    let requires_key = to_write.iter().any(|i| i.requires_key());
    let any_encrypted = to_write.iter().any(|i| i.encrypted);

    let mut stop = run
        .preflight(requires_key, any_encrypted, ctx.key.as_ref())
        .err();
    if stop.is_none() {
        for (idx, (item, t)) in plan.items.iter().zip(&todo).enumerate() {
            if *t == Todo::Nothing {
                continue;
            }
            if run.cancel.load(Ordering::SeqCst) {
                stop = Some(Stop::Cancelled);
                break;
            }
            run.report_progress(&item.path, idx);
            match run.restore_one(idx, item, *t == Todo::Replace) {
                Ok((outcome, bytes, name)) => {
                    items[idx].outcome = outcome;
                    items[idx].bytes_written = bytes;
                    items[idx].target_name = name;
                }
                Err(s) => {
                    stop = Some(s);
                    break;
                }
            }
        }
    }
    ctx.progress = run.progress.take();

    for i in &items {
        if let RestoreOutcome::KeptOldAs { path } = &i.outcome {
            run.left_behind.push(path.clone());
        }
    }
    let mut warnings = std::mem::take(&mut run.warnings);
    warnings.extend(
        not_ignored(&plan.target_root, &run.left_behind, &ctx.ignore_scan)
            .into_iter()
            .map(|path| RestoreWarning::KeptFileNotIgnored { path }),
    );

    let mut counts = RestoreCounts::default();
    let mut bytes_written = 0;
    for i in &items {
        bytes_written += i.bytes_written;
        match &i.outcome {
            RestoreOutcome::Restored => counts.restored += 1,
            RestoreOutcome::KeptOldAs { .. } => {
                counts.restored += 1;
                counts.kept_old += 1;
            }
            RestoreOutcome::SkippedIdentical => counts.skipped_identical += 1,
            RestoreOutcome::SkippedByPolicy => counts.skipped_by_policy += 1,
            RestoreOutcome::SkippedUndecided => counts.skipped_undecided += 1,
            RestoreOutcome::Failed { .. } => counts.failed += 1,
            RestoreOutcome::NotRun => counts.not_run += 1,
        }
    }
    let (status, fatal, cancelled) = match stop {
        Some(Stop::Fatal(f)) => (RestoreStatus::Failed, Some(f), false),
        Some(Stop::Cancelled) => (RestoreStatus::Cancelled, None, true),
        None if counts.failed > 0 => (RestoreStatus::PartialFailure, None, false),
        None => (RestoreStatus::Success, None, false),
    };
    RestoreReport {
        status,
        fatal,
        items,
        counts,
        bytes_written,
        warnings,
        cancelled,
    }
}

/// The paths of `paths` (relative to `root`) that Git does not ignore, by
/// the scanner's matcher. When the rules cannot be read (not a repository,
/// unreadable), every path is reported (safe side).
fn not_ignored(root: &Path, paths: &[String], opts: &ScanOptions) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    let ignored: HashSet<String> = match scanner::scan(root, opts) {
        Ok(scan) => scan.entries.into_iter().map(|e| e.path).collect(),
        Err(_) => HashSet::new(),
    };
    paths
        .iter()
        .filter(|p| !ignored.contains(&p.nfc().collect::<String>()))
        .cloned()
        .collect()
}

/// The process umask (Mac): restored permission bits never exceed what a
/// new file of the user would get.
fn process_umask() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: umask only swaps the process file mode mask; the previous
        // value is put back immediately (the temporary value is the stricter
        // 077, so a file created meanwhile by another thread is not exposed).
        let old = unsafe { libc::umask(0o077) };
        unsafe { libc::umask(old) };
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        return old as u32;
    }
    #[cfg(not(unix))]
    0
}

struct Run<'p, 'a> {
    backup: &'p OpenedBackup,
    plan: &'p RestorePlan,
    project: PathBuf,
    meta: PathBuf,
    root: PathBuf,
    guard: Option<RealGuard>,
    identity: Option<BackupIdentity>,
    cancel: Arc<AtomicBool>,
    progress: Option<&'a mut dyn FnMut(RestoreProgress<'_>)>,
    now: OffsetDateTime,
    #[cfg_attr(not(unix), allow(dead_code))]
    secrets: Option<SecretMatcher>,
    #[cfg_attr(not(unix), allow(dead_code))]
    umask: u32,
    bytes_done: u64,
    bytes_total: u64,
    warnings: Vec<RestoreWarning>,
    /// Folders already cleaned of leftover restore temp files.
    cleaned_dirs: HashSet<PathBuf>,
    /// Files this restore leaves in the work tree besides the restored ones
    /// (relative to the target folder), checked against the ignore rules.
    left_behind: Vec<String>,
}

/// Where a failed read leaves the run.
enum ReadFail {
    Cancelled,
    Io(io::Error),
}

/// Reader over the stored copy that checks cancellation and reports
/// progress after every read, and remembers why it failed.
struct TickReader<'r, R> {
    inner: R,
    cancel: &'r AtomicBool,
    on_bytes: &'r mut dyn FnMut(u64),
    failed: Option<ReadFail>,
}

impl<R: Read> Read for TickReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            self.failed = Some(ReadFail::Cancelled);
            return Err(io::Error::other("cancelled"));
        }
        match self.inner.read(buf) {
            Ok(n) => {
                (self.on_bytes)(n as u64);
                Ok(n)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(e),
            Err(e) => {
                let copy = io::Error::new(e.kind(), e.to_string());
                self.failed = Some(ReadFail::Io(e));
                Err(copy)
            }
        }
    }
}

/// A temp file removed on drop unless disarmed.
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

enum CopyFail {
    Stop(Stop),
    Item(RestoreError),
    Read(io::Error),
    /// Decryption found no matching key / no age file: for a copy whose
    /// encryption was inferred, restore the stored file as it is instead.
    NotOurEncryption(RestoreError),
}

/// Result of writing one file.
enum Wrote {
    Done(RestoreOutcome, u64),
    NotOurEncryption(RestoreError),
}

type ItemResult = Result<(RestoreOutcome, u64, String), Stop>;

impl Run<'_, '_> {
    fn report_progress(&mut self, path: &str, idx: usize) {
        if let Some(cb) = self.progress.as_mut() {
            cb(RestoreProgress {
                path,
                bytes_done: self.bytes_done,
                bytes_total: self.bytes_total,
                items_done: idx,
                items_total: self.plan.items.len(),
            });
        }
    }

    fn unreachable_or(&self, item_error: RestoreError) -> Result<RestoreOutcome, Stop> {
        match dest_reachable(&self.project, &self.meta) {
            Ok(()) => Ok(RestoreOutcome::Failed { error: item_error }),
            Err(message) => Err(Stop::Fatal(RestoreFatal::DestinationUnreachable {
                message,
            })),
        }
    }

    /// Checks before anything is written: the plan belongs to the backup,
    /// the target folder, the backup's identity, a running backup (warning
    /// only) and the key.
    fn preflight(
        &mut self,
        requires_key: bool,
        any_encrypted: bool,
        key: Option<&RestoreKey>,
    ) -> Result<(), Stop> {
        let fatal = |f| Err(Stop::Fatal(f));
        if self.plan.backup_id != self.backup.identity.backup_id
            || self.plan.project_dir != self.backup.project_dir
            || self.plan.meta_dir != self.backup.meta_dir
        {
            return fatal(RestoreFatal::PlanMismatch);
        }
        match RealGuard::new(&self.backup.project_dir, &self.plan.target_root) {
            Ok(g) => self.guard = Some(g),
            Err(PlanError::TargetRootNotDir { path }) => {
                return fatal(RestoreFatal::TargetRootMissing { path });
            }
            Err(e) => {
                return fatal(RestoreFatal::TargetRootInvalid {
                    message: e.to_string(),
                });
            }
        }
        match dest::read_identity(&self.backup.meta_dir) {
            Ok(Some(id)) if id.backup_id == self.backup.identity.backup_id => {}
            Ok(Some(id)) => {
                return fatal(RestoreFatal::BackupChanged {
                    message: format!("backup_id is now {}", id.backup_id),
                });
            }
            Ok(None) => {
                return fatal(match dest_reachable(&self.project, &self.meta) {
                    Ok(()) => RestoreFatal::BackupChanged {
                        message: "backup.json is missing".into(),
                    },
                    Err(message) => RestoreFatal::DestinationUnreachable { message },
                });
            }
            Err(dest::DestError::Io(e)) => {
                return fatal(RestoreFatal::DestinationUnreachable {
                    message: e.to_string(),
                });
            }
            Err(e) => {
                return fatal(RestoreFatal::BackupChanged {
                    message: e.to_string(),
                });
            }
        }
        if let Some(lock) = backup_in_progress(&self.backup.meta_dir) {
            self.warnings.push(RestoreWarning::BackupInProgress {
                host: lock.host,
                started_at: lock.started_at,
            });
        }
        if !any_encrypted {
            return Ok(());
        }
        // Only files whose encryption is known require the key; inferred
        // ones are decrypted when a key is given, else restored as stored.
        let key = match key {
            Some(k) => k,
            None if requires_key => return fatal(RestoreFatal::PassphraseRequired),
            None => return Ok(()),
        };
        let pinned = self.backup.pinned_recipient.as_deref();
        let map = |e: IdentityError| match e {
            IdentityError::WrongPassphrase => RestoreFatal::WrongPassphrase,
            IdentityError::RecipientMismatch | IdentityError::InvalidRecipient => {
                RestoreFatal::RecipientMismatch
            }
            IdentityError::NotSetUp => RestoreFatal::EncryptionNotSetUp,
            e => RestoreFatal::Identity {
                message: e.to_string(),
            },
        };
        let identity = match key {
            RestoreKey::Passphrase(p) => {
                unlock_identity_read_only(&self.backup.meta_dir, pinned, p).map_err(map)
            }
            RestoreKey::Identity(id) => {
                check_identity_for_backup(&self.backup.meta_dir, pinned, id)
                    .map(|()| (**id).clone())
                    .map_err(map)
            }
        };
        match identity {
            Ok(id) => {
                self.identity = Some(id);
                Ok(())
            }
            // No identity file but only inferred encryption: restore as stored.
            Err(RestoreFatal::EncryptionNotSetUp) if !requires_key => Ok(()),
            Err(RestoreFatal::Identity { message }) => {
                fatal(match dest_reachable(&self.project, &self.meta) {
                    Ok(()) => RestoreFatal::Identity { message },
                    Err(message) => RestoreFatal::DestinationUnreachable { message },
                })
            }
            Err(f) => fatal(f),
        }
    }

    /// Restores one item. Item problems are `Ok(Failed)`; `Err` stops the
    /// run. Returns the outcome, the bytes written and the name written.
    fn restore_one(&mut self, idx: usize, item: &RestoreItem, replace: bool) -> ItemResult {
        let failed = |error| {
            Ok((
                RestoreOutcome::Failed { error },
                0,
                item.target_name.clone(),
            ))
        };
        // Never trust the plan: derive the copy from the opened backup.
        let chosen = match resolve(self.backup, &item.path, &item.point) {
            Ok(c) => c,
            Err(error) => return failed(error),
        };
        if !chosen.matches(item) {
            return failed(RestoreError::PlanMismatch);
        }
        if let Err(error) = validate_source(&chosen.source, &item.point)
            .and_then(|()| validate_target_name(&chosen.target_name))
        {
            return failed(error);
        }
        let decrypt = chosen.encrypted && self.identity.is_some();
        if chosen.encrypted && !decrypt && chosen.plain_name.is_none() {
            return failed(RestoreError::Decrypt {
                message: "no key".into(),
            });
        }
        let (name, decrypt, replace) = match (&chosen.plain_name, chosen.encrypted, decrypt) {
            // Inferred encryption without a key: restore as stored.
            (Some(plain), true, false) => (plain.clone(), false, false),
            _ => (chosen.target_name.clone(), decrypt, replace),
        };
        if name != chosen.target_name {
            self.warnings.push(RestoreWarning::RestoredAsStored {
                path: item.path.clone(),
                target_name: name.clone(),
            });
        }
        let expected = if name == chosen.target_name {
            item.target.clone()
        } else {
            TargetState::Absent
        };
        match self.write_file(
            idx,
            item,
            &chosen.source,
            &name,
            decrypt,
            replace,
            &expected,
        )? {
            Wrote::Done(o, n) => Ok((o, n, name)),
            Wrote::NotOurEncryption(error) => {
                let Some(plain) = chosen.plain_name.clone() else {
                    return failed(error);
                };
                if let Err(error) = validate_target_name(&plain) {
                    return failed(error);
                }
                self.warnings.push(RestoreWarning::RestoredAsStored {
                    path: item.path.clone(),
                    target_name: plain.clone(),
                });
                let target = join_rel(&self.root, &plain);
                if plain != chosen.target_name && target_state(&target) != TargetState::Absent {
                    return Ok((
                        RestoreOutcome::Failed {
                            error: RestoreError::PlainTargetExists {
                                name: plain.clone(),
                            },
                        },
                        0,
                        plain,
                    ));
                }
                let expected = if plain == chosen.target_name {
                    item.target.clone()
                } else {
                    TargetState::Absent
                };
                let replace = replace && plain == chosen.target_name;
                match self.write_file(
                    idx,
                    item,
                    &chosen.source,
                    &plain,
                    false,
                    replace,
                    &expected,
                )? {
                    Wrote::Done(o, n) => Ok((o, n, plain)),
                    Wrote::NotOurEncryption(error) => {
                        Ok((RestoreOutcome::Failed { error }, 0, plain))
                    }
                }
            }
        }
    }

    /// Writes one file to `name` below the target folder. Folders created
    /// for it are removed again (when empty) if it fails.
    #[allow(clippy::too_many_arguments)]
    fn write_file(
        &mut self,
        idx: usize,
        item: &RestoreItem,
        source: &str,
        name: &str,
        decrypt: bool,
        replace: bool,
        expected: &TargetState,
    ) -> Result<Wrote, Stop> {
        let mut created = Vec::new();
        let res = self.write_file_inner(
            idx,
            item,
            source,
            name,
            decrypt,
            replace,
            expected,
            &mut created,
        );
        let failed = !matches!(
            res,
            Ok(Wrote::Done(
                RestoreOutcome::Restored | RestoreOutcome::KeptOldAs { .. },
                _
            ))
        );
        if failed {
            for dir in created.iter().rev() {
                let _ = fs::remove_dir(dir);
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn write_file_inner(
        &mut self,
        idx: usize,
        item: &RestoreItem,
        source: &str,
        name: &str,
        decrypt: bool,
        replace: bool,
        expected: &TargetState,
        created: &mut Vec<PathBuf>,
    ) -> Result<Wrote, Stop> {
        let failed = |error| Ok(Wrote::Done(RestoreOutcome::Failed { error }, 0));
        let Some(guard) = self.guard.clone() else {
            return failed(RestoreError::PlanMismatch);
        };
        let replace = replace && matches!(expected, TargetState::File { .. });
        let expected = if replace {
            expected.clone()
        } else {
            TargetState::Absent
        };
        if let Err(error) = ensure_parent_dirs(&self.root, name, &guard, created) {
            return failed(error);
        }
        let target = join_rel(&self.root, name);
        self.clean_leftovers(&target, name);
        if target_state(&target) != expected {
            return failed(RestoreError::TargetChanged);
        }
        if replace && let Err(error) = guard.check(&target, name) {
            return failed(error);
        }

        // The stored copy: no links on the way, a regular file opened
        // without following links, as it was when planned.
        let (src, src_md) = match open_source(&self.project, source) {
            Ok(x) => x,
            Err(SourceOpen::Missing) => {
                return self
                    .unreachable_or(RestoreError::SourceMissing)
                    .map(|o| Wrote::Done(o, 0));
            }
            Err(SourceOpen::NotAFile(message)) => {
                return failed(RestoreError::SourceNotAFile { message });
            }
            Err(SourceOpen::Io(e)) => {
                return self
                    .unreachable_or(RestoreError::SourceUnreadable {
                        message: e.to_string(),
                    })
                    .map(|o| Wrote::Done(o, 0));
            }
        };
        if src_md.len() != item.stored_size || mtime_ns_of(&src_md) != item.stored_mtime_ns {
            return failed(RestoreError::SourceChanged);
        }

        let file_name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut tmp = TempFile {
            path: target.with_file_name(restore_temp_name(&file_name)),
            armed: false,
        };
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        // Owner-only until the permissions are applied (the plaintext of a
        // secret must never be readable by others).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = match opts.open(&tmp.path) {
            Ok(f) => f,
            Err(e) => {
                return failed(RestoreError::Write {
                    message: e.to_string(),
                });
            }
        };
        tmp.armed = true;
        let result = self.finish_write(
            idx, item, name, decrypt, replace, &expected, &guard, &target, src, &src_md, &mut out,
            &mut tmp,
        );
        drop(out);
        if tmp.armed {
            drop(tmp);
            if let Some(n) = left_temp(&target) {
                self.left_behind.push(sibling_rel(name, &n));
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_write(
        &mut self,
        idx: usize,
        item: &RestoreItem,
        name: &str,
        decrypt: bool,
        replace: bool,
        expected: &TargetState,
        guard: &RealGuard,
        target: &Path,
        src: File,
        src_md: &fs::Metadata,
        out: &mut File,
        tmp: &mut TempFile,
    ) -> Result<Wrote, Stop> {
        let failed = |error| Ok(Wrote::Done(RestoreOutcome::Failed { error }, 0));
        let written = match self.copy(idx, item, decrypt, src, out) {
            Ok(n) => n,
            Err(CopyFail::Stop(s)) => return Err(s),
            Err(CopyFail::Item(error)) => return failed(error),
            Err(CopyFail::NotOurEncryption(error)) => return Ok(Wrote::NotOurEncryption(error)),
            Err(CopyFail::Read(e)) => {
                return self
                    .unreachable_or(RestoreError::SourceUnreadable {
                        message: e.to_string(),
                    })
                    .map(|o| Wrote::Done(o, 0));
            }
        };
        // The stored copy must not have changed while it was read.
        match fs::symlink_metadata(join_rel(&self.project, &item.source)) {
            Ok(m)
                if m.is_file()
                    && m.len() == src_md.len()
                    && mtime_ns_of(&m) == mtime_ns_of(src_md) => {}
            Ok(_) => return failed(RestoreError::SourceChanged),
            Err(e) => {
                return self
                    .unreachable_or(RestoreError::SourceUnreadable {
                        message: e.to_string(),
                    })
                    .map(|o| Wrote::Done(o, 0));
            }
        }

        // Data first, then the modified time (a later flush must not touch
        // it), then the permissions.
        let write_err = |e: io::Error| RestoreError::Write {
            message: e.to_string(),
        };
        if let Err(e) = out.sync_all() {
            return failed(write_err(e));
        }
        if let Err(e) = out.set_modified(ns_to_system_time(item.mtime_ns)) {
            self.warnings.push(RestoreWarning::MtimeNotSet {
                path: item.path.clone(),
                message: e.to_string(),
            });
        }
        if let Err(e) = out.sync_all() {
            return failed(write_err(e));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The stored copy carries the source's mode (the copier applies
            // it to encrypted copies too), limited by the umask; secrets and
            // encrypted files get at most owner-only access.
            let mut mode = src_md.permissions().mode() & 0o777 & !self.umask;
            if item.encrypted
                || self
                    .secrets
                    .as_ref()
                    .is_some_and(|s| s.is_secret(&item.path))
            {
                mode &= 0o600;
            }
            if let Err(e) = fs::set_permissions(&tmp.path, fs::Permissions::from_mode(mode)) {
                self.warnings.push(RestoreWarning::PermissionsNotSet {
                    path: item.path.clone(),
                    message: e.to_string(),
                });
            }
        }

        // Last checks of the target, then rename without replacing.
        if target_state(target) != *expected {
            return failed(RestoreError::TargetChanged);
        }
        if replace && let Err(error) = guard.check(target, name) {
            return failed(error);
        }
        let mut outcome = RestoreOutcome::Restored;
        if replace {
            let kept = match self.keep_old(target) {
                Ok(k) => k,
                Err(e) => {
                    return failed(RestoreError::KeepOld {
                        message: e.to_string(),
                    });
                }
            };
            let kept_rel = sibling_rel(name, &kept);
            if let Err(e) = rename_in(&tmp.path, target) {
                // Put the local file back where it was.
                if retry_sharing(RENAME_RETRY_BUDGET, || {
                    fsops::rename_noreplace(&kept, target)
                })
                .is_err()
                {
                    self.warnings.push(RestoreWarning::OldNotMovedBack {
                        path: item.path.clone(),
                        kept_as: kept_rel.clone(),
                    });
                    self.left_behind.push(kept_rel);
                }
                return failed(e);
            }
            outcome = RestoreOutcome::KeptOldAs { path: kept_rel };
        } else if let Err(e) = rename_in(&tmp.path, target) {
            return failed(e);
        }
        tmp.armed = false;
        if src_md.permissions().readonly()
            && let Err(e) = set_readonly(target)
        {
            self.warnings.push(RestoreWarning::PermissionsNotSet {
                path: item.path.clone(),
                message: e.to_string(),
            });
        }
        sync_parent_dir(target);
        Ok(Wrote::Done(outcome, written))
    }

    /// Removes temp files left by an earlier, interrupted restore in the
    /// folder of `target` (only names of exactly the restore temp pattern,
    /// only regular files). Once per folder and run.
    fn clean_leftovers(&mut self, target: &Path, name: &str) {
        let Some(dir) = target.parent() else { return };
        if !self.cleaned_dirs.insert(dir.to_path_buf()) {
            return;
        }
        let Ok(it) = fs::read_dir(dir) else { return };
        for e in it.flatten() {
            let Some(n) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_restore_temp_name(&n)
                && e.file_type().is_ok_and(|t| t.is_file())
                && fsops::remove_file_force(&e.path()).is_ok()
            {
                self.warnings.push(RestoreWarning::LeftoverTempRemoved {
                    path: sibling_rel(name, Path::new(&n)),
                });
            }
        }
    }

    /// Streams (or decrypts) the stored copy into `out`. Returns the
    /// plaintext bytes written.
    fn copy(
        &mut self,
        idx: usize,
        item: &RestoreItem,
        decrypt: bool,
        src: File,
        out: &mut File,
    ) -> Result<u64, CopyFail> {
        let cancel = self.cancel.clone();
        let total = self.bytes_total;
        let items_total = self.plan.items.len();
        let path = item.path.as_str();
        let bytes_done = &mut self.bytes_done;
        let progress = &mut self.progress;
        let mut on_bytes = |n: u64| {
            *bytes_done += n;
            if let Some(cb) = progress.as_mut() {
                cb(RestoreProgress {
                    path,
                    bytes_done: *bytes_done,
                    bytes_total: total,
                    items_done: idx,
                    items_total,
                });
            }
        };
        let mut reader = TickReader {
            inner: src,
            cancel: &cancel,
            on_bytes: &mut on_bytes,
            failed: None,
        };
        let mut not_ours = false;
        let res = if decrypt {
            let Some(identity) = self.identity.as_ref() else {
                return Err(CopyFail::Item(RestoreError::Decrypt {
                    message: "no key".into(),
                }));
            };
            crypto::decrypt(&mut reader, out, identity).map_err(|e| {
                not_ours = matches!(e, DecryptError::WrongKey | DecryptError::NotAgeFile);
                match e {
                    DecryptError::Write(e) => RestoreError::Write {
                        message: e.to_string(),
                    },
                    e => RestoreError::Decrypt {
                        message: e.to_string(),
                    },
                }
            })
        } else {
            plain_copy(&mut reader, out, item.stored_size)
        };
        match (res, reader.failed.take()) {
            (_, Some(ReadFail::Cancelled)) => Err(CopyFail::Stop(Stop::Cancelled)),
            (Err(_), Some(ReadFail::Io(e))) => Err(CopyFail::Read(e)),
            (Err(e), None) if not_ours => Err(CopyFail::NotOurEncryption(e)),
            (Err(e), None) => Err(CopyFail::Item(e)),
            (Ok(n), _) => Ok(n),
        }
    }

    /// Renames the existing target to `<stem>.before-restore-<stamp>[-N]<ext>`
    /// next to it (never replacing). The extension stays last, so a kept
    /// `key.pem` is still matched by an ignore rule like `*.pem`. Returns the
    /// new path.
    fn keep_old(&self, target: &Path) -> io::Result<PathBuf> {
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stamp = version_stamp(self.now);
        for n in 1..=MAX_KEEP_SUFFIX {
            let to = target.with_file_name(kept_name(&name, &stamp, n));
            match retry_sharing(RENAME_RETRY_BUDGET, || fsops::rename_noreplace(target, &to)) {
                Ok(()) => return Ok(to),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free name to keep the existing file",
        ))
    }
}

/// `<stem>.before-restore-<stamp>[-n]<ext>` for `name` (`key.pem` ->
/// `key.before-restore-20261126-093000.pem`; `.env` has no extension ->
/// `.env.before-restore-20261126-093000`).
pub(crate) fn kept_name(name: &str, stamp: &str, n: u32) -> String {
    let ext = extension(name);
    let stem = &name[..name.len() - ext.len()];
    if n == 1 {
        format!("{stem}{BEFORE_RESTORE_MARKER}{stamp}{ext}")
    } else {
        format!("{stem}{BEFORE_RESTORE_MARKER}{stamp}-{n}{ext}")
    }
}

/// A restore temp file of `target` still there after a failed removal.
fn left_temp(target: &Path) -> Option<PathBuf> {
    let dir = target.parent()?;
    let want = target.file_name()?.to_string_lossy().into_owned();
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        (is_restore_temp_name(&n) && n.starts_with(&format!(".{want}."))).then(|| e.path())
    })
}

/// Copies exactly `size` bytes (the stored copy must not grow or shrink).
fn plain_copy(reader: &mut dyn Read, out: &mut File, size: u64) -> Result<u64, RestoreError> {
    let mut buf = vec![0u8; COPY_BUF.min(usize::try_from(size).unwrap_or(COPY_BUF).max(1))];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(RestoreError::SourceUnreadable {
                    message: e.to_string(),
                });
            }
        };
        out.write_all(&buf[..n]).map_err(|e| RestoreError::Write {
            message: e.to_string(),
        })?;
        total += n as u64;
    }
    if total != size {
        return Err(RestoreError::SourceChanged);
    }
    Ok(total)
}

/// No-replace rename of the temp file into place.
fn rename_in(tmp: &Path, target: &Path) -> Result<(), RestoreError> {
    retry_sharing(RENAME_RETRY_BUDGET, || fsops::rename_noreplace(tmp, target)).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            RestoreError::TargetChanged
        } else {
            RestoreError::Write {
                message: e.to_string(),
            }
        }
    })
}

/// `target_name` with its last segment replaced by the file name of `kept`.
fn sibling_rel(target_name: &str, kept: &Path) -> String {
    let file = kept
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match target_name.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{file}"),
        None => file,
    }
}

/// Creates the missing parent folders of `target_name` below `root`, one
/// level at a time (recorded in `created`), and checks every existing or
/// created one: a real folder (not a link or junction) whose real path stays
/// below the target folder and has no `.git` / management folder component
/// (8.3 short names and other aliases are resolved).
fn ensure_parent_dirs(
    root: &Path,
    target_name: &str,
    guard: &RealGuard,
    created: &mut Vec<PathBuf>,
) -> Result<(), RestoreError> {
    let segs: Vec<&str> = target_name.split('/').collect();
    let mut rel = String::new();
    for seg in &segs[..segs.len().saturating_sub(1)] {
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(seg);
        if check_ancestor(root, &rel, guard)? {
            continue;
        }
        let p = join_rel(root, &rel);
        match fs::create_dir(&p) {
            Ok(()) => created.push(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(RestoreError::CreateDir {
                    name: rel,
                    message: e.to_string(),
                });
            }
        }
        if !check_ancestor(root, &rel, guard)? {
            return Err(RestoreError::CreateDir {
                name: rel,
                message: "the folder disappeared".into(),
            });
        }
    }
    Ok(())
}

/// Windows: set the read-only attribute (the stored copy had it). Elsewhere
/// the mode bits were applied to the temp file already.
fn set_readonly(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut p = fs::symlink_metadata(path)?.permissions();
        p.set_readonly(true);
        fs::set_permissions(path, p)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}
