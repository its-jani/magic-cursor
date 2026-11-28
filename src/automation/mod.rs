//! UI Automation element extraction, framework detection, and offline OCR.

pub mod accessibility;
pub mod ocr;

pub use accessibility::{
    control_type_name, inspect_application, process_info_for_window, DetectedHotspot, ProcessInfo,
    UIAutomationExtractor,
};
pub use ocr::{recognize_frame, recognize_png_base64, OcrError};
