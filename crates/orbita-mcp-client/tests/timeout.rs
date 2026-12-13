//! A call that times out must not be repeated on a fresh session: the server
//! may still be running it, and the retry doubles the wait past the caller's
//! deadline (station turn, journal 12.12). The session is dropped instead, so
//! the next call reconnects.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::Router;
use orbita_mcp_client::McpClient;
use rmcp::{
    ServerHandler,
    handler::server::router::tool::ToolRouter,
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::json;

#[derive(Clone)]
struct SlowServer {
    tool_router: ToolRouter<Self>,
    hits: Arc<AtomicUsize>,
}

#[tool_router(router = tool_router)]
impl SlowServer {
    #[tool(description = "Sleeps longer than the client timeout.")]
    pub async fn slow(&self) -> String {
        self.hits.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(3)).await;
        "slow".to_owned()
    }

    #[tool(description = "Answers immediately.")]
    pub async fn ping(&self) -> String {
        "pong".to_owned()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SlowServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("slow-test", env!("CARGO_PKG_VERSION")))
    }
}

fn build_router(hits: Arc<AtomicUsize>) -> Router {
    let server = SlowServer {
        tool_router: SlowServer::tool_router(),
        hits,
    };
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    let service: StreamableHttpService<SlowServer, LocalSessionManager> =
        StreamableHttpService::new(
            {
                let server = server.clone();
                move || Ok(server.clone())
            },
            Default::default(),
            config,
        );
    Router::new().nest_service("/mcp", service)
}

async fn serve_slow(hits: Arc<AtomicUsize>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(hits)).await.unwrap();
    });
    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn a_timed_out_call_is_not_repeated() {
    let hits = Arc::new(AtomicUsize::new(0));
    let client = McpClient::new(serve_slow(hits.clone()).await, None)
        .with_timeout(Duration::from_millis(200));

    let started = Instant::now();
    let error = client
        .call_text("slow", json!({}))
        .await
        .expect_err("slow tool must time out");
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout must fail the call now, not after a second attempt"
    );

    // Give a hypothetical retry time to reach the server, then check the
    // tool ran exactly once.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The poisoned session was dropped: the next call reconnects and works.
    assert_eq!(client.call_text("ping", json!({})).await.unwrap(), "pong");
}
