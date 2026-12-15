//! WebSocket front end: one config message, then PCM16 binary frames.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
    routing::get,
};
use futures_util::SinkExt;
use serde_json::{Value, json};

use crate::{
    config::{Config, SAMPLE_RATE},
    recognizer::Recognizer,
    streaming::{AsrEvent, StreamingAsrSession},
    vad::VadDetector,
};

pub struct AppState {
    pub config: Arc<Config>,
    pub recognizer: Arc<dyn Recognizer>,
    /// Builds one detector per session. `VAD=ten` can fail here (for example
    /// when the native handle cannot be created); the session is closed with
    /// an error instead of silently switching detectors.
    pub vad_factory: Arc<dyn Fn() -> Result<Box<dyn VadDetector>, String> + Send + Sync>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(websocket))
        .route("/health", get(health))
        .with_state(state)
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "asr",
        "sample_rate": SAMPLE_RATE,
        "language": state.config.language,
        "engine": state.config.engine,
        "vad": state.config.vad,
    }))
}

async fn websocket(
    websocket: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    websocket.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    let Some(Ok(Message::Text(config_message))) = socket.recv().await else {
        tracing::warn!("ASR session did not start with a config message");
        let _ = socket.close().await;
        return;
    };

    let sample_rate = serde_json::from_str::<Value>(config_message.as_str())
        .ok()
        .and_then(|value| value.get("sample_rate").and_then(Value::as_u64));
    if sample_rate != Some(SAMPLE_RATE as u64) {
        tracing::warn!(?sample_rate, "unsupported ASR sample rate");
        let _ = socket.close().await;
        return;
    }

    let Some(mut session) = new_session(&state) else {
        let _ = socket.close().await;
        return;
    };
    while let Some(message) = socket.recv().await {
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(%error, "ASR websocket receive failed");
                break;
            }
        };

        match message {
            Message::Binary(bytes) => {
                let Some(pcm) = pcm_from_bytes(&bytes) else {
                    tracing::warn!(
                        bytes = bytes.len(),
                        "odd PCM16 frame length; dropping the malformed frame"
                    );
                    continue;
                };
                let mut final_seen = false;
                for event in session.add_audio(&pcm).await {
                    let AsrEvent::Transcript(transcript) = event else {
                        continue;
                    };
                    let Ok(encoded) = serde_json::to_string(&transcript) else {
                        continue;
                    };
                    if socket.send(Message::Text(encoded.into())).await.is_err() {
                        return;
                    }
                    final_seen |= transcript.end_of_utt;
                }
                if final_seen {
                    let Some(next) = new_session(&state) else {
                        let _ = socket.close().await;
                        return;
                    };
                    session = next;
                }
            }
            Message::Text(_) => {}
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

fn new_session(state: &AppState) -> Option<StreamingAsrSession> {
    match (state.vad_factory)() {
        Ok(detector) => Some(StreamingAsrSession::new(
            Arc::clone(&state.config),
            Arc::clone(&state.recognizer),
            detector,
        )),
        Err(error) => {
            tracing::error!(%error, "cannot create the VAD detector");
            None
        }
    }
}

/// Converts a PCM16 little-endian binary frame. An odd byte count cannot be a
/// whole sample: the frame is malformed and dropped instead of silently losing
/// the trailing byte.
fn pcm_from_bytes(bytes: &[u8]) -> Option<Vec<i16>> {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    Some(pairs.iter().map(|pair| i16::from_le_bytes(*pair)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_frame_requires_whole_samples() {
        assert_eq!(pcm_from_bytes(&[1, 0, 2, 0]), Some(vec![1, 2]));
        assert_eq!(pcm_from_bytes(&[1, 0, 2]), None);
        assert_eq!(pcm_from_bytes(&[]), Some(Vec::new()));
    }
}
