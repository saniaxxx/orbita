//! Environment configuration for the bridge.
//!
//! Defaults match the Python bridge deployed on CT110: the Hermes binary lives
//! under `/root/.local/bin`, the gateway is attached with `HOME=/root`, and the
//! HTTP listener binds `0.0.0.0:8082`.

use std::time::Duration;

use orbita_core::{env_or, env_parse};

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// Hermes CLI used for `gateway attach --start --json`.
    pub hermes_bin: String,
    /// `HOME` passed to the attach subprocess.
    pub hermes_home: String,
    /// `PATH` passed to the attach subprocess.
    pub hermes_path: String,
    /// Upper bound for `hermes gateway attach`.
    pub attach_timeout: Duration,
    /// Upper bound for the gateway WebSocket handshake.
    pub open_timeout: Duration,
    /// Upper bound for every gateway frame read.
    pub recv_timeout: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let hermes_home = std::env::var("HERMES_HOME")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| "/root".to_owned());
        let hermes_path = std::env::var("HERMES_PATH")
            .unwrap_or_else(|_| format!("{hermes_home}/.local/bin:/usr/local/bin:/usr/bin:/bin"));
        Ok(Self {
            host: env_or("HOST", "0.0.0.0"),
            port: env_parse("PORT", 8082u16)?,
            hermes_bin: env_or("HERMES_BIN", &format!("{hermes_home}/.local/bin/hermes")),
            hermes_home,
            hermes_path,
            attach_timeout: Duration::from_secs(env_parse("HERMES_ATTACH_TIMEOUT_SECS", 90u64)?),
            open_timeout: Duration::from_secs(env_parse("HERMES_OPEN_TIMEOUT_SECS", 15u64)?),
            recv_timeout: Duration::from_secs(env_parse("HERMES_RECV_TIMEOUT_SECS", 180u64)?),
        })
    }
}
