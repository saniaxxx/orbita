//! HTTP front end: `POST /turn` as NDJSON, `/health` and `/healthz`.
//!
//! The station adapter already speaks this contract, so the response shape and
//! status codes match the Python bridge exactly: 400 with `{"error": ...}` for
//! a bad request, 404 for unknown paths, and a 200 NDJSON stream otherwise.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::gateway::{BridgeError, Gateway, TurnEvent};

#[derive(Clone)]
pub struct AppState {
    pub gateway: Arc<Gateway>,
}

impl AppState {
    pub fn new(gateway: Arc<Gateway>) -> Self {
        Self { gateway }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/turn", post(turn))
        .route("/turn/", post(turn))
        .route("/health", get(health))
        .route("/healthz", get(health))
        .fallback(not_found)
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "backend": "hermes-gateway",
        "stream": true,
    }))
}

async fn turn(State(state): State<AppState>, body: Bytes) -> Response {
    let request: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => return bad_request(error.to_string()),
        }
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

    let (events, receiver) = mpsc::channel::<TurnEvent>(64);
    let started = Instant::now();
    let gateway = state.gateway.clone();
    tokio::spawn(async move {
        match gateway.run_turn(text, session_key, &events).await {
            Ok(()) => {
                let seconds = started.elapsed().as_secs_f64();
                let _ = events.send(TurnEvent::Timing(seconds)).await;
            }
            Err(BridgeError::Cancelled) => {}
            Err(error) => {
                // The error text is a protocol/diagnostic string: attach and
                // gateway errors are redacted, and the user's prompt is never
                // part of it. It is also the adapter's only failure signal.
                let _ = events.send(TurnEvent::Error(error.to_string())).await;
            }
        }
    });

    let body = Body::from_stream(stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|event| {
            (
                Ok::<Bytes, Infallible>(Bytes::from(event.to_ndjson())),
                receiver,
            )
        })
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .expect("static response headers are valid")
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response()
}
