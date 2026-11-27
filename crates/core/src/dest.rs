//! Destination identity and lock under `.gitignored-backup/`.
//!
//! Layout: `<dest_root>/<project_name>/.gitignored-backup/{backup.json,lock,...}`.
//! See docs/spec.md 3, 11.3, 11.5 and 11.8.
//!
//! # Lock protocol
//!
//! The lock is the file `<meta>/lock` holding a [`LockInfo`]. Destinations are often
//! cloud-sync folders or SMB shares, so only plain file operations are used:
//!
//! - **Acquire**: `create_new` the lock file, then read it back once and check that the
//!   `lock_id` is ours.
//! - **Stale lock** (see [`acquire_lock`] for the rules): it is replaced only while
//!   holding the take-over mutex `<meta>/lock.takeover` (itself created with
//!   `create_new`). Under the mutex the lock is re-read and must be byte-for-byte the
//!   one judged stale; it is then renamed to a unique `lock.stale.<uuid>`, re-read, and
//!   deleted only if it is still the content judged stale. Otherwise it is put back with
//!   `hard_link` (which never overwrites) and the caller retries.
//! - **Heartbeat** and **release** also hold the take-over mutex while they check the
//!   `lock_id` and rewrite / delete the file, so they never overwrite or delete another
//!   holder's lock.
//!
//! Residual races (documented, not prevented): the take-over mutex itself is broken
//! after [`LOCK_TAKEOVER_STALE_SECS`] (or immediately when its creator on this PC has
//! exited); if a process stalls for that long inside the few file operations of the
//! critical section, two parties can be inside it at once. When restoring a lock that
//! was moved aside by mistake fails because a new lock appeared in the meantime, the
//! displaced holder notices at its next heartbeat (`LockError::Lost`). Both need a
//! stall or a crash inside a window of a few file operations.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration as StdDuration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Name of the management folder inside a project folder.
pub const META_DIR_NAME: &str = ".gitignored-backup";
/// Identity file name inside the meta dir.
pub const IDENTITY_FILE_NAME: &str = "backup.json";
/// Manifest file name inside the meta dir.
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
/// Lock file name inside the meta dir.
pub const LOCK_FILE_NAME: &str = "lock";
/// Take-over mutex file name inside the meta dir (held only for a few file operations).
pub const LOCK_TAKEOVER_FILE_NAME: &str = "lock.takeover";
/// Suffix of temporary files (`.<name>.<uuid>.gbtmp`, spec 11.5).
pub const TEMP_SUFFIX: &str = ".gbtmp";
/// Current format version of backup.json, lock and manifest.json (each file carries it
/// in its `format` field).
pub const FORMAT_VERSION: u32 = 1;
/// A lock from another PC whose heartbeat is at least this old (or this far in the
/// future) is stale (seconds).
pub const LOCK_STALE_SECS: i64 = 10 * 60;
/// The take-over mutex is stale after this many seconds (seconds).
pub const LOCK_TAKEOVER_STALE_SECS: i64 = 30;
/// How long to wait for the take-over mutex.
const LOCK_TAKEOVER_WAIT: StdDuration = StdDuration::from_secs(3);
/// How long `atomic_write` keeps retrying a rename that fails with a sharing /
/// permission error on Windows (sync clients and antivirus open new files at once).
pub const RENAME_RETRY_BUDGET: StdDuration = StdDuration::from_secs(2);
/// Attempts of the create / judge / replace loop in `acquire_lock`.
const LOCK_ATTEMPTS: u32 = 8;

// ---------------------------------------------------------------- names and paths

/// Validate a project folder name (the folder created directly under `dest_root`).
///
/// It must be exactly one normal path component that is valid on Windows and macOS:
/// not empty, `.` or `..`; none of `/ \ : * ? " < > |` or control characters; no
/// trailing dot or space (Windows strips them, so `p.` would alias `p`); not a Windows
/// reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`, also
/// with an extension such as `nul.txt`); not the management folder name (compared
/// case-insensitively); at most 255 characters.
pub fn validate_project_name(name: &str) -> Result<(), DestError> {
    let bad = |reason| {
        Err(DestError::InvalidProjectName {
            name: name.to_string(),
            reason,
        })
    };
    if name.is_empty() {
        return bad("empty");
    }
    if name == "." || name == ".." {
        return bad("dot name");
    }
    if name.chars().count() > 255 {
        return bad("longer than 255 characters");
    }
    if name.chars().any(|c| {
        matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
    }) {
        return bad("contains a character not allowed in folder names");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return bad("ends with a dot or a space");
    }
    if is_windows_reserved_name(name) {
        return bad("reserved device name on Windows");
    }
    if is_meta_dir_name(name) {
        return bad("reserved for the management folder");
    }
    let mut comps = Path::new(name).components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return bad("not a single folder name");
    }
    Ok(())
}

/// `CON`, `nul.txt`, `COM1`, `lpt9.tar.gz`, `COM¹` ... (case-insensitive; Windows ignores
/// everything from the first dot and trailing spaces before it).
pub fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    let up = stem.to_uppercase();
    if matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    (up.starts_with("COM") || up.starts_with("LPT"))
        && matches!(
            &up[3..],
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
}

/// True if `segment` names the management folder on a case-insensitive destination
/// (also with trailing dots / spaces, which Windows strips).
pub fn is_meta_dir_name(segment: &str) -> bool {
    segment
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(META_DIR_NAME)
}

/// True for temporary file names written by this app (`.<name>.<uuid>.gbtmp`).
pub fn is_temp_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(TEMP_SUFFIX)
}

/// `<dest_root>/<project_name>`; the name is validated first.
pub fn project_dir(dest_root: &Path, project_name: &str) -> Result<PathBuf, DestError> {
    validate_project_name(project_name)?;
    Ok(dest_root.join(project_name))
}

/// `<dest_root>/<project_name>/.gitignored-backup`; the name is validated first.
pub fn meta_dir(dest_root: &Path, project_name: &str) -> Result<PathBuf, DestError> {
    Ok(project_dir(dest_root, project_name)?.join(META_DIR_NAME))
}

/// On Windows, the `\\?\` (verbatim) form of `path` made absolute, so that paths longer
/// than 260 characters work (spec 11.8). `\\server\share\x` becomes
/// `\\?\UNC\server\share\x`; already verbatim or device paths are returned unchanged.
/// On other platforms `path` is returned unchanged.
pub fn verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::path::Prefix;

        let Ok(abs) = std::path::absolute(path) else {
            return path.to_path_buf();
        };
        let Some(Component::Prefix(prefix)) = abs.components().next() else {
            return abs;
        };
        match prefix.kind() {
            Prefix::Disk(_) => {
                let mut s = OsString::from(r"\\?\");
                s.push(abs.as_os_str());
                s.into()
            }
            Prefix::UNC(..) => {
                let rest: Vec<u16> = abs.as_os_str().encode_wide().skip(2).collect();
                let mut s = OsString::from(r"\\?\UNC\");
                s.push(OsString::from_wide(&rest));
                s.into()
            }
            _ => abs,
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

// ---------------------------------------------------------------- clock

/// Injectable wall-clock time source.
pub trait Clock {
    fn now(&self) -> OffsetDateTime;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

// ---------------------------------------------------------------- atomic write

/// A sharing violation / access denied that sync clients and antivirus cause briefly
/// on Windows right after a file is created (os errors 5, 32, 33).
fn is_transient_sharing_error(e: &io::Error) -> bool {
    cfg!(windows)
        && (e.kind() == io::ErrorKind::PermissionDenied
            || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
}

/// Run `op`, retrying with backoff while it fails with a transient sharing error and
/// `budget` is not used up.
pub(crate) fn retry_sharing<T>(
    budget: StdDuration,
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let start = Instant::now();
    let mut delay = StdDuration::from_millis(10);
    loop {
        match op() {
            Err(e) if is_transient_sharing_error(&e) && start.elapsed() < budget => {
                let left = budget.saturating_sub(start.elapsed());
                std::thread::sleep(delay.min(left));
                delay = (delay * 2).min(StdDuration::from_millis(200));
            }
            r => return r,
        }
    }
}

/// Remove a file, retrying briefly on sharing errors. A missing file is fine.
fn remove_with_retry(path: &Path) -> io::Result<()> {
    match retry_sharing(StdDuration::from_millis(500), || fs::remove_file(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// `<dir>/.<name>.<uuid>.gbtmp` next to `path`.
fn temp_path_for(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy();
    Ok(path.with_file_name(format!(".{name}.{}{TEMP_SUFFIX}", Uuid::new_v4().simple())))
}

pub(crate) fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(d) = fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Create `path` with `create_new` and write `bytes` in place (fsync). Fails with
/// `AlreadyExists` if it exists; removes the partial file on a write error.
fn write_new_in_place(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let res = f.write_all(bytes).and_then(|_| f.sync_all());
    if res.is_err() {
        drop(f);
        let _ = fs::remove_file(path);
    }
    res
}

/// Write `bytes` to `path` atomically: temp file `.<name>.<uuid>.gbtmp` in the same
/// directory, fsync, rename. An existing target is replaced. On Windows the rename is
/// retried for up to [`RENAME_RETRY_BUDGET`] on sharing / permission errors. No temp
/// file is left behind on failure (best effort; see [`cleanup_temp_files`]).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with_budget(path, bytes, RENAME_RETRY_BUDGET)
}

fn atomic_write_with_budget(path: &Path, bytes: &[u8], budget: StdDuration) -> io::Result<()> {
    let tmp = temp_path_for(path)?;
    let result = write_new_in_place(&tmp, bytes)
        .and_then(|()| retry_sharing(budget, || fs::rename(&tmp, path)));
    match &result {
        Err(_) => {
            let _ = remove_with_retry(&tmp);
        }
        Ok(()) => sync_parent_dir(path),
    }
    result
}

/// Remove leftovers from interrupted writes at the top level of `meta_dir`: temp files
/// (`.*.gbtmp`) and files moved aside by an interrupted lock take-over
/// (`lock.stale.*`, `lock.takeover.stale.*`). Returns how many were removed; a missing
/// `meta_dir` gives 0.
///
/// Calling it is the caller's responsibility (spec 11.5: at start-up and before each
/// run), and it must be called while holding the lock: without the lock it could remove
/// another process's in-flight temp file.
pub fn cleanup_temp_files(meta_dir: &Path) -> io::Result<usize> {
    let iter = match fs::read_dir(meta_dir) {
        Ok(it) => it,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for entry in iter {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let leftover = is_temp_name(&name)
            || name.starts_with(&format!("{LOCK_FILE_NAME}.stale."))
            || name.starts_with(&format!("{LOCK_TAKEOVER_FILE_NAME}.stale."));
        if leftover && entry.file_type()?.is_file() {
            remove_with_retry(&entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

// ---------------------------------------------------------------- identity

#[derive(Debug, thiserror::Error)]
pub enum DestError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported format version {0}")]
    UnsupportedFormat(u32),
    #[error("destination root does not exist: {0}")]
    DestRootMissing(PathBuf),
    #[error("backup.json already exists")]
    IdentityExists,
    #[error("backup.json not found")]
    IdentityNotFound,
    #[error("invalid project name {name:?}: {reason}")]
    InvalidProjectName { name: String, reason: &'static str },
    #[error("backup_id mismatch: expected {expected}, found {found}")]
    BackupIdMismatch { expected: Uuid, found: Uuid },
    #[error("the lock for this destination is not held")]
    LockNotHeld,
    /// The project folder holds files that are not this backup's (first run).
    #[error("the project folder holds other files; it is not adopted")]
    ForeignContent,
}

/// Contents of `backup.json` (spec 11.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupIdentity {
    pub format: u32,
    pub backup_id: Uuid,
    pub project_name: String,
    pub owner_host: String,
    pub owner_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Read `<meta_dir>/backup.json`. `Ok(None)` if absent. I/O errors are `DestError::Io`;
/// invalid content is `Json` / `UnsupportedFormat`.
pub fn read_identity(meta_dir: &Path) -> Result<Option<BackupIdentity>, DestError> {
    let bytes = match fs::read(meta_dir.join(IDENTITY_FILE_NAME)) {
        Ok(b) => b,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let id: BackupIdentity = serde_json::from_slice(&bytes)?;
    if id.format != FORMAT_VERSION {
        return Err(DestError::UnsupportedFormat(id.format));
    }
    Ok(Some(id))
}

/// Atomically replace `<meta_dir>/backup.json`.
fn replace_identity(meta_dir: &Path, identity: &BackupIdentity) -> Result<(), DestError> {
    let bytes = serde_json::to_vec_pretty(identity)?;
    atomic_write(&meta_dir.join(IDENTITY_FILE_NAME), &bytes)?;
    Ok(())
}

/// Create `target` holding `bytes`, never replacing an existing file. Writes a temp
/// file and `hard_link`s it into place (fails if the target exists), so readers never
/// see a partial file. On filesystems without hard links it falls back to
/// `create_new` on the target and writing in place (fsync).
fn create_file_exclusive(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = temp_path_for(target)?;
    if let Err(e) = write_new_in_place(&tmp, bytes) {
        let _ = remove_with_retry(&tmp);
        return Err(e);
    }
    let linked = fs::hard_link(&tmp, target);
    let _ = remove_with_retry(&tmp);
    match linked {
        Ok(()) => {
            sync_parent_dir(target);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // e.g. FAT/exFAT, some SMB servers and cloud providers: no hard links.
        Err(_) => write_new_in_place(target, bytes).inspect(|()| sync_parent_dir(target)),
    }
}

/// `fs::create_dir` that reports whether it created the folder (`false`: it already
/// existed as a folder). Never creates missing parents.
fn create_dir_new(path: &Path) -> io::Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the project folder holds anything besides an identity being created: only
/// the meta dir may be there, and inside it only `backup.json` (a concurrent creator,
/// reported as `IdentityExists` by the exclusive link) and temp files. A `lock`,
/// `manifest.json`, logs or any user file make it foreign content (spec 11.3).
fn has_foreign_content(pdir: &Path, meta: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(pdir)? {
        let entry = entry?;
        if !(entry.file_name() == META_DIR_NAME && entry.file_type()?.is_dir()) {
            return Ok(true);
        }
    }
    for entry in fs::read_dir(meta)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if name != IDENTITY_FILE_NAME && !is_temp_name(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn write_new_identity(
    meta: &Path,
    project_name: &str,
    owner_host: &str,
    owner_id: Uuid,
    now: OffsetDateTime,
) -> Result<BackupIdentity, DestError> {
    let identity = BackupIdentity {
        format: FORMAT_VERSION,
        backup_id: Uuid::new_v4(),
        project_name: project_name.to_string(),
        owner_host: owner_host.to_string(),
        owner_id,
        created_at: now,
    };
    let bytes = serde_json::to_vec_pretty(&identity)?;
    match create_file_exclusive(&meta.join(IDENTITY_FILE_NAME), &bytes) {
        Ok(()) => Ok(identity),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(DestError::IdentityExists),
        Err(e) => Err(e.into()),
    }
}

fn require_dest_root(dest_root: &Path) -> Result<(), DestError> {
    match fs::metadata(dest_root) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(DestError::DestRootMissing(dest_root.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(DestError::DestRootMissing(dest_root.to_path_buf()))
        }
        Err(e) => Err(e.into()),
    }
}

/// Create the project folder, meta folder and a fresh identity (for `FirstRunFresh`).
/// Never creates `dest_root` itself. Fails with `IdentityExists` if a backup.json
/// already exists, also when another process creates one concurrently.
///
/// Right before `backup.json` is linked into place the project folder is checked
/// again: if anything else appeared there (another PC's files arriving through a
/// sync client while the user was confirming, a `lock`, ...), nothing is adopted.
/// The folders this call created are removed again if they are still empty, and
/// the result is `ForeignContent`.
pub fn create_identity(
    dest_root: &Path,
    project_name: &str,
    owner_host: &str,
    owner_id: Uuid,
    now: OffsetDateTime,
) -> Result<BackupIdentity, DestError> {
    validate_project_name(project_name)?;
    require_dest_root(dest_root)?;
    let pdir = project_dir(dest_root, project_name)?;
    let meta = pdir.join(META_DIR_NAME);
    let created_pdir = create_dir_new(&pdir)?;
    let created_meta = create_dir_new(&meta)?;
    let undo = || {
        // `remove_dir` only removes empty folders: foreign files are never touched.
        if created_meta {
            let _ = fs::remove_dir(&meta);
        }
        if created_pdir {
            let _ = fs::remove_dir(&pdir);
        }
    };
    match has_foreign_content(&pdir, &meta) {
        Ok(false) => {}
        Ok(true) => {
            undo();
            return Err(DestError::ForeignContent);
        }
        Err(e) => {
            undo();
            return Err(e.into());
        }
    }
    write_new_identity(&meta, project_name, owner_host, owner_id, now)
}

/// "Start as a new backup" in place (spec 11.3): write a fresh `backup.json` into an
/// existing project folder whose identity is missing, keeping its files. Requires the
/// lock of that meta dir (`guard`, still held); callers re-run [`check_destination`]
/// under the lock first (it must still be `IdentityMissing`). Fails with
/// `IdentityExists` if a backup.json appeared meanwhile.
pub fn create_identity_in_place(
    dest_root: &Path,
    project_name: &str,
    owner_host: &str,
    owner_id: Uuid,
    now: OffsetDateTime,
    guard: &LockGuard,
) -> Result<BackupIdentity, DestError> {
    validate_project_name(project_name)?;
    require_dest_root(dest_root)?;
    let meta = meta_dir(dest_root, project_name)?;
    if verbatim_path(guard.meta_dir()) != verbatim_path(&meta) || !guard.is_held()? {
        return Err(DestError::LockNotHeld);
    }
    write_new_identity(&meta, project_name, owner_host, owner_id, now)
}

/// Take over a backup for this PC ("Take over on this PC"): rewrite `owner_id` /
/// `owner_host` atomically. Requires the lock for `meta_dir` (`guard`, still held) and
/// that backup.json still has `expected_backup_id`.
///
/// Callers must re-run [`check_destination`] after acquiring the lock (the destination
/// may have changed while they waited) and only then call this.
pub fn take_over(
    meta_dir: &Path,
    expected_backup_id: Uuid,
    new_owner_id: Uuid,
    new_owner_host: &str,
    guard: &LockGuard,
) -> Result<BackupIdentity, DestError> {
    if guard.meta_dir() != meta_dir || !guard.is_held()? {
        return Err(DestError::LockNotHeld);
    }
    let mut identity = read_identity(meta_dir)?.ok_or(DestError::IdentityNotFound)?;
    if identity.backup_id != expected_backup_id {
        return Err(DestError::BackupIdMismatch {
            expected: expected_backup_id,
            found: identity.backup_id,
        });
    }
    identity.owner_id = new_owner_id;
    identity.owner_host = new_owner_host.to_string();
    replace_identity(meta_dir, &identity)?;
    Ok(identity)
}

/// Outcome of the connection / identity check run before every backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestCheck {
    /// `dest_root` does not exist (or is not a folder): "cannot connect", skip. Never
    /// created.
    DestRootMissing,
    /// The destination could not be read (sharing violation, offline cloud placeholder,
    /// SMB error, permission ...): skip and retry later. Not corruption.
    Unreachable { error: String },
    /// The project name cannot be used as a folder name (see `validate_project_name`).
    InvalidProjectName { reason: String },
    /// First run, nothing there: OK to `create_identity`.
    FirstRunFresh,
    /// First run, but the project folder holds a different backup.
    FirstRunNameTaken {
        existing_id: Uuid,
        suggested_name: String,
    },
    /// First run, project folder is non-empty but has no backup.json. Never adopted.
    FirstRunForeignContent { suggested_name: String },
    /// Ids match and this PC owns the backup.
    Ok { identity: BackupIdentity },
    /// Ids match but another PC owns it: restore-only unless the user takes over.
    OwnedByOtherPc { identity: BackupIdentity },
    /// Ran before, but backup.json is absent (e.g. unmounted NAS): stop.
    IdentityMissing,
    /// Ran before, but backup.json has a different backup_id: stop.
    IdentityMismatch { found: BackupIdentity },
    /// backup.json was read but is invalid (bad JSON or unknown format version).
    Corrupt { error: String },
}

/// First free `name-2`, `name-3`, ... under `dest_root`. `project_name` must be valid;
/// only valid names are suggested. An I/O error other than "not found" while probing is
/// returned as an error.
pub fn suggest_free_name(dest_root: &Path, project_name: &str) -> Result<String, DestError> {
    validate_project_name(project_name)?;
    for n in 2u32..10_000 {
        let candidate = format!("{project_name}-{n}");
        if validate_project_name(&candidate).is_err() {
            continue;
        }
        match fs::symlink_metadata(dest_root.join(&candidate)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::other("no free project name found").into())
}

/// A project folder counts as empty if it has no entries, or only an empty meta dir.
fn project_dir_is_empty(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == META_DIR_NAME
            && entry.file_type()?.is_dir()
            && fs::read_dir(entry.path())?.next().is_none()
        {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

fn unreachable(e: impl std::fmt::Display) -> DestCheck {
    DestCheck::Unreachable {
        error: e.to_string(),
    }
}

/// Connection / identity check (spec 11.3). `expected_id` is the backup_id from the
/// local config (`None` = never run before). Performs read-only filesystem access.
///
/// The result can change at any time (other PCs, sync clients), so callers must run it
/// again after acquiring the lock and act on that second result.
pub fn check_destination(
    dest_root: &Path,
    project_name: &str,
    expected_id: Option<Uuid>,
    this_owner_id: Uuid,
) -> DestCheck {
    if let Err(e) = validate_project_name(project_name) {
        let reason = match e {
            DestError::InvalidProjectName { reason, .. } => reason.to_string(),
            e => e.to_string(),
        };
        return DestCheck::InvalidProjectName { reason };
    }
    match fs::metadata(dest_root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return DestCheck::DestRootMissing,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return DestCheck::DestRootMissing,
        Err(e) => return unreachable(e),
    }
    let suggest = || match suggest_free_name(dest_root, project_name) {
        Ok(s) => Ok(s),
        Err(e) => Err(unreachable(e)),
    };
    let pdir = dest_root.join(project_name);
    match fs::metadata(&pdir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            // A file with the project name: foreign content, never adopted.
            return match expected_id {
                None => match suggest() {
                    Ok(suggested_name) => DestCheck::FirstRunForeignContent { suggested_name },
                    Err(c) => c,
                },
                Some(_) => DestCheck::IdentityMissing,
            };
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return match expected_id {
                None => DestCheck::FirstRunFresh,
                Some(_) => DestCheck::IdentityMissing,
            };
        }
        Err(e) => return unreachable(e),
    }
    let found = match read_identity(&pdir.join(META_DIR_NAME)) {
        Ok(f) => f,
        Err(DestError::Io(e)) => return unreachable(e),
        Err(e) => {
            return DestCheck::Corrupt {
                error: e.to_string(),
            };
        }
    };
    match (found, expected_id) {
        (Some(id), None) => match suggest() {
            Ok(suggested_name) => DestCheck::FirstRunNameTaken {
                existing_id: id.backup_id,
                suggested_name,
            },
            Err(c) => c,
        },
        (None, None) => match project_dir_is_empty(&pdir) {
            Ok(true) => DestCheck::FirstRunFresh,
            Ok(false) => match suggest() {
                Ok(suggested_name) => DestCheck::FirstRunForeignContent { suggested_name },
                Err(c) => c,
            },
            Err(e) => unreachable(e),
        },
        (None, Some(_)) => DestCheck::IdentityMissing,
        (Some(id), Some(expected)) if id.backup_id != expected => {
            DestCheck::IdentityMismatch { found: id }
        }
        (Some(id), Some(_)) if id.owner_id == this_owner_id => DestCheck::Ok { identity: id },
        (Some(id), Some(_)) => DestCheck::OwnedByOtherPc { identity: id },
    }
}

// ---------------------------------------------------------------- process liveness

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcState {
    /// No such process (or it has exited).
    Dead,
    /// Running; `started` is a platform-specific start-time marker if available.
    Alive { started: Option<u64> },
    /// Could not tell.
    Unknown,
}

#[cfg(windows)]
fn query_process(pid: u32) -> ProcState {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, GetLastError,
        STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return ProcState::Unknown;
    }
    // SAFETY: plain Win32 calls; the handle is checked for null and closed exactly once.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return match GetLastError() {
                ERROR_INVALID_PARAMETER => ProcState::Dead,
                ERROR_ACCESS_DENIED => ProcState::Alive { started: None },
                _ => ProcState::Unknown,
            };
        }
        let mut code = 0u32;
        let state = if GetExitCodeProcess(h, &mut code) == 0 {
            ProcState::Unknown
        } else if code != STILL_ACTIVE as u32 {
            ProcState::Dead
        } else {
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
            ProcState::Alive {
                started: ok.then(|| {
                    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
                }),
            }
        };
        CloseHandle(h);
        state
    }
}

#[cfg(unix)]
fn query_process(pid: u32) -> ProcState {
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return ProcState::Unknown;
    };
    if p <= 0 {
        return ProcState::Unknown;
    }
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    let r = unsafe { libc::kill(p, 0) };
    if r == 0 {
        return ProcState::Alive {
            started: process_start_marker(p),
        };
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => ProcState::Dead,
        Some(libc::EPERM) => ProcState::Alive {
            started: process_start_marker(p),
        },
        _ => ProcState::Unknown,
    }
}

#[cfg(target_os = "macos")]
fn process_start_marker(pid: libc::pid_t) -> Option<u64> {
    // SAFETY: proc_bsdinfo is plain old data; proc_pidinfo writes at most `size` bytes.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (n == size).then(|| {
            info.pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec)
        })
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_start_marker(_pid: libc::pid_t) -> Option<u64> {
    None
}

#[cfg(not(any(unix, windows)))]
fn query_process(_pid: u32) -> ProcState {
    ProcState::Unknown
}

/// Start-time marker of this process (cached).
fn current_process_started() -> Option<u64> {
    static STARTED: OnceLock<Option<u64>> = OnceLock::new();
    *STARTED.get_or_init(|| match query_process(std::process::id()) {
        ProcState::Alive { started } => started,
        _ => None,
    })
}

// ---------------------------------------------------------------- lock

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("backup is locked by {} (pid {})", .0.host, .0.pid)]
    Held(Box<LockInfo>),
    #[error("lock was lost (removed or taken by another process)")]
    Lost,
    /// Another process is replacing a stale lock right now; transient, retry later.
    #[error("the lock is being taken over by another process; try again")]
    Busy,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Contents of the `lock` file (and of the take-over mutex file). `lock_id` is an extra
/// random token that lets a guard recognise its own lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    pub format: u32,
    pub host: String,
    pub pid: u32,
    /// Platform-specific start-time marker of `pid` (Windows: creation FILETIME; macOS:
    /// start time in microseconds). Used to detect a reused pid. Absent if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started: Option<u64>,
    pub owner_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub heartbeat_at: OffsetDateTime,
    pub lock_id: Uuid,
}

impl LockInfo {
    fn new(host: &str, owner_id: Uuid, now: OffsetDateTime) -> Self {
        Self {
            format: FORMAT_VERSION,
            host: host.to_string(),
            pid: std::process::id(),
            pid_started: current_process_started(),
            owner_id,
            started_at: now,
            heartbeat_at: now,
            lock_id: Uuid::new_v4(),
        }
    }

    fn unknown(now: OffsetDateTime) -> Self {
        Self {
            format: FORMAT_VERSION,
            host: "unknown".into(),
            pid: 0,
            pid_started: None,
            owner_id: Uuid::nil(),
            started_at: now,
            heartbeat_at: now,
            lock_id: Uuid::nil(),
        }
    }
}

/// `lock_id`s of the locks (and take-over mutexes) currently held by this process. A
/// lock file with our pid whose id is not here was left by an earlier process that had
/// the same pid, or leaked: it is stale.
static LIVE_LOCK_IDS: Mutex<Vec<Uuid>> = Mutex::new(Vec::new());

fn live_ids() -> std::sync::MutexGuard<'static, Vec<Uuid>> {
    LIVE_LOCK_IDS.lock().unwrap_or_else(|p| p.into_inner())
}

fn live_insert(id: Uuid) {
    live_ids().push(id);
}

fn live_remove(id: Uuid) {
    live_ids().retain(|x| *x != id);
}

fn live_contains(id: Uuid) -> bool {
    live_ids().contains(&id)
}

/// Parse a lock file; `None` if it is not valid JSON or has another format version.
fn parse_lock(bytes: &[u8]) -> Option<LockInfo> {
    serde_json::from_slice::<LockInfo>(bytes)
        .ok()
        .filter(|i| i.format == FORMAT_VERSION)
}

/// `heartbeat_at` at least `secs` old, or more than `secs` in the future (broken clock).
fn heartbeat_expired(at: OffsetDateTime, now: OffsetDateTime, secs: i64) -> bool {
    let age = (now - at).whole_seconds();
    age >= secs || age < -secs
}

/// Staleness rules (spec 11.3):
/// - same PC (`owner_id` and `host` equal ours): stale at once if the pid is ours but
///   not one of our live locks, if the pid is not running, or if it is running but its
///   start time differs (reused pid); live if it is running with the same start time.
///   If that cannot be determined, the heartbeat rule below applies.
/// - otherwise: stale when the heartbeat is `stale_secs` old or more than `stale_secs`
///   in the future, by the local clock.
fn is_stale(
    existing: &LockInfo,
    host: &str,
    owner_id: Uuid,
    now: OffsetDateTime,
    stale_secs: i64,
) -> bool {
    if existing.owner_id == owner_id && existing.host == host {
        if existing.pid == std::process::id() {
            // Either it is one of ours, or the process that wrote it is gone (we have its pid).
            return !live_contains(existing.lock_id);
        }
        match query_process(existing.pid) {
            ProcState::Dead => return true,
            ProcState::Alive { started: Some(s) } if existing.pid_started.is_some() => {
                return existing.pid_started != Some(s);
            }
            _ => {}
        }
    }
    heartbeat_expired(existing.heartbeat_at, now, stale_secs)
}

/// For an unparseable lock file: judged by its mtime against the system clock.
fn file_age_expired(path: &Path, secs: i64) -> io::Result<bool> {
    let modified = fs::metadata(path)?.modified()?;
    let limit = secs.unsigned_abs();
    Ok(match SystemTime::now().duration_since(modified) {
        Ok(age) => age.as_secs() >= limit,
        Err(e) => e.duration().as_secs() > limit,
    })
}

/// Move `path` out of the way only if its content is still `expected`: rename it to a
/// unique `<name>.stale.<uuid>`, re-read that, and delete it if it matches. Otherwise
/// put it back with `hard_link` (never overwrites; falls back to `create_new` + write)
/// and return `Ok(false)`.
fn remove_if_unchanged(path: &Path, expected: &[u8]) -> io::Result<bool> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .into_owned();
    let aside = path.with_file_name(format!("{name}.stale.{}", Uuid::new_v4().simple()));
    match retry_sharing(StdDuration::from_millis(500), || fs::rename(path, &aside)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    match fs::read(&aside) {
        Ok(now) if now == expected => {
            remove_with_retry(&aside)?;
            return Ok(true);
        }
        _ => {}
    }
    // Not the file we judged: restore it without overwriting anything new.
    match fs::hard_link(&aside, path) {
        Ok(()) => {}
        // A new lock appeared meanwhile; the displaced holder sees `Lost` at its next
        // heartbeat (residual race, see module docs).
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => {
            if let Ok(bytes) = fs::read(&aside) {
                let _ = write_new_in_place(path, &bytes);
            }
        }
    }
    let _ = remove_with_retry(&aside);
    Ok(false)
}

/// The take-over mutex `<meta>/lock.takeover`, held while replacing a stale lock and
/// while a holder rewrites or deletes its own lock.
struct TakeoverGuard {
    path: PathBuf,
    lock_id: Uuid,
}

impl TakeoverGuard {
    /// `Ok(None)` if another process held it for the whole `wait`.
    fn acquire(
        meta_dir: &Path,
        host: &str,
        owner_id: Uuid,
        clock: &dyn Clock,
        wait: StdDuration,
    ) -> Result<Option<Self>, LockError> {
        let path = meta_dir.join(LOCK_TAKEOVER_FILE_NAME);
        let info = LockInfo::new(host, owner_id, clock.now());
        let bytes = serde_json::to_vec_pretty(&info)?;
        live_insert(info.lock_id);
        let deadline = Instant::now() + wait;
        let result = (|| {
            let mut first = true;
            loop {
                if !first && Instant::now() >= deadline {
                    return Ok(None);
                }
                if !first {
                    // 5-25 ms jitter.
                    let jitter = (Uuid::new_v4().as_u128() % 20) as u64;
                    std::thread::sleep(StdDuration::from_millis(5 + jitter));
                }
                first = false;
                match write_new_in_place(&path, &bytes) {
                    Ok(()) => {
                        return Ok(Some(Self {
                            path: path.clone(),
                            lock_id: info.lock_id,
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) if is_transient_sharing_error(&e) => continue,
                    Err(e) => return Err(LockError::Io(e)),
                }
                let raw = match fs::read(&path) {
                    Ok(b) => b,
                    Err(e)
                        if e.kind() == io::ErrorKind::NotFound
                            || is_transient_sharing_error(&e) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                let stale = match parse_lock(&raw) {
                    Some(i) => is_stale(&i, host, owner_id, clock.now(), LOCK_TAKEOVER_STALE_SECS),
                    None => match file_age_expired(&path, LOCK_TAKEOVER_STALE_SECS) {
                        Ok(s) => s,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    },
                };
                if stale {
                    remove_if_unchanged(&path, &raw)?;
                }
            }
        })();
        if !matches!(result, Ok(Some(_))) {
            live_remove(info.lock_id);
        }
        result
    }
}

impl Drop for TakeoverGuard {
    fn drop(&mut self) {
        if let Ok(raw) = fs::read(&self.path)
            && parse_lock(&raw).is_some_and(|c| c.lock_id == self.lock_id)
        {
            let _ = remove_with_retry(&self.path);
        }
        live_remove(self.lock_id);
    }
}

/// Result of a successful `acquire_lock`.
#[derive(Debug)]
pub struct Acquired {
    pub guard: LockGuard,
    /// True if a stale (or unreadable, old) lock was replaced.
    pub replaced_stale: bool,
}

/// Holds the lock; released on `Drop` if the file is still ours.
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
    info: LockInfo,
}

/// Acquire `<meta_dir>/lock`. The meta dir must exist.
///
/// An existing lock is honoured (`LockError::Held`) unless it is stale:
/// - written by this PC (same `owner_id` and `host`) and its process is no longer
///   running (or the pid was reused): stale immediately (crash recovery);
/// - written by another PC: stale when its heartbeat is 10 minutes old or more, or more
///   than 10 minutes in the future (broken clock), by the local clock;
/// - unparseable: stale when the file's mtime is 10 minutes old (it may be mid-write).
///
/// A stale lock is replaced atomically (see the module docs); `Busy` means another
/// process was replacing it at the same time.
pub fn acquire_lock(
    meta_dir: &Path,
    host: &str,
    owner_id: Uuid,
    clock: &dyn Clock,
) -> Result<Acquired, LockError> {
    let path = meta_dir.join(LOCK_FILE_NAME);
    let info = LockInfo::new(host, owner_id, clock.now());
    let bytes = serde_json::to_vec_pretty(&info)?;
    // Register before the file exists, so that a concurrent contender in this process
    // never sees our fresh lock as stale.
    live_insert(info.lock_id);
    match acquire_inner(meta_dir, &path, &info, &bytes, clock) {
        Ok(replaced_stale) => Ok(Acquired {
            guard: LockGuard { path, info },
            replaced_stale,
        }),
        Err(e) => {
            live_remove(info.lock_id);
            Err(e)
        }
    }
}

fn read_current(path: &Path) -> Option<LockInfo> {
    fs::read(path).ok().and_then(|b| parse_lock(&b))
}

fn acquire_inner(
    meta_dir: &Path,
    path: &Path,
    info: &LockInfo,
    bytes: &[u8],
    clock: &dyn Clock,
) -> Result<bool, LockError> {
    let mut replaced_stale = false;
    for _ in 0..LOCK_ATTEMPTS {
        match write_new_in_place(path, bytes) {
            Ok(()) => {
                // Re-verify once that the file is ours.
                return match read_current(path) {
                    Some(cur) if cur.lock_id == info.lock_id => Ok(replaced_stale),
                    Some(cur) => Err(LockError::Held(Box::new(cur))),
                    None => Err(LockError::Lost),
                };
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            // e.g. the previous lock is still being deleted on Windows: retry.
            Err(e) if is_transient_sharing_error(&e) => {
                std::thread::sleep(StdDuration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        let raw = match fs::read(path) {
            Ok(b) => b,
            // Released between our create and read: retry.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) if is_transient_sharing_error(&e) => {
                std::thread::sleep(StdDuration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        match parse_lock(&raw) {
            Some(existing) => {
                if !is_stale(
                    &existing,
                    &info.host,
                    info.owner_id,
                    clock.now(),
                    LOCK_STALE_SECS,
                ) {
                    return Err(LockError::Held(Box::new(existing)));
                }
            }
            None => match file_age_expired(path, LOCK_STALE_SECS) {
                Ok(true) => {}
                Ok(false) => return Err(LockError::Held(Box::new(LockInfo::unknown(clock.now())))),
                // Disappeared between read and metadata: retry.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            },
        }
        // Stale: replace it under the take-over mutex.
        let Some(_takeover) = TakeoverGuard::acquire(
            meta_dir,
            &info.host,
            info.owner_id,
            clock,
            LOCK_TAKEOVER_WAIT,
        )?
        else {
            return Err(LockError::Busy);
        };
        match fs::read(path) {
            Ok(cur) if cur == raw => {
                if remove_if_unchanged(path, &raw)? {
                    replaced_stale = true;
                }
            }
            // Gone or changed since we judged it: start over.
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(read_current(path).map_or(LockError::Lost, |i| LockError::Held(Box::new(i))))
}

impl LockGuard {
    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    /// The meta dir this lock belongs to.
    pub fn meta_dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new(""))
    }

    /// Whether the lock file still carries our `lock_id`.
    pub fn is_held(&self) -> io::Result<bool> {
        match fs::read(&self.path) {
            Ok(b) => Ok(parse_lock(&b).is_some_and(|c| c.lock_id == self.info.lock_id)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Refresh `heartbeat_at`. Call every 60 s. Fails with `Lost` if the lock file is
    /// gone or belongs to someone else (it is then left untouched), and with `Busy`
    /// (transient) if the take-over mutex could not be obtained.
    pub fn heartbeat(&mut self, clock: &dyn Clock) -> Result<(), LockError> {
        let Some(_takeover) = TakeoverGuard::acquire(
            self.meta_dir(),
            &self.info.host,
            self.info.owner_id,
            clock,
            LOCK_TAKEOVER_WAIT,
        )?
        else {
            return Err(LockError::Busy);
        };
        if !self.is_held()? {
            return Err(LockError::Lost);
        }
        let mut next = self.info.clone();
        next.heartbeat_at = clock.now();
        atomic_write(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.info = next;
        Ok(())
    }

    /// Release explicitly (same as dropping).
    pub fn release(self) {}
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let takeover = TakeoverGuard::acquire(
            self.meta_dir(),
            &self.info.host,
            self.info.owner_id,
            &SystemClock,
            StdDuration::from_millis(500),
        )
        .ok()
        .flatten();
        if let Ok(raw) = fs::read(&self.path)
            && parse_lock(&raw).is_some_and(|c| c.lock_id == self.info.lock_id)
        {
            if takeover.is_some() {
                let _ = remove_with_retry(&self.path);
            } else {
                let _ = remove_if_unchanged(&self.path, &raw);
            }
        }
        drop(takeover);
        live_remove(self.info.lock_id);
    }
}

// ---------------------------------------------------------------- case probe

/// Probe whether the destination is case-sensitive (spec 11.8) by creating two files
/// differing only in case inside `meta_dir`. Returns `true` if case-sensitive.
/// Both probe files are removed afterwards.
pub fn probe_case_sensitive(meta_dir: &Path) -> io::Result<bool> {
    let token = Uuid::new_v4().simple().to_string();
    let lower = meta_dir.join(format!(".case-probe-{token}"));
    let upper = meta_dir.join(format!(".CASE-PROBE-{}", token.to_uppercase()));
    let result = (|| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lower)?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&upper)
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    })();
    let _ = fs::remove_file(&lower);
    let _ = fs::remove_file(&upper);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use time::Duration;

    struct FakeClock(Cell<OffsetDateTime>);
    impl FakeClock {
        fn new() -> Self {
            Self(Cell::new(
                OffsetDateTime::UNIX_EPOCH + Duration::days(20000),
            ))
        }
        fn advance(&self, secs: i64) {
            self.0.set(self.0.get() + Duration::seconds(secs));
        }
    }
    impl Clock for FakeClock {
        fn now(&self) -> OffsetDateTime {
            self.0.get()
        }
    }

    fn mk_root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn meta(root: &Path, name: &str) -> PathBuf {
        meta_dir(root, name).unwrap()
    }

    fn write_lock(dir: &Path, info: &LockInfo) {
        fs::write(dir.join(LOCK_FILE_NAME), serde_json::to_vec(info).unwrap()).unwrap();
    }

    fn foreign_lock(heartbeat_at: OffsetDateTime) -> LockInfo {
        LockInfo {
            format: FORMAT_VERSION,
            host: "OTHER-PC".into(),
            pid: 4242,
            pid_started: None,
            owner_id: Uuid::new_v4(),
            started_at: heartbeat_at,
            heartbeat_at,
            lock_id: Uuid::new_v4(),
        }
    }

    /// A pid that just exited.
    fn dead_pid() -> u32 {
        #[cfg(windows)]
        let mut c = std::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        #[cfg(unix)]
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    }

    /// A child process that blocks on stdin until killed.
    fn live_child() -> std::process::Child {
        #[cfg(windows)]
        let mut cmd = std::process::Command::new("findstr");
        #[cfg(windows)]
        cmd.arg("x");
        #[cfg(unix)]
        let mut cmd = std::process::Command::new("cat");
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    // ------------------------------------------------------------ names

    #[test]
    fn project_name_validation_table() {
        for ok in [
            "p",
            "myapp",
            "my app",
            "p-2",
            ".env-backup",
            "日本語",
            "a.b",
            "CONSOLE",
            "COM10",
            "nul-1",
            "..a",
        ] {
            assert!(validate_project_name(ok).is_ok(), "{ok:?} should be valid");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "/abs",
            "\\abs",
            "C:\\x",
            "C:",
            "p.",
            "p ",
            "p..",
            "a:b",
            "a*b",
            "a?b",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "a\u{0}b",
            "a\nb",
            "a\u{7f}b",
            "CON",
            "con",
            "Nul.txt",
            "aux.tar.gz",
            "PRN",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt0",
            "COM¹",
            "NUL ",
            "nul .txt",
            ".gitignored-backup",
            ".GITIGNORED-BACKUP",
        ] {
            assert!(
                matches!(
                    validate_project_name(bad),
                    Err(DestError::InvalidProjectName { .. })
                ),
                "{bad:?} should be invalid"
            );
        }
        assert!(validate_project_name(&"x".repeat(255)).is_ok());
        assert!(validate_project_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn invalid_project_name_never_touches_disk() {
        let t = mk_root();
        let root = t.path().join("root");
        fs::create_dir(&root).unwrap();
        let outside = t.path().join("outside");
        let abs = outside.to_string_lossy().into_owned();
        for name in ["", ".", "..", "a/b", abs.as_str(), "p.", "CON"] {
            assert!(
                matches!(
                    check_destination(&root, name, None, Uuid::new_v4()),
                    DestCheck::InvalidProjectName { .. }
                ),
                "{name:?}"
            );
            assert!(matches!(
                create_identity(&root, name, "H", Uuid::new_v4(), SystemClock.now()),
                Err(DestError::InvalidProjectName { .. })
            ));
            assert!(project_dir(&root, name).is_err());
            assert!(suggest_free_name(&root, name).is_err());
        }
        assert!(!outside.exists());
        assert!(files_in(&root).is_empty());
    }

    #[test]
    fn meta_dir_and_temp_name_helpers() {
        assert!(is_meta_dir_name(".gitignored-backup"));
        assert!(is_meta_dir_name(".GitIgnored-Backup"));
        assert!(is_meta_dir_name(".gitignored-backup. "));
        assert!(!is_meta_dir_name(".gitignored-backup2"));
        assert!(is_temp_name(".manifest.json.0123.gbtmp"));
        assert!(!is_temp_name("manifest.json.gbtmp"));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_paths_on_windows() {
        assert_eq!(
            verbatim_path(Path::new(r"C:\a\b")),
            PathBuf::from(r"\\?\C:\a\b")
        );
        assert_eq!(
            verbatim_path(Path::new(r"C:/a/./b/../c")),
            PathBuf::from(r"\\?\C:\a\c")
        );
        assert_eq!(
            verbatim_path(Path::new(r"\\server\share\x")),
            PathBuf::from(r"\\?\UNC\server\share\x")
        );
        assert_eq!(
            verbatim_path(Path::new(r"\\?\C:\a")),
            PathBuf::from(r"\\?\C:\a")
        );
    }

    // ------------------------------------------------------------ check / identity

    #[test]
    fn dest_root_missing() {
        let t = mk_root();
        let root = t.path().join("nope");
        let r = check_destination(&root, "p", None, Uuid::new_v4());
        assert_eq!(r, DestCheck::DestRootMissing);
        assert!(!root.exists());
        let r = check_destination(&root, "p", Some(Uuid::new_v4()), Uuid::new_v4());
        assert_eq!(r, DestCheck::DestRootMissing);
        // A file instead of a folder is also "missing".
        let file = t.path().join("file");
        fs::write(&file, "x").unwrap();
        assert_eq!(
            check_destination(&file, "p", None, Uuid::new_v4()),
            DestCheck::DestRootMissing
        );
    }

    #[test]
    fn first_run_fresh_variants() {
        let t = mk_root();
        let me = Uuid::new_v4();
        assert_eq!(
            check_destination(t.path(), "p", None, me),
            DestCheck::FirstRunFresh
        );
        fs::create_dir_all(t.path().join("p")).unwrap();
        assert_eq!(
            check_destination(t.path(), "p", None, me),
            DestCheck::FirstRunFresh
        );
        fs::create_dir_all(t.path().join("p").join(META_DIR_NAME)).unwrap();
        assert_eq!(
            check_destination(t.path(), "p", None, me),
            DestCheck::FirstRunFresh
        );
    }

    #[test]
    fn first_run_name_taken_suggests_free_name() {
        let t = mk_root();
        let other = Uuid::new_v4();
        let id = create_identity(t.path(), "p", "H", other, SystemClock.now()).unwrap();
        fs::create_dir(t.path().join("p-2")).unwrap();
        match check_destination(t.path(), "p", None, Uuid::new_v4()) {
            DestCheck::FirstRunNameTaken {
                existing_id,
                suggested_name,
            } => {
                assert_eq!(existing_id, id.backup_id);
                assert_eq!(suggested_name, "p-3");
            }
            r => panic!("{r:?}"),
        }
        fs::create_dir(t.path().join("p-3")).unwrap();
        assert_eq!(suggest_free_name(t.path(), "p").unwrap(), "p-4");
    }

    #[test]
    fn first_run_foreign_content() {
        let t = mk_root();
        fs::create_dir_all(t.path().join("p")).unwrap();
        fs::write(t.path().join("p").join("x.txt"), "x").unwrap();
        match check_destination(t.path(), "p", None, Uuid::new_v4()) {
            DestCheck::FirstRunForeignContent { suggested_name } => {
                assert_eq!(suggested_name, "p-2")
            }
            r => panic!("{r:?}"),
        }
        // A plain file with the project name is foreign too.
        fs::write(t.path().join("f"), "x").unwrap();
        assert!(matches!(
            check_destination(t.path(), "f", None, Uuid::new_v4()),
            DestCheck::FirstRunForeignContent { .. }
        ));
        assert_eq!(
            check_destination(t.path(), "f", Some(Uuid::new_v4()), Uuid::new_v4()),
            DestCheck::IdentityMissing
        );
    }

    #[test]
    fn meta_dir_with_only_lock_or_manifest_is_foreign() {
        for file in [LOCK_FILE_NAME, MANIFEST_FILE_NAME] {
            let t = mk_root();
            let m = meta(t.path(), "p");
            fs::create_dir_all(&m).unwrap();
            fs::write(m.join(file), "{}").unwrap();
            assert!(
                matches!(
                    check_destination(t.path(), "p", None, Uuid::new_v4()),
                    DestCheck::FirstRunForeignContent { .. }
                ),
                "{file}"
            );
        }
    }

    #[test]
    fn ok_and_other_pc_and_take_over() {
        let t = mk_root();
        let me = Uuid::new_v4();
        let id = create_identity(t.path(), "p", "H1", me, SystemClock.now()).unwrap();
        assert_eq!(
            check_destination(t.path(), "p", Some(id.backup_id), me),
            DestCheck::Ok {
                identity: id.clone()
            }
        );
        let other = Uuid::new_v4();
        assert_eq!(
            check_destination(t.path(), "p", Some(id.backup_id), other),
            DestCheck::OwnedByOtherPc {
                identity: id.clone()
            }
        );
        let m = meta(t.path(), "p");
        let lock = acquire_lock(&m, "H2", other, &SystemClock).unwrap().guard;
        // Wrong backup id is refused.
        assert!(matches!(
            take_over(&m, Uuid::new_v4(), other, "H2", &lock),
            Err(DestError::BackupIdMismatch { .. })
        ));
        let t2 = take_over(&m, id.backup_id, other, "H2", &lock).unwrap();
        assert_eq!(t2.owner_id, other);
        assert_eq!(t2.owner_host, "H2");
        assert_eq!(t2.backup_id, id.backup_id);
        assert!(matches!(
            check_destination(t.path(), "p", Some(id.backup_id), other),
            DestCheck::Ok { .. }
        ));
        assert!(matches!(
            check_destination(t.path(), "p", Some(id.backup_id), me),
            DestCheck::OwnedByOtherPc { .. }
        ));
        // A guard for another meta dir is refused.
        let none = t.path().join("none");
        assert!(matches!(
            take_over(&none, id.backup_id, me, "H", &lock),
            Err(DestError::LockNotHeld)
        ));
        drop(lock);
        assert_eq!(files_in(&m), vec![IDENTITY_FILE_NAME]);
    }

    #[test]
    fn take_over_requires_a_held_lock() {
        let t = mk_root();
        let me = Uuid::new_v4();
        let id = create_identity(t.path(), "p", "H", me, SystemClock.now()).unwrap();
        let m = meta(t.path(), "p");
        let guard = acquire_lock(&m, "H", me, &SystemClock).unwrap().guard;
        // Someone else replaced the lock file.
        write_lock(&m, &foreign_lock(SystemClock.now()));
        assert!(matches!(
            take_over(&m, id.backup_id, Uuid::new_v4(), "X", &guard),
            Err(DestError::LockNotHeld)
        ));
        assert_eq!(read_identity(&m).unwrap().unwrap().owner_id, me);
    }

    #[test]
    fn identity_missing_and_mismatch() {
        let t = mk_root();
        let me = Uuid::new_v4();
        assert_eq!(
            check_destination(t.path(), "p", Some(Uuid::new_v4()), me),
            DestCheck::IdentityMissing
        );
        fs::create_dir_all(t.path().join("p")).unwrap();
        assert_eq!(
            check_destination(t.path(), "p", Some(Uuid::new_v4()), me),
            DestCheck::IdentityMissing
        );
        let id = create_identity(t.path(), "q", "H", me, SystemClock.now()).unwrap();
        match check_destination(t.path(), "q", Some(Uuid::new_v4()), me) {
            DestCheck::IdentityMismatch { found } => assert_eq!(found, id),
            r => panic!("{r:?}"),
        }
    }

    #[test]
    fn corrupt_identity() {
        let t = mk_root();
        let m = meta(t.path(), "p");
        fs::create_dir_all(&m).unwrap();
        fs::write(m.join(IDENTITY_FILE_NAME), "{not json").unwrap();
        for exp in [None, Some(Uuid::new_v4())] {
            assert!(matches!(
                check_destination(t.path(), "p", exp, Uuid::new_v4()),
                DestCheck::Corrupt { .. }
            ));
        }
        let id = create_identity(t.path(), "q", "H", Uuid::new_v4(), SystemClock.now()).unwrap();
        let mut bad = id;
        bad.format = 99;
        let m2 = meta(t.path(), "q");
        fs::write(
            m2.join(IDENTITY_FILE_NAME),
            serde_json::to_vec(&bad).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            check_destination(t.path(), "q", None, Uuid::new_v4()),
            DestCheck::Corrupt { .. }
        ));
    }

    /// A file held open without sharing (as sync clients / antivirus do) is an I/O
    /// error: `Unreachable`, never `Corrupt`.
    #[cfg(windows)]
    #[test]
    fn sharing_violation_is_unreachable_not_corrupt() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = mk_root();
        let me = Uuid::new_v4();
        let id = create_identity(t.path(), "p", "H", me, SystemClock.now()).unwrap();
        let f = meta(t.path(), "p").join(IDENTITY_FILE_NAME);
        let h = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&f)
            .unwrap();
        for exp in [None, Some(id.backup_id)] {
            match check_destination(t.path(), "p", exp, me) {
                DestCheck::Unreachable { error } => assert!(error.contains("32"), "{error}"),
                r => panic!("{r:?}"),
            }
        }
        drop(h);
        assert!(matches!(
            check_destination(t.path(), "p", Some(id.backup_id), me),
            DestCheck::Ok { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn permission_error_is_unreachable_not_corrupt() {
        use std::os::unix::fs::PermissionsExt;
        let t = mk_root();
        let me = Uuid::new_v4();
        let id = create_identity(t.path(), "p", "H", me, SystemClock.now()).unwrap();
        let f = meta(t.path(), "p").join(IDENTITY_FILE_NAME);
        fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&f).is_ok() {
            return; // running as root: permissions are not enforced
        }
        assert!(matches!(
            check_destination(t.path(), "p", Some(id.backup_id), me),
            DestCheck::Unreachable { .. }
        ));
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn create_identity_does_not_create_root_and_refuses_overwrite() {
        let t = mk_root();
        let root = t.path().join("gone");
        assert!(matches!(
            create_identity(&root, "p", "H", Uuid::new_v4(), SystemClock.now()),
            Err(DestError::DestRootMissing(_))
        ));
        assert!(!root.exists());
        let first = create_identity(t.path(), "p", "H", Uuid::new_v4(), SystemClock.now()).unwrap();
        assert!(matches!(
            create_identity(t.path(), "p", "H", Uuid::new_v4(), SystemClock.now()),
            Err(DestError::IdentityExists)
        ));
        let m = meta(t.path(), "p");
        assert_eq!(read_identity(&m).unwrap().unwrap(), first);
        assert_eq!(files_in(&m), vec![IDENTITY_FILE_NAME]);
    }

    #[test]
    fn create_identity_concurrent_has_one_winner() {
        for _ in 0..20 {
            let t = mk_root();
            let root = Arc::new(t.path().to_path_buf());
            let barrier = Arc::new(Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (root, barrier) = (root.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        create_identity(&root, "p", "H", Uuid::new_v4(), SystemClock.now())
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(winners.len(), 1, "{results:?}");
            assert!(
                results
                    .iter()
                    .all(|r| matches!(r, Ok(_) | Err(DestError::IdentityExists)))
            );
            let m = meta(&root, "p");
            assert_eq!(read_identity(&m).unwrap().unwrap(), *winners[0]);
            assert_eq!(files_in(&m), vec![IDENTITY_FILE_NAME]);
        }
    }

    // ------------------------------------------------------------ atomic write

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let t = mk_root();
        let p = t.path().join("f.json");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(files_in(t.path()), vec!["f.json"]);
    }

    #[test]
    fn atomic_write_error_leaves_no_temp() {
        let t = mk_root();
        // The target is a non-empty directory: the rename fails on every platform.
        let target = t.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("x"), "x").unwrap();
        assert!(atomic_write_with_budget(&target, b"data", StdDuration::from_millis(50)).is_err());
        assert_eq!(files_in(t.path()), vec!["target"]);
        // Missing parent directory: fails before anything is written.
        assert!(atomic_write(&t.path().join("no/such/file"), b"x").is_err());
        assert_eq!(files_in(t.path()), vec!["target"]);
    }

    /// A sync client briefly holding the target open without sharing must not fail the
    /// write.
    #[cfg(windows)]
    #[test]
    fn atomic_write_retries_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = mk_root();
        let p = t.path().join("f.json");
        fs::write(&p, "old").unwrap();
        let h = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&p)
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(StdDuration::from_millis(300));
            drop(h);
        });
        atomic_write(&p, b"new").unwrap();
        releaser.join().unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"new");
        assert_eq!(files_in(t.path()), vec!["f.json"]);

        // Held for longer than the budget: error, and no temp file left.
        let h = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&p)
            .unwrap();
        let start = Instant::now();
        assert!(atomic_write_with_budget(&p, b"x", StdDuration::from_millis(200)).is_err());
        assert!(start.elapsed() >= StdDuration::from_millis(200));
        drop(h);
        assert_eq!(files_in(t.path()), vec!["f.json"]);
        assert_eq!(fs::read(&p).unwrap(), b"new");
    }

    #[test]
    fn cleanup_removes_leftovers_only() {
        let t = mk_root();
        let m = t.path();
        for f in [
            ".manifest.json.0123abcd.gbtmp",
            ".backup.json.ffff.gbtmp",
            "lock.stale.0123",
            "lock.takeover.stale.0123",
            "manifest.json",
            "backup.json",
            "lock",
            "keep.gbtmp",
        ] {
            fs::write(m.join(f), "x").unwrap();
        }
        fs::create_dir(m.join("logs")).unwrap();
        fs::write(m.join("logs").join(".x.gbtmp"), "x").unwrap();
        assert_eq!(cleanup_temp_files(m).unwrap(), 4);
        assert_eq!(
            files_in(m),
            vec!["backup.json", "keep.gbtmp", "lock", "logs", "manifest.json"]
        );
        assert_eq!(cleanup_temp_files(&m.join("absent")).unwrap(), 0);
    }

    #[test]
    fn identity_json_roundtrip_format() {
        let t = mk_root();
        let id = create_identity(t.path(), "p", "H", Uuid::new_v4(), SystemClock.now()).unwrap();
        let m = meta(t.path(), "p");
        let text = fs::read_to_string(m.join(IDENTITY_FILE_NAME)).unwrap();
        assert!(text.contains("\"format\": 1"));
        assert_eq!(read_identity(&m).unwrap().unwrap().backup_id, id.backup_id);
        assert_eq!(files_in(&m), vec![IDENTITY_FILE_NAME]);
    }

    // ------------------------------------------------------------ lock

    #[test]
    fn lock_acquire_block_stale_and_drop() {
        let t = mk_root();
        let m = t.path().to_path_buf();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();

        let a = acquire_lock(&m, "H", me, &clock).unwrap();
        assert!(!a.replaced_stale);
        assert!(m.join(LOCK_FILE_NAME).exists());
        let text = fs::read_to_string(m.join(LOCK_FILE_NAME)).unwrap();
        assert!(text.contains("\"format\": 1"));

        // Second acquire (another PC) is blocked.
        clock.advance(599);
        match acquire_lock(&m, "H2", me, &clock) {
            Err(LockError::Held(i)) => assert_eq!(i.host, "H"),
            r => panic!("{r:?}"),
        }

        // Heartbeat keeps it alive.
        let mut guard = a.guard;
        guard.heartbeat(&clock).unwrap();
        clock.advance(599);
        assert!(matches!(
            acquire_lock(&m, "H2", me, &clock),
            Err(LockError::Held(_))
        ));

        // Stale after 10 minutes without heartbeat: replaced and reported.
        clock.advance(1);
        let b = acquire_lock(&m, "H2", me, &clock).unwrap();
        assert!(b.replaced_stale);
        assert_eq!(b.guard.info().host, "H2");

        // Old guard's heartbeat sees the lock is lost; its Drop leaves B's lock alone.
        assert!(matches!(guard.heartbeat(&clock), Err(LockError::Lost)));
        assert!(!guard.is_held().unwrap());
        drop(guard);
        assert!(m.join(LOCK_FILE_NAME).exists());
        assert!(b.guard.is_held().unwrap());

        // Dropping the owner releases it.
        drop(b.guard);
        assert!(!m.join(LOCK_FILE_NAME).exists());
        let c = acquire_lock(&m, "H", me, &clock).unwrap();
        assert!(!c.replaced_stale);
        c.guard.release();
        assert!(files_in(&m).is_empty());
    }

    #[test]
    fn lock_drop_when_file_already_gone() {
        let t = mk_root();
        let clock = FakeClock::new();
        let a = acquire_lock(t.path(), "H", Uuid::new_v4(), &clock).unwrap();
        fs::remove_file(t.path().join(LOCK_FILE_NAME)).unwrap();
        drop(a.guard); // must not panic
        assert!(files_in(t.path()).is_empty());
    }

    #[test]
    fn heartbeat_never_overwrites_a_foreign_lock() {
        let t = mk_root();
        let clock = FakeClock::new();
        let mut g = acquire_lock(t.path(), "H", Uuid::new_v4(), &clock)
            .unwrap()
            .guard;
        let other = foreign_lock(clock.now());
        write_lock(t.path(), &other);
        let before = fs::read(t.path().join(LOCK_FILE_NAME)).unwrap();
        assert!(matches!(g.heartbeat(&clock), Err(LockError::Lost)));
        assert_eq!(fs::read(t.path().join(LOCK_FILE_NAME)).unwrap(), before);
        drop(g);
        assert_eq!(fs::read(t.path().join(LOCK_FILE_NAME)).unwrap(), before);
        assert_eq!(files_in(t.path()), vec![LOCK_FILE_NAME]);
    }

    #[test]
    fn corrupt_fresh_lock_is_held_not_replaced() {
        let t = mk_root();
        fs::write(t.path().join(LOCK_FILE_NAME), "").unwrap();
        let clock = FakeClock::new();
        assert!(matches!(
            acquire_lock(t.path(), "H", Uuid::new_v4(), &clock),
            Err(LockError::Held(_))
        ));
        assert_eq!(fs::read(t.path().join(LOCK_FILE_NAME)).unwrap(), b"");
    }

    #[test]
    fn old_unparseable_lock_is_replaced() {
        for content in ["", "{garbage", r#"{"format":99}"#] {
            let t = mk_root();
            let p = t.path().join(LOCK_FILE_NAME);
            fs::write(&p, content).unwrap();
            let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::now() - StdDuration::from_secs(11 * 60))
                .unwrap();
            drop(f);
            let a = acquire_lock(t.path(), "H", Uuid::new_v4(), &FakeClock::new()).unwrap();
            assert!(a.replaced_stale, "{content:?}");
            assert!(a.guard.is_held().unwrap());
            drop(a);
            assert!(files_in(t.path()).is_empty());
        }
    }

    #[test]
    fn foreign_lock_with_future_heartbeat() {
        let t = mk_root();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();
        // 9 minutes ahead: still honoured.
        write_lock(t.path(), &foreign_lock(clock.now() + Duration::minutes(9)));
        assert!(matches!(
            acquire_lock(t.path(), "H", me, &clock),
            Err(LockError::Held(_))
        ));
        // More than 10 minutes ahead: broken clock, stale.
        write_lock(t.path(), &foreign_lock(clock.now() + Duration::minutes(11)));
        let a = acquire_lock(t.path(), "H", me, &clock).unwrap();
        assert!(a.replaced_stale);
    }

    #[test]
    fn same_pc_dead_pid_is_replaced_immediately() {
        let t = mk_root();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();
        let mut info = LockInfo::new("H", me, clock.now());
        info.pid = dead_pid();
        info.pid_started = Some(1);
        write_lock(t.path(), &info);
        let a = acquire_lock(t.path(), "H", me, &clock).unwrap();
        assert!(a.replaced_stale);
        drop(a);

        // The same lock seen from another PC is still honoured (fresh heartbeat).
        write_lock(t.path(), &info);
        assert!(matches!(
            acquire_lock(t.path(), "H", Uuid::new_v4(), &clock),
            Err(LockError::Held(_))
        ));
        assert!(matches!(
            acquire_lock(t.path(), "other-host", me, &clock),
            Err(LockError::Held(_))
        ));
    }

    #[test]
    fn same_pc_live_pid_is_honoured_and_reused_pid_is_not() {
        let t = mk_root();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();
        let mut child = live_child();
        let pid = child.id();
        let mut info = LockInfo::new("H", me, clock.now() - Duration::hours(1));
        info.pid = pid;
        info.pid_started = match query_process(pid) {
            ProcState::Alive { started } => started,
            s => panic!("{s:?}"),
        };
        write_lock(t.path(), &info);
        if info.pid_started.is_some() {
            // Same process, still running: honoured even with an old heartbeat.
            assert!(matches!(
                acquire_lock(t.path(), "H", me, &clock),
                Err(LockError::Held(_))
            ));
            // Same pid but another start time: reused pid, stale.
            info.pid_started = info.pid_started.map(|s| s ^ 1);
            write_lock(t.path(), &info);
            assert!(
                acquire_lock(t.path(), "H", me, &clock)
                    .unwrap()
                    .replaced_stale
            );
        } else {
            // No start time available: the heartbeat rule applies.
            assert!(
                acquire_lock(t.path(), "H", me, &clock)
                    .unwrap()
                    .replaced_stale
            );
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn own_pid_lock_not_held_by_us_is_stale() {
        let t = mk_root();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();
        // Written by an earlier process that had our pid (or leaked): not live here.
        write_lock(t.path(), &LockInfo::new("H", me, clock.now()));
        let a = acquire_lock(t.path(), "H", me, &clock).unwrap();
        assert!(a.replaced_stale);
        // Our live lock is honoured.
        assert!(matches!(
            acquire_lock(t.path(), "H", me, &clock),
            Err(LockError::Held(_))
        ));
    }

    #[test]
    fn stale_takeover_mutex_is_broken() {
        let t = mk_root();
        let clock = FakeClock::new();
        let me = Uuid::new_v4();
        write_lock(t.path(), &foreign_lock(clock.now() - Duration::hours(1)));
        // A take-over mutex left by a crashed process on another PC.
        let tk = foreign_lock(clock.now() - Duration::minutes(5));
        fs::write(
            t.path().join(LOCK_TAKEOVER_FILE_NAME),
            serde_json::to_vec(&tk).unwrap(),
        )
        .unwrap();
        let a = acquire_lock(t.path(), "H", me, &clock).unwrap();
        assert!(a.replaced_stale);
        assert_eq!(files_in(t.path()), vec![LOCK_FILE_NAME]);
    }

    /// Many contenders replacing the same stale lock: at most one may hold it.
    #[test]
    fn concurrent_stale_replacement_has_at_most_one_holder() {
        const THREADS: usize = 8;
        const ITERATIONS: usize = 150;
        let t = mk_root();
        let dir = Arc::new(t.path().to_path_buf());
        let shared_owner = Uuid::new_v4();
        let mut total_winners = 0;
        for iter in 0..ITERATIONS {
            write_lock(&dir, &foreign_lock(SystemClock.now() - Duration::hours(1)));
            let barrier = Arc::new(Barrier::new(THREADS));
            let done = Arc::new(Barrier::new(THREADS));
            let holders = Arc::new(AtomicUsize::new(0));
            let handles: Vec<_> = (0..THREADS)
                .map(|i| {
                    let (dir, barrier, done, holders) =
                        (dir.clone(), barrier.clone(), done.clone(), holders.clone());
                    std::thread::spawn(move || {
                        // Even iterations: all contenders are this PC (pid-based rules);
                        // odd: each is a different PC (heartbeat rule).
                        let (host, owner) = if iter % 2 == 0 {
                            ("H".to_string(), shared_owner)
                        } else {
                            (format!("H{i}"), Uuid::new_v4())
                        };
                        barrier.wait();
                        let r = acquire_lock(&dir, &host, owner, &SystemClock);
                        if let Ok(a) = &r {
                            holders.fetch_add(1, Ordering::SeqCst);
                            assert!(a.guard.is_held().unwrap());
                        } else if let Err(e) = &r {
                            assert!(matches!(e, LockError::Held(_) | LockError::Busy), "{e:?}");
                        }
                        // Keep holding until every contender has finished trying.
                        done.wait();
                        r.is_ok()
                    })
                })
                .collect();
            let wins = handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|w| *w)
                .count();
            assert!(wins <= 1, "iteration {iter}: {wins} holders");
            assert_eq!(holders.load(Ordering::SeqCst), wins);
            total_winners += wins;
            assert!(
                !dir.join(LOCK_FILE_NAME).exists(),
                "iteration {iter}: lock not released"
            );
            assert!(files_in(&dir).is_empty(), "{:?}", files_in(&dir));
        }
        assert!(total_winners > ITERATIONS / 2, "{total_winners}");
    }

    // ------------------------------------------------------------ case probe

    #[test]
    fn case_probe_cleans_up() {
        let t = mk_root();
        let r = probe_case_sensitive(t.path()).unwrap();
        // NTFS and default APFS are case-insensitive.
        #[cfg(any(windows, target_os = "macos"))]
        assert!(!r);
        let _: bool = r;
        assert!(files_in(t.path()).is_empty());
    }
}
