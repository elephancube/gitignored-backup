//! Text rendering of log lines (spec ch.6 sample), English or Japanese.
//!
//! The text log is derived from the same events as the JSON Lines file. Only
//! fixed words are translated; paths and error details are written as they
//! are (with control characters escaped, so that a file name cannot forge a
//! log line).

use time::OffsetDateTime;

use super::{FileLine, FileOp, LogBody, LogStatus, RunEnd, RunStart, WarningLine};
use crate::config::Language;
use crate::planner::{Mode, Trigger};

/// Fixed words of one language.
struct Msgs {
    start: &'static str,
    end: &'static str,
    setting: &'static str,
    mode: &'static str,
    trigger: &'static str,
    pc: &'static str,
    source: &'static str,
    destination: &'static str,
    added: &'static str,
    updated: &'static str,
    deleted: &'static str,
    errors: &'static str,
    total: &'static str,
    duration: &'static str,
    cancelled: &'static str,
    fatal: &'static str,
    refused: &'static str,
    not_run: &'static str,
    mode_sync: &'static str,
    mode_overwrite: &'static str,
    trig_manual: &'static str,
    trig_schedule: &'static str,
    trig_startup: &'static str,
    trig_watch: &'static str,
    st_success: &'static str,
    st_partial: &'static str,
    st_failed: &'static str,
    st_cancelled: &'static str,
    st_skipped: &'static str,
    op_add: &'static str,
    op_update: &'static str,
    op_refresh: &'static str,
    op_create_dir: &'static str,
    op_retire: &'static str,
    op_move_deleted: &'static str,
    op_forget: &'static str,
    op_skip: &'static str,
    op_error: &'static str,
    warning: &'static str,
    /// `(code, text)` of reasons and warnings.
    codes: &'static [(&'static str, &'static str)],
}

const EN: Msgs = Msgs {
    start: "Start",
    end: "End",
    setting: "setting",
    mode: "mode",
    trigger: "trigger",
    pc: "PC",
    source: "Source",
    destination: "Destination",
    added: "Added",
    updated: "Updated",
    deleted: "Deleted",
    errors: "Errors",
    total: "Total",
    duration: "Time",
    cancelled: "cancelled",
    fatal: "Stopped",
    refused: "Not started",
    not_run: "not run",
    mode_sync: "Sync",
    mode_overwrite: "Overwrite only",
    trig_manual: "Manual",
    trig_schedule: "Scheduled",
    trig_startup: "At startup",
    trig_watch: "File watch",
    st_success: "Success",
    st_partial: "Partial failure",
    st_failed: "Failed",
    st_cancelled: "Cancelled",
    st_skipped: "Skipped",
    op_add: "Added",
    op_update: "Updated",
    op_refresh: "Refreshed",
    op_create_dir: "Folder",
    op_retire: "Moved to versions",
    op_move_deleted: "Deleted",
    op_forget: "Forgotten",
    op_skip: "Skipped",
    op_error: "Error",
    warning: "Warning",
    codes: &[
        (
            "dest_log_not_written",
            "The destination log could not be written",
        ),
        ("cleanup_failed", "Cleanup of temporary files failed"),
        (
            "checkpoint_failed",
            "Saving the manifest during the run failed",
        ),
        ("manifest_not_saved", "The manifest was not saved"),
        ("destination_unreachable", "destination not reachable"),
        ("lock_busy", "destination is in use by another run"),
        ("disabled", "setting is disabled"),
        ("paused", "paused"),
        ("previous_run_active", "previous run still active"),
        (
            "first_run_required",
            "the first run must be started manually",
        ),
        (
            "hash_key_unavailable",
            "The local hash key could not be read; encrypted files are compared by copying",
        ),
        (
            "manifest_rebuilt",
            "The manifest was rebuilt from the destination; nothing is deleted in this run",
        ),
        ("manifest_corrupt", "The manifest could not be read"),
        (
            "rebuild_warning",
            "Rebuilding the manifest skipped an entry",
        ),
        (
            "case_probe_failed",
            "The case sensitivity of the destination could not be checked",
        ),
        (
            "manifest_trust_not_saved",
            "The rebuilt manifest could not be marked as trusted",
        ),
        ("link", "symbolic link"),
        ("preset", "excluded by preset"),
        ("custom_pattern", "excluded by pattern"),
        ("too_large", "too large"),
        ("reserved_name", "reserved name"),
        ("unreadable", "unreadable"),
        ("invalid_name", "invalid file name"),
        ("name_collision", "name collision"),
        ("dest_newer", "destination copy is newer"),
        ("source_vanished", "source no longer exists"),
        ("source_changed_since_plan", "source changed after planning"),
        ("already_gone", "already gone at the destination"),
        ("cancelled", "cancelled"),
        ("run_aborted", "run aborted"),
        ("source_locked", "locked by another program"),
        ("source_access_denied", "access denied"),
        ("new", "new"),
        ("changed", "changed"),
        ("missing_at_dest", "missing at the destination"),
    ],
};

const JA: Msgs = Msgs {
    start: "開始",
    end: "終了",
    setting: "設定",
    mode: "モード",
    trigger: "きっかけ",
    pc: "PC",
    source: "対象",
    destination: "保存先",
    added: "追加",
    updated: "更新",
    deleted: "削除",
    errors: "エラー",
    total: "合計",
    duration: "所要",
    cancelled: "中止",
    fatal: "停止",
    refused: "開始せず",
    not_run: "未処理",
    mode_sync: "同期",
    mode_overwrite: "上書きのみ",
    trig_manual: "手動",
    trig_schedule: "定期",
    trig_startup: "起動時",
    trig_watch: "変更の監視",
    st_success: "成功",
    st_partial: "一部失敗",
    st_failed: "失敗",
    st_cancelled: "中止",
    st_skipped: "スキップ",
    op_add: "追加",
    op_update: "更新",
    op_refresh: "記録更新",
    op_create_dir: "フォルダ",
    op_retire: "旧版へ退避",
    op_move_deleted: "退避",
    op_forget: "記録削除",
    op_skip: "スキップ",
    op_error: "エラー",
    warning: "警告",
    codes: &[
        ("dest_log_not_written", "保存先のログを書けませんでした"),
        ("cleanup_failed", "一時ファイルの後始末に失敗しました"),
        (
            "checkpoint_failed",
            "実行中のマニフェスト保存に失敗しました",
        ),
        ("manifest_not_saved", "マニフェストを保存できませんでした"),
        ("destination_unreachable", "保存先に接続できません"),
        ("lock_busy", "保存先が別の実行で使用中です"),
        ("disabled", "設定が無効です"),
        ("paused", "一時停止中"),
        ("previous_run_active", "前回の実行が続いています"),
        ("first_run_required", "初回は手動で実行してください"),
        (
            "hash_key_unavailable",
            "ローカルのハッシュ鍵を読めません(暗号化したファイルはコピーし直して比べます)",
        ),
        (
            "manifest_rebuilt",
            "マニフェストを保存先から作り直しました(この実行では削除しません)",
        ),
        ("manifest_corrupt", "マニフェストを読み取れませんでした"),
        (
            "rebuild_warning",
            "マニフェストの作り直しで読み飛ばした項目があります",
        ),
        (
            "case_probe_failed",
            "保存先の大文字小文字の区別を確認できませんでした",
        ),
        (
            "manifest_trust_not_saved",
            "作り直したマニフェストを確定できませんでした",
        ),
        ("link", "シンボリックリンク"),
        ("preset", "除外設定(プリセット)"),
        ("custom_pattern", "除外設定"),
        ("too_large", "サイズ上限超過"),
        ("reserved_name", "予約された名前"),
        ("unreadable", "読み取れません"),
        ("invalid_name", "使えないファイル名"),
        ("name_collision", "名前の衝突"),
        ("dest_newer", "保存先のほうが新しい"),
        ("source_vanished", "コピー元がありません"),
        (
            "source_changed_since_plan",
            "計画後にコピー元が変わりました",
        ),
        ("already_gone", "保存先にすでにありません"),
        ("cancelled", "中止"),
        ("run_aborted", "実行を打ち切り"),
        ("source_locked", "他のプログラムが使用中"),
        ("source_access_denied", "アクセスが拒否されました"),
        ("new", "新規"),
        ("changed", "変更あり"),
        ("missing_at_dest", "保存先にない"),
    ],
};

fn msgs(lang: Language) -> &'static Msgs {
    match lang {
        Language::Ja => &JA,
        Language::En | Language::Auto => &EN,
    }
}

impl Msgs {
    fn code(&self, code: &str) -> String {
        self.codes
            .iter()
            .find(|(c, _)| *c == code)
            .map_or_else(|| code.to_string(), |(_, t)| (*t).to_string())
    }

    fn status(&self, s: LogStatus) -> &'static str {
        match s {
            LogStatus::Success => self.st_success,
            LogStatus::PartialFailure => self.st_partial,
            LogStatus::Failed => self.st_failed,
            LogStatus::Cancelled => self.st_cancelled,
            LogStatus::Skipped => self.st_skipped,
        }
    }

    fn op(&self, op: FileOp) -> &'static str {
        match op {
            FileOp::Add => self.op_add,
            FileOp::Update => self.op_update,
            FileOp::Refresh => self.op_refresh,
            FileOp::CreateDir => self.op_create_dir,
            FileOp::Retire => self.op_retire,
            FileOp::MoveDeleted => self.op_move_deleted,
            FileOp::Forget => self.op_forget,
            FileOp::Skip => self.op_skip,
            FileOp::Error => self.op_error,
        }
    }
}

/// `1.2 KB`, `3.4 MB`: 1024-based, one decimal from KB up.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[allow(clippy::cast_precision_loss)]
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// Escape control characters (including line breaks) of untrusted text.
fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn stamp(t: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

fn duration_text(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}h{:02}m{:02}s", secs / 3600, (secs / 60) % 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}.{}s", secs, (ms % 1000) / 100)
    }
}

/// Render one line of the log as text (one or more text lines, no trailing
/// newline).
pub(super) fn render(body: &LogBody, lang: Language) -> String {
    let m = msgs(lang);
    match body {
        LogBody::RunStart(s) => start(m, s),
        LogBody::File(f) => file(m, f),
        LogBody::Warning(w) => warning(m, w),
        LogBody::RunEnd(e) => end(m, e),
    }
}

fn start(m: &Msgs, s: &RunStart) -> String {
    let mode = match s.mode {
        Mode::Sync => m.mode_sync,
        Mode::Overwrite => m.mode_overwrite,
    };
    let trigger = match s.trigger {
        Trigger::Manual => m.trig_manual,
        Trigger::Schedule => m.trig_schedule,
        Trigger::Startup => m.trig_startup,
        Trigger::Watch => m.trig_watch,
    };
    format!(
        "{}  {}  {}={}  {}={}  {}={}\n  {}={}\n  {}: {}\n  {}: {}",
        stamp(s.started_at),
        m.start,
        m.setting,
        clean(&s.setting_name),
        m.mode,
        mode,
        m.trigger,
        trigger,
        m.pc,
        clean(&s.host),
        m.source,
        clean(&s.target_folder),
        m.destination,
        clean(&s.destination),
    )
}

fn file(m: &Msgs, f: &FileLine) -> String {
    let label = m.op(f.op);
    let path = clean(&f.path);
    match f.op {
        FileOp::Error => {
            let mut detail = f.error.as_deref().map(clean).unwrap_or_default();
            if detail.is_empty()
                && let Some(r) = &f.reason
            {
                detail = m.code(r);
            }
            format!("  [{label}] {path}  {detail}")
                .trim_end()
                .to_string()
        }
        FileOp::Skip => {
            let mut why = f.reason.as_deref().map(|r| m.code(r)).unwrap_or_default();
            if let Some(d) = &f.detail {
                if !why.is_empty() {
                    why.push_str(": ");
                }
                why.push_str(&clean(d));
            }
            if why.is_empty() {
                format!("  [{label}] {path}")
            } else {
                format!("  [{label}] {path}  ({why})")
            }
        }
        FileOp::CreateDir | FileOp::Forget | FileOp::Retire => format!("  [{label}] {path}"),
        FileOp::Add | FileOp::Update | FileOp::Refresh | FileOp::MoveDeleted => {
            format!("  [{label}] {path}  ({})", human_size(f.size))
        }
    }
}

fn warning(m: &Msgs, w: &WarningLine) -> String {
    let title = m.code(&w.code);
    match &w.detail {
        Some(d) => format!("  [{}] {}  {}", m.warning, title, clean(d)),
        None => format!("  [{}] {}", m.warning, title),
    }
}

fn end(m: &Msgs, e: &RunEnd) -> String {
    let c = &e.counts;
    let mut out = format!("{}  {}  {}", stamp(e.ended_at), m.end, m.status(e.status));
    if e.status == LogStatus::Skipped {
        if let Some(r) = &e.reason {
            out.push_str(&format!("  ({})", m.code(r)));
        }
        if let Some(d) = &e.detail {
            out.push_str(&format!("  {}", clean(d)));
        }
        return out;
    }
    out.push_str(&format!(
        "  {} {} {} {} {} {} {} {}  {} {}  {} {}",
        m.added,
        c.added,
        m.updated,
        c.updated,
        m.deleted,
        c.moved_to_deleted,
        m.errors,
        c.errors,
        m.total,
        human_size(e.bytes_written),
        m.duration,
        duration_text(e.duration_ms),
    ));
    if c.not_run > 0 {
        out.push_str(&format!("  {} {}", m.not_run, c.not_run));
    }
    if e.cancelled {
        out.push_str(&format!("  ({})", m.cancelled));
    }
    if let Some(r) = &e.refused {
        out.push_str(&format!("\n  {}: {}", m.refused, clean(&r.message)));
    }
    if let Some(f) = &e.fatal {
        out.push_str(&format!("\n  {}: {}", m.fatal, clean(&f.message)));
    }
    out
}
