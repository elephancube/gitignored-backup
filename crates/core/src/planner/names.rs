//! Name rules used by the planner: Windows-invalid names (spec 11.8) and the
//! layout of `versions/` and `deleted/` (spec 11.7).

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::dest::is_windows_reserved_name;

/// Suffix of encrypted files at the destination (spec 11.4 / 11.13).
pub const ENCRYPTED_SUFFIX: &str = ".age";
/// Folder of old versions, relative to the management folder.
pub const VERSIONS_DIR: &str = "versions";
/// Folder of files moved away in sync mode, relative to the management folder.
pub const DELETED_DIR: &str = "deleted";

/// Why a name cannot be used on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowsNameProblem {
    /// One of `< > : " | ? *` (or `\`, or a control character).
    InvalidCharacter,
    /// Ends with `.` or a space (Windows strips them).
    TrailingDotOrSpace,
    /// `CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, also with an
    /// extension (`nul.txt`).
    ReservedName,
}

/// Problem of one path segment on Windows, if any.
pub fn windows_name_problem(segment: &str) -> Option<WindowsNameProblem> {
    if segment
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\') || c < ' ')
    {
        return Some(WindowsNameProblem::InvalidCharacter);
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Some(WindowsNameProblem::TrailingDotOrSpace);
    }
    if is_windows_reserved_name(segment) {
        return Some(WindowsNameProblem::ReservedName);
    }
    None
}

/// The first segment of a `/`-separated path that cannot be used on Windows.
pub fn first_windows_name_problem(path: &str) -> Option<(String, WindowsNameProblem)> {
    path.split('/')
        .find_map(|seg| windows_name_problem(seg).map(|p| (seg.to_string(), p)))
}

/// `YYYYMMDD-HHMMSS` (file names in `versions/`), in the offset of `t`.
pub fn version_stamp(t: OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// `YYYY-MM-DD_HHMMSS` (run folders in `deleted/`), in the offset of `t`.
pub fn deleted_stamp(t: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// Extension of the last segment, with its dot (`local.json` -> `.json`,
/// `a.tar.gz` -> `.gz`, `x.env.age` -> `.age`). A leading dot is not an
/// extension: `.env` -> `""`, `.env.local` -> `.local`.
pub fn extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i..],
    }
}

/// Where an old copy goes (spec 11.7), relative to the management folder:
/// `versions/<path>/<YYYYMMDD-HHMMSS><ext>`. `path` is the NFC source path;
/// the extension is taken from `stored_name` (the file actually moved), so an
/// encrypted copy keeps `.age`. If the name is already taken (same second),
/// the copier appends `-2`, `-3`, ... before the extension at run time
/// (never replacing). Pruning only touches such stamp-named files directly
/// inside `versions/<path>/`.
pub fn version_path(path: &str, stored_name: &str, t: OffsetDateTime) -> String {
    format!(
        "{VERSIONS_DIR}/{path}/{}{}",
        version_stamp(t),
        extension(stored_name)
    )
}

/// Where a file goes in sync mode (spec 11.7), relative to the management
/// folder: `deleted/<YYYY-MM-DD_HHMMSS>/<stored_name>`. The stored name (not
/// the source path) is used because that is the file being moved; an
/// encrypted copy keeps `.age`. The move never replaces: if the name exists
/// (two runs in the same second), the copier appends `-2`, `-3`, ... before
/// the extension, as for versions.
pub fn deleted_path(stored_name: &str, run_started_at: OffsetDateTime) -> String {
    format!(
        "{DELETED_DIR}/{}/{stored_name}",
        deleted_stamp(run_started_at)
    )
}

/// Conservative size of `size` plaintext bytes once stored (age adds a header
/// and a 16-byte tag per 64 KiB chunk). Used for the free-space check only.
pub fn estimated_stored_size(size: u64, encrypted: bool) -> u64 {
    if encrypted {
        size.saturating_add(16u64.saturating_mul(size / 65_536 + 1))
            .saturating_add(1024)
    } else {
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> OffsetDateTime {
        time::PrimitiveDateTime::new(
            time::Date::from_calendar_date(2026, time::Month::November, 26).unwrap(),
            time::Time::from_hms(8, 30, 0).unwrap(),
        )
        .assume_utc()
    }

    #[test]
    fn version_and_deleted_formats() {
        assert_eq!(
            version_path("config/local.json", "config/local.json", t()),
            "versions/config/local.json/20261126-083000.json"
        );
        assert_eq!(
            version_path(".env", ".env.age", t()),
            "versions/.env/20261126-083000.age"
        );
        assert_eq!(
            version_path(".env", ".env", t()),
            "versions/.env/20261126-083000"
        );
        assert_eq!(
            deleted_path("config/local.json", t()),
            "deleted/2026-11-26_083000/config/local.json"
        );
        assert_eq!(deleted_stamp(t()), "2026-11-26_083000");
        assert_eq!(version_stamp(t()), "20261126-083000");
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("a/b/local.json"), ".json");
        assert_eq!(extension("a.tar.gz"), ".gz");
        assert_eq!(extension(".env"), "");
        assert_eq!(extension(".env.local"), ".local");
        assert_eq!(extension("dir.d/Makefile"), "");
    }

    #[test]
    fn windows_names() {
        use WindowsNameProblem::*;
        for (seg, want) in [
            ("a<b", Some(InvalidCharacter)),
            ("a>b", Some(InvalidCharacter)),
            ("a:b", Some(InvalidCharacter)),
            ("a\"b", Some(InvalidCharacter)),
            ("a|b", Some(InvalidCharacter)),
            ("a?b", Some(InvalidCharacter)),
            ("a*b", Some(InvalidCharacter)),
            ("a\u{1}b", Some(InvalidCharacter)),
            ("trail.", Some(TrailingDotOrSpace)),
            ("trail ", Some(TrailingDotOrSpace)),
            ("CON", Some(ReservedName)),
            ("nul.txt", Some(ReservedName)),
            ("Com1.log", Some(ReservedName)),
            ("lpt9", Some(ReservedName)),
            ("console", None),
            ("normal.txt", None),
            (".env", None),
        ] {
            assert_eq!(windows_name_problem(seg), want, "{seg:?}");
        }
        assert_eq!(
            first_windows_name_problem("ok/aux.txt/x"),
            Some(("aux.txt".into(), ReservedName))
        );
        assert_eq!(first_windows_name_problem("ok/fine"), None);
    }

    #[test]
    fn encrypted_size_is_not_smaller() {
        for s in [0u64, 1, 65_535, 65_536, 10_000_000] {
            assert!(estimated_stored_size(s, true) > s);
            assert_eq!(estimated_stored_size(s, false), s);
        }
        assert_eq!(estimated_stored_size(u64::MAX, true), u64::MAX);
    }
}
