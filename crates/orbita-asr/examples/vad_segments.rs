//! Dump VAD segments for one 16 kHz mono PCM16 WAV file.
//!
//! This mirrors `StreamingAsrSession` without a recognizer so the Rust VAD can
//! be compared segment-by-segment with qsg's Python `StreamingVADBuffer`.
//!
//! ```sh
//! cargo run -p orbita-asr --no-default-features --example vad_segments -- \
//!   --vad ten --lib /path/libten_vad.so --threshold 0.3 \
//!   --eou-silence-ms 600 --min-utterance-ms 1500 --max-utterance-ms 8000 \
//!   --gate-ratio 0.3 --gate-max-rms 900 file.wav
//! ```

use std::{
    fs,
    path::{Path, PathBuf},
};

use orbita_asr::{
    EnergyFallback, EnergyVad, TenVadLibrary, VadDetector,
    vad::{HOP_SIZE, SAMPLE_RATE, StreamingVadBuffer},
};
use serde_json::{Value, json};

const FEED_SAMPLES: usize = 1_600; // 100 ms, same as the WebSocket client

struct Args {
    file: PathBuf,
    vad: String,
    lib: Option<String>,
    threshold: f32,
    eou_silence_ms: u64,
    min_utterance_ms: u64,
    max_utterance_ms: u64,
    gate_ratio: f32,
    gate_max_rms: f32,
    fallback_enabled: bool,
    fallback_rms: f32,
    fallback_peak: f32,
    append_silence_ms: u64,
    input_gain: f32,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut args = std::env::args().skip(1);
        let mut parsed = Self {
            file: PathBuf::new(),
            vad: "ten".to_owned(),
            lib: std::env::var("TEN_VAD_LIB").ok(),
            threshold: 0.3,
            eou_silence_ms: 600,
            min_utterance_ms: 1_500,
            max_utterance_ms: 8_000,
            gate_ratio: 0.0,
            gate_max_rms: 900.0,
            fallback_enabled: true,
            fallback_rms: 0.06,
            fallback_peak: 0.25,
            append_silence_ms: 3_000,
            input_gain: 1.0,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--vad" => parsed.vad = take(&mut args, "--vad")?,
                "--lib" => parsed.lib = Some(take(&mut args, "--lib")?),
                "--threshold" => {
                    parsed.threshold = parse(&mut args, "--threshold")?;
                }
                "--eou-silence-ms" => {
                    parsed.eou_silence_ms = parse(&mut args, "--eou-silence-ms")?;
                }
                "--min-utterance-ms" => {
                    parsed.min_utterance_ms = parse(&mut args, "--min-utterance-ms")?;
                }
                "--max-utterance-ms" => {
                    parsed.max_utterance_ms = parse(&mut args, "--max-utterance-ms")?;
                }
                "--gate-ratio" => {
                    parsed.gate_ratio = parse(&mut args, "--gate-ratio")?;
                }
                "--gate-max-rms" => {
                    parsed.gate_max_rms = parse(&mut args, "--gate-max-rms")?;
                }
                "--fallback-enabled" => {
                    parsed.fallback_enabled = parse(&mut args, "--fallback-enabled")?;
                }
                "--fallback-rms" => {
                    parsed.fallback_rms = parse(&mut args, "--fallback-rms")?;
                }
                "--fallback-peak" => {
                    parsed.fallback_peak = parse(&mut args, "--fallback-peak")?;
                }
                "--append-silence-ms" => {
                    parsed.append_silence_ms = parse(&mut args, "--append-silence-ms")?;
                }
                "--input-gain" => {
                    parsed.input_gain = parse(&mut args, "--input-gain")?;
                }
                other if other.starts_with("--") => {
                    return Err(format!("unknown option {other}"));
                }
                other => parsed.file = PathBuf::from(other),
            }
        }
        if parsed.file.as_os_str().is_empty() {
            return Err("usage: vad_segments [options] file.wav".to_owned());
        }
        Ok(parsed)
    }
}

fn take(args: &mut impl Iterator<Item = String>, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} needs a value"))
}

fn parse<T: std::str::FromStr>(
    args: &mut impl Iterator<Item = String>,
    name: &str,
) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    let value = take(args, name)?;
    value.parse().map_err(|error| format!("{name}: {error}"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("vad_segments: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = Args::parse()?;
    let mut samples = read_wav(&args.file)?;
    if samples.is_empty() {
        return Err(format!("{} has no samples", args.file.display()));
    }
    let original_samples = samples.len();
    samples.extend(std::iter::repeat_n(
        0_i16,
        (args.append_silence_ms as usize * SAMPLE_RATE) / 1000,
    ));
    if (args.input_gain - 1.0).abs() > f32::EPSILON {
        samples = samples
            .iter()
            .map(|sample| ((*sample as f32) * args.input_gain).clamp(-32768.0, 32767.0) as i16)
            .collect();
    }

    let mut library = None;
    let detector: Box<dyn VadDetector> = match args.vad.as_str() {
        "ten" => {
            let loaded =
                TenVadLibrary::load(args.lib.as_deref()).map_err(|error| error.to_string())?;
            let version = loaded.version().map(ToOwned::to_owned);
            let detector = loaded
                .create_detector(args.threshold)
                .map_err(|error| error.to_string())?;
            library = Some((loaded, version));
            Box::new(detector)
        }
        "energy" => Box::new(EnergyVad::new(args.threshold)),
        other => return Err(format!("unknown VAD {other}; use ten or energy")),
    };

    let mut buffer = StreamingVadBuffer::new(
        SAMPLE_RATE,
        args.threshold,
        200,
        100,
        300,
        true,
        500,
        200,
        detector,
    )
    .with_energy_gate(args.gate_ratio, args.gate_max_rms)
    .with_energy_fallback(EnergyFallback {
        enabled: args.fallback_enabled,
        min_rms: args.fallback_rms,
        min_peak: args.fallback_peak,
    });

    let mut first_final: Option<Value> = None;
    let mut fed_samples = 0;
    for chunk in samples.chunks(FEED_SAMPLES) {
        buffer.add_audio(chunk);
        fed_samples += chunk.len();
        buffer.process_available_audio(false);
        if let Some(final_event) = check_final(&buffer, fed_samples, &args) {
            first_final = Some(final_event);
            break;
        }
    }
    if first_final.is_none() {
        buffer.process_available_audio(true);
        first_final = check_final(&buffer, fed_samples, &args);
        if first_final.is_none() && !buffer.accumulated_audio().is_empty() {
            first_final = Some(json!({
                "fed_samples": fed_samples,
                "processed_samples": buffer.total_samples_processed(),
                "voice_ms": ms(buffer.duration_seconds()),
                "reason": "final_flush",
                "silence_gap_ms": buffer.recent_silence_gap_ms(),
            }));
        }
    }

    let segments: Vec<Value> = buffer
        .voice_segments()
        .iter()
        .map(|segment| json!([segment.start_sample, segment.end_sample]))
        .collect();
    let report = json!({
        "file": args.file.display().to_string(),
        "vad": args.vad,
        "ten_vad_version": library.as_ref().and_then(|(_, version)| version.clone()),
        "sample_rate": SAMPLE_RATE,
        "hop": HOP_SIZE,
        "original_samples": original_samples,
        "samples": samples.len(),
        "append_silence_ms": args.append_silence_ms,
        "input_gain": args.input_gain,
        "threshold": args.threshold,
        "eou_silence_ms": args.eou_silence_ms,
        "min_utterance_ms": args.min_utterance_ms,
        "max_utterance_ms": args.max_utterance_ms,
        "gate_ratio": args.gate_ratio,
        "gate_max_rms": args.gate_max_rms,
        "kept_segments": segments,
        "kept_samples": buffer.accumulated_audio().len(),
        "peak_segment_rms": buffer.peak_segment_rms(),
        "processed_samples": buffer.total_samples_processed(),
        "first_final": first_final,
    });
    println!(
        "{}",
        serde_json::to_string(&report).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn check_final(buffer: &StreamingVadBuffer, fed_samples: usize, args: &Args) -> Option<Value> {
    if buffer.accumulated_audio().is_empty() {
        return None;
    }
    let voice_ms = ms(buffer.duration_seconds());
    let silence_boundary = buffer.has_recent_silence_gap(args.eou_silence_ms as f64)
        && voice_ms >= args.min_utterance_ms;
    let max_reached = voice_ms >= args.max_utterance_ms;
    if !silence_boundary && !max_reached {
        return None;
    }
    Some(json!({
        "fed_samples": fed_samples,
        "processed_samples": buffer.total_samples_processed(),
        "voice_ms": voice_ms,
        "reason": if max_reached { "max_utterance" } else { "eou_silence" },
        "silence_gap_ms": buffer.recent_silence_gap_ms(),
    }))
}

fn ms(seconds: f64) -> u64 {
    (seconds * 1000.0).round() as u64
}

fn read_wav(path: &Path) -> Result<Vec<i16>, String> {
    let data = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(format!("{} is not a RIFF/WAVE file", path.display()));
    }

    let mut format: Option<(u16, u16, u32, u16)> = None;
    let mut payload: Option<&[u8]> = None;
    let mut position = 12;
    while position + 8 <= data.len() {
        let id = &data[position..position + 4];
        let size = u32::from_le_bytes(
            data[position + 4..position + 8]
                .try_into()
                .map_err(|_| "truncated WAV chunk header".to_owned())?,
        ) as usize;
        let body_start = position + 8;
        let body_end = body_start.checked_add(size).ok_or("WAV chunk overflow")?;
        if body_end > data.len() {
            return Err(format!("{} has a truncated WAV chunk", path.display()));
        }
        let body = &data[body_start..body_end];
        match id {
            b"fmt " => {
                if body.len() < 16 {
                    return Err("short WAV fmt chunk".to_owned());
                }
                let audio_format = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let bits = u16::from_le_bytes([body[14], body[15]]);
                format = Some((audio_format, channels, sample_rate, bits));
            }
            b"data" => payload = Some(body),
            _ => {}
        }
        position = body_end + (size & 1);
    }

    let (audio_format, channels, sample_rate, bits) = format.ok_or("WAV has no fmt chunk")?;
    if audio_format != 1 || channels != 1 || sample_rate != SAMPLE_RATE as u32 || bits != 16 {
        return Err(format!(
            "expected PCM16 mono 16 kHz, got format={audio_format} channels={channels} \
             rate={sample_rate} bits={bits}"
        ));
    }
    let body = payload.ok_or("WAV has no data chunk")?;
    let (pairs, _) = body.as_chunks::<2>();
    let samples = pairs.iter().map(|pair| i16::from_le_bytes(*pair)).collect();
    Ok(samples)
}
