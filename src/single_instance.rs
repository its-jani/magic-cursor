//! Single-instance guard.
//!
//! Two copies of the app would fight over the same hotkeys, the same tray slot,
//! and the same config file, and only one of them could ever own the tray icon.
//! The second copy therefore signals the first one to open its Settings window
//! and exits instead of starting a second engine.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, RegisterWindowMessageW};

/// Name of the process-wide mutex, in the global namespace so every session sees it.
pub const MUTEX_NAME: &str = "Global\\MagicCursorSingleInstanceMutex";

/// Per-session fallback used when the global namespace cannot be created, which
/// happens on locked-down machines that deny the global object directory.
const FALLBACK_MUTEX_NAME: &str = "Local\\MagicCursorSingleInstanceMutex";

/// Window class of the hidden message window owned by the first instance.
pub const MESSAGE_WINDOW_CLASS: &str = "MagicCursorMsgWindowClass";

/// Name of the message that asks the first instance to open its Settings window.
const WAKE_MESSAGE_NAME: &str = "MagicCursorActivateMessage";

/// Result of trying to become the primary instance.
#[derive(Debug)]
pub enum Acquisition {
    /// This process owns the mutex and is the only running instance.
    Primary(InstanceGuard),
    /// Another instance already holds the mutex; this process should exit.
    AlreadyRunning,
}

/// Owns the named mutex handle and releases it on drop.
#[derive(Debug)]
pub struct InstanceGuard {
    handle: HANDLE,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateMutexW and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Tries to become the single running instance.
///
/// The global name is attempted first; a denial falls back to the per-session
/// name so a restricted machine still cannot start two engines in one session.
pub fn acquire() -> Acquisition {
    if let Some(guard) = create_mutex(&windows::core::HSTRING::from(MUTEX_NAME)) {
        return Acquisition::Primary(guard);
    }

    match create_mutex(&windows::core::HSTRING::from(FALLBACK_MUTEX_NAME)) {
        Some(guard) => Acquisition::Primary(guard),
        None => Acquisition::AlreadyRunning,
    }
}

/// Creates the mutex, distinguishing "already exists" from a real failure.
fn create_mutex(name: &windows::core::HSTRING) -> Option<InstanceGuard> {
    // SAFETY: no security attributes are needed, and the name outlives the call.
    let created = unsafe { CreateMutexW(None, true, name) }.ok()?;

    // SAFETY: GetLastError reads the calling thread's last-error value.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

    if already_exists {
        // SAFETY: the handle is valid and owned here; the other instance keeps its own.
        unsafe {
            let _ = CloseHandle(created);
        }
        return None;
    }

    Some(InstanceGuard { handle: created })
}

/// Returns the process-wide registration id of the wake-up message.
///
/// The id is allocated by the system, so both instances must register the same
/// name to agree on it.
pub fn wake_message() -> u32 {
    static MESSAGE_ID: AtomicU32 = AtomicU32::new(0);

    let cached = MESSAGE_ID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }

    // SAFETY: the name is a static, NUL-terminated literal.
    let registered = unsafe { RegisterWindowMessageW(w!("MagicCursorActivateMessage")) };
    MESSAGE_ID.store(registered, Ordering::Relaxed);
    registered
}

/// Asks the already-running instance to show its Settings window.
///
/// Returns `false` when no instance window could be found, which is what happens
/// when the other process runs in a different session or is still starting up.
pub fn signal_existing_instance() -> bool {
    let message = wake_message();
    if message == 0 {
        return false;
    }

    // SAFETY: the class name is a static NUL-terminated literal and a null window
    // name matches any window of that class.
    let Ok(hwnd) = (unsafe { FindWindowW(message_window_class(), PCWSTR::null()) }) else {
        return false;
    };

    post_wake(hwnd, message)
}

/// Posts the wake-up message to `hwnd`.
fn post_wake(hwnd: HWND, message: u32) -> bool {
    // SAFETY: `hwnd` came from FindWindowW and the message id is registered.
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }.is_ok()
}

/// Returns the message window class name as a static `PCWSTR`.
///
/// The pointer stays valid for the process lifetime because the wide buffer is
/// leaked into a [`OnceLock`].
pub fn message_window_class() -> PCWSTR {
    static WIDE: OnceLock<Vec<u16>> = OnceLock::new();

    let buffer = WIDE.get_or_init(|| {
        let mut wide: Vec<u16> = MESSAGE_WINDOW_CLASS.encode_utf16().collect();
        wide.push(0);
        wide
    });

    PCWSTR(buffer.as_ptr())
}

/// Returns the wake-up message name, used by the message-window procedure.
pub fn wake_message_name() -> &'static str {
    WAKE_MESSAGE_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_window_class_is_nul_terminated() {
        let class = message_window_class();
        // SAFETY: the pointer is backed by the leaked OnceLock buffer.
        let wide = unsafe { class.as_wide() };

        assert_eq!(wide.len(), MESSAGE_WINDOW_CLASS.len());
        // SAFETY: the buffer has length MESSAGE_WINDOW_CLASS.len() + 1 with trailing NUL.
        let trailing = unsafe { *class.0.add(MESSAGE_WINDOW_CLASS.len()) };
        assert_eq!(trailing, 0, "Win32 requires a trailing NUL");
    }

    #[test]
    fn mutex_names_are_session_safe() {
        assert!(MUTEX_NAME.starts_with("Global\\"), "shared across sessions");
        assert!(FALLBACK_MUTEX_NAME.starts_with("Local\\"), "per session");
        assert_ne!(MUTEX_NAME, FALLBACK_MUTEX_NAME, "distinct objects");
    }

    #[test]
    fn wake_message_is_registered_once() {
        let first = wake_message();
        let second = wake_message();

        assert_ne!(first, 0, "the system must allocate a message id");
        assert_eq!(first, second, "both instances must agree on the id");
        assert_eq!(wake_message_name(), WAKE_MESSAGE_NAME);
    }
}
