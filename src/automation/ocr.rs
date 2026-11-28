//! Offline OCR through the Windows built-in `Windows.Media.Ocr` engine.
//!
//! Everything runs on the installed recognizer language packs, so a clipboard
//! copy of the text inside a screenshot, a video frame, or a locked PDF never
//! leaves the machine and never costs a token.
//!
//! The `WinRT` call is asynchronous. A worker thread waits on a Win32 event that
//! the completion handler signals, bounded by [`OCR_TIMEOUT_MS`], so a stuck
//! engine degrades to an error toast instead of hanging the overlay.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use windows::core::PCWSTR;
use windows::Foundation::{AsyncOperationCompletedHandler, IAsyncOperation};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::capture::CapturedFrame;

/// Bytes per pixel in an RGBA or BGRA buffer.
const BYTES_PER_PIXEL: usize = 4;

/// How long a single recognition may take before it is abandoned.
const OCR_TIMEOUT_MS: u32 = 15_000;

/// Largest edge the OCR engine accepts; bigger regions are rejected up front.
const MAX_OCR_EDGE: u32 = 10_000;

/// Why a recognition produced no text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OcrError {
    /// No recognizer is installed for the user's languages.
    Unavailable(String),
    /// The region had no pixels.
    Empty,
    /// The region is larger than the engine supports.
    TooLarge { width: u32, height: u32 },
    /// The buffer or the base64 PNG could not be decoded.
    Decode(String),
    /// The engine failed or timed out.
    Recognize(String),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(
                f,
                "Windows OCR is not available: {detail}. Install a language pack under \
                 Settings > Time & language > Language & region."
            ),
            Self::Empty => write!(f, "the selected region is empty"),
            Self::TooLarge { width, height } => {
                write!(f, "the region is too large for OCR ({width}x{height} px)")
            }
            Self::Decode(detail) => write!(f, "the image could not be decoded: {detail}"),
            Self::Recognize(detail) => write!(f, "Windows OCR failed: {detail}"),
        }
    }
}

impl std::error::Error for OcrError {}

/// Recognises the text inside a captured region.
pub fn recognize_frame(frame: &CapturedFrame) -> Result<String, OcrError> {
    recognize_rgba(&frame.raw_rgba, frame.width, frame.height)
}

/// Recognises the text inside a base64 PNG clip.
pub fn recognize_png_base64(encoded: &str) -> Result<String, OcrError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|err| OcrError::Decode(err.to_string()))?;

    let image = image::load_from_memory(&bytes).map_err(|err| OcrError::Decode(err.to_string()))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();

    recognize_rgba(rgba.as_raw(), width, height)
}

/// Recognises the text inside a tightly packed RGBA8 buffer.
pub fn recognize_rgba(rgba: &[u8], width: u32, height: u32) -> Result<String, OcrError> {
    validate_buffer(rgba, width, height)?;

    let _apartment = Apartment::enter();
    let bitmap = create_bitmap(rgba, width, height)?;
    let engine = create_engine()?;

    let operation = engine
        .RecognizeAsync(&bitmap)
        .map_err(|err| OcrError::Recognize(err.message()))?;

    let result = wait_for(&operation)?;
    let text = collect_lines(&result)?;

    if text.is_empty() {
        return Err(OcrError::Recognize(
            "no readable text found in the region".to_string(),
        ));
    }

    Ok(text)
}

/// Checks the buffer geometry before any `WinRT` call is made.
fn validate_buffer(rgba: &[u8], width: u32, height: u32) -> Result<(), OcrError> {
    if width == 0 || height == 0 || rgba.is_empty() {
        return Err(OcrError::Empty);
    }

    if width > MAX_OCR_EDGE || height > MAX_OCR_EDGE {
        return Err(OcrError::TooLarge { width, height });
    }

    let expected = (width as usize) * (height as usize) * BYTES_PER_PIXEL;
    if rgba.len() != expected {
        return Err(OcrError::Decode(format!(
            "expected {expected} bytes of RGBA, got {}",
            rgba.len()
        )));
    }

    Ok(())
}

/// Wraps the RGBA pixels in a `Bgra8` `SoftwareBitmap` ready for the engine.
fn create_bitmap(rgba: &[u8], width: u32, height: u32) -> Result<SoftwareBitmap, OcrError> {
    let bgra = rgba_to_bgra(rgba);
    let buffer = CryptographicBuffer::CreateFromByteArray(&bgra)
        .map_err(|err| OcrError::Decode(err.message()))?;

    SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        i32::try_from(width).map_err(|_| OcrError::TooLarge { width, height })?,
        i32::try_from(height).map_err(|_| OcrError::TooLarge { width, height })?,
    )
    .map_err(|err| OcrError::Decode(err.message()))
}

/// Creates an engine from the user's languages, or from any installed pack.
fn create_engine() -> Result<OcrEngine, OcrError> {
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }

    let languages = OcrEngine::AvailableRecognizerLanguages()
        .map_err(|err| OcrError::Unavailable(err.message()))?;
    let count = languages
        .Size()
        .map_err(|err| OcrError::Unavailable(err.message()))?;

    for index in 0..count {
        let Ok(language) = languages.GetAt(index) else {
            continue;
        };
        if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&language) {
            return Ok(engine);
        }
    }

    Err(OcrError::Unavailable(format!(
        "none of the {count} installed recognizer languages could be created"
    )))
}

/// Blocks until `operation` completes, then returns its result.
fn wait_for<T>(operation: &IAsyncOperation<T>) -> Result<T, OcrError>
where
    T: windows::core::RuntimeType + 'static,
{
    let event = EventGuard::create()?;
    let raw = event.raw();
    let handler = AsyncOperationCompletedHandler::new(move |_operation, _status| {
        // SAFETY: `raw` is the live event handle owned by `event`, which outlives
        // the handler because both are released after the wait below.
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut core::ffi::c_void));
        }
        Ok(())
    });

    operation
        .SetCompleted(&handler)
        .map_err(|err| OcrError::Recognize(err.message()))?;

    // SAFETY: the handle came from CreateEventW and is still owned here.
    let wait = unsafe { WaitForSingleObject(event.handle(), OCR_TIMEOUT_MS) };
    if wait != WAIT_OBJECT_0 {
        return Err(OcrError::Recognize(format!(
            "no answer within {} seconds",
            Duration::from_millis(u64::from(OCR_TIMEOUT_MS)).as_secs()
        )));
    }

    operation
        .GetResults()
        .map_err(|err| OcrError::Recognize(err.message()))
}

/// Joins the recognised lines into one newline-separated string.
fn collect_lines(result: &windows::Media::Ocr::OcrResult) -> Result<String, OcrError> {
    let lines = result
        .Lines()
        .map_err(|err| OcrError::Recognize(err.message()))?;
    let count = lines
        .Size()
        .map_err(|err| OcrError::Recognize(err.message()))?;

    let mut text = String::new();
    for index in 0..count {
        let Ok(line) = lines.GetAt(index) else {
            continue;
        };
        let line_text = line
            .Text()
            .map_err(|err| OcrError::Recognize(err.message()))?;

        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line_text.to_string());
    }

    Ok(text.trim().to_string())
}

/// Converts a whole RGBA buffer into BGRA, the layout the encoder expects.
fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut bgra = rgba.to_vec();

    for pixel in bgra.chunks_exact_mut(BYTES_PER_PIXEL) {
        pixel.swap(0, 2);
    }

    bgra
}

/// Initialises the calling thread's COM apartment for the `WinRT` engine.
///
/// Dropping the guard only uninitialises when the initialisation succeeded, which
/// keeps a thread that was already an STA from being torn down underneath its
/// owner.
#[derive(Debug)]
struct Apartment {
    owned: bool,
}

impl Apartment {
    /// Enters a multithreaded apartment on this thread.
    fn enter() -> Self {
        // SAFETY: CoInitializeEx has no preconditions; a failure leaves `owned`
        // false so the matching CoUninitialize is skipped.
        let owned = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { owned }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: this thread initialised COM above, so one uninitialise pairs
            // with that call.
            unsafe { CoUninitialize() };
        }
    }
}

/// Owns an auto-reset event used to wait for the async result.
#[derive(Debug)]
struct EventGuard(HANDLE);

impl EventGuard {
    /// Creates the unnamed auto-reset event in the non-signalled state.
    fn create() -> Result<Self, OcrError> {
        // SAFETY: no security attributes or name are needed; the handle is owned
        // here and closed on drop.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|err| OcrError::Recognize(err.message()))?;

        Ok(Self(handle))
    }

    /// Returns the raw handle so the completion handler can capture it as a `usize`.
    fn raw(&self) -> usize {
        self.0 .0 as usize
    }

    /// Returns the typed handle for the wait.
    fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for EventGuard {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Returns the language tag of the first installed recognizer, for the log.
pub fn recognizer_language() -> Option<String> {
    let _apartment = Apartment::enter();

    OcrEngine::TryCreateFromUserProfileLanguages()
        .ok()
        .and_then(|engine| {
            engine.RecognizerLanguage().ok().map(|language| {
                language
                    .LanguageTag()
                    .map(|tag| tag.to_string())
                    .unwrap_or_default()
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_bgra_swaps_the_outer_channels() {
        let converted = rgba_to_bgra(&[1, 2, 3, 4, 5, 6, 7, 255]);

        assert_eq!(converted, vec![3, 2, 1, 4, 7, 6, 5, 255]);
    }

    #[test]
    fn empty_regions_are_rejected_before_winrt() {
        assert_eq!(recognize_rgba(&[], 0, 0), Err(OcrError::Empty));
        assert_eq!(
            recognize_rgba(&[], 4, 4),
            Err(OcrError::Empty),
            "an empty buffer is empty even with a size"
        );
    }

    #[test]
    fn oversized_regions_are_rejected_before_winrt() {
        let error = recognize_rgba(&[0; 4], MAX_OCR_EDGE + 1, 1);

        assert_eq!(
            error,
            Err(OcrError::TooLarge {
                width: MAX_OCR_EDGE + 1,
                height: 1
            })
        );
    }

    #[test]
    fn mismatched_buffers_are_rejected_before_winrt() {
        let error = recognize_rgba(&[0; 8], 4, 4);

        assert!(matches!(error, Err(OcrError::Decode(_))), "got {error:?}");
    }

    #[test]
    fn invalid_base64_is_a_decode_error() {
        let error = recognize_png_base64("not base64 at all!");

        assert!(matches!(error, Err(OcrError::Decode(_))), "got {error:?}");
    }

    #[test]
    fn unavailable_engine_explains_the_fix() {
        let message = OcrError::Unavailable("no packs".to_string()).to_string();

        assert!(message.contains("language pack"), "got {message}");
    }
}
