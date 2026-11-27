//! Reading logs back. A crash can leave the last line cut off (or the file
//! without `run_end`); readers skip what they cannot parse.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::{Envelope, LOG_VERSION, LogBody, RunEnd, RunStart};

/// Bytes at the end of a log searched for `run_end` by [`read_summary`].
const TAIL_BYTES: u64 = 64 * 1024;

/// All readable lines of a log.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReadLog {
    pub lines: Vec<LogBody>,
    /// Lines that were not understood (cut off, unknown type, newer format).
    pub skipped_lines: usize,
}

fn parse_line(bytes: &[u8]) -> Option<LogBody> {
    let s = String::from_utf8_lossy(bytes);
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let env: Envelope = serde_json::from_str(s).ok()?;
    (env.v <= LOG_VERSION).then_some(env.body)
}

/// Read every line of a `.jsonl` log, tolerating a truncated last line.
pub fn read_lines(path: &Path) -> io::Result<ReadLog> {
    let mut r = BufReader::new(File::open(path)?);
    let mut out = ReadLog::default();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match parse_line(&buf) {
            Some(b) => out.lines.push(b),
            None => out.skipped_lines += 1,
        }
    }
    Ok(out)
}

/// First and last line of a log: what the dashboard needs.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub start: RunStart,
    /// `None`: the run has no end line (crash, or still running).
    pub end: Option<RunEnd>,
}

/// Read `run_start` and `run_end` only (the end is looked for in the last
/// 64 KB), so that a large log is not read as a whole. `Ok(None)` when the
/// file has no readable `run_start` line.
pub fn read_summary(path: &Path) -> io::Result<Option<RunSummary>> {
    let mut f = File::open(path)?;
    let mut first = Vec::new();
    BufReader::new(&mut f).read_until(b'\n', &mut first)?;
    let Some(LogBody::RunStart(start)) = parse_line(&first) else {
        return Ok(None);
    };

    let len = f.metadata()?.len();
    let from = len.saturating_sub(TAIL_BYTES);
    f.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    f.take(TAIL_BYTES).read_to_end(&mut tail)?;
    let mut end = None;
    // The first line of the window may be cut off in the middle; it simply
    // does not parse.
    for line in tail.split(|b| *b == b'\n').rev() {
        if let Some(LogBody::RunEnd(e)) = parse_line(line) {
            end = Some(e);
            break;
        }
    }
    Ok(Some(RunSummary { start, end }))
}
