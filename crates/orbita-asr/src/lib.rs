//! Rust port of the streaming GigaAM service.
//!
//! The VAD buffer, endpointing and WebSocket contract follow `qsg-asr`;
//! recognition is GigaAM v3/v4 on ONNX Runtime (`gigaam` feature). `VAD=ten`
//! loads TEN VAD at run time (`TEN_VAD_LIB`); `VAD=energy` is the explicit
//! fallback when the native library is unavailable.

pub mod config;
pub mod gigaam;
pub mod recognizer;
pub mod server;
pub mod streaming;
pub mod ten_vad;
pub mod vad;

pub use config::{Config, StreamingMode};
pub use gigaam::GigaamConfig;
#[cfg(feature = "gigaam")]
pub use gigaam::GigaamRecognizer;
pub use recognizer::{FakeRecognizer, Recognizer, TranscriptSegment};
pub use server::{AppState, build_router};
pub use streaming::{AsrEvent, StreamingAsrSession, TranscriptEvent};
pub use ten_vad::{TenVad, TenVadError, TenVadLibrary};
pub use vad::{EnergyFallback, EnergyGate, EnergyVad, VadDetector};
