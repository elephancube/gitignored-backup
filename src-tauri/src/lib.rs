//! Tauri shell: windowing and OS-facing glue, the IPC API and the background
//! worker. All backup logic lives in the core crate.
//!
//! Threads:
//! - the main (event loop) thread: windows, tray, menu events;
//! - one worker thread ([`worker`]): every run, one at a time, plus the
//!   scheduler tick and the watcher polling;
//! - IPC commands on Tauri's async runtime, disk work on its blocking pool;
//! - notify's watcher threads (they only touch a small mutex).

mod backend;
mod commands;
mod config_store;
mod confirm;
mod crypto_ops;
mod data;
mod dto;
mod error;
mod i18n;
mod locale;
mod preview;
mod queue;
mod restore_flow;
mod settings_ops;
mod shell;
mod ui;
mod wake;
mod worker;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use gitignored_backup_core::crypto::{OsKeychain, PassphraseStore};
use tauri::{Manager, RunEvent, WindowEvent};

use crate::backend::{Backend, BackendOptions};
use crate::shell::{MAIN_WINDOW, TauriUi};

/// Launch argument of the login item: start in the tray, without a window.
const AUTOSTART_ARG: &str = "--autostart";

/// Tauri's app_config_dir (11.1). Debug builds only: `GIB_DEV_CONFIG_DIR`
/// points a dev run at a scratch folder instead of the real settings.
fn config_dir(app: &tauri::App) -> tauri::Result<std::path::PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("GIB_DEV_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Ok(dir.into());
    }
    app.path().app_config_dir()
}

/// Some setting encrypts and wants its passphrase in the keychain.
fn keychain_wanted(b: &Backend) -> bool {
    b.config
        .read(|c| {
            c.backups.iter().any(|s| {
                s.encryption != gitignored_backup_core::planner::EncryptionPolicy::Off
                    && s.passphrase_storage
                        == gitignored_backup_core::config::PassphraseStorage::Keychain
            })
        })
        .unwrap_or(false)
}

/// Login item (default OFF; registered only when the user turns it on).
fn autostart_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    let builder = tauri_plugin_autostart::Builder::new().args([AUTOSTART_ARG]);
    #[cfg(target_os = "macos")]
    let builder = builder.macos_launcher(tauri_plugin_autostart::MacosLauncher::LaunchAgent);
    builder.build()
}

pub fn run() {
    let app = tauri::Builder::default()
        // First: a second launch focuses the running instance and exits (11.1).
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            shell::show_main(app);
        }))
        .plugin(autostart_plugin())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(shell::TrayState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let config_dir = config_dir(app)?;
            let home = app.path().home_dir().unwrap_or_default();
            let mut opts = BackendOptions::new(
                config_dir,
                home,
                Arc::new(TauriUi {
                    app: handle.clone(),
                }),
            );
            opts.keychain = OsKeychain::new()
                .ok()
                .map(|k| Arc::new(k) as Arc<dyn PassphraseStore>);
            let backend = Backend::new(opts);
            app.manage(Arc::clone(&backend));
            worker::spawn(Arc::clone(&backend))?;
            worker::spawn_ticker(Arc::clone(&backend), worker::TICK)?;
            if backend.keychain.is_none() && keychain_wanted(&backend) {
                backend.add_warning(
                    "no OS keychain is available: passphrases cannot be stored and must be entered each time".into(),
                );
            }
            {
                let b = Arc::clone(&backend);
                if !wake::listen(move || b.report_wake()) {
                    backend.add_warning(
                        "OS wake notifications are not available; wakes are detected from the scheduler's tick gaps".into(),
                    );
                }
            }
            shell::build_tray(&handle)?;
            backend.publish_status();
            if std::env::args().any(|a| a == AUTOSTART_ARG) {
                // Started at login: tray only (no Dock icon on macOS).
                #[cfg(target_os = "macos")]
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            } else {
                shell::show_main(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != MAIN_WINDOW {
                return;
            }
            match event {
                WindowEvent::CloseRequested { .. } => {
                    shell::on_main_close_requested(window.app_handle());
                }
                WindowEvent::Destroyed => shell::on_main_destroyed(window.app_handle()),
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_version,
            commands::app_info,
            commands::reset_config_preview,
            commands::reset_config,
            commands::get_app_settings,
            commands::update_app_settings,
            commands::quit_app,
            commands::list_settings,
            commands::get_setting,
            commands::validate_setting,
            commands::pick_folder,
            commands::create_setting,
            commands::save_setting,
            commands::duplicate_setting,
            commands::delete_setting,
            commands::set_setting_enabled,
            commands::export_settings,
            commands::import_settings,
            commands::scan_preview,
            commands::preview_page,
            commands::run_now,
            commands::run_all,
            commands::cancel_run,
            commands::get_status,
            commands::pause,
            commands::resume,
            commands::pending_confirmation,
            commands::answer_confirmation,
            commands::confirmation_page,
            commands::take_over,
            commands::forget_repository,
            commands::start_new_backup,
            commands::clean_up_orphans,
            commands::history,
            commands::read_log,
            commands::dashboard,
            commands::restore_open,
            commands::restore_open_folder,
            commands::restore_plan,
            commands::restore_unlock,
            commands::restore_execute,
            commands::restore_close,
            commands::check_passphrase,
            commands::change_passphrase,
            commands::export_identity,
            commands::keychain_store,
            commands::keychain_remove,
            commands::keychain_status,
        ])
        .build(tauri::generate_context!())
        .expect("error while building the tauri application");

    app.run(|app, event| match event {
        // The last window closed: stay in the tray. `app.exit` (Quit) passes
        // an exit code and is let through.
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        // Any other exit request: stop the worker first, without blocking the
        // event loop, then exit again (Quit arrives here already stopped).
        RunEvent::ExitRequested {
            code: Some(code),
            api,
            ..
        } => {
            if let Some(b) = app.try_state::<Arc<Backend>>()
                && !b.is_stopped()
            {
                api.prevent_exit();
                b.begin_shutdown();
                shell::exit_when_stopped(app, Arc::clone(&b), code);
            }
        }
        // The process is ending regardless: cancel the run (its guards
        // release the lock); never block the event loop here.
        RunEvent::Exit => {
            if let Some(b) = app.try_state::<Arc<Backend>>() {
                b.begin_shutdown();
            }
        }
        // macOS: Dock icon clicked while the window is closed.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => shell::show_main(app),
        _ => {}
    });
}
