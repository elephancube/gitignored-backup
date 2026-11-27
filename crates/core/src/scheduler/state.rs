//! Scheduler state: what survives a restart (`scheduler.json`) and what
//! only lives for one app session.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::tz::{TzProvider, resolve_local, to_local};
use crate::config::{BackupSetting, Schedule};
use crate::dest;

/// Version of the `scheduler.json` format.
pub const STATE_VERSION: u32 = 1;

/// Delay after the PC wakes (and after the app starts) before scheduled
/// runs may start, so that the network / NAS can reconnect (11.11).
pub const WAKE_DELAY: Duration = Duration::minutes(2);

/// The tray pause (11.11). App-wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pause {
    /// Until an instant ("1 hour", "Rest of today").
    Until {
        #[serde(with = "time::serde::rfc3339")]
        until: OffsetDateTime,
    },
    /// Until the user resumes. Also what an unknown (future) kind of pause
    /// reads as: the safe side is to stay paused.
    #[serde(other)]
    UntilResumed,
}

impl Pause {
    /// "1 hour".
    pub fn one_hour(now: OffsetDateTime) -> Self {
        Pause::Until {
            until: now + Duration::hours(1),
        }
    }

    /// "Rest of today": until the next local midnight.
    pub fn rest_of_today(now: OffsetDateTime, tz: &dyn TzProvider) -> Self {
        let local = to_local(now, tz);
        let until = local
            .date()
            .next_day()
            .and_then(|d| resolve_local(d.midnight(), tz))
            // End of the supported range: effectively until resumed.
            .unwrap_or(now + Duration::days(1));
        Pause::Until { until }
    }

    /// Whether the pause still holds at `now`.
    pub fn is_active(&self, now: OffsetDateTime) -> bool {
        match self {
            Pause::Until { until } => now < *until,
            Pause::UntilResumed => true,
        }
    }
}

/// Persisted per setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SettingState {
    /// When a scheduled run of this setting last started (or finished: see
    /// [`SchedulerState::mark_finished`]). Scheduled times after this
    /// instant that have passed are "missed" and run once (ch.5).
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_scheduled_run: Option<OffsetDateTime>,
    /// Whether the setting was able to run (`automation_active()`) when it
    /// was last looked at. A false -> true edge re-baselines (11.10): a
    /// setting that was just enabled, or whose first manual run just
    /// completed, does not catch up the time before.
    pub active: bool,
    /// Fingerprint of the schedule the baseline belongs to. A different
    /// schedule re-baselines, so an old baseline is never read as "missed"
    /// by a new schedule (Manual -> Daily after months).
    pub schedule_fp: Option<String>,
}

impl SettingState {
    /// An entry that is in step with `setting`, last scheduled at `last`.
    pub fn for_setting(setting: &BackupSetting, last: OffsetDateTime) -> Self {
        Self {
            last_scheduled_run: Some(last),
            active: setting.automation_active(),
            schedule_fp: Some(fingerprint(&setting.schedule)),
        }
    }
}

fn fingerprint(schedule: &Schedule) -> String {
    serde_json::to_string(schedule).unwrap_or_default()
}

/// Session-only state, never written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Runtime {
    pub session_start: Option<OffsetDateTime>,
    pub not_before: Option<OffsetDateTime>,
    pub startup_fired: BTreeSet<Uuid>,
    pub running: BTreeSet<Uuid>,
    pub last_tick: Option<OffsetDateTime>,
    pub warnings: Vec<String>,
}

/// The whole scheduler state. Everything but [`Pause`] and the per-setting
/// [`SettingState`] is session-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerState {
    pub schema_version: u32,
    pub settings: BTreeMap<Uuid, SettingState>,
    pub pause: Option<Pause>,
    #[serde(skip)]
    pub(super) runtime: Runtime,
    /// Loaded from a file written by a newer version: kept in memory, never
    /// saved over it ([`SchedulerStore::save`] refuses).
    #[serde(skip)]
    pub read_only: bool,
}

impl SchedulerState {
    pub fn new() -> Self {
        Self {
            schema_version: STATE_VERSION,
            ..Self::default()
        }
    }

    /// The app started: `OnStartup` settings become due once, after
    /// [`WAKE_DELAY`] (the network may not be up yet at login). Clears the
    /// session-only state.
    pub fn on_app_start(&mut self, now: OffsetDateTime) {
        self.runtime = Runtime {
            session_start: Some(now),
            not_before: Some(now + WAKE_DELAY),
            ..Runtime::default()
        };
    }

    /// The PC woke from sleep (the app layer reports it): nothing starts
    /// before `now + 2 minutes` (11.11). Scheduled times missed while asleep
    /// are caught up once after that.
    pub fn on_wake(&mut self, now: OffsetDateTime) {
        let nb = now + WAKE_DELAY;
        self.runtime.not_before = Some(self.runtime.not_before.map_or(nb, |old| old.max(nb)));
    }

    /// Call on every timer tick (at most [`WAKE_DELAY`] apart; once a minute
    /// is right), before [`super::due_runs`] / the watcher poll. A gap
    /// between ticks longer than [`WAKE_DELAY`] means the process was
    /// suspended (sleep, hibernate) and counts as a wake, so a missed OS
    /// notification cannot start runs before the network is back.
    /// [`super::due_runs`] calls it itself.
    pub fn on_tick(&mut self, now: OffsetDateTime) {
        if let Some(prev) = self.runtime.last_tick
            && now - prev > WAKE_DELAY
        {
            self.on_wake(now);
        }
        self.runtime.last_tick = Some(now);
    }

    /// Problems found by [`sync_settings`](Self::sync_settings) (the clock
    /// went back, ...); the app logs them. Drains.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.runtime.warnings)
    }

    /// No scheduled run starts before this instant.
    pub fn not_before(&self) -> Option<OffsetDateTime> {
        self.runtime.not_before
    }

    /// Keeps the entries in step with the settings. [`super::due_runs`]
    /// calls it first, so correctness does not depend on how often the app
    /// calls it; calling it after a config change only makes the baseline
    /// exact.
    ///
    /// A setting is re-baselined (`last_scheduled_run = now`: nothing earlier
    /// counts as missed) when it is new, cannot run (disabled, needs review,
    /// first run not done, Manual / OnStartup), has just become able to run
    /// (11.10), or its schedule changed. A `last_scheduled_run` in the
    /// future (the clock was wrong and has been corrected) is clamped to
    /// `now`, with a warning. Entries of removed settings are dropped.
    pub fn sync_settings(&mut self, settings: &[BackupSetting], now: OffsetDateTime) {
        self.settings
            .retain(|id, _| settings.iter().any(|s| s.id == *id));
        for s in settings {
            let entry = self.settings.entry(s.id).or_default();
            let active = s.automation_active();
            let fp = fingerprint(&s.schedule);
            let timed = !matches!(s.schedule, Schedule::Manual | Schedule::OnStartup);
            if entry.last_scheduled_run.is_none()
                || !active
                || !timed
                || !entry.active
                || entry.schedule_fp.as_deref() != Some(fp.as_str())
            {
                entry.last_scheduled_run = Some(now);
            } else if entry.last_scheduled_run.is_some_and(|l| l > now) {
                entry.last_scheduled_run = Some(now);
                self.runtime.warnings.push(format!(
                    "the last scheduled run of setting {} was in the future (the clock went back); reset to now",
                    s.id
                ));
            }
            entry.active = active;
            entry.schedule_fp = Some(fp);
        }
        self.runtime
            .running
            .retain(|id| settings.iter().any(|s| s.id == *id));
    }

    pub fn last_scheduled_run(&self, id: Uuid) -> Option<OffsetDateTime> {
        self.settings.get(&id).and_then(|s| s.last_scheduled_run)
    }

    // ------------------------------------------------------------ pause

    pub fn pause(&mut self, pause: Pause) {
        self.pause = Some(pause);
    }

    /// "Resume" in the tray. Missed scheduled times then run once.
    pub fn resume(&mut self) {
        self.pause = None;
    }

    pub fn is_paused(&self, now: OffsetDateTime) -> bool {
        self.pause.is_some_and(|p| p.is_active(now))
    }

    // ------------------------------------------------------- run marks

    /// The app is about to run `id` because it was due. Records the start as
    /// the last scheduled run, marks it active (so it is not returned again)
    /// and, for `OnStartup`, as done for this session.
    pub fn mark_started(&mut self, id: Uuid, now: OffsetDateTime) {
        self.settings.entry(id).or_default().last_scheduled_run = Some(now);
        self.runtime.running.insert(id);
        self.runtime.startup_fired.insert(id);
    }

    /// The run ended. Scheduled times that fell inside the run are dropped
    /// ("the next run is not started while the previous one is going",
    /// ch.5): the last scheduled run moves to `now`.
    pub fn mark_finished(&mut self, id: Uuid, now: OffsetDateTime) {
        self.runtime.running.remove(&id);
        // Always `now`, even when it is before the recorded time (the clock
        // went back meanwhile): a future baseline would block the setting.
        self.settings.entry(id).or_default().last_scheduled_run = Some(now);
    }

    pub fn is_running(&self, id: Uuid) -> bool {
        self.runtime.running.contains(&id)
    }

    pub(super) fn startup_fired(&self, id: Uuid) -> bool {
        self.runtime.startup_fired.contains(&id)
    }

    pub(super) fn session_start(&self) -> Option<OffsetDateTime> {
        self.runtime.session_start
    }
}

// ------------------------------------------------------------------ store

/// Result of [`SchedulerStore::load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOutcome {
    pub state: SchedulerState,
    /// Set when the file could not be read or parsed and the state was
    /// reset; the caller logs it. The broken file is kept as
    /// `scheduler.json.corrupt` (best effort).
    pub warning: Option<String>,
}

/// `<app_config_dir>/scheduler.json`.
#[derive(Debug, Clone)]
pub struct SchedulerStore {
    path: PathBuf,
}

impl SchedulerStore {
    pub fn new(app_config_dir: &Path) -> Self {
        Self {
            path: app_config_dir.join("scheduler.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Missing file: a fresh state, no warning. Unreadable or corrupt: a
    /// fresh state and a warning (the scheduler then only loses the
    /// catch-up of times missed while the app was closed), except that a
    /// `pause` that can still be read from a corrupt file is kept, and an
    /// unreadable `pause` field counts as "until resumed". A file written by
    /// a newer version loads read-only (`state.read_only`; never saved over).
    pub fn load(&self) -> LoadOutcome {
        let bytes = match self.read_with_retry() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return LoadOutcome {
                    state: SchedulerState::new(),
                    warning: None,
                };
            }
            Err(e) => {
                return LoadOutcome {
                    state: SchedulerState::new(),
                    warning: Some(format!("could not read {}: {e}", self.path.display())),
                };
            }
        };
        match serde_json::from_slice::<SchedulerState>(&bytes) {
            Ok(mut state) => {
                let newer = state.schema_version > STATE_VERSION;
                state.schema_version = STATE_VERSION;
                state.read_only = newer;
                LoadOutcome {
                    state,
                    warning: newer.then(|| {
                        format!(
                            "{} was written by a newer version; it is used but not saved",
                            self.path.display()
                        )
                    }),
                }
            }
            Err(e) => {
                let _ = fs::rename(&self.path, self.path.with_extension("json.corrupt"));
                let mut state = SchedulerState::new();
                state.pause = salvage_pause(&bytes);
                LoadOutcome {
                    warning: Some(format!(
                        "{} is corrupt ({e}); the scheduler state was reset{}",
                        self.path.display(),
                        if state.pause.is_some() {
                            " (the pause was kept)"
                        } else {
                            ""
                        }
                    )),
                    state,
                }
            }
        }
    }

    /// Windows: antivirus or a backup tool may hold the file for a moment
    /// (sharing violation); retry before giving up.
    fn read_with_retry(&self) -> io::Result<Vec<u8>> {
        let mut attempt = 0;
        loop {
            match fs::read(&self.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound && attempt < 5 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                other => return other,
            }
        }
    }

    /// Atomic write (temp file + rename). Refuses a read-only state.
    pub fn save(&self, state: &SchedulerState) -> io::Result<()> {
        if state.read_only {
            return Err(io::Error::other(
                "scheduler.json was written by a newer version; not overwriting it",
            ));
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
        dest::atomic_write(&self.path, &bytes)
    }
}

/// Best effort: the pause of a file that does not parse as a whole.
fn salvage_pause(bytes: &[u8]) -> Option<Pause> {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
        let p = v.get("pause").filter(|p| !p.is_null())?;
        return Some(serde_json::from_value(p.clone()).unwrap_or(Pause::UntilResumed));
    }
    String::from_utf8_lossy(bytes)
        .contains("\"until_resumed\"")
        .then_some(Pause::UntilResumed)
}
