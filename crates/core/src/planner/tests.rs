//! Planner tests. Temp folders and dummy data only.
//!
//! Deletion safety (CLAUDE.md: top priority) comes first.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::manifest::rebuild_from_dest;
use crate::scanner::{
    self, GlobalExcludes, IgnoreCase, PresetToggles, RepoScan, ScanOptions, ScanSummary,
    ScanWarning, SkippedEntry,
};

const T0: i64 = 1_700_000_000_000_000_000;
const SEC: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;

const ALL_TRIGGERS: [Trigger; 4] = [
    Trigger::Manual,
    Trigger::Schedule,
    Trigger::Startup,
    Trigger::Watch,
];

fn started() -> OffsetDateTime {
    time::PrimitiveDateTime::new(
        time::Date::from_calendar_date(2026, time::Month::November, 26).unwrap(),
        time::Time::from_hms(8, 30, 0).unwrap(),
    )
    .assume_utc()
}

fn set_mtime(path: &Path, ns: i64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_nanos(ns as u64))
        .unwrap();
}

fn write(path: &Path, content: &str, mtime: i64) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    set_mtime(path, mtime);
}

fn join(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for s in rel.split('/') {
        p.push(s);
    }
    p
}

struct Fx {
    src: TempDir,
    dest: TempDir,
}

impl Fx {
    /// A source repo root that is not empty (`.git` + `.gitignore`) and an
    /// empty destination project folder.
    fn new() -> Self {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join(".git")).unwrap();
        fs::write(src.path().join(".gitignore"), "*\n").unwrap();
        Self {
            src,
            dest: tempfile::tempdir().unwrap(),
        }
    }

    /// A real source file and its scan entry.
    fn src(&self, rel: &str, content: &str, mtime: i64) -> ScanEntry {
        let p = join(self.src.path(), rel);
        write(&p, content, mtime);
        ScanEntry {
            path: rel.into(),
            source_path: p,
            kind: EntryKind::File,
            size: content.len() as u64,
            mtime_ns: mtime,
            is_secret: false,
        }
    }

    fn secret(&self, rel: &str, content: &str, mtime: i64) -> ScanEntry {
        ScanEntry {
            is_secret: true,
            ..self.src(rel, content, mtime)
        }
    }

    /// A scan entry whose source file does not exist (never read in
    /// mtime+size mode).
    fn fake(&self, rel: &str, size: u64, mtime: i64) -> ScanEntry {
        ScanEntry {
            path: rel.into(),
            source_path: self.src.path().join("does-not-exist").join(rel),
            kind: EntryKind::File,
            size,
            mtime_ns: mtime,
            is_secret: false,
        }
    }

    fn dest_file(&self, stored: &str, content: &str, mtime: i64) {
        write(&join(self.dest.path(), stored), content, mtime);
    }

    fn scan(&self, entries: Vec<ScanEntry>) -> ScanResult {
        scan_at(self.src.path(), entries)
    }

    fn info(&self, case_sensitive: bool) -> DestInfo<'_> {
        DestInfo {
            project_dir: self.dest.path(),
            case_sensitive,
            free_space: Some(u64::MAX),
        }
    }

    fn plan(&self, scan: &ScanResult, m: Option<&Manifest>, o: &PlanOptions) -> Plan {
        plan(scan, m, &self.info(true), o, &run(Trigger::Manual))
    }

    fn plan_t(&self, scan: &ScanResult, m: Option<&Manifest>, o: &PlanOptions, t: Trigger) -> Plan {
        plan(scan, m, &self.info(true), o, &run(t))
    }
}

fn scan_at(root: &Path, mut entries: Vec<ScanEntry>) -> ScanResult {
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let repo = root_repo(root, &entries);
    ScanResult {
        root: root.to_path_buf(),
        entries,
        skipped: Vec::new(),
        nested_repos: Vec::new(),
        warnings: Vec::new(),
        gitignore_count: 1,
        gitignore_found: true,
        global_excludes_file: None,
        ignore_case: false,
        summary: ScanSummary::default(),
        repos: vec![repo],
    }
}

/// The target folder itself as the only repository (the 1.0 layout).
fn root_repo(root: &Path, entries: &[ScanEntry]) -> RepoScan {
    repo_at("", root, entries)
}

/// A healthy repository at `path` owning the entries below it.
fn repo_at(path: &str, root: &Path, entries: &[ScanEntry]) -> RepoScan {
    let mine = || {
        entries.iter().filter(move |e| {
            e.kind == EntryKind::File
                && (path.is_empty() || e.path.starts_with(&format!("{path}/")))
        })
    };
    RepoScan {
        path: path.into(),
        source_path: root.join(path),
        git_file: false,
        ignored: false,
        file_count: mine().count() as u64,
        empty_dir_count: 0,
        total_size: mine().map(|e| e.size).sum(),
        secret_count: 0,
        skipped_count: 0,
        gitignore_found: true,
        warning_count: 0,
        error: None,
    }
}

fn run(trigger: Trigger) -> RunContext {
    RunContext {
        trigger,
        run_id: "run-2".into(),
        started_at: started(),
    }
}

fn rec(path: &str, size: u64, mtime: i64) -> ManifestEntry {
    ManifestEntry {
        path: path.into(),
        size,
        mtime_ns: mtime,
        hash: None,
        stored_name: path.into(),
        encrypted: false,
        first_backup: "run-1".into(),
        last_backup: "run-1".into(),
        dest_size: None,
        dest_mtime_ns: None,
    }
}

fn manifest(entries: Vec<ManifestEntry>) -> Manifest {
    let mut m = Manifest::new(Uuid::new_v4());
    for e in entries {
        m.insert(e).unwrap();
    }
    m
}

fn sync() -> PlanOptions {
    PlanOptions {
        mode: Mode::Sync,
        ..Default::default()
    }
}

fn overwrite() -> PlanOptions {
    PlanOptions {
        mode: Mode::Overwrite,
        ..Default::default()
    }
}

fn deletions(p: &Plan) -> usize {
    p.deletions().count()
}

fn action<'a>(p: &'a Plan, path: &str) -> Option<&'a Action> {
    p.actions.iter().find(|a| a.path == path)
}

fn item<'a>(p: &'a Plan, path: &str) -> Option<&'a PlanItem> {
    p.items.iter().find(|i| i.path == path)
}

/// `total` backed-up files `f000`.. (each also at the destination), of which
/// the first `present` are still in the scan, unchanged.
fn scenario(fx: &Fx, total: usize, present: usize) -> (ScanResult, Manifest) {
    let mut recs = Vec::new();
    let mut entries = Vec::new();
    for i in 0..total {
        let name = format!("f{i:03}");
        fx.dest_file(&name, "x", T0);
        recs.push(rec(&name, 1, T0));
        if i < present {
            entries.push(fx.fake(&name, 1, T0));
        }
    }
    (fx.scan(entries), manifest(recs))
}

fn assert_versions(op: &Op, want: &[(&str, &str)]) {
    let Op::Update {
        keep_version,
        versions,
    } = op
    else {
        panic!("{op:?}")
    };
    assert_eq!(*keep_version, !want.is_empty());
    let got: Vec<(&str, &str)> = versions
        .iter()
        .map(|v| (v.stored_name.as_str(), v.version_path.as_str()))
        .collect();
    assert_eq!(got, want);
}

fn assert_no_deletions(p: &Plan) {
    assert_eq!(deletions(p), 0, "unexpected deletions: {:?}", p.actions);
    assert_eq!(p.counts.delete + p.counts.forget, 0);
    assert_eq!(p.deletion.count, 0);
    assert!(!p.deletion.exceeds_threshold);
}

// ================================================================ deletion safety

#[test]
fn baseline_sync_moves_removed_file_to_deleted() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 20, 19);
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(p.deletion.holds.is_empty());
    assert_eq!(deletions(&p), 1);
    let a = action(&p, "f019").unwrap();
    assert_eq!(
        a.op,
        Op::MoveToDeleted {
            deleted_path: "deleted/2026-11-26_083000/f019".into()
        }
    );
    assert_eq!(a.reason, ActionReason::NoLongerBackedUp);
    assert_eq!(p.verdict, Verdict::Proceed);
    assert_eq!(p.counts.delete, 1);
    assert_eq!(p.counts.unchanged, 19);
}

#[test]
fn no_deletion_when_source_root_missing() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 20, 10);
    scan.root = fx.src.path().join("gone");
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_no_deletions(&p);
        assert!(p.deletion.holds.contains(&DeletionHold::SourceMissing));
        assert_eq!(p.verdict, Verdict::Proceed);
    }
}

#[test]
fn no_deletion_when_source_root_is_a_file() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 20, 10);
    let f = fx.src.path().join("plainfile");
    fs::write(&f, "x").unwrap();
    scan.root = f;
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert!(p.deletion.holds.contains(&DeletionHold::SourceMissing));
}

#[test]
fn no_deletion_when_source_root_empty() {
    let fx = Fx::new();
    let empty = tempfile::tempdir().unwrap();
    fs::create_dir(empty.path().join(".git")).unwrap();
    let (scan, m) = scenario(&fx, 20, 10);
    let scan = ScanResult {
        root: empty.path().to_path_buf(),
        ..scan
    };
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert!(p.deletion.holds.contains(&DeletionHold::SourceEmpty));

    // Completely empty (not even .git).
    let bare = tempfile::tempdir().unwrap();
    let scan = ScanResult {
        root: bare.path().to_path_buf(),
        ..scan
    };
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert!(p.deletion.holds.contains(&DeletionHold::SourceEmpty));
}

#[test]
fn no_deletion_when_zero_ignored_files() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 20, 0);
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_no_deletions(&p);
        assert!(p.deletion.holds.contains(&DeletionHold::NoIgnoredFiles));
        assert_eq!(p.verdict, Verdict::Proceed);
    }
    // Only empty folders still counts as zero ignored files.
    let mut scan = scan;
    fs::create_dir(fx.src.path().join("emptydir")).unwrap();
    scan.entries.push(ScanEntry {
        path: "emptydir".into(),
        source_path: fx.src.path().join("emptydir"),
        kind: EntryKind::EmptyDir,
        size: 0,
        mtime_ns: T0,
        is_secret: false,
    });
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert!(p.deletion.holds.contains(&DeletionHold::NoIgnoredFiles));
}

#[test]
fn no_deletion_when_no_gitignore() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 20, 10);
    scan.gitignore_found = false;
    scan.gitignore_count = 0;
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_no_deletions(&p);
        assert_eq!(p.deletion.holds, vec![DeletionHold::NoGitignore]);
    }
}

#[test]
fn no_deletion_when_manifest_rebuilt() {
    let fx = Fx::new();
    let (scan, _) = scenario(&fx, 20, 5);
    let rebuilt = rebuild_from_dest(fx.dest.path(), Uuid::new_v4(), "run-r")
        .unwrap()
        .manifest;
    assert!(rebuilt.is_rebuilt());
    assert_eq!(rebuilt.len(), 20);
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&rebuilt), &sync(), t);
        assert_no_deletions(&p);
        assert_eq!(p.deletion.holds, vec![DeletionHold::ManifestRebuilt]);
        assert_eq!(p.verdict, Verdict::Proceed);
    }
}

#[test]
fn no_deletion_when_manifest_absent() {
    let fx = Fx::new();
    let (scan, _) = scenario(&fx, 20, 5);
    let p = fx.plan(&scan, None, &sync());
    assert_no_deletions(&p);
    assert_eq!(p.deletion.holds, vec![DeletionHold::ManifestAbsent]);
    assert!(p.first_run);
    // Files already at the destination are not overwritten blindly.
    assert!(p.actions.iter().all(|a| matches!(
        &a.op,
        Op::Update {
            keep_version: true,
            ..
        }
    )));
}

#[test]
fn overwrite_mode_never_deletes() {
    let fx = Fx::new();
    for present in [0, 1, 10, 19] {
        let (scan, m) = scenario(&fx, 20, present);
        for t in ALL_TRIGGERS {
            let p = fx.plan_t(&scan, Some(&m), &overwrite(), t);
            assert_no_deletions(&p);
            assert!(p.deletion.holds.is_empty());
            assert_eq!(p.verdict, Verdict::Proceed);
        }
    }
}

#[test]
fn no_deletion_when_scan_had_warnings() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 20, 19);
    scan.warnings.push(ScanWarning {
        path: Some("sub/.gitignore".into()),
        message: "permission denied".into(),
    });
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert_eq!(
        p.deletion.holds,
        vec![DeletionHold::ScanWarnings { count: 1 }]
    );
}

#[test]
fn unreadable_folder_protects_its_records() {
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 20, 20);
    for name in ["locked/a", "locked/b/c", "lockedfile"] {
        fx.dest_file(name, "x", T0);
        m.insert(rec(name, 1, T0)).unwrap();
    }
    fx.dest_file("lockedother", "x", T0);
    m.insert(rec("lockedother", 1, T0)).unwrap();
    for (path, is_dir) in [("locked", true), ("lockedfile", false)] {
        scan.skipped.push(SkippedEntry {
            path: path.into(),
            is_dir,
            reason: SkipReason::Unreadable {
                message: "access denied".into(),
            },
        });
    }
    let p = fx.plan(&scan, Some(&m), &sync());
    // Only the unrelated "lockedother" is deleted ("locked" is not its prefix).
    let del: Vec<&str> = p.deletions().map(|a| a.path.as_str()).collect();
    assert_eq!(del, ["lockedother"]);
    assert_eq!(
        p.deletion.protected,
        ["locked/a", "locked/b/c", "lockedfile"]
    );
    // Scanner skips are reported.
    assert!(matches!(
        item(&p, "locked").unwrap().issue,
        Issue::Scanner { is_dir: true, .. }
    ));
}

#[test]
fn every_hold_suppresses_deletions_for_every_trigger() {
    // Exhaustive: each hold alone, all triggers, always zero deletions even
    // when (almost) every file disappeared.
    type Setup = fn(&Fx, &mut ScanResult) -> Option<Manifest>;
    let fx = Fx::new();
    let (_, base_m) = scenario(&fx, 30, 0);
    let cases: Vec<(&str, Setup)> = vec![
        ("missing root", |fx, s| {
            s.root = fx.src.path().join("nope");
            None
        }),
        ("no gitignore", |_, s| {
            s.gitignore_found = false;
            None
        }),
        ("warnings", |_, s| {
            s.warnings.push(ScanWarning {
                path: None,
                message: "w".into(),
            });
            None
        }),
        ("rebuilt", |fx, _| {
            Some(
                rebuild_from_dest(fx.dest.path(), Uuid::new_v4(), "r")
                    .unwrap()
                    .manifest,
            )
        }),
    ];
    for (name, setup) in cases {
        for keep in [0usize, 1, 29] {
            let entries = (0..keep)
                .map(|i| fx.fake(&format!("f{i:03}"), 1, T0))
                .collect();
            let mut s = fx.scan(entries);
            let m = setup(&fx, &mut s).unwrap_or_else(|| base_m.clone());
            for t in ALL_TRIGGERS {
                for mode in [Mode::Sync, Mode::Overwrite] {
                    let o = PlanOptions {
                        mode,
                        ..Default::default()
                    };
                    let p = fx.plan_t(&s, Some(&m), &o, t);
                    assert_no_deletions(&p);
                    assert_eq!(p.verdict, Verdict::Proceed, "{name}");
                    if mode == Mode::Sync {
                        assert!(!p.deletion.holds.is_empty(), "{name}");
                    }
                }
            }
        }
    }
}

#[test]
fn threshold_exactly_30_percent_proceeds() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 100, 70);
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_eq!(deletions(&p), 30);
        assert!(!p.deletion.exceeds_threshold);
        assert_eq!(p.verdict, Verdict::Proceed);
    }
}

#[test]
fn threshold_just_above_30_percent_stops() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 100, 69);
    let reason = SafetyReason::TooManyDeletions {
        deletions: 31,
        manifest_count: 100,
        threshold_percent: 30,
        min_count: 10,
    };
    let p = fx.plan_t(&scan, Some(&m), &sync(), Trigger::Manual);
    assert!(p.deletion.exceeds_threshold);
    assert_eq!(
        p.verdict,
        Verdict::NeedsConfirmation {
            reason: reason.clone()
        }
    );
    // The preview still lists what would be moved.
    assert_eq!(deletions(&p), 31);
    for t in [Trigger::Schedule, Trigger::Startup, Trigger::Watch] {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_eq!(
            p.verdict,
            Verdict::Abort {
                reason: reason.clone()
            },
            "{t:?}"
        );
    }
}

#[test]
fn min_count_boundary() {
    let fx = Fx::new();
    // 9 of 20 = 45% but below the minimum of 10.
    let (scan, m) = scenario(&fx, 20, 11);
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(deletions(&p), 9);
    assert_eq!(p.verdict, Verdict::Proceed);
    // 10 of 20 = 50% and at the minimum.
    let (scan, m) = scenario(&fx, 20, 10);
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(deletions(&p), 10);
    assert!(matches!(p.verdict, Verdict::NeedsConfirmation { .. }));
    let p = fx.plan_t(&scan, Some(&m), &sync(), Trigger::Schedule);
    assert!(matches!(p.verdict, Verdict::Abort { .. }));
}

#[test]
fn threshold_and_min_count_are_configurable() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 10, 5);
    let o = PlanOptions {
        delete_threshold_percent: 50,
        delete_min_count: 2,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    assert_eq!(p.verdict, Verdict::Proceed); // exactly 50%
    let (scan, m) = scenario(&fx, 10, 4);
    let p = fx.plan(&scan, Some(&m), &o);
    assert!(matches!(p.verdict, Verdict::NeedsConfirmation { .. }));
}

#[test]
fn writes_come_before_deletions() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 20, 18);
    scan.entries.insert(0, fx.fake("a-new", 3, T0));
    scan.entries.push(fx.fake("z-new", 3, T0));
    let p = fx.plan(&scan, Some(&m), &sync());
    let kinds: Vec<bool> = p
        .actions
        .iter()
        .map(|a| matches!(a.op, Op::MoveToDeleted { .. } | Op::ForgetRecord))
        .collect();
    assert_eq!(kinds, [false, false, true, true]);
    assert_eq!(p.actions[0].path, "a-new");
    assert_eq!(p.actions[1].path, "z-new");
}

#[test]
fn missing_dest_copy_of_removed_file_is_forgotten() {
    let fx = Fx::new();
    let (scan, mut m) = scenario(&fx, 20, 20);
    m.insert(rec("gone-everywhere", 1, T0)).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(action(&p, "gone-everywhere").unwrap().op, Op::ForgetRecord);
    assert_eq!(p.counts.forget, 1);
    assert_eq!(p.deletion.count, 1);
}

#[test]
fn encrypted_deletion_moves_the_age_file() {
    let fx = Fx::new();
    let (scan, mut m) = scenario(&fx, 20, 20);
    fx.dest_file(".env.age", "cipher", T0);
    m.insert(ManifestEntry {
        stored_name: ".env.age".into(),
        encrypted: true,
        ..rec(".env", 5, T0)
    })
    .unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(
        action(&p, ".env").unwrap().op,
        Op::MoveToDeleted {
            deleted_path: "deleted/2026-11-26_083000/.env.age".into()
        }
    );
}

fn hermetic() -> ScanOptions {
    ScanOptions {
        global_excludes: GlobalExcludes::Disabled,
        ignore_case: IgnoreCase::Sensitive,
        presets: PresetToggles::all(false),
        ..Default::default()
    }
}

/// What the copier would do, for plain files only.
fn apply(fx: &Fx, p: &Plan, m: &mut Manifest) {
    for a in &p.actions {
        match &a.op {
            Op::Add | Op::Update { .. } => {
                assert!(!a.encrypted);
                for s in &a.supersedes {
                    m.remove(s);
                }
                let to = join(fx.dest.path(), &a.stored_name);
                fs::create_dir_all(to.parent().unwrap()).unwrap();
                fs::copy(a.source_path.as_ref().unwrap(), &to).unwrap();
                set_mtime(&to, a.mtime_ns);
                m.insert(ManifestEntry {
                    path: a.path.clone(),
                    size: a.size,
                    mtime_ns: a.mtime_ns,
                    hash: a.hash.clone(),
                    stored_name: a.stored_name.clone(),
                    encrypted: false,
                    first_backup: p.run_id.clone(),
                    last_backup: p.run_id.clone(),
                    dest_size: Some(fs::metadata(&to).unwrap().len()),
                    dest_mtime_ns: Some(a.mtime_ns),
                })
                .unwrap();
            }
            Op::MoveToDeleted { .. } | Op::ForgetRecord => {
                m.remove(&a.path);
            }
            Op::RefreshRecord => {
                let r = m.get(&a.path).unwrap().clone();
                let ExpectedDest::File { size, mtime_ns } = a.expected_dest else {
                    panic!("refresh without a destination file")
                };
                m.insert(ManifestEntry {
                    size: a.size,
                    mtime_ns: a.mtime_ns,
                    hash: a.hash.clone(),
                    dest_size: Some(size),
                    dest_mtime_ns: Some(mtime_ns),
                    ..r
                })
                .unwrap();
            }
            Op::MoveToVersions { version_path } => {
                let to = join(&fx.dest.path().join(".gitignored-backup"), version_path);
                fs::create_dir_all(to.parent().unwrap()).unwrap();
                fs::rename(join(fx.dest.path(), &a.stored_name), to).unwrap();
                m.remove(&a.path);
            }
            Op::CreateDir => {}
        }
    }
}

#[test]
fn file_no_longer_ignored_counts_as_deletion_real_scanner() {
    let fx = Fx::new();
    let root = fx.src.path();
    fs::write(root.join(".gitignore"), "*.env\n*.log\n").unwrap();
    write(&root.join("a.env"), "A=1", T0);
    write(&root.join("b.log"), "log", T0);
    write(&root.join("tracked.txt"), "t", T0);
    let scan1 = scanner::scan(root, &hermetic()).unwrap();
    let mut m = Manifest::new(Uuid::new_v4());
    let p1 = fx.plan(&scan1, None, &sync());
    apply(&fx, &p1, &mut m);
    assert_eq!(m.len(), 2);

    // Stop ignoring *.log: b.log still exists at the source.
    fs::write(root.join(".gitignore"), "*.env\n").unwrap();
    let scan2 = scanner::scan(root, &hermetic()).unwrap();
    let p2 = fx.plan(&scan2, Some(&m), &sync());
    let del: Vec<&str> = p2.deletions().map(|a| a.path.as_str()).collect();
    assert_eq!(del, ["b.log"]);
    assert!(root.join("b.log").exists());
    // Overwrite mode keeps it.
    assert_no_deletions(&fx.plan(&scan2, Some(&m), &overwrite()));
    // Orphan cleanup lists it.
    let oc = plan_orphan_cleanup(
        &scan2,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    assert!(oc.holds.is_empty());
    assert_eq!(oc.actions.len(), 1);
    assert_eq!(oc.actions[0].path, "b.log");
}

#[test]
fn removing_the_gitignore_never_deletes_real_scanner() {
    let fx = Fx::new();
    let root = fx.src.path();
    fs::write(root.join(".gitignore"), "*.env\n").unwrap();
    for i in 0..15 {
        write(&root.join(format!("{i}.env")), "A=1", T0);
    }
    let mut m = Manifest::new(Uuid::new_v4());
    let p1 = fx.plan(&scanner::scan(root, &hermetic()).unwrap(), None, &sync());
    apply(&fx, &p1, &mut m);
    assert_eq!(m.len(), 15);
    fs::remove_file(root.join(".gitignore")).unwrap();
    let scan = scanner::scan(root, &hermetic()).unwrap();
    assert!(!scan.gitignore_found);
    for t in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), t);
        assert_no_deletions(&p);
        assert!(p.deletion.holds.contains(&DeletionHold::NoGitignore));
        assert!(p.deletion.holds.contains(&DeletionHold::NoIgnoredFiles));
    }
}

// ================================================================ orphan cleanup

#[test]
fn orphan_cleanup_lists_entries_no_longer_scanned() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 20, 15);
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    assert!(oc.holds.is_empty());
    let paths: Vec<&str> = oc.actions.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(paths, ["f015", "f016", "f017", "f018", "f019"]);
    assert_eq!(
        oc.actions[0].op,
        Op::MoveToDeleted {
            deleted_path: "deleted/2026-11-26_083000/f015".into()
        }
    );
}

#[test]
fn orphan_cleanup_is_suppressed_like_sync_deletions() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 20, 10);
    let check = |s: &ScanResult, m: Option<&Manifest>, hold: DeletionHold| {
        let oc = plan_orphan_cleanup(s, m, &fx.info(true), EncryptionPolicy::Off, started());
        assert!(oc.actions.is_empty(), "{hold:?}");
        assert!(oc.holds.contains(&hold), "{hold:?}: {:?}", oc.holds);
    };
    let mut s = scan.clone();
    s.root = fx.src.path().join("nope");
    check(&s, Some(&m), DeletionHold::SourceMissing);
    let empty = tempfile::tempdir().unwrap();
    fs::create_dir(empty.path().join(".git")).unwrap();
    let mut s = scan.clone();
    s.root = empty.path().to_path_buf();
    check(&s, Some(&m), DeletionHold::SourceEmpty);
    let mut s = scan.clone();
    s.entries.clear();
    check(&s, Some(&m), DeletionHold::NoIgnoredFiles);
    let mut s = scan.clone();
    s.gitignore_found = false;
    check(&s, Some(&m), DeletionHold::NoGitignore);
    let rebuilt = rebuild_from_dest(fx.dest.path(), Uuid::new_v4(), "r")
        .unwrap()
        .manifest;
    check(&scan, Some(&rebuilt), DeletionHold::ManifestRebuilt);
    check(&scan, None, DeletionHold::ManifestAbsent);
    let mut s = scan.clone();
    s.warnings.push(ScanWarning {
        path: None,
        message: "w".into(),
    });
    check(&s, Some(&m), DeletionHold::ScanWarnings { count: 1 });
}

// ================================================================ add / update

fn one(fx: &Fx, entry: ScanEntry, r: ManifestEntry, o: &PlanOptions) -> Plan {
    let scan = fx.scan(vec![entry]);
    fx.plan(&scan, Some(&manifest(vec![r])), o)
}

#[test]
fn new_file_is_added() {
    let fx = Fx::new();
    let e = fx.src("config/local.json", "{}", T0);
    let p = fx.plan(&fx.scan(vec![e.clone()]), Some(&manifest(vec![])), &sync());
    let a = action(&p, "config/local.json").unwrap();
    assert_eq!(a.op, Op::Add);
    assert_eq!(a.reason, ActionReason::New);
    assert_eq!(a.stored_name, "config/local.json");
    assert_eq!(a.source_path.as_ref(), Some(&e.source_path));
    assert_eq!((a.size, a.mtime_ns), (2, T0));
    assert!(!a.encrypted);
    assert_eq!(p.bytes_to_write, 2);
    assert_eq!(p.counts.add, 1);
}

#[test]
fn source_is_compared_with_its_record_exactly() {
    // Finding 6: a same-size edit 1.5 s after the backup must be copied.
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    for d in [1, 1_500 * MS, -1_500 * MS, 2_100 * MS] {
        let p = one(&fx, fx.fake("a", 5, T0 + d), rec("a", 5, T0), &overwrite());
        let a = action(&p, "a").unwrap_or_else(|| panic!("{d}"));
        assert!(matches!(a.op, Op::Update { .. }), "{d}");
        assert_eq!(a.reason, ActionReason::Changed);
    }
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &overwrite());
    assert!(p.actions.is_empty());
    assert_eq!(p.counts.unchanged, 1);
    // Size differs: changed.
    let p = one(&fx, fx.fake("a", 6, T0), rec("a", 5, T0), &overwrite());
    assert!(matches!(action(&p, "a").unwrap().op, Op::Update { .. }));
}

#[test]
fn dest_vs_record_mtime_tolerance_boundaries() {
    // The 2 s tolerance applies between the destination file and its record.
    let fx = Fx::new();
    let o = PlanOptions {
        dest_newer: DestNewerPolicy::WarnSkip,
        ..overwrite()
    };
    let r = ManifestEntry {
        dest_size: Some(5),
        dest_mtime_ns: Some(T0),
        ..rec("a", 5, T0)
    };
    for d in [1_900 * MS, 2 * SEC, -1_900 * MS, -2 * SEC] {
        fx.dest_file("a", "hello", T0 + d);
        let p = one(&fx, fx.fake("a", 5, T0), r.clone(), &o);
        assert!(p.actions.is_empty(), "{d}: {:?}", p.actions);
        assert!(p.items.is_empty(), "{d}: {:?}", p.items);
    }
    for d in [2_100 * MS, -2_100 * MS] {
        fx.dest_file("a", "hello", T0 + d);
        let p = one(&fx, fx.fake("a", 5, T0), r.clone(), &o);
        if d > 0 {
            assert!(matches!(
                item(&p, "a").unwrap().issue,
                Issue::DestNewer { .. }
            ));
        } else {
            assert_eq!(action(&p, "a").unwrap().reason, ActionReason::DestChanged);
        }
    }
    // Recorded dest size differs from the stat: changed.
    fx.dest_file("a", "hello!", T0);
    let p = one(&fx, fx.fake("a", 5, T0), r.clone(), &o);
    assert_eq!(action(&p, "a").unwrap().reason, ActionReason::DestChanged);
    // Legacy record without dest metadata: compared with the source metadata.
    fx.dest_file("a", "hello", T0 + 1_900 * MS);
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &o);
    assert!(p.actions.is_empty());
    fx.dest_file("a", "hello", T0 - 2_100 * MS);
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &o);
    assert_eq!(action(&p, "a").unwrap().reason, ActionReason::DestChanged);
}

#[test]
fn hash_refresh_does_not_loop_on_the_next_run() {
    // Finding 2: run 1 refreshes the record (new source mtime, same content);
    // run 2 must see nothing to do, also for a legacy record.
    for legacy in [true, false] {
        let fx = Fx::new();
        fx.dest_file("a.env", "same", T0);
        let e = fx.src("a.env", "same", T0 + 100 * SEC);
        let h = hash_file(&e.source_path).unwrap();
        let mut r = ManifestEntry {
            hash: Some(h),
            ..rec("a.env", 4, T0)
        };
        if !legacy {
            r.dest_size = Some(4);
            r.dest_mtime_ns = Some(T0);
        }
        let mut m = manifest(vec![r]);
        let o = PlanOptions {
            compare: Compare::Hash,
            ..sync()
        };
        let scan = fx.scan(vec![e]);
        let p1 = fx.plan(&scan, Some(&m), &o);
        assert_eq!(p1.counts.refresh, 1, "{legacy}");
        assert_eq!(
            action(&p1, "a.env").unwrap().expected_dest,
            ExpectedDest::File {
                size: 4,
                mtime_ns: T0
            }
        );
        apply(&fx, &p1, &mut m);
        let p2 = fx.plan(&scan, Some(&m), &o);
        assert!(p2.actions.is_empty(), "{legacy}: {:?}", p2.actions);
        assert!(p2.items.is_empty());
        assert_eq!(p2.counts.unchanged, 1);
    }
}

#[test]
fn versions_flag_controls_keep_version_on_normal_updates() {
    let fx = Fx::new();
    fx.dest_file("config/local.json", "{}", T0);
    let e = fx.fake("config/local.json", 3, T0 + 10 * SEC);
    let r = rec("config/local.json", 2, T0);
    let p = one(&fx, e.clone(), r.clone(), &overwrite());
    assert_versions(
        &action(&p, "config/local.json").unwrap().op,
        &[(
            "config/local.json",
            "versions/config/local.json/20261126-083000.json",
        )],
    );
    assert_eq!(p.version_generations, 5);
    let off = PlanOptions {
        versions: false,
        ..overwrite()
    };
    let p = one(&fx, e, r, &off);
    assert_eq!(
        action(&p, "config/local.json").unwrap().op,
        Op::Update {
            keep_version: false,
            versions: vec![],
        }
    );
}

#[test]
fn missing_dest_copy_is_added_again() {
    let fx = Fx::new();
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &sync());
    let a = action(&p, "a").unwrap();
    assert_eq!(a.op, Op::Add);
    assert_eq!(a.reason, ActionReason::MissingAtDest);
}

#[test]
fn dest_not_a_file_is_an_error() {
    let fx = Fx::new();
    fs::create_dir_all(fx.dest.path().join("a")).unwrap();
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &sync());
    assert!(p.actions.is_empty());
    assert_eq!(item(&p, "a").unwrap().issue, Issue::DestNotAFile);
    assert_eq!(p.counts.error, 1);
}

#[test]
fn unknown_file_at_dest_is_kept_as_version() {
    let fx = Fx::new();
    fx.dest_file("a", "someone else's", T0);
    let o = PlanOptions {
        versions: false,
        ..sync()
    };
    let p = fx.plan(
        &fx.scan(vec![fx.fake("a", 5, T0)]),
        Some(&manifest(vec![])),
        &o,
    );
    let a = action(&p, "a").unwrap();
    assert_eq!(a.reason, ActionReason::UnknownAtDest);
    assert!(matches!(&a.op, Op::Update { keep_version: true, versions } if versions.len() == 1));
}

#[test]
fn hash_mode_same_content_new_mtime_only_refreshes() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let e = fx.src("a", "hello", T0 + 60 * SEC);
    let h = hash_file(&e.source_path).unwrap();
    assert_eq!(h, blake3::hash(b"hello").to_hex().to_string());
    let o = PlanOptions {
        compare: Compare::Hash,
        ..sync()
    };
    let p = one(
        &fx,
        e.clone(),
        ManifestEntry {
            hash: Some(h.clone()),
            ..rec("a", 5, T0)
        },
        &o,
    );
    let a = action(&p, "a").unwrap();
    assert_eq!(a.op, Op::RefreshRecord);
    assert_eq!(a.reason, ActionReason::MetadataOnly);
    assert_eq!(a.hash.as_deref(), Some(h.as_str()));
    assert_eq!(p.bytes_to_write, 0);
    assert_eq!(p.counts.refresh, 1);
    // The same in mtime+size mode is an update.
    let p = one(
        &fx,
        e,
        ManifestEntry {
            hash: Some(h),
            ..rec("a", 5, T0)
        },
        &sync(),
    );
    assert_eq!(p.counts.update, 1);
}

#[test]
fn hash_mode_different_content_same_size_updates() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let e = fx.src("a", "jello", T0 + 60 * SEC);
    let o = PlanOptions {
        compare: Compare::Hash,
        ..sync()
    };
    let p = one(
        &fx,
        e,
        ManifestEntry {
            hash: Some(blake3::hash(b"hello").to_hex().to_string()),
            ..rec("a", 5, T0)
        },
        &o,
    );
    let a = action(&p, "a").unwrap();
    assert!(matches!(a.op, Op::Update { .. }));
    assert_eq!(a.hash, Some(blake3::hash(b"jello").to_hex().to_string()));
}

#[test]
fn hash_mode_does_not_read_unchanged_files_with_a_hash() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let o = PlanOptions {
        compare: Compare::Hash,
        ..sync()
    };
    // The source file does not exist: reading it would be an error item.
    let p = one(
        &fx,
        fx.fake("a", 5, T0),
        ManifestEntry {
            hash: Some("aa".into()),
            ..rec("a", 5, T0)
        },
        &o,
    );
    assert!(p.actions.is_empty());
    assert!(p.items.is_empty());
    assert_eq!(p.counts.unchanged, 1);
}

#[test]
fn hash_mode_records_missing_hash_without_copying() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let o = PlanOptions {
        compare: Compare::Hash,
        ..sync()
    };
    let p = one(&fx, fx.src("a", "hello", T0), rec("a", 5, T0), &o);
    let a = action(&p, "a").unwrap();
    assert_eq!(a.op, Op::RefreshRecord);
    assert!(a.hash.is_some());
    // No hash and metadata changed: copy.
    let p = one(&fx, fx.src("a", "hello", T0 + 9 * SEC), rec("a", 5, T0), &o);
    assert_eq!(p.counts.update, 1);
}

#[test]
fn hash_mode_unreadable_source_is_an_error() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let o = PlanOptions {
        compare: Compare::Hash,
        ..sync()
    };
    let p = one(&fx, fx.fake("a", 5, T0 + 9 * SEC), rec("a", 5, T0), &o);
    assert!(p.actions.is_empty());
    assert!(matches!(
        item(&p, "a").unwrap().issue,
        Issue::SourceUnreadable { .. }
    ));
}

#[test]
fn dest_newer_overwrite_policy_keeps_a_version() {
    let fx = Fx::new();
    // Destination copy edited after the backup, later than the source change.
    fx.dest_file("a", "HELLO!", T0 + 100 * SEC);
    let o = PlanOptions {
        versions: false,
        ..sync()
    };
    let p = one(&fx, fx.fake("a", 5, T0 + 5 * SEC), rec("a", 5, T0), &o);
    let a = action(&p, "a").unwrap();
    assert_eq!(a.reason, ActionReason::DestNewer);
    assert_versions(&a.op, &[("a", "versions/a/20261126-083000")]);
    let it = item(&p, "a").unwrap();
    assert_eq!(it.level, ItemLevel::Warn);
    assert!(matches!(it.issue, Issue::DestNewer { .. }));
}

#[test]
fn dest_newer_warn_skip_policy_skips() {
    let fx = Fx::new();
    fx.dest_file("a", "HELLO!", T0 + 100 * SEC);
    let o = PlanOptions {
        dest_newer: DestNewerPolicy::WarnSkip,
        ..sync()
    };
    let p = one(&fx, fx.fake("a", 5, T0 + 5 * SEC), rec("a", 5, T0), &o);
    assert!(p.actions.is_empty());
    let it = item(&p, "a").unwrap();
    assert_eq!(it.level, ItemLevel::Skip);
    assert_eq!(
        it.issue,
        Issue::DestNewer {
            dest_mtime_ns: T0 + 100 * SEC,
            source_mtime_ns: T0 + 5 * SEC
        }
    );
    assert_eq!(p.counts.skip, 1);
}

#[test]
fn dest_newer_needs_a_dest_change() {
    // Destination equals the record; source has an older mtime than recorded
    // (restored from elsewhere): a normal update, not "dest newer".
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0);
    let o = PlanOptions {
        dest_newer: DestNewerPolicy::WarnSkip,
        ..sync()
    };
    let p = one(&fx, fx.fake("a", 5, T0 - 100 * SEC), rec("a", 5, T0), &o);
    assert_eq!(action(&p, "a").unwrap().reason, ActionReason::Changed);
}

#[test]
fn dest_changed_but_older_is_overwritten_keeping_it() {
    let fx = Fx::new();
    fx.dest_file("a", "older!", T0 - 100 * SEC);
    let o = PlanOptions {
        versions: false,
        dest_newer: DestNewerPolicy::WarnSkip,
        ..sync()
    };
    let p = one(&fx, fx.fake("a", 5, T0), rec("a", 5, T0), &o);
    let a = action(&p, "a").unwrap();
    assert_eq!(a.reason, ActionReason::DestChanged);
    assert!(matches!(
        a.op,
        Op::Update {
            keep_version: true,
            ..
        }
    ));
}

// ================================================================ encryption

#[test]
fn encryption_secrets_only_and_all() {
    let fx = Fx::new();
    let entries = vec![fx.secret(".env", "A=1", T0), fx.src("a.txt", "abc", T0)];
    let scan = fx.scan(entries);
    let m = manifest(vec![]);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    let env = action(&p, ".env").unwrap();
    assert_eq!(
        (env.stored_name.as_str(), env.encrypted),
        (".env.age", true)
    );
    assert!(env.is_secret);
    let txt = action(&p, "a.txt").unwrap();
    assert_eq!((txt.stored_name.as_str(), txt.encrypted), ("a.txt", false));
    assert!(p.bytes_to_write > 6);

    let o = PlanOptions {
        encryption: EncryptionPolicy::All,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    assert_eq!(action(&p, ".env").unwrap().stored_name, ".env.age");
    assert_eq!(action(&p, "a.txt").unwrap().stored_name, "a.txt.age");
    assert!(p.actions.iter().all(|a| a.encrypted));

    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(
        p.actions
            .iter()
            .all(|a| !a.encrypted && a.stored_name == a.path)
    );
}

#[test]
fn encrypted_record_is_compared_by_source_metadata_not_dest_size() {
    let fx = Fx::new();
    fx.dest_file(".env.age", "much longer ciphertext", T0);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let r = ManifestEntry {
        stored_name: ".env.age".into(),
        encrypted: true,
        ..rec(".env", 3, T0)
    };
    let p = one(&fx, fx.secret(".env", "A=1", T0), r.clone(), &o);
    assert!(p.actions.is_empty(), "{:?}", p.actions);
    assert!(p.items.is_empty());
    let p = one(&fx, fx.secret(".env", "A=22", T0), r, &o);
    assert!(matches!(action(&p, ".env").unwrap().op, Op::Update { .. }));
}

#[test]
fn turning_encryption_on_retires_the_plain_copy() {
    let fx = Fx::new();
    fx.dest_file(".env", "A=1", T0);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        versions: false,
        ..sync()
    };
    let p = one(&fx, fx.secret(".env", "A=1", T0), rec(".env", 3, T0), &o);
    let a = action(&p, ".env").unwrap();
    assert_eq!(a.stored_name, ".env.age");
    assert_eq!(a.reason, ActionReason::EncryptionChanged);
    assert_versions(&a.op, &[(".env", "versions/.env/20261126-083000")]);
    assert_no_deletions(&p);
}

#[test]
fn turning_encryption_off_retires_the_age_copy() {
    let fx = Fx::new();
    fx.dest_file(".env.age", "cipher", T0);
    let r = ManifestEntry {
        stored_name: ".env.age".into(),
        encrypted: true,
        ..rec(".env", 3, T0)
    };
    let p = one(&fx, fx.secret(".env", "A=1", T0), r, &sync());
    let a = action(&p, ".env").unwrap();
    assert_eq!(a.stored_name, ".env");
    assert!(!a.encrypted);
    assert_versions(&a.op, &[(".env.age", "versions/.env/20261126-083000.age")]);
}

// ================================================================ rebuilt manifest

fn rebuilt(fx: &Fx) -> Manifest {
    let m = rebuild_from_dest(fx.dest.path(), Uuid::new_v4(), "run-r")
        .unwrap()
        .manifest;
    assert!(m.is_rebuilt());
    m
}

#[test]
fn rebuilt_age_file_is_taken_as_encrypted_copy() {
    let fx = Fx::new();
    fx.dest_file("x.age", "ciphertext", T0);
    fx.dest_file("y", "yy", T0);
    let m = rebuilt(&fx);
    assert!(!m.get("x.age").unwrap().encrypted);
    let scan = fx.scan(vec![fx.secret("x", "plain", T0), fx.src("y", "yy", T0)]);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    let x = action(&p, "x").unwrap();
    assert_eq!(x.stored_name, "x.age");
    assert!(x.encrypted);
    assert_eq!(x.supersedes, ["x.age"]);
    assert_eq!(x.reason, ActionReason::Supersedes);
    assert_versions(&x.op, &[("x.age", "versions/x/20261126-083000.age")]);
    // y: rebuilt metadata equals the source → unchanged.
    assert!(action(&p, "y").is_none());
    assert_eq!(p.counts.unchanged, 1);
    assert_no_deletions(&p);
    assert!(p.items.is_empty(), "{:?}", p.items);
}

#[test]
fn rebuilt_with_both_plain_and_age_copies() {
    let fx = Fx::new();
    fx.dest_file("x", "plain", T0);
    fx.dest_file("x.age", "ciphertext", T0);
    let m = rebuilt(&fx);
    let scan = fx.scan(vec![fx.secret("x", "plain", T0)]);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    let x = action(&p, "x").unwrap();
    assert_eq!(x.stored_name, "x.age");
    assert_eq!(x.supersedes, ["x.age"]);
    let Op::Update { versions, .. } = &x.op else {
        panic!("{:?}", x.op)
    };
    let names: Vec<&str> = versions.iter().map(|v| v.stored_name.as_str()).collect();
    assert_eq!(names, ["x.age", "x"]);
    assert_no_deletions(&p);
}

#[test]
fn rebuilt_plain_source_named_age_stays_plain() {
    let fx = Fx::new();
    fx.dest_file("x.age", "data", T0);
    let m = rebuilt(&fx);
    // The source has its own (plain, not secret) x.age and a secret x.
    let scan = fx.scan(vec![fx.src("x.age", "data", T0), fx.secret("x", "s", T0)]);
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    // x.age matches its own record, unchanged.
    assert!(action(&p, "x.age").is_none());
    assert_eq!(p.counts.unchanged, 1);
    // x cannot be stored as x.age.
    assert!(action(&p, "x").is_none());
    assert_eq!(
        item(&p, "x").unwrap().issue,
        Issue::StoredNameCollision {
            with: "x.age".into(),
            stored_name: "x.age".into()
        }
    );
}

#[test]
fn rebuilt_with_encryption_off_does_not_match_age_file() {
    let fx = Fx::new();
    fx.dest_file("x.age", "ciphertext", T0);
    let m = rebuilt(&fx);
    let p = fx.plan(
        &fx.scan(vec![fx.secret("x", "plain", T0)]),
        Some(&m),
        &sync(),
    );
    let x = action(&p, "x").unwrap();
    assert_eq!((x.op.clone(), x.stored_name.as_str()), (Op::Add, "x"));
    assert!(x.supersedes.is_empty());
    assert_no_deletions(&p);
}

#[test]
fn rebuilt_entry_with_different_metadata_is_copied() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0 - 100 * SEC);
    let m = rebuilt(&fx);
    let p = fx.plan(&fx.scan(vec![fx.src("a", "hello", T0)]), Some(&m), &sync());
    assert!(matches!(
        action(&p, "a").unwrap().op,
        Op::Update {
            keep_version: true,
            ..
        }
    ));
    // Same size, mtime within tolerance → unchanged.
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0 + SEC);
    let m = rebuilt(&fx);
    let p = fx.plan(&fx.scan(vec![fx.src("a", "hello", T0)]), Some(&m), &sync());
    assert!(p.actions.is_empty());
}

#[test]
fn rebuilt_dest_newer_than_source_follows_policy() {
    let fx = Fx::new();
    fx.dest_file("a", "hello", T0 + 100 * SEC);
    let m = rebuilt(&fx);
    let o = PlanOptions {
        dest_newer: DestNewerPolicy::WarnSkip,
        ..sync()
    };
    let p = fx.plan(&fx.scan(vec![fx.src("a", "hello", T0)]), Some(&m), &o);
    assert!(p.actions.is_empty());
    assert!(matches!(
        item(&p, "a").unwrap().issue,
        Issue::DestNewer { .. }
    ));
}

// ================================================================ names

#[test]
fn case_collision_on_case_insensitive_dest() {
    let fx = Fx::new();
    let scan = fx.scan(vec![fx.fake("A.txt", 1, T0), fx.fake("a.txt", 1, T0)]);
    let m = manifest(vec![]);
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(false),
        &sync(),
        &run(Trigger::Manual),
    );
    assert_eq!(action(&p, "A.txt").unwrap().op, Op::Add);
    assert!(action(&p, "a.txt").is_none());
    let it = item(&p, "a.txt").unwrap();
    assert_eq!(it.level, ItemLevel::Error);
    assert_eq!(
        it.issue,
        Issue::CaseCollision {
            with: "A.txt".into()
        }
    );
    // Case-sensitive destination: both are copied.
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(true),
        &sync(),
        &run(Trigger::Manual),
    );
    assert_eq!(p.counts.add, 2);
    assert!(p.items.is_empty());
}

#[test]
fn case_collision_prefers_the_file_already_backed_up() {
    let fx = Fx::new();
    fx.dest_file("b.txt", "x", T0);
    let scan = fx.scan(vec![fx.fake("B.txt", 1, T0), fx.fake("b.txt", 1, T0)]);
    let m = manifest(vec![rec("b.txt", 1, T0)]);
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(false),
        &sync(),
        &run(Trigger::Manual),
    );
    assert_eq!(
        item(&p, "B.txt").unwrap().issue,
        Issue::CaseCollision {
            with: "b.txt".into()
        }
    );
    assert_eq!(p.counts.unchanged, 1);
}

#[test]
fn case_only_rename_supersedes_instead_of_deleting() {
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 20, 20);
    fx.dest_file("README.local", "x", T0);
    m.insert(rec("README.local", 1, T0)).unwrap();
    scan.entries.push(fx.fake("readme.local", 1, T0));
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(false),
        &sync(),
        &run(Trigger::Manual),
    );
    let a = action(&p, "readme.local").unwrap();
    assert_eq!(a.supersedes, ["README.local"]);
    assert!(matches!(
        a.op,
        Op::Update {
            keep_version: true,
            ..
        }
    ));
    assert_no_deletions(&p);
    // On a case-sensitive destination these are two different files.
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(true),
        &sync(),
        &run(Trigger::Manual),
    );
    assert_eq!(deletions(&p), 1);
    assert!(action(&p, "readme.local").unwrap().supersedes.is_empty());
}

#[test]
fn different_file_with_the_same_stored_name_waits_in_sync_mode() {
    // Finding 1: encrypted `p` (stored p.age) was deleted at the source; a new,
    // unrelated plain `p.age` appears. The old backup is a normal deletion
    // and the new file waits; nothing is moved into versions/.
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 20, 20);
    fx.dest_file("p.age", "CIPHERTEXT", T0);
    m.insert(ManifestEntry {
        stored_name: "p.age".into(),
        encrypted: true,
        ..rec("p", 5, T0)
    })
    .unwrap();
    scan.entries.push(fx.fake("p.age", 3, T0 + 9 * SEC));
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(action(&p, "p.age").is_none());
    let it = item(&p, "p.age").unwrap();
    assert_eq!(it.level, ItemLevel::Warn);
    assert_eq!(
        it.issue,
        Issue::NameHeldByOldFile {
            held_by: "p".into()
        }
    );
    assert_eq!(
        action(&p, "p").unwrap().op,
        Op::MoveToDeleted {
            deleted_path: "deleted/2026-11-26_083000/p.age".into()
        }
    );
    assert_eq!(p.deletion.count, 1);
    // Same with an encrypted `x` replacing a deleted plain `x.age`.
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 20, 20);
    fx.dest_file("x.age", "old", T0);
    m.insert(rec("x.age", 3, T0)).unwrap();
    scan.entries.push(fx.secret("x", "s", T0));
    let o = PlanOptions {
        encryption: EncryptionPolicy::SecretsOnly,
        ..sync()
    };
    let p = fx.plan(&scan, Some(&m), &o);
    assert!(action(&p, "x").is_none());
    assert_eq!(item(&p, "x").unwrap().level, ItemLevel::Warn);
    assert_eq!(deletions(&p), 1);
}

#[test]
fn different_file_with_the_same_stored_name_is_an_error_in_overwrite_mode() {
    let fx = Fx::new();
    fx.dest_file("p.age", "CIPHERTEXT", T0);
    let m = manifest(vec![ManifestEntry {
        stored_name: "p.age".into(),
        encrypted: true,
        ..rec("p", 5, T0)
    }]);
    let scan = fx.scan(vec![fx.fake("p.age", 3, T0)]);
    let p = fx.plan(&scan, Some(&m), &overwrite());
    assert!(p.actions.is_empty(), "{:?}", p.actions);
    let it = item(&p, "p.age").unwrap();
    assert_eq!(it.level, ItemLevel::Error);
    assert_eq!(
        it.issue,
        Issue::NameHeldByOldFile {
            held_by: "p".into()
        }
    );
    // Under a hold in sync mode it waits (warn); the old copy is untouched.
    let mut scan = scan;
    scan.gitignore_found = false;
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(p.actions.is_empty());
    assert_eq!(item(&p, "p.age").unwrap().level, ItemLevel::Warn);
}

#[test]
fn encryption_off_and_new_age_file_move_one_copy_only() {
    // Finding 8: `x` was stored as x.age; encryption is now off and a new
    // plain `X.age` / `x.age` appears. Only `x` moves x.age into versions/.
    for (name, cs) in [("X.age", false), ("x.age", true)] {
        let fx = Fx::new();
        fx.dest_file("x.age", "CIPHERTEXT-of-x", T0);
        let m = manifest(vec![ManifestEntry {
            stored_name: "x.age".into(),
            encrypted: true,
            hash: Some("h".into()),
            ..rec("x", 3, T0)
        }]);
        let scan = fx.scan(vec![fx.fake("x", 3, T0), fx.fake(name, 9, T0 + 5 * SEC)]);
        let p = plan(
            &scan,
            Some(&m),
            &fx.info(cs),
            &overwrite(),
            &run(Trigger::Manual),
        );
        let moves: Vec<&str> = p
            .actions
            .iter()
            .flat_map(|a| match &a.op {
                Op::Update { versions, .. } => {
                    versions.iter().map(|v| v.stored_name.as_str()).collect()
                }
                Op::MoveToVersions { .. } => vec![a.stored_name.as_str()],
                _ => vec![],
            })
            .collect();
        assert_eq!(moves, ["x.age"], "{name}");
        assert_eq!(action(&p, "x").unwrap().stored_name, "x");
        let it = item(&p, name).unwrap();
        assert_eq!(it.level, ItemLevel::Warn, "{name}");
        assert_eq!(
            it.issue,
            Issue::NameHeldByOldFile {
                held_by: "x".into()
            }
        );
    }
}

#[test]
fn windows_invalid_names_are_warned_but_planned() {
    let fx = Fx::new();
    let names = ["aux.txt", "dir/a<b", "trail.", "con/x", "q?"];
    let scan = fx.scan(names.iter().map(|n| fx.fake(n, 1, T0)).collect());
    let p = fx.plan(&scan, Some(&manifest(vec![])), &sync());
    for n in names {
        let it = item(&p, n).unwrap_or_else(|| panic!("{n}: {:?}", p.items));
        assert_eq!(it.level, ItemLevel::Warn);
        assert!(matches!(it.issue, Issue::WindowsInvalidName { .. }));
        assert!(action(&p, n).is_some(), "{n}");
    }
    assert_eq!(p.counts.warn, 5);
    assert_eq!(p.counts.error, 0);
}

#[test]
fn paths_escaping_or_inside_meta_dir_are_rejected() {
    let fx = Fx::new();
    let bad = [
        ".gitignored-backup/manifest.json",
        ".GITIGNORED-BACKUP/x",
        ".gitignored-backup./x",
        "../escape",
        "a/../../b",
        "/abs",
        "C:/x",
        "a\\b",
        "",
    ];
    let mut entries: Vec<ScanEntry> = bad.iter().map(|n| fx.fake(n, 1, T0)).collect();
    entries.push(fx.fake("ok", 1, T0));
    let scan = fx.scan(entries);
    let p = fx.plan(&scan, Some(&manifest(vec![])), &sync());
    assert_eq!(p.actions.len(), 1);
    assert_eq!(p.actions[0].path, "ok");
    for n in bad {
        let it = item(&p, n).unwrap_or_else(|| panic!("{n:?}"));
        assert_eq!(it.level, ItemLevel::Error);
        assert!(matches!(it.issue, Issue::InvalidPath { .. }), "{n:?}");
    }
}

#[test]
fn app_temp_names_are_rejected() {
    let fx = Fx::new();
    let name = "sub/.a.0123456789abcdef.gbtmp";
    let p = fx.plan(
        &fx.scan(vec![fx.fake(name, 1, T0)]),
        Some(&manifest(vec![])),
        &sync(),
    );
    assert!(p.actions.is_empty());
    assert_eq!(item(&p, name).unwrap().issue, Issue::ReservedTempName);
}

#[test]
fn scanner_nfc_collisions_stay_skipped() {
    let fx = Fx::new();
    let mut scan = fx.scan(vec![fx.fake("caf\u{e9}", 1, T0)]);
    scan.skipped.push(SkippedEntry {
        path: "caf\u{e9}".into(),
        is_dir: false,
        reason: SkipReason::NameCollision,
    });
    let p = fx.plan(&scan, Some(&manifest(vec![])), &sync());
    assert_eq!(p.counts.add, 1);
    assert_eq!(p.counts.skip, 1);
    assert_eq!(
        item(&p, "caf\u{e9}").unwrap().issue,
        Issue::Scanner {
            reason: SkipReason::NameCollision,
            is_dir: false
        }
    );
}

#[test]
fn old_file_blocking_a_new_folder_is_moved_to_versions() {
    // Finding 3: in every mode, and under holds, the old `cfg` file is moved
    // into versions/ right before `cfg/new.json` is written. Not a deletion.
    for (label, o, hold) in [
        ("sync", sync(), false),
        ("overwrite", overwrite(), false),
        ("sync+hold", sync(), true),
    ] {
        let fx = Fx::new();
        let (mut scan, mut m) = scenario(&fx, 20, 20);
        fx.dest_file("cfg", "old file", T0);
        m.insert(rec("cfg", 8, T0)).unwrap();
        scan.entries.push(fx.fake("cfg/new.json", 2, T0));
        if hold {
            scan.gitignore_found = false;
        }
        let p = fx.plan(&scan, Some(&m), &o);
        let paths: Vec<&str> = p.actions.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, ["cfg", "cfg/new.json"], "{label}");
        assert_eq!(
            p.actions[0].op,
            Op::MoveToVersions {
                version_path: "versions/cfg/20261126-083000".into()
            }
        );
        assert_eq!(p.actions[0].reason, ActionReason::BlocksFolder);
        assert_eq!(
            p.actions[0].expected_dest,
            ExpectedDest::File {
                size: 8,
                mtime_ns: T0
            }
        );
        assert_eq!(p.actions[1].op, Op::Add);
        assert_no_deletions(&p);
        assert_eq!(p.counts.retire, 1);
        assert!(p.items.is_empty(), "{label}: {:?}", p.items);
    }
}

#[test]
fn old_file_blocking_two_new_files_is_moved_once() {
    let fx = Fx::new();
    fx.dest_file("cfg", "old file", T0);
    let m = manifest(vec![rec("cfg", 8, T0)]);
    let scan = fx.scan(vec![fx.fake("cfg/a", 1, T0), fx.fake("cfg/b/c", 1, T0)]);
    let p = fx.plan(&scan, Some(&m), &overwrite());
    assert_eq!(p.counts.retire, 1);
    assert_eq!(p.counts.add, 2);
    // Not an orphan either: the next run moves it.
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    assert!(oc.actions.is_empty());
}

#[test]
fn old_folder_blocking_a_new_file() {
    // The reverse: old backed-up files under `cfg/`, now `cfg` is a file.
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 40, 40);
    for n in ["cfg/a", "cfg/b"] {
        fx.dest_file(n, "x", T0);
        m.insert(rec(n, 1, T0)).unwrap();
    }
    scan.entries.push(fx.fake("cfg", 3, T0));
    // Sync, all of them deleted in this run: waits (warn).
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(action(&p, "cfg").is_none());
    let it = item(&p, "cfg").unwrap();
    assert_eq!(it.level, ItemLevel::Warn);
    assert_eq!(it.issue, Issue::BlockedByOldFolder { count: 2 });
    assert_eq!(deletions(&p), 2);
    // Overwrite mode / held deletions: error, nothing moved.
    let p = fx.plan(&scan, Some(&m), &overwrite());
    assert_eq!(item(&p, "cfg").unwrap().level, ItemLevel::Error);
    assert!(action(&p, "cfg/a").is_none());
    scan.gitignore_found = false;
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(item(&p, "cfg").unwrap().level, ItemLevel::Error);
    assert_no_deletions(&p);
}

#[test]
fn case_fold_follows_simple_uppercase() {
    // Finding 4.
    for (a, b, same) in [
        ("readme", "README", true),
        ("ΑΣ", "ασ", true),
        ("ΑΣ", "ας", true),
        ("ασ", "ας", true),
        ("İ", "i", false),
        ("ß", "ẞ", false),
        ("\u{1E9E}x", "ssx", false),
    ] {
        assert_eq!(dest_key(a, false) == dest_key(b, false), same, "{a} {b}");
        assert_ne!(dest_key(a, true), dest_key(b, true), "{a} {b}");
    }
    // The Kelvin sign is canonically equivalent to `K`: NFC (which every
    // manifest path is) already turns it into `K`, so it is one name with
    // `k` here. A deliberate over-merge — the safe direction (a spurious
    // collision / wait, never an unnoticed overwrite).
    assert_eq!(dest_key("\u{212A}", true), "K");
    assert_eq!(dest_key("\u{212A}", false), dest_key("k", false));
    let fx = Fx::new();
    let scan = fx.scan(vec![fx.fake("ΑΣ.txt", 1, T0), fx.fake("ασ.txt", 2, T0)]);
    let p = plan(&scan, None, &fx.info(false), &sync(), &run(Trigger::Manual));
    assert_eq!(p.counts.add, 1);
    assert!(matches!(
        item(&p, "ασ.txt").unwrap().issue,
        Issue::CaseCollision { .. }
    ));
    // Final sigma at the end of a name with an extension.
    let scan = fx.scan(vec![
        fx.fake("ΟΔΟΣ-1.env", 1, T0),
        fx.fake("οδος-1.env", 2, T0),
    ]);
    let p = plan(&scan, None, &fx.info(false), &sync(), &run(Trigger::Manual));
    assert_eq!((p.counts.add, p.counts.error), (1, 1));
    // ß and ẞ are two files: both copied, and a removed `ß.env` is a plain
    // deletion, not taken over by a new `ẞ.env`.
    let fx = Fx::new();
    let (mut scan, mut m) = scenario(&fx, 20, 20);
    fx.dest_file("ß.env", "old", T0);
    m.insert(rec("ß.env", 3, T0)).unwrap();
    scan.entries.push(fx.fake("ẞ.env", 3, T0));
    let p = plan(
        &scan,
        Some(&m),
        &fx.info(false),
        &sync(),
        &run(Trigger::Manual),
    );
    let a = action(&p, "ẞ.env").unwrap();
    assert!(a.supersedes.is_empty());
    assert_eq!(deletions(&p), 1);
}

#[test]
fn orphan_cleanup_respects_case_only_rename() {
    // Finding 5: on a case-insensitive destination the old `Config.json` is
    // the live backup of `config.json`; it must not be listed.
    let fx = Fx::new();
    fx.dest_file("Config.json", "data", T0);
    fx.dest_file("other", "x", T0);
    let m = manifest(vec![rec("Config.json", 4, T0), rec("other", 1, T0)]);
    let scan = fx.scan(vec![fx.fake("config.json", 4, T0)]);
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(false),
        EncryptionPolicy::Off,
        started(),
    );
    let paths: Vec<&str> = oc.actions.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(paths, ["other"]);
    // Case-sensitive: two different files.
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    assert_eq!(oc.actions.len(), 2);
}

#[test]
fn rebuilt_record_is_always_kept_on_update() {
    // Finding 9.
    let fx = Fx::new();
    fx.dest_file("a.env", "USER-EDITED-AT-DEST", T0);
    let m = rebuilt(&fx);
    let o = PlanOptions {
        versions: false,
        ..overwrite()
    };
    let p = fx.plan(
        &fx.scan(vec![fx.fake("a.env", 4, T0 + 100 * SEC)]),
        Some(&m),
        &o,
    );
    assert_versions(
        &action(&p, "a.env").unwrap().op,
        &[("a.env", "versions/a.env/20261126-083000.env")],
    );
}

#[test]
fn empty_dir_and_file_cannot_share_a_name() {
    // Finding 10.
    let fx = Fx::new();
    let mut scan = fx.scan(vec![fx.fake("x", 3, T0)]);
    scan.entries.push(ScanEntry {
        path: "x.age".into(),
        source_path: fx.src.path().join("x.age"),
        kind: EntryKind::EmptyDir,
        size: 0,
        mtime_ns: T0,
        is_secret: false,
    });
    scan.entries.sort_by(|a, b| a.path.cmp(&b.path));
    let o = PlanOptions {
        encryption: EncryptionPolicy::All,
        ..overwrite()
    };
    let p = fx.plan(&scan, None, &o);
    assert_eq!(p.actions.len(), 1);
    assert_eq!(p.actions[0].stored_name, "x.age");
    assert_eq!(p.actions[0].op, Op::Add);
    assert!(matches!(
        item(&p, "x.age").unwrap().issue,
        Issue::PathConflict { .. }
    ));
    // File vs folder prefix among new targets: plain `a` and encrypted `a.age/b`
    // cannot both exist... `x.age/y` needs the folder `x.age`.
    let fx = Fx::new();
    let scan = fx.scan(vec![fx.fake("x", 3, T0), fx.fake("x.age/y", 1, T0)]);
    let p = fx.plan(&scan, None, &o);
    assert_eq!(p.actions.len(), 1);
    assert_eq!(p.counts.error, 1);
}

#[test]
fn nfd_stored_name_is_stated_as_is() {
    // Finding 11: a rebuilt record keeps the on-disk (NFD) name; the plan
    // targets that name instead of re-adding an NFC copy.
    let fx = Fx::new();
    let nfd = "cafe\u{301}.env";
    let nfc_name = "caf\u{e9}.env";
    fx.dest_file(nfd, "x", T0);
    let mut m = Manifest::new(Uuid::new_v4());
    m.insert(ManifestEntry {
        stored_name: nfd.into(),
        dest_size: Some(1),
        dest_mtime_ns: Some(T0),
        ..rec(nfc_name, 1, T0)
    })
    .unwrap();
    let names: Vec<String> = fs::read_dir(fx.dest.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    if names != [nfd] {
        return; // The file system normalized the name (APFS/HFS+): nothing to test.
    }
    let p = fx.plan(&fx.scan(vec![fx.fake(nfc_name, 1, T0)]), Some(&m), &sync());
    assert!(p.actions.is_empty(), "{:?}", p.actions);
    let p = fx.plan(&fx.scan(vec![fx.fake(nfc_name, 2, T0)]), Some(&m), &sync());
    assert_eq!(action(&p, nfc_name).unwrap().stored_name, nfd);
}

#[test]
fn deletion_target_that_is_a_folder_is_an_error() {
    // Finding 13.
    let fx = Fx::new();
    let (scan, mut m) = scenario(&fx, 20, 20);
    fs::create_dir_all(fx.dest.path().join("gone/sub")).unwrap();
    m.insert(rec("gone", 1, T0)).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(action(&p, "gone").is_none());
    assert_eq!(item(&p, "gone").unwrap().issue, Issue::DestNotAFile);
    assert_eq!(p.deletion.count, 1);
}

#[test]
fn generations_are_at_least_one() {
    let o = PlanOptions {
        version_generations: 0,
        ..Default::default()
    };
    assert_eq!(o.validate(), Err(PlanOptionsError::ZeroGenerations));
    assert!(PlanOptions::default().validate().is_ok());
    let fx = Fx::new();
    let p = fx.plan(&fx.scan(vec![]), None, &o);
    assert_eq!(p.version_generations, 1);
}

#[test]
fn every_write_carries_the_expected_destination_state() {
    let fx = Fx::new();
    fx.dest_file("old", "abc", T0);
    let m = manifest(vec![rec("old", 3, T0)]);
    let scan = fx.scan(vec![fx.fake("old", 4, T0 + SEC), fx.fake("new", 1, T0)]);
    let p = fx.plan(&scan, Some(&m), &overwrite());
    assert_eq!(
        action(&p, "new").unwrap().expected_dest,
        ExpectedDest::Absent
    );
    let a = action(&p, "old").unwrap();
    assert_eq!(
        a.expected_dest,
        ExpectedDest::File {
            size: 3,
            mtime_ns: T0
        }
    );
    let Op::Update { versions, .. } = &a.op else {
        panic!()
    };
    assert_eq!(
        (versions[0].expected_size, versions[0].expected_mtime_ns),
        (3, T0)
    );
}

#[test]
fn empty_dirs_are_created_once() {
    let fx = Fx::new();
    let mut scan = fx.scan(vec![fx.fake("f", 1, T0)]);
    scan.entries.push(ScanEntry {
        path: "logs".into(),
        source_path: fx.src.path().join("logs"),
        kind: EntryKind::EmptyDir,
        size: 0,
        mtime_ns: T0,
        is_secret: false,
    });
    let m = manifest(vec![]);
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(action(&p, "logs").unwrap().op, Op::CreateDir);
    assert_eq!(p.counts.create_dir, 1);
    fs::create_dir(fx.dest.path().join("logs")).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(action(&p, "logs").is_none());
}

// ================================================================ free space

#[test]
fn free_space_check() {
    let fx = Fx::new();
    let scan = fx.scan(vec![fx.fake("a", 100, T0)]);
    let m = manifest(vec![]);
    let min = DEFAULT_MIN_FREE_BYTES;
    let at = |free: Option<u64>, o: &PlanOptions| {
        let info = DestInfo {
            free_space: free,
            ..fx.info(true)
        };
        plan(&scan, Some(&m), &info, o, &run(Trigger::Schedule))
    };
    let p = at(Some(100 + min), &sync());
    assert_eq!(p.verdict, Verdict::Proceed);
    assert!(p.notes.is_empty());
    let p = at(Some(100 + min - 1), &sync());
    assert_eq!(
        p.verdict,
        Verdict::Abort {
            reason: SafetyReason::InsufficientSpace {
                free_bytes: 100 + min - 1,
                bytes_to_write: 100,
                min_free_bytes: min
            }
        }
    );
    let p = at(Some(0), &sync());
    assert!(matches!(p.verdict, Verdict::Abort { .. }));
    let p = at(None, &sync());
    assert_eq!(p.verdict, Verdict::Proceed);
    assert_eq!(p.notes, [PlanNote::FreeSpaceUnknown]);
    let off = PlanOptions {
        free_space_check: false,
        ..sync()
    };
    let p = at(Some(0), &off);
    assert_eq!(p.verdict, Verdict::Proceed);
    assert!(p.notes.is_empty());
}

#[test]
fn free_space_abort_wins_over_confirmation() {
    let fx = Fx::new();
    let (mut scan, m) = scenario(&fx, 100, 50);
    scan.entries.push(fx.fake("big", 10, T0));
    let info = DestInfo {
        free_space: Some(5),
        ..fx.info(true)
    };
    let p = plan(&scan, Some(&m), &info, &sync(), &run(Trigger::Manual));
    assert!(matches!(
        p.verdict,
        Verdict::Abort {
            reason: SafetyReason::InsufficientSpace { .. }
        }
    ));
}

// ================================================================ first run, secrets

#[test]
fn first_run_and_new_secrets() {
    let fx = Fx::new();
    let scan = fx.scan(vec![
        fx.secret(".env", "A=1", T0),
        fx.src("notes.txt", "n", T0),
    ]);
    let p = fx.plan(&scan, None, &overwrite());
    assert!(p.first_run);
    assert_eq!(p.new_secrets, [".env"]);
    assert_eq!(p.counts.add, 2);

    let mut m = manifest(vec![rec(".env", 3, T0), rec("notes.txt", 1, T0)]);
    let p = fx.plan(&scan, Some(&m), &overwrite());
    assert!(!p.first_run);
    assert!(p.new_secrets.is_empty());

    m.remove("notes.txt");
    let mut entries = scan.entries.clone();
    entries.push(fx.secret("keys/id_rsa", "k", T0));
    let p = fx.plan(&fx.scan(entries), Some(&m), &overwrite());
    assert_eq!(p.new_secrets, ["keys/id_rsa"]);
}

// ================================================================ integration

#[test]
fn real_scanner_round_trip() {
    let fx = Fx::new();
    let root = fx.src.path();
    fs::write(root.join(".gitignore"), ".env\nconfig/local.json\n").unwrap();
    write(&root.join(".env"), "A=1", T0);
    write(&root.join("config/local.json"), "{}", T0);
    write(&root.join("src.rs"), "fn main(){}", T0);
    let opts = hermetic();
    let scan = scanner::scan(root, &opts).unwrap();
    let p1 = fx.plan(&scan, None, &sync());
    assert!(p1.first_run);
    assert_eq!(p1.counts.add, 2);
    assert_eq!(p1.new_secrets, [".env"]);
    assert_no_deletions(&p1);

    let mut m = Manifest::new(Uuid::new_v4());
    apply(&fx, &p1, &mut m);
    let scan = scanner::scan(root, &opts).unwrap();
    let p2 = fx.plan(&scan, Some(&m), &sync());
    assert!(p2.actions.is_empty(), "{:?}", p2.actions);
    assert_eq!(p2.counts.unchanged, 2);

    write(&root.join("config/local.json"), "{\"a\":1}", T0 + 60 * SEC);
    let scan = scanner::scan(root, &opts).unwrap();
    let p3 = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(p3.actions.len(), 1);
    assert_versions(
        &p3.actions[0].op,
        &[(
            "config/local.json",
            "versions/config/local.json/20261126-083000.json",
        )],
    );
}

#[test]
fn plan_serializes_for_the_ui() {
    let fx = Fx::new();
    let (scan, m) = scenario(&fx, 20, 5);
    let p = fx.plan(&scan, Some(&m), &sync());
    let json = serde_json::to_string(&p).unwrap();
    assert!(
        json.contains("\"verdict\":\"needs_confirmation\""),
        "{json}"
    );
    assert!(json.contains("\"kind\":\"move_to_deleted\""));
    let back: Plan = serde_json::from_str(&json).unwrap();
    assert_eq!(back, p);
}

// ================================================================ several repositories (11.6)

/// A minimal valid repository (Git's `is_git_directory`) at `dir`.
fn fake_repo(dir: &Path) {
    let g = dir.join(".git");
    fs::create_dir_all(g.join("objects")).unwrap();
    fs::create_dir_all(g.join("refs")).unwrap();
    fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

/// A target folder (not a repository) with repositories `names`, each
/// holding `n` ignored files `<name>/e<i>.env`.
fn multi_target(names: &[&str], n: usize) -> TempDir {
    let t = tempfile::tempdir().unwrap();
    for name in names {
        let r = join(t.path(), name);
        fake_repo(&r);
        fs::write(r.join(".gitignore"), "*.env\n").unwrap();
        for i in 0..n {
            write(&r.join(format!("e{i:02}.env")), "A=1", T0);
        }
    }
    t
}

/// First run over `t`, applied, with the repository list recorded.
fn first_run(fx: &Fx, t: &Path) -> Manifest {
    let scan = scanner::scan(t, &hermetic()).unwrap();
    let p = fx.plan(&scan, None, &sync());
    let mut m = Manifest::new(Uuid::new_v4());
    apply(fx, &p, &mut m);
    m.set_repos(p.repos.clone());
    m
}

fn deleted_paths(p: &Plan) -> Vec<&str> {
    p.deletions().map(|a| a.path.as_str()).collect()
}

#[test]
fn a_vanished_repository_keeps_its_files_while_others_sync() {
    let fx = Fx::new();
    let t = multi_target(&["a", "deep/b", "c"], 5);
    let m = first_run(&fx, t.path());
    assert_eq!(m.len(), 15);
    assert_eq!(m.repos(), ["a", "c", "deep/b"]);

    // Repository `a` is gone (removed, moved, or its drive is away); one
    // file of `c` was deleted.
    fs::remove_dir_all(t.path().join("a")).unwrap();
    fs::remove_file(t.path().join("c/e00.env")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    for trig in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), trig);
        assert!(p.deletion.holds.is_empty(), "{:?}", p.deletion.holds);
        assert_eq!(deleted_paths(&p), ["c/e00.env"]);
        assert_eq!(p.deletion.count, 1);
        assert_eq!(
            p.deletion.held_repos,
            [RepoHold {
                path: "a".into(),
                reasons: vec![RepoHoldReason::Missing],
                held: 5,
            }]
        );
        assert_eq!(p.verdict, Verdict::Proceed);
        // `a` stays in the list while it owns records.
        assert_eq!(p.repos, ["a", "c", "deep/b"]);
    }
}

#[test]
fn the_threshold_still_applies_to_the_other_repositories() {
    let fx = Fx::new();
    let t = multi_target(&["a", "b", "c"], 12);
    let m = first_run(&fx, t.path());
    assert_eq!(m.len(), 36);
    fs::remove_dir_all(t.path().join("a")).unwrap();
    // All 12 files of `c` deleted: 12 of 36 manifest entries (> 30%, >= 10).
    for i in 0..12 {
        fs::remove_file(t.path().join(format!("c/e{i:02}.env"))).unwrap();
    }
    fs::write(t.path().join("c/keep.env"), "x").unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(p.deletion.count, 12);
    assert_eq!(p.deletion.manifest_count, 36);
    assert!(p.deletion.exceeds_threshold);
    assert!(matches!(p.verdict, Verdict::NeedsConfirmation { .. }));
    let p = fx.plan_t(&scan, Some(&m), &sync(), Trigger::Watch);
    assert!(matches!(p.verdict, Verdict::Abort { .. }));
    assert_eq!(p.deletion.held_repos[0].path, "a");
}

#[test]
fn a_repository_without_gitignore_or_ignored_files_is_held() {
    let fx = Fx::new();
    let t = multi_target(&["a", "b"], 3);
    let m = first_run(&fx, t.path());
    fs::remove_file(t.path().join("a/.gitignore")).unwrap();
    fs::remove_file(t.path().join("b/e00.env")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(deleted_paths(&p), ["b/e00.env"]);
    assert_eq!(p.deletion.held_repos.len(), 1);
    let h = &p.deletion.held_repos[0];
    assert_eq!(h.path, "a");
    assert_eq!(h.held, 3);
    assert!(h.reasons.contains(&RepoHoldReason::NoGitignore));
    assert!(h.reasons.contains(&RepoHoldReason::NoIgnoredFiles));
    // Same rules for "Clean up files no longer in scope".
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    let paths: Vec<&str> = oc.actions.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(paths, ["b/e00.env"]);
    assert_eq!(oc.held_repos[0].path, "a");
}

#[test]
fn scan_warnings_hold_only_their_repository() {
    let fx = Fx::new();
    let t = multi_target(&["a", "b"], 3);
    let m = first_run(&fx, t.path());
    // An invalid nested `.git` inside `a`: a warning of `a`'s scan.
    fs::create_dir_all(t.path().join("a/sub/.git")).unwrap();
    fs::remove_file(t.path().join("a/e00.env")).unwrap();
    fs::remove_file(t.path().join("b/e00.env")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    assert_eq!(scan.warnings.len(), 1);
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(p.deletion.holds.is_empty());
    assert_eq!(deleted_paths(&p), ["b/e00.env"]);
    assert_eq!(
        p.deletion.held_repos[0].reasons,
        [RepoHoldReason::ScanWarnings { count: 1 }]
    );
    // A warning outside every repository holds everything.
    fs::remove_dir_all(t.path().join("a/sub")).unwrap();
    fs::create_dir_all(t.path().join("loose/.git")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert_eq!(
        p.deletion.holds,
        vec![DeletionHold::ScanWarnings { count: 1 }]
    );
}

#[test]
fn a_folder_that_becomes_a_repository_does_not_lose_its_backup() {
    let fx = Fx::new();
    let t = tempfile::tempdir().unwrap();
    fake_repo(t.path());
    fs::write(t.path().join(".gitignore"), "*.env\nsub/\n").unwrap();
    write(&t.path().join("top.env"), "A=1", T0);
    for i in 0..3 {
        write(&t.path().join(format!("sub/x{i}.dat")), "x", T0);
    }
    let m = first_run(&fx, t.path());
    assert_eq!(m.len(), 4);
    assert_eq!(m.repos(), [""]);
    // `sub` becomes a repository of its own, without a `.gitignore`: its
    // files are no longer ignored, but nothing is deleted.
    fake_repo(&t.path().join("sub"));
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert_eq!(p.deletion.held_repos[0].path, "sub");
    assert_eq!(p.deletion.held_repos[0].held, 3);
}

#[test]
fn no_repository_at_all_deletes_nothing() {
    let fx = Fx::new();
    let t = multi_target(&["a"], 3);
    let m = first_run(&fx, t.path());
    fs::remove_dir_all(t.path().join("a/.git")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    assert!(scan.repos.is_empty());
    for trig in ALL_TRIGGERS {
        let p = fx.plan_t(&scan, Some(&m), &sync(), trig);
        assert_no_deletions(&p);
        assert!(p.deletion.holds.contains(&DeletionHold::NoRepositories));
    }
    let oc = plan_orphan_cleanup(
        &scan,
        Some(&m),
        &fx.info(true),
        EncryptionPolicy::Off,
        started(),
    );
    assert!(oc.actions.is_empty());
    assert!(oc.holds.contains(&DeletionHold::NoRepositories));
}

#[test]
fn a_legacy_manifest_keeps_working_for_a_repository_target() {
    let fx = Fx::new();
    let root = fx.src.path();
    fs::write(root.join(".gitignore"), "*.env\n").unwrap();
    for i in 0..5 {
        write(&root.join(format!("{i}.env")), "A=1", T0);
    }
    let p1 = fx.plan(&scanner::scan(root, &hermetic()).unwrap(), None, &sync());
    // A 1.0 manifest: no repository list.
    let mut m = Manifest::new(Uuid::new_v4());
    apply(&fx, &p1, &mut m);
    assert_eq!(m.repos(), [""]);
    fs::remove_file(root.join("0.env")).unwrap();
    let p = fx.plan(
        &scanner::scan(root, &hermetic()).unwrap(),
        Some(&m),
        &sync(),
    );
    assert_eq!(deleted_paths(&p), ["0.env"]);
    assert!(p.deletion.held_repos.is_empty());
    assert_eq!(p.repos, [""]);
    // Same paths as the 1.0 scan.
    let paths: Vec<&str> = p1.actions.iter().map(|a| a.path.as_str()).collect();
    assert_eq!(paths, ["0.env", "1.env", "2.env", "3.env", "4.env"]);
}

// ------------------------------------------------- review regressions (11.6)

#[test]
fn repositories_with_a_common_name_prefix_are_kept_apart() {
    let fx = Fx::new();
    let t = multi_target(&["app", "app2"], 3);
    let m = first_run(&fx, t.path());
    fs::remove_dir_all(t.path().join("app2")).unwrap();
    fs::remove_file(t.path().join("app/e00.env")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(deleted_paths(&p), ["app/e00.env"]);
    assert_eq!(p.deletion.held_repos[0].path, "app2");
    assert_eq!(p.deletion.held_repos[0].held, 3);
}

/// A nested repository whose `.git` is removed (its code vendored into the
/// outer repository) is not held forever: the outer repository walks the
/// folder now and owns its records.
#[test]
fn a_nested_repository_absorbed_by_its_outer_repository_is_released() {
    let fx = Fx::new();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fake_repo(root);
    fs::write(root.join(".gitignore"), "*.env\n").unwrap();
    write(&root.join("top.env"), "A", T0);
    let sub = root.join("sub");
    fake_repo(&sub);
    fs::write(sub.join(".gitignore"), "*.env\n").unwrap();
    for i in 0..3 {
        write(&sub.join(format!("e{i}.env")), "A", T0);
    }
    let mut m = first_run(&fx, root);
    assert_eq!(m.repos(), ["", "sub"]);
    fs::remove_dir_all(sub.join(".git")).unwrap();
    let scan = scanner::scan(root, &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert!(
        p.deletion.held_repos.is_empty(),
        "{:?}",
        p.deletion.held_repos
    );
    assert_no_deletions(&p);
    assert_eq!(p.repos, [""]);
    apply(&fx, &p, &mut m);
    m.set_repos(p.repos.clone());
    // A later deletion in that folder is an ordinary one.
    fs::remove_file(sub.join("e0.env")).unwrap();
    let scan = scanner::scan(root, &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_eq!(deleted_paths(&p), ["sub/e0.env"]);
}

/// While the outer repository is held itself, the vanished one is not
/// absorbed (safe side), and it is recorded only while it owns records no
/// live repository backs up.
#[test]
fn a_vanished_repository_is_recorded_only_while_it_owns_unscanned_records() {
    let fx = Fx::new();
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    fake_repo(root);
    fs::write(root.join(".gitignore"), "*.env\n").unwrap();
    write(&root.join("top.env"), "A", T0);
    let sub = root.join("sub");
    fake_repo(&sub);
    fs::write(sub.join(".gitignore"), "*.env\n").unwrap();
    write(&sub.join("e0.env"), "A", T0);
    let m = first_run(&fx, root);
    fs::remove_dir_all(sub.join(".git")).unwrap();
    // A warning in the outer repository: it is held, `sub` stays missing.
    fs::create_dir_all(root.join("broken/.git")).unwrap();
    let scan = scanner::scan(root, &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    // `sub/e0.env` is scanned by the outer repository: nothing to keep
    // `sub` in the list for.
    assert_eq!(p.repos, [""]);
}

#[test]
fn forgetting_a_vanished_repository_releases_its_records() {
    let fx = Fx::new();
    let t = multi_target(&["a", "b"], 3);
    let mut m = first_run(&fx, t.path());
    fs::remove_dir_all(t.path().join("a")).unwrap();
    let scan = scanner::scan(t.path(), &hermetic()).unwrap();
    let p = fx.plan(&scan, Some(&m), &sync());
    assert_no_deletions(&p);
    assert_eq!(p.deletion.held_repos[0].path, "a");
    assert!(m.forget_repo("a"));
    let p = fx.plan(&scan, Some(&m), &sync());
    // The normal rules now: 3 of 6 is over 30% but under 10, so they go.
    assert!(p.deletion.held_repos.is_empty());
    assert_eq!(deleted_paths(&p), ["a/e00.env", "a/e01.env", "a/e02.env"]);
    assert_eq!(p.repos, ["b"]);
}

#[test]
fn items_of_secret_looking_files_are_flagged() {
    let fx = Fx::new();
    fx.dest_file(".env", "HELLO!", T0 + 100 * SEC);
    fx.dest_file("a", "HELLO!", T0 + 100 * SEC);
    let o = PlanOptions {
        dest_newer: DestNewerPolicy::WarnSkip,
        ..sync()
    };
    let mut env = fx.fake(".env", 5, T0 + 5 * SEC);
    env.is_secret = true;
    let scan = fx.scan(vec![env, fx.fake("a", 5, T0 + 5 * SEC)]);
    let m = manifest(vec![rec(".env", 5, T0), rec("a", 5, T0)]);
    let p = fx.plan(&scan, Some(&m), &o);
    assert!(item(&p, ".env").unwrap().is_secret);
    assert!(!item(&p, "a").unwrap().is_secret);
}
