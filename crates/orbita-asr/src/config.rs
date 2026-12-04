//! Environment contract of the upstream quasistreaming-gigam service.

use orbita_core::{env_or, env_parse};

pub const SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingMode {
    Streaming,
    Quasistreaming,
}

impl StreamingMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_lowercase().as_str() {
            "streaming" => Ok(Self::Streaming),
            "quasistreaming" => Ok(Self::Quasistreaming),
            other => Err(format!(
                "ASR_STREAMING_MODE must be streaming or quasistreaming, got {other}"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// Applied once to the streaming audio, before VAD (qsg's streaming path).
    pub input_gain: f32,
    /// Applied again at recognition, like qsg's `RECOGNIZE_GAIN` (default 1).
    pub recognize_gain: f32,
    pub vad_threshold: f32,
    pub eou_silence_ms: u64,
    pub min_utterance_ms: u64,
    pub max_utterance_ms: u64,
    pub speech_pad_ms: u64,
    pub partial_results: bool,
    pub partial_interval_ms: u64,
    pub min_partial_audio_ms: u64,
    pub emit_vad_events: bool,
    pub streaming_mode: StreamingMode,
    pub quasistreaming_stable_repeats: u32,
    pub language: String,
    pub engine: String,
    pub vad: String,
    /// `VAD_ENERGY_GATE_RATIO`: drop VAD segments quieter than this fraction
    /// of the loudest kept segment of the utterance. `0` disables the gate,
    /// like `asr_core/processors/vad_processor.py`.
    pub energy_gate_ratio: f32,
    /// `VAD_ENERGY_GATE_MAX_RMS`: cap for the gate threshold, in raw int16
    /// RMS (not normalized). 900 is tuned for the station gain.
    pub energy_gate_max_rms: f32,
    /// `VAD_ENERGY_FALLBACK_ENABLED`: when TEN/energy VAD finds no segment,
    /// fall back to a whole-buffer energy check.
    pub energy_fallback_enabled: bool,
    /// `VAD_ENERGY_FALLBACK_RMS` (normalized float RMS).
    pub energy_fallback_rms: f32,
    /// `VAD_ENERGY_FALLBACK_PEAK` (normalized float peak).
    pub energy_fallback_peak: f32,
    /// `TEN_VAD_LIB`: explicit path to `libten_vad.so`. When unset the loader
    /// tries the usual locations, including the `ten_vad` Python package.
    pub ten_vad_lib: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let input_gain: f32 = env_parse("INPUT_GAIN", 1.0)?;
        let recognize_gain: f32 = env_parse("RECOGNIZE_GAIN", 1.0)?;
        let vad_threshold: f32 = env_parse("VAD_THRESHOLD", 0.3)?;
        // The live qsg-asr unit uses VAD_MIN_SILENCE_DURATION=0.6; keep the
        // Rust default identical so endpointing does not change silently.
        let min_silence_seconds: f32 = env_parse("VAD_MIN_SILENCE_DURATION", 0.6)?;
        let min_speech_seconds: f32 = env_parse("VAD_MIN_SPEECH_DURATION", 1.5)?;
        let max_speech_seconds: f32 = env_parse("VAD_MAX_SPEECH_DURATION", 8.0)?;
        let energy_gate_ratio: f32 = env_parse("VAD_ENERGY_GATE_RATIO", 0.0)?;
        let energy_gate_max_rms: f32 = env_parse("VAD_ENERGY_GATE_MAX_RMS", 900.0)?;
        let energy_fallback_enabled = orbita_core::env_bool("VAD_ENERGY_FALLBACK_ENABLED", true)?;
        let energy_fallback_rms: f32 = env_parse("VAD_ENERGY_FALLBACK_RMS", 0.06)?;
        let energy_fallback_peak: f32 = env_parse("VAD_ENERGY_FALLBACK_PEAK", 0.25)?;
        let ten_vad_lib = std::env::var("TEN_VAD_LIB")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());

        if !input_gain.is_finite() || input_gain <= 0.0 {
            return Err(format!("INPUT_GAIN must be positive, got {input_gain}"));
        }
        if !recognize_gain.is_finite() || recognize_gain <= 0.0 {
            return Err(format!(
                "RECOGNIZE_GAIN must be positive, got {recognize_gain}"
            ));
        }
        if !vad_threshold.is_finite() || !(0.0..=1.0).contains(&vad_threshold) {
            return Err(format!(
                "VAD_THRESHOLD must be between 0 and 1, got {vad_threshold}"
            ));
        }
        if !min_silence_seconds.is_finite() || min_silence_seconds < 0.0 {
            return Err("VAD_MIN_SILENCE_DURATION must be non-negative".to_owned());
        }
        if !min_speech_seconds.is_finite() || min_speech_seconds < 0.0 {
            return Err("VAD_MIN_SPEECH_DURATION must be non-negative".to_owned());
        }
        if !max_speech_seconds.is_finite() || max_speech_seconds <= 0.0 {
            return Err("VAD_MAX_SPEECH_DURATION must be positive".to_owned());
        }
        if !energy_gate_ratio.is_finite() || energy_gate_ratio < 0.0 {
            return Err("VAD_ENERGY_GATE_RATIO must be non-negative".to_owned());
        }
        if !energy_gate_max_rms.is_finite() || energy_gate_max_rms < 0.0 {
            return Err("VAD_ENERGY_GATE_MAX_RMS must be non-negative".to_owned());
        }
        if !energy_fallback_rms.is_finite() || !(0.0..=1.0).contains(&energy_fallback_rms) {
            return Err("VAD_ENERGY_FALLBACK_RMS must be between 0 and 1".to_owned());
        }
        if !energy_fallback_peak.is_finite() || !(0.0..=1.0).contains(&energy_fallback_peak) {
            return Err("VAD_ENERGY_FALLBACK_PEAK must be between 0 and 1".to_owned());
        }

        Ok(Self {
            host: env_or("HOST", "0.0.0.0"),
            port: env_parse("PORT", 8006)?,
            input_gain,
            recognize_gain,
            vad_threshold,
            eou_silence_ms: (min_silence_seconds * 1000.0).round() as u64,
            min_utterance_ms: (min_speech_seconds * 1000.0).round() as u64,
            max_utterance_ms: (max_speech_seconds * 1000.0).round() as u64,
            speech_pad_ms: env_parse("ASR_STREAM_SPEECH_PAD_MS", 200)?,
            partial_results: orbita_core::env_bool("ASR_STREAM_PARTIAL_RESULTS", true)?,
            partial_interval_ms: env_parse("ASR_STREAM_PARTIAL_INTERVAL_MS", 1000)?,
            min_partial_audio_ms: env_parse("ASR_STREAM_MIN_PARTIAL_AUDIO_MS", 1800)?,
            emit_vad_events: orbita_core::env_bool("ASR_STREAM_EMIT_VAD_EVENTS", false)?,
            streaming_mode: StreamingMode::parse(&env_or("ASR_STREAMING_MODE", "streaming"))?,
            quasistreaming_stable_repeats: env_parse("ASR_QUASISTREAMING_STABLE_REPEATS", 3)?,
            language: env_or("ASR_LANGUAGE", "ru"),
            engine: env_or("ENGINE", "gigaam"),
            vad: env_or("VAD", "energy"),
            energy_gate_ratio,
            energy_gate_max_rms,
            energy_fallback_enabled,
            energy_fallback_rms,
            energy_fallback_peak,
            ten_vad_lib,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modes() {
        assert_eq!(
            StreamingMode::parse("streaming").unwrap(),
            StreamingMode::Streaming
        );
        assert_eq!(
            StreamingMode::parse("QUASISTREAMING").unwrap(),
            StreamingMode::Quasistreaming
        );
        assert!(StreamingMode::parse("x").is_err());
    }
}
