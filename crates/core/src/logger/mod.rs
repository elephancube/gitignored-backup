//! Run log writing (spec ch.6, 11.12).
//!
//! One run produces one JSON Lines file (the source of truth) and one text
//! file (a rendering of the same events), written to two places:
//!
//! * local: `<app_config_dir>/logs/<setting id>/YYYY-MM-DD_HHMMSS.{jsonl,log}`
//! * destination: `<project>/.gitignored-backup/logs/YYYY-MM-DD_HHMMSS_<PC>.{jsonl,log}`
//!
//! The orchestrator uses [`RunLogger`]: `begin`, then `log_plan_items` and
//! `log_action` while the run goes on (events are streamed to disk, a long
//! run is never held in memory), then `finish`. [`write_run`] does all of it
//! for a finished [`RunReport`]; [`write_skipped`] writes the short log of a
//! run that never got to execute.
//!
//! Which skipped runs the orchestrator logs (policy, the API stays general):
//! `destination_unreachable`, `lock_busy` and `paused` are logged;
//! `previous_run_active` and `disabled` are not (they would only add noise).
//!
//! Failures never fail the run: the local log is written first and is
//! complete; the destination copy is best effort (written to a temp file next
//! to its final name and renamed when the run ends) and a failure there is
//! recorded as a `warning` line in the local log.

mod prune;
mod read;
mod text;

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

use crate::config::Language;
use crate::copier::{
    ActionNote, ActionReport, FatalError, OpKind, Outcome, Refusal, RunCounts, RunReport,
    RunStatus, RunWarning,
};
use crate::dest;
use crate::planner::{Issue, ItemLevel, Mode, Plan, PlanItem, Trigger};

pub use prune::{PruneReport, prune_dest_logs, prune_local_logs};
pub use read::{ReadLog, RunSummary, read_lines, read_summary};
pub use text::human_size;

/// Version of the JSON Lines format (`"v"` on every line).
pub const LOG_VERSION: u32 = 1;

/// Lines between two flushes of the buffered writers.
pub const FLUSH_EVERY: u32 = 50;

const TEMP_SUFFIX: &str = dest::TEMP_SUFFIX;
const RENAME_BUDGET: Duration = Duration::from_secs(2);

// ------------------------------------------------------------------ types

/// Final state of a logged run: [`RunStatus`] plus `skipped` (11.9), a run
/// that never got to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStatus {
    Success,
    PartialFailure,
    Failed,
    Cancelled,
    Skipped,
}

impl LogStatus {
    /// 成功 and 一部失敗 count as a success for the "long time without
    /// success" warning (11.9).
    pub fn counts_as_success(self) -> bool {
        matches!(self, Self::Success | Self::PartialFailure)
    }
}

impl From<RunStatus> for LogStatus {
    fn from(s: RunStatus) -> Self {
        match s {
            RunStatus::Success => Self::Success,
            RunStatus::PartialFailure => Self::PartialFailure,
            RunStatus::Failed => Self::Failed,
            RunStatus::Cancelled => Self::Cancelled,
        }
    }
}

/// Why a run did not execute (11.9 スキップ).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    DestinationUnreachable,
    LockBusy,
    Disabled,
    Paused,
    PreviousRunActive,
    /// A non-manual run before the first manual run (11.10). Not logged.
    FirstRunRequired,
}

impl SkipKind {
    /// The `reason` string of the `run_end` line.
    pub fn code(self) -> &'static str {
        match self {
            Self::DestinationUnreachable => "destination_unreachable",
            Self::LockBusy => "lock_busy",
            Self::Disabled => "disabled",
            Self::Paused => "paused",
            Self::PreviousRunActive => "previous_run_active",
            Self::FirstRunRequired => "first_run_required",
        }
    }
}

/// What the logger needs to know about the run besides the plan and report.
#[derive(Debug, Clone)]
pub struct RunMeta {
    pub run_id: String,
    pub setting_id: String,
    pub setting_name: String,
    pub mode: Mode,
    pub trigger: Trigger,
    /// PC name (also the suffix of destination log names).
    pub host: String,
    pub target_folder: String,
    pub destination: String,
    /// Local time of the start; its UTC offset decides the dates in names.
    pub started_at: OffsetDateTime,
    pub app_version: String,
    /// The app resolves `Auto` from the OS language before the run; a stray
    /// `Auto` is treated as English.
    pub language: Language,
}

/// Where a run's log goes.
#[derive(Debug, Clone)]
pub struct LogTargets {
    /// `<app_config_dir>/logs/<setting id>` (see [`local_log_dir`]); created.
    pub local_dir: PathBuf,
    /// `<project>/.gitignored-backup/logs` (see [`dest_log_dir`]). Only the
    /// `logs` folder itself is created; the management folder must exist.
    /// `None`: destination not reachable, local only.
    pub dest_dir: Option<PathBuf>,
}

/// The two files of one log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPaths {
    pub jsonl: PathBuf,
    pub text: PathBuf,
}

/// What [`RunLogger::finish`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOutcome {
    pub local: LogPaths,
    /// Set when the destination copy was written.
    pub dest: Option<LogPaths>,
    /// Why the destination copy is missing (also a `warning` line in the
    /// local log). `None` when it was written or there was no destination.
    pub dest_error: Option<String>,
    /// The first error writing the local log, if any (the run goes on).
    pub local_error: Option<String>,
}

/// Local log folder of a setting. The id is made safe for a file name.
pub fn local_log_dir(app_config_dir: &Path, setting_id: &str) -> PathBuf {
    app_config_dir
        .join("logs")
        .join(sanitize_component(setting_id, 64, "setting"))
}

/// Destination log folder inside the management folder.
pub fn dest_log_dir(meta_dir: &Path) -> PathBuf {
    meta_dir.join("logs")
}

/// Make `s` usable as one file-name component on Windows and macOS: letters,
/// digits, `-` and `.` are kept (also non-ASCII letters), everything else
/// (including `_`, the separator in destination log names) becomes `_`.
/// Trailing dots / spaces are cut, the length is limited, an empty result
/// becomes `fallback`.
pub fn sanitize_component(s: &str, max_chars: usize, fallback: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(max_chars)
        .collect();
    let trimmed = mapped.trim_end_matches(['.', ' ']).trim_start_matches('.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// PC name as used in destination log names.
pub fn sanitize_pc_name(host: &str) -> String {
    sanitize_component(host, 64, "pc")
}

/// `YYYY-MM-DD_HHMMSS` in the offset of `t`.
pub fn file_stamp(t: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

// ------------------------------------------------------------ JSON lines

/// One line of a log (without the `"v"` field).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LogBody {
    RunStart(RunStart),
    File(FileLine),
    Warning(WarningLine),
    RunEnd(RunEnd),
}

#[derive(Serialize)]
struct EnvelopeRef<'a> {
    v: u32,
    #[serde(flatten)]
    body: &'a LogBody,
}

#[derive(Deserialize)]
pub(crate) struct Envelope {
    pub v: u32,
    #[serde(flatten)]
    pub body: LogBody,
}

/// Line 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStart {
    pub run_id: String,
    pub setting_id: String,
    pub setting_name: String,
    pub mode: Mode,
    pub trigger: Trigger,
    pub host: String,
    pub target_folder: String,
    pub destination: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    pub app_version: String,
}

/// What happened to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOp {
    Add,
    Update,
    Refresh,
    CreateDir,
    /// Moved to `versions/` because it blocked a folder (not a deletion).
    Retire,
    MoveDeleted,
    Forget,
    Skip,
    Error,
}

impl From<OpKind> for FileOp {
    fn from(k: OpKind) -> Self {
        match k {
            OpKind::Add => Self::Add,
            OpKind::Update => Self::Update,
            OpKind::RefreshRecord => Self::Refresh,
            OpKind::CreateDir => Self::CreateDir,
            OpKind::MoveToVersions => Self::Retire,
            OpKind::MoveToDeleted => Self::MoveDeleted,
            OpKind::ForgetRecord => Self::Forget,
        }
    }
}

/// A `file` line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileLine {
    pub op: FileOp,
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stored_name: String,
    #[serde(default)]
    pub size: u64,
    /// Short machine-readable code: why it was added/updated (`new`,
    /// `changed`, ...), skipped (`preset`, `too_large`, ...) or failed
    /// (`write`, `source_locked`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Detail of `reason` that is not a path (a pattern, a size limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Error message, for `op = error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For `skip` / `error` lines of a planned action: the action that did
    /// not happen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intended: Option<FileOp>,
    /// Plan items only: `skip`, `warn` or `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub encrypted: bool,
    /// The file looks like a secret (11.16; scanned files only). Only the
    /// path is logged, never the content.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_secret: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<ActionNote>,
}

/// A problem that did not stop the run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarningLine {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// `kind` + message of a fatal error or a refusal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub kind: String,
    pub message: String,
}

/// Last line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEnd {
    pub status: LogStatus,
    /// `skipped` runs: a [`SkipKind::code`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub counts: RunCounts,
    pub bytes_written: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fatal: Option<ErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<ErrorInfo>,
    #[serde(with = "time::serde::rfc3339")]
    pub ended_at: OffsetDateTime,
    /// Number of distinct paths of the `file` lines with `is_secret` (filled
    /// in by [`RunLogger::close`]). `None`: a log written before this field
    /// existed (unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_files: Option<u64>,
}

impl RunStart {
    fn from_meta(m: &RunMeta) -> Self {
        Self {
            run_id: m.run_id.clone(),
            setting_id: m.setting_id.clone(),
            setting_name: m.setting_name.clone(),
            mode: m.mode,
            trigger: m.trigger,
            host: m.host.clone(),
            target_folder: m.target_folder.clone(),
            destination: m.destination.clone(),
            started_at: m.started_at,
            app_version: m.app_version.clone(),
        }
    }
}

impl RunEnd {
    /// The `run_end` line of a finished run.
    pub fn from_report(report: &RunReport) -> Self {
        let duration = (report.finished_at - report.started_at).max(TimeDuration::ZERO);
        Self {
            status: report.status.into(),
            reason: None,
            detail: None,
            counts: report.counts,
            bytes_written: report.bytes_written,
            duration_ms: u64::try_from(duration.whole_milliseconds()).unwrap_or(0),
            cancelled: report.cancelled,
            fatal: report.fatal.as_ref().map(fatal_info),
            refused: report.refused.as_ref().map(refusal_info),
            ended_at: report.finished_at,
            secret_files: None,
        }
    }

    /// The `run_end` line of a run that did not execute.
    pub fn skipped(
        kind: SkipKind,
        detail: Option<String>,
        started_at: OffsetDateTime,
        ended_at: OffsetDateTime,
    ) -> Self {
        let duration = (ended_at - started_at).max(TimeDuration::ZERO);
        Self {
            status: LogStatus::Skipped,
            reason: Some(kind.code().to_string()),
            detail,
            counts: RunCounts::default(),
            bytes_written: 0,
            duration_ms: u64::try_from(duration.whole_milliseconds()).unwrap_or(0),
            cancelled: false,
            fatal: None,
            refused: None,
            ended_at,
            secret_files: None,
        }
    }
}

fn value_kind(v: &Value) -> String {
    v.get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

fn fatal_info(f: &FatalError) -> ErrorInfo {
    let v = serde_json::to_value(f).unwrap_or(Value::Null);
    ErrorInfo {
        kind: value_kind(&v),
        message: f.to_string(),
    }
}

fn refusal_info(r: &Refusal) -> ErrorInfo {
    let v = serde_json::to_value(r).unwrap_or(Value::Null);
    let reason = match r {
        Refusal::Abort { reason } | Refusal::NotConfirmed { reason } => {
            serde_json::to_value(reason).unwrap_or(Value::Null)
        }
    };
    ErrorInfo {
        kind: value_kind(&v),
        message: compact(&reason),
    }
}

/// Compact one-line text of a JSON value (strings without quotes).
fn compact(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Code and optional detail of a plan issue / skip reason, taken from its
/// serialized form (`kind`, and for scanner reasons the nested `kind`).
fn issue_code(issue: &Issue) -> (String, Option<String>, Option<String>) {
    let mut v = serde_json::to_value(issue).unwrap_or(Value::Null);
    if value_kind(&v) == "scanner"
        && let Some(reason) = v.get("reason").cloned()
    {
        v = reason;
    }
    let code = value_kind(&v);
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| v.get(*k))
            .map(compact)
            .filter(|s| !s.is_empty())
    };
    let message = v.get("message").map(compact);
    let detail = pick(&[
        "pattern",
        "segment",
        "with",
        "held_by",
        "dest_path",
        "stored_name",
    ])
    .or_else(|| {
        if code == "too_large" {
            Some(format!(
                "{} > {}",
                v.get("size").map(compact).unwrap_or_default(),
                v.get("limit").map(compact).unwrap_or_default()
            ))
        } else {
            None
        }
    });
    (code, detail, message)
}

/// The `file` line of a plan item (skipped / warned / error items of the
/// scan and plan, 11.12).
pub fn file_line_from_item(item: &PlanItem) -> FileLine {
    let (code, detail, message) = issue_code(&item.issue);
    let (op, level) = match item.level {
        ItemLevel::Skip => (FileOp::Skip, "skip"),
        ItemLevel::Warn => (FileOp::Skip, "warn"),
        ItemLevel::Error => (FileOp::Error, "error"),
    };
    FileLine {
        op,
        path: item.path.clone(),
        stored_name: String::new(),
        size: 0,
        reason: Some(code),
        detail,
        error: if op == FileOp::Error {
            message.or_else(|| Some(String::new()))
        } else {
            None
        },
        intended: None,
        level: Some(level.to_string()),
        encrypted: false,
        is_secret: item.is_secret,
        notes: Vec::new(),
    }
}

/// The `file` line of an executed action. `None` for actions that were never
/// attempted (`NotRun`): they are only counted in `run_end`.
pub fn file_line_from_action(plan: Option<&Plan>, a: &ActionReport) -> Option<FileLine> {
    let op: FileOp = a.op.into();
    let planned = plan.and_then(|p| p.actions.get(a.index));
    let plan_reason = planned
        .and_then(|act| serde_json::to_value(act.reason).ok())
        .map(|v| compact(&v));
    let mut line = FileLine {
        op,
        path: a.path.clone(),
        stored_name: a.stored_name.clone(),
        size: a.size,
        reason: None,
        detail: None,
        error: None,
        intended: None,
        level: None,
        encrypted: a.encrypted,
        is_secret: planned.is_some_and(|act| act.is_secret),
        notes: a.notes.clone(),
    };
    match &a.outcome {
        Outcome::Done => line.reason = plan_reason,
        Outcome::Skipped { reason } => {
            let v = serde_json::to_value(reason).unwrap_or(Value::Null);
            line.reason = Some(value_kind(&v));
            line.intended = Some(op);
            let message = v.get("message").map(compact);
            if reason.is_error() {
                line.op = FileOp::Error;
                line.error = Some(message.unwrap_or_default());
            } else {
                line.op = FileOp::Skip;
                line.detail = message;
            }
        }
        Outcome::Failed { error } => {
            let v = serde_json::to_value(error).unwrap_or(Value::Null);
            line.op = FileOp::Error;
            line.reason = Some(value_kind(&v));
            line.error = Some(error.to_string());
            line.intended = Some(op);
        }
        Outcome::NotRun => return None,
    }
    Some(line)
}

fn warning_line(w: &RunWarning) -> WarningLine {
    let mut v = serde_json::to_value(w).unwrap_or(Value::Null);
    let code = value_kind(&v);
    if let Some(o) = v.as_object_mut() {
        o.remove("kind");
    }
    let detail = match &v {
        Value::Object(o) if o.len() == 1 => o.values().next().map(compact),
        Value::Object(o) if o.is_empty() => None,
        other => Some(compact(other)),
    };
    WarningLine { code, detail }
}

// ----------------------------------------------------------------- sinks

/// A buffered file; `tmp` is set while it is written under a temp name that
/// is renamed to `final_path` by [`Sink::commit`].
struct Sink {
    w: Option<BufWriter<File>>,
    tmp: Option<PathBuf>,
    final_path: PathBuf,
}

impl Sink {
    fn create_new(path: PathBuf) -> io::Result<Self> {
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self {
            w: Some(BufWriter::new(f)),
            tmp: None,
            final_path: path,
        })
    }

    fn create_temp(final_path: PathBuf) -> io::Result<Self> {
        let name = final_path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
            .to_string_lossy()
            .into_owned();
        let tmp =
            final_path.with_file_name(format!(".{name}.{}{TEMP_SUFFIX}", Uuid::new_v4().simple()));
        let f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        Ok(Self {
            w: Some(BufWriter::new(f)),
            tmp: Some(tmp),
            final_path,
        })
    }

    fn write(&mut self, s: &str, newline: bool) -> io::Result<()> {
        let w = self
            .w
            .as_mut()
            .ok_or_else(|| io::Error::other("log file already closed"))?;
        w.write_all(s.as_bytes())?;
        if newline {
            w.write_all(b"\n")?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.w.as_mut() {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }

    /// Flush, fsync, and (for a temp file) rename to the final name.
    fn commit(&mut self) -> io::Result<()> {
        if let Some(w) = self.w.take() {
            let f = w.into_inner().map_err(io::IntoInnerError::into_error)?;
            f.sync_all()?;
        }
        if let Some(tmp) = self.tmp.take() {
            let target = self.final_path.clone();
            let res = dest::retry_sharing(RENAME_BUDGET, || fs::rename(&tmp, &target));
            if res.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            res?;
            dest::sync_parent_dir(&self.final_path);
        }
        Ok(())
    }
}

impl Drop for Sink {
    /// A temp file that was never committed is not left behind.
    fn drop(&mut self) {
        if let Some(tmp) = self.tmp.take() {
            drop(self.w.take());
            let _ = fs::remove_file(tmp);
        }
    }
}

/// The `.jsonl` / `.log` pair of one place.
struct Place {
    jsonl: Sink,
    text: Sink,
}

impl Place {
    fn write(&mut self, json: &str, text: &str) -> io::Result<()> {
        self.jsonl.write(json, true)?;
        self.text.write(text, true)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.jsonl.flush()?;
        self.text.flush()
    }

    fn commit(&mut self) -> io::Result<()> {
        let a = self.jsonl.commit();
        let b = self.text.commit();
        a.and(b)
    }

    fn paths(&self) -> LogPaths {
        LogPaths {
            jsonl: self.jsonl.final_path.clone(),
            text: self.text.final_path.clone(),
        }
    }
}

// ---------------------------------------------------------------- logger

/// Incremental writer of one run's log.
pub struct RunLogger {
    lang: Language,
    local: Place,
    dest: Option<Place>,
    dest_error: Option<String>,
    local_error: Option<String>,
    pending_warning: bool,
    since_flush: u32,
    /// Paths of the secret-looking `file` lines written so far (few: only
    /// those are kept), counted into `run_end.secret_files`.
    secret_paths: HashSet<String>,
}

impl RunLogger {
    /// Fix the file names, create the files and write the `run_start` line.
    ///
    /// An error is returned only when the local log cannot be created (the
    /// caller may go on without a log). A destination problem becomes a
    /// `warning` line instead.
    pub fn begin(meta: &RunMeta, targets: &LogTargets) -> io::Result<Self> {
        fs::create_dir_all(&targets.local_dir)?;
        let pc = sanitize_pc_name(&meta.host);

        // The final names are fixed here. Two runs that start in the same
        // second would collide: the later one takes the next second.
        let mut t = meta.started_at;
        let mut guard = 0;
        let (local_stem, dest_stem) = loop {
            let stamp = file_stamp(t);
            let local_stem = stamp.clone();
            let dest_stem = format!("{stamp}_{pc}");
            let taken = targets
                .local_dir
                .join(format!("{local_stem}.jsonl"))
                .exists()
                || targets.local_dir.join(format!("{local_stem}.log")).exists()
                || targets.dest_dir.as_ref().is_some_and(|d| {
                    d.join(format!("{dest_stem}.jsonl")).exists()
                        || d.join(format!("{dest_stem}.log")).exists()
                });
            if !taken || guard >= 3600 {
                break (local_stem, dest_stem);
            }
            t += TimeDuration::seconds(1);
            guard += 1;
        };

        let local = Place {
            jsonl: Sink::create_new(targets.local_dir.join(format!("{local_stem}.jsonl")))?,
            text: Sink::create_new(targets.local_dir.join(format!("{local_stem}.log")))?,
        };

        let mut dest_error = None;
        let dest = match &targets.dest_dir {
            None => None,
            Some(dir) => match open_dest(dir, &dest_stem) {
                Ok(p) => Some(p),
                Err(e) => {
                    dest_error = Some(format!("{}: {e}", dir.display()));
                    None
                }
            },
        };

        let mut logger = Self {
            lang: meta.language,
            local,
            dest,
            dest_error: dest_error.clone(),
            local_error: None,
            pending_warning: false,
            since_flush: 0,
            secret_paths: HashSet::new(),
        };
        logger.emit(LogBody::RunStart(RunStart::from_meta(meta)));
        if let Some(e) = dest_error {
            logger.emit_local_only(&dest_warning(e));
        }
        logger.flush_all();
        Ok(logger)
    }

    /// Paths of the local log files.
    pub fn local_paths(&self) -> LogPaths {
        self.local.paths()
    }

    /// Log the skipped / warned / error items of the plan (11.12 `skip` and
    /// `error` lines).
    pub fn log_plan_items(&mut self, plan: &Plan) {
        for item in &plan.items {
            self.emit(LogBody::File(file_line_from_item(item)));
        }
    }

    /// Log one executed action. Actions that were never attempted produce no
    /// line.
    pub fn log_action(&mut self, plan: Option<&Plan>, action: &ActionReport) {
        if let Some(line) = file_line_from_action(plan, action) {
            self.emit(LogBody::File(line));
        }
    }

    /// Log any `file` line.
    pub fn log_file(&mut self, line: FileLine) {
        self.emit(LogBody::File(line));
    }

    /// Log a warning.
    pub fn log_warning(&mut self, code: &str, detail: Option<String>) {
        self.emit(LogBody::Warning(WarningLine {
            code: code.to_string(),
            detail,
        }));
    }

    /// Write the warnings and the `run_end` line of `report` and close the
    /// files. The actions must have been logged before.
    pub fn finish(mut self, report: &RunReport) -> LogOutcome {
        for w in &report.warnings {
            self.emit(LogBody::Warning(warning_line(w)));
        }
        self.close(RunEnd::from_report(report))
    }

    /// Close the log with an arbitrary `run_end` line. Its `secret_files`
    /// is set to the number of secret-looking files logged.
    pub fn close(mut self, mut end: RunEnd) -> LogOutcome {
        end.secret_files = Some(self.secret_paths.len() as u64);
        let body = LogBody::RunEnd(end);
        let json = to_json(&body);
        let text = text::render(&body, self.lang);

        // The destination copy is finished first so that a failure can still
        // be recorded in the local log, before its `run_end` line.
        let mut dest_paths = None;
        if let Some(mut dest) = self.dest.take() {
            let res = dest.write(&json, &text).and_then(|()| dest.commit());
            match res {
                Ok(()) => dest_paths = Some(dest.paths()),
                Err(e) => self.dest_failed(&e),
            }
        }
        if let Some(e) = self.take_pending_dest_warning() {
            self.write_local(&to_json(&e), &text::render(&e, self.lang));
        }
        self.write_local(&json, &text);
        if let Err(e) = self.local.jsonl.commit().and(self.local.text.commit()) {
            self.local_error.get_or_insert_with(|| e.to_string());
        }
        LogOutcome {
            local: self.local.paths(),
            dest: dest_paths,
            dest_error: self.dest_error.take(),
            local_error: self.local_error.take(),
        }
    }

    fn emit(&mut self, body: LogBody) {
        if let LogBody::File(f) = &body
            && f.is_secret
            && !self.secret_paths.contains(&f.path)
        {
            self.secret_paths.insert(f.path.clone());
        }
        let json = to_json(&body);
        let text = text::render(&body, self.lang);
        self.write_local(&json, &text);
        if let Some(dest) = self.dest.as_mut()
            && let Err(e) = dest.write(&json, &text)
        {
            self.dest_failed(&e);
        }
        if let Some(w) = self.take_pending_dest_warning() {
            self.write_local(&to_json(&w), &text::render(&w, self.lang));
        }
        self.since_flush += 1;
        if self.since_flush >= FLUSH_EVERY {
            self.flush_all();
        }
    }

    fn take_pending_dest_warning(&mut self) -> Option<LogBody> {
        if self.pending_warning {
            self.pending_warning = false;
            Some(dest_warning(self.dest_error.clone().unwrap_or_default()))
        } else {
            None
        }
    }

    fn emit_local_only(&mut self, body: &LogBody) {
        self.write_local(&to_json(body), &text::render(body, self.lang));
    }

    fn write_local(&mut self, json: &str, text: &str) {
        if let Err(e) = self.local.write(json, text) {
            self.local_error.get_or_insert_with(|| e.to_string());
        }
    }

    fn flush_all(&mut self) {
        self.since_flush = 0;
        if let Err(e) = self.local.flush() {
            self.local_error.get_or_insert_with(|| e.to_string());
        }
        if let Some(dest) = self.dest.as_mut()
            && let Err(e) = dest.flush()
        {
            self.dest_failed(&e);
        }
        if let Some(w) = self.take_pending_dest_warning() {
            self.write_local(&to_json(&w), &text::render(&w, self.lang));
        }
    }

    /// Give up on the destination copy (its temp files are removed).
    fn dest_failed(&mut self, e: &io::Error) {
        self.dest = None;
        if self.dest_error.is_none() {
            self.dest_error = Some(e.to_string());
            self.pending_warning = true;
        }
    }
}

fn open_dest(dir: &Path, stem: &str) -> io::Result<Place> {
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(Place {
        jsonl: Sink::create_temp(dir.join(format!("{stem}.jsonl")))?,
        text: Sink::create_temp(dir.join(format!("{stem}.log")))?,
    })
}

fn dest_warning(detail: String) -> LogBody {
    LogBody::Warning(WarningLine {
        code: "dest_log_not_written".to_string(),
        detail: Some(detail),
    })
}

fn to_json(body: &LogBody) -> String {
    serde_json::to_string(&EnvelopeRef {
        v: LOG_VERSION,
        body,
    })
    .unwrap_or_else(|_| {
        String::from("{\"v\":1,\"type\":\"warning\",\"code\":\"log_serialize_failed\"}")
    })
}

// ------------------------------------------------------------ one-shot

/// Write the whole log of a finished run: plan items, every action, the
/// report's warnings and the end line.
pub fn write_run(
    meta: &RunMeta,
    targets: &LogTargets,
    plan: &Plan,
    report: &RunReport,
) -> io::Result<LogOutcome> {
    let mut logger = RunLogger::begin(meta, targets)?;
    logger.log_plan_items(plan);
    for a in &report.actions {
        logger.log_action(Some(plan), a);
    }
    Ok(logger.finish(report))
}

/// Write the short log of a run that never got to execute: `run_start` and
/// `run_end{status:"skipped", reason}`. Written **locally only**, also when
/// the destination is reachable (nothing is written into a destination that
/// may not be ours to touch: the lock is held by another PC, the identity is
/// unchecked). Which skips deserve a log is the caller's decision; noisy ones
/// ("previous run still active") are best left out.
pub fn write_skipped(
    meta: &RunMeta,
    local_dir: &Path,
    kind: SkipKind,
    detail: Option<String>,
    ended_at: OffsetDateTime,
) -> io::Result<LogOutcome> {
    let targets = LogTargets {
        local_dir: local_dir.to_path_buf(),
        dest_dir: None,
    };
    let logger = RunLogger::begin(meta, &targets)?;
    Ok(logger.close(RunEnd::skipped(kind, detail, meta.started_at, ended_at)))
}

/// Whether `name` is a finished local `.jsonl` log of ours
/// (`YYYY-MM-DD_HHMMSS.jsonl`).
pub fn is_local_jsonl_name(name: &str) -> bool {
    !name.starts_with('.')
        && name.ends_with(".jsonl")
        && prune::parse_log_name(name, None).is_some()
}
