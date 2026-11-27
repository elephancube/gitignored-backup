//! OS wake-from-sleep notifications (11.11). Scheduled and watch runs wait two
//! minutes after a wake; the scheduler also treats a gap of more than two
//! minutes between its once-a-minute ticks as a wake, so a missed
//! notification is covered (and platforms without an implementation rely on
//! that alone).
//!
//! - Windows: `PowerRegisterSuspendResumeNotification` with a callback
//!   (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`), the window-less form
//!   of `WM_POWERBROADCAST`.
//! - macOS: `NSWorkspaceDidWakeNotification` on the shared workspace's
//!   notification center.

/// Calls `on_wake` whenever the OS reports a wake. Returns whether an OS
/// notification could be registered. Call once, from the main thread.
#[cfg(windows)]
pub fn listen(on_wake: impl Fn() + Send + Sync + 'static) -> bool {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    };

    type Callback = Box<dyn Fn() + Send + Sync>;
    static ON_WAKE: OnceLock<Callback> = OnceLock::new();

    unsafe extern "system" fn callback(
        _context: *const c_void,
        kind: u32,
        _setting: *const c_void,
    ) -> u32 {
        if (kind == PBT_APMRESUMEAUTOMATIC || kind == PBT_APMRESUMESUSPEND)
            && let Some(f) = ON_WAKE.get()
        {
            f();
        }
        0 // ERROR_SUCCESS
    }

    if ON_WAKE.set(Box::new(on_wake)).is_err() {
        return false;
    }
    // Lives for the rest of the process, as the registration does.
    let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
        Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(callback),
            Context: std::ptr::null_mut(),
        }));
    let mut handle: *mut c_void = std::ptr::null_mut();
    // SAFETY: with DEVICE_NOTIFY_CALLBACK the recipient is a pointer to
    // DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, which is never freed; `handle` is a
    // valid out pointer.
    let r = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            (params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast(),
            &mut handle,
        )
    };
    r == 0
}

/// Calls `on_wake` whenever the OS reports a wake. Returns whether an OS
/// notification could be registered. Call once, from the main thread.
#[cfg(target_os = "macos")]
pub fn listen(on_wake: impl Fn() + Send + Sync + 'static) -> bool {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
    use objc2_foundation::NSNotification;

    let block = RcBlock::new(move |_n: NonNull<NSNotification>| on_wake());
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    // SAFETY: the name is a valid static NSString; no object filter; no
    // queue (delivered on the posting thread); the block is Send + Sync.
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidWakeNotification),
            None,
            None,
            &block,
        )
    };
    // Observe for the rest of the process.
    std::mem::forget(observer);
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn listen(_on_wake: impl Fn() + Send + Sync + 'static) -> bool {
    false
}
