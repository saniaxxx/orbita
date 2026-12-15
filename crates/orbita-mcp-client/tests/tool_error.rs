//! A tool error or a malformed tool result is a completed server answer, not a
//! transport failure: the tool already ran and the call must not be repeated
//! on a fresh session (a duplicate command would toggle the same light twice).

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::Router;
use orbita_mcp_client::McpClient;
use rmcp::{
    ServerHandler,
    handler::server::router::tool::ToolRouter,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::json;

#[derive(Clone)]
struct FailingServer {
    tool_router: ToolRouter<Self>,
    fail_hits: Arc<AtomicUsize>,
    text_hits: Arc<AtomicUsize>,
}

#[tool_router(router = tool_router)]
impl FailingServer {
    #[tool(description = "Returns a tool-level error.")]
    pub async fn fail(&self) -> CallToolResult {
        self.fail_hits.fetch_add(1, Ordering::SeqCst);
        CallToolResult::error(vec![ContentBlock::text("boom")])
    }

    #[tool(description = "Returns non-JSON text.")]
    pub async fn text(&self) -> String {
        self.text_hits.fetch_add(1, Ordering::SeqCst);
        "не json".to_owned()
    }

    #[tool(description = "Answers immediately.")]
    pub async fn ping(&self) -> String {
        "pong".to_owned()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for FailingServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("failing-test", env!("CARGO_PKG_VERSION")),
        )
    }
}

async fn serve(fail_hits: Arc<AtomicUsize>, text_hits: Arc<AtomicUsize>) -> String {
    let server = FailingServer {
        tool_router: FailingServer::tool_router(),
        fail_hits,
        text_hits,
    };
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]);
    let service: StreamableHttpService<FailingServer, LocalSessionManager> =
        StreamableHttpService::new(
            {
                let server = server.clone();
                move || Ok(server.clone())
            },
            Default::default(),
            config,
        );
    let app = Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn tool_errors_and_bad_results_are_not_retried() {
    let fail_hits = Arc::new(AtomicUsize::new(0));
    let text_hits = Arc::new(AtomicUsize::new(0));
    let client = McpClient::new(serve(fail_hits.clone(), text_hits.clone()).await, None);

    let error = client
        .call_text("fail", json!({}))
        .await
        .expect_err("tool error must fail the call");
    assert!(format!("{error:#}").contains("failed: boom"), "{error:#}");
    assert_eq!(fail_hits.load(Ordering::SeqCst), 1, "no retry on is_error");

    let error = client
        .call("text", json!({}))
        .await
        .expect_err("non-JSON result must fail the call");
    assert!(format!("{error:#}").contains("non-JSON"), "{error:#}");
    assert_eq!(
        text_hits.load(Ordering::SeqCst),
        1,
        "no retry on bad result"
    );

    // A tool error does not poison the session.
    assert_eq!(client.call_text("ping", json!({})).await.unwrap(), "pong");
}
