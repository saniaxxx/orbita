//! Minimal `/turn` bridge for the station adapter.
//!
//! The response shape matches the voice-agent bridge: NDJSON lines with
//! `delta`, `done` and `timing`. The first version returns one delta after the
//! complete backend answer; sentence streaming can come later.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::config::Config;
use crate::llm::measure_once;

pub async fn run(config: Config, host: &str, port: u16) -> Result<()> {
    let state = Arc::new(config);
    let app = Router::new()
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/turn", post(turn))
        .route("/turn/", post(turn))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .with_context(|| format!("binding {host}:{port}"))?;
    tracing::info!(%host, port, "voice agent listening");
    axum::serve(listener, app)
        .await
        .context("serving the voice agent")
}

async fn health(State(config): State<Arc<Config>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "backend": "voice-agent",
        "model": config.model,
        "base_url": config.base_url,
        "stream": true,
    }))
}

async fn turn(State(config): State<Arc<Config>>, body: Bytes) -> Response {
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
    match measure_once(&config, &text).await {
        Ok(measurement) => {
            let mut output = String::new();
            output.push_str(&json!({"type": "delta", "text": measurement.text}).to_string());
            output.push('\n');
            output.push_str(
                &json!({"type": "done", "text": measurement.text, "session_id": session_key})
                    .to_string(),
            );
            output.push('\n');
            output.push_str(
                &json!({"type": "timing", "seconds": started.elapsed().as_secs_f64()}).to_string(),
            );
            output.push('\n');
            ndjson(output)
        }
        Err(error) => {
            let line = json!({"type": "error", "error": format!("{error:#}")}).to_string();
            ndjson(format!("{line}\n"))
        }
    }
}

fn ndjson(body: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .expect("static response headers are valid")
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}
