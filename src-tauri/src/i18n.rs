//! The message catalog of every string the backend shows itself: the tray
//! menu, OS notifications and native dialogs (CLAUDE.md "Language": the
//! default `auto` follows the OS language: Japanese on a Japanese OS, else
//! English; `en` / `ja` pin one).
//! The UI has its own catalog; this one is all the backend needs.

use gitignored_backup_core::config::Language;
use gitignored_backup_core::logger::LogStatus;
use gitignored_backup_core::runner::{OutcomeReason, RunOutcome};
use serde::Serialize;

/// A resolved display language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    En,
    Ja,
}

/// The display language for the setting (`auto`: the OS language).
pub fn resolve(language: Language) -> Lang {
    match language {
        Language::En => Lang::En,
        Language::Ja => Lang::Ja,
        Language::Auto => os_lang(),
    }
}

/// The OS user interface language, reduced to a supported one.
pub fn os_lang() -> Lang {
    if crate::locale::os_prefers_japanese() {
        Lang::Ja
    } else {
        Lang::En
    }
}

impl Lang {
    /// The same language as a stored setting value (never `Auto`).
    pub fn as_setting(self) -> Language {
        match self {
            Lang::En => Language::En,
            Lang::Ja => Language::Ja,
        }
    }
}

/// Fixed strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg {
    TrayRunAll,
    TrayPause,
    TrayPauseHour,
    TrayPauseToday,
    TrayPauseUntilResumed,
    TrayResume,
    TrayOpen,
    TrayQuit,
    TooltipIdle,
    TooltipRunning,
    TooltipPaused,
    StillRunningTitle,
    StillRunningBody,
    DuplicateSuffix,
    PickTarget,
    PickDestination,
    PickRestoreTarget,
    PickBackupFolder,
    ExportSettings,
    ImportSettings,
    ExportKey,
    SettingsFile,
}

/// The text of `msg` in `lang`.
pub fn t(lang: Lang, msg: Msg) -> &'static str {
    use Msg::*;
    match (lang, msg) {
        (Lang::En, TrayRunAll) => "Run now (all)",
        (Lang::Ja, TrayRunAll) => "今すぐ実行（すべて）",
        (Lang::En, TrayPause) => "Pause",
        (Lang::Ja, TrayPause) => "一時停止",
        (Lang::En, TrayPauseHour) => "For 1 hour",
        (Lang::Ja, TrayPauseHour) => "1 時間",
        (Lang::En, TrayPauseToday) => "For the rest of today",
        (Lang::Ja, TrayPauseToday) => "今日はこのまま",
        (Lang::En, TrayPauseUntilResumed) => "Until resumed",
        (Lang::Ja, TrayPauseUntilResumed) => "再開するまで",
        (Lang::En, TrayResume) => "Resume",
        (Lang::Ja, TrayResume) => "再開",
        (Lang::En, TrayOpen) => "Open",
        (Lang::Ja, TrayOpen) => "開く",
        (Lang::En, TrayQuit) => "Quit",
        (Lang::Ja, TrayQuit) => "終了",
        (Lang::En, TooltipIdle) => "gitignored-backup",
        (Lang::Ja, TooltipIdle) => "gitignored-backup",
        (Lang::En, TooltipRunning) => "gitignored-backup: backing up…",
        (Lang::Ja, TooltipRunning) => "gitignored-backup: バックアップ中…",
        (Lang::En, TooltipPaused) => "gitignored-backup: paused",
        (Lang::Ja, TooltipPaused) => "gitignored-backup: 一時停止中",
        (Lang::En, StillRunningTitle) => "gitignored-backup is still running",
        (Lang::Ja, StillRunningTitle) => "gitignored-backup は動作中です",
        (Lang::En, StillRunningBody) => {
            "The window was closed, but the app keeps running in the notification area so that scheduled backups still happen. To quit, choose Quit from the tray icon's menu."
        }
        (Lang::Ja, StillRunningBody) => {
            "ウィンドウを閉じましたが、予約したバックアップを続けるためアプリは通知領域で動作を続けます。終了するにはトレイアイコンのメニューから「終了」を選んでください。"
        }
        (Lang::En, DuplicateSuffix) => " (copy)",
        (Lang::Ja, DuplicateSuffix) => "（コピー）",
        (Lang::En, PickTarget) => "Choose the folder to back up (a Git repository)",
        (Lang::Ja, PickTarget) => "バックアップするフォルダー（Git リポジトリ）を選択",
        (Lang::En, PickDestination) => "Choose the destination folder",
        (Lang::Ja, PickDestination) => "保存先フォルダーを選択",
        (Lang::En, PickRestoreTarget) => "Choose the folder to restore into",
        (Lang::Ja, PickRestoreTarget) => "復元先フォルダーを選択",
        (Lang::En, PickBackupFolder) => "Choose a backup (project folder at the destination)",
        (Lang::Ja, PickBackupFolder) => "バックアップ（保存先のプロジェクトフォルダー）を選択",
        (Lang::En, ExportSettings) => "Export settings",
        (Lang::Ja, ExportSettings) => "設定をエクスポート",
        (Lang::En, ImportSettings) => "Import settings",
        (Lang::Ja, ImportSettings) => "設定をインポート",
        (Lang::En, ExportKey) => "Export the encryption key",
        (Lang::Ja, ExportKey) => "暗号化キーをエクスポート",
        (Lang::En, SettingsFile) => "Settings file",
        (Lang::Ja, SettingsFile) => "設定ファイル",
    }
}

/// Short explanation of a reason, for notifications.
fn reason_text(lang: Lang, reason: &OutcomeReason) -> String {
    use OutcomeReason as R;
    let ja = lang == Lang::Ja;
    let s: &str = match reason {
        R::DestinationUnreachable => {
            if ja {
                "保存先に接続できません"
            } else {
                "the destination cannot be reached"
            }
        }
        R::LockBusy => {
            if ja {
                "保存先は別の処理が使用中です"
            } else {
                "the destination is in use by another run"
            }
        }
        R::Paused => {
            if ja {
                "一時停止中"
            } else {
                "paused"
            }
        }
        R::EncryptionNotSetUp => {
            if ja {
                "暗号化が未設定です（手動で実行して設定してください）"
            } else {
                "encryption is not set up (run it manually to set it up)"
            }
        }
        R::EncryptionKeyMismatch => {
            if ja {
                "保存先の暗号化キーが設定と一致しません"
            } else {
                "the destination's encryption key does not match the setting"
            }
        }
        R::EncryptionSetupFailed => {
            if ja {
                "暗号化の設定に失敗しました"
            } else {
                "setting up encryption failed"
            }
        }
        R::InvalidProjectName => {
            if ja {
                "プロジェクト名が使えません"
            } else {
                "the project name cannot be used"
            }
        }
        R::NameTaken { .. } | R::ForeignContent { .. } => {
            if ja {
                "保存先のプロジェクト名が使用済みです"
            } else {
                "the project name is already used at the destination"
            }
        }
        R::OwnedByOtherPc { .. } => {
            if ja {
                "このバックアップは別の PC のものです（復元のみ）"
            } else {
                "this backup belongs to another PC (restore only)"
            }
        }
        R::IdentityMissing | R::IdentityMismatch | R::IdentityCorrupt => {
            if ja {
                "保存先のバックアップ情報が一致しません"
            } else {
                "the backup at the destination does not match the setting"
            }
        }
        R::DestinationChanged => {
            if ja {
                "実行中に保存先が変わりました"
            } else {
                "the destination changed during the run"
            }
        }
        R::SourceUnavailable => {
            if ja {
                "対象フォルダーを読み取れません"
            } else {
                "the target folder cannot be read"
            }
        }
        R::NoRepositories => {
            if ja {
                "対象フォルダーに Git リポジトリが見つかりません"
            } else {
                "no Git repositories found in the target folder"
            }
        }
        R::ManifestUnreadable | R::ManifestRebuildFailed => {
            if ja {
                "保存先の管理情報を読み取れません"
            } else {
                "the destination's manifest cannot be read"
            }
        }
        R::CancelledByUser => {
            if ja {
                "キャンセルしました"
            } else {
                "cancelled"
            }
        }
        R::TooManyDeletions => {
            if ja {
                "退避するファイルが多すぎるため停止しました"
            } else {
                "too many files would be moved aside"
            }
        }
        R::InsufficientSpace => {
            if ja {
                "保存先の空き容量が足りません"
            } else {
                "not enough free space at the destination"
            }
        }
        R::CopierFatal => {
            if ja {
                "コピー中に停止しました"
            } else {
                "the copy stopped"
            }
        }
        R::SettingNotSaved => {
            if ja {
                "設定を保存できませんでした"
            } else {
                "the setting could not be saved"
            }
        }
        R::NothingToCleanUp => {
            if ja {
                "整理するファイルはありません"
            } else {
                "nothing to clean up"
            }
        }
        R::Disabled
        | R::PreviousRunActive
        | R::FirstRunRequired
        | R::NotOverwriteMode
        | R::NotBackedUpYet => reason.code(),
    };
    s.to_string()
}

/// Title and body of the OS notification for a finished run.
pub fn notification(lang: Lang, outcome: &RunOutcome) -> (String, String) {
    let ja = lang == Lang::Ja;
    let name = &outcome.setting_name;
    let counts = outcome
        .report
        .as_ref()
        .map(|r| r.counts)
        .unwrap_or_default();
    let reason = outcome.reason.as_ref().map(|r| reason_text(lang, r));
    let body = match outcome.status {
        LogStatus::Success => {
            let moved = counts.moved_to_deleted + counts.moved_to_versions;
            if ja {
                format!(
                    "完了: 追加 {} / 更新 {} / 退避 {}",
                    counts.added, counts.updated, moved
                )
            } else {
                format!(
                    "Done: {} added, {} updated, {} moved aside",
                    counts.added, counts.updated, moved
                )
            }
        }
        LogStatus::PartialFailure => {
            if ja {
                format!(
                    "一部失敗: エラー {} 件（追加 {} / 更新 {}）",
                    counts.errors, counts.added, counts.updated
                )
            } else {
                format!(
                    "Partial failure: {} errors ({} added, {} updated)",
                    counts.errors, counts.added, counts.updated
                )
            }
        }
        LogStatus::Failed => {
            let why = reason
                .or_else(|| outcome.detail.clone())
                .unwrap_or_default();
            if ja {
                format!("失敗: {why}")
            } else {
                format!("Failed: {why}")
            }
        }
        LogStatus::Cancelled => {
            let why = reason.unwrap_or_default();
            if ja {
                format!("中止: {why}")
            } else {
                format!("Stopped: {why}")
            }
        }
        LogStatus::Skipped => {
            let why = reason.unwrap_or_default();
            if ja {
                format!("スキップ: {why}")
            } else {
                format!("Skipped: {why}")
            }
        }
    };
    (name.clone(), body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_has_both_languages() {
        use Msg::*;
        for m in [
            TrayRunAll,
            TrayPause,
            TrayPauseHour,
            TrayPauseToday,
            TrayPauseUntilResumed,
            TrayResume,
            TrayOpen,
            TrayQuit,
            TooltipIdle,
            TooltipRunning,
            TooltipPaused,
            StillRunningTitle,
            StillRunningBody,
            DuplicateSuffix,
            PickTarget,
            PickDestination,
            PickRestoreTarget,
            PickBackupFolder,
            ExportSettings,
            ImportSettings,
            ExportKey,
            SettingsFile,
        ] {
            assert!(!t(Lang::En, m).is_empty());
            assert!(!t(Lang::Ja, m).is_empty());
        }
    }

    #[test]
    fn explicit_languages_resolve_without_the_os() {
        assert_eq!(resolve(Language::En), Lang::En);
        assert_eq!(resolve(Language::Ja), Lang::Ja);
        assert_eq!(Lang::Ja.as_setting(), Language::Ja);
        assert_eq!(Lang::En.as_setting(), Language::En);
    }

    #[test]
    fn auto_follows_the_os_helper() {
        assert_eq!(resolve(Language::Auto), os_lang());
    }
}
