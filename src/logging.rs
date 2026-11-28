//! Timestamped diagnostic log written to `%APPDATA%\MagicCursor\magic-cursor.log`.
//!
//! The binary runs with the `windows` subsystem, so stderr is invisible when it
//! is started from Explorer or the registry Run key. Every diagnostic that would
//! otherwise be lost goes here instead, and the file is capped at
//! [`MAX_LOG_BYTES`] with one rotated generation, so a long-running install can
//! never grow the log without bound.

use std::fmt::Arguments;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;

/// File name of the live log inside the application directory.
pub const LOG_FILE_NAME: &str = "magic-cursor.log";

/// File the live log is rotated into once it reaches [`MAX_LOG_BYTES`].
const ROTATED_LOG_FILE_NAME: &str = "magic-cursor.log.1";

/// Size at which the live log is rotated.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Seconds in a day, used to split a UNIX timestamp into date and time.
const SECONDS_PER_DAY: u64 = 86_400;

/// The open log file and how much has been written to it.
#[derive(Debug)]
struct Sink {
    file: File,
    path: PathBuf,
    written: u64,
}

/// The live log sink; `None` until [`init`] succeeds.
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Returns the full path of the diagnostic log.
pub fn log_path() -> PathBuf {
    Config::config_dir().join(LOG_FILE_NAME)
}

/// Opens (or creates) the log file and installs it as the sink.
///
/// An error here only means diagnostics stay on stderr; the application keeps
/// running, which is why the caller logs the failure through [`warn`].
pub fn init() -> io::Result<()> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let sink = open_sink(&path)?;
    *SINK.lock().expect("log sink lock poisoned") = Some(sink);
    Ok(())
}

/// Opens the log in append mode and measures what is already there.
fn open_sink(path: &PathBuf) -> io::Result<Sink> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let written = file.metadata().map_or(0, |meta| meta.len());
    Ok(Sink {
        file,
        path: path.clone(),
        written,
    })
}

/// Records an informational diagnostic.
pub fn info(message: Arguments<'_>) {
    write_line("INFO", message);
}

/// Records a recoverable problem.
pub fn warn(message: Arguments<'_>) {
    write_line("WARN", message);
}

/// Records a failure the user may need to act on.
pub fn error(message: Arguments<'_>) {
    write_line("ERROR", message);
}

/// Formats and appends one line, rotating the file first when it is full.
fn write_line(level: &str, message: Arguments<'_>) {
    let line = format!("{} [{level}] {message}\n", timestamp_now());

    let mut guard = SINK.lock().expect("log sink lock poisoned");
    let Some(sink) = guard.as_mut() else {
        // Before `init`, or when the log file could not be opened, stderr is
        // still useful for `cargo run` and for the test harness.
        eprintln!("[magic-cursor] {message}");
        return;
    };

    if sink.written + line.len() as u64 > MAX_LOG_BYTES {
        rotate(sink);
    }

    if sink.file.write_all(line.as_bytes()).is_ok() {
        sink.written += line.len() as u64;
    }
}

/// Moves the live log to the rotated name and starts a fresh one.
///
/// Rotation failures are ignored on purpose: losing the previous generation is
/// better than losing the line that triggered the rotation.
fn rotate(sink: &mut Sink) {
    let rotated = sink.path.with_file_name(ROTATED_LOG_FILE_NAME);
    let _ = fs::remove_file(&rotated);
    if fs::rename(&sink.path, &rotated).is_err() {
        return;
    }

    if let Ok(fresh) = open_sink(&sink.path) {
        *sink = fresh;
    }
}

/// Returns the current local time formatted as `YYYY-MM-DD HH:MM:SS`.
fn timestamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());

    format_timestamp(seconds)
}

/// Formats a UNIX timestamp, in UTC, as `YYYY-MM-DD HH:MM:SS`.
///
/// The conversion is the standard "civil from days" algorithm, which avoids a
/// date-time dependency for the single format this crate needs.
pub fn format_timestamp(seconds: u64) -> String {
    let days = (seconds / SECONDS_PER_DAY) as i64;
    let time_of_day = seconds % SECONDS_PER_DAY;
    let (year, month, day) = civil_from_days(days);

    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// Converts days since the UNIX epoch into a `(year, month, day)` civil date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Shift the epoch to 0000-03-01 so leap days land at the end of the cycle.
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };

    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_the_epoch() {
        assert_eq!(format_timestamp(0), "1970-01-01 00:00:00");
    }

    #[test]
    fn formats_a_known_timestamp() {
        // 2024-02-29T12:34:56Z, a leap day, is the interesting boundary.
        assert_eq!(format_timestamp(1_709_210_096), "2024-02-29 12:34:56");
    }

    #[test]
    fn log_file_lives_next_to_the_configuration() {
        assert_eq!(
            log_path(),
            Config::config_dir().join(LOG_FILE_NAME),
            "troubleshooting opens the log next to config.toml"
        );
    }

    #[test]
    fn rotation_threshold_is_one_megabyte() {
        assert_eq!(MAX_LOG_BYTES, 1_048_576);
    }
}
