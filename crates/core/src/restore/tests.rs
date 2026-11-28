//! Restore tests: backups made with the real scanner, planner and copier
//! (and real age encryption) in temp folders, dummy data only. Some tests
//! plant files at the destination by hand, as a hostile or damaged
//! destination would have them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

use super::exec::kept_name;
use super::open::{parse_deleted_stamp, parse_run_folder, parse_version_name, parse_version_stamp};
use super::plan::{RealGuard, check_ancestor, validate_source, validate_target_name};
use super::*;
use crate::config::RestoreConflict;
use crate::copier::{self, CopyContext, RunStatus};
use crate::crypto::identity::setup_with;
use crate::crypto::{
    AgeEncryptor, Encryptor, HashKey, IDENTITY_BACKUP_FILE, IDENTITY_FILE, NoEncryptor,
    SecretString, load_or_create_hash_key, unlock_identity_read_only,
};
use crate::dest::{
    self, IDENTITY_FILE_NAME, LOCK_FILE_NAME, MANIFEST_FILE_NAME, META_DIR_NAME, SystemClock,
    acquire_lock, create_identity,
};
use crate::manifest::Manifest;
use crate::planner::{self, DestInfo, EncryptionPolicy, Mode, PlanOptions, RunContext, Trigger};
use crate::scanner::{self, GlobalExcludes, IgnoreCase, PresetToggles, ScanOptions};

const T0: i64 = 1_700_000_000_000_000_000;
const SEC: i64 = 1_000_000_000;
const PASS: &str = "correct horse battery";
const WRONG: &str = "wrong horse battery staple";
/// Low scrypt work factor for the identity wrap (fast tests).
const TEST_WF: u8 = 10;
/// `before-restore` stamp of [`ctx_with`] (`at(3600)`).
const KEPT_STAMP: &str = "20261126-093000";

fn at(secs: i64) -> OffsetDateTime {
    time::PrimitiveDateTime::new(
        time::Date::from_calendar_date(2026, time::Month::November, 26).unwrap(),
        time::Time::from_hms(8, 30, 0).unwrap(),
    )
    .assume_utc()
        + time::Duration::seconds(secs)
}

fn pass(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

fn set_mtime(path: &Path, ns: i64) {
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(ns_to_system_time(ns)).unwrap();
}

fn mtime_of(path: &Path) -> i64 {
    system_time_ns(fs::symlink_metadata(path).unwrap().modified().unwrap())
}

fn hermetic() -> ScanOptions {
    ScanOptions {
        global_excludes: GlobalExcludes::Disabled,
        ignore_case: IgnoreCase::Sensitive,
        presets: PresetToggles::all(false),
        ..Default::default()
    }
}

type Snapshot = BTreeMap<String, (bool, u64, i64, String)>;

/// Every file / folder below `dir` (relative path -> is_dir, size, mtime,
/// BLAKE3), for "the destination was not modified".
fn snapshot(dir: &Path) -> Snapshot {
    let mut out = BTreeMap::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, rel)) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let md = fs::symlink_metadata(e.path()).unwrap();
            let mt = system_time_ns(md.modified().unwrap());
            if md.file_type().is_symlink() {
                out.insert(r, (false, 0, mt, "link".into()));
            } else if md.is_dir() {
                out.insert(r.clone(), (true, 0, mt, String::new()));
                stack.push((e.path(), r));
            } else {
                let h = blake3::hash(&fs::read(e.path()).unwrap())
                    .to_hex()
                    .to_string();
                out.insert(r, (false, md.len(), mt, h));
            }
        }
    }
    out
}

/// Every name below `dir` that looks like a temp file.
fn temps(dir: &Path) -> Vec<String> {
    snapshot(dir)
        .into_keys()
        .filter(|k| k.ends_with(".gbtmp"))
        .collect()
}

/// A target folder with a `.git` folder (a fresh clone).
fn clone_dir() -> TempDir {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join(".git")).unwrap();
    d
}

fn read(root: &Path, rel: &str) -> Vec<u8> {
    fs::read(join_rel(root, rel)).unwrap()
}

fn write_at(root: &Path, rel: &str, content: &[u8]) {
    let p = join_rel(root, rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

/// A backup folder built by hand (no manifest): `(dest root, project dir)`.
fn raw_backup() -> (TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    create_identity(root.path(), "proj", "other-pc", Uuid::new_v4(), at(0)).unwrap();
    let project = root.path().join("proj");
    (root, project)
}

/// A source repository and its backup at a temp destination.
struct Bk {
    src: TempDir,
    _dest_root: TempDir,
    project: PathBuf,
    meta: PathBuf,
    owner: Uuid,
    backup_id: Uuid,
    manifest: Option<Manifest>,
    runs: u32,
    pinned: Option<String>,
    age: Option<AgeEncryptor>,
    hash_key: Option<HashKey>,
    _config: TempDir,
}

impl Bk {
    fn new(gitignore: &str) -> Self {
        let src = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join(".git")).unwrap();
        fs::write(src.path().join(".gitignore"), gitignore).unwrap();
        let dest_root = tempfile::tempdir().unwrap();
        let owner = Uuid::new_v4();
        let id = create_identity(dest_root.path(), "proj", "backup-pc", owner, at(0)).unwrap();
        let project = dest_root.path().join("proj");
        let meta = project.join(META_DIR_NAME);
        Self {
            src,
            _dest_root: dest_root,
            project,
            meta,
            owner,
            backup_id: id.backup_id,
            manifest: None,
            runs: 0,
            pinned: None,
            age: None,
            hash_key: None,
            _config: tempfile::tempdir().unwrap(),
        }
    }

    /// Sets up encryption (secrets only) with [`PASS`].
    fn encrypted(gitignore: &str) -> Self {
        let mut b = Self::new(gitignore);
        let pinned =
            setup_with(&b.meta, &pass(PASS), TEST_WF, "2026-11-28T00:00:00Z".into()).unwrap();
        b.age = Some(AgeEncryptor::for_backup(&b.meta, &pinned).unwrap());
        b.hash_key = Some(load_or_create_hash_key(b._config.path(), Uuid::new_v4()).unwrap());
        b.pinned = Some(pinned);
        b
    }

    fn write_src(&self, rel: &str, content: &[u8], mtime: i64) {
        let p = join_rel(self.src.path(), rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        set_mtime(&p, mtime);
    }

    fn remove_src(&self, rel: &str) {
        fs::remove_file(join_rel(self.src.path(), rel)).unwrap();
    }

    /// One backup run, `secs` after the reference time.
    fn backup(&mut self, mode: Mode, secs: i64) {
        self.runs += 1;
        let scan = scanner::scan(self.src.path(), &hermetic()).unwrap();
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
        let opts = PlanOptions {
            mode,
            encryption: if self.age.is_some() {
                EncryptionPolicy::SecretsOnly
            } else {
                EncryptionPolicy::Off
            },
            hash_key: self.hash_key.clone(),
            ..Default::default()
        };
        let plan = planner::plan(&scan, self.manifest.as_ref(), &info, &opts, &run);
        let mut lock = acquire_lock(&self.meta, "backup-pc", self.owner, &SystemClock)
            .unwrap()
            .guard;
        let backup_id = self.backup_id;
        let manifest = self
            .manifest
            .get_or_insert_with(|| Manifest::new(backup_id));
        let enc: &dyn Encryptor = match &self.age {
            Some(a) => a,
            None => &NoEncryptor,
        };
        let mut ctx = CopyContext::new(&self.project, &self.meta, &mut lock, enc);
        ctx.hash_key = self.hash_key.as_ref();
        ctx.confirmed = true;
        let r = copier::execute(&plan, manifest, &mut ctx);
        assert_eq!(r.status, RunStatus::Success, "{r:?}");
    }

    fn open(&self) -> OpenedBackup {
        open_backup(&self.project, self.pinned.as_deref()).unwrap()
    }
}

fn ctx_with<'a>(key: Option<RestoreKey>) -> RestoreContext<'a> {
    let mut c = RestoreContext {
        key,
        now: at(3600),
        ..RestoreContext::new()
    };
    c.ignore_scan.global_excludes = GlobalExcludes::Disabled;
    c
}

fn with_pass<'a>() -> RestoreContext<'a> {
    ctx_with(Some(RestoreKey::Passphrase(pass(PASS))))
}

fn run(b: &OpenedBackup, p: &RestorePlan) -> RestoreReport {
    execute_restore(b, p, &Decisions::none(), &mut ctx_with(None))
}

fn outcome<'r>(r: &'r RestoreReport, path: &str) -> &'r RestoreOutcome {
    &r.item(path)
        .unwrap_or_else(|| panic!("no item {path}: {r:?}"))
        .outcome
}

fn item<'p>(p: &'p RestorePlan, path: &str) -> &'p RestoreItem {
    p.items
        .iter()
        .find(|i| i.path == path)
        .unwrap_or_else(|| panic!("no item {path}: {p:?}"))
}

fn action<'p>(p: &'p RestorePlan, path: &str) -> &'p ItemAction {
    &item(p, path).action
}

fn files(paths: &[(&str, RestorePoint)]) -> Selection {
    Selection::Files(
        paths
            .iter()
            .map(|(p, point)| SelectedFile {
                path: (*p).into(),
                point: point.clone(),
            })
            .collect(),
    )
}

fn kept(name: &str) -> String {
    kept_name(name, KEPT_STAMP, 1)
}

/// A directory link `link` -> `to`, if the OS lets the test create one.
fn dir_link(to: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(to, link).is_ok()
    }
    // Symlinks need a privilege on Windows; a junction does not.
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(to, link).is_ok()
            || std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(to)
                .output()
                .is_ok_and(|o| o.status.success())
    }
}

// ---------------------------------------------------------------- basics

#[test]
fn restore_all_into_empty_clone() {
    let mut b = Bk::new("*.env\n*.json\nbuild/\n");
    b.write_src(".env", b"A=1\n", T0);
    b.write_src("cfg/local.json", b"{\"x\":1}", T0 + SEC);
    b.write_src("build/deep/out.bin", &[7u8; 5000], T0 + 2 * SEC);
    b.write_src("tracked.txt", b"t", T0);
    b.backup(Mode::Overwrite, 0);
    let before = snapshot(&b.project);

    let opened = b.open();
    assert_eq!(opened.manifest, ManifestStatus::Loaded);
    assert_eq!(opened.files.len(), 3);
    assert!(opened.file("tracked.txt").is_none());
    assert!(opened.backup_in_progress.is_none());
    let env = opened.file(".env").unwrap().current.clone().unwrap();
    assert_eq!(env.size, Some(4));
    assert_eq!(env.stored_size, Some(4));
    assert!(!env.encrypted && !env.stale);

    let clone = clone_dir();
    let plan = plan_bulk_restore(&opened, clone.path(), None).unwrap();
    assert_eq!(plan.counts.write, 3, "{plan:?}");
    assert!(!plan.needs_key());
    let mut seen = Vec::new();
    let r = {
        let mut cb = |p: RestoreProgress<'_>| seen.push((p.path.to_string(), p.bytes_done));
        let mut ctx = ctx_with(None);
        ctx.progress = Some(&mut cb);
        execute_restore(&opened, &plan, &Decisions::none(), &mut ctx)
    };
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(r.counts.restored, 3);
    assert_eq!(r.bytes_written, 4 + 7 + 5000);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(read(clone.path(), ".env"), b"A=1\n");
    assert_eq!(read(clone.path(), "cfg/local.json"), b"{\"x\":1}");
    assert_eq!(read(clone.path(), "build/deep/out.bin"), vec![7u8; 5000]);
    // Modified times are the sources'.
    assert_eq!(mtime_of(&clone.path().join(".env")), T0);
    assert_eq!(
        mtime_of(&join_rel(clone.path(), "cfg/local.json")),
        T0 + SEC
    );
    assert_eq!(
        mtime_of(&join_rel(clone.path(), "build/deep/out.bin")),
        T0 + 2 * SEC
    );
    assert!(
        seen.iter()
            .any(|(p, n)| p == "build/deep/out.bin" && *n > 0)
    );
    assert!(temps(clone.path()).is_empty());
    // The destination was only read.
    assert_eq!(snapshot(&b.project), before);
    // Serializable for the UI and logs.
    let json = serde_json::to_string(&r).unwrap();
    assert!(json.contains("\"status\":\"success\""), "{json}");
    serde_json::to_string(&plan).unwrap();
    serde_json::to_string(&opened).unwrap();
}

#[test]
fn existing_files_identical_skipped_differing_follow_policy() {
    let mut b = Bk::new("*.env\n");
    b.write_src("same.env", b"S=1", T0);
    b.write_src("diff.env", b"D=backup", T0);
    b.write_src("new.env", b"N=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();

    let setup = || {
        let t = clone_dir();
        fs::write(t.path().join("same.env"), b"S=1").unwrap();
        fs::write(t.path().join("diff.env"), b"D=local!").unwrap();
        t
    };
    let k1 = kept("diff.env");
    assert_eq!(k1, format!("diff.before-restore-{KEPT_STAMP}.env"));

    // Ask (default): identical skipped, differing is a conflict.
    let t = setup();
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Confirm,
        None,
    )
    .unwrap();
    assert_eq!(*action(&plan, "same.env"), ItemAction::SkipIdentical);
    assert_eq!(*action(&plan, "diff.env"), ItemAction::Conflict);
    assert_eq!(*action(&plan, "new.env"), ItemAction::Write);
    assert_eq!(plan.conflicts().count(), 1);
    assert_eq!(
        item(&plan, "same.env").sameness,
        Sameness::Identical {
            basis: SameBasis::Hash
        }
    );
    assert_eq!(item(&plan, "diff.env").sameness, Sameness::Differs);
    // No decision: left as it is.
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(*outcome(&r, "same.env"), RestoreOutcome::SkippedIdentical);
    assert_eq!(*outcome(&r, "diff.env"), RestoreOutcome::SkippedUndecided);
    assert_eq!(*outcome(&r, "new.env"), RestoreOutcome::Restored);
    assert_eq!(read(t.path(), "diff.env"), b"D=local!");

    // Decision "overwrite": the local file is kept next to it.
    let t = setup();
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Confirm,
        None,
    )
    .unwrap();
    let mut d = Decisions::none();
    d.per_path
        .insert("diff.env".into(), ConflictDecision::Overwrite);
    let r = execute_restore(&opened, &plan, &d, &mut ctx_with(None));
    assert_eq!(
        *outcome(&r, "diff.env"),
        RestoreOutcome::KeptOldAs { path: k1.clone() }
    );
    assert_eq!(r.counts.kept_old, 1);
    assert_eq!(read(t.path(), "diff.env"), b"D=backup");
    assert_eq!(read(t.path(), &k1), b"D=local!");

    // Policy "overwrite": the same without asking; a second restore in the
    // same second keeps the old file under `-2`.
    let t = setup();
    let k2 = kept_name("diff.env", KEPT_STAMP, 2);
    assert_eq!(k2, format!("diff.before-restore-{KEPT_STAMP}-2.env"));
    for (round, want_kept) in [(1, k1.clone()), (2, k2.clone())] {
        if round == 2 {
            fs::write(t.path().join("diff.env"), b"D=local2").unwrap();
        }
        let plan = plan_restore(
            &opened,
            &Selection::All,
            t.path(),
            RestoreConflict::Overwrite,
            None,
        )
        .unwrap();
        assert_eq!(*action(&plan, "diff.env"), ItemAction::Replace);
        assert_eq!(*action(&plan, "same.env"), ItemAction::SkipIdentical);
        let r = run(&opened, &plan);
        assert_eq!(
            *outcome(&r, "diff.env"),
            RestoreOutcome::KeptOldAs { path: want_kept },
            "{r:?}"
        );
        assert_eq!(read(t.path(), "diff.env"), b"D=backup");
    }
    assert_eq!(read(t.path(), &k1), b"D=local!");
    assert_eq!(read(t.path(), &k2), b"D=local2");

    // Policy "skip".
    let t = setup();
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Skip,
        None,
    )
    .unwrap();
    assert_eq!(*action(&plan, "diff.env"), ItemAction::SkipByPolicy);
    let r = execute_restore(
        &opened,
        &plan,
        &Decisions::all(ConflictDecision::Overwrite),
        &mut ctx_with(None),
    );
    assert_eq!(*outcome(&r, "diff.env"), RestoreOutcome::SkippedByPolicy);
    assert_eq!(read(t.path(), "diff.env"), b"D=local!");
    assert!(temps(t.path()).is_empty());
}

#[test]
fn target_appearing_after_plan_is_not_overwritten() {
    let mut b = Bk::new("*.env\n");
    b.write_src("a.env", b"A=backup", T0);
    b.backup(Mode::Overwrite, 0);
    let t = clone_dir();
    let opened = b.open();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert_eq!(*action(&plan, "a.env"), ItemAction::Write);
    fs::write(t.path().join("a.env"), b"A=new local").unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::PartialFailure);
    assert_eq!(
        *outcome(&r, "a.env"),
        RestoreOutcome::Failed {
            error: RestoreError::TargetChanged
        }
    );
    assert_eq!(read(t.path(), "a.env"), b"A=new local");
    assert!(temps(t.path()).is_empty());
}

// ---------------------------------------------------------------- history

#[test]
fn restore_a_version_and_a_deleted_file_to_another_folder() {
    let mut b = Bk::new("*.env\n*.json\n");
    b.write_src("cfg/local.json", b"{\"v\":1}", T0);
    b.write_src("gone.env", b"G=1", T0);
    b.write_src("keep.env", b"K=1", T0);
    b.write_src("other.env", b"O=1", T0);
    b.backup(Mode::Sync, 0);
    // v2 (v1 goes to versions/), then v3 in the same second (`-2`).
    b.write_src("cfg/local.json", b"{\"v\":2}", T0 + SEC);
    b.remove_src("gone.env");
    b.backup(Mode::Sync, 10);
    b.write_src("cfg/local.json", b"{\"v\":3}", T0 + 2 * SEC);
    b.backup(Mode::Sync, 10);
    let before = snapshot(&b.project);

    let opened = b.open();
    let node = opened.file("cfg/local.json").unwrap();
    let ids: Vec<&str> = node.versions.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(
        ids,
        ["20261126-083010-2.json", "20261126-083010.json"],
        "{node:?}"
    );
    assert_eq!(node.versions[1].taken_at, "2026-11-26T08:30:10");
    assert_eq!(
        node.versions[1].rel_path,
        "versions/cfg/local.json/20261126-083010.json"
    );
    assert!(!node.versions[1].encrypted);
    let gone = opened.file("gone.env").unwrap();
    assert!(gone.current.is_none());
    assert_eq!(gone.deleted.len(), 1);
    assert_eq!(gone.deleted[0].id, "2026-11-26_083010/gone.env");
    assert_eq!(
        gone.deleted[0].rel_path,
        "deleted/2026-11-26_083010/gone.env"
    );
    assert_eq!(gone.deleted[0].mtime_ns, T0);

    // Bulk restore does not bring back deleted files.
    let t = clone_dir();
    let bulk = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert!(bulk.items.iter().all(|i| i.path != "gone.env"));

    let other = tempfile::tempdir().unwrap();
    let sel = files(&[
        (
            "cfg/local.json",
            RestorePoint::Version {
                id: "20261126-083010.json".into(),
            },
        ),
        (
            "gone.env",
            RestorePoint::Deleted {
                id: "2026-11-26_083010/gone.env".into(),
            },
        ),
        ("keep.env", RestorePoint::Latest),
        ("keep.env.missing", RestorePoint::Latest),
        (
            "other.env",
            RestorePoint::Version {
                id: "20000101-000000".into(),
            },
        ),
    ]);
    let plan = plan_restore(&opened, &sel, other.path(), RestoreConflict::Confirm, None).unwrap();
    assert_eq!(
        *action(&plan, "keep.env.missing"),
        ItemAction::Error {
            error: RestoreError::NotInBackup
        }
    );
    assert!(matches!(
        action(&plan, "other.env"),
        ItemAction::Error {
            error: RestoreError::NoSuchPoint { .. }
        }
    ));
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::PartialFailure, "{r:?}");
    assert_eq!(r.counts.restored, 3);
    assert_eq!(r.counts.failed, 2);
    assert_eq!(read(other.path(), "cfg/local.json"), b"{\"v\":1}");
    assert_eq!(mtime_of(&join_rel(other.path(), "cfg/local.json")), T0);
    assert_eq!(read(other.path(), "gone.env"), b"G=1");
    assert_eq!(read(other.path(), "keep.env"), b"K=1");
    assert_eq!(snapshot(&b.project), before);
}

#[test]
fn stamp_and_name_parsing() {
    assert!(parse_version_stamp("20261126-083000").is_some());
    assert!(parse_version_stamp("20261332-083000").is_none());
    assert!(parse_version_stamp("2026112-6083000").is_none());
    assert!(parse_deleted_stamp("2026-11-26_083000").is_some());
    assert!(parse_deleted_stamp("2026-11-26-083000").is_none());
    assert!(parse_deleted_stamp("2026-02-30_083000").is_none());
    assert_eq!(parse_run_folder("2026-11-26_083000").map(|x| x.1), Some(1));
    assert_eq!(
        parse_run_folder("2026-11-26_083000-3").map(|x| x.1),
        Some(3)
    );
    assert!(parse_run_folder("2026-11-26_083000-1").is_none());
    assert!(parse_run_folder("2026-11-26_083000-02").is_none());
    assert_eq!(
        parse_version_name("20261126-083000.json"),
        Some(("20261126-083000", 1, ".json"))
    );
    assert_eq!(
        parse_version_name("20261126-083000-12.age"),
        Some(("20261126-083000", 12, ".age"))
    );
    assert_eq!(
        parse_version_name("20261126-083000"),
        Some(("20261126-083000", 1, ""))
    );
    for bad in [
        "20261126-083000-1.json",
        "20261126-083000-02",
        "20261126-083000.tar.gz",
        "20261126-083000x",
        "notes.txt",
        "20261126-083000.",
    ] {
        assert_eq!(parse_version_name(bad), None, "{bad}");
    }
}

/// Review 2: names in `deleted/` are literal; a same-second collision is a
/// sibling run folder `-N` (the copier's naming), never a renamed file.
#[test]
fn deleted_names_are_literal_and_run_folders_carry_the_suffix() {
    let (_root, project) = raw_backup();
    let deleted = project.join(META_DIR_NAME).join("deleted");
    write_at(&deleted, "2026-11-26_083000/cert.pem", b"CERT-ONE");
    write_at(
        &deleted,
        "2026-11-26_083000/cert-2.pem",
        b"CERT-TWO (another file)",
    );
    write_at(&deleted, "2026-11-26_083000-2/cert.pem", b"CERT-ONE-LATER");
    let opened = open_backup(&project, None).unwrap();
    let cert = opened.file("cert.pem").unwrap();
    let ids: Vec<(&str, u32)> = cert
        .deleted
        .iter()
        .map(|d| (d.id.as_str(), d.seq))
        .collect();
    assert_eq!(
        ids,
        [
            ("2026-11-26_083000-2/cert.pem", 2),
            ("2026-11-26_083000/cert.pem", 1)
        ]
    );
    let other = opened.file("cert-2.pem").unwrap();
    assert_eq!(other.deleted[0].id, "2026-11-26_083000/cert-2.pem");

    let t = tempfile::tempdir().unwrap();
    let sel = files(&[
        (
            "cert.pem",
            RestorePoint::Deleted {
                id: "2026-11-26_083000/cert.pem".into(),
            },
        ),
        (
            "cert-2.pem",
            RestorePoint::Deleted {
                id: "2026-11-26_083000/cert-2.pem".into(),
            },
        ),
    ]);
    let plan = plan_restore(&opened, &sel, t.path(), RestoreConflict::Confirm, None).unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(read(t.path(), "cert.pem"), b"CERT-ONE");
    assert_eq!(read(t.path(), "cert-2.pem"), b"CERT-TWO (another file)");
}

/// The copier side of review 2: a collision goes to `deleted/<stamp>-2/`.
#[test]
fn copier_collision_in_deleted_is_restorable() {
    let mut b = Bk::new("*.env\n");
    b.write_src("x.env", b"mine", T0);
    for i in 0..4 {
        b.write_src(&format!("pad{i}.env"), b"p", T0);
    }
    b.backup(Mode::Sync, 0);
    b.remove_src("x.env");
    let taken = b
        .meta
        .join("deleted")
        .join("2026-11-26_083001")
        .join("x.env");
    fs::create_dir_all(taken.parent().unwrap()).unwrap();
    fs::write(&taken, b"earlier run in the same second").unwrap();
    b.backup(Mode::Sync, 1);
    assert!(b.meta.join("deleted/2026-11-26_083001-2/x.env").is_file());
    let opened = b.open();
    let x = opened.file("x.env").unwrap();
    let ids: Vec<&str> = x.deleted.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(
        ids,
        ["2026-11-26_083001-2/x.env", "2026-11-26_083001/x.env"]
    );
    let t = tempfile::tempdir().unwrap();
    let sel = files(&[(
        "x.env",
        RestorePoint::Deleted {
            id: ids[0].to_string(),
        },
    )]);
    let plan = plan_restore(&opened, &sel, t.path(), RestoreConflict::Confirm, None).unwrap();
    assert_eq!(run(&opened, &plan).status, RestoreStatus::Success);
    assert_eq!(read(t.path(), "x.env"), b"mine");
}

/// Review 9: history ids are unique per file (`stamp.json` vs `stamp.age`).
#[test]
fn history_ids_are_unique() {
    let (_root, project) = raw_backup();
    let v = project.join(META_DIR_NAME).join("versions");
    write_at(&v, "cfg/a.json/20261126-083000.json", b"{}");
    write_at(&v, "cfg/a.json/20261126-083000.age", b"not really age");
    let opened = open_backup(&project, None).unwrap();
    let node = opened.file("cfg/a.json").unwrap();
    let mut ids: Vec<&str> = node.versions.iter().map(|v| v.id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, ["20261126-083000.age", "20261126-083000.json"]);
}

// ---------------------------------------------------------------- encryption

#[test]
fn encrypted_files_need_the_passphrase_and_matching_key() {
    let mut b = Bk::encrypted("*.env\n*.json\n*.pem\n");
    let secret = b"API_KEY=dummy-not-a-real-key\n".as_slice();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    b.write_src(".env", secret, T0);
    b.write_src("deep/server.pem", &big, T0 + SEC);
    b.write_src("plain.json", b"{}", T0 + 2 * SEC);
    b.backup(Mode::Overwrite, 0);
    // Remove the second identity copy: an unlock that repairs would write it.
    fs::remove_file(b.meta.join(IDENTITY_BACKUP_FILE)).unwrap();
    let before = snapshot(&b.project);

    let opened = b.open();
    assert!(opened.encryption_set_up);
    assert!(opened.has_encrypted_files());
    let env = opened.file(".env").unwrap().current.clone().unwrap();
    assert!(env.encrypted);
    assert_eq!(env.plain_name, None);
    assert_eq!(env.stored_name, ".env.age");
    assert_eq!(env.target_name, ".env");

    let t = clone_dir();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert!(plan.needs_key());
    assert_eq!(plan.counts.write, 3);

    // No key / wrong passphrase: fails before anything is written.
    for key in [None, Some(RestoreKey::Passphrase(pass(WRONG)))] {
        let want = if key.is_some() {
            RestoreFatal::WrongPassphrase
        } else {
            RestoreFatal::PassphraseRequired
        };
        let r = execute_restore(&opened, &plan, &Decisions::none(), &mut ctx_with(key));
        assert_eq!(r.status, RestoreStatus::Failed);
        assert_eq!(r.fatal, Some(want));
        assert_eq!(r.counts.not_run, 3);
        assert_eq!(snapshot(t.path()).len(), 1, "only .git");
    }

    // Pin of another key: refused even with the right passphrase.
    let elsewhere = tempfile::tempdir().unwrap();
    let other_pin = setup_with(
        elsewhere.path(),
        &pass(PASS),
        TEST_WF,
        "2026-11-28T00:00:00Z".into(),
    )
    .unwrap();
    let mis = open_backup(&b.project, Some(&other_pin)).unwrap();
    let mis_plan = plan_bulk_restore(&mis, t.path(), None).unwrap();
    let r = execute_restore(&mis, &mis_plan, &Decisions::none(), &mut with_pass());
    assert_eq!(r.fatal, Some(RestoreFatal::RecipientMismatch));
    // An identity of another backup is refused too.
    let foreign = unlock_identity_read_only(elsewhere.path(), None, &pass(PASS)).unwrap();
    let r = execute_restore(
        &opened,
        &plan,
        &Decisions::none(),
        &mut ctx_with(Some(RestoreKey::Identity(Box::new(foreign)))),
    );
    assert_eq!(r.fatal, Some(RestoreFatal::RecipientMismatch));
    assert_eq!(snapshot(t.path()).len(), 1);

    // The right passphrase.
    let r = execute_restore(&opened, &plan, &Decisions::none(), &mut with_pass());
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(read(t.path(), ".env"), secret);
    assert_eq!(read(t.path(), "deep/server.pem"), big);
    assert_eq!(read(t.path(), "plain.json"), b"{}");
    assert_eq!(r.bytes_written, (secret.len() + big.len() + 2) as u64);
    assert_eq!(mtime_of(&t.path().join(".env")), T0);
    assert_eq!(mtime_of(&join_rel(t.path(), "deep/server.pem")), T0 + SEC);
    assert!(!t.path().join(".env.age").exists());
    assert!(temps(t.path()).is_empty());
    // Nothing was repaired or written at the destination.
    assert_eq!(snapshot(&b.project), before);
    assert!(!b.meta.join(IDENTITY_BACKUP_FILE).exists());

    // Restoring again: identical by keyed hash (with this PC's key) or by
    // metadata (without it); a same-size different file is a conflict.
    let with_key = plan_bulk_restore(&opened, t.path(), b.hash_key.as_ref()).unwrap();
    assert_eq!(
        item(&with_key, ".env").sameness,
        Sameness::Identical {
            basis: SameBasis::KeyedHash
        }
    );
    assert!(!with_key.needs_key());
    let without = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert_eq!(
        item(&without, ".env").sameness,
        Sameness::Identical {
            basis: SameBasis::Metadata
        }
    );
    let mut changed = secret.to_vec();
    changed[0] = b'X';
    fs::write(t.path().join(".env"), &changed).unwrap();
    let p = plan_bulk_restore(&opened, t.path(), b.hash_key.as_ref()).unwrap();
    assert_eq!(item(&p, ".env").sameness, Sameness::Differs);
    assert_eq!(*action(&p, ".env"), ItemAction::Conflict);
    let p = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert_eq!(item(&p, ".env").sameness, Sameness::Unknown);
    assert_eq!(*action(&p, ".env"), ItemAction::Conflict);

    // An identity unlocked earlier works without a second unlock.
    let id = unlock_identity_read_only(&b.meta, b.pinned.as_deref(), &pass(PASS)).unwrap();
    let r = execute_restore(
        &opened,
        &p,
        &Decisions::all(ConflictDecision::Overwrite),
        &mut ctx_with(Some(RestoreKey::Identity(Box::new(id)))),
    );
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(read(t.path(), ".env"), secret);
    assert_eq!(read(t.path(), &kept(".env")), changed);
    assert_eq!(kept(".env"), format!(".env.before-restore-{KEPT_STAMP}"));
    assert_eq!(snapshot(&b.project), before);
}

/// Review 10: a copy of the identity that unlocks to another key does not
/// hide the good copy.
#[test]
fn identity_copy_with_another_key_falls_back_to_the_other_copy() {
    let b = Bk::encrypted("*.env\n");
    let elsewhere = tempfile::tempdir().unwrap();
    setup_with(
        elsewhere.path(),
        &pass(PASS),
        TEST_WF,
        "2026-11-28T00:00:00Z".into(),
    )
    .unwrap();
    fs::copy(
        elsewhere.path().join(IDENTITY_FILE),
        b.meta.join(IDENTITY_FILE),
    )
    .unwrap();
    let id = unlock_identity_read_only(&b.meta, b.pinned.as_deref(), &pass(PASS)).unwrap();
    assert_eq!(Some(id.recipient()), b.pinned);
    // Both copies foreign: a mismatch, not "wrong passphrase".
    fs::copy(
        elsewhere.path().join(IDENTITY_FILE),
        b.meta.join(IDENTITY_BACKUP_FILE),
    )
    .unwrap();
    assert!(matches!(
        unlock_identity_read_only(&b.meta, b.pinned.as_deref(), &pass(PASS)),
        Err(crate::crypto::IdentityError::RecipientMismatch)
    ));
}

#[test]
fn skipping_encrypted_files_needs_no_passphrase() {
    let mut b = Bk::encrypted("*.env\n*.json\n");
    b.write_src(".env", b"S=1", T0);
    b.write_src("plain.json", b"{}", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    let t = clone_dir();
    let plan = plan_restore(
        &opened,
        &files(&[("plain.json", RestorePoint::Latest)]),
        t.path(),
        RestoreConflict::Confirm,
        None,
    )
    .unwrap();
    assert!(!plan.needs_key());
    assert_eq!(run(&opened, &plan).status, RestoreStatus::Success);

    // A conflict on an encrypted file that is skipped needs no key either.
    fs::write(t.path().join(".env"), b"S=2").unwrap();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert!(plan.needs_key());
    let r = execute_restore(
        &opened,
        &plan,
        &Decisions::all(ConflictDecision::Skip),
        &mut ctx_with(None),
    );
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(*outcome(&r, ".env"), RestoreOutcome::SkippedByPolicy);
}

#[test]
fn corrupted_encrypted_copy_leaves_nothing() {
    let mut b = Bk::encrypted(".env.*\n");
    let big: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8).collect();
    b.write_src(".env.big", &big, T0);
    b.write_src(".env.small", b"B=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened_before = b.open();
    // Truncate the stored copy of .env.big (keeping its modified time).
    let stored = b.project.join(".env.big.age");
    let data = fs::read(&stored).unwrap();
    fs::write(&stored, &data[..data.len() - 100]).unwrap();
    set_mtime(&stored, T0);
    let opened = b.open();
    assert!(
        opened
            .file(".env.big")
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .stale
    );
    let t = clone_dir();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let r = execute_restore(&opened, &plan, &Decisions::none(), &mut with_pass());
    assert_eq!(r.status, RestoreStatus::PartialFailure, "{r:?}");
    assert!(matches!(
        outcome(&r, ".env.big"),
        RestoreOutcome::Failed {
            error: RestoreError::Decrypt { .. }
        }
    ));
    assert_eq!(*outcome(&r, ".env.small"), RestoreOutcome::Restored);
    assert!(!t.path().join(".env.big").exists());
    assert!(temps(t.path()).is_empty());

    // A plan made before the copy changed: refused as changed.
    let t2 = clone_dir();
    let plan = plan_bulk_restore(&opened_before, t2.path(), None).unwrap();
    let r = execute_restore(&opened_before, &plan, &Decisions::none(), &mut with_pass());
    assert_eq!(
        *outcome(&r, ".env.big"),
        RestoreOutcome::Failed {
            error: RestoreError::SourceChanged
        }
    );
    assert!(!t2.path().join(".env.big").exists());
}

/// Review 4: a stored copy that no longer matches its record is "unknown",
/// never "identical"; and a stored copy touched after planning (same size,
/// other time) is refused.
#[test]
fn stale_record_is_not_identical_and_stored_time_is_rechecked() {
    let mut b = Bk::encrypted("*.env\n");
    b.write_src(".env", b"OLD=1", T0);
    b.write_src("b.env", b"B=1", T0);
    b.backup(Mode::Overwrite, 0);
    let t = clone_dir();
    fs::write(t.path().join(".env"), b"OLD=1").unwrap();
    set_mtime(&t.path().join(".env"), T0);
    // Metadata-identical while the record is trusted.
    let p = plan_bulk_restore(&b.open(), t.path(), None).unwrap();
    assert_eq!(*action(&p, ".env"), ItemAction::SkipIdentical);
    // An interrupted run left other content under the stored name.
    let stored = b.project.join(".env.age");
    let mut data = fs::read(&stored).unwrap();
    data.extend_from_slice(b"garbage");
    fs::write(&stored, &data).unwrap();
    let opened = b.open();
    let cur = opened.file(".env").unwrap().current.clone().unwrap();
    assert!(cur.stale && cur.size.is_none());
    let p = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Overwrite,
        None,
    )
    .unwrap();
    assert_eq!(item(&p, ".env").sameness, Sameness::Unknown);
    assert_eq!(*action(&p, ".env"), ItemAction::Replace);

    // Same size, other time after planning: refused.
    let t2 = clone_dir();
    let p = plan_bulk_restore(&opened, t2.path(), None).unwrap();
    set_mtime(&b.project.join("b.env"), T0 + 99 * SEC);
    let r = execute_restore(&opened, &p, &Decisions::none(), &mut with_pass());
    assert_eq!(
        *outcome(&r, "b.env"),
        RestoreOutcome::Failed {
            error: RestoreError::SourceChanged
        }
    );
    assert!(!t2.path().join("b.env").exists());
}

#[test]
fn missing_or_corrupt_manifest_falls_back_to_listing() {
    let mut b = Bk::encrypted("*.env\n*.json\n");
    b.write_src(".env", b"S=secret", T0);
    b.write_src("cfg/a.json", b"{}", T0 + SEC);
    b.backup(Mode::Overwrite, 0);
    b.write_src("cfg/a.json", b"{\"v\":2}", T0 + 2 * SEC);
    b.backup(Mode::Overwrite, 10);
    for corrupt in [false, true] {
        let mpath = b.meta.join(MANIFEST_FILE_NAME);
        if corrupt {
            fs::write(&mpath, b"{ not json").unwrap();
        } else {
            fs::remove_file(&mpath).unwrap();
        }
        let before = snapshot(&b.project);
        let opened = b.open();
        assert!(
            matches!(opened.manifest, ManifestStatus::Listed { .. }),
            "{:?}",
            opened.manifest
        );
        let env = opened.file(".env").unwrap().current.clone().unwrap();
        assert!(env.encrypted, "{env:?}");
        assert_eq!(env.plain_name.as_deref(), Some(".env.age"));
        assert_eq!(env.size, None);
        assert_eq!(env.mtime_ns, T0);
        assert!(opened.file(".env.age").is_none());
        assert_eq!(opened.file("cfg/a.json").unwrap().versions.len(), 1);
        let t = clone_dir();
        let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
        // Inferred encryption never requires the passphrase up front.
        assert!(!plan.needs_key());
        let r = execute_restore(&opened, &plan, &Decisions::none(), &mut with_pass());
        assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
        assert_eq!(read(t.path(), ".env"), b"S=secret");
        assert_eq!(read(t.path(), "cfg/a.json"), b"{\"v\":2}");
        assert_eq!(mtime_of(&t.path().join(".env")), T0);
        // Listing the destination wrote nothing (no manifest saved).
        assert_eq!(snapshot(&b.project), before);
    }
}

/// Review 7: an `.age` file whose encryption was only inferred and that is
/// not this backup's encryption is restored as it is.
#[test]
fn inferred_age_file_of_another_key_is_restored_as_stored() {
    let mut b = Bk::encrypted("*.env\n");
    b.write_src(".env", b"S=1", T0);
    b.backup(Mode::Overwrite, 0);
    // A user's own age file, encrypted to another key, moved aside.
    let elsewhere = tempfile::tempdir().unwrap();
    let other_pin = setup_with(
        elsewhere.path(),
        &pass(PASS),
        TEST_WF,
        "2026-11-28T00:00:00Z".into(),
    )
    .unwrap();
    let enc = AgeEncryptor::for_backup(elsewhere.path(), &other_pin).unwrap();
    let mut blob = Vec::new();
    enc.encrypt(&mut &b"user data"[..], &mut blob).unwrap();
    write_at(
        &b.meta.join("deleted"),
        "2026-11-26_083000/notes.txt.age",
        &blob,
    );
    let opened = b.open();
    let h = opened.file("notes.txt").unwrap().deleted[0].clone();
    assert!(h.encrypted);
    assert_eq!(h.plain_name.as_deref(), Some("notes.txt.age"));
    let sel = files(&[("notes.txt", RestorePoint::Deleted { id: h.id.clone() })]);
    for key in [true, false] {
        let t = tempfile::tempdir().unwrap();
        let plan = plan_restore(&opened, &sel, t.path(), RestoreConflict::Confirm, None).unwrap();
        assert!(!plan.needs_key());
        let mut ctx = if key { with_pass() } else { ctx_with(None) };
        let r = execute_restore(&opened, &plan, &Decisions::none(), &mut ctx);
        assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
        assert_eq!(read(t.path(), "notes.txt.age"), blob);
        assert!(!t.path().join("notes.txt").exists());
        assert_eq!(r.item("notes.txt").unwrap().target_name, "notes.txt.age");
        assert!(
            r.warnings
                .iter()
                .any(|w| matches!(w, RestoreWarning::RestoredAsStored { target_name, .. } if target_name == "notes.txt.age"))
        );
        assert!(temps(t.path()).is_empty());
    }
}

// ---------------------------------------------------------------- failures

#[test]
fn destination_unreachable_mid_restore_fails_without_partial_files() {
    let mut b = Bk::new("*.env\n");
    for i in 0..4 {
        b.write_src(&format!("f{i}.env"), format!("F={i}").as_bytes(), T0);
    }
    b.backup(Mode::Overwrite, 0);
    let t = clone_dir();
    let opened = b.open();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let project = b.project.clone();
    let moved = project.with_file_name("proj-unplugged");
    let r = {
        let mut cb = |p: RestoreProgress<'_>| {
            if p.items_done == 2 && project.exists() {
                fs::rename(&project, &moved).unwrap();
            }
        };
        let mut ctx = ctx_with(None);
        ctx.progress = Some(&mut cb);
        execute_restore(&opened, &plan, &Decisions::none(), &mut ctx)
    };
    assert_eq!(r.status, RestoreStatus::Failed, "{r:?}");
    assert!(matches!(
        r.fatal,
        Some(RestoreFatal::DestinationUnreachable { .. })
    ));
    assert_eq!(r.counts.restored, 2);
    assert_eq!(r.counts.not_run, 2);
    assert!(!t.path().join("f2.env").exists());
    assert!(temps(t.path()).is_empty());

    // Not reachable at the start: nothing is done.
    let t2 = clone_dir();
    let opened2 = open_backup(&moved, None).unwrap();
    let plan = plan_bulk_restore(&opened2, t2.path(), None).unwrap();
    fs::rename(&moved, moved.with_file_name("proj-gone")).unwrap();
    let r = run(&opened2, &plan);
    assert_eq!(r.status, RestoreStatus::Failed);
    assert!(matches!(
        r.fatal,
        Some(RestoreFatal::DestinationUnreachable { .. })
    ));
    assert_eq!(snapshot(t2.path()).len(), 1);
    assert!(matches!(
        open_backup(&project, None),
        Err(OpenError::Unreachable { .. })
    ));
}

#[test]
fn cancel_mid_file_leaves_no_temp_files() {
    let mut b = Bk::new("*.bin\n*.env\n");
    b.write_src("a.env", b"A=1", T0);
    b.write_src("big.bin", &vec![1u8; 3 * 1024 * 1024], T0);
    b.write_src("z.env", b"Z=1", T0);
    b.backup(Mode::Overwrite, 0);
    let t = clone_dir();
    let opened = b.open();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let r = {
        let mut cb = |p: RestoreProgress<'_>| {
            if p.path == "big.bin" && p.bytes_done > 1024 * 1024 {
                flag.store(true, Ordering::SeqCst);
            }
        };
        let mut ctx = ctx_with(None);
        ctx.cancel = cancel;
        ctx.progress = Some(&mut cb);
        execute_restore(&opened, &plan, &Decisions::none(), &mut ctx)
    };
    assert_eq!(r.status, RestoreStatus::Cancelled, "{r:?}");
    assert!(r.cancelled);
    assert_eq!(*outcome(&r, "a.env"), RestoreOutcome::Restored);
    assert_eq!(*outcome(&r, "big.bin"), RestoreOutcome::NotRun);
    assert_eq!(*outcome(&r, "z.env"), RestoreOutcome::NotRun);
    assert!(!t.path().join("big.bin").exists());
    assert!(!t.path().join("z.env").exists());
    assert!(temps(t.path()).is_empty());
}

/// Review 11: folders created for an item that then fails are removed.
#[test]
fn folders_created_for_a_failed_item_are_removed() {
    let mut b = Bk::new("*.env\n");
    b.write_src("deep/er/a.env", b"A=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    let t = clone_dir();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let stored = join_rel(&b.project, "deep/er/a.env");
    fs::write(&stored, b"A=2").unwrap();
    set_mtime(&stored, T0 + SEC);
    let r = run(&opened, &plan);
    assert_eq!(
        *outcome(&r, "deep/er/a.env"),
        RestoreOutcome::Failed {
            error: RestoreError::SourceChanged
        }
    );
    assert!(!t.path().join("deep").exists());
}

// ---------------------------------------------------------------- plans

/// Review 5: a plan is never trusted: items are re-derived from the opened
/// backup, and a plan of another backup is refused.
#[test]
fn tampered_plans_are_refused() {
    let mut b = Bk::new("*.env\n");
    b.write_src("a.env", b"A", T0);
    b.write_src("b.env", b"B", T0);
    b.backup(Mode::Overwrite, 0);
    let outside = b.project.parent().unwrap().join("outside-secret.txt");
    fs::write(&outside, b"SECRET").unwrap();
    let opened = b.open();
    let t = clone_dir();
    let mut plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let i = plan.items.iter().position(|i| i.path == "a.env").unwrap();
    plan.items[i].source = "../outside-secret.txt".into();
    plan.items[i].stored_size = 6;
    let j = plan.items.iter().position(|i| i.path == "b.env").unwrap();
    plan.items[j].target_name = ".git/hooks/pre-commit".into();
    let r = run(&opened, &plan);
    for p in ["a.env", "b.env"] {
        assert_eq!(
            *outcome(&r, p),
            RestoreOutcome::Failed {
                error: RestoreError::PlanMismatch
            }
        );
    }
    assert_eq!(snapshot(t.path()).len(), 1);

    // The plan of one backup cannot be run against another.
    let mut other = Bk::new("*.env\n");
    other.write_src("a.env", b"A", T0);
    other.backup(Mode::Overwrite, 0);
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let r = run(&other.open(), &plan);
    assert_eq!(r.fatal, Some(RestoreFatal::PlanMismatch));

    for (src, point, ok) in [
        ("a.env", RestorePoint::Latest, true),
        ("../x", RestorePoint::Latest, false),
        (
            ".gitignored-backup/versions/a/x",
            RestorePoint::Latest,
            false,
        ),
        (
            ".gitignored-backup/versions/a/20261126-083000",
            RestorePoint::Version { id: "x".into() },
            true,
        ),
        (
            ".gitignored-backup/deleted/2026-11-26_083000/a",
            RestorePoint::Version { id: "x".into() },
            false,
        ),
        (
            ".gitignored-backup/versions/../../x",
            RestorePoint::Version { id: "x".into() },
            false,
        ),
        (
            ".gitignored-backup/deleted/x",
            RestorePoint::Deleted { id: "x".into() },
            false,
        ),
    ] {
        assert_eq!(validate_source(src, &point).is_ok(), ok, "{src}");
    }
}

// ---------------------------------------------------------------- paths

#[test]
fn target_names_are_validated() {
    for bad in [
        "../x",
        "a/../../x",
        "/abs",
        "C:/x",
        "a\\b",
        "",
        "a//b",
        ".gitignored-backup/x",
        "sub/.GITIGNORED-BACKUP/x",
        ".git/hooks/post-checkout",
        "vendor/.git/config",
        ".GIT./x",
        // Git's NTFS / HFS aliases of `.git` (review 1).
        "GIT~1/hooks/pre-commit",
        "git~12/config",
        ".git:stream/x",
        ".git::$INDEX_ALLOCATION/x",
        ".g\u{200c}it/hooks/x",
        "\u{feff}.git/x",
        ".GiT\u{200d} ./x",
        ".gitignored-backup ./x",
        "dir/.x.0123456789abcdef0123456789abcdef.gbtmp",
    ] {
        assert!(validate_target_name(bad).is_err(), "{bad:?}");
    }
    for good in [
        ".env",
        "cfg/local.json",
        ".github/x",
        "a.git/b",
        "my.gitignore",
        "git~/x",
        "agit~1/x",
        ".gitkeep",
    ] {
        assert!(validate_target_name(good).is_ok(), "{good:?}");
    }
    #[cfg(windows)]
    for bad in ["aux.txt", "a/b:c", "trail.", "x/con"] {
        assert!(validate_target_name(bad).is_err(), "{bad:?}");
    }
}

/// Review 1: the reviewer's repro. A destination planting `GIT~1/hooks/...`
/// (an 8.3 alias of `.git` at the target) is refused and nothing is written.
#[test]
fn planted_short_name_into_git_hooks_is_refused() {
    let (_root, project) = raw_backup();
    write_at(
        &project,
        "GIT~1/hooks/pre-commit",
        b"#!/bin/sh\necho pwned\n",
    );
    let opened = open_backup(&project, None).unwrap();
    let t = clone_dir();
    fs::create_dir(t.path().join(".git").join("hooks")).unwrap();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert!(matches!(
        action(&plan, "GIT~1/hooks/pre-commit"),
        ItemAction::Error {
            error: RestoreError::InvalidPath { .. }
        }
    ));
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::PartialFailure);
    assert!(!t.path().join(".git/hooks/pre-commit").exists());
    assert!(
        fs::read_dir(t.path().join(".git/hooks"))
            .unwrap()
            .next()
            .is_none()
    );
}

/// Review 1: real paths are checked, not name text. Uses real 8.3 short
/// names when the volume has them (skipped otherwise).
#[test]
fn real_paths_are_checked_with_short_names() {
    let (_root, project) = raw_backup();
    let t = tempfile::tempdir().unwrap();
    let guard = RealGuard::new(&project, t.path()).unwrap();
    // `.git` folder (clone) and `.git` file (worktree), management folder.
    fs::create_dir_all(t.path().join("repo/.git/hooks")).unwrap();
    fs::create_dir_all(t.path().join("wt")).unwrap();
    fs::write(t.path().join("wt/.git"), b"gitdir: elsewhere").unwrap();
    fs::create_dir_all(t.path().join(".gitignored-backup")).unwrap();
    let root = dest::verbatim_path(t.path());
    // Real names are refused whatever the spelling used to reach them.
    assert!(matches!(
        check_ancestor(&root, "repo/.git", &guard),
        Err(RestoreError::ProtectedFolder { .. })
    ));
    assert!(matches!(
        guard.check(&join_rel(&root, "wt/.git"), "wt/.git"),
        Err(RestoreError::ProtectedFolder { .. })
    ));
    let mut short_names = 0;
    for (alias, rel_real) in [
        ("repo/GIT~1", "repo/.git"),
        ("repo/GIT~1/hooks", "repo/.git/hooks"),
        ("GITIGN~1", ".gitignored-backup"),
    ] {
        if !join_rel(t.path(), alias).exists() {
            continue; // 8.3 names disabled on this volume
        }
        short_names += 1;
        // The alias really is the protected folder.
        assert_eq!(
            fs::canonicalize(join_rel(t.path(), alias)).unwrap(),
            fs::canonicalize(join_rel(t.path(), rel_real)).unwrap()
        );
        assert!(
            matches!(
                check_ancestor(&root, alias, &guard),
                Err(RestoreError::ProtectedFolder { .. })
            ),
            "{alias}"
        );
    }
    if join_rel(t.path(), "wt/GIT~1").exists() {
        short_names += 1;
        assert!(matches!(
            guard.check(&join_rel(&root, "wt/GIT~1"), "wt/GIT~1"),
            Err(RestoreError::ProtectedFolder { .. })
        ));
    }
    eprintln!("short names exercised: {short_names}");

    // End to end, with a name the text checks cannot know: in a fresh
    // target, `.gitignored-a` takes `GITIGN~1`, so `.gitignored-backup` is
    // `GITIGN~2`. A destination planting `GITIGN~2/x.txt` (free there: its
    // own management folder is `GITIGN~1`) resolves into it and is refused.
    let t2 = tempfile::tempdir().unwrap();
    fs::create_dir(t2.path().join(".gitignored-a")).unwrap();
    fs::create_dir(t2.path().join(".gitignored-backup")).unwrap();
    let alias_ok = fs::canonicalize(t2.path().join("GITIGN~2"))
        .ok()
        .is_some_and(|p| p.ends_with(".gitignored-backup"));
    write_at(&project, "GITIGN~2/x.txt", b"x");
    let opened = open_backup(&project, None).unwrap();
    if alias_ok && opened.file("GITIGN~2/x.txt").is_some() {
        short_names += 1;
        let plan = plan_bulk_restore(&opened, t2.path(), None).unwrap();
        assert!(
            matches!(
                action(&plan, "GITIGN~2/x.txt"),
                ItemAction::Error {
                    error: RestoreError::ProtectedFolder { .. }
                }
            ),
            "{plan:?}"
        );
        run(&opened, &plan);
        assert!(!t2.path().join(".gitignored-backup/x.txt").exists());
    }
    eprintln!("short names exercised (with end to end): {short_names}");
}

/// Review 1: a target inside the backup reached through a short name of the
/// destination folder is refused.
#[test]
fn short_name_into_the_backup_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dest_root = root.path().join("destination-folder");
    fs::create_dir(&dest_root).unwrap();
    create_identity(&dest_root, "proj", "pc", Uuid::new_v4(), at(0)).unwrap();
    let project = dest_root.join("proj");
    // The planted name is the short name of `destination-folder`.
    write_at(&project, "DESTIN~1/proj/x.txt", b"x");
    let opened = open_backup(&project, None).unwrap();
    if !root.path().join("DESTIN~1").exists() {
        eprintln!("8.3 names disabled: skipped");
        return;
    }
    let plan = plan_bulk_restore(&opened, root.path(), None).unwrap();
    assert_eq!(
        *action(&plan, "DESTIN~1/proj/x.txt"),
        ItemAction::Error {
            error: RestoreError::InsideBackup
        }
    );
    let before = snapshot(&project);
    run(&opened, &plan);
    assert_eq!(snapshot(&project), before);
}

#[test]
fn ancestors_must_be_real_folders() {
    let mut b = Bk::new("*.env\n");
    b.write_src("sub/a.env", b"A=1", T0);
    b.write_src("dir/b.env", b"B=1", T0);
    b.write_src("c.env", b"C=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    let outside = tempfile::tempdir().unwrap();

    let t = clone_dir();
    // `sub` is a file; `c.env` is a folder; `dir` links outside the target.
    fs::write(t.path().join("sub"), b"file").unwrap();
    fs::create_dir(t.path().join("c.env")).unwrap();
    let linked = dir_link(outside.path(), &t.path().join("dir"));
    #[cfg(windows)]
    assert!(linked, "a junction can always be created on Windows");
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert_eq!(
        *action(&plan, "sub/a.env"),
        ItemAction::Error {
            error: RestoreError::AncestorNotDir { name: "sub".into() }
        }
    );
    assert_eq!(
        *action(&plan, "c.env"),
        ItemAction::Error {
            error: RestoreError::TargetIsDir {
                name: "c.env".into()
            }
        }
    );
    if linked {
        assert_eq!(
            *action(&plan, "dir/b.env"),
            ItemAction::Error {
                error: RestoreError::AncestorIsLink { name: "dir".into() }
            }
        );
    }
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::PartialFailure);
    assert_eq!(read(t.path(), "sub"), b"file");

    // A link that appears after planning is refused when executing.
    let t2 = clone_dir();
    let plan2 = plan_bulk_restore(&opened, t2.path(), None).unwrap();
    assert_eq!(*action(&plan2, "dir/b.env"), ItemAction::Write);
    if dir_link(outside.path(), &t2.path().join("dir")) {
        let r = run(&opened, &plan2);
        assert_eq!(
            *outcome(&r, "dir/b.env"),
            RestoreOutcome::Failed {
                error: RestoreError::AncestorIsLink { name: "dir".into() }
            }
        );
        assert_eq!(*outcome(&r, "c.env"), RestoreOutcome::Restored);
    }
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

/// Review 8: links at the destination are never followed.
#[test]
fn links_at_the_destination_are_not_followed() {
    let mut b = Bk::new("*.env\n");
    b.write_src("sub/a.env", b"A=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    let t = clone_dir();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    // Replace the stored folder with a link to a look-alike elsewhere.
    let elsewhere = tempfile::tempdir().unwrap();
    fs::copy(
        join_rel(&b.project, "sub/a.env"),
        elsewhere.path().join("a.env"),
    )
    .unwrap();
    set_mtime(&elsewhere.path().join("a.env"), T0);
    let sub = b.project.join("sub");
    fs::rename(&sub, b.project.join("sub-moved")).unwrap();
    if !dir_link(elsewhere.path(), &sub) {
        return;
    }
    let r = run(&opened, &plan);
    assert!(
        matches!(
            outcome(&r, "sub/a.env"),
            RestoreOutcome::Failed {
                error: RestoreError::SourceNotAFile { .. }
            }
        ),
        "{r:?}"
    );
    assert!(!t.path().join("sub").exists());
    // And at plan time.
    let p = plan_bulk_restore(&opened, clone_dir().path(), None).unwrap();
    assert!(matches!(
        action(&p, "sub/a.env"),
        ItemAction::Error {
            error: RestoreError::SourceNotAFile { .. }
        }
    ));
}

#[test]
fn target_inside_the_backup_is_refused() {
    let mut b = Bk::new("*.env\n");
    b.write_src("a.env", b"A=1", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    for root in [b.project.clone(), b.meta.clone()] {
        assert_eq!(
            plan_bulk_restore(&opened, &root, None).unwrap_err(),
            PlanError::TargetRootInsideBackup
        );
    }
    let missing = b.project.with_file_name("nope");
    assert!(matches!(
        plan_bulk_restore(&opened, &missing, None),
        Err(PlanError::TargetRootNotDir { .. })
    ));
}

// ---------------------------------------------------------------- work tree

/// Review 6: kept-aside files keep their extension last; those Git does not
/// ignore are reported; leftover restore temp files are cleaned up.
#[test]
fn kept_files_are_checked_against_ignore_rules() {
    let mut b = Bk::new("*.pem\n.env\n");
    b.write_src("key.pem", b"KEY-backup", T0);
    b.write_src(".env", b"E=backup", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    let t = clone_dir();
    fs::write(t.path().join(".gitignore"), "*.pem\n.env\n").unwrap();
    fs::write(t.path().join("key.pem"), b"KEY-local").unwrap();
    fs::write(t.path().join(".env"), b"E=local").unwrap();
    // A temp file of an interrupted restore, and a copier-style one.
    let leftover = ".key.pem.0123456789abcdef0123456789abcdef.restore.gbtmp";
    let other = ".key.pem.0123456789abcdef0123456789abcdef.gbtmp";
    fs::write(t.path().join(leftover), b"partial").unwrap();
    fs::write(t.path().join(other), b"not ours").unwrap();
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Overwrite,
        None,
    )
    .unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    let kept_pem = format!("key.before-restore-{KEPT_STAMP}.pem");
    let kept_env = format!(".env.before-restore-{KEPT_STAMP}");
    assert_eq!(read(t.path(), &kept_pem), b"KEY-local");
    assert_eq!(read(t.path(), &kept_env), b"E=local");
    let not_ignored: Vec<&str> = r
        .warnings
        .iter()
        .filter_map(|w| match w {
            RestoreWarning::KeptFileNotIgnored { path } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(not_ignored, [kept_env.as_str()], "{:?}", r.warnings);
    assert!(!t.path().join(leftover).exists());
    assert!(t.path().join(other).exists());
    assert!(
        r.warnings
            .iter()
            .any(|w| matches!(w, RestoreWarning::LeftoverTempRemoved { path } if path == leftover))
    );
}

// ---------------------------------------------------------------- attributes

#[cfg(windows)]
#[test]
fn read_only_attribute_is_restored() {
    let mut b = Bk::new("*.env\n");
    b.write_src("ro.env", b"R=1", T0);
    b.write_src("rw.env", b"W=1", T0);
    let set_ro = |p: &Path| {
        let mut perm = fs::metadata(p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(p, perm).unwrap();
    };
    set_ro(&b.src.path().join("ro.env"));
    b.backup(Mode::Overwrite, 0);
    let t = clone_dir();
    // A read-only local file is kept aside on overwrite.
    fs::write(t.path().join("ro.env"), b"R=local").unwrap();
    set_ro(&t.path().join("ro.env"));
    let opened = b.open();
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Overwrite,
        None,
    )
    .unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    let ro = |rel: &str| {
        fs::metadata(t.path().join(rel))
            .unwrap()
            .permissions()
            .readonly()
    };
    assert!(ro("ro.env"));
    assert!(!ro("rw.env"));
    assert_eq!(read(t.path(), "ro.env"), b"R=1");
    assert_eq!(read(t.path(), &kept("ro.env")), b"R=local");
}

/// Review 3: mode = stored mode & !umask, at most 0600 for secrets and
/// encrypted files.
#[cfg(unix)]
#[test]
fn unix_mode_is_restored_within_umask_and_secrets_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let mut b = Bk::encrypted("*.env\n*.json\n*.pem\n");
    b.write_src(".env", b"S=1", T0);
    b.write_src("a.json", b"{}", T0);
    b.write_src("b.json", b"{}", T0);
    b.write_src("open.json", b"{}", T0);
    for (rel, mode) in [
        (".env", 0o640),
        ("a.json", 0o755),
        ("b.json", 0o444),
        ("open.json", 0o777),
    ] {
        fs::set_permissions(b.src.path().join(rel), fs::Permissions::from_mode(mode)).unwrap();
    }
    b.backup(Mode::Overwrite, 0);
    // A world-writable unencrypted secret at the destination.
    let (_root, project) = raw_backup();
    write_at(&project, "id.pem", b"k");
    fs::set_permissions(project.join("id.pem"), fs::Permissions::from_mode(0o777)).unwrap();

    let umask = {
        let old = unsafe { libc::umask(0o022) };
        unsafe { libc::umask(old) };
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        let m = old as u32;
        m
    };
    let t = clone_dir();
    let opened = b.open();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    assert!(item(&plan, ".env").encrypted);
    let r = execute_restore(&opened, &plan, &Decisions::none(), &mut with_pass());
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    let o2 = open_backup(&project, None).unwrap();
    let p2 = plan_bulk_restore(&o2, t.path(), None).unwrap();
    assert_eq!(run(&o2, &p2).status, RestoreStatus::Success);
    let mode = |rel: &str| {
        fs::metadata(t.path().join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(".env"), 0o640 & 0o600 & !umask);
    assert_eq!(mode("a.json"), 0o755 & !umask);
    assert_eq!(mode("b.json"), 0o444 & !umask);
    assert_eq!(mode("open.json"), 0o777 & !umask);
    assert_eq!(mode("id.pem"), 0o777 & 0o600 & !umask);
}

// ---------------------------------------------------------------- other PCs

#[test]
fn other_pcs_backup_is_restorable_and_a_running_backup_is_reported() {
    let mut b = Bk::new("*.env\n");
    b.write_src("a.env", b"A=1", T0);
    b.backup(Mode::Overwrite, 0);
    // Owned by another PC, which is backing up right now.
    let mut id = dest::read_identity(&b.meta).unwrap().unwrap();
    id.owner_id = Uuid::new_v4();
    id.owner_host = "other-pc".into();
    dest::atomic_write(
        &b.meta.join(IDENTITY_FILE_NAME),
        &serde_json::to_vec(&id).unwrap(),
    )
    .unwrap();
    let other = acquire_lock(&b.meta, "other-pc", id.owner_id, &SystemClock).unwrap();
    assert!(b.meta.join(LOCK_FILE_NAME).exists());
    let before = snapshot(&b.project);

    let opened = b.open();
    assert_eq!(opened.identity.owner_host, "other-pc");
    assert_eq!(opened.backup_in_progress.as_ref().unwrap().host, "other-pc");
    let t = clone_dir();
    let plan = plan_bulk_restore(&opened, t.path(), None).unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert!(
        r.warnings.iter().any(
            |w| matches!(w, RestoreWarning::BackupInProgress { host, .. } if host == "other-pc")
        )
    );
    assert_eq!(read(t.path(), "a.env"), b"A=1");
    // The other PC's lock and files are untouched.
    assert_eq!(snapshot(&b.project), before);
    drop(other);

    // A backup that was replaced since it was opened is refused.
    let mut id2 = id.clone();
    id2.backup_id = Uuid::new_v4();
    dest::atomic_write(
        &b.meta.join(IDENTITY_FILE_NAME),
        &serde_json::to_vec(&id2).unwrap(),
    )
    .unwrap();
    let r = run(&opened, &plan);
    assert!(matches!(r.fatal, Some(RestoreFatal::BackupChanged { .. })));
}

#[test]
fn not_a_backup() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        open_backup(d.path(), None).unwrap_err(),
        OpenError::NotABackup
    );
    fs::create_dir(d.path().join(META_DIR_NAME)).unwrap();
    fs::write(d.path().join(META_DIR_NAME).join(IDENTITY_FILE_NAME), b"{").unwrap();
    assert!(matches!(
        open_backup(d.path(), None),
        Err(OpenError::Corrupt { .. })
    ));
}

#[test]
fn restore_temp_names() {
    let n = restore_temp_name("a.env");
    assert!(is_restore_temp_name(&n), "{n}");
    assert!(dest::is_temp_name(&n));
    assert!(!is_restore_temp_name(
        ".a.env.0123456789abcdef0123456789abcdef.gbtmp"
    ));
    assert!(!is_restore_temp_name(
        ".a.env.0123456789ABCDEF0123456789abcdef.restore.gbtmp"
    ));
    assert!(!is_restore_temp_name(
        "..0123456789abcdef0123456789abcdef.restore.gbtmp"
    ));
}

// ------------------------------------------------- several repositories

fn fake_repo_at(dir: &Path, gitignore: &str) {
    let g = dir.join(".git");
    fs::create_dir_all(g.join("objects")).unwrap();
    fs::create_dir_all(g.join("refs")).unwrap();
    fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.join(".gitignore"), gitignore).unwrap();
}

/// A target folder (not a repository) with two repositories, one nested in
/// the other: the backup restores into the same layout, the kept-aside
/// check uses each repository's rules, and `.git` stays off limits at
/// every depth.
#[test]
fn restore_into_a_target_with_several_repositories() {
    let mut b = Bk::new("");
    fs::remove_dir(b.src.path().join(".git")).unwrap();
    fs::remove_file(b.src.path().join(".gitignore")).unwrap();
    fake_repo_at(&b.src.path().join("web"), "*.env\n");
    fake_repo_at(&b.src.path().join("web/vendor/lib"), "*.pem\n");
    b.write_src("web/.env", b"W=1", T0);
    b.write_src("web/vendor/lib/key.pem", b"KEY", T0);
    b.backup(Mode::Overwrite, 0);
    let opened = b.open();
    assert_eq!(opened.files.len(), 2);

    // A fresh machine: both repositories cloned again, files missing, one
    // local file in the way.
    let t = tempfile::tempdir().unwrap();
    fake_repo_at(&t.path().join("web"), "*.env\n");
    fake_repo_at(&t.path().join("web/vendor/lib"), "*.pem\n");
    write_at(t.path(), "web/vendor/lib/key.pem", b"LOCAL");
    let plan = plan_restore(
        &opened,
        &Selection::All,
        t.path(),
        RestoreConflict::Overwrite,
        None,
    )
    .unwrap();
    let r = run(&opened, &plan);
    assert_eq!(r.status, RestoreStatus::Success, "{r:?}");
    assert_eq!(read(t.path(), "web/.env"), b"W=1");
    assert_eq!(read(t.path(), "web/vendor/lib/key.pem"), b"KEY");
    // The kept-aside copy matches the nested repository's `*.pem`.
    let kept = format!("web/vendor/lib/key.before-restore-{KEPT_STAMP}.pem");
    assert_eq!(read(t.path(), &kept), b"LOCAL");
    assert!(
        !r.warnings
            .iter()
            .any(|w| matches!(w, RestoreWarning::KeptFileNotIgnored { .. })),
        "{:?}",
        r.warnings
    );
    // `.git` of a nested repository is refused like the top one.
    for bad in [
        "web/.git/hooks/post-checkout",
        "web/vendor/lib/.git/config",
        "web/vendor/lib/GIT~1/hooks/x",
    ] {
        assert!(validate_target_name(bad).is_err(), "{bad:?}");
    }
}
