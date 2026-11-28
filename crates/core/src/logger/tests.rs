use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tempfile::tempdir;
use time::{Date, Month, OffsetDateTime, UtcOffset};

use super::*;
use crate::copier::{CopyError, SkipReason as CopySkip};
use crate::planner::{
    Action, ActionReason, Compare, DeletionCheck, ExpectedDest, Op, PlanCounts, Verdict,
};
use crate::scanner::SkipReason as ScanSkip;

pub(crate) fn at(y: i32, mo: u8, d: u8, h: u8, mi: u8, s: u8, off_h: i8) -> OffsetDateTime {
    Date::from_calendar_date(y, Month::try_from(mo).unwrap(), d)
        .unwrap()
        .with_hms(h, mi, s)
        .unwrap()
        .assume_offset(UtcOffset::from_hms(off_h, 0, 0).unwrap())
}

pub(crate) fn meta(lang: Language) -> RunMeta {
    RunMeta {
        run_id: "run-1".into(),
        setting_id: "set-1".into(),
        setting_name: "myapp".into(),
        mode: Mode::Overwrite,
        trigger: Trigger::Schedule,
        host: "My PC".into(),
        target_folder: "C:/src/myapp".into(),
        destination: "D:/backup/myapp".into(),
        started_at: at(2026, 11, 26, 8, 30, 0, 9),
        app_version: "0.1.0".into(),
        language: lang,
    }
}

fn action(op: Op, path: &str, size: u64, reason: ActionReason) -> Action {
    Action {
        op,
        path: path.into(),
        stored_name: path.into(),
        source_path: None,
        size,
        mtime_ns: 0,
        hash: None,
        encrypted: false,
        is_secret: false,
        reason,
        supersedes: vec![],
        expected_dest: ExpectedDest::Absent,
    }
}

fn plan() -> Plan {
    Plan {
        run_id: "run-1".into(),
        started_at: at(2026, 11, 26, 8, 30, 0, 9),
        trigger: Trigger::Schedule,
        mode: Mode::Overwrite,
        compare: Compare::MtimeSize,
        first_run: false,
        repos: Vec::new(),
        actions: vec![
            action(Op::Add, ".env", 1229, ActionReason::New),
            action(
                Op::Update {
                    keep_version: false,
                    versions: vec![],
                },
                "config/local.json",
                3482,
                ActionReason::Changed,
            ),
            action(Op::Add, "data/big.db", 10, ActionReason::New),
            action(Op::Add, "locked.txt", 5, ActionReason::New),
            action(Op::Add, "never.txt", 5, ActionReason::New),
        ],
        items: vec![
            PlanItem {
                path: "node_modules/".into(),
                level: ItemLevel::Skip,
                issue: Issue::Scanner {
                    reason: ScanSkip::CustomPattern {
                        pattern: "node_modules/".into(),
                    },
                    is_dir: true,
                },
                is_secret: false,
            },
            PlanItem {
                path: "bad\nname".into(),
                level: ItemLevel::Error,
                issue: Issue::InvalidPath {
                    message: "escapes the folder".into(),
                },
                is_secret: false,
            },
        ],
        counts: PlanCounts::default(),
        bytes_to_write: 0,
        deletion: DeletionCheck::default(),
        verdict: Verdict::Proceed,
        notes: vec![],
        new_secrets: vec![],
        version_generations: 5,
        empty_dirs: vec![],
    }
}

fn areport(index: usize, op: OpKind, path: &str, size: u64, outcome: Outcome) -> ActionReport {
    ActionReport {
        index,
        op,
        path: path.into(),
        stored_name: path.into(),
        size,
        encrypted: false,
        outcome,
        bytes_written: size,
        notes: vec![],
    }
}

pub(crate) fn report() -> RunReport {
    RunReport {
        run_id: "run-1".into(),
        started_at: at(2026, 11, 26, 8, 30, 0, 9),
        finished_at: at(2026, 11, 26, 8, 30, 12, 9),
        status: RunStatus::PartialFailure,
        cancelled: false,
        refused: None,
        fatal: None,
        actions: vec![
            areport(0, OpKind::Add, ".env", 1229, Outcome::Done),
            areport(1, OpKind::Update, "config/local.json", 3482, Outcome::Done),
            areport(
                2,
                OpKind::Add,
                "data/big.db",
                10,
                Outcome::Failed {
                    error: CopyError::Write {
                        message: "access denied".into(),
                    },
                },
            ),
            areport(
                3,
                OpKind::Add,
                "locked.txt",
                5,
                Outcome::Skipped {
                    reason: CopySkip::SourceLocked {
                        message: "in use".into(),
                    },
                },
            ),
            areport(4, OpKind::Add, "never.txt", 5, Outcome::NotRun),
        ],
        counts: RunCounts {
            added: 1,
            updated: 1,
            failed: 1,
            skipped: 1,
            not_run: 1,
            plan_errors: 1,
            errors: 3,
            ..RunCounts::default()
        },
        bytes_written: 4711,
        temp_files_removed: 0,
        manifest_saved: true,
        warnings: vec![RunWarning::CheckpointFailed {
            message: "disk busy".into(),
        }],
    }
}

struct Dirs {
    _t: tempfile::TempDir,
    local: PathBuf,
    meta: PathBuf,
}

fn dirs() -> Dirs {
    let t = tempdir().unwrap();
    let local = local_log_dir(&t.path().join("cfg"), "set-1");
    let meta = t
        .path()
        .join("dest")
        .join("proj")
        .join(".gitignored-backup");
    fs::create_dir_all(&meta).unwrap();
    Dirs { _t: t, local, meta }
}

fn targets(d: &Dirs) -> LogTargets {
    LogTargets {
        local_dir: d.local.clone(),
        dest_dir: Some(dest_log_dir(&d.meta)),
    }
}

fn json_lines(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn jsonl_schema_per_line_type() {
    let d = dirs();
    let out = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    assert_eq!(out.dest_error, None);
    assert_eq!(out.local_error, None);
    let lines = json_lines(&out.local.jsonl);
    for l in &lines {
        assert_eq!(l["v"], 1);
        assert!(l["type"].is_string());
    }
    let first = &lines[0];
    assert_eq!(first["type"], "run_start");
    assert_eq!(first["run_id"], "run-1");
    assert_eq!(first["setting_id"], "set-1");
    assert_eq!(first["setting_name"], "myapp");
    assert_eq!(first["mode"], "overwrite");
    assert_eq!(first["trigger"], "schedule");
    assert_eq!(first["host"], "My PC");
    assert_eq!(first["target_folder"], "C:/src/myapp");
    assert_eq!(first["destination"], "D:/backup/myapp");
    assert_eq!(first["started_at"], "2026-11-26T08:30:00+09:00");
    assert_eq!(first["app_version"], "0.1.0");

    let files: Vec<&Value> = lines.iter().filter(|l| l["type"] == "file").collect();
    // 2 plan items + 4 attempted actions (NotRun has no line)
    assert_eq!(files.len(), 6);
    let by_path = |p: &str| files.iter().find(|l| l["path"] == p).unwrap();
    let skip = by_path("node_modules/");
    assert_eq!(skip["op"], "skip");
    assert_eq!(skip["reason"], "custom_pattern");
    assert_eq!(skip["detail"], "node_modules/");
    assert_eq!(skip["level"], "skip");
    let bad = by_path("bad\nname");
    assert_eq!(bad["op"], "error");
    assert_eq!(bad["error"], "escapes the folder");
    let add = by_path(".env");
    assert_eq!(add["op"], "add");
    assert_eq!(add["size"], 1229);
    assert_eq!(add["stored_name"], ".env");
    assert_eq!(add["reason"], "new");
    assert_eq!(by_path("config/local.json")["op"], "update");
    assert_eq!(by_path("config/local.json")["reason"], "changed");
    let failed = by_path("data/big.db");
    assert_eq!(failed["op"], "error");
    assert_eq!(failed["reason"], "write");
    assert_eq!(failed["intended"], "add");
    assert!(failed["error"].as_str().unwrap().contains("access denied"));
    let locked = by_path("locked.txt");
    assert_eq!(locked["op"], "error");
    assert_eq!(locked["reason"], "source_locked");
    assert!(files.iter().all(|l| l["path"] != "never.txt"));

    let warn = lines.iter().find(|l| l["type"] == "warning").unwrap();
    assert_eq!(warn["code"], "checkpoint_failed");
    assert_eq!(warn["detail"], "disk busy");

    let end = lines.last().unwrap();
    assert_eq!(end["type"], "run_end");
    assert_eq!(end["status"], "partial_failure");
    assert_eq!(end["counts"]["added"], 1);
    assert_eq!(end["counts"]["errors"], 3);
    assert_eq!(end["counts"]["not_run"], 1);
    assert_eq!(end["bytes_written"], 4711);
    assert_eq!(end["duration_ms"], 12_000);
    assert_eq!(end["cancelled"], false);
    assert_eq!(end["ended_at"], "2026-11-26T08:30:12+09:00");
    assert!(end.get("fatal").is_none());

    // destination copy is identical
    let dest = out.dest.unwrap();
    assert_eq!(
        fs::read_to_string(&dest.jsonl).unwrap(),
        fs::read_to_string(&out.local.jsonl).unwrap()
    );
    assert_eq!(
        fs::read_to_string(&dest.text).unwrap(),
        fs::read_to_string(&out.local.text).unwrap()
    );
    println!("{}", fs::read_to_string(&out.local.jsonl).unwrap());
}

#[test]
fn text_log_en_and_ja() {
    let d = dirs();
    let out = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    let en = fs::read_to_string(&out.local.text).unwrap();
    println!("{en}");
    assert!(en.starts_with(
        "2026-11-26 08:30:00  Start  setting=myapp  mode=Overwrite only  trigger=Scheduled\n"
    ));
    assert!(en.contains("  [Added] .env  (1.2 KB)\n"));
    assert!(en.contains("  [Updated] config/local.json  (3.4 KB)\n"));
    assert!(en.contains("  [Skipped] node_modules/  (excluded by pattern: node_modules/)\n"));
    assert!(en.contains("  [Error] data/big.db  writing the destination failed: access denied\n"));
    assert!(en.contains("  [Error] bad\\nname  escapes the folder\n"));
    assert!(en.contains("  [Warning] Saving the manifest during the run failed  disk busy\n"));
    assert!(en.contains(
        "2026-11-26 08:30:12  End  Partial failure  Added 1 Updated 1 Deleted 0 Errors 3  Total 4.6 KB"
    ));

    let d2 = dirs();
    let out = write_run(&meta(Language::Ja), &targets(&d2), &plan(), &report()).unwrap();
    let ja = fs::read_to_string(&out.local.text).unwrap();
    println!("{ja}");
    assert!(
        ja.starts_with("2026-11-26 08:30:00  開始  設定=myapp  モード=上書きのみ  きっかけ=定期\n")
    );
    assert!(ja.contains("  [追加] .env  (1.2 KB)\n"));
    assert!(ja.contains("  [スキップ] node_modules/  (除外設定: node_modules/)\n"));
    assert!(ja.contains("  [エラー] bad\\nname  escapes the folder\n"));
    assert!(ja.contains("終了  一部失敗  追加 1 更新 1 削除 0 エラー 3  合計 4.6 KB"));
    // paths and error details are not translated
    assert!(ja.contains("access denied"));
}

#[test]
fn human_sizes() {
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(1023), "1023 B");
    assert_eq!(human_size(1024), "1.0 KB");
    assert_eq!(human_size(1536), "1.5 KB");
    assert_eq!(human_size(5 * 1024 * 1024 + 512 * 1024), "5.5 MB");
    assert_eq!(human_size(3 << 30), "3.0 GB");
}

fn add_line(i: usize) -> FileLine {
    FileLine {
        op: FileOp::Add,
        path: format!("f{i}.txt"),
        stored_name: format!("f{i}.txt"),
        size: 1,
        reason: None,
        detail: None,
        error: None,
        intended: None,
        level: None,
        encrypted: false,
        is_secret: false,
        notes: vec![],
    }
}

#[test]
fn streaming_writer_flushes_and_survives_a_crash() {
    let d = dirs();
    let m = meta(Language::En);
    let mut lg = RunLogger::begin(&m, &targets(&d)).unwrap();
    let paths = lg.local_paths();
    // run_start is on disk right after begin
    assert!(read_summary(&paths.jsonl).unwrap().is_some());
    for i in 0..120 {
        lg.log_file(add_line(i));
    }
    // most lines are on disk before any finish
    let on_disk = fs::read_to_string(&paths.jsonl).unwrap().lines().count();
    assert!(on_disk >= 100, "{on_disk}");
    // crash: no finish, no drop
    std::mem::forget(lg);
    // cut the last line in the middle
    let bytes = fs::read(&paths.jsonl).unwrap();
    fs::write(&paths.jsonl, &bytes[..bytes.len() - 7]).unwrap();
    let log = read_lines(&paths.jsonl).unwrap();
    assert_eq!(log.skipped_lines, 1);
    assert!(matches!(log.lines[0], LogBody::RunStart(_)));
    assert!(log.lines.len() >= 99);
    let s = read_summary(&paths.jsonl).unwrap().unwrap();
    assert_eq!(s.start.setting_name, "myapp");
    assert!(s.end.is_none());
    // no half-written destination log is left under its final name
    let finals: Vec<_> = fs::read_dir(dest_log_dir(&d.meta))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(finals.is_empty());
}

#[test]
fn drop_without_finish_removes_destination_temp_files() {
    let d = dirs();
    let lg = RunLogger::begin(&meta(Language::En), &targets(&d)).unwrap();
    drop(lg);
    assert_eq!(fs::read_dir(dest_log_dir(&d.meta)).unwrap().count(), 0);
}

#[test]
fn truncated_summary_and_garbage_are_tolerated() {
    let t = tempdir().unwrap();
    let p = t.path().join("x.jsonl");
    fs::write(&p, "{\"v\":1,\"type\":\"run_st").unwrap();
    assert!(read_summary(&p).unwrap().is_none());
    fs::write(
        &p,
        "not json\n\n{\"v\":2,\"type\":\"file\"}\n{\"v\":1,\"type\":\"nope\"}\n",
    )
    .unwrap();
    let r = read_lines(&p).unwrap();
    assert!(r.lines.is_empty());
    assert_eq!(r.skipped_lines, 3);
}

#[test]
fn unwritable_destination_keeps_local_log_complete_with_warning() {
    // 1) logs folder under a missing management folder: nothing is created
    let d = dirs();
    let mut t = targets(&d);
    t.dest_dir = Some(d.meta.join("missing").join("logs"));
    let out = write_run(&meta(Language::En), &t, &plan(), &report()).unwrap();
    assert!(out.dest.is_none());
    assert!(out.dest_error.is_some());
    assert!(!d.meta.join("missing").exists());
    let lines = json_lines(&out.local.jsonl);
    assert_eq!(lines[0]["type"], "run_start");
    assert_eq!(lines[1]["type"], "warning");
    assert_eq!(lines[1]["code"], "dest_log_not_written");
    assert_eq!(lines.last().unwrap()["type"], "run_end");
    assert_eq!(lines.iter().filter(|l| l["type"] == "file").count(), 6);
    assert!(
        fs::read_to_string(&out.local.text)
            .unwrap()
            .contains("[Warning] The destination log could not be written")
    );

    // 2) the logs location is a file
    let d = dirs();
    let logs = dest_log_dir(&d.meta);
    fs::write(&logs, "x").unwrap();
    let out = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    assert!(out.dest.is_none());
    assert!(out.dest_error.is_some());
    assert_eq!(
        json_lines(&out.local.jsonl)[1]["code"],
        "dest_log_not_written"
    );
    assert_eq!(fs::read_to_string(&logs).unwrap(), "x");
}

#[test]
fn skipped_run_is_logged_locally_only() {
    let d = dirs();
    let out = write_skipped(
        &meta(Language::En),
        &d.local,
        SkipKind::DestinationUnreachable,
        Some("D:/backup not found".into()),
        at(2026, 11, 26, 8, 30, 1, 9),
    )
    .unwrap();
    assert!(out.dest.is_none());
    let lines = json_lines(&out.local.jsonl);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["type"], "run_start");
    assert_eq!(lines[1]["type"], "run_end");
    assert_eq!(lines[1]["status"], "skipped");
    assert_eq!(lines[1]["reason"], "destination_unreachable");
    assert_eq!(lines[1]["detail"], "D:/backup not found");
    let txt = fs::read_to_string(&out.local.text).unwrap();
    assert!(txt.contains("End  Skipped  (destination not reachable)  D:/backup not found"));
    assert!(!d.meta.join("logs").exists());
    let s = read_summary(&out.local.jsonl).unwrap().unwrap();
    assert_eq!(s.end.unwrap().status, LogStatus::Skipped);
}

#[test]
fn file_names_and_pc_name_sanitizing() {
    assert_eq!(sanitize_pc_name("My PC"), "My_PC");
    assert_eq!(sanitize_pc_name("a/b\\c:d*e?"), "a_b_c_d_e_");
    assert_eq!(sanitize_pc_name("my_pc"), "my_pc");
    assert_eq!(sanitize_pc_name("開発機"), "開発機");
    assert_eq!(sanitize_pc_name("..."), "pc");
    assert_eq!(sanitize_pc_name(""), "pc");
    assert_eq!(sanitize_pc_name("pc. "), "pc._");
    assert_eq!(sanitize_pc_name("pc."), "pc");
    assert_eq!(sanitize_pc_name(&"x".repeat(200)).len(), 64);

    let d = dirs();
    let out = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    assert_eq!(
        out.local.jsonl.file_name().unwrap(),
        "2026-11-26_083000.jsonl"
    );
    assert_eq!(out.local.text.file_name().unwrap(), "2026-11-26_083000.log");
    let dest = out.dest.unwrap();
    assert_eq!(
        dest.jsonl.file_name().unwrap(),
        "2026-11-26_083000_My_PC.jsonl"
    );
    assert_eq!(
        dest.text.file_name().unwrap(),
        "2026-11-26_083000_My_PC.log"
    );
    assert_eq!(dest.jsonl.parent().unwrap(), d.meta.join("logs"));
    // the setting id is a safe path component
    assert_eq!(
        local_log_dir(Path::new("cfg"), "../x").file_name().unwrap(),
        "_x"
    );
    // nothing but logs/ was created in the management folder
    let names: Vec<_> = fs::read_dir(&d.meta)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec!["logs"]);

    // a second run in the same second takes the next second
    let out2 = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    assert_eq!(
        out2.local.jsonl.file_name().unwrap(),
        "2026-11-26_083001.jsonl"
    );
    assert_eq!(
        out2.dest.unwrap().jsonl.file_name().unwrap(),
        "2026-11-26_083001_My_PC.jsonl"
    );
}

#[test]
fn prune_local_only_our_pattern() {
    let t = tempdir().unwrap();
    let dir = t.path();
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    for n in [
        "2026-08-01_000000.jsonl",
        "2026-08-01_000000.log",
        "2026-08-30_120000.jsonl", // exactly 90 days: kept
        "2026-08-29_235959.jsonl", // just over 90 days: removed
        "2026-11-27_010101.jsonl",
        "notes.jsonl",
        "2026-08-01_000000_PC.jsonl", // destination pattern, not local
        "2026-13-01_000000.jsonl",
        "2026-08-01_000000.txt",
        "2026-08-01_000000.jsonl.bak",
    ] {
        fs::write(dir.join(n), "x").unwrap();
    }
    fs::create_dir(dir.join("2026-01-01_000000.jsonl.d")).unwrap();
    let r = prune_local_logs(dir, now, 90).unwrap();
    let mut removed: Vec<String> = r
        .removed
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    removed.sort();
    assert_eq!(
        removed,
        vec![
            "2026-08-01_000000.jsonl",
            "2026-08-01_000000.log",
            "2026-08-29_235959.jsonl"
        ]
    );
    assert!(dir.join("2026-08-30_120000.jsonl").exists());
    assert!(dir.join("notes.jsonl").exists());
    assert!(dir.join("2026-08-01_000000_PC.jsonl").exists());
    assert!(dir.join("2026-13-01_000000.jsonl").exists());
    assert!(dir.join("2026-08-01_000000.txt").exists());
    // 0 days: nothing is deleted
    assert!(prune_local_logs(dir, now, 0).unwrap().removed.is_empty());
    // missing dir is fine
    assert!(
        prune_local_logs(&dir.join("nope"), now, 90)
            .unwrap()
            .removed
            .is_empty()
    );
}

#[test]
fn prune_dest_only_this_pcs_files() {
    let t = tempdir().unwrap();
    let dir = t.path();
    let now = at(2026, 11, 28, 12, 0, 0, 9);
    let hex = "0123456789abcdef0123456789abcdef";
    let ours_tmp = format!(".2026-01-01_000000_My_PC.jsonl.{hex}.gbtmp");
    let other_tmp = format!(".2026-01-01_000000_Other.jsonl.{hex}.gbtmp");
    for n in [
        "2026-01-01_000000_My_PC.jsonl",
        "2026-01-01_000000_My_PC.log",
        "2026-01-01_000000_Other.jsonl",
        "2026-01-01_000000_Old_My_PC.jsonl", // other PC whose name ends with ours
        "2026-01-01_000000_My_PC2.jsonl",
        "2026-01-01_000000.jsonl", // no PC suffix: not ours
        "2026-11-27_000000_My_PC.jsonl",
        ours_tmp.as_str(),
        other_tmp.as_str(),
    ] {
        fs::write(dir.join(n), "x").unwrap();
    }
    let r = prune_dest_logs(dir, "My PC", now, 90).unwrap();
    assert_eq!(r.removed.len(), 3);
    for kept in [
        "2026-01-01_000000_Other.jsonl",
        "2026-01-01_000000_Old_My_PC.jsonl",
        "2026-01-01_000000_My_PC2.jsonl",
        "2026-01-01_000000.jsonl",
        "2026-11-27_000000_My_PC.jsonl",
        other_tmp.as_str(),
    ] {
        assert!(dir.join(kept).exists(), "{kept}");
    }
}

#[test]
fn status_semantics() {
    assert!(LogStatus::Success.counts_as_success());
    assert!(LogStatus::PartialFailure.counts_as_success());
    assert!(!LogStatus::Failed.counts_as_success());
    assert!(!LogStatus::Cancelled.counts_as_success());
    assert!(!LogStatus::Skipped.counts_as_success());
}

#[test]
fn control_characters_cannot_forge_text_lines() {
    let d = dirs();
    let mut p = plan();
    p.items.clear();
    p.actions.clear();
    let mut r = report();
    r.actions = vec![areport(
        0,
        OpKind::Add,
        "a\n2026-01-01 00:00:00  Fake",
        1,
        Outcome::Done,
    )];
    let out = write_run(&meta(Language::En), &targets(&d), &p, &r).unwrap();
    let txt = fs::read_to_string(&out.local.text).unwrap();
    assert!(txt.contains("a\\n2026-01-01 00:00:00  Fake"));
    assert!(txt.lines().all(|l| !l.starts_with("2026-01-01")));
}

#[test]
fn secret_looking_files_are_flagged_and_counted() {
    let d = dirs();
    let mut p = plan();
    // `.env` (added) and `data/big.db` (failed) look like secrets; a plan
    // item of `.env` (the same path) is counted once.
    p.actions[0].is_secret = true;
    p.actions[2].is_secret = true;
    p.items.push(PlanItem {
        path: ".env".into(),
        level: ItemLevel::Warn,
        issue: Issue::WindowsInvalidName {
            segment: ".env".into(),
            problem: crate::planner::WindowsNameProblem::TrailingDotOrSpace,
        },
        is_secret: true,
    });
    let out = write_run(&meta(Language::En), &targets(&d), &p, &report()).unwrap();
    let lines = json_lines(&out.local.jsonl);
    let secret: Vec<&str> = lines
        .iter()
        .filter(|l| l["type"] == "file" && l["is_secret"] == true)
        .map(|l| l["path"].as_str().unwrap())
        .collect();
    assert_eq!(secret, [".env", ".env", "data/big.db"]);
    // Other lines leave the field out.
    let plain = lines
        .iter()
        .find(|l| l["path"] == "config/local.json")
        .unwrap();
    assert!(plain.get("is_secret").is_none());
    let end = lines.last().unwrap();
    assert_eq!(end["secret_files"], 2);
    let s = read_summary(&out.local.jsonl).unwrap().unwrap();
    assert_eq!(s.end.unwrap().secret_files, Some(2));

    // A run without secrets records a known zero.
    let d = dirs();
    let out = write_run(&meta(Language::En), &targets(&d), &plan(), &report()).unwrap();
    let s = read_summary(&out.local.jsonl).unwrap().unwrap();
    assert_eq!(s.end.unwrap().secret_files, Some(0));
}

#[test]
fn old_logs_without_secret_count_read_as_unknown() {
    let t = tempdir().unwrap();
    let p = t.path().join("x.jsonl");
    let start = r#"{"v":1,"type":"run_start","run_id":"r","setting_id":"s","setting_name":"n","mode":"sync","trigger":"manual","host":"h","target_folder":"a","destination":"b","started_at":"2026-11-26T08:30:00+09:00","app_version":"0.1.0"}"#;
    let file = r#"{"v":1,"type":"file","op":"add","path":".env","size":3}"#;
    let end = r#"{"v":1,"type":"run_end","status":"success","bytes_written":3,"duration_ms":1,"ended_at":"2026-11-26T08:30:01+09:00"}"#;
    fs::write(&p, format!("{start}\n{file}\n{end}\n")).unwrap();
    let s = read_summary(&p).unwrap().unwrap();
    assert_eq!(s.end.unwrap().secret_files, None);
    let r = read_lines(&p).unwrap();
    assert!(matches!(&r.lines[1], LogBody::File(f) if !f.is_secret));
}
