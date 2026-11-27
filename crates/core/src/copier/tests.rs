//! Copier tests: real scanner + planner on fixture repos, temp folders and
//! dummy data only.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;
use crate::dest::{FORMAT_VERSION, LOCK_FILE_NAME, LockInfo, acquire_lock, create_identity};
use crate::planner::{
    self, DestInfo, EncryptionPolicy, Mode, PlanOptions, RunContext, Trigger, deleted_stamp,
    version_stamp,
};
use crate::scanner::{self, GlobalExcludes, IgnoreCase, PresetToggles, ScanOptions, ScanResult};

const T0: i64 = 1_700_000_000_000_000_000;
const SEC: i64 = 1_000_000_000;

fn at(secs: i64) -> OffsetDateTime {
    time::PrimitiveDateTime::new(
        time::Date::from_calendar_date(2026, time::Month::November, 26).unwrap(),
        time::Time::from_hms(8, 30, 0).unwrap(),
    )
    .assume_utc()
        + time::Duration::seconds(secs)
}

fn join(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for s in rel.split('/') {
        p.push(s);
    }
    p
}

fn set_mtime(path: &Path, ns: i64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_nanos(ns as u64))
        .unwrap();
}

fn mtime_of(path: &Path) -> i64 {
    system_time_ns(fs::symlink_metadata(path).unwrap().modified().unwrap())
}

/// Every `.gbtmp` file below `dir`.
fn temps(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                stack.push(e.path());
            } else if e.file_name().to_string_lossy().ends_with(".gbtmp") {
                out.push(e.path());
            }
        }
    }
    out
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn hermetic() -> ScanOptions {
    ScanOptions {
        global_excludes: GlobalExcludes::Disabled,
        ignore_case: IgnoreCase::Sensitive,
        presets: PresetToggles::all(false),
        ..Default::default()
    }
}

/// Test-only "encryption": a header and XOR. Streams like the real one will.
struct Xor;
const XOR_MAGIC: &[u8] = b"XOR1";

impl Encryptor for Xor {
    fn encrypt(&self, reader: &mut dyn Read, writer: &mut dyn Write) -> io::Result<()> {
        writer.write_all(XOR_MAGIC)?;
        let mut buf = [0u8; 4096];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            for b in &mut buf[..n] {
                *b ^= 0x5a;
            }
            writer.write_all(&buf[..n])?;
        }
    }
}

fn xor(data: &[u8]) -> Vec<u8> {
    let mut v = XOR_MAGIC.to_vec();
    v.extend(data.iter().map(|b| b ^ 0x5a));
    v
}

/// Monotonic clock moved by hand (shared with hooks).
#[derive(Clone)]
struct FakeMono {
    base: Instant,
    secs: Arc<AtomicU64>,
}

impl FakeMono {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            secs: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl MonotonicClock for FakeMono {
    fn now(&self) -> Instant {
        self.base + Duration::from_secs(self.secs.load(Ordering::SeqCst))
    }
}

#[derive(Default)]
struct RunOpts<'r> {
    enc: Option<&'r dyn Encryptor>,
    progress: Option<&'r mut dyn FnMut(Progress<'_>)>,
    mono: Option<&'r dyn MonotonicClock>,
    confirmed: bool,
    hook: Option<CopyHook<'r>>,
    before_rename: Option<CopyHook<'r>>,
    cancel: Option<Arc<AtomicBool>>,
    clock: Option<&'r dyn Clock>,
    checkpoint_changes: Option<u32>,
    hash_key: Option<&'r crate::crypto::HashKey>,
}

struct Fx {
    src: TempDir,
    dest_root: TempDir,
    project: PathBuf,
    meta: PathBuf,
    lock: LockGuard,
    backup_id: Uuid,
    manifest: Option<Manifest>,
    runs: u32,
}

impl Fx {
    fn new(gitignore: &str) -> Self {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join(".git")).unwrap();
        fs::write(src.path().join(".gitignore"), gitignore).unwrap();
        let dest_root = tempfile::tempdir().unwrap();
        let owner = Uuid::new_v4();
        let id = create_identity(dest_root.path(), "proj", "test-host", owner, at(0)).unwrap();
        let project = dest_root.path().join("proj");
        let meta = project.join(META_DIR_NAME);
        let lock = acquire_lock(&meta, "test-host", owner, &SystemClock)
            .unwrap()
            .guard;
        Self {
            src,
            dest_root,
            project,
            meta,
            lock,
            backup_id: id.backup_id,
            manifest: None,
            runs: 0,
        }
    }

    fn src_path(&self, rel: &str) -> PathBuf {
        join(self.src.path(), rel)
    }

    fn write_src(&self, rel: &str, content: &[u8], mtime: i64) {
        let p = self.src_path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        set_mtime(&p, mtime);
    }

    fn dest(&self, rel: &str) -> PathBuf {
        join(&self.project, rel)
    }

    fn meta_file(&self, rel: &str) -> PathBuf {
        join(&self.meta, rel)
    }

    fn scan(&self) -> ScanResult {
        scanner::scan(self.src.path(), &hermetic()).unwrap()
    }

    /// Plans the next run, started `secs` after the reference time.
    fn plan(&mut self, opts: &PlanOptions, secs: i64) -> Plan {
        self.runs += 1;
        let scan = self.scan();
        let info = DestInfo {
            project_dir: &self.project,
            case_sensitive: dest::probe_case_sensitive(&self.meta).unwrap(),
            free_space: Some(u64::MAX),
        };
        let run = RunContext {
            trigger: Trigger::Manual,
            run_id: format!("run-{}", self.runs),
            started_at: at(secs),
        };
        planner::plan(&scan, self.manifest.as_ref(), &info, opts, &run)
    }

    fn exec_with(&mut self, plan: &Plan, o: RunOpts<'_>) -> RunReport {
        let backup_id = self.backup_id;
        let manifest = self
            .manifest
            .get_or_insert_with(|| Manifest::new(backup_id));
        let mut ctx = CopyContext::new(
            &self.project,
            &self.meta,
            &mut self.lock,
            o.enc.unwrap_or(&NoEncryptor),
        );
        ctx.progress = o.progress.map(|p| p as &mut dyn FnMut(Progress<'_>));
        if let Some(m) = o.mono {
            ctx.monotonic = m;
        }
        if let Some(c) = o.cancel {
            ctx.cancel = c;
        }
        ctx.confirmed = o.confirmed;
        ctx.hash_key = o.hash_key;
        ctx.after_copy = o.hook;
        ctx.before_rename = o.before_rename;
        if let Some(c) = o.clock {
            ctx.clock = c;
        }
        if let Some(n) = o.checkpoint_changes {
            ctx.checkpoint_changes = n;
        }
        execute(plan, manifest, &mut ctx)
    }

    fn exec(&mut self, plan: &Plan) -> RunReport {
        self.exec_with(plan, RunOpts::default())
    }

    fn run(&mut self, opts: &PlanOptions, secs: i64) -> (Plan, RunReport) {
        let p = self.plan(opts, secs);
        let r = self.exec(&p);
        (p, r)
    }

    fn m(&self) -> &Manifest {
        self.manifest.as_ref().unwrap()
    }

    fn disk_manifest(&self) -> Manifest {
        Manifest::load(&self.meta, self.backup_id).unwrap().unwrap()
    }
}

fn opts() -> PlanOptions {
    PlanOptions::default()
}

fn sync() -> PlanOptions {
    PlanOptions {
        mode: Mode::Sync,
        ..Default::default()
    }
}

fn report<'r>(r: &'r RunReport, path: &str) -> &'r ActionReport {
    r.actions
        .iter()
        .find(|a| a.path == path)
        .unwrap_or_else(|| panic!("no action for {path}: {r:?}"))
}

fn outcome<'r>(r: &'r RunReport, path: &str) -> &'r Outcome {
    &report(r, path).outcome
}

fn assert_failed(r: &RunReport, path: &str) -> CopyError {
    match outcome(r, path) {
        Outcome::Failed { error } => error.clone(),
        o => panic!("{path}: expected Failed, got {o:?}"),
    }
}

// ---------------------------------------------------------------- basics

#[test]
fn first_run_adds_files_and_records_dest_metadata() {
    let mut fx = Fx::new("*.env\n*.json\n");
    fx.write_src("a.env", b"A=1", T0);
    fx.write_src("cfg/local.json", b"{}", T0 + SEC);
    fx.write_src("tracked.txt", b"t", T0);
    let (p, r) = fx.run(&opts(), 0);
    assert!(p.first_run);
    assert_eq!(p.counts.add, 2);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(r.counts.added, 2);
    assert_eq!(r.bytes_written, 5);
    assert!(r.manifest_saved);
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"A=1");
    assert_eq!(fs::read(fx.dest("cfg/local.json")).unwrap(), b"{}");
    assert!(!fx.dest("tracked.txt").exists());
    // mtime preserved.
    assert_eq!(mtime_of(&fx.dest("a.env")), T0);
    assert_eq!(mtime_of(&fx.dest("cfg/local.json")), T0 + SEC);

    let e = fx.m().get("cfg/local.json").unwrap().clone();
    assert_eq!(e.size, 2);
    assert_eq!(e.mtime_ns, T0 + SEC);
    assert_eq!(e.dest_size, Some(2));
    assert_eq!(e.dest_mtime_ns, Some(T0 + SEC));
    assert_eq!(e.first_backup, "run-1");
    assert_eq!(e.last_backup, "run-1");
    assert_eq!(e.hash, None);
    assert!(!e.encrypted);
    assert_eq!(&fx.disk_manifest(), fx.m());
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn second_run_is_unchanged() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A=1", T0);
    fx.write_src("b/c.env", b"C=1", T0);
    fx.run(&opts(), 0);
    let before = fs::read(fx.meta.join(dest::MANIFEST_FILE_NAME)).unwrap();
    let (p, r) = fx.run(&opts(), 1);
    assert!(p.actions.is_empty(), "{:?}", p.actions);
    assert_eq!(p.counts.unchanged, 2);
    assert_eq!(r.status, RunStatus::Success);
    assert!(r.manifest_saved);
    // Nothing changed: the manifest file is not rewritten.
    assert_eq!(
        fs::read(fx.meta.join(dest::MANIFEST_FILE_NAME)).unwrap(),
        before
    );
}

#[test]
fn update_keeps_versions_and_prunes_to_generations() {
    let mut fx = Fx::new("*.json\n");
    let o = PlanOptions {
        version_generations: 2,
        ..opts()
    };
    fx.write_src("cfg/local.json", b"v0", T0);
    fx.run(&o, 0);
    for k in 1..=4i64 {
        fx.write_src("cfg/local.json", format!("v{k}").as_bytes(), T0 + k * SEC);
        let (p, r) = fx.run(&o, k);
        assert!(matches!(
            p.actions[0].op,
            Op::Update {
                keep_version: true,
                ..
            }
        ));
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
        assert_eq!(r.counts.updated, 1);
        let notes = &report(&r, "cfg/local.json").notes;
        assert!(
            notes.iter().any(|n| matches!(n, ActionNote::Moved { .. })),
            "{notes:?}"
        );
        assert_eq!(
            k >= 3,
            notes
                .iter()
                .any(|n| matches!(n, ActionNote::VersionsPruned { .. })),
            "run {k}: {notes:?}"
        );
    }
    assert_eq!(fs::read(fx.dest("cfg/local.json")).unwrap(), b"v4");
    let vdir = fx.meta_file("versions/cfg/local.json");
    assert_eq!(
        names_in(&vdir),
        [
            format!("{}.json", version_stamp(at(3))),
            format!("{}.json", version_stamp(at(4)))
        ]
    );
    assert_eq!(
        fs::read(vdir.join(format!("{}.json", version_stamp(at(3))))).unwrap(),
        b"v2"
    );
    // A version keeps the mtime of the copy it was.
    assert_eq!(
        mtime_of(&vdir.join(format!("{}.json", version_stamp(at(4))))),
        T0 + 3 * SEC
    );
    let e = fx.m().get("cfg/local.json").unwrap();
    assert_eq!(e.first_backup, "run-1");
    assert_eq!(e.last_backup, "run-5");
    assert_eq!(e.dest_mtime_ns, Some(T0 + 4 * SEC));
}

#[test]
fn update_without_versions_replaces_in_place() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        versions: false,
        ..opts()
    };
    fx.write_src("a.env", b"old", T0);
    fx.run(&o, 0);
    fx.write_src("a.env", b"newer", T0 + SEC);
    let (p, r) = fx.run(&o, 1);
    assert_eq!(
        p.actions[0].op,
        Op::Update {
            keep_version: false,
            versions: vec![]
        }
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"newer");
    assert!(!fx.meta_file("versions").exists());
    assert_eq!(fx.m().get("a.env").unwrap().dest_size, Some(5));
}

#[test]
fn create_dir_action_creates_the_empty_folder() {
    let mut fx = Fx::new("cache/\n");
    fs::create_dir_all(fx.src_path("cache")).unwrap();
    let (p, r) = fx.run(&opts(), 0);
    assert_eq!(p.counts.create_dir, 1);
    assert_eq!(r.counts.dirs_created, 1, "{r:?}");
    assert!(fx.dest("cache").is_dir());
}

// ---------------------------------------------------------------- sync deletion

#[test]
fn sync_deletion_moves_to_deleted_and_removes_empty_parents() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a/b/c.env", b"C=1", T0);
    fx.write_src("keep.env", b"K=1", T0);
    fx.write_src("x/y.env", b"Y=1", T0);
    fx.write_src("x/z.env", b"Z=1", T0);
    fx.run(&sync(), 0);
    fs::remove_dir_all(fx.src_path("a")).unwrap();
    fs::remove_file(fx.src_path("x/y.env")).unwrap();
    let (p, r) = fx.run(&sync(), 1);
    assert_eq!(p.counts.delete, 2, "{:?}", p.actions);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(r.counts.moved_to_deleted, 2);
    let stamp = deleted_stamp(at(1));
    assert_eq!(
        fs::read(fx.meta_file(&format!("deleted/{stamp}/a/b/c.env"))).unwrap(),
        b"C=1"
    );
    assert_eq!(
        fs::read(fx.meta_file(&format!("deleted/{stamp}/x/y.env"))).unwrap(),
        b"Y=1"
    );
    // Empty parents removed, the non-empty one kept, the project kept.
    assert!(!fx.dest("a").exists());
    assert!(fx.dest("x/z.env").exists());
    assert!(fx.project.is_dir());
    assert!(fx.meta.is_dir());
    let notes = &report(&r, "a/b/c.env").notes;
    assert!(
        notes.contains(&ActionNote::EmptyFoldersRemoved {
            folders: vec!["a/b".into(), "a".into()]
        }),
        "{notes:?}"
    );
    assert!(fx.m().get("a/b/c.env").is_none());
    assert!(fx.m().get("x/y.env").is_none());
    assert!(fx.m().get("keep.env").is_some());
    assert!(fx.disk_manifest().get("a/b/c.env").is_none());
}

#[test]
fn deletion_of_already_gone_copy_is_skipped_not_an_error() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("gone.env", b"G", T0);
    fx.write_src("keep.env", b"K", T0);
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("gone.env")).unwrap();
    let p = fx.plan(&sync(), 1);
    assert!(matches!(p.actions[0].op, Op::MoveToDeleted { .. }));
    fs::remove_file(fx.dest("gone.env")).unwrap();
    let r = fx.exec(&p);
    assert_eq!(
        outcome(&r, "gone.env"),
        &Outcome::Skipped {
            reason: SkipReason::AlreadyGone
        }
    );
    assert_eq!(r.status, RunStatus::Success);
    assert!(fx.m().get("gone.env").is_none());
}

#[test]
fn deleted_name_collision_uses_a_sibling_run_folder() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("x.env", b"mine", T0);
    fx.write_src("keep.env", b"K", T0);
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("x.env")).unwrap();
    let stamp = deleted_stamp(at(1));
    let taken = fx.meta_file(&format!("deleted/{stamp}/x.env"));
    fs::create_dir_all(taken.parent().unwrap()).unwrap();
    fs::write(&taken, b"earlier run in the same second").unwrap();
    let (_, r) = fx.run(&sync(), 1);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(fs::read(&taken).unwrap(), b"earlier run in the same second");
    assert_eq!(
        fs::read(fx.meta_file(&format!("deleted/{stamp}-2/x.env"))).unwrap(),
        b"mine"
    );
    // The file name itself is never altered.
    assert!(!fx.meta_file(&format!("deleted/{stamp}/x-2.env")).exists());
}

// ---------------------------------------------------------------- never clobber

#[test]
fn file_appearing_at_add_target_is_not_clobbered() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"source", T0);
    let p = fx.plan(&opts(), 0);
    fs::write(fx.dest("a.env"), b"someone else's").unwrap();
    let r = fx.exec(&p);
    assert!(matches!(
        assert_failed(&r, "a.env"),
        CopyError::DestChangedSincePlan { .. }
    ));
    assert_eq!(r.status, RunStatus::PartialFailure);
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"someone else's");
    assert!(fx.m().get("a.env").is_none());
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn file_appearing_during_copy_is_not_clobbered() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"source", T0);
    let p = fx.plan(&opts(), 0);
    let target = fx.dest("a.env");
    let hook: CopyHook<'_> = Box::new(move |_| fs::write(&target, b"raced in").unwrap());
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            ..Default::default()
        },
    );
    assert!(
        matches!(outcome(&r, "a.env"), Outcome::Failed { .. }),
        "{r:?}"
    );
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"raced in");
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn rename_noreplace_never_replaces() {
    let d = tempfile::tempdir().unwrap();
    let base = verbatim_path(d.path());
    let (a, b, c) = (base.join("a"), base.join("b"), base.join("c"));
    fs::write(&a, b"A").unwrap();
    fs::write(&b, b"B").unwrap();
    let e = fsops::rename_noreplace(&a, &b).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&a).unwrap(), b"A");
    assert_eq!(fs::read(&b).unwrap(), b"B");
    fsops::rename_noreplace(&a, &c).unwrap();
    assert!(!a.exists());
    assert_eq!(fs::read(&c).unwrap(), b"A");
}

#[test]
fn dest_edited_after_plan_fails_the_update() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"v1", T0);
    fx.run(&opts(), 0);
    fx.write_src("a.env", b"v2", T0 + SEC);
    let p = fx.plan(&opts(), 1);
    assert!(matches!(p.actions[0].op, Op::Update { .. }));
    fs::write(fx.dest("a.env"), b"edited at the destination").unwrap();
    let r = fx.exec(&p);
    assert!(matches!(
        assert_failed(&r, "a.env"),
        CopyError::DestChangedSincePlan { .. }
    ));
    assert_eq!(
        fs::read(fx.dest("a.env")).unwrap(),
        b"edited at the destination"
    );
    assert!(!fx.meta_file("versions").exists());
    assert_eq!(fx.m().get("a.env").unwrap().last_backup, "run-1");
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn source_changed_during_copy_fails_without_partial_output() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"original", T0);
    fx.write_src("b.env", b"other", T0);
    let p = fx.plan(&opts(), 0);
    let src = fx.src_path("a.env");
    let hook: CopyHook<'_> = Box::new(move |a: &Action| {
        if a.path == "a.env" {
            let mut f = fs::OpenOptions::new().append(true).open(&src).unwrap();
            f.write_all(b" and more").unwrap();
        }
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            ..Default::default()
        },
    );
    assert_eq!(
        assert_failed(&r, "a.env"),
        CopyError::SourceChangedDuringCopy
    );
    assert_eq!(outcome(&r, "b.env"), &Outcome::Done);
    assert_eq!(r.status, RunStatus::PartialFailure);
    assert!(!fx.dest("a.env").exists());
    assert!(temps(&fx.project).is_empty());
    assert!(fx.m().get("a.env").is_none());
}

#[test]
fn paths_outside_the_project_are_refused() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    let base = p.actions[0].clone();
    let mut evil = p.clone();
    evil.actions = vec![
        Action {
            path: "../evil.env".into(),
            stored_name: "../evil.env".into(),
            ..base.clone()
        },
        Action {
            path: ".gitignored-backup/manifest.json".into(),
            stored_name: ".gitignored-backup/manifest.json".into(),
            ..base.clone()
        },
        Action {
            path: ".GITIGNORED-BACKUP/x".into(),
            stored_name: ".GITIGNORED-BACKUP/x".into(),
            ..base.clone()
        },
        Action {
            op: Op::Update {
                keep_version: true,
                versions: vec![VersionMove {
                    stored_name: "a.env".into(),
                    version_path: "versions/../../escape".into(),
                    expected_size: 1,
                    expected_mtime_ns: T0,
                }],
            },
            ..base.clone()
        },
        Action {
            op: Op::MoveToDeleted {
                deleted_path: "versions/a.env".into(),
            },
            source_path: None,
            expected_dest: ExpectedDest::File {
                size: 1,
                mtime_ns: T0,
            },
            ..base.clone()
        },
    ];
    let r = fx.exec(&evil);
    assert_eq!(r.actions.len(), 5);
    for a in &r.actions {
        assert!(
            matches!(
                &a.outcome,
                Outcome::Failed {
                    error: CopyError::InvalidPath { .. } | CopyError::InvalidAction { .. }
                }
            ),
            "{a:?}"
        );
    }
    assert!(!fx.dest_root.path().join("evil.env").exists());
    assert!(fx.m().is_empty());
    assert!(!fx.dest("a.env").exists());
}

#[cfg(unix)]
#[test]
fn linked_destination_folder_is_refused() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("link/x.env", b"X", T0);
    fx.run(&sync(), 0);
    // Replace the backed-up folder by a link to a folder outside the project.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("x.env"), b"X").unwrap();
    set_mtime(&outside.path().join("x.env"), T0);
    fs::remove_dir_all(fx.dest("link")).unwrap();
    std::os::unix::fs::symlink(outside.path(), fx.dest("link")).unwrap();
    fs::remove_dir_all(fx.src_path("link")).unwrap();
    let (p, r) = fx.run(&sync(), 1);
    assert!(matches!(p.actions[0].op, Op::MoveToDeleted { .. }));
    assert!(matches!(
        assert_failed(&r, "link/x.env"),
        CopyError::InvalidPath { .. }
    ));
    assert_eq!(fs::read(outside.path().join("x.env")).unwrap(), b"X");
}

// ---------------------------------------------------------------- sources

#[cfg(windows)]
#[test]
fn locked_source_is_skipped_and_the_run_partially_fails() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut fx = Fx::new("*.env\n");
    fx.write_src("locked.env", b"L", T0);
    fx.write_src("ok.env", b"O", T0);
    let p = fx.plan(&opts(), 0);
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(fx.src_path("locked.env"))
        .unwrap();
    let r = fx.exec(&p);
    drop(held);
    assert!(
        matches!(
            outcome(&r, "locked.env"),
            Outcome::Skipped {
                reason: SkipReason::SourceLocked { .. }
            }
        ),
        "{r:?}"
    );
    assert_eq!(outcome(&r, "ok.env"), &Outcome::Done);
    assert_eq!(r.status, RunStatus::PartialFailure);
    assert_eq!(r.counts.errors, 1);
    assert!(!fx.dest("locked.env").exists());
    assert!(temps(&fx.project).is_empty());
}

#[cfg(unix)]
#[test]
fn unreadable_source_is_skipped_and_the_run_partially_fails() {
    use std::os::unix::fs::PermissionsExt;
    let mut fx = Fx::new("*.env\n");
    fx.write_src("secret.env", b"S", T0);
    fx.write_src("ok.env", b"O", T0);
    let p = fx.plan(&opts(), 0);
    let sp = fx.src_path("secret.env");
    fs::set_permissions(&sp, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&sp).is_ok() {
        return; // running as root: permissions are not enforced
    }
    let r = fx.exec(&p);
    fs::set_permissions(&sp, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        outcome(&r, "secret.env"),
        Outcome::Skipped {
            reason: SkipReason::SourceAccessDenied { .. }
        }
    ));
    assert_eq!(r.status, RunStatus::PartialFailure);
    assert!(!fx.dest("secret.env").exists());
}

#[test]
fn vanished_source_is_skipped() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    fs::remove_file(fx.src_path("a.env")).unwrap();
    let r = fx.exec(&p);
    assert_eq!(
        outcome(&r, "a.env"),
        &Outcome::Skipped {
            reason: SkipReason::SourceVanished
        }
    );
    assert_eq!(r.status, RunStatus::Success);
}

// ---------------------------------------------------------------- attributes

#[cfg(windows)]
fn set_ro(p: &Path, ro: bool) {
    let mut perm = fs::metadata(p).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(ro);
    fs::set_permissions(p, perm).unwrap();
}

#[cfg(windows)]
#[test]
fn read_only_attribute_is_preserved_and_does_not_block_updates() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        version_generations: 1,
        ..opts()
    };
    let sp = fx.src_path("ro.env");
    let write_ro = |fx: &Fx, content: &[u8], mtime: i64| {
        if sp.exists() {
            set_ro(&sp, false);
        }
        fx.write_src("ro.env", content, mtime);
        set_ro(&sp, true);
    };
    write_ro(&fx, b"v0", T0);
    let (_, r) = fx.run(&o, 0);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert!(
        fs::metadata(fx.dest("ro.env"))
            .unwrap()
            .permissions()
            .readonly()
    );
    assert_eq!(mtime_of(&fx.dest("ro.env")), T0);
    // Two updates keeping versions (the second prunes a read-only version).
    for k in 1..=2i64 {
        write_ro(&fx, format!("v{k}").as_bytes(), T0 + k * SEC);
        let (_, r) = fx.run(&o, k);
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
    }
    assert_eq!(fs::read(fx.dest("ro.env")).unwrap(), b"v2");
    assert!(
        fs::metadata(fx.dest("ro.env"))
            .unwrap()
            .permissions()
            .readonly()
    );
    let vdir = fx.meta_file("versions/ro.env");
    assert_eq!(names_in(&vdir).len(), 1);
    // Versions off: the read-only target is replaced in place.
    let off = PlanOptions {
        versions: false,
        ..opts()
    };
    write_ro(&fx, b"v3", T0 + 3 * SEC);
    let (_, r) = fx.run(&off, 3);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(fs::read(fx.dest("ro.env")).unwrap(), b"v3");
    assert!(
        fs::metadata(fx.dest("ro.env"))
            .unwrap()
            .permissions()
            .readonly()
    );
    // Let the temp dirs be removed.
    set_ro(&sp, false);
    set_ro(&fx.dest("ro.env"), false);
    for n in names_in(&vdir) {
        set_ro(&vdir.join(n), false);
    }
}

#[cfg(unix)]
#[test]
fn unix_permission_bits_are_preserved() {
    use std::os::unix::fs::PermissionsExt;
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    fs::set_permissions(fx.src_path("a.env"), fs::Permissions::from_mode(0o640)).unwrap();
    fx.write_src("b.sh.env", b"B", T0);
    fs::set_permissions(fx.src_path("b.sh.env"), fs::Permissions::from_mode(0o751)).unwrap();
    let (_, r) = fx.run(&opts(), 0);
    assert_eq!(r.status, RunStatus::Success);
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&fx.dest("a.env")), 0o640);
    assert_eq!(mode(&fx.dest("b.sh.env")), 0o751);
    assert_eq!(mtime_of(&fx.dest("a.env")), T0);
}

// ---------------------------------------------------------------- versions

#[test]
fn version_collision_in_the_same_second_gets_a_suffix() {
    let mut fx = Fx::new("*.json\n");
    fx.write_src("cfg/local.json", b"v0", T0);
    fx.run(&opts(), 0);
    for k in 1..=2 {
        fx.write_src("cfg/local.json", format!("v{k}").as_bytes(), T0 + k * SEC);
        let (_, r) = fx.run(&opts(), 5); // same started_at
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
    }
    let s = version_stamp(at(5));
    let vdir = fx.meta_file("versions/cfg/local.json");
    assert_eq!(
        names_in(&vdir),
        [format!("{s}-2.json"), format!("{s}.json")]
    );
    assert_eq!(fs::read(vdir.join(format!("{s}.json"))).unwrap(), b"v0");
    assert_eq!(fs::read(vdir.join(format!("{s}-2.json"))).unwrap(), b"v1");
}

#[test]
fn pruning_ignores_files_that_are_not_versions() {
    let mut fx = Fx::new("*.json\n");
    let o = PlanOptions {
        version_generations: 2,
        ..opts()
    };
    fx.write_src("a.json", b"v0", T0);
    fx.run(&o, 0);
    let vdir = fx.meta_file("versions/a.json");
    fs::create_dir_all(vdir.join("20200101-000000")).unwrap();
    for name in [
        "notes.txt",
        "20200101-000000.json.bak",
        "20200101-000000-01.json",
        "20200101-000000-1.json",
        "x20200101-000000.json",
        "20200101-000000.json",
        "20200102-000000.json",
        "20200103-000000-2.json",
    ] {
        fs::write(vdir.join(name), b"x").unwrap();
    }
    fx.write_src("a.json", b"v1", T0 + SEC);
    let (_, r) = fx.run(&o, 1);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    let new = format!("{}.json", version_stamp(at(1)));
    let mut want: Vec<String> = [
        "20200101-000000",
        "notes.txt",
        "20200101-000000.json.bak",
        "20200101-000000-01.json",
        "20200101-000000-1.json",
        "x20200101-000000.json",
        "20200103-000000-2.json",
        new.as_str(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    want.sort();
    assert_eq!(names_in(&vdir), want);
}

#[test]
fn version_just_moved_is_never_pruned() {
    // A clock set back: older versions carry later stamps than this run.
    let mut fx = Fx::new("*.json\n");
    let o = PlanOptions {
        version_generations: 1,
        ..opts()
    };
    fx.write_src("a.json", b"v0", T0);
    fx.run(&o, 0);
    let vdir = fx.meta_file("versions/a.json");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("20991231-235959.json"), b"future").unwrap();
    fx.write_src("a.json", b"v1", T0 + SEC);
    let (_, r) = fx.run(&o, 1);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    let new = format!("{}.json", version_stamp(at(1)));
    assert_eq!(names_in(&vdir), std::slice::from_ref(&new));
    assert_eq!(fs::read(vdir.join(new)).unwrap(), b"v0");
}

#[test]
fn version_move_whose_source_vanished_is_skipped() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("new.env", b"N", T0);
    let mut p = fx.plan(&opts(), 0);
    p.actions[0].op = Op::Update {
        keep_version: true,
        versions: vec![VersionMove {
            stored_name: "old.env".into(),
            version_path: format!("versions/new.env/{}.env", version_stamp(at(0))),
            expected_size: 3,
            expected_mtime_ns: T0,
        }],
    };
    let r = fx.exec(&p);
    assert_eq!(outcome(&r, "new.env"), &Outcome::Done, "{r:?}");
    assert!(
        report(&r, "new.env")
            .notes
            .contains(&ActionNote::MoveSourceGone {
                stored_name: "old.env".into()
            })
    );
    assert_eq!(r.status, RunStatus::Success);
    assert_eq!(fs::read(fx.dest("new.env")).unwrap(), b"N");
}

#[test]
fn version_and_temp_names() {
    assert_eq!(
        with_suffix("versions/a/20261126-083000.json", 2),
        "versions/a/20261126-083000-2.json"
    );
    assert_eq!(
        with_suffix("versions/.env/20261126-083000", 3),
        "versions/.env/20261126-083000-3"
    );
    assert_eq!(with_suffix("deleted/s/.env", 2), "deleted/s/.env-2");
    assert_eq!(with_suffix("deleted/s/a.tar.gz", 2), "deleted/s/a.tar-2.gz");
    assert_eq!(
        collision_candidate("deleted/2026-11-26_083000/a/x.env", DELETED_DIR, 2),
        "deleted/2026-11-26_083000-2/a/x.env"
    );
    assert_eq!(
        collision_candidate("deleted/2026-11-26_083000/x.env", DELETED_DIR, 1),
        "deleted/2026-11-26_083000/x.env"
    );
    assert_eq!(
        collision_candidate("versions/a/20261126-083000.json", VERSIONS_DIR, 3),
        "versions/a/20261126-083000-3.json"
    );
    assert_eq!(
        parse_version_name("20261126-083000"),
        Some(("20261126-083000", 1))
    );
    assert_eq!(
        parse_version_name("20261126-083000.age"),
        Some(("20261126-083000", 1))
    );
    assert_eq!(
        parse_version_name("20261126-083000-12.json"),
        Some(("20261126-083000", 12))
    );
    for bad in [
        "20261126-08300",
        "20261126_083000",
        "20261126-083000-1",
        "20261126-083000-02",
        "20261126-083000-",
        "20261126-083000.a.b",
        "20261126-083000x",
        "2026112a-083000",
        "note.txt",
    ] {
        assert_eq!(parse_version_name(bad), None, "{bad}");
    }
    assert!(fsops::is_copier_temp_name(&fsops::temp_name_for("a.env")));
    assert!(fsops::is_copier_temp_name(
        ".x.0123456789abcdef0123456789abcdef.gbtmp"
    ));
    for bad in [
        ".x.gbtmp",
        "..0123456789abcdef0123456789abcdef.gbtmp",
        ".x.0123456789ABCDEF0123456789ABCDEF.gbtmp",
        ".x.0123456789abcdef0123456789abcde.gbtmp",
        "x.0123456789abcdef0123456789abcdef.gbtmp",
        ".notours.gbtmp",
    ] {
        assert!(!fsops::is_copier_temp_name(bad), "{bad}");
    }
    let long = "é".repeat(200);
    let t = fsops::temp_name_for(&long);
    assert!(t.len() <= 255 && fsops::is_copier_temp_name(&t));
}

// ---------------------------------------------------------------- encryption

fn test_key() -> crate::crypto::HashKey {
    crate::crypto::HashKey::from_bytes([7u8; 32])
}

#[test]
fn encrypted_add_stores_age_file_with_keyed_hash_and_source_mtime() {
    let mut fx = Fx::new(
        "*.env
",
    );
    let key = test_key();
    let o = PlanOptions {
        encryption: EncryptionPolicy::All,
        hash_key: Some(key.clone()),
        ..opts()
    };
    let plain = b"SECRET=dummy-value".as_slice();
    fx.write_src(".env", plain, T0);
    let p = fx.plan(&o, 0);
    assert!(p.actions[0].encrypted);
    let r = fx.exec_with(
        &p,
        RunOpts {
            enc: Some(&Xor),
            hash_key: Some(&key),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert!(!fx.dest(".env").exists());
    let stored = fs::read(fx.dest(".env.age")).unwrap();
    assert_eq!(stored, xor(plain));
    assert_eq!(mtime_of(&fx.dest(".env.age")), T0);
    let e = fx.m().get(".env").unwrap();
    assert!(e.encrypted);
    assert_eq!(e.stored_name, ".env.age");
    assert_eq!(e.size, plain.len() as u64);
    assert_eq!(e.hash.as_deref(), Some(key.hash_bytes(plain).as_str()));
    assert!(e.hash.as_deref().unwrap().starts_with("k1:"));
    assert_eq!(e.dest_size, Some(stored.len() as u64));
    assert_eq!(report(&r, ".env").bytes_written, stored.len() as u64);
    // Next run: unchanged.
    let p2 = fx.plan(&o, 1);
    assert!(p2.actions.is_empty(), "{:?}", p2.actions);
}

/// The destination manifest never holds the plain BLAKE3 of an encrypted
/// file (offline guessing of short secrets), with or without the local key;
/// plain files keep their plain hash.
#[test]
fn destination_manifest_has_no_plaintext_hash_for_encrypted_entries() {
    for with_key in [true, false] {
        let mut fx = Fx::new(
            "*.env
*.json
",
        );
        let key = test_key();
        let o = PlanOptions {
            encryption: EncryptionPolicy::SecretsOnly,
            compare: crate::planner::Compare::Hash,
            hash_key: with_key.then(|| key.clone()),
            ..opts()
        };
        let secret = b"PASSWORD=hunter2".as_slice();
        let plain = b"{}".as_slice();
        fx.write_src(".env", secret, T0);
        fx.write_src("a.json", plain, T0);
        let p = fx.plan(&o, 0);
        let r = fx.exec_with(
            &p,
            RunOpts {
                enc: Some(&Xor),
                hash_key: with_key.then_some(&key),
                ..Default::default()
            },
        );
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
        let text = fs::read_to_string(fx.meta_file("manifest.json")).unwrap();
        let plain_hash = blake3::hash(secret).to_hex().to_string();
        assert!(!text.contains(&plain_hash), "{text}");
        let e = fx.disk_manifest().get(".env").unwrap().clone();
        if with_key {
            assert_eq!(e.hash, Some(key.hash_bytes(secret)));
        } else {
            assert_eq!(e.hash, None);
        }
        let j = fx.disk_manifest().get("a.json").unwrap().clone();
        assert_eq!(j.hash, Some(blake3::hash(plain).to_hex().to_string()));
    }
}

/// Hash comparison of encrypted entries uses the keyed hash; a missing key
/// or a plain (legacy) hash means "unknown": copy again or re-record, never
/// compare with a plain hash.
#[test]
fn hash_compare_of_encrypted_entries_uses_the_local_key() {
    use crate::planner::Compare;
    let key = test_key();
    let with_key = PlanOptions {
        encryption: EncryptionPolicy::All,
        compare: Compare::Hash,
        hash_key: Some(key.clone()),
        ..opts()
    };
    let no_key = PlanOptions {
        hash_key: None,
        ..with_key.clone()
    };
    let run = |fx: &mut Fx, o: &PlanOptions, secs: i64| {
        let p = fx.plan(o, secs);
        let r = fx.exec_with(
            &p,
            RunOpts {
                enc: Some(&Xor),
                hash_key: o.hash_key.as_ref(),
                ..Default::default()
            },
        );
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
        p
    };

    let mut fx = Fx::new(
        "*.env
",
    );
    fx.write_src("s.env", b"same content", T0);
    run(&mut fx, &with_key, 0);
    // Touched but same content: keyed hashes match -> only the record.
    set_mtime(&fx.src_path("s.env"), T0 + 10 * SEC);
    let p = run(&mut fx, &with_key, 1);
    assert_eq!(p.actions.len(), 1);
    assert!(
        matches!(
            p.actions[..],
            [Action {
                op: Op::RefreshRecord,
                ..
            }]
        ),
        "{:?}",
        p.actions
    );
    assert_eq!(
        fx.m().get("s.env").unwrap().hash,
        Some(key.hash_bytes(b"same content"))
    );

    // Touched again, but the key is missing (other PC, reinstall): copied.
    set_mtime(&fx.src_path("s.env"), T0 + 20 * SEC);
    let p = run(&mut fx, &no_key, 2);
    assert!(
        p.actions.iter().any(|a| matches!(a.op, Op::Update { .. })),
        "{:?}",
        p.actions
    );
    assert_eq!(fx.m().get("s.env").unwrap().hash, None);
    // Unchanged metadata and no hash, no key: still unknown -> copied.
    let p = fx.plan(&no_key, 3);
    assert!(
        p.actions.iter().any(|a| matches!(a.op, Op::Update { .. })),
        "{:?}",
        p.actions
    );
    // With the key back: the hash is recorded without copying.
    let p = run(&mut fx, &with_key, 4);
    assert!(
        matches!(
            p.actions[..],
            [Action {
                op: Op::RefreshRecord,
                ..
            }]
        ),
        "{:?}",
        p.actions
    );
    assert!(fx.plan(&with_key, 5).actions.is_empty());

    // A legacy plain hash on an encrypted record is never compared: it is
    // replaced by the keyed hash (metadata equal) ...
    let mut legacy = fx.m().get("s.env").unwrap().clone();
    legacy.hash = Some(blake3::hash(b"same content").to_hex().to_string());
    fx.manifest
        .as_mut()
        .unwrap()
        .insert(legacy.clone())
        .unwrap();
    let p = run(&mut fx, &with_key, 6);
    assert!(
        matches!(
            p.actions[..],
            [Action {
                op: Op::RefreshRecord,
                ..
            }]
        ),
        "{:?}",
        p.actions
    );
    assert_eq!(
        fx.m().get("s.env").unwrap().hash,
        Some(key.hash_bytes(b"same content"))
    );
    // ... and with changed metadata it means "copy", even if it would match.
    fx.manifest.as_mut().unwrap().insert(legacy).unwrap();
    set_mtime(&fx.src_path("s.env"), T0 + 30 * SEC);
    let p = fx.plan(&with_key, 7);
    assert!(
        p.actions.iter().any(|a| matches!(a.op, Op::Update { .. })),
        "{:?}",
        p.actions
    );
}

/// Real age encryption through scanner -> planner -> copier, with both
/// encryption policies: a per-backup identity in the managed folder, files
/// encrypted to its pinned recipient (no passphrase during the run).
#[test]
fn age_encryption_end_to_end() {
    use crate::crypto::identity::setup_with;
    use crate::crypto::{
        AgeEncryptor, IDENTITY_FILE, SecretString, decrypt, load_or_create_hash_key,
        unlock_identity, verify_passphrase,
    };

    let pass = || SecretString::from("correct horse battery".to_owned());
    let wrong = SecretString::from("wrong horse battery".to_owned());

    for policy in [EncryptionPolicy::SecretsOnly, EncryptionPolicy::All] {
        let mut fx = Fx::new("*.env\n*.json\n*.pem\n");
        // Low scrypt work factor for the identity wrap to keep the test fast.
        let pinned = setup_with(&fx.meta, &pass(), 10, "2026-11-28T00:00:00Z".into()).unwrap();
        let age = AgeEncryptor::for_backup(&fx.meta, &pinned).unwrap();
        // The local hash key, as the orchestrator creates it.
        let config_dir = tempfile::tempdir().unwrap();
        let key = load_or_create_hash_key(config_dir.path(), Uuid::new_v4()).unwrap();
        let secret = b"API_KEY=dummy-not-a-real-key\n".as_slice();
        let plain = b"{\"cache\":true}".as_slice();
        // A multi-chunk file, so streaming over chunk boundaries is covered.
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        fx.write_src(".env", secret, T0);
        fx.write_src("local.json", plain, T0 + SEC);
        fx.write_src("big.pem", &big, T0 + 2 * SEC);
        let o = PlanOptions {
            encryption: policy,
            hash_key: Some(key.clone()),
            ..opts()
        };
        let p = fx.plan(&o, 0);
        let r = fx.exec_with(
            &p,
            RunOpts {
                enc: Some(&age),
                hash_key: Some(&key),
                ..Default::default()
            },
        );
        assert_eq!(r.status, RunStatus::Success, "{policy:?}: {r:?}");
        assert!(verify_passphrase(&fx.meta, Some(&pinned), &pass()));
        assert!(!verify_passphrase(&fx.meta, Some(&pinned), &wrong));
        let id = unlock_identity(&fx.meta, Some(&pinned), &pass()).unwrap();
        assert_eq!(id.recipient(), pinned);
        assert!(fx.meta_file(IDENTITY_FILE).is_file());

        let json_encrypted = policy == EncryptionPolicy::All;
        for (path, content, mtime, encrypted) in [
            (".env", secret, T0, true),
            ("big.pem", &big[..], T0 + 2 * SEC, true),
            ("local.json", plain, T0 + SEC, json_encrypted),
        ] {
            let e = fx.m().get(path).unwrap().clone();
            assert_eq!(e.encrypted, encrypted, "{policy:?} {path}");
            assert_eq!(e.size, content.len() as u64);
            assert_eq!(e.mtime_ns, mtime);
            if !encrypted {
                assert_eq!(e.stored_name, path);
                assert_eq!(fs::read(fx.dest(path)).unwrap(), content);
                continue;
            }
            let stored = format!("{path}.age");
            assert_eq!(e.stored_name, stored);
            assert!(!fx.dest(path).exists());
            // Manifest hash is the keyed hash of the plaintext, never the
            // plain hash.
            assert_eq!(e.hash, Some(key.hash_bytes(content)));
            let on_disk = fs::read_to_string(fx.meta_file("manifest.json")).unwrap();
            assert!(!on_disk.contains(blake3::hash(content).to_hex().as_str()));
            let dest = fx.dest(&stored);
            assert_eq!(mtime_of(&dest), mtime, "{path}");
            let ct = fs::read(&dest).unwrap();
            assert_eq!(e.dest_size, Some(ct.len() as u64));
            assert!(ct.starts_with(crate::crypto::AGE_HEADER_PREFIX));
            let mut out = Vec::new();
            decrypt(&mut &ct[..], &mut out, &id).unwrap();
            assert_eq!(out, content, "{path}");
        }
        assert!(temps(&fx.project).is_empty());

        // Next plan: nothing to do.
        let p2 = fx.plan(&o, 1);
        assert!(p2.actions.is_empty(), "{policy:?}: {:?}", p2.actions);

        // A changed secret is re-encrypted under the same name.
        fx.write_src(".env", b"API_KEY=changed\n", T0 + 5 * SEC);
        let p3 = fx.plan(&o, 2);
        let r3 = fx.exec_with(
            &p3,
            RunOpts {
                enc: Some(&age),
                hash_key: Some(&key),
                ..Default::default()
            },
        );
        assert_eq!(r3.status, RunStatus::Success, "{r3:?}");
        let mut out = Vec::new();
        let ct = fs::read(fx.dest(".env.age")).unwrap();
        decrypt(&mut &ct[..], &mut out, &id).unwrap();
        assert_eq!(out, b"API_KEY=changed\n");
        assert!(fx.plan(&o, 3).actions.is_empty());
        // The identity files are untouched by the runs.
        assert_eq!(
            unlock_identity(&fx.meta, Some(&pinned), &pass())
                .unwrap()
                .recipient(),
            pinned
        );
    }
}

#[test]
fn encrypted_action_without_encryptor_fails_cleanly() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        encryption: EncryptionPolicy::All,
        ..opts()
    };
    fx.write_src(".env", b"S=1", T0);
    let (_, r) = fx.run(&o, 0);
    assert!(matches!(
        assert_failed(&r, ".env"),
        CopyError::Encryption { .. }
    ));
    assert!(!fx.dest(".env.age").exists());
    assert!(temps(&fx.project).is_empty());
    assert!(fx.m().is_empty());
}

// ---------------------------------------------------------------- hash mode

#[test]
fn refresh_record_makes_the_next_hash_plan_unchanged() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        compare: Compare::Hash,
        ..opts()
    };
    fx.write_src("a.env", b"same content", T0);
    let (_, r) = fx.run(&o, 0);
    assert_eq!(r.status, RunStatus::Success);
    let h = blake3::hash(b"same content").to_hex().to_string();
    assert_eq!(
        fx.m().get("a.env").unwrap().hash.as_deref(),
        Some(h.as_str())
    );
    // Touch: same content, new mtime.
    set_mtime(&fx.src_path("a.env"), T0 + 10 * SEC);
    let p = fx.plan(&o, 1);
    assert!(
        matches!(
            p.actions[..],
            [Action {
                op: Op::RefreshRecord,
                ..
            }]
        ),
        "{:?}",
        p.actions
    );
    let ExpectedDest::File { size, mtime_ns } = p.actions[0].expected_dest else {
        panic!("refresh without a destination file")
    };
    let r = fx.exec(&p);
    assert_eq!(r.counts.refreshed, 1, "{r:?}");
    let e = fx.m().get("a.env").unwrap();
    assert_eq!(e.mtime_ns, T0 + 10 * SEC);
    assert_eq!((e.dest_size, e.dest_mtime_ns), (Some(size), Some(mtime_ns)));
    assert_eq!(e.last_backup, "run-1");
    let p3 = fx.plan(&o, 2);
    assert!(p3.actions.is_empty(), "{:?}", p3.actions);
    assert_eq!(p3.counts.unchanged, 1);
}

// ---------------------------------------------------------------- verdicts

#[test]
fn abort_and_unconfirmed_plans_are_refused() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    let deletions = SafetyReason::TooManyDeletions {
        deletions: 20,
        manifest_count: 30,
        threshold_percent: 30,
        min_count: 10,
    };
    let space = SafetyReason::InsufficientSpace {
        free_bytes: 1,
        bytes_to_write: 2,
        min_free_bytes: 3,
    };
    for (verdict, status) in [
        (Verdict::Abort { reason: space }, RunStatus::Failed),
        (
            Verdict::Abort {
                reason: deletions.clone(),
            },
            RunStatus::Cancelled,
        ),
        (
            Verdict::NeedsConfirmation {
                reason: deletions.clone(),
            },
            RunStatus::Cancelled,
        ),
    ] {
        let mut q = p.clone();
        q.verdict = verdict;
        let r = fx.exec(&q);
        assert_eq!(r.status, status);
        assert!(r.refused.is_some());
        assert_eq!(r.counts.not_run, 1);
        assert!(!fx.dest("a.env").exists());
    }
    // Confirmed by the user: runs.
    let mut q = p.clone();
    q.verdict = Verdict::NeedsConfirmation { reason: deletions };
    let r = fx.exec_with(
        &q,
        RunOpts {
            confirmed: true,
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success);
    assert!(fx.dest("a.env").exists());
}

#[test]
fn wrong_meta_dir_is_refused() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    let other = tempfile::tempdir().unwrap();
    let mut m = Manifest::new(fx.backup_id);
    let mut ctx = CopyContext::new(&fx.project, other.path(), &mut fx.lock, &NoEncryptor);
    let r = execute(&p, &mut m, &mut ctx);
    drop(ctx);
    assert_eq!(r.status, RunStatus::Failed);
    assert!(matches!(r.fatal, Some(FatalError::InvalidContext { .. })));
    assert!(!fx.dest("a.env").exists());
}

// ---------------------------------------------------------------- cancel / lock

#[test]
fn cancel_mid_file_removes_the_temp_and_saves_the_manifest() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"small", T0);
    fx.write_src("b.env", &vec![7u8; 3 << 20], T0);
    fx.write_src("c.env", b"small", T0);
    let p = fx.plan(&opts(), 0);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut seen_partial = false;
    let mut cb = |pr: Progress<'_>| {
        if pr.path == "b.env" && pr.bytes_done > 5 {
            seen_partial = true;
            flag.store(true, Ordering::SeqCst);
        }
    };
    let r = fx.exec_with(
        &p,
        RunOpts {
            progress: Some(&mut cb),
            cancel: Some(cancel),
            ..Default::default()
        },
    );
    assert!(seen_partial);
    assert_eq!(r.status, RunStatus::Cancelled, "{r:?}");
    assert!(r.cancelled);
    assert_eq!(outcome(&r, "a.env"), &Outcome::Done);
    assert_eq!(
        outcome(&r, "b.env"),
        &Outcome::Skipped {
            reason: SkipReason::Cancelled
        }
    );
    assert_eq!(outcome(&r, "c.env"), &Outcome::NotRun);
    assert!(temps(&fx.project).is_empty());
    assert!(!fx.dest("b.env").exists());
    assert!(r.manifest_saved);
    let disk = fx.disk_manifest();
    assert!(disk.get("a.env").is_some());
    assert!(disk.get("b.env").is_none());
}

#[test]
fn lost_lock_aborts_the_run() {
    let mut fx = Fx::new("*.env\n");
    for n in ["a.env", "b.env", "c.env"] {
        fx.write_src(n, b"x", T0);
    }
    let p = fx.plan(&opts(), 0);
    let mono = FakeMono::new();
    let secs = mono.secs.clone();
    let lock_path = fx.meta.join(LOCK_FILE_NAME);
    let hook: CopyHook<'_> = Box::new(move |a: &Action| {
        if a.path == "a.env" {
            // Another process took the lock over, and a minute passes.
            let other = LockInfo {
                format: FORMAT_VERSION,
                host: "OTHER-PC".into(),
                pid: 4242,
                pid_started: None,
                owner_id: Uuid::new_v4(),
                started_at: at(0),
                heartbeat_at: at(0),
                lock_id: Uuid::new_v4(),
            };
            fs::write(&lock_path, serde_json::to_vec(&other).unwrap()).unwrap();
            secs.fetch_add(61, Ordering::SeqCst);
        }
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            mono: Some(&mono),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Failed, "{r:?}");
    assert_eq!(r.fatal, Some(FatalError::LockLost));
    assert_eq!(outcome(&r, "a.env"), &Outcome::Done);
    assert_eq!(outcome(&r, "b.env"), &Outcome::NotRun);
    assert_eq!(outcome(&r, "c.env"), &Outcome::NotRun);
    assert!(!fx.dest("b.env").exists());
}

#[test]
fn heartbeat_is_sent_during_long_runs() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"x", T0);
    fx.write_src("b.env", b"y", T0);
    let p = fx.plan(&opts(), 0);
    let mono = FakeMono::new();
    let secs = mono.secs.clone();
    let hook: CopyHook<'_> = Box::new(move |_| {
        secs.fetch_add(61, Ordering::SeqCst);
    });
    let before = fs::read(fx.meta.join(LOCK_FILE_NAME)).unwrap();
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            mono: Some(&mono),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert!(fx.lock.is_held().unwrap());
    // The lock file was rewritten by the heartbeat.
    assert_ne!(fs::read(fx.meta.join(LOCK_FILE_NAME)).unwrap(), before);
}

// ---------------------------------------------------------------- hygiene

#[test]
fn startup_hygiene_removes_only_our_temp_files() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    fs::create_dir_all(fx.dest("sub")).unwrap();
    let ours = fx
        .dest("sub")
        .join(".a.env.0123456789abcdef0123456789abcdef.gbtmp");
    let lookalike = fx.dest("sub").join(".notours.gbtmp");
    let meta_tmp = fx
        .meta
        .join(".manifest.json.0123456789abcdef0123456789abcdef.gbtmp");
    let in_versions = fx
        .meta_file("versions/x")
        .join(".x.0123456789abcdef0123456789abcdef.gbtmp");
    fs::create_dir_all(in_versions.parent().unwrap()).unwrap();
    for f in [&ours, &lookalike, &meta_tmp, &in_versions] {
        fs::write(f, b"leftover").unwrap();
    }
    let (_, r) = fx.run(&opts(), 0);
    assert_eq!(r.temp_files_removed, 2, "{r:?}");
    assert!(!ours.exists());
    assert!(!meta_tmp.exists());
    assert!(lookalike.exists());
    assert!(
        in_versions.exists(),
        "backups in the meta dir are not touched"
    );
}

// ---------------------------------------------------------------- report

#[test]
fn report_is_self_describing_json() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    fs::write(fx.dest("a.env"), b"in the way").unwrap();
    let r = fx.exec(&p);
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["status"], "partial_failure");
    assert_eq!(json["actions"][0]["op"], "add");
    assert_eq!(json["actions"][0]["outcome"]["result"], "failed");
    assert_eq!(
        json["actions"][0]["outcome"]["error"]["kind"],
        "dest_changed_since_plan"
    );
    assert_eq!(
        json["actions"][0]["outcome"]["error"]["found"]["state"],
        "file"
    );
    let back: RunReport = serde_json::from_value(json).unwrap();
    assert_eq!(back, r);
}

// ---------------------------------------------------------------- review fixes

/// Wall clock moved by hand (shared with hooks).
#[derive(Clone)]
struct FakeWall {
    secs: Arc<AtomicI64>,
}

impl Clock for FakeWall {
    fn now(&self) -> OffsetDateTime {
        at(self.secs.load(Ordering::SeqCst))
    }
}

fn foreign_lock() -> LockInfo {
    LockInfo {
        format: FORMAT_VERSION,
        host: "OTHER-PC".into(),
        pid: 4242,
        pid_started: None,
        owner_id: Uuid::new_v4(),
        started_at: at(0),
        heartbeat_at: at(0),
        lock_id: Uuid::new_v4(),
    }
}

#[test]
fn destination_unreachable_during_deletions_drops_no_record() {
    let mut fx = Fx::new("*.env\n");
    for n in ["keep.env", "gone1.env", "gone2.env"] {
        fx.write_src(n, b"x", T0);
    }
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("gone1.env")).unwrap();
    fs::remove_file(fx.src_path("gone2.env")).unwrap();
    fs::remove_file(fx.dest("gone2.env")).unwrap();
    let p = fx.plan(&sync(), 1);
    assert!(matches!(p.actions[0].op, Op::MoveToDeleted { .. }));
    assert_eq!(p.actions[1].op, Op::ForgetRecord);
    // The NAS goes away when the first deletion starts.
    let away = fx.project.with_file_name("proj-away");
    let (project, away2) = (fx.project.clone(), away.clone());
    let mut gone = false;
    let mut cb = |pr: Progress<'_>| {
        if pr.path == "gone1.env" && !gone {
            fs::rename(&project, &away2).unwrap();
            gone = true;
        }
    };
    let r = fx.exec_with(
        &p,
        RunOpts {
            progress: Some(&mut cb),
            ..Default::default()
        },
    );
    fs::rename(&away, &fx.project).unwrap();
    assert_eq!(r.status, RunStatus::Failed, "{r:?}");
    assert!(
        matches!(r.fatal, Some(FatalError::DestinationUnreachable { .. })),
        "{r:?}"
    );
    // Nothing changed, so nothing had to be saved.
    assert!(r.manifest_saved);
    assert_eq!(outcome(&r, "gone2.env"), &Outcome::NotRun);
    assert!(fx.m().get("gone1.env").is_some());
    assert!(fx.m().get("gone2.env").is_some());
    let disk = fx.disk_manifest();
    assert!(disk.get("gone1.env").is_some());
    assert!(disk.get("gone2.env").is_some());
    assert_eq!(fs::read(fx.dest("gone1.env")).unwrap(), b"x");
}

#[test]
fn destination_unreachable_during_a_write_fails_the_run() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    fx.write_src("b.env", b"B", T0);
    let p = fx.plan(&opts(), 0);
    let away = fx.project.with_file_name("proj-away");
    let (project, away2) = (fx.project.clone(), away.clone());
    let hook: CopyHook<'_> = Box::new(move |a: &Action| {
        if a.path == "a.env" {
            fs::rename(&project, &away2).unwrap();
        }
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            ..Default::default()
        },
    );
    fs::rename(&away, &fx.project).unwrap();
    assert_eq!(r.status, RunStatus::Failed, "{r:?}");
    assert!(matches!(
        r.fatal,
        Some(FatalError::DestinationUnreachable { .. })
    ));
    assert_eq!(outcome(&r, "b.env"), &Outcome::NotRun);
    assert!(fx.m().is_empty());
    // The temp file left behind in the moved folder is removed next run.
    let (_, r2) = fx.run(&opts(), 1);
    assert_eq!(r2.status, RunStatus::Success, "{r2:?}");
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn manifest_is_not_saved_after_the_lock_was_swapped() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    fx.write_src("b.env", b"B", T0);
    let p = fx.plan(&opts(), 0);
    let meta = fx.meta.clone();
    let hook: CopyHook<'_> = Box::new(move |a: &Action| {
        if a.path == "a.env" {
            fs::write(
                meta.join(LOCK_FILE_NAME),
                serde_json::to_vec(&foreign_lock()).unwrap(),
            )
            .unwrap();
            fs::write(meta.join(dest::MANIFEST_FILE_NAME), b"FOREIGN").unwrap();
        }
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Failed, "{r:?}");
    assert_eq!(r.fatal, Some(FatalError::LockLost));
    assert!(!r.manifest_saved);
    assert_eq!(
        fs::read(fx.meta.join(dest::MANIFEST_FILE_NAME)).unwrap(),
        b"FOREIGN"
    );
}

#[test]
fn checkpoint_saves_after_the_configured_number_of_changes() {
    let mut fx = Fx::new("*.env\n");
    for n in ["a.env", "b.env", "c.env"] {
        fx.write_src(n, b"x", T0);
    }
    let p = fx.plan(&opts(), 0);
    let seen = Arc::new(AtomicUsize::new(usize::MAX));
    let (meta, id, seen2) = (fx.meta.clone(), fx.backup_id, seen.clone());
    let hook: CopyHook<'_> = Box::new(move |a: &Action| {
        if a.path == "c.env" {
            let m = Manifest::load(&meta, id).unwrap().unwrap();
            seen2.store(m.len(), Ordering::SeqCst);
        }
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            checkpoint_changes: Some(2),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success);
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    assert_eq!(fx.disk_manifest().len(), 3);
}

#[test]
fn checkpoint_saves_after_the_interval() {
    let mut fx = Fx::new("*.env\n");
    for n in ["a.env", "b.env", "c.env"] {
        fx.write_src(n, b"x", T0);
    }
    let p = fx.plan(&opts(), 0);
    let mono = FakeMono::new();
    let secs = mono.secs.clone();
    let seen = Arc::new(AtomicUsize::new(usize::MAX));
    let (meta, id, seen2) = (fx.meta.clone(), fx.backup_id, seen.clone());
    let hook: CopyHook<'_> = Box::new(move |a: &Action| match a.path.as_str() {
        "b.env" => {
            secs.fetch_add(31, Ordering::SeqCst);
        }
        "c.env" => {
            let n = Manifest::load(&meta, id).unwrap().map_or(0, |m| m.len());
            seen2.store(n, Ordering::SeqCst);
        }
        _ => {}
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            mono: Some(&mono),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success);
    assert_eq!(seen.load(Ordering::SeqCst), 2);
}

#[test]
fn wall_clock_jump_triggers_a_heartbeat() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"x", T0);
    fx.write_src("b.env", b"y", T0);
    let p = fx.plan(&opts(), 0);
    let wall = FakeWall {
        secs: Arc::new(AtomicI64::new(0)),
    };
    let secs = wall.secs.clone();
    // The monotonic clock stands still (macOS sleep); the wall clock moves.
    let mono = FakeMono::new();
    let hook: CopyHook<'_> = Box::new(move |_| {
        secs.fetch_add(61, Ordering::SeqCst);
    });
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            mono: Some(&mono),
            clock: Some(&wall),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    // Start-up heartbeat at 0, then one at 61 before b.env.
    let info: LockInfo =
        serde_json::from_slice(&fs::read(fx.meta.join(LOCK_FILE_NAME)).unwrap()).unwrap();
    assert!(info.heartbeat_at >= at(61), "{:?}", info.heartbeat_at);
}

#[test]
fn race_at_the_final_rename_is_not_clobbered() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"source", T0);
    let p = fx.plan(&opts(), 0);
    let target = fx.dest("a.env");
    let hook: CopyHook<'_> = Box::new(move |_| fs::write(&target, b"raced in").unwrap());
    let r = fx.exec_with(
        &p,
        RunOpts {
            before_rename: Some(hook),
            ..Default::default()
        },
    );
    assert_eq!(
        assert_failed(&r, "a.env"),
        CopyError::DestOccupied {
            name: "a.env".into()
        }
    );
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"raced in");
    assert!(temps(&fx.project).is_empty());
    assert!(fx.m().is_empty());
}

#[test]
fn race_after_a_version_move_is_not_clobbered() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"v1", T0);
    fx.run(&opts(), 0);
    fx.write_src("a.env", b"v2", T0 + SEC);
    let p = fx.plan(&opts(), 1);
    let target = fx.dest("a.env");
    let hook: CopyHook<'_> = Box::new(move |_| fs::write(&target, b"raced in").unwrap());
    let r = fx.exec_with(
        &p,
        RunOpts {
            before_rename: Some(hook),
            ..Default::default()
        },
    );
    assert!(matches!(
        assert_failed(&r, "a.env"),
        CopyError::DestOccupied { .. }
    ));
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"raced in");
    let vdir = fx.meta_file("versions/a.env");
    let v = names_in(&vdir);
    assert_eq!(v.len(), 1);
    assert_eq!(fs::read(vdir.join(&v[0])).unwrap(), b"v1");
    assert!(temps(&fx.project).is_empty());
    assert_eq!(fx.m().get("a.env").unwrap().last_backup, "run-1");
}

#[test]
fn race_during_an_in_place_update_keeps_the_previous_copy() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        versions: false,
        ..opts()
    };
    fx.write_src("a.env", b"v1", T0);
    fx.run(&o, 0);
    fx.write_src("a.env", b"v2", T0 + SEC);
    let p = fx.plan(&o, 1);
    let target = fx.dest("a.env");
    let hook: CopyHook<'_> = Box::new(move |_| fs::write(&target, b"raced in").unwrap());
    let r = fx.exec_with(
        &p,
        RunOpts {
            before_rename: Some(hook),
            ..Default::default()
        },
    );
    assert!(matches!(
        assert_failed(&r, "a.env"),
        CopyError::DestOccupied { .. }
    ));
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"raced in");
    // The previous copy was not lost: kept under a name hygiene never deletes.
    let kept: Vec<String> = names_in(&fx.project)
        .into_iter()
        .filter(|n| n.starts_with(".a.env.kept-"))
        .collect();
    assert_eq!(kept.len(), 1, "{:?}", names_in(&fx.project));
    assert_eq!(fs::read(fx.dest(&kept[0])).unwrap(), b"v1");
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn in_place_update_leaves_no_aside_file() {
    let mut fx = Fx::new("*.env\n");
    let o = PlanOptions {
        versions: false,
        ..opts()
    };
    fx.write_src("a.env", b"v1", T0);
    fx.run(&o, 0);
    fx.write_src("a.env", b"v2", T0 + SEC);
    let (_, r) = fx.run(&o, 1);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"v2");
    assert_eq!(names_in(&fx.project), [".gitignored-backup", "a.env"]);
}

#[test]
fn hygiene_restores_or_removes_aside_files() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    fx.write_src("b.env", b"B", T0);
    fx.run(&opts(), 0);
    // Interrupted between "move aside" and "rename in": a.env is missing.
    let aside_a = fx.dest(&fsops::aside_name_for("a.env"));
    fs::rename(fx.dest("a.env"), &aside_a).unwrap();
    // Interrupted after "rename in": b.env is the new copy.
    let aside_b = fx.dest(&fsops::aside_name_for("b.env"));
    fs::write(&aside_b, b"old B").unwrap();
    let (p, r) = fx.run(&opts(), 1);
    assert!(p.actions.iter().all(|a| a.path != "b.env"));
    assert_eq!(r.temp_files_removed, 2, "{r:?}");
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"A");
    assert!(!aside_a.exists());
    assert!(!aside_b.exists());
    assert_eq!(fs::read(fx.dest("b.env")).unwrap(), b"B");
}

#[test]
fn source_deleted_during_copy_is_skipped() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("a.env", b"A", T0);
    let p = fx.plan(&opts(), 0);
    let src = fx.src_path("a.env");
    let hook: CopyHook<'_> = Box::new(move |_| fs::remove_file(&src).unwrap());
    let r = fx.exec_with(
        &p,
        RunOpts {
            hook: Some(hook),
            ..Default::default()
        },
    );
    assert_eq!(
        outcome(&r, "a.env"),
        &Outcome::Skipped {
            reason: SkipReason::SourceVanished
        }
    );
    assert_eq!(r.status, RunStatus::Success);
    assert!(!fx.dest("a.env").exists());
    assert!(temps(&fx.project).is_empty());
}

#[test]
fn backed_up_empty_folder_is_not_removed_as_an_empty_parent() {
    let mut fx = Fx::new("cache/\n*.env\n");
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("cache/x.env", b"X", T0);
    fx.run(&sync(), 0);
    // cache/ becomes an ignored empty folder: it is kept, x.env is deleted.
    fs::remove_file(fx.src_path("cache/x.env")).unwrap();
    let (p, r) = fx.run(&sync(), 1);
    assert_eq!(p.empty_dirs, ["cache"]);
    assert_eq!(r.counts.moved_to_deleted, 1, "{r:?}");
    assert!(fx.dest("cache").is_dir());
}

#[test]
fn blocking_file_is_moved_to_versions_end_to_end() {
    let mut fx = Fx::new("config\n*.env\n");
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("config", b"file", T0);
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("config")).unwrap();
    fx.write_src("config/x", b"inside", T0 + SEC);
    let (p, r) = fx.run(&sync(), 1);
    assert!(
        p.actions
            .iter()
            .any(|a| matches!(a.op, Op::MoveToVersions { .. })),
        "{:?}",
        p.actions
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert_eq!(r.counts.moved_to_versions, 1);
    assert_eq!(fs::read(fx.dest("config/x")).unwrap(), b"inside");
    let v = fx.meta_file(&format!("versions/config/{}", version_stamp(at(1))));
    assert_eq!(fs::read(v).unwrap(), b"file");
    assert!(fx.m().get("config").is_none());
    let (p3, _) = fx.run(&sync(), 2);
    assert!(p3.actions.is_empty(), "{:?}", p3.actions);
}

#[test]
fn case_only_rename_supersedes_end_to_end() {
    let mut fx = Fx::new("*.env\n");
    if dest::probe_case_sensitive(&fx.meta).unwrap() {
        return; // only meaningful on a case-insensitive destination
    }
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("A.env", b"v1", T0);
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("A.env")).unwrap();
    fx.write_src("a.env", b"v2-longer", T0 + SEC);
    let (p, r) = fx.run(&sync(), 1);
    assert_eq!(p.actions[0].supersedes, ["A.env"], "{:?}", p.actions);
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert!(names_in(&fx.project).contains(&"a.env".to_string()));
    assert_eq!(fs::read(fx.dest("a.env")).unwrap(), b"v2-longer");
    let vdir = fx.meta_file("versions/a.env");
    let v = names_in(&vdir);
    assert_eq!(v.len(), 1);
    assert_eq!(fs::read(vdir.join(&v[0])).unwrap(), b"v1");
    assert!(fx.m().get("A.env").is_none());
    assert!(fx.m().get("a.env").is_some());
    let (p3, _) = fx.run(&sync(), 2);
    assert!(p3.actions.is_empty(), "{:?}", p3.actions);
}

#[test]
fn encryption_toggle_update_end_to_end() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("s.env", b"secret", T0);
    fx.run(&sync(), 0);
    let on = PlanOptions {
        encryption: EncryptionPolicy::All,
        ..sync()
    };
    let p = fx.plan(&on, 1);
    let r = fx.exec_with(
        &p,
        RunOpts {
            enc: Some(&Xor),
            ..Default::default()
        },
    );
    assert_eq!(r.status, RunStatus::Success, "{r:?}");
    assert!(!fx.dest("s.env").exists());
    assert_eq!(fs::read(fx.dest("s.env.age")).unwrap(), xor(b"secret"));
    let v = fx.meta_file(&format!("versions/s.env/{}.env", version_stamp(at(1))));
    assert_eq!(fs::read(v).unwrap(), b"secret");
    let e = fx.m().get("s.env").unwrap();
    assert!(e.encrypted);
    assert_eq!(e.stored_name, "s.env.age");
    assert_eq!(e.first_backup, "run-1");
    let p3 = fx.plan(&on, 2);
    assert!(p3.actions.is_empty(), "{:?}", p3.actions);
}

#[test]
fn forget_record_end_to_end() {
    let mut fx = Fx::new("*.env\n");
    fx.write_src("keep.env", b"K", T0);
    fx.write_src("gone.env", b"G", T0);
    fx.run(&sync(), 0);
    fs::remove_file(fx.src_path("gone.env")).unwrap();
    fs::remove_file(fx.dest("gone.env")).unwrap();
    let (p, r) = fx.run(&sync(), 1);
    assert_eq!(p.actions[0].op, Op::ForgetRecord);
    assert_eq!(outcome(&r, "gone.env"), &Outcome::Done);
    assert_eq!(r.counts.forgotten, 1);
    assert!(fx.m().get("gone.env").is_none());
    assert!(fx.disk_manifest().get("gone.env").is_none());
}

#[test]
fn fallback_renames_never_replace() {
    let d = tempfile::tempdir().unwrap();
    let base = verbatim_path(d.path());
    type Rename = fn(&Path, &Path) -> io::Result<()>;
    for (label, f) in [
        ("link", fsops::link_rename as Rename),
        ("placeholder", fsops::placeholder_rename as Rename),
    ] {
        let (a, b, c) = (
            base.join(format!("{label}-a")),
            base.join(format!("{label}-b")),
            base.join(format!("{label}-c")),
        );
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        let e = f(&a, &b).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{label}");
        assert_eq!(fs::read(&a).unwrap(), b"A");
        assert_eq!(fs::read(&b).unwrap(), b"B");
        f(&a, &c).unwrap();
        assert!(!a.exists(), "{label}");
        assert_eq!(fs::read(&c).unwrap(), b"A");
        // A vanished source leaves nothing behind.
        let missing = base.join(format!("{label}-missing"));
        let z = base.join(format!("{label}-z"));
        assert_eq!(f(&missing, &z).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!z.exists(), "{label}");
    }
    assert_eq!(
        fsops::aside_original_name(&fsops::aside_name_for("a.env")),
        Some("a.env")
    );
    assert!(!fsops::is_copier_temp_name(&fsops::aside_name_for("a.env")));
    assert!(dest::is_temp_name(&fsops::aside_name_for("a.env")));
}
