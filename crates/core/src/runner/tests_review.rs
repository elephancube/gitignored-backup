//! Tests added after the review of the runner: re-checks after prompts and
//! under the lock, lost locks, cancellation, cleanup accounting, local
//! offsets and the notification levels.

use super::tests::*;
use super::*;

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::dest::{self, IDENTITY_FILE_NAME, LOCK_FILE_NAME, MANIFEST_FILE_NAME, META_DIR_NAME};
use crate::logger::{self, LogStatus};
use crate::planner::Trigger;

#[test]
fn foreign_files_arriving_during_create_prompt_are_not_adopted() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    let project = fx.project();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.confirm = Box::new(move |req: ConfirmRequest<'_>| {
            if matches!(req, ConfirmRequest::CreateBackup { .. }) {
                // e.g. a sync client brings down another PC's folder.
                put(&project, "someone_elses/report.docx", "foreign");
            }
            Decision::Confirm
        });
    });
    assert_eq!(out.status, LogStatus::Failed, "{out:#?}");
    assert_eq!(
        out.reason,
        Some(OutcomeReason::ForeignContent {
            suggested_name: "proj-2".into()
        })
    );
    assert!(out.attention.destination_changed);
    assert_eq!(s.backup_id, None);
    assert!(!fx.meta().exists(), "nothing created");
    assert_eq!(
        fs::read(fx.project().join("someone_elses/report.docx")).unwrap(),
        b"foreign"
    );
}

#[test]
fn create_identity_refuses_foreign_content_and_cleans_up() {
    let t = tempfile::tempdir().unwrap();
    let now = OffsetDateTime::now_utc();
    // A file in the project folder.
    put(t.path(), "p/x.txt", "x");
    assert!(matches!(
        dest::create_identity(t.path(), "p", "H", Uuid::new_v4(), now),
        Err(dest::DestError::ForeignContent)
    ));
    assert!(!t.path().join("p").join(META_DIR_NAME).exists());
    assert!(t.path().join("p/x.txt").exists());
    // Only a lock or a manifest in the management folder.
    for name in [LOCK_FILE_NAME, MANIFEST_FILE_NAME] {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), &format!("p/{META_DIR_NAME}/{name}"), "{}");
        assert!(matches!(
            dest::create_identity(root.path(), "p", "H", Uuid::new_v4(), now),
            Err(dest::DestError::ForeignContent)
        ));
        let id_file = root
            .path()
            .join("p")
            .join(META_DIR_NAME)
            .join(IDENTITY_FILE_NAME);
        assert!(!id_file.exists());
    }
    // Fresh: works, and a second call reports the existing identity.
    let root = tempfile::tempdir().unwrap();
    dest::create_identity(root.path(), "p", "H", Uuid::new_v4(), now).unwrap();
    assert!(matches!(
        dest::create_identity(root.path(), "p", "H", Uuid::new_v4(), now),
        Err(dest::DestError::IdentityExists)
    ));
}

#[test]
fn start_new_backup_rechecks_after_the_prompt() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    write_identity(&fx, |id| id.backup_id = Uuid::new_v4());
    let rec = Rec::default();
    let target = fx.dest_root.join("proj-new");
    let mut e = env(&fx, &rec);
    e.confirm = Box::new(move |_req: ConfirmRequest<'_>| {
        put(&target, "foreign.txt", "x");
        Decision::Confirm
    });
    assert!(matches!(
        start_new_backup(&s, Some("proj-new"), &mut e),
        Err(NewBackupError::DestinationChanged(_))
    ));
    drop(e);
    assert!(!fx.dest_root.join("proj-new").join(META_DIR_NAME).exists());
}

#[test]
fn setting_not_saved_after_identity_creation_stops_before_copying() {
    let (fx, mut s) = fixture();
    let rec = Rec::default();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.on_setting_update = Box::new(|_u: &SettingUpdate| Err("disk full".to_string()));
    });
    assert_eq!(out.status, LogStatus::Failed);
    assert_eq!(out.reason, Some(OutcomeReason::SettingNotSaved));
    assert!(
        fx.meta().join(IDENTITY_FILE_NAME).exists(),
        "identity stays"
    );
    assert!(user_files(&fx).is_empty(), "nothing copied");
    assert!(!fx.lock_exists());
    assert!(out.setting_update.backup_id.is_some());
    assert!(out.should_notify(crate::config::NotificationLevel::FailuresOnly));
}

#[test]
fn cancel_flag_set_before_the_run_stops_after_the_scan() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    put(&fx.src, "ignored/new.txt", "new");
    put(&fx.src, ".env.local", "X=1");
    let rec = Rec::default();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.cancel.store(true, Ordering::SeqCst)
    });
    assert_eq!(out.status, LogStatus::Cancelled);
    assert_eq!(out.reason, Some(OutcomeReason::CancelledByUser));
    assert!(rec.calls().is_empty(), "no prompt after a cancel");
    assert!(!fx.project().join("ignored/new.txt").exists());
    assert!(!fx.lock_exists());
}

#[test]
fn recheck_under_the_lock_maps_every_change() {
    type Change = fn(&Path);
    let cases: [(&str, Change, OutcomeReason, LogStatus); 3] = [
        (
            "owner",
            |meta| {
                let mut id = dest::read_identity(meta).unwrap().unwrap();
                id.owner_id = Uuid::new_v4();
                id.owner_host = "OTHER-PC".into();
                let bytes = serde_json::to_vec(&id).unwrap();
                fs::write(meta.join(IDENTITY_FILE_NAME), bytes).unwrap();
            },
            OutcomeReason::OwnedByOtherPc {
                owner_host: "OTHER-PC".into(),
            },
            LogStatus::Failed,
        ),
        (
            "missing",
            |meta| fs::remove_file(meta.join(IDENTITY_FILE_NAME)).unwrap(),
            OutcomeReason::IdentityMissing,
            LogStatus::Failed,
        ),
        (
            "unreadable",
            |meta| {
                // backup.json becomes a folder: reading it is an I/O error.
                fs::remove_file(meta.join(IDENTITY_FILE_NAME)).unwrap();
                fs::create_dir(meta.join(IDENTITY_FILE_NAME)).unwrap();
            },
            OutcomeReason::DestinationUnreachable,
            LogStatus::Skipped,
        ),
    ];
    for (name, change, reason, status) in cases {
        let (fx, mut s) = fixture();
        first_run(&fx, &mut s);
        put(&fx.src, "ignored/new.txt", "new");
        let meta = fx.meta();
        let rec = Rec::default();
        let out = run_with(&fx, &mut s, Trigger::Schedule, &rec, |e| {
            e.before_lock = Some(Box::new(move || change(&meta)));
        });
        assert_eq!(out.reason, Some(reason), "{name}");
        assert_eq!(out.status, status, "{name}");
        assert!(out.attention.destination_changed, "{name}");
        assert!(!fx.lock_exists(), "{name}");
        assert!(!fx.project().join("ignored/new.txt").exists(), "{name}");
        assert_eq!(dest_logs(&fx).len(), 1, "{name}");
    }
}

#[test]
fn lock_lost_during_review_writes_nothing() {
    for replace in [true, false] {
        let (fx, mut s) = fixture();
        first_run(&fx, &mut s);
        put(&fx.src, "ignored/new.txt", "new");
        put(&fx.src, ".env.local", "X=1"); // a new secret: the review is shown
        let lock = fx.meta().join(LOCK_FILE_NAME);
        let rec = Rec::default();
        let l2 = lock.clone();
        let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
            e.confirm = Box::new(move |req: ConfirmRequest<'_>| {
                if matches!(req, ConfirmRequest::ReviewPlan { .. }) {
                    if replace {
                        let mut v: serde_json::Value =
                            serde_json::from_slice(&fs::read(&l2).unwrap()).unwrap();
                        v["lock_id"] = serde_json::json!(Uuid::new_v4().to_string());
                        v["host"] = serde_json::json!("OTHER-PC");
                        v["owner_id"] = serde_json::json!(Uuid::new_v4().to_string());
                        fs::write(&l2, serde_json::to_vec(&v).unwrap()).unwrap();
                    } else {
                        fs::remove_file(&l2).unwrap();
                    }
                }
                Decision::Confirm
            });
        });
        assert_eq!(out.status, LogStatus::Failed, "replace={replace}");
        assert_eq!(out.reason, Some(OutcomeReason::CopierFatal));
        assert!(!fx.project().join("ignored/new.txt").exists());
        // The other PC's lock is left alone; a removed one stays removed.
        assert_eq!(lock.exists(), replace);
    }
}

#[test]
fn take_over_recheck_finds_a_change() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    write_identity(&fx, |id| {
        id.owner_id = Uuid::new_v4();
        id.owner_host = "OTHER-PC".into();
    });
    let rec = Rec::default();
    let meta = fx.meta();
    let mut e = env(&fx, &rec);
    e.confirm = Box::new(move |_req: ConfirmRequest<'_>| {
        // While the prompt is open, the backup is replaced by another one.
        let mut id = dest::read_identity(&meta).unwrap().unwrap();
        id.backup_id = Uuid::new_v4();
        let bytes = serde_json::to_vec(&id).unwrap();
        fs::write(meta.join(IDENTITY_FILE_NAME), bytes).unwrap();
        Decision::Confirm
    });
    assert!(matches!(
        take_over_setting(&s, &mut e),
        Err(TakeOverError::DestinationChanged(_))
    ));
    drop(e);
    assert_eq!(
        dest::read_identity(&fx.meta()).unwrap().unwrap().owner_host,
        "OTHER-PC"
    );
    assert!(!fx.lock_exists());
}

#[test]
fn trusted_save_is_skipped_when_the_lock_was_lost() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    fs::write(fx.meta().join(MANIFEST_FILE_NAME), b"{ not json").unwrap();
    put(&fx.src, "ignored/a.txt", "alpha 2");
    let lock = fx.meta().join(LOCK_FILE_NAME);
    let rec = Rec::default();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.before_trust = Some(Box::new(move || fs::remove_file(&lock).unwrap()));
    });
    assert_eq!(out.status, LogStatus::Success, "{out:#?}");
    assert_eq!(manifest_rebuilt_flag(&fx), Some(true), "still untrusted");
    let codes = warning_codes(local_logs(&fx, &s).last().unwrap());
    assert!(
        codes.contains(&"manifest_trust_not_saved".to_string()),
        "{codes:?}"
    );
}

#[test]
fn local_offset_decides_log_names_and_stats_dates() {
    let (fx, mut s) = fixture();
    let offset = time::UtcOffset::from_hms(9, 0, 0).unwrap();
    let rec = Rec::default();
    let out = run_with(&fx, &mut s, Trigger::Manual, &rec, |e| {
        e.local_offset = offset
    });
    assert_eq!(out.status, LogStatus::Success);
    assert_eq!(out.started_at.offset(), offset);
    let local = local_logs(&fx, &s);
    let name = local[0].file_name().unwrap().to_string_lossy().into_owned();
    let stamp = logger::file_stamp(out.started_at);
    assert!(name.starts_with(&stamp[..10]), "{name} vs {stamp}");
    let start = logger::read_summary(&local[0]).unwrap().unwrap().start;
    assert_eq!(start.started_at.offset(), offset);
    let d = last_daily(&fx, &s);
    assert_eq!(d.date, crate::stats::format_date(out.started_at.date()));
}

#[test]
fn run_all_cancel_mid_run_starts_nothing_more() {
    let (fx, mut a) = fixture();
    let src_b = fx.src.with_file_name("src-b");
    fs::create_dir_all(src_b.join(".git")).unwrap();
    put(&src_b, ".gitignore", "*.local\n");
    put(&src_b, "x.local", "b");
    let mut b = setting_for(&src_b, &fx.dest_root, "proj-b");
    first_run(&fx, &mut a);
    first_run(&fx, &mut b);
    put(&fx.src, "ignored/a.txt", "changed");
    put(&fx.src, "ignored/b.txt", "changed");
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    let c2 = e.cancel.clone();
    e.progress = Some(Box::new(move |_p| c2.store(true, Ordering::SeqCst)));
    let outs = run_all(&[a, b], &fx.app, Trigger::Schedule, &mut e);
    drop(e);
    assert_eq!(outs.len(), 1);
    assert_eq!(outs[0].status, LogStatus::Cancelled);
    assert!(!fx.lock_exists());
}

#[test]
fn cleanup_before_the_first_run_is_a_silent_refusal() {
    let (fx, s) = fixture();
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.reason, Some(OutcomeReason::NotBackedUpYet));
    assert!(out.local_log.is_none());
    assert!(daily(&fx, &s).is_empty());
    assert!(!out.should_notify(NotificationLevel::All));
    assert!(!out.should_notify(NotificationLevel::FailuresOnly));
}

#[test]
fn cleanup_never_changes_the_last_backup_state() {
    let (fx, mut s) = fixture();
    first_run(&fx, &mut s);
    let before = last_daily(&fx, &s);
    put(&fx.src, ".gitignore", "ignored/a.txt\n.env*\n");
    let rec = Rec::default();
    let mut e = env(&fx, &rec);
    let out = clean_up_orphans(&s, &fx.app, &mut e);
    drop(e);
    assert_eq!(out.status, LogStatus::Success);
    let after = last_daily(&fx, &s);
    assert_eq!(after.deleted, 1);
    assert_eq!(after.runs, before.runs);
    assert_eq!(after.last_success_at, before.last_success_at);
    assert_eq!(after.last_run_at, before.last_run_at);
    assert_eq!(after.total_files, Some(2));
}

#[test]
fn cleanup_records_need_an_existing_line_and_keep_the_state() {
    use crate::stats::{RunKind, RunRecord, merge};
    let now = OffsetDateTime::now_utc();
    let mut rec = RunRecord {
        setting_id: "s".into(),
        started_at: now,
        ended_at: now,
        status: LogStatus::Success,
        reason: None,
        stop_reason: None,
        counts: Default::default(),
        totals: None,
        kind: RunKind::Cleanup,
    };
    rec.counts.moved_to_deleted = 2;
    let mut lines = Vec::new();
    merge(&mut lines, &rec);
    assert!(lines.is_empty(), "no backup recorded yet");

    // A failed backup yesterday; the cleanup today carries its state.
    let mut backup = rec.clone();
    backup.kind = RunKind::Backup;
    backup.status = LogStatus::Failed;
    backup.counts = Default::default();
    backup.started_at = now - time::Duration::days(1);
    backup.ended_at = backup.started_at;
    merge(&mut lines, &backup);
    merge(&mut lines, &rec);
    assert_eq!(lines.len(), 2);
    let today = &lines[1];
    assert_eq!(today.deleted, 2);
    assert_eq!(today.runs, 0);
    assert_eq!(today.last_status, LogStatus::Failed);
    assert_eq!(today.last_success_at, None);
}

#[test]
fn notify_all_is_a_superset_of_failures_only() {
    let reasons = [
        None,
        Some(OutcomeReason::Disabled),
        Some(OutcomeReason::PreviousRunActive),
        Some(OutcomeReason::Paused),
        Some(OutcomeReason::FirstRunRequired),
        Some(OutcomeReason::EncryptionNotSetUp),
        Some(OutcomeReason::EncryptionKeyMismatch),
        Some(OutcomeReason::EncryptionSetupFailed),
        Some(OutcomeReason::DestinationUnreachable),
        Some(OutcomeReason::LockBusy),
        Some(OutcomeReason::InvalidProjectName),
        Some(OutcomeReason::NameTaken {
            suggested_name: "x".into(),
        }),
        Some(OutcomeReason::ForeignContent {
            suggested_name: "x".into(),
        }),
        Some(OutcomeReason::OwnedByOtherPc {
            owner_host: "x".into(),
        }),
        Some(OutcomeReason::IdentityMissing),
        Some(OutcomeReason::IdentityMismatch),
        Some(OutcomeReason::IdentityCorrupt),
        Some(OutcomeReason::DestinationChanged),
        Some(OutcomeReason::SourceUnavailable),
        Some(OutcomeReason::ManifestUnreadable),
        Some(OutcomeReason::ManifestRebuildFailed),
        Some(OutcomeReason::CancelledByUser),
        Some(OutcomeReason::TooManyDeletions),
        Some(OutcomeReason::InsufficientSpace),
        Some(OutcomeReason::CopierFatal),
        Some(OutcomeReason::NotOverwriteMode),
        Some(OutcomeReason::NotBackedUpYet),
        Some(OutcomeReason::NothingToCleanUp),
        Some(OutcomeReason::SettingNotSaved),
    ];
    let statuses = [
        LogStatus::Success,
        LogStatus::PartialFailure,
        LogStatus::Failed,
        LogStatus::Cancelled,
        LogStatus::Skipped,
    ];
    let (_fx, s) = fixture();
    let now = OffsetDateTime::now_utc();
    for reason in &reasons {
        for status in statuses {
            for threshold in [false, true] {
                let out = RunOutcome {
                    setting_id: s.id,
                    setting_name: s.name.clone(),
                    run_id: "r".into(),
                    trigger: Trigger::Schedule,
                    status,
                    reason: reason.clone(),
                    detail: None,
                    started_at: now,
                    ended_at: now,
                    plan: None,
                    report: None,
                    attention: AttentionFlags {
                        stopped_by_deletion_threshold: threshold,
                        ..Default::default()
                    },
                    setting_update: SettingUpdate::for_setting(&s),
                    local_log: None,
                    dest_log: None,
                    log_errors: Vec::new(),
                };
                let fo = out.should_notify(NotificationLevel::FailuresOnly);
                let all = out.should_notify(NotificationLevel::All);
                assert!(!fo || all, "{reason:?} {status:?}");
                assert!(!out.should_notify(NotificationLevel::None));
                if reason.as_ref().is_some_and(OutcomeReason::is_silent) {
                    assert!(!all, "{reason:?} {status:?}");
                }
                if out.is_user_cancel() && !threshold {
                    assert!(!all, "{reason:?} {status:?}");
                }
            }
        }
    }
}
