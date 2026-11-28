//! File change watching (ch.9, 11.11). Default OFF per setting.
//!
//! The target folder is watched recursively with the `notify` crate (native
//! backends only: ReadDirectoryChangesW on Windows, FSEvents on macOS). Only
//! changes to **ignored files that would be backed up** count
//! ([`scanner::TargetMatcher`]: each path is judged by the `PathMatcher` of
//! the deepest repository holding it, with the same `.gitignore` /
//! exclusion rules as a scan; paths outside every repository never count);
//! `.git/`, our own `*.gbtmp` temp files and the reserved
//! `.gitignored-backup/` folder never count. A changed `.gitignore` (or
//! `.git/info/exclude`) reloads the rules and counts as a change, because
//! files may have become ignored. A `.git` created, removed or renamed
//! under the target (not inside the exclusions or an ignored folder), a
//! repository moved in, and a folder that appears, moves or vanishes outside
//! the repositories (or holds one) request a rediscovery; it counts as a
//! change only when the set of repositories really changed.
//!
//! A relevant change starts / extends a quiet period ([`Debouncer`]); when it
//! has passed (default 5 minutes) the setting is *due*. Lost events (buffer
//! overflow, `Rescan` notices, watcher errors) count as a change too: the run
//! rescans the whole folder anyway, so the safe side costs nothing.
//!
//! # Driving it from the app
//!
//! - After start and after every config change:
//!   [`WatchManager::sync`] with the current settings (starts watchers for
//!   `watch && automation_active()`, stops the others, restarts changed
//!   ones). It returns the settings that could not be watched (folder
//!   missing...); call it again later (e.g. once a minute) to retry.
//! - Every few seconds (or at [`WatchManager::next_deadline`]) when no run is
//!   active and the app is not paused: [`WatchManager::poll`]. Run each due
//!   setting with `run_setting(.., Trigger::Watch, ..)`; the deletion
//!   threshold aborts such a run (11.6 / 11.9 / 11.20).
//! - Do not start watch-due runs before `SchedulerState::not_before()` (the
//!   2 minutes after a wake or app start): the network may not be back yet.
//!   Call `SchedulerState::on_tick` on every tick so a suspended process
//!   counts as woken even if the OS notification was missed.
//! - Regularly (e.g. with `poll`): [`WatchManager::rediscovery_jobs`] under
//!   the manager's lock, then [`PendingRediscovery::run`] each without it
//!   (discovery only, no scan; at most once per [`REDISCOVERY_INTERVAL`]
//!   per setting). While a target has no repository, `poll` returns nothing
//!   for it.
//! - A run that was skipped or could not start (see [`should_retrigger`]:
//!   destination unreachable, lock busy, another run active, paused): call
//!   [`WatchManager::retrigger`] so it is tried again after the quiet period.
//!   While the app is paused, simply do not poll: the pending state stays.
//! - A watcher can die (the OS reported an error, the watched folder itself
//!   was removed or renamed). [`WatchDue::dead`] says so and the pending
//!   change is kept; the next [`WatchManager::sync`] restarts it (counting
//!   one change, since events may have been lost).
//! - The watchers run on notify's own thread; they only lock a small mutex
//!   and never block on the run.

mod debounce;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use uuid::Uuid;

use crate::config::BackupSetting;
use crate::dest;
use crate::runner::{OutcomeReason, RunOutcome};
use crate::scanner::{PathClass, Rediscovery, ScanError, ScanOptions, TargetMatcher};

pub use debounce::Debouncer;

#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("cannot read the ignore rules: {0}")]
    Rules(#[from] ScanError),
    #[error("cannot watch the folder: {0}")]
    Notify(#[from] notify::Error),
}

/// A setting whose quiet period has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchDue {
    pub setting_id: Uuid,
    /// Events were lost since the last run (informational: the run rescans).
    pub rescan_needed: bool,
    /// The watcher died; call [`WatchManager::sync`] to restart it.
    pub dead: bool,
}

/// Whether a watch-triggered run that ended like `outcome` should be
/// retried after the next quiet period ([`WatchManager::retrigger`]): the
/// run did not happen for a reason that goes away (destination
/// unreachable, lock held by another PC, another run active, paused).
/// Anything else (success, failure, threshold abort) consumed the change.
pub fn should_retrigger(outcome: &RunOutcome) -> bool {
    matches!(
        outcome.reason,
        Some(
            OutcomeReason::DestinationUnreachable
                | OutcomeReason::LockBusy
                | OutcomeReason::PreviousRunActive
                | OutcomeReason::Paused
        )
    )
}

/// State shared with notify's callback thread.
struct Shared {
    matcher: TargetMatcher,
    debouncer: Debouncer,
    /// The OS reported an error or the root vanished: no more reliable
    /// events until restarted.
    dead: bool,
    /// When the last rediscovery started (rate limit).
    last_rediscovery: Option<Instant>,
}

/// At most one rediscovery per setting in this period; requests coalesce.
pub const REDISCOVERY_INTERVAL: Duration = Duration::from_secs(30);

fn lock(m: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a watcher was started with, to detect changes in `sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchConfig {
    target: std::path::PathBuf,
    options: ScanOptions,
    wait: Duration,
}

struct Watch {
    // Dropping the watcher stops it. `None` only in tests (events are fed
    // by hand).
    _watcher: Option<RecommendedWatcher>,
    shared: Arc<Mutex<Shared>>,
    config: WatchConfig,
}

/// Windows may hand out 8.3 short names (`PROGRA~1`) in events; the ignore
/// rules are written with long names. Resolves the longest existing part of
/// `path` to its long form. Other systems: unchanged.
#[cfg(windows)]
fn long_path(path: &Path) -> std::path::PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

    fn long_of(p: &Path) -> Option<PathBuf> {
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buf = vec![0u16; 1024];
        loop {
            // SAFETY: `wide` is NUL-terminated and `buf` has `len` units.
            let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
            match n as usize {
                0 => return None,
                n if n < buf.len() => {
                    return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
                }
                n => buf.resize(n + 1, 0),
            }
        }
    }

    let has_tilde = path
        .components()
        .any(|c| c.as_os_str().to_string_lossy().contains('~'));
    if !has_tilde {
        return path.to_path_buf();
    }
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cur = path;
    loop {
        if let Some(mut long) = long_of(cur) {
            long.extend(rest.iter().rev());
            return long;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(not(windows))]
fn long_path(path: &Path) -> std::path::PathBuf {
    path.to_path_buf()
}

/// Marks the watcher as dead and counts one change (events may be lost).
fn die(shared: &mut Shared, now: Instant) {
    shared.dead = true;
    shared.debouncer.on_overflow(now);
}

/// A folder that appeared, moved, or vanished may hold ignored files that no
/// event names (a renamed `config/` with its `.env`). True when `path` is a
/// folder event worth a run: a new / renamed folder (it exists), a removed
/// folder, or a removed / renamed path of unknown kind whose name has no
/// extension (it may have been a folder; a name with an extension is a file
/// and the ignore rules already judged it).
fn folder_event(kind: &EventKind, path: &Path, is_dir: Option<bool>) -> bool {
    let renamed = matches!(kind, EventKind::Modify(ModifyKind::Name(_)));
    match (kind, is_dir) {
        (EventKind::Create(_), Some(true)) => true,
        (_, Some(true)) => renamed,
        (EventKind::Remove(notify::event::RemoveKind::Folder), _) => true,
        (EventKind::Remove(_), None) | (EventKind::Modify(ModifyKind::Name(_)), None) => path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| !n.contains('.')),
        _ => false,
    }
}

/// Feeds one OS event into the matcher and the debouncer. Free of the OS so
/// that tests can call it with synthetic events.
fn process_event(shared: &mut Shared, result: notify::Result<Event>, now: Instant) {
    let ev = match result {
        Ok(ev) => ev,
        Err(_) => return die(shared, now),
    };
    if ev.need_rescan() {
        shared.debouncer.on_overflow(now);
        return;
    }
    if matches!(ev.kind, EventKind::Access(_)) {
        return;
    }
    let gone = matches!(
        ev.kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    for raw in &ev.paths {
        let path = long_path(raw);
        let path = path.as_path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(dest::is_temp_name)
        {
            continue;
        }
        if gone && shared.matcher.is_root(path) {
            // The watched folder itself was removed or renamed.
            die(shared, now);
            continue;
        }
        let is_dir = std::fs::symlink_metadata(path).ok().map(|m| m.is_dir());
        let structural = matches!(
            ev.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        if structural && shared.matcher.is_repo_marker(path) {
            // A repository may have appeared, vanished or moved: find them
            // again later (rate-limited, off this thread). Only a real
            // change of the repository set counts (`Rediscovery::run`).
            shared.matcher.request_rediscovery();
            continue;
        }
        match shared.matcher.classify(path, is_dir) {
            PathClass::Relevant => shared.debouncer.on_change(now),
            PathClass::IgnoreRules => {
                shared.matcher.invalidate();
                shared.debouncer.on_change(now);
            }
            PathClass::InfoExclude => {
                shared.matcher.reload();
                shared.debouncer.on_change(now);
            }
            PathClass::Irrelevant => {
                if folder_event(&ev.kind, path, is_dir)
                    && shared.matcher.folder_changed(path, is_dir)
                {
                    // A moved-in folder can bring `.gitignore` files.
                    shared.matcher.invalidate();
                    shared.debouncer.on_change(now);
                }
            }
        }
    }
}

/// A rediscovery taken from [`WatchManager::rediscovery_jobs`].
pub struct PendingRediscovery {
    shared: Arc<Mutex<Shared>>,
    job: Rediscovery,
}

impl PendingRediscovery {
    /// Finds the repositories without holding any lock, then swaps the
    /// result in. A changed repository set counts as a change; a failure
    /// (the target vanished) kills the watch (`sync` restarts it).
    pub fn run(self, now: Instant) {
        let result = self.job.run();
        let mut s = lock(&self.shared);
        match result {
            Ok(set) => {
                if s.matcher.apply(set) {
                    s.debouncer.on_change(now);
                }
            }
            Err(_) => die(&mut s, now),
        }
    }
}

/// The watchers of all settings.
#[derive(Default)]
pub struct WatchManager {
    watches: BTreeMap<Uuid, Watch>,
}

impl WatchManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts watching `setting.target_folder` with the setting's quiet
    /// period (`watch_delay_minutes`), replacing an existing watcher of the
    /// setting. Does not check `setting.watch` / `automation_active()`;
    /// [`sync`](Self::sync) does.
    pub fn start(&mut self, setting: &BackupSetting) -> Result<(), WatchError> {
        let wait = Duration::from_secs(u64::from(setting.watch_delay_minutes) * 60);
        self.start_with_wait(setting, wait)
    }

    /// [`start`](Self::start) with an explicit quiet period (tests).
    pub fn start_with_wait(
        &mut self,
        setting: &BackupSetting,
        wait: Duration,
    ) -> Result<(), WatchError> {
        let options = setting.scan_options();
        let shared = Arc::new(Mutex::new(Shared {
            matcher: TargetMatcher::new(&setting.target_folder, &options)?,
            debouncer: Debouncer::new(wait),
            dead: false,
            last_rediscovery: None,
        }));
        let cb = Arc::clone(&shared);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            process_event(&mut lock(&cb), res, Instant::now());
        })?;
        watcher.watch(Path::new(&setting.target_folder), RecursiveMode::Recursive)?;
        self.watches.insert(
            setting.id,
            Watch {
                _watcher: Some(watcher),
                shared,
                config: WatchConfig {
                    target: setting.target_folder.clone(),
                    options,
                    wait,
                },
            },
        );
        Ok(())
    }

    /// A watch without an OS watcher: tests feed events with
    /// `process_event`, so nothing arrives behind their back.
    #[cfg(test)]
    pub(crate) fn start_unwatched(
        &mut self,
        setting: &BackupSetting,
        wait: Duration,
    ) -> Result<(), WatchError> {
        let options = setting.scan_options();
        let shared = Arc::new(Mutex::new(Shared {
            matcher: TargetMatcher::new(&setting.target_folder, &options)?,
            debouncer: Debouncer::new(wait),
            dead: false,
            last_rediscovery: None,
        }));
        self.watches.insert(
            setting.id,
            Watch {
                _watcher: None,
                shared,
                config: WatchConfig {
                    target: setting.target_folder.clone(),
                    options,
                    wait,
                },
            },
        );
        Ok(())
    }

    /// Stops watching a setting (its pending state is dropped).
    pub fn stop(&mut self, id: Uuid) {
        self.watches.remove(&id);
    }

    pub fn stop_all(&mut self) {
        self.watches.clear();
    }

    pub fn is_watching(&self, id: Uuid) -> bool {
        self.watches.contains_key(&id)
    }

    /// Brings the watchers in line with `settings`: watching exactly those
    /// with `watch && automation_active()`; a watcher whose folder, scan
    /// options or quiet period changed is restarted (pending state lost); a
    /// dead watcher is restarted with one pending change.
    /// Returns the settings that could not be watched.
    pub fn sync(&mut self, settings: &[BackupSetting]) -> Vec<(Uuid, WatchError)> {
        let wanted: Vec<&BackupSetting> = settings
            .iter()
            .filter(|s| s.watch && s.automation_active())
            .collect();
        self.watches
            .retain(|id, _| wanted.iter().any(|s| s.id == *id));
        let mut failed = Vec::new();
        for s in wanted {
            let wait = Duration::from_secs(u64::from(s.watch_delay_minutes) * 60);
            let (same, was_dead) = self.watches.get(&s.id).map_or((false, false), |w| {
                let dead = lock(&w.shared).dead;
                (
                    !dead
                        && w.config.target == s.target_folder
                        && w.config.options == s.scan_options()
                        && w.config.wait == wait,
                    dead,
                )
            });
            if same {
                continue;
            }
            match self.start(s) {
                // A dead watcher lost events: the restarted one starts with
                // a pending change (safe side; the run rescans).
                Ok(()) if was_dead => {
                    if let Some(w) = self.watches.get(&s.id) {
                        lock(&w.shared).debouncer.on_overflow(Instant::now());
                    }
                }
                Ok(()) => {}
                Err(e) => failed.push((s.id, e)),
            }
        }
        failed
    }

    /// The settings whose quiet period has passed. Each is returned once per
    /// pending change.
    pub fn poll(&self, now: Instant) -> Vec<WatchDue> {
        let mut due = Vec::new();
        for (id, w) in &self.watches {
            let mut s = lock(&w.shared);
            // A linked worktree's `info/exclude` is outside the watched
            // folder: no event reports it, so check it here (one stat).
            if s.matcher.reload_if_info_exclude_changed() {
                s.debouncer.on_change(now);
            }
            if s.debouncer.poll(now) {
                // The last discovery found no repository: nothing to back
                // up, so no run (it would fail); a new repository is found
                // by a rediscovery, which counts a change then.
                if !s.dead && s.matcher.repo_count() == 0 {
                    s.debouncer.take_rescan_needed();
                    continue;
                }
                due.push(WatchDue {
                    setting_id: *id,
                    rescan_needed: s.debouncer.take_rescan_needed(),
                    dead: s.dead,
                });
            }
        }
        due
    }

    /// Settings whose watcher died (restart them with [`sync`](Self::sync)).
    pub fn dead(&self) -> Vec<Uuid> {
        self.watches
            .iter()
            .filter(|(_, w)| lock(&w.shared).dead)
            .map(|(id, _)| *id)
            .collect()
    }

    /// The rediscoveries due at `now` (requested by events, at most one per
    /// setting per [`REDISCOVERY_INTERVAL`]). Take them under the lock of
    /// the manager (cheap), then [`PendingRediscovery::run`] each without it.
    pub fn rediscovery_jobs(&self, now: Instant) -> Vec<PendingRediscovery> {
        let mut jobs = Vec::new();
        for w in self.watches.values() {
            let mut s = lock(&w.shared);
            let ready = s
                .last_rediscovery
                .is_none_or(|t| now.saturating_duration_since(t) >= REDISCOVERY_INTERVAL);
            if s.matcher.needs_rediscovery() && ready && !s.dead {
                s.last_rediscovery = Some(now);
                jobs.push(PendingRediscovery {
                    shared: Arc::clone(&w.shared),
                    job: s.matcher.rediscovery(),
                });
            }
        }
        jobs
    }

    /// Earliest instant at which [`poll`](Self::poll) can return something
    /// or a rediscovery is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.watches
            .values()
            .filter_map(|w| {
                let s = lock(&w.shared);
                let rediscover = s.matcher.needs_rediscovery().then(|| {
                    s.last_rediscovery
                        .map_or_else(Instant::now, |t| t + REDISCOVERY_INTERVAL)
                });
                [s.debouncer.deadline(), rediscover]
                    .into_iter()
                    .flatten()
                    .min()
            })
            .min()
    }

    /// Counts a change at `now` for `id` (a due run that could not start).
    pub fn retrigger(&self, id: Uuid, now: Instant) {
        if let Some(w) = self.watches.get(&id) {
            lock(&w.shared).debouncer.on_change(now);
        }
    }
}
