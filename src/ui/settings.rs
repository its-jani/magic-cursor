//! The settings mode: provider, credentials, Windows integration, quick actions.
//!
//! Opens on the first activation while no API key is configured, and from the
//! tray menu at any time. Saving writes straight to `config.toml`, which the
//! overlay worker re-reads on every trigger.
//!
//! The window itself is owned by [`super::shell`]; this module only draws the
//! card and reports when the user asks to close it.

use std::fmt;
use std::path::{Path, PathBuf};

use egui::{
    vec2, Color32, CornerRadius, FontId, Frame, Margin, RichText, ScrollArea, Stroke, TextEdit, Ui,
    ViewportCommand,
};

use super::theme;
use crate::config::{Config, Provider, QuickActionChip};
use crate::startup;

/// Providers offered in the dropdown, in display order.
const PROVIDERS: [(Provider, &str); 4] = [
    (Provider::Gemini, "Google Gemini"),
    (Provider::Anthropic, "Anthropic Claude"),
    (Provider::Openai, "OpenAI"),
    (Provider::Ollama, "Ollama / local server"),
];

/// Fill of the settings card.
const CARD_FILL: Color32 = Color32::from_rgb(18, 21, 29);
/// Border of the settings card.
const CARD_BORDER: Color32 = Color32::from_rgb(48, 58, 78);
/// Margin kept between the card and the window edge.
const CARD_MARGIN: f32 = 8.0;
/// Height of the draggable strip at the top of the card.
const DRAG_STRIP_HEIGHT: f32 = 16.0;
/// Width of a quick-action label editor.
const CHIP_LABEL_WIDTH: f32 = 132.0;
/// Width of a quick-action prompt editor.
const CHIP_PROMPT_WIDTH: f32 = 300.0;
/// Longest chip label kept while typing.
const MAX_CHIP_LABEL_CHARS: usize = 28;
/// Text shown for a chip that has no prompt yet.
const EMPTY_CHIP_PROMPT: &str = "Describe what this chip should ask…";

/// Returns the dropdown label of a provider.
fn provider_label(provider: Provider) -> &'static str {
    PROVIDERS
        .iter()
        .find(|(candidate, _)| *candidate == provider)
        .map_or("Google Gemini", |(_, label)| *label)
}

/// Returns the muted body style used for hints.
fn muted(text: &str) -> RichText {
    RichText::new(text)
        .font(FontId::proportional(11.5))
        .color(theme::TEXT_MUTED)
}

/// Draws a labelled single-line text field.
fn text_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, password: bool) {
    ui.add_space(8.0);
    ui.label(RichText::new(label).color(theme::TEXT_PRIMARY));

    let mut edit = TextEdit::singleline(value)
        .hint_text(hint)
        .desired_width(f32::INFINITY);
    if password {
        edit = edit.password(true);
    }

    ui.add(edit);
}

/// Keeps `text` within `max_chars` characters, on a character boundary.
fn clamp_chars(text: &mut String, max_chars: usize) {
    if text.chars().count() <= max_chars {
        return;
    }

    *text = text.chars().take(max_chars).collect();
}

/// Opens `path` with its default handler, reporting the reason on failure.
fn reveal(path: &Path) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg(path)
        .spawn()
        .map(|_child| ())
        .map_err(|err| format!("Could not open {}: {err}", path.display()))
}

/// The settings form state, seeded from the current `config.toml`.
pub struct SettingsApp {
    config_path: PathBuf,
    provider: Provider,
    api_key: String,
    model: String,
    endpoint: String,
    chips: Vec<QuickActionChip>,
    launch_at_startup: bool,
    status: Option<String>,
    close_requested: bool,
}

impl fmt::Debug for SettingsApp {
    /// Renders the form with the API key redacted.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsApp")
            .field("config_path", &self.config_path)
            .field("provider", &self.provider)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("chips", &self.chips.len())
            .field("launch_at_startup", &self.launch_at_startup)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl SettingsApp {
    /// Loads the editable fields from `config.toml`, or the defaults.
    pub fn new() -> Self {
        Self::from_path(Config::config_path())
    }

    /// Loads the editable fields from a specific configuration file.
    fn from_path(config_path: PathBuf) -> Self {
        let config = Config::load_from(&config_path).unwrap_or_default();

        Self {
            config_path,
            provider: config.api.provider,
            api_key: config.api.api_key,
            model: config.api.model,
            endpoint: config.api.endpoint,
            chips: config.quick_actions.active_chips(),
            launch_at_startup: startup::is_enabled(),
            status: None,
            close_requested: false,
        }
    }

    /// Draws one frame, returning `true` when the user asked to close.
    pub fn ui(&mut self, ctx: &egui::Context) -> bool {
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            return true;
        }
        let card = ctx.screen_rect().shrink(CARD_MARGIN);

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(card), |ui| {
                    Frame::NONE
                        .fill(CARD_FILL)
                        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                        .corner_radius(CornerRadius::same(16))
                        .inner_margin(Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            self.body(ui);
                        });
                });
            });

        self.close_requested
    }

    /// Draws the header, the scrollable sections, and the footer.
    fn body(&mut self, ui: &mut Ui) {
        Self::drag_strip(ui);
        self.header(ui);
        ui.add_space(10.0);

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.api_section(ui);
                ui.add_space(14.0);
                self.windows_section(ui);
                ui.add_space(14.0);
                self.chips_section(ui);
            });

        ui.add_space(8.0);
        self.footer(ui);
    }

    /// Provides the drag handle that moves the borderless window.
    fn drag_strip(ui: &mut Ui) {
        let (_, response) = ui.allocate_exact_size(
            vec2(ui.available_width(), DRAG_STRIP_HEIGHT),
            egui::Sense::drag(),
        );

        if response.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }

    /// Draws the title row and its close button.
    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("🪄 Magic Cursor")
                    .font(FontId::proportional(18.0))
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(RichText::new("✕").size(14.0)).clicked() {
                    self.close_requested = true;
                }
            });
        });

        ui.label(muted(
            "Everything here is written to config.toml; the overlay picks it up on the next trigger.",
        ));
    }

    /// Draws the provider, key, model, and endpoint fields.
    fn api_section(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("AI provider")
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);

        egui::ComboBox::from_id_salt("settings-provider")
            .selected_text(provider_label(self.provider))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (provider, label) in PROVIDERS {
                    ui.selectable_value(&mut self.provider, provider, label);
                }
            });

        text_field(
            ui,
            "API key",
            &mut self.api_key,
            "Paste your API key here",
            true,
        );
        text_field(ui, "Model", &mut self.model, "e.g. gemini-2.0-flash", false);
        text_field(
            ui,
            "Endpoint",
            &mut self.endpoint,
            "Provider base URL",
            false,
        );
    }

    /// Draws the launch-at-startup toggle and the diagnostic shortcuts.
    fn windows_section(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("Windows integration")
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);

        let mut enabled = self.launch_at_startup;
        let toggled = ui
            .checkbox(
                &mut enabled,
                RichText::new("Start automatically with Windows").font(FontId::proportional(12.5)),
            )
            .changed();

        if toggled {
            self.apply_startup(enabled);
        }

        ui.label(muted(
            "Adds Magic Cursor to HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run, \
             for the current user only.",
        ));

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("📂 Open Log File").clicked() {
                let path = crate::logging::log_path();
                if let Err(message) = reveal(&path) {
                    self.status = Some(message);
                }
            }
            if ui.button("📄 Open config.toml").clicked() {
                let path = self.config_path.clone();
                if let Err(message) = reveal(&path) {
                    self.status = Some(message);
                }
            }
            if ui.button("? Check for Updates").clicked() {
                self.status = Some("Checking for updates in background...".to_string());
                std::thread::Builder::new()
                    .name("magic-cursor-update".to_string())
                    .spawn(move || {
                        let status = crate::updater::check_for_updates();
                        match status {
                            crate::updater::UpdateStatus::UpToDate { current } => {
                                crate::logging::info(format_args!("updater: up to date (v{current})"));
                            }
                            crate::updater::UpdateStatus::UpdateAvailable { current, latest, asset_url } => {
                                crate::logging::info(format_args!("updater: v{latest} available (current v{current}), downloading"));
                                match crate::updater::download_and_install(&asset_url) {
                                    Ok(path) => crate::logging::info(format_args!("updater: installed to {}", path.display())),
                                    Err(err) => crate::logging::error(format_args!("updater: {err}")),
                                }
                            }
                            crate::updater::UpdateStatus::Error(err) => {
                                crate::logging::error(format_args!("updater: {err}"));
                            }
                        }
                    })
                    .ok();
            }
        });

        ui.label(muted(&format!(
            "Diagnostics: {}",
            crate::logging::log_path().display()
        )));
    }

    /// Draws the editable quick-action chip list.
    fn chips_section(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("Quick actions")
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.label(muted(
            "These chips sit above the prompt box. A chip without a prompt is ignored, and an empty \
             list restores the four defaults.",
        ));
        ui.add_space(6.0);

        let mut remove = None;

        for (index, chip) in self.chips.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                clamp_chars(&mut chip.label, MAX_CHIP_LABEL_CHARS);

                ui.add(
                    TextEdit::singleline(&mut chip.label)
                        .hint_text("Label")
                        .desired_width(CHIP_LABEL_WIDTH),
                );
                ui.add(
                    TextEdit::singleline(&mut chip.prompt)
                        .hint_text(EMPTY_CHIP_PROMPT)
                        .desired_width(CHIP_PROMPT_WIDTH),
                );

                if ui.small_button("✕").clicked() {
                    remove = Some(index);
                }
            });
        }

        if let Some(index) = remove {
            self.chips.remove(index);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("➕ Add quick action").clicked() {
                self.chips.push(QuickActionChip::new("⚡ New chip", ""));
            }
            if ui.button("↺ Restore defaults").clicked() {
                self.chips = crate::config::default_chips();
            }
        });
    }

    /// Draws the save/cancel row, the status line, and the storage path.
    fn footer(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if ui
                .button(RichText::new("💾 Save").strong().color(theme::ACCENT_CYAN))
                .clicked()
            {
                self.save();
            }
            if ui.button("Cancel").clicked() {
                self.close_requested = true;
            }
        });

        if let Some(status) = &self.status {
            ui.add_space(6.0);
            ui.label(
                RichText::new(status)
                    .font(FontId::proportional(11.5))
                    .color(theme::ACCENT_CYAN),
            );
        }

        ui.add_space(6.0);
        ui.label(muted(&format!("Saved to: {}", self.config_path.display())));
    }

    /// Writes or removes the Windows startup entry.
    fn apply_startup(&mut self, enabled: bool) {
        match startup::set_enabled(enabled) {
            Ok(()) => {
                self.launch_at_startup = enabled;
                crate::logging::info(format_args!("start with Windows set to {enabled}"));
                self.status = Some(if enabled {
                    "Magic Cursor will start with Windows.".to_string()
                } else {
                    "The Windows startup entry was removed.".to_string()
                });
            }
            Err(err) => {
                crate::logging::error(format_args!("startup toggle failed: {err}"));
                self.status = Some(format!("Could not change the startup entry: {err}"));
            }
        }
    }

    /// Writes the form back to `config.toml`, keeping every other section.
    fn save(&mut self) {
        let mut config = Config::load_from(&self.config_path).unwrap_or_default();
        let defaults = Config::default();

        config.api.provider = self.provider;
        config.api.api_key = self.api_key.trim().to_string();
        config.api.model = if self.model.trim().is_empty() {
            defaults.api.model
        } else {
            self.model.trim().to_string()
        };
        config.api.endpoint = if self.endpoint.trim().is_empty() {
            defaults.api.endpoint
        } else {
            self.endpoint.trim().to_string()
        };
        config.quick_actions.chips = self
            .chips
            .iter()
            .filter(|chip| chip.is_usable())
            .cloned()
            .collect();

        match config.save_to(&self.config_path) {
            Ok(()) => {
                crate::logging::info(format_args!(
                    "settings saved to {}",
                    self.config_path.display()
                ));
                self.close_requested = true;
            }
            Err(err) => {
                crate::logging::error(format_args!("settings could not be saved: {err}"));
                self.status = Some(format!("Could not save: {err}"));
            }
        }
    }
}

impl Default for SettingsApp {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_has_a_label() {
        for (provider, label) in PROVIDERS {
            assert_eq!(provider_label(provider), label, "labels must round-trip");
            assert!(!label.is_empty(), "labels must not be empty");
        }
    }

    #[test]
    fn debug_output_never_contains_the_api_key() {
        let app = SettingsApp {
            config_path: PathBuf::from("config.toml"),
            provider: Provider::Gemini,
            api_key: "sk-settings-secret".to_string(),
            model: String::new(),
            endpoint: String::new(),
            chips: Vec::new(),
            launch_at_startup: false,
            status: None,
            close_requested: false,
        };

        let rendered = format!("{app:?}");

        assert!(rendered.contains("<redacted>"), "got {rendered}");
        assert!(!rendered.contains("sk-settings-secret"), "got {rendered}");
    }

    #[test]
    fn the_editable_chips_start_from_the_defaults() {
        let app = SettingsApp::from_path(PathBuf::from("does-not-exist.toml"));

        assert_eq!(
            app.chips.len(),
            4,
            "the defaults are editable out of the box"
        );
        assert!(app.chips.iter().all(QuickActionChip::is_usable));
    }
}
