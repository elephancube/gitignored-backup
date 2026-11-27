//! Regression tests for the review findings: physical path identity, hostile
//! imports, load/save safety.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use uuid::Uuid;

use super::paths::lexical_parts;
use super::store::load_with;
use super::tests::{FAKE, exported, has, mkdir, setting_in, tmp};
use super::*;
use crate::planner::Mode;

// ------------------------------------------------------------------ load/save

#[test]
fn wrongly_typed_field_falls_back_with_warning_and_keeps_original() {
    let dir = tmp();
    let text = r#"{"app":{"log_retention_days":"many","notification":"loud"},
        "backups":[{"name":"a","mode":"turbo","project_name":"a"}]}"#;
    fs::write(dir.path().join(CONFIG_FILE_NAME), text).unwrap();
    let out = load(dir.path()).unwrap();
    assert_eq!(out.config.app.log_retention_days, 90);
    assert_eq!(out.config.app.notification, NotificationLevel::FailuresOnly);
    assert_eq!(out.config.backups[0].mode, Mode::Overwrite);
    assert_eq!(out.config.backups[0].name, "a");
    assert_eq!(out.warnings.len(), 3, "{:?}", out.warnings);
    // The original text survives next to the rewritten file.
    let kept: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains(".bak-sanitized-"))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(fs::read_to_string(&kept[0]).unwrap(), text);
}

#[test]
fn structurally_unreadable_file_is_quarantined() {
    let dir = tmp();
    fs::write(dir.path().join(CONFIG_FILE_NAME), "[1, 2]").unwrap();
    assert!(matches!(load(dir.path()), Err(ConfigError::Corrupt { .. })));
}

#[test]
fn utf8_bom_is_accepted() {
    let dir = tmp();
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(br#"{"app":{"log_retention_days":12}}"#);
    fs::write(dir.path().join(CONFIG_FILE_NAME), bytes).unwrap();
    assert_eq!(load(dir.path()).unwrap().config.app.log_retention_days, 12);
}

#[test]
fn missing_schedule_fields_use_defaults() {
    let parse = |t: &str| serde_json::from_str::<Schedule>(t).unwrap();
    assert_eq!(parse(r#"{"type":"hourly"}"#), Schedule::DEFAULT_HOURLY);
    assert_eq!(parse(r#"{"type":"daily"}"#), Schedule::DEFAULT_DAILY);
    assert_eq!(parse(r#"{"type":"weekly"}"#), Schedule::DEFAULT_WEEKLY);
    assert_eq!(
        parse(r#"{"type":"daily","hour":7}"#),
        Schedule::Daily { hour: 7, minute: 0 }
    );
    let dir = tmp();
    fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"{"backups":[{"name":"a","project_name":"a","schedule":{"type":"hourly"}}]}"#,
    )
    .unwrap();
    let out = load(dir.path()).unwrap();
    assert_eq!(out.config.backups[0].schedule, Schedule::DEFAULT_HOURLY);
    assert!(out.warnings.is_empty());
}

#[test]
fn unknown_schedule_type_falls_back_to_manual() {
    let dir = tmp();
    fs::write(
        dir.path().join(CONFIG_FILE_NAME),
        r#"{"backups":[{"name":"a","project_name":"a","schedule":{"type":"yearly"}}]}"#,
    )
    .unwrap();
    let out = load(dir.path()).unwrap();
    assert_eq!(out.config.backups[0].schedule, Schedule::Manual);
    assert_eq!(out.warnings.len(), 1);
}

#[test]
fn save_refuses_to_overwrite_newer_schema() {
    let dir = tmp();
    let path = dir.path().join(CONFIG_FILE_NAME);
    let text = r#"{"schema_version": 99}"#;
    fs::write(&path, text).unwrap();
    assert!(matches!(
        save(&Config::default(), dir.path()),
        Err(ConfigError::NewerSchema { found: 99, .. })
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn save_moves_unparsable_file_aside_instead_of_overwriting() {
    let dir = tmp();
    let path = dir.path().join(CONFIG_FILE_NAME);
    fs::write(&path, "garbage").unwrap();
    let Err(ConfigError::Corrupt { preserved_as, .. }) = save(&Config::default(), dir.path())
    else {
        panic!("expected Corrupt")
    };
    assert_eq!(fs::read_to_string(preserved_as).unwrap(), "garbage");
    save(&Config::default(), dir.path()).unwrap();
}

#[test]
fn failed_follow_up_save_is_a_warning_not_an_error() {
    let dir = tmp();
    #[cfg(windows)]
    {
        // Config dir below a regular file: nothing can be created there.
        let file = dir.path().join("afile");
        fs::write(&file, "x").unwrap();
        let out = load(&file.join("cfg")).unwrap();
        assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
    }
    #[cfg(unix)]
    {
        // Read-only config dir: reading finds no file, the first save fails.
        // (Below a regular file, Unix reports ENOTDIR on the read instead,
        // which is a genuine read error, not "missing".)
        use std::os::unix::fs::PermissionsExt;
        let cfg = dir.path().join("cfg");
        fs::create_dir(&cfg).unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o555)).unwrap();
        let writable = fs::write(cfg.join("probe"), "x").is_ok(); // e.g. root
        let result = load(&cfg);
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o755)).unwrap();
        let out = result.unwrap();
        if !writable {
            assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
        }
    }

    // Migration whose backup cannot be written: config returned, file kept.
    let d2 = tmp();
    let path = d2.path().join(CONFIG_FILE_NAME);
    let old = json!({"schema_version": 0, "app": {"log_days": 3}}).to_string();
    fs::write(&path, &old).unwrap();
    fs::create_dir(d2.path().join("config.json.bak-0")).unwrap();
    let out = load_with(d2.path(), 1, FAKE).unwrap();
    assert_eq!(out.config.app.log_retention_days, 3);
    assert!(!out.warnings.is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
}

// ------------------------------------------------- physical / lexical paths

#[test]
fn nfc_is_applied_before_folding() {
    assert_eq!(
        lexical_parts(Path::new("/a/e\u{301}"), true),
        lexical_parts(Path::new("/a/\u{e9}"), true)
    );
}

#[test]
fn local_unc_hosts_map_to_drive() {
    for host in ["localhost", "LOCALHOST", ".", "127.0.0.1", "::1"] {
        assert_eq!(
            lexical_parts(Path::new(&format!(r"\\?\UNC\{host}\C$\a\b")), true),
            vec!["c:", "a", "b"],
            "{host}"
        );
    }
    // A remote host is left alone.
    assert_eq!(
        lexical_parts(Path::new(r"\\?\UNC\srv\C$\a"), true),
        vec!["srv", "c$", "a"]
    );
}

#[cfg(windows)]
mod windows_paths {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn junction(link: &Path, to: &Path) -> bool {
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(to)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn junction_into_target_is_detected() {
        let dir = tmp();
        let s0 = setting_in(dir.path(), "app");
        let out = mkdir(dir.path(), "OUT");
        let sub = mkdir(&s0.target_folder, "sub");
        if !junction(&out.join("j"), &sub) {
            return; // cannot create junctions here
        }
        let mut s = s0.clone();
        s.dest_root = out.join("j");
        assert!(has(&s.validate(), IssueKind::DestInsideTarget));
        s.dest_root = out.join("j").join("new");
        assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    }

    #[test]
    fn target_junction_to_dest_is_detected() {
        let dir = tmp();
        let out = mkdir(dir.path(), "OUT");
        let tj = dir.path().join("tj");
        if !junction(&tj, &out) {
            return;
        }
        let s = BackupSetting::new(&tj, &out);
        assert!(has(&s.validate(), IssueKind::TargetInsideDest));
    }

    #[test]
    fn project_dir_junction_to_target_is_detected() {
        let dir = tmp();
        let s0 = setting_in(dir.path(), "app");
        let dr = mkdir(dir.path(), "DR");
        if !junction(&dr.join("proj"), &s0.target_folder) {
            return;
        }
        let mut s = BackupSetting::new(&s0.target_folder, &dr);
        s.project_name = "proj".into();
        assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    }

    #[test]
    fn unc_loopback_and_verbatim_unc_are_detected() {
        let dir = tmp();
        let s0 = setting_in(dir.path(), "app");
        let t = s0.target_folder.canonicalize().unwrap();
        let t = t.to_string_lossy().trim_start_matches(r"\\?\").to_owned();
        let adm = t.replacen(':', "$", 1);
        for unc in [
            format!(r"\\localhost\{adm}\sub\x"),
            format!(r"\\?\UNC\localhost\{adm}\sub\x"),
        ] {
            let mut s = s0.clone();
            s.dest_root = PathBuf::from(&unc);
            // Lexical mapping alone decides this, even if the admin share is
            // not reachable on this machine.
            assert!(has(&s.validate(), IssueKind::DestInsideTarget), "{unc}");
        }
    }

    #[test]
    fn unreachable_unc_vs_drive_is_uncertain_warning() {
        let dir = tmp();
        let mut s = setting_in(dir.path(), "app");
        s.dest_root = PathBuf::from(r"\\no-such-host-xyz\share\out");
        let issues = s.validate();
        assert!(has(&issues, IssueKind::ContainmentUncertain));
        assert!(!has(&issues, IssueKind::DestInsideTarget));
        let w = issues
            .iter()
            .find(|i| i.kind == IssueKind::ContainmentUncertain)
            .unwrap();
        assert_eq!(w.severity(), Severity::Warning);
    }

    #[test]
    fn trailing_dots_and_spaces_on_missing_paths() {
        let dir = tmp();
        let n = dir.path().join("N");
        for dest in [
            format!(r"{}.\sub", n.display()),
            format!(r"{} \sub", n.display()),
        ] {
            let s = BackupSetting::new(&n, PathBuf::from(&dest));
            assert!(has(&s.validate(), IssueKind::DestInsideTarget), "{dest}");
        }
    }

    #[test]
    fn short_8_3_names_are_resolved() {
        let dir = tmp();
        let long = mkdir(dir.path(), "LongFolderName");
        let short = dir.path().join("LONGFO~1");
        if !short.exists() {
            return; // 8.3 names disabled on this volume
        }
        let s = BackupSetting::new(&long, short.join("new"));
        assert!(has(&s.validate(), IssueKind::DestInsideTarget));
    }

    #[test]
    fn subst_drive_is_resolved() {
        let dir = tmp();
        let s0 = setting_in(dir.path(), "app");
        let letter = ['R', 'S', 'T', 'U']
            .into_iter()
            .find(|l| !Path::new(&format!("{l}:\\")).exists());
        let Some(l) = letter else { return };
        let drive = format!("{l}:");
        let ok = Command::new("subst")
            .arg(&drive)
            .arg(&s0.target_folder)
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            return;
        }
        let mut s = s0.clone();
        s.dest_root = PathBuf::from(format!(r"{drive}\sub"));
        let found = has(&s.validate(), IssueKind::DestInsideTarget);
        let _ = Command::new("subst").arg(&drive).arg("/D").output();
        assert!(found);
    }

    #[test]
    fn drive_relative_paths_are_rejected() {
        let s = BackupSetting::new(r"C:relative", r"D:other");
        let issues = s.validate();
        assert!(has(
            &issues,
            IssueKind::DriveRelativePath {
                field: "target_folder"
            }
        ));
        assert!(has(
            &issues,
            IssueKind::DriveRelativePath { field: "dest_root" }
        ));
        let ok = BackupSetting::new(r"C:\a", r"D:\b");
        assert!(
            !ok.validate()
                .iter()
                .any(|i| matches!(i.kind, IssueKind::DriveRelativePath { .. }))
        );
    }
}

#[cfg(unix)]
#[test]
fn project_dir_symlink_to_target_is_detected() {
    let dir = tmp();
    let s0 = setting_in(dir.path(), "app");
    let dr = mkdir(dir.path(), "DR");
    std::os::unix::fs::symlink(&s0.target_folder, dr.join("proj")).unwrap();
    let mut s = BackupSetting::new(&s0.target_folder, &dr);
    s.project_name = "proj".into();
    assert!(has(&s.validate(), IssueKind::DestInsideTarget));
}

#[test]
fn nested_project_folders_between_settings() {
    let dir = tmp();
    let dr = mkdir(dir.path(), "D");
    mkdir(dir.path(), "D/p");
    let mut a = BackupSetting::new(dir.path().join("A"), &dr);
    a.project_name = "p".into();
    // e's project folder (D/p/q) lies inside a's (D/p).
    let mut e = BackupSetting::new(dir.path().join("E"), dr.join("p"));
    e.project_name = "q".into();
    let c = Config {
        backups: vec![a.clone(), e.clone()],
        ..Config::default()
    };
    let issues = c.validate();
    assert!(
        issues.iter().any(|i| i.setting_id == Some(a.id)
            && i.kind == IssueKind::NestedDestination { other: e.id })
    );
    assert!(
        issues.iter().any(|i| i.setting_id == Some(e.id)
            && i.kind == IssueKind::NestedDestination { other: a.id })
    );

    // A target inside another setting's project folder.
    let tin = BackupSetting::new(dr.join("p").join("x"), dir.path().join("Z"));
    let c = Config {
        backups: vec![a.clone(), tin.clone()],
        ..Config::default()
    };
    assert!(c.validate().iter().any(|i| i.setting_id == Some(tin.id)
        && i.kind == IssueKind::TargetInsideOtherDestination { other: a.id }));

    // A project folder inside another setting's target.
    let src = mkdir(dir.path(), "SRC");
    let b = BackupSetting::new(&src, dir.path().join("Y"));
    let mut w = BackupSetting::new(dir.path().join("W"), src.join("out"));
    w.project_name = "w".into();
    let c = Config {
        backups: vec![b.clone(), w.clone()],
        ..Config::default()
    };
    assert!(c.validate().iter().any(|i| i.setting_id == Some(w.id)
        && i.kind == IssueKind::DestinationInsideOtherTarget { other: b.id }));
}

#[test]
fn many_settings_validate_with_cached_paths() {
    let dir = tmp();
    let mut c = Config::default();
    for n in 0..60 {
        let mut s = setting_in(dir.path(), &format!("app{n}"));
        s.project_name = format!("p{n}");
        c.backups.push(s);
    }
    assert!(c.validate().is_empty());
}

// ------------------------------------------------------------ hostile import

fn import_json(settings: Value) -> String {
    json!({"kind": EXPORT_KIND, "schema_version": 1, "settings": settings}).to_string()
}

#[test]
fn hostile_import_comes_in_disabled_with_reasons() {
    let home = tmp();
    mkdir(home.path(), "t/d");
    let text = import_json(json!([{
        "name": "x", "project_name": "p",
        "target_folder_home": "~/t", "dest_root_home": "~/t/d",
        "delete_threshold_percent": 0, "version_generations": 0,
        "schedule": {"type": "daily", "hour": 99, "minute": 99},
        "custom_excludes": ["[z-a]"],
        "enabled": true
    }]));
    let out = import_settings(&text, home.path(), &[]).unwrap();
    let s = &out.settings[0];
    assert!(!s.enabled && s.needs_review);
    let kinds = out.reviews[0]
        .reasons
        .iter()
        .find_map(|r| match r {
            ReviewReason::Invalid(k) => Some(k),
            _ => None,
        })
        .expect("Invalid reason");
    for want in [
        IssueKind::DestInsideTarget,
        IssueKind::ThresholdOutOfRange { value: 0 },
        IssueKind::GenerationsZero,
        IssueKind::HourOutOfRange { value: 99 },
        IssueKind::MinuteOutOfRange { value: 99 },
    ] {
        assert!(kinds.contains(&want), "{want:?}");
    }
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, IssueKind::InvalidPattern { .. }))
    );
}

#[test]
fn parent_components_are_flagged() {
    let home = tmp();
    mkdir(home.path(), "t");
    for (k, v) in [
        ("target_folder_home", "~/../../Windows"),
        ("dest_root_home", "~/t/../.."),
    ] {
        let mut item = json!({"name": "x", "project_name": "p",
            "target_folder_home": "~/t", "dest_root_home": "~/t"});
        item[k] = json!(v);
        let out = import_settings(&import_json(json!([item])), home.path(), &[]).unwrap();
        assert!(
            out.reviews[0]
                .reasons
                .contains(&ReviewReason::PathTraversal),
            "{k}"
        );
        assert!(!out.settings[0].enabled);
    }
    // Absolute path with `..`.
    let item = json!({"name": "x", "project_name": "p",
        "target_folder": "/a/../b", "dest_root": "/c"});
    let out = import_settings(&import_json(json!([item])), home.path(), &[]).unwrap();
    assert!(
        out.reviews[0]
            .reasons
            .contains(&ReviewReason::PathTraversal)
    );
}

#[test]
fn reimport_on_same_pc_flags_same_backup_id() {
    let home = tmp();
    let mut a = setting_in(home.path(), "app");
    a.backup_id = Some(Uuid::new_v4());
    a.project_name = "other-name".into();
    let text = exported(std::slice::from_ref(&a), true, home.path());
    let out = import_settings(&text, home.path(), std::slice::from_ref(&a)).unwrap();
    assert!(
        out.reviews[0]
            .reasons
            .contains(&ReviewReason::SameBackupAsExisting)
    );
    assert!(!out.settings[0].enabled);
}

#[test]
fn needs_review_in_file_produces_review_entry() {
    let home = tmp();
    let mut a = setting_in(home.path(), "app");
    a.needs_review = true;
    let text = exported(&[a], true, home.path());
    let out = import_settings(&text, home.path(), &[]).unwrap();
    assert_eq!(out.reviews.len(), 1);
    assert!(
        out.reviews[0]
            .reasons
            .contains(&ReviewReason::MarkedForReview)
    );
}

#[test]
fn import_size_and_count_limits() {
    let home = tmp();
    let big = format!(
        r#"{{"kind":"{EXPORT_KIND}","schema_version":1,"settings":[],"pad":"{}"}}"#,
        "x".repeat(MAX_IMPORT_BYTES)
    );
    assert!(matches!(
        import_settings(&big, home.path(), &[]),
        Err(ExportError::TooLarge { .. })
    ));
    let many = import_json(Value::Array(vec![json!({}); MAX_IMPORT_SETTINGS + 1]));
    assert!(matches!(
        import_settings(&many, home.path(), &[]),
        Err(ExportError::TooManySettings { .. })
    ));
}

#[test]
fn import_accepts_bom_and_missing_schedule_fields() {
    let home = tmp();
    let text = format!(
        "\u{feff}{}",
        import_json(json!([{"name": "x", "project_name": "a", "schedule": {"type": "hourly"}}]))
    );
    let out = import_settings(&text, home.path(), &[]).unwrap();
    assert_eq!(out.settings[0].schedule, Schedule::DEFAULT_HOURLY);
}
