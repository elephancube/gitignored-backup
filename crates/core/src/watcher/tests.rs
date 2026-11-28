use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use notify::Event;
use notify::event::{AccessKind, CreateKind, EventKind, ModifyKind, RemoveKind};

use super::*;
use crate::runner::RunOutcome;
use crate::scanner::{GlobalExcludes, PresetToggles};

const WAIT: Duration = Duration::from_secs(300);

fn secs(base: Instant, s: u64) -> Instant {
    base + Duration::from_secs(s)
}

// ------------------------------------------------------------ debouncer

#[test]
fn burst_of_changes_gives_one_due_after_the_wait() {
    let t0 = Instant::now();
    let mut d = Debouncer::new(WAIT);
    assert!(!d.poll(t0));
    for i in 0..50 {
        d.on_change(secs(t0, i));
    }
    assert!(d.is_pending());
    assert!(!d.poll(secs(t0, 49)));
    assert!(!d.poll(secs(t0, 49 + 299)));
    assert!(d.poll(secs(t0, 49 + 300)));
    // Consumed: not due again without a new change.
    assert!(!d.poll(secs(t0, 49 + 301)));
    assert!(!d.is_pending());
    assert_eq!(d.deadline(), None);
}

#[test]
fn new_events_keep_extending_the_wait() {
    let t0 = Instant::now();
    let mut d = Debouncer::new(WAIT);
    d.on_change(t0);
    assert_eq!(d.deadline(), Some(secs(t0, 300)));
    d.on_change(secs(t0, 200));
    assert!(!d.poll(secs(t0, 300)));
    assert!(!d.poll(secs(t0, 499)));
    d.on_change(secs(t0, 450));
    assert!(!d.poll(secs(t0, 700)));
    assert!(d.poll(secs(t0, 750)));
}

#[test]
fn a_change_after_the_run_starts_a_new_period() {
    let t0 = Instant::now();
    let mut d = Debouncer::new(WAIT);
    d.on_change(t0);
    assert!(d.poll(secs(t0, 300)));
    d.on_change(secs(t0, 310));
    assert!(!d.poll(secs(t0, 400)));
    assert!(d.poll(secs(t0, 610)));
}

#[test]
fn overflow_counts_as_a_change_and_flags_a_rescan() {
    let t0 = Instant::now();
    let mut d = Debouncer::new(WAIT);
    d.on_overflow(t0);
    assert!(!d.poll(secs(t0, 10)));
    assert!(d.poll(secs(t0, 300)));
    assert!(d.take_rescan_needed());
    assert!(!d.take_rescan_needed());
}

#[test]
fn clock_jitter_never_moves_the_deadline_back() {
    let t0 = Instant::now();
    let mut d = Debouncer::new(WAIT);
    d.on_change(secs(t0, 100));
    d.on_change(secs(t0, 50));
    assert_eq!(d.deadline(), Some(secs(t0, 400)));
}

// ------------------------------------------------------- event filtering

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join(".git")).unwrap();
    fs::write(d.path().join(".gitignore"), "*.log\ntarget/\n*.dat\n").unwrap();
    d
}

fn scan_options() -> ScanOptions {
    ScanOptions {
        global_excludes: GlobalExcludes::Disabled,
        presets: PresetToggles::all(false),
        ..ScanOptions::default()
    }
}

fn shared(root: &Path) -> Shared {
    Shared {
        matcher: TargetMatcher::new(root, &scan_options()).unwrap(),
        debouncer: Debouncer::new(WAIT),
        dead: false,
        last_rediscovery: None,
    }
}

fn ev(kind: EventKind, path: &Path) -> notify::Result<Event> {
    Ok(Event::new(kind).add_path(path.to_path_buf()))
}

fn create(path: &Path) -> notify::Result<Event> {
    ev(EventKind::Create(CreateKind::File), path)
}

#[test]
fn only_ignored_files_count() {
    let d = repo();
    let r = d.path();
    let t0 = Instant::now();
    let mut s = shared(r);
    // Tracked file, .git internals, a temp file of ours, the reserved folder.
    for p in [
        r.join("src/main.rs"),
        r.join(".git/index.lock"),
        r.join(".git/objects/aa/bb.log"),
        r.join(".build.log.0123456789abcdef.gbtmp"),
        r.join(".gitignored-backup/x.log"),
    ] {
        process_event(&mut s, create(&p), t0);
    }
    process_event(
        &mut s,
        ev(EventKind::Access(AccessKind::Any), &r.join("a.log")),
        t0,
    );
    assert!(!s.debouncer.is_pending());
    // An ignored file does.
    process_event(&mut s, create(&r.join("build.log")), t0);
    assert!(s.debouncer.is_pending());
    assert!(s.debouncer.poll(t0 + WAIT));
}

#[test]
fn deleted_ignored_directory_counts() {
    let d = repo();
    let r = d.path();
    let mut s = shared(r);
    // `target` no longer exists: kind unknown, the `target/` rule still matches.
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Folder), &r.join("target")),
        Instant::now(),
    );
    assert!(s.debouncer.is_pending());
}

#[test]
fn gitignore_change_reloads_rules_and_counts() {
    let d = repo();
    let r = d.path();
    let t0 = Instant::now();
    let mut s = shared(r);
    process_event(&mut s, create(&r.join("data.bin")), t0);
    assert!(!s.debouncer.is_pending());
    fs::write(r.join(".gitignore"), "*.log\ntarget/\n*.bin\n").unwrap();
    process_event(
        &mut s,
        ev(EventKind::Modify(ModifyKind::Any), &r.join(".gitignore")),
        t0,
    );
    assert!(s.debouncer.is_pending());
    assert!(s.debouncer.poll(t0 + WAIT));
    // The new rule is in effect.
    process_event(&mut s, create(&r.join("data.bin")), t0 + WAIT);
    assert!(s.debouncer.is_pending());
}

#[test]
fn rescan_notice_and_errors_count_as_changes() {
    let d = repo();
    let t0 = Instant::now();
    let mut s = shared(d.path());
    let rescan = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
    process_event(&mut s, Ok(rescan), t0);
    assert!(s.debouncer.is_pending());
    assert!(s.debouncer.poll(t0 + WAIT));
    assert!(s.debouncer.take_rescan_needed());

    process_event(
        &mut s,
        Err(notify::Error::generic("backend failed")),
        t0 + WAIT,
    );
    assert!(s.debouncer.is_pending());
    assert!(s.debouncer.take_rescan_needed());
}

// ------------------------------------------------------------- manager

fn setting(root: &Path) -> BackupSetting {
    let mut s = BackupSetting::new(root, root.join("dest-not-used"));
    s.first_run_done = true;
    s.watch = true;
    s.global_excludes_off();
    s
}

trait NoGlobal {
    fn global_excludes_off(&mut self);
}
impl NoGlobal for BackupSetting {
    fn global_excludes_off(&mut self) {
        // Keep the test independent of the developer's global gitignore.
        self.exclude_global_ignored = true;
    }
}

#[test]
fn sync_starts_stops_and_restarts() {
    let d = repo();
    let mut m = WatchManager::new();
    let mut s = setting(d.path());
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.is_watching(s.id));

    // Same config: kept (pending state survives).
    m.retrigger(s.id, Instant::now());
    assert!(m.next_deadline().is_some());
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.next_deadline().is_some());

    // Changed delay: restarted (pending state dropped).
    s.watch_delay_minutes = 10;
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.next_deadline().is_none());

    // Off, or not active: stopped.
    s.watch = false;
    m.sync(std::slice::from_ref(&s));
    assert!(!m.is_watching(s.id));
    s.watch = true;
    s.first_run_done = false;
    m.sync(std::slice::from_ref(&s));
    assert!(!m.is_watching(s.id));
}

#[test]
fn sync_reports_unwatchable_settings() {
    let d = tempfile::tempdir().unwrap();
    let mut m = WatchManager::new();
    // A folder without repositories can be watched (one may appear).
    let s = setting(d.path());
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.is_watching(s.id));
    let missing = setting(&d.path().join("gone"));
    let failed = m.sync(std::slice::from_ref(&missing));
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, missing.id);
    assert!(!m.is_watching(missing.id));
}

/// Real OS notifications. Windows (ReadDirectoryChangesW) is reliable here;
/// FSEvents on macOS delivers with a latency of a fraction of a second, so
/// the timeout is generous. If this ever proves flaky on a CI runner, mark it
/// `#[ignore]`; the filtering and debounce logic is covered above without
/// the OS.
#[test]
fn os_smoke_test_sees_a_new_ignored_file() {
    let d = repo();
    let r = d.path();
    let s = setting(r);
    let mut m = WatchManager::new();
    m.start_with_wait(&s, Duration::from_millis(300)).unwrap();

    // A tracked file first: must not trigger.
    fs::write(r.join("main.rs"), "fn main() {}").unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert!(m.poll(Instant::now()).is_empty());

    // (Not `*.log` / `target/`: the default presets exclude those.)
    fs::write(r.join("scratch.dat"), "x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    while Instant::now() < deadline && seen.is_empty() {
        std::thread::sleep(Duration::from_millis(100));
        seen = m.poll(Instant::now());
    }
    assert_eq!(seen.len(), 1, "no event within the timeout");
    assert_eq!(seen[0].setting_id, s.id);
    // One burst, one due.
    std::thread::sleep(Duration::from_millis(500));
    assert!(m.poll(Instant::now()).is_empty());
}

// ------------------------------------------------- review regressions

fn is_pending(s: &Shared) -> bool {
    s.debouncer.is_pending()
}

#[test]
fn renamed_moved_or_deleted_folders_with_ignored_files_count() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    fs::create_dir(r.join(".git")).unwrap();
    fs::write(r.join(".gitignore"), ".env\n").unwrap();
    fs::create_dir_all(r.join("config-old")).unwrap();
    fs::write(r.join("config-old/.env"), "X=1").unwrap();
    let t0 = Instant::now();
    let rename = |mode| EventKind::Modify(ModifyKind::Name(mode));
    let to = rename(notify::event::RenameMode::To);
    let from = rename(notify::event::RenameMode::From);

    // The new name exists as a folder (it holds `.env`).
    let mut s = shared(r);
    process_event(&mut s, ev(to, &r.join("config-old")), t0);
    assert!(is_pending(&s));
    // The old name is gone and has no extension: it may have been a folder.
    let mut s = shared(r);
    process_event(&mut s, ev(from, &r.join("config")), t0);
    assert!(is_pending(&s));
    // A renamed or deleted tracked *file* (an editor's save-by-rename) does not.
    let mut s = shared(r);
    process_event(&mut s, ev(from, &r.join("main.rs")), t0);
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Any), &r.join("src/lib.rs")),
        t0,
    );
    assert!(!is_pending(&s));
    // A removed folder, and a removed path of unknown kind without extension.
    let mut s = shared(r);
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Folder), &r.join("old.d")),
        t0,
    );
    assert!(is_pending(&s));
    let mut s = shared(r);
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Any), &r.join("config")),
        t0,
    );
    assert!(is_pending(&s));
    // A new folder.
    let mut s = shared(r);
    fs::create_dir(r.join("fresh")).unwrap();
    process_event(
        &mut s,
        ev(EventKind::Create(CreateKind::Folder), &r.join("fresh")),
        t0,
    );
    assert!(is_pending(&s));
    // Not inside `.git/` or the reserved folder.
    let mut s = shared(r);
    fs::create_dir_all(r.join(".git/refs/heads")).unwrap();
    process_event(
        &mut s,
        ev(
            EventKind::Create(CreateKind::Folder),
            &r.join(".git/refs/heads"),
        ),
        t0,
    );
    process_event(
        &mut s,
        ev(
            EventKind::Remove(RemoveKind::Folder),
            &r.join(".gitignored-backup"),
        ),
        t0,
    );
    assert!(!is_pending(&s));
}

#[test]
fn a_moved_in_folder_can_bring_a_gitignore() {
    let d = repo();
    let r = d.path();
    let t0 = Instant::now();
    let mut s = shared(r);
    fs::create_dir(r.join("lib")).unwrap();
    // The matcher has looked at `lib` (no .gitignore there yet).
    process_event(&mut s, create(&r.join("lib/a.x")), t0);
    assert!(!is_pending(&s));
    fs::write(r.join("lib/.gitignore"), "*.x\n").unwrap();
    process_event(
        &mut s,
        ev(
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::To)),
            &r.join("lib"),
        ),
        t0,
    );
    assert!(is_pending(&s));
    assert!(s.debouncer.poll(t0 + WAIT));
    process_event(&mut s, create(&r.join("lib/a.x")), t0 + WAIT);
    assert!(is_pending(&s));
}

#[test]
fn errors_and_a_vanished_root_kill_the_watch() {
    let d = repo();
    let r = d.path();
    let t0 = Instant::now();
    let mut s = shared(r);
    process_event(&mut s, Err(notify::Error::generic("lost")), t0);
    assert!(s.dead && is_pending(&s));

    for kind in [
        EventKind::Remove(RemoveKind::Folder),
        EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::From)),
    ] {
        let mut s = shared(r);
        process_event(&mut s, ev(kind, r), t0);
        assert!(s.dead && is_pending(&s), "{kind:?}");
    }
    // A change of the root's own metadata is not death.
    let mut s = shared(r);
    process_event(&mut s, ev(EventKind::Modify(ModifyKind::Any), r), t0);
    assert!(!s.dead);
}

#[test]
fn sync_restarts_a_dead_watch_and_poll_reports_it() {
    let d = repo();
    let mut m = WatchManager::new();
    let s = setting(d.path());
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.dead().is_empty());
    {
        let w = m.watches.get(&s.id).unwrap();
        process_event(
            &mut lock(&w.shared),
            Err(notify::Error::generic("lost")),
            Instant::now(),
        );
    }
    assert_eq!(m.dead(), vec![s.id]);
    // Reported when due, with the flag.
    let due = m.poll(Instant::now() + Duration::from_secs(10_000));
    assert_eq!(due.len(), 1);
    assert!(due[0].dead && due[0].rescan_needed);
    // sync restarts it and keeps one pending change.
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    assert!(m.dead().is_empty());
    assert!(m.next_deadline().is_some());
    // A dead watch whose restart fails stays registered for the next try.
    {
        let w = m.watches.get(&s.id).unwrap();
        lock(&w.shared).dead = true;
    }
    let mut gone = s.clone();
    gone.target_folder = d.path().join("gone");
    assert_eq!(m.sync(std::slice::from_ref(&gone)).len(), 1);
    assert!(m.is_watching(s.id));
}

#[test]
fn info_exclude_is_polled_for_linked_worktrees() {
    let d = repo();
    let r = d.path();
    let mut s = shared(r);
    assert!(!s.matcher.reload_if_info_exclude_changed());
    fs::create_dir_all(r.join(".git/info")).unwrap();
    fs::write(r.join(".git/info/exclude"), "secret.txt\n").unwrap();
    assert!(s.matcher.reload_if_info_exclude_changed());
    assert!(!s.matcher.reload_if_info_exclude_changed());
    assert_eq!(
        s.matcher.classify(&r.join("secret.txt"), Some(false)),
        PathClass::Relevant
    );
}

#[test]
fn should_retrigger_only_for_runs_that_did_not_happen() {
    use crate::logger::LogStatus;
    use crate::runner::{AttentionFlags, OutcomeReason, SettingUpdate};
    let st = setting(Path::new("/t"));
    let outcome = |reason: Option<OutcomeReason>| RunOutcome {
        setting_id: st.id,
        setting_name: st.name.clone(),
        run_id: String::new(),
        trigger: crate::planner::Trigger::Watch,
        status: LogStatus::Skipped,
        reason,
        detail: None,
        started_at: time::OffsetDateTime::UNIX_EPOCH,
        ended_at: time::OffsetDateTime::UNIX_EPOCH,
        plan: None,
        report: None,
        attention: AttentionFlags::default(),
        setting_update: SettingUpdate::for_setting(&st),
        local_log: None,
        dest_log: None,
        log_errors: Vec::new(),
    };
    for r in [
        OutcomeReason::DestinationUnreachable,
        OutcomeReason::LockBusy,
        OutcomeReason::PreviousRunActive,
        OutcomeReason::Paused,
    ] {
        assert!(should_retrigger(&outcome(Some(r))));
    }
    for r in [
        None,
        Some(OutcomeReason::TooManyDeletions),
        Some(OutcomeReason::Disabled),
        Some(OutcomeReason::CopierFatal),
    ] {
        assert!(!should_retrigger(&outcome(r)));
    }
}

#[cfg(windows)]
#[test]
fn windows_short_names_in_events_are_resolved() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let d = repo();
    let r = d.path();
    let long_dir = r.join("a_rather_long_directory_name");
    fs::create_dir(&long_dir).unwrap();
    fs::write(long_dir.join("some_long_file_name.dat"), "x").unwrap();
    let wide: Vec<u16> = long_dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), 1024) } as usize;
    if n == 0 || n >= 1024 {
        return; // 8.3 names are disabled on this volume
    }
    let short = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
    if !short.to_string_lossy().contains('~') {
        return;
    }
    assert_eq!(
        long_path(&short.join("some_long_file_name.dat")).file_name(),
        Some(std::ffi::OsStr::new("some_long_file_name.dat"))
    );
    // The same through an event, with the root also given in short form.
    let mut s = shared(r);
    process_event(
        &mut s,
        create(&short.join("some_long_file_name.dat")),
        Instant::now(),
    );
    assert!(is_pending(&s));
    // A deleted file below a short-named folder resolves its existing part.
    let resolved = long_path(&short.join("gone.dat"));
    assert!(resolved.ends_with("a_rather_long_directory_name\\gone.dat"));
}

// ------------------------------------------------- several repositories

fn fake_repo(dir: &Path, gitignore: &str) {
    let g = dir.join(".git");
    fs::create_dir_all(g.join("objects")).unwrap();
    fs::create_dir_all(g.join("refs")).unwrap();
    fs::write(g.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.join(".gitignore"), gitignore).unwrap();
}

#[test]
fn events_are_routed_to_the_repository_holding_the_path() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("web"), "*.env\n");
    fake_repo(&t.join("tools/cli"), "*.log\n");
    // Nested inside `web`, with its own rules.
    fake_repo(&t.join("web/vendor/lib"), "*.bin\n");
    let t0 = Instant::now();
    let mut s = shared(t);
    assert_eq!(s.matcher.repo_count(), 3);
    let c = |s: &mut Shared, p: &str| s.matcher.classify(&t.join(p), Some(false));
    assert_eq!(c(&mut s, "web/a.env"), PathClass::Relevant);
    assert_eq!(c(&mut s, "web/a.log"), PathClass::Irrelevant);
    assert_eq!(c(&mut s, "tools/cli/a.log"), PathClass::Relevant);
    assert_eq!(c(&mut s, "tools/cli/a.env"), PathClass::Irrelevant);
    // The nested repository's rules, not the outer one's.
    assert_eq!(c(&mut s, "web/vendor/lib/x.bin"), PathClass::Relevant);
    assert_eq!(c(&mut s, "web/vendor/lib/x.env"), PathClass::Irrelevant);
    assert_eq!(
        c(&mut s, "web/vendor/lib/.gitignore"),
        PathClass::IgnoreRules
    );
    assert_eq!(
        c(&mut s, "tools/cli/.git/info/exclude"),
        PathClass::InfoExclude
    );
    // Outside every repository: never backed up.
    assert_eq!(c(&mut s, "notes.env"), PathClass::Irrelevant);
    assert_eq!(c(&mut s, "tools/x.log"), PathClass::Irrelevant);
    process_event(&mut s, create(&t.join("tools/x.log")), t0);
    process_event(&mut s, create(&t.join("web/x.log")), t0);
    assert!(!s.debouncer.is_pending());
    process_event(&mut s, create(&t.join("tools/cli/x.log")), t0);
    assert!(s.debouncer.is_pending());
}

fn rename_to(path: &Path) -> notify::Result<Event> {
    ev(
        EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::To)),
        path,
    )
}

#[test]
fn a_new_or_removed_repository_requests_rediscovery_without_a_change() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("a"), "*.env\n");
    let t0 = Instant::now();
    let mut s = shared(t);
    assert_eq!(s.matcher.repo_count(), 1);
    // `git init` in a new folder: only a rediscovery request.
    fake_repo(&t.join("b"), "*.env\n");
    process_event(
        &mut s,
        ev(EventKind::Create(CreateKind::Folder), &t.join("b/.git")),
        t0,
    );
    assert!(s.matcher.needs_rediscovery());
    assert!(!s.debouncer.is_pending());
    // Before the rediscovery `b` is outside every repository.
    assert_eq!(
        s.matcher.classify(&t.join("b/x.env"), Some(false)),
        PathClass::Irrelevant
    );
    assert!(s.matcher.rediscover().unwrap(), "the set changed");
    assert_eq!(s.matcher.repo_count(), 2);
    assert!(!s.matcher.needs_rediscovery());
    assert_eq!(
        s.matcher.classify(&t.join("b/x.env"), Some(false)),
        PathClass::Relevant
    );
    // Rediscovering an unchanged set is not a change.
    s.matcher.request_rediscovery();
    assert!(!s.matcher.rediscover().unwrap());

    // Routine changes inside a known `.git` do not count, nor request.
    let mut s = shared(t);
    process_event(
        &mut s,
        ev(EventKind::Modify(ModifyKind::Any), &t.join("a/.git")),
        t0,
    );
    process_event(&mut s, create(&t.join("a/.git/index.lock")), t0);
    process_event(&mut s, create(&t.join("a/.git/HEAD")), t0);
    assert!(!s.debouncer.is_pending());
    assert!(!s.matcher.needs_rediscovery());
    // A HEAD written in a folder that is not (yet) a valid repository.
    fs::create_dir_all(t.join("half/.git")).unwrap();
    fs::write(t.join("half/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    process_event(&mut s, create(&t.join("half/.git/HEAD")), t0);
    assert!(!s.matcher.needs_rediscovery());
    // ... and once it is valid.
    fs::create_dir_all(t.join("half/.git/objects")).unwrap();
    fs::create_dir_all(t.join("half/.git/refs")).unwrap();
    process_event(&mut s, create(&t.join("half/.git/HEAD")), t0);
    assert!(s.matcher.needs_rediscovery());

    // A removed repository.
    let mut s = shared(t);
    fs::remove_dir_all(t.join("a/.git")).unwrap();
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Folder), &t.join("a/.git")),
        t0,
    );
    assert!(s.matcher.needs_rediscovery());
    assert!(s.matcher.rediscover().unwrap());
    assert_eq!(s.matcher.repo_paths(), ["b", "half"]);
}

#[test]
fn git_folders_in_excluded_or_ignored_folders_are_not_markers() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("web"), "*.env\nvendor/\n");
    let t0 = Instant::now();
    let mut o = scan_options();
    o.presets = PresetToggles::all(true);
    let mut s = Shared {
        matcher: TargetMatcher::new(t, &o).unwrap(),
        debouncer: Debouncer::new(WAIT),
        dead: false,
        last_rediscovery: None,
    };
    for p in [
        "node_modules/pkg/.git",
        "web/node_modules/pkg/.git",
        "web/vendor/clone/.git",
        ".gitignored-backup/x/.git",
    ] {
        fake_repo(join_rel(t, p).parent().unwrap(), "");
        process_event(
            &mut s,
            ev(EventKind::Create(CreateKind::Folder), &join_rel(t, p)),
            t0,
        );
        assert!(!s.matcher.needs_rediscovery(), "{p}");
    }
    assert!(!s.debouncer.is_pending());
    // A tracked folder of `web` is a real candidate.
    fake_repo(&t.join("web/packages/api"), "");
    process_event(
        &mut s,
        ev(
            EventKind::Create(CreateKind::Folder),
            &t.join("web/packages/api/.git"),
        ),
        t0,
    );
    assert!(s.matcher.needs_rediscovery());
}

fn join_rel(root: &Path, rel: &str) -> std::path::PathBuf {
    let mut p = root.to_path_buf();
    p.extend(rel.split('/'));
    p
}

/// A repository built elsewhere and moved in by one rename (no `.git`
/// event): a multi-repository target and a legacy (repository) target.
#[test]
fn a_repository_moved_into_a_repository_is_found() {
    for legacy in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("dev");
        let outer = if legacy { t.clone() } else { t.join("web") };
        fake_repo(&outer, "*.env\n");
        fs::create_dir_all(outer.join("packages")).unwrap();
        let t0 = Instant::now();
        let mut s = shared(&t);
        let before = s.matcher.repo_count();
        let elsewhere = d.path().join("elsewhere/api");
        fake_repo(&elsewhere, "*.local\n");
        let to = outer.join("packages/api");
        fs::rename(&elsewhere, &to).unwrap();
        process_event(&mut s, rename_to(&to), t0);
        assert!(s.matcher.needs_rediscovery(), "legacy={legacy}");
        assert!(s.matcher.rediscover().unwrap());
        assert_eq!(s.matcher.repo_count(), before + 1);
        fs::write(to.join("x.local"), "L").unwrap();
        assert_eq!(
            s.matcher.classify(&to.join("x.local"), Some(false)),
            PathClass::Relevant,
            "legacy={legacy}"
        );
        // A folder that brings a repository further down.
        let bundle = d.path().join("elsewhere/bundle");
        fake_repo(&bundle.join("inner/lib"), "*.local\n");
        let to = outer.join("packages/bundle");
        fs::rename(&bundle, &to).unwrap();
        let mut s = shared(&t);
        s.matcher.request_rediscovery();
        s.matcher.rediscover().unwrap();
        // (already found by the fresh discovery; now a new move)
        let again = d.path().join("elsewhere/b2");
        fake_repo(&again.join("x/lib"), "*.local\n");
        let to2 = outer.join("packages/b2");
        fs::rename(&again, &to2).unwrap();
        process_event(&mut s, rename_to(&to2), t0);
        assert!(s.matcher.needs_rediscovery(), "legacy={legacy}");
        let _ = to;
    }
}

#[test]
fn removals_request_rediscovery_only_when_a_listed_repository_is_gone() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("r"), "*.env\n");
    fs::create_dir_all(t.join("group/sub")).unwrap();
    let t0 = Instant::now();
    let mut s = shared(t);
    // A removed path of unknown kind, and a removed folder that held no
    // repository: the list is still right.
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Any), &t.join("README")),
        t0,
    );
    fs::remove_dir_all(t.join("group")).unwrap();
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Any), &t.join("group")),
        t0,
    );
    assert!(!s.matcher.needs_rediscovery());
    // A removed folder that held a listed repository.
    fs::remove_dir_all(t.join("r")).unwrap();
    process_event(
        &mut s,
        ev(EventKind::Remove(RemoveKind::Any), &t.join("r")),
        t0,
    );
    assert!(s.matcher.needs_rediscovery());
    assert!(!s.debouncer.is_pending());
}

#[test]
fn rediscovery_runs_outside_the_locks_rate_limited() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    let mut m = WatchManager::new();
    let s = setting(t);
    // No OS watcher: only the events below arrive (CI runners delivered
    // the real `q/...` creation events late, after the rediscovery).
    m.start_unwatched(&s, WAIT).unwrap();
    let t0 = Instant::now();
    let mark = |m: &WatchManager, p: &Path| {
        let w = m.watches.get(&s.id).unwrap();
        process_event(
            &mut lock(&w.shared),
            ev(EventKind::Create(CreateKind::Folder), p),
            t0,
        );
    };
    fake_repo(&t.join("r"), "*.env\n");
    mark(&m, &t.join("r/.git"));
    // Polling alone never rediscovers.
    assert!(m.poll(t0).is_empty());
    assert!(m.next_deadline().is_some());
    let jobs = m.rediscovery_jobs(t0);
    assert_eq!(jobs.len(), 1);
    for j in jobs {
        j.run(t0);
    }
    {
        let w = m.watches.get(&s.id).unwrap();
        let sh = lock(&w.shared);
        assert_eq!(sh.matcher.repo_count(), 1);
        assert!(sh.debouncer.is_pending(), "the set changed");
    }
    // A second request within 30 s waits (coalesced), then runs.
    fake_repo(&t.join("q"), "*.env\n");
    mark(&m, &t.join("q/.git"));
    mark(&m, &t.join("q/.git"));
    assert!(m.rediscovery_jobs(t0 + Duration::from_secs(10)).is_empty());
    let jobs = m.rediscovery_jobs(t0 + REDISCOVERY_INTERVAL);
    assert_eq!(jobs.len(), 1);
    // The jobs own what they need: they run on another thread while the
    // manager is not touched (outside its lock and the watch's lock).
    std::thread::spawn(move || {
        for j in jobs {
            j.run(t0 + REDISCOVERY_INTERVAL);
        }
    })
    .join()
    .unwrap();
    {
        let w = m.watches.get(&s.id).unwrap();
        assert_eq!(lock(&w.shared).matcher.repo_count(), 2);
    }
    // Late copies of the same events change nothing: no new request.
    mark(&m, &t.join("q/.git"));
    mark(&m, &t.join("q/.git/HEAD"));
    mark(&m, &t.join("q"));
    assert!(m.rediscovery_jobs(t0 + REDISCOVERY_INTERVAL * 3).is_empty());
}

/// Events a rediscovery already accounts for (late, repeated, or coalesced
/// by the OS) never ask again, so a busy repository cannot cause a
/// rediscovery every 30 seconds.
#[test]
fn events_already_accounted_for_do_not_request_rediscovery() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    fake_repo(&t.join("group/a"), "*.env\n");
    fake_repo(&t.join("b"), "*.env\n");
    let t0 = Instant::now();
    let mut s = shared(t);
    assert_eq!(s.matcher.repo_count(), 2);
    let renamed = EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any));
    for (kind, p) in [
        (EventKind::Create(CreateKind::Folder), "group"),
        (EventKind::Create(CreateKind::Folder), "group/a"),
        (EventKind::Create(CreateKind::Folder), "group/a/.git"),
        (EventKind::Create(CreateKind::File), "group/a/.git/HEAD"),
        (renamed, "b"),
        (renamed, "b/.git"),
        (EventKind::Create(CreateKind::Folder), "b/src"),
    ] {
        process_event(&mut s, ev(kind, &join_rel(t, p)), t0);
        assert!(!s.matcher.needs_rediscovery(), "{p}");
    }
}

#[test]
fn a_target_without_repositories_starts_no_watch_runs() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path();
    let mut m = WatchManager::new();
    let s = setting(t);
    assert!(m.sync(std::slice::from_ref(&s)).is_empty());
    m.retrigger(s.id, Instant::now());
    assert!(
        m.poll(Instant::now() + Duration::from_secs(100_000))
            .is_empty()
    );
}
