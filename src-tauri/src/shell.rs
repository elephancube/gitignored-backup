//! Tauri-specific glue: the [`Ui`] implementation, the main window, the tray
//! / menu bar icon and quitting (spec 5, 8, 11.17, 11.19).
//!
//! # Threading rule
//!
//! Every [`Ui`] call is fire-and-forget: the work is posted to the main
//! thread with `run_on_main_thread` and the caller returns at once. No app
//! lock is ever held across a Tauri call: the tray state is compared and
//! swapped under its lock, the lock is released, and only then is the menu
//! built (on the main thread). Window creation runs on a helper thread
//! (building a webview waits for the event loop), guarded against a second
//! concurrent creation.
//!
//! # Window and residency
//!
//! - Closing the window destroys it (the webview's memory is freed; restore
//!   sessions and previews are dropped, an open prompt answers Cancel) but
//!   the app stays in the tray; "Open" creates it again. On Windows the first
//!   close shows a one-time notice.
//! - macOS: the Dock icon is shown only while the window exists (activation
//!   policy Regular / Accessory).
//! - The webview may only show the app itself: navigation to anything else
//!   is refused and new windows are denied (no network, 11.19).
//! - Quit: the run is cancelled, prompts answer Cancel, the worker is given
//!   up to [`QUIT_WAIT`] to stop (the lock and run slot are guards, released
//!   when the run returns), then the process exits; the event loop is never
//!   blocked while waiting.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Emitter, Manager, Url, WebviewWindowBuilder};
use tauri_plugin_notification::NotificationExt;

use crate::backend::{Backend, PauseKind, lock};
use crate::dto::StatusDto;
use crate::i18n::{Lang, Msg, t};
use crate::queue::Job;
use crate::ui::Ui;

pub const MAIN_WINDOW: &str = "main";
pub const TRAY_ID: &str = "main";
/// How long quitting waits for the current run to stop.
pub const QUIT_WAIT: Duration = Duration::from_secs(15);

pub struct TauriUi {
    pub app: AppHandle,
}

impl TauriUi {
    /// Runs `f` on the main thread without waiting for it.
    fn post(&self, f: impl FnOnce(&AppHandle) + Send + 'static) {
        let app = self.app.clone();
        let _ = self.app.run_on_main_thread(move || f(&app));
    }
}

impl Ui for TauriUi {
    fn emit_value(&self, event: &str, payload: serde_json::Value) {
        let event = event.to_string();
        self.post(move |app| {
            let _ = app.emit(&event, payload);
        });
    }

    fn has_window(&self) -> bool {
        self.app.get_webview_window(MAIN_WINDOW).is_some()
    }

    fn show_window(&self) {
        self.post(show_main);
    }

    fn notify(&self, title: &str, body: &str) {
        let (title, body) = (title.to_string(), body.to_string());
        self.post(move |app| {
            let _ = app.notification().builder().title(title).body(body).show();
        });
    }

    fn status_changed(&self, status: &StatusDto) {
        let key = TrayKey::of(status);
        self.post(move |app| apply_tray(app, key));
    }
}

fn backend(app: &AppHandle) -> Option<Arc<Backend>> {
    app.try_state::<Arc<Backend>>().map(|s| Arc::clone(&s))
}

// ------------------------------------------------------------------ window

/// Set while the main window is being created (a second "Open" meanwhile
/// does nothing).
static CREATING: AtomicBool = AtomicBool::new(false);

/// Shows and focuses the main window, creating it when it was closed. Call
/// on the main thread (window creation itself is moved to a helper thread).
pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN_WINDOW) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    if CREATING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        create_main(&app);
        CREATING.store(false, Ordering::SeqCst);
    });
}

/// Whether the webview may navigate to `url`: the app's own content only
/// (`tauri://localhost`, `http(s)://tauri.localhost`), plus the dev server
/// in debug builds.
pub fn is_local(url: &Url, dev_url: Option<&Url>) -> bool {
    let host = url.host_str().unwrap_or("");
    match url.scheme() {
        "tauri" => host == "localhost",
        "http" | "https" if host == "tauri.localhost" => true,
        _ => dev_url.is_some_and(|d| {
            url.scheme() == d.scheme()
                && url.host_str() == d.host_str()
                && url.port_or_known_default() == d.port_or_known_default()
        }),
    }
}

fn create_main(app: &AppHandle) {
    if app.get_webview_window(MAIN_WINDOW).is_some() {
        return;
    }
    let Some(cfg) = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW)
        .cloned()
    else {
        return;
    };
    let dev_url = if cfg!(debug_assertions) {
        app.config().build.dev_url.clone()
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    let built = WebviewWindowBuilder::from_config(app, &cfg).and_then(|b| {
        b.on_navigation(move |url| is_local(url, dev_url.as_ref()))
            .on_new_window(|_, _| NewWindowResponse::Deny)
            .build()
    });
    match built {
        Ok(w) => {
            let _ = w.set_focus();
        }
        Err(e) => eprintln!("cannot open the window: {e}"),
    }
}

/// Small UI facts kept by the shell (`<config dir>/ui-state.json`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct UiState {
    close_notice_shown: bool,
}

fn ui_state_path(app: &AppHandle) -> Option<PathBuf> {
    backend(app).map(|b| b.config_dir.join("ui-state.json"))
}

/// The main window is closing (it is destroyed; the app stays in the tray).
pub fn on_main_close_requested(app: &AppHandle) {
    if !cfg!(windows) {
        return;
    }
    let Some(path) = ui_state_path(app) else {
        return;
    };
    let mut state: UiState = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if state.close_notice_shown {
        return;
    }
    state.close_notice_shown = true;
    if let Ok(bytes) = serde_json::to_vec_pretty(&state) {
        let _ = gitignored_backup_core::dest::atomic_write(&path, &bytes);
    }
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    let lang = backend(app).map(|b| b.lang()).unwrap_or(Lang::En);
    app.dialog()
        .message(t(lang, Msg::StillRunningBody))
        .title(t(lang, Msg::StillRunningTitle))
        .kind(MessageDialogKind::Info)
        .show(|_| {});
}

/// The main window is gone: an open prompt answers Cancel (11.20), restore
/// sessions (with their unlocked keys) and previews are dropped; on macOS
/// the Dock icon goes away.
pub fn on_main_destroyed(app: &AppHandle) {
    if let Some(b) = backend(app) {
        b.confirm.cancel_pending();
        b.clear_sessions();
    }
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
}

// -------------------------------------------------------------------- quit

/// Quits safely (see the module docs). Returns at once; the exit happens on
/// a helper thread once the worker stopped (or after [`QUIT_WAIT`]).
pub fn quit(app: &AppHandle) {
    let Some(b) = backend(app) else {
        app.exit(0);
        return;
    };
    b.begin_shutdown();
    exit_when_stopped(app, b, 0);
}

/// Waits (off the event loop) for the worker to stop, then exits with
/// `code`.
pub fn exit_when_stopped(app: &AppHandle, b: Arc<Backend>, code: i32) {
    let app = app.clone();
    std::thread::spawn(move || {
        if !b.wait_stopped(QUIT_WAIT) {
            eprintln!("the current run did not stop in time; exiting anyway");
        }
        app.exit(code);
    });
}

// -------------------------------------------------------------------- tray

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayKey {
    lang: Lang,
    paused: bool,
    busy: bool,
}

impl TrayKey {
    fn of(st: &StatusDto) -> Self {
        Self {
            lang: st.language,
            paused: st.paused,
            busy: st.current.is_some(),
        }
    }
}

/// The last tray state applied (the menu is rebuilt only on change).
#[derive(Default)]
pub struct TrayState(Mutex<Option<TrayKey>>);

fn build_menu(app: &AppHandle, key: TrayKey) -> tauri::Result<Menu<tauri::Wry>> {
    let l = key.lang;
    let run = MenuItem::with_id(app, "run_all", t(l, Msg::TrayRunAll), true, None::<&str>)?;
    let hour = MenuItem::with_id(
        app,
        "pause_hour",
        t(l, Msg::TrayPauseHour),
        true,
        None::<&str>,
    )?;
    let today = MenuItem::with_id(
        app,
        "pause_today",
        t(l, Msg::TrayPauseToday),
        true,
        None::<&str>,
    )?;
    let forever = MenuItem::with_id(
        app,
        "pause_until_resumed",
        t(l, Msg::TrayPauseUntilResumed),
        true,
        None::<&str>,
    )?;
    let pause = Submenu::with_id_and_items(
        app,
        "pause",
        t(l, Msg::TrayPause),
        !key.paused,
        &[&hour, &today, &forever],
    )?;
    let resume = MenuItem::with_id(
        app,
        "resume",
        t(l, Msg::TrayResume),
        key.paused,
        None::<&str>,
    )?;
    let open = MenuItem::with_id(app, "open", t(l, Msg::TrayOpen), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", t(l, Msg::TrayQuit), true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    Menu::with_items(app, &[&run, &pause, &resume, &sep1, &open, &sep2, &quit])
}

fn tooltip(key: TrayKey) -> &'static str {
    if key.busy {
        t(key.lang, Msg::TooltipRunning)
    } else if key.paused {
        t(key.lang, Msg::TooltipPaused)
    } else {
        t(key.lang, Msg::TooltipIdle)
    }
}

/// Main thread (menu events are delivered there). Backend calls only take
/// short locks and post their UI updates.
fn on_menu(app: &AppHandle, id: &str) {
    let Some(b) = backend(app) else { return };
    match id {
        "run_all" => {
            let _ = b.submit(Job::RunAll);
        }
        "pause_hour" => b.pause(PauseKind::OneHour),
        "pause_today" => b.pause(PauseKind::RestOfToday),
        "pause_until_resumed" => b.pause(PauseKind::UntilResumed),
        "resume" => b.resume(),
        "open" => show_main(app),
        "quit" => quit(app),
        _ => {}
    }
}

/// Creates the tray icon (setup, main thread).
pub fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let key = backend(app)
        .map(|b| TrayKey::of(&b.status()))
        .unwrap_or(TrayKey {
            lang: Lang::En,
            paused: false,
            busy: false,
        });
    let menu = build_menu(app, key)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip(tooltip(key))
        // Windows: left click opens the window, right click the menu.
        // macOS: the menu on any click, as menu bar items do.
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, ev| on_menu(app, ev.id().as_ref()))
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
                && !cfg!(target_os = "macos")
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    if let Some(state) = app.try_state::<TrayState>() {
        *lock(&state.0) = Some(key);
    }
    Ok(())
}

/// Main thread: brings the tray menu and tooltip in line with `key`. The
/// state lock is released before any Tauri call.
fn apply_tray(app: &AppHandle, key: TrayKey) {
    let Some(state) = app.try_state::<TrayState>() else {
        return;
    };
    let changed = {
        let mut last = lock(&state.0);
        if *last == Some(key) {
            false
        } else {
            *last = Some(key);
            true
        }
    };
    if !changed {
        return;
    }
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Ok(menu) = build_menu(app, key) {
        let _ = tray.set_menu(Some(menu));
    }
    let _ = tray.set_tooltip(Some(tooltip(key)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn only_the_app_itself_may_be_shown() {
        let dev = u("http://localhost:1420");
        for ok in [
            "tauri://localhost/",
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/assets/x.js",
        ] {
            assert!(is_local(&u(ok), None), "{ok}");
        }
        for bad in [
            "https://example.com/",
            "http://localhost:1420/",
            "http://tauri.localhost.example.com/",
            "tauri://evil/",
            "file:///C:/Windows/",
            "about:blank",
            "data:text/html,hi",
        ] {
            assert!(!is_local(&u(bad), None), "{bad}");
        }
        // The dev server, only when given (debug builds).
        assert!(is_local(
            &u("http://localhost:1420/src/main.ts"),
            Some(&dev)
        ));
        assert!(!is_local(&u("http://localhost:1421/"), Some(&dev)));
        assert!(!is_local(&u("https://localhost:1420/"), Some(&dev)));
    }
}
