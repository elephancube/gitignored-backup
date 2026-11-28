//! The single background worker thread: executes every run one after another
//! (manual jobs, due scheduled runs, watch-triggered runs; see
//! [`crate::queue`]) and drives the scheduler and the watchers as the
//! `scheduler` / `watcher` module docs describe:
//!
//! - a tick every minute, and right away after a wake, a resume, a config
//!   change and every run: `sync_settings`, the pause expiry, and
//!   `WatchManager::sync` (which also retries folders that could not be
//!   watched and restarts dead watchers);
//! - `due_runs` on each tick when idle; each due run is `mark_started`, run,
//!   `mark_finished` and saved, and the list is recomputed after it;
//! - `WatchManager::poll` every few seconds when idle, not paused and past
//!   `not_before`; a watch run skipped for a passing reason is retriggered.
//!
//! `on_tick` (wake detection by a gap between ticks) is driven by a separate
//! ticker thread ([`spawn_ticker`]) that keeps ticking while a run is going,
//! so a long run is never mistaken for a sleep.
//!
//! Taking the next piece of work happens under `worker.state`: the shutdown
//! flag is checked and the cancel flag reset there, so a cancel or a quit
//! racing with the start of a job is never lost, and no new work starts once
//! quitting has begun. Disk work (due list, watcher poll) is done before that
//! lock is taken.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gitignored_backup_core::config::BackupSetting;
use gitignored_backup_core::runner::{
    ForgetRepoError, NewBackupError, TakeOverError, clean_up_orphans, forget_repository,
    start_new_backup, take_over_setting,
};
use uuid::Uuid;

use crate::backend::{Backend, lock};
use crate::dto::{RunStartedEvent, WorkKind};
use crate::error::{ApiError, ApiResult};
use crate::queue::{Job, Work, next_work};
use crate::ui::{emit, events};

/// Scheduler tick interval (11.11: "about once a minute").
pub const TICK: Duration = Duration::from_secs(60);
/// Watcher poll interval.
pub const WATCH_POLL: Duration = Duration::from_secs(5);

pub fn spawn(backend: Arc<Backend>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("backup-worker".into())
        .spawn(move || run(&backend))
}

/// The ticker thread: [`Backend::ticker_tick`] every `interval` until
/// quitting. It sleeps through a system sleep like everything else, so the
/// first tick after a wake sees the gap.
pub fn spawn_ticker(backend: Arc<Backend>, interval: Duration) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("scheduler-ticker".into())
        .spawn(move || {
            let mut next = Instant::now() + interval;
            while !backend.quitting.load(Ordering::SeqCst) {
                let now = Instant::now();
                if now >= next {
                    backend.ticker_tick();
                    next = now + interval;
                }
                std::thread::sleep(
                    next.saturating_duration_since(now)
                        .min(Duration::from_millis(500)),
                );
            }
        })
}

/// The worker loop. Returns when [`Backend::begin_shutdown`] was called (after
/// the current piece of work, which the cancel flag stops quickly).
pub fn run(backend: &Backend) {
    let mut next_tick = Instant::now();
    let mut next_poll = Instant::now() + WATCH_POLL;
    loop {
        let (forced, woke, has_jobs) = {
            let mut st = lock(&backend.worker.state);
            loop {
                if st.shutdown {
                    // Callers waiting on queued jobs get `ShuttingDown` when
                    // their reply channel is dropped here.
                    drop(st.queue.drain());
                    st.stopped = true;
                    backend.worker.cv.notify_all();
                    return;
                }
                let now = Instant::now();
                if st.queue.has_jobs()
                    || st.force_tick
                    || st.os_wake
                    || now >= next_tick
                    || now >= next_poll
                {
                    break;
                }
                let wait = next_tick.min(next_poll).saturating_duration_since(now);
                st = backend
                    .worker
                    .cv
                    .wait_timeout(st, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            (
                std::mem::take(&mut st.force_tick),
                std::mem::take(&mut st.os_wake),
                st.queue.has_jobs(),
            )
        };
        // No `now` is captured here: the scheduler calls read the clock under
        // their lock (a stale instant would look like a gap to the ticker).
        if woke {
            backend.on_wake();
        }
        let tick = forced || woke || Instant::now() >= next_tick;
        if tick {
            backend.tick(true);
            next_tick = Instant::now() + TICK;
        }
        let poll = Instant::now() >= next_poll;
        if poll {
            next_poll = Instant::now() + WATCH_POLL;
        }
        // Disk work without `worker.state`.
        let due = if tick && !has_jobs {
            backend.next_due()
        } else {
            None
        };
        let polled = if poll && !has_jobs && due.is_none() {
            backend.poll_watch()
        } else {
            Vec::new()
        };
        let work = {
            let mut st = lock(&backend.worker.state);
            if st.shutdown {
                // Polled changes stay pending in the watcher; nothing starts.
                continue;
            }
            for id in polled {
                st.queue.push_watch(id);
            }
            let work = next_work(&mut st.queue, || due, Vec::new);
            if work.is_some() {
                // A new piece of work starts with a clear cancel flag (a
                // "Run all" batch keeps it for its whole length).
                backend.cancel.store(false, Ordering::SeqCst);
            }
            work
        };
        let Some(work) = work else { continue };
        backend.publish_status();
        match work {
            Work::Job(job) => execute_job(backend, job),
            Work::Scheduled(due) => backend.run_scheduled(due),
            Work::Watch(id) => backend.run_watch(id),
        }
        // Recompute the due list after every run (it stays correct when the
        // settings changed meanwhile).
        backend.request_tick();
    }
}
fn take_over_error(e: TakeOverError) -> ApiError {
    let code = match &e {
        TakeOverError::Cancelled => return ApiError::Cancelled,
        TakeOverError::PreviousRunActive => return ApiError::Busy,
        TakeOverError::NoBackupId => "no_backup_id",
        TakeOverError::NotTakeable(_) => "not_takeable",
        TakeOverError::LockBusy(_) => "lock_busy",
        TakeOverError::DestinationChanged(_) => "destination_changed",
        TakeOverError::Destination(_) => "destination",
    };
    ApiError::failed(code, e)
}

fn forget_repo_error(e: ForgetRepoError) -> ApiError {
    let code = match &e {
        ForgetRepoError::PreviousRunActive => return ApiError::Busy,
        ForgetRepoError::NoBackupId => "no_backup_id",
        ForgetRepoError::NotAvailable(_) => "unreachable",
        ForgetRepoError::LockBusy(_) => "lock_busy",
        ForgetRepoError::DestinationChanged(_) => "destination_changed",
        ForgetRepoError::Manifest(_) => "manifest",
        ForgetRepoError::Destination(_) => "destination",
    };
    ApiError::failed(code, e)
}

fn new_backup_error(e: NewBackupError) -> ApiError {
    let code = match &e {
        NewBackupError::Cancelled => return ApiError::Cancelled,
        NewBackupError::PreviousRunActive => return ApiError::Busy,
        NewBackupError::InvalidProjectName(_) => "invalid_project_name",
        NewBackupError::NameTaken { .. } => "name_taken",
        NewBackupError::NotInPlace(_) => "not_in_place",
        NewBackupError::Unreachable(_) => "unreachable",
        NewBackupError::LockBusy(_) => "lock_busy",
        NewBackupError::DestinationChanged(_) => "destination_changed",
    };
    ApiError::failed(code, e)
}

/// Runs one manual job; jobs with a reply always send one.
pub fn execute_job(backend: &Backend, job: Job) {
    match job {
        Job::Run { setting_id } => {
            backend.execute_backup(setting_id, gitignored_backup_core::planner::Trigger::Manual);
        }
        Job::RunAll => backend.execute_run_all(),
        Job::TakeOver { setting_id, reply } => {
            let r = with_setting(backend, setting_id, WorkKind::TakeOver, |s, app, setup| {
                backend
                    .with_env(app, s.id, setup, |env| take_over_setting(s, env))
                    .map_err(take_over_error)
            });
            let _ = reply.send(r);
        }
        Job::StartNewBackup {
            setting_id,
            new_project_name,
            reply,
        } => {
            let r = with_setting(backend, setting_id, WorkKind::NewBackup, |s, app, setup| {
                let update = backend
                    .with_env(app, s.id, setup, |env| {
                        start_new_backup(s, new_project_name.as_deref(), env)
                    })
                    .map_err(new_backup_error)?;
                // Stored before the next run (11.20).
                backend
                    .config
                    .apply_setting_update(&update)
                    .map_err(|e| ApiError::failed("setting_not_saved", e))?;
                backend.config_changed();
                backend.setting(s.id).map(|(s, _)| s)
            });
            let _ = reply.send(r);
        }
        Job::ForgetRepository {
            setting_id,
            repo_path,
            reply,
        } => {
            let r = with_setting(
                backend,
                setting_id,
                WorkKind::ForgetRepository,
                |s, app, setup| {
                    backend
                        .with_env(app, s.id, setup, |env| {
                            forget_repository(s, env, &repo_path)
                        })
                        .map_err(forget_repo_error)
                },
            );
            let _ = reply.send(r);
        }
        Job::CleanUp { setting_id, reply } => {
            let r = with_setting(backend, setting_id, WorkKind::Cleanup, |s, app, setup| {
                emit(
                    &*backend.ui,
                    events::RUN_STARTED,
                    &RunStartedEvent {
                        kind: WorkKind::Cleanup,
                        setting_id: s.id,
                        setting_name: s.name.clone(),
                        trigger: gitignored_backup_core::planner::Trigger::Manual,
                    },
                );
                let out = backend.with_env(app, s.id, Arc::clone(&setup), |env| {
                    clean_up_orphans(s, app, env)
                });
                backend.after_run(WorkKind::Cleanup, s, app, &out, &setup);
                Ok(out)
            });
            let _ = reply.send(r);
        }
        Job::Restore {
            session_id,
            decisions,
            reply,
        } => {
            let r = backend.restore_execute(session_id, &decisions);
            let _ = reply.send(r);
        }
        Job::ChangePassphrase {
            setting_id,
            old,
            new,
            reply,
        } => {
            let r = with_setting(
                backend,
                setting_id,
                WorkKind::ChangePassphrase,
                |s, app, _| backend.change_passphrase(s, app, &old, &new),
            );
            let _ = reply.send(r);
        }
    }
}

type Setup = Arc<std::sync::Mutex<Option<gitignored_backup_core::crypto::SecretString>>>;

/// Loads the setting, marks the worker busy with `kind`, calls `f`.
fn with_setting<T>(
    backend: &Backend,
    setting_id: Uuid,
    kind: WorkKind,
    f: impl FnOnce(&BackupSetting, &gitignored_backup_core::config::AppSettings, Setup) -> ApiResult<T>,
) -> ApiResult<T> {
    let (setting, app) = backend.setting(setting_id)?;
    backend.set_current(kind, Some(&setting), None);
    let r = f(&setting, &app, Arc::new(std::sync::Mutex::new(None)));
    backend.clear_current();
    r
}
