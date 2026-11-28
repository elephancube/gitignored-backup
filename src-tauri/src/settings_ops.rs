//! Backup settings and app settings: create / save / duplicate / delete /
//! enable, export / import, app-wide options. Every change goes through
//! [`crate::config_store::ConfigStore::update`] (validated, saved, then
//! current) and is announced with `config-changed`.

use std::path::{Path, PathBuf};

use gitignored_backup_core::config::{
    self, AppSettings, BackupSetting, Config, ConfigIssue, ImportReview, Language,
    NotificationLevel, RestoreConflict, Severity,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::backend::{Backend, lock};
use crate::dto::{IssueDto, SaveResult};
use crate::error::{ApiError, ApiResult};
use crate::i18n::{self, Msg};

/// Fields of the app settings to change (absent = unchanged).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AppSettingsPatch {
    pub auto_start: Option<bool>,
    pub notification: Option<NotificationLevel>,
    pub log_retention_days: Option<u32>,
    pub language: Option<Language>,
    pub restore_conflict: Option<RestoreConflict>,
    pub free_space_check: Option<bool>,
    pub min_free_bytes: Option<u64>,
    /// PC name written to `backup.json` and logs; an empty string clears the
    /// override.
    pub host_name_override: Option<String>,
}

impl AppSettingsPatch {
    pub fn apply(&self, a: &mut AppSettings) {
        if let Some(v) = self.auto_start {
            a.auto_start = v;
        }
        if let Some(v) = self.notification {
            a.notification = v;
        }
        if let Some(v) = self.log_retention_days {
            a.log_retention_days = v;
        }
        if let Some(v) = self.language {
            a.language = v;
        }
        if let Some(v) = self.restore_conflict {
            a.restore_conflict = v;
        }
        if let Some(v) = self.free_space_check {
            a.free_space_check = v;
        }
        if let Some(v) = self.min_free_bytes {
            a.min_free_bytes = v;
        }
        if let Some(v) = &self.host_name_override {
            let v = v.trim();
            a.host_name_override = (!v.is_empty()).then(|| v.to_string());
        }
    }
}

/// Result of an import (11.15): the settings added (disabled and flagged
/// when they need review) and why.
#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub added: Vec<BackupSetting>,
    pub reviews: Vec<ImportReview>,
}

fn has_errors(issues: &[IssueDto]) -> bool {
    issues.iter().any(|i| i.severity == Severity::Error)
}

/// Validation on save: the config's checks against the other settings, plus
/// `target`, the result of [`BackupSetting::check_target`] (warnings only).
/// That check walks the target folder (within a budget), so callers run it
/// *before* taking the config lock and pass it in.
pub fn validate_for_save(
    config: &Config,
    s: &BackupSetting,
    target: Vec<ConfigIssue>,
) -> Vec<IssueDto> {
    let mut issues = config.validate_setting(s);
    issues.extend(target.into_iter().map(|mut i| {
        i.setting_id = Some(s.id);
        i
    }));
    IssueDto::list(&issues)
}

/// `base`, `base (2)`, ... not used by another setting.
fn unique_name(base: &str, existing: &[BackupSetting]) -> String {
    let taken = |n: &str| {
        existing
            .iter()
            .any(|s| s.name.to_lowercase() == n.to_lowercase())
    };
    if !taken(base) {
        return base.to_string();
    }
    (2u32..)
        .map(|n| format!("{base} ({n})"))
        .find(|c| !taken(c))
        .expect("unbounded")
}

/// `base`, `base-2`, ... not used with the same destination by another
/// setting (a plain path comparison; validation does the real check).
fn unique_project_name(dest_root: &Path, base: &str, existing: &[BackupSetting]) -> String {
    let taken = |n: &str| {
        existing
            .iter()
            .any(|s| s.dest_root == dest_root && s.project_name.to_lowercase() == n.to_lowercase())
    };
    if !taken(base) {
        return base.to_string();
    }
    (2u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken(c))
        .expect("unbounded")
}

impl Backend {
    pub fn get_setting(&self, id: Uuid) -> ApiResult<BackupSetting> {
        self.setting(id).map(|(s, _)| s)
    }

    /// Validation result for a setting being edited (nothing is saved).
    pub fn validate_setting(&self, s: &BackupSetting) -> ApiResult<Vec<IssueDto>> {
        let target = s.check_target();
        self.config.read(|c| validate_for_save(c, s, target))
    }

    /// A new setting for a target folder and destination (from the folder
    /// pickers), with the defaults; saved unless validation reports an
    /// error (then the unsaved setting and the issues are returned so the
    /// edit screen can fix them and save with `save_setting`).
    pub fn create_setting(&self, target: PathBuf, dest_root: PathBuf) -> ApiResult<SaveResult> {
        let fresh = BackupSetting::new(target, dest_root);
        let target_issues = fresh.check_target();
        let r = self.config.update(|c| {
            let mut s = fresh;
            s.name = unique_name(&s.name, &c.backups);
            s.project_name = unique_project_name(&s.dest_root, &s.project_name, &c.backups);
            let issues = validate_for_save(c, &s, target_issues);
            if has_errors(&issues) {
                return Ok((
                    false,
                    SaveResult {
                        saved: false,
                        setting: s,
                        issues,
                    },
                ));
            }
            c.backups.push(s.clone());
            Ok((
                true,
                SaveResult {
                    saved: true,
                    setting: s,
                    issues,
                },
            ))
        })?;
        if r.saved {
            self.config_changed();
        }
        Ok(r)
    }

    /// Saves a setting from the edit screen (inserted when its id is new).
    /// The fields only runs may set (`backup_id`, `first_run_done`, the pinned
    /// `encryption_recipient`) are kept from the stored copy, never taken
    /// from the UI. Saving without errors marks an imported setting as
    /// reviewed.
    pub fn save_setting(&self, setting: BackupSetting) -> ApiResult<SaveResult> {
        let target_issues = setting.check_target();
        let r = self.config.update(|c| {
            let mut s = setting;
            match c.backup(s.id) {
                Some(cur) => {
                    s.backup_id = cur.backup_id;
                    s.first_run_done = cur.first_run_done;
                    s.encryption_recipient = cur.encryption_recipient.clone();
                }
                None => {
                    s.backup_id = None;
                    s.first_run_done = false;
                    s.encryption_recipient = None;
                }
            }
            let issues = validate_for_save(c, &s, target_issues);
            if has_errors(&issues) {
                return Ok((
                    false,
                    SaveResult {
                        saved: false,
                        setting: s,
                        issues,
                    },
                ));
            }
            s.needs_review = false;
            match c.backup_mut(s.id) {
                Some(cur) => *cur = s.clone(),
                None => c.backups.push(s.clone()),
            }
            Ok((
                true,
                SaveResult {
                    saved: true,
                    setting: s,
                    issues,
                },
            ))
        })?;
        if r.saved {
            self.config_changed();
        }
        Ok(r)
    }

    /// "Duplicate this setting" (ch.3): new id, no backup yet, a unique name
    /// and project name.
    pub fn duplicate_setting(&self, id: Uuid) -> ApiResult<SaveResult> {
        let suffix = i18n::t(self.lang(), Msg::DuplicateSuffix);
        let target_issues = self
            .setting(id)
            .map(|(s, _)| s.check_target())
            .unwrap_or_default();
        let r = self.config.update(|c| {
            let src = c
                .backup(id)
                .ok_or_else(|| ApiError::not_found(format!("setting {id}")))?;
            let copy = src.duplicate(suffix, &c.backups);
            let issues = validate_for_save(c, &copy, target_issues);
            if has_errors(&issues) {
                return Ok((
                    false,
                    SaveResult {
                        saved: false,
                        setting: copy,
                        issues,
                    },
                ));
            }
            c.backups.push(copy.clone());
            Ok((
                true,
                SaveResult {
                    saved: true,
                    setting: copy,
                    issues,
                },
            ))
        })?;
        if r.saved {
            self.config_changed();
        }
        Ok(r)
    }

    /// Removes a setting (not while it is running). Its keychain entry is
    /// removed too; logs and the backup at the destination stay.
    pub fn delete_setting(&self, id: Uuid) -> ApiResult<()> {
        if lock(&self.current).as_ref().and_then(|c| c.setting_id) == Some(id) {
            return Err(ApiError::Busy);
        }
        self.config.update(|c| {
            let before = c.backups.len();
            c.backups.retain(|s| s.id != id);
            if c.backups.len() == before {
                return Err(ApiError::not_found(format!("setting {id}")));
            }
            Ok((true, ()))
        })?;
        if let Some(kc) = &self.keychain {
            let _ = kc.delete_passphrase(id);
        }
        lock(&self.secrets).remove(&id);
        lock(&self.totals).remove(&id);
        self.config_changed();
        Ok(())
    }

    /// Enables / disables a setting. Enabling validates first.
    pub fn set_setting_enabled(&self, id: Uuid, enabled: bool) -> ApiResult<BackupSetting> {
        let s = self.config.update(|c| {
            let mut s = c
                .backup(id)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("setting {id}")))?;
            if s.enabled == enabled {
                return Ok((false, s));
            }
            s.enabled = enabled;
            if enabled {
                // The target check only gives warnings: not needed here.
                let issues = validate_for_save(c, &s, Vec::new());
                if has_errors(&issues) {
                    return Err(ApiError::Invalid { issues });
                }
            }
            *c.backup_mut(id).expect("present") = s.clone();
            Ok((true, s))
        })?;
        self.config_changed();
        Ok(s)
    }

    /// The export file's text (11.15) for `ids` (all when `None`).
    pub fn export_settings(
        &self,
        ids: Option<Vec<Uuid>>,
        include_destinations: bool,
    ) -> ApiResult<String> {
        let settings = self.config.read(|c| {
            c.backups
                .iter()
                .filter(|s| ids.as_ref().is_none_or(|ids| ids.contains(&s.id)))
                .cloned()
                .collect::<Vec<_>>()
        })?;
        config::export_settings(&settings, include_destinations, &self.home)
            .map_err(|e| ApiError::failed("export", e))
    }

    /// Imports an export file's text: the settings are appended (checked,
    /// and disabled + flagged when they need review) and saved.
    pub fn import_settings(&self, text: &str) -> ApiResult<ImportResult> {
        let r = self.config.update(|c| {
            let out = config::import_settings(text, &self.home, &c.backups)
                .map_err(|e| ApiError::failed("import", e))?;
            let changed = !out.settings.is_empty();
            c.backups.extend(out.settings.iter().cloned());
            Ok((
                changed,
                ImportResult {
                    added: out.settings,
                    reviews: out.reviews,
                },
            ))
        })?;
        self.config_changed();
        Ok(r)
    }

    /// Reads an import file (size-limited like `import_settings`).
    pub fn read_import_file(path: &Path) -> ApiResult<String> {
        let md = std::fs::metadata(path).map_err(ApiError::io)?;
        if md.len() > config::MAX_IMPORT_BYTES as u64 {
            return Err(ApiError::failed(
                "import",
                format!("the file is larger than {} bytes", config::MAX_IMPORT_BYTES),
            ));
        }
        std::fs::read_to_string(path).map_err(ApiError::io)
    }

    pub fn app_settings(&self) -> ApiResult<AppSettings> {
        self.config.read(|c| c.app.clone())
    }

    /// Checks an app settings patch without saving it.
    pub fn validate_app_patch(&self, patch: &AppSettingsPatch) -> ApiResult<()> {
        let mut a = self.app_settings()?;
        patch.apply(&mut a);
        let issues = IssueDto::list(&a.validate());
        if has_errors(&issues) {
            return Err(ApiError::Invalid { issues });
        }
        Ok(())
    }

    /// Applies an app settings patch (validated, saved). Registering the
    /// login item is done by the caller before this.
    pub fn update_app_settings(&self, patch: &AppSettingsPatch) -> ApiResult<AppSettings> {
        let a = self.config.update(|c| {
            let mut a = c.app.clone();
            patch.apply(&mut a);
            let issues = IssueDto::list(&a.validate());
            if has_errors(&issues) {
                return Err(ApiError::Invalid { issues });
            }
            let changed = a != c.app;
            c.app = a.clone();
            Ok((changed, a))
        })?;
        self.config_changed();
        Ok(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendOptions;
    use crate::ui::TestUi;
    use std::fs;
    use std::sync::Arc;

    fn backend(tmp: &Path) -> Arc<Backend> {
        Backend::new(BackendOptions::new(
            tmp.join("config"),
            tmp.join("home"),
            Arc::new(TestUi::default()),
        ))
    }

    fn repo(tmp: &Path, name: &str) -> PathBuf {
        let p = tmp.join(name);
        fs::create_dir_all(p.join(".git")).unwrap();
        p
    }

    #[test]
    fn create_save_and_run_owned_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let b = backend(tmp.path());
        let dest = tmp.path().join("dest");
        fs::create_dir_all(&dest).unwrap();
        let r = b
            .create_setting(repo(tmp.path(), "app"), dest.clone())
            .unwrap();
        assert!(r.saved, "{:?}", r.issues);
        // A second one for another repo with the same folder name gets a
        // unique name and project name.
        fs::create_dir_all(tmp.path().join("other")).unwrap();
        let r2 = b
            .create_setting(repo(&tmp.path().join("other"), "app"), dest.clone())
            .unwrap();
        assert!(r2.saved, "{:?}", r2.issues);
        assert_eq!(r2.setting.name, "app (2)");
        assert_eq!(r2.setting.project_name, "app-2");

        // The UI cannot set fields that belong to runs.
        let mut edited = r.setting.clone();
        edited.name = "renamed".into();
        edited.backup_id = Some(Uuid::new_v4());
        edited.first_run_done = true;
        let saved = b.save_setting(edited).unwrap();
        assert!(saved.saved);
        assert_eq!(saved.setting.name, "renamed");
        assert_eq!(saved.setting.backup_id, None);
        assert!(!saved.setting.first_run_done);
        // Saved to disk.
        let on_disk = config::load(&tmp.path().join("config")).unwrap().config;
        assert_eq!(on_disk.backups.len(), 2);
        assert_eq!(on_disk.backups[0].name, "renamed");

        // A destination inside the target is refused and nothing is saved.
        let mut bad = saved.setting.clone();
        bad.dest_root = bad.target_folder.join("inside");
        let r = b.save_setting(bad).unwrap();
        assert!(!r.saved);
        assert!(has_errors(&r.issues));
        let on_disk = config::load(&tmp.path().join("config")).unwrap().config;
        assert_eq!(on_disk.backups[0].dest_root, dest);
    }

    #[test]
    fn app_settings_are_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let b = backend(tmp.path());
        let err = b
            .update_app_settings(&AppSettingsPatch {
                log_retention_days: Some(0),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, ApiError::Invalid { .. }));
        let a = b
            .update_app_settings(&AppSettingsPatch {
                language: Some(Language::Ja),
                host_name_override: Some("  ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(a.language, Language::Ja);
        assert_eq!(a.host_name_override, None);
        assert_eq!(b.lang(), crate::i18n::Lang::Ja);
    }
}
