//! Serializable shapes that cross the IPC boundary and are not core types
//! (the core types that are `Serialize` are sent as they are). Mirrored by
//! hand in `src/lib/api.ts`.

use std::path::PathBuf;

use gitignored_backup_core::config::BackupSetting;
use gitignored_backup_core::copier::{OpKind, RunCounts};
use gitignored_backup_core::crypto::SecretString;
use gitignored_backup_core::logger::LogStatus;
use gitignored_backup_core::planner::{
    Action, DeletionCheck, Mode, Op, Plan, PlanCounts, PlanItem, PlanNote, Trigger, Verdict,
};
use gitignored_backup_core::runner::RunOutcome;
use gitignored_backup_core::scanner::{ScanEntry, SkippedEntry};
use gitignored_backup_core::scheduler::Pause;
use gitignored_backup_core::stats::{Attention, RecentRun};
use serde::{Deserialize, Deserializer, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};

/// RFC 3339 text of an instant.
pub fn fmt_time(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

// --------------------------------------------------------------- passphrase

/// A passphrase received over IPC. Deserialized straight into a
/// [`SecretString`] (zeroized on drop); `Debug` never shows it. Only the
/// commands that need one take it.
pub struct Passphrase(pub SecretString);

impl<'de> Deserialize<'de> for Passphrase {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Passphrase(SecretString::from(s)))
    }
}

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Passphrase([REDACTED])")
    }
}

// ------------------------------------------------------------------- paging

/// Which list of a plan / preview a page is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListKind {
    /// `planner::Action`s (what the copier would do).
    Actions,
    /// `planner::PlanItem`s (skip / warn / error notes).
    Items,
    /// `scanner::ScanEntry`s (preview only).
    Entries,
    /// `scanner::SkippedEntry`s (preview only).
    Skipped,
    /// The actions that move files to `deleted/` (a filtered view of
    /// `Actions`, for reviewing destructive plans).
    Deletions,
}

/// Largest page served.
pub const MAX_PAGE: usize = 1000;
/// Rows sent with the first message (prompt / preview).
pub const FIRST_PAGE: usize = 200;

/// Lists kept on the backend so that a huge plan is sent page by page.
#[derive(Debug, Clone, Default)]
pub struct PagedLists {
    pub actions: Vec<Action>,
    pub items: Vec<PlanItem>,
    pub entries: Vec<ScanEntry>,
    pub skipped: Vec<SkippedEntry>,
}

/// One page of a list. `rows` holds `Action` / `PlanItem` / `ScanEntry` /
/// `SkippedEntry` objects depending on `list`.
#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub list: ListKind,
    pub offset: usize,
    pub total: usize,
    pub rows: Vec<serde_json::Value>,
}

fn slice_page<T: Serialize>(list: ListKind, v: &[T], offset: usize, limit: usize) -> Page {
    let limit = limit.min(MAX_PAGE);
    let start = offset.min(v.len());
    let end = start.saturating_add(limit).min(v.len());
    Page {
        list,
        offset: start,
        total: v.len(),
        rows: v[start..end]
            .iter()
            .filter_map(|x| serde_json::to_value(x).ok())
            .collect(),
    }
}

impl PagedLists {
    pub fn of_plan(plan: &Plan) -> Self {
        Self {
            actions: plan.actions.clone(),
            items: plan.items.clone(),
            ..Self::default()
        }
    }

    pub fn page(&self, list: ListKind, offset: usize, limit: usize) -> Page {
        match list {
            ListKind::Actions => slice_page(list, &self.actions, offset, limit),
            ListKind::Items => slice_page(list, &self.items, offset, limit),
            ListKind::Entries => slice_page(list, &self.entries, offset, limit),
            ListKind::Skipped => slice_page(list, &self.skipped, offset, limit),
            ListKind::Deletions => {
                let moves: Vec<&Action> = self
                    .actions
                    .iter()
                    .filter(|a| matches!(a.op, Op::MoveToDeleted { .. }))
                    .collect();
                slice_page(list, &moves, offset, limit)
            }
        }
    }
}

// --------------------------------------------------------------------- plan

/// A plan, in short, for the preview and the review prompt.
#[derive(Debug, Clone, Serialize)]
pub struct PlanSummaryDto {
    pub first_run: bool,
    pub mode: Mode,
    pub counts: PlanCounts,
    pub bytes_to_write: u64,
    pub deletion: DeletionCheck,
    pub verdict: Verdict,
    pub notes: Vec<PlanNote>,
    pub new_secrets: Vec<String>,
    pub action_count: usize,
    pub item_count: usize,
}

impl PlanSummaryDto {
    pub fn of(plan: &Plan) -> Self {
        Self {
            first_run: plan.first_run,
            mode: plan.mode,
            counts: plan.counts,
            bytes_to_write: plan.bytes_to_write,
            deletion: plan.deletion.clone(),
            verdict: plan.verdict.clone(),
            notes: plan.notes.clone(),
            new_secrets: plan.new_secrets.clone(),
            action_count: plan.actions.len(),
            item_count: plan.items.len(),
        }
    }
}

// ------------------------------------------------------------------- status

/// What the worker is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    Backup,
    Cleanup,
    TakeOver,
    NewBackup,
    Restore,
    ChangePassphrase,
    ForgetRepository,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CurrentWork {
    pub kind: WorkKind,
    pub setting_id: Option<Uuid>,
    pub setting_name: String,
    pub trigger: Option<Trigger>,
    pub started_at: String,
}

/// Scheduler / watcher / worker state (event `status-changed`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusDto {
    pub paused: bool,
    pub pause: Option<Pause>,
    /// Scheduled and watch runs wait until this instant (after a wake or the
    /// app start).
    pub not_before: Option<String>,
    pub current: Option<CurrentWork>,
    /// Manual jobs waiting behind the current one.
    pub queued: usize,
    pub watching: Vec<Uuid>,
    /// Settings whose folder could not be watched (retried every minute).
    pub watch_errors: Vec<WatchErrorDto>,
    /// Id of the open confirmation prompt.
    pub pending_confirmation: Option<u64>,
    pub language: crate::i18n::Lang,
    /// Load problems and runtime warnings to show (a config load error
    /// first).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchErrorDto {
    pub setting_id: Uuid,
    pub message: String,
}

// --------------------------------------------------------------------- runs

#[derive(Debug, Clone, Serialize)]
pub struct RunStartedEvent {
    pub kind: WorkKind,
    pub setting_id: Uuid,
    pub setting_name: String,
    pub trigger: Trigger,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunProgressEvent {
    pub setting_id: Uuid,
    pub path: String,
    pub op: OpKind,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub actions_done: usize,
    pub actions_total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunFinishedEvent {
    pub kind: WorkKind,
    pub outcome: RunOutcome,
    /// An OS notification was shown for it.
    pub notified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreProgressEvent {
    pub session_id: u64,
    pub path: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub items_done: usize,
    pub items_total: usize,
}

// ----------------------------------------------------------------- settings

/// A validation issue with its severity and an English message (the UI may
/// show its own text for `kind`).
#[derive(Debug, Clone, Serialize)]
pub struct IssueDto {
    pub severity: gitignored_backup_core::config::Severity,
    /// English description (`message` is taken by some issue kinds).
    pub text: String,
    #[serde(flatten)]
    pub issue: gitignored_backup_core::config::ConfigIssue,
}

impl IssueDto {
    pub fn list(issues: &[gitignored_backup_core::config::ConfigIssue]) -> Vec<Self> {
        issues
            .iter()
            .map(|i| Self {
                severity: i.severity(),
                text: i.to_string(),
                issue: i.clone(),
            })
            .collect()
    }
}

/// Result of creating / saving / duplicating a setting.
#[derive(Debug, Clone, Serialize)]
pub struct SaveResult {
    /// False when error-level issues kept it from being saved.
    pub saved: bool,
    pub setting: BackupSetting,
    /// All issues (errors and warnings), for the edit screen.
    pub issues: Vec<IssueDto>,
}

/// The last recorded result of a setting (from the daily aggregates).
#[derive(Debug, Clone, Serialize)]
pub struct LastResult {
    pub status: LogStatus,
    pub reason: Option<String>,
    pub at: String,
}

/// A row of the settings list.
#[derive(Debug, Clone, Serialize)]
pub struct SettingSummary {
    pub setting: BackupSetting,
    pub next_run: Option<String>,
    pub last_result: Option<LastResult>,
    pub watching: bool,
    pub watch_error: Option<String>,
    pub running: bool,
}

// ------------------------------------------------------------------ history

/// Identifies one local log file (validated before it is read).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogRef {
    pub setting_id: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunEntry {
    pub setting_id: String,
    pub setting_name: String,
    pub started_at: String,
    /// `None`: the log has no end (crash, or still running).
    pub status: Option<LogStatus>,
    pub reason: Option<String>,
    pub counts: RunCounts,
    /// Secret-looking files in the run; `None` when unknown (older log or
    /// no end line).
    pub secret_files: Option<u64>,
    pub log: Option<LogRef>,
}

impl RunEntry {
    pub fn of(r: RecentRun) -> Self {
        let log = file_name_of(&r.jsonl).map(|file_name| LogRef {
            setting_id: r.setting_id.clone(),
            file_name,
        });
        Self {
            setting_id: r.setting_id,
            setting_name: r.setting_name,
            started_at: fmt_time(r.started_at),
            status: r.status,
            reason: r.reason,
            counts: r.counts,
            secret_files: r.secret_files,
            log,
        }
    }
}

fn file_name_of(p: &std::path::Path) -> Option<String> {
    p.file_name().and_then(|n| n.to_str()).map(str::to_string)
}

/// A page of a log file.
#[derive(Debug, Clone, Serialize)]
pub struct LogPage {
    pub offset: usize,
    pub total: usize,
    /// `logger::LogBody` objects (`type`: run_start / file / warning /
    /// run_end).
    pub lines: Vec<serde_json::Value>,
    pub skipped_lines: usize,
}

// ---------------------------------------------------------------- dashboard

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionDto {
    FailedRun {
        setting_id: String,
        status: LogStatus,
        at: String,
    },
    StoppedByDeletionThreshold {
        setting_id: String,
        at: String,
    },
    DestinationUnreachable {
        setting_id: String,
        at: String,
    },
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

impl AttentionDto {
    pub fn of(a: Attention) -> Self {
        match a {
            Attention::FailedRun {
                setting_id,
                status,
                at,
            } => Self::FailedRun {
                setting_id,
                status,
                at: fmt_time(at),
            },
            Attention::StoppedByDeletionThreshold { setting_id, at } => {
                Self::StoppedByDeletionThreshold {
                    setting_id,
                    at: fmt_time(at),
                }
            }
            Attention::DestinationUnreachable { setting_id, at } => Self::DestinationUnreachable {
                setting_id,
                at: fmt_time(at),
            },
            Attention::LongNoSuccess {
                setting_id,
                days,
                never_succeeded,
                threshold_days,
            } => Self::LongNoSuccess {
                setting_id,
                days,
                never_succeeded,
                threshold_days,
            },
            Attention::SecretsWarning { setting_id, files } => {
                Self::SecretsWarning { setting_id, files }
            }
        }
    }
}

/// Per-setting status of the dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct SettingStatus {
    pub setting_id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub last_result: Option<LastResult>,
    pub next_run: Option<String>,
    pub total_files: u64,
    pub files_delta: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Dashboard {
    pub summary: gitignored_backup_core::stats::Summary,
    pub series: Vec<gitignored_backup_core::stats::DayPoint>,
    pub recent: Vec<RunEntry>,
    pub attention: Vec<AttentionDto>,
    pub settings: Vec<SettingStatus>,
}

// ---------------------------------------------------------------- app info

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub version: String,
    pub config_dir: PathBuf,
    pub platform: &'static str,
    /// Problems found while loading `config.json` / `scheduler.json`.
    pub warnings: Vec<String>,
    /// Set when `config.json` could not be loaded at all.
    pub config_error: Option<String>,
    /// The broken file was set aside: starting with default settings is
    /// possible (`reset_config`).
    pub can_reset_config: bool,
    /// The OS user interface language (what `auto` resolves to).
    pub os_language: crate::i18n::Lang,
}

/// Validates a page request.
pub fn check_limit(limit: usize) -> ApiResult<usize> {
    if limit == 0 {
        return Err(ApiError::input("limit must be at least 1"));
    }
    Ok(limit.min(MAX_PAGE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitignored_backup_core::planner::{ActionReason, ExpectedDest};

    fn action(path: &str, op: Op) -> Action {
        Action {
            op,
            path: path.into(),
            stored_name: path.into(),
            source_path: None,
            size: 1,
            mtime_ns: 0,
            hash: None,
            encrypted: false,
            is_secret: false,
            reason: ActionReason::New,
            supersedes: Vec::new(),
            expected_dest: ExpectedDest::Absent,
        }
    }

    #[test]
    fn deletions_page_lists_only_moves_to_deleted() {
        let lists = PagedLists {
            actions: vec![
                action("a", Op::Add),
                action(
                    "b",
                    Op::MoveToDeleted {
                        deleted_path: "x/b".into(),
                    },
                ),
                action("c", Op::Add),
                action(
                    "d",
                    Op::MoveToDeleted {
                        deleted_path: "x/d".into(),
                    },
                ),
            ],
            ..PagedLists::default()
        };
        let p = lists.page(ListKind::Deletions, 0, 10);
        assert_eq!(p.total, 2);
        let paths: Vec<_> = p.rows.iter().map(|r| r["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["b", "d"]);
        let p = lists.page(ListKind::Deletions, 1, 10);
        assert_eq!((p.offset, p.rows.len()), (1, 1));
        assert_eq!(lists.page(ListKind::Actions, 0, 10).total, 4);
    }
}
