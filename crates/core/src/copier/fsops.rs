//! Platform-specific file operations used by the copier.
//!
//! - [`rename_noreplace`]: Windows `MoveFileExW` without
//!   `MOVEFILE_REPLACE_EXISTING` (and without `MOVEFILE_COPY_ALLOWED`); macOS
//!   `renamex_np(RENAME_EXCL)`. Where the volume does not support an
//!   exclusive rename (some SMB / FAT volumes on macOS; any other Unix), a
//!   hard link + unlink is used, which also never replaces. On a volume that
//!   has neither, the target name is first reserved with an exclusive create
//!   (`create_new`, `O_EXCL`) of an empty placeholder, and the file is then
//!   renamed over that placeholder (which is ours), so another file appearing
//!   at the name is never replaced.
//! - Windows read-only attribute handling (`clear_readonly`, `set_readonly`).
//! - [`remove_file_force`]: removes a file even if it is read-only on Windows.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::dest::{TEMP_SUFFIX, retry_sharing};

/// Rename `from` to `to`, failing with `ErrorKind::AlreadyExists` when `to`
/// exists. Never replaces an existing file.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match native_rename_noreplace(from, to) {
        Err(e) if e.kind() == io::ErrorKind::Unsupported => link_rename(from, to),
        r => r,
    }
}

#[cfg(windows)]
fn native_rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated UTF-16 strings that live until
    // the call returns. Flags 0: no MOVEFILE_REPLACE_EXISTING (the call fails
    // with ERROR_ALREADY_EXISTS if `to` exists) and no MOVEFILE_COPY_ALLOWED.
    let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn native_rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let f = CString::new(from.as_os_str().as_bytes())?;
    let t = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are valid NUL-terminated C strings for the whole call.
    let r = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // The volume does not support RENAME_EXCL.
        Some(libc::ENOTSUP) | Some(libc::EINVAL) => {
            Err(io::Error::new(io::ErrorKind::Unsupported, e))
        }
        _ => Err(e),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn native_rename_noreplace(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// No-replace rename via a hard link (fails if `to` exists), then removing
/// `from`. Falls back to [`placeholder_rename`] when the volume has no hard
/// links.
pub(super) fn link_rename(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => match fs::remove_file(from) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Undo: `to` is a second name of the same file.
                let _ = fs::remove_file(to);
                Err(e)
            }
        },
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
            ) =>
        {
            Err(e)
        }
        Err(_) => placeholder_rename(from, to),
    }
}

/// No-replace rename without exclusive rename or hard links: reserve `to` by
/// creating an empty placeholder with `create_new` (fails with
/// `AlreadyExists` if anything is there), then rename `from` over our own
/// placeholder. On failure the placeholder is removed if it is still empty.
pub(super) fn placeholder_rename(from: &Path, to: &Path) -> io::Result<()> {
    // Do not leave a placeholder behind for a source that is gone.
    fs::symlink_metadata(from)?;
    let placeholder = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    drop(placeholder);
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Ok(m) = fs::symlink_metadata(to)
                && m.is_file()
                && m.len() == 0
            {
                let _ = fs::remove_file(to);
            }
            Err(e)
        }
    }
}

/// Windows: clear the read-only attribute of `path` if set. Returns whether it
/// was set. Other platforms: no-op (permission bits do not block renames or
/// deletion there).
pub(super) fn clear_readonly(path: &Path) -> io::Result<bool> {
    #[cfg(windows)]
    {
        let md = fs::symlink_metadata(path)?;
        let mut p = md.permissions();
        if p.readonly() {
            // Windows only: this clears FILE_ATTRIBUTE_READONLY.
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            fs::set_permissions(path, p)?;
            return Ok(true);
        }
        Ok(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Windows: set the read-only attribute. Other platforms: no-op (the Unix
/// mode bits are applied to the temp file instead).
pub(super) fn set_readonly(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut p = fs::symlink_metadata(path)?.permissions();
        p.set_readonly(true);
        fs::set_permissions(path, p)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Remove a file (clearing the Windows read-only attribute first), retrying
/// briefly on sharing violations. A missing file is fine.
pub(crate) fn remove_file_force(path: &Path) -> io::Result<()> {
    match clear_readonly(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    match retry_sharing(Duration::from_millis(500), || fs::remove_file(path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// Longest part of the final name kept in a temp name, so that
/// `.<name>.<32 hex>.gbtmp` stays below the 255-unit name limit.
const TEMP_NAME_KEEP_BYTES: usize = 200;

/// `.<name>.<uuid>.gbtmp` for the final name `name` (spec 11.5). Long names
/// are shortened (at a character boundary) so the temp name stays valid.
pub(crate) fn temp_name_for(name: &str) -> String {
    let mut end = name.len().min(TEMP_NAME_KEEP_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        ".{}.{}{TEMP_SUFFIX}",
        &name[..end],
        uuid::Uuid::new_v4().simple()
    )
}

/// Suffix of the aside copy of an in-place update.
const ASIDE_SUFFIX: &str = ".aside";

/// `.<name>.<uuid>.aside.gbtmp`: where an in-place update moves the current
/// copy of `name` while the new one is renamed in. Long names are shortened
/// like [`temp_name_for`]. The planner rejects such source names (they look
/// like temp files), so no backed-up file has this form.
pub(super) fn aside_name_for(name: &str) -> String {
    let mut end = name.len().min(TEMP_NAME_KEEP_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        ".{}.{}{ASIDE_SUFFIX}{TEMP_SUFFIX}",
        &name[..end],
        uuid::Uuid::new_v4().simple()
    )
}

/// For an aside name made by [`aside_name_for`], the original name it was
/// moved away from (shortened if the name was long).
pub(super) fn aside_original_name(name: &str) -> Option<&str> {
    let inner = name
        .strip_prefix('.')?
        .strip_suffix(TEMP_SUFFIX)?
        .strip_suffix(ASIDE_SUFFIX)?;
    let (stem, id) = inner.rsplit_once('.')?;
    (!stem.is_empty() && is_hex32(id)).then_some(stem)
}

fn is_hex32(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True only for names this copier creates: `.` + non-empty name + `.` + 32
/// lowercase hex digits + `.gbtmp`.
pub(super) fn is_copier_temp_name(name: &str) -> bool {
    let Some(inner) = name
        .strip_prefix('.')
        .and_then(|s| s.strip_suffix(TEMP_SUFFIX))
    else {
        return false;
    };
    let Some((stem, id)) = inner.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
