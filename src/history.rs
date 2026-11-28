//! Local response history: the last [`MAX_HISTORY_ENTRIES`] answers.
//!
//! Answers are persisted to `%APPDATA%\MagicCursor\history.json` so a closed
//! overlay does not lose an answer the user wanted to keep. The file is a plain
//! JSON array, which makes it readable and easy to delete by hand.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::logging;

/// How many answers are kept on disk.
pub const MAX_HISTORY_ENTRIES: usize = 20;

/// File name of the history inside the application directory.
const HISTORY_FILE_NAME: &str = "history.json";

/// Temporary file used to replace the history atomically.
const HISTORY_TEMP_FILE_NAME: &str = "history.json.tmp";

/// Longest response kept per entry, so one huge answer cannot bloat the file.
const MAX_RESPONSE_CHARS: usize = 16_000;

/// Longest prompt kept per entry.
const MAX_PROMPT_CHARS: usize = 2_000;

/// One saved answer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// UNIX timestamp, in seconds, of when the answer finished.
    #[serde(default)]
    pub timestamp: u64,
    /// Prompt that produced the answer.
    #[serde(default)]
    pub prompt: String,
    /// Model identifier that produced the answer.
    #[serde(default)]
    pub model: String,
    /// The answer itself.
    #[serde(default)]
    pub response: String,
}

impl HistoryEntry {
    /// Returns the timestamp formatted for display.
    pub fn display_timestamp(&self) -> String {
        logging::format_timestamp(self.timestamp)
    }

    /// Returns a single-line prompt preview for the drawer.
    pub fn prompt_preview(&self, max_chars: usize) -> String {
        let text = self.prompt.trim().replace('\n', " ");
        if text.is_empty() {
            return "(no prompt)".to_string();
        }

        truncate(&text, max_chars)
    }
}

/// Returns the full path of `history.json`.
pub fn history_path() -> PathBuf {
    Config::config_dir().join(HISTORY_FILE_NAME)
}

/// Loads the saved answers, newest first.
///
/// A missing, unreadable, or malformed file reads as an empty history: losing the
/// list is recoverable, while refusing to start the overlay is not.
pub fn load() -> Vec<HistoryEntry> {
    let Ok(text) = fs::read_to_string(history_path()) else {
        return Vec::new();
    };

    match serde_json::from_str::<Vec<HistoryEntry>>(&text) {
        Ok(mut entries) => {
            entries.reverse();
            entries.truncate(MAX_HISTORY_ENTRIES);
            entries
        }
        Err(err) => {
            logging::warn(format_args!("history.json is not readable: {err}"));
            Vec::new()
        }
    }
}

/// Appends an answer, keeping only the newest [`MAX_HISTORY_ENTRIES`].
///
/// Returns the updated list, newest first, so the caller can refresh its view
/// without reading the file again.
pub fn record(prompt: &str, model: &str, response: &str) -> Vec<HistoryEntry> {
    let trimmed = response.trim();
    if trimmed.is_empty() {
        return load();
    }

    let mut oldest_first = load();
    oldest_first.reverse();
    oldest_first.push(HistoryEntry {
        timestamp: now_seconds(),
        prompt: truncate(prompt.trim(), MAX_PROMPT_CHARS),
        model: model.to_string(),
        response: truncate(trimmed, MAX_RESPONSE_CHARS),
    });

    let excess = oldest_first.len().saturating_sub(MAX_HISTORY_ENTRIES);
    oldest_first.drain(..excess);

    if !save(&oldest_first) {
        logging::warn(format_args!(
            "could not save the response history to {}",
            history_path().display()
        ));
    }

    oldest_first.reverse();
    oldest_first
}

/// Deletes every saved answer.
pub fn clear() -> bool {
    save(&[])
}

/// Writes the list oldest-first, replacing the file only on success.
fn save(oldest_first: &[HistoryEntry]) -> bool {
    let path = history_path();
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }

    let Ok(json) = serde_json::to_string_pretty(oldest_first) else {
        return false;
    };

    let temp = path.with_file_name(HISTORY_TEMP_FILE_NAME);
    if fs::write(&temp, json).is_err() {
        return false;
    }

    // A rename over the live file is atomic on NTFS, so a crash mid-write cannot
    // leave a truncated history behind.
    fs::rename(&temp, &path).is_ok()
}

/// Returns the current UNIX timestamp in seconds.
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Truncates on a character boundary, appending an ellipsis when shortened.
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    let mut shortened: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    shortened.push('…');
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_respects_character_boundaries() {
        let text = "🪄 Magic Cursor renders CJK and emoji safely";

        let cut = truncate(text, 5);

        assert_eq!(cut.chars().count(), 5, "got {cut}");
        assert!(cut.ends_with('…'), "got {cut}");
    }

    #[test]
    fn short_text_is_untouched() {
        assert_eq!(truncate("hello", 40), "hello");
    }

    #[test]
    fn prompt_previews_are_single_line() {
        let entry = HistoryEntry {
            prompt: "line one\nline two".to_string(),
            ..HistoryEntry::default()
        };

        assert_eq!(entry.prompt_preview(80), "line one line two");
    }

    #[test]
    fn an_empty_prompt_is_labelled() {
        let entry = HistoryEntry::default();

        assert_eq!(entry.prompt_preview(30), "(no prompt)");
    }

    #[test]
    fn history_path_sits_next_to_the_configuration() {
        assert_eq!(history_path(), Config::config_dir().join(HISTORY_FILE_NAME));
    }

    #[test]
    fn history_is_capped_at_twenty_answers() {
        assert_eq!(MAX_HISTORY_ENTRIES, 20);
    }
}
