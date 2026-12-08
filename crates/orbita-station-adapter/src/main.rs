//! `orbita-station-adapter`: quasar-compatible `/process` backed by the agent
//! core (native Rust voice agent).
//!
//! Environment:
//! - `HOST`/`PORT` — listen address (default `127.0.0.1:8081`);
//! - `AGENT_URL` — voice agent base (required, e.g.
//!   `http://192.168.250.106:8082`);
//! - `CORE_TIMEOUT_SECS` — per-request timeout (default 45);
//! - `HOUSEHOLD`, `DEFAULT_DUID`, `DEVICE_ROOMS` (`duid=room,duid=room`);
//! - scheduler (D-26): `COMMITMENTS_PATH` (default
//!   `/var/lib/orbita/commitments.json`), `QUASAR_API_URL` (station push),
//!   optional `TELEGRAM_CHAT_ID` + `TELEGRAM_BOT_TOKEN`.
//! - `STREAM_REPLIES` — send the first sentence of a core reply early (D-19);
//!   TS-quasar must run with `PROCESSOR_STREAMING=true`;
//! - `HOME_MCP_URL` (e.g. `http://192.168.250.103:8897/mcp`), optional
//!   `HOME_MCP_TOKEN` and `HOME_DEVICES_TTL_SECS` (default 60) — fast path for
//!   lights (D-27). Without the URL every turn goes to the core.
//! - `NAS_ENABLED` (default true) and the NAS block: `NAS_HOST`, `NAS_MAC`,
//!   `NAS_BROADCAST`, `NAS_WOL_PORT`, `NAS_SSH_USER`, `NAS_SSH_KEY`,
//!   `NAS_PROXMOX_PORT`, `NAS_CONFIRM_TTL_SECS` — voice control of the Proxmox
//!   box (WoWLAN, TCP status, SSH poweroff); see [`orbita_station_adapter::nas`].

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use orbita_intent_model::IntentModel;
use orbita_station_adapter::{
    AgentConfig, AgentCore, AppState, CurtainFastPath, HomeFastPath, Identity, IntentJournal,
    McpHome, McpSearch, McpTv, NasConfig, NasConfirmations, NasController, SearchFastPath,
    TvFastPath, build_router,
    schedule::{NativeScheduler, Notifier, QuasarNotifier, Scheduler, TelegramNotifier},
};

#[tokio::main]
async fn main() -> Result<()> {
    orbita_core::init_tracing();

    let host = orbita_core::env_or("HOST", "127.0.0.1");
    let port: u16 = orbita_core::env_parse("PORT", 8081).map_err(anyhow::Error::msg)?;
    let timeout: u64 =
        orbita_core::env_parse("CORE_TIMEOUT_SECS", 45).map_err(anyhow::Error::msg)?;
    let identity = Identity {
        household: orbita_core::env_or("HOUSEHOLD", "home"),
        default_duid: std::env::var("DEFAULT_DUID")
            .ok()
            .filter(|duid| !duid.is_empty()),
        rooms: parse_rooms(&orbita_core::env_or("DEVICE_ROOMS", "")),
        ..Default::default()
    };
    let non_empty = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());

    // The Rust voice agent is the only core. The native scheduler stores commitments itself;
    // Telegram delivery needs its own bot token, otherwise the reply falls
    // back to the station (`choose_delivery`).
    let agent_url = non_empty("AGENT_URL").context("AGENT_URL is required")?;
    let min_part_chars = non_empty("STREAM_MIN_CHARS")
        .map(|value| value.parse::<usize>())
        .transpose()
        .context("STREAM_MIN_CHARS must be a number")?
        .unwrap_or(orbita_station_adapter::core::FIRST_PART_MIN_CHARS);
    let core = AgentCore::new(AgentConfig {
        base_url: agent_url.clone(),
        timeout: Duration::from_secs(timeout),
        raw_text: orbita_core::env_bool("AGENT_RAW_TEXT", false).map_err(anyhow::Error::msg)?,
        min_part_chars,
    })?;
    let mut state = AppState::new(Arc::new(core), identity, format!("agent {agent_url}"));

    let notifier: Option<Arc<QuasarNotifier>> = non_empty("QUASAR_API_URL")
        .map(|url| QuasarNotifier::new(url).map(Arc::new))
        .transpose()?;
    let telegram_token = non_empty("TELEGRAM_BOT_TOKEN");
    let telegram = telegram_token
        .as_deref()
        .map(TelegramNotifier::new)
        .transpose()?
        .map(Arc::new);
    state.telegram_chat = non_empty("TELEGRAM_CHAT_ID").filter(|_| telegram.is_some());
    let commitments_path = non_empty("COMMITMENTS_PATH")
        .unwrap_or_else(|| "/var/lib/orbita/commitments.json".to_owned());
    let station_push = notifier.is_some();
    let telegram_enabled = telegram.is_some();
    let scheduler: Arc<dyn Scheduler> = Arc::new(NativeScheduler::new(
        &commitments_path,
        notifier.map(|notifier| notifier as Arc<dyn Notifier>),
        telegram,
    )?);
    state.scheduler = Some(scheduler);
    state.stream_replies =
        orbita_core::env_bool("STREAM_REPLIES", false).map_err(anyhow::Error::msg)?;
    let idle: u64 =
        orbita_core::env_parse("SESSION_IDLE_SECS", 60u64).map_err(anyhow::Error::msg)?;
    state.sessions =
        orbita_station_adapter::sessions::StationSessions::new(Duration::from_secs(idle));
    if let Some(url) = non_empty("HOME_MCP_URL") {
        let ttl: u64 =
            orbita_core::env_parse("HOME_DEVICES_TTL_SECS", 60u64).map_err(anyhow::Error::msg)?;
        let token = non_empty("HOME_MCP_TOKEN");
        state.home = Some(Arc::new(HomeFastPath::new(
            Arc::new(McpHome::new(url.clone(), token.clone())),
            Duration::from_secs(ttl),
        )));
        state.curtains = Some(Arc::new(CurtainFastPath::new(
            Arc::new(McpHome::new(url, token)),
            Duration::from_secs(ttl),
        )));
    }
    if let Some(url) = non_empty("TV_MCP_URL") {
        state.tv = Some(Arc::new(TvFastPath::new(Arc::new(McpTv::new(
            url,
            non_empty("TV_MCP_TOKEN"),
        )))));
    }
    if let Some(url) = non_empty("SEARCH_MCP_URL") {
        state.search = Some(Arc::new(SearchFastPath::new(Arc::new(McpSearch::new(
            url,
            non_empty("SEARCH_MCP_TOKEN"),
        )))));
    }
    state.intent_threshold =
        orbita_core::env_parse("INTENT_MODEL_THRESHOLD", 0.50f32).map_err(anyhow::Error::msg)?;
    if let Some(dir) = non_empty("INTENT_MODEL_DIR") {
        match IntentModel::load(&dir) {
            Ok(model) => state.intent_model = Some(Arc::new(model)),
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), %dir, "intent model not loaded")
            }
        }
    }
    let journal_path = non_empty("INTENT_JOURNAL_PATH")
        .unwrap_or_else(|| "/var/lib/orbita/intent-misses.jsonl".to_owned());
    state.journal = Some(Arc::new(IntentJournal::new(journal_path)));
    if orbita_core::env_bool("NAS_ENABLED", true).map_err(anyhow::Error::msg)? {
        let config = NasConfig::from_env()?;
        state.nas_confirm = NasConfirmations::new(config.confirm_ttl);
        state.nas = Some(Arc::new(NasController::system(config)));
    }
    tracing::info!(
        scheduling = state.scheduler.is_some(),
        home = state.home.is_some(),
        curtains = state.curtains.is_some(),
        intent_model = state.intent_model.is_some(),
        intent_journal = state.journal.is_some(),
        tv = state.tv.is_some(),
        search = state.search.is_some(),
        nas = state.nas.is_some(),
        push = station_push,
        telegram = telegram_enabled,
        stream = state.stream_replies,
        session_idle_secs = idle,
        "adapter configured"
    );
    let state = Arc::new(state);

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid listen address {host}:{port}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(%addr, "orbita-station-adapter listening");
    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving HTTP")
}

fn parse_rooms(value: &str) -> Vec<(String, String)> {
    value
        .split(',')
        .filter_map(|pair| {
            let (duid, room) = pair.split_once('=')?;
            let (duid, room) = (duid.trim(), room.trim());
            (!duid.is_empty() && !room.is_empty()).then(|| (duid.to_owned(), room.to_owned()))
        })
        .collect()
}
