//! Batch full-context benchmark for the GigaAM engine.
//!
//! usage: cargo run -p orbita-asr --release --example bench -- refs.jsonl out.json
//!
//! `refs.jsonl` has one object per line with `path` and `duration_s`; paths are
//! resolved relative to the current directory. This bypasses VAD/WebSocket and
//! measures the recogniser itself, for A/B against the Python `onnx-asr` run.

use std::time::Instant;

use orbita_asr::{GigaamConfig, GigaamRecognizer};
use serde_json::json;

fn read_pcm16_wav(path: &str) -> Vec<f32> {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("reading {path}: {error}"));
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let body = &bytes[offset + 8..(offset + 8 + size).min(bytes.len())];
        if id == b"fmt " {
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes([body[14], body[15]]);
            assert_eq!(
                (channels, rate, bits),
                (1, 16_000, 16),
                "{path}: need 16 kHz mono PCM16"
            );
        } else if id == b"data" {
            return body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes(*pair) as f32 / 32768.0)
                .collect();
        }
        offset += 8 + size + (size & 1);
    }
    panic!("{path}: no data chunk");
}

fn peak_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let refs_path = args.next().expect("usage: bench refs.jsonl out.json");
    let out_path = args.next().expect("usage: bench refs.jsonl out.json");

    let config = GigaamConfig::from_env().expect("model config");
    let started = Instant::now();
    let recognizer = GigaamRecognizer::load(&config).expect("loading the model");
    let load_s = started.elapsed().as_secs_f64();
    recognizer.warm_up().expect("warm-up");

    let refs = std::fs::read_to_string(&refs_path).expect("reading refs");
    let mut rows = Vec::new();
    for line in refs.lines().filter(|line| !line.trim().is_empty()) {
        let item: serde_json::Value = serde_json::from_str(line).expect("refs json");
        let path = item["path"].as_str().expect("path");
        let duration_s = item["duration_s"].as_f64().expect("duration_s");
        let samples = read_pcm16_wav(path);
        let started = Instant::now();
        let text = recognizer.recognize_blocking(&samples).expect("recognise");
        let decode_s = started.elapsed().as_secs_f64();
        println!(
            "{} {:.2}s {:.3}s RTF {:.3} | {}",
            item["id"].as_str().unwrap_or(path),
            duration_s,
            decode_s,
            decode_s / duration_s,
            text
        );
        rows.push(json!({
            "id": item["id"],
            "path": path,
            "ref": item["ref"],
            "duration_s": duration_s,
            "text": text,
            "decode_s": decode_s,
            "rtf": decode_s / duration_s,
        }));
    }

    let mut rtfs: Vec<f64> = rows
        .iter()
        .map(|row| row["rtf"].as_f64().unwrap())
        .collect();
    rtfs.sort_by(f64::total_cmp);
    let audio_s: f64 = rows
        .iter()
        .map(|row| row["duration_s"].as_f64().unwrap())
        .sum();
    let decode_s: f64 = rows
        .iter()
        .map(|row| row["decode_s"].as_f64().unwrap())
        .sum();
    let summary = json!({
        "model": config.model,
        "quantization": format!("{:?}", config.quantization),
        "device": format!("{:?}", config.device),
        "threads": config.threads,
        "max_tokens_per_step": config.max_tokens_per_step,
        "load_s": load_s,
        "files": rows.len(),
        "audio_s": audio_s,
        "decode_s": decode_s,
        "rtf_total": decode_s / audio_s,
        "rtf_p50": rtfs[rtfs.len() / 2],
        "rtf_p95": rtfs[(rtfs.len() as f64 * 0.95) as usize],
        "peak_rss_mib": peak_rss_mib(),
    });
    let output = json!({ "summary": summary, "rows": rows });
    std::fs::write(&out_path, serde_json::to_string_pretty(&output).unwrap())
        .expect("writing output");
    println!("{summary}");
}
