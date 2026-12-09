//! Minimal Rust voice agent.
//!
//! Phase 1 is measurement only: one ultra-short system prompt plus the user's
//! phrase, sent to an OpenAI-compatible backend. It reports prompt tokens,
//! time to first token, total time and decode speed so the same probe can be
//! run against Qwen on llama.cpp and against a Strata Inkling pack.

pub mod config;
pub mod history;
pub mod llm;
pub mod prompt;
pub mod serve;

pub use config::Config;
pub use llm::{Measurement, measure_once};
pub use prompt::SYSTEM_PROMPT;
pub use serve::run as serve;
