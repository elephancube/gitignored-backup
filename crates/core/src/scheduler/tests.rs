use time::macros::{datetime, offset};
use time::{Duration, OffsetDateTime, UtcOffset};

use super::*;
use crate::logger::LogStatus;

fn jst() -> FixedTz {
    FixedTz(offset!(+9))
}

/// US Pacific in 2026: DST starts 2026-03-08 02:00 (10:00 UTC) and ends
/// 2026-11-01 02:00 PDT (09:00 UTC).
struct PacificTz;

impl TzProvider for PacificTz {
    fn offset_at(&self, t: OffsetDateTime) -> UtcOffset {
        let spring = datetime!(2026-03-08 10:00 UTC);
        let fall = datetime!(2026-11-01 09:00 UTC);
        if t >= spring && t < fall {
            offset!(-7)
        } else {
            offset!(-8)
        }
    }
}

fn active(schedule: Schedule) -> BackupSetting {
    let mut s = BackupSetting::new("/t", "/d");
    s.first_run_done = true;
    s.backup_id = Some(Uuid::new_v4());
    s.schedule = schedule;
    s
}

const DAILY_NOON: Schedule = Schedule::DEFAULT_DAILY;

/// `due_runs` with the tick history forgotten: most tests jump in time and
/// must not look like a suspended process (see the `on_tick` tests).
fn due_at(
    settings: &[BackupSetting],
    st: &mut SchedulerState,
    now: OffsetDateTime,
    tz: &dyn TzProvider,
) -> Vec<DueRun> {
    st.runtime.last_tick = None;
    due_runs(settings, st, now, tz)
}

// ------------------------------------------------------------- next_run

#[test]
fn manual_and_startup_have_no_time() {
    let now = datetime!(2026-11-28 10:00 +9);
    assert_eq!(next_run(&Schedule::Manual, None, now, &jst()), None);
    assert_eq!(next_run(&Schedule::OnStartup, None, now, &jst()), None);
}

#[test]
fn hourly_next_times_and_boundaries() {
    let tz = jst();
    let h = Schedule::Hourly { minute: 30 };
    assert_eq!(
        next_run(&h, None, datetime!(2026-11-28 10:10 +9), &tz),
        Some(datetime!(2026-11-28 10:30 +9))
    );
    // Strictly after: exactly on a slot gives the next one.
    assert_eq!(
        next_run(&h, None, datetime!(2026-11-28 10:30 +9), &tz),
        Some(datetime!(2026-11-28 11:30 +9))
    );
    // Day, month and year boundaries.
    let top = Schedule::DEFAULT_HOURLY;
    assert_eq!(
        next_run(&top, None, datetime!(2026-01-31 23:45 +9), &tz),
        Some(datetime!(2026-02-01 00:00 +9))
    );
    assert_eq!(
        next_run(&top, None, datetime!(2026-12-31 23:59 +9), &tz),
        Some(datetime!(2027-01-01 00:00 +9))
    );
    // Out-of-range minute is clamped, not a panic.
    assert_eq!(
        next_run(
            &Schedule::Hourly { minute: 90 },
            None,
            datetime!(2026-11-28 10:10 +9),
            &tz
        ),
        Some(datetime!(2026-11-28 10:59 +9))
    );
}

#[test]
fn daily_next_times_and_boundaries() {
    let tz = jst();
    assert_eq!(
        next_run(&DAILY_NOON, None, datetime!(2026-11-28 11:59 +9), &tz),
        Some(datetime!(2026-11-28 12:00 +9))
    );
    assert_eq!(
        next_run(&DAILY_NOON, None, datetime!(2026-11-28 12:00 +9), &tz),
        Some(datetime!(2026-11-29 12:00 +9))
    );
    let d = Schedule::Daily {
        hour: 0,
        minute: 30,
    };
    assert_eq!(
        next_run(&d, None, datetime!(2026-12-31 23:59 +9), &tz),
        Some(datetime!(2027-01-01 00:30 +9))
    );
    // Leap day.
    assert_eq!(
        next_run(&d, None, datetime!(2028-02-28 12:00 +9), &tz),
        Some(datetime!(2028-02-29 00:30 +9))
    );
}

#[test]
fn weekly_next_times_and_boundaries() {
    let tz = jst();
    let w = Schedule::DEFAULT_WEEKLY; // Monday 12:00
    // 2026-11-28 is a Saturday.
    assert_eq!(
        next_run(&w, None, datetime!(2026-11-28 10:00 +9), &tz),
        Some(datetime!(2026-11-30 12:00 +9))
    );
    // On the day, before and after the time.
    assert_eq!(
        next_run(&w, None, datetime!(2026-11-30 11:00 +9), &tz),
        Some(datetime!(2026-11-30 12:00 +9))
    );
    assert_eq!(
        next_run(&w, None, datetime!(2026-11-30 13:00 +9), &tz),
        Some(datetime!(2026-12-07 12:00 +9))
    );
    // Over the year boundary.
    assert_eq!(
        next_run(&w, None, datetime!(2026-12-28 13:00 +9), &tz),
        Some(datetime!(2027-01-04 12:00 +9))
    );
    let sun = Schedule::Weekly {
        weekday: Weekday::Sun,
        hour: 23,
        minute: 59,
    };
    assert_eq!(
        next_run(&sun, None, datetime!(2026-11-28 10:00 +9), &tz),
        Some(datetime!(2026-11-29 23:59 +9))
    );
}

#[test]
fn next_run_is_after_the_last_run_and_may_be_in_the_past() {
    let tz = jst();
    let last = datetime!(2026-11-20 12:00:05 +9);
    let now = datetime!(2026-11-25 13:00 +9);
    assert_eq!(
        next_run(&DAILY_NOON, Some(last), now, &tz),
        Some(datetime!(2026-11-21 12:00 +9))
    );
}

#[test]
fn result_carries_the_local_offset() {
    let t = next_run(&DAILY_NOON, None, datetime!(2026-11-28 00:00 UTC), &jst()).unwrap();
    assert_eq!(t.offset(), offset!(+9));
}

// ------------------------------------------------------------------ DST

#[test]
fn spring_forward_nonexistent_time_runs_at_the_next_valid_time() {
    let tz = PacificTz;
    let d = Schedule::Daily {
        hour: 2,
        minute: 30,
    };
    let last = datetime!(2026-03-07 02:30 -8);
    let t = next_run(&d, Some(last), last, &tz).unwrap();
    // 02:30 on 03-08 does not exist: the clock jumps 02:00 -> 03:00.
    assert_eq!(t, datetime!(2026-03-08 03:00 -7));
    assert_eq!(t, datetime!(2026-03-08 10:00 UTC));
    // The day after is a normal 02:30 PDT.
    assert_eq!(
        next_run(&d, Some(t), t, &tz),
        Some(datetime!(2026-03-09 02:30 -7))
    );
    // Hourly: the nonexistent 02:00 collapses onto 03:00; no duplicate run.
    let h = Schedule::DEFAULT_HOURLY;
    let at_three = datetime!(2026-03-08 10:00 UTC);
    assert_eq!(
        next_run(&h, Some(at_three), at_three, &tz),
        Some(datetime!(2026-03-08 04:00 -7))
    );
    assert_eq!(
        next_run(&h, None, datetime!(2026-03-08 09:30 UTC), &tz),
        Some(at_three)
    );
}

#[test]
fn fall_back_repeated_time_runs_once() {
    let tz = PacificTz;
    // 01:30 happens twice on 2026-11-01 (PDT, then PST).
    let d = Schedule::Daily {
        hour: 1,
        minute: 30,
    };
    let t = next_run(&d, None, datetime!(2026-11-01 00:00 -7), &tz).unwrap();
    assert_eq!(t, datetime!(2026-11-01 01:30 -7)); // the first occurrence
    // After running at the first one, the second is not a slot.
    assert_eq!(
        next_run(&d, Some(t), t, &tz),
        Some(datetime!(2026-11-02 01:30 -8))
    );
    // Hourly at :30: 01:30 PDT, then 02:30 PST; 01:30 PST is skipped.
    let h = Schedule::Hourly { minute: 30 };
    assert_eq!(
        next_run(&h, Some(t), t, &tz),
        Some(datetime!(2026-11-01 02:30 -8))
    );
    // Even when the last run is inside the repeated hour.
    let in_second = datetime!(2026-11-01 01:10 -8);
    assert_eq!(
        next_run(&h, Some(in_second), in_second, &tz),
        Some(datetime!(2026-11-01 02:30 -8))
    );
}

#[test]
fn rest_of_today_ends_at_local_midnight() {
    let p = Pause::rest_of_today(datetime!(2026-11-28 10:00 +9), &jst());
    assert_eq!(
        p,
        Pause::Until {
            until: datetime!(2026-11-29 00:00 +9)
        }
    );
    let p = Pause::rest_of_today(datetime!(2026-03-07 20:00 -8), &PacificTz);
    assert_eq!(
        p,
        Pause::Until {
            until: datetime!(2026-03-08 00:00 -8)
        }
    );
}

#[test]
fn system_tz_is_sane() {
    // The offset of the machine running the test: just check the plausible
    // range and that it is stable for one instant.
    let now = OffsetDateTime::now_utc();
    let a = SystemTz.offset_at(now);
    assert_eq!(a, SystemTz.offset_at(now));
    assert!(a.whole_hours().abs() <= 14);
    // And resolve/to_local round-trip through it.
    let local = to_local(now, &SystemTz);
    let back = resolve_local(local, &SystemTz).unwrap();
    assert!((back - now).abs() <= Duration::hours(1));
}

// ------------------------------------------------------------- due_runs

fn setup(schedule: Schedule, last: OffsetDateTime) -> (Vec<BackupSetting>, SchedulerState) {
    let s = active(schedule);
    let mut st = SchedulerState::new();
    st.settings
        .insert(s.id, SettingState::for_setting(&s, last));
    (vec![s], st)
}

#[test]
fn due_when_the_slot_has_passed() {
    let tz = jst();
    let (settings, mut st) = setup(DAILY_NOON, datetime!(2026-11-28 12:00:30 +9));
    assert!(due_at(&settings, &mut st, datetime!(2026-11-29 11:59 +9), &tz).is_empty());
    let due = due_at(&settings, &mut st, datetime!(2026-11-29 12:00 +9), &tz);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].setting_id, settings[0].id);
    assert_eq!(due[0].trigger, Trigger::Schedule);
    assert_eq!(due[0].scheduled_for, datetime!(2026-11-29 12:00 +9));
}

#[test]
fn catch_up_runs_once_after_a_long_sleep_with_the_wake_delay() {
    let tz = jst();
    let (settings, mut st) = setup(DAILY_NOON, datetime!(2026-11-20 12:00:30 +9));
    let wake = datetime!(2026-11-25 13:00 +9);
    st.on_wake(wake);
    assert_eq!(st.not_before(), Some(datetime!(2026-11-25 13:02 +9)));
    // Five missed days: nothing for 2 minutes after waking.
    assert!(due_at(&settings, &mut st, wake, &tz).is_empty());
    assert!(due_at(&settings, &mut st, wake + Duration::seconds(119), &tz).is_empty());
    let at = wake + Duration::minutes(2);
    let due = due_at(&settings, &mut st, at, &tz);
    // One run, for the earliest missed slot.
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].scheduled_for, datetime!(2026-11-21 12:00 +9));
    // After it ran, the other missed days do not run again.
    let id = settings[0].id;
    st.mark_started(id, at);
    assert!(due_at(&settings, &mut st, at, &tz).is_empty());
    st.mark_finished(id, at + Duration::minutes(3));
    assert!(due_at(&settings, &mut st, at + Duration::minutes(4), &tz).is_empty());
    // Next regular slot.
    assert_eq!(
        due_at(&settings, &mut st, datetime!(2026-11-26 12:00 +9), &tz).len(),
        1
    );
}

#[test]
fn a_later_wake_extends_the_delay_never_shortens_it() {
    let mut st = SchedulerState::new();
    st.on_wake(datetime!(2026-11-25 13:00 +9));
    st.on_wake(datetime!(2026-11-25 13:01 +9));
    assert_eq!(st.not_before(), Some(datetime!(2026-11-25 13:03 +9)));
    st.on_wake(datetime!(2026-11-25 13:00 +9));
    assert_eq!(st.not_before(), Some(datetime!(2026-11-25 13:03 +9)));
}

#[test]
fn a_run_clears_the_slots_that_fell_inside_it() {
    let tz = jst();
    let (settings, mut st) = setup(Schedule::DEFAULT_HOURLY, datetime!(2026-11-28 09:00:05 +9));
    let id = settings[0].id;
    st.mark_started(id, datetime!(2026-11-28 10:00:05 +9));
    // Still running at 11:00: not returned again.
    assert!(due_at(&settings, &mut st, datetime!(2026-11-28 11:00 +9), &tz).is_empty());
    st.mark_finished(id, datetime!(2026-11-28 11:20 +9));
    // The 11:00 slot fell inside the run: dropped (ch.5).
    assert!(due_at(&settings, &mut st, datetime!(2026-11-28 11:30 +9), &tz).is_empty());
    assert_eq!(
        due_at(&settings, &mut st, datetime!(2026-11-28 12:00 +9), &tz).len(),
        1
    );
}

#[test]
fn pause_variants_and_resume_catch_up() {
    let tz = jst();
    let (settings, mut st) = setup(DAILY_NOON, datetime!(2026-11-27 12:00:30 +9));
    // 1 hour, started 11:30: the slot at 12:00 falls inside.
    let start = datetime!(2026-11-28 11:30 +9);
    st.pause(Pause::one_hour(start));
    assert!(due_at(&settings, &mut st, datetime!(2026-11-28 12:00 +9), &tz).is_empty());
    assert!(due_at(&settings, &mut st, datetime!(2026-11-28 12:29 +9), &tz).is_empty());
    // Pause expires: runs once.
    let due = due_at(&settings, &mut st, datetime!(2026-11-28 12:30 +9), &tz);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].scheduled_for, datetime!(2026-11-28 12:00 +9));

    // Rest of today, started 11:30: a slot during the pause runs at midnight.
    st.pause(Pause::rest_of_today(start, &tz));
    assert!(due_at(&settings, &mut st, datetime!(2026-11-28 23:59 +9), &tz).is_empty());
    assert_eq!(
        due_at(&settings, &mut st, datetime!(2026-11-29 00:00 +9), &tz).len(),
        1
    );

    // Until resumed: nothing for days; resume -> one run now.
    st.pause(Pause::UntilResumed);
    assert!(due_at(&settings, &mut st, datetime!(2026-12-05 12:00 +9), &tz).is_empty());
    st.resume();
    let due = due_at(&settings, &mut st, datetime!(2026-12-05 12:01 +9), &tz);
    assert_eq!(due.len(), 1);
    // A pause with no slot inside it causes no run on resume.
    let (settings2, mut st2) = setup(DAILY_NOON, datetime!(2026-11-28 12:00:30 +9));
    st2.pause(Pause::UntilResumed);
    st2.resume();
    assert!(due_at(&settings2, &mut st2, datetime!(2026-11-28 13:00 +9), &tz).is_empty());
}

#[test]
fn never_due_when_disabled_review_or_first_run_pending_or_manual() {
    let tz = jst();
    let now = datetime!(2026-12-05 13:00 +9);
    let last = datetime!(2026-11-20 12:00 +9);
    let mut a = active(DAILY_NOON);
    a.enabled = false;
    let mut b = active(DAILY_NOON);
    b.needs_review = true;
    let mut c = active(DAILY_NOON);
    c.first_run_done = false;
    let d = active(Schedule::Manual);
    let mut e = active(Schedule::OnStartup);
    e.first_run_done = false;
    let ok = active(DAILY_NOON);
    let settings = vec![a, b, c, d, e, ok.clone()];
    let mut st = SchedulerState::new();
    st.on_app_start(last);
    for s in &settings {
        st.settings.insert(s.id, SettingState::for_setting(s, last));
    }
    let due = due_at(&settings, &mut st, now, &tz);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].setting_id, ok.id);
}

#[test]
fn due_runs_are_ordered_by_time_then_list_order() {
    let tz = jst();
    let a = active(Schedule::Daily {
        hour: 13,
        minute: 0,
    });
    let b = active(Schedule::Daily {
        hour: 12,
        minute: 0,
    });
    let c = active(Schedule::Daily {
        hour: 13,
        minute: 0,
    });
    let d = active(Schedule::Daily {
        hour: 13,
        minute: 0,
    });
    let settings = vec![a, b, c, d];
    let mut st = SchedulerState::new();
    for s in &settings {
        st.settings.insert(
            s.id,
            SettingState::for_setting(s, datetime!(2026-11-28 00:00 +9)),
        );
    }
    let now = datetime!(2026-11-28 13:00 +9);
    let ids: Vec<Uuid> = due_at(&settings, &mut st, now, &tz)
        .iter()
        .map(|r| r.setting_id)
        .collect();
    // 12:00 first, then the three 13:00 ones in list order.
    assert_eq!(
        ids,
        vec![
            settings[1].id,
            settings[0].id,
            settings[2].id,
            settings[3].id
        ]
    );
    // Deterministic.
    let again: Vec<Uuid> = due_at(&settings, &mut st, now, &tz)
        .iter()
        .map(|r| r.setting_id)
        .collect();
    assert_eq!(ids, again);
}

#[test]
fn on_startup_is_due_once_per_app_start_after_the_delay() {
    let tz = jst();
    let s = active(Schedule::OnStartup);
    let settings = vec![s.clone()];
    let mut st = SchedulerState::new();
    let start = datetime!(2026-11-28 09:00 +9);
    st.on_app_start(start);
    st.sync_settings(&settings, start);
    assert!(due_at(&settings, &mut st, start + Duration::minutes(1), &tz).is_empty());
    let at = start + Duration::minutes(2);
    let due = due_at(&settings, &mut st, at, &tz);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].trigger, Trigger::Startup);
    st.mark_started(s.id, at);
    st.mark_finished(s.id, at + Duration::minutes(1));
    assert!(due_at(&settings, &mut st, start + Duration::days(3), &tz).is_empty());
    // A new app start runs it again.
    st.on_app_start(start + Duration::days(4));
    assert_eq!(
        due_at(
            &settings,
            &mut st,
            start + Duration::days(4) + Duration::minutes(2),
            &tz
        )
        .len(),
        1
    );
    // Paused at startup: still pending after the pause.
    let mut st = SchedulerState::new();
    st.on_app_start(start);
    st.pause(Pause::one_hour(start));
    assert!(due_at(&settings, &mut st, start + Duration::minutes(30), &tz).is_empty());
    assert_eq!(
        due_at(&settings, &mut st, start + Duration::minutes(61), &tz).len(),
        1
    );
}

#[test]
fn sync_settings_baselines_and_prunes() {
    let tz = jst();
    let now = datetime!(2026-11-28 10:00 +9);
    let mut waiting = active(DAILY_NOON);
    waiting.first_run_done = false;
    let running = active(DAILY_NOON);
    let mut st = SchedulerState::new();
    st.settings.insert(Uuid::new_v4(), SettingState::default()); // removed setting
    st.sync_settings(&[waiting.clone(), running.clone()], now);
    assert_eq!(st.settings.len(), 2);
    assert_eq!(st.last_scheduled_run(running.id), Some(now));
    // Nothing missed right after the baseline.
    assert!(due_at(std::slice::from_ref(&running), &mut st, now, &tz).is_empty());
    // The waiting setting is re-baselined while it cannot run, so becoming
    // active later does not catch up the time before.
    let later = datetime!(2026-11-30 10:00 +9);
    st.sync_settings(&[waiting.clone(), running.clone()], later);
    assert_eq!(st.last_scheduled_run(waiting.id), Some(later));
    assert_eq!(st.last_scheduled_run(running.id), Some(now));
    // Without a baseline nothing is due.
    let mut fresh = SchedulerState::new();
    assert!(due_at(&[running], &mut fresh, later, &tz).is_empty());
}

// --------------------------------------------------------------- store

#[test]
fn state_round_trips_and_session_state_is_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let store = SchedulerStore::new(&dir.path().join("cfg"));
    assert_eq!(store.load().warning, None);
    assert_eq!(store.load().state, SchedulerState::new());

    let id = Uuid::new_v4();
    let mut st = SchedulerState::new();
    st.settings.insert(
        id,
        SettingState {
            last_scheduled_run: Some(datetime!(2026-11-28 12:00:01 +9)),
            ..SettingState::default()
        },
    );
    st.pause(Pause::Until {
        until: datetime!(2026-11-28 13:00 +9),
    });
    st.on_wake(datetime!(2026-11-28 12:00 +9));
    st.mark_started(id, datetime!(2026-11-28 12:00:01 +9));
    store.save(&st).unwrap();

    let out = store.load();
    assert_eq!(out.warning, None);
    assert_eq!(out.state.settings, st.settings);
    assert_eq!(out.state.pause, st.pause);
    assert!(out.state.not_before().is_none());
    assert!(!out.state.is_running(id));

    st.pause(Pause::UntilResumed);
    store.save(&st).unwrap();
    assert_eq!(store.load().state.pause, Some(Pause::UntilResumed));
    // No temp file is left behind.
    let names: Vec<_> = std::fs::read_dir(store.path().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["scheduler.json"]);
}

#[test]
fn corrupt_state_is_reset_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let store = SchedulerStore::new(dir.path());
    for junk in ["{ not json", "", "[1,2]", r#"{"settings":{"x":1}}"#] {
        std::fs::write(store.path(), junk).unwrap();
        let out = store.load();
        assert_eq!(out.state, SchedulerState::new(), "{junk}");
        assert!(out.warning.is_some(), "{junk}");
        assert!(!store.path().exists());
    }
    assert!(dir.path().join("scheduler.json.corrupt").exists());
    // A valid file with unknown fields still loads.
    std::fs::write(store.path(), r#"{"future":1,"settings":{}}"#).unwrap();
    assert_eq!(store.load().warning, None);
}

// --------------------------------------------------------------- stale

fn line(
    setting: &BackupSetting,
    status: LogStatus,
    run: OffsetDateTime,
    ok: Option<OffsetDateTime>,
) -> DailyLine {
    DailyLine {
        v: 1,
        setting_id: setting.id.to_string(),
        date: stats::format_date(run.date()),
        added: 0,
        updated: 0,
        retired: 0,
        deleted: 0,
        errors: 0,
        runs: 1,
        last_status: status,
        last_reason: None,
        last_stop_reason: None,
        last_run_at: run,
        last_success_at: ok,
        total_files: None,
        total_bytes: None,
    }
}

#[test]
fn stale_settings_reuses_the_attention_rule() {
    let now = datetime!(2026-11-28 12:00 UTC);
    let mut a = active(DAILY_NOON);
    a.stale_warning_days = 7;
    let mut b = active(DAILY_NOON);
    b.stale_warning = false;
    let c = active(DAILY_NOON);
    let old = datetime!(2026-11-10 12:00 UTC);
    let recent = datetime!(2026-11-27 12:00 UTC);
    let lines = vec![
        line(&a, LogStatus::Success, old, Some(old)),
        line(&b, LogStatus::Success, old, Some(old)),
        line(&c, LogStatus::Success, recent, Some(recent)),
    ];
    let out = stale_settings(&[a.clone(), b, c], &lines, now);
    assert_eq!(out.len(), 1);
    match &out[0] {
        Attention::LongNoSuccess {
            setting_id,
            threshold_days,
            ..
        } => {
            assert_eq!(setting_id, &a.id.to_string());
            assert_eq!(*threshold_days, 7);
        }
        other => panic!("{other:?}"),
    }
    // Failed runs are not "stale" items (they are listed by attention itself).
    let lines = vec![line(&a, LogStatus::Failed, recent, Some(recent))];
    assert!(stale_settings(&[a], &lines, now).is_empty());
}

// ------------------------------------------------- review regressions

#[test]
fn becoming_active_does_not_catch_up_even_without_sync() {
    let tz = jst();
    let mut s = active(Schedule::Daily { hour: 9, minute: 0 });
    s.enabled = false;
    let mut st = SchedulerState::new();
    let start = datetime!(2026-11-28 08:00 +9);
    st.on_app_start(start);
    assert!(due_at(std::slice::from_ref(&s), &mut st, start, &tz).is_empty());
    // Enabled at 12:00, no sync call in between: not due for the 09:00 slot.
    s.enabled = true;
    let t = datetime!(2026-11-28 12:00 +9);
    assert!(due_at(std::slice::from_ref(&s), &mut st, t, &tz).is_empty());
    assert_eq!(
        due_at(
            std::slice::from_ref(&s),
            &mut st,
            datetime!(2026-11-29 09:00 +9),
            &tz
        )
        .len(),
        1
    );

    // The first manual run completes at 11:00: no scheduled run right after.
    let mut s = active(Schedule::Daily { hour: 9, minute: 0 });
    s.first_run_done = false;
    let mut st = SchedulerState::new();
    st.on_app_start(start);
    assert!(due_at(std::slice::from_ref(&s), &mut st, start, &tz).is_empty());
    s.first_run_done = true;
    let t = datetime!(2026-11-28 11:05 +9);
    assert!(due_at(std::slice::from_ref(&s), &mut st, t, &tz).is_empty());
}

#[test]
fn a_schedule_change_rebaselines() {
    let tz = jst();
    let mut s = active(Schedule::Manual);
    let mut st = SchedulerState::new();
    st.sync_settings(std::slice::from_ref(&s), datetime!(2026-08-01 10:00 +9));
    s.schedule = Schedule::Daily {
        hour: 12,
        minute: 0,
    };
    let t = datetime!(2026-11-28 10:00 +9);
    assert!(due_at(std::slice::from_ref(&s), &mut st, t, &tz).is_empty());
    assert_eq!(st.last_scheduled_run(s.id), Some(t));
    // Daily -> Hourly also starts from now.
    s.schedule = Schedule::DEFAULT_HOURLY;
    let t2 = datetime!(2026-11-28 10:30 +9);
    assert!(due_at(std::slice::from_ref(&s), &mut st, t2, &tz).is_empty());
    assert_eq!(
        due_at(
            std::slice::from_ref(&s),
            &mut st,
            datetime!(2026-11-28 11:00 +9),
            &tz
        )
        .len(),
        1
    );
}

#[test]
fn a_future_baseline_from_a_wrong_clock_is_clamped() {
    let tz = jst();
    let s = active(DAILY_NOON);
    let one = std::slice::from_ref(&s);
    let mut st = SchedulerState::new();
    let wrong = datetime!(2027-06-01 12:00 +9);
    st.sync_settings(one, wrong);
    st.mark_started(s.id, wrong);
    st.mark_finished(s.id, wrong + Duration::minutes(3));
    let real = datetime!(2026-11-28 13:00 +9);
    // Clamped to now, with a warning; the next noon runs.
    assert!(due_at(one, &mut st, real, &tz).is_empty());
    assert_eq!(st.last_scheduled_run(s.id), Some(real));
    assert_eq!(st.take_warnings().len(), 1);
    assert!(st.take_warnings().is_empty());
    assert_eq!(
        due_at(one, &mut st, datetime!(2026-11-29 12:00 +9), &tz).len(),
        1
    );
    // `mark_finished` accepts a `now` before the recorded start.
    st.mark_started(s.id, wrong);
    st.mark_finished(s.id, real);
    assert_eq!(st.last_scheduled_run(s.id), Some(real));
}

#[test]
fn system_tz_ignores_sub_second_parts() {
    let whole = datetime!(2026-11-28 03:00:00 UTC);
    for ms in [1, 250, 500, 999] {
        assert_eq!(
            SystemTz.offset_at(whole),
            SystemTz.offset_at(whole + Duration::milliseconds(ms))
        );
    }
    let now = OffsetDateTime::now_utc();
    assert_eq!(
        SystemTz.offset_at(now),
        SystemTz.offset_at(now.replace_nanosecond(0).unwrap())
    );
}

/// A provider that misreports fractional instants (as the old Windows code
/// did): the gap search must only probe whole seconds.
struct FractionSensitiveTz;

impl TzProvider for FractionSensitiveTz {
    fn offset_at(&self, t: OffsetDateTime) -> UtcOffset {
        let base = PacificTz.offset_at(t);
        if t.nanosecond() != 0 {
            UtcOffset::from_whole_seconds(base.whole_seconds() - 1).unwrap()
        } else {
            base
        }
    }
}

#[test]
fn a_gap_resolves_exactly_to_the_transition_instant() {
    for tz in [&PacificTz as &dyn TzProvider, &FractionSensitiveTz] {
        let t = resolve_local(datetime!(2026-03-08 02:30), tz).unwrap();
        assert_eq!(t, datetime!(2026-03-08 10:00 UTC));
        assert_eq!(t.nanosecond(), 0);
    }
}

#[test]
fn a_gap_between_ticks_counts_as_a_wake() {
    let mut st = SchedulerState::new();
    let t0 = datetime!(2026-11-28 10:00 +9);
    st.on_tick(t0);
    st.on_tick(t0 + Duration::seconds(60));
    st.on_tick(t0 + Duration::seconds(180)); // exactly 2 minutes later: fine
    assert_eq!(st.not_before(), None);
    // The process was suspended for an hour.
    let t1 = t0 + Duration::hours(1);
    st.on_tick(t1);
    assert_eq!(st.not_before(), Some(t1 + WAKE_DELAY));
    // due_runs ticks too.
    let tz = jst();
    let s = active(Schedule::DEFAULT_HOURLY);
    let mut st = SchedulerState::new();
    st.sync_settings(std::slice::from_ref(&s), t0);
    assert!(due_runs(std::slice::from_ref(&s), &mut st, t0, &tz).is_empty());
    let late = t0 + Duration::hours(3);
    assert!(due_runs(std::slice::from_ref(&s), &mut st, late, &tz).is_empty());
    assert_eq!(
        due_runs(
            std::slice::from_ref(&s),
            &mut st,
            late + Duration::minutes(2),
            &tz
        )
        .len(),
        1
    );
}

#[test]
fn newer_state_files_load_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = SchedulerStore::new(dir.path());
    let text = r#"{"schema_version":99,"pause":{"kind":"until_resumed"},"settings":{}}"#;
    std::fs::write(store.path(), text).unwrap();
    let out = store.load();
    assert!(out.warning.is_some());
    assert!(out.state.read_only);
    assert_eq!(out.state.pause, Some(Pause::UntilResumed));
    assert!(store.save(&out.state).is_err());
    assert_eq!(std::fs::read_to_string(store.path()).unwrap(), text);
}

#[test]
fn unreadable_or_future_pause_stays_paused() {
    let dir = tempfile::tempdir().unwrap();
    let store = SchedulerStore::new(dir.path());
    // An unknown kind of pause reads as "until resumed", file otherwise fine.
    std::fs::write(
        store.path(),
        r#"{"pause":{"kind":"until_tomorrow_maybe"},"settings":{}}"#,
    )
    .unwrap();
    let out = store.load();
    assert_eq!(out.warning, None);
    assert_eq!(out.state.pause, Some(Pause::UntilResumed));
    // A pause that is damaged inside a file that does not load as a whole.
    for junk in [
        r#"{"pause":{"kind":"until","until":"garbage"},"settings":{"x":1}}"#,
        r#"{"pause":{"kind":"until_resumed"},"settings":{"x":1}}"#,
        r#"{"settings": [ "pause": {"kind":"until_resumed"} "#,
    ] {
        std::fs::write(store.path(), junk).unwrap();
        let out = store.load();
        assert!(out.warning.is_some(), "{junk}");
        assert_eq!(out.state.pause, Some(Pause::UntilResumed), "{junk}");
        assert!(out.state.settings.is_empty());
    }
    // No pause in a corrupt file: none.
    std::fs::write(store.path(), "{ nope").unwrap();
    assert_eq!(store.load().state.pause, None);
}
