//! Settings export / import (spec 11.15).
//!
//! File shape:
//!
//! ```json
//! { "kind": "gitignored-backup-settings", "schema_version": 1,
//!   "settings": [ { ...BackupSetting without "id"...,
//!                   "target_folder_home": "~/dev/app",
//!                   "dest_root_home": "~/Drive/backups" } ] }
//! ```
//!
//! The export never contains the PC's `owner_id`, app settings or any
//! passphrase (the config has none). The local `id` is not exported either.
//!
//! An import file is untrusted input: size and count are limited, every
//! imported setting is validated, and anything doubtful comes in disabled
//! and flagged for review.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::paths::{CASE_INSENSITIVE, Resolved};
use super::types::{BackupSetting, unique_name};
use super::validate::{IssueKind, Prep, Severity, validate_new};

pub const EXPORT_KIND: &str = "gitignored-backup-settings";
const EXPORT_SCHEMA_VERSION: u32 = 1;
/// Largest import file accepted.
pub const MAX_IMPORT_BYTES: usize = 1 << 20;
/// Most settings accepted in one import file.
pub const MAX_IMPORT_SETTINGS: usize = 1000;
/// Existence checks on network paths give up after this long (a dead UNC
/// share can block for a minute or more) and count as "missing".
const EXISTS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("not a gitignored-backup settings file")]
    WrongKind,
    #[error("settings file version {found} is newer than the supported version {supported}")]
    NewerSchema { found: u64, supported: u32 },
    #[error("settings file is too large ({size} bytes; limit {MAX_IMPORT_BYTES})")]
    TooLarge { size: usize },
    #[error("settings file has too many settings ({count}; limit {MAX_IMPORT_SETTINGS})")]
    TooManySettings { count: usize },
    #[error("invalid settings file: {0}")]
    Invalid(String),
}

/// Why an imported setting was disabled and flagged for review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    TargetMissing,
    DestinationMissing,
    /// A path contains a `..` component (e.g. `~/../../Windows`).
    PathTraversal,
    /// The file itself had `needs_review: true`.
    MarkedForReview,
    /// `backup_id` equals that of a setting already on this PC (for example
    /// a file exported here and imported again).
    SameBackupAsExisting,
    /// Error-level validation issues (invalid values, dest inside target,
    /// shared destination, ...).
    Invalid(Vec<IssueKind>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportReview {
    pub setting_id: Uuid,
    pub reasons: Vec<ReviewReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    /// New settings to append to the config (new local ids).
    pub settings: Vec<BackupSetting>,
    /// Entries that were disabled and marked `needs_review`.
    pub reviews: Vec<ImportReview>,
}

fn parts_of(s: &str) -> Vec<&str> {
    s.split(['/', '\\']).filter(|p| !p.is_empty()).collect()
}

fn has_parent_component(s: &str) -> bool {
    parts_of(s).contains(&"..")
}

/// `~/rel/path` if `path` is the home folder or below it.
fn to_home_form(path: &Path, home: &Path) -> Option<String> {
    if path.as_os_str().is_empty() || home.as_os_str().is_empty() {
        return None;
    }
    let fold = CASE_INSENSITIVE;
    let p = Resolved::new(path, false).lex;
    let h = Resolved::new(home, false).lex;
    let norm = |v: &[String]| -> Vec<String> {
        v.iter()
            .map(|s| if fold { s.to_lowercase() } else { s.clone() })
            .collect()
    };
    let inside = p.len() >= h.len() && norm(&p[..h.len()]) == norm(&h);
    inside.then(|| {
        let rel = p[h.len()..].join("/");
        if rel.is_empty() {
            "~".to_owned()
        } else {
            format!("~/{rel}")
        }
    })
}

/// Maps `~` / `~/rel` to `home/rel`; `None` if `s` is not a `~` path.
fn from_home_form(s: &str, home: &Path) -> Option<PathBuf> {
    let rest = if s == "~" {
        ""
    } else {
        s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))?
    };
    let mut out = home.to_path_buf();
    for part in rest
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
    {
        out.push(part);
    }
    Some(out)
}

/// Serializes `settings` for export. `include_destinations` (default in the
/// UI: true) controls whether destination paths are written; without them the
/// importing PC must choose a destination (imported disabled, needs review).
/// `home` is this PC's home folder, used for the `~/` forms.
pub fn export_settings(
    settings: &[BackupSetting],
    include_destinations: bool,
    home: &Path,
) -> Result<String, ExportError> {
    let mut items = Vec::with_capacity(settings.len());
    for s in settings {
        let mut v = serde_json::to_value(s).map_err(|e| ExportError::Invalid(e.to_string()))?;
        let obj = v
            .as_object_mut()
            .ok_or_else(|| ExportError::Invalid("setting is not an object".into()))?;
        obj.remove("id");
        if let Some(rel) = to_home_form(&s.target_folder, home) {
            obj.insert("target_folder_home".into(), rel.into());
        }
        if include_destinations {
            if let Some(rel) = to_home_form(&s.dest_root, home) {
                obj.insert("dest_root_home".into(), rel.into());
            }
        } else {
            obj.insert("dest_root".into(), "".into());
        }
        items.push(v);
    }
    let doc = json!({
        "kind": EXPORT_KIND,
        "schema_version": EXPORT_SCHEMA_VERSION,
        "settings": items,
    });
    serde_json::to_string_pretty(&doc).map_err(|e| ExportError::Invalid(e.to_string()))
}

/// `is_dir`, but network (UNC) paths are checked on a helper thread with a
/// timeout so that a dead share cannot hang the import. A timed-out check
/// counts as missing (the helper thread ends when the OS call returns).
fn dir_exists(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let network = cfg!(windows) && (s.starts_with(r"\\") || s.starts_with("//"));
    if !network {
        return path.is_dir();
    }
    let (tx, rx) = mpsc::channel();
    let p = path.to_owned();
    std::thread::spawn(move || {
        let _ = tx.send(p.is_dir());
    });
    rx.recv_timeout(EXISTS_TIMEOUT).unwrap_or(false)
}

fn take_string(obj: &mut Map<String, Value>, key: &str) -> Option<String> {
    match obj.remove(key) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

/// Parses an export file for this PC.
///
/// - Input over [`MAX_IMPORT_BYTES`] or [`MAX_IMPORT_SETTINGS`] entries is
///   refused.
/// - `~/` paths are mapped to `home`; otherwise the stored absolute path is
///   used. Paths with `..` components are flagged.
/// - New local ids; `backup_id` is kept (the first run here goes through the
///   take-over check of 11.3); `first_run_done` is reset to false.
/// - Names clashing with `existing` (or with each other) get " (2)", " (3)"...
/// - Each setting is validated like a saved one, against `existing` and the
///   settings imported before it. A setting is disabled and flagged
///   `needs_review` when: a path is missing or has `..`; validation reports
///   an error; its `backup_id` is already used on this PC; or the file
///   marked it `needs_review`.
pub fn import_settings(
    json_text: &str,
    home: &Path,
    existing: &[BackupSetting],
) -> Result<ImportOutcome, ExportError> {
    if json_text.len() > MAX_IMPORT_BYTES {
        return Err(ExportError::TooLarge {
            size: json_text.len(),
        });
    }
    let json_text = json_text.strip_prefix('\u{feff}').unwrap_or(json_text);
    let doc: Value =
        serde_json::from_str(json_text).map_err(|e| ExportError::Invalid(e.to_string()))?;
    if doc.get("kind").and_then(Value::as_str) != Some(EXPORT_KIND) {
        return Err(ExportError::WrongKind);
    }
    let version = doc
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| ExportError::Invalid("missing schema_version".into()))?;
    if version > u64::from(EXPORT_SCHEMA_VERSION) {
        return Err(ExportError::NewerSchema {
            found: version,
            supported: EXPORT_SCHEMA_VERSION,
        });
    }
    let items = doc
        .get("settings")
        .and_then(Value::as_array)
        .ok_or_else(|| ExportError::Invalid("missing settings list".into()))?;
    if items.len() > MAX_IMPORT_SETTINGS {
        return Err(ExportError::TooManySettings { count: items.len() });
    }

    let mut all: Vec<(BackupSetting, Prep)> = existing
        .iter()
        .map(|s| (s.clone(), Prep::new(s, CASE_INSENSITIVE)))
        .collect();
    let mut imported = Vec::new();
    let mut reviews = Vec::new();

    for item in items {
        let mut obj: Map<String, Value> = item
            .as_object()
            .cloned()
            .ok_or_else(|| ExportError::Invalid("setting is not an object".into()))?;
        let target_home = take_string(&mut obj, "target_folder_home");
        let dest_home = take_string(&mut obj, "dest_root_home");
        obj.remove("id");
        let mut s: BackupSetting = serde_json::from_value(Value::Object(obj))
            .map_err(|e| ExportError::Invalid(e.to_string()))?;

        let mut reasons = Vec::new();
        if s.needs_review {
            reasons.push(ReviewReason::MarkedForReview);
        }
        let mut traversal = false;
        for (home_form, slot) in [
            (target_home, &mut s.target_folder),
            (dest_home, &mut s.dest_root),
        ] {
            if let Some(h) = home_form {
                if has_parent_component(&h) {
                    traversal = true;
                } else if let Some(p) = from_home_form(&h, home) {
                    *slot = p;
                }
            }
            if has_parent_component(&slot.to_string_lossy()) {
                traversal = true;
            }
        }
        if traversal {
            reasons.push(ReviewReason::PathTraversal);
        }

        s.id = Uuid::new_v4();
        s.first_run_done = false;
        s.name = unique_name(&s.name, all.iter().map(|(o, _)| o.name.as_str()));

        if !dir_exists(&s.target_folder) {
            reasons.push(ReviewReason::TargetMissing);
        }
        if s.dest_root.as_os_str().is_empty() || !dir_exists(&s.dest_root) {
            reasons.push(ReviewReason::DestinationMissing);
        }
        let (prep, issues) = validate_new(&s, &all);
        let errors: Vec<IssueKind> = issues
            .into_iter()
            .filter(|i| i.severity() == Severity::Error)
            .map(|i| i.kind)
            .collect();
        if !errors.is_empty() {
            reasons.push(ReviewReason::Invalid(errors));
        }
        if s.backup_id.is_some() && all.iter().any(|(o, _)| o.backup_id == s.backup_id) {
            reasons.push(ReviewReason::SameBackupAsExisting);
        }

        if !reasons.is_empty() {
            s.enabled = false;
            s.needs_review = true;
            reviews.push(ImportReview {
                setting_id: s.id,
                reasons,
            });
        }
        all.push((s.clone(), prep));
        imported.push(s);
    }
    Ok(ImportOutcome {
        settings: imported,
        reviews,
    })
}
