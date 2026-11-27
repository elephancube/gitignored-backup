//! Small file-system facts the orchestrator needs (spec 9 / 11.5).
//!
//! Plain OS calls, no networking: `GetDiskFreeSpaceExW` on Windows (with a
//! verbatim `\\?\` path, so long paths and UNC shares work), `statfs` on macOS
//! (64-bit block counts) and `statvfs` on other Unix systems.

use std::path::Path;

/// Bytes available to this user on the volume holding `path`, or `None` when
/// the OS cannot tell (the run then proceeds without the free-space check,
/// spec 11.5). `path` must exist.
pub fn free_space(path: &Path) -> Option<u64> {
    imp::free_space(path)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    pub(super) fn free_space(path: &Path) -> Option<u64> {
        // `\\?\C:\...` or `\\?\UNC\server\share\...`: no MAX_PATH limit.
        let full = crate::dest::verbatim_path(path);
        let mut wide: Vec<u16> = full.as_os_str().encode_wide().collect();
        // A UNC directory name must end with a backslash; it does no harm on
        // a drive path either.
        if wide.last() != Some(&u16::from(b'\\')) {
            wide.push(u16::from(b'\\'));
        }
        wide.push(0);
        let mut available: u64 = 0;
        // SAFETY: `wide` is NUL-terminated and outlives the call; the output
        // pointer is valid; the two optional outputs are null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(available)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub(super) fn free_space(path: &Path) -> Option<u64> {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statfs` is plain old data; `c` is NUL-terminated. Its
        // `f_bavail` is 64-bit (statvfs's block counts are 32-bit on macOS and
        // truncate on large volumes).
        unsafe {
            let mut st: libc::statfs = std::mem::zeroed();
            if libc::statfs(c.as_ptr(), &mut st) != 0 {
                return None;
            }
            #[allow(clippy::unnecessary_cast)]
            let avail = (st.f_bavail as u64).checked_mul(st.f_bsize as u64);
            avail
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub(super) fn free_space(path: &Path) -> Option<u64> {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statvfs` is plain old data; `c` is NUL-terminated.
        unsafe {
            let mut st: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut st) != 0 {
                return None;
            }
            #[allow(clippy::unnecessary_cast)]
            let avail = (st.f_bavail as u64).checked_mul(st.f_frsize as u64);
            avail
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::path::Path;

    pub(super) fn free_space(_path: &Path) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_of_temp_dir_is_known() {
        let d = tempfile::tempdir().unwrap();
        let free = free_space(d.path());
        assert!(free.is_some_and(|f| f > 0), "{free:?}");
    }

    #[test]
    fn free_space_of_a_long_path_is_known() {
        let d = tempfile::tempdir().unwrap();
        let mut p = d.path().to_path_buf();
        for i in 0..12 {
            p.push(format!("segment_{i:02}_xxxxxxxxxxxxxxxxxxxxxxxx"));
        }
        assert!(p.as_os_str().len() > 260);
        std::fs::create_dir_all(crate::dest::verbatim_path(&p)).unwrap();
        let free = free_space(&p);
        assert!(free.is_some_and(|f| f > 0), "{free:?}");
    }

    #[test]
    fn free_space_of_missing_path_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(free_space(&d.path().join("missing").join("deeper")), None);
    }
}
