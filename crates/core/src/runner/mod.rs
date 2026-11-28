//! The orchestrator: runs one backup setting end to end (spec ch.3 – 6,
//! 11.3 – 11.13, 11.20) by composing the core modules. Pure Rust, no Tauri:
//! everything the app provides (config folder, clocks, cancel flag, progress,
//! user confirmations, passphrases, PC identity, the "paused" state) comes in
//! through [`RunEnv`].
//!
//! # Entry points
//!
//! - [`run_setting`]: one run of one setting (manual / schedule / startup /
//!   watch).
//! - [`run_all`]: the enabled settings one after another (ch.5: overlapping
//!   schedules run one by one).
//! - [`take_over_setting`]: "Take over on this PC" (11.3).
//! - [`start_new_backup`]: "Start as a new backup" after an identity problem
//!   (11.3), under a new project name or, when `backup.json` is missing, in
//!   place.
//! - [`clean_up_orphans`]: Overwrite mode "Clean up files no longer in scope"
//!   (ch.4).
//!
//! # Run sequence of [`run_setting`] (spec 11.20)
//!
//! 1. **Pre-checks** (nothing at the destination is touched): disabled or
//!    "needs review" → skipped `disabled`; another run active in this process
//!    ([`RunGuard`]) → skipped `previous_run_active`; non-manual while paused
//!    → skipped `paused`; non-manual before the first manual run → skipped
//!    `first_run_required`. Only `paused` is logged (plus
//!    `destination_unreachable` and `lock_busy` below). Backups never need
//!    the encryption passphrase.
//! 2. **`check_destination`** (see the decision table below). `FirstRunFresh`
//!    on a manual run asks [`ConfirmRequest::CreateBackup`], checks again
//!    (still `FirstRunFresh`), creates the identity (`dest::create_identity`
//!    refuses foreign content that appeared meanwhile) and reports the new
//!    `backup_id` at once through [`RunEnv::on_setting_update`]; if the app
//!    cannot store it, the run stops before copying.
//! 3. **Lock** (`Held` / `Busy` / `Lost` → skipped `lock_busy`), then
//!    `check_destination` **again under the lock**; anything but `Ok` with
//!    the same `backup_id` stops the run (with
//!    [`AttentionFlags::destination_changed`]). Then the destination log is
//!    opened, leftover temp files are removed, case sensitivity is probed and
//!    the free space is read.
//! 4. **Manifest**: loaded; absent on a run after the first, or unreadable as
//!    a manifest (corrupt, other format, other `backup_id`, invalid entries)
//!    → rebuilt from the destination (the planner then deletes nothing); an
//!    I/O error → failed. Absent before the first success → none.
//!    Then **encryption** (policy `SecretsOnly` / `All`), under the lock: with no
//!    pinned recipient yet, a manual run asks
//!    [`ConfirmRequest::SetUpEncryption`] (the answer carries the
//!    passphrase), sets the backup's identity up (`crypto::setup_encryption`)
//!    and reports the recipient to pin as a [`SettingUpdate`]; a non-manual
//!    run fails `encryption_not_set_up`. Then `AgeEncryptor::for_backup`
//!    checks the managed folder against the pin; a mismatch, or key files
//!    missing at the destination, fails `encryption_key_mismatch` and nothing
//!    is encrypted. The local hash key (`crypto::load_or_create_hash_key`) is
//!    given to the planner and the copier for the keyed hashes (11.4 / 11.5).
//! 5. **Scan and plan**. Manual runs show [`ConfirmRequest::ReviewPlan`] on the
//!    first run, when the plan needs confirmation (deletion threshold), when
//!    there are new secrets, and when a Sync run would move files to
//!    `deleted/`. Cancel → cancelled, only the logs are written.
//!    Non-manual runs never ask: the planner already aborts a plan over the
//!    threshold.
//! 6. **Copier**, with the cancel flag, progress and per-action log lines.
//! 7. **After a completed run** (success or partial failure): a rebuilt
//!    manifest is marked trusted and saved (only while the lock is ours),
//!    `first_run_done` is set after the first success, and the setting changes
//!    are reported as a [`SettingUpdate`].
//! 8. **Stats** (`daily.jsonl`, serialized by a process-wide mutex), **log
//!    retention** (local, and this PC's destination logs), **lock release**.
//!    The lock and the run slot are guards: they are released on every path,
//!    panics included.
//!
//! # Decision table: `check_destination` × trigger
//!
//! | Result | manual | schedule / startup / watch |
//! | --- | --- | --- |
//! | `DestRootMissing`, `Unreachable` | skipped `destination_unreachable` (local log, stats) | same |
//! | `FirstRunFresh` | confirm → create identity → run | not reached (pre-check `first_run_required`) |
//! | `FirstRunNameTaken`, `FirstRunForeignContent` | failed, `suggested_name` (UI offers a rename) | not reached |
//! | `Ok` | run | run |
//! | `OwnedByOtherPc` | failed (restore-only; UI offers [`take_over_setting`]) | failed |
//! | `IdentityMissing` | failed (UI offers [`start_new_backup`]) | failed |
//! | `IdentityMismatch`, `Corrupt` | failed (UI offers [`start_new_backup`] under a new name) | failed |
//! | `InvalidProjectName` | failed | failed |
//!
//! Failed runs before the lock write a local log only (the destination may
//! not be ours to write to) and a stats line. Nothing is ever recreated
//! automatically.
//!
//! # Persisting setting changes
//!
//! The runner never writes `config.json`. It reports a [`SettingUpdate`]: a
//! field-level patch (`backup_id`, `first_run_done`, `project_name`) tagged
//! with the destination the run used. The app owns the in-memory [`Config`]
//! (the UI edits the same copy), applies the patch with
//! [`SettingUpdate::apply_to_config`] and saves. Applying only these fields to
//! the current copy cannot lose a concurrent UI edit, and a patch whose
//! destination no longer matches the setting (the user changed it during the
//! run) is refused ([`ApplyResult::DestinationChanged`]).
//!
//! # When `backup_id` is stored
//!
//! Immediately after the identity is created, through
//! [`RunEnv::on_setting_update`], before anything else happens. If it were
//! stored only after the first success, a crash, a cancel or a failure in
//! between would leave a `backup.json` that the setting does not know: the
//! next first run would see `FirstRunNameTaken` and propose `myapp-2`,
//! orphaning the backup. Stored early, the next run finds its own identity
//! (`Ok`) and simply continues; `first_run_done` stays false until a run
//! succeeds, so scheduled runs stay off until then. If the app reports
//! that it could not store the update ([`RunEnv::on_setting_update`] returns
//! an error), the run stops before copying anything
//! ([`OutcomeReason::SettingNotSaved`]); the identity stays, and a later
//! manual run whose setting has no `backup_id` sees `FirstRunNameTaken`, so
//! the user decides (nothing is adopted silently).
//!
//! # Confirmations and cancellation
//!
//! The [`ConfirmHook`] is called synchronously and must always answer: when
//! the window is closed or the app quits, it answers `Cancel`. (A deadline
//! would need the hook on another thread; the UI owns that timeout.) While a
//! prompt is open the destination lock is held but not refreshed; if another
//! PC takes it over as stale meanwhile, the copier's first heartbeat sees the
//! lock lost and the run fails before writing anything.
//!
//! [`RunEnv::cancel`] belongs to the caller: the runner only reads it (before
//! a prompt, after the scan, and in the copier), never resets it. Reset it
//! before starting a new run or [`run_all`] batch; a stale `true` would cancel
//! the next run right after its scan.
//!
//! [`Config`]: crate::config::Config

mod extra;
mod run;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_crypto;
#[cfg(test)]
mod tests_review;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::config::{BackupSetting, Config, NotificationLevel};
use crate::copier::{FatalError, Progress, Refusal, RunCounts, RunStatus};
use crate::crypto::SecretString;
use crate::dest::{BackupIdentity, Clock, SystemClock};
use crate::logger::LogStatus;
use crate::manifest::{MonotonicClock, StdMonotonicClock};
use crate::planner::{DeletionHold, OrphanCleanup, Plan, PlanCounts, RepoHold, Trigger, Verdict};

pub use extra::{
    ForgetRepoError, NewBackupError, TakeOverError, clean_up_orphans, forget_repository, run_all,
    start_new_backup, take_over_setting,
};
pub use run::run_setting;

// ------------------------------------------------------------ confirmation

/// The user's answer to a [`ConfirmRequest`].
#[derive(Debug, Clone)]
pub enum Decision {
    Confirm,
    Cancel,
    /// Answer to [`ConfirmRequest::SetUpEncryption`]: set up with this
    /// passphrase (the UI checks it with `crypto::check_passphrase_strength`
    /// and asks for it twice). A plain `Confirm` there counts as `Cancel`.
    SetUpWith(SecretString),
}

impl Decision {
    pub fn is_cancel(&self) -> bool {
        matches!(self, Decision::Cancel)
    }
}

/// Why a manual run shows its plan before executing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    /// The first run of the setting (11.10: preview and secret warnings).
    FirstRun,
    /// Deletions over the threshold (11.6).
    TooManyDeletions,
    /// Secret-looking files not backed up before (11.10).
    NewSecrets,
    /// A Sync run that moves files to `deleted/` (ch.4 preview).
    SyncDeletions,
}

/// Something only the user can decide. Never asked on non-manual runs.
#[derive(Debug)]
pub enum ConfirmRequest<'a> {
    /// First run, nothing at `<dest_root>/<project_name>`: create the backup
    /// there?
    CreateBackup {
        setting: &'a BackupSetting,
        project_dir: &'a Path,
    },
    /// Preview of a manual run. `Confirm` also confirms a plan over the
    /// deletion threshold. To change the response to secrets (as-is /
    /// exclude / encrypt) the UI cancels, edits the setting and runs again.
    ReviewPlan {
        setting: &'a BackupSetting,
        plan: &'a Plan,
        reasons: &'a [ReviewReason],
    },
    /// "Take over on this PC" for a backup owned by `identity.owner_host`.
    TakeOver {
        setting: &'a BackupSetting,
        identity: &'a BackupIdentity,
    },
    /// "Start as a new backup" at `<dest_root>/<project_name>`. `in_place`:
    /// the project folder is reused (its `backup.json` is missing).
    StartNewBackup {
        setting: &'a BackupSetting,
        project_name: &'a str,
        in_place: bool,
    },
    /// Encryption is on but not set up for this backup yet (no pinned
    /// recipient): create its key, protected by a passphrase? Answer with
    /// [`Decision::SetUpWith`]. Asked under the lock, on manual runs only.
    SetUpEncryption {
        setting: &'a BackupSetting,
        project_dir: &'a Path,
    },
    /// "Clean up files no longer in scope": move these to `deleted/`?
    OrphanCleanup {
        setting: &'a BackupSetting,
        cleanup: &'a OrphanCleanup,
    },
}

/// Asks the user (the UI). Blocking: the run waits for the answer.
pub trait ConfirmHook {
    fn confirm(&mut self, request: ConfirmRequest<'_>) -> Decision;
}

impl<F: FnMut(ConfirmRequest<'_>) -> Decision> ConfirmHook for F {
    fn confirm(&mut self, request: ConfirmRequest<'_>) -> Decision {
        self(request)
    }
}

/// Answers every request with `Cancel` (no UI attached).
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAll;

impl ConfirmHook for DenyAll {
    fn confirm(&mut self, _request: ConfirmRequest<'_>) -> Decision {
        Decision::Cancel
    }
}

// --------------------------------------------------------------- run guard

/// Runs are sequential (ch.5): at most one run (of any setting, or a
/// take-over / cleanup) at a time per guard. The app uses
/// [`RunGuard::process`]; tests use their own.
#[derive(Debug, Default)]
pub struct RunGuard {
    busy: AtomicBool,
}

impl RunGuard {
    pub const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
        }
    }

    /// The process-wide guard.
    pub fn process() -> &'static RunGuard {
        static GUARD: RunGuard = RunGuard::new();
        &GUARD
    }

    /// Whether a run holds the guard now.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub(crate) fn try_enter(&self) -> Option<RunSlot<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| RunSlot(self))
    }
}

/// Held for the whole run; frees the guard on drop (also on panic).
pub(crate) struct RunSlot<'a>(&'a RunGuard);

impl Drop for RunSlot<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

// --------------------------------------------------------------- run env

/// Receives the copier's progress (current file, bytes, actions).
pub type ProgressSink<'a> = Box<dyn FnMut(Progress<'_>) + 'a>;

/// Stores a [`SettingUpdate`]; `Err(message)` when it could not be saved.
pub type SettingSink<'a> = Box<dyn FnMut(&SettingUpdate) -> Result<(), String> + 'a>;

/// Everything the app provides to a run.
pub struct RunEnv<'a> {
    /// Tauri's app_config_dir (local logs, stats).
    pub config_dir: PathBuf,
    /// Wall clock (UTC is fine; [`RunEnv::local_offset`] is applied).
    pub clock: &'a dyn Clock,
    /// The PC's UTC offset, for log names, `versions/` / `deleted/` stamps
    /// and stats dates (the caller resolves it; `time` cannot do it safely
    /// in a multi-threaded process).
    pub local_offset: UtcOffset,
    pub monotonic: &'a dyn MonotonicClock,
    /// Set to stop the run. [`run_all`] also stops starting further runs.
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<ProgressSink<'a>>,
    pub confirm: Box<dyn ConfirmHook + 'a>,
    /// Called with the setting changes as soon as they must be persisted
    /// (right after an identity is created, and after a completed run). The
    /// app applies and saves them and returns `Err` when that failed: after
    /// an identity was created the run then stops before copying.
    pub on_setting_update: SettingSink<'a>,
    /// PC name (`AppSettings::host_name`).
    pub host: String,
    /// `AppSettings::owner_id`.
    pub owner_id: Uuid,
    /// App-wide pause (tray). Applies to non-manual runs only.
    pub paused: Arc<AtomicBool>,
    pub guard: &'a RunGuard,
    pub app_version: String,
    /// Test seam: runs between the first `check_destination` and the lock.
    #[cfg(test)]
    pub(crate) before_lock: Option<Box<dyn FnMut() + 'a>>,
    /// Test seam: runs after the copier, before a rebuilt manifest is marked
    /// trusted.
    #[cfg(test)]
    pub(crate) before_trust: Option<Box<dyn FnMut() + 'a>>,
    /// Test seam: replaces `crypto::setup_encryption` (a low scrypt work
    /// factor keeps the tests fast).
    #[cfg(test)]
    pub(crate) setup_encryption: Option<SetupFn<'a>>,
}

#[cfg(test)]
pub(crate) type SetupFn<'a> =
    Box<dyn FnMut(&Path, &SecretString) -> Result<String, crate::crypto::IdentityError> + 'a>;

impl<'a> RunEnv<'a> {
    /// System clocks, UTC, no UI ([`DenyAll`]), not paused,
    /// the process-wide [`RunGuard`].
    pub fn new(config_dir: impl Into<PathBuf>, host: impl Into<String>, owner_id: Uuid) -> Self {
        Self {
            config_dir: config_dir.into(),
            clock: &SystemClock,
            local_offset: UtcOffset::UTC,
            monotonic: &StdMonotonicClock,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            confirm: Box::new(DenyAll),
            on_setting_update: Box::new(|_| Ok(())),
            host: host.into(),
            owner_id,
            paused: Arc::new(AtomicBool::new(false)),
            guard: RunGuard::process(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            #[cfg(test)]
            before_lock: None,
            #[cfg(test)]
            before_trust: None,
            #[cfg(test)]
            setup_encryption: None,
        }
    }

    pub(crate) fn now(&self) -> OffsetDateTime {
        self.clock.now().to_offset(self.local_offset)
    }
}

/// `clock` in the PC's offset (given to the lock and the copier so that
/// report times are local, like the log names).
pub(crate) struct LocalClock<'a> {
    pub clock: &'a dyn Clock,
    pub offset: UtcOffset,
}

impl Clock for LocalClock<'_> {
    fn now(&self) -> OffsetDateTime {
        self.clock.now().to_offset(self.offset)
    }
}

// --------------------------------------------------------- setting update

/// Changes to one setting, as data (see "Persisting setting changes").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingUpdate {
    pub setting_id: Uuid,
    /// The destination the run used. The patch applies only while the
    /// setting still points there.
    pub dest_root: PathBuf,
    pub project_name: String,
    /// New `backup_id` (identity created, or a new backup started).
    pub backup_id: Option<Uuid>,
    /// New project name ([`start_new_backup`] under another name).
    pub new_project_name: Option<String>,
    pub first_run_done: Option<bool>,
    /// Recipient to pin after encryption was set up (11.13).
    #[serde(default)]
    pub encryption_recipient: Option<String>,
}

/// Result of applying a [`SettingUpdate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyResult {
    Applied,
    /// The patch was empty or the values were already set.
    Unchanged,
    SettingNotFound,
    /// The setting's destination or project name changed meanwhile; nothing
    /// was applied.
    DestinationChanged,
}

impl SettingUpdate {
    pub(crate) fn for_setting(setting: &BackupSetting) -> Self {
        Self {
            setting_id: setting.id,
            dest_root: setting.dest_root.clone(),
            project_name: setting.project_name.clone(),
            backup_id: None,
            new_project_name: None,
            first_run_done: None,
            encryption_recipient: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.backup_id.is_none()
            && self.new_project_name.is_none()
            && self.first_run_done.is_none()
            && self.encryption_recipient.is_none()
    }

    /// Apply to `setting` (which must be the same setting).
    pub fn apply(&self, setting: &mut BackupSetting) -> ApplyResult {
        if setting.id != self.setting_id {
            return ApplyResult::SettingNotFound;
        }
        if setting.dest_root != self.dest_root || setting.project_name != self.project_name {
            return ApplyResult::DestinationChanged;
        }
        let before = setting.clone();
        if let Some(id) = self.backup_id {
            setting.backup_id = Some(id);
        }
        if let Some(name) = &self.new_project_name {
            setting.project_name = name.clone();
        }
        if let Some(done) = self.first_run_done {
            setting.first_run_done = done;
        }
        if let Some(r) = &self.encryption_recipient {
            setting.encryption_recipient = Some(r.clone());
        }
        if *setting == before {
            ApplyResult::Unchanged
        } else {
            ApplyResult::Applied
        }
    }

    /// Apply to the setting with the same id in `config`.
    pub fn apply_to_config(&self, config: &mut Config) -> ApplyResult {
        match config.backup_mut(self.setting_id) {
            Some(s) => self.apply(s),
            None => ApplyResult::SettingNotFound,
        }
    }
}

// ----------------------------------------------------------------- outcome

/// Why a run ended the way it did (beyond its status). `code()` is the
/// `reason` written to the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutcomeReason {
    Disabled,
    PreviousRunActive,
    Paused,
    FirstRunRequired,
    /// Encryption is on but not set up (no pinned recipient) on a run that
    /// cannot ask (non-manual).
    EncryptionNotSetUp,
    /// The managed folder's key does not match the pinned recipient, or its
    /// key files are missing: nothing is encrypted.
    EncryptionKeyMismatch,
    /// Setting up encryption failed (key files that the passphrase does not
    /// unlock, weak passphrase, I/O).
    EncryptionSetupFailed,
    DestinationUnreachable,
    LockBusy,
    InvalidProjectName,
    /// First run: the project folder holds another backup.
    NameTaken {
        suggested_name: String,
    },
    /// First run: the project folder holds other files.
    ForeignContent {
        suggested_name: String,
    },
    /// Restore-only until "Take over on this PC".
    OwnedByOtherPc {
        owner_host: String,
    },
    IdentityMissing,
    IdentityMismatch,
    IdentityCorrupt,
    /// The destination changed between the check and the lock (or while the
    /// identity was created).
    DestinationChanged,
    /// The target folder could not be scanned.
    SourceUnavailable,
    /// The target folder holds no Git repository (11.2): nothing is backed
    /// up and nothing is deleted.
    NoRepositories,
    ManifestUnreadable,
    ManifestRebuildFailed,
    CancelledByUser,
    TooManyDeletions,
    InsufficientSpace,
    /// The copier stopped the run (lock lost, destination gone, manifest not
    /// saved, ...).
    CopierFatal,
    /// [`clean_up_orphans`] is only for Overwrite mode. Silent refusal.
    NotOverwriteMode,
    /// [`clean_up_orphans`] before the first successful backup. Silent
    /// refusal.
    NotBackedUpYet,
    /// [`clean_up_orphans`] found nothing to move (logged, not counted).
    NothingToCleanUp,
    /// The app could not store the new `backup_id`; nothing was copied.
    SettingNotSaved,
}

impl OutcomeReason {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::PreviousRunActive => "previous_run_active",
            Self::Paused => "paused",
            Self::FirstRunRequired => "first_run_required",
            Self::EncryptionNotSetUp => "encryption_not_set_up",
            Self::EncryptionKeyMismatch => "encryption_key_mismatch",
            Self::EncryptionSetupFailed => "encryption_setup_failed",
            Self::DestinationUnreachable => "destination_unreachable",
            Self::LockBusy => "lock_busy",
            Self::InvalidProjectName => "invalid_project_name",
            Self::NameTaken { .. } => "name_taken",
            Self::ForeignContent { .. } => "foreign_content",
            Self::OwnedByOtherPc { .. } => "owned_by_other_pc",
            Self::IdentityMissing => "identity_missing",
            Self::IdentityMismatch => "identity_mismatch",
            Self::IdentityCorrupt => "identity_corrupt",
            Self::DestinationChanged => "destination_changed",
            Self::SourceUnavailable => "source_unavailable",
            Self::NoRepositories => "no_repositories",
            Self::ManifestUnreadable => "manifest_unreadable",
            Self::ManifestRebuildFailed => "manifest_rebuild_failed",
            Self::CancelledByUser => "cancelled_by_user",
            Self::TooManyDeletions => "too_many_deletions",
            Self::InsufficientSpace => "insufficient_space",
            Self::CopierFatal => "copier_fatal",
            Self::NotOverwriteMode => "not_overwrite_mode",
            Self::NotBackedUpYet => "not_backed_up_yet",
            Self::SettingNotSaved => "setting_not_saved",
            Self::NothingToCleanUp => "nothing_to_clean_up",
        }
    }

    /// Skips and refusals that are neither logged, counted nor notified
    /// (11.9).
    pub fn is_silent(&self) -> bool {
        matches!(
            self,
            Self::Disabled
                | Self::PreviousRunActive
                | Self::FirstRunRequired
                | Self::NotOverwriteMode
                | Self::NotBackedUpYet
        )
    }
}

/// The plan, in short (the full plan goes to [`ConfirmRequest::ReviewPlan`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub first_run: bool,
    pub counts: PlanCounts,
    pub bytes_to_write: u64,
    pub deletions: usize,
    pub deletion_holds: Vec<DeletionHold>,
    /// Repositories whose deletions were held (11.6).
    #[serde(default)]
    pub held_repos: Vec<RepoHold>,
    pub verdict: Verdict,
}

impl PlanSummary {
    pub(crate) fn of(plan: &Plan) -> Self {
        Self {
            first_run: plan.first_run,
            counts: plan.counts,
            bytes_to_write: plan.bytes_to_write,
            deletions: plan.deletion.count,
            deletion_holds: plan.deletion.holds.clone(),
            held_repos: plan.deletion.held_repos.clone(),
            verdict: plan.verdict.clone(),
        }
    }
}

/// The copier's report, in short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportSummary {
    pub status: RunStatus,
    pub counts: RunCounts,
    pub bytes_written: u64,
    pub cancelled: bool,
    pub refused: Option<Refusal>,
    pub fatal: Option<FatalError>,
    pub manifest_saved: bool,
    pub warnings: usize,
}

/// Things the dashboard / notifier should point out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AttentionFlags {
    /// Secret-looking files backed up for the first time (11.10).
    pub new_secrets: Vec<String>,
    pub destination_unreachable: bool,
    pub stopped_by_deletion_threshold: bool,
    pub insufficient_space: bool,
    /// The manifest was rebuilt (or still marked rebuilt): no deletions.
    pub manifest_rebuilt: bool,
    /// The destination changed between the check and the lock.
    pub destination_changed: bool,
    /// First-run name problem: the UI offers this name.
    pub suggested_name: Option<String>,
    /// The backup belongs to another PC (restore-only; take over).
    pub other_owner: Option<BackupIdentity>,
    /// Who holds the lock, when skipped `lock_busy`.
    pub lock_holder: Option<String>,
}

/// Result of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutcome {
    pub setting_id: Uuid,
    pub setting_name: String,
    pub run_id: String,
    pub trigger: Trigger,
    pub status: LogStatus,
    pub reason: Option<OutcomeReason>,
    pub detail: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub ended_at: OffsetDateTime,
    pub plan: Option<PlanSummary>,
    pub report: Option<ReportSummary>,
    pub attention: AttentionFlags,
    /// Setting changes of this run (already passed to
    /// [`RunEnv::on_setting_update`]); empty when there are none.
    pub setting_update: SettingUpdate,
    /// The local `.jsonl` log, when one was written.
    pub local_log: Option<PathBuf>,
    /// The destination `.jsonl` log, when one was written.
    pub dest_log: Option<PathBuf>,
    /// Problems writing logs / stats / pruning (they never fail a run).
    pub log_errors: Vec<String>,
}

impl RunOutcome {
    /// Whether the notifier should show this outcome at `level` (ch.5,
    /// 11.9). With `FailuresOnly`: partial failure, failed, stopped by the
    /// deletion threshold, skipped because the destination is unreachable or
    /// the passphrase is missing. With `All`: everything except silent skips
    /// (disabled, previous run active, first run required) and the user's own
    /// cancel (including a dismissed passphrase prompt). `All` is always a
    /// superset of `FailuresOnly`; silent outcomes are never notified.
    pub fn should_notify(&self, level: NotificationLevel) -> bool {
        if self.reason.as_ref().is_some_and(OutcomeReason::is_silent) {
            return false;
        }
        match level {
            NotificationLevel::None => false,
            NotificationLevel::All => self.notify_failure() || !self.is_user_cancel(),
            NotificationLevel::FailuresOnly => self.notify_failure(),
        }
    }

    /// The user stopped this run (cancel button, a prompt answered `Cancel`,
    /// or a dismissed passphrase prompt).
    pub fn is_user_cancel(&self) -> bool {
        self.status == LogStatus::Cancelled
            && matches!(self.reason, Some(OutcomeReason::CancelledByUser))
    }

    fn notify_failure(&self) -> bool {
        match self.status {
            LogStatus::PartialFailure | LogStatus::Failed => true,
            LogStatus::Cancelled => self.attention.stopped_by_deletion_threshold,
            LogStatus::Skipped => {
                matches!(self.reason, Some(OutcomeReason::DestinationUnreachable))
            }
            LogStatus::Success => false,
        }
    }
}
