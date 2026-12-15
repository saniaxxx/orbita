//! Fast path for TV power and volume commands.
//!
//! The TV MCP already resolves rooms and device names. This module only
//! recognizes the small, unambiguous voice commands and forwards them to
//! `orbita-tv`; anything else (apps, search, arbitrary keys) stays with the
//! core.

use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use orbita_mcp_client::McpClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TvIntent {
    Power {
        on: bool,
        room: Option<String>,
    },
    Volume {
        action: String,
        level: Option<u32>,
        room: Option<String>,
    },
    State {
        room: Option<String>,
    },
}

impl TvIntent {}

/// Result of a TV command. `ok=false` carries the reason; the adapter must not
/// turn it into «Выключено.».
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TvReply {
    pub ok: bool,
    pub message: String,
}

impl TvReply {
    fn success(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait TvCommands: Send + Sync {
    async fn power(&self, device: Option<&str>, on: bool) -> Result<TvReply>;
    async fn volume(
        &self,
        device: Option<&str>,
        action: &str,
        level: Option<u32>,
    ) -> Result<TvReply>;
    async fn state(&self, device: Option<&str>) -> Result<String>;
}

pub struct McpTv {
    client: McpClient,
}

impl McpTv {
    pub fn new(url: impl Into<String>, token: Option<String>) -> Self {
        Self {
            // TV power may wait for ADB/WoL; the MCP default 3 s is too short.
            client: McpClient::new(url, token).with_timeout(Duration::from_secs(20)),
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<String> {
        self.client
            .call_text(tool, arguments)
            .await
            .with_context(|| format!("calling TV tool {tool}"))
    }

    async fn call_reply(&self, tool: &str, arguments: Value) -> Result<TvReply> {
        let text = self.call(tool, arguments).await?;
        Ok(parse_reply(&text))
    }
}

#[async_trait]
impl TvCommands for McpTv {
    async fn power(&self, device: Option<&str>, on: bool) -> Result<TvReply> {
        self.call_reply("power", json!({"device": device, "on": on}))
            .await
    }

    async fn volume(
        &self,
        device: Option<&str>,
        action: &str,
        level: Option<u32>,
    ) -> Result<TvReply> {
        self.call_reply(
            "volume",
            json!({"device": device, "action": action, "level": level}),
        )
        .await
    }

    async fn state(&self, device: Option<&str>) -> Result<String> {
        self.call("state", json!({"device": device})).await
    }
}

/// New `orbita-tv` returns `{ok, message}`. During a rolling deploy the older
/// text-only server may still be running: never treat its known failure
/// strings as success.
fn parse_reply(text: &str) -> TvReply {
    if let Ok(reply) = serde_json::from_str::<TvReply>(text) {
        return reply;
    }
    TvReply {
        ok: !looks_like_failure(text),
        message: text.to_owned(),
    }
}

fn looks_like_failure(text: &str) -> bool {
    let text = text.to_lowercase();
    text.starts_with("ошибка:")
        || text.contains("не удалось")
        || text.contains("не включился")
        || text.contains("ошибка включения")
        || text.contains("ошибка выключения")
        || text.contains("ошибка громкости")
        || text.contains("не поддерживает включение")
        || text.contains("недоступен")
}

pub struct TvFastPath {
    commands: std::sync::Arc<dyn TvCommands>,
}

impl TvFastPath {
    pub fn new(commands: std::sync::Arc<dyn TvCommands>) -> Self {
        Self { commands }
    }

    pub async fn execute(&self, intent: &TvIntent) -> Result<TvReply> {
        match intent {
            TvIntent::Power { on, room } => self.commands.power(room.as_deref(), *on).await,
            TvIntent::Volume {
                action,
                level,
                room,
            } => self.commands.volume(room.as_deref(), action, *level).await,
            TvIntent::State { room } => self
                .commands
                .state(room.as_deref())
                .await
                .map(TvReply::success),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_and_legacy_tv_replies() {
        assert_eq!(
            parse_reply(r#"{"ok":true,"message":"TCL: выключен"}"#),
            TvReply {
                ok: true,
                message: "TCL: выключен".into()
            }
        );
        assert_eq!(
            parse_reply(r#"{"ok":false,"message":"телевизоров несколько"}"#),
            TvReply {
                ok: false,
                message: "телевизоров несколько".into()
            }
        );
        // Old text-only server: known failures must not become success.
        assert!(!parse_reply("TCL Smart TV Pro: не удалось выключить").ok);
        assert!(!parse_reply("Ошибка: телевизоров несколько, укажи какой").ok);
        assert!(parse_reply("TCL Smart TV Pro: выключен, громкость 25 из 100").ok);
    }
}
