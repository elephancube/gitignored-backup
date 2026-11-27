//! Schedule definitions and next-run computation (ch.5, 11.11).
//!
//! Pure and deterministic: nothing here reads the clock, the OS time zone
//! (except through the injected [`TzProvider`]) or starts a run. The app layer
//! owns the timer thread and calls in:
//!
//! 1. At start: [`SchedulerStore::load`], [`SchedulerState::on_app_start`],
//!    [`SchedulerState::sync_settings`] (also after every config change).
//! 2. About once a minute (every tick: `due_runs` calls `on_tick`, and a gap
//!    over 2 minutes between ticks counts as a wake), and whenever a wake / resume / config event
//!    happens, when no run is active (`RunGuard::is_busy()` is false):
//!    [`due_runs`]. For each returned [`DueRun`], in order:
//!    `mark_started`, run it (`run_setting` with `DueRun::trigger`),
//!    `mark_finished`, [`SchedulerStore::save`]. Re-call `due_runs` after
//!    each run (the list is cheap to recompute and stays correct if the
//!    settings changed meanwhile).
//! 3. OS wake events (Windows `WM_POWERBROADCAST` / `PBT_APMRESUMEAUTOMATIC`,
//!    macOS `NSWorkspaceDidWakeNotification`): [`SchedulerState::on_wake`].
//! 4. Tray pause: [`SchedulerState::pause`] with [`Pause::one_hour`],
//!    [`Pause::rest_of_today`] or [`Pause::UntilResumed`]; "Resume":
//!    [`SchedulerState::resume`]. Keep `RunEnv::paused` in step for the
//!    runner's own pre-check.
//!
//! # Semantics
//!
//! A scheduled time is a *slot*. [`next_run`] returns the first slot after
//! the last scheduled run; when that is already in the past the slot was
//! missed (sleep, app closed, pause) and the setting is due. Any number of
//! missed slots collapse into **one** run (ch.5), because after the run
//! `last_scheduled_run` jumps to its start.
//!
//! The "no success for N days" warning (ch.9) is `stats::attention`
//! (`Attention::LongNoSuccess`); [`stale_settings`] only filters it.

mod state;
#[cfg(test)]
mod tests;
mod tz;

use time::{Duration, OffsetDateTime, PrimitiveDateTime, Time};
use uuid::Uuid;

use crate::config::{BackupSetting, Schedule, Weekday};
use crate::planner::Trigger;
use crate::stats::{self, Attention, DailyLine, SettingInfo};

pub use state::{
    LoadOutcome, Pause, STATE_VERSION, SchedulerState, SchedulerStore, SettingState, WAKE_DELAY,
};
pub use tz::{FixedTz, FnTz, SystemTz, TzProvider, resolve_local, to_local};

fn weekday_of(w: Weekday) -> time::Weekday {
    match w {
        Weekday::Mon => time::Weekday::Monday,
        Weekday::Tue => time::Weekday::Tuesday,
        Weekday::Wed => time::Weekday::Wednesday,
        Weekday::Thu => time::Weekday::Thursday,
        Weekday::Fri => time::Weekday::Friday,
        Weekday::Sat => time::Weekday::Saturday,
        Weekday::Sun => time::Weekday::Sunday,
    }
}

fn hm(hour: u8, minute: u8) -> Time {
    Time::from_hms(hour.min(23), minute.min(59), 0).expect("clamped")
}

/// The first slot (local wall-clock time) at or after `start`.
fn slot_at_or_after(schedule: &Schedule, start: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
    match *schedule {
        Schedule::Manual | Schedule::OnStartup => None,
        Schedule::Hourly { minute } => {
            let minute = minute.min(59);
            let cand =
                PrimitiveDateTime::new(start.date(), Time::from_hms(start.hour(), minute, 0).ok()?);
            if cand >= start {
                Some(cand)
            } else {
                cand.checked_add(Duration::hours(1))
            }
        }
        Schedule::Daily { hour, minute } => {
            let cand = PrimitiveDateTime::new(start.date(), hm(hour, minute));
            if cand >= start {
                Some(cand)
            } else {
                cand.checked_add(Duration::days(1))
            }
        }
        Schedule::Weekly {
            weekday,
            hour,
            minute,
        } => {
            let target = weekday_of(weekday);
            let ahead = (i64::from(target.number_days_from_monday())
                - i64::from(start.weekday().number_days_from_monday()))
            .rem_euclid(7);
            let cand = PrimitiveDateTime::new(
                start.date().checked_add(Duration::days(ahead))?,
                hm(hour, minute),
            );
            if cand >= start {
                Some(cand)
            } else {
                cand.checked_add(Duration::days(7))
            }
        }
    }
}

/// The next scheduled time **after `last_run`** (or after `now` when there
/// is no last run), in local wall-clock time.
///
/// - `Manual` and `OnStartup` have no time: `None` (`OnStartup` is an event,
///   see [`due_runs`]).
/// - The result may be `<= now`: that slot was missed and the setting is due.
/// - A local time that does not exist (DST forward) maps to the instant of
///   the change; a repeated local time maps to its first occurrence only, so
///   it runs once (11.11). The result carries the offset in force then.
pub fn next_run(
    schedule: &Schedule,
    last_run: Option<OffsetDateTime>,
    now: OffsetDateTime,
    tz: &dyn TzProvider,
) -> Option<OffsetDateTime> {
    if matches!(schedule, Schedule::Manual | Schedule::OnStartup) {
        return None;
    }
    let after = last_run.unwrap_or(now);
    // Start a day back: around a DST change the wall clock of `after` may
    // lie ahead of some slots whose instants are still later than `after`.
    let mut start = to_local(after, tz).checked_sub(Duration::days(1))?;
    // Hourly needs ~25 steps; the bound only guards against bad data.
    for _ in 0..4096 {
        let slot = slot_at_or_after(schedule, start)?;
        let instant = resolve_local(slot, tz)?;
        if instant > after {
            return Some(instant);
        }
        start = slot.checked_add(Duration::minutes(1))?;
    }
    None
}

/// A run the app should start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueRun {
    pub setting_id: Uuid,
    /// `Trigger::Schedule`, or `Trigger::Startup` for `OnStartup`.
    pub trigger: Trigger,
    /// The (earliest missed) scheduled time, or the app start for
    /// `OnStartup`. Informational; also the sort key.
    pub scheduled_for: OffsetDateTime,
}

/// What should run now, in the order to run it (one after another, ch.5):
/// earliest scheduled time first, then the settings' list order.
///
/// Returns nothing while paused, or before the post-wake / post-start
/// `not_before` instant. A setting is never returned when it is disabled,
/// needs review, has not done its first (manual) run (11.10), is `Manual`,
/// or is still running (`mark_started` without `mark_finished`). It first
/// runs [`SchedulerState::on_tick`] and [`SchedulerState::sync_settings`],
/// so a setting that just became able to run, changed its schedule or was
/// recorded with a future time is re-baselined to `now` and never "catches
/// up" time it was not scheduled (11.10).
pub fn due_runs(
    settings: &[BackupSetting],
    state: &mut SchedulerState,
    now: OffsetDateTime,
    tz: &dyn TzProvider,
) -> Vec<DueRun> {
    // Detects activation / schedule changes / a corrected clock itself.
    state.on_tick(now);
    state.sync_settings(settings, now);
    if state.is_paused(now) || state.not_before().is_some_and(|nb| now < nb) {
        return Vec::new();
    }
    let mut due: Vec<(OffsetDateTime, usize, DueRun)> = Vec::new();
    for (idx, s) in settings.iter().enumerate() {
        if !s.automation_active() || state.is_running(s.id) {
            continue;
        }
        let run = match s.schedule {
            Schedule::Manual => continue,
            Schedule::OnStartup => {
                if state.startup_fired(s.id) {
                    continue;
                }
                DueRun {
                    setting_id: s.id,
                    trigger: Trigger::Startup,
                    scheduled_for: state.session_start().unwrap_or(now),
                }
            }
            ref schedule => {
                let Some(last) = state.last_scheduled_run(s.id) else {
                    continue;
                };
                match next_run(schedule, Some(last), now, tz) {
                    Some(t) if t <= now => DueRun {
                        setting_id: s.id,
                        trigger: Trigger::Schedule,
                        scheduled_for: t,
                    },
                    _ => continue,
                }
            }
        };
        due.push((run.scheduled_for, idx, run));
    }
    due.sort_by_key(|(t, idx, _)| (*t, *idx));
    due.into_iter().map(|(_, _, r)| r).collect()
}

/// Settings with no success for longer than their threshold (ch.9). This is
/// `stats::attention`'s `LongNoSuccess` (success = Success or Partial
/// failure, 11.9), restricted to that kind; nothing is recomputed here.
pub fn stale_settings(
    settings: &[BackupSetting],
    lines: &[DailyLine],
    now: OffsetDateTime,
) -> Vec<Attention> {
    let infos: Vec<SettingInfo> = settings
        .iter()
        .map(|s| SettingInfo {
            id: s.id.to_string(),
            name: s.name.clone(),
            enabled: s.enabled,
            stale_warning: s.stale_warning,
            stale_warning_days: s.stale_warning_days,
        })
        .collect();
    stats::attention(lines, &infos, &[], now)
        .into_iter()
        .filter(|a| matches!(a, Attention::LongNoSuccess { .. }))
        .collect()
}
