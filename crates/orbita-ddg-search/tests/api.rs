//! HTTP-layer tests: the SearXNG-compatible contract, error mapping, cache
//! and rate limiting. The engine is a scripted fake, so no network is used.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use orbita_ddg_search::clock::MockClock;
use orbita_ddg_search::engine::{EngineError, RawResult, SearchEngine};
use orbita_ddg_search::{AppState, Config, build_router};

struct FakeEngine {
    calls: AtomicUsize,
    script: Mutex<VecDeque<Result<Vec<RawResult>, EngineError>>>,
}

impl FakeEngine {
    fn new(script: Vec<Result<Vec<RawResult>, EngineError>>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            script: Mutex::new(script.into()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SearchEngine for FakeEngine {
    async fn search(&self, _query: &str, _limit: usize) -> Result<Vec<RawResult>, EngineError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .expect("script mutex")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()))
    }
}

fn result(title: &str, url: &str, content: &str) -> RawResult {
    RawResult {
        title: title.to_owned(),
        url: url.to_owned(),
        content: content.to_owned(),
    }
}

fn config(rate_limit_per_min: u32, max_results: usize) -> Config {
    Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        timeout: Duration::from_secs(1),
        max_results,
        cache_ttl: Duration::from_secs(60),
        cache_max: 16,
        rate_limit_per_min,
        kl: "wt-wt".to_owned(),
    }
}

fn router(config: &Config, engine: Arc<FakeEngine>, clock: Arc<MockClock>) -> Router {
    let engine: Arc<dyn SearchEngine> = engine;
    let state = Arc::new(AppState::with_clock(config, engine, clock));
    build_router(state)
}

async fn get(app: Router, uri: &str) -> Response {
    app.oneshot(
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request builds"),
    )
    .await
    .expect("router responds")
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body is JSON")
}

#[tokio::test]
async fn serves_the_searxng_result_contract() {
    let engine = FakeEngine::new(vec![Ok(vec![
        result("Первый", "https://a.example/one", "первый сниппет"),
        result("Второй", "https://b.example/two", "второй сниппет"),
    ])]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);

    let response = get(app, "/search?q=weather&format=json").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let results = body["results"].as_array().expect("results array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["title"], "Первый");
    assert_eq!(results[0]["url"], "https://a.example/one");
    assert_eq!(results[0]["content"], "первый сниппет");
}

#[tokio::test]
async fn missing_or_blank_query_is_400() {
    let engine = FakeEngine::new(vec![]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine.clone(), clock);

    for uri in [
        "/search?format=json",
        "/search?q=&format=json",
        "/search?q=%20%20&format=json",
    ] {
        let response = get(app.clone(), uri).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body_json(response).await["error"], "bad_request", "{uri}");
    }
    assert_eq!(engine.calls(), 0, "no upstream call for bad requests");
}

#[tokio::test]
async fn an_overlong_query_is_400_without_an_upstream_call() {
    let engine = FakeEngine::new(vec![]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine.clone(), clock);

    let long = "a".repeat(500);
    let response = get(app, &format!("/search?q={long}")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(response).await["error"], "bad_request");
    assert_eq!(engine.calls(), 0, "DDG never sees an overlong query");
}

#[tokio::test]
async fn challenge_maps_to_503() {
    let engine = FakeEngine::new(vec![Err(EngineError::Challenge)]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);
    let response = get(app, "/search?q=weather").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(response).await["error"], "challenge");
}

#[tokio::test]
async fn blocked_maps_to_503() {
    let engine = FakeEngine::new(vec![Err(EngineError::Blocked("HTTP 429".to_owned()))]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);
    let response = get(app, "/search?q=weather").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(response).await["error"], "blocked");
}

#[tokio::test]
async fn upstream_failure_maps_to_502() {
    let engine = FakeEngine::new(vec![Err(EngineError::Upstream("timeout".to_owned()))]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);
    let response = get(app, "/search?q=weather").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(response).await["error"], "upstream");
}

#[tokio::test]
async fn an_identical_query_is_served_from_the_cache() {
    let engine = FakeEngine::new(vec![Ok(vec![result(
        "Первый",
        "https://a.example",
        "сниппет",
    )])]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine.clone(), clock);

    let first = get(app.clone(), "/search?q=weather+in+moscow").await;
    assert_eq!(first.status(), StatusCode::OK);
    // Extra whitespace normalizes to the same cache key.
    let second = get(app.clone(), "/search?q=weather++in++moscow").await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(body_json(second).await["results"][0]["title"], "Первый");
    assert_eq!(
        engine.calls(),
        1,
        "second request must not reach the engine"
    );
}

#[tokio::test]
async fn the_requested_limit_truncates_results() {
    let engine = FakeEngine::new(vec![Ok(vec![
        result("1", "https://a.example/1", ""),
        result("2", "https://a.example/2", ""),
        result("3", "https://a.example/3", ""),
    ])]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);
    let response = get(app, "/search?q=weather&limit=2").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await["results"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn the_rate_limiter_refuses_with_429() {
    let engine = FakeEngine::new(vec![Ok(vec![result("1", "https://a.example", "")])]);
    let clock = Arc::new(MockClock::new(0));
    // One token: the first request spends it, the second must be refused.
    let app = router(&config(1, 10), engine.clone(), clock);

    let first = get(app.clone(), "/search?q=first").await;
    assert_eq!(first.status(), StatusCode::OK);
    let second = get(app.clone(), "/search?q=second").await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_json(second).await["error"], "rate_limited");
    assert_eq!(
        engine.calls(),
        1,
        "the refused request never reached the engine"
    );
}

#[tokio::test]
async fn empty_results_are_returned_and_not_cached() {
    let engine = FakeEngine::new(vec![Ok(Vec::new()), Ok(Vec::new())]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine.clone(), clock);

    for _ in 0..2 {
        let response = get(app.clone(), "/search?q=no+such+thing").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await["results"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }
    assert_eq!(engine.calls(), 2, "an empty page is not cached");
}

#[tokio::test]
async fn errors_are_not_cached() {
    let engine = FakeEngine::new(vec![
        Err(EngineError::Challenge),
        Ok(vec![result("Первый", "https://a.example", "сниппет")]),
    ]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine.clone(), clock);

    let first = get(app.clone(), "/search?q=weather").await;
    assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
    let second = get(app.clone(), "/search?q=weather").await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(engine.calls(), 2, "a failed search is not cached");
}

#[tokio::test]
async fn health_reports_ok() {
    let engine = FakeEngine::new(vec![]);
    let clock = Arc::new(MockClock::new(0));
    let app = router(&config(60, 10), engine, clock);
    let response = get(app, "/health").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "ddg-search");
}
