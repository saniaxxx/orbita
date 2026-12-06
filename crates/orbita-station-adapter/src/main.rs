//! `orbita-station-adapter`: quasar-compatible `/process` backed by the agent
//! core (native Hermes bridge or the legacy OpenClaw endpoint).
//!
//! Environment:
//! - `HOST`/`PORT` — listen address (default `127.0.0.1:8081`);
//! - `HERMES_URL` — native Hermes voice bridge base (e.g.
//!   `http://192.168.250.106:8082`); when set, `OPENCLAW_*` is not used;
//! - `OPENCLAW_URL` — legacy Gateway base (default `http://127.0.0.1:18789`);
//! - `OPENCLAW_TOKEN` — Gateway bearer token (required);
//! - `OPENCLAW_MODEL` — agent target (default `openclaw/default`);
//! - `CORE_TIMEOUT_SECS` — per-request timeout (default 45);
//! - `HOUSEHOLD`, `DEFAULT_DUID`, `DEVICE_ROOMS` (`duid=room,duid=room`);
//! - scheduling (D-26): `OPENCLAW_BIN`, `OUTBOUND_BASE` (adapter URL the
//!   Gateway can reach), `OUTBOUND_KEY` (webhook secret), `QUASAR_API_URL`
//!   (station push), optional `TELEGRAM_CHAT_ID`. Without `OUTBOUND_KEY`
//!   scheduling is off and timers stay native.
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
    AppState, Core, CurtainFastPath, HermesConfig, HermesCore, HomeFastPath, Identity,
    IntentJournal, McpHome, McpSearch, McpTv, NasConfig, NasConfirmations, NasController,
    OpenClawConfig, OpenClawCore, SearchFastPath, TvFastPath, build_router,
    schedule::{OpenClawCliScheduler, QuasarNotifier, Scheduler},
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
    let outbound_key = non_empty("OUTBOUND_KEY");
    let telegram_chat = non_empty("TELEGRAM_CHAT_ID");
    let scheduler: Option<Arc<dyn Scheduler>> = outbound_key.as_ref().map(|key| {
        Arc::new(OpenClawCliScheduler {
            bin: orbita_core::env_or("OPENCLAW_BIN", "openclaw"),
            outbound_base: orbita_core::env_or(
                "OUTBOUND_BASE",
                &format!("http://127.0.0.1:{port}"),
            ),
            outbound_key: key.clone(),
            timeout: Duration::from_secs(20),
        }) as Arc<dyn Scheduler>
    });

    // `HERMES_URL` selects the native Hermes gateway bridge. Otherwise the
    // legacy OpenClaw OpenAI-compatible path stays available for comparison.
    let hermes_url = non_empty("HERMES_URL");
    let (core, core_name): (Arc<dyn Core>, String) = if let Some(url) = hermes_url {
        let core = HermesCore::new(HermesConfig {
            base_url: url.clone(),
            timeout: Duration::from_secs(timeout),
        })?;
        (Arc::new(core), format!("hermes {url}"))
    } else {
        let token = std::env::var("OPENCLAW_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
            .context("OPENCLAW_TOKEN is required unless HERMES_URL is set")?;
        let config = OpenClawConfig {
            base_url: orbita_core::env_or("OPENCLAW_URL", "http://127.0.0.1:18789"),
            token,
            model: orbita_core::env_or("OPENCLAW_MODEL", "openclaw/default"),
            timeout: Duration::from_secs(timeout),
            max_tool_rounds: 2,
        };
        let core_name = format!("openclaw {}", config.base_url);
        let mut core = OpenClawCore::new(config)?;
        if let Some(scheduler) = &scheduler {
            core = core.with_scheduler(scheduler.clone(), telegram_chat.clone());
        }
        (Arc::new(core), core_name)
    };
    let mut state = AppState::new(core, identity, core_name);
    state.scheduler = scheduler;
    state.outbound_key = outbound_key;
    state.telegram_chat = telegram_chat;
    state.stream_replies =
        orbita_core::env_bool("STREAM_REPLIES", false).map_err(anyhow::Error::msg)?;
    let idle: u64 =
        orbita_core::env_parse("SESSION_IDLE_SECS", 60u64).map_err(anyhow::Error::msg)?;
    state.sessions =
        orbita_station_adapter::sessions::StationSessions::new(Duration::from_secs(idle));
    if let Some(url) = non_empty("QUASAR_API_URL") {
        state.notifier = Some(Arc::new(QuasarNotifier::new(url)?));
    }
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
        push = state.notifier.is_some(),
        telegram = state.telegram_chat.is_some(),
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
