//! Minimal DuckDuckGo search API — a drop-in replacement for the SearXNG JSON
//! endpoint that `orbita-mcp-search` consumes.
//!
//! `GET /search?q=…&format=json` returns
//! `{"results":[{"title","url","content"}]}`; `GET /health` reports liveness.
//! A DDG bot challenge (`202`/captcha page) or refusal (`403`/`429`) surfaces
//! as 503 with a machine-readable `{"error":"challenge"|"blocked"}` body;
//! failures never retry and never try to defeat DuckDuckGo's controls. See
//! `README.md` for the limitations.

pub mod cache;
pub mod clock;
pub mod ddg;
pub mod engine;
pub mod parse;
pub mod ratelimit;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;

use crate::cache::TtlCache;
use crate::clock::{Clock, SystemClock};
use crate::ddg::DEFAULT_KL;
use crate::engine::{EngineError, RawResult, SearchEngine};
use crate::ratelimit::RateLimiter;

/// DuckDuckGo rejects queries of 500 characters or more.
const MAX_QUERY_CHARS: usize = 499;

/// Settings read from the environment.
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub timeout: Duration,
    pub max_results: usize,
    pub cache_ttl: Duration,
    pub cache_max: usize,
    pub rate_limit_per_min: u32,
    /// DuckDuckGo region code (`kl`), e.g. `ru-ru` or `wt-wt` (all regions).
    pub kl: String,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let timeout_secs: f64 = orbita_core::env_parse("SEARCH_TIMEOUT", 8.0)?;
        if !timeout_secs.is_finite() || timeout_secs <= 0.0 {
            return Err(format!(
                "SEARCH_TIMEOUT must be a positive number, got {timeout_secs}"
            ));
        }
        let max_results: usize = orbita_core::env_parse("MAX_RESULTS", 10)?;
        if max_results == 0 {
            return Err("MAX_RESULTS must be positive".to_owned());
        }
        let cache_ttl_secs: u64 = orbita_core::env_parse("CACHE_TTL_SECS", 300)?;
        if cache_ttl_secs == 0 {
            return Err("CACHE_TTL_SECS must be positive".to_owned());
        }
        let cache_max: usize = orbita_core::env_parse("CACHE_MAX_ENTRIES", 256)?;
        if cache_max == 0 {
            return Err("CACHE_MAX_ENTRIES must be positive".to_owned());
        }
        let rate_limit_per_min: u32 = orbita_core::env_parse("RATE_LIMIT_PER_MIN", 20)?;
        if rate_limit_per_min == 0 {
            return Err("RATE_LIMIT_PER_MIN must be positive".to_owned());
        }
        let kl = std::env::var("DDG_KL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_KL.to_owned());

        Ok(Self {
            host: orbita_core::env_or("HOST", "0.0.0.0"),
            port: orbita_core::env_parse("PORT", 8888)?,
            timeout: Duration::from_secs_f64(timeout_secs),
            max_results,
            cache_ttl: Duration::from_secs(cache_ttl_secs),
            cache_max,
            rate_limit_per_min,
            kl,
        })
    }
}

/// Shared state of the HTTP layer.
pub struct AppState {
    engine: Arc<dyn SearchEngine>,
    cache: TtlCache,
    limiter: RateLimiter,
    max_results: usize,
}

impl AppState {
    pub fn new(config: &Config, engine: Arc<dyn SearchEngine>) -> Self {
        Self::with_clock(config, engine, Arc::new(SystemClock))
    }

    /// Build state with an explicit clock (tests advance it to exercise the
    /// cache TTL and the rate-limit refill without sleeping).
    pub fn with_clock(
        config: &Config,
        engine: Arc<dyn SearchEngine>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            engine,
            cache: TtlCache::new(config.cache_ttl, config.cache_max, clock.clone()),
            limiter: RateLimiter::new(config.rate_limit_per_min, clock),
            max_results: config.max_results,
        }
    }
}

/// Query string of the SearXNG-compatible endpoint. `format` is accepted
/// for compatibility; the response is always JSON. Unknown SearXNG
/// parameters (`categories`, `pageno`, …) are ignored.
#[derive(Debug, Deserialize)]
struct SearchParams {
    q: Option<String>,
    #[serde(rename = "format")]
    #[allow(dead_code)]
    format: Option<String>,
    limit: Option<usize>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/search", get(search))
        .route("/health", get(health))
        .with_state(state)
}

async fn search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchParams>,
) -> Response {
    let started = Instant::now();
    let Some(query) = params
        .q
        .map(|query| query.trim().to_owned())
        .filter(|query| !query.is_empty())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the `q` query parameter is required",
        );
    };
    let query_len = query.chars().count();
    if query_len > MAX_QUERY_CHARS {
        return error_response(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "the query must be shorter than 500 characters (DuckDuckGo limit)",
        );
    }
    let limit = params
        .limit
        .unwrap_or(state.max_results)
        .clamp(1, state.max_results);
    let cache_key = normalize_query(&query);

    if let Some(results) = state.cache.get(&cache_key) {
        let served = results.len();
        tracing::info!(
            query_len,
            cache = "hit",
            results = served,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "search served from cache"
        );
        return results_response(results.into_iter().take(limit).collect());
    }

    if !state.limiter.try_acquire() {
        tracing::warn!(
            query_len,
            "local upstream rate limit reached; request not sent to DuckDuckGo"
        );
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "local rate limit reached; retry later",
        );
    }

    match state.engine.search(&query, state.max_results).await {
        Ok(results) => {
            if !results.is_empty() {
                state.cache.insert(&cache_key, results.clone());
            }
            let served = results.len();
            tracing::info!(
                query_len,
                cache = "miss",
                results = served,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "search completed"
            );
            results_response(results.into_iter().take(limit).collect())
        }
        Err(error) => {
            tracing::warn!(
                query_len,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = %error,
                "search failed"
            );
            match error {
                EngineError::Challenge => error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "challenge",
                    "DuckDuckGo issued a bot challenge (HTTP 202); the request was not retried",
                ),
                EngineError::Blocked(detail) => error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "blocked",
                    &format!(
                        "DuckDuckGo blocked the request ({detail}); the request was not retried"
                    ),
                ),
                EngineError::Upstream(detail) => error_response(
                    StatusCode::BAD_GATEWAY,
                    "upstream",
                    &format!("DuckDuckGo request failed: {detail}"),
                ),
            }
        }
    }
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "service": "ddg-search",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

fn results_response(results: Vec<RawResult>) -> Response {
    let results: Vec<serde_json::Value> = results
        .into_iter()
        .map(|result| {
            json!({
                "title": result.title,
                "url": result.url,
                "content": result.content,
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "results": results }))).into_response()
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": code,
            "message": message,
        })),
    )
        .into_response()
}

/// Cache key: whitespace-normalized query. DuckDuckGo treats extra whitespace
/// as the same query, so two spellings must share one cache entry.
fn normalize_query(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}
