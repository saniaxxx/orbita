//! Hermes native voice bridge.
//!
//! The bridge is the only Hermes gateway client used by the station. It owns
//! native JSON-RPC sessions (`session.create` / `session.resume`,
//! `prompt.submit`, `message.delta`, `message.complete`) and exposes the
//! adapter contract: `POST /turn` NDJSON and `/health`.

pub mod config;
pub mod gateway;
pub mod http;

pub use config::Config;
pub use gateway::{Attacher, BridgeError, Gateway, GatewayInfo, ProcessAttacher, TurnEvent};
pub use http::{AppState, build_router};
