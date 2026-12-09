//! Audio capture module for the Magic Cursor AI Notetaker.

pub mod wasapi;

pub use wasapi::{AudioClip, AudioRecorder, AudioRecorderHandle};
