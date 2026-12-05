//! Fast path for current-information questions that need web search.
//!
//! Only explicit, time-sensitive topics are routed here. The adapter talks to
//! `orbita-mcp-search` directly; Hermes is not in the loop for these turns.

use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::json;

use orbita_mcp_client::McpClient;

const SEARCH_TERMS: &[&str] = &[
    "погода",
    "погоду",
    "погодой",
    "курс",
    "курса",
    "новости",
    "новостей",
    "пробки",
    "пробках",
    "расписание",
    "расписания",
    "цена",
    "цены",
    "стоимость",
];

/// `true` only for a narrow set of questions that cannot be answered from
/// model memory (weather, rates, news, traffic, schedules, prices).
pub fn looks_like_search(text: &str) -> bool {
    let normalized = text.to_lowercase().replace('ё', "е");
    normalized
        .split(|character: char| !character.is_alphanumeric())
        .any(|token| SEARCH_TERMS.contains(&token))
}

#[async_trait]
pub trait SearchCommands: Send + Sync {
    async fn search(&self, query: &str, limit: u32) -> Result<String>;
}

pub struct McpSearch {
    client: McpClient,
}

impl McpSearch {
    pub fn new(url: impl Into<String>, token: Option<String>) -> Self {
        Self {
            // A DDG request can take the service's 8 s upstream timeout.
            client: McpClient::new(url, token).with_timeout(Duration::from_secs(20)),
        }
    }
}

#[async_trait]
impl SearchCommands for McpSearch {
    async fn search(&self, query: &str, limit: u32) -> Result<String> {
        self.client
            .call_text("search", json!({"query": query, "limit": limit}))
            .await
            .context("calling the search MCP")
    }
}

pub struct SearchFastPath {
    commands: std::sync::Arc<dyn SearchCommands>,
}

impl SearchFastPath {
    pub fn new(commands: std::sync::Arc<dyn SearchCommands>) -> Self {
        Self { commands }
    }

    pub fn looks_like(&self, text: &str) -> bool {
        looks_like_search(text)
    }

    /// Returns `None` for a non-search phrase, or the search outcome.
    pub async fn run(&self, text: &str) -> Option<Result<String>> {
        if !self.looks_like(text) {
            return None;
        }
        let query = text.trim().trim_end_matches('?').trim().to_owned();
        if query.is_empty() {
            return None;
        }
        Some(
            self.commands
                .search(&query, 3)
                .await
                .map(|raw| answer_from_results(&raw)),
        )
    }
}

/// `orbita-mcp-search` formats results as numbered blocks: title, URL, snippet.
/// Speak only the first snippet; titles/URLs are noise in a voice reply.
fn answer_from_results(raw: &str) -> String {
    let first = raw.split("\n\n").next().unwrap_or(raw).trim();
    let lines: Vec<&str> = first
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if let Some(snippet) = lines.get(2)
        && !snippet.is_empty()
        && !snippet.starts_with("http")
    {
        return format!("Поиск: {snippet}");
    }
    lines
        .first()
        .map(|title| format!("Поиск: {title}"))
        .unwrap_or_else(|| "Поиск не дал результатов.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_time_sensitive_questions() {
        assert!(looks_like_search("какая сегодня погода в Москве?"));
        assert!(looks_like_search("какой курс доллара"));
        assert!(!looks_like_search("включи свет в гостиной"));
        assert!(!looks_like_search("кто такой Пушкин"));
    }

    #[test]
    fn speaks_the_first_snippet() {
        let raw = "1. Погода в Москве\nhttps://example.test\nСейчас −8°, пасмурно.\n\n2. Другое\nhttps://example.test/2\nНет.";
        assert_eq!(answer_from_results(raw), "Поиск: Сейчас −8°, пасмурно.");
    }
}
