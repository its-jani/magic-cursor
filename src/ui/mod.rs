//! egui front end: the shared window, the overlay, settings, and the theme.

pub mod dialog;
pub mod markdown;
pub mod overlay;
pub mod settings;
pub mod shell;
pub mod theme;

pub use overlay::{clear_draft, get_saved_draft, save_draft, DraftState, OverlayRequest};
pub use shell::{present_overlay, present_settings, request_exit, run as run_ui};
