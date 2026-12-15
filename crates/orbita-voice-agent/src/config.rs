use anyhow::{Context, Result};

use crate::prompt::SYSTEM_PROMPT;

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub system_prompt: String,
    pub enable_thinking: bool,
    /// Model context in tokens (`LLM_CTX_SIZE`, shared with llama-server): the
    /// history grows until the prompt fills it.
    pub context_tokens: usize,
    /// Sessions idle longer than this forget their history.
    pub history_idle: std::time::Duration,
}

/// Defaults match the stand (`deploy/env/llm.env` on CT113): llama-server on
/// localhost with the Nemotron model and its 65536-token context.
const DEFAULT_LLM_BASE_URL: &str = "http://127.0.0.1:8091/v1";
const DEFAULT_LLM_MODEL: &str = "Nemotron-3.5-Bolt-E4B-Heretic";
const DEFAULT_LLM_CTX_SIZE: usize = 65_536;

impl Config {
    pub fn from_env() -> Result<Self> {
        let base_url = std::env::var("LLM_BASE_URL")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_LLM_BASE_URL.to_owned());
        let model = std::env::var("LLM_MODEL")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_owned());
        let api_key = std::env::var("LLM_API_KEY")
            .ok()
            .filter(|value| !value.is_empty());
        let max_tokens = env_number("AGENT_MAX_TOKENS", 64)?;
        let temperature = env_number("AGENT_TEMPERATURE", 0.6)?;
        let system_prompt = std::env::var("AGENT_SYSTEM_PROMPT")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| SYSTEM_PROMPT.to_owned());
        let enable_thinking = matches!(
            std::env::var("AGENT_ENABLE_THINKING")
                .ok()
                .as_deref()
                .map(str::to_lowercase)
                .as_deref(),
            Some("1" | "true" | "yes" | "on")
        );
        let context_tokens = env_number("LLM_CTX_SIZE", DEFAULT_LLM_CTX_SIZE)?;
        let history_idle =
            std::time::Duration::from_secs(env_number("AGENT_HISTORY_IDLE_SECS", 86_400)?);
        Ok(Self {
            base_url,
            model,
            api_key,
            max_tokens,
            temperature,
            system_prompt,
            enable_thinking,
            context_tokens,
            history_idle,
        })
    }

    pub fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

fn env_number<T>(key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr + Copy,
    T::Err: std::fmt::Display,
{
    match std::env::var(key).ok().filter(|value| !value.is_empty()) {
        Some(value) => value
            .parse()
            .map_err(|error| anyhow::anyhow!("{key}: {error}"))
            .context("invalid environment value"),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_stand_environment() {
        assert_eq!(DEFAULT_LLM_BASE_URL, "http://127.0.0.1:8091/v1");
        assert_eq!(DEFAULT_LLM_MODEL, "Nemotron-3.5-Bolt-E4B-Heretic");
        assert_eq!(DEFAULT_LLM_CTX_SIZE, 65_536);
    }

    #[test]
    fn chat_url_does_not_double_slash() {
        let config = Config {
            base_url: "http://127.0.0.1:8090/v1/".into(),
            model: "x".into(),
            api_key: None,
            max_tokens: 1,
            temperature: 0.0,
            system_prompt: String::new(),
            enable_thinking: false,
            context_tokens: 4096,
            history_idle: std::time::Duration::from_secs(300),
        };
        assert_eq!(
            config.chat_url(),
            "http://127.0.0.1:8090/v1/chat/completions"
        );
    }
}
