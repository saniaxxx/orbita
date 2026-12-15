//! Minimal `/turn` bridge for the station adapter.
//!
//! The response is NDJSON streamed while the backend answers: one `delta` line
//! per content chunk, then `done` with the full text, then `timing`. The
//! adapter splits the first sentence out of the deltas and starts TTS without
//! waiting for the rest of the reply.

use std::{collections::HashMap, sync::Arc, time::Instant};

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::history::History;
use crate::llm::measure_streaming;

pub struct AppState {
    config: Config,
    history: tokio::sync::Mutex<History>,
    /// One turn at a time per session: a second phrase waits for the first
    /// LLM turn and its history record instead of interleaving.
    session_turns: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let history = History::new(
            config.context_tokens,
            config.max_tokens as usize,
            config.history_idle,
        );
        Self {
            config,
            history: tokio::sync::Mutex::new(history),
            session_turns: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn session_turn_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .session_turns
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Drop entries no turn holds or waits on; the map does not grow with
        // every rotating idle session key.
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(
            locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

pub async fn run(config: Config, host: &str, port: u16) -> Result<()> {
    let state = Arc::new(AppState::new(config));
    let app = Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/turn", post(turn))
        .route("/turn/", post(turn))
        .with_state(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .with_context(|| format!("binding {host}:{port}"))?;
    tracing::info!(%host, port, "voice agent listening");

    axum::serve(listener, app)
        .await
        .context("serving the voice agent")
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "backend": "voice-agent",
        "model": state.config.model,
        "base_url": state.config.base_url,
        "stream": true,
        "context_tokens": state.config.context_tokens,
    }))
}

async fn turn(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => return bad_request(error.to_string()),
    };
    let text = request
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if text.is_empty() {
        return bad_request("no text");
    }
    let session_key = request
        .get("session_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or("default")
        .to_owned();

    let started = Instant::now();
    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<String>();
    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();

    let delta_lines = line_tx.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(delta) = delta_rx.recv().await {
            let line = json!({"type": "delta", "text": delta}).to_string() + "\n";
            if delta_lines.send(line).is_err() {
                break;
            }
        }
    });

    let turn_lock = state.session_turn_lock(&session_key);

    tokio::spawn(async move {
        let _turn_guard = turn_lock.lock_owned().await;
        let history = {
            let mut history = state.history.lock().await;
            history.pairs(&session_key, &text, Instant::now())
        };
        let result = measure_streaming(&state.config, &text, &history, &delta_tx).await;
        drop(delta_tx);
        let _ = forwarder.await;
        let line = match result {
            Ok(measurement) => {
                let tokens = measurement
                    .prompt_tokens
                    .zip(measurement.completion_tokens)
                    .map(|(prompt, completion)| (prompt + completion) as usize);
                tracing::info!(
                    session = %session_key,
                    exchanges = history.len() + 1,
                    context_used = tokens.unwrap_or(0),
                    context_size = state.config.context_tokens,
                    ttft_ms = measurement.ttft_ms.unwrap_or(0.0) as u64,
                    total_ms = measurement.total_ms as u64,
                    "turn finished"
                );
                state.history.lock().await.record(
                    &session_key,
                    &text,
                    &measurement.text,
                    tokens,
                    Instant::now(),
                );
                let done =
                    json!({"type": "done", "text": measurement.text, "session_id": session_key})
                        .to_string();
                let timing = json!({"type": "timing", "seconds": started.elapsed().as_secs_f64()})
                    .to_string();
                format!("{done}\n{timing}\n")
            }
            Err(error) => {
                json!({"type": "error", "error": format!("{error:#}")}).to_string() + "\n"
            }
        };
        let _ = line_tx.send(line);
    });

    let body = stream::unfold(line_rx, |mut lines| async move {
        lines
            .recv()
            .await
            .map(|line| (Ok::<_, std::io::Error>(Bytes::from(line)), lines))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .expect("static response headers are valid")
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn test_config() -> Config {
        Config {
            base_url: "http://127.0.0.1:8091/v1".into(),
            model: "test".into(),
            api_key: None,
            max_tokens: 64,
            temperature: 0.0,
            system_prompt: String::new(),
            enable_thinking: false,
            context_tokens: 4096,
            history_idle: std::time::Duration::from_secs(300),
        }
    }

    #[tokio::test]
    async fn turns_of_one_session_are_serialized() {
        let state = Arc::new(AppState::new(test_config()));
        let first_lock = state.session_turn_lock("s");
        let guard = first_lock.lock_owned().await;

        let acquired = Arc::new(AtomicBool::new(false));
        let state_second = Arc::clone(&state);
        let acquired_second = Arc::clone(&acquired);
        let handle = tokio::spawn(async move {
            let lock = state_second.session_turn_lock("s");
            let _guard = lock.lock_owned().await;
            acquired_second.store(true, Ordering::SeqCst);
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!acquired.load(Ordering::SeqCst), "second turn must wait");

        let other = state.session_turn_lock("other");
        assert!(other.try_lock().is_ok(), "another session is not blocked");

        drop(guard);
        handle.await.unwrap();
        assert!(acquired.load(Ordering::SeqCst));
    }
}
