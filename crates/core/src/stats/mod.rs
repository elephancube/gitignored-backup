//! Dashboard aggregation (spec ch.8, 11.12).
//!
//! `<app_config_dir>/stats/daily.jsonl` keeps one line per (setting, local
//! date) and is never pruned with the logs. Totals (files, bytes) come from
//! the manifests, passed in by the caller; destinations are never scanned.
//!
//! Dates are local dates: a run belongs to the date of its `started_at` in
//! the UTC offset that value carries (the same date as in its log file name).
//! "Now" is a parameter everywhere, so a change of the UTC offset (DST) or a
//! run over midnight needs no special handling: each run keeps its own
//! offset.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::{Date, Duration, Month, OffsetDateTime};

use crate::copier::{Refusal, RunCounts, RunReport};
use crate::dest;
use crate::logger::{self, LogStatus, SkipKind};
use crate::planner::SafetyReason;

/// `stop_reason` of a run stopped by the deletion threshold (11.6).
pub const STOP_TOO_MANY_DELETIONS: &str = "too_many_deletions";

/// Version of the `daily.jsonl` format.
pub const STATS_VERSION: u32 = 1;

/// Default threshold of the "long time without success" warning (days).
pub const DEFAULT_STALE_DAYS: u32 = 7;

/// Recent runs shown on the dashboard.
pub const RECENT_RUNS: usize = 10;

// --------------------------------------------------------------- records

/// Files and bytes in a backup, from its manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Totals {
    pub files: u64,
    pub bytes: u64,
}

/// `Totals` of one setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingTotals {
    pub setting_id: String,
    pub totals: Totals,
}

/// What [`StatsStore::record_run`] needs to know about a finished run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub setting_id: String,
    /// Local time of the start (its offset decides the date).
    pub started_at: OffsetDateTime,
    pub ended_at: OffsetDateTime,
    pub status: LogStatus,
    /// `skipped` runs: the [`SkipKind::code`].
    pub reason: Option<String>,
    /// Why a run was stopped before it started: [`STOP_TOO_MANY_DELETIONS`]
    /// when `RunReport::refused` carries `TooManyDeletions`. A user's cancel
    /// has none.
    pub stop_reason: Option<String>,
    pub counts: RunCounts,
    /// Manifest totals after the run. `None` when the run did not reach the
    /// manifest (skipped, failed early): the previous totals stay.
    pub totals: Option<Totals>,
    /// A backup run, or a "Clean up files no longer in scope" run.
    pub kind: RunKind,
}

/// What a recorded run was. Only backup runs decide a setting's state on the
/// dashboard ("last result", "no success for a long time").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunKind {
    #[default]
    Backup,
    /// "Clean up files no longer in scope" (ch.4): its moved-aside files and the
    /// new totals are counted, but it never changes `runs`, `last_status`,
    /// `last_reason`, `last_stop_reason`, `last_run_at` or `last_success_at`
    /// (a cleanup is not a backup). Not recorded when the setting has no line yet.
    Cleanup,
}

impl RunRecord {
    pub fn from_report(setting_id: &str, report: &RunReport, totals: Option<Totals>) -> Self {
        Self {
            setting_id: setting_id.to_string(),
            started_at: report.started_at,
            ended_at: report.finished_at,
            status: report.status.into(),
            reason: None,
            stop_reason: match &report.refused {
                Some(
                    Refusal::Abort {
                        reason: SafetyReason::TooManyDeletions { .. },
                    }
                    | Refusal::NotConfirmed {
                        reason: SafetyReason::TooManyDeletions { .. },
                    },
                ) => Some(STOP_TOO_MANY_DELETIONS.to_string()),
                _ => None,
            },
            counts: report.counts,
            totals,
            kind: RunKind::Backup,
        }
    }

    pub fn skipped(
        setting_id: &str,
        kind: SkipKind,
        started_at: OffsetDateTime,
        ended_at: OffsetDateTime,
    ) -> Self {
        Self {
            setting_id: setting_id.to_string(),
            started_at,
            ended_at,
            status: LogStatus::Skipped,
            reason: Some(kind.code().to_string()),
            stop_reason: None,
            counts: RunCounts::default(),
            totals: None,
            kind: RunKind::Backup,
        }
    }
}

/// One line of `daily.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyLine {
    pub v: u32,
    pub setting_id: String,
    /// Local date, `YYYY-MM-DD`.
    pub date: String,
    #[serde(default)]
    pub added: u64,
    #[serde(default)]
    pub updated: u64,
    /// Moved to `versions/` (blocked folders).
    #[serde(default)]
    pub retired: u64,
    /// Moved to `deleted/` (sync mode).
    #[serde(default)]
    pub deleted: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub runs: u32,
    pub last_status: LogStatus,
    /// `skipped` runs: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
    /// Latest run only: why it was stopped (`too_many_deletions`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_stop_reason: Option<String>,
    /// End of the latest run of the day.
    #[serde(with = "time::serde::rfc3339")]
    pub last_run_at: OffsetDateTime,
    /// End of the latest success (成功 or 一部失敗) up to this day.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_success_at: Option<OffsetDateTime>,
    /// Totals after the last run of the day that knew them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_files: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

impl DailyLine {
    pub fn parsed_date(&self) -> Option<Date> {
        parse_date(&self.date)
    }
}

pub fn format_date(d: Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

pub fn parse_date(s: &str) -> Option<Date> {
    if s.len() != 10 {
        return None;
    }
    let mut it = s.split('-');
    let y: i32 = it.next()?.parse().ok()?;
    let m: u8 = it.next()?.parse().ok()?;
    let d: u8 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Date::from_calendar_date(y, Month::try_from(m).ok()?, d).ok()
}

// ----------------------------------------------------------------- store

/// `daily.jsonl`.
#[derive(Debug, Clone)]
pub struct StatsStore {
    path: PathBuf,
}

impl StatsStore {
    /// `<app_config_dir>/stats/daily.jsonl`.
    pub fn new(app_config_dir: &Path) -> Self {
        Self {
            path: app_config_dir.join("stats").join("daily.jsonl"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All lines. A missing file is empty; lines that cannot be read (a cut
    /// off last line, a newer format) are skipped.
    pub fn load(&self) -> io::Result<Vec<DailyLine>> {
        let f = match fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for line in BufReader::new(f).split(b'\n') {
            let line = line?;
            let s = String::from_utf8_lossy(&line);
            if let Ok(l) = serde_json::from_str::<DailyLine>(s.trim())
                && l.v <= STATS_VERSION
                && l.parsed_date().is_some()
            {
                out.push(l);
            }
        }
        Ok(out)
    }

    /// Merge a finished run into its day's line and rewrite the file
    /// atomically (temp file + rename). Call it once per run, from one place
    /// at a time (the orchestrator serializes runs).
    pub fn record_run(&self, rec: &RunRecord) -> io::Result<()> {
        let mut lines = self.load()?;
        merge(&mut lines, rec);
        self.save(&mut lines)
    }

    fn save(&self, lines: &mut [DailyLine]) -> io::Result<()> {
        lines.sort_by(|a, b| (&a.date, &a.setting_id).cmp(&(&b.date, &b.setting_id)));
        let mut out = String::new();
        for l in lines.iter() {
            out.push_str(&serde_json::to_string(l).map_err(io::Error::other)?);
            out.push('\n');
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        dest::atomic_write(&self.path, out.as_bytes())
    }
}

/// Add `rec` to the line of its (setting, date), or start a new line.
pub fn merge(lines: &mut Vec<DailyLine>, rec: &RunRecord) {
    let date = format_date(rec.started_at.date());
    let c = &rec.counts;
    let idx = lines
        .iter()
        .position(|l| l.setting_id == rec.setting_id && l.date == date);
    if rec.kind == RunKind::Cleanup {
        merge_cleanup(lines, rec, &date, idx);
        return;
    }
    let success_at = rec.status.counts_as_success().then_some(rec.ended_at);
    let Some(idx) = idx else {
        // The newest earlier success carries over.
        let carried = lines
            .iter()
            .filter(|l| l.setting_id == rec.setting_id)
            .filter_map(|l| l.last_success_at)
            .max();
        lines.push(DailyLine {
            v: STATS_VERSION,
            setting_id: rec.setting_id.clone(),
            date,
            added: c.added,
            updated: c.updated,
            retired: c.moved_to_versions,
            deleted: c.moved_to_deleted,
            errors: c.errors,
            runs: 1,
            last_status: rec.status,
            last_reason: rec.reason.clone(),
            last_stop_reason: rec.stop_reason.clone(),
            last_run_at: rec.ended_at,
            last_success_at: success_at.into_iter().chain(carried).max(),
            total_files: rec.totals.map(|t| t.files),
            total_bytes: rec.totals.map(|t| t.bytes),
        });
        return;
    };
    let l = &mut lines[idx];
    l.added += c.added;
    l.updated += c.updated;
    l.retired += c.moved_to_versions;
    l.deleted += c.moved_to_deleted;
    l.errors += c.errors;
    l.runs += 1;
    if let Some(s) = success_at {
        l.last_success_at = Some(l.last_success_at.map_or(s, |o| o.max(s)));
    }
    // An out-of-order record must not replace the state of a later run.
    if rec.ended_at >= l.last_run_at {
        l.last_status = rec.status;
        l.last_reason.clone_from(&rec.reason);
        l.last_stop_reason.clone_from(&rec.stop_reason);
        l.last_run_at = rec.ended_at;
        if let Some(t) = rec.totals {
            l.total_files = Some(t.files);
            l.total_bytes = Some(t.bytes);
        }
    }
}

/// A cleanup run: counts and totals only; the state of the setting is carried
/// from its latest line.
fn merge_cleanup(lines: &mut Vec<DailyLine>, rec: &RunRecord, date: &str, idx: Option<usize>) {
    let idx = match idx {
        Some(i) => i,
        None => {
            let Some(latest) = lines
                .iter()
                .filter(|l| l.setting_id == rec.setting_id)
                .max_by(|a, b| a.date.cmp(&b.date))
                .cloned()
            else {
                return;
            };
            lines.push(DailyLine {
                date: date.to_string(),
                added: 0,
                updated: 0,
                retired: 0,
                deleted: 0,
                errors: 0,
                runs: 0,
                ..latest
            });
            lines.len() - 1
        }
    };
    let c = &rec.counts;
    let l = &mut lines[idx];
    l.added += c.added;
    l.updated += c.updated;
    l.retired += c.moved_to_versions;
    l.deleted += c.moved_to_deleted;
    l.errors += c.errors;
    if let Some(t) = rec.totals {
        l.total_files = Some(t.files);
        l.total_bytes = Some(t.bytes);
    }
}

// --------------------------------------------------------------- readers

/// The latest line of each setting among `ids`.
fn latest_lines<'a>(lines: &'a [DailyLine], ids: &[String]) -> BTreeMap<&'a str, &'a DailyLine> {
    let mut m: BTreeMap<&str, &DailyLine> = BTreeMap::new();
    for l in lines.iter().filter(|l| ids.contains(&l.setting_id)) {
        match m.get(l.setting_id.as_str()) {
            Some(o) if o.last_run_at >= l.last_run_at => {}
            _ => {
                m.insert(l.setting_id.as_str(), l);
            }
        }
    }
    m
}

/// Totals of a setting at the end of `day`, carried forward from the last
/// earlier line that had them.
fn totals_on(lines: &[DailyLine], id: &str, day: Date) -> Option<Totals> {
    lines
        .iter()
        .filter(|l| l.setting_id == id)
        .filter_map(|l| Some((l.parsed_date()?, l.total_files?, l.total_bytes.unwrap_or(0))))
        .filter(|(d, _, _)| *d <= day)
        .max_by_key(|(d, _, _)| *d)
        .map(|(_, files, bytes)| Totals { files, bytes })
}

/// Latest run of the dashboard summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub setting_id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub status: LogStatus,
    pub reason: Option<String>,
}

/// The summary area (ch.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub last_run: Option<LastRun>,
    pub total_files: u64,
    pub total_bytes: u64,
    /// Change of the file count against the end of the previous day.
    pub files_delta: i64,
    pub bytes_delta: i64,
}

fn signed(a: u64, b: u64) -> i64 {
    i64::try_from(a).unwrap_or(i64::MAX) - i64::try_from(b).unwrap_or(i64::MAX)
}

/// Summary of the settings `ids` (all settings for the overall view, one for
/// a single setting). `current` are the manifest totals now (settings not
/// listed count as 0); the change is against the totals recorded up to the
/// day before `today`, and a setting without earlier totals counts from 0.
pub fn summary(
    lines: &[DailyLine],
    ids: &[String],
    current: &[SettingTotals],
    today: Date,
) -> Summary {
    let mut files = 0;
    let mut bytes = 0;
    let mut prev_files = 0;
    let mut prev_bytes = 0;
    let yesterday = today - Duration::days(1);
    for id in ids {
        if let Some(c) = current.iter().find(|c| &c.setting_id == id) {
            files += c.totals.files;
            bytes += c.totals.bytes;
        }
        if let Some(p) = totals_on(lines, id, yesterday) {
            prev_files += p.files;
            prev_bytes += p.bytes;
        }
    }
    let last_run = latest_lines(lines, ids)
        .into_values()
        .max_by_key(|l| l.last_run_at)
        .map(|l| LastRun {
            setting_id: l.setting_id.clone(),
            at: l.last_run_at,
            status: l.last_status,
            reason: l.last_reason.clone(),
        });
    Summary {
        last_run,
        total_files: files,
        total_bytes: bytes,
        files_delta: signed(files, prev_files),
        bytes_delta: signed(bytes, prev_bytes),
    }
}

/// One day of the chart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayPoint {
    pub date: String,
    pub added: u64,
    pub updated: u64,
    pub retired: u64,
    pub deleted: u64,
    pub errors: u64,
    pub runs: u32,
    /// Total files at the end of the day (carried forward over days without
    /// a run; 0 before the first one).
    pub total_files: u64,
    pub total_bytes: u64,
}

/// The last `days` days up to and including `today` (oldest first), one
/// point per day: days without a run are zeros, except the totals, which
/// carry forward. The "all" view sums the settings `ids`.
pub fn daily_series(lines: &[DailyLine], ids: &[String], days: u32, today: Date) -> Vec<DayPoint> {
    let mut out = Vec::new();
    for back in (0..i64::from(days)).rev() {
        let day = today - Duration::days(back);
        let key = format_date(day);
        let mut p = DayPoint {
            date: key.clone(),
            added: 0,
            updated: 0,
            retired: 0,
            deleted: 0,
            errors: 0,
            runs: 0,
            total_files: 0,
            total_bytes: 0,
        };
        for l in lines
            .iter()
            .filter(|l| l.date == key && ids.contains(&l.setting_id))
        {
            p.added += l.added;
            p.updated += l.updated;
            p.retired += l.retired;
            p.deleted += l.deleted;
            p.errors += l.errors;
            p.runs += l.runs;
        }
        for id in ids {
            if let Some(t) = totals_on(lines, id, day) {
                p.total_files += t.files;
                p.total_bytes += t.bytes;
            }
        }
        out.push(p);
    }
    out
}

/// One of the last runs, from the local logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRun {
    pub setting_id: String,
    pub setting_name: String,
    pub started_at: OffsetDateTime,
    /// `None`: the log has no end line (crash or still running).
    pub status: Option<LogStatus>,
    pub reason: Option<String>,
    pub counts: RunCounts,
    /// `run_end.secret_files`: secret-looking files in the run. `None`: no
    /// end line, or a log written before the count was recorded (unknown).
    pub secret_files: Option<u64>,
    pub jsonl: PathBuf,
}

/// The newest `limit` runs of the settings `ids`, newest first, from
/// `<app_config_dir>/logs/<setting id>/*.jsonl` (only `run_start` and
/// `run_end` are read; unreadable or truncated files are tolerated).
pub fn recent_runs(app_config_dir: &Path, ids: &[String], limit: usize) -> Vec<RecentRun> {
    let mut all = Vec::new();
    for id in ids {
        let dir = logger::local_log_dir(app_config_dir, id);
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        // File names sort by time; only the newest `limit` per setting can
        // be among the newest overall.
        let mut names: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(logger::is_local_jsonl_name)
            })
            .collect();
        names.sort();
        let mut taken = 0;
        for path in names.into_iter().rev() {
            if taken >= limit {
                break;
            }
            let Ok(Some(s)) = logger::read_summary(&path) else {
                continue;
            };
            taken += 1;
            all.push(RecentRun {
                setting_id: id.clone(),
                setting_name: s.start.setting_name,
                started_at: s.start.started_at,
                status: s.end.as_ref().map(|e| e.status),
                reason: s.end.as_ref().and_then(|e| e.reason.clone()),
                counts: s.end.as_ref().map(|e| e.counts).unwrap_or_default(),
                secret_files: s.end.as_ref().and_then(|e| e.secret_files),
                jsonl: path,
            });
        }
    }
    all.sort_by_key(|r| std::cmp::Reverse(r.started_at));
    all.truncate(limit);
    all
}

// ------------------------------------------------------------- attention

/// A setting, as far as the attention checks need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// `BackupSetting::stale_warning`.
    pub stale_warning: bool,
    /// `BackupSetting::stale_warning_days` (default [`DEFAULT_STALE_DAYS`]).
    pub stale_warning_days: u32,
}

/// Secrets found in a setting that need the user's attention (11.16); the
/// caller decides what is listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretWarning {
    pub setting_id: String,
    pub files: usize,
}

/// An item of the "注意" area. Listed by importance: failed runs and runs stopped by the deletion threshold,
/// unreachable destinations, long time without success, secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attention {
    /// The latest run was 失敗 or 一部失敗.
    FailedRun {
        setting_id: String,
        status: LogStatus,
        at: OffsetDateTime,
    },
    /// The latest run was stopped because deletions exceeded the threshold
    /// (11.6). A user's cancel is not listed.
    StoppedByDeletionThreshold {
        setting_id: String,
        at: OffsetDateTime,
    },
    /// The latest run was skipped because the destination was unreachable.
    DestinationUnreachable {
        setting_id: String,
        at: OffsetDateTime,
    },
    /// No success (成功 / 一部失敗, 11.9) for more than `threshold_days`.
    /// `days`: calendar days since the last success, or since the first
    /// recorded run when there was never a success.
    LongNoSuccess {
        setting_id: String,
        days: i64,
        never_succeeded: bool,
        threshold_days: u32,
    },
    SecretsWarning {
        setting_id: String,
        files: usize,
    },
}

/// The attention items for `settings`. Settings with no recorded run produce
/// none (nothing ran yet, 11.10).
pub fn attention(
    lines: &[DailyLine],
    settings: &[SettingInfo],
    secrets: &[SecretWarning],
    now: OffsetDateTime,
) -> Vec<Attention> {
    let ids: Vec<String> = settings.iter().map(|s| s.id.clone()).collect();
    let latest = latest_lines(lines, &ids);
    let mut failed = Vec::new();
    let mut unreachable = Vec::new();
    let mut stale = Vec::new();
    for s in settings {
        let Some(last) = latest.get(s.id.as_str()) else {
            continue;
        };
        if last.last_stop_reason.as_deref() == Some(STOP_TOO_MANY_DELETIONS) {
            failed.push(Attention::StoppedByDeletionThreshold {
                setting_id: s.id.clone(),
                at: last.last_run_at,
            });
        }
        match last.last_status {
            LogStatus::Failed | LogStatus::PartialFailure => failed.push(Attention::FailedRun {
                setting_id: s.id.clone(),
                status: last.last_status,
                at: last.last_run_at,
            }),
            LogStatus::Skipped
                if last.last_reason.as_deref() == Some(SkipKind::DestinationUnreachable.code()) =>
            {
                unreachable.push(Attention::DestinationUnreachable {
                    setting_id: s.id.clone(),
                    at: last.last_run_at,
                });
            }
            _ => {}
        }
        if !s.enabled || !s.stale_warning {
            continue;
        }
        let threshold = Duration::days(i64::from(s.stale_warning_days));
        let mine = || lines.iter().filter(|l| l.setting_id == s.id);
        let (since, never) = match mine().filter_map(|l| l.last_success_at).max() {
            Some(t) => (t, false),
            None => match mine().map(|l| l.last_run_at).min() {
                Some(t) => (t, true),
                None => continue,
            },
        };
        if now - since > threshold {
            stale.push(Attention::LongNoSuccess {
                setting_id: s.id.clone(),
                days: (now.date() - since.to_offset(now.offset()).date()).whole_days(),
                never_succeeded: never,
                threshold_days: s.stale_warning_days,
            });
        }
    }
    let mut out = failed;
    out.extend(unreachable);
    out.extend(stale);
    out.extend(
        secrets
            .iter()
            .filter(|w| w.files > 0 && ids.contains(&w.setting_id))
            .map(|w| Attention::SecretsWarning {
                setting_id: w.setting_id.clone(),
                files: w.files,
            }),
    );
    out
}
