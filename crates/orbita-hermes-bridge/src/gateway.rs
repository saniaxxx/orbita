//! Hermes gateway client.
//!
//! One gateway WebSocket connection serves one station turn. Turns are
//! serialized globally, exactly like the Python bridge's `Gateway.lock`: the
//! local llama has a single voice slot and must not receive concurrent turns.
//!
//! The bridge speaks the native JSON-RPC surface (`session.create`,
//! `session.resume`, `prompt.submit`, `message.delta`, `message.complete`).
//! It never uses the OpenAI-compatible endpoint and never starts `hermes chat`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

use crate::config::Config;

type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const DEFAULT_CLIENT_NAME: &str = "orbita-voice";
const DEFAULT_CLIENT_VERSION: &str = "0.1";
const ERROR_TAIL_CHARS: usize = 800;
const MAX_FRAME_HEAD: usize = 800;

/// One NDJSON line returned by `POST /turn`.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    Delta(String),
    Done { text: String, session_id: String },
    Timing(f64),
    Error(String),
}

impl TurnEvent {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Delta(text) => json!({"type": "delta", "text": text}),
            Self::Done { text, session_id } => {
                json!({"type": "done", "text": text, "session_id": session_id})
            }
            Self::Timing(seconds) => json!({"type": "timing", "seconds": round_seconds(*seconds)}),
            Self::Error(error) => json!({"type": "error", "error": error}),
        }
    }

    pub fn to_ndjson(&self) -> Vec<u8> {
        let mut line = self.to_json().to_string();
        line.push('\n');
        line.into_bytes()
    }
}

/// What `hermes gateway attach --start --json` reported, reduced to the parts
/// the WebSocket client needs. The ticket is intentionally not stored: it
/// already travels inside `protocols`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayInfo {
    pub url: String,
    pub protocols: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("turn cancelled")]
    Cancelled,
    #[error("{0}")]
    Gateway(String),
}

impl BridgeError {
    fn gateway(message: impl Into<String>) -> Self {
        Self::Gateway(message.into())
    }
}

/// Source of gateway connection details. Production attaches through the
/// Hermes CLI; tests inject a static fake.
#[async_trait]
pub trait Attacher: Send + Sync {
    async fn attach(&self) -> Result<GatewayInfo, BridgeError>;
}

/// Runs `hermes gateway attach --start --json` with the same HOME/PATH the
/// Python bridge used.
pub struct ProcessAttacher {
    config: Arc<Config>,
}

impl ProcessAttacher {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Attacher for ProcessAttacher {
    async fn attach(&self) -> Result<GatewayInfo, BridgeError> {
        let mut command = Command::new(&self.config.hermes_bin);
        command
            .args(["gateway", "attach", "--start", "--json"])
            .env_clear()
            .env("HOME", &self.config.hermes_home)
            .env("PATH", &self.config.hermes_path)
            .kill_on_drop(true);

        let output = match timeout(self.config.attach_timeout, command.output()).await {
            Err(_) => {
                return Err(BridgeError::gateway(format!(
                    "hermes gateway attach timed out after {}s",
                    self.config.attach_timeout.as_secs()
                )));
            }
            Ok(Err(error)) => {
                return Err(BridgeError::gateway(format!(
                    "running {}: {error}",
                    self.config.hermes_bin
                )));
            }
            Ok(Ok(output)) => output,
        };

        if !output.status.success() {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Err(BridgeError::gateway(format!(
                "hermes gateway attach failed ({}): {}",
                output.status,
                truncate_tail(&redact(&combined), ERROR_TAIL_CHARS)
            )));
        }

        let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            BridgeError::gateway(format!(
                "hermes gateway attach returned invalid JSON: {error}"
            ))
        })?;
        gateway_info_from_attach(&value)
    }
}

/// Parse the JSON printed by `hermes gateway attach --json`.
///
/// The Python bridge accepted any `protocols` list and passed it to the
/// WebSocket client. We do the same, but fall back to building the two known
/// subprotocols from `ticket` when `protocols` is absent.
fn gateway_info_from_attach(value: &Value) -> Result<GatewayInfo, BridgeError> {
    if value.get("state").and_then(Value::as_str) != Some("ready") {
        return Err(BridgeError::gateway(format!(
            "gateway not ready: {}",
            truncate_head(&redact(&value.to_string()), 500)
        )));
    }
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| BridgeError::gateway("gateway attach returned no url"))?
        .to_owned();

    let mut protocols: Vec<String> = value
        .get("protocols")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if protocols.is_empty()
        && let Some(ticket) = value
            .get("ticket")
            .and_then(Value::as_str)
            .filter(|ticket| !ticket.is_empty())
    {
        protocols.push("hermes-gateway-v1".to_owned());
        protocols.push(format!("hermes-gateway-ticket.{ticket}"));
    }

    if protocols.is_empty() {
        return Err(BridgeError::gateway(
            "gateway attach returned no subprotocols",
        ));
    }
    Ok(GatewayInfo { url, protocols })
}

pub struct Gateway {
    config: Arc<Config>,
    attacher: Arc<dyn Attacher>,
    /// Global turn lock: the Python bridge held one lock around attach, the
    /// WebSocket session and the whole streamed answer.
    turn_lock: Mutex<()>,
    /// `session_key -> Hermes session_id`, checked before creating a session.
    sessions: Mutex<HashMap<String, String>>,
    /// The gateway connection kept between turns: `hermes gateway attach`
    /// starts a Python process (~1 s), so it runs only when there is none.
    socket: Mutex<Option<GatewaySocket>>,
}

/// Where a turn on a connection stopped: before `prompt.submit` a dead kept
/// connection is replaced and the turn retried; after it, never (the prompt
/// may already be running).
struct TurnFailure {
    error: BridgeError,
    submitted: bool,
}

impl Gateway {
    pub fn new(config: Arc<Config>, attacher: Arc<dyn Attacher>) -> Self {
        Self {
            config,
            attacher,
            turn_lock: Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            socket: Mutex::new(None),
        }
    }

    /// Run one turn. Deltas and the final `done` are sent through `events`;
    /// the caller appends `timing` or `error` once this future returns.
    ///
    /// Dropping the receiver cancels the turn: the next frame wait or event
    /// send aborts, and a best-effort `prompt.cancel` is sent when the
    /// admission id is known.
    pub async fn run_turn(
        &self,
        text: String,
        session_key: String,
        events: &mpsc::Sender<TurnEvent>,
    ) -> Result<(), BridgeError> {
        let _turn = self.turn_lock.lock().await;

        let kept = self.socket.lock().await.take();
        let reused = kept.is_some();
        let mut socket = match kept {
            Some(socket) => socket,
            None => self.open(events).await?,
        };
        let mut outcome = self.turn_on(&mut socket, &text, &session_key, events).await;
        if let Err(TurnFailure {
            error: BridgeError::Gateway(error),
            submitted: false,
        }) = &outcome
            && reused
        {
            tracing::info!(%error, "kept gateway connection failed; reconnecting");
            socket = self.open(events).await?;
            outcome = self.turn_on(&mut socket, &text, &session_key, events).await;
        }
        match outcome {
            Ok(()) => {
                *self.socket.lock().await = Some(socket);
                Ok(())
            }
            // A cancelled or failed turn may leave frames of its prompt on
            // the connection: it is dropped, the next turn opens a new one.
            Err(failure) => Err(failure.error),
        }
    }

    /// Attach and open a gateway WebSocket.
    async fn open(&self, events: &mpsc::Sender<TurnEvent>) -> Result<GatewaySocket, BridgeError> {
        let info = tokio::select! {
            biased;
            _ = events.closed() => return Err(BridgeError::Cancelled),
            result = self.attacher.attach() => result?,
        };
        tokio::select! {
            biased;
            _ = events.closed() => Err(BridgeError::Cancelled),
            result = self.connect(&info) => result,
        }
    }

    /// One turn on an open connection.
    async fn turn_on(
        &self,
        socket: &mut GatewaySocket,
        text: &str,
        session_key: &str,
        events: &mpsc::Sender<TurnEvent>,
    ) -> Result<(), TurnFailure> {
        let before = |error: BridgeError| TurnFailure {
            error,
            submitted: false,
        };
        let mut session_id = self.sessions.lock().await.get(session_key).cloned();
        if let Some(existing) = session_id.clone() {
            match self
                .rpc(
                    socket,
                    "session.resume",
                    json!({"session_id": existing}),
                    events,
                )
                .await
            {
                Ok(_) => {}
                Err(BridgeError::Cancelled) => return Err(before(BridgeError::Cancelled)),
                // A dead connection fails here too: report it, so a kept
                // connection is replaced instead of losing the session.
                Err(error @ BridgeError::Gateway(_)) if is_transport(&error) => {
                    return Err(before(error));
                }
                Err(_) => session_id = None,
            }
        }

        let session_id = match session_id {
            Some(session_id) => session_id,
            None => {
                let created = self
                    .rpc(
                        socket,
                        "session.create",
                        json!({
                            "request_id": Uuid::new_v4().simple().to_string(),
                            // No `source`: a "oneshot" session gets one model
                            // call and no tools. The gateway's platform
                            // session takes its tools from HERMES_TUI_TOOLSETS.
                            "reasoning": "none",
                            "client": {
                                "name": DEFAULT_CLIENT_NAME,
                                "version": DEFAULT_CLIENT_VERSION,
                            },
                        }),
                        events,
                    )
                    .await
                    .map_err(before)?;
                let created_id = created
                    .get("session_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        created
                            .get("session")
                            .and_then(|session| session.get("session_id"))
                            .and_then(Value::as_str)
                    })
                    .filter(|session_id| !session_id.is_empty())
                    .ok_or_else(|| {
                        before(BridgeError::gateway(
                            "session.create returned no session_id",
                        ))
                    })?
                    .to_owned();
                self.sessions
                    .lock()
                    .await
                    .insert(session_key.to_owned(), created_id.clone());
                created_id
            }
        };

        let submission_id = Uuid::new_v4().simple().to_string();
        let receipt = self
            .rpc(
                socket,
                "prompt.submit",
                json!({
                    "session_id": session_id,
                    "submission_id": submission_id,
                    "text": text,
                }),
                events,
            )
            .await
            .map_err(before)?;
        let admission_id = receipt
            .get("admission_id")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let outcome = self.stream_reply(socket, &session_id, events).await;
        if matches!(outcome, Err(BridgeError::Cancelled)) {
            self.cancel_best_effort(socket, &session_id, admission_id.as_deref())
                .await;
        }
        outcome.map_err(|error| TurnFailure {
            error,
            submitted: true,
        })
    }

    async fn connect(&self, info: &GatewayInfo) -> Result<GatewaySocket, BridgeError> {
        let mut request = info.url.as_str().into_client_request().map_err(|error| {
            BridgeError::gateway(format!("invalid gateway WebSocket url: {error}"))
        })?;
        let protocols = info.protocols.join(", ");
        let value = HeaderValue::from_str(&protocols).map_err(|error| {
            BridgeError::gateway(format!("invalid gateway subprotocol list: {error}"))
        })?;
        request.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, value);

        match timeout(self.config.open_timeout, connect_async(request)).await {
            Err(_) => Err(BridgeError::gateway(format!(
                "gateway WebSocket open timed out after {}s",
                self.config.open_timeout.as_secs()
            ))),
            Ok(Err(error)) => Err(BridgeError::gateway(format!(
                "gateway WebSocket open failed: {error}"
            ))),
            Ok(Ok((socket, _response))) => Ok(socket),
        }
    }

    async fn rpc(
        &self,
        socket: &mut GatewaySocket,
        method: &str,
        params: Value,
        events: &mpsc::Sender<TurnEvent>,
    ) -> Result<Value, BridgeError> {
        let id = Uuid::new_v4().simple().to_string();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        socket
            .send(Message::text(frame.to_string()))
            .await
            .map_err(|error| BridgeError::gateway(format!("sending {method}: {error}")))?;

        loop {
            let message = self.recv_frame(socket, events).await?;
            if message.get("id").and_then(Value::as_str) == Some(id.as_str())
                && message.get("method").is_none()
            {
                if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
                    return Err(BridgeError::gateway(format!(
                        "{method}: {}",
                        describe_rpc_error(error)
                    )));
                }
                return Ok(message.get("result").cloned().unwrap_or_else(|| json!({})));
            }
        }
    }

    async fn stream_reply(
        &self,
        socket: &mut GatewaySocket,
        session_id: &str,
        events: &mpsc::Sender<TurnEvent>,
    ) -> Result<(), BridgeError> {
        let mut answer = String::new();
        loop {
            let frame = self.recv_frame(socket, events).await?;
            let Some(params) = frame.get("params").and_then(Value::as_object) else {
                continue;
            };

            // Hermes fans a session's events out to every attached viewer. The
            // bridge only owns one session per turn and drops unrelated ones.
            match params.get("session_id") {
                None | Some(Value::Null) => {}
                Some(Value::String(event_session)) if event_session.as_str() == session_id => {}
                _ => continue,
            }

            let Some(kind) = params.get("type").and_then(Value::as_str) else {
                continue;
            };
            match kind {
                "message.delta" => {
                    let delta = params
                        .get("payload")
                        .and_then(|payload| payload.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !delta.is_empty() {
                        answer.push_str(delta);
                        emit(events, TurnEvent::Delta(delta.to_owned())).await?;
                    }
                }
                "message.complete" => {
                    let final_text = params
                        .get("payload")
                        .and_then(|payload| payload.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if answer.is_empty() && !final_text.is_empty() {
                        answer.push_str(final_text);
                        emit(events, TurnEvent::Delta(final_text.to_owned())).await?;
                    }
                    emit(
                        events,
                        TurnEvent::Done {
                            text: answer,
                            session_id: session_id.to_owned(),
                        },
                    )
                    .await?;
                    return Ok(());
                }
                "error" | "message.error" => {
                    let detail = params
                        .get("error")
                        .or_else(|| params.get("message"))
                        .map(Value::to_string)
                        .unwrap_or_else(|| kind.to_owned());
                    return Err(BridgeError::gateway(format!(
                        "gateway {kind}: {}",
                        truncate_head(&redact(&detail), MAX_FRAME_HEAD)
                    )));
                }
                _ => {}
            }
        }
    }

    async fn recv_frame(
        &self,
        socket: &mut GatewaySocket,
        events: &mpsc::Sender<TurnEvent>,
    ) -> Result<Value, BridgeError> {
        loop {
            let message = tokio::select! {
                biased;
                _ = events.closed() => return Err(BridgeError::Cancelled),
                result = timeout(self.config.recv_timeout, socket.next()) => match result {
                    Err(_) => {
                        return Err(BridgeError::gateway(format!(
                            "gateway read timed out after {}s",
                            self.config.recv_timeout.as_secs()
                        )));
                    }
                    Ok(None) => {
                        return Err(BridgeError::gateway(
                            "gateway closed the WebSocket",
                        ));
                    }
                    Ok(Some(Err(error))) => {
                        return Err(BridgeError::gateway(format!(
                            "gateway WebSocket error: {}",
                            describe_ws_error(&error)
                        )));
                    }
                    Ok(Some(Ok(message))) => message,
                },
            };

            match message {
                Message::Text(text) => {
                    return serde_json::from_str(text.as_str()).map_err(|error| {
                        BridgeError::gateway(format!("invalid gateway JSON frame: {error}"))
                    });
                }
                Message::Binary(bytes) => {
                    let text = std::str::from_utf8(&bytes).map_err(|error| {
                        BridgeError::gateway(format!("gateway binary frame is not UTF-8: {error}"))
                    })?;
                    return serde_json::from_str(text).map_err(|error| {
                        BridgeError::gateway(format!("invalid gateway JSON frame: {error}"))
                    });
                }
                Message::Close(_) => {
                    return Err(BridgeError::gateway("gateway closed the WebSocket"));
                }
                // Ping/Pong and raw frames carry no JSON-RPC payload. Hermes on
                // loopback does not use them, but they must not end a turn.
                _ => continue,
            }
        }
    }

    /// On client disconnect Hermes may keep the admitted turn running. There
    /// is no reply channel left to read, so this is fire-and-forget.
    async fn cancel_best_effort(
        &self,
        socket: &mut GatewaySocket,
        session_id: &str,
        admission_id: Option<&str>,
    ) {
        let Some(admission_id) = admission_id else {
            return;
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "id": Uuid::new_v4().simple().to_string(),
            "method": "prompt.cancel",
            "params": {
                "session_id": session_id,
                "admission_id": admission_id,
            },
        });
        let _ = timeout(
            Duration::from_secs(2),
            socket.send(Message::text(frame.to_string())),
        )
        .await;
    }
}

/// The connection itself failed (closed, reset, timed out), not the request.
fn is_transport(error: &BridgeError) -> bool {
    match error {
        BridgeError::Gateway(message) => {
            message.starts_with("sending ")
                || message.contains("closed the WebSocket")
                || message.contains("WebSocket error")
                || message.contains("read timed out")
        }
        BridgeError::Cancelled => false,
    }
}

async fn emit(events: &mpsc::Sender<TurnEvent>, event: TurnEvent) -> Result<(), BridgeError> {
    events.send(event).await.map_err(|_| BridgeError::Cancelled)
}

fn describe_rpc_error(error: &Value) -> String {
    let code = error.get("code").map(Value::to_string);
    let message = redact(
        error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("request failed"),
    );
    match code {
        Some(code) => format!("{message} (code {code})"),
        None => message,
    }
}

fn describe_ws_error(error: &WsError) -> String {
    redact(&error.to_string())
}

fn round_seconds(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// Remove the per-attach ticket from diagnostics. The ticket is a credential:
/// it must never reach a log line or an error response.
fn redact(text: &str) -> String {
    static TICKET_PROTOCOL: OnceLock<Regex> = OnceLock::new();
    static TICKET_JSON: OnceLock<Regex> = OnceLock::new();
    let protocol = TICKET_PROTOCOL.get_or_init(|| {
        Regex::new(r#"hermes-gateway-ticket\.[^\s"',}]+"#).expect("valid ticket protocol regex")
    });
    let json_field = TICKET_JSON
        .get_or_init(|| Regex::new(r#""ticket"\s*:\s*"[^"]*""#).expect("valid ticket field regex"));
    let text = protocol.replace_all(text, "hermes-gateway-ticket.<redacted>");
    json_field
        .replace_all(&text, r#""ticket":"<redacted>""#)
        .into_owned()
}

fn truncate_head(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}

fn truncate_tail(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    chars[chars.len() - limit..].iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_info_uses_protocols_and_requires_ready() {
        let value = json!({
            "state": "ready",
            "url": "ws://127.0.0.1:5000/api/ws",
            "protocols": ["hermes-gateway-v1", "hermes-gateway-ticket.abc"],
        });
        assert_eq!(
            gateway_info_from_attach(&value).unwrap(),
            GatewayInfo {
                url: "ws://127.0.0.1:5000/api/ws".to_owned(),
                protocols: vec![
                    "hermes-gateway-v1".to_owned(),
                    "hermes-gateway-ticket.abc".to_owned()
                ],
            }
        );

        let value = json!({"state": "starting"});
        assert!(gateway_info_from_attach(&value).is_err());
    }

    #[test]
    fn attach_info_falls_back_to_ticket() {
        let value = json!({
            "state": "ready",
            "url": "ws://127.0.0.1:5000/api/ws",
            "ticket": "abc",
        });
        assert_eq!(
            gateway_info_from_attach(&value).unwrap().protocols,
            vec![
                "hermes-gateway-v1".to_owned(),
                "hermes-gateway-ticket.abc".to_owned()
            ]
        );
    }

    #[test]
    fn redaction_removes_ticket_from_protocols_and_json() {
        let text = r#"{"ticket": "abc", "protocols": ["hermes-gateway-ticket.abc"]}"#;
        let redacted = redact(text);
        assert!(!redacted.contains("ticket.abc"));
        assert!(!redacted.contains("\"abc\""));
        assert!(redacted.contains("hermes-gateway-ticket.<redacted>"));
        assert!(redacted.contains("\"ticket\":\"<redacted>\""));
    }

    #[test]
    fn timing_is_rounded_to_milliseconds() {
        assert_eq!(round_seconds(1.23456), 1.235);
        assert_eq!(
            TurnEvent::Timing(1.23456).to_json(),
            json!({"type": "timing", "seconds": 1.235})
        );
    }

    #[test]
    fn ndjson_events_match_the_adapter_contract() {
        assert_eq!(
            String::from_utf8(TurnEvent::Delta("привет".to_owned()).to_ndjson()).unwrap(),
            "{\"text\":\"привет\",\"type\":\"delta\"}\n"
        );
        assert_eq!(
            String::from_utf8(
                TurnEvent::Done {
                    text: "готово".to_owned(),
                    session_id: "local-1".to_owned(),
                }
                .to_ndjson()
            )
            .unwrap(),
            "{\"session_id\":\"local-1\",\"text\":\"готово\",\"type\":\"done\"}\n"
        );
    }
}
