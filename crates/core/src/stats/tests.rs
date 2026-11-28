use std::fs;

use tempfile::tempdir;
use time::{Date, Month, OffsetDateTime};

use super::*;
use crate::config::Language;
use crate::logger::tests::{at, meta, report};
use crate::logger::{LogTargets, write_skipped};

fn id(s: &str) -> String {
    s.to_string()
}

fn counts(added: u64, updated: u64, deleted: u64, errors: u64) -> RunCounts {
    RunCounts {
        added,
        updated,
        moved_to_deleted: deleted,
        errors,
        ..RunCounts::default()
    }
}

fn rec(
    setting: &str,
    start: OffsetDateTime,
    mins: i64,
    status: LogStatus,
    c: RunCounts,
    totals: Option<(u64, u64)>,
) -> RunRecord {
    RunRecord {
        setting_id: id(setting),
        started_at: start,
        ended_at: start + time::Duration::minutes(mins),
        status,
        reason: None,
        stop_reason: None,
        counts: c,
        totals: totals.map(|(files, bytes)| Totals { files, bytes }),
        kind: RunKind::Backup,
    }
}

fn day(y: i32, m: u8, d: u8) -> Date {
    Date::from_calendar_date(y, Month::try_from(m).unwrap(), d).unwrap()
}

fn store() -> (tempfile::TempDir, StatsStore) {
    let t = tempdir().unwrap();
    let s = StatsStore::new(t.path());
    (t, s)
}

#[test]
fn same_day_runs_merge_into_one_line() {
    let (_t, s) = store();
    let a = at(2026, 11, 26, 8, 0, 0, 9);
    let b = at(2026, 11, 26, 20, 0, 0, 9);
    s.record_run(&rec(
        "s1",
        a,
        1,
        LogStatus::Success,
        counts(3, 1, 0, 0),
        Some((10, 1000)),
    ))
    .unwrap();
    s.record_run(&rec(
        "s1",
        b,
        2,
        LogStatus::PartialFailure,
        counts(2, 0, 1, 1),
        Some((12, 1500)),
    ))
    .unwrap();
    let lines = s.load().unwrap();
    assert_eq!(lines.len(), 1);
    let l = &lines[0];
    assert_eq!(l.date, "2026-11-26");
    assert_eq!(
        (l.added, l.updated, l.deleted, l.errors, l.runs),
        (5, 1, 1, 1, 2)
    );
    assert_eq!(l.last_status, LogStatus::PartialFailure);
    assert_eq!(l.total_files, Some(12));
    assert_eq!(l.total_bytes, Some(1500));
    assert_eq!(l.last_success_at, Some(b + time::Duration::minutes(2)));
    println!("{}", fs::read_to_string(s.path()).unwrap());
}

#[test]
fn out_of_order_record_does_not_replace_later_state_and_none_keeps_totals() {
    let (_t, s) = store();
    let a = at(2026, 11, 26, 8, 0, 0, 9);
    let b = at(2026, 11, 26, 20, 0, 0, 9);
    s.record_run(&rec(
        "s1",
        b,
        1,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((12, 1500)),
    ))
    .unwrap();
    s.record_run(&rec(
        "s1",
        a,
        1,
        LogStatus::Failed,
        counts(0, 0, 0, 1),
        Some((1, 1)),
    ))
    .unwrap();
    let l = &s.load().unwrap()[0];
    assert_eq!(l.last_status, LogStatus::Success);
    assert_eq!(l.total_files, Some(12));
    // a skipped run has no totals: the previous ones stay
    let c = at(2026, 11, 26, 21, 0, 0, 9);
    s.record_run(&RunRecord::skipped(
        "s1",
        SkipKind::DestinationUnreachable,
        c,
        c,
    ))
    .unwrap();
    let l = &s.load().unwrap()[0];
    assert_eq!(l.last_status, LogStatus::Skipped);
    assert_eq!(l.last_reason.as_deref(), Some("destination_unreachable"));
    assert_eq!(l.total_files, Some(12));
    assert_eq!(l.runs, 3);
}

#[test]
fn multiple_settings_and_days_sorted_and_atomic() {
    let (t, s) = store();
    s.record_run(&rec(
        "b",
        at(2026, 11, 27, 8, 0, 0, 9),
        1,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((1, 1)),
    ))
    .unwrap();
    s.record_run(&rec(
        "a",
        at(2026, 11, 27, 9, 0, 0, 9),
        1,
        LogStatus::Success,
        counts(2, 0, 0, 0),
        Some((2, 2)),
    ))
    .unwrap();
    s.record_run(&rec(
        "a",
        at(2026, 11, 26, 9, 0, 0, 9),
        1,
        LogStatus::Success,
        counts(4, 0, 0, 0),
        Some((4, 4)),
    ))
    .unwrap();
    let lines = s.load().unwrap();
    let keys: Vec<_> = lines
        .iter()
        .map(|l| (l.date.as_str(), l.setting_id.as_str()))
        .collect();
    assert_eq!(
        keys,
        vec![
            ("2026-11-26", "a"),
            ("2026-11-27", "a"),
            ("2026-11-27", "b")
        ]
    );
    // only daily.jsonl is in the stats folder (no temp files left)
    let names: Vec<_> = fs::read_dir(t.path().join("stats"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["daily.jsonl"]);
    // every line carries v and parses on its own
    for l in fs::read_to_string(s.path()).unwrap().lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        assert_eq!(v["v"], 1);
    }
    // a truncated last line is skipped on load and dropped by the next rewrite
    let mut text = fs::read_to_string(s.path()).unwrap();
    text.push_str("{\"v\":1,\"setting_id\":\"a\",\"da");
    fs::write(s.path(), text).unwrap();
    assert_eq!(s.load().unwrap().len(), 3);
    s.record_run(&rec(
        "a",
        at(2026, 11, 28, 9, 0, 0, 9),
        1,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((5, 5)),
    ))
    .unwrap();
    assert_eq!(s.load().unwrap().len(), 4);
    assert!(!fs::read_to_string(s.path()).unwrap().contains("\"da{"));
}

fn lines_for_series() -> Vec<DailyLine> {
    let mut lines = Vec::new();
    merge(
        &mut lines,
        &rec(
            "a",
            at(2026, 11, 1, 8, 0, 0, 9),
            1,
            LogStatus::Success,
            counts(10, 0, 0, 0),
            Some((100, 1000)),
        ),
    );
    merge(
        &mut lines,
        &rec(
            "a",
            at(2026, 11, 20, 8, 0, 0, 9),
            1,
            LogStatus::Success,
            counts(5, 2, 1, 0),
            Some((104, 1100)),
        ),
    );
    merge(
        &mut lines,
        &rec(
            "b",
            at(2026, 11, 20, 9, 0, 0, 9),
            1,
            LogStatus::Success,
            counts(7, 0, 0, 0),
            Some((7, 70)),
        ),
    );
    merge(
        &mut lines,
        &rec(
            "a",
            at(2026, 11, 28, 8, 0, 0, 9),
            1,
            LogStatus::Success,
            counts(1, 0, 0, 0),
            Some((105, 1110)),
        ),
    );
    lines
}

#[test]
fn series_fill_and_carry_forward_for_7_30_90() {
    let lines = lines_for_series();
    let ids = [id("a"), id("b")];
    let today = day(2026, 11, 28);
    for n in [7u32, 30, 90] {
        let s = daily_series(&lines, &ids, n, today);
        assert_eq!(s.len(), n as usize);
        assert_eq!(s.last().unwrap().date, "2026-11-28");
        let first = day(2026, 11, 28) - time::Duration::days(i64::from(n) - 1);
        assert_eq!(s[0].date, format_date(first));
    }
    let s7 = daily_series(&lines, &ids, 7, today);
    // 11-22 .. 11-28: nothing ran except 11-28; totals carried from 11-20
    assert_eq!(s7[0].date, "2026-11-22");
    assert_eq!((s7[0].added, s7[0].runs), (0, 0));
    assert_eq!(s7[0].total_files, 104 + 7);
    assert_eq!(s7[5].total_files, 111);
    assert_eq!(s7[6].added, 1);
    assert_eq!(s7[6].total_files, 105 + 7);
    assert_eq!(s7[6].total_bytes, 1110 + 70);

    let s30 = daily_series(&lines, &ids, 30, today);
    let d20 = s30.iter().find(|p| p.date == "2026-11-20").unwrap();
    assert_eq!(
        (d20.added, d20.updated, d20.deleted, d20.runs),
        (12, 2, 1, 2)
    );
    assert_eq!(d20.total_files, 111);
    let d10 = s30.iter().find(|p| p.date == "2026-11-10").unwrap();
    assert_eq!(d10.total_files, 100); // carried from 11-01; b has no data yet
    // before any run the total is 0
    let s90 = daily_series(&lines, &ids, 90, today);
    assert_eq!(s90[0].total_files, 0);
    // per-setting view
    let sa = daily_series(&lines, &[id("a")], 7, today);
    assert_eq!(sa[0].total_files, 104);
}

#[test]
fn summary_overall_and_per_setting_with_change_vs_previous_day() {
    let lines = lines_for_series();
    let today = day(2026, 11, 28);
    let current = [
        SettingTotals {
            setting_id: id("a"),
            totals: Totals {
                files: 105,
                bytes: 1110,
            },
        },
        SettingTotals {
            setting_id: id("b"),
            totals: Totals {
                files: 7,
                bytes: 70,
            },
        },
    ];
    let all = summary(&lines, &[id("a"), id("b")], &current, today);
    assert_eq!(all.total_files, 112);
    assert_eq!(all.total_bytes, 1180);
    assert_eq!(all.files_delta, 1); // a: 104 -> 105
    assert_eq!(all.bytes_delta, 10);
    let lr = all.last_run.unwrap();
    assert_eq!(lr.setting_id, "a");
    assert_eq!(lr.status, LogStatus::Success);
    let one = summary(&lines, &[id("b")], &current, today);
    assert_eq!((one.total_files, one.files_delta), (7, 0));
    // a setting with no earlier totals counts from 0
    let fresh = summary(&lines, &[id("b")], &current, day(2026, 11, 20));
    assert_eq!(fresh.files_delta, 7);
    // nothing recorded
    let none = summary(&[], &[id("z")], &[], today);
    assert_eq!((none.total_files, none.files_delta), (0, 0));
    assert!(none.last_run.is_none());
}

#[test]
fn dates_across_midnight_and_offset_changes() {
    let (_t, s) = store();
    // 23:50 at -05:00 is already the next day in UTC; the local date counts
    let late = at(2026, 3, 7, 23, 50, 0, -5);
    s.record_run(&rec(
        "s1",
        late,
        20,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((1, 1)),
    ))
    .unwrap();
    // the run that crosses midnight belongs to the day it started
    let l = &s.load().unwrap()[0];
    assert_eq!(l.date, "2026-03-07");
    assert_eq!(l.last_run_at.date(), day(2026, 3, 8));
    // DST-like change of the offset between two days: each run keeps its own
    let before = at(2026, 3, 8, 1, 30, 0, -5);
    let after = at(2026, 3, 9, 1, 30, 0, -4);
    s.record_run(&rec(
        "s1",
        before,
        1,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((2, 2)),
    ))
    .unwrap();
    s.record_run(&rec(
        "s1",
        after,
        1,
        LogStatus::Success,
        counts(1, 0, 0, 0),
        Some((3, 3)),
    ))
    .unwrap();
    let lines = s.load().unwrap();
    let dates: Vec<_> = lines.iter().map(|l| l.date.as_str()).collect();
    assert_eq!(dates, vec!["2026-03-07", "2026-03-08", "2026-03-09"]);
    let series = daily_series(&lines, &[id("s1")], 3, day(2026, 3, 9));
    assert_eq!(
        series.iter().map(|p| p.runs).collect::<Vec<_>>(),
        vec![1, 1, 1]
    );
    assert_eq!(
        series.iter().map(|p| p.total_files).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    // an offset change inside one day: the date is still the start's local date
    let a = at(2026, 3, 10, 0, 10, 0, 9);
    let b = at(2026, 3, 10, 23, 50, 0, 10);
    let mut v = Vec::new();
    merge(
        &mut v,
        &rec("x", a, 1, LogStatus::Success, counts(1, 0, 0, 0), None),
    );
    merge(
        &mut v,
        &rec("x", b, 1, LogStatus::Success, counts(1, 0, 0, 0), None),
    );
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].runs, 2);
}

fn settings(stale_days: u32) -> Vec<SettingInfo> {
    vec![SettingInfo {
        id: id("s1"),
        name: "myapp".into(),
        enabled: true,
        stale_warning: true,
        stale_warning_days: stale_days,
    }]
}

#[test]
fn long_no_success_semantics() {
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    let d = |days: i64, st: LogStatus| {
        let mut v = Vec::new();
        let start = now - time::Duration::days(days);
        merge(&mut v, &rec("s1", start, 1, st, counts(0, 0, 0, 0), None));
        v
    };
    // 成功 10 days ago, threshold 7: warn
    let a = attention(&d(10, LogStatus::Success), &settings(7), &[], now);
    assert!(matches!(
        a[0],
        Attention::LongNoSuccess {
            days: 10,
            never_succeeded: false,
            threshold_days: 7,
            ..
        }
    ));
    // 一部失敗 counts as a success
    let a = attention(&d(3, LogStatus::PartialFailure), &settings(7), &[], now);
    assert!(
        a.iter()
            .all(|x| !matches!(x, Attention::LongNoSuccess { .. }))
    );
    // but an old 一部失敗 is old
    let a = attention(&d(10, LogStatus::PartialFailure), &settings(7), &[], now);
    assert!(
        a.iter()
            .any(|x| matches!(x, Attention::LongNoSuccess { .. }))
    );
    // only failures for 10 days: never succeeded, warned
    let a = attention(&d(10, LogStatus::Failed), &settings(7), &[], now);
    assert!(a.iter().any(|x| matches!(
        x,
        Attention::LongNoSuccess {
            never_succeeded: true,
            ..
        }
    )));
    assert!(a.iter().any(|x| matches!(
        x,
        Attention::FailedRun {
            status: LogStatus::Failed,
            ..
        }
    )));
    // cancelled and skipped runs are not successes
    assert!(
        attention(&d(10, LogStatus::Cancelled), &settings(7), &[], now)
            .iter()
            .any(|x| matches!(x, Attention::LongNoSuccess { .. }))
    );
    // threshold is per setting
    assert!(attention(&d(10, LogStatus::Success), &settings(14), &[], now).is_empty());
    // exactly at the threshold: not yet
    assert!(attention(&d(7, LogStatus::Success), &settings(7), &[], now).is_empty());
    // disabled or warning off: no warning; no data: none
    let mut st = settings(7);
    st[0].enabled = false;
    assert!(attention(&d(10, LogStatus::Success), &st, &[], now).is_empty());
    st[0].enabled = true;
    st[0].stale_warning = false;
    assert!(attention(&d(10, LogStatus::Success), &st, &[], now).is_empty());
    assert!(attention(&[], &settings(7), &[], now).is_empty());
}

#[test]
fn success_carries_over_days_for_the_stale_check() {
    // success 10 days ago, then failures every day since: still stale, and
    // the failed-run item comes first
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    let mut v = Vec::new();
    merge(
        &mut v,
        &rec(
            "s1",
            now - time::Duration::days(10),
            1,
            LogStatus::Success,
            counts(0, 0, 0, 0),
            None,
        ),
    );
    for n in (0..=3).rev() {
        merge(
            &mut v,
            &rec(
                "s1",
                now - time::Duration::days(n),
                1,
                LogStatus::Failed,
                counts(0, 0, 0, 1),
                None,
            ),
        );
    }
    let a = attention(&v, &settings(7), &[], now);
    assert!(matches!(a[0], Attention::FailedRun { .. }));
    assert!(matches!(
        a[1],
        Attention::LongNoSuccess {
            never_succeeded: false,
            ..
        }
    ));
}

#[test]
fn unreachable_secrets_and_ordering() {
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    let mut v = Vec::new();
    merge(
        &mut v,
        &rec(
            "s1",
            now - time::Duration::hours(2),
            1,
            LogStatus::Success,
            counts(0, 0, 0, 0),
            None,
        ),
    );
    let t = now - time::Duration::hours(1);
    merge(
        &mut v,
        &RunRecord::skipped("s1", SkipKind::DestinationUnreachable, t, t),
    );
    let secrets = [
        SecretWarning {
            setting_id: id("s1"),
            files: 2,
        },
        SecretWarning {
            setting_id: id("s1"),
            files: 0,
        },
        SecretWarning {
            setting_id: id("other"),
            files: 5,
        },
    ];
    let a = attention(&v, &settings(7), &secrets, now);
    assert_eq!(a.len(), 2);
    assert!(matches!(a[0], Attention::DestinationUnreachable { .. }));
    assert!(matches!(a[1], Attention::SecretsWarning { files: 2, .. }));
    // a later success clears the unreachable item
    merge(
        &mut v,
        &rec(
            "s1",
            now - time::Duration::minutes(5),
            1,
            LogStatus::Success,
            counts(0, 0, 0, 0),
            None,
        ),
    );
    let a = attention(&v, &settings(7), &[], now);
    assert!(a.is_empty());
    // a skip for another reason is not "unreachable"
    let t = now - time::Duration::minutes(1);
    merge(&mut v, &RunRecord::skipped("s1", SkipKind::Paused, t, t));
    assert!(attention(&v, &settings(7), &[], now).is_empty());
}

#[test]
fn recent_runs_newest_first_limited_and_tolerant() {
    let t = tempdir().unwrap();
    let cfg = t.path();
    let mut last_paths = Vec::new();
    for (sid, name) in [("s1", "app one"), ("s2", "app two")] {
        for i in 0..7u8 {
            let mut m = meta(Language::En);
            m.setting_id = sid.into();
            m.setting_name = name.into();
            // s1 at 08:00, s2 at 09:00 each day, days 1..=7
            let hour = if sid == "s1" { 8 } else { 9 };
            m.started_at = at(2026, 11, 20 + i, hour, 0, 0, 9);
            let dir = logger::local_log_dir(cfg, sid);
            let targets = LogTargets {
                local_dir: dir.clone(),
                dest_dir: None,
            };
            if i == 6 && sid == "s2" {
                // a skipped run
                let out = write_skipped(&m, &dir, SkipKind::LockBusy, None, m.started_at).unwrap();
                last_paths.push(out.local.jsonl);
            } else {
                let mut plan_less = report();
                plan_less.started_at = m.started_at;
                plan_less.finished_at = m.started_at + time::Duration::seconds(12);
                let mut lg = logger::RunLogger::begin(&m, &targets).unwrap();
                for a in &plan_less.actions {
                    lg.log_action(None, a);
                }
                let out = lg.finish(&plan_less);
                last_paths.push(out.local.jsonl);
            }
        }
    }
    // unrelated and broken files are ignored / tolerated
    let d1 = logger::local_log_dir(cfg, "s1");
    fs::write(d1.join("notes.jsonl"), "x").unwrap();
    fs::write(
        d1.join("2026-11-30_000000.jsonl"),
        "{\"v\":1,\"type\":\"run_st",
    )
    .unwrap();
    // crash: newest s1 log has no run_end
    let crashed = d1.join("2026-11-26_080000.jsonl");
    let txt = fs::read_to_string(&crashed).unwrap();
    let cut = txt.find("{\"v\":1,\"type\":\"run_end\"").unwrap();
    fs::write(&crashed, &txt[..cut + 10]).unwrap();

    let runs = recent_runs(cfg, &[id("s1"), id("s2")], RECENT_RUNS);
    assert_eq!(runs.len(), 10);
    let times: Vec<_> = runs.iter().map(|r| r.started_at).collect();
    let mut sorted = times.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(times, sorted);
    // newest: s2 on day 26 (skipped), then s1 on day 26 (crashed), then s2 day 25...
    assert_eq!(runs[0].setting_id, "s2");
    assert_eq!(runs[0].status, Some(LogStatus::Skipped));
    assert_eq!(runs[0].reason.as_deref(), Some("lock_busy"));
    assert_eq!(runs[1].setting_id, "s1");
    assert_eq!(runs[1].status, None);
    assert_eq!(runs[2].setting_id, "s2");
    assert_eq!(runs[2].status, Some(LogStatus::PartialFailure));
    assert_eq!(runs[2].counts.added, 1);
    assert_eq!(runs[2].setting_name, "app two");
    // secret-looking file counts: known for new logs, unknown without an end
    assert_eq!(runs[0].secret_files, Some(0));
    assert_eq!(runs[1].secret_files, None);
    assert_eq!(runs[2].secret_files, Some(0));
    // per-setting view
    let one = recent_runs(cfg, &[id("s1")], 3);
    assert_eq!(one.len(), 3);
    assert!(one.iter().all(|r| r.setting_id == "s1"));
    // missing logs folder
    assert!(recent_runs(cfg, &[id("none")], 10).is_empty());
}

#[test]
fn deletion_threshold_stop_is_attention_but_user_cancel_is_not() {
    use crate::copier::Refusal;
    use crate::planner::SafetyReason;
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    let mut r = report();
    r.status = crate::copier::RunStatus::Cancelled;
    r.refused = Some(Refusal::NotConfirmed {
        reason: SafetyReason::TooManyDeletions {
            deletions: 50,
            manifest_count: 100,
            threshold_percent: 30,
            min_count: 10,
        },
    });
    let stop = RunRecord::from_report("s1", &r, None);
    assert_eq!(stop.stop_reason.as_deref(), Some(STOP_TOO_MANY_DELETIONS));
    let mut v = Vec::new();
    merge(&mut v, &stop);
    let a = attention(&v, &settings(7), &[], now);
    assert!(matches!(a[0], Attention::StoppedByDeletionThreshold { .. }));
    // insufficient space is a failure elsewhere, not this item
    r.refused = Some(Refusal::Abort {
        reason: SafetyReason::InsufficientSpace {
            free_bytes: 0,
            bytes_to_write: 1,
            min_free_bytes: 1,
        },
    });
    assert_eq!(RunRecord::from_report("s1", &r, None).stop_reason, None);
    // user cancel: cancelled, no refusal
    r.refused = None;
    r.cancelled = true;
    let mut v = Vec::new();
    merge(&mut v, &RunRecord::from_report("s1", &r, None));
    assert!(attention(&v, &settings(7), &[], now).is_empty());
    // a later normal run clears the item
    let mut v = Vec::new();
    merge(&mut v, &stop);
    merge(
        &mut v,
        &rec("s1", now, 1, LogStatus::Success, counts(0, 0, 0, 0), None),
    );
    assert!(attention(&v, &settings(7), &[], now).is_empty());
}
