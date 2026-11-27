//! Application configuration: types, validation, persistence, migration and
//! settings export/import (spec ch.3, 5, 7, 9, 11.1, 11.3, 11.12, 11.15).
//!
//! Pure Rust, no Tauri. The caller passes the config directory (Tauri's
//! `app_config_dir`, resolved in `src-tauri`) and, for import/export, the
//! home folder.
//!
//! Coupling to other modules is deliberately thin: the planner/scanner option
//! types are only used in [`BackupSetting::scan_options`] and
//! [`BackupSetting::plan_options`].

mod paths;
mod salvage;
mod store;
mod transfer;
mod types;
mod validate;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_hardening;

pub use salvage::{Salvaged, newest_corrupt_file, salvage};
pub use store::{
    CONFIG_FILE_NAME, ConfigError, LoadOutcome, MigrationFn, SCHEMA_VERSION, load, migrate, save,
};
pub use transfer::{
    EXPORT_KIND, ExportError, ImportOutcome, ImportReview, MAX_IMPORT_BYTES, MAX_IMPORT_SETTINGS,
    ReviewReason, export_settings, import_settings,
};
pub use types::{
    AppSettings, BackupSetting, Config, Language, NotificationLevel, PassphraseStorage,
    RestoreConflict, Schedule, Weekday,
};
pub use validate::{ConfigIssue, IssueKind, Severity};
