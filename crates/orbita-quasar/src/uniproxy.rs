//! AAPI/UniProxy WebSocket: text and voice turns.
//!
//! A station connection is split into a reader and a writer. The reader
//! handles binary AAPI frames (`AAPI || TClientMessage`), binary audio frames
//! (`stream_id:u32be || Ogg page`) and stream control; the writer serialises
//! server messages from every task through one channel.
//!
//! Voice turn:
//!   `VoiceInput` opens a GigaAM session, audio frames are Opus-decoded to
//!   PCM16 16 kHz and forwarded; partial/final transcripts become `AsrResult`
//!   messages. The final text goes through `/process`; streamed parts are
//!   synthesized and sent as they arrive, with the first part opening the
//!   `AliceResponse` so playback starts before the answer is complete.
//!
//! Text turns and `SynchronizeState`/`LogSpotter`/`RequestStat` keep the
//! behaviour of the earlier minimal implementation.

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::Response,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use orbita_proto::n_alice::{
    EEventType, TAliceRequestProto,
    n_alice_api::{
        EAsrResponseCode, TAliceResponseProto, TAsrRecognition, TAsrResult, TClientMessage,
        TDirective, TEventHeader, TLogAck, TRequestStatAck, TServerMessage, TStreamControl,
        TSynchronizeStateResponse, TTtsSpeak,
        t_alice_response_proto::{
            THeader as ResponseHeader, TResponse, TVoiceResponse, t_response::TCard,
            t_voice_response::TOutputSpeech,
        },
        t_asr_recognition::TWord,
        t_client_message::{Message as ClientMessage, t_event::Event as ClientEvent},
        t_directive::PayloadType,
        t_server_message::{
            Message as ServerMessage, TEvent as ServerEvent, t_event::Event as ServerEventKind,
        },
        t_stream_control::{Action as StreamAction, TActionClose, t_action_close::EReason},
    },
    t_event::PayloadType as AlicePayload,
};
use prost::Message as ProstMessage;
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};
use uuid::Uuid;

use crate::{
    Config,
    audio::{self, OpusDecoder},
    connections::{ConnectionRegistry, DeviceConnection},
    directives::{self, DirectiveCall, DirectiveContext},
    processor::{self, TurnAnswer},
    stt,
};

pub struct UniproxyState {
    pub config: Arc<Config>,
    pub connections: Arc<ConnectionRegistry>,
}

pub fn router(config: Config, connections: Arc<ConnectionRegistry>) -> Router {
    Router::new()
        .route("/uniproxy.alice.yandex.net/uni.ws", get(ws_handler))
        .with_state(Arc::new(UniproxyState {
            config: Arc::new(config),
            connections,
        }))
}

async fn ws_handler(
    upgrade: WebSocketUpgrade,
    State(state): State<Arc<UniproxyState>>,
    headers: HeaderMap,
) -> Response {
    let device_id = header(&headers, "x-uprx-device-id");
    let platform = header(&headers, "x-uprx-device-model");
    upgrade.on_upgrade(move |socket| handle_socket(socket, state, device_id, platform))
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_owned()
}

/// Cloneable handle for sending messages through the connection writer.
#[derive(Clone)]
struct Outgoing {
    tx: mpsc::UnboundedSender<Message>,
}

impl Outgoing {
    fn send(&self, message: Message) {
        // The only error is a closed connection; the reader will notice it
        // and stop, so there is nothing useful to do here.
        let _ = self.tx.send(message);
    }

    fn send_aapi(&self, message: &TServerMessage) {
        let mut frame = audio::AAPI_MAGIC.to_vec();
        frame.extend_from_slice(&message.encode_to_vec());
        self.send(Message::Binary(frame.into()));
    }

    fn send_event(&self, event: ServerEventKind, reference_message_id: &str) {
        let message = TServerMessage {
            message: Some(ServerMessage::Event(ServerEvent {
                header: Some(TEventHeader {
                    message_id: Uuid::new_v4().to_string(),
                    ref_message_id: reference_message_id.to_owned(),
                    ..Default::default()
                }),
                event: Some(event),
            })),
            ..Default::default()
        };
        self.send_aapi(&message);
    }
}

/// The management API sees this proxy through [`ConnectionRegistry`].
struct UniproxyDeviceConnection {
    out: Outgoing,
}

#[async_trait]
impl DeviceConnection for UniproxyDeviceConnection {
    async fn push_tts(&self, text: &str) -> Result<(), String> {
        // Same as TS `pushTts`: a Push with a TTS semantic frame. The station
        // answers with `@@mm_semantic_frame`; `handle_server_action` then
        // synthesizes and sends TtsSpeak.
        send_push(
            &self.out,
            &[directives::mm_semantic_frame(
                false,
                directives::tts_semantic_frame(text),
            )],
            "",
        );
        Ok(())
    }

    async fn push_raw(&self, directive: &Value) -> Result<(), String> {
        let directive = directive_from_json(directive)
            .ok_or_else(|| "invalid raw AAPI directive".to_owned())?;
        send_push(&self.out, &[directive], "");
        Ok(())
    }

    async fn push_directives(&self, directives: &[Value]) -> Result<(), String> {
        let mut converted = Vec::new();
        for value in directives {
            let Ok(call) = serde_json::from_value::<DirectiveCall>(value.clone()) else {
                tracing::warn!(%value, "invalid pushed directive");
                continue;
            };
            if let Some(directive) = directives::convert(&call, &DirectiveContext::default()) {
                converted.push(directive);
            }
        }
        send_push(&self.out, &converted, "");
        Ok(())
    }

    fn supported_directives(&self) -> Value {
        directives::prepare_functions()
    }
}

fn send_push(out: &Outgoing, directives: &[TDirective], reference_message_id: &str) {
    let push = orbita_proto::n_alice::n_alice_api::TPush {
        push_ids: vec![Uuid::new_v4().to_string()],
        directives: directives.to_vec(),
        analytics_meta_info: None,
        deduplication_push_id: Some(Uuid::new_v4().to_string()),
    };
    let message = TServerMessage {
        message: Some(ServerMessage::Event(ServerEvent {
            header: Some(TEventHeader {
                message_id: Uuid::new_v4().to_string(),
                ref_message_id: reference_message_id.to_owned(),
                ..Default::default()
            }),
            event: Some(ServerEventKind::Push(push)),
        })),
        ..Default::default()
    };
    out.send_aapi(&message);
}

fn directive_from_json(value: &Value) -> Option<TDirective> {
    let field = |names: &[&str]| names.iter().find_map(|name| value.get(*name));
    let name = field(&["Name", "name"])?.as_str()?.to_owned();
    let directive_type = field(&["Type", "type"])
        .and_then(Value::as_str)
        .unwrap_or("client_action")
        .to_owned();
    let is_led_silent = field(&["IsLedSilent", "is_led_silent"])
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_payload = field(&["PayloadRaw", "payload_raw"]).and_then(|raw| {
        raw.as_array().map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_u64().map(|byte| byte as u8))
                .collect::<Vec<u8>>()
        })
    });
    let payload_type = if let Some(payload) = field(&["Payload", "payload"]) {
        Some(PayloadType::Payload(json_to_struct(payload)))
    } else {
        raw_payload.map(PayloadType::PayloadRaw)
    };
    Some(TDirective {
        r#type: directive_type,
        name,
        is_led_silent,
        payload_type,
        ..Default::default()
    })
}

fn json_to_struct(value: &Value) -> prost_types::Struct {
    let Value::Object(fields) = value else {
        return prost_types::Struct::default();
    };
    prost_types::Struct {
        fields: fields
            .iter()
            .map(|(name, value)| (name.clone(), json_to_value(value)))
            .collect(),
    }
}

fn json_to_value(value: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match value {
        Value::Null => Kind::NullValue(0),
        Value::Bool(boolean) => Kind::BoolValue(*boolean),
        Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
        Value::String(text) => Kind::StringValue(text.clone()),
        Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items.iter().map(json_to_value).collect(),
        }),
        Value::Object(_) => Kind::StructValue(json_to_struct(value)),
    };
    prost_types::Value { kind: Some(kind) }
}

struct AnswerRefs {
    request_id: String,
    dialog_id: String,
    sequence_number: u32,
    reference_message_id: String,
}

struct VoiceEvent {
    generation: u64,
    result: Result<stt::SttEvent, String>,
}

struct VoiceState {
    generation: u64,
    stream_id: i64,
    decoder: OpusDecoder,
    audio_tx: Option<mpsc::UnboundedSender<Vec<i16>>>,
    last_text: String,
    turn_started: bool,
    refs: AnswerRefs,
    stt_task: JoinHandle<()>,
}

struct Connection {
    config: Arc<Config>,
    device_id: String,
    platform: String,
    session_id: String,
    out: Outgoing,
    next_output_stream_id: Arc<AtomicI64>,
    dialog_id: Option<String>,
    voice: Option<VoiceState>,
    generation: u64,
    voice_tx: mpsc::UnboundedSender<VoiceEvent>,
    turn: Option<JoinHandle<()>>,
}

impl Connection {
    fn new(
        config: Arc<Config>,
        device_id: String,
        platform: String,
        out: Outgoing,
        next_output_stream_id: Arc<AtomicI64>,
        voice_tx: mpsc::UnboundedSender<VoiceEvent>,
    ) -> Self {
        Self {
            config,
            device_id,
            platform,
            session_id: Uuid::new_v4().to_string(),
            out,
            next_output_stream_id,
            dialog_id: None,
            voice: None,
            generation: 0,
            voice_tx,
            turn: None,
        }
    }

    fn handle_binary(&mut self, bytes: &[u8]) {
        if bytes.starts_with(audio::AAPI_MAGIC) {
            self.handle_aapi(&bytes[audio::AAPI_MAGIC.len()..]);
        } else {
            self.handle_audio(bytes);
        }
    }

    fn handle_aapi(&mut self, payload: &[u8]) {
        let client = match TClientMessage::decode(payload) {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "uniproxy protobuf decode failed");
                return;
            }
        };
        match client.message {
            Some(ClientMessage::Event(event)) => self.handle_event(event),
            Some(ClientMessage::StreamControl(control)) => self.handle_stream_control(control),
            None => {}
        }
    }

    fn handle_event(
        &mut self,
        event: orbita_proto::n_alice::n_alice_api::t_client_message::TEvent,
    ) {
        let reference_message_id = event
            .header
            .as_ref()
            .map(|header| header.message_id.clone())
            .unwrap_or_default();
        match event.event {
            Some(ClientEvent::TextInput(input)) => {
                self.handle_text_input(input, reference_message_id);
            }
            Some(ClientEvent::VoiceInput(input)) => {
                self.handle_voice_input(input, event.header.as_ref(), reference_message_id);
            }
            Some(ClientEvent::SynchronizeStateRequest(_)) => {
                self.out.send_event(
                    ServerEventKind::SynchronizeStateResponse(TSynchronizeStateResponse {
                        session_id: self.session_id.clone(),
                        connection_data: None,
                    }),
                    &reference_message_id,
                );
            }
            Some(ClientEvent::LogSpotter(_)) => {
                self.out
                    .send_event(ServerEventKind::LogAck(TLogAck {}), &reference_message_id);
            }
            Some(ClientEvent::RequestStat(_)) => {
                self.out.send_event(
                    ServerEventKind::RequestStatAck(TRequestStatAck {}),
                    &reference_message_id,
                );
            }
            Some(other) => {
                tracing::debug!(event = ?other, "ignoring unsupported uniproxy event");
            }
            None => {}
        }
    }

    fn handle_text_input(&mut self, input: TAliceRequestProto, reference_message_id: String) {
        let Some(request) = input.request.as_ref() else {
            return;
        };
        let Some(event) = request.event.as_ref() else {
            return;
        };

        if event.r#type == Some(EEventType::ServerAction as i32) {
            self.handle_server_action(event, &reference_message_id);
            return;
        }
        if event.r#type != Some(EEventType::TextInput as i32) {
            tracing::debug!(event_type = ?event.r#type, "ignoring unknown TextInput event");
            return;
        }
        let text = event.text.clone().unwrap_or_default();
        if text.trim().is_empty() {
            return;
        }

        let header = input.header.as_ref();
        let refs = AnswerRefs {
            request_id: header
                .and_then(|header| header.request_id.clone())
                .unwrap_or_default(),
            dialog_id: header
                .and_then(|header| header.dialog_id.clone())
                .unwrap_or_default(),
            sequence_number: header
                .and_then(|header| header.sequence_number)
                .unwrap_or(0),
            reference_message_id,
        };
        // Match TS `InputHandler.processTextInput`: typed text is a fixed
        // command map, never free-form processor input.
        let directive = directives::text_command(&text);
        let directives = directive.into_iter().collect::<Vec<_>>();
        send_alice_response(&self.out, "", &directives, false, &refs);
    }

    fn handle_server_action(
        &mut self,
        event: &orbita_proto::n_alice::TEvent,
        reference_message_id: &str,
    ) {
        if event.name.as_deref() != Some("@@mm_semantic_frame") {
            tracing::debug!(name = ?event.name, "ignoring unsupported server action");
            return;
        }
        let Some(payload) = event.payload_type.as_ref() else {
            tracing::debug!("semantic frame without a payload");
            return;
        };
        match payload {
            AlicePayload::Payload(payload) => {
                let value = proto_struct_to_json(payload);
                let typed = &value["typed_semantic_frame"];
                if let Some(text) = typed
                    .pointer("/tts_semantic_frame/text")
                    .and_then(Value::as_str)
                {
                    self.push_tts(text.to_owned());
                } else if typed
                    .get("continue_session_stage1_semantic_frame")
                    .is_some()
                {
                    self.push_continue_stage2(reference_message_id);
                } else if typed
                    .get("continue_session_stage2_semantic_frame")
                    .is_some()
                {
                    tracing::debug!("continue stage 2 without an open processor session");
                } else {
                    tracing::info!(?value, "unknown semantic frame");
                }
            }
            AlicePayload::PayloadRaw(raw) => {
                // The station recognised some phrases itself («потише»,
                // «стоп») and sends its own frame. Not decoded yet: log the
                // bytes so the frames can be matched to phrases.
                tracing::info!(
                    bytes = raw.len(),
                    hex = %hex(raw),
                    text = %printable(raw),
                    "raw semantic frame is not ported; ignoring"
                );
            }
        }
    }

    fn handle_voice_input(
        &mut self,
        input: TAliceRequestProto,
        event_header: Option<&TEventHeader>,
        reference_message_id: String,
    ) {
        let Some(stream_id) = event_header.and_then(|header| header.stream_id) else {
            tracing::warn!("VoiceInput without a stream id");
            return;
        };

        // A new activation interrupts anything still running (barge-in).
        self.cancel_voice();
        self.abort_turn();

        let header = input.header.as_ref();
        let refs = AnswerRefs {
            request_id: header
                .and_then(|header| header.request_id.clone())
                .unwrap_or_default(),
            dialog_id: header
                .and_then(|header| header.dialog_id.clone())
                .filter(|dialog_id| !dialog_id.is_empty())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            sequence_number: header
                .and_then(|header| header.sequence_number)
                .unwrap_or(0),
            reference_message_id,
        };
        self.dialog_id = Some(refs.dialog_id.clone());
        self.generation += 1;

        let decoder = match OpusDecoder::new() {
            Ok(decoder) => decoder,
            Err(error) => {
                tracing::error!(%error, "cannot decode station audio");
                self.server_cancel(&refs);
                return;
            }
        };

        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let generation = self.generation;
        let events_tx = self.voice_tx.clone();
        let stt_config = stt::SttConfig {
            url: self.config.stt_gigaam_url.clone(),
            connect_timeout: self.config.stt_connect_timeout,
            final_timeout: self.config.stt_final_timeout,
        };
        let stt_task = tokio::spawn(async move {
            let (raw_tx, mut raw_rx) = mpsc::unbounded_channel();
            let runner = stt::run_stt(stt_config, audio_rx, raw_tx);
            tokio::pin!(runner);
            loop {
                tokio::select! {
                    _ = &mut runner => break,
                    event = raw_rx.recv() => match event {
                        Some(result) => {
                            if events_tx
                                .send(VoiceEvent { generation, result })
                                .is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    },
                }
            }
            // `run_stt` can emit the final transcript and finish in the same
            // poll; drain what is left in the channel before exiting.
            while let Ok(result) = raw_rx.try_recv() {
                if events_tx.send(VoiceEvent { generation, result }).is_err() {
                    break;
                }
            }
        });

        self.voice = Some(VoiceState {
            generation,
            stream_id,
            decoder,
            audio_tx: Some(audio_tx),
            last_text: String::new(),
            turn_started: false,
            refs,
            stt_task,
        });
        tracing::debug!(stream_id, "voice input opened");
    }

    fn handle_audio(&mut self, bytes: &[u8]) {
        let frame = match audio::parse_audio_frame(bytes) {
            Ok(frame) => frame,
            Err(error) => {
                tracing::warn!(%error, "invalid audio frame");
                return;
            }
        };
        let Some(voice) = self.voice.as_mut() else {
            tracing::trace!(stream_id = frame.stream_id, "audio without a voice input");
            return;
        };
        if voice.stream_id != frame.stream_id {
            tracing::trace!(
                expected = voice.stream_id,
                got = frame.stream_id,
                "audio for another stream"
            );
            return;
        }
        let Some(audio_tx) = voice.audio_tx.as_ref() else {
            return;
        };
        match voice.decoder.decode_ogg(frame.payload) {
            Ok(pcm) if !pcm.is_empty() => {
                let _ = audio_tx.send(pcm);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "Opus decode failed"),
        }
    }

    fn handle_stream_control(&mut self, control: TStreamControl) {
        let Some(voice) = self.voice.as_ref() else {
            return;
        };
        if voice.stream_id != control.stream_id {
            return;
        }
        let Some(StreamAction::Close(close)) = control.action else {
            return;
        };
        if close.reason == EReason::Cancel as i32 {
            self.cancel_voice();
            self.abort_turn();
            self.dialog_id = None;
        } else {
            self.finish_voice();
        }
    }

    fn handle_voice_event(&mut self, event: VoiceEvent) {
        let Some(voice) = self.voice.as_ref() else {
            return;
        };
        if voice.generation != event.generation {
            return;
        }

        match event.result {
            Ok(stt::SttEvent::Partial(text)) => {
                self.update_last_text(&text);
                self.send_asr_result(&text, false);
            }
            Ok(stt::SttEvent::Final(text)) => {
                self.update_last_text(&text);
                self.send_asr_result(&text, true);
                self.finish_voice_turn(Some(text));
            }
            Ok(stt::SttEvent::Ended) => {
                self.finish_voice_turn(None);
            }
            Err(error) => {
                tracing::warn!(%error, "STT failed");
                if let Some(voice) = self.voice.as_ref() {
                    let refs = &voice.refs;
                    let request_id = refs.request_id.clone();
                    let dialog_id = refs.dialog_id.clone();
                    let sequence_number = refs.sequence_number;
                    let reference_message_id = refs.reference_message_id.clone();
                    let refs = AnswerRefs {
                        request_id,
                        dialog_id,
                        sequence_number,
                        reference_message_id,
                    };
                    self.server_cancel(&refs);
                }
            }
        }
    }

    fn update_last_text(&mut self, text: &str) {
        if let Some(voice) = self.voice.as_mut()
            && !text.is_empty()
        {
            voice.last_text = text.to_owned();
        }
    }

    fn send_asr_result(&self, text: &str, end_of_utt: bool) {
        let Some(voice) = self.voice.as_ref() else {
            return;
        };
        let reference_message_id = voice.refs.reference_message_id.clone();
        let result = asr_result(text, end_of_utt);
        self.out
            .send_event(ServerEventKind::AsrResult(result), &reference_message_id);
    }

    /// Stops accepting audio and, if no final arrived yet, asks the STT task
    /// to flush. The task reports `Ended` after a short grace period.
    fn finish_voice(&mut self) {
        let Some(voice) = self.voice.as_mut() else {
            return;
        };
        voice.audio_tx = None;
        if voice.turn_started {
            let voice = self.voice.take().expect("voice was just borrowed");
            voice.stt_task.abort();
        }
    }

    fn finish_voice_turn(&mut self, text: Option<String>) {
        let Some(voice) = self.voice.take() else {
            return;
        };
        voice.stt_task.abort();
        if voice.turn_started {
            return;
        }
        let text = text.unwrap_or(voice.last_text);
        self.start_turn(text, voice.refs);
    }

    fn cancel_voice(&mut self) {
        if let Some(voice) = self.voice.take() {
            voice.stt_task.abort();
        }
    }

    fn abort_turn(&mut self) {
        if let Some(turn) = self.turn.take() {
            turn.abort();
        }
    }

    fn server_cancel(&mut self, refs: &AnswerRefs) {
        self.send_asr_result_with_refs("", true, &refs.reference_message_id);
        self.cancel_voice();
        self.abort_turn();
        self.dialog_id = None;
    }

    fn send_asr_result_with_refs(&self, text: &str, end_of_utt: bool, reference: &str) {
        self.out.send_event(
            ServerEventKind::AsrResult(asr_result(text, end_of_utt)),
            reference,
        );
    }

    fn start_turn(&mut self, text: String, refs: AnswerRefs) {
        self.abort_turn();
        let config = Arc::clone(&self.config);
        let out = self.out.clone();
        let next_output_stream_id = Arc::clone(&self.next_output_stream_id);
        let device_id = self.device_id.clone();
        let platform = self.platform.clone();
        let context = DirectiveContext::default();
        self.turn = Some(tokio::spawn(async move {
            run_turn(
                &config,
                &out,
                &next_output_stream_id,
                &device_id,
                &platform,
                text,
                refs,
                &context,
            )
            .await;
        }));
    }

    fn push_tts(&mut self, text: String) {
        let config = Arc::clone(&self.config);
        let out = self.out.clone();
        let next_output_stream_id = Arc::clone(&self.next_output_stream_id);
        tokio::spawn(async move {
            match synthesize(&config, &text).await {
                Ok(audio) => {
                    let stream_id = next_output_stream_id.fetch_add(1, Ordering::Relaxed) + 1;
                    send_tts_speak(&out, &audio, stream_id, "");
                    send_tts_close(&out, stream_id);
                    log_audio(stream_id, &text, &audio);
                }
                Err(error) => tracing::warn!(%error, "TTS push failed"),
            }
        });
    }

    fn push_continue_stage2(&mut self, reference_message_id: &str) {
        let dialog_id = self.dialog_id.clone().unwrap_or_default();
        let payload = directives::continue_session_stage2(&dialog_id);
        let push = orbita_proto::n_alice::n_alice_api::TPush {
            push_ids: vec![Uuid::new_v4().to_string()],
            directives: vec![directives::mm_semantic_frame(false, payload)],
            analytics_meta_info: None,
            deduplication_push_id: Some(Uuid::new_v4().to_string()),
        };
        self.out
            .send_event(ServerEventKind::Push(push), reference_message_id);
    }

    fn shutdown(&mut self) {
        self.cancel_voice();
        self.abort_turn();
    }
}

async fn handle_socket(
    socket: WebSocket,
    state: Arc<UniproxyState>,
    device_id: String,
    platform: String,
) {
    tracing::info!(%device_id, %platform, "uniproxy connected");
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });

    let out = Outgoing { tx: out_tx };
    let next_output_stream_id = Arc::new(AtomicI64::new(audio::FIRST_OUTPUT_STREAM_ID));
    let registered: Arc<dyn DeviceConnection> =
        Arc::new(UniproxyDeviceConnection { out: out.clone() });
    state
        .connections
        .register(&device_id, Arc::clone(&registered));

    let (voice_tx, mut voice_rx) = mpsc::unbounded_channel();
    let mut connection = Connection::new(
        Arc::clone(&state.config),
        device_id.clone(),
        platform,
        out,
        Arc::clone(&next_output_stream_id),
        voice_tx,
    );

    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => connection.handle_binary(&bytes),
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) => {
                        tracing::debug!(
                            bytes = text.len(),
                            text = %text.chars().take(300).collect::<String>(),
                            "uniproxy text frame"
                        );
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Err(error)) => {
                        tracing::warn!(%error, "uniproxy receive failed");
                        break;
                    }
                }
            }
            event = voice_rx.recv() => {
                if let Some(event) = event {
                    connection.handle_voice_event(event);
                }
            }
        }
    }

    connection.shutdown();
    state.connections.unregister(&device_id, &registered);
    drop(connection);
    writer.abort();
    tracing::info!(%device_id, "uniproxy disconnected");
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    config: &Config,
    out: &Outgoing,
    next_output_stream_id: &Arc<AtomicI64>,
    device_id: &str,
    platform: &str,
    text: String,
    refs: AnswerRefs,
    context: &DirectiveContext,
) {
    // The adapter may stream the answer in parts. The station plays one TTS
    // stream per turn, so the parts share it: the stream is opened with the
    // first part, each next part's audio is appended as it arrives, and one
    // close ends the answer. The early `AliceResponse` carries the first
    // part; the finished answer's directives are pushed after the close so
    // they are not lost when the processor only reports them with the final
    // response.
    // Speech texts are private: they are logged at debug level only.
    tracing::debug!(request_id = %refs.request_id, question = %text, "turn started");
    let started = std::time::Instant::now();
    let (parts_tx, mut parts_rx) = mpsc::unbounded_channel::<String>();
    let mut ask = Box::pin(processor::ask(
        &config.processor_basic_url,
        config.processor_timeout,
        device_id,
        platform,
        &text,
        Some(&parts_tx),
    ));
    let mut sent_response = false;
    let mut spoken = String::new();
    let mut stream_id: Option<i64> = None;

    let answer = loop {
        tokio::select! {
            result = &mut ask => break result,
            Some(part) = parts_rx.recv() => {
                let part = part.trim().to_owned();
                if part.is_empty() {
                    continue;
                }
                if !sent_response {
                    send_alice_response(
                        out,
                        &part,
                        &[directives::tts_play_placeholder(None)],
                        false,
                        &refs,
                    );
                    sent_response = true;
                }
                let id = match stream_id {
                    Some(id) => id,
                    None => {
                        let id = next_output_stream_id.fetch_add(1, Ordering::Relaxed) + 1;
                        send_tts_open(out, id, &refs.reference_message_id);
                        stream_id = Some(id);
                        id
                    }
                };
                append_audio(config, out, id, &part).await;
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis(),
                    chars = part.chars().count(),
                    "streamed part sent"
                );
                processor::merge_text(&mut spoken, &part);
            }
        }
    };

    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            tracing::warn!(%error, "processor failed");
            if let Some(id) = stream_id {
                send_tts_close(out, id);
            }
            return;
        }
    };

    // Parts that arrived while the final answer was being assembled.
    while let Ok(part) = parts_rx.try_recv() {
        let part = part.trim().to_owned();
        if part.is_empty() {
            continue;
        }
        if !sent_response {
            send_alice_response(
                out,
                &part,
                &[directives::tts_play_placeholder(None)],
                false,
                &refs,
            );
            sent_response = true;
        }
        let id = match stream_id {
            Some(id) => id,
            None => {
                let id = next_output_stream_id.fetch_add(1, Ordering::Relaxed) + 1;
                send_tts_open(out, id, &refs.reference_message_id);
                stream_id = Some(id);
                id
            }
        };
        append_audio(config, out, id, &part).await;
        processor::merge_text(&mut spoken, &part);
    }

    if sent_response {
        let remainder = match answer.text.strip_prefix(spoken.as_str()) {
            Some(remainder) => remainder.trim().to_owned(),
            None => {
                tracing::warn!(
                    spoken = %spoken,
                    full = %answer.text,
                    "streamed parts are not a prefix of the finished answer"
                );
                answer.text.clone()
            }
        };
        if !remainder.is_empty()
            && let Some(id) = stream_id
        {
            append_audio(config, out, id, &remainder).await;
        }
        // One `AliceResponse` per turn: the early one already carried the
        // answer and `shouldListen`. A second response makes the station keep
        // the dialog open (the LED stays in listening mode), so the finished
        // text is not sent separately; all audio shares one stream.
        if let Some(id) = stream_id {
            send_tts_close(out, id);
        }
        let converted = convert_directives(&answer.directives, context);
        if !converted.is_empty() {
            tracing::info!(
                directives = converted.len(),
                "streamed answer directives pushed"
            );
            send_push(out, &converted, &refs.reference_message_id);
        }
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            parts = answer.parts.len(),
            should_listen = answer.should_listen,
            "streamed answer finished"
        );
        tracing::debug!(answer = %answer.text, "full answer");
        return;
    }

    deliver_answer(config, out, next_output_stream_id, answer, &refs, context).await;
}

/// Synthesizes one part and appends its audio to the open TTS stream.
async fn append_audio(config: &Config, out: &Outgoing, stream_id: i64, part: &str) {
    match synthesize(config, part).await {
        Ok(audio) => {
            send_tts_audio(out, stream_id, &audio);
            log_audio(stream_id, part, &audio);
        }
        Err(error) => tracing::warn!(%error, "TTS synthesis failed"),
    }
}

/// Logs what was sent to the station: the spoken text stays at debug level.
fn log_audio(stream_id: i64, text: &str, audio: &[u8]) {
    let audio_ms = audio::ogg_duration_ms(audio).unwrap_or(0);
    tracing::info!(stream_id, bytes = audio.len(), audio_ms, "audio sent");
    tracing::debug!(stream_id, speech = %text, "spoken text");
}

fn convert_directives(calls: &[DirectiveCall], context: &DirectiveContext) -> Vec<TDirective> {
    calls
        .iter()
        .filter_map(|call| directives::convert(call, context))
        .collect()
}

async fn deliver_answer(
    config: &Config,
    out: &Outgoing,
    next_output_stream_id: &Arc<AtomicI64>,
    answer: TurnAnswer,
    refs: &AnswerRefs,
    context: &DirectiveContext,
) {
    let mut directives = convert_directives(&answer.directives, context);
    directives.push(directives::tts_play_placeholder(None));

    send_alice_response(out, &answer.text, &directives, answer.should_listen, refs);
    tracing::info!(
        parts = answer.parts.len(),
        directives = answer.directives.len(),
        should_listen = answer.should_listen,
        "answer sent"
    );
    tracing::debug!(answer = %answer.text, "full answer");

    if answer.text.is_empty() {
        return;
    }

    let parts = if answer.parts.is_empty() {
        vec![answer.text]
    } else {
        answer.parts
    };
    for part in parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
    {
        match synthesize(config, part).await {
            Ok(audio) => {
                let stream_id = next_output_stream_id.fetch_add(1, Ordering::Relaxed) + 1;
                send_tts_speak(out, &audio, stream_id, &refs.reference_message_id);
                send_tts_close(out, stream_id);
                log_audio(stream_id, part, &audio);
            }
            Err(error) => tracing::warn!(%error, "TTS synthesis failed"),
        }
    }
}

fn send_alice_response(
    out: &Outgoing,
    text: &str,
    directives: &[TDirective],
    should_listen: bool,
    refs: &AnswerRefs,
) {
    let cards = if text.is_empty() {
        Vec::new()
    } else {
        vec![TCard {
            r#type: "simple_text".to_owned(),
            card_id: Some(Uuid::new_v4().to_string()),
            text: Some(text.to_owned()),
            progressive_printing: false,
            ..Default::default()
        }]
    };
    let alice = TAliceResponseProto {
        header: Some(ResponseHeader {
            request_id: Some(refs.request_id.clone()),
            response_id: Some(Uuid::new_v4().to_string()),
            sequence_number: Some(refs.sequence_number),
            dialog_id: Some(refs.dialog_id.clone()),
            parent_request_id: None,
        }),
        response: Some(TResponse {
            cards,
            directives: directives.to_vec(),
            is_streaming: false,
            ..Default::default()
        }),
        voice_response: Some(TVoiceResponse {
            output_speech: (!text.is_empty()).then(|| TOutputSpeech {
                text: Some(text.to_owned()),
            }),
            should_listen,
            has_voice_response: true,
        }),
        ..Default::default()
    };
    let message = TServerMessage {
        message: Some(ServerMessage::Event(ServerEvent {
            header: Some(TEventHeader {
                message_id: Uuid::new_v4().to_string(),
                ref_message_id: refs.reference_message_id.clone(),
                ..Default::default()
            }),
            event: Some(ServerEventKind::AliceResponse(alice)),
        })),
        ..Default::default()
    };
    out.send_aapi(&message);
}

fn send_tts_open(out: &Outgoing, stream_id: i64, reference_message_id: &str) {
    let speak = TServerMessage {
        message: Some(ServerMessage::Event(ServerEvent {
            header: Some(TEventHeader {
                message_id: Uuid::new_v4().to_string(),
                ref_message_id: reference_message_id.to_owned(),
                stream_id: Some(stream_id),
                ..Default::default()
            }),
            event: Some(ServerEventKind::TtsSpeak(TTtsSpeak {
                format: "audio/opus".to_owned(),
                lazy_tts_streaming: false,
                ..Default::default()
            })),
        })),
        ..Default::default()
    };
    out.send_aapi(&speak);
}

fn send_tts_audio(out: &Outgoing, stream_id: i64, audio: &[u8]) {
    // The wire format uses a 32-bit stream id, unlike the int64 in the
    // protobuf event header.
    let mut frame = (stream_id as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(audio);
    out.send(Message::Binary(frame.into()));
}

fn send_tts_speak(out: &Outgoing, audio: &[u8], stream_id: i64, reference_message_id: &str) {
    send_tts_open(out, stream_id, reference_message_id);
    send_tts_audio(out, stream_id, audio);
}

fn send_tts_close(out: &Outgoing, stream_id: i64) {
    let close = TServerMessage {
        message: Some(ServerMessage::StreamControl(TStreamControl {
            stream_id,
            message_id: Uuid::new_v4().to_string(),
            action: Some(StreamAction::Close(TActionClose::default())),
        })),
        ..Default::default()
    };
    out.send_aapi(&close);
}

async fn synthesize(config: &Config, text: &str) -> Result<Vec<u8>, String> {
    let url = format!(
        "{}/audio/speech",
        config.tts_openai_base_url.trim_end_matches('/')
    );
    let body = json!({
        "model": &config.tts_openai_model,
        "voice": &config.tts_openai_voice,
        "input": text,
        "response_format": "opus",
        "speed": config.tts_openai_speed,
    });
    let client = reqwest::Client::builder()
        .timeout(config.tts_timeout)
        .build()
        .map_err(|error| format!("building TTS client: {error}"))?;
    let mut request = client.post(&url).json(&body);
    if !config.tts_openai_api_key.is_empty() {
        request = request.bearer_auth(&config.tts_openai_api_key);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("TTS request {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("TTS returned {}", response.status()));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| format!("reading TTS audio: {error}"))
}

fn asr_result(text: &str, end_of_utt: bool) -> TAsrResult {
    let recognition = if text.is_empty() {
        Vec::new()
    } else {
        let words = text
            .split_whitespace()
            .map(|word| TWord {
                value: Some(word.to_owned()),
                confidence: Some(0.999),
            })
            .collect();
        vec![TAsrRecognition {
            words,
            confidence: Some(0.999),
            normalized: Some(text.to_owned()),
            parent_model: Some("speechkit-emu".to_owned()),
        }]
    };
    TAsrResult {
        recognition,
        response_code: Some(EAsrResponseCode::Ok as i32),
        messages_count: Some(0),
        end_of_utt: Some(end_of_utt),
        aggregated_recognition: None,
    }
}

/// Lowercase hex of a binary frame, for logs.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The readable part of a binary frame: protobuf keeps names and strings as
/// UTF-8, everything else becomes `.`.
fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| {
            if character.is_control() || character == char::REPLACEMENT_CHARACTER {
                '.'
            } else {
                character
            }
        })
        .collect()
}

fn proto_struct_to_json(value: &prost_types::Struct) -> Value {
    let mut object = serde_json::Map::new();
    for (key, value) in &value.fields {
        object.insert(key.clone(), proto_value_to_json(value));
    }
    Value::Object(object)
}

fn proto_value_to_json(value: &prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match value.kind.as_ref() {
        Some(Kind::NullValue(_)) | None => Value::Null,
        Some(Kind::NumberValue(number)) => json!(number),
        Some(Kind::StringValue(text)) => Value::String(text.clone()),
        Some(Kind::BoolValue(boolean)) => Value::Bool(*boolean),
        Some(Kind::StructValue(structure)) => proto_struct_to_json(structure),
        Some(Kind::ListValue(list)) => {
            Value::Array(list.values.iter().map(proto_value_to_json).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_frames_are_logged_readably() {
        let frame = [0x0a, 0x05, b'v', b'o', b'l', 0x00, 0xff];
        assert_eq!(hex(&frame), "0a05766f6c00ff");
        assert_eq!(printable(&frame), "..vol..");
    }

    #[test]
    fn builds_an_asr_result() {
        let result = asr_result("Алиса, привет", true);
        assert_eq!(result.end_of_utt, Some(true));
        assert_eq!(result.recognition.len(), 1);
        assert_eq!(
            result.recognition[0].normalized.as_deref(),
            Some("Алиса, привет")
        );
        assert_eq!(result.recognition[0].words.len(), 2);
    }

    #[test]
    fn empty_asr_result_has_no_hypothesis() {
        let result = asr_result("", true);
        assert!(result.recognition.is_empty());
    }

    #[test]
    fn converts_protobuf_structs_to_json() {
        use prost_types::{Struct, Value as ProtoValue, value::Kind};
        let value = Struct {
            fields: [(
                "text".to_owned(),
                ProtoValue {
                    kind: Some(Kind::StringValue("привет".to_owned())),
                },
            )]
            .into_iter()
            .collect(),
        };
        assert_eq!(proto_struct_to_json(&value)["text"], "привет");
    }
}
