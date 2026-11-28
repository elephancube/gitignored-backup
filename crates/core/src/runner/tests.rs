//! End-to-end tests of the orchestrator: real scanner, planner, copier,
//! logger and stats on temp folders with dummy data.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;
use crate::config::AppSettings;
use crate::copier;
use crate::dest::{self, IDENTITY_FILE_NAME, LOCK_FILE_NAME, MANIFEST_FILE_NAME, META_DIR_NAME};
use crate::logger::{self, LogBody, LogStatus};
use crate::planner::{self, Mode, Trigger};
use crate::scanner::PresetToggles;
use crate::stats::{DailyLine, StatsStore};

pub(super) const PROJECT: &str = "proj";

pub(super) struct Fx {
    pub(super) _tmp: TempDir,
    pub(super) src: PathBuf,
    pub(super) dest_root: PathBuf,
    pub(super) config: PathBuf,
    pub(super) app: AppSettings,
    pub(super) guard: RunGuard,
    pub(super) owner: Uuid,
}

impl Fx {
    pub(super) fn project(&self) -> PathBuf {
        self.dest_root.join(PROJECT)
    }
    pub(super) fn meta(&self) -> PathBuf {
        self.project().join(META_DIR_NAME)
    }
    pub(super) fn lock_exists(&self) -> bool {
        self.meta().join(LOCK_FILE_NAME).exists()
    }
}

pub(super) fn put(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

/// A repo whose `.gitignore` ignores `ignored/` and `.env*`, with two ignored
/// files, a secret and a tracked file.
pub(super) fn fixture() -> (Fx, BackupSetting) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dest_root = tmp.path().join("dest");
    let config = tmp.path().join("config");
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::create_dir_all(&dest_root).unwrap();
    put(&src, ".gitignore", "ignored/\n.env*\n");
    put(&src, "ignored/a.txt", "alpha");
    put(&src, "ignored/b.txt", "bravo");
    put(&src, ".env", "TOKEN=dummy");
    put(&src, "tracked.txt", "not ignored");
    let app = AppSettings {
        min_free_bytes: 0,
        ..AppSettings::default()
    };
    let setting = setting_for(&src, &dest_root, PROJECT);
    let fx = Fx {
        _tmp: tmp,
        src,
        dest_root,
        config,
        owner: app.owner_id,
        app,
        guard: RunGuard::new(),
    };
    (fx, setting)
}

/// Hermetic: no global excludes, presets off.
pub(super) fn setting_for(src: &Path, dest_root: &Path, project: &str) -> BackupSetting {
    let mut s = BackupSetting::new(src, dest_root);
    s.name = project.to_string();
    s.project_name = project.to_string();
    s.presets = PresetToggles::all(false);
    s.exclude_global_ignored = true;
    s
}

/// Records the confirmation requests and the setting updates.
#[derive(Default)]
pub(super) struct Rec {
    pub(super) calls: RefCell<Vec<String>>,
    pub(super) reasons: RefCell<Vec<Vec<ReviewReason>>>,
    pub(super) answers: RefCell<HashMap<&'static str, Decision>>,
    pub(super) updates: RefCell<Vec<SettingUpdate>>,
}

impl Rec {
    pub(super) fn answer(&self, kind: &'static str, d: Decision) {
        self.answers.borrow_mut().insert(kind, d);
    }
    pub(super) fn on_confirm(&self, req: ConfirmRequest<'_>) -> Decision {
        let kind = match req {
            ConfirmRequest::CreateBackup { .. } => "create",
            ConfirmRequest::ReviewPlan { reasons, .. } => {
                self.reasons.borrow_mut().push(reasons.to_vec());
                "review"
            }
            ConfirmRequest::TakeOver { .. } => "take_over",
            ConfirmRequest::StartNewBackup { .. } => "new_backup",
            ConfirmRequest::OrphanCleanup { .. } => "orphans",
            ConfirmRequest::SetUpEncryption { .. } => "setup",
        };
        self.calls.borrow_mut().push(kind.to_string());
        self.answers
            .borrow()
            .get(kind)
            .cloned()
            .unwrap_or(Decision::Confirm)
    }
    pub(super) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }
}

pub(super) fn env<'a>(fx: &'a Fx, rec: &'a Rec) -> RunEnv<'a> {
    let mut e = RunEnv::new(&fx.config, "TEST-PC", fx.owner);
    e.guard = &fx.guard;
    e.confirm = Box::new(move |req: ConfirmRequest<'_>| rec.on_confirm(req));
    e.on_setting_update = Box::new(move |u: &SettingUpdate| {
        rec.updates.borrow_mut().push(u.clone());
        Ok(())
    });
    // A low scrypt work factor keeps the encryption tests fast.
    e.setup_encryption = Some(Box::new(
        |meta: &Path, pass: &crate::crypto::SecretString| {
            crate::crypto::identity::setup_with(meta, pass, 10, "2026-11-28T12:00:00Z".into())
        },
    ));
    e
}

pub(super) fn apply_updates(s: &mut BackupSetting, rec: &Rec) {
    for u in rec.updates.borrow_mut().drain(..) {
        assert_ne!(u.apply(s), ApplyResult::DestinationChanged);
    }
}

pub(super) fn run_with<'a>(
    fx: &'a Fx,
    s: &mut BackupSetting,
    trigger: Trigger,
    rec: &'a Rec,
    tweak: impl FnOnce(&mut RunEnv<'a>),
) -> RunOutcome {
    let mut e = env(fx, rec);
    tweak(&mut e);
    let out = run_setting(s, &fx.app, trigger, &mut e);
    drop(e);
    apply_updates(s, rec);
    assert!(!fx.guard.is_busy());
    out
}

pub(super) fn run(fx: &Fx, s: &mut BackupSetting, trigger: Trigger, rec: &Rec) -> RunOutcome {
    run_with(fx, s, trigger, rec, |_| {})
}

/// First manual run, everything confirmed.
pub(super) fn first_run(fx: &Fx, s: &mut BackupSetting) -> RunOutcome {
    let rec = Rec::default();
    let out = run(fx, s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    out
}

/// Relative path -> content of every file under `dir`.
pub(super) fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd {
            let e = e.unwrap();
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// Backed-up files only (not the management folder).
pub(super) fn user_files(fx: &Fx) -> BTreeMap<String, Vec<u8>> {
    tree(&fx.project())
        .into_iter()
        .filter(|(k, _)| !k.starts_with(".gitignored-backup/"))
        .collect()
}

pub(super) fn jsonl_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub(super) fn local_logs(fx: &Fx, s: &BackupSetting) -> Vec<PathBuf> {
    jsonl_in(&logger::local_log_dir(&fx.config, &s.id.to_string()))
}

pub(super) fn dest_logs(fx: &Fx) -> Vec<PathBuf> {
    jsonl_in(&fx.meta().join("logs"))
}

pub(super) fn run_end(path: &Path) -> logger::RunEnd {
    logger::read_summary(path)
        .unwrap()
        .unwrap()
        .end
        .expect("run_end")
}

pub(super) fn last_local_end(fx: &Fx, s: &BackupSetting) -> logger::RunEnd {
    run_end(local_logs(fx, s).last().expect("a local log"))
}

pub(super) fn warning_codes(path: &Path) -> Vec<String> {
    logger::read_lines(path)
        .unwrap()
        .lines
        .into_iter()
        .filter_map(|l| match l {
            LogBody::Warning(w) => Some(w.code),
            _ => None,
        })
        .collect()
}

pub(super) fn daily(fx: &Fx, s: &BackupSetting) -> Vec<DailyLine> {
    StatsStore::new(&fx.config)
        .load()
        .unwrap()
        .into_iter()
        .filter(|l| l.setting_id == s.id.to_string())
        .collect()
}

pub(super) fn last_daily(fx: &Fx, s: &BackupSetting) -> DailyLine {
    daily(fx, s).pop().expect("a daily line")
}

pub(super) fn write_identity(fx: &Fx, f: impl FnOnce(&mut dest::BackupIdentity)) {
    let mut id = dest::read_identity(&fx.meta()).unwrap().unwrap();
    f(&mut id);
    fs::write(
        fx.meta().join(IDENTITY_FILE_NAME),
        serde_json::to_vec_pretty(&id).unwrap(),
    )
    .unwrap();
}

/// `rebuilt` of manifest.json; `None` when missing or unreadable.
pub(super) fn manifest_rebuilt_flag(fx: &Fx) -> Option<bool> {
    let bytes = fs::read(fx.meta().join(MANIFEST_FILE_NAME)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(v.get("rebuilt").and_then(|b| b.as_bool()).unwrap_or(false))
}

// ------------------------------------------------------------ first run

#[test]
pub(super) fn first_manual_run_creates_identity_backs_up_and_sets_flags() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert_eq!(out.reason, None);

    // Asked to create the backup, then the first-run preview with the secret.
    assert_eq!(rec.calls(), ["create", "review"]);
    assert_eq!(
        rec.reasons.borrow()[0],
        [ReviewReason::FirstRun, ReviewReason::NewSecrets]
    );
    assert_eq!(out.attention.new_secrets, [".env"]);

    // Identity and files.
    let id = dest::read_identity(&fx.meta()).unwrap().unwrap();
    assert_eq!(s.backup_id, Some(id.backup_id));
    assert!(s.first_run_done);
    assert_eq!(id.owner_id, fx.owner);
    assert_eq!(id.owner_host, "TEST-PC");
    assert_eq!(
        fs::read(fx.project().join("ignored/a.txt")).unwrap(),
        b"alpha"
    );
    assert_eq!(fs::read(fx.project().join(".env")).unwrap(), b"TOKEN=dummy");
    assert!(!fx.project().join("tracked.txt").exists());
    assert!(!fx.lock_exists());
    assert_eq!(out.report.as_ref().unwrap().counts.added, 3);
    assert_eq!(out.setting_update.backup_id, Some(id.backup_id));
    assert_eq!(out.setting_update.first_run_done, Some(true));

    // Logs: local and destination.
    let local = local_logs(&fx, &s);
    assert_eq!(local.len(), 1);
    assert_eq!(out.local_log.as_deref(), Some(local[0].as_path()));
    let end = run_end(&local[0]);
    assert_eq!(end.status, LogStatus::Success);
    assert_eq!(end.counts.added, 3);
    let read = logger::read_lines(&local[0]).unwrap();
    let file_lines = read
        .lines
        .iter()
        .filter(|l| matches!(l, LogBody::File(_)))
        .count();
    assert_eq!(file_lines, 3, "one line per action");
    let start = logger::read_summary(&local[0]).unwrap().unwrap().start;
    assert_eq!(start.trigger, Trigger::Manual);
    assert_eq!(start.setting_id, s.id.to_string());
    let dlogs = dest_logs(&fx);
    assert_eq!(dlogs.len(), 1);
    assert_eq!(out.dest_log.as_deref(), Some(dlogs[0].as_path()));
    assert!(
        dlogs[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("_TEST-PC.jsonl")
    );

    // Stats with the manifest totals.
    let d = last_daily(&fx, &s);
    assert_eq!(d.last_status, LogStatus::Success);
    assert_eq!(d.added, 3);
    assert_eq!(d.total_files, Some(3));
    assert!(d.last_success_at.is_some());
    assert!(out.log_errors.is_empty(), "{:?}", out.log_errors);
    assert!(!out.should_notify(NotificationLevel::FailuresOnly));
    assert!(out.should_notify(NotificationLevel::All));
    assert!(!out.should_notify(NotificationLevel::None));
}

#[test]
pub(super) fn backup_id_is_reported_as_soon_as_the_identity_exists() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    let seen = RefCell::new(Vec::new());
    let mut e = env(&fx, &rec);
    e.on_setting_update = Box::new(|u: &SettingUpdate| {
        seen.borrow_mut().push(u.clone());
        Ok(())
    });
    let out = run_setting(&s, &fx.app, Trigger::Manual, &mut e);
    drop(e);
    let seen = seen.into_inner();
    assert_eq!(out.status, LogStatus::Success);
    assert_eq!(seen.len(), 2);
    assert!(seen[0].backup_id.is_some());
    assert_eq!(seen[0].first_run_done, None, "first update: identity only");
    assert_eq!(seen[1].first_run_done, Some(true));
    assert_eq!(seen[0].apply(&mut s), ApplyResult::Applied);
    assert_eq!(seen[1].apply(&mut s), ApplyResult::Applied);
    assert!(s.first_run_done);
}

#[test]
pub(super) fn cancel_at_create_writes_nothing_at_the_destination() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    rec.answer("create", Decision::Cancel);
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.reason, Some(OutcomeReason::CancelledByUser));
    assert!(!fx.project().exists());
    assert_eq!(s.backup_id, None);
    assert_eq!(local_logs(&fx, &s).len(), 1);
    assert_eq!(last_local_end(&fx, &s).status, LogStatus::Cancelled);
}

#[test]
pub(super) fn cancel_at_first_preview_keeps_identity_and_writes_only_logs() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    rec.answer("review", Decision::Cancel);
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.reason, Some(OutcomeReason::CancelledByUser));
    // backup_id stored right after creation; first_run_done untouched.
    assert!(s.backup_id.is_some());
    assert!(!s.first_run_done);
    assert!(user_files(&fx).is_empty());
    assert!(!fx.meta().join(MANIFEST_FILE_NAME).exists());
    assert!(!fx.lock_exists());
    assert_eq!(dest_logs(&fx).len(), 1);
    assert_eq!(run_end(&dest_logs(&fx)[0]).status, LogStatus::Cancelled);
    assert!(!out.should_notify(NotificationLevel::All));

    // The next manual run finds its own identity (no "name taken") and
    // completes.
    let out = first_run(&fx, &mut s);
    assert_eq!(out.reason, None);
    assert!(s.first_run_done);
}

#[test]
pub(super) fn scheduled_run_before_first_run_is_skipped_silently() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    for trigger in [Trigger::Schedule, Trigger::Startup, Trigger::Watch] {
        let out = run(&fx, &mut s, trigger, &rec);
        assert_eq!(out.status, LogStatus::Skipped);
        assert_eq!(out.reason, Some(OutcomeReason::FirstRunRequired));
        assert!(!out.should_notify(NotificationLevel::All));
    }
    assert!(rec.calls().is_empty());
    assert!(!fx.project().exists());
    assert!(local_logs(&fx, &s).is_empty());
    assert!(daily(&fx, &s).is_empty());
}

#[test]
pub(super) fn second_scheduled_run_with_nothing_changed() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let before = user_files(&fx);
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(rec.calls().is_empty(), "never asks on a schedule");
    let plan = out.plan.as_ref().unwrap();
    assert_eq!(plan.counts.unchanged, 3);
    assert_eq!(plan.counts.add + plan.counts.update, 0);
    assert!(out.setting_update.is_empty());
    assert_eq!(user_files(&fx), before);
    assert_eq!(local_logs(&fx, &s).len(), 2);
    assert_eq!(dest_logs(&fx).len(), 2);
    let start = logger::read_summary(local_logs(&fx, &s).last().unwrap())
        .unwrap()
        .unwrap()
        .start;
    assert_eq!(start.trigger, Trigger::Schedule);
    let d = last_daily(&fx, &s);
    assert_eq!(d.runs, 2);
    assert_eq!(d.added, 3);
    assert_eq!(d.total_files, Some(3));
}

#[test]
pub(super) fn manual_run_without_review_reasons_does_not_ask() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, "ignored/a.txt", "alpha, changed");
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success);
    assert!(rec.calls().is_empty());
    assert_eq!(out.report.unwrap().counts.updated, 1);
    assert_eq!(
        fs::read(fx.project().join("ignored/a.txt")).unwrap(),
        b"alpha, changed"
    );
}

// --------------------------------------------------- destination problems

#[test]
pub(super) fn unplugged_nas_is_skipped_and_logged_locally() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let away = fx.dest_root.with_file_name("dest-away");
    fs::rename(&fx.dest_root, &away).unwrap();

    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Skipped);
    assert_eq!(out.reason, Some(OutcomeReason::DestinationUnreachable));
    assert!(out.attention.destination_unreachable);
    assert!(out.should_notify(NotificationLevel::FailuresOnly));
    assert!(
        !fx.dest_root.exists(),
        "the destination folder is never created"
    );
    assert_eq!(out.dest_log, None);

    assert_eq!(local_logs(&fx, &s).len(), 2);
    let end = last_local_end(&fx, &s);
    assert_eq!(end.status, LogStatus::Skipped);
    assert_eq!(end.reason.as_deref(), Some("destination_unreachable"));
    let d = last_daily(&fx, &s);
    assert_eq!(d.last_status, LogStatus::Skipped);
    assert_eq!(d.last_reason.as_deref(), Some("destination_unreachable"));

    // Plugged in again: the destination logs only hold the first run.
    fs::rename(&away, &fx.dest_root).unwrap();
    assert_eq!(dest_logs(&fx).len(), 1);
}

#[test]
pub(super) fn identity_mismatch_fails_and_writes_nothing_at_the_destination() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    write_identity(&fx, |id| id.backup_id = Uuid::new_v4());
    put(&fx.src, "ignored/new.txt", "new");
    let before = tree(&fx.project());

    for trigger in [Trigger::Manual, Trigger::Schedule] {
        let rec = Rec::default();
        let out = run(&fx, &mut s, trigger, &rec);
        assert_eq!(out.status, LogStatus::Failed);
        assert_eq!(out.reason, Some(OutcomeReason::IdentityMismatch));
        assert!(rec.calls().is_empty());
        assert!(out.should_notify(NotificationLevel::FailuresOnly));
    }
    assert_eq!(tree(&fx.project()), before);
    let end = last_local_end(&fx, &s);
    assert_eq!(end.status, LogStatus::Failed);
    assert_eq!(end.reason.as_deref(), Some("identity_mismatch"));
    assert_eq!(end.fatal.unwrap().kind, "identity_mismatch");
    assert_eq!(last_daily(&fx, &s).last_status, LogStatus::Failed);
}

#[test]
pub(super) fn identity_missing_fails_and_start_new_backup_in_place_recovers() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let old_id = s.backup_id.unwrap();
    fs::remove_file(fx.meta().join(IDENTITY_FILE_NAME)).unwrap();

    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(out.reason, Some(OutcomeReason::IdentityMissing));
    assert!(
        !fx.meta().join(IDENTITY_FILE_NAME).exists(),
        "never recreated automatically"
    );

    // "Start as a new backup" in place: cancelled first, then confirmed.
    rec.answer("new_backup", Decision::Cancel);
    let mut e = env(&fx, &rec);
    assert_eq!(
        start_new_backup(&s, None, &mut e),
        Err(NewBackupError::Cancelled)
    );
    drop(e);
    rec.answer("new_backup", Decision::Confirm);
    let mut e = env(&fx, &rec);
    let update = start_new_backup(&s, None, &mut e).unwrap();
    drop(e);
    assert!(rec.updates.borrow().is_empty(), "returned only");
    assert_eq!(update.apply(&mut s), ApplyResult::Applied);
    assert_eq!(rec.calls(), ["new_backup", "new_backup"]);
    assert_ne!(update.backup_id, Some(old_id));
    assert_eq!(s.backup_id, update.backup_id);
    assert!(!s.first_run_done, "the next run must be manual");
    assert!(!fx.lock_exists());

    // Schedules wait for the manual run; the manual run rebuilds the old
    // manifest (other backup_id) and completes.
    assert_eq!(
        run(&fx, &mut s, Trigger::Schedule, &rec).reason,
        Some(OutcomeReason::FirstRunRequired)
    );
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(out.attention.manifest_rebuilt);
    assert!(s.first_run_done);
    assert_eq!(manifest_rebuilt_flag(&fx), Some(false));
}

#[test]
pub(super) fn start_new_backup_in_place_is_refused_for_a_mismatch() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    write_identity(&fx, |id| id.backup_id = Uuid::new_v4());
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    assert!(matches!(
        start_new_backup(&s, None, &mut e),
        Err(NewBackupError::NotInPlace(_))
    ));
    // A taken name is refused with a suggestion.
    put(&fx.dest_root, "taken/file.txt", "x");
    assert_eq!(
        start_new_backup(&s, Some("taken"), &mut e),
        Err(NewBackupError::NameTaken {
            suggested_name: Some("taken-2".into()),
        })
    );
    assert!(rec.calls().is_empty());
    // Under a new name it works.
    let update = start_new_backup(&s, Some("proj-new"), &mut e).unwrap();
    drop(e);
    assert_eq!(update.new_project_name.as_deref(), Some("proj-new"));
    assert!(rec.updates.borrow().is_empty(), "returned only");
    assert_eq!(update.apply(&mut s), ApplyResult::Applied);
    assert_eq!(s.project_name, "proj-new");
    assert!(!s.first_run_done);
    assert!(
        fx.dest_root
            .join("proj-new")
            .join(META_DIR_NAME)
            .join(IDENTITY_FILE_NAME)
            .exists()
    );
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success);
    assert!(fx.dest_root.join("proj-new/ignored/a.txt").exists());
}

#[test]
pub(super) fn first_run_name_problems_suggest_a_name() {
    let (fx, mut s) = fixture();
    // Another backup already uses the project name.
    dest::create_identity(
        &fx.dest_root,
        PROJECT,
        "OTHER",
        Uuid::new_v4(),
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(
        out.reason,
        Some(OutcomeReason::NameTaken {
            suggested_name: "proj-2".into()
        })
    );
    assert_eq!(out.attention.suggested_name.as_deref(), Some("proj-2"));
    assert!(rec.calls().is_empty());
    assert_eq!(s.backup_id, None);

    // Foreign content: never adopted.
    let (fx2, mut s2) = fixture();
    put(&fx2.dest_root, "proj/someone-elses.txt", "x");
    let out = run(&fx2, &mut s2, Trigger::Manual, &rec);
    assert_eq!(
        out.reason,
        Some(OutcomeReason::ForeignContent {
            suggested_name: "proj-2".into()
        })
    );
    assert_eq!(fs::read_dir(fx2.project()).unwrap().count(), 1);
}

#[test]
pub(super) fn owned_by_other_pc_fails_until_taken_over() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    write_identity(&fx, |id| {
        id.owner_id = Uuid::new_v4();
        id.owner_host = "OTHER-PC".into();
    });
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(
        out.reason,
        Some(OutcomeReason::OwnedByOtherPc {
            owner_host: "OTHER-PC".into()
        })
    );
    assert_eq!(
        out.attention
            .other_owner
            .as_ref()
            .map(|i| i.owner_host.as_str()),
        Some("OTHER-PC")
    );
    assert_eq!(dest_logs(&fx).len(), 1, "restore-only: nothing written");

    // Take over: cancelled, then confirmed.
    rec.answer("take_over", Decision::Cancel);
    let mut e = env(&fx, &rec);
    assert_eq!(take_over_setting(&s, &mut e), Err(TakeOverError::Cancelled));
    drop(e);
    rec.answer("take_over", Decision::Confirm);
    let mut e = env(&fx, &rec);
    let id = take_over_setting(&s, &mut e).unwrap();
    drop(e);
    assert_eq!(id.owner_id, fx.owner);
    assert_eq!(id.owner_host, "TEST-PC");
    assert_eq!(dest::read_identity(&fx.meta()).unwrap().unwrap(), id);
    assert!(!fx.lock_exists());

    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success);
}

#[test]
pub(super) fn take_over_refuses_while_the_other_pc_holds_the_lock() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let other = Uuid::new_v4();
    write_identity(&fx, |id| {
        id.owner_id = other;
        id.owner_host = "OTHER-PC".into();
    });
    let held = dest::acquire_lock(&fx.meta(), "OTHER-PC", other, &dest::SystemClock).unwrap();
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    assert!(matches!(
        take_over_setting(&s, &mut e),
        Err(TakeOverError::LockBusy(_))
    ));
    drop(e);
    assert_eq!(
        dest::read_identity(&fx.meta()).unwrap().unwrap().owner_id,
        other
    );
    drop(held);
}

#[test]
pub(super) fn lock_held_by_another_run_is_skipped_lock_busy() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, "ignored/new.txt", "new");
    // A live holder (registered in this process, so never stale).
    let held = dest::acquire_lock(&fx.meta(), "TEST-PC", fx.owner, &dest::SystemClock).unwrap();
    let before = tree(&fx.project());
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Skipped);
    assert_eq!(out.reason, Some(OutcomeReason::LockBusy));
    assert!(out.attention.lock_holder.is_some());
    assert!(!out.should_notify(NotificationLevel::FailuresOnly));
    assert_eq!(
        tree(&fx.project()),
        before,
        "nothing written, lock untouched"
    );
    assert_eq!(last_local_end(&fx, &s).reason.as_deref(), Some("lock_busy"));
    assert_eq!(
        last_daily(&fx, &s).last_reason.as_deref(),
        Some("lock_busy")
    );
    assert!(held.guard.is_held().unwrap());
    drop(held);
    assert!(!fx.lock_exists());
}

#[test]
pub(super) fn destination_change_between_check_and_lock_aborts() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, "ignored/new.txt", "new");
    let meta = fx.meta();
    let rec = Rec::default();
    let out = run_with(&fx, &mut s, Trigger::Schedule, &rec, |e| {
        e.before_lock = Some(Box::new(move || {
            let mut id = dest::read_identity(&meta).unwrap().unwrap();
            id.backup_id = Uuid::new_v4();
            fs::write(
                meta.join(IDENTITY_FILE_NAME),
                serde_json::to_vec(&id).unwrap(),
            )
            .unwrap();
        }));
    });
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(out.reason, Some(OutcomeReason::IdentityMismatch));
    assert!(out.attention.destination_changed);
    assert!(!fx.lock_exists());
    assert!(!fx.project().join("ignored/new.txt").exists());
    assert_eq!(dest_logs(&fx).len(), 1, "no destination log for this run");
}

// ------------------------------------------------------------- manifest

#[test]
pub(super) fn corrupt_manifest_is_rebuilt_nothing_deleted_trusted_after_success_only() {
    let (fx, mut s) = fixture();
    s.mode = Mode::Sync;
    first_run(&fx, &mut s);
    // b.txt disappears at the source; two files change so the run has writes.
    fs::remove_file(fx.src.join("ignored/b.txt")).unwrap();
    put(&fx.src, "ignored/a.txt", "alpha 2");
    put(&fx.src, ".env", "TOKEN=dummy2");
    fs::write(fx.meta().join(MANIFEST_FILE_NAME), b"{ not json").unwrap();

    // Cancelled during the run: the manifest stays "rebuilt".
    let rec = Rec::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.cancel = cancel.clone();
        e.progress = Some(Box::new(move |p| {
            if p.actions_done >= 1 {
                c2.store(true, Ordering::SeqCst);
            }
        }));
    });
    assert_eq!(out.status, LogStatus::Cancelled, "{out:#?}");
    assert!(out.attention.manifest_rebuilt);
    assert_eq!(
        out.report.as_ref().unwrap().counts.updated,
        1,
        "one change saved"
    );
    assert_eq!(manifest_rebuilt_flag(&fx), Some(true));
    assert!(!fx.lock_exists());
    let codes = warning_codes(local_logs(&fx, &s).last().unwrap());
    assert!(codes.contains(&"manifest_corrupt".to_string()), "{codes:?}");
    assert!(codes.contains(&"manifest_rebuilt".to_string()), "{codes:?}");

    // Completed run: no deletion (b.txt kept), manifest trusted afterwards.
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(out.attention.manifest_rebuilt);
    let plan = out.plan.unwrap();
    assert_eq!(plan.counts.delete, 0);
    assert!(
        plan.deletion_holds
            .contains(&planner::DeletionHold::ManifestRebuilt)
    );
    assert!(fx.project().join("ignored/b.txt").exists());
    assert!(!fx.meta().join("deleted").exists());
    assert_eq!(manifest_rebuilt_flag(&fx), Some(false));

    // Now trusted: the next sync run moves b.txt aside.
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success);
    assert!(!out.attention.manifest_rebuilt);
    assert_eq!(out.report.unwrap().counts.moved_to_deleted, 1);
    assert!(!fx.project().join("ignored/b.txt").exists());
}

#[test]
pub(super) fn missing_manifest_after_the_first_run_is_rebuilt() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    fs::remove_file(fx.meta().join(MANIFEST_FILE_NAME)).unwrap();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(out.attention.manifest_rebuilt);
    assert_eq!(manifest_rebuilt_flag(&fx), Some(false));
    assert_eq!(last_daily(&fx, &s).total_files, Some(3));
}

// ------------------------------------------------------------ deletions

/// Sync setting with 13 backed-up files of which 10 are then deleted.
pub(super) fn many_deletions() -> (Fx, BackupSetting) {
    let (fx, mut s) = fixture();
    s.mode = Mode::Sync;
    for i in 0..10 {
        put(&fx.src, &format!("ignored/f{i}.txt"), "x");
    }
    first_run(&fx, &mut s);
    for i in 0..10 {
        fs::remove_file(fx.src.join(format!("ignored/f{i}.txt"))).unwrap();
    }
    (fx, s)
}

#[test]
pub(super) fn deletions_over_threshold_on_manual_ask_and_cancel_moves_nothing() {
    let (fx, mut s) = many_deletions();
    let rec = Rec::default();
    rec.answer("review", Decision::Cancel);
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(rec.calls(), ["review"]);
    assert_eq!(
        rec.reasons.borrow()[0],
        [ReviewReason::TooManyDeletions, ReviewReason::SyncDeletions]
    );
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.reason, Some(OutcomeReason::CancelledByUser));
    assert!(!out.attention.stopped_by_deletion_threshold);
    assert!(fx.project().join("ignored/f0.txt").exists());
    assert!(!fx.meta().join("deleted").exists());
    assert_eq!(last_daily(&fx, &s).last_stop_reason, None);
    assert!(!fx.lock_exists());

    // Confirmed: moved aside.
    rec.answer("review", Decision::Confirm);
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert_eq!(out.report.unwrap().counts.moved_to_deleted, 10);
    assert!(!fx.project().join("ignored/f0.txt").exists());
    assert!(fx.meta().join("deleted").exists());
}

#[test]
pub(super) fn deletions_over_threshold_on_schedule_abort_with_attention() {
    let (fx, mut s) = many_deletions();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert!(rec.calls().is_empty());
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.reason, Some(OutcomeReason::TooManyDeletions));
    assert!(out.attention.stopped_by_deletion_threshold);
    assert!(out.should_notify(NotificationLevel::FailuresOnly));
    assert!(fx.project().join("ignored/f0.txt").exists());
    assert!(!fx.meta().join("deleted").exists());
    let d = last_daily(&fx, &s);
    assert_eq!(d.last_stop_reason.as_deref(), Some("too_many_deletions"));
    let end = last_local_end(&fx, &s);
    assert_eq!(end.status, LogStatus::Cancelled);
    assert_eq!(end.refused.unwrap().kind, "abort");
    assert!(!fx.lock_exists());
}

// --------------------------------------------------------- cancel, fatal

#[test]
pub(super) fn cancel_mid_run_saves_manifest_and_releases_lock() {
    let (fx, mut s) = fixture();
    for i in 0..5 {
        put(&fx.src, &format!("ignored/f{i}.txt"), "x");
    }
    let rec = Rec::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let mut events = 0;
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.cancel = cancel.clone();
        e.progress = Some(Box::new(move |_p| {
            events += 1;
            if events == 3 {
                c2.store(true, Ordering::SeqCst);
            }
        }));
    });
    assert_eq!(out.status, LogStatus::Cancelled, "{out:#?}");
    assert_eq!(out.reason, Some(OutcomeReason::CancelledByUser));
    let report = out.report.as_ref().unwrap();
    assert!(report.cancelled);
    assert!(report.manifest_saved);
    assert!(report.counts.added >= 1, "{report:?}");
    assert!(report.counts.not_run > 0, "{report:?}");
    assert!(!fx.lock_exists());
    let m = crate::manifest::Manifest::load(&fx.meta(), s.backup_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(m.len() as u64, report.counts.added);
    assert!(
        !s.first_run_done,
        "a cancelled run is not the first success"
    );
    assert!(s.backup_id.is_some());
    assert!(!out.should_notify(NotificationLevel::FailuresOnly));
    assert!(last_local_end(&fx, &s).cancelled);
    assert_eq!(last_daily(&fx, &s).last_status, LogStatus::Cancelled);

    // The next manual run continues the same backup.
    let id = s.backup_id;
    let out = first_run(&fx, &mut s);
    assert_eq!(out.reason, None);
    assert_eq!(s.backup_id, id);
    assert!(s.first_run_done);
}

#[test]
pub(super) fn copier_fatal_still_releases_the_lock() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    let meta = fx.meta();
    let mut done = false;
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        // Make the final manifest save impossible.
        e.progress = Some(Box::new(move |_p| {
            if !done {
                fs::create_dir_all(meta.join(MANIFEST_FILE_NAME)).unwrap();
                done = true;
            }
        }));
    });
    assert_eq!(out.status, LogStatus::Failed, "{out:#?}");
    assert_eq!(out.reason, Some(OutcomeReason::CopierFatal));
    assert!(matches!(
        out.report.as_ref().unwrap().fatal,
        Some(copier::FatalError::ManifestSave { .. })
    ));
    assert!(!fx.lock_exists());
    assert!(!s.first_run_done);
    assert!(out.should_notify(NotificationLevel::FailuresOnly));
    assert_eq!(last_daily(&fx, &s).last_status, LogStatus::Failed);
    assert_eq!(last_local_end(&fx, &s).fatal.unwrap().kind, "manifest_save");
}

#[test]
pub(super) fn panic_in_a_hook_releases_lock_and_run_slot() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, ".env.local", "NEW=1");
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    e.confirm = Box::new(|req: ConfirmRequest<'_>| {
        if matches!(req, ConfirmRequest::ReviewPlan { .. }) {
            panic!("dummy panic: the UI went away");
        }
        Decision::Confirm
    });
    let r = catch_unwind(AssertUnwindSafe(|| {
        run_setting(&s, &fx.app, Trigger::Manual, &mut e)
    }));
    drop(e);
    assert!(r.is_err());
    assert!(!fx.lock_exists());
    assert!(!fx.guard.is_busy());
    // And the next run works.
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success);
}

// ------------------------------------------------------- pre-checks etc.

#[test]
pub(super) fn new_secrets_ask_on_manual_and_are_flagged_on_schedule() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, ".env.local", "NEW=1");

    let rec = Rec::default();
    rec.answer("review", Decision::Cancel);
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(rec.calls(), ["review"]);
    assert_eq!(rec.reasons.borrow()[0], [ReviewReason::NewSecrets]);
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.attention.new_secrets, [".env.local"]);
    assert!(!fx.project().join(".env.local").exists());

    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert!(rec.calls().is_empty());
    assert_eq!(out.status, LogStatus::Success);
    assert_eq!(out.attention.new_secrets, [".env.local"]);
    assert!(fx.project().join(".env.local").exists());
}

#[test]
pub(super) fn disabled_paused_and_busy_guard() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let rec = Rec::default();

    // Paused: logged; a manual run still runs.
    let out = run_with(&fx, &mut s, Trigger::Schedule, &rec, |e| {
        e.paused.store(true, Ordering::SeqCst)
    });
    assert_eq!(out.status, LogStatus::Skipped);
    assert_eq!(out.reason, Some(OutcomeReason::Paused));
    assert_eq!(local_logs(&fx, &s).len(), 2);
    assert_eq!(last_local_end(&fx, &s).reason.as_deref(), Some("paused"));
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.paused.store(true, Ordering::SeqCst)
    });
    assert_eq!(out.status, LogStatus::Success);
    let logs = local_logs(&fx, &s).len();

    // Another run active: silent.
    let slot = fx.guard.try_enter().unwrap();
    let mut e = env(&fx, &rec);
    let out = run_setting(&s, &fx.app, Trigger::Schedule, &mut e);
    drop(e);
    drop(slot);
    assert_eq!(out.reason, Some(OutcomeReason::PreviousRunActive));
    assert!(!out.should_notify(NotificationLevel::All));

    // Disabled: silent.
    s.enabled = false;
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.reason, Some(OutcomeReason::Disabled));
    assert_eq!(local_logs(&fx, &s).len(), logs, "silent skips write no log");
    assert_eq!(last_daily(&fx, &s).last_status, LogStatus::Success);
}

#[test]
pub(super) fn source_folder_missing_fails_without_touching_backups() {
    let (fx, mut s) = fixture();
    s.mode = Mode::Sync;
    first_run(&fx, &mut s);
    let before = user_files(&fx);
    fs::rename(&fx.src, fx.src.with_file_name("src-away")).unwrap();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(out.reason, Some(OutcomeReason::SourceUnavailable));
    assert_eq!(user_files(&fx), before);
    assert!(!fx.lock_exists());
    assert_eq!(dest_logs(&fx).len(), 2, "logged at the destination too");
}

#[test]
pub(super) fn run_all_runs_enabled_settings_in_order() {
    let (fx, mut a) = fixture();
    let src_b = fx.src.with_file_name("src-b");
    fs::create_dir_all(src_b.join(".git")).unwrap();
    put(&src_b, ".gitignore", "*.local\n");
    put(&src_b, "x.local", "b");
    let mut b = setting_for(&src_b, &fx.dest_root, "proj-b");
    let mut c = setting_for(&src_b, &fx.dest_root, "proj-c");
    c.enabled = false;
    first_run(&fx, &mut a);
    first_run(&fx, &mut b);
    c.first_run_done = true;

    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    let outs = run_all(
        &[b.clone(), c.clone(), a.clone()],
        &fx.app,
        Trigger::Schedule,
        &mut e,
    );
    drop(e);
    let names: Vec<&str> = outs.iter().map(|o| o.setting_name.as_str()).collect();
    assert_eq!(names, ["proj-b", "proj"]);
    assert!(outs.iter().all(|o| o.status == LogStatus::Success));
    assert!(outs[0].ended_at <= outs[1].started_at, "sequential");
    assert!(!fx.dest_root.join("proj-c").exists());

    // Cancel stops starting further runs.
    let mut e = env(&fx, &rec);
    e.cancel.store(true, Ordering::SeqCst);
    let outs = run_all(&[a, b], &fx.app, Trigger::Schedule, &mut e);
    assert!(outs.is_empty());
}

#[test]
pub(super) fn orphan_cleanup_moves_confirmed_files_aside() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    // b.txt is no longer ignored (but still exists at the source).
    put(&fx.src, ".gitignore", "ignored/a.txt\n.env*\n");
    let rec = Rec::default();

    // Cancelled: nothing moves.
    rec.answer("orphans", Decision::Cancel);
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(rec.calls(), ["orphans"]);
    assert!(fx.project().join("ignored/b.txt").exists());
    assert!(!fx.lock_exists());

    // Confirmed.
    rec.answer("orphans", Decision::Confirm);
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert_eq!(out.report.as_ref().unwrap().counts.moved_to_deleted, 1);
    assert_eq!(rec.calls(), ["orphans"]);
    assert!(!fx.project().join("ignored/b.txt").exists());
    assert!(fx.project().join("ignored/a.txt").exists());
    let deleted = tree(&fx.meta().join("deleted"));
    assert_eq!(deleted.len(), 1);
    assert!(deleted.keys().next().unwrap().ends_with("ignored/b.txt"));
    assert!(!fx.lock_exists());
    assert_eq!(last_local_end(&fx, &s).counts.moved_to_deleted, 1);
    assert_eq!(last_daily(&fx, &s).deleted, 1);

    // Nothing left: no question.
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.status, LogStatus::Success);
    assert!(rec.calls().is_empty());
    assert_eq!(out.reason, Some(OutcomeReason::NothingToCleanUp));
    assert!(out.report.is_none(), "the copier did not run");
    assert_eq!(last_daily(&fx, &s).deleted, 1, "not counted again");

    // Sync mode is refused.
    s.mode = Mode::Sync;
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    assert_eq!(out.reason, Some(OutcomeReason::NotOverwriteMode));
}

#[test]
pub(super) fn orphan_cleanup_holds_when_the_source_is_empty() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    for f in [
        "ignored/a.txt",
        "ignored/b.txt",
        ".env",
        ".gitignore",
        "tracked.txt",
    ] {
        fs::remove_file(fx.src.join(f)).unwrap();
    }
    fs::remove_dir(fx.src.join("ignored")).unwrap();
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.status, LogStatus::Success);
    assert!(rec.calls().is_empty());
    assert!(!out.plan.unwrap().deletion_holds.is_empty());
    assert!(fx.project().join("ignored/b.txt").exists());
}

#[test]
pub(super) fn setting_update_refuses_a_changed_destination() {
    let (_fx, s) = fixture();
    let mut u = SettingUpdate::for_setting(&s);
    u.backup_id = Some(Uuid::new_v4());
    let mut moved = s.clone();
    moved.project_name = "elsewhere".into();
    assert_eq!(u.apply(&mut moved), ApplyResult::DestinationChanged);
    assert_eq!(moved.backup_id, None);
    let mut other = s.clone();
    other.id = Uuid::new_v4();
    assert_eq!(u.apply(&mut other), ApplyResult::SettingNotFound);
    let mut same = s.clone();
    assert_eq!(u.apply(&mut same), ApplyResult::Applied);
    assert_eq!(u.apply(&mut same), ApplyResult::Unchanged);
    let mut cfg = crate::config::Config::default();
    cfg.backups.push(s.clone());
    assert_eq!(u.apply_to_config(&mut cfg), ApplyResult::Applied);
    assert_eq!(cfg.backups[0].backup_id, u.backup_id);
}

// ------------------------------------------------- several repositories

fn fake_repo(dir: &Path, gitignore: &str) {
    let g = dir.join(".git");
    fs::create_dir_all(g.join("objects")).unwrap();
    fs::create_dir_all(g.join("refs")).unwrap();
    fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.join(".gitignore"), gitignore).unwrap();
}

/// A `C:\dev`-like target: two repositories (one nested in the other) and
/// a file outside both, in Sync mode.
fn multi_fixture() -> (Fx, BackupSetting) {
    let (fx, mut s) = fixture();
    let dev = fx._tmp.path().join("dev");
    fake_repo(&dev.join("web"), ".env*\n");
    put(&dev, "web/.env", "W=1");
    put(&dev, "web/.env.keep", "K=1");
    fake_repo(&dev.join("web/packages/api"), "*.local\n");
    for i in 0..3 {
        put(&dev, &format!("web/packages/api/{i}.local"), "L");
    }
    fake_repo(&dev.join("tools"), "out/\n");
    put(&dev, "tools/out/a.bin", "bin");
    put(&dev, "loose.env", "never backed up");
    s.target_folder = dev;
    s.mode = Mode::Sync;
    (fx, s)
}

fn manifest_repos(fx: &Fx) -> Vec<String> {
    let bytes = fs::read(fx.meta().join(MANIFEST_FILE_NAME)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    serde_json::from_value(v["repos"].clone()).unwrap_or_default()
}

#[test]
fn a_folder_of_repositories_is_backed_up_in_one_setting() {
    let (fx, mut s) = multi_fixture();
    first_run(&fx, &mut s);
    let files: Vec<String> = user_files(&fx).into_keys().collect();
    assert_eq!(
        files,
        [
            "tools/out/a.bin",
            "web/.env",
            "web/.env.keep",
            "web/packages/api/0.local",
            "web/packages/api/1.local",
            "web/packages/api/2.local",
        ]
    );
    assert_eq!(manifest_repos(&fx), ["tools", "web", "web/packages/api"]);

    // `tools` disappears and a file of `web` is deleted: only that file is
    // moved aside; the vanished repository's backup stays.
    fs::remove_dir_all(s.target_folder.join("tools")).unwrap();
    fs::remove_file(s.target_folder.join("web/.env")).unwrap();
    let rec = Rec::default();
    let out = run(&fx, &mut s, Trigger::Schedule, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    let files = user_files(&fx);
    assert!(files.contains_key("tools/out/a.bin"));
    assert!(!files.contains_key("web/.env"));
    assert!(
        tree(&fx.meta().join("deleted"))
            .keys()
            .any(|k| k.ends_with("web/.env"))
    );
    // Still recorded, so it stays held next time too.
    assert_eq!(manifest_repos(&fx), ["tools", "web", "web/packages/api"]);
}

#[test]
fn a_target_without_repositories_fails_and_deletes_nothing() {
    let (fx, mut s) = multi_fixture();
    first_run(&fx, &mut s);
    let before = user_files(&fx);
    for r in ["web/packages/api", "web", "tools"] {
        fs::remove_dir_all(s.target_folder.join(r).join(".git")).unwrap();
    }
    for trigger in [Trigger::Manual, Trigger::Schedule] {
        let rec = Rec::default();
        let out = run(&fx, &mut s, trigger, &rec);
        assert_eq!(out.status, LogStatus::Failed, "{out:#?}");
        assert_eq!(out.reason, Some(OutcomeReason::NoRepositories));
        assert!(out.should_notify(NotificationLevel::FailuresOnly));
        assert_eq!(user_files(&fx), before);
        assert!(!fx.lock_exists());
    }
    let end = last_local_end(&fx, &s);
    assert_eq!(end.status, LogStatus::Failed);
}

#[test]
fn forgetting_a_repository_updates_the_manifest_under_the_lock() {
    let (fx, mut s) = multi_fixture();
    first_run(&fx, &mut s);
    fs::remove_dir_all(s.target_folder.join("tools")).unwrap();
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    assert_eq!(forget_repository(&s, &mut e, "tools"), Ok(true));
    assert_eq!(forget_repository(&s, &mut e, "tools"), Ok(false));
    drop(e);
    assert!(!fx.lock_exists());
    assert_eq!(manifest_repos(&fx), ["web", "web/packages/api"]);
    // The next Sync run moves the forgotten repository's files aside.
    let out = run(&fx, &mut s, Trigger::Manual, &rec);
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert!(!user_files(&fx).contains_key("tools/out/a.bin"));
    // Refused while another run holds the slot.
    let _slot = fx.guard.try_enter().unwrap();
    let mut e = env(&fx, &rec);
    assert_eq!(
        forget_repository(&s, &mut e, "web"),
        Err(ForgetRepoError::PreviousRunActive)
    );
}
