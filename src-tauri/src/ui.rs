//! What the backend needs from the UI layer, as a trait so that the worker,
//! the scheduler loop and the confirmation bridge can be tested without
//! Tauri. [`crate::shell::TauriUi`] is the real implementation.
//!
//! Rule: every method returns at once and never waits for the main thread
//! (the Tauri implementation posts the work to it, fire-and-forget), and
//! callers never hold a backend lock while calling (see `backend` module
//! docs).

use serde::Serialize;

use crate::dto::StatusDto;

/// Event names sent to the webview (mirrored in `src/lib/api.ts`).
pub mod events {
    /// A run started: `RunStartedEvent`.
    pub const RUN_STARTED: &str = "run-started";
    /// Copy progress of the current run, at most ~10 per second:
    /// `RunProgressEvent`.
    pub const RUN_PROGRESS: &str = "run-progress";
    /// A run (or cleanup) finished: `RunFinishedEvent`.
    pub const RUN_FINISHED: &str = "run-finished";
    /// The run asks the user something: `ConfirmEvent`.
    pub const CONFIRM_REQUEST: &str = "confirm-request";
    /// A prompt was answered, timed out or withdrawn: `{ id }`.
    pub const CONFIRM_CLOSED: &str = "confirm-closed";
    /// Scheduler / watcher / pause / queue / warnings: `StatusDto`.
    pub const STATUS: &str = "status-changed";
    /// `config.json` changed (UI edit, run patch, import): no payload.
    pub const CONFIG_CHANGED: &str = "config-changed";
    /// The dashboard's attention list may have changed: no payload.
    pub const ATTENTION_CHANGED: &str = "attention-changed";
    /// Restore progress: `RestoreProgressEvent`.
    pub const RESTORE_PROGRESS: &str = "restore-progress";
}

pub trait Ui: Send + Sync + 'static {
    /// Sends an event to the webview (no-op when no window is open).
    fn emit_value(&self, event: &str, payload: serde_json::Value);
    /// Whether the main window exists.
    fn has_window(&self) -> bool;
    /// Opens (or focuses) the main window.
    fn show_window(&self);
    /// Shows an OS notification.
    fn notify(&self, title: &str, body: &str);
    /// The status changed: the tray menu / tooltip should follow.
    fn status_changed(&self, status: &StatusDto);
}

/// Serializes and emits (serialization errors are dropped: payloads are our
/// own types).
pub fn emit<T: Serialize>(ui: &dyn Ui, event: &str, payload: &T) {
    if let Ok(v) = serde_json::to_value(payload) {
        ui.emit_value(event, v);
    }
}

/// A UI that records what it was asked to do (tests). With `probe` set, it
/// also records every call made while a backend lock was held.
#[cfg(test)]
#[derive(Default)]
pub struct TestUi {
    pub events: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    pub notifications: std::sync::Mutex<Vec<(String, String)>>,
    pub window: std::sync::atomic::AtomicBool,
    pub shown: std::sync::atomic::AtomicUsize,
    pub probe: std::sync::OnceLock<std::sync::Weak<crate::backend::Backend>>,
    pub violations: std::sync::Mutex<Vec<String>>,
    pub calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl TestUi {
    pub fn events_named(&self, name: &str) -> Vec<serde_json::Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn check(&self, what: &str) {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(b) = self.probe.get().and_then(std::sync::Weak::upgrade) {
            let held = b.held_locks();
            if !held.is_empty() {
                self.violations
                    .lock()
                    .unwrap()
                    .push(format!("{what} while holding {held:?}"));
            }
        }
    }
}

#[cfg(test)]
impl Ui for TestUi {
    fn emit_value(&self, event: &str, payload: serde_json::Value) {
        self.check(event);
        self.events
            .lock()
            .unwrap()
            .push((event.to_string(), payload));
    }
    fn has_window(&self) -> bool {
        self.check("has_window");
        self.window.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn show_window(&self) {
        self.check("show_window");
        self.shown.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.window.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn notify(&self, title: &str, body: &str) {
        self.check("notify");
        self.notifications
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
    }
    fn status_changed(&self, _status: &StatusDto) {
        self.check("status_changed");
    }
}
