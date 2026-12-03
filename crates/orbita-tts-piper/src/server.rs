//! OpenAI-compatible HTTP wrapper for the Rust Piper voice.
//!
//! The service replaced the Python `alisa-tts` implementation on the stand.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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

const MAX_TEXT_CHARS: usize = 2000;
const MAX_BODY_BYTES: usize = 1_000_000;
const CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const CACHE_MAX_ENTRIES: usize = 256;
const BUFFER_CHAR_LIMIT: usize = 25;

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
        let mut engine = Self::build(data_dir, model, config, silence, provider)?;
        match engine.synthesize("тест", None) {
            Ok(_) => Ok(engine),
            Err(error) if provider.eq_ignore_ascii_case("cuda") => {
                eprintln!("CUDA warm-up failed ({error}); falling back to CPU");
                let mut cpu = Self::build(data_dir, model, config, silence, "cpu")?;
                cpu.synthesize("тест", None)?;
                Ok(cpu)
            }
            Err(error) => Err(error),
        }
    }

    fn build(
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
        Ok(Self {
            normalizer,
            silero,
            words,
            phrases,
            piper,
            provider,
            sample_rate,
            silence,
        })
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn synthesize(&mut self, text: &str, speed: Option<f32>) -> Result<Vec<f32>> {
        let length_scale = speed.map(|value| 1.0 / value);
        let mut output = Vec::new();
        let buffers = buffer_sentences(&split_sentences(text));
        if buffers.is_empty() {
            return Ok(output);
        }
        for buffer in buffers {
            let normalized = self.normalizer.normalize(&buffer);
            let spoken = preprocess(&normalized, &mut self.silero, &self.words, &self.phrases);
            let (mut samples, rate) = self
                .piper
                .create(&spoken, false, None, length_scale, None, None)
                .context("synthesize")?;
            let silence = (rate as f32 * self.silence) as usize;
            samples.extend(std::iter::repeat_n(0.0, silence));
            output.extend(samples);
        }
        Ok(output)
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

const ABBREVIATIONS: &[&str] = &[
    "г",
    "ул",
    "обл",
    "пер",
    "пр",
    "просп",
    "наб",
    "бул",
    "стр",
    "корп",
    "кв",
    "пос",
    "сел",
    "д",
    "акад",
    "проф",
    "доц",
    "канд",
    "тов",
    "гр",
    "ген",
    "лейт",
    "кап",
    "зам",
    "зав",
    "дир",
    "ред",
    "св",
    "дж",
    "см",
    "ср",
    "напр",
    "вып",
    "табл",
    "рис",
    "ил",
    "цит",
    "гл",
    "ст",
    "лат",
    "изд",
    "техн",
    "им",
    "руб",
    "коп",
    "мес",
    "mr",
    "mrs",
    "ms",
    "dr",
    "prof",
    "st",
    "jr",
    "inc",
];

fn last_word(sentence: &str) -> String {
    sentence
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches(|c: char| ".,!?:;»\"')]}".contains(c))
        .to_string()
}

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\n' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                sentences.push(trimmed.to_string());
            }
            current.clear();
            index += 1;
            continue;
        }
        current.push(c);
        if matches!(c, '.' | '!' | '?') {
            while index + 1 < chars.len()
                && matches!(
                    chars[index + 1],
                    '»' | '"' | '\'' | ')' | ']' | '}' | '”' | '’'
                )
            {
                index += 1;
                current.push(chars[index]);
            }
            let mut next = index + 1;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            let next_ok = next >= chars.len()
                || chars[next].is_uppercase()
                || chars[next].is_ascii_digit()
                || matches!(chars[next], '«' | '"' | '(' | '—' | '–');
            let decimal = c == '.'
                && index > 0
                && chars[index - 1].is_ascii_digit()
                && next < chars.len()
                && chars[next].is_ascii_digit();
            // `т.д.`, `т.п.`: a dot between two lowercase letters.
            let dotted_abbreviation = c == '.'
                && index >= 3
                && chars[index - 1].is_lowercase()
                && chars[index - 2] == '.'
                && chars[index - 3].is_lowercase();
            let word_raw = last_word(&current);
            let word = word_raw.to_lowercase();
            let abbreviation = ABBREVIATIONS.contains(&word.as_str())
                || (word_raw.chars().count() == 1
                    && word_raw.chars().next().unwrap().is_uppercase());
            if next_ok && !decimal && !abbreviation && !dotted_abbreviation {
                sentences.push(current.trim().to_string());
                current.clear();
                index = next;
                continue;
            }
        }
        index += 1;
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        sentences.push(trimmed.to_string());
    }
    sentences
}

fn buffer_sentences(sentences: &[String]) -> Vec<String> {
    let mut buffers = Vec::new();
    let mut current = String::new();
    for sentence in sentences {
        let new_len = sentence.chars().count();
        let current_len = current.chars().count();
        if !current.is_empty() && current_len + new_len > BUFFER_CHAR_LIMIT {
            buffers.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(sentence);
        if current.chars().count() >= BUFFER_CHAR_LIMIT {
            buffers.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        buffers.push(current);
    }
    buffers
}

struct OpusCache {
    map: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl OpusCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<Vec<u8>>> {
        let value = self.map.get(key).cloned()?;
        self.order.retain(|entry| entry != key);
        self.order.push_back(key.to_string());
        Some(value)
    }

    fn put(&mut self, key: String, value: Arc<Vec<u8>>) {
        if self.map.contains_key(&key) {
            return;
        }
        self.bytes += value.len();
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
        while (self.bytes > CACHE_MAX_BYTES || self.map.len() > CACHE_MAX_ENTRIES)
            && !self.order.is_empty()
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(old) = self.map.remove(&oldest) {
                    self.bytes = self.bytes.saturating_sub(old.len());
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(Default)]
struct Metrics {
    requests: AtomicU64,
    errors: AtomicU64,
    cache_hits: AtomicU64,
    synth_us_total: AtomicU64,
    last_synth_us: AtomicU64,
}

struct AppState {
    engine: Arc<Mutex<Engine>>,
    cache: Arc<Mutex<OpusCache>>,
    sample_rate: u32,
    provider: String,
    started: Instant,
    metrics: Metrics,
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
        cache: Arc::new(Mutex::new(OpusCache::new())),
        sample_rate,
        provider,
        started: Instant::now(),
        metrics: Metrics::default(),
    });
    let app = Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/metrics", get(metrics))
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
    let (cached, cache_bytes) = state
        .cache
        .lock()
        .map(|cache| (cache.len(), cache.bytes()))
        .unwrap_or((0, 0));
    let requests = state.metrics.requests.load(Ordering::Relaxed);
    let synth_us = state.metrics.synth_us_total.load(Ordering::Relaxed);
    Json(json!({
        "status": "ok",
        "ready": true,
        "engine": "piper-rs",
        "version": env!("CARGO_PKG_VERSION"),
        "provider": state.provider,
        "sample_rate": state.sample_rate,
        "uptime_s": state.started.elapsed().as_secs(),
        "requests": requests,
        "errors": state.metrics.errors.load(Ordering::Relaxed),
        "cache_hits": state.metrics.cache_hits.load(Ordering::Relaxed),
        "cached": cached,
        "cache_bytes": cache_bytes,
        "last_synth_ms": state.metrics.last_synth_us.load(Ordering::Relaxed) as f64 / 1000.0,
        "avg_synth_ms": if requests == 0 { 0.0 } else { synth_us as f64 / requests as f64 / 1000.0 },
    }))
}

async fn metrics(State(state): State<Arc<AppState>>) -> String {
    let requests = state.metrics.requests.load(Ordering::Relaxed);
    let synth_us = state.metrics.synth_us_total.load(Ordering::Relaxed);
    let (cached, cache_bytes) = state
        .cache
        .lock()
        .map(|cache| (cache.len(), cache.bytes()))
        .unwrap_or((0, 0));
    format!(
        "# HELP orbita_tts_requests_total Speech requests.\n\
         # TYPE orbita_tts_requests_total counter\n\
         orbita_tts_requests_total {requests}\n\
         # TYPE orbita_tts_errors_total counter\n\
         orbita_tts_errors_total {}\n\
         # TYPE orbita_tts_cache_hits_total counter\n\
         orbita_tts_cache_hits_total {}\n\
         # TYPE orbita_tts_synth_seconds_total counter\n\
         orbita_tts_synth_seconds_total {}\n\
         # TYPE orbita_tts_cache_entries gauge\n\
         orbita_tts_cache_entries {cached}\n\
         # TYPE orbita_tts_cache_bytes gauge\n\
         orbita_tts_cache_bytes {cache_bytes}\n",
        state.metrics.errors.load(Ordering::Relaxed),
        state.metrics.cache_hits.load(Ordering::Relaxed),
        synth_us as f64 / 1_000_000.0,
    )
}

#[derive(Deserialize)]
struct SpeechRequest {
    input: Option<String>,
    text: Option<String>,
    response_format: Option<String>,
    speed: Option<f32>,
}

async fn speech(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
    }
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
    if text.chars().count() > MAX_TEXT_CHARS {
        return error(
            StatusCode::BAD_REQUEST,
            format!("'input' is longer than {MAX_TEXT_CHARS} characters"),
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

    state.metrics.requests.fetch_add(1, Ordering::Relaxed);
    if let Some(cached) = state
        .cache
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(&key))
    {
        state.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
        return (
            [(header::CONTENT_TYPE, "audio/opus")],
            cached.as_ref().clone(),
        )
            .into_response();
    }

    let started = Instant::now();
    let engine = Arc::clone(&state.engine);
    let synth_text = text.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut engine = engine.lock().expect("engine lock");
        engine.synthesize(&synth_text, speed)
    })
    .await;
    let samples = match result {
        Ok(Ok(samples)) => samples,
        Ok(Err(error)) => {
            state.metrics.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("synthesis failed: {error}");
            return self::error(StatusCode::INTERNAL_SERVER_ERROR, "synthesis failed");
        }
        Err(error) => {
            state.metrics.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("synthesis task failed: {error}");
            return self::error(StatusCode::INTERNAL_SERVER_ERROR, "synthesis failed");
        }
    };
    let synth_us = started.elapsed().as_micros() as u64;
    state
        .metrics
        .synth_us_total
        .fetch_add(synth_us, Ordering::Relaxed);
    state
        .metrics
        .last_synth_us
        .store(synth_us, Ordering::Relaxed);

    let wav = match wav_bytes(&samples, state.sample_rate) {
        Ok(bytes) => bytes,
        Err(error) => {
            state.metrics.errors.fetch_add(1, Ordering::Relaxed);
            return self::error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        }
    };
    let body = match encode_opus(&wav) {
        Ok(bytes) => Arc::new(bytes),
        Err(error) => {
            state.metrics.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("opus encoding failed: {error}");
            return self::error(StatusCode::INTERNAL_SERVER_ERROR, "opus encoding failed");
        }
    };
    if let Ok(mut cache) = state.cache.lock() {
        cache.put(key, Arc::clone(&body));
    }
    (
        [(header::CONTENT_TYPE, "audio/opus")],
        body.as_ref().clone(),
    )
        .into_response()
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
            "-threads",
            "1",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_sentences_and_protects_abbreviations() {
        assert_eq!(
            split_sentences("Привет. Как дела?"),
            vec!["Привет.".to_string(), "Как дела?".to_string()]
        );
        assert_eq!(
            split_sentences("Купи хлеб и т.д. Потом позвони."),
            vec!["Купи хлеб и т.д. Потом позвони.".to_string()]
        );
    }

    #[test]
    fn buffers_short_sentences() {
        let buffers = buffer_sentences(&["Привет.".to_string(), "Как дела?".to_string()]);
        assert_eq!(buffers, vec!["Привет. Как дела?".to_string()]);

        let long = "Это очень длинное предложение, которое точно больше двадцати пяти символов."
            .to_string();
        let buffers = buffer_sentences(&[long.clone()]);
        assert_eq!(buffers, vec![long]);
    }

    #[test]
    fn opus_cache_is_bounded() {
        let mut cache = OpusCache::new();
        for index in 0..(CACHE_MAX_ENTRIES + 10) {
            cache.put(format!("{index}"), Arc::new(vec![0u8; 1024]));
        }
        assert!(cache.len() <= CACHE_MAX_ENTRIES);
        assert!(cache.bytes() <= CACHE_MAX_BYTES);
    }
}
