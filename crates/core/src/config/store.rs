//! Persistence (`config.json`), corrupt-file handling and schema migration
//! (spec 11.12).
//!
//! Single-instance: the app must run only one instance at a time (enforced
//! in `src-tauri`, spec 11.1). `save` is atomic but does not lock.
//!
//! After `load` fails with [`ConfigError::Corrupt`] or
//! [`ConfigError::NewerSchema`], the caller must not save default settings
//! over the file: a corrupt file has already been moved aside, a newer one
//! must stay as it is ([`save`] refuses to overwrite it).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::types::{AppSettings, BackupSetting, Config};
use crate::dest::atomic_write;

pub const CONFIG_FILE_NAME: &str = "config.json";

/// Schema version this build reads and writes.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The file could not be parsed. It was renamed to `preserved_as` and
    /// nothing was overwritten; the caller decides how to continue (for
    /// example start with defaults after telling the user).
    #[error("config file is corrupt ({message}); kept as {}", preserved_as.display())]
    Corrupt {
        message: String,
        preserved_as: PathBuf,
    },
    /// Written by a newer version of the app. The file is left untouched.
    #[error("config schema version {found} is newer than the supported version {supported}")]
    NewerSchema { found: u32, supported: u32 },
    #[error("config migration failed: {0}")]
    Migration(String),
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> ConfigError + '_ {
    move |source| ConfigError::Io {
        path: path.to_owned(),
        source,
    }
}

/// A successfully loaded config plus non-fatal problems (values replaced by
/// defaults, a failed follow-up save, ...) for the UI to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOutcome {
    pub config: Config,
    pub warnings: Vec<String>,
}

// --------------------------------------------------------------- migration

/// One migration step: transforms a config of version `n` into version
/// `n + 1` (the framework sets `schema_version` afterwards).
pub type MigrationFn = fn(Value) -> Result<Value, ConfigError>;

/// Steps by source version. Empty while the schema is at version 1; when the
/// format changes, bump [`SCHEMA_VERSION`] and add `(old_version, step)`.
const MIGRATIONS: &[(u32, MigrationFn)] = &[];

fn version_of(value: &Value) -> Result<u32, ConfigError> {
    match value.get("schema_version") {
        // A file without a version predates versioning: current format.
        None => Ok(SCHEMA_VERSION),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| ConfigError::Migration(format!("invalid schema_version: {v}"))),
    }
}

/// Migrates a parsed config to [`SCHEMA_VERSION`], version by version.
pub fn migrate(value: Value) -> Result<Value, ConfigError> {
    migrate_with(value, SCHEMA_VERSION, MIGRATIONS)
}

pub(super) fn migrate_with(
    mut value: Value,
    target: u32,
    steps: &[(u32, MigrationFn)],
) -> Result<Value, ConfigError> {
    let mut version = version_of(&value)?;
    if version > target {
        return Err(ConfigError::NewerSchema {
            found: version,
            supported: target,
        });
    }
    while version < target {
        let step = steps
            .iter()
            .find(|(from, _)| *from == version)
            .map(|(_, f)| *f)
            .ok_or_else(|| {
                ConfigError::Migration(format!("no migration from schema version {version}"))
            })?;
        value = step(value)?;
        version += 1;
        match value.as_object_mut() {
            Some(obj) => {
                obj.insert("schema_version".into(), version.into());
            }
            None => return Err(ConfigError::Migration("config is not an object".into())),
        }
    }
    Ok(value)
}

// ----------------------------------------------------------- load and save

/// `20261127T093000Z` (UTC), for backup / quarantine file names.
fn timestamp() -> String {
    let t = OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Renames a bad file to `config.json.corrupt-<timestamp>` (never overwrites
/// an existing file) and builds the error.
fn quarantine(path: &Path, message: String) -> ConfigError {
    let stamp = timestamp();
    for n in 0u32.. {
        let suffix = if n == 0 {
            format!("corrupt-{stamp}")
        } else {
            format!("corrupt-{stamp}-{n}")
        };
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{suffix}"));
        let target = PathBuf::from(name);
        if target.exists() {
            continue;
        }
        return match fs::rename(path, &target) {
            Ok(()) => ConfigError::Corrupt {
                message,
                preserved_as: target,
            },
            Err(source) => ConfigError::Io {
                path: path.to_owned(),
                source,
            },
        };
    }
    unreachable!()
}

/// A file written before ids existed (or by hand) gets ids from serde
/// defaults; they must be persisted or they would change on every load.
fn lacks_identity(value: &Value) -> bool {
    let is_uuid = |v: &Value| v.as_str().is_some_and(|s| uuid::Uuid::parse_str(s).is_ok());
    let app_missing = value.pointer("/app/owner_id").is_none_or(|v| !is_uuid(v));
    let setting_missing = value
        .get("backups")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|b| b.get("id").is_none_or(|v| !is_uuid(v))));
    app_missing || setting_missing
}

/// Removes, with a warning, every field that does not deserialize, so one bad
/// value (an unknown enum string, a wrong type) falls back to its default
/// instead of discarding the whole file. Probing field by field with the
/// real types keeps this in sync with the structs.
fn prune<T: DeserializeOwned>(
    obj: &mut Map<String, Value>,
    path: &str,
    warnings: &mut Vec<String>,
) {
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        let mut probe = Map::new();
        probe.insert(k.clone(), obj[&k].clone());
        if serde_json::from_value::<T>(Value::Object(probe)).is_err() {
            obj.remove(&k);
            warnings.push(format!("{path}.{k}: invalid value ignored, default used"));
        }
    }
}

fn sanitize(value: &mut Value, warnings: &mut Vec<String>) {
    let Some(root) = value.as_object_mut() else {
        return;
    };
    match root.get_mut("app") {
        Some(Value::Object(app)) => prune::<AppSettings>(app, "app", warnings),
        Some(_) => {
            root.remove("app");
            warnings.push("app: invalid value ignored, defaults used".into());
        }
        None => {}
    }
    match root.get_mut("backups") {
        Some(Value::Array(list)) => {
            let mut i = 0usize;
            list.retain_mut(|e| {
                let idx = i;
                i += 1;
                match e {
                    Value::Object(o) => {
                        prune::<BackupSetting>(o, &format!("backups[{idx}]"), warnings);
                        true
                    }
                    _ => {
                        warnings.push(format!("backups[{idx}]: not an object, dropped"));
                        false
                    }
                }
            });
        }
        Some(_) => {
            root.remove("backups");
            warnings.push("backups: invalid value ignored".into());
        }
        None => {}
    }
}

/// Loads `<config_dir>/config.json`.
///
/// - Missing file: defaults with a fresh `owner_id`, which are saved.
/// - Invalid JSON, or a structure that cannot be read at all: renamed to
///   `config.json.corrupt-<timestamp>` and [`ConfigError::Corrupt`] returned.
///   Settings are never silently replaced.
/// - A single invalid field value (e.g. an unknown enum string): the field
///   falls back to its default and a warning is returned. If the file is
///   saved afterwards, the original is first kept as
///   `config.json.bak-sanitized-<timestamp>`.
/// - Newer `schema_version`: [`ConfigError::NewerSchema`], file untouched.
/// - Older `schema_version`: `config.json.bak-<old version>` is written, the
///   config migrated and saved.
/// - A UTF-8 BOM is accepted.
///
/// If the follow-up save fails (read-only folder, ...), the config is still
/// returned, with a warning.
pub fn load(config_dir: &Path) -> Result<LoadOutcome, ConfigError> {
    load_with(config_dir, SCHEMA_VERSION, MIGRATIONS)
}

pub(super) fn load_with(
    config_dir: &Path,
    target: u32,
    steps: &[(u32, MigrationFn)],
) -> Result<LoadOutcome, ConfigError> {
    let path = config_dir.join(CONFIG_FILE_NAME);
    let mut warnings = Vec::new();
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let config = Config::default();
            if let Err(e) = save(&config, config_dir) {
                warnings.push(format!("could not save the new config: {e}"));
            }
            return Ok(LoadOutcome { config, warnings });
        }
        Err(e) => return Err(io_err(&path)(e)),
    };

    let raw: Value = match serde_json::from_slice(strip_bom(&bytes)) {
        Ok(v) => v,
        Err(e) => return Err(quarantine(&path, e.to_string())),
    };
    let old_version = match version_of(&raw) {
        Ok(v) => v,
        Err(ConfigError::Migration(m)) => return Err(quarantine(&path, m)),
        Err(e) => return Err(e),
    };
    if old_version > target {
        return Err(ConfigError::NewerSchema {
            found: old_version,
            supported: target,
        });
    }

    let migrated = old_version < target;
    let mut value = if migrated {
        migrate_with(raw, target, steps)?
    } else {
        raw
    };

    let config: Config = match serde_json::from_value(value.clone()) {
        Ok(c) => c,
        Err(_) => {
            sanitize(&mut value, &mut warnings);
            match serde_json::from_value(value.clone()) {
                Ok(c) => c,
                Err(e) => return Err(quarantine(&path, e.to_string())),
            }
        }
    };

    let sanitized = !warnings.is_empty();
    if migrated || sanitized || lacks_identity(&value) {
        let mut ok = true;
        let mut keep = |suffix: String, ok: &mut bool| {
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".{suffix}"));
            let bak = PathBuf::from(name);
            if let Err(e) = atomic_write(&bak, &bytes) {
                warnings.push(format!("could not write {}: {e}", bak.display()));
                *ok = false;
            }
        };
        if migrated {
            keep(format!("bak-{old_version}"), &mut ok);
        }
        if ok && sanitized {
            keep(format!("bak-sanitized-{}", timestamp()), &mut ok);
        }
        if ok && let Err(e) = save(&config, config_dir) {
            warnings.push(format!("could not save the config: {e}"));
        }
    }
    Ok(LoadOutcome { config, warnings })
}

/// Saves atomically (temp file + rename) to `<config_dir>/config.json`,
/// creating the folder if needed.
///
/// Refuses to overwrite an existing file written by a newer schema version
/// ([`ConfigError::NewerSchema`]) and moves an unparsable existing file aside
/// ([`ConfigError::Corrupt`]); in both cases nothing is overwritten.
pub fn save(config: &Config, config_dir: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(config_dir).map_err(io_err(config_dir))?;
    let path = config_dir.join(CONFIG_FILE_NAME);
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(strip_bom(&bytes))
            .map_err(|e| e.to_string())
            .and_then(|v| version_of(&v).map_err(|e| e.to_string()))
        {
            Ok(found) if found > SCHEMA_VERSION => {
                return Err(ConfigError::NewerSchema {
                    found,
                    supported: SCHEMA_VERSION,
                });
            }
            Ok(_) => {}
            Err(msg) => return Err(quarantine(&path, msg)),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err(&path)(e)),
    }
    let mut json = serde_json::to_vec_pretty(config)
        .map_err(|e| ConfigError::Migration(format!("cannot serialize config: {e}")))?;
    json.push(b'\n');
    atomic_write(&path, &json).map_err(io_err(&path))
}
