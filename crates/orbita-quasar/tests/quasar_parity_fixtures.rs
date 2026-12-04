//! Offline parity fixtures for the AAPI client frames.
//!
//! These tests do not open sockets: they decode the recorded client frames
//! and assert the event shape that the voice path must handle. Apply this file
//! and `fixtures/` on the `feat/quasar-rust` branch after the voice-core code
//! lands; the fixtures are generated in `/tmp/quasar-parity` and are not part
//! of the production repository until then.

use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use orbita_proto::n_alice::{
    EEventType,
    n_alice_api::{
        TClientMessage,
        t_client_message::{Message as ClientMessage, t_event::Event as ClientEventKind},
        t_stream_control::{Action as StreamAction, t_action_close::EReason},
    },
    t_alice_request_proto::t_request::DeviceStateType,
};
use prost::Message as ProstMessage;
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/quasar-parity")
}

/// Decode the client binary frames of a recorder JSONL file.
fn client_frames(name: &str) -> Vec<Vec<u8>> {
    let path = fixture_dir().join(name);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    raw.lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            if value.get("type")?.as_str()? != "frame" {
                return None;
            }
            if value.get("dir")?.as_str()? != "c" {
                return None;
            }
            if value.get("kind")?.as_str()? != "binary" {
                return None;
            }
            STANDARD.decode(value.get("data")?.as_str()?).ok()
        })
        .collect()
}

fn decode(frame: &[u8]) -> TClientMessage {
    assert_eq!(
        frame.get(..4),
        Some(b"AAPI".as_slice()),
        "not an AAPI frame"
    );
    TClientMessage::decode(&frame[4..]).expect("TClientMessage")
}

fn text_input(message: TClientMessage) -> (String, String) {
    let Some(ClientMessage::Event(event)) = message.message else {
        panic!("expected Event message");
    };
    let Some(ClientEventKind::TextInput(request)) = event.event else {
        panic!("expected TextInput");
    };
    let header = request.header.expect("header");
    let event = request
        .request
        .and_then(|request| request.event)
        .expect("event");
    assert_eq!(event.r#type, Some(EEventType::TextInput as i32));
    (
        header.dialog_id.unwrap_or_default(),
        event.text.unwrap_or_default(),
    )
}

#[test]
fn text_input_fixture_decodes() {
    let frames = client_frames("text-input.jsonl");
    assert_eq!(frames.len(), 1);
    let (dialog, text) = text_input(decode(&frames[0]));
    assert_eq!(dialog, "text-input-dialog");
    assert_eq!(text, "привет");
}

#[test]
fn voice_fixture_has_voice_input_and_audio_pages() {
    let frames = client_frames("voice-light.jsonl");
    assert!(frames.len() >= 3, "voice vector has input, pages and close");
    let Some(ClientMessage::Event(event)) = decode(&frames[0]).message else {
        panic!("expected Event");
    };
    let Some(ClientEventKind::VoiceInput(request)) = event.event else {
        panic!("expected VoiceInput");
    };
    let request = request.request.expect("request");
    assert_eq!(
        request.event.and_then(|event| event.r#type),
        Some(EEventType::VoiceInput as i32)
    );
    assert!(matches!(
        request.device_state_type,
        Some(DeviceStateType::DeviceStateRaw(_))
    ));

    // Audio frames are a 4-byte big-endian stream id followed by one complete
    // Ogg page. The Rust voice path must decode these to 16 kHz PCM for ASR.
    let first_audio = &frames[1];
    assert_eq!(&first_audio[..4], &1024_u32.to_be_bytes());
    assert_eq!(&first_audio[4..8], b"OggS");

    let Some(ClientMessage::StreamControl(control)) = decode(frames.last().unwrap()).message else {
        panic!("expected StreamControl");
    };
    assert!(matches!(
        control.action,
        Some(StreamAction::Close(close)) if close.reason == EReason::StopRecording as i32
    ));
}

#[test]
fn control_fixture_covers_sync_log_and_stat() {
    let frames = client_frames("control-acks.jsonl");
    assert_eq!(frames.len(), 3);
    let mut kinds = Vec::new();
    for frame in &frames {
        let Some(ClientMessage::Event(event)) = decode(frame).message else {
            panic!("expected Event");
        };
        kinds.push(match event.event {
            Some(ClientEventKind::SynchronizeStateRequest(_)) => "sync",
            Some(ClientEventKind::LogSpotter(_)) => "log",
            Some(ClientEventKind::RequestStat(_)) => "stat",
            other => panic!("unexpected event {other:?}"),
        });
    }
    assert_eq!(kinds, ["sync", "log", "stat"]);
}
