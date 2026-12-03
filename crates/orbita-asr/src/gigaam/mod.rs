//! GigaAM v3/v4 recogniser: log-mel features, ONNX encoder, greedy decoding.
//!
//! Pure parts (features, vocabulary, decoding loops) build without ONNX
//! Runtime and are unit-tested offline; the ONNX engine is behind the
//! `gigaam` feature.

pub mod decoding;
pub mod features;

#[cfg(feature = "gigaam")]
mod engine;

use std::path::Path;

use orbita_core::{env_or, env_parse};
use serde::Deserialize;

#[cfg(feature = "gigaam")]
pub use engine::GigaamEngine;

pub const DEFAULT_MODEL_DIR: &str = "/opt/orbita/models/gigaam-v3-onnx";
pub const DEFAULT_MODEL: &str = "v3_e2e_rnnt";

/// The v4 RNN-T export shares one encoder between the raw and e2e heads.
const V4_ENCODER: &str = "v4_rnnt";
const MODEL_FEATURES: usize = 64;
const MODEL_SUBSAMPLING: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Head {
    Rnnt,
    Ctc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantization {
    None,
    Int8,
}

impl Quantization {
    pub fn file_suffix(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Int8 => ".int8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Cpu,
    Cuda,
}

/// Engine settings from the environment.
///
/// `GIGAAM_DEVICE` keeps the name used by the Python `qsg-asr` unit.
#[derive(Debug, Clone, PartialEq)]
pub struct GigaamConfig {
    pub model_dir: String,
    pub model: String,
    pub quantization: Quantization,
    pub device: Device,
    pub cuda_device: i32,
    pub threads: usize,
    /// RNN-T emits at most this many tokens per encoder frame. v3 uses 3,
    /// v4 uses 10; `config.json` in the model directory wins over the name.
    pub max_tokens_per_step: usize,
}

/// The subset of onnx-asr's `config.json` that the engine needs.
#[derive(Debug, Clone, Default, Deserialize)]
struct ModelMetadata {
    features_size: Option<usize>,
    subsampling_factor: Option<usize>,
    max_tokens_per_step: Option<usize>,
}

impl GigaamConfig {
    pub fn from_env() -> Result<Self, String> {
        let model = env_or("GIGAAM_MODEL", DEFAULT_MODEL);
        let model_dir = env_or("GIGAAM_MODEL_DIR", DEFAULT_MODEL_DIR);
        let quantization = parse_quantization(&env_or("GIGAAM_QUANTIZATION", "none"))?;
        let device = parse_device(&env_or("GIGAAM_DEVICE", "auto"))?;
        let threads: usize = env_parse("ASR_THREADS", 4)?;
        if threads == 0 {
            return Err("ASR_THREADS must be greater than zero".to_owned());
        }
        let metadata = read_metadata(&model_dir);
        let default_max_tokens = metadata
            .as_ref()
            .and_then(|metadata| metadata.max_tokens_per_step)
            .unwrap_or(if is_v4(&model) { 10 } else { 3 });
        let max_tokens_per_step: usize =
            env_parse("GIGAAM_MAX_TOKENS_PER_STEP", default_max_tokens)?;
        if max_tokens_per_step == 0 {
            return Err("GIGAAM_MAX_TOKENS_PER_STEP must be greater than zero".to_owned());
        }
        let config = Self {
            model_dir,
            model,
            quantization,
            device,
            cuda_device: env_parse("GIGAAM_CUDA_DEVICE", 0)?,
            threads,
            max_tokens_per_step,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.model.starts_with("v3_") {
            self.validate_metadata()?;
            return Ok(());
        }
        if matches!(self.model.as_str(), "v4_rnnt" | "v4_e2e_rnnt") {
            self.validate_metadata()?;
            return Ok(());
        }
        if self.model.starts_with("v4_") {
            return Err(format!(
                "GIGAAM_MODEL={}: v4 CTC is not supported yet; use v4_rnnt or v4_e2e_rnnt",
                self.model
            ));
        }
        Err(format!(
            "GIGAAM_MODEL must be a GigaAM v3 model (v3_e2e_rnnt, v3_e2e_ctc, v3_rnnt, v3_ctc) \
             or v4 model (v4_rnnt, v4_e2e_rnnt), got {}",
            self.model
        ))
    }

    fn validate_metadata(&self) -> Result<(), String> {
        let Some(metadata) = read_metadata(&self.model_dir) else {
            return Ok(());
        };
        if let Some(features) = metadata.features_size
            && features != MODEL_FEATURES
        {
            return Err(format!(
                "model config features_size={features}, engine expects {MODEL_FEATURES}"
            ));
        }
        if let Some(subsampling) = metadata.subsampling_factor
            && subsampling != MODEL_SUBSAMPLING
        {
            return Err(format!(
                "model config subsampling_factor={subsampling}, engine expects {MODEL_SUBSAMPLING}"
            ));
        }
        Ok(())
    }

    pub fn head(&self) -> Head {
        if self.model.ends_with("_ctc") {
            Head::Ctc
        } else {
            Head::Rnnt
        }
    }

    /// Encoder file prefix; v4 raw and e2e share `v4_rnnt_encoder`.
    pub fn encoder_prefix(&self) -> &str {
        if is_v4(&self.model) {
            V4_ENCODER
        } else {
            &self.model
        }
    }

    fn is_e2e(&self) -> bool {
        self.model.contains("_e2e_")
    }

    /// RNN-T head file prefix: v4 e2e uses `v4_rnnt_e2e`.
    pub fn rnnt_prefix(&self) -> String {
        if is_v4(&self.model) && self.is_e2e() {
            format!("{V4_ENCODER}_e2e")
        } else {
            self.encoder_prefix().to_owned()
        }
    }

    pub fn encoder_file(&self, suffix: &str) -> String {
        format!("{}_encoder{suffix}.onnx", self.encoder_prefix())
    }

    pub fn decoder_file(&self, suffix: &str) -> String {
        format!("{}_decoder{suffix}.onnx", self.rnnt_prefix())
    }

    pub fn joint_file(&self, suffix: &str) -> String {
        format!("{}_joint{suffix}.onnx", self.rnnt_prefix())
    }

    pub fn vocab_file(&self) -> String {
        format!("{}_vocab.txt", self.rnnt_prefix())
    }

    pub fn provider_names(&self) -> Vec<String> {
        match self.device {
            Device::Cpu => vec!["CPUExecutionProvider".to_owned()],
            Device::Cuda => vec!["CUDAExecutionProvider".to_owned()],
        }
    }
}

fn is_v4(model: &str) -> bool {
    model.starts_with("v4_")
}

fn read_metadata(model_dir: &str) -> Option<ModelMetadata> {
    let text = std::fs::read_to_string(Path::new(model_dir).join("config.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn parse_quantization(value: &str) -> Result<Quantization, String> {
    match value.trim().to_lowercase().as_str() {
        "" | "none" | "fp32" => Ok(Quantization::None),
        "int8" => Ok(Quantization::Int8),
        other => Err(format!(
            "GIGAAM_QUANTIZATION must be none or int8, got {other}"
        )),
    }
}

fn parse_device(value: &str) -> Result<Device, String> {
    match value.trim().to_lowercase().as_str() {
        "auto" => Ok(if cfg!(feature = "cuda") {
            Device::Cuda
        } else {
            Device::Cpu
        }),
        "cpu" => Ok(Device::Cpu),
        "cuda" | "gpu" => Ok(Device::Cuda),
        other => Err(format!(
            "GIGAAM_DEVICE must be auto, cpu or cuda, got {other}"
        )),
    }
}

#[cfg(feature = "gigaam")]
mod recognizer {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::{GigaamConfig, GigaamEngine};
    use crate::{
        config::SAMPLE_RATE,
        recognizer::{Recognizer, TranscriptSegment},
    };

    /// [`Recognizer`] over one engine; calls are serialised like the Python
    /// service's model lock and run on the blocking pool.
    pub struct GigaamRecognizer {
        engine: Arc<Mutex<GigaamEngine>>,
    }

    impl GigaamRecognizer {
        pub fn load(config: &GigaamConfig) -> Result<Self, String> {
            Ok(Self {
                engine: Arc::new(Mutex::new(GigaamEngine::load(config)?)),
            })
        }

        /// The first ONNX Runtime calls are several times slower; run them
        /// before the port opens.
        pub fn warm_up(&self) -> Result<(), String> {
            let silence = vec![0.0f32; SAMPLE_RATE as usize];
            let mut engine = self.lock();
            for _ in 0..2 {
                engine.recognize(&silence)?;
            }
            Ok(())
        }

        pub fn recognize_blocking(&self, samples: &[f32]) -> Result<String, String> {
            self.lock().recognize(samples)
        }

        pub fn providers(&self) -> Vec<String> {
            self.lock().providers().to_vec()
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, GigaamEngine> {
            self.engine
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    #[async_trait]
    impl Recognizer for GigaamRecognizer {
        async fn transcribe(
            &self,
            samples: &[f32],
            offset_s: f64,
            _language: &str,
        ) -> Result<Vec<TranscriptSegment>, String> {
            if samples.is_empty() {
                return Ok(Vec::new());
            }
            let engine = Arc::clone(&self.engine);
            let audio = samples.to_vec();
            let duration = audio.len() as f64 / SAMPLE_RATE as f64;
            let text = tokio::task::spawn_blocking(move || {
                engine
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recognize(&audio)
            })
            .await
            .map_err(|error| format!("recognizer task failed: {error}"))??;

            if text.is_empty() {
                return Ok(Vec::new());
            }
            Ok(vec![TranscriptSegment {
                start_s: offset_s,
                end_s: offset_s + duration,
                text,
            }])
        }
    }
}

#[cfg(feature = "gigaam")]
pub use recognizer::GigaamRecognizer;

#[cfg(test)]
mod tests {
    use super::*;

    fn config(model: &str) -> GigaamConfig {
        GigaamConfig {
            model_dir: DEFAULT_MODEL_DIR.to_owned(),
            model: model.to_owned(),
            quantization: Quantization::None,
            device: Device::Cpu,
            cuda_device: 0,
            threads: 4,
            max_tokens_per_step: if model.starts_with("v4_") { 10 } else { 3 },
        }
    }

    #[test]
    fn picks_the_head_from_the_model_name() {
        assert_eq!(config("v3_e2e_rnnt").head(), Head::Rnnt);
        assert_eq!(config("v3_rnnt").head(), Head::Rnnt);
        assert_eq!(config("v3_e2e_ctc").head(), Head::Ctc);
        assert_eq!(config("v3_ctc").head(), Head::Ctc);
        assert_eq!(config("v4_rnnt").head(), Head::Rnnt);
        assert_eq!(config("v4_e2e_rnnt").head(), Head::Rnnt);
    }

    #[test]
    fn accepts_v3_and_v4_rnnt_but_not_v4_ctc() {
        assert!(config("v3_e2e_rnnt").validate().is_ok());
        assert!(config("v4_rnnt").validate().is_ok());
        assert!(config("v4_e2e_rnnt").validate().is_ok());
        assert!(config("v2_rnnt").validate().is_err());
        assert!(config("v4_ctc").validate().is_err());
        assert!(config("v4_e2e_ctc").validate().is_err());
    }

    #[test]
    fn names_the_v4_shared_encoder_and_head_files() {
        let raw = config("v4_rnnt");
        assert_eq!(raw.encoder_file(".int8"), "v4_rnnt_encoder.int8.onnx");
        assert_eq!(raw.decoder_file(".int8"), "v4_rnnt_decoder.int8.onnx");
        assert_eq!(raw.joint_file(".int8"), "v4_rnnt_joint.int8.onnx");
        assert_eq!(raw.vocab_file(), "v4_rnnt_vocab.txt");

        let e2e = config("v4_e2e_rnnt");
        assert_eq!(e2e.encoder_file(".int8"), "v4_rnnt_encoder.int8.onnx");
        assert_eq!(e2e.decoder_file(".int8"), "v4_rnnt_e2e_decoder.int8.onnx");
        assert_eq!(e2e.joint_file(".int8"), "v4_rnnt_e2e_joint.int8.onnx");
        assert_eq!(e2e.vocab_file(), "v4_rnnt_e2e_vocab.txt");
    }

    #[test]
    fn keeps_the_v3_file_names() {
        let v3 = config("v3_e2e_rnnt");
        assert_eq!(v3.encoder_file(""), "v3_e2e_rnnt_encoder.onnx");
        assert_eq!(v3.decoder_file(""), "v3_e2e_rnnt_decoder.onnx");
        assert_eq!(v3.joint_file(""), "v3_e2e_rnnt_joint.onnx");
        assert_eq!(v3.vocab_file(), "v3_e2e_rnnt_vocab.txt");
    }

    #[test]
    fn parses_quantization_and_device() {
        assert_eq!(parse_quantization("INT8").unwrap(), Quantization::Int8);
        assert_eq!(parse_quantization("fp32").unwrap(), Quantization::None);
        assert!(parse_quantization("int4").is_err());
        assert_eq!(parse_device("cpu").unwrap(), Device::Cpu);
        assert_eq!(parse_device("GPU").unwrap(), Device::Cuda);
        assert!(parse_device("tpu").is_err());
        assert_eq!(Quantization::Int8.file_suffix(), ".int8");
    }
}
