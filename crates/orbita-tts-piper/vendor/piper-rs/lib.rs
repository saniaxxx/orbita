mod model;

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use espeak_rs::text_to_phonemes;
#[cfg(feature = "cuda")]
use ort::ep::{ArenaExtendStrategy, CUDA};
use ort::session::Session;
use serde_json;

/// Split text into clauses, keeping each clause's terminating punctuation.
///
/// espeak's IPA output does not contain punctuation. piper-tts gets it from
/// its patched `espeakbridge`; here we split first, phonemize each clause and
/// put the original terminator back. Repeated punctuation (`...`, `?!`) and
/// closing quotes stay with the clause.
fn split_clauses(text: &str) -> Vec<(String, char)> {
    fn is_term(c: char) -> bool {
        matches!(c, '.' | '!' | '?' | ',' | ';' | ':')
    }
    fn is_closer(c: char) -> bool {
        matches!(c, '»' | '"' | '\'' | ')' | ']' | '}' | '”' | '’')
    }

    let text = text.replace(['\n', '\r'], " ");
    let chars: Vec<char> = text.chars().collect();
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        current.push(c);
        // Decimal separators and times ("2.5", "15:30") are not clause
        // boundaries; espeak reads them as one number.
        let numeric_separator = matches!(c, ':' | '.' | ',')
            && index > 0
            && chars[index - 1].is_ascii_digit()
            && index + 1 < chars.len()
            && chars[index + 1].is_ascii_digit();
        if is_term(c) && !numeric_separator {
            let mut terminator = c;
            while index + 1 < chars.len()
                && (is_term(chars[index + 1]) || is_closer(chars[index + 1]))
            {
                index += 1;
                current.push(chars[index]);
                if is_term(chars[index]) {
                    terminator = chars[index];
                }
            }
            let clause = current.trim().to_string();
            if !clause.is_empty() {
                clauses.push((clause, terminator));
            }
            current.clear();
        }
        index += 1;
    }
    let rest = current.trim();
    if !rest.is_empty() {
        // piper's default `--auto-punctuation` adds a full stop.
        clauses.push((format!("{rest}."), '.'));
    }
    clauses
}

/// Phonemize with the clauses and terminators piper-tts produces.
pub fn phonemize_text(text: &str, voice: &str) -> PiperResult<String> {
    let mut phonemes = String::new();
    for (clause, terminator) in split_clauses(text) {
        let parts = text_to_phonemes(&clause, voice, None)
            .map_err(|e| PiperError::PhonemizationError(format!("{}", e)))?;
        let mut part = parts.join(" ");
        part.push(terminator);
        // One space separates clauses. For `,;:` this is the space piper-tts
        // adds explicitly; for sentence marks it keeps a single-inference
        // string from running the next sentence into the previous one.
        part.push(' ');
        phonemes.push_str(&part);
    }
    Ok(phonemes.trim_end().to_string())
}

/// piper-tts normalizes every synthesized chunk to full scale.
fn peak_normalize(samples: &mut [f32]) {
    let peak = samples
        .iter()
        .fold(0.0f32, |max, sample| max.max(sample.abs()));
    if peak > 1e-8 {
        for sample in samples.iter_mut() {
            *sample /= peak;
        }
    }
}

use model::infer;
pub use model::ModelConfig;

#[derive(Debug)]
pub enum PiperError {
    FailedToLoadResource(String),
    PhonemizationError(String),
    InferenceError(String),
}

impl std::fmt::Display for PiperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FailedToLoadResource(msg) => write!(f, "Failed to load resource: {}", msg),
            Self::PhonemizationError(msg) => write!(f, "Phonemization error: {}", msg),
            Self::InferenceError(msg) => write!(f, "Inference error: {}", msg),
        }
    }
}

impl std::error::Error for PiperError {}

pub type PiperResult<T> = Result<T, PiperError>;

pub struct Piper {
    config: ModelConfig,
    session: Session,
    provider: String,
}

impl Piper {
    pub fn new(model_path: &Path, config_path: &Path) -> PiperResult<Self> {
        Self::new_with_provider(model_path, config_path, "cpu")
    }

    /// Load the VITS session with `cpu` or `cuda`. The caller is responsible
    /// for falling back to CPU when CUDA is unavailable.
    pub fn new_with_provider(
        model_path: &Path,
        config_path: &Path,
        provider: &str,
    ) -> PiperResult<Self> {
        let file = File::open(config_path).map_err(|e| {
            PiperError::FailedToLoadResource(format!(
                "Failed to open config `{}`: {}",
                config_path.display(),
                e
            ))
        })?;
        let config: ModelConfig = serde_json::from_reader(file).map_err(|e| {
            PiperError::FailedToLoadResource(format!("Failed to parse config: {}", e))
        })?;
        let threads = std::env::var("TTS_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(2);
        let mut builder = Session::builder()
            .map_err(|e| {
                PiperError::FailedToLoadResource(format!("Failed to create session builder: {}", e))
            })?
            .with_intra_threads(threads)
            .map_err(|e| {
                PiperError::FailedToLoadResource(format!("Failed to set intra threads: {}", e))
            })?
            .with_inter_threads(1)
            .map_err(|e| {
                PiperError::FailedToLoadResource(format!("Failed to set inter threads: {}", e))
            })?
            .with_config_entry("session.intra_op.allow_spinning", "0")
            .map_err(|e| {
                PiperError::FailedToLoadResource(format!("Failed to disable spinning: {}", e))
            })?;
        let provider_name = if provider.eq_ignore_ascii_case("cuda") {
            #[cfg(feature = "cuda")]
            {
                builder = builder
                    .with_execution_providers([CUDA::default()
                        .with_memory_limit(512 * 1024 * 1024)
                        .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
                        .build()])
                    .map_err(|e| {
                        PiperError::FailedToLoadResource(format!(
                            "Failed to enable CUDAExecutionProvider: {}",
                            e
                        ))
                    })?;
                "CUDAExecutionProvider"
            }
            #[cfg(not(feature = "cuda"))]
            {
                return Err(PiperError::FailedToLoadResource(
                    "built without the `cuda` feature".to_string(),
                ));
            }
        } else {
            "CPUExecutionProvider"
        };
        let session = builder.commit_from_file(model_path).map_err(|e| {
            PiperError::FailedToLoadResource(format!(
                "Failed to load model `{}`: {}",
                model_path.display(),
                e
            ))
        })?;
        Ok(Self {
            config,
            session,
            provider: provider_name.to_string(),
        })
    }

    pub fn from_session(session: Session, config: ModelConfig) -> Self {
        Self {
            session,
            config,
            provider: "CPUExecutionProvider".to_string(),
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Synthesize speech from text or phonemes.
    ///
    /// Returns `(samples, sample_rate)` where samples are f32 PCM audio.
    pub fn create(
        &mut self,
        text: &str,
        is_phonemes: bool,
        speaker_id: Option<i64>,
        length_scale: Option<f32>,
        noise_scale: Option<f32>,
        noise_w: Option<f32>,
    ) -> PiperResult<(Vec<f32>, u32)> {
        let phonemes = if is_phonemes {
            text.to_string()
        } else {
            phonemize_text(text, &self.config.espeak.voice)?
        };
        if std::env::var_os("PIPER_DEBUG").is_some() {
            eprintln!("phonemes: {:?}", phonemes);
        }

        let inf = &self.config.inference;
        let mut samples = infer(
            &mut self.session,
            &self.config,
            &phonemes,
            noise_scale.unwrap_or(inf.noise_scale),
            length_scale.unwrap_or(inf.length_scale),
            noise_w.unwrap_or(inf.noise_w),
            speaker_id.unwrap_or(0),
        )?;
        peak_normalize(&mut samples);

        Ok((samples, self.config.audio.sample_rate))
    }

    /// Returns the speaker name→id map, or `None` for single-speaker models.
    pub fn voices(&self) -> Option<&HashMap<String, i64>> {
        if self.config.speaker_id_map.is_empty() {
            None
        } else {
            Some(&self.config.speaker_id_map)
        }
    }
}
