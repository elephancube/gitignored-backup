//! Backend tests with the real worker thread, a temp repository and a temp
//! destination (no Tauri, no OS keychain, a fake wall clock).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gitignored_backup_core::config::{self, AppSettings, BackupSetting, Config, Schedule};
use gitignored_backup_core::crypto::{self, MemoryKeychain, PassphraseStore, SecretString};
use gitignored_backup_core::dest::Clock;
use gitignored_backup_core::planner::EncryptionPolicy;
use gitignored_backup_core::restore::{Decisions, Selection};
use gitignored_backup_core::runner::{RunGuard, SettingUpdate};
use gitignored_backup_core::scheduler::SchedulerStore;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::backend::{Backend, BackendOptions, PauseKind, lock};
use crate::confirm::{ConfirmAnswer, ConfirmEvent, ConfirmRequestDto};
use crate::error::{ApiError, ApiResult};
use crate::queue::{Job, Reply};
use crate::ui::{TestUi, events};

const PASS: &str = "correct horse battery staple";

/// A wall clock the test moves by hand.
struct FakeClock(Mutex<OffsetDateTime>);

impl FakeClock {
    fn advance(&self, d: time::Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap()
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    src: PathBuf,
    dest: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("app");
    let dest = tmp.path().join("dest");
    let config = tmp.path().join("config");
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::create_dir_all(&dest).unwrap();
    fs::write(src.join(".gitignore"), ".env\nignored/\n").unwrap();
    fs::write(src.join(".env"), "TOKEN=dummy").unwrap();
    fs::create_dir_all(src.join("ignored")).unwrap();
    fs::write(src.join("ignored/a.txt"), "alpha").unwrap();
    fs::write(src.join("tracked.txt"), "not ignored").unwrap();
    Fx {
        _tmp: tmp,
        src,
        dest,
        config,
    }
}

struct Started {
    b: Arc<Backend>,
    ui: Arc<TestUi>,
    id: Uuid,
    clock: Arc<FakeClock>,
    keychain: Arc<MemoryKeychain>,
}

/// A backend over `fx` with one setting (adjusted by `edit`), its own run
/// guard, a fake clock and an in-memory keychain; the worker is started when
/// `worker` is true. The ticker is not: tests call `ticker_tick` themselves.
fn start_with(fx: &Fx, edit: impl FnOnce(&mut BackupSetting), worker: bool) -> Started {
    let mut setting = BackupSetting::new(&fx.src, &fx.dest);
    edit(&mut setting);
    let id = setting.id;
    let cfg = Config {
        app: AppSettings {
            min_free_bytes: 0,
            ..AppSettings::default()
        },
        backups: vec![setting],
        ..Config::default()
    };
    config::save(&cfg, &fx.config).unwrap();
    let ui = Arc::new(TestUi::default());
    let clock = Arc::new(FakeClock(Mutex::new(OffsetDateTime::now_utc())));
    let keychain = Arc::new(MemoryKeychain::default());
    let mut opts = BackendOptions::new(fx.config.clone(), fx.config.clone(), ui.clone());
    opts.guard = Box::leak(Box::new(RunGuard::new()));
    opts.confirm_timeout = Duration::from_secs(60);
    opts.clock = clock.clone();
    opts.keychain = Some(keychain.clone() as Arc<dyn PassphraseStore>);
    let b = Backend::new(opts);
    if worker {
        crate::worker::spawn(Arc::clone(&b)).unwrap();
    }
    Started {
        b,
        ui,
        id,
        clock,
        keychain,
    }
}

fn start(fx: &Fx) -> (Arc<Backend>, Arc<TestUi>, Uuid) {
    let s = start_with(fx, |_| {}, true);
    (s.b, s.ui, s.id)
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Confirm everything; a passphrase for the encryption setup.
fn agree(e: &ConfirmEvent) -> ConfirmAnswer {
    match e.request {
        ConfirmRequestDto::SetUpEncryption { .. } => {
            serde_json::from_value(serde_json::json!({"kind": "set_up_with", "passphrase": PASS}))
                .unwrap()
        }
        _ => ConfirmAnswer::Confirm,
    }
}

/// Answers prompts with `answer` until the number of `run-finished` events
/// grows beyond `before`. Returns the prompt kinds seen.
fn answer_until_finished(
    b: &Backend,
    ui: &TestUi,
    before: usize,
    mut answer: impl FnMut(&ConfirmEvent) -> ConfirmAnswer,
) -> Vec<String> {
    let mut kinds = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while ui.events_named(events::RUN_FINISHED).len() <= before {
        assert!(Instant::now() < deadline, "the run did not finish");
        if let Some(p) = b.confirm.pending() {
            let a = answer(&p);
            if b.confirm.answer(p.id, a).is_ok() {
                kinds.push(serde_json::to_value(&p.request).unwrap()["kind"].to_string());
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    kinds
}

fn answer_prompts(b: &Backend, ui: &TestUi, mut answer: impl FnMut() -> ConfirmAnswer) -> usize {
    answer_until_finished(b, ui, 0, |_| answer()).len()
}

/// Submits a job with a reply and answers its prompts until it replies.
fn run_job<T>(
    b: &Backend,
    make: impl FnOnce(Reply<T>) -> Job,
    mut answer: impl FnMut(&ConfirmEvent) -> ConfirmAnswer,
) -> ApiResult<T> {
    let (tx, rx) = mpsc::channel();
    b.submit(make(tx)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < deadline, "the job did not reply");
        if let Ok(r) = rx.try_recv() {
            return r;
        }
        if let Some(p) = b.confirm.pending() {
            let _ = b.confirm.answer(p.id, answer(&p));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// A first manual run, everything confirmed.
fn first_run(s: &Started) {
    let before = s.ui.events_named(events::RUN_FINISHED).len();
    s.b.submit(Job::Run { setting_id: s.id }).unwrap();
    answer_until_finished(&s.b, &s.ui, before, agree);
    let last = s.ui.events_named(events::RUN_FINISHED).pop().unwrap();
    assert_eq!(last["outcome"]["status"], "success", "{last:#}");
}

fn stop(b: &Backend) {
    b.begin_shutdown();
    assert!(b.wait_stopped(Duration::from_secs(60)));
}

fn last_finished(ui: &TestUi) -> serde_json::Value {
    ui.events_named(events::RUN_FINISHED)
        .pop()
        .expect("a finished run")
}

// ---------------------------------------------------------------- basics

#[test]
fn manual_first_run_confirms_and_the_run_patch_is_saved() {
    let fx = fixture();
    let (b, ui, id) = start(&fx);
    assert!(!crate::ui::Ui::has_window(&*ui));
    assert!(b.submit(Job::Run { setting_id: id }).unwrap());
    // CreateBackup, then the first-run review.
    let n = answer_prompts(&b, &ui, || ConfirmAnswer::Confirm);
    assert_eq!(n, 2);
    // No window was open: the prompt opened it.
    assert!(ui.shown.load(Ordering::SeqCst) >= 1);
    let finished = ui.events_named(events::RUN_FINISHED);
    assert_eq!(
        finished[0]["outcome"]["status"], "success",
        "{:#}",
        finished[0]
    );
    assert!(!ui.events_named(events::RUN_PROGRESS).is_empty());
    assert_eq!(
        fs::read_to_string(fx.dest.join("app/.env")).unwrap(),
        "TOKEN=dummy"
    );
    // The run's SettingUpdate (backup_id, first_run_done) was applied to the
    // in-memory config and saved; the run itself never wrote config.json.
    let on_disk = config::load(&fx.config).unwrap().config;
    let s = on_disk.backup(id).unwrap();
    assert!(s.backup_id.is_some());
    assert!(s.first_run_done);
    assert_eq!(b.get_setting(id).unwrap(), *s);
    assert!(!ui.events_named(events::CONFIG_CHANGED).is_empty());
    // Totals for the dashboard were read from the manifest.
    let dash = b.dashboard(None, 7).unwrap();
    assert_eq!(dash.summary.total_files, 2);
    assert_eq!(dash.recent.len(), 1);
    let log = dash.recent[0].log.clone().unwrap();
    let page = b
        .read_log(&log.setting_id, &log.file_name, 0, 100, false)
        .unwrap();
    assert!(page.total >= 2);
    stop(&b);
}

#[test]
fn cancelling_the_review_cancels_the_run() {
    let fx = fixture();
    let (b, ui, id) = start(&fx);
    b.submit(Job::Run { setting_id: id }).unwrap();
    let mut first = true;
    answer_prompts(&b, &ui, || {
        // Create the backup, then cancel the review.
        let a = if first {
            ConfirmAnswer::Confirm
        } else {
            ConfirmAnswer::Cancel
        };
        first = false;
        a
    });
    assert_eq!(last_finished(&ui)["outcome"]["status"], "cancelled");
    assert!(!fx.dest.join("app/.env").exists());
    // The backup_id was stored at once (11.10), first_run_done was not.
    let s = config::load(&fx.config).unwrap().config.backups[0].clone();
    assert!(s.backup_id.is_some());
    assert!(!s.first_run_done);
    stop(&b);
}

#[test]
fn closing_the_window_answers_the_prompt_with_cancel() {
    let fx = fixture();
    let (b, ui, id) = start(&fx);
    b.submit(Job::Run { setting_id: id }).unwrap();
    wait_until("the prompt", || b.confirm.pending().is_some());
    // What `on_main_destroyed` does when the window goes away.
    b.confirm.cancel_pending();
    b.clear_sessions();
    wait_until("the run end", || {
        !ui.events_named(events::RUN_FINISHED).is_empty()
    });
    assert_eq!(last_finished(&ui)["outcome"]["status"], "cancelled");
    // Nothing was created at the destination.
    assert_eq!(fs::read_dir(&fx.dest).unwrap().count(), 0);
    stop(&b);
}

#[test]
fn quitting_during_a_prompt_stops_the_worker() {
    let fx = fixture();
    let (b, ui, id) = start(&fx);
    b.submit(Job::Run { setting_id: id }).unwrap();
    // A second job waits behind it.
    b.submit(Job::RunAll).unwrap();
    wait_until("the prompt", || b.confirm.pending().is_some());
    stop(&b);
    let finished = ui.events_named(events::RUN_FINISHED);
    assert_eq!(finished.len(), 1, "the queued job must not start");
    assert_eq!(finished[0]["outcome"]["status"], "cancelled");
    assert!(b.submit(Job::RunAll).is_err());
    assert!(!b.guard.is_busy());
}

#[test]
fn quitting_right_after_submitting_never_starts_a_run_that_succeeds() {
    for _ in 0..10 {
        let fx = fixture();
        let (b, ui, id) = start(&fx);
        b.submit(Job::Run { setting_id: id }).unwrap();
        stop(&b);
        // Either the job never started, or it was cancelled at once.
        for f in ui.events_named(events::RUN_FINISHED) {
            assert_eq!(f["outcome"]["status"], "cancelled");
        }
        assert!(!fx.dest.join("app/.env").exists());
        assert!(b.submit(Job::Run { setting_id: id }).is_err());
    }
}

#[test]
fn run_patches_for_a_moved_setting_are_refused() {
    let fx = fixture();
    let (b, _ui, id) = start(&fx);
    let s = b.get_setting(id).unwrap();
    let update = SettingUpdate {
        setting_id: id,
        dest_root: fx.dest.join("elsewhere"),
        project_name: s.project_name.clone(),
        backup_id: Some(Uuid::new_v4()),
        new_project_name: None,
        first_run_done: Some(true),
        encryption_recipient: None,
    };
    assert!(b.config.apply_setting_update(&update).is_err());
    let on_disk = config::load(&fx.config).unwrap().config;
    assert_eq!(on_disk.backups[0].backup_id, None);

    let update = SettingUpdate {
        dest_root: s.dest_root.clone(),
        ..update
    };
    b.config.apply_setting_update(&update).unwrap();
    let on_disk = config::load(&fx.config).unwrap().config;
    assert_eq!(on_disk.backups[0].backup_id, update.backup_id);
    assert!(on_disk.backups[0].first_run_done);
    // Unknown setting.
    let gone = SettingUpdate {
        setting_id: Uuid::new_v4(),
        ..update
    };
    assert!(b.config.apply_setting_update(&gone).is_err());
    stop(&b);
}

#[test]
fn pause_and_resume_are_saved_and_mirrored() {
    let fx = fixture();
    let (b, ui, _id) = start(&fx);
    b.pause(PauseKind::UntilResumed);
    assert!(b.paused.load(Ordering::SeqCst));
    assert!(b.status().paused);
    let text = fs::read_to_string(fx.config.join("scheduler.json")).unwrap();
    assert!(text.contains("until_resumed"), "{text}");
    b.resume();
    assert!(!b.paused.load(Ordering::SeqCst));
    assert!(!b.status().paused);
    assert!(
        ui.events_named(events::STATUS)
            .iter()
            .any(|s| s["paused"] == true)
    );
    stop(&b);
}

// --------------------------------------------------------- lock discipline

#[test]
fn no_lock_is_held_while_calling_the_ui() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, false);
    s.ui.probe.set(Arc::downgrade(&s.b)).ok().unwrap();
    // Everything on this thread (no worker): any lock held during a UI call
    // is this thread's own, so the probe is exact.
    let b = Arc::clone(&s.b);
    let answering = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut answered = 0;
        while answered < 2 && Instant::now() < deadline {
            if let Some(p) = b.confirm.pending()
                && b.confirm.answer(p.id, ConfirmAnswer::Confirm).is_ok()
            {
                answered += 1;
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    let out =
        s.b.execute_backup(s.id, gitignored_backup_core::planner::Trigger::Manual)
            .unwrap();
    answering.join().unwrap();
    assert_eq!(
        out.status,
        gitignored_backup_core::logger::LogStatus::Success
    );
    s.b.pause(PauseKind::OneHour);
    s.b.resume();
    s.b.tick(true);
    s.b.config_changed();
    s.b.cancel_current();
    s.b.publish_status();
    assert!(s.ui.calls.load(Ordering::SeqCst) > 10);
    let v = s.ui.violations.lock().unwrap().clone();
    assert!(v.is_empty(), "{v:#?}");
}

// ------------------------------------------------------- scheduler / watch

#[test]
fn a_long_run_is_not_mistaken_for_a_wake() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    let started_nb = lock(&s.b.sched).not_before().unwrap();
    // Idle for ten minutes: the ticker ticks every minute.
    for _ in 0..10 {
        s.clock.advance(time::Duration::minutes(1));
        s.b.ticker_tick();
    }
    // A manual run that takes five minutes (its prompt stays open), with
    // the ticker still ticking.
    s.b.submit(Job::Run { setting_id: s.id }).unwrap();
    wait_until("the prompt", || s.b.confirm.pending().is_some());
    for _ in 0..5 {
        s.clock.advance(time::Duration::minutes(1));
        s.b.ticker_tick();
    }
    let p = s.b.confirm.pending().unwrap();
    s.b.confirm.answer(p.id, ConfirmAnswer::Cancel).unwrap();
    wait_until("the run end", || {
        !s.ui.events_named(events::RUN_FINISHED).is_empty()
    });
    // The worker's post-run tick (due_runs -> on_tick), whenever it runs,
    // and the same call made here: neither may count the run as a gap.
    s.b.request_tick();
    s.b.next_due();
    s.b.tick(false);
    assert_eq!(lock(&s.b.sched).not_before(), Some(started_nb));
    assert!(s.b.automation_open(s.b.now()));

    // Control: a real gap (no ticks for five minutes) is a wake.
    s.clock.advance(time::Duration::minutes(5));
    s.b.ticker_tick();
    let nb = lock(&s.b.sched).not_before().unwrap();
    assert_eq!(nb, s.b.now() + time::Duration::minutes(2));
    stop(&s.b);
}

#[test]
fn scheduled_runs_go_through_the_worker_and_are_recorded() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    s.b.config
        .update(|c| {
            c.backup_mut(s.id).unwrap().schedule = Schedule::Hourly { minute: 0 };
            Ok((true, ()))
        })
        .unwrap();
    // Baseline at "now" (what the worker's tick does after a config change).
    s.b.tick(false);
    let before = s.ui.events_named(events::RUN_FINISHED).len();
    // Seventy minutes pass, ticking every minute (no wake): an hourly slot
    // is missed and the setting becomes due.
    for _ in 0..70 {
        s.clock.advance(time::Duration::minutes(1));
        s.b.ticker_tick();
    }
    s.b.request_tick();
    wait_until("the scheduled run", || {
        s.ui.events_named(events::RUN_FINISHED).len() > before
    });
    let f = last_finished(&s.ui);
    assert_eq!(f["outcome"]["trigger"], "schedule");
    assert_eq!(f["outcome"]["status"], "success", "{f:#}");
    // mark_started / mark_finished were saved.
    wait_until("the scheduler save", || {
        SchedulerStore::new(&fx.config)
            .load()
            .state
            .last_scheduled_run(s.id)
            .is_some_and(|t| t >= s.b.now() - time::Duration::minutes(1))
    });
    stop(&s.b);
}

#[test]
fn watch_runs_wait_for_not_before_and_then_run() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    let before = s.ui.events_named(events::RUN_FINISHED).len();
    // Still within two minutes of the start: a watch-due setting does not
    // run (its change would be counted again).
    lock(&s.b.worker.state).queue.push_watch(s.id);
    s.b.request_tick();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.ui.events_named(events::RUN_FINISHED).len(), before);
    // Paused: same.
    for _ in 0..3 {
        s.clock.advance(time::Duration::minutes(1));
        s.b.ticker_tick();
    }
    s.b.pause(PauseKind::UntilResumed);
    lock(&s.b.worker.state).queue.push_watch(s.id);
    s.b.request_tick();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.ui.events_named(events::RUN_FINISHED).len(), before);
    // Resumed and past not_before: it runs with the watch trigger.
    s.b.resume();
    lock(&s.b.worker.state).queue.push_watch(s.id);
    s.b.request_tick();
    wait_until("the watch run", || {
        s.ui.events_named(events::RUN_FINISHED).len() > before
    });
    assert_eq!(last_finished(&s.ui)["outcome"]["trigger"], "watch");
    stop(&s.b);
}

// ------------------------------------------------------------------- jobs

#[test]
fn take_over_job_rewrites_the_owner() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    // This PC now has another owner id: the backup belongs to "another PC".
    let new_owner = Uuid::new_v4();
    s.b.config
        .update(|c| {
            c.app.owner_id = new_owner;
            Ok((true, ()))
        })
        .unwrap();
    let mut kinds = Vec::new();
    let identity = run_job(
        &s.b,
        |reply| Job::TakeOver {
            setting_id: s.id,
            reply,
        },
        |e| {
            kinds.push(serde_json::to_value(&e.request).unwrap()["kind"].clone());
            ConfirmAnswer::Confirm
        },
    )
    .unwrap();
    assert_eq!(identity.owner_id, new_owner);
    assert!(kinds.iter().any(|k| k == "take_over"));
    stop(&s.b);
}

#[test]
fn start_new_backup_job_stores_the_patch() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    let old = s.b.get_setting(s.id).unwrap().backup_id;
    fs::remove_file(fx.dest.join("app/.gitignored-backup/backup.json")).unwrap();
    let setting = run_job(
        &s.b,
        |reply| Job::StartNewBackup {
            setting_id: s.id,
            new_project_name: None,
            reply,
        },
        |_| ConfirmAnswer::Confirm,
    )
    .unwrap();
    assert_ne!(setting.backup_id, old);
    assert!(!setting.first_run_done);
    let on_disk = config::load(&fx.config).unwrap().config;
    assert_eq!(on_disk.backups[0].backup_id, setting.backup_id);
    // Cancelled: an error, nothing changes.
    fs::remove_file(fx.dest.join("app/.gitignored-backup/backup.json")).unwrap();
    let r = run_job(
        &s.b,
        |reply| Job::StartNewBackup {
            setting_id: s.id,
            new_project_name: None,
            reply,
        },
        |_| ConfirmAnswer::Cancel,
    );
    assert!(matches!(r, Err(ApiError::Cancelled)));
    stop(&s.b);
}

#[test]
fn clean_up_job_moves_files_no_longer_in_scope() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    // `ignored/` is no longer ignored: its backup is out of scope.
    fs::write(fx.src.join(".gitignore"), ".env\n").unwrap();
    let out = run_job(
        &s.b,
        |reply| Job::CleanUp {
            setting_id: s.id,
            reply,
        },
        |_| ConfirmAnswer::Confirm,
    )
    .unwrap();
    assert_eq!(
        out.status,
        gitignored_backup_core::logger::LogStatus::Success,
        "{out:?}"
    );
    assert!(!fx.dest.join("app/ignored/a.txt").exists());
    assert!(fx.dest.join("app/.gitignored-backup/deleted").is_dir());
    assert_eq!(last_finished(&s.ui)["kind"], "cleanup");
    stop(&s.b);
}

#[test]
fn restore_job_restores_into_the_target() {
    let fx = fixture();
    let s = start_with(&fx, |_| {}, true);
    first_run(&s);
    fs::remove_file(fx.src.join(".env")).unwrap();
    let opened = s.b.restore_open(Some(s.id), None).unwrap();
    let plan =
        s.b.restore_plan(opened.session_id, Selection::All, None, false)
            .unwrap();
    assert!(plan.counts.write >= 1);
    let report = run_job(
        &s.b,
        |reply| Job::Restore {
            session_id: opened.session_id,
            decisions: Decisions::none(),
            reply,
        },
        |_| ConfirmAnswer::Cancel,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(report.status).unwrap(),
        "success",
        "{report:?}"
    );
    assert_eq!(
        fs::read_to_string(fx.src.join(".env")).unwrap(),
        "TOKEN=dummy"
    );
    // Closing the window drops the session.
    s.b.clear_sessions();
    assert!(
        s.b.restore_plan(opened.session_id, Selection::All, None, false)
            .is_err()
    );
    stop(&s.b);
}

#[test]
fn encryption_setup_stores_the_passphrase_and_it_can_be_changed() {
    let fx = fixture();
    let s = start_with(&fx, |b| b.encryption = EncryptionPolicy::SecretsOnly, true);
    first_run(&s);
    let setting = s.b.get_setting(s.id).unwrap();
    let pin = setting.encryption_recipient.clone().expect("pinned");
    let meta = fx.dest.join("app/.gitignored-backup");
    // Kept in the keychain after the setup (11.13).
    let stored = s.keychain.load_passphrase(s.id).unwrap().expect("stored");
    crypto::unlock_identity_read_only(&meta, Some(&pin), &stored).unwrap();
    // Change it on the worker; the keychain follows.
    let new = "a different long passphrase";
    run_job(
        &s.b,
        |reply| Job::ChangePassphrase {
            setting_id: s.id,
            old: SecretString::from(PASS.to_string()),
            new: SecretString::from(new.to_string()),
            reply,
        },
        |_| ConfirmAnswer::Cancel,
    )
    .unwrap();
    let stored = s.keychain.load_passphrase(s.id).unwrap().unwrap();
    crypto::unlock_identity_read_only(&meta, Some(&pin), &stored).unwrap();
    assert!(
        crypto::unlock_identity_read_only(&meta, Some(&pin), &SecretString::from(PASS.to_string()))
            .is_err()
    );
    // A wrong old passphrase is an error.
    let r = run_job(
        &s.b,
        |reply| Job::ChangePassphrase {
            setting_id: s.id,
            old: SecretString::from(PASS.to_string()),
            new: SecretString::from("yet another passphrase".to_string()),
            reply,
        },
        |_| ConfirmAnswer::Cancel,
    );
    assert!(matches!(r, Err(ApiError::Failed { ref code, .. }) if code == "wrong_passphrase"));
    stop(&s.b);
}

// ----------------------------------------------------------- notifications

#[test]
fn identical_skip_notifications_are_rate_limited() {
    let fx = fixture();
    let s = start_with(&fx, |b| b.dest_root = fx.dest.join("missing"), true);
    let run = |n: usize| {
        s.b.submit(Job::Run { setting_id: s.id }).unwrap();
        wait_until("the skipped run", || {
            s.ui.events_named(events::RUN_FINISHED).len() >= n
        });
        assert_eq!(last_finished(&s.ui)["outcome"]["status"], "skipped");
        last_finished(&s.ui)["notified"].as_bool().unwrap()
    };
    assert!(run(1));
    assert!(
        !run(2),
        "the same skip within an hour is not notified again"
    );
    s.clock.advance(time::Duration::minutes(61));
    assert!(run(3));
    assert_eq!(s.ui.notifications.lock().unwrap().len(), 2);
    stop(&s.b);
}

// ---------------------------------------------------------- config errors

#[test]
fn an_unavailable_config_never_resets_the_scheduler_state() {
    let fx = fixture();
    let s = start_with(&fx, |b| b.schedule = Schedule::DEFAULT_DAILY, false);
    // scheduler.json has an entry for the setting.
    s.b.pause(PauseKind::OneHour);
    let id = s.id;
    drop(s);
    let has_entry = || {
        SchedulerStore::new(&fx.config)
            .load()
            .state
            .settings
            .contains_key(&id)
    };
    assert!(has_entry());
    // config.json becomes unreadable.
    fs::write(fx.config.join("config.json"), "{ not json").unwrap();
    let s = start_with_existing(&fx);
    assert!(s.config.error().is_some());
    s.request_tick();
    thread::sleep(Duration::from_millis(300));
    s.tick(true);
    assert!(has_entry(), "the scheduler entries survive");
    assert!(matches!(
        s.list_settings(),
        Err(ApiError::ConfigUnavailable { .. })
    ));
    assert!(s.status().warnings[0].contains("config"));
    // A run for an unknown setting is a no-op, not a crash.
    s.submit(Job::Run { setting_id: id }).unwrap();
    thread::sleep(Duration::from_millis(200));
    stop(&s);
    // After a restart it is still unavailable (not silently reset).
    let s = start_with_existing(&fx);
    assert!(s.config.error().is_some());
    stop(&s);
}

/// A backend over an existing config folder, with the worker.
fn start_with_existing(fx: &Fx) -> Arc<Backend> {
    let ui = Arc::new(TestUi::default());
    let mut opts = BackendOptions::new(fx.config.clone(), fx.config.clone(), ui);
    opts.guard = Box::leak(Box::new(RunGuard::new()));
    let b = Backend::new(opts);
    crate::worker::spawn(Arc::clone(&b)).unwrap();
    b
}
