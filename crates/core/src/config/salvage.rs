//! Lenient salvage from a `config.json` that [`super::load`] set aside as
//! `config.json.corrupt-<timestamp>` (spec 11.12). Used only when the user
//! chooses to start again after a corrupt settings file: the per-PC
//! `owner_id` is kept (otherwise this PC's own backups would look as if they
//! belonged to another PC), and every backup setting that still reads is
//! recovered, disabled and flagged for review.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

use super::store::CONFIG_FILE_NAME;
use super::types::BackupSetting;

/// What could be recovered from a corrupt settings file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Salvaged {
    /// `app.owner_id`, when it could be found.
    pub owner_id: Option<Uuid>,
    /// Backup settings that still deserialize, each disabled and
    /// `needs_review` (their other fields, `backup_id` included, are kept).
    pub backups: Vec<BackupSetting>,
}

/// The newest `config.json.corrupt-*` file in `config_dir`, if any.
pub fn newest_corrupt_file(config_dir: &Path) -> Option<PathBuf> {
    let prefix = format!("{CONFIG_FILE_NAME}.corrupt-");
    let mut found: Vec<(std::time::SystemTime, String, PathBuf)> = fs::read_dir(config_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let md = e.metadata().ok()?;
            if !name.starts_with(&prefix) || !md.is_file() {
                return None;
            }
            Some((md.modified().ok()?, name, e.path()))
        })
        .collect();
    found.sort();
    found.pop().map(|(_, _, p)| p)
}

/// The UUID in the first `"owner_id": "..."` of `text` (for text that is no
/// longer valid JSON).
fn find_owner_id(text: &str) -> Option<Uuid> {
    let mut rest = text;
    while let Some(i) = rest.find("\"owner_id\"") {
        rest = &rest[i + "\"owner_id\"".len()..];
        let after_colon = rest.trim_start().strip_prefix(':')?.trim_start();
        if let Some(s) = after_colon.strip_prefix('"')
            && let Some(end) = s.find('"')
            && let Ok(id) = Uuid::parse_str(&s[..end])
        {
            return Some(id);
        }
    }
    None
}

/// Recovers what it can from the text of a corrupt settings file (never
/// fails; an unusable file gives an empty result).
pub fn salvage(text: &str) -> Salvaged {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Salvaged {
            owner_id: find_owner_id(text),
            backups: Vec::new(),
        };
    };
    let owner_id = value
        .get("app")
        .and_then(|a| a.get("owner_id"))
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .or_else(|| find_owner_id(text));
    let mut ids = HashSet::new();
    let backups = value
        .get("backups")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| serde_json::from_value::<BackupSetting>(v.clone()).ok())
                .filter(|s| !s.target_folder.as_os_str().is_empty())
                .map(|mut s| {
                    if !ids.insert(s.id) {
                        s.id = Uuid::new_v4();
                        ids.insert(s.id);
                    }
                    s.enabled = false;
                    s.needs_review = true;
                    s
                })
                .collect()
        })
        .unwrap_or_default();
    Salvaged { owner_id, backups }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "6f1c2b3a-0000-4000-8000-000000000001";

    #[test]
    fn readable_json_keeps_owner_and_settings() {
        let text = format!(
            r#"{{"schema_version": 1, "app": {{"owner_id": "{OWNER}"}},
               "backups": [
                 {{"name": "a", "target_folder": "/src/a", "dest_root": "/d", "enabled": true,
                   "backup_id": "6f1c2b3a-0000-4000-8000-0000000000aa", "first_run_done": true}},
                 {{"name": "b", "target_folder": "/src/b", "mode": 42}},
                 {{"name": "no target"}}
               ]}}"#
        );
        let s = salvage(&text);
        assert_eq!(s.owner_id, Some(Uuid::parse_str(OWNER).unwrap()));
        assert_eq!(s.backups.len(), 1);
        let a = &s.backups[0];
        assert_eq!(a.name, "a");
        assert!(!a.enabled);
        assert!(a.needs_review);
        assert!(a.first_run_done);
        assert!(a.backup_id.is_some());
    }

    #[test]
    fn broken_json_still_gives_the_owner_id() {
        let text = format!("{{\"app\": {{\"owner_id\" : \"{OWNER}\", \"language\": \"ja\"");
        let s = salvage(&text);
        assert_eq!(s.owner_id, Some(Uuid::parse_str(OWNER).unwrap()));
        assert!(s.backups.is_empty());
    }

    #[test]
    fn garbage_gives_nothing() {
        assert_eq!(salvage("\u{feff}not json at all"), Salvaged::default());
        assert_eq!(salvage(r#"{"owner_id": "not-a-uuid"}"#).owner_id, None);
        assert_eq!(salvage(r#"{"backups": "x"}"#), Salvaged::default());
    }

    #[test]
    fn duplicate_ids_are_replaced() {
        let id = "6f1c2b3a-0000-4000-8000-0000000000bb";
        let text = format!(
            r#"{{"backups": [{{"id": "{id}", "target_folder": "/a"}}, {{"id": "{id}", "target_folder": "/b"}}]}}"#
        );
        let s = salvage(&text);
        assert_eq!(s.backups.len(), 2);
        assert_ne!(s.backups[0].id, s.backups[1].id);
    }

    #[test]
    fn newest_corrupt_file_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(newest_corrupt_file(tmp.path()).is_none());
        fs::write(tmp.path().join("config.json.corrupt-20261101T000000Z"), "a").unwrap();
        fs::write(tmp.path().join("config.json.bak-1"), "b").unwrap();
        let p = newest_corrupt_file(tmp.path()).unwrap();
        assert!(p.ends_with("config.json.corrupt-20261101T000000Z"));
    }
}
