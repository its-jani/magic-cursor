//! `MagicCursor`: a screen-aware AI overlay that lives under the cursor.
//!
//! The process owns one UI thread: the main thread runs the `eframe` event loop
//! that hosts every window Magic Cursor ever shows. Creating that window costs an
//! OpenGL/ANGLE context, so it is created once, hidden, at startup, and later
//! activations only flip its visibility (see [`ui::shell`]).
//!
//! A worker thread receives trigger events, captures the monitor under the
//! cursor, extracts UI Automation hotspots, and hands the result to the UI thread
//! through a channel. Everything diagnostic goes to a rotating log file, because
//! a `windows`-subsystem binary has no visible stderr.

#![windows_subsystem = "windows"]

pub mod ai;
pub mod audio;
pub mod automation;
pub mod capture;
pub mod config;
pub mod history;
pub mod hooks;
pub mod logging;
pub mod single_instance;
pub mod startup;
pub mod tray;
pub mod ui;
pub mod updater;

use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, PostQuitMessage, RegisterClassW,
    WINDOW_EX_STYLE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use ai::AiClient;
use automation::{DetectedHotspot, UIAutomationExtractor};
use capture::{capture_monitor_at, CapturedFrame};
use config::{Config, Provider};
use hooks::mouse_keyboard::{
    get_current_cursor_pos, HotkeyDefinition, HotkeyManager, TriggerEvent, TriggerSource,
};
use hooks::{KeyboardHookHandle, WiggleDetectorHandle};
use single_instance::InstanceGuard;
use tray::{
    TrayIcon, ID_TRAY_EXIT, ID_TRAY_OPEN_CONFIG, ID_TRAY_OPEN_FOLDER, ID_TRAY_OPEN_LOG,
    ID_TRAY_SETTINGS, ID_TRAY_TOGGLE_PAUSE, ID_TRAY_TRIGGER, WM_TRAY_CALLBACK,
};
use ui::{dialog, present_overlay, present_settings, request_exit, run_ui, OverlayRequest};

/// Hotkey id of the user-configured shortcut.
const PRIMARY_HOTKEY_ID: i32 = 101;
/// Hotkey id of the `Ctrl+Alt+G` fallback.
const FALLBACK_HOTKEY_ID: i32 = 102;
/// Hotkey id of the `Alt+Space` conflict-free fallback.
const ALT_SPACE_HOTKEY_ID: i32 = 103;
/// Hotkey id of the `Ctrl+Shift+Space` conflict-free fallback.
const CTRL_SHIFT_SPACE_HOTKEY_ID: i32 = 104;

/// Minimum gap between two tray activations, so the `WM_LBUTTONUP` of a
/// double-click does not queue a second overlay behind the first one.
const TRAY_CLICK_DEBOUNCE: Duration = Duration::from_millis(600);

/// Thread name of the worker that captures and prepares overlay requests.
const WORKER_THREAD_NAME: &str = "magic-cursor-overlay-worker";

/// Tooltip of the tray icon.
const TRAY_TOOLTIP: &str = "Magic Cursor — click to activate (Win+Shift+G / Wiggle)";

/// Sink for trigger events; `None` until `main` installs the channel.
static TRIGGER_SENDER: Mutex<Option<Sender<TriggerEvent>>> = Mutex::new(None);

/// Timestamp of the last tray activation, used to fold double-clicks into one.
static LAST_TRAY_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);

/// Window procedure of the message-only window that receives hotkey and tray events.
///
/// SAFETY: the system calls this with messages and parameters that match
/// `WNDCLASSW` registration; anything unrecognised is forwarded to
/// `DefWindowProcW`, which is what makes the parameter interpretation sound.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == single_instance::wake_message() {
        // A second copy of the executable started: surface the settings window
        // instead of letting it collide on hotkeys and the tray slot.
        logging::info(format_args!(
            "a second instance asked for the settings window"
        ));
        present_settings();
        return LRESULT(0);
    }

    match message {
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            let is_trigger_hotkey = (PRIMARY_HOTKEY_ID..=CTRL_SHIFT_SPACE_HOTKEY_ID).contains(&id);

            if is_trigger_hotkey && TrayIcon::pause_state().is_running() {
                send_trigger(TriggerSource::Hotkey);
            }

            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let event = lparam.0 as u32;

            if event == WM_RBUTTONUP {
                TrayIcon::show_context_menu(hwnd);
            } else if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                // Direct clicks always activate, even while paused, so the mouse
                // remains a reliable path when every hotkey is conflicting.
                send_trigger(TriggerSource::Tray);
            }

            LRESULT(0)
        }
        WM_COMMAND => {
            handle_menu_command(wparam.0, hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            logging::info(format_args!("the message window was destroyed"));
            // SAFETY: posts the quit message for this thread's message loop.
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: unhandled messages are forwarded to the default procedure,
            // which is the documented contract for `WNDCLASSW::lpfnWndProc`.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
    }
}

/// Dispatches a tray menu command.
fn handle_menu_command(command: usize, hwnd: HWND) {
    match command {
        ID_TRAY_TRIGGER => send_trigger(TriggerSource::Tray),
        ID_TRAY_TOGGLE_PAUSE => toggle_pause(),
        ID_TRAY_SETTINGS => send_trigger(TriggerSource::Settings),
        ID_TRAY_OPEN_CONFIG => open_in_explorer(&Config::config_path()),
        ID_TRAY_OPEN_FOLDER => open_in_explorer(&Config::config_dir()),
        ID_TRAY_OPEN_LOG => open_log_file(),
        ID_TRAY_EXIT => exit(hwnd),
        _ => {}
    }
}

/// Flips the pause state for both the tray and the wiggle detector.
fn toggle_pause() {
    let next = TrayIcon::pause_state().toggled();
    TrayIcon::set_pause_state(next);
    WiggleDetectorHandle::set_enabled(next.is_running());
    logging::info(format_args!("triggers are now {next:?}"));
}

/// Closes the UI, which ends the event loop and lets the process exit.
fn exit(hwnd: HWND) {
    logging::info(format_args!("exit requested from the tray menu"));

    if request_exit() {
        return;
    }

    // SAFETY: `hwnd` is the window this procedure belongs to, and the quit
    // message terminates the loop that owns it.
    unsafe {
        let _ = DestroyWindow(hwnd);
        PostQuitMessage(0);
    }
}

/// Sends a trigger event to the worker thread, if it is still listening.
fn send_trigger(source: TriggerSource) {
    if matches!(source, TriggerSource::Tray | TriggerSource::Settings) {
        let mut last = LAST_TRAY_TRIGGER
            .lock()
            .expect("tray debounce lock poisoned");
        let now = Instant::now();
        if last.is_some_and(|previous| now.duration_since(previous) < TRAY_CLICK_DEBOUNCE) {
            return;
        }
        *last = Some(now);
    }

    let (cursor_x, cursor_y) = get_current_cursor_pos();

    let sender = TRIGGER_SENDER.lock().expect("trigger sender lock poisoned");
    if let Some(tx) = sender.as_ref() {
        let _ = tx.send(TriggerEvent {
            source,
            cursor_x,
            cursor_y,
        });
    }
}

/// Opens a path in File Explorer.
fn open_in_explorer(path: &Path) {
    if let Err(err) = std::process::Command::new("explorer").arg(path).spawn() {
        logging::warn(format_args!("could not open {}: {err}", path.display()));
    }
}

/// Opens the diagnostic log, or its folder when it has not been created yet.
fn open_log_file() {
    let log = logging::log_path();
    let target = if log.exists() {
        log
    } else {
        Config::config_dir()
    };

    open_in_explorer(&target);
}

/// Runs the overlay once per trigger event on a dedicated worker thread.
fn spawn_overlay_worker(config: Arc<Config>, receiver: std::sync::mpsc::Receiver<TriggerEvent>) {
    let spawned = std::thread::Builder::new()
        .name(WORKER_THREAD_NAME.to_string())
        .spawn(move || {
            let ai_client = AiClient::new();
            let extractor = UIAutomationExtractor::new();

            while let Ok(event) = receiver.recv() {
                handle_trigger(&event, &ai_client, &extractor, &config);
            }
        });

    if let Err(err) = spawned {
        logging::error(format_args!("could not spawn the overlay worker: {err}"));
    }
}

/// Captures the monitor under the cursor and asks the UI thread to show it.
fn handle_trigger(
    event: &TriggerEvent,
    ai_client: &AiClient,
    extractor: &UIAutomationExtractor,
    fallback: &Config,
) {
    // Re-read the file so a key saved in the settings window applies to the very
    // next activation without restarting the app.
    let current = Config::load_from(&Config::config_path()).unwrap_or_else(|_| fallback.clone());

    if event.source == TriggerSource::Settings {
        present_settings();
        return;
    }

    // Direct tray activation bypasses pause; hotkeys and wiggles do not.
    if !TrayIcon::pause_state().is_running() && event.source != TriggerSource::Tray {
        logging::info(format_args!(
            "trigger from {:?} ignored while paused",
            event.source
        ));
        return;
    }

    // First run without credentials: open the settings window instead of an
    // overlay that could only answer with an API error.
    if current.api.api_key.trim().is_empty() && current.api.provider != Provider::Ollama {
        logging::warn(format_args!(
            "no API key configured; opening the settings window"
        ));
        present_settings();
        return;
    }

    // Capture first: the frame has to match the screen the user saw when the
    // trigger fired. DXGI failures fall back to GDI inside the capture module.
    let (frame, bounds) = capture_monitor_at(event.cursor_x, event.cursor_y);
    let hotspots = extractor.extract_hotspots_near_cursor(event.cursor_x, event.cursor_y);

    log_capture(event, frame.as_ref(), &hotspots);

    present_overlay(OverlayRequest {
        config: current,
        frame,
        hotspots,
        cursor: (event.cursor_x, event.cursor_y),
        bounds,
        ai_client: ai_client.clone(),
    });
}

/// Records what the capture produced, which is the first thing support needs.
fn log_capture(event: &TriggerEvent, frame: Option<&CapturedFrame>, hotspots: &[DetectedHotspot]) {
    let dimensions = frame.map_or_else(
        || "no frame".to_string(),
        |capture| format!("{}x{} px", capture.width, capture.height),
    );

    logging::info(format_args!(
        "trigger from {:?} at ({}, {}): {dimensions}, {} hotspot(s)",
        event.source,
        event.cursor_x,
        event.cursor_y,
        hotspots.len()
    ));
}

/// Creates the hidden message window that receives hotkey and tray callbacks.
fn create_message_window() -> windows::core::Result<HWND> {
    let class_name = single_instance::message_window_class();

    // SAFETY: the class is registered before the window is created, and both use
    // the same process-lifetime class name buffer.
    unsafe {
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: HINSTANCE(std::ptr::null_mut()),
            lpszClassName: class_name,
            ..WNDCLASSW::default()
        };
        RegisterClassW(&window_class);

        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("MagicCursorBackgroundWindow"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
}

/// Registers the configured hotkey with a fallback chain for OS-reserved
/// combinations, returning the manager and the low-level keyboard hook used
/// when every `RegisterHotKey` attempt failed. Both release on drop.
fn register_hotkeys(
    hwnd: HWND,
    config: &Config,
    trigger_tx: &Sender<TriggerEvent>,
) -> (HotkeyManager, Option<KeyboardHookHandle>) {
    let mut hotkeys = HotkeyManager::new(hwnd);
    if !config.general.activation_mode.uses_hotkey() {
        logging::info(format_args!(
            "the hotkey trigger is disabled in config.toml"
        ));
        return (hotkeys, None);
    }

    let primary = HotkeyDefinition::parse(&config.general.hotkey)
        .unwrap_or_else(HotkeyDefinition::default_magic);
    let primary_ok = hotkeys.register(PRIMARY_HOTKEY_ID, &primary);
    if primary_ok {
        logging::info(format_args!("registered the hotkey {}", primary.display));
    } else {
        logging::warn(format_args!(
            "{} is reserved by Windows or owned by another application",
            primary.display
        ));
    }

    let fallback = HotkeyDefinition::fallback_magic();
    let fallback_ok = hotkeys.register(FALLBACK_HOTKEY_ID, &fallback);
    if !fallback_ok {
        logging::warn(format_args!("{} is also unavailable", fallback.display));
    }

    // Windows 11 reserves several Win-key combinations; fall back to
    // conflict-free space shortcuts when the configured one is blocked.
    if !primary_ok {
        for (id, candidate) in [
            (ALT_SPACE_HOTKEY_ID, HotkeyDefinition::alt_space()),
            (
                CTRL_SHIFT_SPACE_HOTKEY_ID,
                HotkeyDefinition::ctrl_shift_space(),
            ),
        ] {
            if hotkeys.register(id, &candidate) {
                logging::info(format_args!(
                    "registered the fallback {}",
                    candidate.display
                ));
                break;
            }
        }
    }

    let keyboard_hook = start_keyboard_hook(&primary, primary_ok, fallback_ok, trigger_tx);
    (hotkeys, keyboard_hook)
}

/// Starts the low-level hook used when `RegisterHotKey` refused every shortcut.
fn start_keyboard_hook(
    primary: &HotkeyDefinition,
    primary_ok: bool,
    fallback_ok: bool,
    trigger_tx: &Sender<TriggerEvent>,
) -> Option<KeyboardHookHandle> {
    if primary_ok || fallback_ok {
        return None;
    }

    let hook = KeyboardHookHandle::start(primary, trigger_tx.clone());
    if hook.is_some() {
        logging::info(format_args!(
            "capturing {} through the low-level keyboard hook",
            primary.display
        ));
    } else {
        logging::warn(format_args!(
            "no hotkey could be registered; use the tray icon"
        ));
    }

    hook
}

/// Enables Per-Monitor V2 DPI awareness before any window exists.
///
/// Without it the process is DPI-unaware, Windows virtualizes the coordinates,
/// and a capture of a 150% monitor comes back blurred and offset.
fn enable_per_monitor_dpi() {
    // SAFETY: the call takes a constant and has no memory contract; it only
    // fails when the awareness was already chosen, which is harmless.
    let result =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    if let Err(err) = result {
        logging::warn(format_args!(
            "per-monitor V2 DPI awareness was refused: {err}"
        ));
    } else {
        logging::info(format_args!("per-monitor V2 DPI awareness enabled"));
    }
}

/// Loads `config.toml`, warning the user when it could not be created.
fn load_configuration() -> Arc<Config> {
    let (config, config_path) = Config::load_or_create();

    if config_path.exists() {
        logging::info(format_args!(
            "configuration loaded from {}",
            config_path.display()
        ));
    } else {
        logging::error(format_args!(
            "configuration could not be created at {}",
            config_path.display()
        ));
        dialog::show_warning(&format!(
            "Magic Cursor could not create its configuration file at:\n{}\n\n\
             The app runs with defaults, but settings will not persist. \
             Check that %APPDATA% is writable.",
            config_path.display()
        ));
    }

    Arc::new(config)
}

/// Adds the tray icon and reports whether the shell accepted it.
fn create_tray(hwnd: HWND) -> Option<TrayIcon> {
    let tray = TrayIcon::new(hwnd, TRAY_TOOLTIP);

    if tray.is_some() {
        logging::info(format_args!("tray icon registered"));
    } else {
        logging::warn(format_args!("the tray icon was rejected by the shell"));
    }

    tray
}

/// Starts the cursor wiggle detector when the configuration asks for it.
fn start_wiggle(config: &Config, trigger_tx: Sender<TriggerEvent>) -> Option<WiggleDetectorHandle> {
    if !config.general.activation_mode.uses_wiggle() {
        return None;
    }

    WiggleDetectorHandle::start(
        config.general.wiggle_sensitivity,
        config.general.wiggle_window_ms,
        config.general.wiggle_cooldown_ms,
        trigger_tx,
    )
}

/// Builds the message window, tray icon, triggers, worker, and event loop.
fn start_application(instance: InstanceGuard) {
    // Holding the guard for the whole run is what makes the instance unique.
    let _instance = instance;
    let config = load_configuration();

    let (trigger_tx, trigger_rx) = channel::<TriggerEvent>();
    *TRIGGER_SENDER.lock().expect("trigger sender lock poisoned") = Some(trigger_tx.clone());

    let Ok(hwnd) = create_message_window() else {
        logging::error(format_args!(
            "the background message window could not be created"
        ));
        dialog::show_error(
            "Magic Cursor could not create its background message window.\n\n\
             Hotkeys and the tray icon cannot work without it, so the app will exit.",
        );
        return;
    };

    let _tray = create_tray(hwnd);
    let _hotkeys = register_hotkeys(hwnd, &config, &trigger_tx);
    let _wiggle = start_wiggle(&config, trigger_tx);
    spawn_overlay_worker(Arc::clone(&config), trigger_rx);

    logging::info(format_args!("entering the UI event loop"));

    if let Err(err) = run_ui() {
        logging::error(format_args!("the UI event loop failed: {err}"));
        dialog::show_error(&format!(
            "Magic Cursor could not open its window.\n\n\
             Graphics error: {err}\n\n\
             This can happen on remote desktop sessions or when the GPU driver \
             refuses a rendering context. The tray icon keeps working; try \
             again after updating your graphics driver.\n\n\
             Details: {}",
            logging::log_path().display()
        ));
    }

    logging::info(format_args!("event loop finished; exiting"));
}

fn main() {
    if let Err(err) = logging::init() {
        eprintln!("[magic-cursor] could not open the log file: {err}");
    }
    logging::info(format_args!(
        "magic-cursor {} starting ({} DPI awareness requested)",
        env!("CARGO_PKG_VERSION"),
        "per-monitor v2"
    ));

    enable_per_monitor_dpi();

    let instance = match single_instance::acquire() {
        single_instance::Acquisition::Primary(guard) => {
            logging::info(format_args!("single-instance mutex acquired"));
            guard
        }
        single_instance::Acquisition::AlreadyRunning => {
            logging::info(format_args!(
                "another instance owns the mutex; asking it for the settings window"
            ));
            if !single_instance::signal_existing_instance() {
                logging::warn(format_args!("the running instance could not be reached"));
            }
            return;
        }
    };

    // The Tokio runtime backs the streaming HTTP requests. Entering it here (and
    // keeping the guard alive) lets the UI thread spawn tasks from the overlay.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("Tokio runtime must start before any AI request is made");
    let _runtime_guard = runtime.enter();

    start_application(instance);
}
