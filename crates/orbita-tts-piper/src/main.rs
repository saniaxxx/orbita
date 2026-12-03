use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use piper_rs::Piper;
use regex::Regex;

mod server;
mod silero;
mod text;
mod vse;
use silero::Silero;
use text::TextNormalizer;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

fn default_data_dir() -> PathBuf {
    env::var_os("PIPER_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/alisa-rs/mvp/data"))
}

fn load_piper(model: &Path, config: &Path, provider: &str) -> Result<Piper> {
    match Piper::new_with_provider(model, config, provider) {
        Ok(piper) => Ok(piper),
        Err(error) if provider.eq_ignore_ascii_case("cuda") => {
            eprintln!("CUDA unavailable ({error}); falling back to CPU");
            Ok(Piper::new(model, config)?)
        }
        Err(error) => Err(error.into()),
    }
}

fn split_keep(text: &str, re: &Regex) -> Vec<String> {
    let mut parts = Vec::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        parts.push(text[last..m.start()].to_string());
        parts.push(m.as_str().to_string());
        last = m.end();
    }
    parts.push(text[last..].to_string());
    parts
}

fn clean_word(part: &str) -> String {
    part.to_lowercase()
        .trim_matches(|c| ".,!?:[]{}<>'—–-/".contains(c))
        .to_string()
}

/// `+` before a vowel becomes a combining acute after it, as the Python
/// handler does; `+` anywhere else is dropped.
fn plus_to_acute(text: &str) -> String {
    let vowels = "аеёиоуыэюяАЕЁИОУЫЭЮЯ";
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '+' {
            out.push(c);
            continue;
        }
        let Some(&next) = chars.peek() else { continue };
        if !vowels.contains(next) {
            continue;
        }
        chars.next();
        out.push(next);
        if next != 'ё' && next != 'Ё' {
            out.push('\u{0301}');
        }
    }
    out
}

fn apply_corrections(original: &str, stressed: &str, words: &HashSet<String>) -> String {
    let split = Regex::new(r"([\s.,!?:\[\]{}<>'—–\-/]+)").unwrap();
    let left = split_keep(original, &split);
    let right = split_keep(stressed, &split);
    if left.len() != right.len() {
        return plus_to_acute(stressed);
    }
    let mut out = String::with_capacity(stressed.len());
    for (orig, stressed_part) in left.iter().zip(&right) {
        if words.contains(&clean_word(orig)) {
            out.push_str(stressed_part);
        } else {
            out.push_str(orig);
        }
    }
    plus_to_acute(&out)
}

fn preprocess(
    text: &str,
    silero: &mut Silero,
    words: &HashSet<String>,
    phrases: &[String],
) -> String {
    // The fork masks espeak phrases first and only runs Silero when a
    // homograph remains outside them (`remaining_words & correction_words`).
    let masked = silero::mask_espeak_phrases(text, phrases);
    let word_re = Regex::new(r"\p{L}+").unwrap();
    let remaining: HashSet<String> = word_re
        .find_iter(&masked)
        .map(|m| m.as_str().to_lowercase())
        .collect();
    if remaining.is_disjoint(words) {
        return plus_to_acute(text);
    }
    let marked = silero::pre_mark(text);
    let stressed = silero.process(&marked);
    apply_corrections(text, &stressed, words)
}

fn load_words(path: &Path) -> Result<HashSet<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(text
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim().to_lowercase())
        .filter(|word| !word.is_empty())
        .collect())
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if let Some(port) = arg_value(&args, "--http-port").and_then(|value| value.parse::<u16>().ok())
    {
        let host = arg_value(&args, "--http-host").unwrap_or_else(|| "127.0.0.1".to_string());
        let dir = arg_value(&args, "--silero-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data_dir());
        let model = arg_value(&args, "--model")
            .unwrap_or_else(|| "/opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx".to_string());
        let config = arg_value(&args, "--config")
            .unwrap_or_else(|| "/opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json".to_string());
        let silence = arg_value(&args, "--silence")
            .and_then(|value| value.parse::<f32>().ok())
            .unwrap_or(0.15);
        let provider =
            arg_value(&args, "--execution-provider").unwrap_or_else(|| "cuda".to_string());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        runtime.block_on(server::serve(
            &host,
            port,
            dir,
            PathBuf::from(model),
            PathBuf::from(config),
            silence,
            &provider,
        ))?;
        return Ok(());
    }
    if let Some(path) = arg_value(&args, "--stress-file") {
        let dir = arg_value(&args, "--silero-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data_dir());
        let homographs = arg_value(&args, "--homographs")
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("homographs.txt"));
        let words = load_words(&homographs)?;
        let phrases = silero::load_espeak_phrases(&dir.join("espeak_phrases.txt"))?;
        let normalizer = TextNormalizer::load(&dir)?;
        let mut silero =
            Silero::load(&dir).with_context(|| format!("load silero from {}", dir.display()))?;
        for line in std::fs::read_to_string(&path)
            .with_context(|| format!("read {path}"))?
            .lines()
        {
            let raw = line.trim();
            if raw.is_empty() {
                continue;
            }
            let normalized = normalizer.normalize(raw);
            let spoken = preprocess(&normalized, &mut silero, &words, &phrases);
            println!("{raw}\t{spoken}");
        }
        return Ok(());
    }
    if let Some(path) = arg_value(&args, "--phoneme-file") {
        let dir = arg_value(&args, "--silero-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data_dir());
        let homographs = arg_value(&args, "--homographs")
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("homographs.txt"));
        let words = load_words(&homographs)?;
        let phrases = silero::load_espeak_phrases(&dir.join("espeak_phrases.txt"))?;
        let normalizer = TextNormalizer::load(&dir)?;
        let mut silero =
            Silero::load(&dir).with_context(|| format!("load silero from {}", dir.display()))?;
        let config_path = arg_value(&args, "--config")
            .unwrap_or_else(|| "/opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json".to_string());
        let config_text =
            std::fs::read_to_string(&config_path).with_context(|| format!("read {config_path}"))?;
        let config_json: serde_json::Value =
            serde_json::from_str(&config_text).context("parse model config")?;
        let voice = config_json["espeak"]["voice"].as_str().unwrap_or("ru");
        for line in std::fs::read_to_string(&path)
            .with_context(|| format!("read {path}"))?
            .lines()
        {
            let raw = line.trim();
            if raw.is_empty() {
                continue;
            }
            let normalized = normalizer.normalize(raw);
            let spoken = preprocess(&normalized, &mut silero, &words, &phrases);
            let phonemes = piper_rs::phonemize_text(&spoken, voice).unwrap_or_default();
            println!("{raw}\t{phonemes}");
        }
        return Ok(());
    }
    let model = arg_value(&args, "--model")
        .unwrap_or_else(|| "/opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx".to_string());
    let config = arg_value(&args, "--config")
        .unwrap_or_else(|| "/opt/alisa-rs/mvp/data/ru_RU-alisa-medium.onnx.json".to_string());
    let out = arg_value(&args, "--out").unwrap_or_else(|| "/tmp/alisa_rs.wav".to_string());
    let text = match arg_value(&args, "--text-file") {
        Some(path) => std::fs::read_to_string(&path).with_context(|| format!("read {path}"))?,
        None => arg_value(&args, "--text").context("--text or --text-file is required")?,
    };
    let use_accent = !args.iter().any(|a| a == "--no-accent");

    let mut spoken = text.trim().to_string();
    if use_accent {
        let dir = arg_value(&args, "--silero-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_data_dir());
        let homographs = arg_value(&args, "--homographs")
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("homographs.txt"));
        let words = load_words(&homographs)?;
        let phrases = silero::load_espeak_phrases(&dir.join("espeak_phrases.txt"))?;
        let normalizer = TextNormalizer::load(&dir)?;
        let started = Instant::now();
        let mut silero =
            Silero::load(&dir).with_context(|| format!("load silero from {}", dir.display()))?;
        eprintln!("silero load: {:.3}s", started.elapsed().as_secs_f32());
        let normalized = normalizer.normalize(&spoken);
        spoken = preprocess(&normalized, &mut silero, &words, &phrases);
        eprintln!("stress: {:.3}s", started.elapsed().as_secs_f32());
    }
    eprintln!("text: {spoken}");
    if args.iter().any(|a| a == "--stress-only") {
        println!("{spoken}");
        return Ok(());
    }

    let provider = arg_value(&args, "--execution-provider").unwrap_or_else(|| "cuda".to_string());
    let started = Instant::now();
    let mut piper = load_piper(Path::new(&model), Path::new(&config), &provider)
        .with_context(|| format!("load piper model {model}"))?;
    eprintln!(
        "load: {:.3}s provider={}",
        started.elapsed().as_secs_f32(),
        piper.provider()
    );

    let noise_scale = arg_value(&args, "--noise-scale").and_then(|v| v.parse::<f32>().ok());
    let noise_w = arg_value(&args, "--noise-w").and_then(|v| v.parse::<f32>().ok());
    let length_scale = arg_value(&args, "--length-scale").and_then(|v| v.parse::<f32>().ok());
    let started = Instant::now();
    let (samples, rate) = piper
        .create(&spoken, false, None, length_scale, noise_scale, noise_w)
        .context("synthesize")?;
    let elapsed = started.elapsed().as_secs_f32();
    let audio_s = samples.len() as f32 / rate as f32;
    eprintln!(
        "synth: {:.3}s audio={:.3}s rtf={:.3}",
        elapsed,
        audio_s,
        elapsed / audio_s.max(0.001)
    );

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&out, spec)?;
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        writer.write_sample(value)?;
    }
    writer.finalize()?;
    println!("saved {out} ({rate} Hz, {audio_s:.3}s)");
    Ok(())
}
