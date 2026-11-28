//! Validation of the config and of single backup settings (used on save).

use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;
use uuid::Uuid;

use super::paths::{CASE_INSENSITIVE, Resolved, Within, is_drive_relative};
use super::types::{AppSettings, BackupSetting, Config, Schedule};
use crate::dest::validate_project_name;
use crate::scanner::{ScanError, enclosing_repository, has_repository, validate_patterns};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The setting must not be saved / run.
    Error,
    /// Worth showing, but saving is fine (e.g. a folder that is temporarily
    /// absent).
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IssueKind {
    #[error("the name is empty")]
    EmptyName,
    #[error("no target folder is set")]
    EmptyTargetFolder,
    #[error("no destination folder is set")]
    EmptyDestRoot,
    #[error("invalid project name: {message}")]
    InvalidProjectName { message: String },
    /// Ch.7: infinite-copy guard. Also reported when both are the same
    /// folder, and when `<dest>/<project>` (not only `<dest>`) is inside the
    /// target, e.g. through a junction.
    #[error("the destination is inside the target folder")]
    DestInsideTarget,
    #[error("the target folder is inside the destination folder")]
    TargetInsideDest,
    /// Warning: one path could not be resolved physically and the two are
    /// spelled differently (UNC vs drive letter), so nesting cannot be ruled
    /// out.
    #[error("cannot tell whether the target and destination overlap")]
    ContainmentUncertain,
    /// `C:folder` is relative to a per-drive current folder.
    #[error("{field} is a drive-relative path (C:folder); use a full path")]
    DriveRelativePath { field: &'static str },
    /// Ch.3 / 11.3: two settings would write to the same project folder.
    #[error("another setting uses the same destination and project name")]
    DuplicateDestination { other: Uuid },
    /// One setting's project folder lies inside another's.
    #[error("the project folder is nested with another setting's project folder")]
    NestedDestination { other: Uuid },
    /// This target lies inside another setting's project folder.
    #[error("the target folder is inside another setting's backup folder")]
    TargetInsideOtherDestination { other: Uuid },
    /// This setting's project folder lies inside another setting's target.
    #[error("the backup folder is inside another setting's target folder")]
    DestinationInsideOtherTarget { other: Uuid },
    #[error("duplicate setting id")]
    DuplicateId,
    #[error("invalid exclude pattern {pattern:?}: {message}")]
    InvalidPattern { pattern: String, message: String },
    #[error("deletion threshold must be 1-100 (got {value})")]
    ThresholdOutOfRange { value: u32 },
    #[error("version generations must be at least 1")]
    GenerationsZero,
    #[error("minute must be 0-59 (got {value})")]
    MinuteOutOfRange { value: u8 },
    #[error("hour must be 0-23 (got {value})")]
    HourOutOfRange { value: u8 },
    #[error("{field} must be at least 1")]
    ZeroValue { field: &'static str },
    #[error("log retention must be at least 1 day")]
    LogRetentionZero,
    /// Warning only: the target may be temporarily unavailable.
    #[error("the target folder cannot be used: {message}")]
    TargetUnavailable { message: String },
    /// Warning only (11.2): no Git repository was found in the target
    /// folder yet. A run fails until one exists.
    #[error("no Git repositories found yet in the target folder")]
    NoRepositoriesFound,
    /// Warning only: the folder is too large to look for repositories
    /// within the save-time budget; the preview and the runs still find
    /// them.
    #[error(
        "the target folder was not checked for Git repositories yet (too large to check quickly)"
    )]
    TargetNotChecked,
    /// Warning only (11.2): the target is not a repository but lies inside
    /// one (`repo_path`). Only the repositories nested below the target are
    /// backed up, not the files ignored by the enclosing repository.
    #[error(
        "the target folder is inside the Git repository {repo_path}; choose that folder instead"
    )]
    TargetInsideRepository { repo_path: String },
}

impl IssueKind {
    pub fn severity(&self) -> Severity {
        match self {
            IssueKind::TargetUnavailable { .. }
            | IssueKind::NoRepositoriesFound
            | IssueKind::TargetNotChecked
            | IssueKind::TargetInsideRepository { .. }
            | IssueKind::ContainmentUncertain => Severity::Warning,
            _ => Severity::Error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigIssue {
    /// `None` for app-wide issues.
    pub setting_id: Option<Uuid>,
    #[serde(flatten)]
    pub kind: IssueKind,
}

impl ConfigIssue {
    pub fn severity(&self) -> Severity {
        self.kind.severity()
    }
}

impl std::fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind.fmt(f)
    }
}

fn issue(s: &BackupSetting, kind: IssueKind) -> ConfigIssue {
    ConfigIssue {
        setting_id: Some(s.id),
        kind,
    }
}

fn nonempty(p: &Path) -> bool {
    !p.as_os_str().is_empty()
}

impl AppSettings {
    pub fn validate(&self) -> Vec<ConfigIssue> {
        let mut out = Vec::new();
        if self.log_retention_days == 0 {
            out.push(ConfigIssue {
                setting_id: None,
                kind: IssueKind::LogRetentionZero,
            });
        }
        out
    }
}

/// Resolved paths of one setting. Built once per setting so that
/// validating many settings does not canonicalize paths repeatedly.
pub(super) struct Prep {
    target: Option<Resolved>,
    dest: Option<Resolved>,
    /// `<dest_root>/<project_name>`.
    pdir: Option<Resolved>,
}

impl Prep {
    pub(super) fn new(s: &BackupSetting, fold: bool) -> Self {
        let dest = nonempty(&s.dest_root).then(|| Resolved::new(&s.dest_root, fold));
        Self {
            target: nonempty(&s.target_folder).then(|| Resolved::new(&s.target_folder, fold)),
            pdir: (dest.is_some() && !s.project_name.is_empty())
                .then(|| Resolved::new(&s.project_dir(), fold)),
            dest,
        }
    }
}

/// Checks that depend only on this setting.
pub(super) fn own_issues(s: &BackupSetting, prep: &Prep) -> Vec<ConfigIssue> {
    let mut out = Vec::new();
    if s.name.trim().is_empty() {
        out.push(issue(s, IssueKind::EmptyName));
    }
    if prep.target.is_none() {
        out.push(issue(s, IssueKind::EmptyTargetFolder));
    }
    if prep.dest.is_none() {
        out.push(issue(s, IssueKind::EmptyDestRoot));
    }
    for (field, p) in [
        ("target_folder", &s.target_folder),
        ("dest_root", &s.dest_root),
    ] {
        if is_drive_relative(p) {
            out.push(issue(s, IssueKind::DriveRelativePath { field }));
        }
    }
    if let Err(e) = validate_project_name(&s.project_name) {
        out.push(issue(
            s,
            IssueKind::InvalidProjectName {
                message: e.to_string(),
            },
        ));
    }
    if let Some(t) = &prep.target {
        let (mut inside, mut contains, mut uncertain) = (false, false, false);
        for d in [&prep.dest, &prep.pdir].into_iter().flatten() {
            for w in [d.within(t), t.within(d)].into_iter().enumerate() {
                match w {
                    (0, Within::Yes) => inside = true,
                    (1, Within::Yes) => contains = true,
                    (_, Within::Uncertain) => uncertain = true,
                    _ => {}
                }
            }
        }
        if inside {
            out.push(issue(s, IssueKind::DestInsideTarget));
        }
        if contains {
            out.push(issue(s, IssueKind::TargetInsideDest));
        }
        if uncertain && !inside && !contains {
            out.push(issue(s, IssueKind::ContainmentUncertain));
        }
    }

    let t = s.delete_threshold_percent;
    if !(1..=100).contains(&t) {
        out.push(issue(s, IssueKind::ThresholdOutOfRange { value: t }));
    }
    if s.version_generations == 0 {
        out.push(issue(s, IssueKind::GenerationsZero));
    }
    let zero = |field| issue(s, IssueKind::ZeroValue { field });
    if s.stale_warning && s.stale_warning_days == 0 {
        out.push(zero("stale_warning_days"));
    }
    if s.watch && s.watch_delay_minutes == 0 {
        out.push(zero("watch_delay_minutes"));
    }
    if s.max_file_size == Some(0) {
        out.push(zero("max_file_size"));
    }
    if s.deleted_retention_days == Some(0) {
        out.push(zero("deleted_retention_days"));
    }
    let time = |out: &mut Vec<ConfigIssue>, hour: Option<u8>, minute: u8| {
        if let Some(h) = hour
            && h > 23
        {
            out.push(issue(s, IssueKind::HourOutOfRange { value: h }));
        }
        if minute > 59 {
            out.push(issue(s, IssueKind::MinuteOutOfRange { value: minute }));
        }
    };
    match s.schedule {
        Schedule::Manual | Schedule::OnStartup => {}
        Schedule::Hourly { minute } => time(&mut out, None, minute),
        Schedule::Daily { hour, minute } | Schedule::Weekly { hour, minute, .. } => {
            time(&mut out, Some(hour), minute)
        }
    }

    // Validate one by one so the message names the bad pattern.
    for p in s.custom_excludes.iter().chain(&s.extra_secret_patterns) {
        if let Err(e) = validate_patterns(std::slice::from_ref(p)) {
            out.push(issue(
                s,
                IssueKind::InvalidPattern {
                    pattern: p.clone(),
                    message: e.to_string(),
                },
            ));
        }
    }
    out
}

impl BackupSetting {
    /// Checks that depend only on this setting (and the file system for path
    /// comparison). Does not look at the target's contents; see
    /// [`BackupSetting::check_target`].
    pub fn validate(&self) -> Vec<ConfigIssue> {
        self.validate_with(CASE_INSENSITIVE)
    }

    pub(super) fn validate_with(&self, fold: bool) -> Vec<ConfigIssue> {
        own_issues(self, &Prep::new(self, fold))
    }

    /// Optional, separate check (the folder may be temporarily absent, so the
    /// result is a warning): the target folder exists and holds at least one
    /// Git repository (itself or a folder below it, 11.2), and is not a
    /// sub-folder of a repository. Invalid patterns are reported by
    /// [`BackupSetting::validate`]. It walks the folder (within a budget of
    /// a few seconds), so callers must not hold a lock meanwhile.
    pub fn check_target(&self) -> Vec<ConfigIssue> {
        let mut out = Vec::new();
        if let Some(repo) = enclosing_repository(&self.target_folder) {
            out.push(issue(
                self,
                IssueKind::TargetInsideRepository {
                    repo_path: repo.display().to_string(),
                },
            ));
        }
        match has_repository(&self.target_folder, &self.scan_options()) {
            Ok(Some(true)) | Err(ScanError::InvalidPattern { .. }) => {}
            Ok(Some(false)) => out.push(issue(self, IssueKind::NoRepositoriesFound)),
            Ok(None) => out.push(issue(self, IssueKind::TargetNotChecked)),
            Err(e) => out.push(issue(
                self,
                IssueKind::TargetUnavailable {
                    message: e.to_string(),
                },
            )),
        }
        out
    }
}

/// Issues for `a` caused by `b`.
pub(super) fn pair_issues(
    a: &BackupSetting,
    pa: &Prep,
    b: &BackupSetting,
    pb: &Prep,
) -> Vec<ConfigIssue> {
    let mut out = Vec::new();
    let (Some(ap), Some(bp)) = (&pa.pdir, &pb.pdir) else {
        return out;
    };
    // Project names compare case-insensitively on every platform (a backup
    // may be opened on Windows or macOS).
    let same_spelling = matches!((&pa.dest, &pb.dest), (Some(x), Some(y)) if x.lex == y.lex)
        && a.project_name.to_lowercase() == b.project_name.to_lowercase();
    let (a_in_b, b_in_a) = (ap.within(bp) == Within::Yes, bp.within(ap) == Within::Yes);
    if same_spelling || (a_in_b && b_in_a) {
        out.push(issue(a, IssueKind::DuplicateDestination { other: b.id }));
    } else if a_in_b || b_in_a {
        out.push(issue(a, IssueKind::NestedDestination { other: b.id }));
    }
    if let Some(t) = &pa.target
        && t.within(bp) == Within::Yes
    {
        out.push(issue(
            a,
            IssueKind::TargetInsideOtherDestination { other: b.id },
        ));
    }
    if let Some(t) = &pb.target
        && ap.within(t) == Within::Yes
    {
        out.push(issue(
            a,
            IssueKind::DestinationInsideOtherTarget { other: b.id },
        ));
    }
    out
}

/// Validates a setting that is about to join `others` (already prepared):
/// its own issues plus the conflicts with each of them. Returns the new
/// setting's `Prep` so the caller can add it to `others`.
pub(super) fn validate_new(
    s: &BackupSetting,
    others: &[(BackupSetting, Prep)],
) -> (Prep, Vec<ConfigIssue>) {
    let prep = Prep::new(s, CASE_INSENSITIVE);
    let mut out = own_issues(s, &prep);
    for (o, po) in others.iter().filter(|(o, _)| o.id != s.id) {
        out.extend(pair_issues(s, &prep, o, po));
    }
    (prep, out)
}

impl Config {
    /// All problems of the config (no Git-root check; see
    /// [`BackupSetting::check_target`]).
    pub fn validate(&self) -> Vec<ConfigIssue> {
        let mut out = self.app.validate();
        let preps: Vec<Prep> = self
            .backups
            .iter()
            .map(|s| Prep::new(s, CASE_INSENSITIVE))
            .collect();
        let mut seen = HashSet::new();
        for (i, s) in self.backups.iter().enumerate() {
            if !seen.insert(s.id) {
                out.push(issue(s, IssueKind::DuplicateId));
            }
            out.extend(own_issues(s, &preps[i]));
            for (j, o) in self.backups.iter().enumerate().skip(i + 1) {
                out.extend(pair_issues(s, &preps[i], o, &preps[j]));
                out.extend(pair_issues(o, &preps[j], s, &preps[i]));
            }
        }
        out
    }

    /// Validation to run when `setting` is about to be saved: its own checks
    /// plus conflicts with the other settings (the entry with the same id,
    /// if any, is the one being replaced and is ignored).
    pub fn validate_setting(&self, setting: &BackupSetting) -> Vec<ConfigIssue> {
        let others: Vec<(BackupSetting, Prep)> = self
            .backups
            .iter()
            .filter(|o| o.id != setting.id)
            .map(|o| (o.clone(), Prep::new(o, CASE_INSENSITIVE)))
            .collect();
        validate_new(setting, &others).1
    }
}
