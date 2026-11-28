//! The scan results / preview screen (ch.8): `scanner::scan` plus a dry
//! `planner::plan`, without the copier. Nothing is written anywhere:
//!
//! - the destination is only checked (`dest::check_destination`) and its
//!   manifest only read (`Manifest::load`); no lock, no rebuild, no
//!   `backup.json`;
//! - case sensitivity is not probed (the probe writes a test file in the
//!   managed folder): the preview assumes a case-insensitive destination, the
//!   default on Windows and macOS, which can only show more name collisions
//!   than the real run;
//! - the local hash key is loaded if it exists, never created.

use std::path::PathBuf;

use gitignored_backup_core::cloud::{self, CloudService};
use gitignored_backup_core::config::{AppSettings, BackupSetting};
use gitignored_backup_core::crypto;
use gitignored_backup_core::dest::{self, DestCheck};
use gitignored_backup_core::fsinfo;
use gitignored_backup_core::manifest::Manifest;
use gitignored_backup_core::planner::{self, DestInfo, RunContext, Trigger};
use gitignored_backup_core::scanner::{self, RepoScan, ScanSummary, ScanWarning};
use serde::Serialize;
use uuid::Uuid;

use crate::backend::{Backend, lock};
use crate::dto::{FIRST_PAGE, ListKind, Page, PagedLists, PlanSummaryDto};
use crate::error::{ApiError, ApiResult};

/// What the destination check found, for the preview.
#[derive(Debug, Clone, Serialize)]
pub struct DestStatus {
    /// `ok`, `first_run`, `destination_missing`, `unreachable`,
    /// `invalid_project_name`, `name_taken`, `foreign_content`,
    /// `owned_by_other_pc`, `identity_missing`, `identity_mismatch`,
    /// `identity_corrupt`.
    pub state: &'static str,
    pub message: Option<String>,
    pub suggested_name: Option<String>,
}

/// One repository found in the target folder (11.2).
#[derive(Debug, Clone, Serialize)]
pub struct PreviewRepo {
    /// Path below the target folder; `""` is the target itself.
    pub path: String,
    pub git_file: bool,
    /// A nested repository that the repository holding it ignores.
    pub ignored: bool,
    pub file_count: u64,
    pub total_size: u64,
    pub secret_count: u64,
    pub gitignore_found: bool,
    pub warning_count: u64,
    pub error: Option<String>,
}

impl PreviewRepo {
    fn of(r: &RepoScan) -> Self {
        Self {
            path: r.path.clone(),
            git_file: r.git_file,
            ignored: r.ignored,
            file_count: r.file_count,
            total_size: r.total_size,
            secret_count: r.secret_count,
            gitignore_found: r.gitignore_found,
            warning_count: r.warning_count,
            error: r.error.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub preview_id: u64,
    pub setting_id: Uuid,
    pub scan: ScanSummary,
    pub gitignore_found: bool,
    pub gitignore_count: u64,
    pub global_excludes_file: Option<PathBuf>,
    pub warnings: Vec<ScanWarning>,
    /// Every repository found in the target folder, in path order. Empty:
    /// the target holds no repository (a run fails).
    pub repos: Vec<PreviewRepo>,
    /// The target is not a repository but lies inside this one (11.2):
    /// only the repositories nested below the target are backed up.
    pub enclosing_repository: Option<PathBuf>,
    /// Paths of the secret-looking files that would be backed up.
    pub secrets: Vec<String>,
    pub destination: DestStatus,
    /// The destination is inside a cloud sync folder (11.16): secrets that
    /// are not encrypted are stored in the cloud in plain text.
    pub destination_cloud: Option<CloudService>,
    /// `None` when the destination cannot be used now (only the scan is
    /// shown).
    pub plan: Option<PlanSummaryDto>,
    /// `case_sensitivity_assumed`, `manifest_missing`, `manifest_unreadable`,
    /// `free_space_unknown`, `no_plan_destination`.
    pub notes: Vec<&'static str>,
    pub entries: Page,
    pub skipped: Page,
    pub actions: Page,
    pub items: Page,
}

fn dest_status(check: &DestCheck) -> DestStatus {
    let s = |state, message: Option<String>, suggested_name: Option<String>| DestStatus {
        state,
        message,
        suggested_name,
    };
    match check {
        DestCheck::DestRootMissing => s("destination_missing", None, None),
        DestCheck::Unreachable { error } => s("unreachable", Some(error.clone()), None),
        DestCheck::InvalidProjectName { reason } => {
            s("invalid_project_name", Some(reason.clone()), None)
        }
        DestCheck::FirstRunFresh => s("first_run", None, None),
        DestCheck::FirstRunNameTaken { suggested_name, .. } => {
            s("name_taken", None, Some(suggested_name.clone()))
        }
        DestCheck::FirstRunForeignContent { suggested_name } => {
            s("foreign_content", None, Some(suggested_name.clone()))
        }
        DestCheck::Ok { .. } => s("ok", None, None),
        DestCheck::OwnedByOtherPc { identity } => {
            s("owned_by_other_pc", Some(identity.owner_host.clone()), None)
        }
        DestCheck::IdentityMissing => s("identity_missing", None, None),
        DestCheck::IdentityMismatch { .. } => s("identity_mismatch", None, None),
        DestCheck::Corrupt { error } => s("identity_corrupt", Some(error.clone()), None),
    }
}

/// Scans and plans `setting` without writing anything (see the module docs).
pub fn build_preview(
    setting: &BackupSetting,
    app: &AppSettings,
    config_dir: &std::path::Path,
    now_local: time::OffsetDateTime,
) -> ApiResult<(Preview, PagedLists)> {
    let scan = scanner::scan(&setting.target_folder, &setting.scan_options())
        .map_err(|e| ApiError::failed("scan", e))?;
    let check = dest::check_destination(
        &setting.dest_root,
        &setting.project_name,
        setting.backup_id,
        app.owner_id,
    );
    let mut notes = Vec::new();
    let manifest = match &check {
        DestCheck::Ok { identity } | DestCheck::OwnedByOtherPc { identity } => {
            match dest::meta_dir(&setting.dest_root, &setting.project_name)
                .ok()
                .map(|meta| Manifest::load(&meta, identity.backup_id))
            {
                Some(Ok(Some(m))) => Some(Some(m)),
                Some(Ok(None)) => {
                    notes.push("manifest_missing");
                    Some(None)
                }
                _ => {
                    notes.push("manifest_unreadable");
                    Some(None)
                }
            }
        }
        DestCheck::FirstRunFresh => Some(None),
        _ => None,
    };
    let mut options = setting.plan_options(app);
    options.hash_key = crypto::load_hash_key(config_dir, setting.id).ok().flatten();
    let plan = manifest.map(|manifest| {
        notes.push("case_sensitivity_assumed");
        let project_dir = setting.project_dir();
        let free_space = fsinfo::free_space(&setting.dest_root);
        if free_space.is_none() && app.free_space_check {
            notes.push("free_space_unknown");
        }
        planner::plan(
            &scan,
            manifest.as_ref(),
            &DestInfo {
                project_dir: &project_dir,
                case_sensitive: false,
                free_space,
            },
            &options,
            &RunContext {
                trigger: Trigger::Manual,
                run_id: "preview".into(),
                started_at: now_local,
            },
        )
    });
    if plan.is_none() {
        notes.push("no_plan_destination");
    }
    let mut lists = plan.as_ref().map(PagedLists::of_plan).unwrap_or_default();
    lists.entries = scan.entries.clone();
    lists.skipped = scan.skipped.clone();
    let preview = Preview {
        preview_id: 0,
        setting_id: setting.id,
        scan: scan.summary,
        gitignore_found: scan.gitignore_found,
        gitignore_count: scan.gitignore_count,
        global_excludes_file: scan.global_excludes_file.clone(),
        warnings: scan.warnings.clone(),
        repos: scan.repos.iter().map(PreviewRepo::of).collect(),
        enclosing_repository: scanner::enclosing_repository(&setting.target_folder),
        secrets: scan
            .entries
            .iter()
            .filter(|e| e.is_secret)
            .map(|e| e.path.clone())
            .collect(),
        destination: dest_status(&check),
        destination_cloud: cloud::detect(&setting.dest_root),
        plan: plan.as_ref().map(PlanSummaryDto::of),
        notes,
        entries: lists.page(ListKind::Entries, 0, FIRST_PAGE),
        skipped: lists.page(ListKind::Skipped, 0, FIRST_PAGE),
        actions: lists.page(ListKind::Actions, 0, FIRST_PAGE),
        items: lists.page(ListKind::Items, 0, FIRST_PAGE),
    };
    Ok((preview, lists))
}

impl Backend {
    pub fn scan_preview(&self, setting_id: Uuid) -> ApiResult<Preview> {
        let (setting, app) = self.setting(setting_id)?;
        let (mut preview, lists) =
            build_preview(&setting, &app, &self.config_dir, self.local_now())?;
        preview.preview_id = self.next_id();
        lock(&self.previews).insert(preview.preview_id, lists);
        Ok(preview)
    }

    pub fn preview_page(
        &self,
        preview_id: u64,
        list: ListKind,
        offset: usize,
        limit: usize,
    ) -> ApiResult<Page> {
        let lists = lock(&self.previews)
            .get(preview_id)
            .ok_or_else(|| ApiError::not_found(format!("preview {preview_id}")))?;
        Ok(lists.page(list, offset, limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preview_writes_nothing_at_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dest_root = tmp.path().join("dest");
        let config = tmp.path().join("config");
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::create_dir_all(&dest_root).unwrap();
        fs::write(src.join(".gitignore"), ".env\nignored/\n").unwrap();
        fs::write(src.join(".env"), "TOKEN=dummy").unwrap();
        fs::create_dir_all(src.join("ignored")).unwrap();
        fs::write(src.join("ignored/a.txt"), "a").unwrap();
        let setting = BackupSetting::new(&src, &dest_root);
        let app = AppSettings {
            min_free_bytes: 0,
            ..AppSettings::default()
        };
        let (p, lists) =
            build_preview(&setting, &app, &config, time::OffsetDateTime::now_utc()).unwrap();
        assert_eq!(p.destination.state, "first_run");
        let plan = p.plan.expect("plan");
        assert!(plan.first_run);
        assert_eq!(plan.counts.add, 2);
        assert_eq!(p.secrets, vec![".env".to_string()]);
        assert_eq!(lists.entries.len(), 2);
        // Nothing was created: not the project folder, not the config dir.
        assert_eq!(fs::read_dir(&dest_root).unwrap().count(), 0);
        assert!(!config.exists());
    }

    fn fake_repo(dir: &std::path::Path, gitignore: &str) {
        let g = dir.join(".git");
        fs::create_dir_all(g.join("objects")).unwrap();
        fs::create_dir_all(g.join("refs")).unwrap();
        fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(dir.join(".gitignore"), gitignore).unwrap();
    }

    #[test]
    fn preview_lists_the_repositories_of_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dev = tmp.path().join("dev");
        fake_repo(&dev.join("a"), ".env\n");
        fs::write(dev.join("a/.env"), "TOKEN=dummy").unwrap();
        fake_repo(&dev.join("group/b"), "*.dat\n");
        fs::write(dev.join("group/b/x.dat"), "12345").unwrap();
        fs::create_dir_all(dev.join("group/b/bad/.git")).unwrap();
        let setting = BackupSetting::new(&dev, tmp.path().join("missing"));
        let (p, _) = build_preview(
            &setting,
            &AppSettings::default(),
            tmp.path(),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap();
        let paths: Vec<&str> = p.repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["a", "group/b"]);
        assert_eq!(p.enclosing_repository, None);
        assert_eq!(p.repos[0].file_count, 1);
        assert_eq!(p.repos[0].secret_count, 1);
        assert_eq!(p.repos[1].total_size, 5);
        assert_eq!(p.repos[1].warning_count, 1);
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["repos"][1]["path"], "group/b");

        // A folder without repositories previews as empty, not as an error.
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        let setting = BackupSetting::new(&empty, tmp.path().join("missing"));
        let (p, _) = build_preview(
            &setting,
            &AppSettings::default(),
            tmp.path(),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert!(p.repos.is_empty());

        // A sub-folder of a repository says so.
        fs::create_dir_all(dev.join("a/sub")).unwrap();
        let setting = BackupSetting::new(dev.join("a/sub"), tmp.path().join("missing"));
        let (p, _) = build_preview(
            &setting,
            &AppSettings::default(),
            tmp.path(),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert!(
            p.enclosing_repository
                .as_deref()
                .is_some_and(|r| r.ends_with("a"))
        );
    }

    #[test]
    fn preview_without_a_destination_shows_only_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".gitignore"), ".env\n").unwrap();
        fs::write(src.join(".env"), "TOKEN=dummy").unwrap();
        let setting = BackupSetting::new(&src, tmp.path().join("missing"));
        let (p, _) = build_preview(
            &setting,
            &AppSettings::default(),
            tmp.path(),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert_eq!(p.destination.state, "destination_missing");
        assert!(p.plan.is_none());
        assert!(p.notes.contains(&"no_plan_destination"));
        assert_eq!(p.scan.file_count, 1);
        assert!(!tmp.path().join("missing").exists());
    }
}
