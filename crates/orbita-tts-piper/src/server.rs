//! OpenAI-compatible HTTP wrapper for the Rust Piper voice.
//!
//! OpenAI-compatible speech endpoint for quasar and other callers. The
//! service replaced the Python `alisa-tts` implementation on the stand.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use piper_rs::Piper;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::text::TextNormalizer;
use crate::{load_words, preprocess, silero};

pub struct Engine {
    normalizer: TextNormalizer,
    silero: silero::Silero,
    words: HashSet<String>,
    phrases: Vec<String>,
    piper: Piper,
    provider: String,
    sample_rate: u32,
    silence: f32,
}

impl Engine {
    pub fn load(
        data_dir: &Path,
        model: &Path,
        config: &Path,
        silence: f32,
        provider: &str,
    ) -> Result<Self> {
        let homographs = data_dir.join("homographs.txt");
        let words = load_words(&homographs)?;
        let phrases = silero::load_espeak_phrases(&data_dir.join("espeak_phrases.txt"))?;
        let normalizer = TextNormalizer::load(data_dir)?;
        let silero = silero::Silero::load(data_dir)
            .with_context(|| format!("load silero from {}", data_dir.display()))?;
        let piper = match Piper::new_with_provider(model, config, provider) {
            Ok(piper) => piper,
            Err(error) if provider.eq_ignore_ascii_case("cuda") => {
                eprintln!("CUDA unavailable ({error}); falling back to CPU");
                Piper::new(model, config)
                    .with_context(|| format!("load piper model {}", model.display()))?
            }
            Err(error) => return Err(error.into()),
        };
        let provider = piper.provider().to_string();
        let sample_rate = piper_sample_rate(config)?;
        let mut engine = Self {
            normalizer,
            silero,
            words,
            phrases,
            piper,
            provider,
            sample_rate,
            silence,
        };
        engine.synthesize("тест", None)?;
        Ok(engine)
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn synthesize(&mut self, text: &str, speed: Option<f32>) -> Result<Vec<f32>> {
        let normalized = self.normalizer.normalize(text);
        let spoken = preprocess(&normalized, &mut self.silero, &self.words, &self.phrases);
        let (mut samples, rate) = self
            .piper
            .create(&spoken, false, None, speed, None, None)
            .context("synthesize")?;
        let silence = (rate as f32 * self.silence) as usize;
        samples.extend(std::iter::repeat_n(0.0, silence));
        Ok(samples)
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

fn piper_sample_rate(config: &Path) -> Result<u32> {
    let text =
        std::fs::read_to_string(config).with_context(|| format!("read {}", config.display()))?;
    let value: Value = serde_json::from_str(&text).context("parse model config")?;
    Ok(value["audio"]["sample_rate"].as_u64().unwrap_or(22_050) as u32)
}

struct AppState {
    engine: Arc<Mutex<Engine>>,
    cache: Arc<Mutex<HashMap<String, Arc<Vec<f32>>>>>,
    sample_rate: u32,
    provider: String,
}

pub async fn serve(
    host: &str,
    port: u16,
    data_dir: PathBuf,
    model: PathBuf,
    config: PathBuf,
    silence: f32,
    provider: &str,
) -> Result<()> {
    let engine = Engine::load(&data_dir, &model, &config, silence, provider)?;
    let sample_rate = engine.sample_rate();
    let provider = engine.provider().to_string();
    let ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if ffmpeg {
        eprintln!("ffmpeg found: response_format=opus enabled");
    } else {
        eprintln!("WARNING: ffmpeg not found; response_format=opus will fail");
    }
    let state = Arc::new(AppState {
        engine: Arc::new(Mutex::new(engine)),
        cache: Arc::new(Mutex::new(HashMap::new())),
        sample_rate,
        provider,
    });
    let app = Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/v1/audio/speech", post(speech))
        .route("/audio/speech", post(speech))
        .with_state(state);
    let addr: SocketAddr = format!("{host}:{port}").parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("piper tts listening on {addr} ({sample_rate} Hz)");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "engine": "piper-rs",
        "provider": state.provider,
        "sample_rate": state.sample_rate,
        "cached": state.cache.lock().map(|c| c.len()).unwrap_or(0),
    }))
}

#[derive(Deserialize)]
struct SpeechRequest {
    input: Option<String>,
    text: Option<String>,
    response_format: Option<String>,
    speed: Option<f32>,
}

async fn speech(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let request: SpeechRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return self::error(StatusCode::BAD_REQUEST, format!("invalid JSON: {error}"))
        }
    };
    let text = request.input.or(request.text).unwrap_or_default();
    if text.trim().is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "'input' must be a non-empty string",
        );
    }
    let format = request
        .response_format
        .unwrap_or_else(|| "opus".to_string())
        .to_lowercase();
    if !matches!(format.as_str(), "opus" | "ogg") {
        return error(
            StatusCode::BAD_REQUEST,
            "only response_format=opus|ogg is supported",
        );
    }
    let speed = request
        .speed
        .filter(|value| value.is_finite() && *value > 0.0);
    let key = format!("{}|{}", speed.unwrap_or(1.0), text);

    let samples = {
        let cached = state
            .cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).cloned());
        match cached {
            Some(samples) => samples,
            None => {
                let engine = Arc::clone(&state.engine);
                let text = text.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let mut engine = engine.lock().expect("engine lock");
                    engine.synthesize(&text, speed)
                })
                .await;
                let samples = match result {
                    Ok(Ok(samples)) => Arc::new(samples),
                    Ok(Err(error)) => {
                        eprintln!("synthesis failed: {error}");
                        return self::error(StatusCode::INTERNAL_SERVER_ERROR, "synthesis failed");
                    }
                    Err(error) => {
                        eprintln!("synthesis task failed: {error}");
                        return self::error(StatusCode::INTERNAL_SERVER_ERROR, "synthesis failed");
                    }
                };
                if let Ok(mut cache) = state.cache.lock() {
                    if cache.len() >= 256 {
                        cache.clear();
                    }
                    cache.insert(key, Arc::clone(&samples));
                }
                samples
            }
        }
    };

    let wav = match wav_bytes(&samples, state.sample_rate) {
        Ok(bytes) => bytes,
        Err(error) => return self::error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let body = match encode_opus(&wav) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("opus encoding failed: {error}");
            return self::error(StatusCode::INTERNAL_SERVER_ERROR, "opus encoding failed");
        }
    };
    ([(header::CONTENT_TYPE, "audio/opus")], body).into_response()
}

/// Ogg Opus for quasar/the station: 48 kHz mono, 48 kbps.
fn encode_opus(wav: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-c:a",
            "libopus",
            "-b:a",
            "48k",
            "-ar",
            "48000",
            "-ac",
            "1",
            "-f",
            "ogg",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn ffmpeg")?;
    let mut stdin = child.stdin.take().context("ffmpeg stdin")?;
    let input = wav.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().context("wait for ffmpeg")?;
    let _ = writer.join();
    if !output.status.success() {
        anyhow::bail!(
            "ffmpeg exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output.stdout)
}

fn wav_bytes(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut buffer, spec)?;
        for sample in samples {
            let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
            writer.write_sample(value)?;
        }
        writer.finalize()?;
    }
    Ok(buffer.into_inner())
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"error": {"message": message.into(), "type": "invalid_request_error"}})),
    )
        .into_response()
}
