//! The app state: the in-memory config, the scheduler and watcher state, the
//! worker's queue, the run flags and the confirmation bridge. Everything the
//! IPC commands and the worker share lives in one [`Backend`], independent of
//! Tauri (the UI is behind [`Ui`]), so that it can be tested.
//!
//! # Lock discipline
//!
//! - **No lock of this struct is held while calling the [`Ui`]**, and the
//!   `Ui` implementation never blocks the caller (the Tauri one posts every
//!   call to the main thread, fire-and-forget). So a thread holding a lock
//!   can never wait for the main thread, and the main thread never waits for
//!   a lock held across UI work (`tests::no_lock_is_held_while_calling_the_ui`).
//! - Locks are short: disk work (watcher start / poll, manifest reads,
//!   scheduler saves aside) happens without `worker.state`, and status
//!   readers use snapshots (`watching`) instead of the watcher lock.
//! - The only nesting: `last_status` is held while the status is computed
//!   (it takes `sched`, `current`, `worker.state`, `config`, `watching`,
//!   `watch_errors`, `warnings` one after another); nothing takes
//!   `last_status` while holding one of those.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gitignored_backup_core::config::{AppSettings, BackupSetting, PassphraseStorage};
use gitignored_backup_core::copier::Progress;
use gitignored_backup_core::crypto::{PassphraseStore, SecretString};
use gitignored_backup_core::dest::{self, Clock, SystemClock};
use gitignored_backup_core::logger::LogStatus;
use gitignored_backup_core::manifest::Manifest;
use gitignored_backup_core::planner::Trigger;
use gitignored_backup_core::runner::{RunEnv, RunGuard, RunOutcome};
use gitignored_backup_core::scheduler::{
    DueRun, Pause, SchedulerState, SchedulerStore, TzProvider, due_runs,
};
use gitignored_backup_core::stats::Totals;
use gitignored_backup_core::watcher::WatchManager;
use serde::Deserialize;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::config_store::ConfigStore;
use crate::confirm::{BridgeHook, CONFIRM_TIMEOUT, ConfirmBridge};
use crate::dto::{
    CurrentWork, PagedLists, RunFinishedEvent, RunProgressEvent, RunStartedEvent, StatusDto,
    WatchErrorDto, WorkKind, fmt_time,
};
use crate::error::{ApiError, ApiResult};
use crate::i18n::{self, Lang};
use crate::queue::{Job, JobQueue};
use crate::restore_flow::RestoreSessions;
use crate::ui::{Ui, emit, events};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Identical skip notifications (same setting, same reason) are shown at
/// most once per this period; every run is still logged.
pub const SKIP_NOTIFY_INTERVAL: time::Duration = time::Duration::hours(1);

/// Shared with the worker thread.
#[derive(Default)]
pub struct WorkerState {
    pub queue: JobQueue,
    /// Re-run the scheduler tick now (config change, resume, after a run).
    pub force_tick: bool,
    /// The OS reported a wake from sleep.
    pub os_wake: bool,
    pub shutdown: bool,
    /// Set by the worker when it has exited.
    pub stopped: bool,
}

#[derive(Default)]
pub struct WorkerSignal {
    pub state: Mutex<WorkerState>,
    pub cv: Condvar,
}

/// The tray "Pause" choices (11.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseKind {
    OneHour,
    RestOfToday,
    UntilResumed,
}

/// Previews kept for paging (`preview_page`).
#[derive(Default)]
pub struct Previews {
    pub items: Vec<(u64, Arc<PagedLists>)>,
}

impl Previews {
    const KEEP: usize = 4;

    pub fn insert(&mut self, id: u64, lists: PagedLists) {
        self.items.push((id, Arc::new(lists)));
        if self.items.len() > Self::KEEP {
            self.items.remove(0);
        }
    }

    pub fn get(&self, id: u64) -> Option<Arc<PagedLists>> {
        self.items
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, l)| Arc::clone(l))
    }
}

/// How the [`Backend`] is set up (the app passes the real things, tests
/// temp folders and fakes).
pub struct BackendOptions {
    pub config_dir: PathBuf,
    pub home: PathBuf,
    pub ui: Arc<dyn Ui>,
    /// `RunGuard::process()` in the app.
    pub guard: &'static RunGuard,
    /// `None`: no OS keychain on this platform.
    pub keychain: Option<Arc<dyn PassphraseStore>>,
    pub tz: Arc<dyn TzProvider + Send + Sync>,
    /// Wall clock (runs, scheduler, logs).
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub confirm_timeout: Duration,
}

impl BackendOptions {
    pub fn new(config_dir: PathBuf, home: PathBuf, ui: Arc<dyn Ui>) -> Self {
        Self {
            config_dir,
            home,
            ui,
            guard: RunGuard::process(),
            keychain: None,
            tz: Arc::new(gitignored_backup_core::scheduler::SystemTz),
            clock: Arc::new(SystemClock),
            confirm_timeout: CONFIRM_TIMEOUT,
        }
    }
}

pub struct Backend {
    pub config_dir: PathBuf,
    pub home: PathBuf,
    pub config: ConfigStore,
    /// Load problems and runtime warnings, shown by the UI (in the status).
    pub warnings: Mutex<Vec<String>>,
    pub sched: Mutex<SchedulerState>,
    sched_store: SchedulerStore,
    /// Used by the worker thread only (start / poll do disk work).
    pub watch: Mutex<WatchManager>,
    /// Snapshot of the watched settings, for status readers.
    pub watching: Mutex<Vec<Uuid>>,
    pub watch_errors: Mutex<BTreeMap<Uuid, String>>,
    /// The run's cancel flag (owned by the app; reset by the worker, under
    /// `worker.state`, when it takes the next piece of work).
    pub cancel: Arc<AtomicBool>,
    /// The tray pause, mirrored for the runner's own pre-check.
    pub paused: Arc<AtomicBool>,
    pub guard: &'static RunGuard,
    pub worker: WorkerSignal,
    pub current: Mutex<Option<CurrentWork>>,
    pub confirm: ConfirmBridge,
    pub confirm_timeout: Duration,
    pub ui: Arc<dyn Ui>,
    pub tz: Arc<dyn TzProvider + Send + Sync>,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub keychain: Option<Arc<dyn PassphraseStore>>,
    /// Manifest totals per setting, read after each run (dashboard).
    pub totals: Mutex<HashMap<Uuid, Totals>>,
    /// New secret-looking files found by unattended runs (dashboard
    /// "Attention"); cleared by a successful manual run.
    pub secrets: Mutex<HashMap<Uuid, usize>>,
    /// When a skip notification was last shown, per (setting, reason).
    skip_notified: Mutex<HashMap<(Uuid, String), OffsetDateTime>>,
    pub restores: Mutex<RestoreSessions>,
    pub previews: Mutex<Previews>,
    pub quitting: AtomicBool,
    last_status: Mutex<Option<StatusDto>>,
    next_id: AtomicU64,
}

/// Limits progress events to about ten per second (the last one of a run
/// always goes through).
pub(crate) struct Throttle {
    every: Duration,
    last: Option<Instant>,
}

impl Throttle {
    pub fn new(every: Duration) -> Self {
        Self { every, last: None }
    }

    pub fn ready(&mut self, force: bool) -> bool {
        let now = Instant::now();
        if force
            || self
                .last
                .is_none_or(|t| now.duration_since(t) >= self.every)
        {
            self.last = Some(now);
            true
        } else {
            false
        }
    }
}

impl Backend {
    /// Loads `config.json` and `scheduler.json` and starts the scheduler
    /// session (`on_app_start`: nothing scheduled runs in the first two
    /// minutes).
    pub fn new(opts: BackendOptions) -> Arc<Self> {
        let (config, mut warnings) = ConfigStore::load(&opts.config_dir);
        let sched_store = SchedulerStore::new(&opts.config_dir);
        let loaded = sched_store.load();
        if let Some(w) = loaded.warning {
            warnings.push(w);
        }
        let mut sched = loaded.state;
        let now = opts.clock.now();
        sched.on_app_start(now);
        let paused = sched.is_paused(now);
        let backend = Arc::new(Self {
            config_dir: opts.config_dir,
            home: opts.home,
            config,
            warnings: Mutex::new(warnings),
            sched: Mutex::new(sched),
            sched_store,
            watch: Mutex::new(WatchManager::new()),
            watching: Mutex::new(Vec::new()),
            watch_errors: Mutex::new(BTreeMap::new()),
            cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(paused)),
            guard: opts.guard,
            worker: WorkerSignal::default(),
            current: Mutex::new(None),
            confirm: ConfirmBridge::default(),
            confirm_timeout: opts.confirm_timeout,
            ui: opts.ui,
            tz: opts.tz,
            clock: opts.clock,
            keychain: opts.keychain,
            totals: Mutex::new(HashMap::new()),
            secrets: Mutex::new(HashMap::new()),
            skip_notified: Mutex::new(HashMap::new()),
            restores: Mutex::new(RestoreSessions::default()),
            previews: Mutex::new(Previews::default()),
            quitting: AtomicBool::new(false),
            last_status: Mutex::new(None),
            next_id: AtomicU64::new(1),
        });
        backend.tick(false);
        backend
    }

    // ------------------------------------------------------------ basics

    pub fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    /// Now in the PC's local offset.
    pub fn local_now(&self) -> OffsetDateTime {
        let now = self.now();
        now.to_offset(self.tz.offset_at(now))
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    /// The display language of backend strings.
    pub fn lang(&self) -> Lang {
        self.config
            .read(|c| i18n::resolve(c.app.language))
            .unwrap_or(Lang::En)
    }

    /// Records a warning (shown in the status). Does not publish (callers
    /// may hold locks); the next status publication carries it.
    pub fn add_warning(&self, w: String) {
        let mut ws = lock(&self.warnings);
        if !ws.contains(&w) {
            ws.push(w);
        }
    }

    pub fn setting(&self, id: Uuid) -> ApiResult<(BackupSetting, AppSettings)> {
        let (s, mut app) = self
            .config
            .read(|c| (c.backup(id).cloned(), c.app.clone()))?;
        // `auto` is resolved here, once, so the text log, notifications and
        // the UI all use the same OS language (core never looks at the OS).
        app.language = i18n::resolve(app.language).as_setting();
        Ok((
            s.ok_or_else(|| ApiError::not_found(format!("setting {id}")))?,
            app,
        ))
    }

    /// The window closed: drop restore sessions (and their unlocked keys)
    /// and previews.
    pub fn clear_sessions(&self) {
        *lock(&self.restores) = RestoreSessions::default();
        *lock(&self.previews) = Previews::default();
    }

    // ------------------------------------------------------------ worker

    /// Queues a manual job. `Ok(false)`: the same job was already waiting.
    pub fn submit(&self, job: Job) -> ApiResult<bool> {
        let added = {
            let mut st = lock(&self.worker.state);
            if st.shutdown || self.quitting.load(Ordering::SeqCst) {
                return Err(ApiError::ShuttingDown);
            }
            let added = st.queue.push(job);
            self.worker.cv.notify_all();
            added
        };
        self.publish_status();
        Ok(added)
    }

    /// Makes the worker run its scheduler tick now.
    pub fn request_tick(&self) {
        let mut st = lock(&self.worker.state);
        st.force_tick = true;
        self.worker.cv.notify_all();
    }

    /// The OS reported a wake from sleep (11.11).
    pub fn report_wake(&self) {
        let mut st = lock(&self.worker.state);
        st.os_wake = true;
        self.worker.cv.notify_all();
    }

    /// Something in `config.json` changed.
    pub fn config_changed(&self) {
        emit(&*self.ui, events::CONFIG_CHANGED, &());
        self.request_tick();
        self.publish_status();
    }

    /// Stops everything for quitting: cancels the run, answers prompts with
    /// `Cancel`, and tells the worker to exit after the current piece of
    /// work (it takes no new work: `shutdown` and `cancel` are set together
    /// under `worker.state`). `false` when quitting had already begun.
    pub fn begin_shutdown(&self) -> bool {
        {
            let mut st = lock(&self.worker.state);
            if self.quitting.swap(true, Ordering::SeqCst) {
                return false;
            }
            self.cancel.store(true, Ordering::SeqCst);
            st.shutdown = true;
            self.worker.cv.notify_all();
        }
        self.confirm.shutdown();
        true
    }

    pub fn is_stopped(&self) -> bool {
        lock(&self.worker.state).stopped
    }

    /// Waits until the worker has exited; `false` on timeout.
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut st = lock(&self.worker.state);
        while !st.stopped {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = self
                .worker
                .cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    // --------------------------------------------------------- scheduler

    fn save_sched(&self, s: &SchedulerState) -> Option<String> {
        if s.read_only {
            return None;
        }
        self.sched_store
            .save(s)
            .err()
            .map(|e| format!("scheduler.json could not be saved: {e}"))
    }

    /// The independent ticker (spec 11.11): `on_tick` once a minute whatever
    /// the worker is doing, so that a long run is not mistaken for a sleep;
    /// a real sleep still leaves a gap, because this thread sleeps too.
    ///
    /// Every caller that feeds `now` to the scheduler (this, [`tick`],
    /// [`next_due`], [`on_wake`]) reads the clock while holding `sched`, so
    /// the scheduler never receives an instant older than one it has already
    /// seen: an earlier, stale `now` would move `on_tick`'s last tick back
    /// and make the next tick look like a long gap (a false wake).
    ///
    /// [`tick`]: Self::tick
    /// [`next_due`]: Self::next_due
    /// [`on_wake`]: Self::on_wake
    pub fn ticker_tick(&self) {
        let mut s = lock(&self.sched);
        let now = self.now();
        s.on_tick(now);
    }

    /// The worker's tick (every minute, and after a wake, a resume, a config
    /// change and every run): keeps the scheduler entries in step with the
    /// settings, expires a finished pause, and (re)starts the watchers. Not
    /// `on_tick`: that is the ticker's job (a post-run tick must not count as
    /// a wake). Nothing is synced or saved while the config is unavailable
    /// (empty settings would drop every scheduler entry).
    pub fn tick(&self, sync_watch: bool) {
        let Ok(settings) = self.config.read(|c| c.backups.clone()) else {
            self.publish_status();
            return;
        };
        let mut warnings = Vec::new();
        {
            let mut s = lock(&self.sched);
            let now = self.now();
            let before = (s.settings.clone(), s.pause);
            s.sync_settings(&settings, now);
            if s.pause.is_some_and(|p| !p.is_active(now)) {
                s.resume();
            }
            self.paused.store(s.is_paused(now), Ordering::SeqCst);
            warnings.extend(s.take_warnings());
            if (s.settings.clone(), s.pause) != before {
                warnings.extend(self.save_sched(&s));
            }
        }
        if sync_watch {
            // Watcher work (folder walks, OS registration) only holds the
            // watcher lock, which only this thread uses.
            let (failed, watching) = {
                let mut w = lock(&self.watch);
                let failed = w.sync(&settings);
                let watching: Vec<Uuid> = settings
                    .iter()
                    .map(|s| s.id)
                    .filter(|id| w.is_watching(*id))
                    .collect();
                (failed, watching)
            };
            *lock(&self.watching) = watching;
            *lock(&self.watch_errors) = failed
                .into_iter()
                .map(|(id, e)| (id, e.to_string()))
                .collect();
        }
        for w in warnings {
            self.add_warning(w);
        }
        self.publish_status();
    }

    pub fn on_wake(&self) {
        let mut s = lock(&self.sched);
        let now = self.now();
        s.on_wake(now);
    }

    /// The first scheduled run due now (none while a run is active).
    pub fn next_due(&self) -> Option<DueRun> {
        if self.guard.is_busy() || self.quitting.load(Ordering::SeqCst) {
            return None;
        }
        let settings = self.config.read(|c| c.backups.clone()).ok()?;
        let mut s = lock(&self.sched);
        let now = self.now();
        due_runs(&settings, &mut s, now, &*self.tz)
            .into_iter()
            .next()
    }

    /// Whether unattended runs may start now (not paused, past the
    /// post-wake / post-start delay).
    pub fn automation_open(&self, now: OffsetDateTime) -> bool {
        let s = lock(&self.sched);
        !s.is_paused(now) && s.not_before().is_none_or(|nb| now >= nb)
    }

    /// Settings whose watch quiet period has passed (nothing while paused or
    /// before `not_before`: the pending change stays).
    pub fn poll_watch(&self) -> Vec<Uuid> {
        // Repository rediscoveries asked for by watch events (11.11): taken
        // under the watcher lock, run without it.
        let jobs = lock(&self.watch).rediscovery_jobs(Instant::now());
        for job in jobs {
            job.run(Instant::now());
        }
        let now = self.now();
        if self.guard.is_busy()
            || self.quitting.load(Ordering::SeqCst)
            || !self.automation_open(now)
        {
            return Vec::new();
        }
        lock(&self.watch)
            .poll(Instant::now())
            .into_iter()
            .map(|d| d.setting_id)
            .collect()
    }

    pub fn pause(&self, kind: PauseKind) {
        let now = self.now();
        let pause = match kind {
            PauseKind::OneHour => Pause::one_hour(now),
            PauseKind::RestOfToday => Pause::rest_of_today(now, &*self.tz),
            PauseKind::UntilResumed => Pause::UntilResumed,
        };
        let w = {
            let mut s = lock(&self.sched);
            s.pause(pause);
            self.paused.store(true, Ordering::SeqCst);
            self.save_sched(&s)
        };
        if let Some(w) = w {
            self.add_warning(w);
        }
        self.publish_status();
    }

    /// "Resume": missed scheduled times run once (after the tick).
    pub fn resume(&self) {
        let w = {
            let mut s = lock(&self.sched);
            s.resume();
            self.paused.store(false, Ordering::SeqCst);
            self.save_sched(&s)
        };
        if let Some(w) = w {
            self.add_warning(w);
        }
        self.request_tick();
        self.publish_status();
    }

    /// The cancel button: stops the current run (and an open prompt). Queued
    /// jobs stay queued: the worker resets the flag, under the same lock,
    /// when it takes the next piece of work.
    pub fn cancel_current(&self) {
        let _st = lock(&self.worker.state);
        self.cancel.store(true, Ordering::SeqCst);
    }

    // ------------------------------------------------------------ status

    fn compute_status(&self) -> StatusDto {
        let now = self.now();
        let (paused, pause, not_before) = {
            let s = lock(&self.sched);
            (
                s.is_paused(now),
                s.pause.filter(|p| p.is_active(now)),
                s.not_before().filter(|nb| *nb > now).map(fmt_time),
            )
        };
        let current = lock(&self.current).clone();
        let queued = lock(&self.worker.state).queue.len();
        let watching = lock(&self.watching).clone();
        let watch_errors = lock(&self.watch_errors)
            .iter()
            .map(|(id, m)| WatchErrorDto {
                setting_id: *id,
                message: m.clone(),
            })
            .collect();
        let mut warnings = lock(&self.warnings).clone();
        if let Some((m, _)) = self.config.error() {
            warnings.insert(0, m);
        }
        StatusDto {
            paused,
            pause,
            not_before,
            current,
            queued,
            watching,
            watch_errors,
            pending_confirmation: self.confirm.pending_id(),
            language: self.lang(),
            warnings,
        }
    }

    pub fn status(&self) -> StatusDto {
        self.compute_status()
    }

    /// Emits `status-changed` (and lets the tray follow) when the status
    /// differs from the last one sent. The status is computed while holding
    /// `last_status`, so two publishers cannot send them out of order.
    pub fn publish_status(&self) {
        let changed = {
            let mut last = lock(&self.last_status);
            let st = self.compute_status();
            if last.as_ref() == Some(&st) {
                None
            } else {
                *last = Some(st.clone());
                Some(st)
            }
        };
        if let Some(st) = changed {
            emit(&*self.ui, events::STATUS, &st);
            self.ui.status_changed(&st);
        }
    }

    pub(crate) fn set_current(
        &self,
        kind: WorkKind,
        setting: Option<&BackupSetting>,
        trigger: Option<Trigger>,
    ) {
        *lock(&self.current) = Some(CurrentWork {
            kind,
            setting_id: setting.map(|s| s.id),
            setting_name: setting.map(|s| s.name.clone()).unwrap_or_default(),
            trigger,
            started_at: fmt_time(self.now()),
        });
        self.publish_status();
    }

    pub(crate) fn clear_current(&self) {
        *lock(&self.current) = None;
        self.publish_status();
    }

    /// Mutexes held right now (lock-discipline tests).
    #[cfg(test)]
    pub fn held_locks(&self) -> Vec<&'static str> {
        fn held<T>(m: &Mutex<T>) -> bool {
            matches!(m.try_lock(), Err(std::sync::TryLockError::WouldBlock))
        }
        let mut out = Vec::new();
        // The bridge's own mutex is never held across a UI call either (see
        // ConfirmBridge::ask); it is left out because test helpers poll it.
        let checks: [(&'static str, bool); 14] = [
            ("config", self.config.is_locked()),
            ("warnings", held(&self.warnings)),
            ("sched", held(&self.sched)),
            ("watch", held(&self.watch)),
            ("watching", held(&self.watching)),
            ("watch_errors", held(&self.watch_errors)),
            ("worker.state", held(&self.worker.state)),
            ("current", held(&self.current)),
            ("totals", held(&self.totals)),
            ("secrets", held(&self.secrets)),
            ("skip_notified", held(&self.skip_notified)),
            ("restores", held(&self.restores)),
            ("previews", held(&self.previews)),
            ("last_status", held(&self.last_status)),
        ];
        for (name, h) in checks {
            if h {
                out.push(name);
            }
        }
        out
    }

    // -------------------------------------------------------------- runs

    /// Builds the [`RunEnv`] of a run and calls `f` with it: the app's
    /// cancel and pause flags, the process guard, throttled progress events,
    /// the confirmation bridge, and the setting patches applied to the config
    /// and saved (never written by the run itself).
    pub(crate) fn with_env<T>(
        &self,
        app: &AppSettings,
        setting_id: Uuid,
        setup_passphrase: Arc<Mutex<Option<SecretString>>>,
        f: impl FnOnce(&mut RunEnv<'_>) -> T,
    ) -> T {
        let now = self.now();
        let mut env = RunEnv::new(
            self.config_dir.clone(),
            crate::locale::host_name(app),
            app.owner_id,
        );
        env.clock = &*self.clock;
        env.local_offset = self.tz.offset_at(now);
        env.cancel = Arc::clone(&self.cancel);
        env.paused = Arc::clone(&self.paused);
        env.guard = self.guard;
        env.app_version = env!("CARGO_PKG_VERSION").to_string();
        let ui = Arc::clone(&self.ui);
        let mut throttle = Throttle::new(Duration::from_millis(100));
        env.progress = Some(Box::new(move |p: Progress<'_>| {
            if throttle.ready(p.actions_done >= p.actions_total) {
                emit(
                    &*ui,
                    events::RUN_PROGRESS,
                    &RunProgressEvent {
                        setting_id,
                        path: p.path.to_string(),
                        op: p.op,
                        bytes_done: p.bytes_done,
                        bytes_total: p.bytes_total,
                        actions_done: p.actions_done,
                        actions_total: p.actions_total,
                    },
                );
            }
        }));
        env.confirm = Box::new(BridgeHook {
            bridge: &self.confirm,
            ui: &*self.ui,
            cancel: Arc::clone(&self.cancel),
            timeout: self.confirm_timeout,
            setup_passphrase,
            on_change: Box::new(|| self.publish_status()),
        });
        env.on_setting_update = Box::new(move |u| {
            let r = self.config.apply_setting_update(u);
            if r.is_ok() {
                self.config_changed();
            }
            r.map(|_| ())
        });
        f(&mut env)
    }

    /// One run of one setting. `None` when the setting is gone.
    pub fn execute_backup(&self, setting_id: Uuid, trigger: Trigger) -> Option<RunOutcome> {
        let (setting, app) = self.setting(setting_id).ok()?;
        self.set_current(WorkKind::Backup, Some(&setting), Some(trigger));
        emit(
            &*self.ui,
            events::RUN_STARTED,
            &RunStartedEvent {
                kind: WorkKind::Backup,
                setting_id,
                setting_name: setting.name.clone(),
                trigger,
            },
        );
        let setup = Arc::new(Mutex::new(None));
        let outcome = self.with_env(&app, setting_id, Arc::clone(&setup), |env| {
            gitignored_backup_core::runner::run_setting(&setting, &app, trigger, env)
        });
        self.after_run(WorkKind::Backup, &setting, &app, &outcome, &setup);
        self.clear_current();
        Some(outcome)
    }

    /// Whether to show the OS notification for `outcome`: the level rule,
    /// and identical skips, and identical failures of unattended runs (same
    /// setting, same reason; e.g. a target with no repository on every
    /// schedule), at most once per [`SKIP_NOTIFY_INTERVAL`].
    fn should_notify(&self, app: &AppSettings, outcome: &RunOutcome) -> bool {
        if !outcome.should_notify(app.notification) {
            return false;
        }
        let repeated_failure = outcome.status == LogStatus::Failed
            && outcome.trigger != gitignored_backup_core::planner::Trigger::Manual;
        if outcome.status != LogStatus::Skipped && !repeated_failure {
            return true;
        }
        let key = (
            outcome.setting_id,
            format!(
                "{:?}:{}",
                outcome.status,
                outcome
                    .reason
                    .as_ref()
                    .map(|r| r.code().to_string())
                    .unwrap_or_default()
            ),
        );
        let now = self.now();
        let mut seen = lock(&self.skip_notified);
        match seen.get(&key) {
            Some(t) if now - *t < SKIP_NOTIFY_INTERVAL => false,
            _ => {
                seen.insert(key, now);
                true
            }
        }
    }

    /// Notification, keychain, dashboard caches and events after a run.
    pub(crate) fn after_run(
        &self,
        kind: WorkKind,
        setting: &BackupSetting,
        app: &AppSettings,
        outcome: &RunOutcome,
        setup: &Mutex<Option<SecretString>>,
    ) {
        let notified = self.should_notify(app, outcome);
        if notified {
            let (title, body) = i18n::notification(i18n::resolve(app.language), outcome);
            self.ui.notify(&title, &body);
        }
        // Encryption was set up in this run: keep the passphrase in the
        // keychain when the setting asks for it (11.13, optional).
        let setup_pass = lock(setup).take();
        if outcome.setting_update.encryption_recipient.is_some()
            && setting.passphrase_storage == PassphraseStorage::Keychain
            && let Some(p) = setup_pass
        {
            match &self.keychain {
                Some(kc) => {
                    if let Err(e) = kc.store_passphrase(setting.id, &p) {
                        self.add_warning(format!(
                            "the passphrase of \"{}\" could not be stored in the keychain: {e}",
                            setting.name
                        ));
                    }
                }
                None => self.add_warning(format!(
                    "the passphrase of \"{}\" was not stored: no OS keychain is available",
                    setting.name
                )),
            }
        }
        if outcome.trigger != Trigger::Manual && !outcome.attention.new_secrets.is_empty() {
            lock(&self.secrets).insert(setting.id, outcome.attention.new_secrets.len());
        } else if outcome.trigger == Trigger::Manual && outcome.status.counts_as_success() {
            lock(&self.secrets).remove(&setting.id);
        }
        if outcome.status != LogStatus::Skipped {
            self.refresh_totals(setting.id);
        }
        emit(
            &*self.ui,
            events::RUN_FINISHED,
            &RunFinishedEvent {
                kind,
                outcome: outcome.clone(),
                notified,
            },
        );
        emit(&*self.ui, events::ATTENTION_CHANGED, &());
        self.publish_status();
    }

    /// Re-reads the manifest totals of a setting (read-only, no lock held
    /// while reading).
    pub fn refresh_totals(&self, id: Uuid) {
        let Ok((s, _)) = self.setting(id) else { return };
        let Some(bid) = s.backup_id else { return };
        let Ok(meta) = dest::meta_dir(&s.dest_root, &s.project_name) else {
            return;
        };
        if let Ok(Some(m)) = Manifest::load(&meta, bid) {
            let totals = Totals {
                files: m.len() as u64,
                bytes: m.iter().map(|e| e.size).fold(0u64, u64::saturating_add),
            };
            lock(&self.totals).insert(id, totals);
        }
    }

    /// "Run all": the enabled settings in list order, each with the latest
    /// copy of its setting; a cancel stops the batch (11.20). The worker has
    /// reset the cancel flag when it took the job.
    pub fn execute_run_all(&self) {
        let ids: Vec<Uuid> = self
            .config
            .read(|c| {
                c.backups
                    .iter()
                    .filter(|s| s.enabled && !s.needs_review)
                    .map(|s| s.id)
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            if self.cancel.load(Ordering::SeqCst) {
                break;
            }
            self.execute_backup(id, Trigger::Manual);
        }
    }

    /// A due scheduled run: marked started / finished in the scheduler state
    /// (saved), as the scheduler module asks.
    pub fn run_scheduled(&self, due: DueRun) {
        let w = {
            let mut s = lock(&self.sched);
            s.mark_started(due.setting_id, self.now());
            self.save_sched(&s)
        };
        self.execute_backup(due.setting_id, due.trigger);
        let w2 = {
            let mut s = lock(&self.sched);
            s.mark_finished(due.setting_id, self.now());
            self.save_sched(&s)
        };
        for w in w.into_iter().chain(w2) {
            self.add_warning(w);
        }
    }

    /// A watch-triggered run. When it cannot happen now (paused, just woke)
    /// or was skipped for a passing reason, the change is counted again so it
    /// is retried after the next quiet period.
    pub fn run_watch(&self, id: Uuid) {
        if !self.automation_open(self.now()) {
            lock(&self.watch).retrigger(id, Instant::now());
            return;
        }
        if let Some(out) = self.execute_backup(id, Trigger::Watch)
            && gitignored_backup_core::watcher::should_retrigger(&out)
        {
            lock(&self.watch).retrigger(id, Instant::now());
        }
    }
}
