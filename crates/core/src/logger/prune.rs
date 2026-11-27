//! Log retention (spec ch.6: default 90 days).
//!
//! Only files whose name matches our exact pattern are ever deleted:
//! `YYYY-MM-DD_HHMMSS.{jsonl,log}` for local logs and
//! `YYYY-MM-DD_HHMMSS_<PC name>.{jsonl,log}` for destination logs, plus
//! leftover temp files of those (`.<name>.<uuid>.gbtmp`). The age comes from
//! the time in the file name, not from the file's modification time (copies
//! and syncs change that).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time};

use super::{TEMP_SUFFIX, sanitize_pc_name};

/// What a prune removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: Vec<PathBuf>,
    /// Files that could not be removed (the next prune tries again).
    pub failed: Vec<(PathBuf, String)>,
}

/// Delete local logs older than `retention_days` from `dir`
/// (`<app_config_dir>/logs/<setting id>`). `retention_days == 0` deletes
/// nothing (the settings validation does not allow 0; this keeps a bad value
/// from wiping the history). A missing `dir` is fine.
pub fn prune_local_logs(
    dir: &Path,
    now: OffsetDateTime,
    retention_days: u32,
) -> io::Result<PruneReport> {
    prune(dir, now, retention_days, None)
}

/// Delete destination logs of **this PC** older than `retention_days` from
/// `dir` (`.gitignored-backup/logs`).
///
/// Other PCs' files are never touched: the destination is shared, each PC has
/// its own retention setting, and the files are the record of "which PC saved
/// when" (ch.6), so a PC must only expire what it wrote. A file belongs to
/// this PC when the text after the timestamp is exactly `_<PC name>`
/// (sanitized), so `PC-A` does not match `OLD_PC-A`.
pub fn prune_dest_logs(
    dir: &Path,
    host: &str,
    now: OffsetDateTime,
    retention_days: u32,
) -> io::Result<PruneReport> {
    let pc = sanitize_pc_name(host);
    prune(dir, now, retention_days, Some(&pc))
}

fn prune(
    dir: &Path,
    now: OffsetDateTime,
    retention_days: u32,
    pc: Option<&str>,
) -> io::Result<PruneReport> {
    let mut report = PruneReport::default();
    if retention_days == 0 {
        return Ok(report);
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e),
    };
    let now_local = PrimitiveDateTime::new(now.date(), now.time());
    let cutoff = now_local - Duration::days(i64::from(retention_days));
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(t) = parse_log_name(name, pc) else {
            continue;
        };
        if t >= cutoff {
            continue;
        }
        // Never follow links; only plain files.
        match entry.file_type() {
            Ok(ft) if ft.is_file() => {}
            _ => continue,
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => report.removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => report.failed.push((path, e.to_string())),
        }
    }
    report.removed.sort();
    Ok(report)
}

/// Timestamp of a file name of ours; `None` for anything else.
/// `pc`: `None` for local names, `Some(sanitized name)` for destination names.
pub(super) fn parse_log_name(name: &str, pc: Option<&str>) -> Option<PrimitiveDateTime> {
    // Leftover temp file: `.<name>.<32 hex>.gbtmp`
    let name = if let Some(inner) = name.strip_prefix('.') {
        let inner = inner.strip_suffix(TEMP_SUFFIX)?;
        let (rest, hex) = inner.rsplit_once('.')?;
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        rest
    } else {
        name
    };
    let stem = name
        .strip_suffix(".jsonl")
        .or_else(|| name.strip_suffix(".log"))?;
    let b = stem.as_bytes();
    if b.len() < 17 || !stem.is_char_boundary(17) {
        return None;
    }
    let (stamp, rest) = stem.split_at(17);
    let sb = stamp.as_bytes();
    let digits = |r: std::ops::Range<usize>| sb[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4)
        && sb[4] == b'-'
        && digits(5..7)
        && sb[7] == b'-'
        && digits(8..10)
        && sb[10] == b'_'
        && digits(11..17))
    {
        return None;
    }
    match pc {
        None if !rest.is_empty() => return None,
        Some(pc) if rest.strip_prefix('_') != Some(pc) => return None,
        _ => {}
    }
    let n = |r: std::ops::Range<usize>| stamp[r].parse::<u32>().ok();
    let date = Date::from_calendar_date(
        i32::try_from(n(0..4)?).ok()?,
        Month::try_from(u8::try_from(n(5..7)?).ok()?).ok()?,
        u8::try_from(n(8..10)?).ok()?,
    )
    .ok()?;
    let time = Time::from_hms(
        u8::try_from(n(11..13)?).ok()?,
        u8::try_from(n(13..15)?).ok()?,
        u8::try_from(n(15..17)?).ok()?,
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, time))
}
