//! Read-only data for the dashboard, the settings list and the history
//! screen: daily aggregates, local logs, scheduler state, manifest totals.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use gitignored_backup_core::config::BackupSetting;
use gitignored_backup_core::logger;
use gitignored_backup_core::scheduler::next_run;
use gitignored_backup_core::stats::{
    self, DailyLine, RECENT_RUNS, SecretWarning, SettingInfo, SettingTotals, StatsStore, Totals,
};
use uuid::Uuid;

use crate::backend::{Backend, lock};
use crate::dto::{
    AttentionDto, Dashboard, LastResult, LogPage, RunEntry, SettingStatus, SettingSummary,
    check_limit, fmt_time,
};
use crate::error::{ApiError, ApiResult};

/// The latest daily line of each setting.
fn latest_by_setting(lines: &[DailyLine]) -> HashMap<&str, &DailyLine> {
    let mut m: HashMap<&str, &DailyLine> = HashMap::new();
    for l in lines {
        match m.get(l.setting_id.as_str()) {
            Some(o) if o.last_run_at >= l.last_run_at => {}
            _ => {
                m.insert(l.setting_id.as_str(), l);
            }
        }
    }
    m
}

fn last_result(line: Option<&&DailyLine>) -> Option<LastResult> {
    line.map(|l| LastResult {
        status: l.last_status,
        reason: l.last_reason.clone(),
        at: fmt_time(l.last_run_at),
    })
}

/// Resolves a local log file chosen in the history screen. Only
/// `<config_dir>/logs/<setting id>/YYYY-MM-DD_HHMMSS.jsonl` of this app is
/// accepted: the setting id must be a UUID, the name must match the log name
/// pattern, and the real path (links resolved) must stay in that folder.
pub fn resolve_log_path(
    config_dir: &Path,
    setting_id: &str,
    file_name: &str,
) -> ApiResult<PathBuf> {
    let bad = || ApiError::input("not a log file of this app");
    let id = Uuid::parse_str(setting_id).map_err(|_| bad())?;
    if file_name.contains(['/', '\\', ':']) || !logger::is_local_jsonl_name(file_name) {
        return Err(bad());
    }
    let dir = logger::local_log_dir(config_dir, &id.to_string());
    let path = dir.join(file_name);
    let md = fs::symlink_metadata(&path).map_err(|_| ApiError::not_found("log file"))?;
    if !md.is_file() {
        return Err(bad());
    }
    let real = fs::canonicalize(&path).map_err(ApiError::io)?;
    let real_dir = fs::canonicalize(&dir).map_err(ApiError::io)?;
    let real_logs = fs::canonicalize(config_dir.join("logs")).map_err(ApiError::io)?;
    if real.parent() != Some(real_dir.as_path()) || real_dir.parent() != Some(real_logs.as_path()) {
        return Err(bad());
    }
    Ok(real)
}

impl Backend {
    fn daily_lines(&self) -> Vec<DailyLine> {
        StatsStore::new(&self.config_dir).load().unwrap_or_default()
    }

    fn next_run_of(&self, s: &BackupSetting) -> Option<String> {
        if !s.automation_active() {
            return None;
        }
        let now = self.now();
        let last = lock(&self.sched).last_scheduled_run(s.id);
        next_run(&s.schedule, last, now, &*self.tz).map(fmt_time)
    }

    /// The settings list (ch.8): each setting with its next run and last
    /// result.
    pub fn list_settings(&self) -> ApiResult<Vec<SettingSummary>> {
        let settings = self.config.read(|c| c.backups.clone())?;
        let lines = self.daily_lines();
        let latest = latest_by_setting(&lines);
        let current = lock(&self.current).as_ref().and_then(|c| c.setting_id);
        let watch_errors = lock(&self.watch_errors).clone();
        let watching = lock(&self.watching).clone();
        let out = settings
            .into_iter()
            .map(|s| {
                let id = s.id.to_string();
                SettingSummary {
                    next_run: self.next_run_of(&s),
                    last_result: last_result(latest.get(id.as_str())),
                    watching: watching.contains(&s.id),
                    watch_error: watch_errors.get(&s.id).cloned(),
                    running: current == Some(s.id),
                    setting: s,
                }
            })
            .collect();
        Ok(out)
    }

    /// Manifest totals now: read after each run; before that, the totals
    /// recorded with the last run in the daily aggregates (also from the
    /// manifest). Destinations are never scanned for this.
    fn current_totals(
        &self,
        settings: &[BackupSetting],
        lines: &[DailyLine],
    ) -> Vec<SettingTotals> {
        let cache = lock(&self.totals).clone();
        let latest = latest_by_setting(lines);
        settings
            .iter()
            .filter_map(|s| {
                let id = s.id.to_string();
                let totals = cache.get(&s.id).copied().or_else(|| {
                    let l = latest.get(id.as_str())?;
                    Some(Totals {
                        files: l.total_files?,
                        bytes: l.total_bytes.unwrap_or(0),
                    })
                })?;
                Some(SettingTotals {
                    setting_id: id,
                    totals,
                })
            })
            .collect()
    }

    /// Dashboard data (ch.8): overall when `setting_id` is `None`.
    pub fn dashboard(&self, setting_id: Option<Uuid>, days: u32) -> ApiResult<Dashboard> {
        if ![7, 30, 90].contains(&days) {
            return Err(ApiError::input("days must be 7, 30 or 90"));
        }
        let all = self.config.read(|c| c.backups.clone())?;
        let settings: Vec<BackupSetting> = match setting_id {
            Some(id) => all.into_iter().filter(|s| s.id == id).collect(),
            None => all,
        };
        let ids: Vec<String> = settings.iter().map(|s| s.id.to_string()).collect();
        let lines = self.daily_lines();
        let now = self.local_now();
        let today = now.date();
        let totals = self.current_totals(&settings, &lines);
        let summary = stats::summary(&lines, &ids, &totals, today);
        let series = stats::daily_series(&lines, &ids, days, today);
        let recent = stats::recent_runs(&self.config_dir, &ids, RECENT_RUNS)
            .into_iter()
            .map(RunEntry::of)
            .collect();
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
        let secrets: Vec<SecretWarning> = lock(&self.secrets)
            .iter()
            .filter(|(id, _)| settings.iter().any(|s| s.id == **id))
            .map(|(id, n)| SecretWarning {
                setting_id: id.to_string(),
                files: *n,
            })
            .collect();
        let attention = stats::attention(&lines, &infos, &secrets, now)
            .into_iter()
            .map(AttentionDto::of)
            .collect();
        let latest = latest_by_setting(&lines);
        let statuses = settings
            .iter()
            .map(|s| {
                let id = s.id.to_string();
                let one = stats::summary(&lines, std::slice::from_ref(&id), &totals, today);
                SettingStatus {
                    setting_id: s.id,
                    name: s.name.clone(),
                    enabled: s.enabled,
                    last_result: last_result(latest.get(id.as_str())),
                    next_run: self.next_run_of(s),
                    total_files: one.total_files,
                    files_delta: one.files_delta,
                }
            })
            .collect();
        Ok(Dashboard {
            summary,
            series,
            recent,
            attention,
            settings: statuses,
        })
    }

    /// The history screen: the newest runs (all settings or one), newest
    /// first.
    pub fn history(&self, setting_id: Option<Uuid>, limit: usize) -> ApiResult<Vec<RunEntry>> {
        let limit = check_limit(limit)?;
        let ids: Vec<String> = match setting_id {
            Some(id) => vec![id.to_string()],
            None => self
                .config
                .read(|c| c.backups.iter().map(|s| s.id.to_string()).collect())?,
        };
        Ok(stats::recent_runs(&self.config_dir, &ids, limit)
            .into_iter()
            .map(RunEntry::of)
            .collect())
    }

    /// A page of one local log (JSON Lines, read with `logger::read_lines`).
    /// `secrets_only`: only the `file` lines of secret-looking files; `offset`
    /// and `total` then count those lines.
    pub fn read_log(
        &self,
        setting_id: &str,
        file_name: &str,
        offset: usize,
        limit: usize,
        secrets_only: bool,
    ) -> ApiResult<LogPage> {
        let limit = check_limit(limit)?;
        let path = resolve_log_path(&self.config_dir, setting_id, file_name)?;
        let mut log = logger::read_lines(&path).map_err(ApiError::io)?;
        if secrets_only {
            log.lines.retain(is_secret_line);
        }
        let total = log.lines.len();
        let start = offset.min(total);
        let lines = log.lines[start..(start + limit).min(total)]
            .iter()
            .filter_map(|l| serde_json::to_value(l).ok())
            .collect();
        Ok(LogPage {
            offset: start,
            total,
            lines,
            skipped_lines: log.skipped_lines,
        })
    }
}

/// A `file` line of a secret-looking file.
fn is_secret_line(l: &logger::LogBody) -> bool {
    matches!(l, logger::LogBody::File(f) if f.is_secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Uuid, String) {
        let tmp = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let dir = logger::local_log_dir(tmp.path(), &id.to_string());
        fs::create_dir_all(&dir).unwrap();
        let name = "2026-11-26_083000.jsonl".to_string();
        fs::write(dir.join(&name), "{}\n").unwrap();
        (tmp, id, name)
    }

    #[test]
    fn our_log_files_are_accepted() {
        let (tmp, id, name) = setup();
        let p = resolve_log_path(tmp.path(), &id.to_string(), &name).unwrap();
        assert!(p.ends_with(&name));
    }

    #[test]
    fn other_paths_are_refused() {
        let (tmp, id, name) = setup();
        let cfg = tmp.path();
        let id = id.to_string();
        // Not a UUID (".." would point at the config folder itself).
        assert!(resolve_log_path(cfg, "..", &name).is_err());
        assert!(resolve_log_path(cfg, "../logs", &name).is_err());
        // Names with separators, other extensions, other shapes.
        for bad in [
            "../config.json",
            "..\\config.json",
            "sub/2026-11-26_083000.jsonl",
            "2026-11-26_083000.log",
            "config.json",
            ".2026-11-26_083000.jsonl",
            "C:2026-11-26_083000.jsonl",
        ] {
            assert!(resolve_log_path(cfg, &id, bad).is_err(), "{bad}");
        }
        // A well-formed name that does not exist.
        assert!(matches!(
            resolve_log_path(cfg, &id, "2026-11-27_083000.jsonl"),
            Err(ApiError::NotFound { .. })
        ));
        // A folder with a log name.
        let dir = logger::local_log_dir(cfg, &id);
        fs::create_dir(dir.join("2026-11-28_083000.jsonl")).unwrap();
        assert!(resolve_log_path(cfg, &id, "2026-11-28_083000.jsonl").is_err());
    }

    #[test]
    fn read_log_pages_lines() {
        let (tmp, id, name) = setup();
        let dir = logger::local_log_dir(tmp.path(), &id.to_string());
        let start = r#"{"v":1,"type":"warning","code":"x"}"#;
        let body = format!("{start}\n{start}\n{start}\nnot json\n");
        fs::write(dir.join(&name), body).unwrap();
        let ui = std::sync::Arc::new(crate::ui::TestUi::default());
        let b = Backend::new(crate::backend::BackendOptions::new(
            tmp.path().to_path_buf(),
            tmp.path().to_path_buf(),
            ui,
        ));
        let page = b.read_log(&id.to_string(), &name, 1, 5, false).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.lines.len(), 2);
        assert_eq!(page.skipped_lines, 1);
        assert!(b.read_log(&id.to_string(), &name, 0, 0, false).is_err());
    }

    #[test]
    fn read_log_can_keep_only_secret_files() {
        let (tmp, id, name) = setup();
        let dir = logger::local_log_dir(tmp.path(), &id.to_string());
        let warn = r#"{"v":1,"type":"warning","code":"x"}"#;
        let plain = r#"{"v":1,"type":"file","op":"add","path":"a.txt","size":1}"#;
        let secret = |p: &str| {
            format!(r#"{{"v":1,"type":"file","op":"add","path":"{p}","size":1,"is_secret":true}}"#)
        };
        let body = format!(
            "{warn}
{plain}
{}
{plain}
{}
{}
",
            secret(".env"),
            secret("key.pem"),
            secret("z/.env")
        );
        fs::write(dir.join(&name), body).unwrap();
        let ui = std::sync::Arc::new(crate::ui::TestUi::default());
        let b = Backend::new(crate::backend::BackendOptions::new(
            tmp.path().to_path_buf(),
            tmp.path().to_path_buf(),
            ui,
        ));
        let all = b.read_log(&id.to_string(), &name, 0, 100, false).unwrap();
        assert_eq!(all.total, 6);
        let page = b.read_log(&id.to_string(), &name, 1, 1, true).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.offset, 1);
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0]["path"], "key.pem");
        assert_eq!(page.lines[0]["is_secret"], true);
    }
}
