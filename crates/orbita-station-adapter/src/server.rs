//! quasar-compatible `/process` WebSocket in front of the agent core.
//!
//! quasar opens one connection per utterance: `prepare` (offered station
//! functions), then `process` (recognised text). The adapter builds a contract
//! [`InboundEvent`], answers deterministic intents locally (D-25), sends
//! everything else to the core and renders device actions as directives. The
//! reply is one final `partialResponse`; with `stream_replies` (D-19) a core
//! reply may come as two: the first sentence (`finished: false`) as soon as it
//! is ready, then the rest. TS-quasar must run with `PROCESSOR_STREAMING=true`
//! to play them as one reply.

use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::Query,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use orbita_contracts::{CONTRACT_VERSION, DeviceAction, InboundEvent, InputKind};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::core::Core;
use orbita_intent_model::{IntentClassifier, Prediction};

use crate::curtain::{CurtainFastPath, CurtainOutcome};
use crate::home::{HomeFastPath, HomeOutcome};
use crate::journal::{self, IntentJournal};
use crate::nas::{self, Confirmation, NasConfirmations, NasController, NasIntent};
use crate::schedule::{Commitment, Notifier, Scheduler, choose_delivery, split_channel};
use crate::search::SearchFastPath;
use crate::sessions::StationSessions;
use crate::speech;
use crate::station::{Directive, StationFunctions, intent_action};
use crate::tv::{TvFastPath, TvIntent};

pub const FALLBACK_REPLY: &str = "Извини, не получилось.";
pub const EMPTY_REPLY: &str = "Я вас не расслышала. Повторите, пожалуйста.";
pub const WAKE_REPLY: &str = "Слушаю.";

#[derive(Debug, Clone)]
pub struct Identity {
    pub household: String,
    pub default_duid: Option<String>,
    /// duid → room, from configuration.
    pub rooms: Vec<(String, String)>,
    pub locale: String,
    pub timezone: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            household: "home".into(),
            default_duid: None,
            rooms: Vec::new(),
            locale: "ru-RU".into(),
            timezone: "Europe/Moscow".into(),
        }
    }
}

pub struct AppState {
    pub core: Arc<dyn Core>,
    pub identity: Identity,
    pub core_name: String,
    /// Core scheduler client (D-26); `None` keeps native station timers.
    pub scheduler: Option<Arc<dyn Scheduler>>,
    /// Push channel for deliveries arriving on `/outbound`.
    pub notifier: Option<Arc<dyn Notifier>>,
    /// Shared secret in the webhook URL; `/outbound` is closed without it.
    pub outbound_key: Option<String>,
    pub telegram_chat: Option<String>,
    /// Send the first sentence of a core reply early (D-19).
    pub stream_replies: bool,
    /// One core session per conversation, new after a pause.
    pub sessions: StationSessions,
    /// Fast path for common home commands (D-27); `None` disables it and
    /// every turn goes to the core.
    pub home: Option<Arc<HomeFastPath>>,
    /// Fast path for Dooya curtains; shares the home-MCP connection settings.
    pub curtains: Option<Arc<CurtainFastPath>>,
    /// Fast path for TV power and volume; `None` leaves TV phrases to the core.
    pub tv: Option<Arc<TvFastPath>>,
    /// Fast path for current-information questions through search MCP.
    pub search: Option<Arc<SearchFastPath>>,
    /// Voice control of the NAS; `None` leaves NAS phrases to the core.
    pub nas: Option<Arc<NasController>>,
    /// Armed «выключи NAS» confirmations by conversation (`session_key`).
    pub nas_confirm: NasConfirmations,
    /// Multi-head intent model; `None` sends every non-wake turn to the core.
    pub intent_model: Option<Arc<dyn IntentClassifier>>,
    /// Minimum softmax confidence before the model decides a turn.
    pub intent_threshold: f32,
    /// Append-only log of model misses and core fallbacks.
    pub journal: Option<Arc<IntentJournal>>,
}

impl AppState {
    pub fn new(core: Arc<dyn Core>, identity: Identity, core_name: impl Into<String>) -> Self {
        Self {
            core,
            identity,
            core_name: core_name.into(),
            scheduler: None,
            notifier: None,
            outbound_key: None,
            telegram_chat: None,
            stream_replies: false,
            sessions: StationSessions::default(),
            home: None,
            curtains: None,
            tv: None,
            search: None,
            nas: None,
            nas_confirm: NasConfirmations::default(),
            intent_model: None,
            intent_threshold: 0.50,
            journal: None,
        }
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/process", get(websocket))
        .route("/outbound", post(outbound))
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct OutboundQuery {
    device: String,
    #[serde(default)]
    key: String,
}

/// Delivery from the core scheduler (OpenClaw cron webhook): speak the job
/// summary on the station. 2xx tells the scheduler it was delivered.
async fn outbound(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OutboundQuery>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(expected) = state.outbound_key.as_deref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "outbound is not configured"})),
        );
    };
    if !constant_time_eq(expected.as_bytes(), query.key.as_bytes()) {
        warn!(device = %query.device, "outbound with a wrong key");
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"})));
    }
    let job = body.get("jobId").and_then(Value::as_str).unwrap_or("");
    let status = body.get("status").and_then(Value::as_str).unwrap_or("");
    let summary = body
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if status != "ok" || summary.is_empty() {
        warn!(%job, status, "outbound without a deliverable summary");
        return (StatusCode::OK, Json(json!({"delivered": false})));
    }
    let Some(notifier) = state.notifier.as_deref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "no push channel"})),
        );
    };
    match notifier.push(&query.device, summary).await {
        Ok(()) => {
            info!(%job, device = %query.device, text = summary, "outbound delivered");
            (StatusCode::OK, Json(json!({"delivered": true})))
        }
        Err(error) => {
            warn!(%job, device = %query.device, error = format!("{error:#}"), "outbound push failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error": "push failed"})),
            )
        }
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "station-adapter",
        "core": state.core_name,
        "contract_version": CONTRACT_VERSION,
    }))
}

async fn websocket(
    websocket: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    websocket.on_upgrade(move |socket| handle_socket(socket, state))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", content = "data")]
enum ClientMessage {
    #[serde(rename = "prepare")]
    Prepare {
        #[serde(default, rename = "directiveFunctions")]
        directive_functions: Value,
    },
    #[serde(rename = "process")]
    Process(ProcessData),
}

#[derive(Debug, Deserialize)]
struct ProcessData {
    #[serde(default)]
    metadata: Metadata,
    #[serde(default)]
    text: String,
    /// Plan the turn without side effects (D-29); quasar does not send it,
    /// tests, the simulator and the dashboard do.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Default, Deserialize)]
struct Metadata {
    #[serde(default)]
    internal: Value,
}

/// The outcome of one utterance, before it is rendered for quasar.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    /// What is left to say; after an early part only the rest of the reply.
    pub text: String,
    pub directives: Vec<Directive>,
    pub route: &'static str,
    /// When the first sentence went out early, its latency in ms.
    pub first_part_ms: Option<u64>,
    /// The reply ends with a question: the station keeps the dialog open and
    /// listens for the answer.
    pub should_listen: bool,
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    let mut functions = StationFunctions::default();
    while let Some(message) = socket.recv().await {
        let text = match message {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(error) => {
                warn!(%error, "adapter websocket receive failed");
                break;
            }
        };
        let parsed: ClientMessage = match serde_json::from_str(text.as_str()) {
            Ok(parsed) => parsed,
            Err(error) => {
                warn!(%error, "invalid /process message");
                continue;
            }
        };
        match parsed {
            ClientMessage::Prepare {
                directive_functions,
            } => match StationFunctions::from_prepare(&directive_functions) {
                Ok(parsed) => {
                    info!(functions = parsed.len(), "prepare");
                    functions = parsed;
                }
                Err(error) => warn!(%error, "prepare ignored"),
            },
            ClientMessage::Process(data) => {
                let duid = device_id(&data.metadata, state.identity.default_duid.as_deref());
                let (early_tx, mut early_rx) = mpsc::unbounded_channel();
                let early = state.stream_replies.then_some(early_tx);
                let turn = handle_turn(&state, &functions, &duid, &data.text, early, data.dry_run);
                tokio::pin!(turn);
                let mut early_open = true;
                let result = loop {
                    tokio::select! {
                        result = &mut turn => break result,
                        part = early_rx.recv(), if early_open => match part {
                            Some(part) => {
                                let response = json!({
                                    "type": "partialResponse",
                                    "data": {"directives": [], "text": part, "finished": false}
                                });
                                let _ = socket
                                    .send(Message::Text(response.to_string().into()))
                                    .await;
                            }
                            None => early_open = false,
                        },
                    }
                };
                let response = json!({
                    "type": "partialResponse",
                    "data": {
                        "directives": result.directives,
                        "text": result.text,
                        "finished": true,
                        "shouldListen": result.should_listen,
                    }
                });
                let _ = socket
                    .send(Message::Text(response.to_string().into()))
                    .await;
                if result.should_listen {
                    // quasar keeps this processor session for the answer
                    // and sends the next `process` on the same connection.
                    continue;
                }
                // Otherwise quasar opens a fresh connection per utterance.
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
    }
}

/// One utterance end to end: contract event → intent layer or core →
/// directives. Never fails; errors become the fallback phrase.
pub async fn handle_turn(
    state: &AppState,
    functions: &StationFunctions,
    duid: &str,
    text: &str,
    early: Option<mpsc::UnboundedSender<String>>,
    dry_run: bool,
) -> TurnResult {
    let session_key = state.sessions.begin(duid, chrono::Utc::now());
    let result = turn_in_session(state, functions, duid, text, early, session_key, dry_run).await;
    state
        .sessions
        .finish(duid, chrono::Utc::now(), &result.text);
    result
}

#[allow(clippy::too_many_arguments)]
async fn turn_in_session(
    state: &AppState,
    functions: &StationFunctions,
    duid: &str,
    text: &str,
    early: Option<mpsc::UnboundedSender<String>>,
    session_key: String,
    dry_run: bool,
) -> TurnResult {
    let started = Instant::now();
    let mut event = inbound_event(&state.identity, functions, duid, text, dry_run);
    event.session_key = session_key;
    if let Err(error) = event.validate() {
        warn!(%error, %duid, "invalid inbound event");
        return TurnResult {
            text: FALLBACK_REPLY.into(),
            directives: Vec::new(),
            route: "invalid",
            first_part_ms: None,
            should_listen: false,
        };
    }
    if event.text.is_empty() {
        // ASR produced nothing (cold start, noise): answer politely, as the
        // legacy agent does, instead of waking the core.
        let result = TurnResult {
            text: EMPTY_REPLY.into(),
            directives: Vec::new(),
            route: "empty",
            first_part_ms: None,
            should_listen: false,
        };
        log_turn(&event, &result, started);
        return result;
    }

    // A wake-only frame ("Алиса.") carries no request. Sending it to the LLM
    // wastes a slot and lets the model answer from stale context, e.g. claim
    // «Выключено.» after an earlier TV turn. Ask the user to repeat instead.
    if is_wake_only(&event.text) {
        let result = TurnResult {
            text: WAKE_REPLY.into(),
            directives: Vec::new(),
            route: "wake",
            first_part_ms: None,
            should_listen: true,
        };
        log_turn(&event, &result, started);
        return result;
    }

    // D-29: a dry run never reaches the core, the scheduler or a device.
    if event.dry_run {
        let result = dry_run_turn(state, functions, &event).await;
        log_turn(&event, &result, started);
        return result;
    }

    // An armed NAS poweroff owns the next yes/no before the model: «да» and
    // «нет, не надо» carry no intent the classifier could learn from.
    if state
        .nas_confirm
        .is_pending(&event.session_key, Instant::now())
        && let Some(result) = nas_turn(state, &event, false).await
    {
        log_turn(&event, &result, started);
        return result;
    }

    // Model-only routing: the multi-head model is the parser. A confident
    // prediction runs through the deterministic executor; everything else is
    // the core's job and is recorded in the miss journal. The regex fast
    // paths are not called here anymore.
    let result = match model_turn(state, functions, &event, false).await {
        Some(result) => result,
        None => core_turn(state, functions, &event, early, started).await,
    };
    log_turn(&event, &result, started);
    result
}

/// A core turn (Hermes/OpenClaw), including the streamed first sentence.
async fn core_turn(
    state: &AppState,
    functions: &StationFunctions,
    event: &InboundEvent,
    early: Option<mpsc::UnboundedSender<String>>,
    started: Instant,
) -> TurnResult {
    log_journal(state, event, "core_fallback", None, Some("core"));
    let (outcome, first) = match early {
        Some(early) => core_streaming(state, event, &early, started).await,
        None => (state.core.turn(event).await, None),
    };
    match outcome {
        Ok(turn) => {
            let directives = render(functions, &turn.actions);
            match &first {
                Some((part, ms)) => {
                    let rest = speech::remainder(&turn.text, part).unwrap_or_else(|| {
                        warn!(turn_id = %event.turn_id, "streamed reply does not start with the first part");
                        ""
                    });
                    TurnResult {
                        text: speech::spoken(rest),
                        directives,
                        route: "core",
                        first_part_ms: Some(*ms),
                        should_listen: speech::asks(&turn.text),
                    }
                }
                None => {
                    let text = speech::spoken(&turn.text);
                    let text = if text.is_empty() && directives.is_empty() {
                        FALLBACK_REPLY.to_owned()
                    } else {
                        text
                    };
                    TurnResult {
                        should_listen: speech::asks(&text),
                        text,
                        directives,
                        route: "core",
                        first_part_ms: None,
                    }
                }
            }
        }
        Err(error) => {
            warn!(error = format!("{error:#}"), turn_id = %event.turn_id, "core turn failed");
            TurnResult {
                // After an early part the station is already speaking; do
                // not append an apology to half a sentence.
                text: if first.is_some() {
                    String::new()
                } else {
                    FALLBACK_REPLY.into()
                },
                directives: Vec::new(),
                route: "core_error",
                first_part_ms: first.map(|(_, ms)| ms),
                should_listen: false,
            }
        }
    }
}

/// Model-only turn. The model picks the family/slots; execution still goes
/// through the deterministic executors. Low confidence/no executor returns
/// `None` and the caller sends the original text to the core.
///
/// `dry_run` follows the same route but every executor only plans; journal
/// entries are skipped because a dry run is not a miss.
async fn model_turn(
    state: &AppState,
    functions: &StationFunctions,
    event: &InboundEvent,
    dry_run: bool,
) -> Option<TurnResult> {
    let model = state.intent_model.as_ref()?;
    // Training data is lowercased with `ё` folded to `е`; keep inference in
    // the same alphabet ("статус NAS" and "статус nas" must agree).
    let normalized = normalize_for_model(&event.text);
    let prediction = match model.classify(&normalized) {
        Ok(prediction) => prediction,
        Err(error) => {
            warn!(error = format!("{error:#}"), "intent model failed");
            return None;
        }
    };
    info!(
        intent = %prediction.intent,
        domain = %prediction.domain,
        confidence = prediction.confidence,
        slots = ?prediction.slots,
        dry_run,
        "intent model"
    );
    if prediction.intent == "none" {
        if !dry_run {
            log_journal(state, event, "model_none", Some(&prediction), None);
        }
        return None;
    }
    if prediction.confidence < state.intent_threshold {
        if !dry_run {
            log_journal(state, event, "low_confidence", Some(&prediction), None);
        }
        return None;
    }
    let Some(canonical) = canonical_text(&prediction, &event.text) else {
        if !dry_run {
            log_journal(state, event, "no_canonical", Some(&prediction), None);
        }
        return None;
    };
    let mut local = event.clone();
    local.text = canonical;
    let domain = effective_domain(&prediction, &normalized);
    let result = match domain {
        "light" => home_turn(state, &local, dry_run).await,
        "cover" => curtain_turn(state, &local, dry_run).await,
        "tv" => tv_turn(state, &local, dry_run).await,
        "timer" | "reminder" if dry_run => Some(planned("Проверка: поставила бы напоминание.")),
        "timer" | "reminder" => commitment_turn(state, functions, &local).await,
        "nas" => nas_turn(state, &local, dry_run).await,
        "search" => search_turn(state, &local, dry_run).await,
        "station" if dry_run => Some(planned("Проверка: изменила бы громкость.")),
        "station" => station_volume_turn(state, functions, &local),
        _ => None,
    };
    if result.is_none() && !dry_run {
        log_journal(state, event, "no_executor", Some(&prediction), None);
    }
    result
}

/// Lowercase and fold `ё` for the model, and spell out NAS when ASR writes
/// the homophone «нас» after a status/power verb. Training data uses `nas`.
fn normalize_for_model(text: &str) -> String {
    let lowered = text.to_lowercase().replace('ё', "е");
    let mut out = String::with_capacity(lowered.len());
    let mut previous = String::new();
    for (index, raw) in lowered.split(' ').enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let base = raw.trim_matches(|character: char| !character.is_alphabetic());
        let nas_context = matches!(
            previous.as_str(),
            "статус"
                | "включи"
                | "выключи"
                | "запусти"
                | "отключи"
                | "погаси"
                | "подними"
                | "поднять"
                | "работает"
                | "ли"
                | "включен"
                | "выключен"
        );
        if nas_context && base == "нас" {
            out.push_str(&raw.replacen("нас", "nas", 1));
        } else {
            out.push_str(raw);
        }
        previous.clear();
        previous.push_str(base);
    }
    out
}

/// TV words that make «громкость» a TV command. Without one, volume always
/// belongs to the station, never to a TV in another room.
fn has_tv_word(text: &str) -> bool {
    text.split(|character: char| !character.is_alphanumeric())
        .any(|word| {
            word == "тв"
                || word.starts_with("телевиз")
                || word.starts_with("телик")
                || word.starts_with("телек")
        })
}

fn effective_domain<'a>(prediction: &'a Prediction, text: &str) -> &'a str {
    let tv_word = has_tv_word(text);
    if prediction.intent == "tv_volume" && !tv_word {
        return "station";
    }
    if prediction.intent == "station_volume" && tv_word {
        return "tv";
    }
    if prediction.domain == "none" {
        intent_domain(&prediction.intent)
    } else {
        prediction.domain.as_str()
    }
}

/// Family encoded in an intent label (`nas_status` → `nas`).
fn intent_domain(intent: &str) -> &str {
    let prefix = intent.split('_').next().unwrap_or("");
    match prefix {
        "light" | "cover" | "tv" | "timer" | "reminder" | "nas" | "station" | "search" => prefix,
        _ => "none",
    }
}

fn planned(text: &str) -> TurnResult {
    TurnResult {
        text: text.into(),
        directives: Vec::new(),
        route: "dry_run",
        first_part_ms: None,
        should_listen: false,
    }
}

fn log_journal(
    state: &AppState,
    event: &InboundEvent,
    reason: &str,
    prediction: Option<&Prediction>,
    route: Option<&str>,
) {
    let Some(journal) = state.journal.as_ref() else {
        return;
    };
    let slots = prediction.map(|prediction| {
        json!(
            prediction
                .slots
                .iter()
                .map(|slot| json!({"label": slot.label, "text": slot.text}))
                .collect::<Vec<_>>()
        )
    });
    let entry = journal::Record {
        device_id: &event.device_id,
        turn_id: &event.turn_id,
        text: &event.text,
        reason,
        intent: prediction.map(|prediction| prediction.intent.as_str()),
        domain: prediction.map(|prediction| prediction.domain.as_str()),
        confidence: prediction.map(|prediction| prediction.confidence),
        slots,
        route,
    }
    .to_json();
    let journal = Arc::clone(journal);
    tokio::spawn(async move {
        journal.append(entry).await;
    });
}

fn station_volume_turn(
    _state: &AppState,
    functions: &StationFunctions,
    event: &InboundEvent,
) -> Option<TurnResult> {
    let change = orbita_intents::volume(&event.text)?;
    let intent = orbita_intents::Intent::Volume(change);
    functions.supports_intent(&intent).then(|| TurnResult {
        text: intent.reply(),
        directives: render(functions, &[intent_action(&intent)]),
        route: "intent",
        first_part_ms: None,
        should_listen: false,
    })
}

/// A canonical phrase the existing parsers already understand.
fn canonical_text(prediction: &Prediction, original: &str) -> Option<String> {
    let slot = |name: &str| {
        prediction
            .slots
            .iter()
            .find(|slot| slot.label == name)
            .map(|slot| slot.text.trim())
            .filter(|text| !text.is_empty())
    };
    let area = slot("AREA")
        .map(|area| format!(" в {area}"))
        .unwrap_or_default();
    let value = slot("VALUE").and_then(parse_number);
    let side = slot("SIDE");
    let duration = slot("DURATION").map(|duration| {
        if duration.chars().any(|character| character.is_ascii_digit()) {
            duration.to_owned()
        } else if let Some(value) = value {
            format!("{value} {duration}")
        } else {
            duration.to_owned()
        }
    });
    let device = slot("DEVICE").unwrap_or("телевизор");
    Some(match prediction.intent.as_str() {
        "light_on" => format!("включи свет{area}"),
        "light_off" => format!("выключи свет{area}"),
        "light_set" => format!("яркость {}{area}", value?),
        "light_brighter" => format!("сделай свет{area} ярче"),
        "light_dimmer" => format!("сделай свет{area} темнее"),
        "cover_open" => match side {
            Some(side) => format!("открой {side} штору{area}"),
            None => format!("открой шторы{area}"),
        },
        "cover_close" => match side {
            Some(side) => format!("закрой {side} штору{area}"),
            None => format!("закрой шторы{area}"),
        },
        "cover_position" => match side {
            Some(side) => format!("установи {side} штору{area} на {} процентов", value?),
            None => format!("установи шторы{area} на {} процентов", value?),
        },
        "cover_stop" => match side {
            Some(side) => format!("останови {side} штору{area}"),
            None => format!("останови шторы{area}"),
        },
        "tv_on" => format!("включи {device}{area}"),
        "tv_off" => format!("выключи {device}{area}"),
        // The timer parser understands free wording; if the model did not
        // expose a duration slot, keep the original phrase for the executor.
        "timer_start" => duration
            .map(|duration| format!("таймер на {duration}"))
            .unwrap_or_else(|| original.to_owned()),
        "timer_cancel" => "отмени таймер".to_owned(),
        "timer_status" => "статус таймера".to_owned(),
        "nas_on" => "включи nas".to_owned(),
        "nas_off" => "выключи nas".to_owned(),
        "nas_status" => "статус nas".to_owned(),
        // The remaining families either have no deterministic executor yet or
        // need the original wording; their executor or the core reads it.
        "tv_volume" | "tv_state" | "station_volume" | "search" | "reminder" => original.to_owned(),
        _ => return None,
    })
}

fn parse_number(text: &str) -> Option<u32> {
    if let Ok(value) = text.trim().parse::<u32>() {
        return Some(value);
    }
    orbita_intents::number_value(&text.trim().to_lowercase().replace('ё', "е"))
        .map(|value| value as u32)
}

/// D-29: what would happen, with no side effects — no directives, no
/// scheduler job, no MQTT command and no core call. The dry run takes the
/// same model route as a real turn, so it predicts what would actually run.
async fn dry_run_turn(
    state: &AppState,
    functions: &StationFunctions,
    event: &InboundEvent,
) -> TurnResult {
    model_turn(state, functions, event, true)
        .await
        .unwrap_or_else(|| planned("Проверка: фраза ушла бы в ядро."))
}

/// Light commands through home-MCP (D-27, D-28). `None` means the phrase is
/// not an unambiguous home command; the caller continues to the core.
async fn home_turn(state: &AppState, event: &InboundEvent, dry_run: bool) -> Option<TurnResult> {
    let home = state.home.as_ref()?;
    if !orbita_intents::home::looks_like_light(&event.text) {
        return None;
    }
    let (outcome, plan) = home
        .run(
            &event.text,
            event.room.as_deref(),
            &event.request_id,
            dry_run,
        )
        .await?;
    match outcome {
        HomeOutcome::Done(text) => {
            info!(
                device = %plan.device_id,
                room = plan.intent.room.as_deref().unwrap_or(""),
                capability = plan.capability,
                value = %plan.value,
                "home intent"
            );
            Some(TurnResult {
                text,
                directives: Vec::new(),
                route: "home_intent",
                first_part_ms: None,
                should_listen: false,
            })
        }
        HomeOutcome::Planned(text) => {
            info!(
                device = %plan.device_id,
                capability = plan.capability,
                value = %plan.value,
                "home intent dry run"
            );
            Some(TurnResult {
                text,
                directives: Vec::new(),
                route: "home_dry_run",
                first_part_ms: None,
                should_listen: false,
            })
        }
        HomeOutcome::Fallthrough(reason) => {
            warn!(
                device = %plan.device_id,
                capability = plan.capability,
                reason = reason.as_deref().unwrap_or(""),
                "home intent refused; falling through to the core"
            );
            None
        }
    }
}

/// Current-information questions through `orbita-mcp-search`, without Hermes.
async fn search_turn(state: &AppState, event: &InboundEvent, dry_run: bool) -> Option<TurnResult> {
    let search = state.search.as_ref()?;
    if !search.looks_like(&event.text) {
        return None;
    }
    if dry_run {
        return Some(TurnResult {
            text: "Проверка: поискала бы в интернете.".to_owned(),
            directives: Vec::new(),
            route: "search_dry_run",
            first_part_ms: None,
            should_listen: false,
        });
    }
    match search.run(&event.text).await? {
        Ok(text) => Some(TurnResult {
            text,
            directives: Vec::new(),
            route: "search_intent",
            first_part_ms: None,
            should_listen: false,
        }),
        Err(error) => {
            warn!(error = format!("{error:#}"), "search fast path failed");
            Some(TurnResult {
                text: "Не получилось найти.".to_owned(),
                directives: Vec::new(),
                route: "search_error",
                first_part_ms: None,
                should_listen: false,
            })
        }
    }
}

/// Dooya curtains (D-27): position/stop through home-MCP. `None` means the
/// phrase is not an unambiguous curtain command; the turn continues.
async fn curtain_turn(state: &AppState, event: &InboundEvent, dry_run: bool) -> Option<TurnResult> {
    let curtains = state.curtains.as_ref()?;
    let outcome = curtains
        .run(
            &event.text,
            event.room.as_deref(),
            &event.request_id,
            dry_run,
        )
        .await?;
    let result = match outcome {
        CurtainOutcome::Done(text) => {
            info!(text = %text, "curtain intent");
            TurnResult {
                text,
                directives: Vec::new(),
                route: "curtain_intent",
                first_part_ms: None,
                should_listen: false,
            }
        }
        CurtainOutcome::Planned(text) => {
            info!(text = %text, "curtain dry run");
            TurnResult {
                text,
                directives: Vec::new(),
                route: "curtain_dry_run",
                first_part_ms: None,
                should_listen: false,
            }
        }
        CurtainOutcome::Partial(text) => {
            warn!(text = %text, "curtain fast path partially failed");
            TurnResult {
                text,
                directives: Vec::new(),
                route: "curtain_error",
                first_part_ms: None,
                should_listen: false,
            }
        }
        CurtainOutcome::Fallthrough(reason) => {
            warn!(
                reason = reason.as_deref().unwrap_or(""),
                "curtain fast path unavailable"
            );
            TurnResult {
                text: "Не получилось управлять шторами.".to_owned(),
                directives: Vec::new(),
                route: "curtain_error",
                first_part_ms: None,
                should_listen: false,
            }
        }
    };
    Some(result)
}

/// TV power and volume (D-27): resolves the room through `orbita-tv` MCP.
async fn tv_turn(state: &AppState, event: &InboundEvent, dry_run: bool) -> Option<TurnResult> {
    let tv = state.tv.as_ref()?;
    let intent = tv.recognize(&event.text, event.room.as_deref())?;
    if dry_run {
        return Some(TurnResult {
            text: intent.dry_run_reply().to_owned(),
            directives: Vec::new(),
            route: "tv_dry_run",
            first_part_ms: None,
            should_listen: false,
        });
    }
    match tv.execute(&intent).await {
        Ok(reply) if reply.ok => {
            // The TV MCP returns a full state summary. The station speaks a
            // short confirmation; details belong in logs, not in a voice turn.
            let text = match &intent {
                TvIntent::Power { on: true, .. } => "Включено.".to_owned(),
                TvIntent::Power { on: false, .. } => "Выключено.".to_owned(),
                TvIntent::Volume { .. } => "Громкость изменена.".to_owned(),
                TvIntent::State { .. } => reply.message,
            };
            Some(TurnResult {
                text,
                directives: Vec::new(),
                route: "tv_intent",
                first_part_ms: None,
                should_listen: false,
            })
        }
        Ok(reply) => {
            // The TV may have ignored the key, or the phrase was ambiguous.
            // Never confirm an action that was not verified.
            warn!(message = %reply.message, "TV fast path reported failure");
            Some(TurnResult {
                text: tv_failure_text(&intent, &reply.message),
                directives: Vec::new(),
                route: "tv_error",
                first_part_ms: None,
                should_listen: false,
            })
        }
        Err(error) => {
            warn!(error = format!("{error:#}"), "TV fast path failed");
            Some(TurnResult {
                text: "Не получилось.".to_owned(),
                directives: Vec::new(),
                route: "tv_error",
                first_part_ms: None,
                should_listen: false,
            })
        }
    }
}

/// Short spoken reason for a failed TV command; technical detail stays in logs.
fn tv_failure_text(intent: &TvIntent, message: &str) -> String {
    let lower = message.to_lowercase();
    if lower.contains("несколько") || lower.contains("укажи") {
        return match intent {
            TvIntent::Power { on: true, .. } => "Телевизоров несколько. Какой включить?",
            TvIntent::Power { on: false, .. } => "Телевизоров несколько. Какой выключить?",
            _ => "Телевизоров несколько. Какой?",
        }
        .to_owned();
    }
    if lower.contains("уже выключен") || lower.contains("недоступен") {
        return "Уже выключено.".to_owned();
    }
    match intent {
        TvIntent::Power { on: true, .. } => "Не получилось включить телевизор.",
        TvIntent::Power { on: false, .. } => "Не получилось выключить телевизор.",
        TvIntent::Volume { .. } => "Не получилось изменить громкость телевизора.",
        TvIntent::State { .. } => "Не получилось получить состояние телевизора.",
    }
    .to_owned()
}

/// NAS voice control: status, Wake-on-LAN and a confirmed poweroff. `None`
/// means the phrase is not a NAS intent or the feature is not configured.
/// `dry_run` returns the same plan without touching the network (D-29).
async fn nas_turn(state: &AppState, event: &InboundEvent, dry_run: bool) -> Option<TurnResult> {
    let nas = state.nas.as_ref()?;
    let now = Instant::now();

    if dry_run {
        if state.nas_confirm.is_pending(&event.session_key, now)
            && let Some(confirmation) = nas::parse_confirmation(&event.text)
        {
            info!("NAS confirmation dry run");
            let text = match confirmation {
                Confirmation::Yes => "Проверка: выключила бы NAS.",
                Confirmation::No => "Проверка: отменила бы выключение NAS.",
            };
            return Some(nas_result(text, "nas_dry_run", false));
        }
        let intent = nas::parse_intent(&event.text)?;
        info!(intent = intent.as_str(), "NAS dry run");
        return Some(nas_result(intent.dry_run_reply(), "nas_dry_run", false));
    }

    // An armed confirmation claims «да/нет» before the usual core path.
    if state.nas_confirm.is_pending(&event.session_key, now)
        && let Some(confirmation) = nas::parse_confirmation(&event.text)
    {
        let text = match confirmation {
            Confirmation::No => {
                state.nas_confirm.cancel(&event.session_key);
                info!("NAS poweroff cancelled");
                "Отменяю выключение NAS."
            }
            Confirmation::Yes => {
                // `is_pending` above checked freshness; `consume` repeats the
                // check and removes the entry under one lock.
                if !state.nas_confirm.consume(&event.session_key, now) {
                    return None;
                }
                info!("NAS poweroff confirmed");
                match nas.power_off().await {
                    Ok(()) => "Выключаю NAS.",
                    Err(error) => {
                        warn!(error = format!("{error:#}"), "NAS poweroff failed");
                        "Не получилось выключить NAS."
                    }
                }
            }
        };
        return Some(nas_result(text, "nas_confirm", false));
    }

    let intent = nas::parse_intent(&event.text)?;
    info!(intent = intent.as_str(), "NAS intent");
    match intent {
        NasIntent::Status => {
            let online = nas.status().await;
            let text = if online {
                "NAS включён."
            } else {
                "NAS выключен."
            };
            Some(nas_result(text, "nas_intent", false))
        }
        NasIntent::PowerOn => {
            state.nas_confirm.cancel(&event.session_key);
            match nas.power_on().await {
                Ok(()) => Some(nas_result(
                    "Включаю NAS, обычно около 20 секунд.",
                    "nas_intent",
                    false,
                )),
                Err(error) => {
                    warn!(error = format!("{error:#}"), "NAS Wake-on-LAN failed");
                    Some(nas_result(
                        "Не получилось включить NAS.",
                        "nas_intent",
                        false,
                    ))
                }
            }
        }
        NasIntent::PowerOff => {
            if !nas.status().await {
                state.nas_confirm.cancel(&event.session_key);
                return Some(nas_result("NAS уже выключен.", "nas_intent", false));
            }
            state.nas_confirm.arm(&event.session_key, now);
            info!("NAS poweroff confirmation requested");
            Some(nas_result(
                "Выключить NAS? Скажи „да, выключи NAS“.",
                "nas_intent",
                true,
            ))
        }
    }
}

fn nas_result(text: &str, route: &'static str, should_listen: bool) -> TurnResult {
    TurnResult {
        text: text.to_owned(),
        directives: Vec::new(),
        route,
        first_part_ms: None,
        should_listen,
    }
}

/// Run a streamed core turn, forwarding the first sentence to `early` while
/// the core is still talking. Returns the first part (as sent) and its latency.
async fn core_streaming(
    state: &AppState,
    event: &InboundEvent,
    early: &mpsc::UnboundedSender<String>,
    started: Instant,
) -> (anyhow::Result<crate::core::CoreTurn>, Option<(String, u64)>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn = state.core.turn_streaming(event, tx);
    tokio::pin!(turn);
    let mut first: Option<(String, u64)> = None;
    let mut open = true;
    let outcome = loop {
        tokio::select! {
            outcome = &mut turn => break outcome,
            part = rx.recv(), if open => match part {
                Some(part) if first.is_none() => {
                    let ms = started.elapsed().as_millis() as u64;
                    let text = speech::spoken(&part);
                    let _ = early.send(text);
                    first = Some((part, ms));
                }
                Some(_) => {}
                None => open = false,
            },
        }
    };
    (outcome, first)
}

/// Deterministic reminders and timers. With a scheduler they become core
/// scheduler jobs delivered here or to Telegram; without one a timer falls
/// back to the native station timer (offline/dev only).
async fn commitment_turn(
    state: &AppState,
    functions: &StationFunctions,
    event: &InboundEvent,
) -> Option<TurnResult> {
    let (text, wants_telegram) = split_channel(&event.text);
    let now = chrono::Utc::now();
    let (commitment_text, due_at, reply) =
        if let Some(reminder) = orbita_intents::reminder::parse(&text, now) {
            (
                format!("Напоминание: {}", reminder.text),
                reminder.due_at,
                reminder.reply,
            )
        } else if let Some((seconds, label)) = orbita_intents::timer(&text) {
            let intent = orbita_intents::Intent::Timer {
                seconds,
                label: label.clone(),
            };
            let Some(_) = state.scheduler else {
                // No scheduler: native timer, as before D-26.
                if !functions.supports_intent(&intent) {
                    return None;
                }
                return Some(TurnResult {
                    text: intent.reply(),
                    directives: render(functions, &[intent_action(&intent)]),
                    route: "intent",
                    first_part_ms: None,
                    should_listen: false,
                });
            };
            let duration = orbita_intents::russian::duration_phrase(seconds);
            let fired = match label {
                Some(label) => format!("Таймер {duration} для {label} истёк."),
                None => format!("Таймер {duration} истёк."),
            };
            (
                fired,
                now + chrono::Duration::seconds(seconds as i64),
                intent.reply(),
            )
        } else {
            return None;
        };
    let scheduler = state.scheduler.as_deref()?;
    let (delivery, note) = choose_delivery(
        wants_telegram,
        state.telegram_chat.as_deref(),
        &event.device_id,
    );
    let commitment = Commitment {
        due_at,
        text: commitment_text,
        delivery,
    };
    Some(match scheduler.schedule(&commitment).await {
        Ok(job) => {
            info!(%job, %due_at, delivery = ?commitment.delivery, "commitment scheduled");
            TurnResult {
                text: match note {
                    Some(note) => format!("{note} {reply}"),
                    None => reply,
                },
                directives: Vec::new(),
                route: "schedule",
                first_part_ms: None,
                should_listen: false,
            }
        }
        Err(error) => {
            warn!(error = format!("{error:#}"), "scheduling failed");
            TurnResult {
                text: "Не получилось поставить напоминание.".into(),
                directives: Vec::new(),
                route: "schedule_error",
                first_part_ms: None,
                should_listen: false,
            }
        }
    })
}

fn render(functions: &StationFunctions, actions: &[DeviceAction]) -> Vec<Directive> {
    actions
        .iter()
        .filter_map(|action| {
            let directive = functions.directive(action);
            if directive.is_none() {
                warn!(?action, "station cannot render the action; dropped");
            }
            directive
        })
        .collect()
}

fn log_turn(event: &InboundEvent, result: &TurnResult, started: Instant) {
    info!(
        turn_id = %event.turn_id,
        device = %event.device_id,
        route = result.route,
        ms = started.elapsed().as_millis() as u64,
        directives = result.directives.len(),
        first_part_ms = result.first_part_ms,
        should_listen = result.should_listen,
        dry_run = event.dry_run,
        text = %event.text,
        reply = %result.text,
        "turn"
    );
}

pub fn inbound_event(
    identity: &Identity,
    functions: &StationFunctions,
    duid: &str,
    text: &str,
    dry_run: bool,
) -> InboundEvent {
    let turn_id = uuid::Uuid::new_v4().to_string();
    let room = identity
        .rooms
        .iter()
        .find(|(device, _)| device == duid)
        .map(|(_, room)| room.clone());
    InboundEvent {
        contract_version: CONTRACT_VERSION,
        request_id: turn_id.clone(),
        turn_id,
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        input_kind: InputKind::Voice,
        text: strip_wake_word(text).to_owned(),
        stt_confidence: None,
        device_id: duid.to_owned(),
        room,
        // D-23: voice devices speak for the household, not for a person.
        principal: format!("household:{}", identity.household),
        household: identity.household.clone(),
        // Day key as a fallback; `handle_turn` replaces it with the key of
        // the current conversation (`StationSessions`).
        session_key: station_session_key(duid, chrono::Utc::now()),
        locale: identity.locale.clone(),
        timezone: identity.timezone.clone(),
        capabilities: functions.capabilities(),
        shadow: false,
        dry_run,
    }
}

pub fn station_session_key(duid: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let moscow = now.with_timezone(&chrono::FixedOffset::east_opt(3 * 3600).expect("valid offset"));
    format!("station:{duid}:{}", moscow.format("%Y-%m-%d"))
}

/// `true` for a frame that contains only the wake word and punctuation
/// ("Алиса", "алекса!", "Алиса, ") — there is no request to execute.
pub fn is_wake_only(text: &str) -> bool {
    let trimmed = text.trim().trim_matches(|character: char| {
        character.is_whitespace() || matches!(character, ',' | '!' | '.' | ':' | ';')
    });
    matches!(
        trimmed.to_lowercase().as_str(),
        "алиса" | "алекса" | "алиса алекса" | "алекса алиса"
    )
}

/// The wake word is an interface detail: "Алиса, сделай громче" → "сделай громче".
pub fn strip_wake_word(text: &str) -> &str {
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    for form in ["алиса", "алекса"] {
        if let Some(rest) = lower.strip_prefix(form) {
            let rest = rest.trim_start_matches([' ', ',', '!', '.', ':', ';']);
            if rest.is_empty() || lower.len() != trimmed.len() {
                continue;
            }
            return trimmed[trimmed.len() - rest.len()..].trim();
        }
    }
    trimmed
}

fn device_id(metadata: &Metadata, default_duid: Option<&str>) -> String {
    metadata
        .internal
        .get("deviceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or(default_duid)
        .unwrap_or("anonymous")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nas_homophone_is_normalized_only_in_context() {
        assert_eq!(normalize_for_model("Статус НАС."), "статус nas.");
        assert_eq!(normalize_for_model("работает ли нас"), "работает ли nas");
        assert_eq!(normalize_for_model("как у нас дела"), "как у нас дела");
    }

    #[test]
    fn tv_volume_needs_an_explicit_tv_word() {
        let prediction = |intent: &str, domain: &str| Prediction {
            intent: intent.into(),
            domain: domain.into(),
            confidence: 0.9,
            slots: Vec::new(),
        };
        assert_eq!(
            effective_domain(&prediction("tv_volume", "tv"), "убавь громкость"),
            "station"
        );
        assert_eq!(
            effective_domain(&prediction("tv_volume", "tv"), "громкость телевизора"),
            "tv"
        );
        assert_eq!(
            effective_domain(
                &prediction("station_volume", "station"),
                "сделай громче в телеке"
            ),
            "tv"
        );
        assert_eq!(
            effective_domain(&prediction("nas_status", "none"), "статус нас"),
            "nas"
        );
    }

    #[test]
    fn strips_the_wake_word_only_as_a_prefix() {
        assert_eq!(strip_wake_word("Алиса, сделай громче"), "сделай громче");
        assert_eq!(
            strip_wake_word("  алекса! таймер на 5 минут "),
            "таймер на 5 минут"
        );
        assert_eq!(strip_wake_word("Алиса"), "Алиса");
        assert_eq!(strip_wake_word("позови Алису"), "позови Алису");
        assert_eq!(strip_wake_word("   "), "");
    }

    #[test]
    fn detects_wake_only_frames() {
        for text in ["Алиса", "алекса!", "  Алиса, ", "Алиса Алекса"] {
            assert!(is_wake_only(text), "{text:?}");
        }
        for text in ["Алиса, сделай громче", "позови Алису", "Алиса включи"]
        {
            assert!(!is_wake_only(text), "{text:?}");
        }
    }

    #[test]
    fn device_id_prefers_metadata() {
        let metadata = Metadata {
            internal: json!({"deviceId": "duid-1"}),
        };
        assert_eq!(device_id(&metadata, Some("default")), "duid-1");
        assert_eq!(device_id(&Metadata::default(), Some("default")), "default");
        assert_eq!(device_id(&Metadata::default(), None), "anonymous");
    }

    #[test]
    fn inbound_event_is_contract_valid_and_protocol_free() {
        let identity = Identity {
            rooms: vec![("duid-1".into(), "кухня".into())],
            ..Default::default()
        };
        let event = inbound_event(
            &identity,
            &StationFunctions::default(),
            "duid-1",
            " привет ",
            false,
        );
        event.validate().unwrap();
        assert_eq!(event.text, "привет");
        assert_eq!(event.room.as_deref(), Some("кухня"));
        assert_eq!(event.principal, "household:home");
        assert!(event.session_key.starts_with("station:duid-1:"));
        let late = chrono::DateTime::parse_from_rfc3339("2026-11-08T21:30:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // 00:30 in Moscow is already the next day.
        assert_eq!(station_session_key("d", late), "station:d:2026-11-09");
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains("smart_speaker"));
    }

    #[test]
    fn canonical_phrases_cover_the_supported_families() {
        let prediction = |intent: &str, slots: &[(&str, &str)]| Prediction {
            intent: intent.to_owned(),
            domain: "cover".to_owned(),
            confidence: 0.9,
            slots: slots
                .iter()
                .map(|(label, text)| orbita_intent_model::Slot {
                    label: (*label).to_owned(),
                    text: (*text).to_owned(),
                })
                .collect(),
        };
        assert_eq!(
            canonical_text(&prediction("cover_open", &[("AREA", "зале")]), "x").as_deref(),
            Some("открой шторы в зале")
        );
        assert_eq!(
            canonical_text(
                &prediction(
                    "cover_position",
                    &[("AREA", "зале"), ("VALUE", "пятьдесят")]
                ),
                "x"
            )
            .as_deref(),
            Some("установи шторы в зале на 50 процентов")
        );
        assert_eq!(
            canonical_text(&prediction("light_set", &[("AREA", "кухне")]), "x"),
            None
        );
        assert_eq!(
            canonical_text(
                &prediction("tv_off", &[("DEVICE", "сбер"), ("AREA", "детской")]),
                "x"
            )
            .as_deref(),
            Some("выключи сбер в детской")
        );
        assert_eq!(
            canonical_text(&prediction("timer_start", &[("DURATION", "5 минут")]), "x").as_deref(),
            Some("таймер на 5 минут")
        );
        assert_eq!(
            canonical_text(
                &prediction("timer_start", &[("VALUE", "10"), ("DURATION", "минут")]),
                "x"
            )
            .as_deref(),
            Some("таймер на 10 минут")
        );
        assert_eq!(canonical_text(&prediction("media_pause", &[]), "x"), None);
    }

    #[test]
    fn tv_failures_are_spoken_honestly() {
        let off = TvIntent::Power {
            on: false,
            room: None,
        };
        assert_eq!(
            tv_failure_text(&off, "TCL: не удалось выключить"),
            "Не получилось выключить телевизор."
        );
        assert_eq!(
            tv_failure_text(&off, "Ошибка: телевизоров несколько, укажи какой"),
            "Телевизоров несколько. Какой выключить?"
        );
        assert_eq!(
            tv_failure_text(&off, "TCL: уже выключен или недоступен (timeout)"),
            "Уже выключено."
        );
        let on = TvIntent::Power {
            on: true,
            room: None,
        };
        assert_eq!(
            tv_failure_text(&on, "TCL: не включился"),
            "Не получилось включить телевизор."
        );
    }
}
