//! WebSocket smoke test for the `orbita-asr` `:8006` contract.
//!
//! This is the Rust replacement for `deploy/asr/verify-ws.py`. It opens the
//! ASR WebSocket, sends the JSON config followed by PCM16 mono 16 kHz frames,
//! and checks the transcript events. It never records or stores audio.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const SAMPLE_RATE: u32 = 16_000;
const FRAME_MS: u64 = 20;
const FRAME_BYTES: usize = (SAMPLE_RATE as usize * FRAME_MS as usize / 1000) * 2;

#[derive(Debug, Clone)]
struct Args {
    url: String,
    wav: Option<String>,
    silence_seconds: f64,
    tail_silence_seconds: f64,
    final_timeout: f64,
    expect: Option<String>,
    allow_no_transcript: bool,
    connect_timeout: f64,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            url: "ws://127.0.0.1:8006/".to_owned(),
            wav: None,
            silence_seconds: 1.0,
            tail_silence_seconds: 2.0,
            final_timeout: 15.0,
            expect: None,
            allow_no_transcript: false,
            connect_timeout: 5.0,
        }
    }
}

#[derive(Debug)]
enum Failure {
    Usage(String),
    Run(String),
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };

    let runtime = tokio::runtime::Runtime::new().expect("building the tokio runtime");
    match runtime.block_on(run(args)) {
        Ok(()) => {}
        Err(Failure::Usage(error)) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
        Err(Failure::Run(error)) => {
            eprintln!("WS_FAIL {error}");
            std::process::exit(1);
        }
    }
}

fn parse_args<I: IntoIterator<Item = String>>(raw: I) -> Result<Args, String> {
    let mut args = Args::default();
    let mut iter = raw.into_iter();
    while let Some(flag) = iter.next() {
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag.as_str(), None), |(name, value)| (name, Some(value)));
        let value = |iter: &mut <I as IntoIterator>::IntoIter| {
            inline
                .map(str::to_owned)
                .or_else(|| iter.next())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match name {
            "--url" => args.url = value(&mut iter)?,
            "--wav" => args.wav = Some(value(&mut iter)?),
            "--silence-seconds" => {
                args.silence_seconds = value(&mut iter)?
                    .parse()
                    .map_err(|_| "--silence-seconds must be a number".to_owned())?;
            }
            "--tail-silence-seconds" => {
                args.tail_silence_seconds = value(&mut iter)?
                    .parse()
                    .map_err(|_| "--tail-silence-seconds must be a number".to_owned())?;
            }
            "--final-timeout" => {
                args.final_timeout = value(&mut iter)?
                    .parse()
                    .map_err(|_| "--final-timeout must be a number".to_owned())?;
            }
            "--expect" => args.expect = Some(value(&mut iter)?),
            "--allow-no-transcript" => args.allow_no_transcript = true,
            "--connect-timeout" => {
                args.connect_timeout = value(&mut iter)?
                    .parse()
                    .map_err(|_| "--connect-timeout must be a number".to_owned())?;
            }
            "-h" | "--help" => {
                return Err(
                    "usage: orbita-asr-verify [--url ws://127.0.0.1:8006/] [--wav FILE]\n\
                     [--silence-seconds N] [--tail-silence-seconds N] [--final-timeout N]\n\
                     [--expect TEXT] [--allow-no-transcript] [--connect-timeout N]"
                        .to_owned(),
                );
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(args)
}

async fn run(args: Args) -> Result<(), Failure> {
    let audio = if let Some(path) = &args.wav {
        read_wav(path).map_err(Failure::Usage)?
    } else {
        silence(args.silence_seconds)
    };
    let require_final = if args.wav.is_some() {
        true
    } else {
        !args.allow_no_transcript
    };
    let trailing = if args.wav.is_some() {
        silence(args.tail_silence_seconds)
    } else {
        Vec::new()
    };

    let connect = tokio::time::timeout(
        Duration::from_secs_f64(args.connect_timeout.max(0.1)),
        connect_async(&args.url),
    )
    .await
    .map_err(|_| Failure::Run("timed out connecting to WebSocket".to_owned()))?
    .map_err(|error| Failure::Run(format!("WebSocket connect failed: {error}")))?;
    let (mut socket, _) = connect;

    socket
        .send(Message::Text(
            json!({"sample_rate": SAMPLE_RATE}).to_string().into(),
        ))
        .await
        .map_err(|error| Failure::Run(format!("sending config: {error}")))?;

    for chunk in audio.chunks(FRAME_BYTES) {
        socket
            .send(Message::Binary(chunk.to_vec().into()))
            .await
            .map_err(|error| Failure::Run(format!("sending audio: {error}")))?;
        frame_sleep().await;
    }
    for chunk in trailing.chunks(FRAME_BYTES) {
        socket
            .send(Message::Binary(chunk.to_vec().into()))
            .await
            .map_err(|error| Failure::Run(format!("sending trailing silence: {error}")))?;
        frame_sleep().await;
    }

    if !require_final {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let Some(message) = next_message(&mut socket, Duration::from_millis(500)).await? else {
                break;
            };
            match message {
                Message::Text(text) => println!("{text}"),
                Message::Close(_) => {
                    return Err(Failure::Run(
                        "server closed after config; handshake rejected".to_owned(),
                    ));
                }
                _ => {}
            }
        }
        println!("WS_OK handshake and config accepted; no speech sent");
        close(&mut socket).await;
        return Ok(());
    }

    let deadline = Instant::now() + Duration::from_secs_f64(args.final_timeout.max(0.1));
    let mut finals: Vec<Value> = Vec::new();
    let mut seen_final = false;
    while Instant::now() < deadline {
        let wait = (deadline - Instant::now()).min(Duration::from_secs(1));
        let Some(message) = next_message(&mut socket, wait).await? else {
            continue;
        };
        match message {
            Message::Text(text) => {
                println!("{text}");
                let Ok(event) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if event.get("end_of_utt").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                seen_final = true;
                let event_text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                finals.push(event.clone());
                if let Some(expected) = &args.expect {
                    if event_text.to_lowercase().contains(&expected.to_lowercase()) {
                        break;
                    }
                } else if !event_text.trim().is_empty() {
                    break;
                }
            }
            Message::Close(_) => {
                return Err(Failure::Run(
                    "server closed before a final transcript".to_owned(),
                ));
            }
            _ => {}
        }
    }

    if !seen_final {
        return Err(Failure::Run("no end_of_utt transcript received".to_owned()));
    }
    let joined = finals
        .iter()
        .filter_map(|event| event.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(expected) = &args.expect
        && !joined.to_lowercase().contains(&expected.to_lowercase())
    {
        return Err(Failure::Run(format!(
            "expected substring {expected:?} not found in {joined:?}"
        )));
    }
    if finals.iter().all(|event| {
        event
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .is_empty()
    }) {
        return Err(Failure::Run("final transcript is empty".to_owned()));
    }
    println!("WS_OK final transcript received");
    close(&mut socket).await;
    Ok(())
}

async fn next_message(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    timeout: Duration,
) -> Result<Option<Message>, Failure> {
    match tokio::time::timeout(timeout, socket.next()).await {
        Err(_) => Ok(None),
        Ok(None) => Err(Failure::Run("WebSocket closed".to_owned())),
        Ok(Some(Ok(Message::Ping(payload)))) => {
            socket
                .send(Message::Pong(payload))
                .await
                .map_err(|error| Failure::Run(format!("sending pong: {error}")))?;
            Ok(None)
        }
        Ok(Some(Ok(Message::Pong(_)))) => Ok(None),
        Ok(Some(Ok(message))) => Ok(Some(message)),
        Ok(Some(Err(error))) => Err(Failure::Run(format!("WebSocket read failed: {error}"))),
    }
}

async fn close(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let _ = socket.close(None).await;
}

async fn frame_sleep() {
    // Roughly 4x realtime; GigaAM CPU RTF is about 0.1.
    tokio::time::sleep(Duration::from_millis(FRAME_MS / 4)).await;
}

fn silence(seconds: f64) -> Vec<u8> {
    let samples = (SAMPLE_RATE as f64 * seconds.max(0.0)) as usize;
    vec![0u8; samples * 2]
}

fn read_wav(path: &str) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("{path} is not a RIFF/WAVE file"));
    }
    let mut offset = 12;
    let mut format = None;
    let mut data = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let end = start.saturating_add(size).min(bytes.len());
        if id == b"fmt " && end >= start + 16 {
            let audio_format = u16::from_le_bytes(bytes[start..start + 2].try_into().unwrap());
            let channels = u16::from_le_bytes(bytes[start + 2..start + 4].try_into().unwrap());
            let rate = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            let bits = u16::from_le_bytes(bytes[start + 14..start + 16].try_into().unwrap());
            format = Some((audio_format, channels, rate, bits));
        } else if id == b"data" {
            data = Some(bytes[start..end].to_vec());
        }
        offset = start.saturating_add(size).saturating_add(size & 1);
    }
    let (audio_format, channels, rate, bits) =
        format.ok_or_else(|| format!("{path} has no fmt chunk"))?;
    if audio_format != 1 || channels != 1 || rate != SAMPLE_RATE || bits != 16 {
        return Err(format!(
            "{path} must be mono 16-bit {SAMPLE_RATE} Hz (got format={audio_format}, \
             channels={channels}, rate={rate}, bits={bits})"
        ));
    }
    data.ok_or_else(|| format!("{path} has no data chunk"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes(channels: u16, rate: u32, bits: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + payload.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(channels) * u32::from(bits) / 8).to_le_bytes());
        out.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_mono_16k_pcm() {
        let dir = std::env::temp_dir().join(format!("orbita-verify-ws-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ok.wav");
        std::fs::write(&path, wav_bytes(1, 16_000, 16, &[1, 0, 2, 0])).unwrap();
        assert_eq!(read_wav(path.to_str().unwrap()).unwrap(), vec![1, 0, 2, 0]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_wrong_format() {
        let dir = std::env::temp_dir().join(format!("orbita-verify-ws-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.wav");
        std::fs::write(&path, wav_bytes(2, 16_000, 16, &[0, 0, 0, 0])).unwrap();
        assert!(read_wav(path.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_inline_and_separate_arguments() {
        let args = parse_args(
            ["--url=ws://127.0.0.1:8016/", "--silence-seconds", "2"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(args.url, "ws://127.0.0.1:8016/");
        assert_eq!(args.silence_seconds, 2.0);
    }
}
