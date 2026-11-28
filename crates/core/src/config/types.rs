//! Config data types. Every field has a serde default so that older files
//! (and files written by hand) load; unknown fields are ignored.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::planner::{
    Compare, DEFAULT_DELETE_MIN_COUNT, DEFAULT_DELETE_THRESHOLD_PERCENT, DEFAULT_MIN_FREE_BYTES,
    DEFAULT_MTIME_TOLERANCE_NS, DEFAULT_VERSION_GENERATIONS, DestNewerPolicy, EncryptionPolicy,
    Mode, PlanOptions,
};
use crate::scanner::{GlobalExcludes, IgnoreCase, PresetToggles, ScanOptions};

use super::store::SCHEMA_VERSION;

fn new_uuid() -> Uuid {
    Uuid::new_v4()
}

// ------------------------------------------------------------ app settings

/// Notification granularity (ch.5). Default: failures only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotificationLevel {
    All,
    #[default]
    FailuresOnly,
    None,
}

/// UI language. The default is `Auto` (spec 11.1): follow the OS language
/// (Japanese OS -> ja, else en). English or Japanese can be pinned in the
/// settings. The app resolves `Auto` (core stays free of OS lookups); only the
/// choice is stored here, and a stored value is never rewritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    #[default]
    Auto,
    Ja,
    En,
}

/// What to do when a restore target file already exists (ch.9 / 11.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestoreConflict {
    #[default]
    Confirm,
    Overwrite,
    Skip,
}

/// App-wide settings (ch.3 / 8 / 9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Start at login. Default OFF: registering with the OS needs the user's
    /// consent (spec gap, see the 11.12 note).
    pub auto_start: bool,
    pub notification: NotificationLevel,
    pub log_retention_days: u32,
    pub language: Language,
    pub restore_conflict: RestoreConflict,
    pub free_space_check: bool,
    /// Free space that must remain after a run, in bytes (default 1 GiB).
    pub min_free_bytes: u64,
    /// Stable per-PC id (11.3). Generated once; never exported.
    pub owner_id: Uuid,
    /// Overrides the PC name written to `backup.json` and logs.
    pub host_name_override: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_start: false,
            notification: NotificationLevel::default(),
            log_retention_days: 90,
            language: Language::default(),
            restore_conflict: RestoreConflict::default(),
            free_space_check: true,
            min_free_bytes: DEFAULT_MIN_FREE_BYTES,
            owner_id: new_uuid(),
            host_name_override: None,
        }
    }
}

impl AppSettings {
    /// PC name: the override, else `COMPUTERNAME` / `HOSTNAME`, else
    /// `"unknown-host"`. (macOS GUI apps often lack `HOSTNAME`; the caller may
    /// set `host_name_override` from a better source.)
    pub fn host_name(&self) -> String {
        self.host_name_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                ["COMPUTERNAME", "HOSTNAME"]
                    .iter()
                    .filter_map(|k| std::env::var(k).ok())
                    .map(|s| s.trim().to_owned())
                    .find(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "unknown-host".to_owned())
    }
}

// ----------------------------------------------------------- backup setting

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

fn default_hour() -> u8 {
    12
}
fn default_weekday() -> Weekday {
    Weekday::Mon
}

/// Schedule of one backup setting (ch.5 / 11.11). Local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Schedule {
    #[default]
    Manual,
    /// Every hour at `minute` (default 0).
    Hourly {
        #[serde(default)]
        minute: u8,
    },
    /// Every day at `hour:minute` (default 12:00).
    Daily {
        #[serde(default = "default_hour")]
        hour: u8,
        #[serde(default)]
        minute: u8,
    },
    /// Every week on `weekday` at `hour:minute` (default Monday 12:00).
    Weekly {
        #[serde(default = "default_weekday")]
        weekday: Weekday,
        #[serde(default = "default_hour")]
        hour: u8,
        #[serde(default)]
        minute: u8,
    },
    /// Once at app start.
    OnStartup,
}

impl Schedule {
    pub const DEFAULT_HOURLY: Schedule = Schedule::Hourly { minute: 0 };
    pub const DEFAULT_DAILY: Schedule = Schedule::Daily {
        hour: 12,
        minute: 0,
    };
    pub const DEFAULT_WEEKLY: Schedule = Schedule::Weekly {
        weekday: Weekday::Mon,
        hour: 12,
        minute: 0,
    };
}

/// Where the encryption passphrase lives (11.13). The passphrase itself is
/// never part of the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PassphraseStorage {
    #[default]
    Keychain,
    AskEachTime,
}

/// One backup setting (one per target folder; ch.3 table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupSetting {
    /// Local config id (also names the local log folder). Not the `backup_id`.
    pub id: Uuid,
    /// Display name (default: target folder name).
    pub name: String,
    pub target_folder: PathBuf,
    /// Destination root; the backup goes to `<dest_root>/<project_name>`.
    pub dest_root: PathBuf,
    /// Default: target folder name. Validated by `dest::validate_project_name`.
    pub project_name: String,
    /// Set after the first successful run (11.3).
    pub backup_id: Option<Uuid>,
    pub enabled: bool,
    /// Set by import when paths were missing: needs the user's review.
    pub needs_review: bool,
    /// Schedules and the watcher are only active once this is true (11.10).
    pub first_run_done: bool,

    pub mode: Mode,
    pub compare: Compare,
    /// Mtime tolerance in whole seconds (default 2).
    pub mtime_tolerance_secs: u32,
    pub dest_newer: DestNewerPolicy,
    pub schedule: Schedule,

    pub presets: PresetToggles,
    pub custom_excludes: Vec<String>,
    pub max_file_size: Option<u64>,
    /// "Exclude global-ignore targets from the backup" (default OFF).
    pub exclude_global_ignored: bool,
    pub extra_secret_patterns: Vec<String>,

    pub delete_threshold_percent: u32,
    pub delete_min_count: usize,
    pub versions: bool,
    pub version_generations: u32,
    /// Days to keep `deleted/` folders; `None` = unlimited (11.7).
    pub deleted_retention_days: Option<u32>,

    pub encryption: EncryptionPolicy,
    pub passphrase_storage: PassphraseStorage,
    /// age recipient (`age1…`) of this backup's identity, pinned when
    /// encryption is set up (11.13). Files are only encrypted to this key;
    /// the destination's `recipient.txt` must match it.
    pub encryption_recipient: Option<String>,

    pub stale_warning: bool,
    pub stale_warning_days: u32,

    pub watch: bool,
    pub watch_delay_minutes: u32,
}

impl Default for BackupSetting {
    fn default() -> Self {
        Self {
            id: new_uuid(),
            name: String::new(),
            target_folder: PathBuf::new(),
            dest_root: PathBuf::new(),
            project_name: String::new(),
            backup_id: None,
            enabled: true,
            needs_review: false,
            first_run_done: false,
            mode: Mode::default(),
            compare: Compare::default(),
            mtime_tolerance_secs: (DEFAULT_MTIME_TOLERANCE_NS / 1_000_000_000) as u32,
            dest_newer: DestNewerPolicy::default(),
            schedule: Schedule::default(),
            presets: PresetToggles::default(),
            custom_excludes: Vec::new(),
            max_file_size: None,
            exclude_global_ignored: false,
            extra_secret_patterns: Vec::new(),
            delete_threshold_percent: DEFAULT_DELETE_THRESHOLD_PERCENT,
            delete_min_count: DEFAULT_DELETE_MIN_COUNT,
            versions: true,
            version_generations: DEFAULT_VERSION_GENERATIONS,
            deleted_retention_days: None,
            encryption: EncryptionPolicy::default(),
            passphrase_storage: PassphraseStorage::default(),
            encryption_recipient: None,
            stale_warning: true,
            stale_warning_days: 7,
            watch: false,
            watch_delay_minutes: 5,
        }
    }
}

impl BackupSetting {
    /// New setting with `name` and `project_name` defaulted to the target
    /// folder's name.
    pub fn new(target_folder: impl Into<PathBuf>, dest_root: impl Into<PathBuf>) -> Self {
        let target_folder = target_folder.into();
        let folder = folder_name(&target_folder);
        Self {
            name: folder.clone(),
            project_name: folder,
            target_folder,
            dest_root: dest_root.into(),
            ..Self::default()
        }
    }

    /// `<dest_root>/<project_name>`.
    pub fn project_dir(&self) -> PathBuf {
        self.dest_root.join(&self.project_name)
    }

    /// Mtime tolerance in nanoseconds, as the planner wants it.
    pub fn mtime_tolerance_ns(&self) -> i64 {
        i64::from(self.mtime_tolerance_secs) * 1_000_000_000
    }

    /// Scanner options of this setting.
    pub fn scan_options(&self) -> ScanOptions {
        ScanOptions {
            global_excludes: if self.exclude_global_ignored {
                GlobalExcludes::Disabled
            } else {
                GlobalExcludes::Auto
            },
            ignore_case: IgnoreCase::Auto,
            presets: self.presets,
            custom_patterns: self.custom_excludes.clone(),
            max_file_size: self.max_file_size,
            extra_secret_patterns: self.extra_secret_patterns.clone(),
        }
    }

    /// Planner options; the free-space check is an app-wide setting.
    pub fn plan_options(&self, app: &AppSettings) -> PlanOptions {
        PlanOptions {
            mode: self.mode,
            compare: self.compare,
            mtime_tolerance_ns: self.mtime_tolerance_ns(),
            dest_newer: self.dest_newer,
            delete_threshold_percent: self.delete_threshold_percent,
            delete_min_count: self.delete_min_count,
            versions: self.versions,
            version_generations: self.version_generations,
            encryption: self.encryption,
            free_space_check: app.free_space_check,
            min_free_bytes: app.min_free_bytes,
            // Loaded by the orchestrator (crypto::hashkey), never from config.
            hash_key: None,
        }
    }

    /// Whether schedules / the watcher may run (11.10).
    pub fn automation_active(&self) -> bool {
        self.enabled && self.first_run_done && !self.needs_review
    }

    /// Copy for "duplicate this setting" (ch.3). New local id, no `backup_id`,
    /// `first_run_done` reset, and a name made unique among `existing` by
    /// appending `name_suffix` (localized by the caller; then " (2)"... if
    /// still taken). The project name gets `-2`, `-3`... so the copy never
    /// shares `<dest_root>/<project_name>` with an existing setting.
    pub fn duplicate(&self, name_suffix: &str, existing: &[BackupSetting]) -> BackupSetting {
        let mut copy = self.clone();
        copy.id = new_uuid();
        copy.backup_id = None;
        copy.first_run_done = false;
        copy.needs_review = false;
        copy.name = unique_name(
            &format!("{}{}", self.name, name_suffix),
            existing.iter().map(|s| s.name.as_str()),
        );
        copy.project_name = unique_project_name(&copy.dest_root, &self.project_name, existing);
        copy
    }
}

/// Last component of a path as text (empty if none).
pub(super) fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `base`, or `base (2)`, `base (3)`... not present in `taken`
/// (case-insensitive).
pub(super) fn unique_name<'a>(base: &str, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    let is_taken = |c: &str| taken.clone().any(|t| t.to_lowercase() == c.to_lowercase());
    if !is_taken(base) {
        return base.to_owned();
    }
    (2u32..)
        .map(|n| format!("{base} ({n})"))
        .find(|c| !is_taken(c))
        .expect("unbounded range")
}

/// `base`, or `base-2`, `base-3`... such that no setting in `existing` uses
/// the same destination root and (case-insensitive) project name.
pub(super) fn unique_project_name(
    dest_root: &Path,
    base: &str,
    existing: &[BackupSetting],
) -> String {
    let taken = |c: &str| {
        existing.iter().any(|s| {
            super::paths::same_path(&s.dest_root, dest_root)
                && s.project_name.to_lowercase() == c.to_lowercase()
        })
    };
    (1u32..)
        .map(|n| {
            if n == 1 {
                base.to_owned()
            } else {
                format!("{base}-{n}")
            }
        })
        .find(|c| !taken(c))
        .expect("unbounded range")
}

// ------------------------------------------------------------------ config

/// The whole `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub app: AppSettings,
    pub backups: Vec<BackupSetting>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            app: AppSettings::default(),
            backups: Vec::new(),
        }
    }
}

impl Config {
    pub fn backup(&self, id: Uuid) -> Option<&BackupSetting> {
        self.backups.iter().find(|b| b.id == id)
    }

    pub fn backup_mut(&mut self, id: Uuid) -> Option<&mut BackupSetting> {
        self.backups.iter_mut().find(|b| b.id == id)
    }
}

impl From<&BackupSetting> for ScanOptions {
    fn from(s: &BackupSetting) -> Self {
        s.scan_options()
    }
}
