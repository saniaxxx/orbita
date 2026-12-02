//! The real MCP client against the home-MCP fake over streamable HTTP.

use orbita_home_mcp::{HomeServer, build_router};
use orbita_mcp_client::McpClient;
use serde_json::json;

async fn serve_home() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(HomeServer::new(false)))
            .await
            .unwrap();
    });
    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn lists_devices_and_runs_a_command_over_one_session() {
    let client = McpClient::new(serve_home().await, None);

    let devices = client
        .call("devices", json!({"room": "детская"}))
        .await
        .unwrap();
    let ids: Vec<&str> = devices
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|device| device["id"].as_str())
        .collect();
    assert_eq!(ids, ["light_kids"]);

    let result = client
        .call(
            "command",
            json!({
                "device_id": "light_kids",
                "capability": "on_off",
                "value": true,
                "request_id": "req-1",
            }),
        )
        .await
        .unwrap();
    assert_eq!(result["status"], "executed");
    assert_eq!(result["state"]["on_off"], true);

    // The session is reused, not re-negotiated per call.
    let all = client.call("devices", json!({})).await.unwrap();
    assert!(all.as_array().unwrap().len() > 1);
}

// The bearer token cannot be exercised from a loopback test: `orbita-mcp-http`
// trusts loopback callers on purpose. On the stand the adapter is on another
// host, so the token is required; a wrong token there fails the handshake and
// the turn falls through to the core.

#[tokio::test]
async fn reports_a_non_json_answer_instead_of_an_empty_value() {
    let client = McpClient::new(serve_home().await, None);
    // `state` answers "Ошибка: …" for an unknown device; an adapter must not
    // read that as an empty state.
    let error = client
        .call("state", json!({"device_id": "no_such_device"}))
        .await
        .expect_err("unknown device must fail");
    assert!(format!("{error:#}").contains("non-JSON"), "{error:#}");
}
