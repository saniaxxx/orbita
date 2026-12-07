//! orbita-station-adapter: the Yandex station as one interface of the agent.
//!
//! quasar → `/process` → contract [`orbita_contracts::InboundEvent`] →
//! deterministic intents or the core (voice agent) → device actions → station
//! directives. AAPI/quasar vocabulary lives only in [`station`] and
//! [`server`]; the core sees contracts.

pub mod agent;
pub mod core;
pub mod curtain;
pub mod home;
pub mod journal;
pub mod nas;
pub mod schedule;
pub mod search;
pub mod server;
pub mod sessions;
pub mod speech;
pub mod station;
pub mod tv;

pub use crate::agent::{AgentConfig, AgentCore};
pub use crate::core::{Core, CoreTurn};
pub use crate::curtain::{CurtainFastPath, CurtainOutcome};
pub use crate::home::{HomeCommands, HomeFastPath, HomeOutcome, HomePlan, McpHome};
pub use crate::journal::IntentJournal;
pub use crate::nas::{
    Confirmation, NasBackend, NasConfig, NasConfirmations, NasController, NasIntent, SystemNas,
};
pub use orbita_intent_model::{IntentClassifier, Prediction, Slot};
pub use search::{McpSearch, SearchCommands, SearchFastPath};
pub use server::{AppState, Identity, build_router, handle_turn};
pub use station::{Directive, StationFunctions};
pub use tv::{McpTv, TvCommands, TvFastPath, TvIntent};
