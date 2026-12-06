//! End-to-end HTTP tests for the DuckDuckGo client. A local axum server plays
//! the upstream and returns the checked-in fixtures; no real DDG request is
//! made.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header},
    response::IntoResponse,
    routing::post,
};

use orbita_ddg_search::ddg::DdgEngine;
use orbita_ddg_search::engine::{EngineError, SearchEngine};

#[derive(Clone, Debug, Default)]
struct Captured {
    method: Option<Method>,
    referer: Option<String>,
    content_type: Option<String>,
    body: String,
}

#[derive(Clone)]
struct Upstream {
    status: StatusCode,
    body: String,
    delay: Option<Duration>,
    captured: Arc<Mutex<Captured>>,
}

async fn handle(
    State(upstream): State<Upstream>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    {
        let mut captured = upstream.captured.lock().expect("capture mutex");
        *captured = Captured {
            method: Some(method),
            referer: header_string(&headers, header::REFERER),
            content_type: header_string(&headers, header::CONTENT_TYPE),
            body: String::from_utf8_lossy(&body).into_owned(),
        };
    }
    if let Some(delay) = upstream.delay {
        tokio::time::sleep(delay).await;
    }
    (upstream.status, upstream.body)
}

fn header_string(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn serve(
    status: StatusCode,
    body: String,
    delay: Option<Duration>,
) -> (String, Arc<Mutex<Captured>>) {
    let captured = Arc::new(Mutex::new(Captured::default()));
    let upstream = Upstream {
        status,
        body,
        delay,
        captured: captured.clone(),
    };
    let app = Router::new()
        .route("/html/", post(handle))
        .with_state(upstream);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local upstream");
    let address = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve the fake upstream");
    });
    (format!("http://{address}/html/"), captured)
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture must exist")
}

fn engine(base_url: String, timeout: Duration) -> DdgEngine {
    DdgEngine::with_base_url(base_url, timeout, "wt-wt".to_owned()).expect("engine builds")
}

#[tokio::test]
async fn posts_the_browser_form_and_parses_the_fixture() {
    let (base_url, captured) = serve(StatusCode::OK, fixture("ddg_serp.html"), None).await;
    let engine = engine(base_url, Duration::from_secs(2));

    let results = engine
        .search("weather in moscow", 10)
        .await
        .expect("fixture is parsed");
    assert_eq!(results.len(), 3, "ads and duplicate URLs are skipped");
    assert_eq!(results[0].url, "https://example.com/page-one?a=1&b=2");
    assert_eq!(results[1].url, "https://news.example.org/story");
    assert_eq!(results[2].url, "https://example.net/quote?x=1&y=2");

    let captured = captured.lock().expect("capture mutex");
    assert_eq!(captured.method.as_ref(), Some(&Method::POST));
    assert_eq!(
        captured.referer.as_deref(),
        Some("https://html.duckduckgo.com/")
    );
    assert!(
        captured
            .content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"))
    );
    assert!(captured.body.contains("q=weather+in+moscow"));
    assert!(captured.body.contains("b="));
    assert!(captured.body.contains("kl=wt-wt"));
}

#[tokio::test]
async fn http_202_is_a_challenge() {
    let (base_url, _) = serve(StatusCode::ACCEPTED, fixture("ddg_challenge.html"), None).await;
    let engine = engine(base_url, Duration::from_secs(2));
    assert!(matches!(
        engine.search("weather", 10).await,
        Err(EngineError::Challenge)
    ));
}

#[tokio::test]
async fn a_challenge_body_with_status_200_is_a_challenge() {
    let (base_url, _) = serve(StatusCode::OK, fixture("ddg_challenge.html"), None).await;
    let engine = engine(base_url, Duration::from_secs(2));
    assert!(matches!(
        engine.search("weather", 10).await,
        Err(EngineError::Challenge)
    ));
}

#[tokio::test]
async fn http_403_and_429_are_blocked() {
    for status in [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
        let (base_url, _) = serve(status, fixture("ddg_serp.html"), None).await;
        let engine = engine(base_url, Duration::from_secs(2));
        assert!(
            matches!(
                engine.search("weather", 10).await,
                Err(EngineError::Blocked(_))
            ),
            "{status}"
        );
    }
}

#[tokio::test]
async fn http_303_is_an_empty_result_set() {
    let (base_url, _) = serve(StatusCode::SEE_OTHER, String::new(), None).await;
    let engine = engine(base_url, Duration::from_secs(2));
    assert_eq!(engine.search("no such thing", 10).await, Ok(Vec::new()));
}

#[tokio::test]
async fn an_unexpected_status_is_an_upstream_error() {
    let (base_url, _) = serve(StatusCode::INTERNAL_SERVER_ERROR, "boom".to_owned(), None).await;
    let engine = engine(base_url, Duration::from_secs(2));
    assert!(matches!(
        engine.search("weather", 10).await,
        Err(EngineError::Upstream(_))
    ));
}

#[tokio::test]
async fn a_timeout_is_an_upstream_error() {
    let (base_url, _) = serve(
        StatusCode::OK,
        fixture("ddg_serp.html"),
        Some(Duration::from_millis(300)),
    )
    .await;
    let engine = engine(base_url, Duration::from_millis(50));
    assert!(matches!(
        engine.search("weather", 10).await,
        Err(EngineError::Upstream(_))
    ));
}
