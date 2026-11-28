//! Launch-at-logon integration through `HKCU\...\CurrentVersion\Run`.
//!
//! The registry is the source of truth rather than `config.toml`: Windows starts
//! the executable directly, so what the checkbox shows has to be what the shell
//! will actually launch. A stale entry that points at another path (the user
//! moved the exe) reads as disabled, and enabling again rewrites it.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

/// Registry subkey that Windows runs once per logon for the current user.
const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

/// Value name this application owns inside the Run key.
const RUN_VALUE_NAME: &str = "MagicCursor";

/// A registry operation that failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartupError {
    /// The current executable path could not be resolved.
    Executable(std::io::Error),
    /// The registry answered with a non-zero Win32 error code.
    Registry(u32),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Executable(err) => write!(f, "executable path unavailable: {err}"),
            Self::Registry(code) => write!(f, "registry access failed (code {code})"),
        }
    }
}

impl std::error::Error for StartupError {}

/// Returns whether this exact executable is registered to start with Windows.
pub fn is_enabled() -> bool {
    let Ok(expected) = current_command() else {
        return false;
    };

    read_run_value().is_some_and(|stored| same_command(&stored, &expected))
}

/// Adds or removes the Run entry for the current executable.
pub fn set_enabled(enabled: bool) -> Result<(), StartupError> {
    if enabled {
        let command = current_command()?;
        write_run_value(&command)
    } else {
        remove_run_value()
    }
}

/// Returns the quoted command line Windows should launch.
fn current_command() -> Result<String, StartupError> {
    let executable = std::env::current_exe().map_err(StartupError::Executable)?;
    Ok(quote_path(&executable))
}

/// Quotes a path for a Run value, which parses it as a command line.
fn quote_path(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

/// Compares two Run values, ignoring case and surrounding whitespace.
///
/// Windows paths are case-insensitive, and a hand-edited entry may carry padding
/// or a trailing NUL that survived the registry read.
fn same_command(left: &str, right: &str) -> bool {
    let normalise = |text: &str| text.trim().trim_end_matches('\0').to_lowercase();
    normalise(left) == normalise(right)
}

/// Returns the Run value name as a static `PCWSTR`.
///
/// The pointer stays valid for the process lifetime because the wide buffer is
/// kept in a [`OnceLock`].
fn run_value_name() -> PCWSTR {
    static WIDE: OnceLock<Vec<u16>> = OnceLock::new();

    let buffer = WIDE.get_or_init(|| {
        let mut wide: Vec<u16> = RUN_VALUE_NAME.encode_utf16().collect();
        wide.push(0);
        wide
    });

    PCWSTR(buffer.as_ptr())
}

/// Reads the current value of the Run entry, if it exists.
fn read_run_value() -> Option<String> {
    let key = open_run_key(KEY_QUERY_VALUE).ok()?;

    let mut byte_len = 0u32;
    // SAFETY: the size query passes no buffer, which is the documented first step.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            run_value_name(),
            None,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || byte_len == 0 {
        return None;
    }

    let mut buffer = vec![0u8; byte_len as usize];
    // SAFETY: `buffer` is exactly `byte_len` bytes, so the API cannot overrun it.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            run_value_name(),
            None,
            None,
            Some(buffer.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };

    if status != ERROR_SUCCESS {
        return None;
    }

    Some(decode_wide(&buffer))
}

/// Writes the Run entry for `command`, replacing any previous value.
fn write_run_value(command: &str) -> Result<(), StartupError> {
    let key = open_run_key(KEY_SET_VALUE).map_err(StartupError::Registry)?;
    let bytes = wide_bytes(command);

    // SAFETY: `bytes` holds a NUL-terminated UTF-16 string and is declared REG_SZ.
    let status = unsafe { RegSetValueExW(key.0, run_value_name(), None, REG_SZ, Some(&bytes)) };

    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(StartupError::Registry(status.0))
    }
}

/// Deletes the Run entry; a missing value is already the desired state.
fn remove_run_value() -> Result<(), StartupError> {
    let Ok(key) = open_run_key(KEY_SET_VALUE) else {
        return Ok(());
    };

    // SAFETY: the value name is process-lifetime and the key is open for writing.
    let status = unsafe { RegDeleteValueW(key.0, run_value_name()) };

    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(StartupError::Registry(status.0))
    }
}

/// An open registry key closed on drop.
#[derive(Debug)]
struct OpenKey(HKEY);

impl Drop for OpenKey {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegOpenKeyExW and is closed exactly once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// Opens the Run key for this user with the requested access.
fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Result<OpenKey, u32> {
    let mut handle = HKEY(std::ptr::null_mut());
    // SAFETY: the subkey name is a valid `HSTRING` that outlives the call, and the
    // out-parameter is a stack local.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &windows::core::HSTRING::from(RUN_KEY_PATH),
            Some(0),
            access,
            &mut handle,
        )
    };

    if status == ERROR_SUCCESS {
        Ok(OpenKey(handle))
    } else {
        Err(status.0)
    }
}

/// Encodes `text` as NUL-terminated UTF-16 bytes, the layout of `REG_SZ`.
fn wide_bytes(text: &str) -> Vec<u8> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);

    let mut bytes = Vec::with_capacity(wide.len() * 2);
    for unit in wide {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Decodes `REG_SZ` bytes into a string, dropping the terminator.
fn decode_wide(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();

    String::from_utf16_lossy(&units)
}

/// Returns the executable the Run entry should point at, for logging.
pub fn executable_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("magic-cursor.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_the_executable_path() {
        let quoted = quote_path(Path::new(r"C:\Program Files\Magic Cursor\magic-cursor.exe"));

        assert!(quoted.starts_with('"'), "got {quoted}");
        assert!(quoted.ends_with('"'), "got {quoted}");
        assert!(
            quoted.contains("Magic Cursor"),
            "spaces stay inside the quotes"
        );
    }

    #[test]
    fn command_comparison_ignores_case_and_padding() {
        assert!(same_command(
            "  \"C:\\Tools\\Magic-Cursor.exe\"\0 ",
            "\"c:\\tools\\magic-cursor.exe\""
        ));
        assert!(!same_command(
            "\"C:\\Old\\magic-cursor.exe\"",
            "\"C:\\New\\magic-cursor.exe\""
        ));
    }

    #[test]
    fn wide_round_trip_keeps_the_text() {
        let bytes = wide_bytes("MagicCursor");

        assert_eq!(decode_wide(&bytes), "MagicCursor");
        assert_eq!(bytes.len(), "MagicCursor".len() * 2 + 2, "NUL included");
    }

    #[test]
    fn run_key_lives_under_current_user() {
        assert!(!RUN_KEY_PATH.starts_with('\\'), "relative subkey");
        assert_eq!(RUN_VALUE_NAME, "MagicCursor");
    }
}
