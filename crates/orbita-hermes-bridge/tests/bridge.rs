//! Offline contract tests: a fake Hermes gateway WebSocket plus a real HTTP
//! client against the bridge. No station or real Hermes process is involved.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::header::SEC_WEBSOCKET_PROTOCOL;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use orbita_hermes_bridge::{
    AppState, Attacher, BridgeError, Config, Gateway, GatewayInfo, ProcessAttacher, build_router,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Fake Hermes gateway
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeConfig {
    session_id: String,
    deltas: Vec<String>,
    final_text: Option<String>,
    emit_error: bool,
    /// Close the socket once this many deltas have been sent.
    close_after_deltas: Option<usize>,
    /// Send a delta for an unrelated session first; the bridge must drop it.
    noise_session_id: Option<String>,
    delta_delay: Duration,
    /// Reject the first `session.resume` so the bridge falls back to create.
    fail_first_resume: bool,
    /// Close the socket right after `message.complete`: the connection the
    /// bridge keeps for the next turn is dead.
    close_after_complete: bool,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            session_id: "local-test-session".to_owned(),
            deltas: vec!["Сейчас ".to_owned(), "полдень.".to_owned()],
            final_text: None,
            emit_error: false,
            close_after_deltas: None,
            noise_session_id: None,
            delta_delay: Duration::ZERO,
            fail_first_resume: false,
            close_after_complete: false,
        }
    }
}

#[derive(Clone)]
struct FakeState {
    config: Arc<FakeConfig>,
    records: Arc<StdMutex<FakeRecords>>,
    resume_failed: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct FakeRecords {
    methods: Vec<String>,
    create_params: Vec<Value>,
    resume_params: Vec<Value>,
    submit_params: Vec<Value>,
    cancel_params: Vec<Value>,
    protocol_header: Option<String>,
    upgrades: usize,
    active_prompts: AtomicUsize,
    max_active_prompts: AtomicUsize,
}

enum Outgoing {
    Text(String),
    Close,
}

fn jsonrpc_result(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

fn jsonrpc_error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

fn event_frame(session_id: &str, kind: &str, text: Option<&str>, extra: Value) -> String {
    let mut params = json!({"type": kind, "session_id": session_id});
    if let Some(text) = text {
        params["payload"] = json!({"text": text});
    }
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            params[key] = value;
        }
    }
    json!({"jsonrpc": "2.0", "method": "event", "params": params}).to_string()
}

async fn fake_ws_upgrade(
    State(state): State<FakeState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> impl IntoResponse {
    state.records.lock().unwrap().upgrades += 1;
    state.records.lock().unwrap().protocol_header = headers
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    upgrade
        .protocols(["hermes-gateway-v1"])
        .on_upgrade(move |socket| fake_ws(socket, state))
}

async fn fake_ws(socket: WebSocket, state: FakeState) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Outgoing>();
    let writer = tokio::spawn(async move {
        while let Some(out) = out_rx.recv().await {
            let keep_going = match out {
                Outgoing::Text(text) => sink.send(Message::text(text)).await.is_ok(),
                Outgoing::Close => {
                    let _ = sink.send(Message::Close(None)).await;
                    false
                }
            };
            if !keep_going {
                break;
            }
        }
    });

    while let Some(Ok(message)) = stream.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
        state.records.lock().unwrap().methods.push(method.clone());

        match method.as_str() {
            "session.create" => {
                state.records.lock().unwrap().create_params.push(params);
                let _ = out_tx.send(Outgoing::Text(jsonrpc_result(
                    &id,
                    json!({"session_id": state.config.session_id}),
                )));
            }
            "session.resume" => {
                state.records.lock().unwrap().resume_params.push(params);
                let fail = state.config.fail_first_resume
                    && !state.resume_failed.swap(true, Ordering::SeqCst);
                let response = if fail {
                    jsonrpc_error(&id, -32000, "session not found")
                } else {
                    jsonrpc_result(
                        &id,
                        json!({"session_id": state.config.session_id, "resumed": true}),
                    )
                };
                let _ = out_tx.send(Outgoing::Text(response));
            }
            "prompt.submit" => {
                {
                    let mut records = state.records.lock().unwrap();
                    records.submit_params.push(params);
                    let active = records.active_prompts.fetch_add(1, Ordering::SeqCst) + 1;
                    records
                        .max_active_prompts
                        .fetch_max(active, Ordering::SeqCst);
                }
                let _ = out_tx.send(Outgoing::Text(jsonrpc_result(
                    &id,
                    json!({"admission_id": "adm-test", "status": "queued"}),
                )));
                spawn_events(
                    state.config.clone(),
                    state.config.session_id.clone(),
                    out_tx.clone(),
                    state.records.clone(),
                );
            }
            "prompt.cancel" => {
                state.records.lock().unwrap().cancel_params.push(params);
                let _ = out_tx.send(Outgoing::Text(jsonrpc_result(
                    &id,
                    json!({"status": "cancelled"}),
                )));
            }
            other => {
                let _ = out_tx.send(Outgoing::Text(jsonrpc_error(
                    &id,
                    -32601,
                    &format!("method not found: {other}"),
                )));
            }
        }
    }

    drop(out_tx);
    writer.abort();
}

struct ActivePrompt(Arc<StdMutex<FakeRecords>>);

impl Drop for ActivePrompt {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap()
            .active_prompts
            .fetch_sub(1, Ordering::SeqCst);
    }
}

fn spawn_events(
    config: Arc<FakeConfig>,
    session_id: String,
    out: mpsc::UnboundedSender<Outgoing>,
    records: Arc<StdMutex<FakeRecords>>,
) {
    tokio::spawn(async move {
        let _active = ActivePrompt(records);
        if config.emit_error {
            let _ = out.send(Outgoing::Text(event_frame(
                &session_id,
                "message.error",
                None,
                json!({"error": "boom"}),
            )));
            return;
        }
        if let Some(noise) = &config.noise_session_id {
            let _ = out.send(Outgoing::Text(event_frame(
                noise,
                "message.delta",
                Some("НЕ ДОЛЖНО БЫТЬ В ОТВЕТЕ"),
                json!({}),
            )));
        }
        for (index, delta) in config.deltas.iter().enumerate() {
            if config
                .close_after_deltas
                .is_some_and(|limit| index >= limit)
            {
                let _ = out.send(Outgoing::Close);
                return;
            }
            if !config.delta_delay.is_zero() {
                tokio::time::sleep(config.delta_delay).await;
            }
            let _ = out.send(Outgoing::Text(event_frame(
                &session_id,
                "message.delta",
                Some(delta),
                json!({}),
            )));
        }
        if config.close_after_deltas.is_some() {
            let _ = out.send(Outgoing::Close);
            return;
        }
        let final_text = config
            .final_text
            .clone()
            .unwrap_or_else(|| config.deltas.join(""));
        let _ = out.send(Outgoing::Text(event_frame(
            &session_id,
            "message.complete",
            Some(&final_text),
            json!({}),
        )));
        if config.close_after_complete {
            let _ = out.send(Outgoing::Close);
        }
    });
}

async fn spawn_fake(config: FakeConfig) -> (String, Arc<StdMutex<FakeRecords>>) {
    let records = Arc::new(StdMutex::new(FakeRecords::default()));
    let state = FakeState {
        config: Arc::new(config),
        records: records.clone(),
        resume_failed: Arc::new(AtomicBool::new(false)),
    };
    let app = Router::new()
        .route("/api/ws", get(fake_ws_upgrade))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{addr}/api/ws"), records)
}

// ---------------------------------------------------------------------------
// Bridge under test
// ---------------------------------------------------------------------------

struct StaticAttacher {
    info: GatewayInfo,
}

#[async_trait]
impl Attacher for StaticAttacher {
    async fn attach(&self) -> Result<GatewayInfo, BridgeError> {
        Ok(self.info.clone())
    }
}

fn gateway_info(url: String) -> GatewayInfo {
    GatewayInfo {
        url,
        protocols: vec![
            "hermes-gateway-v1".to_owned(),
            "hermes-gateway-ticket.test-ticket".to_owned(),
        ],
    }
}

fn test_config() -> Config {
    Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        hermes_bin: "/bin/false".to_owned(),
        hermes_home: "/tmp".to_owned(),
        hermes_path: "/bin:/usr/bin".to_owned(),
        attach_timeout: Duration::from_secs(5),
        open_timeout: Duration::from_secs(2),
        recv_timeout: Duration::from_secs(5),
    }
}

async fn spawn_bridge(config: Config, info: GatewayInfo) -> String {
    let config = Arc::new(config);
    let gateway = Arc::new(Gateway::new(config, Arc::new(StaticAttacher { info })));
    let app = build_router(AppState::new(gateway));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn bridge_with_fake(fake: FakeConfig) -> (String, Arc<StdMutex<FakeRecords>>) {
    let (url, records) = spawn_fake(fake).await;
    let base = spawn_bridge(test_config(), gateway_info(url)).await;
    (base, records)
}

async fn turn(client: &reqwest::Client, base: &str, text: &str, session_key: &str) -> Vec<Value> {
    let response = client
        .post(format!("{base}/turn"))
        .json(&json!({"text": text, "session_key": session_key}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    parse_ndjson(&response.text().await.unwrap())
}

fn parse_ndjson(body: &str) -> Vec<Value> {
    body.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

fn is_hex_32(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_is_ok_and_does_not_attach() {
    // The unreachable gateway URL proves /health never touches Hermes.
    let base = spawn_bridge(
        test_config(),
        gateway_info("ws://127.0.0.1:9/api/ws".to_owned()),
    )
    .await;
    let client = reqwest::Client::new();
    for path in ["/health", "/healthz"] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["backend"], "hermes-gateway");
        assert_eq!(value["stream"], true);
    }
}

#[tokio::test]
async fn turn_streams_delta_done_and_timing() {
    let (base, records) = bridge_with_fake(FakeConfig {
        noise_session_id: Some("another-session".to_owned()),
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let events = turn(&client, &base, "привет", "station:test").await;

    assert_eq!(types(&events), vec!["delta", "delta", "done", "timing"]);
    assert_eq!(events[0]["text"], "Сейчас ");
    assert_eq!(events[1]["text"], "полдень.");
    assert_eq!(events[2]["text"], "Сейчас полдень.");
    assert_eq!(events[2]["session_id"], "local-test-session");
    assert!(events[3]["seconds"].as_f64().unwrap() >= 0.0);

    let records = records.lock().unwrap();
    assert_eq!(records.methods, vec!["session.create", "prompt.submit"]);

    let protocol = records.protocol_header.as_deref().unwrap();
    assert!(protocol.contains("hermes-gateway-v1"));
    assert!(protocol.contains("hermes-gateway-ticket.test-ticket"));

    let created = &records.create_params[0];
    assert!(is_hex_32(&created["request_id"]));
    // A platform session: tools from the gateway config, more than one model
    // call per turn (search, then the answer).
    assert!(created.get("source").is_none());
    assert!(created.get("toolsets").is_none());
    assert!(created.get("max_turns").is_none());
    assert_eq!(created["reasoning"], "none");
    assert_eq!(created["client"]["name"], "orbita-voice");
    assert_eq!(created["client"]["version"], "0.1");

    let submitted = &records.submit_params[0];
    assert_eq!(submitted["session_id"], "local-test-session");
    assert_eq!(submitted["text"], "привет");
    assert!(is_hex_32(&submitted["submission_id"]));
}

#[tokio::test]
async fn complete_without_deltas_emits_final_text_once() {
    let (base, _records) = bridge_with_fake(FakeConfig {
        deltas: Vec::new(),
        final_text: Some("готовый ответ".to_owned()),
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let events = turn(&client, &base, "привет", "station:test").await;

    assert_eq!(types(&events), vec!["delta", "done", "timing"]);
    assert_eq!(events[0]["text"], "готовый ответ");
    assert_eq!(events[1]["text"], "готовый ответ");
    assert_eq!(events[1]["session_id"], "local-test-session");
}

#[tokio::test]
async fn second_turn_resumes_the_session_and_other_keys_create() {
    let (base, records) = bridge_with_fake(FakeConfig::default()).await;
    let client = reqwest::Client::new();

    let first = turn(&client, &base, "первый", "station:one").await;
    assert_eq!(types(&first), vec!["delta", "delta", "done", "timing"]);
    let second = turn(&client, &base, "второй", "station:one").await;
    assert_eq!(types(&second), vec!["delta", "delta", "done", "timing"]);
    let third = turn(&client, &base, "третий", "station:two").await;
    assert_eq!(types(&third), vec!["delta", "delta", "done", "timing"]);

    let records = records.lock().unwrap();
    assert_eq!(
        records.methods,
        vec![
            "session.create",
            "prompt.submit",
            "session.resume",
            "prompt.submit",
            "session.create",
            "prompt.submit",
        ]
    );
    assert_eq!(records.resume_params.len(), 1);
    assert_eq!(records.resume_params[0]["session_id"], "local-test-session");
}

#[tokio::test]
async fn turns_share_one_gateway_connection() {
    let (base, records) = bridge_with_fake(FakeConfig::default()).await;
    let client = reqwest::Client::new();
    for (text, key) in [
        ("один", "station:one"),
        ("два", "station:one"),
        ("три", "station:two"),
    ] {
        let events = turn(&client, &base, text, key).await;
        assert_eq!(types(&events), vec!["delta", "delta", "done", "timing"]);
    }
    assert_eq!(
        records.lock().unwrap().upgrades,
        1,
        "attach and connect once"
    );
}

#[tokio::test]
async fn a_dead_kept_connection_is_replaced_and_the_turn_retried() {
    let (base, records) = bridge_with_fake(FakeConfig {
        close_after_complete: true,
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let first = turn(&client, &base, "первый", "station:one").await;
    assert_eq!(types(&first), vec!["delta", "delta", "done", "timing"]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = turn(&client, &base, "второй", "station:one").await;
    assert_eq!(types(&second), vec!["delta", "delta", "done", "timing"]);
    let records = records.lock().unwrap();
    assert_eq!(records.upgrades, 2);
    assert_eq!(
        records.submit_params.len(),
        2,
        "the prompt is submitted once per turn"
    );
}

#[tokio::test]
async fn turns_are_serialized_across_session_keys() {
    let (base, records) = bridge_with_fake(FakeConfig {
        deltas: vec!["раз ".to_owned(), "два.".to_owned()],
        delta_delay: Duration::from_millis(100),
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();

    let (first, second) = tokio::join!(
        turn(&client, &base, "первый", "station:one"),
        turn(&client, &base, "второй", "station:two"),
    );
    assert_eq!(types(&first), vec!["delta", "delta", "done", "timing"]);
    assert_eq!(types(&second), vec!["delta", "delta", "done", "timing"]);

    let records = records.lock().unwrap();
    assert_eq!(records.max_active_prompts.load(Ordering::SeqCst), 1);
    assert_eq!(
        records
            .methods
            .iter()
            .filter(|method| method.as_str() == "prompt.submit")
            .count(),
        2
    );
}

#[tokio::test]
async fn resume_failure_falls_back_to_create() {
    let (base, records) = bridge_with_fake(FakeConfig {
        fail_first_resume: true,
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();

    turn(&client, &base, "первый", "station:test").await;
    turn(&client, &base, "второй", "station:test").await;

    let records = records.lock().unwrap();
    assert_eq!(
        records.methods,
        vec![
            "session.create",
            "prompt.submit",
            "session.resume",
            "session.create",
            "prompt.submit",
        ]
    );
}

#[tokio::test]
async fn gateway_error_becomes_an_error_line_without_timing() {
    let (base, _records) = bridge_with_fake(FakeConfig {
        emit_error: true,
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let events = turn(&client, &base, "привет", "station:test").await;

    assert_eq!(types(&events), vec!["error"]);
    let error = events[0]["error"].as_str().unwrap();
    assert!(error.contains("message.error"), "{error}");
    assert!(error.contains("boom"), "{error}");
}

#[tokio::test]
async fn gateway_disconnect_becomes_an_error_line() {
    let (base, _records) = bridge_with_fake(FakeConfig {
        deltas: vec![
            "начало".to_owned(),
            "середина".to_owned(),
            "конец".to_owned(),
        ],
        close_after_deltas: Some(1),
        delta_delay: Duration::from_millis(10),
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let events = turn(&client, &base, "привет", "station:test").await;

    assert_eq!(types(&events), vec!["delta", "error"]);
    assert_eq!(events[0]["text"], "начало");
    assert!(events[1]["error"].as_str().unwrap().contains("closed"));
}

#[tokio::test]
async fn client_disconnect_sends_prompt_cancel() {
    let (base, records) = bridge_with_fake(FakeConfig {
        deltas: (0..200).map(|index| format!("часть {index} ")).collect(),
        delta_delay: Duration::from_millis(20),
        ..FakeConfig::default()
    })
    .await;
    let client = reqwest::Client::new();
    let mut response = client
        .post(format!("{base}/turn"))
        .json(&json!({"text": "долгий ответ", "session_key": "station:test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Read the first streamed delta, then hang up like a timed-out adapter.
    let first = response.chunk().await.unwrap().expect("first chunk");
    assert!(!first.is_empty());
    drop(response);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let records = records.lock().unwrap();
            if let Some(params) = records.cancel_params.first() {
                assert_eq!(params["session_id"], "local-test-session");
                assert_eq!(params["admission_id"], "adm-test");
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "bridge did not send prompt.cancel after the client disconnected"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn bad_requests_match_the_python_bridge() {
    let base = spawn_bridge(
        test_config(),
        gateway_info("ws://127.0.0.1:9/api/ws".to_owned()),
    )
    .await;
    let client = reqwest::Client::new();

    let empty = client
        .post(format!("{base}/turn"))
        .json(&json!({"text": "  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    let value: Value = empty.json().await.unwrap();
    assert_eq!(value["error"], "no text");

    let missing = client
        .post(format!("{base}/turn"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

    let invalid = client
        .post(format!("{base}/turn"))
        .body("{")
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let unknown = client.get(format!("{base}/nope")).send().await.unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let value: Value = unknown.json().await.unwrap();
    assert_eq!(value["error"], "not found");
}

// ---------------------------------------------------------------------------
// Attach subprocess
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orbita-hermes-bridge-{tag}-{}",
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(unix)]
fn write_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn process_attach_uses_home_and_path_and_parses_protocols() {
    let dir = temp_dir("attach");
    let env_file = dir.join("env.txt");
    let script = write_script(
        &dir,
        "hermes",
        &format!(
            "#!/bin/sh\nprintf '%s|%s' \"$HOME\" \"$PATH\" > '{}'\nprintf '%s' '{{\"state\":\"ready\",\"url\":\"ws://127.0.0.1:9/api/ws\",\"protocols\":[\"hermes-gateway-v1\",\"hermes-gateway-ticket.t1\"]}}'\n",
            env_file.display()
        ),
    );
    let config = Config {
        hermes_bin: script.display().to_string(),
        hermes_home: dir.display().to_string(),
        hermes_path: "/bin:/usr/bin".to_owned(),
        ..test_config()
    };

    let info = ProcessAttacher::new(Arc::new(config))
        .attach()
        .await
        .unwrap();
    assert_eq!(info.url, "ws://127.0.0.1:9/api/ws");
    assert_eq!(
        info.protocols,
        vec![
            "hermes-gateway-v1".to_owned(),
            "hermes-gateway-ticket.t1".to_owned()
        ]
    );
    let env = std::fs::read_to_string(&env_file).unwrap();
    assert_eq!(
        env,
        format!("{}|/bin:/usr/bin", dir.display()),
        "attach must receive only the configured HOME/PATH"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[tokio::test]
async fn process_attach_failure_redacts_the_ticket() {
    let dir = temp_dir("attach-fail");
    let script = write_script(
        &dir,
        "hermes",
        "#!/bin/sh\necho '{\"ticket\":\"super-secret\",\"protocols\":[\"hermes-gateway-ticket.super-secret\"]}' >&2\nexit 3\n",
    );
    let config = Config {
        hermes_bin: script.display().to_string(),
        hermes_home: dir.display().to_string(),
        ..test_config()
    };

    let error = ProcessAttacher::new(Arc::new(config))
        .attach()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("failed"), "{error}");
    assert!(error.contains("<redacted>"), "{error}");
    assert!(!error.contains("super-secret"), "{error}");

    let _ = std::fs::remove_dir_all(dir);
}
