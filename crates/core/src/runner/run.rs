//! [`run_setting`] and the pieces shared with the other entry points.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

use super::{
    AttentionFlags, ConfirmRequest, Decision, LocalClock, OutcomeReason, PlanSummary,
    ReportSummary, ReviewReason, RunEnv, RunOutcome, SettingUpdate,
};
use crate::config::{AppSettings, BackupSetting};
use crate::copier::{self, ActionReport, CopyContext, Refusal, RunReport, RunStatus};
use crate::crypto::{self, AgeEncryptor, Encryptor, HashKey, NoEncryptor};
use crate::dest::{self, DestCheck, DestError, LockError, LockGuard};
use crate::fsinfo;
use crate::logger::{self, ErrorInfo, LogStatus, LogTargets, RunEnd, RunLogger, RunMeta};
use crate::manifest::{self, Manifest, ManifestError};
use crate::planner::{
    self, DestInfo, EncryptionPolicy, Mode, Plan, RunContext, SafetyReason, Trigger, Verdict,
};
use crate::scanner::{self, ScanResult};
use crate::stats::{RunKind, RunRecord, StatsStore, Totals};

/// `daily.jsonl` is rewritten by one run at a time (also across guards).
static STATS_LOCK: Mutex<()> = Mutex::new(());

/// Runs one backup setting end to end. See the module docs for the sequence
/// and the decision table. Never panics on I/O problems; every path releases
/// the lock and the run slot.
pub fn run_setting(
    setting: &BackupSetting,
    app: &AppSettings,
    trigger: Trigger,
    env: &mut RunEnv<'_>,
) -> RunOutcome {
    let mut run = Run::new(setting, app, trigger, setting.mode, env);

    // 1. Pre-checks: nothing at the destination is touched.
    if !setting.enabled || setting.needs_review {
        return run.skip(OutcomeReason::Disabled, None);
    }
    let guard = run.env.guard;
    let Some(_slot) = guard.try_enter() else {
        return run.skip(OutcomeReason::PreviousRunActive, None);
    };
    let manual = trigger == Trigger::Manual;
    if !manual && run.env.paused.load(Ordering::SeqCst) {
        return run.skip(OutcomeReason::Paused, None);
    }
    if !manual && (!setting.first_run_done || setting.backup_id.is_none()) {
        return run.skip(OutcomeReason::FirstRunRequired, None);
    }
    // 2. - 4. Destination, lock, manifest, scan.
    let mut prep = match run.prepare(true) {
        Ok(p) => p,
        Err(out) => return *out,
    };
    if run.cancelled() {
        return run.end_prepared(
            prep,
            LogStatus::Cancelled,
            OutcomeReason::CancelledByUser,
            None,
        );
    }

    // 4b. Encryption (under the lock) and the local hash key.
    let (encryptor, hash_key) = match run.encryption(&mut prep) {
        Ok(e) => e,
        Err((status, reason, detail)) => return run.end_prepared(prep, status, reason, detail),
    };

    // 5. Plan.
    let mut options = setting.plan_options(app);
    options.hash_key = hash_key.clone();
    let plan = planner::plan(
        &prep.scan,
        prep.manifest.as_ref(),
        &DestInfo {
            project_dir: &prep.project_dir,
            case_sensitive: prep.case_sensitive,
            free_space: prep.free_space,
        },
        &options,
        &RunContext {
            trigger,
            run_id: run.run_id.clone(),
            started_at: run.started_at,
        },
    );
    run.plan = Some(PlanSummary::of(&plan));
    run.attention.new_secrets = plan.new_secrets.clone();

    let mut reasons = Vec::new();
    if manual {
        if !setting.first_run_done {
            reasons.push(ReviewReason::FirstRun);
        }
        if matches!(plan.verdict, Verdict::NeedsConfirmation { .. }) {
            reasons.push(ReviewReason::TooManyDeletions);
        }
        if !plan.new_secrets.is_empty() {
            reasons.push(ReviewReason::NewSecrets);
        }
        if plan.mode == Mode::Sync && plan.deletions().next().is_some() {
            reasons.push(ReviewReason::SyncDeletions);
        }
    }
    let mut confirmed = false;
    // An aborted plan (not enough space) is refused by the copier; no point asking.
    if !reasons.is_empty() && !matches!(plan.verdict, Verdict::Abort { .. }) {
        if run.cancelled() {
            return run.end_prepared(
                prep,
                LogStatus::Cancelled,
                OutcomeReason::CancelledByUser,
                None,
            );
        }
        let answer = run.env.confirm.confirm(ConfirmRequest::ReviewPlan {
            setting,
            plan: &plan,
            reasons: &reasons,
        });
        if answer.is_cancel() {
            return run.end_prepared(
                prep,
                LogStatus::Cancelled,
                OutcomeReason::CancelledByUser,
                None,
            );
        }
        confirmed = true;
    }

    // 6. Copier.
    if let Some(l) = prep.logger.as_mut() {
        l.log_plan_items(&plan);
    }
    let mut manifest = prep
        .manifest
        .take()
        .unwrap_or_else(|| Manifest::new(prep.backup_id));
    // The repositories of this run (11.4); saved with the manifest.
    if !plan.repos.is_empty() {
        manifest.set_repos(plan.repos.clone());
    }
    let report = run.execute(
        &mut prep,
        &plan,
        &mut manifest,
        &*encryptor,
        hash_key.as_ref(),
        confirmed,
    );

    // 7. After a completed run.
    let completed = matches!(
        report.status,
        RunStatus::Success | RunStatus::PartialFailure
    );
    if completed {
        #[cfg(test)]
        if let Some(hook) = run.env.before_trust.as_mut() {
            hook();
        }
        if manifest.is_rebuilt() {
            manifest.mark_trusted();
            let saved = match prep.lock.is_held() {
                Ok(true) => manifest
                    .save_at(&prep.meta, run.env.now())
                    .map_err(|e| e.to_string()),
                Ok(false) => Err("the lock is no longer held".to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = saved
                && let Some(l) = prep.logger.as_mut()
            {
                l.log_warning("manifest_trust_not_saved", Some(e));
            }
        }
        if !setting.first_run_done {
            run.update.first_run_done = Some(true);
        }
        if setting.backup_id != Some(prep.backup_id) {
            run.update.backup_id = Some(prep.backup_id);
        }
        if !run.update.is_empty() {
            let update = run.update.clone();
            if let Err(e) = (run.env.on_setting_update)(&update) {
                // The backup itself is done and the patch is also in the
                // outcome; recorded, not fatal at this point.
                if let Some(l) = prep.logger.as_mut() {
                    l.log_warning("setting_not_saved", Some(e.clone()));
                }
                run.log_errors.push(format!("setting not saved: {e}"));
            }
        }
    }
    let totals = report.manifest_saved.then(|| totals_of(&manifest));
    // 8. Log, stats, retention; the lock is released when `prep` drops.
    run.end_executed(prep, report, totals)
}

/// Files and bytes recorded in a manifest (the dashboard totals).
pub(crate) fn totals_of(m: &Manifest) -> Totals {
    Totals {
        files: m.len() as u64,
        bytes: m.iter().map(|e| e.size).fold(0u64, u64::saturating_add),
    }
}

// ------------------------------------------------------------------ run

/// Everything prepared under the lock, ready to plan.
pub(crate) struct Prepared {
    pub project_dir: PathBuf,
    pub meta: PathBuf,
    pub backup_id: Uuid,
    pub lock: LockGuard,
    pub logger: Option<RunLogger>,
    pub case_sensitive: bool,
    pub free_space: Option<u64>,
    pub manifest: Option<Manifest>,
    pub scan: ScanResult,
}

/// State of one run while it goes through the sequence.
pub(crate) struct Run<'r, 'e> {
    pub setting: &'r BackupSetting,
    pub app: &'r AppSettings,
    pub trigger: Trigger,
    /// Mode written to the log (`clean_up_orphans` logs Overwrite).
    pub mode: Mode,
    pub env: &'r mut RunEnv<'e>,
    pub run_id: String,
    pub started_at: OffsetDateTime,
    pub update: SettingUpdate,
    pub attention: AttentionFlags,
    pub plan: Option<PlanSummary>,
    pub report: Option<ReportSummary>,
    pub log_errors: Vec<String>,
    /// How the run is counted in `daily.jsonl`.
    pub stats_kind: RunKind,
    /// `false`: the run is logged but not counted (a cleanup with nothing to do).
    pub record_stats: bool,
}

/// Where the end of a run is logged.
enum LogTo {
    /// Silent skips.
    Nowhere,
    /// Before the identity was verified under the lock: local only.
    Local,
    /// The run's logger (local + destination).
    Logger(Box<Option<RunLogger>>),
}

impl<'r, 'e> Run<'r, 'e> {
    pub fn new(
        setting: &'r BackupSetting,
        app: &'r AppSettings,
        trigger: Trigger,
        mode: Mode,
        env: &'r mut RunEnv<'e>,
    ) -> Self {
        let started_at = env.now();
        Self {
            setting,
            app,
            trigger,
            mode,
            run_id: Uuid::new_v4().simple().to_string(),
            started_at,
            update: SettingUpdate::for_setting(setting),
            attention: AttentionFlags::default(),
            plan: None,
            report: None,
            log_errors: Vec::new(),
            stats_kind: RunKind::Backup,
            record_stats: true,
            env,
        }
    }

    fn local_dir(&self) -> PathBuf {
        logger::local_log_dir(&self.env.config_dir, &self.setting.id.to_string())
    }

    fn run_meta(&self) -> RunMeta {
        RunMeta {
            run_id: self.run_id.clone(),
            setting_id: self.setting.id.to_string(),
            setting_name: self.setting.name.clone(),
            mode: self.mode,
            trigger: self.trigger,
            host: self.env.host.clone(),
            target_folder: self.setting.target_folder.display().to_string(),
            destination: self.setting.project_dir().display().to_string(),
            started_at: self.started_at,
            app_version: self.env.app_version.clone(),
            language: self.app.language,
        }
    }

    fn local_clock(&self) -> LocalClock<'e> {
        LocalClock {
            clock: self.env.clock,
            offset: self.env.local_offset,
        }
    }

    /// Whether the caller asked to stop (the flag is never reset here).
    pub fn cancelled(&self) -> bool {
        self.env.cancel.load(Ordering::SeqCst)
    }

    // -------------------------------------------------------- endings

    /// A refusal that is neither logged nor counted (UI misuse).
    pub fn refuse(&mut self, reason: OutcomeReason, detail: Option<String>) -> RunOutcome {
        self.finish(
            LogStatus::Failed,
            Some(reason),
            detail,
            LogTo::Nowhere,
            None,
            None,
            None,
        )
    }

    /// A skipped run (11.9). Silent reasons are neither logged nor counted.
    pub fn skip(&mut self, reason: OutcomeReason, detail: Option<String>) -> RunOutcome {
        let log = if reason.is_silent() {
            LogTo::Nowhere
        } else {
            LogTo::Local
        };
        self.finish(
            LogStatus::Skipped,
            Some(reason),
            detail,
            log,
            None,
            None,
            None,
        )
    }

    /// A run that ended before the identity was verified under the lock:
    /// local log and stats only.
    pub fn end_local(
        &mut self,
        status: LogStatus,
        reason: OutcomeReason,
        detail: Option<String>,
    ) -> RunOutcome {
        self.finish(status, Some(reason), detail, LogTo::Local, None, None, None)
    }

    /// A run that ended under the lock before the copier ran.
    pub fn end_prepared(
        &mut self,
        prep: Prepared,
        status: LogStatus,
        reason: OutcomeReason,
        detail: Option<String>,
    ) -> RunOutcome {
        let Prepared {
            logger, meta, lock, ..
        } = prep;
        let out = self.finish(
            status,
            Some(reason),
            detail,
            LogTo::Logger(Box::new(logger)),
            None,
            None,
            Some(&meta),
        );
        drop(lock);
        out
    }

    /// A run the copier executed.
    pub fn end_executed(
        &mut self,
        prep: Prepared,
        report: RunReport,
        totals: Option<Totals>,
    ) -> RunOutcome {
        let reason = match (&report.refused, &report.fatal) {
            (
                Some(
                    Refusal::Abort {
                        reason: SafetyReason::TooManyDeletions { .. },
                    }
                    | Refusal::NotConfirmed {
                        reason: SafetyReason::TooManyDeletions { .. },
                    },
                ),
                _,
            ) => {
                self.attention.stopped_by_deletion_threshold = true;
                Some(OutcomeReason::TooManyDeletions)
            }
            (Some(_), _) => {
                self.attention.insufficient_space = true;
                Some(OutcomeReason::InsufficientSpace)
            }
            (None, Some(_)) => Some(OutcomeReason::CopierFatal),
            (None, None) if report.cancelled => Some(OutcomeReason::CancelledByUser),
            (None, None) => None,
        };
        let detail = report.fatal.as_ref().map(ToString::to_string);
        self.report = Some(ReportSummary {
            status: report.status,
            counts: report.counts,
            bytes_written: report.bytes_written,
            cancelled: report.cancelled,
            refused: report.refused.clone(),
            fatal: report.fatal.clone(),
            manifest_saved: report.manifest_saved,
            warnings: report.warnings.len(),
        });
        let Prepared {
            logger, meta, lock, ..
        } = prep;
        let out = self.finish(
            report.status.into(),
            reason,
            detail,
            LogTo::Logger(Box::new(logger)),
            Some(&report),
            totals,
            Some(&meta),
        );
        drop(lock);
        out
    }

    /// `run_end` line of a run that did not reach the copier.
    fn end_line(
        &self,
        status: LogStatus,
        reason: Option<&OutcomeReason>,
        detail: Option<String>,
        ended_at: OffsetDateTime,
    ) -> RunEnd {
        let duration = (ended_at - self.started_at).max(TimeDuration::ZERO);
        let fatal = (status == LogStatus::Failed).then(|| ErrorInfo {
            kind: reason.map_or("failed", OutcomeReason::code).to_string(),
            message: detail
                .clone()
                .unwrap_or_else(|| reason.map_or("failed", OutcomeReason::code).to_string()),
        });
        RunEnd {
            status,
            reason: reason.map(|r| r.code().to_string()),
            detail,
            counts: Default::default(),
            bytes_written: 0,
            duration_ms: u64::try_from(duration.whole_milliseconds()).unwrap_or(0),
            cancelled: status == LogStatus::Cancelled,
            fatal,
            refused: None,
            ended_at,
            secret_files: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        status: LogStatus,
        reason: Option<OutcomeReason>,
        detail: Option<String>,
        log: LogTo,
        report: Option<&RunReport>,
        totals: Option<Totals>,
        meta_dir: Option<&Path>,
    ) -> RunOutcome {
        let ended_at = self.env.now();
        let silent = matches!(log, LogTo::Nowhere);
        let mut local_log = None;
        let mut dest_log = None;

        // Log.
        let logger = match log {
            LogTo::Nowhere => None,
            LogTo::Local => {
                let targets = LogTargets {
                    local_dir: self.local_dir(),
                    dest_dir: None,
                };
                match RunLogger::begin(&self.run_meta(), &targets) {
                    Ok(l) => Some(l),
                    Err(e) => {
                        self.log_errors.push(format!("local log: {e}"));
                        None
                    }
                }
            }
            LogTo::Logger(l) => *l,
        };
        if let Some(l) = logger {
            let outcome = match report {
                Some(r) => l.finish(r),
                None => l.close(self.end_line(status, reason.as_ref(), detail.clone(), ended_at)),
            };
            local_log = Some(outcome.local.jsonl.clone());
            dest_log = outcome.dest.as_ref().map(|p| p.jsonl.clone());
            if let Some(e) = outcome.local_error {
                self.log_errors.push(format!("local log: {e}"));
            }
            if let Some(e) = outcome.dest_error {
                self.log_errors.push(format!("destination log: {e}"));
            }
        }

        if !silent && self.record_stats {
            // Stats.
            let mut rec = match report {
                Some(r) => RunRecord::from_report(&self.setting.id.to_string(), r, totals),
                None => RunRecord {
                    setting_id: self.setting.id.to_string(),
                    started_at: self.started_at,
                    ended_at,
                    status,
                    reason: None,
                    stop_reason: None,
                    counts: Default::default(),
                    totals,
                    kind: RunKind::Backup,
                },
            };
            rec.kind = self.stats_kind;
            rec.started_at = self.started_at;
            rec.ended_at = ended_at.max(self.started_at);
            if status != LogStatus::Success {
                rec.reason = reason.as_ref().map(|r| r.code().to_string());
            }
            {
                let _g = STATS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(e) = StatsStore::new(&self.env.config_dir).record_run(&rec) {
                    self.log_errors.push(format!("stats: {e}"));
                }
            }

            // Retention (local, and this PC's destination logs while the lock is ours).
            let days = self.app.log_retention_days;
            if let Err(e) = logger::prune_local_logs(&self.local_dir(), ended_at, days) {
                self.log_errors.push(format!("pruning local logs: {e}"));
            }
            if let Some(meta) = meta_dir
                && let Err(e) = logger::prune_dest_logs(
                    &logger::dest_log_dir(meta),
                    &self.env.host,
                    ended_at,
                    days,
                )
            {
                self.log_errors
                    .push(format!("pruning destination logs: {e}"));
            }
        }

        if reason == Some(OutcomeReason::DestinationUnreachable) {
            self.attention.destination_unreachable = true;
        }
        RunOutcome {
            setting_id: self.setting.id,
            setting_name: self.setting.name.clone(),
            run_id: self.run_id.clone(),
            trigger: self.trigger,
            status,
            reason,
            detail,
            started_at: self.started_at,
            ended_at,
            plan: self.plan.take(),
            report: self.report.take(),
            attention: std::mem::take(&mut self.attention),
            setting_update: self.update.clone(),
            local_log,
            dest_log,
            log_errors: std::mem::take(&mut self.log_errors),
        }
    }

    /// Outcome of a `check_destination` result that does not allow the run.
    pub fn check_outcome(&mut self, check: DestCheck) -> RunOutcome {
        let failed = LogStatus::Failed;
        match check {
            DestCheck::DestRootMissing => self.skip(
                OutcomeReason::DestinationUnreachable,
                Some(format!(
                    "destination folder not found: {}",
                    self.setting.dest_root.display()
                )),
            ),
            DestCheck::Unreachable { error } => {
                self.skip(OutcomeReason::DestinationUnreachable, Some(error))
            }
            DestCheck::InvalidProjectName { reason } => {
                self.end_local(failed, OutcomeReason::InvalidProjectName, Some(reason))
            }
            DestCheck::FirstRunNameTaken {
                existing_id,
                suggested_name,
            } => {
                self.attention.suggested_name = Some(suggested_name.clone());
                self.end_local(
                    failed,
                    OutcomeReason::NameTaken { suggested_name },
                    Some(format!(
                        "the project folder holds another backup ({existing_id})"
                    )),
                )
            }
            DestCheck::FirstRunForeignContent { suggested_name } => {
                self.attention.suggested_name = Some(suggested_name.clone());
                self.end_local(
                    failed,
                    OutcomeReason::ForeignContent { suggested_name },
                    Some("the project folder holds files that are not a backup".into()),
                )
            }
            DestCheck::OwnedByOtherPc { identity } => {
                let owner_host = identity.owner_host.clone();
                self.attention.other_owner = Some(identity);
                self.end_local(
                    failed,
                    OutcomeReason::OwnedByOtherPc {
                        owner_host: owner_host.clone(),
                    },
                    Some(format!("the backup belongs to {owner_host}")),
                )
            }
            DestCheck::IdentityMissing => self.end_local(
                failed,
                OutcomeReason::IdentityMissing,
                Some("backup.json is missing at the destination".into()),
            ),
            DestCheck::IdentityMismatch { found } => self.end_local(
                failed,
                OutcomeReason::IdentityMismatch,
                Some(format!(
                    "backup.json belongs to another backup ({})",
                    found.backup_id
                )),
            ),
            DestCheck::Corrupt { error } => {
                self.end_local(failed, OutcomeReason::IdentityCorrupt, Some(error))
            }
            DestCheck::FirstRunFresh | DestCheck::Ok { .. } => {
                self.attention.destination_changed = true;
                self.end_local(
                    failed,
                    OutcomeReason::DestinationChanged,
                    Some("the destination changed during the checks".into()),
                )
            }
        }
    }

    // ------------------------------------------------------- prepare

    /// Steps 2 – 4: destination check (creating the identity on a confirmed
    /// first run when `allow_create`), lock, re-check, logger, hygiene,
    /// facts, manifest, scan.
    pub fn prepare(&mut self, allow_create: bool) -> Result<Prepared, Box<RunOutcome>> {
        let s = self.setting;
        let check = dest::check_destination(
            &s.dest_root,
            &s.project_name,
            s.backup_id,
            self.env.owner_id,
        );
        let backup_id = match check {
            DestCheck::Ok { identity } => identity.backup_id,
            DestCheck::FirstRunFresh if allow_create && self.trigger == Trigger::Manual => {
                self.create_identity()?
            }
            DestCheck::FirstRunFresh if self.trigger != Trigger::Manual => {
                return Err(Box::new(self.skip(OutcomeReason::FirstRunRequired, None)));
            }
            other => return Err(Box::new(self.check_outcome(other))),
        };
        let project_dir = s.project_dir();
        let meta = match dest::meta_dir(&s.dest_root, &s.project_name) {
            Ok(m) => m,
            Err(e) => {
                return Err(Box::new(self.end_local(
                    LogStatus::Failed,
                    OutcomeReason::InvalidProjectName,
                    Some(e.to_string()),
                )));
            }
        };

        #[cfg(test)]
        if let Some(hook) = self.env.before_lock.as_mut() {
            hook();
        }

        // 3. Lock, then check again under it (11.3).
        let clock = self.local_clock();
        let lock = match dest::acquire_lock(&meta, &self.env.host, self.env.owner_id, &clock) {
            Ok(a) => a.guard,
            Err(LockError::Held(info)) => {
                let holder = format!("{} (pid {})", info.host, info.pid);
                self.attention.lock_holder = Some(holder.clone());
                return Err(Box::new(self.skip(
                    OutcomeReason::LockBusy,
                    Some(format!("locked by {holder}")),
                )));
            }
            Err(e @ (LockError::Busy | LockError::Lost)) => {
                return Err(Box::new(
                    self.skip(OutcomeReason::LockBusy, Some(e.to_string())),
                ));
            }
            Err(e) => {
                return Err(Box::new(
                    self.skip(OutcomeReason::DestinationUnreachable, Some(e.to_string())),
                ));
            }
        };
        match dest::check_destination(
            &s.dest_root,
            &s.project_name,
            Some(backup_id),
            self.env.owner_id,
        ) {
            DestCheck::Ok { identity } if identity.backup_id == backup_id => {}
            other => {
                self.attention.destination_changed = true;
                let out = self.check_outcome(other);
                drop(lock);
                return Err(Box::new(out));
            }
        }

        // The identity is verified: from here on the log also goes to the destination.
        let logger = match RunLogger::begin(
            &self.run_meta(),
            &LogTargets {
                local_dir: self.local_dir(),
                dest_dir: Some(logger::dest_log_dir(&meta)),
            },
        ) {
            Ok(l) => Some(l),
            Err(e) => {
                self.log_errors.push(format!("local log: {e}"));
                None
            }
        };
        let mut prep = Prepared {
            project_dir,
            meta,
            backup_id,
            lock,
            logger,
            case_sensitive: false,
            free_space: None,
            manifest: None,
            scan: empty_scan(&s.target_folder),
        };
        if let Err(e) = dest::cleanup_temp_files(&prep.meta) {
            prep.warn("cleanup_failed", Some(e.to_string()));
        }
        prep.case_sensitive = match dest::probe_case_sensitive(&prep.meta) {
            Ok(c) => c,
            Err(e) => {
                // Unknown: assume case-insensitive (more collisions, never fewer).
                prep.warn("case_probe_failed", Some(e.to_string()));
                false
            }
        };
        prep.free_space = fsinfo::free_space(&prep.project_dir);

        // 4. Manifest.
        let loaded = Manifest::load(&prep.meta, backup_id);
        let manifest = match loaded {
            Ok(Some(m)) => {
                if m.is_rebuilt() {
                    self.attention.manifest_rebuilt = true;
                }
                Some(m)
            }
            Ok(None) if !s.first_run_done => None,
            Ok(None) => Some(self.rebuild(&mut prep, None)?),
            Err(ManifestError::Io(e)) => {
                let detail = Some(format!("manifest.json could not be read: {e}"));
                return Err(Box::new(self.end_prepared(
                    prep,
                    LogStatus::Failed,
                    OutcomeReason::ManifestUnreadable,
                    detail,
                )));
            }
            Err(e) => Some(self.rebuild(&mut prep, Some(e.to_string()))?),
        };
        prep.manifest = manifest;

        // Scan.
        let scanned = scanner::scan(&s.target_folder, &s.scan_options());
        let scan = match scanned {
            Ok(r) => r,
            Err(e) => {
                let detail = Some(e.to_string());
                return Err(Box::new(self.end_prepared(
                    prep,
                    LogStatus::Failed,
                    OutcomeReason::SourceUnavailable,
                    detail,
                )));
            }
        };
        if scan.repos.is_empty() {
            // Nothing to back up, and nothing may be deleted (11.6): a
            // failure, not a silent success.
            let detail = Some(format!(
                "no Git repositories found in {}",
                s.target_folder.display()
            ));
            return Err(Box::new(self.end_prepared(
                prep,
                LogStatus::Failed,
                OutcomeReason::NoRepositories,
                detail,
            )));
        }
        prep.scan = scan;
        Ok(prep)
    }

    /// FirstRunFresh on a manual run: ask, create `backup.json`, and report
    /// the new `backup_id` at once (see "When `backup_id` is stored").
    fn create_identity(&mut self) -> Result<Uuid, Box<RunOutcome>> {
        let s = self.setting;
        let project_dir = s.project_dir();
        let answer = self.env.confirm.confirm(ConfirmRequest::CreateBackup {
            setting: s,
            project_dir: &project_dir,
        });
        if answer.is_cancel() || self.cancelled() {
            return Err(Box::new(self.end_local(
                LogStatus::Cancelled,
                OutcomeReason::CancelledByUser,
                None,
            )));
        }
        // The prompt may have been open for a long time: check again, and
        // create the identity only if the project folder is still free.
        match dest::check_destination(&s.dest_root, &s.project_name, None, self.env.owner_id) {
            DestCheck::FirstRunFresh => {}
            other => {
                self.attention.destination_changed = true;
                return Err(Box::new(self.check_outcome(other)));
            }
        }
        let now = self.env.now();
        match dest::create_identity(
            &s.dest_root,
            &s.project_name,
            &self.env.host,
            self.env.owner_id,
            now,
        ) {
            Ok(identity) => {
                self.update.backup_id = Some(identity.backup_id);
                let update = self.update.clone();
                match (self.env.on_setting_update)(&update) {
                    Ok(()) => Ok(identity.backup_id),
                    // Without the backup_id in the setting, copying would fill
                    // a backup the setting cannot recognize: stop here.
                    Err(e) => Err(Box::new(self.end_local(
                        LogStatus::Failed,
                        OutcomeReason::SettingNotSaved,
                        Some(e),
                    ))),
                }
            }
            Err(DestError::ForeignContent) => {
                self.attention.destination_changed = true;
                let suggested_name =
                    dest::suggest_free_name(&s.dest_root, &s.project_name).unwrap_or_default();
                self.attention.suggested_name = Some(suggested_name.clone());
                Err(Box::new(self.end_local(
                    LogStatus::Failed,
                    OutcomeReason::ForeignContent { suggested_name },
                    Some("other files appeared in the project folder".into()),
                )))
            }
            Err(DestError::IdentityExists) => {
                self.attention.destination_changed = true;
                Err(Box::new(self.end_local(
                    LogStatus::Failed,
                    OutcomeReason::DestinationChanged,
                    Some("backup.json appeared while the backup was being created".into()),
                )))
            }
            Err(e @ DestError::InvalidProjectName { .. }) => Err(Box::new(self.end_local(
                LogStatus::Failed,
                OutcomeReason::InvalidProjectName,
                Some(e.to_string()),
            ))),
            Err(e) => Err(Box::new(
                self.skip(OutcomeReason::DestinationUnreachable, Some(e.to_string())),
            )),
        }
    }

    /// Rebuild the manifest from the destination (11.4); the planner then
    /// deletes nothing (`DeletionHold::ManifestRebuilt`).
    fn rebuild(
        &mut self,
        prep: &mut Prepared,
        corrupt: Option<String>,
    ) -> Result<Manifest, Box<RunOutcome>> {
        if let Some(e) = corrupt {
            prep.warn("manifest_corrupt", Some(e));
        }
        match manifest::rebuild_from_dest(&prep.project_dir, prep.backup_id, &self.run_id) {
            Ok(r) => {
                self.attention.manifest_rebuilt = true;
                prep.warn(
                    "manifest_rebuilt",
                    Some(format!("{} files", r.manifest.len())),
                );
                for w in &r.warnings {
                    prep.warn("rebuild_warning", Some(format!("{w:?}")));
                }
                Ok(r.manifest)
            }
            Err(e) => {
                // `prep` is borrowed; end with a fresh copy of what `end_prepared` needs.
                let detail = Some(e.to_string());
                let logger = prep.logger.take();
                let out = self.finish(
                    LogStatus::Failed,
                    Some(OutcomeReason::ManifestRebuildFailed),
                    detail,
                    LogTo::Logger(Box::new(logger)),
                    None,
                    None,
                    Some(&prep.meta),
                );
                Err(Box::new(out))
            }
        }
    }

    // ---------------------------------------------------- encryption

    /// Step 4b. For an encrypting setting: the pinned recipient (set up on a
    /// confirmed manual run when there is none), the encryptor checked
    /// against the managed folder, and the local hash key. Backups never
    /// need the passphrase; only the setup does. `Err`: how the run ends.
    #[allow(clippy::type_complexity)]
    fn encryption(
        &mut self,
        prep: &mut Prepared,
    ) -> Result<(Box<dyn Encryptor>, Option<HashKey>), (LogStatus, OutcomeReason, Option<String>)>
    {
        let s = self.setting;
        if s.encryption == EncryptionPolicy::Off {
            return Ok((Box::new(NoEncryptor), None));
        }
        let pinned = match &s.encryption_recipient {
            Some(p) => p.clone(),
            None if self.trigger != Trigger::Manual => {
                return Err((
                    LogStatus::Failed,
                    OutcomeReason::EncryptionNotSetUp,
                    Some("encryption is on but not set up; run this backup manually once".into()),
                ));
            }
            None => self.set_up_encryption(prep)?,
        };
        let encryptor = match AgeEncryptor::for_backup(&prep.meta, &pinned) {
            Ok(e) => e,
            Err(e) => {
                return Err((
                    LogStatus::Failed,
                    OutcomeReason::EncryptionKeyMismatch,
                    Some(e.to_string()),
                ));
            }
        };
        let hash_key = match crypto::load_or_create_hash_key(&self.env.config_dir, s.id) {
            Ok(k) => Some(k),
            Err(e) => {
                // Without the key, encrypted files get no hash and are copied
                // again whenever a hash check would be needed (11.5).
                prep.warn("hash_key_unavailable", Some(e.to_string()));
                None
            }
        };
        Ok((Box::new(encryptor), hash_key))
    }

    /// Manual run, encryption on, nothing pinned: ask for the passphrase,
    /// create (or adopt) the backup's identity under the lock and pin it.
    fn set_up_encryption(
        &mut self,
        prep: &mut Prepared,
    ) -> Result<String, (LogStatus, OutcomeReason, Option<String>)> {
        let s = self.setting;
        let cancelled = (LogStatus::Cancelled, OutcomeReason::CancelledByUser, None);
        if self.cancelled() {
            return Err(cancelled);
        }
        let answer = self.env.confirm.confirm(ConfirmRequest::SetUpEncryption {
            setting: s,
            project_dir: &prep.project_dir,
        });
        let Decision::SetUpWith(passphrase) = answer else {
            return Err(cancelled);
        };
        #[cfg(test)]
        let result = match self.env.setup_encryption.as_mut() {
            Some(f) => f(&prep.meta, &passphrase),
            None => crypto::setup_encryption(&prep.meta, &passphrase),
        };
        #[cfg(not(test))]
        let result = crypto::setup_encryption(&prep.meta, &passphrase);
        drop(passphrase);
        let recipient = result.map_err(|e| {
            (
                LogStatus::Failed,
                OutcomeReason::EncryptionSetupFailed,
                Some(e.to_string()),
            )
        })?;
        self.update.encryption_recipient = Some(recipient.clone());
        let update = self.update.clone();
        if let Err(e) = (self.env.on_setting_update)(&update) {
            // Without the pin in the setting nothing may be encrypted.
            return Err((LogStatus::Failed, OutcomeReason::SettingNotSaved, Some(e)));
        }
        Ok(recipient)
    }

    // ------------------------------------------------------- execute

    /// Step 6: run the copier with the env's cancel flag, clocks and
    /// progress, streaming one log line per action.
    pub fn execute(
        &mut self,
        prep: &mut Prepared,
        plan: &Plan,
        manifest: &mut Manifest,
        encryptor: &dyn Encryptor,
        hash_key: Option<&HashKey>,
        confirmed: bool,
    ) -> RunReport {
        let clock = self.local_clock();
        let Prepared {
            project_dir,
            meta,
            lock,
            logger,
            ..
        } = prep;
        let mut on_action = |a: &ActionReport| {
            if let Some(l) = logger.as_mut() {
                l.log_action(Some(plan), a);
            }
        };
        let mut ctx = CopyContext::new(project_dir, meta, lock, encryptor);
        ctx.cancel = self.env.cancel.clone();
        ctx.clock = &clock;
        ctx.monotonic = self.env.monotonic;
        ctx.confirmed = confirmed;
        ctx.hash_key = hash_key;
        ctx.progress = self
            .env
            .progress
            .as_deref_mut()
            .map(|p| p as &mut dyn FnMut(copier::Progress<'_>));
        ctx.on_action = Some(&mut on_action);
        copier::execute(plan, manifest, &mut ctx)
    }
}

impl Prepared {
    fn warn(&mut self, code: &str, detail: Option<String>) {
        if let Some(l) = self.logger.as_mut() {
            l.log_warning(code, detail);
        }
    }
}

/// Placeholder until the real scan is done.
fn empty_scan(root: &Path) -> ScanResult {
    ScanResult {
        root: root.to_path_buf(),
        entries: Vec::new(),
        skipped: Vec::new(),
        nested_repos: Vec::new(),
        warnings: Vec::new(),
        gitignore_count: 0,
        gitignore_found: false,
        global_excludes_file: None,
        ignore_case: false,
        summary: Default::default(),
        repos: Vec::new(),
    }
}
