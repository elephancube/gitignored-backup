//! The IPC commands. Every argument and result is a serde type; every error
//! is an [`ApiError`]. Arguments use snake_case names (like every JSON key of
//! the app). Commands that touch the disk or wait run off the main thread
//! (`spawn_blocking`); native dialogs are opened from Rust, so the webview
//! needs no dialog or fs permission. Mirrored in `src/lib/api.ts`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;

use gitignored_backup_core::config::{AppSettings, BackupSetting};
use gitignored_backup_core::dest::BackupIdentity;
use gitignored_backup_core::restore::{Decisions, RestorePlan, RestoreReport, Selection};
use gitignored_backup_core::runner::RunOutcome;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;
use uuid::Uuid;

use crate::backend::{Backend, PauseKind};
use crate::confirm::{ConfirmAnswer, ConfirmEvent};
use crate::dto::{
    AppInfo, Dashboard, ListKind, LogPage, LogRef, Page, Passphrase, RunEntry, SaveResult,
    SettingSummary, StatusDto, check_limit,
};
use crate::error::{ApiError, ApiResult};
use crate::i18n::{self, Lang, Msg};
use crate::preview::Preview;
use crate::queue::Job;
use crate::restore_flow::RestoreOpened;
use crate::settings_ops::{AppSettingsPatch, ImportResult};

type B<'a> = State<'a, Arc<Backend>>;

/// Runs `f` on the blocking thread pool.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(ApiError::io)?
}

/// Queues a job with a reply and waits for it (the worker may first finish
/// the current run).
async fn submit_and_wait<T: Send + 'static>(
    b: &Arc<Backend>,
    make: impl FnOnce(mpsc::Sender<ApiResult<T>>) -> Job,
) -> ApiResult<T> {
    let (tx, rx) = mpsc::channel();
    b.submit(make(tx))?;
    blocking(move || rx.recv().map_err(|_| ApiError::ShuttingDown)?).await
}

// -------------------------------------------------------------------- app

#[tauri::command(rename_all = "snake_case")]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Version, config folder, load warnings and a config load error.
#[tauri::command(rename_all = "snake_case")]
pub async fn app_info(b: B<'_>) -> ApiResult<AppInfo> {
    let (config_error, can_reset) = match b.config.error() {
        Some((m, reset)) => (Some(m), reset),
        None => (None, false),
    };
    Ok(AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        config_dir: b.config_dir.clone(),
        platform: std::env::consts::OS,
        warnings: crate::backend::lock(&b.warnings).clone(),
        config_error,
        can_reset_config: can_reset,
        os_language: i18n::os_lang(),
    })
}

/// What "start again" would recover (nothing is changed); `None` when it is
/// not possible.
#[tauri::command(rename_all = "snake_case")]
pub async fn reset_config_preview(b: B<'_>) -> ApiResult<Option<crate::config_store::ResetReport>> {
    Ok(b.config.reset_preview())
}

/// After a corrupt `config.json` was set aside: start again, keeping the
/// PC's `owner_id` and the settings that could be salvaged.
#[tauri::command(rename_all = "snake_case")]
pub async fn reset_config(b: B<'_>) -> ApiResult<crate::config_store::ResetReport> {
    let r = b.config.reset_after_corruption()?;
    b.config_changed();
    Ok(r)
}

/// App settings plus what the OS says.
#[derive(Debug, Clone, Serialize)]
pub struct AppSettingsView {
    pub settings: AppSettings,
    /// Whether the login item is registered with the OS (`None`: unknown).
    pub autostart_os_enabled: Option<bool>,
    /// The language backend strings use (`auto` resolved).
    pub resolved_language: Lang,
    /// The PC name written to backups and logs.
    pub host_name: String,
}

fn app_settings_view(app: &AppHandle, settings: AppSettings) -> AppSettingsView {
    AppSettingsView {
        autostart_os_enabled: app.autolaunch().is_enabled().ok(),
        resolved_language: i18n::resolve(settings.language),
        host_name: crate::locale::host_name(&settings),
        settings,
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_app_settings(app: AppHandle, b: B<'_>) -> ApiResult<AppSettingsView> {
    Ok(app_settings_view(&app, b.app_settings()?))
}

/// Changes app settings. Turning "Launch at login" on or off registers /
/// removes the login item first (only ever on the user's request).
#[tauri::command(rename_all = "snake_case")]
pub async fn update_app_settings(
    app: AppHandle,
    b: B<'_>,
    patch: AppSettingsPatch,
) -> ApiResult<AppSettingsView> {
    // Validate before touching the OS; undo the OS change if saving fails.
    b.validate_app_patch(&patch)?;
    let mut toggled = None;
    if let Some(want) = patch.auto_start {
        let al = app.autolaunch();
        if al.is_enabled().ok() != Some(want) {
            let r = if want { al.enable() } else { al.disable() };
            r.map_err(|e| ApiError::failed("autostart", e))?;
            toggled = Some(want);
        }
    }
    let settings = match b.update_app_settings(&patch) {
        Ok(s) => s,
        Err(e) => {
            if let Some(want) = toggled {
                let al = app.autolaunch();
                let _ = if want { al.disable() } else { al.enable() };
            }
            return Err(e);
        }
    };
    Ok(app_settings_view(&app, settings))
}

/// Quits the app (same as the tray's Quit).
#[tauri::command(rename_all = "snake_case")]
pub async fn quit_app(app: AppHandle) -> ApiResult<()> {
    crate::shell::quit(&app);
    Ok(())
}

// --------------------------------------------------------------- settings

#[tauri::command(rename_all = "snake_case")]
pub async fn list_settings(b: B<'_>) -> ApiResult<Vec<SettingSummary>> {
    let b = Arc::clone(&b);
    blocking(move || b.list_settings()).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_setting(b: B<'_>, id: Uuid) -> ApiResult<BackupSetting> {
    b.get_setting(id)
}

/// Issues of a setting being edited (nothing is saved).
#[tauri::command(rename_all = "snake_case")]
pub async fn validate_setting(
    b: B<'_>,
    setting: BackupSetting,
) -> ApiResult<Vec<crate::dto::IssueDto>> {
    let b = Arc::clone(&b);
    blocking(move || b.validate_setting(&setting)).await
}

/// What a folder picker is for (its title).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderPurpose {
    Target,
    Destination,
    RestoreTarget,
    Backup,
}

/// A native folder picker. `None` when the user cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn pick_folder(
    app: AppHandle,
    b: B<'_>,
    purpose: FolderPurpose,
) -> ApiResult<Option<PathBuf>> {
    let title = i18n::t(
        b.lang(),
        match purpose {
            FolderPurpose::Target => Msg::PickTarget,
            FolderPurpose::Destination => Msg::PickDestination,
            FolderPurpose::RestoreTarget => Msg::PickRestoreTarget,
            FolderPurpose::Backup => Msg::PickBackupFolder,
        },
    );
    blocking(move || {
        Ok(app
            .dialog()
            .file()
            .set_title(title)
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok()))
    })
    .await
}

/// A new setting from a target folder and a destination (from the pickers).
#[tauri::command(rename_all = "snake_case")]
pub async fn create_setting(
    b: B<'_>,
    target_folder: PathBuf,
    dest_root: PathBuf,
) -> ApiResult<SaveResult> {
    let b = Arc::clone(&b);
    blocking(move || b.create_setting(target_folder, dest_root)).await
}

/// Saves an edited (or new) setting; see `SaveResult::saved`.
#[tauri::command(rename_all = "snake_case")]
pub async fn save_setting(b: B<'_>, setting: BackupSetting) -> ApiResult<SaveResult> {
    let b = Arc::clone(&b);
    blocking(move || b.save_setting(setting)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn duplicate_setting(b: B<'_>, id: Uuid) -> ApiResult<SaveResult> {
    let b = Arc::clone(&b);
    blocking(move || b.duplicate_setting(id)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn delete_setting(b: B<'_>, id: Uuid) -> ApiResult<()> {
    let b = Arc::clone(&b);
    blocking(move || b.delete_setting(id)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn set_setting_enabled(b: B<'_>, id: Uuid, enabled: bool) -> ApiResult<BackupSetting> {
    let b = Arc::clone(&b);
    blocking(move || b.set_setting_enabled(id, enabled)).await
}

/// Exports settings to a file chosen in a save dialog. Returns the path, or
/// `None` when cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn export_settings(
    app: AppHandle,
    b: B<'_>,
    ids: Option<Vec<Uuid>>,
    include_destinations: bool,
) -> ApiResult<Option<PathBuf>> {
    let b = Arc::clone(&b);
    let lang = b.lang();
    blocking(move || {
        let text = b.export_settings(ids, include_destinations)?;
        let Some(path) = app
            .dialog()
            .file()
            .set_title(i18n::t(lang, Msg::ExportSettings))
            .set_file_name("gitignored-backup-settings.json")
            .add_filter(i18n::t(lang, Msg::SettingsFile), &["json"])
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
        else {
            return Ok(None);
        };
        std::fs::write(&path, text).map_err(ApiError::io)?;
        Ok(Some(path))
    })
    .await
}

/// Imports settings from a file chosen in an open dialog (`None` when
/// cancelled). Imported settings that need review come in disabled.
#[tauri::command(rename_all = "snake_case")]
pub async fn import_settings(app: AppHandle, b: B<'_>) -> ApiResult<Option<ImportResult>> {
    let b = Arc::clone(&b);
    let lang = b.lang();
    blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title(i18n::t(lang, Msg::ImportSettings))
            .add_filter(i18n::t(lang, Msg::SettingsFile), &["json"])
            .blocking_pick_file()
            .and_then(|p| p.into_path().ok())
        else {
            return Ok(None);
        };
        let text = Backend::read_import_file(&path)?;
        b.import_settings(&text).map(Some)
    })
    .await
}

// ---------------------------------------------------------------- preview

/// Scan + dry plan for the preview screen (writes nothing).
#[tauri::command(rename_all = "snake_case")]
pub async fn scan_preview(b: B<'_>, id: Uuid) -> ApiResult<Preview> {
    let b = Arc::clone(&b);
    blocking(move || b.scan_preview(id)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn preview_page(
    b: B<'_>,
    preview_id: u64,
    list: ListKind,
    offset: usize,
    limit: usize,
) -> ApiResult<Page> {
    b.preview_page(preview_id, list, offset, check_limit(limit)?)
}

// ------------------------------------------------------------------- runs

/// "Run this one only". `false`: it was already queued.
#[tauri::command(rename_all = "snake_case")]
pub async fn run_now(b: B<'_>, id: Uuid) -> ApiResult<bool> {
    b.get_setting(id)?;
    b.submit(Job::Run { setting_id: id })
}

/// "Run all".
#[tauri::command(rename_all = "snake_case")]
pub async fn run_all(b: B<'_>) -> ApiResult<bool> {
    b.submit(Job::RunAll)
}

/// Stops the current run (and its open prompt).
#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_run(b: B<'_>) -> ApiResult<()> {
    b.cancel_current();
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_status(b: B<'_>) -> ApiResult<StatusDto> {
    Ok(b.status())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn pause(b: B<'_>, kind: PauseKind) -> ApiResult<StatusDto> {
    b.pause(kind);
    Ok(b.status())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn resume(b: B<'_>) -> ApiResult<StatusDto> {
    b.resume();
    Ok(b.status())
}

/// The open prompt, if any (a window opened after it was sent).
#[tauri::command(rename_all = "snake_case")]
pub async fn pending_confirmation(b: B<'_>) -> ApiResult<Option<ConfirmEvent>> {
    Ok(b.confirm.pending())
}

/// Answers prompt `id`: `{kind:"confirm"}`, `{kind:"cancel"}` or
/// `{kind:"set_up_with", passphrase}`.
#[tauri::command(rename_all = "snake_case")]
pub async fn answer_confirmation(b: B<'_>, id: u64, answer: ConfirmAnswer) -> ApiResult<()> {
    b.confirm.answer(id, answer)
}

/// A page of the open prompt's action / item list.
#[tauri::command(rename_all = "snake_case")]
pub async fn confirmation_page(
    b: B<'_>,
    id: u64,
    list: ListKind,
    offset: usize,
    limit: usize,
) -> ApiResult<Page> {
    b.confirm.page(id, list, offset, check_limit(limit)?)
}

/// "Forget this repository" (11.6): the UI has asked the user already.
#[tauri::command(rename_all = "snake_case")]
pub async fn forget_repository(b: B<'_>, id: Uuid, repo_path: String) -> ApiResult<bool> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::ForgetRepository {
        setting_id: id,
        repo_path,
        reply,
    })
    .await
}

/// "Take over on this PC" (asks for confirmation through the bridge).
#[tauri::command(rename_all = "snake_case")]
pub async fn take_over(b: B<'_>, id: Uuid) -> ApiResult<BackupIdentity> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::TakeOver {
        setting_id: id,
        reply,
    })
    .await
}

/// "Start as a new backup" (under `new_project_name`, or in place when it
/// is `None`). Returns the updated setting (stored before its next run).
#[tauri::command(rename_all = "snake_case")]
pub async fn start_new_backup(
    b: B<'_>,
    id: Uuid,
    new_project_name: Option<String>,
) -> ApiResult<BackupSetting> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::StartNewBackup {
        setting_id: id,
        new_project_name,
        reply,
    })
    .await
}

/// "Clean up files no longer in scope" (Overwrite mode).
#[tauri::command(rename_all = "snake_case")]
pub async fn clean_up_orphans(b: B<'_>, id: Uuid) -> ApiResult<RunOutcome> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::CleanUp {
        setting_id: id,
        reply,
    })
    .await
}

// ----------------------------------------------------------------- history

#[tauri::command(rename_all = "snake_case")]
pub async fn history(b: B<'_>, setting_id: Option<Uuid>, limit: usize) -> ApiResult<Vec<RunEntry>> {
    let b = Arc::clone(&b);
    blocking(move || b.history(setting_id, limit)).await
}

/// A page of one local log (only this app's own log files).
#[tauri::command(rename_all = "snake_case")]
pub async fn read_log(
    b: B<'_>,
    log: LogRef,
    offset: usize,
    limit: usize,
    secrets_only: Option<bool>,
) -> ApiResult<LogPage> {
    let b = Arc::clone(&b);
    let secrets_only = secrets_only.unwrap_or(false);
    blocking(move || b.read_log(&log.setting_id, &log.file_name, offset, limit, secrets_only)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn dashboard(b: B<'_>, setting_id: Option<Uuid>, days: u32) -> ApiResult<Dashboard> {
    let b = Arc::clone(&b);
    blocking(move || b.dashboard(setting_id, days)).await
}

// ----------------------------------------------------------------- restore

/// Opens the backup of a setting for restore.
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_open(b: B<'_>, setting_id: Uuid) -> ApiResult<RestoreOpened> {
    let b = Arc::clone(&b);
    blocking(move || b.restore_open(Some(setting_id), None)).await
}

/// Opens any backup (a project folder at a destination, also of another
/// PC) chosen in a folder picker. `None` when cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_open_folder(app: AppHandle, b: B<'_>) -> ApiResult<Option<RestoreOpened>> {
    let b = Arc::clone(&b);
    let title = i18n::t(b.lang(), Msg::PickBackupFolder);
    blocking(move || {
        let Some(dir) = app
            .dialog()
            .file()
            .set_title(title)
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
        else {
            return Ok(None);
        };
        b.restore_open(None, Some(dir)).map(Some)
    })
    .await
}

/// Plans a restore (`bulk`: everything after `git clone`). `target`
/// defaults to the original target folder.
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_plan(
    b: B<'_>,
    session_id: u64,
    selection: Selection,
    target: Option<PathBuf>,
    bulk: bool,
) -> ApiResult<RestorePlan> {
    let b = Arc::clone(&b);
    blocking(move || b.restore_plan(session_id, selection, target, bulk)).await
}

/// Unlocks the backup's key for this session (`passphrase` absent: the one
/// in the keychain).
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_unlock(
    b: B<'_>,
    session_id: u64,
    passphrase: Option<Passphrase>,
) -> ApiResult<()> {
    let b = Arc::clone(&b);
    blocking(move || b.restore_unlock(session_id, passphrase.map(|p| p.0))).await
}

/// Executes the session's plan with the conflict answers (progress:
/// `restore-progress`).
#[tauri::command(rename_all = "snake_case")]
pub async fn restore_execute(
    b: B<'_>,
    session_id: u64,
    decisions: Decisions,
) -> ApiResult<RestoreReport> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::Restore {
        session_id,
        decisions,
        reply,
    })
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn restore_close(b: B<'_>, session_id: u64) -> ApiResult<()> {
    b.restore_close(session_id);
    Ok(())
}

// -------------------------------------------------------------- encryption

/// The passphrase rule (at least 12 characters).
#[tauri::command(rename_all = "snake_case")]
pub async fn check_passphrase(passphrase: Passphrase) -> ApiResult<()> {
    gitignored_backup_core::crypto::check_passphrase_strength(&passphrase.0)
        .map_err(|e| ApiError::failed("weak_passphrase", e))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn change_passphrase(
    b: B<'_>,
    id: Uuid,
    old: Passphrase,
    new: Passphrase,
) -> ApiResult<()> {
    let b = Arc::clone(&b);
    submit_and_wait(&b, |reply| Job::ChangePassphrase {
        setting_id: id,
        old: old.0,
        new: new.0,
        reply,
    })
    .await
}

/// "Export the key" to a file chosen in a save dialog (`None`: cancelled).
#[tauri::command(rename_all = "snake_case")]
pub async fn export_identity(
    app: AppHandle,
    b: B<'_>,
    id: Uuid,
    passphrase: Passphrase,
) -> ApiResult<Option<PathBuf>> {
    let b = Arc::clone(&b);
    let lang = b.lang();
    let project = b.get_setting(id)?.project_name;
    blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title(i18n::t(lang, Msg::ExportKey))
            .set_file_name(format!("{project}-identity.age"))
            .blocking_save_file()
            .and_then(|p| p.into_path().ok())
        else {
            return Ok(None);
        };
        b.export_identity(id, &passphrase.0, &path)?;
        Ok(Some(path))
    })
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn keychain_store(b: B<'_>, id: Uuid, passphrase: Passphrase) -> ApiResult<()> {
    let b = Arc::clone(&b);
    blocking(move || b.keychain_store(id, &passphrase.0)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn keychain_remove(b: B<'_>, id: Uuid) -> ApiResult<()> {
    let b = Arc::clone(&b);
    blocking(move || b.keychain_remove(id)).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn keychain_status(b: B<'_>, id: Uuid) -> ApiResult<bool> {
    let b = Arc::clone(&b);
    blocking(move || b.keychain_has(id)).await
}
