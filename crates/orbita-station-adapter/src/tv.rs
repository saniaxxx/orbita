//! Fast path for TV power and volume commands.
//!
//! The TV MCP already resolves rooms and device names. This module only
//! recognizes the small, unambiguous voice commands and forwards them to
//! `orbita-tv`; anything else (apps, search, arbitrary keys) stays with the
//! core.

use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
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

impl TvIntent {
    pub fn dry_run_reply(&self) -> &'static str {
        match self {
            Self::Power { on: true, .. } => "Проверка: включила бы телевизор.",
            Self::Power { on: false, .. } => "Проверка: выключила бы телевизор.",
            Self::Volume { .. } => "Проверка: изменила бы громкость телевизора.",
            Self::State { .. } => "Проверка: проверила бы состояние телевизора.",
        }
    }
}

/// `None` means the phrase is not a TV power/volume command.
pub fn parse(text: &str, event_room: Option<&str>) -> Option<TvIntent> {
    let normalized = normalize(text);
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if !tokens.iter().any(|token| {
        matches!(*token, "тв" | "телевизор" | "телик" | "телек" | "сбер")
            || token.starts_with("телевизор")
            || token.starts_with("телик")
    }) {
        return None;
    }
    if tokens.iter().any(|token| {
        token.starts_with("свет") || token.starts_with("ламп") || token.starts_with("люстр")
    }) {
        return None;
    }
    let room = extract_room(&tokens).or_else(|| event_room.map(str::to_owned));
    let volume_word = tokens.iter().any(|token| {
        matches!(
            *token,
            "громче" | "тише" | "громкость" | "звук" | "погромче" | "потише"
        )
    });
    if volume_word {
        let action = if tokens
            .iter()
            .any(|token| matches!(*token, "громче" | "погромче"))
        {
            "up"
        } else if tokens
            .iter()
            .any(|token| matches!(*token, "тише" | "потише"))
        {
            "down"
        } else if let Some(level) = tokens.iter().find_map(|token| token.parse::<u32>().ok()) {
            return Some(TvIntent::Volume {
                action: "set".to_owned(),
                level: Some(level.min(100)),
                room,
            });
        } else {
            "up"
        };
        return Some(TvIntent::Volume {
            action: action.to_owned(),
            level: None,
            room,
        });
    }
    if tokens.iter().any(|token| {
        matches!(
            *token,
            "статус" | "состояние" | "включен" | "выключен" | "работает"
        )
    }) {
        return Some(TvIntent::State { room });
    }
    let on = tokens.iter().any(|token| {
        ["включ", "запуст", "подним", "вруб"]
            .iter()
            .any(|stem| token.starts_with(stem))
    });
    let off = tokens.iter().any(|token| {
        ["выключ", "отключ", "погас", "выруб", "затуш"]
            .iter()
            .any(|stem| token.starts_with(stem))
    });
    match (on, off) {
        (true, false) => Some(TvIntent::Power { on: true, room }),
        (false, true) => Some(TvIntent::Power { on: false, room }),
        _ => None,
    }
}

fn extract_room(tokens: &[&str]) -> Option<String> {
    for (index, token) in tokens.iter().enumerate() {
        if matches!(*token, "в" | "во" | "на") {
            let next = tokens.get(index + 1)?;
            if next.chars().all(char::is_alphabetic) && !is_tv_word(next) {
                return Some((*next).to_owned());
            }
        }
    }
    None
}

fn is_tv_word(token: &str) -> bool {
    matches!(token, "тв" | "телевизор" | "телик" | "телек" | "сбер")
}

fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = true;
    for character in text.trim().to_lowercase().replace('ё', "е").chars() {
        if character.is_alphanumeric() {
            out.push(character);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    out.trim().to_owned()
}

#[async_trait]
pub trait TvCommands: Send + Sync {
    async fn power(&self, device: Option<&str>, on: bool) -> Result<String>;
    async fn volume(
        &self,
        device: Option<&str>,
        action: &str,
        level: Option<u32>,
    ) -> Result<String>;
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
}

#[async_trait]
impl TvCommands for McpTv {
    async fn power(&self, device: Option<&str>, on: bool) -> Result<String> {
        self.call("power", json!({"device": device, "on": on}))
            .await
    }

    async fn volume(
        &self,
        device: Option<&str>,
        action: &str,
        level: Option<u32>,
    ) -> Result<String> {
        self.call(
            "volume",
            json!({"device": device, "action": action, "level": level}),
        )
        .await
    }

    async fn state(&self, device: Option<&str>) -> Result<String> {
        self.call("state", json!({"device": device})).await
    }
}

pub struct TvFastPath {
    commands: std::sync::Arc<dyn TvCommands>,
}

impl TvFastPath {
    pub fn new(commands: std::sync::Arc<dyn TvCommands>) -> Self {
        Self { commands }
    }

    pub fn recognize(&self, text: &str, event_room: Option<&str>) -> Option<TvIntent> {
        parse(text, event_room)
    }

    pub async fn execute(&self, intent: &TvIntent) -> Result<String> {
        match intent {
            TvIntent::Power { on, room } => self.commands.power(room.as_deref(), *on).await,
            TvIntent::Volume {
                action,
                level,
                room,
            } => self.commands.volume(room.as_deref(), action, *level).await,
            TvIntent::State { room } => self.commands.state(room.as_deref()).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_power_and_room() {
        assert_eq!(
            parse("Алиса, выключи телевизор в гостиной", None),
            Some(TvIntent::Power {
                on: false,
                room: Some("гостиной".to_owned())
            })
        );
        assert_eq!(
            parse("включи телевизор", Some("детская")),
            Some(TvIntent::Power {
                on: true,
                room: Some("детская".to_owned())
            })
        );
    }

    #[test]
    fn recognizes_volume() {
        assert_eq!(
            parse("сделай громче телевизор в детской", None),
            Some(TvIntent::Volume {
                action: "up".to_owned(),
                level: None,
                room: Some("детской".to_owned())
            })
        );
        assert_eq!(
            parse("громкость телевизора 40", None),
            Some(TvIntent::Volume {
                action: "set".to_owned(),
                level: Some(40),
                room: None
            })
        );
    }

    #[test]
    fn ignores_non_tv_phrases() {
        assert_eq!(parse("выключи свет в гостиной", None), None);
        assert_eq!(parse("включи телевизор и свет", None), None);
    }
}
