//! The other entry points: [`run_all`], [`take_over_setting`],
//! [`forget_repository`],
//! [`start_new_backup`] and [`clean_up_orphans`].

use std::fs;
use std::io;
use std::sync::atomic::Ordering;

use super::run::{Run, totals_of};
use super::{
    ConfirmRequest, LocalClock, OutcomeReason, PlanSummary, RunEnv, RunOutcome, SettingUpdate,
};
use crate::config::{AppSettings, BackupSetting};
use crate::crypto::NoEncryptor;
use crate::dest::{self, BackupIdentity, DestCheck, DestError, LockError};
use crate::logger::LogStatus;
use crate::manifest::Manifest;
use crate::planner::{
    self, Action, DeletionCheck, DestInfo, ItemLevel, Mode, Op, Plan, PlanCounts, Trigger, Verdict,
};
use crate::scanner::EntryKind;
use crate::stats::RunKind;

/// Runs `settings` one after another in the given order (ch.5: overlapping
/// schedules run one by one). Disabled settings are left out. Stops starting
/// new runs once [`RunEnv::cancel`] is set; the outcomes of the runs that
/// were started are returned in order.
pub fn run_all(
    settings: &[BackupSetting],
    app: &AppSettings,
    trigger: Trigger,
    env: &mut RunEnv<'_>,
) -> Vec<RunOutcome> {
    let mut out = Vec::new();
    for s in settings.iter().filter(|s| s.enabled && !s.needs_review) {
        if env.cancel.load(Ordering::SeqCst) {
            break;
        }
        out.push(super::run_setting(s, app, trigger, env));
    }
    out
}

// ------------------------------------------------------------- take over

/// Why "Take over on this PC" did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TakeOverError {
    #[error("another run is active")]
    PreviousRunActive,
    #[error("the setting has never been backed up (no backup_id)")]
    NoBackupId,
    #[error("the backup cannot be taken over: {0}")]
    NotTakeable(String),
    #[error("cancelled")]
    Cancelled,
    #[error("the destination is locked: {0}")]
    LockBusy(String),
    #[error("the destination changed during the take-over: {0}")]
    DestinationChanged(String),
    #[error("{0}")]
    Destination(String),
}

/// "Take over on this PC" (11.3): for a backup owned by another PC, ask the
/// user, take the lock, check again and rewrite `owner_id` / `owner_host`.
/// Returns the new identity (also when the backup already belongs to this
/// PC). The setting itself is unchanged; its first run on this PC must still
/// be manual if `first_run_done` is false (11.15).
pub fn take_over_setting(
    setting: &BackupSetting,
    env: &mut RunEnv<'_>,
) -> Result<BackupIdentity, TakeOverError> {
    let guard = env.guard;
    let _slot = guard.try_enter().ok_or(TakeOverError::PreviousRunActive)?;
    let backup_id = setting.backup_id.ok_or(TakeOverError::NoBackupId)?;
    let owner_id = env.owner_id;
    let check = || {
        dest::check_destination(
            &setting.dest_root,
            &setting.project_name,
            Some(backup_id),
            owner_id,
        )
    };
    let identity = match check() {
        DestCheck::OwnedByOtherPc { identity } => identity,
        DestCheck::Ok { identity } => return Ok(identity),
        other => return Err(TakeOverError::NotTakeable(format!("{other:?}"))),
    };
    let answer = env.confirm.confirm(ConfirmRequest::TakeOver {
        setting,
        identity: &identity,
    });
    if answer.is_cancel() {
        return Err(TakeOverError::Cancelled);
    }
    let meta = dest::meta_dir(&setting.dest_root, &setting.project_name)
        .map_err(|e| TakeOverError::Destination(e.to_string()))?;
    let clock = LocalClock {
        clock: env.clock,
        offset: env.local_offset,
    };
    let lock = match dest::acquire_lock(&meta, &env.host, env.owner_id, &clock) {
        Ok(a) => a.guard,
        Err(e @ (LockError::Held(_) | LockError::Busy | LockError::Lost)) => {
            return Err(TakeOverError::LockBusy(e.to_string()));
        }
        Err(e) => return Err(TakeOverError::Destination(e.to_string())),
    };
    match check() {
        DestCheck::OwnedByOtherPc { identity: now } if now.backup_id == backup_id => {}
        DestCheck::Ok { identity } => return Ok(identity),
        other => return Err(TakeOverError::DestinationChanged(format!("{other:?}"))),
    }
    let result =
        dest::take_over(&meta, backup_id, env.owner_id, &env.host, &lock).map_err(|e| match e {
            DestError::BackupIdMismatch { .. } | DestError::IdentityNotFound => {
                TakeOverError::DestinationChanged(e.to_string())
            }
            e => TakeOverError::Destination(e.to_string()),
        });
    drop(lock);
    result
}

// --------------------------------------------------------- new backup

/// Why "Start as a new backup" did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NewBackupError {
    #[error("another run is active")]
    PreviousRunActive,
    #[error("invalid project name: {0}")]
    InvalidProjectName(String),
    /// The new project folder is not free; another name is suggested.
    #[error("the project name is taken (suggested: {suggested_name:?})")]
    NameTaken { suggested_name: Option<String> },
    /// In place is only possible when `backup.json` is missing; use a new
    /// project name.
    #[error("a new backup cannot be started in place: {0}")]
    NotInPlace(String),
    #[error("the destination cannot be reached: {0}")]
    Unreachable(String),
    #[error("cancelled")]
    Cancelled,
    #[error("the destination is locked: {0}")]
    LockBusy(String),
    #[error("the destination changed: {0}")]
    DestinationChanged(String),
}

/// "Start as a new backup" (11.3), the explicit way out of
/// `IdentityMissing` / `IdentityMismatch` / `Corrupt` (never done
/// automatically).
///
/// - `new_project_name = Some(name)` (different from the current one): a new
///   backup at `<dest_root>/<name>`, which must be free (`FirstRunFresh`).
/// - `None` (or the same name): in place, allowed only while `backup.json` is
///   missing (`IdentityMissing`). The project folder is reused under the lock;
///   its files are kept (the next run's planner moves any file it would
///   overwrite to `versions/`, and the old manifest, with another
///   `backup_id`, is rebuilt).
///
/// The user confirms through [`ConfirmRequest::StartNewBackup`]; the
/// destination is checked again after the answer. The patch is delivered only
/// as the return value ([`RunEnv::on_setting_update`] is not called): it sets
/// the new `backup_id`, the project name, and `first_run_done = false`, so
/// the next run must be manual and shows the preview. The app stores it
/// before starting that run; if it cannot, the new identity stays unused
/// (the next first run sees the folder as taken and proposes another name).
pub fn start_new_backup(
    setting: &BackupSetting,
    new_project_name: Option<&str>,
    env: &mut RunEnv<'_>,
) -> Result<SettingUpdate, NewBackupError> {
    let guard = env.guard;
    let _slot = guard.try_enter().ok_or(NewBackupError::PreviousRunActive)?;
    let name = new_project_name.unwrap_or(&setting.project_name);
    let in_place = name == setting.project_name;
    dest::validate_project_name(name)
        .map_err(|e| NewBackupError::InvalidProjectName(e.to_string()))?;
    let mut update = SettingUpdate::for_setting(setting);
    let now = env.now();

    if !in_place {
        match dest::check_destination(&setting.dest_root, name, None, env.owner_id) {
            DestCheck::FirstRunFresh => {}
            DestCheck::FirstRunNameTaken { suggested_name, .. }
            | DestCheck::FirstRunForeignContent { suggested_name } => {
                return Err(NewBackupError::NameTaken {
                    suggested_name: Some(suggested_name),
                });
            }
            DestCheck::DestRootMissing => {
                return Err(NewBackupError::Unreachable(
                    "destination folder not found".into(),
                ));
            }
            DestCheck::Unreachable { error } => return Err(NewBackupError::Unreachable(error)),
            DestCheck::InvalidProjectName { reason } => {
                return Err(NewBackupError::InvalidProjectName(reason));
            }
            _ => {
                return Err(NewBackupError::NameTaken {
                    suggested_name: dest::suggest_free_name(&setting.dest_root, name).ok(),
                });
            }
        }
        if env
            .confirm
            .confirm(ConfirmRequest::StartNewBackup {
                setting,
                project_name: name,
                in_place: false,
            })
            .is_cancel()
        {
            return Err(NewBackupError::Cancelled);
        }
        // Still free after the prompt? (`create_identity` checks once more
        // right before writing backup.json.)
        match dest::check_destination(&setting.dest_root, name, None, env.owner_id) {
            DestCheck::FirstRunFresh => {}
            other => return Err(NewBackupError::DestinationChanged(format!("{other:?}"))),
        }
        let identity =
            dest::create_identity(&setting.dest_root, name, &env.host, env.owner_id, now)
                .map_err(new_backup_dest_error)?;
        update.backup_id = Some(identity.backup_id);
        update.new_project_name = Some(name.to_string());
        update.first_run_done = Some(false);
        return Ok(update);
    }

    // In place: only while backup.json is missing.
    let check = |env: &RunEnv<'_>| {
        dest::check_destination(
            &setting.dest_root,
            &setting.project_name,
            setting.backup_id,
            env.owner_id,
        )
    };
    match check(env) {
        DestCheck::IdentityMissing => {}
        DestCheck::DestRootMissing => {
            return Err(NewBackupError::Unreachable(
                "destination folder not found".into(),
            ));
        }
        DestCheck::Unreachable { error } => return Err(NewBackupError::Unreachable(error)),
        other => return Err(NewBackupError::NotInPlace(format!("{other:?}"))),
    }
    if env
        .confirm
        .confirm(ConfirmRequest::StartNewBackup {
            setting,
            project_name: name,
            in_place: true,
        })
        .is_cancel()
    {
        return Err(NewBackupError::Cancelled);
    }
    // The lock lives in the management folder: create the project and
    // management folders (never `dest_root` itself).
    let project_dir = setting.project_dir();
    let meta = dest::meta_dir(&setting.dest_root, name)
        .map_err(|e| NewBackupError::InvalidProjectName(e.to_string()))?;
    for dir in [&project_dir, &meta] {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(NewBackupError::Unreachable(e.to_string())),
        }
    }
    let clock = LocalClock {
        clock: env.clock,
        offset: env.local_offset,
    };
    let lock = match dest::acquire_lock(&meta, &env.host, env.owner_id, &clock) {
        Ok(a) => a.guard,
        Err(e @ (LockError::Held(_) | LockError::Busy | LockError::Lost)) => {
            return Err(NewBackupError::LockBusy(e.to_string()));
        }
        Err(e) => return Err(NewBackupError::Unreachable(e.to_string())),
    };
    match check(env) {
        DestCheck::IdentityMissing => {}
        other => return Err(NewBackupError::DestinationChanged(format!("{other:?}"))),
    }
    let identity = dest::create_identity_in_place(
        &setting.dest_root,
        name,
        &env.host,
        env.owner_id,
        now,
        &lock,
    )
    .map_err(new_backup_dest_error)?;
    drop(lock);
    update.backup_id = Some(identity.backup_id);
    update.first_run_done = Some(false);
    Ok(update)
}

fn new_backup_dest_error(e: DestError) -> NewBackupError {
    match e {
        DestError::IdentityExists => {
            NewBackupError::DestinationChanged("backup.json appeared meanwhile".into())
        }
        DestError::InvalidProjectName { .. } => NewBackupError::InvalidProjectName(e.to_string()),
        DestError::ForeignContent | DestError::LockNotHeld => {
            NewBackupError::DestinationChanged(e.to_string())
        }
        e => NewBackupError::Unreachable(e.to_string()),
    }
}

// ------------------------------------------------------- orphan cleanup

/// Overwrite mode "Clean up files no longer in scope" (ch.4): plans with
/// [`planner::plan_orphan_cleanup`] under the lock, shows the list through
/// [`ConfirmRequest::OrphanCleanup`], and moves the confirmed files to
/// `deleted/` with the copier. Holds (source missing or empty, no ignored
/// files, no `.gitignore`, rebuilt manifest, scan warnings) give an empty
/// list: nothing is asked and nothing is moved. Always a manual run.
pub fn clean_up_orphans(
    setting: &BackupSetting,
    app: &AppSettings,
    env: &mut RunEnv<'_>,
) -> RunOutcome {
    let mut run = Run::new(setting, app, Trigger::Manual, Mode::Overwrite, env);
    if !setting.enabled || setting.needs_review {
        return run.skip(OutcomeReason::Disabled, None);
    }
    let guard = run.env.guard;
    let Some(_slot) = guard.try_enter() else {
        return run.skip(OutcomeReason::PreviousRunActive, None);
    };
    if setting.mode != Mode::Overwrite {
        return run.refuse(
            OutcomeReason::NotOverwriteMode,
            Some("in Sync mode files no longer in scope are moved aside by every run".into()),
        );
    }
    if !setting.first_run_done || setting.backup_id.is_none() {
        return run.refuse(OutcomeReason::NotBackedUpYet, None);
    }
    // Counted as a cleanup: it never changes the last backup result or
    // "last success" on the dashboard.
    run.stats_kind = RunKind::Cleanup;
    let mut prep = match run.prepare(false) {
        Ok(p) => p,
        Err(out) => return *out,
    };
    let cleanup = planner::plan_orphan_cleanup(
        &prep.scan,
        prep.manifest.as_ref(),
        &DestInfo {
            project_dir: &prep.project_dir,
            case_sensitive: prep.case_sensitive,
            free_space: prep.free_space,
        },
        setting.encryption,
        run.started_at,
    );
    let plan = orphan_plan(&run, &prep.scan, setting, cleanup.actions.clone(), &cleanup);
    run.plan = Some(PlanSummary::of(&plan));
    if let Some(l) = prep.logger.as_mut() {
        l.log_plan_items(&plan);
    }
    if plan.actions.is_empty() {
        // Nothing to clean up: no copier, not counted (the log says so).
        run.record_stats = false;
        return run.end_prepared(
            prep,
            LogStatus::Success,
            OutcomeReason::NothingToCleanUp,
            None,
        );
    }
    if run.cancelled()
        || run
            .env
            .confirm
            .confirm(ConfirmRequest::OrphanCleanup {
                setting,
                cleanup: &cleanup,
            })
            .is_cancel()
    {
        return run.end_prepared(
            prep,
            LogStatus::Cancelled,
            OutcomeReason::CancelledByUser,
            None,
        );
    }
    let mut manifest = prep
        .manifest
        .take()
        .unwrap_or_else(|| Manifest::new(prep.backup_id));
    let report = run.execute(&mut prep, &plan, &mut manifest, &NoEncryptor, None, false);
    let totals = report.manifest_saved.then(|| totals_of(&manifest));
    run.end_executed(prep, report, totals)
}

/// The cleanup as a plan the copier can execute: only `MoveToDeleted` /
/// `ForgetRecord`, keeping the ignored empty folders of the scan.
fn orphan_plan(
    run: &Run<'_, '_>,
    scan: &crate::scanner::ScanResult,
    setting: &BackupSetting,
    actions: Vec<Action>,
    cleanup: &planner::OrphanCleanup,
) -> Plan {
    let mut counts = PlanCounts::default();
    for a in &actions {
        match a.op {
            Op::MoveToDeleted { .. } => counts.delete += 1,
            Op::ForgetRecord => counts.forget += 1,
            _ => {}
        }
    }
    for i in &cleanup.items {
        match i.level {
            ItemLevel::Skip => counts.skip += 1,
            ItemLevel::Warn => counts.warn += 1,
            ItemLevel::Error => counts.error += 1,
        }
    }
    Plan {
        run_id: run.run_id.clone(),
        started_at: run.started_at,
        trigger: Trigger::Manual,
        mode: Mode::Overwrite,
        compare: setting.compare,
        first_run: false,
        deletion: DeletionCheck {
            holds: cleanup.holds.clone(),
            count: actions.len(),
            protected: cleanup.protected.clone(),
            held_repos: cleanup.held_repos.clone(),
            ..Default::default()
        },
        actions,
        items: cleanup.items.clone(),
        counts,
        bytes_to_write: 0,
        verdict: Verdict::Proceed,
        notes: Vec::new(),
        new_secrets: Vec::new(),
        version_generations: setting.version_generations.max(1),
        // A cleanup does not change the manifest's repository list.
        repos: Vec::new(),
        empty_dirs: scan
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::EmptyDir)
            .map(|e| e.path.clone())
            .collect(),
    }
}

// ------------------------------------------------- forget a repository

/// Why "Forget this repository" did not happen.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgetRepoError {
    #[error("another run is active")]
    PreviousRunActive,
    #[error("the setting has never been backed up (no backup_id)")]
    NoBackupId,
    #[error("the destination cannot be used now: {0}")]
    NotAvailable(String),
    #[error("the destination is locked: {0}")]
    LockBusy(String),
    #[error("the destination changed: {0}")]
    DestinationChanged(String),
    #[error("the manifest cannot be used: {0}")]
    Manifest(String),
    #[error("{0}")]
    Destination(String),
}

/// "Forget this repository" (11.6): removes `repo_path` from the manifest's
/// repository list, under the lock, so that a repository that vanished is
/// no longer held. Its backed-up files then follow the normal deletion
/// rules of the next run (Sync mode: moved aside to `deleted/`, subject to
/// the threshold). The app asks the user first. Returns whether the
/// repository was in the list.
pub fn forget_repository(
    setting: &BackupSetting,
    env: &mut RunEnv<'_>,
    repo_path: &str,
) -> Result<bool, ForgetRepoError> {
    let guard = env.guard;
    let _slot = guard
        .try_enter()
        .ok_or(ForgetRepoError::PreviousRunActive)?;
    let backup_id = setting.backup_id.ok_or(ForgetRepoError::NoBackupId)?;
    let owner_id = env.owner_id;
    let check = || {
        dest::check_destination(
            &setting.dest_root,
            &setting.project_name,
            Some(backup_id),
            owner_id,
        )
    };
    match check() {
        DestCheck::Ok { .. } => {}
        other => return Err(ForgetRepoError::NotAvailable(format!("{other:?}"))),
    }
    let meta = dest::meta_dir(&setting.dest_root, &setting.project_name)
        .map_err(|e| ForgetRepoError::Destination(e.to_string()))?;
    let clock = LocalClock {
        clock: env.clock,
        offset: env.local_offset,
    };
    let lock = match dest::acquire_lock(&meta, &env.host, env.owner_id, &clock) {
        Ok(a) => a.guard,
        Err(e @ (LockError::Held(_) | LockError::Busy | LockError::Lost)) => {
            return Err(ForgetRepoError::LockBusy(e.to_string()));
        }
        Err(e) => return Err(ForgetRepoError::Destination(e.to_string())),
    };
    match check() {
        DestCheck::Ok { identity } if identity.backup_id == backup_id => {}
        other => return Err(ForgetRepoError::DestinationChanged(format!("{other:?}"))),
    }
    let mut manifest = match Manifest::load(&meta, backup_id) {
        Ok(Some(m)) => m,
        Ok(None) => return Err(ForgetRepoError::Manifest("no manifest yet".into())),
        Err(e) => return Err(ForgetRepoError::Manifest(e.to_string())),
    };
    if !manifest.forget_repo(repo_path) {
        return Ok(false);
    }
    match lock.is_held() {
        Ok(true) => {}
        Ok(false) => {
            return Err(ForgetRepoError::LockBusy(
                "the lock is no longer held".into(),
            ));
        }
        Err(e) => return Err(ForgetRepoError::Destination(e.to_string())),
    }
    manifest
        .save_at(&meta, env.now())
        .map_err(|e| ForgetRepoError::Destination(e.to_string()))?;
    drop(lock);
    Ok(true)
}
