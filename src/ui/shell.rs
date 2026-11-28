//! The single persistent window that hosts both UI modes.
//!
//! Creating an `eframe` window costs an OpenGL/ANGLE context, which is the most
//! fragile step on Windows 11 (remote desktop sessions, hybrid GPUs, driver
//! resets). The window is therefore created once, hidden, during startup, and
//! afterwards only its geometry, visibility, and content change.
//!
//! Background threads never call `run_native`. They store a request and call
//! [`wake`], which asks the already-running event loop for a single repaint.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use egui::{vec2, ViewportBuilder, ViewportCommand, WindowLevel};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetCursorPos, SetForegroundWindow, SetWindowPos, SWP_NOACTIVATE,
};

use super::overlay::{OverlayApp, OverlayRequest};
use super::settings::SettingsApp;
use crate::capture::{monitor_at, MonitorBounds};

/// Title of the shared window; Win32 lookups use it to find the handle.
const WINDOW_TITLE: &str = "MagicCursor";

/// Logical size of the settings card before DPI scaling.
const SETTINGS_SIZE: egui::Vec2 = egui::vec2(580.0, 640.0);

/// Logical size the window is created with, before any mode is shown.
const INITIAL_SIZE: egui::Vec2 = egui::vec2(640.0, 480.0);

/// Smallest window the user could ever need, in logical points.
const MIN_SIZE: egui::Vec2 = egui::vec2(320.0, 240.0);

/// An overlay request waiting for the next frame of the event loop.
static PENDING_OVERLAY: Mutex<Option<OverlayRequest>> = Mutex::new(None);

/// Whether the next frame should switch to the settings mode.
static SETTINGS_PENDING: AtomicBool = AtomicBool::new(false);

/// The live egui context, used to wake the hidden event loop.
static UI_CONTEXT: Mutex<Option<egui::Context>> = Mutex::new(None);

/// Asks the existing window to open the overlay on `request`.
pub fn present_overlay(request: OverlayRequest) {
    *PENDING_OVERLAY
        .lock()
        .expect("overlay request lock poisoned") = Some(request);
    wake();
}

/// Asks the existing window to switch to the settings mode.
pub fn present_settings() {
    SETTINGS_PENDING.store(true, Ordering::SeqCst);
    wake();
}

/// Asks the window to close, returning `false` before the loop has started.
pub fn request_exit() -> bool {
    let guard = UI_CONTEXT.lock().expect("UI context lock poisoned");
    let Some(ctx) = guard.as_ref() else {
        return false;
    };

    ctx.send_viewport_cmd(ViewportCommand::Close);
    true
}

/// Wakes the hidden event loop without polling.
fn wake() {
    let guard = UI_CONTEXT.lock().expect("UI context lock poisoned");
    if let Some(ctx) = guard.as_ref() {
        ctx.request_repaint();
    }
}

/// Publishes the context so other threads can wake the loop.
fn remember_context(ctx: &egui::Context) {
    let mut guard = UI_CONTEXT.lock().expect("UI context lock poisoned");
    if guard.is_none() {
        *guard = Some(ctx.clone());
    }
}

/// Which mode the shared window currently shows.
#[derive(Debug)]
enum Mode {
    /// Nothing is drawn; the window is hidden.
    Hidden,
    /// The full-monitor capture canvas.
    Overlay(Box<OverlayApp>),
    /// The Fluent settings card.
    Settings(Box<SettingsApp>),
}

/// The application object handed to `eframe`.
#[derive(Debug)]
pub struct ShellApp {
    mode: Mode,
}

impl ShellApp {
    fn new() -> Self {
        Self { mode: Mode::Hidden }
    }

    /// Opens whatever is queued by the background threads.
    fn drain_requests(&mut self, ctx: &egui::Context) {
        let pending = PENDING_OVERLAY
            .lock()
            .expect("overlay request lock poisoned")
            .take();

        if let Some(request) = pending {
            let bounds = request.bounds;
            self.mode = Mode::Overlay(Box::new(OverlayApp::new(request)));
            show_monitor_canvas(ctx, bounds);
            crate::logging::info(format_args!(
                "overlay shown on the monitor at ({}, {}) at {:.0}% scaling",
                bounds.x,
                bounds.y,
                bounds.scale * 100.0
            ));
        }

        if SETTINGS_PENDING.swap(false, Ordering::SeqCst) {
            self.mode = Mode::Settings(Box::default());
            show_settings_card(ctx);
            crate::logging::info(format_args!("settings window shown"));
        }
    }
}

impl eframe::App for ShellApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        super::theme::apply(ctx);
        remember_context(ctx);
        self.drain_requests(ctx);

        let close = match &mut self.mode {
            Mode::Hidden => false,
            Mode::Overlay(app) => app.ui(ctx),
            Mode::Settings(app) => app.ui(ctx),
        };

        if close {
            self.mode = Mode::Hidden;
            hide_window(ctx);
        }
    }

    /// Keeps the window transparent so the overlay canvas shows the desktop.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

/// Runs the shared window on the calling (main) thread.
///
/// The window starts hidden, which is what makes the OpenGL context creation
/// happen exactly once: later activations only flip visibility.
pub fn run() -> eframe::Result<()> {
    let viewport = ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size(INITIAL_SIZE)
        .with_min_inner_size(MIN_SIZE)
        .with_visible(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_taskbar(false);

    let options = eframe::NativeOptions {
        viewport,
        vsync: true,
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(|_cc| Ok(Box::new(ShellApp::new()))),
    )
}

/// Shows the window over one monitor, sized in physical pixels.
fn show_monitor_canvas(ctx: &egui::Context, bounds: MonitorBounds) {
    let scale = bounds.scale.max(1.0);

    place_window(bounds.x, bounds.y, bounds.width, bounds.height);
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(vec2(
        bounds.width as f32 / scale,
        bounds.height as f32 / scale,
    )));
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::AlwaysOnTop));
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Focus);

    focus_window();
}

/// Shows the window as a card centered on the monitor under the cursor.
fn show_settings_card(ctx: &egui::Context) {
    let bounds = cursor_monitor();
    let scale = bounds.scale.max(1.0);
    let width = (SETTINGS_SIZE.x * scale).round() as u32;
    let height = (SETTINGS_SIZE.y * scale).round() as u32;
    let x = bounds.x + (bounds.width.saturating_sub(width) / 2) as i32;
    let y = bounds.y + (bounds.height.saturating_sub(height) / 2) as i32;

    place_window(x, y, width, height);
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(SETTINGS_SIZE));
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Focus);

    focus_window();
}

/// Hides the window and drops the transient always-on-top state.
fn hide_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
}

/// Returns the monitor under the mouse, or the whole desktop as a fallback.
fn cursor_monitor() -> MonitorBounds {
    let mut point = POINT::default();
    // SAFETY: the point is a stack local written by the API.
    let positioned = unsafe { GetCursorPos(&mut point) }.is_ok();

    if positioned {
        if let Some(bounds) = monitor_at(point.x, point.y) {
            return bounds;
        }
    }

    MonitorBounds::virtual_desktop()
}

/// Positions the window in physical pixels, leaving the z-order untouched.
///
/// Using Win32 directly instead of `ViewportCommand::OuterPosition` keeps the
/// geometry exact when the source and destination monitors use different
/// scaling, because no logical-point conversion is involved.
fn place_window(x: i32, y: i32, width: u32, height: u32) {
    let Ok(hwnd) = find_window() else {
        crate::logging::warn(format_args!(
            "could not find the UI window to place it at ({x}, {y})"
        ));
        return;
    };

    // SAFETY: `hwnd` is this process's window located by title, and every
    // argument is a plain integer; `None` keeps the current z-order.
    let result = unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width as i32,
            height as i32,
            SWP_NOACTIVATE,
        )
    };

    if let Err(err) = result {
        crate::logging::warn(format_args!("SetWindowPos failed: {err}"));
    }
}

/// Brings the window to the foreground so keystrokes reach the prompt box.
fn focus_window() {
    if let Ok(hwnd) = find_window() {
        // SAFETY: the handle is this process's window; the call has no memory
        // contract and simply asks the shell for the foreground role.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// Locates the shared window by its title.
fn find_window() -> windows::core::Result<HWND> {
    // SAFETY: the window name is a static, NUL-terminated literal and the class
    // filter is the documented "any class" wildcard.
    unsafe { FindWindowW(PCWSTR::null(), w!("MagicCursor")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn the_settings_card_fits_on_a_small_laptop_screen() {
        assert!(SETTINGS_SIZE.x <= 1024.0, "must fit a 1024 px wide screen");
        assert!(SETTINGS_SIZE.y <= 768.0, "must fit a 768 px tall screen");
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn the_initial_window_is_smaller_than_a_canvas() {
        assert!(INITIAL_SIZE.x >= MIN_SIZE.x);
        assert!(INITIAL_SIZE.y >= MIN_SIZE.y);
        assert_eq!(WINDOW_TITLE, "MagicCursor");
    }
}
