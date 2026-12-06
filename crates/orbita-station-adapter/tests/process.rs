//! End-to-end `/process` contract with a fake core, and the OpenClaw client
//! against a fake Gateway. The `prepare` map is the real one captured from
//! TS quasar.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::{Json, Router, http::HeaderMap, routing::post};
use futures_util::{SinkExt, StreamExt};
use orbita_contracts::{DeviceAction, InboundEvent};
use orbita_station_adapter::{
    AppState, Core, CoreTurn, CurtainFastPath, HomeFastPath, Identity, IntentClassifier, McpHome,
    NasBackend, NasConfig, NasConfirmations, NasController, OpenClawConfig, OpenClawCore,
    Prediction, Slot, build_router,
    home::{HomeCommandResult, HomeCommands, HomeDevice},
    schedule::{Commitment, Delivery, Notifier, Scheduler},
    server::{EMPTY_REPLY, FALLBACK_REPLY},
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct FakeCore {
    events: Mutex<Vec<InboundEvent>>,
    reply: Mutex<Option<CoreTurn>>,
}

#[async_trait]
impl Core for FakeCore {
    async fn turn(&self, event: &InboundEvent) -> Result<CoreTurn> {
        self.events.lock().unwrap().push(event.clone());
        match self.reply.lock().unwrap().clone() {
            Some(turn) => Ok(turn),
            None => bail!("core is down"),
        }
    }
}

/// Stand-in for the offline model in end-to-end tests: a handful of phrases
/// with the same labels the real model emits. The model artifact is 28 MB and
/// lives outside git, so the executor contract is tested with this stub; the
/// model itself is validated by live evaluation.
struct TestModel;

impl IntentClassifier for TestModel {
    fn classify(&self, text: &str) -> Result<Prediction> {
        Ok(rule_prediction(text))
    }
}

fn slot(label: &str, text: &str) -> Slot {
    Slot {
        label: label.into(),
        text: text.into(),
    }
}

fn area_after(text: &str) -> Option<Slot> {
    text.rsplit_once(" в ")
        .map(|(_, area)| slot("AREA", area.trim()))
}

fn rule_prediction(text: &str) -> Prediction {
    let lower = text.to_lowercase().replace('ё', "е");
    let prediction = |intent: &str, domain: &str, slots: Vec<Slot>| Prediction {
        intent: intent.into(),
        domain: domain.into(),
        confidence: 0.99,
        slots,
    };
    if let Some((_, duration)) = lower.rsplit_once(" на ")
        && lower.contains("таймер")
    {
        return prediction(
            "timer_start",
            "timer",
            vec![slot("DURATION", duration.trim())],
        );
    }
    if lower.contains("напомни") {
        return prediction("reminder", "reminder", Vec::new());
    }
    if lower.contains("громче") || lower.contains("громкость") || lower.contains("громко")
    {
        return prediction("station_volume", "station", Vec::new());
    }
    if lower.contains("свет") {
        let intent = if lower.contains("выключ") || lower.contains("погас") {
            "light_off"
        } else {
            "light_on"
        };
        let slots = area_after(&lower).into_iter().collect();
        return prediction(intent, "light", slots);
    }
    if lower.contains("штор") {
        let intent = if lower.contains("закрой") {
            "cover_close"
        } else if lower.contains("останов") {
            "cover_stop"
        } else {
            "cover_open"
        };
        let slots = area_after(&lower).into_iter().collect();
        return prediction(intent, "cover", slots);
    }
    if lower.contains("nas") {
        let intent = if lower.contains("включи") {
            "nas_on"
        } else if lower.contains("выключи") {
            "nas_off"
        } else {
            "nas_status"
        };
        return prediction(intent, "nas", Vec::new());
    }
    prediction("none", "none", Vec::new())
}

/// `AppState` with the stub classifier and no journal side effects.
fn test_state(core: Arc<dyn Core>, identity: Identity, core_name: &str) -> AppState {
    let mut state = AppState::new(core, identity, core_name);
    state.intent_model = Some(Arc::new(TestModel));
    state
}

fn prepare() -> Value {
    serde_json::from_str(include_str!("fixtures/prepare_station.json")).unwrap()
}

#[derive(Default)]
struct FakeScheduler {
    jobs: Mutex<Vec<Commitment>>,
}

#[async_trait]
impl Scheduler for FakeScheduler {
    async fn schedule(&self, commitment: &Commitment) -> Result<String> {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.push(commitment.clone());
        Ok(format!("job-{}", jobs.len()))
    }
}

#[derive(Default)]
struct FakeNotifier {
    pushes: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Notifier for FakeNotifier {
    async fn push(&self, device: &str, text: &str) -> Result<()> {
        self.pushes
            .lock()
            .unwrap()
            .push((device.to_owned(), text.to_owned()));
        Ok(())
    }
}

#[derive(Default)]
struct FakeHome {
    devices: Vec<HomeDevice>,
    calls: Mutex<Vec<(String, String, Value, String)>>,
}

#[async_trait]
impl HomeCommands for FakeHome {
    async fn devices(&self) -> Result<Vec<HomeDevice>> {
        Ok(self.devices.clone())
    }

    async fn command(
        &self,
        device_id: &str,
        capability: &str,
        value: Value,
        request_id: &str,
    ) -> Result<HomeCommandResult> {
        self.calls.lock().unwrap().push((
            device_id.to_owned(),
            capability.to_owned(),
            value,
            request_id.to_owned(),
        ));
        Ok(HomeCommandResult {
            status: "executed".into(),
            simulated: false,
            reason: None,
        })
    }
}

fn light(id: &str, room: &str) -> HomeDevice {
    HomeDevice {
        id: id.into(),
        room: room.into(),
        kind: "light".into(),
        aliases: Vec::new(),
        state: json!({"on_off": false}),
        writable: vec!["on_off".into()],
    }
}

fn curtain(id: &str, room: &str, alias: &str) -> HomeDevice {
    HomeDevice {
        id: id.into(),
        room: room.into(),
        kind: "curtain".into(),
        aliases: vec![alias.into()],
        state: json!({"position": 50}),
        writable: vec!["position".into(), "stop".into()],
    }
}

fn identity() -> Identity {
    Identity {
        rooms: vec![("duid-kids".into(), "детская".into())],
        ..Default::default()
    }
}

async fn serve_state(state: AppState) -> String {
    let state = Arc::new(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    format!("{addr}")
}

async fn serve(core: Arc<FakeCore>) -> String {
    let addr = serve_state(test_state(core, identity(), "fake")).await;
    format!("ws://{addr}/process")
}

async fn process(url: &str, prepare: Option<Value>, text: &str) -> Value {
    process_with(url, prepare, text, false).await
}

async fn process_with(url: &str, prepare: Option<Value>, text: &str, dry_run: bool) -> Value {
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    if let Some(functions) = prepare {
        let message = json!({"type": "prepare", "data": {"directiveFunctions": functions}});
        socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
    }
    let message = json!({"type": "process", "data": {
        "metadata": {"internal": {"deviceId": "duid-kids"}},
        "text": text,
        "dry_run": dry_run,
    }});
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("adapter reply timeout")
            .expect("adapter closed the socket")
            .expect("websocket error");
        if let Message::Text(text) = message {
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(value["type"], "partialResponse");
            assert_eq!(value["data"]["finished"], true);
            return value["data"].clone();
        }
    }
}

fn directive_names(data: &Value) -> Vec<String> {
    data["directives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|directive| directive["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn intents_run_locally_without_the_core() {
    let core = Arc::new(FakeCore::default());
    let url = serve(core.clone()).await;

    let louder = process(&url, Some(prepare()), "Алиса, сделай громче, пожалуйста").await;
    assert_eq!(louder["text"], "Делаю громче.");
    assert_eq!(
        directive_names(&louder),
        vec!["smart_speaker_set_sound_volume_louder"]
    );

    let level = process(&url, Some(prepare()), "громкость 4").await;
    assert_eq!(level["directives"][0]["arguments"], json!({"volume": 4}));

    let quiet = process(&url, Some(prepare()), "минимальная громкость").await;
    assert_eq!(quiet["directives"][0]["arguments"], json!({"volume": 1}));

    let timer = process(&url, Some(prepare()), "поставь таймер на две минуты").await;
    assert_eq!(timer["text"], "Таймер на 2 минуты.");
    assert_eq!(
        timer["directives"][0]["arguments"],
        json!({"durationSeconds": 120})
    );

    assert!(
        core.events.lock().unwrap().is_empty(),
        "core must not be called"
    );
}

async fn serve_home(core: Arc<FakeCore>, home: Arc<FakeHome>) -> String {
    let mut state = test_state(core, identity(), "fake");
    state.home = Some(Arc::new(HomeFastPath::new(
        home.clone(),
        Duration::from_secs(60),
    )));
    state.curtains = Some(Arc::new(CurtainFastPath::new(
        home,
        Duration::from_secs(60),
    )));
    let addr = serve_state(state).await;
    format!("ws://{addr}/process")
}

#[tokio::test]
async fn home_intent_runs_through_home_mcp_without_the_core() {
    let core = Arc::new(FakeCore::default());
    let home = Arc::new(FakeHome {
        devices: vec![light("light_kids", "детская")],
        calls: Mutex::new(Vec::new()),
    });
    let url = serve_home(core.clone(), home.clone()).await;

    let reply = process(&url, None, "включи свет в детской").await;
    assert_eq!(reply["text"], "Включаю свет.");
    assert!(reply["directives"].as_array().unwrap().is_empty());
    assert!(
        core.events.lock().unwrap().is_empty(),
        "core must not be called"
    );
    let calls = home.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "light_kids");
    assert_eq!(calls[0].1, "on_off");
    assert_eq!(calls[0].2, json!(true));
    assert!(!calls[0].3.is_empty(), "request_id is the idempotency key");
}

#[tokio::test]
async fn curtain_intent_opens_both_hall_motors_without_the_core() {
    let core = Arc::new(FakeCore::default());
    let home = Arc::new(FakeHome {
        devices: vec![
            curtain("dooya_0x0401", "зал", "левая штора в зале"),
            curtain("dooya_0x0402", "зал", "правая штора в зале"),
        ],
        calls: Mutex::new(Vec::new()),
    });
    let url = serve_home(core.clone(), home.clone()).await;

    let reply = process(&url, None, "открой шторы в зале").await;
    assert_eq!(reply["text"], "Открываю шторы.");
    assert!(
        core.events.lock().unwrap().is_empty(),
        "core must not be called"
    );
    let calls = home.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.1 == "position"));
    assert!(calls.iter().all(|call| call.2 == json!(100)));
    assert_ne!(calls[0].3, calls[1].3, "request ids must be per motor");
}

/// The whole fast path against the real home-MCP over streamable HTTP: intent
/// → device catalogue → command, with no fake in between except the home
/// backend itself.
#[tokio::test]
async fn home_intent_works_against_the_real_home_mcp() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            orbita_home_mcp::build_router(orbita_home_mcp::HomeServer::new(false)),
        )
        .await
        .unwrap();
    });

    let core = Arc::new(FakeCore::default());
    let mut state = test_state(core.clone(), identity(), "fake");
    state.home = Some(Arc::new(HomeFastPath::new(
        Arc::new(McpHome::new(format!("http://{addr}/mcp"), None)),
        Duration::from_secs(60),
    )));
    let url = format!("ws://{}/process", serve_state(state).await);

    let reply = process(&url, None, "включи свет в детской").await;
    assert_eq!(reply["text"], "Включаю свет.");
    assert!(core.events.lock().unwrap().is_empty());

    // The state really changed in home-MCP, not just in the reply.
    let client = orbita_mcp_client::McpClient::new(format!("http://{addr}/mcp"), None);
    let device = client
        .call("state", json!({"device_id": "light_kids"}))
        .await
        .unwrap();
    assert_eq!(device["state"]["on_off"], true);
}

#[tokio::test]
async fn home_intent_uses_the_room_of_the_station() {
    let core = Arc::new(FakeCore::default());
    let home = Arc::new(FakeHome {
        devices: vec![light("light_kids", "детская")],
        calls: Mutex::new(Vec::new()),
    });
    let url = serve_home(core, home.clone()).await;

    let reply = process(&url, None, "выключи свет").await;
    assert_eq!(reply["text"], "Выключаю свет.");
    assert_eq!(home.calls.lock().unwrap()[0].2, json!(false));
}

#[tokio::test]
async fn a_command_for_an_unknown_room_goes_to_the_core() {
    let core = Arc::new(FakeCore::default());
    let home = Arc::new(FakeHome {
        devices: vec![light("light_hall", "гостиная")],
        calls: Mutex::new(Vec::new()),
    });
    let url = serve_home(core.clone(), home.clone()).await;

    process(&url, None, "включи свет").await;
    assert_eq!(core.events.lock().unwrap().len(), 1);
    assert!(home.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dry_run_plans_and_does_nothing() {
    let core = Arc::new(FakeCore::default());
    let home = Arc::new(FakeHome {
        devices: vec![light("light_kids", "детская")],
        calls: Mutex::new(Vec::new()),
    });
    let url = serve_home(core.clone(), home.clone()).await;

    let planned = process_with(&url, None, "включи свет в детской", true).await;
    assert_eq!(planned["text"], "Проверка: включила бы свет.");
    assert!(planned["directives"].as_array().unwrap().is_empty());
    assert!(home.calls.lock().unwrap().is_empty());
    assert!(core.events.lock().unwrap().is_empty());

    let core_phrase = process_with(&url, None, "расскажи сказку", true).await;
    assert_eq!(core_phrase["text"], "Проверка: фраза ушла бы в ядро.");
    assert!(
        core.events.lock().unwrap().is_empty(),
        "a dry run must not call the core"
    );

    let timer = process_with(&url, None, "поставь таймер на 5 минут", true).await;
    assert_eq!(timer["text"], "Проверка: поставила бы напоминание.");
    assert!(timer["directives"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_follow_up_stays_in_the_same_core_session() {
    let core = Arc::new(FakeCore::default());
    *core.reply.lock().unwrap() = Some(CoreTurn {
        text: "Жили-были кот и пёс. Хочешь ещё сказку?".into(),
        actions: Vec::new(),
    });
    let url = serve(core.clone()).await;

    process(&url, Some(prepare()), "расскажи сказку").await;
    process(&url, Some(prepare()), "да").await;

    let events = core.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].session_key, events[1].session_key);
}

#[tokio::test]
async fn dialogue_goes_to_the_core_with_contract_capabilities() {
    let core = Arc::new(FakeCore::default());
    *core.reply.lock().unwrap() = Some(CoreTurn {
        text: "Привет! Чем помочь?".into(),
        actions: Vec::new(),
    });
    let url = serve(core.clone()).await;

    let data = process(&url, Some(prepare()), "Алиса, привет").await;
    assert_eq!(data["text"], "Привет! Чем помочь?");
    assert!(directive_names(&data).is_empty());

    let events = core.events.lock().unwrap();
    let event = &events[0];
    event.validate().unwrap();
    assert_eq!(event.text, "привет");
    assert_eq!(event.room.as_deref(), Some("детская"));
    assert!(event.session_key.starts_with("station:duid-kids:"));
    assert_eq!(
        event.capabilities.actions,
        vec!["set_volume", "step_volume", "set_timer"]
    );
}

#[tokio::test]
async fn core_device_actions_become_directives() {
    let core = Arc::new(FakeCore::default());
    *core.reply.lock().unwrap() = Some(CoreTurn {
        text: "Поставила таймер для чая.".into(),
        actions: vec![
            DeviceAction::SetTimer {
                seconds: 180,
                label: Some("чай".into()),
            },
            // Not offered by the station: dropped, not forwarded.
            DeviceAction::ShowText { text: "x".into() },
        ],
    });
    let url = serve(core).await;

    let data = process(
        &url,
        Some(prepare()),
        "поставь что-нибудь для чая на три минутки",
    )
    .await;
    assert_eq!(directive_names(&data), vec!["smart_speaker_timer_set"]);
    assert_eq!(
        data["directives"][0]["arguments"],
        json!({"durationSeconds": 180})
    );
}

#[tokio::test]
async fn without_prepare_intents_fall_through_and_errors_degrade() {
    let core = Arc::new(FakeCore::default());
    let url = serve(core.clone()).await;

    // No functions offered: the station cannot change volume, so the core
    // decides (here it is down) and the user hears the fallback phrase.
    let data = process(&url, None, "громче").await;
    assert_eq!(data["text"], FALLBACK_REPLY);
    assert!(directive_names(&data).is_empty());
    assert!(
        core.events.lock().unwrap()[0]
            .capabilities
            .actions
            .is_empty()
    );

    let empty = process(&url, Some(prepare()), "  ").await;
    assert_eq!(empty["text"], EMPTY_REPLY);
    assert_eq!(core.events.lock().unwrap().len(), 1);
}

// --- Time commitments (D-26) -------------------------------------------------

#[tokio::test]
async fn reminders_and_timers_go_to_the_core_scheduler() {
    let core = Arc::new(FakeCore::default());
    let scheduler = Arc::new(FakeScheduler::default());
    let mut state = test_state(core.clone(), identity(), "fake");
    state.scheduler = Some(scheduler.clone());
    let url = format!("ws://{}/process", serve_state(state).await);

    let timer = process(&url, Some(prepare()), "поставь таймер на две минуты").await;
    assert_eq!(timer["text"], "Таймер на 2 минуты.");
    assert!(
        directive_names(&timer).is_empty(),
        "no native station timer"
    );

    let reminder = process(
        &url,
        Some(prepare()),
        "Алиса, напомни через 20 минут выключить духовку",
    )
    .await;
    assert_eq!(
        reminder["text"],
        "Напомню через 20 минут. выключить духовку."
    );

    // Telegram asked but not connected: delivered here, and the user is told.
    let telegram = process(
        &url,
        Some(prepare()),
        "напомни через час в телеграм купить хлеб",
    )
    .await;
    assert!(
        telegram["text"]
            .as_str()
            .unwrap()
            .starts_with("Телеграм пока не подключён")
    );

    let jobs = scheduler.jobs.lock().unwrap();
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[0].text, "Таймер на 2 минуты истёк.");
    assert_eq!(jobs[1].text, "Напоминание: выключить духовку");
    assert_eq!(jobs[2].text, "Напоминание: купить хлеб");
    for job in jobs.iter() {
        assert_eq!(
            job.delivery,
            Delivery::Station {
                device: "duid-kids".into()
            }
        );
    }
    assert!(
        core.events.lock().unwrap().is_empty(),
        "no LLM for commitments"
    );
}

#[tokio::test]
async fn telegram_reminders_are_announced_when_connected() {
    let scheduler = Arc::new(FakeScheduler::default());
    let mut state = test_state(Arc::new(FakeCore::default()), identity(), "fake");
    state.scheduler = Some(scheduler.clone());
    state.telegram_chat = Some("42".into());
    let url = format!("ws://{}/process", serve_state(state).await);

    let data = process(
        &url,
        None,
        "напомни в телеграм через 5 минут позвонить маме",
    )
    .await;
    assert_eq!(data["text"], "Напомню через 5 минут. позвонить маме.");
    let jobs = scheduler.jobs.lock().unwrap();
    assert_eq!(
        jobs[0].delivery,
        Delivery::Telegram {
            chat_id: "42".into()
        }
    );
}

#[tokio::test]
async fn outbound_requires_the_key_and_pushes_the_summary() {
    let notifier = Arc::new(FakeNotifier::default());
    let mut state = test_state(Arc::new(FakeCore::default()), identity(), "fake");
    state.notifier = Some(notifier.clone());
    state.outbound_key = Some("secret".into());
    let base = format!("http://{}", serve_state(state).await);
    let client = reqwest::Client::new();
    let body = json!({"jobId": "j1", "action": "finished", "status": "ok",
        "summary": "Напоминание: проверить чай"});

    let wrong = client
        .post(format!("{base}/outbound?device=duid-kids&key=nope"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 403);
    assert!(notifier.pushes.lock().unwrap().is_empty());

    let right = client
        .post(format!("{base}/outbound?device=duid-kids&key=secret"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(right.status(), 200);
    assert_eq!(
        notifier.pushes.lock().unwrap().as_slice(),
        &[(
            "duid-kids".to_owned(),
            "Напоминание: проверить чай".to_owned()
        )]
    );
}

// --- OpenClaw client against a fake Gateway ---------------------------------

#[derive(Default)]
struct Gateway {
    requests: Mutex<Vec<(HeaderMap, Value)>>,
}

async fn fake_gateway(gateway: Arc<Gateway>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let gateway = gateway.clone();
            async move {
                let round = {
                    let mut requests = gateway.requests.lock().unwrap();
                    requests.push((headers, body));
                    requests.len()
                };
                Json(if round == 1 {
                    json!({"choices": [{"finish_reason": "tool_calls", "message": {
                        "role": "assistant", "content": "",
                        "tool_calls": [{"id": "call_1", "type": "function", "function": {
                            "name": "reminder_create",
                            "arguments": "{\"in_seconds\": 300, \"text\": \"достать пиццу\"}"
                        }}]
                    }}]})
                } else {
                    json!({"choices": [{"finish_reason": "stop", "message": {
                        "role": "assistant", "content": "Напомню через пять минут."
                    }}]})
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn openclaw_client_tools_round_trip() {
    let gateway = Arc::new(Gateway::default());
    let base_url = fake_gateway(gateway.clone()).await;
    let scheduler = Arc::new(FakeScheduler::default());
    let core = OpenClawCore::new(OpenClawConfig {
        base_url,
        token: "secret".into(),
        model: "openclaw/default".into(),
        timeout: Duration::from_secs(5),
        max_tool_rounds: 2,
    })
    .unwrap()
    .with_scheduler(scheduler.clone(), None);

    let identity = Identity::default();
    let functions = orbita_station_adapter::StationFunctions::from_prepare(&prepare()).unwrap();
    let event = orbita_station_adapter::server::inbound_event(
        &identity,
        &functions,
        "duid-1",
        "через пять минуток скажи достать пиццу",
        false,
    );
    let started = chrono::Utc::now();
    let turn = core.turn(&event).await.unwrap();
    assert_eq!(turn.text, "Напомню через пять минут.");
    assert!(turn.actions.is_empty());

    let jobs = scheduler.jobs.lock().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].text, "Напоминание: достать пиццу");
    assert_eq!(
        jobs[0].delivery,
        Delivery::Station {
            device: "duid-1".into()
        }
    );
    let delay = (jobs[0].due_at - started).num_seconds();
    assert!((299..=301).contains(&delay), "due in ~300 s, got {delay}");

    let requests = gateway.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let (headers, first) = &requests[0];
    assert_eq!(headers["authorization"], "Bearer secret");
    assert!(
        headers["x-openclaw-session-key"]
            .to_str()
            .unwrap()
            .starts_with("station:duid-1:")
    );
    assert_eq!(first["model"], "openclaw/default");
    // Voice turns carry the spoken-style instructions first.
    assert_eq!(first["messages"][0]["role"], "system");
    assert_eq!(first["messages"][1]["role"], "user");
    let tools: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    // D-26: no volume tools; the only client tool is the scheduler.
    assert_eq!(tools, vec!["reminder_create"]);
    // The follow-up answers the client tool call so the agent can finish.
    let (_, second) = &requests[1];
    let messages = second["messages"].as_array().unwrap();
    let tool_message = messages.last().unwrap();
    assert_eq!(tool_message["role"], "tool");
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert!(tool_message["content"].as_str().unwrap().starts_with("ok:"));
}

// --- Streaming (D-19) ---------------------------------------------------------

/// A core that says its first sentence early, then finishes later.
struct StreamingCore {
    first: &'static str,
    full: &'static str,
}

#[async_trait]
impl Core for StreamingCore {
    async fn turn(&self, _event: &InboundEvent) -> Result<CoreTurn> {
        Ok(CoreTurn {
            text: self.full.into(),
            actions: Vec::new(),
        })
    }

    async fn turn_streaming(
        &self,
        _event: &InboundEvent,
        first: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Result<CoreTurn> {
        first.send(self.first.into()).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.turn(_event).await
    }
}

/// All `partialResponse` messages of one utterance, up to the finished one.
async fn process_all(url: &str, text: &str) -> Vec<(Value, Duration)> {
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let message = json!({"type": "process", "data": {
        "metadata": {"internal": {"deviceId": "duid-kids"}}, "text": text,
    }});
    let started = std::time::Instant::now();
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("adapter reply timeout")
            .expect("adapter closed the socket")
            .expect("websocket error");
        if let Message::Text(text) = message {
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(value["type"], "partialResponse");
            let finished = value["data"]["finished"] == true;
            out.push((value["data"].clone(), started.elapsed()));
            if finished {
                return out;
            }
        }
    }
}

#[tokio::test]
async fn streamed_core_reply_sends_the_first_sentence_early() {
    let core = Arc::new(StreamingCore {
        first: "Я голосовой ассистент на колонке.",
        full: "Я голосовой ассистент на колонке. Умею **искать** и включать мультики.",
    });
    let mut state = test_state(core, identity(), "fake");
    state.stream_replies = true;
    let url = format!("ws://{}/process", serve_state(state).await);
    let parts = process_all(&url, "Алиса, ты кто?").await;
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(parts[0].0["finished"], false);
    assert_eq!(parts[0].0["text"], "Я голосовой ассистент на колонке.");
    assert!(parts[0].0.get("shouldListen").is_none());
    // The first part does not wait for the core to finish.
    assert!(parts[0].1 < Duration::from_millis(120), "{:?}", parts[0].1);
    assert_eq!(parts[1].0["finished"], true);
    assert_eq!(parts[1].0["shouldListen"], false);
    // Only the rest, without markup, and nothing repeated.
    assert_eq!(parts[1].0["text"], "Умею искать и включать мультики.");
}

#[tokio::test]
async fn without_streaming_the_reply_is_one_message() {
    let core = Arc::new(StreamingCore {
        first: "Я голосовой ассистент на колонке.",
        full: "Я голосовой ассистент на колонке. Умею искать.",
    });
    let url = format!(
        "ws://{}/process",
        serve_state(test_state(core, identity(), "fake")).await
    );
    let parts = process_all(&url, "ты кто?").await;
    assert_eq!(parts.len(), 1);
    assert_eq!(
        parts[0].0["text"],
        "Я голосовой ассистент на колонке. Умею искать."
    );
}

#[tokio::test]
async fn intents_are_never_streamed() {
    let core = Arc::new(StreamingCore {
        first: "не должно прозвучать",
        full: "не должно прозвучать",
    });
    let mut state = test_state(core, identity(), "fake");
    state.stream_replies = true;
    let url = format!("ws://{}/process", serve_state(state).await);
    let (mut socket, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    for message in [
        json!({"type": "prepare", "data": {"directiveFunctions": prepare()}}),
        json!({"type": "process", "data": {"metadata": {"internal": {}}, "text": "сделай громче"}}),
    ] {
        socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
    }
    let first = loop {
        if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
            break serde_json::from_str::<Value>(text.as_str()).unwrap();
        }
    };
    assert_eq!(first["data"]["finished"], true);
    assert_eq!(
        directive_names(&first["data"]),
        vec!["smart_speaker_set_sound_volume_louder"]
    );
}

/// A Gateway that streams SSE: round 1 a client tool call, round 2 text.
async fn streaming_gateway(rounds: Arc<Mutex<Vec<Value>>>) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let rounds = rounds.clone();
            async move {
                assert_eq!(body["stream"], true);
                let round = {
                    let mut rounds = rounds.lock().unwrap();
                    rounds.push(body);
                    rounds.len()
                };
                let chunk = |delta: Value, finish: Value| {
                    format!(
                        "data: {}\n\n",
                        json!({"object": "chat.completion.chunk",
                               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                    )
                };
                let mut sse = chunk(json!({"role": "assistant"}), Value::Null);
                if round == 1 {
                    sse += &chunk(
                        json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                "function": {"name": "reminder_create", "arguments": ""}}]}),
                        Value::Null,
                    );
                    sse += &chunk(
                        json!({"tool_calls": [{"index": 0, "function": {
                            "arguments": "{\"in_seconds\": 60, \"text\": \"чай\"}"}}]}),
                        Value::Null,
                    );
                    sse += &chunk(json!({}), json!("tool_calls"));
                } else {
                    for token in [
                        "Поставила",
                        " напоминание",
                        " через",
                        " минуту.",
                        " Не",
                        " забудь",
                        " про",
                        " чай.",
                    ] {
                        sse += &chunk(json!({"content": token}), Value::Null);
                    }
                    sse += &chunk(json!({}), json!("stop"));
                }
                sse += "data: [DONE]\n\n";
                ([("content-type", "text/event-stream")], sse)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn openclaw_streaming_parses_sse_with_client_tools() {
    let rounds = Arc::new(Mutex::new(Vec::new()));
    let scheduler = Arc::new(FakeScheduler::default());
    let core = OpenClawCore::new(OpenClawConfig {
        base_url: streaming_gateway(rounds.clone()).await,
        token: "secret".into(),
        model: "openclaw/default".into(),
        timeout: Duration::from_secs(5),
        max_tool_rounds: 2,
    })
    .unwrap()
    .with_scheduler(scheduler.clone(), None);
    let functions = orbita_station_adapter::StationFunctions::from_prepare(&prepare()).unwrap();
    let event = orbita_station_adapter::server::inbound_event(
        &Identity::default(),
        &functions,
        "duid-1",
        "напомни про чай через минуту",
        false,
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let turn = core.turn_streaming(&event, tx).await.unwrap();
    assert_eq!(
        turn.text,
        "Поставила напоминание через минуту. Не забудь про чай."
    );
    assert_eq!(
        rx.recv().await.as_deref(),
        Some("Поставила напоминание через минуту.")
    );
    assert_eq!(rx.recv().await, None);
    assert_eq!(scheduler.jobs.lock().unwrap().len(), 1);
    let rounds = rounds.lock().unwrap();
    assert_eq!(rounds.len(), 2);
    let tool_message = rounds[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(tool_message["role"], "tool");
    assert_eq!(tool_message["tool_call_id"], "call_1");
}

#[tokio::test]
async fn a_closing_question_keeps_the_dialog_open_for_the_answer() {
    let core = Arc::new(FakeCore::default());
    *core.reply.lock().unwrap() = Some(CoreTurn {
        text: "Жил-был кот. Хочешь ещё сказку?".into(),
        actions: Vec::new(),
    });
    let url = serve(core.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let mut replies = Vec::new();
    for text in ["расскажи сказку", "да, давай"] {
        let message = json!({"type": "process", "data": {
            "metadata": {"internal": {"deviceId": "duid-kids"}}, "text": text,
        }});
        socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
        let reply = loop {
            let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .expect("adapter reply timeout")
                .expect("adapter closed the socket")
                .expect("websocket error");
            if let Message::Text(text) = message {
                break serde_json::from_str::<Value>(text.as_str()).unwrap();
            }
        };
        replies.push(reply);
    }
    assert_eq!(replies[0]["data"]["shouldListen"], true);
    assert_eq!(replies[1]["data"]["finished"], true);
    // The answer reached the core on the same processor connection.
    let events = core.events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].text, "да, давай");
}

// --- NAS voice control -------------------------------------------------------

#[derive(Default)]
struct FakeNas {
    online: AtomicBool,
    status_calls: AtomicUsize,
    wakes: AtomicUsize,
    shutdowns: AtomicUsize,
}

#[async_trait]
impl NasBackend for FakeNas {
    async fn status(&self) -> bool {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        self.online.load(Ordering::SeqCst)
    }

    async fn power_on(&self) -> Result<()> {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.online.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn power_off(&self) -> Result<()> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        self.online.store(false, Ordering::SeqCst);
        Ok(())
    }
}

async fn serve_nas(core: Arc<FakeCore>, nas: Arc<FakeNas>) -> String {
    let config = NasConfig::default();
    let mut state = test_state(core, identity(), "fake");
    state.nas_confirm = NasConfirmations::new(config.confirm_ttl);
    state.nas = Some(Arc::new(NasController::new(config, nas)));
    format!("ws://{}/process", serve_state(state).await)
}

#[tokio::test]
async fn nas_status_is_answered_without_the_core() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    let url = serve_nas(core.clone(), nas.clone()).await;

    nas.online.store(false, Ordering::SeqCst);
    let off = process(&url, None, "статус NAS").await;
    assert_eq!(off["text"], "NAS выключен.");

    nas.online.store(true, Ordering::SeqCst);
    let on = process(&url, None, "работает ли NAS").await;
    assert_eq!(on["text"], "NAS включён.");
    assert_eq!(nas.status_calls.load(Ordering::SeqCst), 2);
    assert!(
        core.events.lock().unwrap().is_empty(),
        "core must not be called"
    );
}

#[tokio::test]
async fn nas_status_accepts_the_asr_homophone() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    let url = serve_nas(core.clone(), nas.clone()).await;

    nas.online.store(false, Ordering::SeqCst);
    // ASR writes «нас» where the user said NAS; the adapter folds it back.
    let off = process(&url, None, "статус нас.").await;
    assert_eq!(off["text"], "NAS выключен.");
    assert!(core.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nas_power_on_sends_wake_on_lan() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    let url = serve_nas(core.clone(), nas.clone()).await;

    let reply = process(&url, None, "включи NAS").await;
    assert_eq!(reply["text"], "Включаю NAS, обычно около 20 секунд.");
    assert!(reply["directives"].as_array().unwrap().is_empty());
    assert_eq!(nas.wakes.load(Ordering::SeqCst), 1);
    assert!(nas.online.load(Ordering::SeqCst));
    assert!(core.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nas_power_off_needs_a_spoken_confirmation() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    nas.online.store(true, Ordering::SeqCst);
    let url = serve_nas(core.clone(), nas.clone()).await;

    let first = process(&url, None, "выключи NAS").await;
    assert_eq!(first["text"], "Выключить NAS? Скажи „да, выключи NAS“.");
    assert_eq!(first["shouldListen"], true);
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);

    let second = process(&url, None, "да, выключи NAS").await;
    assert_eq!(second["text"], "Выключаю NAS.");
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 1);
    assert!(!nas.online.load(Ordering::SeqCst));
    assert!(core.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nas_power_off_can_be_cancelled() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    nas.online.store(true, Ordering::SeqCst);
    let url = serve_nas(core.clone(), nas.clone()).await;

    process(&url, None, "выключи NAS").await;
    let cancelled = process(&url, None, "нет, не надо").await;
    assert_eq!(cancelled["text"], "Отменяю выключение NAS.");
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);

    // The armed confirmation is gone: a bare «да» reaches the core now.
    process(&url, None, "да").await;
    assert_eq!(core.events.lock().unwrap().len(), 1);
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn poweroff_of_an_already_off_nas_does_not_arm_anything() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    let url = serve_nas(core.clone(), nas.clone()).await;

    let reply = process(&url, None, "выключи NAS").await;
    assert_eq!(reply["text"], "NAS уже выключен.");
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);
    // Nothing was armed: «да» is not a poweroff.
    process(&url, None, "да").await;
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(core.events.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn nas_dry_run_plans_and_never_touches_the_backend() {
    let core = Arc::new(FakeCore::default());
    let nas = Arc::new(FakeNas::default());
    nas.online.store(true, Ordering::SeqCst);
    let url = serve_nas(core.clone(), nas.clone()).await;

    for (phrase, expected) in [
        ("включи NAS", "Проверка: отправила бы Wake-on-LAN для NAS."),
        (
            "выключи NAS",
            "Проверка: спросила бы подтверждение и выключила NAS.",
        ),
        ("статус NAS", "Проверка: проверила бы состояние NAS."),
    ] {
        let planned = process_with(&url, None, phrase, true).await;
        assert_eq!(planned["text"], expected, "{phrase}");
        assert!(planned["directives"].as_array().unwrap().is_empty());
    }
    assert_eq!(nas.status_calls.load(Ordering::SeqCst), 0);
    assert_eq!(nas.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);
    assert!(core.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn light_phrases_are_not_nas_intents() {
    let core = Arc::new(FakeCore::default());
    *core.reply.lock().unwrap() = Some(CoreTurn {
        text: "Свет включён.".into(),
        actions: Vec::new(),
    });
    let nas = Arc::new(FakeNas::default());
    let url = serve_nas(core.clone(), nas.clone()).await;

    for phrase in ["включи свет", "выключи свет в детской"] {
        let reply = process(&url, None, phrase).await;
        assert_eq!(reply["text"], "Свет включён.", "{phrase}");
    }
    assert_eq!(core.events.lock().unwrap().len(), 2);
    assert_eq!(nas.status_calls.load(Ordering::SeqCst), 0);
    assert_eq!(nas.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(nas.shutdowns.load(Ordering::SeqCst), 0);
}
