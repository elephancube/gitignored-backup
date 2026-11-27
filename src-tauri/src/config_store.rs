//! The one in-memory [`Config`] of the app. Every mutation is applied to a
//! copy, saved, and only then made current, so memory and `config.json`
//! never disagree. Runs never write the config: their [`SettingUpdate`]s are
//! applied here (spec 11.20).
//!
//! A corrupt `config.json` is set aside by `config::load`. The app then
//! stays without settings, also after a restart (a missing `config.json`
//! next to a `config.json.corrupt-*` is not silently replaced by defaults),
//! until the user starts again; that keeps the PC's `owner_id` and salvages
//! the backup settings that still read (disabled, needing review).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use gitignored_backup_core::config::{
    self, CONFIG_FILE_NAME, Config, ConfigError, newest_corrupt_file, salvage,
};
use gitignored_backup_core::runner::{ApplyResult, SettingUpdate};
use serde::Serialize;

use crate::error::{ApiError, ApiResult};

enum Slot {
    Loaded(Config),
    /// No usable config. `corrupt`: the broken file was set aside, so the
    /// user may start again; otherwise (a newer schema) nothing may be
    /// written.
    Unavailable {
        message: String,
        corrupt: bool,
    },
}

pub struct ConfigStore {
    dir: PathBuf,
    slot: Mutex<Slot>,
}

/// What "start again" recovered from the corrupt file.
#[derive(Debug, Clone, Serialize)]
pub struct ResetReport {
    pub salvaged_from: Option<PathBuf>,
    /// The PC's `owner_id` was recovered (its own backups stay its own).
    pub owner_id_kept: bool,
    /// Backup settings recovered (disabled, needing review).
    pub settings_recovered: usize,
}

fn lock(m: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ConfigStore {
    /// Loads `<dir>/config.json` (created with defaults when missing, unless
    /// an earlier file was set aside as corrupt). Returns the load warnings.
    pub fn load(dir: &Path) -> (Self, Vec<String>) {
        let missing = !dir.join(CONFIG_FILE_NAME).exists();
        let (slot, warnings) = match newest_corrupt_file(dir).filter(|_| missing) {
            Some(corrupt) => (
                Slot::Unavailable {
                    message: format!(
                        "config.json was set aside as {} because it could not be read; start again to recover what can be read from it",
                        corrupt.display()
                    ),
                    corrupt: true,
                },
                Vec::new(),
            ),
            None => match config::load(dir) {
                Ok(out) => (Slot::Loaded(out.config), out.warnings),
                Err(e) => (
                    Slot::Unavailable {
                        corrupt: matches!(e, ConfigError::Corrupt { .. }),
                        message: e.to_string(),
                    },
                    Vec::new(),
                ),
            },
        };
        (
            Self {
                dir: dir.to_path_buf(),
                slot: Mutex::new(slot),
            },
            warnings,
        )
    }

    /// `(message, can_reset)` when the config could not be loaded.
    pub fn error(&self) -> Option<(String, bool)> {
        match &*lock(&self.slot) {
            Slot::Loaded(_) => None,
            Slot::Unavailable { message, corrupt } => Some((message.clone(), *corrupt)),
        }
    }

    /// Whether the slot's mutex is held right now (lock-discipline tests).
    #[cfg(test)]
    pub fn is_locked(&self) -> bool {
        self.slot.try_lock().is_err()
    }

    fn unavailable(message: &str) -> ApiError {
        ApiError::ConfigUnavailable {
            message: message.to_string(),
        }
    }

    /// Reads the current config.
    pub fn read<T>(&self, f: impl FnOnce(&Config) -> T) -> ApiResult<T> {
        match &*lock(&self.slot) {
            Slot::Loaded(c) => Ok(f(c)),
            Slot::Unavailable { message, .. } => Err(Self::unavailable(message)),
        }
    }

    /// Applies `f` to a copy; when it reports a change, saves the copy and
    /// makes it current. Nothing changes when `f` or the save fails.
    pub fn update<T>(&self, f: impl FnOnce(&mut Config) -> ApiResult<(bool, T)>) -> ApiResult<T> {
        let mut slot = lock(&self.slot);
        let current = match &mut *slot {
            Slot::Loaded(c) => c,
            Slot::Unavailable { message, .. } => return Err(Self::unavailable(message)),
        };
        let mut copy = current.clone();
        let (changed, out) = f(&mut copy)?;
        if changed && copy != *current {
            config::save(&copy, &self.dir)?;
            *current = copy;
        }
        Ok(out)
    }

    /// Applies a run's [`SettingUpdate`] and saves (spec 11.20). `Err` when
    /// it could not be stored, including a patch for a setting that is gone
    /// or now points elsewhere (the runner then stops before copying).
    pub fn apply_setting_update(&self, update: &SettingUpdate) -> Result<ApplyResult, String> {
        self.update(|c| {
            let r = update.apply_to_config(c);
            Ok((r == ApplyResult::Applied, r))
        })
        .map_err(|e| e.to_string())
        .and_then(|r| match r {
            ApplyResult::Applied | ApplyResult::Unchanged => Ok(r),
            ApplyResult::SettingNotFound => Err("the setting no longer exists".into()),
            ApplyResult::DestinationChanged => {
                Err("the setting's destination changed during the run".into())
            }
        })
    }

    /// The newest set-aside corrupt file and what can be salvaged from it.
    fn salvaged(&self) -> (Option<PathBuf>, config::Salvaged) {
        let corrupt = newest_corrupt_file(&self.dir);
        let salvaged = corrupt
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| salvage(&String::from_utf8_lossy(&b)))
            .unwrap_or_default();
        (corrupt, salvaged)
    }

    /// What [`Self::reset_after_corruption`] would recover, without changing
    /// anything (for the "Start again" confirmation). `None` when starting
    /// again is not possible (loaded, or not a set-aside corrupt file).
    pub fn reset_preview(&self) -> Option<ResetReport> {
        if !matches!(&*lock(&self.slot), Slot::Unavailable { corrupt: true, .. }) {
            return None;
        }
        let (corrupt, salvaged) = self.salvaged();
        Some(ResetReport {
            salvaged_from: corrupt,
            owner_id_kept: salvaged.owner_id.is_some(),
            settings_recovered: salvaged.backups.len(),
        })
    }

    /// After a corrupt `config.json` was set aside, on the user's request:
    /// new settings with the `owner_id` and the backup settings salvaged
    /// from the newest corrupt file.
    pub fn reset_after_corruption(&self) -> ApiResult<ResetReport> {
        let mut slot = lock(&self.slot);
        match &*slot {
            Slot::Unavailable { corrupt: true, .. } => {}
            Slot::Unavailable { message, .. } => return Err(Self::unavailable(message)),
            Slot::Loaded(_) => {
                return Ok(ResetReport {
                    salvaged_from: None,
                    owner_id_kept: false,
                    settings_recovered: 0,
                });
            }
        }
        let (corrupt, salvaged) = self.salvaged();
        let mut cfg = Config::default();
        if let Some(id) = salvaged.owner_id {
            cfg.app.owner_id = id;
        }
        cfg.backups = salvaged.backups;
        config::save(&cfg, &self.dir)?;
        let report = ResetReport {
            salvaged_from: corrupt,
            owner_id_kept: salvaged.owner_id.is_some(),
            settings_recovered: cfg.backups.len(),
        };
        *slot = Slot::Loaded(cfg);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const OWNER: &str = "6f1c2b3a-0000-4000-8000-000000000001";

    #[test]
    fn a_corrupt_config_stays_unavailable_across_restarts_and_is_salvaged() {
        let tmp = tempfile::tempdir().unwrap();
        let text = format!(
            r#"{{"schema_version": 1, "app": {{"owner_id": "{OWNER}"}}, "backups": [{{"name": "a", "target_folder": "/src/a"}}], "#
        );
        // Truncated JSON: `load` sets it aside.
        fs::write(tmp.path().join("config.json"), &text).unwrap();
        let (store, _) = ConfigStore::load(tmp.path());
        let (_, can_reset) = store.error().expect("unavailable");
        assert!(can_reset);
        assert!(!tmp.path().join("config.json").exists());
        // Restart: not silently replaced by defaults.
        let (store, _) = ConfigStore::load(tmp.path());
        assert!(store.error().is_some());
        assert!(!tmp.path().join("config.json").exists());
        assert!(matches!(
            store.update(|_| Ok((true, ()))),
            Err(ApiError::ConfigUnavailable { .. })
        ));
        // The preview tells what starting again recovers, changing nothing.
        let p = store.reset_preview().expect("preview");
        assert!(p.owner_id_kept);
        assert!(store.error().is_some());
        // Start again: the owner id is kept.
        let r = store.reset_after_corruption().unwrap();
        assert_eq!(r.settings_recovered, p.settings_recovered);
        assert!(store.reset_preview().is_none());
        assert!(r.owner_id_kept);
        let cfg = config::load(tmp.path()).unwrap().config;
        assert_eq!(cfg.app.owner_id.to_string(), OWNER);
        assert!(store.error().is_none());
    }

    #[test]
    fn a_newer_schema_cannot_be_reset() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("config.json"), r#"{"schema_version": 999}"#).unwrap();
        let (store, _) = ConfigStore::load(tmp.path());
        let (_, can_reset) = store.error().unwrap();
        assert!(!can_reset);
        assert!(store.reset_preview().is_none());
        assert!(store.reset_after_corruption().is_err());
        assert!(
            fs::read_to_string(tmp.path().join("config.json"))
                .unwrap()
                .contains("999")
        );
    }
}
