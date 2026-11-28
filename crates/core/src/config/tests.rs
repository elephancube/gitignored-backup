use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

use super::paths::{CASE_INSENSITIVE, key, lexical_parts, strip_verbatim};
use super::store::{load_with, migrate_with};
use super::*;
use crate::planner::{Compare, DestNewerPolicy, EncryptionPolicy, Mode};
use crate::scanner::{GlobalExcludes, PresetToggles};

pub(super) fn tmp() -> TempDir {
    tempfile::tempdir().expect("tempdir")
}

pub(super) fn mkdir(base: &Path, rel: &str) -> PathBuf {
    let p = base.join(rel);
    fs::create_dir_all(&p).unwrap();
    p
}

/// A target folder that is a Git repo root plus an existing destination.
pub(super) fn setting_in(base: &Path, name: &str) -> BackupSetting {
    let target = mkdir(base, &format!("work/{name}"));
    fs::create_dir_all(target.join(".git")).unwrap();
    let dest = mkdir(base, "dest");
    BackupSetting::new(target, dest)
}

fn kinds(issues: &[ConfigIssue]) -> Vec<IssueKind> {
    issues.iter().map(|i| i.kind.clone()).collect()
}

pub(super) fn has(issues: &[ConfigIssue], kind: IssueKind) -> bool {
    issues.iter().any(|i| i.kind == kind)
}

// ------------------------------------------------------------------ defaults

#[test]
fn app_settings_defaults_match_spec() {
    let a = AppSettings::default();
    assert!(!a.auto_start);
    assert_eq!(a.notification, NotificationLevel::FailuresOnly);
    assert_eq!(a.log_retention_days, 90);
    assert_eq!(a.language, Language::Auto);
    assert_eq!(a.restore_conflict, RestoreConflict::Confirm);
    assert!(a.free_space_check);
    assert_eq!(a.min_free_bytes, 1 << 30);
    assert!(!a.owner_id.is_nil());
    assert_eq!(a.host_name_override, None);
    assert_ne!(AppSettings::default().owner_id, a.owner_id);
}

#[test]
fn backup_setting_defaults_match_spec() {
    let s = BackupSetting::new("/x/my-app", "/dest");
    assert_eq!(s.name, "my-app");
    assert_eq!(s.project_name, "my-app");
    assert_eq!(s.backup_id, None);
    assert!(s.enabled);
    assert!(!s.needs_review);
    assert!(!s.first_run_done);
    assert_eq!(s.mode, Mode::Overwrite);
    assert_eq!(s.compare, Compare::MtimeSize);
    assert_eq!(s.mtime_tolerance_secs, 2);
    assert_eq!(s.mtime_tolerance_ns(), 2_000_000_000);
    assert_eq!(s.dest_newer, DestNewerPolicy::Overwrite);
    assert_eq!(s.schedule, Schedule::Manual);
    assert_eq!(s.presets, PresetToggles::all(true));
    assert!(s.custom_excludes.is_empty());
    assert_eq!(s.max_file_size, None);
    assert!(!s.exclude_global_ignored);
    assert!(s.extra_secret_patterns.is_empty());
    assert_eq!(s.delete_threshold_percent, 30);
    assert_eq!(s.delete_min_count, 10);
    assert!(s.versions);
    assert_eq!(s.version_generations, 5);
    assert_eq!(s.deleted_retention_days, None);
    assert_eq!(s.encryption, EncryptionPolicy::Off);
    assert_eq!(s.passphrase_storage, PassphraseStorage::Keychain);
    assert!(s.stale_warning);
    assert_eq!(s.stale_warning_days, 7);
    assert!(!s.watch);
    assert_eq!(s.watch_delay_minutes, 5);
}

#[test]
fn schedule_defaults_match_spec() {
    assert_eq!(Schedule::DEFAULT_HOURLY, Schedule::Hourly { minute: 0 });
    assert_eq!(
        Schedule::DEFAULT_DAILY,
        Schedule::Daily {
            hour: 12,
            minute: 0
        }
    );
    assert_eq!(
        Schedule::DEFAULT_WEEKLY,
        Schedule::Weekly {
            weekday: Weekday::Mon,
            hour: 12,
            minute: 0
        }
    );
}

#[test]
fn config_default_has_current_schema() {
    let c = Config::default();
    assert_eq!(c.schema_version, SCHEMA_VERSION);
    assert!(c.backups.is_empty());
}

// --------------------------------------------------------------------- serde

#[test]
fn serde_round_trip() {
    let mut s = BackupSetting::new("/x/app", "/d");
    s.schedule = Schedule::Weekly {
        weekday: Weekday::Fri,
        hour: 3,
        minute: 15,
    };
    s.backup_id = Some(Uuid::new_v4());
    s.max_file_size = Some(500 << 20);
    s.custom_excludes = vec!["*.tmp".into()];
    let mut c = Config::default();
    c.backups.push(s);
    let json = serde_json::to_string(&c).unwrap();
    let back: Config = serde_json::from_str(&json).unwrap();
    assert_eq!(back, c);
}

#[test]
fn missing_fields_get_defaults_and_unknown_fields_are_ignored() {
    let id = Uuid::new_v4();
    let text = json!({
        "schema_version": 1,
        "future_field": {"a": 1},
        "app": { "log_retention_days": 30, "owner_id": id.to_string(), "zzz": 1 },
        "backups": [ { "id": id.to_string(), "name": "n", "project_name": "p", "xyz": true } ]
    })
    .to_string();
    let c: Config = serde_json::from_str(&text).unwrap();
    assert_eq!(c.app.log_retention_days, 30);
    assert_eq!(c.app.owner_id, id);
    assert_eq!(c.app.notification, NotificationLevel::FailuresOnly);
    let b = &c.backups[0];
    assert_eq!(b.version_generations, 5);
    assert!(b.stale_warning);
    assert_eq!(b.delete_threshold_percent, 30);
    assert_eq!(b.mode, Mode::Overwrite);
}

#[test]
fn empty_object_loads() {
    let c: Config = serde_json::from_str("{}").unwrap();
    assert_eq!(c.schema_version, SCHEMA_VERSION);
}

// ---------------------------------------------------------------- conversion

#[test]
fn conversion_reflects_settings() {
    let mut s = BackupSetting::new("/x/app", "/d");
    s.mode = Mode::Sync;
    s.compare = Compare::Hash;
    s.mtime_tolerance_secs = 4;
    s.dest_newer = DestNewerPolicy::WarnSkip;
    s.delete_threshold_percent = 50;
    s.delete_min_count = 3;
    s.versions = false;
    s.version_generations = 9;
    s.encryption = EncryptionPolicy::SecretsOnly;
    s.presets.python = false;
    s.custom_excludes = vec!["a/".into()];
    s.max_file_size = Some(10);
    s.exclude_global_ignored = true;
    s.extra_secret_patterns = vec!["*.sec".into()];
    let app = AppSettings {
        free_space_check: false,
        min_free_bytes: 7,
        ..AppSettings::default()
    };

    let p = s.plan_options(&app);
    assert_eq!(p.mode, Mode::Sync);
    assert_eq!(p.compare, Compare::Hash);
    assert_eq!(p.mtime_tolerance_ns, 4_000_000_000);
    assert_eq!(p.dest_newer, DestNewerPolicy::WarnSkip);
    assert_eq!(p.delete_threshold_percent, 50);
    assert_eq!(p.delete_min_count, 3);
    assert!(!p.versions);
    assert_eq!(p.version_generations, 9);
    assert_eq!(p.encryption, EncryptionPolicy::SecretsOnly);
    assert!(!p.free_space_check);
    assert_eq!(p.min_free_bytes, 7);

    let o: crate::scanner::ScanOptions = (&s).into();
    assert_eq!(o, s.scan_options());
    assert_eq!(o.global_excludes, GlobalExcludes::Disabled);
    assert!(!o.presets.python && o.presets.javascript);
    assert_eq!(o.custom_patterns, vec!["a/".to_string()]);
    assert_eq!(o.max_file_size, Some(10));
    assert_eq!(o.extra_secret_patterns, vec!["*.sec".to_string()]);

    s.exclude_global_ignored = false;
    assert_eq!(s.scan_options().global_excludes, GlobalExcludes::Auto);
}

#[test]
fn default_conversion_equals_planner_defaults() {
    let s = BackupSetting::new("/x/a", "/d");
    assert_eq!(
        s.plan_options(&AppSettings::default()),
        crate::planner::PlanOptions::default()
    );
}

// --------------------------------------------------------------- persistence

#[test]
fn load_missing_file_creates_defaults_and_saves_owner_id() {
    let dir = tmp();
    let cfg_dir = dir.path().join("cfg");
    let c = load(&cfg_dir).unwrap().config;
    assert!(cfg_dir.join(CONFIG_FILE_NAME).exists());
    let again = load(&cfg_dir).unwrap().config;
    assert_eq!(again.app.owner_id, c.app.owner_id);
    assert_eq!(again, c);
}

#[test]
fn save_and_load_round_trip_leaves_no_temp_files() {
    let dir = tmp();
    let mut c = Config::default();
    c.backups.push(BackupSetting::new("/x/app", "/d"));
    save(&c, dir.path()).unwrap();
    assert_eq!(load(dir.path()).unwrap().config, c);
    let names: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![CONFIG_FILE_NAME.to_string()]);
}

#[test]
fn file_without_ids_gets_them_persisted() {
    let dir = tmp();
    fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"{"backups":[{"name":"a","project_name":"a"}]}"#,
    )
    .unwrap();
    let c = load(dir.path()).unwrap().config;
    let again = load(dir.path()).unwrap().config;
    assert_eq!(c.app.owner_id, again.app.owner_id);
    assert_eq!(c.backups[0].id, again.backups[0].id);
}

#[test]
fn corrupt_file_is_preserved_and_reported() {
    let dir = tmp();
    let path = dir.path().join(CONFIG_FILE_NAME);
    fs::write(&path, "{ this is not json").unwrap();
    let err = load(dir.path()).unwrap_err();
    let ConfigError::Corrupt { preserved_as, .. } = err else {
        panic!("expected Corrupt, got {err:?}");
    };
    assert!(!path.exists(), "bad file must not be overwritten in place");
    assert!(
        preserved_as
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("config.json.corrupt-")
    );
    assert_eq!(
        fs::read_to_string(&preserved_as).unwrap(),
        "{ this is not json"
    );
    // A second corrupt file does not clobber the first.
    fs::write(&path, "again bad").unwrap();
    let ConfigError::Corrupt {
        preserved_as: p2, ..
    } = load(dir.path()).unwrap_err()
    else {
        panic!()
    };
    assert_ne!(p2, preserved_as);
    assert_eq!(
        fs::read_to_string(&preserved_as).unwrap(),
        "{ this is not json"
    );
}

#[test]
fn newer_schema_is_refused_and_file_untouched() {
    let dir = tmp();
    let path = dir.path().join(CONFIG_FILE_NAME);
    let text = r#"{"schema_version": 99, "app": {}}"#;
    fs::write(&path, text).unwrap();
    let err = load(dir.path()).unwrap_err();
    assert!(matches!(
        err,
        ConfigError::NewerSchema {
            found: 99,
            supported: SCHEMA_VERSION
        }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

// ----------------------------------------------------------------- migration

pub(super) fn fake_v0_to_v1(mut v: Value) -> Result<Value, ConfigError> {
    // Version 0 called the retention "log_days".
    if let Some(app) = v.get_mut("app").and_then(Value::as_object_mut)
        && let Some(days) = app.remove("log_days")
    {
        app.insert("log_retention_days".into(), days);
    }
    Ok(v)
}

pub(super) const FAKE: &[(u32, MigrationFn)] = &[(0, fake_v0_to_v1)];

#[test]
fn migration_steps_version_by_version() {
    fn bump(mut v: Value) -> Result<Value, ConfigError> {
        v["touched"] = json!(true);
        Ok(v)
    }
    let steps: &[(u32, MigrationFn)] = &[(0, bump), (1, bump), (2, fake_v0_to_v1)];
    let v = migrate_with(json!({"schema_version": 0}), 3, steps).unwrap();
    assert_eq!(v["schema_version"], 3);
    // Missing step is an error, a newer file is refused.
    assert!(matches!(
        migrate_with(json!({"schema_version": 0}), 3, &steps[1..]),
        Err(ConfigError::Migration(_))
    ));
    assert!(matches!(
        migrate_with(json!({"schema_version": 4}), 3, steps),
        Err(ConfigError::NewerSchema { .. })
    ));
    // Current-version config passes through; public migrate() is the identity.
    let cur = json!({"schema_version": SCHEMA_VERSION, "a": 1});
    assert_eq!(migrate(cur.clone()).unwrap(), cur);
}

#[test]
fn load_migrates_and_writes_backup_first() {
    let dir = tmp();
    let path = dir.path().join(CONFIG_FILE_NAME);
    let old = json!({
        "schema_version": 0,
        "app": { "log_days": 14, "owner_id": Uuid::new_v4().to_string() }
    })
    .to_string();
    fs::write(&path, &old).unwrap();

    let c = load_with(dir.path(), 1, FAKE).unwrap().config;
    assert_eq!(c.app.log_retention_days, 14);
    assert_eq!(c.schema_version, 1);
    // Backup holds the original bytes; the live file is migrated.
    let bak = dir.path().join("config.json.bak-0");
    assert_eq!(fs::read_to_string(bak).unwrap(), old);
    let live: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(live["schema_version"], 1);
    assert!(live["app"].get("log_days").is_none());
    // Loading again needs no migration.
    assert_eq!(load_with(dir.path(), 1, FAKE).unwrap().config, c);
}

// ---------------------------------------------------------------- validation

#[test]
fn valid_setting_has_no_issues() {
    let dir = tmp();
    let s = setting_in(dir.path(), "app");
    assert!(s.validate().is_empty(), "{:?}", s.validate());
    assert!(s.check_target().is_empty());
}

#[test]
fn dest_inside_target_detected() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    s.dest_root = s.target_folder.join("backups");
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    // Same folder counts too.
    s.dest_root = s.target_folder.clone();
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
}

#[test]
fn target_inside_dest_detected() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    s.dest_root = dir.path().join("work");
    s.project_name = "zz".into();
    let issues = s.validate();
    assert!(has(&issues, IssueKind::TargetInsideDest));
    assert!(!has(&issues, IssueKind::DestInsideTarget));
}

#[test]
fn sibling_folders_with_common_prefix_are_not_nested() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    s.dest_root = mkdir(dir.path(), "work/app-backup");
    assert!(s.validate().is_empty(), "{:?}", s.validate());
}

#[test]
fn trailing_separators_and_dot_dot_segments() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    let t = s.target_folder.to_string_lossy().into_owned();
    let sep = std::path::MAIN_SEPARATOR;
    s.dest_root = PathBuf::from(format!("{t}{sep}sub{sep}"));
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    // dest = <target>/../app/x  -> inside target through `..`
    s.dest_root = PathBuf::from(format!("{t}{sep}..{sep}app{sep}x"));
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    // dest = <target>/../other is not
    s.dest_root = PathBuf::from(format!("{t}{sep}..{sep}other"));
    assert!(s.validate().is_empty(), "{:?}", s.validate());
    // target with trailing separator vs dest equal
    s.target_folder = PathBuf::from(format!("{t}{sep}"));
    s.dest_root = PathBuf::from(&t);
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
}

#[test]
fn case_differences_are_detected_when_folding() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    let upper = s.target_folder.to_string_lossy().to_uppercase();
    s.dest_root = PathBuf::from(format!("{upper}{}x", std::path::MAIN_SEPARATOR));
    // Case-insensitive file systems (Windows / macOS) fold; the explicit flag
    // makes this testable everywhere.
    assert!(has(&s.validate_with(true), IssueKind::DestInsideTarget));
    if CASE_INSENSITIVE {
        assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    }
}

#[test]
fn verbatim_prefix_is_stripped() {
    assert_eq!(strip_verbatim(r"\\?\C:\a\b"), r"C:\a\b");
    assert_eq!(strip_verbatim(r"\\?\UNC\srv\share\x"), r"\\srv\share\x");
    assert_eq!(strip_verbatim(r"C:\a"), r"C:\a");
    assert_eq!(
        lexical_parts(Path::new(r"\\?\C:\a\..\b\"), true),
        vec!["c:", "b"]
    );
}

// Backslashes separate components only on Windows (and in `\\?\` paths), so
// this needs real Windows path semantics.
#[cfg(windows)]
#[test]
fn verbatim_unc_key_ends_with_last_component() {
    assert_eq!(
        key(Path::new(r"\\?\UNC\srv\share\x"), true).last().unwrap(),
        "x"
    );
}

#[cfg(unix)]
#[test]
fn unix_key_resolves_dot_dot_lexically() {
    assert_eq!(
        key(Path::new("/gb-no-such-dir/a/../b/"), false),
        vec!["gb-no-such-dir", "b"]
    );
}

#[cfg(windows)]
#[test]
fn windows_verbatim_case_and_backslashes() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    let t = s.target_folder.to_string_lossy().into_owned();
    s.dest_root = PathBuf::from(format!(r"\\?\{}\Sub\", t.to_uppercase()));
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    s.dest_root = PathBuf::from(t.replace('\\', "/") + "/sub");
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
}

#[cfg(unix)]
#[test]
fn symlinked_dest_resolving_into_target_is_detected() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&s.target_folder, &link).unwrap();
    s.dest_root = link.join("out");
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
}

#[test]
fn missing_paths_fall_back_to_lexical_comparison() {
    let dir = tmp();
    let mut s = BackupSetting::new(dir.path().join("nope/app"), dir.path().join("nope/app/out"));
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    s.dest_root = dir.path().join("nope/other");
    assert!(s.validate().is_empty());
}

#[test]
fn shared_destination_and_project_name_conflict() {
    let dir = tmp();
    let a = setting_in(dir.path(), "app");
    let mut b = setting_in(dir.path(), "other");
    b.project_name = "APP".into(); // case-insensitive
    let mut c = Config {
        backups: vec![a.clone(), b.clone()],
        ..Config::default()
    };
    let issues = c.validate();
    assert!(
        issues.iter().any(|i| i.setting_id == Some(a.id)
            && i.kind == IssueKind::DuplicateDestination { other: b.id })
    );
    assert!(
        issues.iter().any(|i| i.setting_id == Some(b.id)
            && i.kind == IssueKind::DuplicateDestination { other: a.id })
    );

    // Different project name: fine. Per-setting validation on save sees it too.
    b.project_name = "other".into();
    c.backups = vec![a.clone(), b.clone()];
    assert!(c.validate().is_empty(), "{:?}", c.validate());
    let mut b2 = b.clone();
    b2.project_name = "app".into();
    assert!(!c.validate_setting(&b2).is_empty());
    // Editing a setting in place does not conflict with its old self.
    assert!(c.validate_setting(&a).is_empty());
}

#[test]
fn invalid_project_name_reported() {
    let dir = tmp();
    for bad in ["", "..", "a/b", "CON", "x.", ".gitignored-backup"] {
        let mut s = setting_in(dir.path(), "app");
        s.project_name = bad.into();
        assert!(
            s.validate()
                .iter()
                .any(|i| matches!(i.kind, IssueKind::InvalidProjectName { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn ranges_are_checked() {
    let dir = tmp();
    let base = setting_in(dir.path(), "app");
    let check = |f: &dyn Fn(&mut BackupSetting), want: IssueKind| {
        let mut s = base.clone();
        f(&mut s);
        assert!(has(&s.validate(), want.clone()), "{want:?}");
    };
    check(
        &|s| s.delete_threshold_percent = 0,
        IssueKind::ThresholdOutOfRange { value: 0 },
    );
    check(
        &|s| s.delete_threshold_percent = 101,
        IssueKind::ThresholdOutOfRange { value: 101 },
    );
    check(&|s| s.version_generations = 0, IssueKind::GenerationsZero);
    check(
        &|s| s.schedule = Schedule::Hourly { minute: 60 },
        IssueKind::MinuteOutOfRange { value: 60 },
    );
    check(
        &|s| {
            s.schedule = Schedule::Daily {
                hour: 24,
                minute: 0,
            }
        },
        IssueKind::HourOutOfRange { value: 24 },
    );
    // Boundaries are accepted.
    let mut ok = base.clone();
    ok.delete_threshold_percent = 100;
    ok.schedule = Schedule::Daily {
        hour: 23,
        minute: 59,
    };
    ok.watch = true;
    assert!(ok.validate().is_empty(), "{:?}", ok.validate());
    let app = AppSettings {
        log_retention_days: 0,
        ..AppSettings::default()
    };
    assert_eq!(kinds(&app.validate()), vec![IssueKind::LogRetentionZero]);
}

#[test]
fn watch_zero_delay_is_an_error_only_when_watching() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    s.watch_delay_minutes = 0;
    assert!(s.validate().is_empty());
    s.watch = true;
    assert!(!s.validate().is_empty());
}

#[test]
fn bad_patterns_are_reported() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    s.custom_excludes = vec!["*.log".into(), "[z-a]".into()];
    s.extra_secret_patterns = vec!["ok.key".into()];
    let issues = s.validate();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        matches!(&issues[0].kind, IssueKind::InvalidPattern { pattern, .. } if pattern == "[z-a]")
    );
}

#[test]
fn target_check_is_a_separate_warning() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    // A folder without any repository: a warning, not an error (11.2).
    s.target_folder = mkdir(dir.path(), "plain");
    assert!(s.validate().is_empty());
    let w = s.check_target();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].kind, IssueKind::NoRepositoriesFound);
    assert_eq!(w[0].severity(), Severity::Warning);
    // Any folder holding a repository below it is fine.
    let g = mkdir(dir.path(), "plain/deep/repo/.git");
    std::fs::create_dir_all(g.join("objects")).unwrap();
    std::fs::create_dir_all(g.join("refs")).unwrap();
    std::fs::write(g.join("HEAD"), "ref: refs/heads/main").unwrap();
    assert!(s.check_target().is_empty(), "{:?}", s.check_target());
    // Absent folder: also just a warning.
    s.target_folder = dir.path().join("gone");
    let w = s.check_target();
    assert!(matches!(w[0].kind, IssueKind::TargetUnavailable { .. }));
    assert_eq!(w[0].severity(), Severity::Warning);
    assert!(s.validate().is_empty());
    assert_eq!(IssueKind::EmptyName.severity(), Severity::Error);
}

#[test]
fn empty_fields_are_reported() {
    let issues = BackupSetting::default().validate();
    assert!(has(&issues, IssueKind::EmptyName));
    assert!(has(&issues, IssueKind::EmptyTargetFolder));
    assert!(has(&issues, IssueKind::EmptyDestRoot));
}

#[test]
fn duplicate_ids_are_reported() {
    let dir = tmp();
    let a = setting_in(dir.path(), "a");
    let mut b = setting_in(dir.path(), "b");
    b.id = a.id;
    let c = Config {
        backups: vec![a, b],
        ..Config::default()
    };
    assert!(has(&c.validate(), IssueKind::DuplicateId));
}

// ---------------------------------------------------------------- duplicate

#[test]
fn duplicate_resets_identity_state() {
    let dir = tmp();
    let mut a = setting_in(dir.path(), "app");
    a.backup_id = Some(Uuid::new_v4());
    a.first_run_done = true;
    a.mode = Mode::Sync;
    a.custom_excludes = vec!["x/".into()];
    let d = a.duplicate(" のコピー", std::slice::from_ref(&a));
    assert_ne!(d.id, a.id);
    assert_eq!(d.backup_id, None);
    assert!(!d.first_run_done);
    assert_eq!(d.name, "app のコピー");
    assert_eq!(d.project_name, "app-2");
    assert_eq!(d.mode, Mode::Sync);
    assert_eq!(d.custom_excludes, a.custom_excludes);
    // No clash with the original.
    let c = Config {
        backups: vec![a.clone(), d.clone()],
        ..Config::default()
    };
    assert!(c.validate().is_empty(), "{:?}", c.validate());
    // Duplicating again stays unique.
    let d2 = a.duplicate(" のコピー", &c.backups);
    assert_eq!(d2.name, "app のコピー (2)");
    assert_eq!(d2.project_name, "app-3");
}

// ------------------------------------------------------------ export / import

pub(super) fn exported(settings: &[BackupSetting], with_dest: bool, home: &Path) -> String {
    export_settings(settings, with_dest, home).unwrap()
}

#[test]
fn export_shape_and_privacy() {
    let home = tmp();
    let mut s = setting_in(home.path(), "app");
    s.backup_id = Some(Uuid::new_v4());
    let text = exported(std::slice::from_ref(&s), true, home.path());
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["kind"], "gitignored-backup-settings");
    assert_eq!(v["schema_version"], 1);
    let item = &v["settings"][0];
    assert!(item.get("id").is_none());
    assert_eq!(item["target_folder_home"], "~/work/app");
    assert_eq!(item["dest_root_home"], "~/dest");
    assert_eq!(item["backup_id"], s.backup_id.unwrap().to_string());
    // Nothing PC-specific.
    assert!(!text.contains("owner_id"));
    assert!(!text.contains(&s.id.to_string()));
    assert!(!text.to_lowercase().contains("passphrase\":"));
}

#[test]
fn export_without_destinations_blanks_them() {
    let home = tmp();
    let s = setting_in(home.path(), "app");
    let text = exported(&[s], false, home.path());
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["settings"][0]["dest_root"], "");
    assert!(v["settings"][0].get("dest_root_home").is_none());
    let out = import_settings(&text, home.path(), &[]).unwrap();
    assert!(out.settings[0].needs_review && !out.settings[0].enabled);
    assert!(
        out.reviews[0]
            .reasons
            .contains(&ReviewReason::DestinationMissing)
    );
}

#[test]
fn export_import_round_trip_with_home_mapping() {
    let home_a = tmp();
    let home_b = tmp();
    let mut s = setting_in(home_a.path(), "app");
    s.backup_id = Some(Uuid::new_v4());
    s.first_run_done = true;
    s.mode = Mode::Sync;
    s.schedule = Schedule::DEFAULT_DAILY;
    s.custom_excludes = vec!["*.tmp".into()];
    let text = exported(std::slice::from_ref(&s), true, home_a.path());

    // The other PC has the same relative layout under its own home.
    mkdir(home_b.path(), "work/app");
    mkdir(home_b.path(), "dest");
    let out = import_settings(&text, home_b.path(), &[]).unwrap();
    assert!(out.reviews.is_empty(), "{:?}", out.reviews);
    let i = &out.settings[0];
    assert_eq!(i.target_folder, home_b.path().join("work").join("app"));
    assert_eq!(i.dest_root, home_b.path().join("dest"));
    assert_ne!(i.id, s.id);
    assert_eq!(i.backup_id, s.backup_id);
    assert!(!i.first_run_done);
    assert!(i.enabled && !i.needs_review);
    // Everything else survives.
    let mut expect = s.clone();
    expect.id = i.id;
    expect.first_run_done = false;
    expect.target_folder = i.target_folder.clone();
    expect.dest_root = i.dest_root.clone();
    assert_eq!(*i, expect);
}

#[test]
fn paths_outside_home_use_absolute_form() {
    let home = tmp();
    let elsewhere = tmp();
    let s = setting_in(elsewhere.path(), "app");
    let text = exported(std::slice::from_ref(&s), true, home.path());
    let v: Value = serde_json::from_str(&text).unwrap();
    assert!(v["settings"][0].get("target_folder_home").is_none());
    let out = import_settings(&text, home.path(), &[]).unwrap();
    assert_eq!(out.settings[0].target_folder, s.target_folder);
    assert!(out.reviews.is_empty());
}

#[test]
fn import_missing_paths_disables_and_flags() {
    let home_a = tmp();
    let home_b = tmp();
    let s = setting_in(home_a.path(), "app");
    let text = exported(&[s], true, home_a.path());
    let out = import_settings(&text, home_b.path(), &[]).unwrap();
    let i = &out.settings[0];
    assert!(!i.enabled && i.needs_review);
    assert!(!i.automation_active());
    assert_eq!(out.reviews.len(), 1);
    assert_eq!(out.reviews[0].setting_id, i.id);
    let r = &out.reviews[0].reasons;
    assert!(r.contains(&ReviewReason::TargetMissing));
    assert!(r.contains(&ReviewReason::DestinationMissing));
}

#[test]
fn import_renames_on_name_conflict() {
    let home = tmp();
    let a = setting_in(home.path(), "app");
    let mut b = setting_in(home.path(), "app2");
    b.name = "app".into();
    b.project_name = "app-b".into();
    let mut c = b.clone();
    c.project_name = "app-c".into();
    let text = exported(&[b, c], true, home.path());
    let out = import_settings(&text, home.path(), std::slice::from_ref(&a)).unwrap();
    let names: Vec<_> = out.settings.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["app (2)", "app (3)"]);
}

#[test]
fn import_flags_shared_destination() {
    let home = tmp();
    let a = setting_in(home.path(), "app");
    let text = exported(std::slice::from_ref(&a), true, home.path());
    let out = import_settings(&text, home.path(), std::slice::from_ref(&a)).unwrap();
    assert!(out.reviews[0].reasons.iter().any(|r| matches!(
        r,
        ReviewReason::Invalid(k) if k.iter().any(|k| matches!(k, IssueKind::DuplicateDestination { .. }))
    )));
    assert!(!out.settings[0].enabled);
    assert_eq!(out.settings[0].name, "app (2)");
}

#[test]
fn import_rejects_wrong_kind_and_newer_version() {
    let home = tmp();
    assert!(matches!(
        import_settings("{}", home.path(), &[]),
        Err(ExportError::WrongKind)
    ));
    assert!(matches!(
        import_settings("not json", home.path(), &[]),
        Err(ExportError::Invalid(_))
    ));
    let newer = json!({"kind": EXPORT_KIND, "schema_version": 2, "settings": []}).to_string();
    assert!(matches!(
        import_settings(&newer, home.path(), &[]),
        Err(ExportError::NewerSchema { found: 2, .. })
    ));
    let bad = json!({"kind": EXPORT_KIND, "schema_version": 1}).to_string();
    assert!(matches!(
        import_settings(&bad, home.path(), &[]),
        Err(ExportError::Invalid(_))
    ));
}

#[test]
fn home_path_itself_is_exported_as_tilde() {
    let home = tmp();
    let mut s = setting_in(home.path(), "app");
    s.dest_root = home.path().to_path_buf();
    let text = exported(&[s], true, home.path());
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["settings"][0]["dest_root_home"], "~");
    let out = import_settings(&text, home.path(), &[]).unwrap();
    assert_eq!(out.settings[0].dest_root, home.path());
}

/// Issues are sent to the UI as JSON (`{ "kind": ..., ...fields }`): every
/// kind must serialize under the internal tag (a newtype variant holding a
/// number cannot, which once made `validate_setting` fail with an IPC error).
#[test]
fn every_issue_kind_serializes() {
    let id = Uuid::nil();
    let kinds = [
        IssueKind::EmptyName,
        IssueKind::EmptyTargetFolder,
        IssueKind::EmptyDestRoot,
        IssueKind::InvalidProjectName {
            message: "m".into(),
        },
        IssueKind::DestInsideTarget,
        IssueKind::TargetInsideDest,
        IssueKind::ContainmentUncertain,
        IssueKind::DriveRelativePath {
            field: "target_folder",
        },
        IssueKind::DuplicateDestination { other: id },
        IssueKind::NestedDestination { other: id },
        IssueKind::TargetInsideOtherDestination { other: id },
        IssueKind::DestinationInsideOtherTarget { other: id },
        IssueKind::DuplicateId,
        IssueKind::InvalidPattern {
            pattern: "p".into(),
            message: "m".into(),
        },
        IssueKind::ThresholdOutOfRange { value: 0 },
        IssueKind::GenerationsZero,
        IssueKind::MinuteOutOfRange { value: 60 },
        IssueKind::HourOutOfRange { value: 24 },
        IssueKind::ZeroValue { field: "f" },
        IssueKind::LogRetentionZero,
        IssueKind::TargetUnavailable {
            message: "m".into(),
        },
        IssueKind::NoRepositoriesFound,
    ];
    for kind in kinds {
        let issue = ConfigIssue {
            setting_id: Some(id),
            kind: kind.clone(),
        };
        let v = serde_json::to_value(&issue).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        assert!(v.get("kind").and_then(|k| k.as_str()).is_some(), "{v}");
    }
}

#[test]
fn a_target_inside_a_repository_is_a_warning() {
    let dir = tmp();
    let mut s = setting_in(dir.path(), "app");
    let web = mkdir(dir.path(), "web");
    let g = mkdir(&web, ".git");
    std::fs::create_dir_all(g.join("objects")).unwrap();
    std::fs::create_dir_all(g.join("refs")).unwrap();
    std::fs::write(g.join("HEAD"), "ref: refs/heads/main").unwrap();
    s.target_folder = mkdir(&web, "packages");
    let w = s.check_target();
    assert!(
        w.iter().any(|i| matches!(&i.kind, IssueKind::TargetInsideRepository { repo_path } if repo_path.ends_with("web"))),
        "{w:?}"
    );
    assert!(w.iter().all(|i| i.severity() == Severity::Warning));
    assert!(s.validate().is_empty());
    // The repository itself is fine.
    s.target_folder = web;
    assert!(s.check_target().is_empty(), "{:?}", s.check_target());
}
