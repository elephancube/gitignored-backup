//! Local time zone access and local wall-clock to instant resolution.
//!
//! The scheduler works in the PC's local wall-clock time (11.11). The UTC
//! offset of the PC at a given instant comes from a [`TzProvider`]:
//!
//! - [`FixedTz`]: a constant offset (tests, or an app that only knows "now").
//! - [`FnTz`]: a closure supplied by the caller (the app resolves the offset
//!   with an OS call it trusts).
//! - [`SystemTz`]: the OS time zone rules. Not `time`'s local-offset feature:
//!   it refuses to work on Unix once the process has more than one thread,
//!   and the app is multi-threaded from the start. `SystemTz` calls the OS
//!   directly: `localtime_r` on macOS (thread-safe as long as nobody calls
//!   `setenv("TZ")` concurrently, which this app never does) and
//!   `SystemTimeToTzSpecificLocalTime` on Windows (applies the current
//!   zone's rules to the requested instant, so past and future DST changes
//!   resolve). When the OS call fails it falls back to UTC.

use time::{Duration, OffsetDateTime, PrimitiveDateTime, UtcOffset};

/// Gives the UTC offset of the PC's time zone at an instant.
pub trait TzProvider {
    fn offset_at(&self, instant: OffsetDateTime) -> UtcOffset;
}

/// A constant offset.
#[derive(Debug, Clone, Copy)]
pub struct FixedTz(pub UtcOffset);

impl TzProvider for FixedTz {
    fn offset_at(&self, _instant: OffsetDateTime) -> UtcOffset {
        self.0
    }
}

/// An offset computed by a caller-supplied function.
pub struct FnTz<F>(pub F);

impl<F: Fn(OffsetDateTime) -> UtcOffset> TzProvider for FnTz<F> {
    fn offset_at(&self, instant: OffsetDateTime) -> UtcOffset {
        (self.0)(instant)
    }
}

/// The OS time zone (see the module docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemTz;

impl TzProvider for SystemTz {
    fn offset_at(&self, instant: OffsetDateTime) -> UtcOffset {
        system_offset(instant).unwrap_or(UtcOffset::UTC)
    }
}

#[cfg(unix)]
fn system_offset(instant: OffsetDateTime) -> Option<UtcOffset> {
    let t = libc::time_t::try_from(instant.unix_timestamp()).ok()?;
    // SAFETY: `tm` is plain data; `localtime_r` only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::localtime_r(&t, &mut tm) };
    if r.is_null() {
        return None;
    }
    UtcOffset::from_whole_seconds(i32::try_from(tm.tm_gmtoff).ok()?).ok()
}

#[cfg(windows)]
fn system_offset(instant: OffsetDateTime) -> Option<UtcOffset> {
    use time::Date;
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    // Whole seconds only: the OS call has no sub-second input and a
    // fractional instant must give the same offset as its whole second.
    let u = instant
        .to_offset(UtcOffset::UTC)
        .replace_nanosecond(0)
        .ok()?;
    if !(1601..=30000).contains(&u.year()) {
        return None;
    }
    let st = SYSTEMTIME {
        wYear: u.year() as u16,
        wMonth: u8::from(u.month()) as u16,
        wDayOfWeek: 0,
        wDay: u16::from(u.day()),
        wHour: u16::from(u.hour()),
        wMinute: u16::from(u.minute()),
        wSecond: u16::from(u.second()),
        wMilliseconds: 0,
    };
    // SAFETY: plain data; a null zone means "the current time zone".
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    if unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut local) } == 0 {
        return None;
    }
    let date = Date::from_calendar_date(
        i32::from(local.wYear),
        time::Month::try_from(u8::try_from(local.wMonth).ok()?).ok()?,
        u8::try_from(local.wDay).ok()?,
    )
    .ok()?;
    let local_dt = PrimitiveDateTime::new(
        date,
        time::Time::from_hms(
            u8::try_from(local.wHour).ok()?,
            u8::try_from(local.wMinute).ok()?,
            u8::try_from(local.wSecond).ok()?,
        )
        .ok()?,
    );
    let secs = (local_dt - PrimitiveDateTime::new(u.date(), u.time())).whole_seconds();
    UtcOffset::from_whole_seconds(i32::try_from(secs).ok()?).ok()
}

#[cfg(not(any(unix, windows)))]
fn system_offset(_instant: OffsetDateTime) -> Option<UtcOffset> {
    None
}

/// The local wall-clock reading of `instant`.
pub fn to_local(instant: OffsetDateTime, tz: &dyn TzProvider) -> PrimitiveDateTime {
    let local = instant.to_offset(tz.offset_at(instant));
    PrimitiveDateTime::new(local.date(), local.time())
}

/// The instant of a local wall-clock time, expressed in the offset in force
/// then.
///
/// - Normal time: that instant.
/// - A repeated time (clocks went back): the **first** occurrence, so a
///   schedule runs once.
/// - A time that does not exist (clocks went forward): the instant of the
///   change, i.e. the next valid local time (11.11).
///
/// `None` only when the arithmetic leaves the supported date range.
pub fn resolve_local(local: PrimitiveDateTime, tz: &dyn TzProvider) -> Option<OffsetDateTime> {
    let base = local.assume_utc();
    let before = tz.offset_at(base.checked_sub(Duration::days(1))?);
    let after = tz.offset_at(base.checked_add(Duration::days(1))?);
    let mut best: Option<OffsetDateTime> = None;
    for off in [before, after] {
        let candidate = local.assume_offset(off);
        if tz.offset_at(candidate) == off && best.is_none_or(|b| candidate < b) {
            best = Some(candidate);
        }
    }
    let instant = match best {
        Some(i) => i,
        None => {
            // A gap: find the first instant whose offset differs from the one
            // before it. `lo` is at the old offset, `hi` at the new one.
            let mut lo = local.assume_offset(after);
            let mut hi = local.assume_offset(before);
            if lo > hi {
                std::mem::swap(&mut lo, &mut hi);
            }
            let lo_off = tz.offset_at(lo);
            while (hi - lo) > Duration::seconds(1) {
                // Whole seconds, so no provider ever sees a fractional instant.
                let mid = lo + Duration::seconds((hi - lo).whole_seconds() / 2);
                if tz.offset_at(mid) == lo_off {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            hi
        }
    };
    Some(instant.to_offset(tz.offset_at(instant)))
}
