//! `/process` WebSocket client for the station adapter.
//!
//! One session per turn: `prepare` advertises [`crate::directives::prepare_functions`],
//! then `process` carries the recognised text. The adapter may stream its
//! answer as several `partialResponse` messages; the finished one carries
//! `shouldListen` and directive calls. Non-finished parts are forwarded to the
//! caller as they arrive so it can speak them early; the joined answer is
//! still returned for the final text (D-19/D-25).

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

pub use crate::directives::DirectiveCall;

/// The processor answer for one turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnAnswer {
    pub text: String,
    /// The streamed pieces as the adapter sent them, for per-part TTS.
    pub parts: Vec<String>,
    pub should_listen: bool,
    pub directives: Vec<DirectiveCall>,
}

/// Connects to `PROCESSOR_BASIC_URL`, runs one turn and returns the answer.
///
/// Non-finished `partialResponse` pieces are also forwarded to `parts` as they
/// arrive, so the caller can start TTS before the answer is complete. The
/// finished message carries the cumulative text, so it is not forwarded.
pub async fn ask(
    base_url: &str,
    timeout: Duration,
    device_id: &str,
    platform: &str,
    text: &str,
    parts: Option<&mpsc::UnboundedSender<String>>,
) -> Result<TurnAnswer, String> {
    let url = processor_ws_url(base_url);
    let (mut socket, _) =
        tokio::time::timeout(timeout, tokio_tungstenite::connect_async(url.as_str()))
            .await
            .map_err(|_| format!("connecting to processor {url} timed out"))?
            .map_err(|error| format!("connecting to processor {url}: {error}"))?;

    let prepare = json!({
        "type": "prepare",
        "data": {"directiveFunctions": crate::directives::prepare_functions()}
    });
    send_json(&mut socket, prepare).await?;

    let process = json!({
        "type": "process",
        "data": {
            "metadata": {
                "internal": {"deviceId": device_id, "platform": platform},
                "readyToUse": {
                    "deviceId": {
                        "description": "current smart speaker device ID",
                        "value": device_id
                    }
                }
            },
            "text": text
        }
    });
    send_json(&mut socket, process).await?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut answer = TurnAnswer {
        text: String::new(),
        parts: Vec::new(),
        should_listen: false,
        directives: Vec::new(),
    };

    loop {
        let message = match tokio::time::timeout_at(deadline, socket.next()).await {
            Err(_) => return Err("processor timeout".to_owned()),
            Ok(None) => return Err("processor closed the socket".to_owned()),
            Ok(Some(Err(error))) => return Err(format!("processor websocket: {error}")),
            Ok(Some(Ok(message))) => message,
        };
        let WsMessage::Text(text) = message else {
            continue;
        };
        let value: Value =
            serde_json::from_str(&text).map_err(|error| format!("processor JSON: {error}"))?;
        if value["type"] != "partialResponse" {
            continue;
        }
        let data = &value["data"];
        let finished = data["finished"] == true;

        if let Some(piece) = data["text"].as_str() {
            let before = answer.parts.len();
            merge_piece(&mut answer.text, &mut answer.parts, piece);
            if !finished
                && answer.parts.len() > before
                && let (Some(sink), Some(last)) = (parts, answer.parts.last())
            {
                let _ = sink.send(last.clone());
            }
        }
        if let Some(directives) = data["directives"].as_array() {
            for directive in directives {
                let Ok(call) = serde_json::from_value::<DirectiveCall>(directive.clone()) else {
                    tracing::warn!(%directive, "invalid processor directive");
                    continue;
                };
                if !answer.directives.contains(&call) {
                    answer.directives.push(call);
                }
            }
        }

        if finished {
            answer.should_listen = data["shouldListen"].as_bool().unwrap_or(false);
            if answer.parts.is_empty() && !answer.text.is_empty() {
                answer.parts.push(answer.text.clone());
            }
            return Ok(answer);
        }
    }
}

/// Joins one streamed piece into the full text and the per-part TTS list.
pub fn merge_piece(accumulated: &mut String, parts: &mut Vec<String>, piece: &str) {
    let piece = piece.trim();
    if piece.is_empty() {
        return;
    }
    let before = accumulated.clone();
    merge_text(accumulated, piece);
    if *accumulated == before {
        return;
    }
    if !before.is_empty() && piece.starts_with(before.as_str()) {
        // The processor sent the cumulative text; the earlier parts are
        // already inside this piece.
        parts.clear();
    }
    parts.push(piece.to_owned());
}

/// The adapter streams a first sentence and then the remainder. Join the
/// fragments, but accept cumulative responses too.
pub fn merge_text(accumulated: &mut String, piece: &str) {
    let piece = piece.trim();
    if piece.is_empty() {
        return;
    }
    if accumulated.is_empty() {
        accumulated.push_str(piece);
        return;
    }
    if piece.starts_with(accumulated.as_str()) {
        // Cumulative response: the piece already contains the prefix.
        accumulated.clear();
        accumulated.push_str(piece);
        return;
    }
    if accumulated.starts_with(piece) || accumulated.ends_with(piece) {
        return;
    }
    accumulated.push(' ');
    accumulated.push_str(piece);
}

pub fn processor_ws_url(base: &str) -> String {
    let mut url = base.trim_end_matches('/').to_owned();
    if let Some(rest) = url.strip_prefix("http://") {
        url = format!("ws://{rest}");
    } else if let Some(rest) = url.strip_prefix("https://") {
        url = format!("wss://{rest}");
    }
    if !url.ends_with("/process") {
        url.push_str("/process");
    }
    url
}

async fn send_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    value: Value,
) -> Result<(), String> {
    socket
        .send(WsMessage::Text(value.to_string().into()))
        .await
        .map_err(|error| format!("sending to processor: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_processor_url() {
        assert_eq!(
            processor_ws_url("http://192.168.250.103:8080/process"),
            "ws://192.168.250.103:8080/process"
        );
        assert_eq!(
            processor_ws_url("http://127.0.0.1:8080"),
            "ws://127.0.0.1:8080/process"
        );
        assert_eq!(
            processor_ws_url("https://processor.example/"),
            "wss://processor.example/process"
        );
    }

    #[test]
    fn joins_adapter_fragments() {
        let mut text = String::new();
        merge_text(&mut text, "Включаю свет.");
        merge_text(&mut text, "Что-то ещё?");
        assert_eq!(text, "Включаю свет. Что-то ещё?");
    }

    #[test]
    fn accepts_cumulative_fragments() {
        let mut text = String::new();
        merge_text(&mut text, "При");
        merge_text(&mut text, "Привет");
        merge_text(&mut text, "Привет, как дела?");
        assert_eq!(text, "Привет, как дела?");
    }

    #[test]
    fn ignores_duplicate_tail() {
        let mut text = "Готово.".to_owned();
        merge_text(&mut text, "Готово.");
        assert_eq!(text, "Готово.");
    }

    #[test]
    fn keeps_streamed_parts_for_per_part_tts() {
        let mut text = String::new();
        let mut parts = Vec::new();
        merge_piece(&mut text, &mut parts, "Включаю свет.");
        merge_piece(&mut text, &mut parts, "Что-то ещё?");
        assert_eq!(text, "Включаю свет. Что-то ещё?");
        assert_eq!(parts, ["Включаю свет.", "Что-то ещё?"]);
    }

    #[test]
    fn cumulative_pieces_replace_the_parts() {
        let mut text = String::new();
        let mut parts = Vec::new();
        merge_piece(&mut text, &mut parts, "При");
        merge_piece(&mut text, &mut parts, "Привет");
        assert_eq!(text, "Привет");
        assert_eq!(parts, ["Привет"]);
    }
}
