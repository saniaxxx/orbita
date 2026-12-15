//! Offline voice-path tests: a real WebSocket quasar against fake STT,
//! processor and TTS services. No station and no production service is used.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use audiopus::{Application, Channels, SampleRate, coder::Encoder};
use axum::{
    Json, Router,
    body::Body,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use orbita_proto::n_alice::{
    EEventType,
    TAliceRequestProto,
    n_alice_api::{
        TAliceResponseProto, TAsrResult, TClientMessage, TPush, TServerMessage, TStreamControl,
        TSynchronizeStateResponse,
        t_client_message::{
            Message as ClientMessage, TEvent as ClientEventMessage,
            t_event::Event as ClientEventKind,
        },
        t_server_message::{Message as ServerMessage, t_event::Event as ServerEventKind},
        t_stream_control::{Action as StreamAction, TActionClose, t_action_close::EReason},
    },
    // TAliceRequestProto lives in the NAlice package, not NAliceApi.
    t_alice_request_proto::{THeader as RequestHeader, TRequest},
};
use orbita_quasar::{Config, ConnectionRegistry, audio, uniproxy};
use prost::Message as ProstMessage;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, time::Instant};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message as WsMessage};

type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Fake STT

const ASR_FINAL: u8 = 0;
const ASR_PARTIAL_ONLY: u8 = 1;

#[derive(Default)]
struct AsrState {
    mode: AtomicU8,
    config: Mutex<Option<String>>,
    audio_bytes: AtomicUsize,
}

async fn fake_asr(ws: WebSocketUpgrade, State(state): State<Arc<AsrState>>) -> Response {
    ws.on_upgrade(move |socket| asr_socket(socket, state))
}

async fn asr_socket(mut socket: WebSocket, state: Arc<AsrState>) {
    if let Some(Ok(Message::Text(config))) = socket.recv().await {
        *state.config.lock().unwrap() = Some(config.to_string());
    }
    let mut final_sent = false;
    while let Some(message) = socket.recv().await {
        let Ok(Message::Binary(bytes)) = message else {
            break;
        };
        state.audio_bytes.fetch_add(bytes.len(), Ordering::Relaxed);
        let partial = json!({
            "end_of_utt": false,
            "text": "Алиса, при",
            "result_type": "partial",
            "reason": ""
        });
        if socket
            .send(Message::Text(partial.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
        if state.mode.load(Ordering::Relaxed) == ASR_FINAL && !final_sent {
            let final_event = json!({
                "end_of_utt": true,
                "text": "Алиса, привет",
                "result_type": "final",
                "reason": "eou_silence"
            });
            if socket
                .send(Message::Text(final_event.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
            final_sent = true;
            // Keep the socket open: returning here closes it immediately and
            // the client can observe `Ended` before the final text. The real
            // ASR service keeps the connection until the client closes it.
        }
    }
}

// ---------------------------------------------------------------------------
// Fake processor

#[derive(Default)]
struct ProcessorState {
    hits: AtomicUsize,
    prepared: AtomicBool,
    texts: Mutex<Vec<String>>,
    should_listen: AtomicBool,
    unknown_directive: AtomicBool,
}

async fn fake_processor(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ProcessorState>>,
) -> Response {
    ws.on_upgrade(move |socket| processor_socket(socket, state))
}

async fn processor_socket(mut socket: WebSocket, state: Arc<ProcessorState>) {
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text).unwrap_or_default();
        match value["type"].as_str() {
            Some("prepare") => {
                let offered = value
                    .pointer("/data/directiveFunctions/smart_speaker_set_sound_volume")
                    .is_some();
                state.prepared.store(offered, Ordering::Relaxed);
            }
            Some("process") => {
                state.hits.fetch_add(1, Ordering::Relaxed);
                if let Some(text) = value.pointer("/data/text").and_then(Value::as_str) {
                    state.texts.lock().unwrap().push(text.to_owned());
                }
                let first = json!({
                    "type": "partialResponse",
                    "data": {"directives": [], "text": "Готово.", "finished": false}
                });
                if socket
                    .send(Message::Text(first.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
                let mut directives = vec![json!({
                    "name": "smart_speaker_set_sound_volume",
                    "arguments": {"volume": 4}
                })];
                if state.unknown_directive.load(Ordering::Relaxed) {
                    directives.push(json!({
                        "name": "smart_speaker_unknown_thing",
                        "arguments": {}
                    }));
                }
                let final_response = json!({
                    "type": "partialResponse",
                    "data": {
                        "directives": directives,
                        "text": "Всё сделано.",
                        "finished": true,
                        "shouldListen": state.should_listen.load(Ordering::Relaxed)
                    }
                });
                let _ = socket
                    .send(Message::Text(final_response.to_string().into()))
                    .await;
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Fake TTS

#[derive(Default)]
struct TtsState {
    requests: Mutex<Vec<Value>>,
}

async fn fake_tts(State(state): State<Arc<TtsState>>, Json(body): Json<Value>) -> Response {
    state.requests.lock().unwrap().push(body);
    Response::builder()
        .status(200)
        .header("content-type", "audio/ogg")
        .body(Body::from("OggS-fake-tts-audio"))
        .expect("valid TTS response")
}

// ---------------------------------------------------------------------------
// Harness

struct Harness {
    asr: Arc<AsrState>,
    processor: Arc<ProcessorState>,
    tts: Arc<TtsState>,
    connections: Arc<ConnectionRegistry>,
    quasar_url: String,
    _shutdown: oneshot::Sender<()>,
}

async fn spawn(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("{address}")
}

fn test_config(asr: &str, processor: &str, tts: &str) -> Config {
    Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        api_port: 0,
        sqlite_path: ":memory:".to_owned(),
        allow_updates: false,
        updates_config_path: String::new(),
        processor_basic_url: format!("http://{processor}"),
        processor_timeout: Duration::from_secs(5),
        stt_gigaam_url: format!("ws://{asr}"),
        stt_connect_timeout: Duration::from_secs(2),
        stt_final_timeout: Duration::from_millis(300),
        tts_openai_base_url: format!("http://{tts}"),
        tts_openai_api_key: String::new(),
        tts_openai_model: "test-model".to_owned(),
        tts_openai_speed: 1.0,
        tts_openai_voice: "test-voice".to_owned(),
        tts_timeout: Duration::from_secs(5),
        audio_metadata_urls: Vec::new(),
        function_state_server_port: 0,
        glagol_jwt_key: "test-key".to_owned(),
    }
}

impl Harness {
    async fn start() -> Self {
        orbita_core::init_tracing();
        let asr = Arc::new(AsrState::default());
        let processor = Arc::new(ProcessorState::default());
        let tts = Arc::new(TtsState::default());

        let asr_address = spawn(
            Router::new()
                .route("/", get(fake_asr))
                .with_state(Arc::clone(&asr)),
        )
        .await;
        let processor_address = spawn(
            Router::new()
                .route("/process", get(fake_processor))
                .with_state(Arc::clone(&processor)),
        )
        .await;
        let tts_address = spawn(
            Router::new()
                .route("/audio/speech", post(fake_tts))
                .with_state(Arc::clone(&tts)),
        )
        .await;

        let config = test_config(&asr_address, &processor_address, &tts_address);
        let connections = Arc::new(ConnectionRegistry::new());
        let quasar_address = spawn(uniproxy::router(config, Arc::clone(&connections))).await;
        let (shutdown, _) = oneshot::channel();
        Self {
            asr,
            processor,
            tts,
            connections,
            quasar_url: format!("ws://{quasar_address}/uniproxy.alice.yandex.net/uni.ws"),
            _shutdown: shutdown,
        }
    }

    async fn connect(&self) -> ClientSocket {
        let (socket, _) = tokio_tungstenite::connect_async(&self.quasar_url)
            .await
            .expect("connect to quasar");
        socket
    }
}

// ---------------------------------------------------------------------------
// AAPI helpers

enum Received {
    Alice(Box<TAliceResponseProto>),
    Asr(TAsrResult),
    Tts {
        stream_id: Option<i64>,
        format: String,
    },
    Close(TStreamControl),
    Push(TPush),
    Sync(TSynchronizeStateResponse),
    LogAck,
    Audio {
        stream_id: i64,
        bytes: Vec<u8>,
    },
    Other,
}

async fn next_received(socket: &mut ClientSocket, timeout: Duration) -> Option<Received> {
    let message = tokio::time::timeout(timeout, socket.next()).await.ok()??;
    let message = message.ok()?;
    let WsMessage::Binary(bytes) = message else {
        return Some(Received::Other);
    };
    if let Some(payload) = bytes.strip_prefix(b"AAPI") {
        let message = TServerMessage::decode(payload).ok()?;
        return match message.message? {
            ServerMessage::Event(event) => {
                let stream_id = event.header.as_ref().and_then(|header| header.stream_id);
                match event.event? {
                    ServerEventKind::AliceResponse(response) => {
                        Some(Received::Alice(Box::new(response)))
                    }
                    ServerEventKind::AsrResult(result) => Some(Received::Asr(result)),
                    ServerEventKind::TtsSpeak(speak) => Some(Received::Tts {
                        stream_id,
                        format: speak.format,
                    }),
                    ServerEventKind::SynchronizeStateResponse(response) => {
                        Some(Received::Sync(response))
                    }
                    ServerEventKind::Push(push) => Some(Received::Push(push)),
                    ServerEventKind::LogAck(_) => Some(Received::LogAck),
                    _ => Some(Received::Other),
                }
            }
            ServerMessage::StreamControl(control) => Some(Received::Close(control)),
        };
    }
    let frame = audio::parse_audio_frame(&bytes).ok()?;
    Some(Received::Audio {
        stream_id: frame.stream_id,
        bytes: frame.payload.to_vec(),
    })
}

async fn send_aapi(socket: &mut ClientSocket, message: TClientMessage) {
    let mut frame = b"AAPI".to_vec();
    frame.extend_from_slice(&message.encode_to_vec());
    socket
        .send(WsMessage::Binary(frame.into()))
        .await
        .expect("send AAPI frame");
}

fn voice_input(stream_id: i64, request_id: &str) -> TClientMessage {
    TClientMessage {
        message: Some(ClientMessage::Event(ClientEventMessage {
            header: Some(orbita_proto::n_alice::n_alice_api::TEventHeader {
                message_id: "voice-message".to_owned(),
                ref_message_id: String::new(),
                stream_id: Some(stream_id),
                ..Default::default()
            }),
            event: Some(ClientEventKind::VoiceInput(TAliceRequestProto {
                header: Some(RequestHeader {
                    request_id: Some(request_id.to_owned()),
                    sequence_number: Some(0),
                    dialog_id: Some("dialog-1".to_owned()),
                    ..Default::default()
                }),
                request: Some(TRequest {
                    event: Some(orbita_proto::n_alice::TEvent {
                        r#type: Some(EEventType::VoiceInput as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        })),
    }
}

fn text_input(text: &str, request_id: &str) -> TClientMessage {
    TClientMessage {
        message: Some(ClientMessage::Event(ClientEventMessage {
            header: Some(orbita_proto::n_alice::n_alice_api::TEventHeader {
                message_id: "text-message".to_owned(),
                ref_message_id: String::new(),
                ..Default::default()
            }),
            event: Some(ClientEventKind::TextInput(TAliceRequestProto {
                header: Some(RequestHeader {
                    request_id: Some(request_id.to_owned()),
                    sequence_number: Some(1),
                    dialog_id: Some("dialog-1".to_owned()),
                    ..Default::default()
                }),
                request: Some(TRequest {
                    event: Some(orbita_proto::n_alice::TEvent {
                        r#type: Some(EEventType::TextInput as i32),
                        text: Some(text.to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        })),
    }
}

fn cancel_stream(stream_id: i64) -> TClientMessage {
    TClientMessage {
        message: Some(ClientMessage::StreamControl(TStreamControl {
            stream_id,
            message_id: "cancel".to_owned(),
            action: Some(StreamAction::Close(TActionClose {
                reason: EReason::Cancel as i32,
            })),
        })),
    }
}

fn finish_stream(stream_id: i64) -> TClientMessage {
    TClientMessage {
        message: Some(ClientMessage::StreamControl(TStreamControl {
            stream_id,
            message_id: "finish".to_owned(),
            action: Some(StreamAction::Close(TActionClose {
                reason: EReason::StopRecording as i32,
            })),
        })),
    }
}

fn ogg_page(sequence_number: u32, segment: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"OggS");
    bytes.push(0);
    bytes.push(0);
    bytes.extend_from_slice(&0_u64.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&sequence_number.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.push(1);
    bytes.push(segment.len() as u8);
    bytes.extend_from_slice(segment);
    bytes
}

fn audio_frame(stream_id: i64) -> Vec<u8> {
    let encoder = Encoder::new(SampleRate::Hz16000, Channels::Mono, Application::Voip).unwrap();
    let pcm: Vec<i16> = (0..960)
        .map(|index| ((index as f32 * 0.1).sin() * 3000.0) as i16)
        .collect();
    let mut packet = vec![0_u8; 4096];
    let length = encoder.encode(&pcm, &mut packet).unwrap();
    packet.truncate(length);

    let mut frame = (stream_id as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&ogg_page(2, &packet));
    frame
}

async fn send_audio(socket: &mut ClientSocket, stream_id: i64) {
    socket
        .send(WsMessage::Binary(audio_frame(stream_id).into()))
        .await
        .expect("send audio");
}

fn directive_names(response: &TAliceResponseProto) -> Vec<String> {
    response
        .response
        .as_ref()
        .map(|response| {
            response
                .directives
                .iter()
                .map(|directive| directive.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn recorded_client_frames(name: &str) -> Vec<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/quasar-parity")
        .join(name);
    let raw = std::fs::read_to_string(path).expect("read the parity fixture");
    raw.lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            if value["type"].as_str()? != "frame"
                || value["dir"].as_str()? != "c"
                || value["kind"].as_str()? != "binary"
            {
                return None;
            }
            STANDARD.decode(value["data"].as_str()?).ok()
        })
        .collect()
}

#[tokio::test]
async fn replays_the_recorded_voice_fixture() {
    let harness = Harness::start().await;
    let mut socket = harness.connect().await;

    let frames = recorded_client_frames("voice-light.jsonl");
    assert!(frames.len() >= 3, "recorded voice vector is complete");
    for frame in frames {
        socket
            .send(WsMessage::Binary(frame.into()))
            .await
            .expect("replay client frame");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alice = None;
    let mut closes = Vec::new();
    while Instant::now() < deadline {
        match next_received(&mut socket, Duration::from_millis(500)).await {
            Some(Received::Alice(response)) => alice = Some(*response),
            Some(Received::Close(control)) => {
                closes.push(control.stream_id);
                // The finished response follows the single close.
                if let Some(Received::Alice(response)) =
                    next_received(&mut socket, Duration::from_millis(500)).await
                {
                    alice = Some(*response);
                }
                break;
            }
            _ => {}
        }
    }
    let alice = alice.expect("AliceResponse for the recorded voice vector");
    // One response per turn; it carries the first part.
    assert_eq!(
        alice
            .voice_response
            .as_ref()
            .and_then(|voice| voice.output_speech.as_ref())
            .and_then(|speech| speech.text.as_deref()),
        Some("Готово.")
    );
    assert_eq!(closes, [1025]);
    assert_eq!(
        harness.processor.texts.lock().unwrap().as_slice(),
        ["Алиса, привет"]
    );
}

// ---------------------------------------------------------------------------
// Tests

#[tokio::test]
async fn voice_turn_end_to_end() {
    let harness = Harness::start().await;
    harness
        .processor
        .unknown_directive
        .store(true, Ordering::Relaxed);
    let mut socket = harness.connect().await;

    send_aapi(&mut socket, voice_input(42, "request-1")).await;
    send_audio(&mut socket, 42).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut partial = None;
    let mut final_asr = None;
    let mut alice = None;
    let mut tts_streams = Vec::new();
    let mut audio = Vec::new();
    let mut closes = Vec::new();
    let mut pushes = Vec::new();

    while Instant::now() < deadline {
        let Some(message) = next_received(&mut socket, Duration::from_millis(500)).await else {
            continue;
        };
        match message {
            Received::Asr(result) if result.end_of_utt == Some(false) => partial = Some(result),
            Received::Asr(result) => final_asr = Some(result),
            Received::Alice(response) => alice = Some(*response),
            Received::Tts { stream_id, format } => {
                assert_eq!(format, "audio/opus");
                tts_streams.push(stream_id);
            }
            Received::Audio { stream_id, bytes } => audio.push((stream_id, bytes)),
            Received::Close(control) => {
                closes.push(control.stream_id);
                // The finished answer's directives follow the single close.
                if let Some(Received::Push(push)) =
                    next_received(&mut socket, Duration::from_millis(500)).await
                {
                    pushes.push(push);
                }
                break;
            }
            Received::Push(push) => pushes.push(push),
            _ => {}
        }
    }

    let partial = partial.expect("partial AsrResult");
    assert_eq!(
        partial.recognition[0].normalized.as_deref(),
        Some("Алиса, при")
    );
    let final_asr = final_asr.expect("final AsrResult");
    assert_eq!(
        final_asr.recognition[0].normalized.as_deref(),
        Some("Алиса, привет")
    );

    let alice = alice.expect("AliceResponse");
    // One response per turn: it carries the first part; the finished text is
    // not sent as a second response (that kept the station listening).
    assert_eq!(
        alice
            .voice_response
            .as_ref()
            .and_then(|voice| voice.output_speech.as_ref())
            .and_then(|speech| speech.text.as_deref()),
        Some("Готово.")
    );
    let names = directive_names(&alice);
    assert_eq!(names, ["tts_play_placeholder"]);
    // Directives reported with the finished response are pushed rather than
    // silently dropped (one AliceResponse per turn still holds).
    assert_eq!(pushes.len(), 1, "finished answer directives are pushed");
    let pushed: Vec<&str> = pushes[0]
        .directives
        .iter()
        .map(|directive| directive.name.as_str())
        .collect();
    assert_eq!(pushed, ["sound_set_level"]);

    // The adapter sent two parts: "Готово." and "Всё сделано." — one stream.
    assert_eq!(tts_streams, [Some(1025)]);
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].0, 1025);
    assert_eq!(audio[1].0, 1025);
    assert_eq!(audio[0].1, b"OggS-fake-tts-audio");
    assert_eq!(audio[1].1, b"OggS-fake-tts-audio");
    // The whole answer is one stream, closed once.
    assert_eq!(closes, [1025]);

    assert!(harness.processor.prepared.load(Ordering::Relaxed));
    assert_eq!(
        harness.processor.texts.lock().unwrap().as_slice(),
        ["Алиса, привет"]
    );
    assert!(
        harness
            .asr
            .config
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|config| config.contains("\"sample_rate\":16000"))
    );
    assert!(harness.asr.audio_bytes.load(Ordering::Relaxed) > 0);
    let inputs: Vec<Value> = harness
        .tts
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request["input"].clone())
        .collect();
    assert_eq!(inputs, [json!("Готово."), json!("Всё сделано.")]);
}

#[tokio::test]
async fn text_volume_command_is_a_directive() {
    let harness = Harness::start().await;
    let mut socket = harness.connect().await;

    send_aapi(&mut socket, text_input("громче", "text-request")).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alice = None;
    let mut tts_seen = false;
    while Instant::now() < deadline {
        let Some(message) = next_received(&mut socket, Duration::from_millis(500)).await else {
            continue;
        };
        match message {
            Received::Alice(response) => {
                alice = Some(*response);
                break;
            }
            Received::Tts { .. } => tts_seen = true,
            _ => {}
        }
    }

    let alice = alice.expect("AliceResponse for a text command");
    assert_eq!(
        alice
            .voice_response
            .as_ref()
            .and_then(|voice| voice.output_speech.as_ref())
            .and_then(|speech| speech.text.as_deref()),
        None
    );
    assert_eq!(directive_names(&alice), ["sound_louder"]);
    assert!(!tts_seen, "text commands are directives, not speech");
    assert_eq!(harness.processor.hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_streamed_answer_does_not_keep_the_dialog_open() {
    let harness = Harness::start().await;
    harness
        .processor
        .should_listen
        .store(true, Ordering::Relaxed);
    let mut socket = harness.connect().await;

    send_aapi(&mut socket, voice_input(42, "listen-request")).await;
    send_audio(&mut socket, 42).await;

    // One response per turn: the early one closes the dialog even when the
    // processor would keep listening. A second response left the station's
    // LED in listening mode.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alice = None;
    let mut responses = 0;
    while Instant::now() < deadline {
        match next_received(&mut socket, Duration::from_millis(500)).await {
            Some(Received::Alice(response)) => {
                responses += 1;
                alice = Some(*response);
            }
            Some(Received::Close(_)) => break,
            Some(Received::Other) | None => {}
            Some(_) => {}
        }
    }
    assert_eq!(responses, 1, "one AliceResponse per turn");
    assert!(
        !alice
            .as_ref()
            .and_then(|alice| alice.voice_response.as_ref())
            .is_some_and(|voice| voice.should_listen),
        "the station must not stay in listening mode"
    );
}

#[tokio::test]
async fn synchronize_state_and_log_ack_roundtrip() {
    let harness = Harness::start().await;
    let mut socket = harness.connect().await;

    let synchronize = TClientMessage {
        message: Some(ClientMessage::Event(ClientEventMessage {
            header: Some(orbita_proto::n_alice::n_alice_api::TEventHeader {
                message_id: "sync-message".to_owned(),
                ..Default::default()
            }),
            event: Some(ClientEventKind::SynchronizeStateRequest(
                orbita_proto::n_alice::n_alice_api::TSynchronizeStateRequest::default(),
            )),
        })),
    };
    send_aapi(&mut socket, synchronize).await;

    let log_spotter = TClientMessage {
        message: Some(ClientMessage::Event(ClientEventMessage {
            header: Some(orbita_proto::n_alice::n_alice_api::TEventHeader {
                message_id: "log-message".to_owned(),
                ..Default::default()
            }),
            event: Some(ClientEventKind::LogSpotter(
                orbita_proto::n_alice::n_alice_api::TLogSpotter::default(),
            )),
        })),
    };
    send_aapi(&mut socket, log_spotter).await;

    let mut session_id = None;
    let mut log_ack = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (session_id.is_none() || !log_ack) {
        match next_received(&mut socket, Duration::from_millis(300)).await {
            Some(Received::Sync(response)) => session_id = Some(response.session_id),
            Some(Received::LogAck) => log_ack = true,
            _ => {}
        }
    }
    assert!(
        session_id.is_some_and(|session_id| !session_id.is_empty()),
        "SynchronizeStateResponse must carry a session id"
    );
    assert!(log_ack, "LogSpotter must be acknowledged");
}

#[tokio::test]
async fn cancel_stops_the_turn_and_the_connection_recovers() {
    let harness = Harness::start().await;
    harness.asr.mode.store(ASR_PARTIAL_ONLY, Ordering::Relaxed);
    let mut socket = harness.connect().await;

    send_aapi(&mut socket, voice_input(42, "request-cancel")).await;
    send_audio(&mut socket, 42).await;

    // Wait for the partial transcript before cancelling, so the STT session
    // is definitely established.
    let mut partial_seen = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !partial_seen && Instant::now() < deadline {
        if let Some(Received::Asr(result)) =
            next_received(&mut socket, Duration::from_millis(300)).await
        {
            partial_seen = result.end_of_utt == Some(false);
        }
    }
    assert!(partial_seen, "partial transcript before cancel");

    send_aapi(&mut socket, cancel_stream(42)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(harness.processor.hits.load(Ordering::Relaxed), 0);
    assert!(harness.tts.requests.lock().unwrap().is_empty());

    // A cancelled stream must not poison the next activation.
    harness.asr.mode.store(ASR_FINAL, Ordering::Relaxed);
    send_aapi(&mut socket, voice_input(43, "request-next")).await;
    send_audio(&mut socket, 43).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alice = None;
    while Instant::now() < deadline {
        match next_received(&mut socket, Duration::from_millis(500)).await {
            Some(Received::Alice(response)) => alice = Some(*response),
            Some(Received::Close(_)) => break,
            _ => {}
        }
    }
    assert!(alice.is_some(), "the next voice input still answers");
    assert_eq!(harness.processor.hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn registry_push_reaches_the_live_connection() {
    let harness = Harness::start().await;
    let mut socket = harness.connect().await;

    for _ in 0..50 {
        if harness.connections.is_connected("unknown") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        harness.connections.is_connected("unknown"),
        "the uniproxy connection must register itself"
    );
    let supported = harness
        .connections
        .supported_directives("unknown")
        .expect("supported directives");
    assert_eq!(supported.as_object().map(|map| map.len()), Some(15));
    for absent in [
        "smart_speaker_player_play",
        "smart_speaker_player_next_track",
        "smart_speaker_player_previous_track",
    ] {
        assert!(
            supported.get(absent).is_none(),
            "{absent} must not be advertised"
        );
    }

    harness.connections.push_tts("unknown", "привет").await;
    let mut pushes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && pushes.is_empty() {
        if let Some(Received::Push(push)) =
            next_received(&mut socket, Duration::from_millis(300)).await
        {
            pushes.push(push);
        }
    }
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].directives[0].name, "@@mm_semantic_frame");
    assert_eq!(pushes[0].directives[0].r#type, "server_action");

    harness
        .connections
        .push_directives(
            "unknown",
            &[json!({
                "name": "smart_speaker_set_sound_volume",
                "arguments": {"volume": 3}
            })],
        )
        .await;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut volume_push = None;
    while Instant::now() < deadline && volume_push.is_none() {
        if let Some(Received::Push(push)) =
            next_received(&mut socket, Duration::from_millis(300)).await
        {
            volume_push = Some(push);
        }
    }
    let volume_push = volume_push.expect("pushed volume directive");
    assert_eq!(volume_push.directives[0].name, "sound_set_level");

    let _ = socket.send(WsMessage::Close(None)).await;
    for _ in 0..50 {
        if !harness.connections.is_connected("unknown") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !harness.connections.is_connected("unknown"),
        "the registry entry must be removed on disconnect"
    );
}

#[tokio::test]
async fn stream_close_without_final_uses_the_last_partial() {
    let harness = Harness::start().await;
    harness.asr.mode.store(ASR_PARTIAL_ONLY, Ordering::Relaxed);
    let mut socket = harness.connect().await;

    send_aapi(&mut socket, voice_input(7, "request-finish")).await;
    send_audio(&mut socket, 7).await;

    let mut partial_seen = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !partial_seen && Instant::now() < deadline {
        if let Some(Received::Asr(result)) =
            next_received(&mut socket, Duration::from_millis(300)).await
        {
            partial_seen = result.end_of_utt == Some(false);
        }
    }
    assert!(partial_seen);

    send_aapi(&mut socket, finish_stream(7)).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut alice = None;
    while Instant::now() < deadline {
        match next_received(&mut socket, Duration::from_millis(500)).await {
            Some(Received::Alice(response)) => alice = Some(*response),
            Some(Received::Close(_)) => break,
            _ => {}
        }
    }
    assert!(alice.is_some(), "finish falls back to the last transcript");
    assert_eq!(
        harness.processor.texts.lock().unwrap().as_slice(),
        ["Алиса, при"]
    );
}
