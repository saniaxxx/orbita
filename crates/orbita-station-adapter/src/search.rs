//! Fast path for current-information questions that need web search.
//!
//! Only explicit, time-sensitive topics are routed here. The adapter talks to
//! `orbita-mcp-search` directly; the agent is not in the loop for these turns.

use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::json;

use orbita_mcp_client::McpClient;

const SEARCH_TERMS: &[&str] = &[
    "погода",
    "погоду",
    "погодой",
    "температура",
    "температуру",
    "осадки",
    "ветер",
    "курс",
    "курса",
    "котировки",
    "биржа",
    "доллар",
    "доллара",
    "евро",
    "новости",
    "новостей",
    "пробки",
    "пробках",
    "пробку",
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

/// Weather pages only include the current temperature when asked for
/// «сегодня»; «погода в Москве» returns page descriptions.
fn search_query(text: &str) -> String {
    let mut query = text
        .trim()
        .trim_end_matches('?')
        .trim()
        .to_lowercase()
        .replace('ё', "е");
    if query.contains("погод")
        && !query.contains("сегодня")
        && !query.contains("сейчас")
        && !query.contains("завтра")
    {
        query.push_str(" сегодня");
    }
    query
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
        let query = search_query(text);
        if query.is_empty() {
            return None;
        }
        Some(
            self.commands
                .search(&query, 3)
                .await
                .map(|raw| answer_from_results(&raw, &query)),
        )
    }
}

/// `orbita-mcp-search` formats results as numbered blocks: title, URL, snippet.
/// Pick the most voice-friendly snippet instead of blindly the first one:
/// navigation blurbs and cookie notices are common in the top result.
fn answer_from_results(raw: &str, query: &str) -> String {
    let query = query.to_lowercase().replace('ё', "е");
    let mut candidates: Vec<(i32, String)> = raw
        .split("\n\n")
        .enumerate()
        .filter_map(|(index, block)| {
            let lines: Vec<&str> = block
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let title = lines.first().copied().unwrap_or("");
            let snippet = lines
                .iter()
                .skip(2)
                .filter(|line| !line.starts_with("http"))
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            let candidate = if snippet.is_empty() { title } else { &snippet };
            (!candidate.is_empty()).then(|| {
                (
                    snippet_score(candidate, &query) - index as i32,
                    candidate.to_owned(),
                )
            })
        })
        .collect();
    if candidates.is_empty() {
        return "Поиск не дал результатов.".to_owned();
    }
    candidates.sort_by_key(|(score, _)| std::cmp::Reverse(*score));

    if query.contains("погод") || query.contains("температур") {
        for (_, candidate) in &candidates {
            if let Some(forecast) = weather_forecast(candidate) {
                return format!("Поиск: {forecast}");
            }
        }
        return "Поиск: не нашла прогноз погоды. Уточните город.".to_owned();
    }
    format!("Поиск: {}", truncate_spoken(&candidates[0].1))
}

/// A weather snippet often starts with a warning and only later gives the
/// forecast. Speak the forecast sentence, not the warning.
fn weather_forecast(text: &str) -> Option<String> {
    let sentence = text
        .split(". ")
        .find(|sentence| sentence.contains('°') || sentence.to_lowercase().contains("градус"))?;
    let sentence = sentence
        .split_once(": ")
        .filter(|(prefix, _)| {
            prefix
                .chars()
                .all(|character| character.is_ascii_digit() || character == ':')
        })
        .map_or(sentence, |(_, rest)| rest);
    let sentence = sentence.trim_end_matches('.').trim();
    let lower = sentence.to_lowercase();
    let forecast = if lower.starts_with("сейчас") || lower.starts_with("температура")
    {
        format!("{sentence}.")
    } else {
        format!("Сейчас {sentence}.")
    };
    Some(truncate_spoken(&forecast))
}

fn snippet_score(text: &str, query: &str) -> i32 {
    let lower = text.to_lowercase();
    let mut score = i32::from((20..=400).contains(&text.len()));
    if text.chars().any(|character| character.is_ascii_digit()) {
        score += 2;
    }
    for marker in [
        "°",
        "градус",
        "температур",
        "ветер",
        "осадк",
        "давлен",
        "влажност",
    ] {
        if lower.contains(marker) {
            score += 3;
        }
    }
    for marker in ["руб", "доллар", "евро", "курс", "котиров"] {
        if lower.contains(marker) {
            score += 3;
        }
    }
    if (query.contains("погод") || query.contains("температур")) && !query.contains("предупрежд")
    {
        if lower.contains("предупрежд") || lower.contains("гидрометцентр") {
            score -= 5;
        }
        if lower.contains('°') {
            score += 4;
        }
    }
    for noise in [
        "перейти",
        "подробнее",
        "читать",
        "войти",
        "регистрац",
        "cookie",
        "©",
        "реклама",
    ] {
        if lower.contains(noise) {
            score -= 4;
        }
    }
    score
}

/// Voice replies stay short; cut at a sentence boundary when possible.
fn truncate_spoken(text: &str) -> String {
    const LIMIT: usize = 240;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let mut end = 0;
    for (index, character) in text.char_indices() {
        if matches!(character, '.' | '!' | '?') && index > 80 {
            end = index + character.len_utf8();
            break;
        }
        if index >= LIMIT {
            end = index;
            break;
        }
    }
    if end == 0 {
        end = LIMIT.min(text.len());
    }
    format!("{}…", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_time_sensitive_questions() {
        assert!(looks_like_search("какая сегодня погода в Москве?"));
        assert!(looks_like_search("какой курс доллара"));
        assert!(looks_like_search("температура на завтра"));
        assert!(looks_like_search("какие пробки на дорогах"));
        assert!(!looks_like_search("включи свет в гостиной"));
        assert!(!looks_like_search("кто такой Пушкин"));
    }

    #[test]
    fn weather_queries_ask_for_today() {
        assert_eq!(search_query("Погода в Москве?"), "погода в москве сегодня");
        assert_eq!(search_query("какая погода"), "какая погода сегодня");
        assert_eq!(
            search_query("погода в Москве сегодня"),
            "погода в москве сегодня"
        );
        assert_eq!(search_query("курс доллара"), "курс доллара");
    }

    #[test]
    fn speaks_the_first_snippet() {
        let raw = "1. Погода в Москве\nhttps://example.test\nСейчас −8°, пасмурно.\n\n2. Другое\nhttps://example.test/2\nНет.";
        assert_eq!(
            answer_from_results(raw, "какая погода"),
            "Поиск: Сейчас −8°, пасмурно."
        );
    }

    #[test]
    fn skips_a_navigation_blurb() {
        let raw = "1. Погода\nhttps://example.test\nПерейти на сайт и читать подробнее.\n\n2. Прогноз\nhttps://example.test/2\nСейчас −8°, пасмурно, ветер 3 м/с.";
        assert_eq!(
            answer_from_results(raw, "какая погода"),
            "Поиск: Сейчас −8°, пасмурно, ветер 3 м/с."
        );
    }

    #[test]
    fn speaks_the_forecast_after_a_weather_warning() {
        let raw = "1. Погода\nhttps://example.test\nПредупреждение Гидрометцентра. Действует до 7 декабря. 07:00: −4°, пасмурно, ощущается как −10°.";
        assert_eq!(
            answer_from_results(raw, "какая погода"),
            "Поиск: Сейчас −4°, пасмурно, ощущается как −10°."
        );
    }

    #[test]
    fn skips_a_forecast_page_blurb() {
        let raw = "1. Погода\nhttps://example.test\nПогода в Москве на 14 дней, точные данные о температуре воздуха и ветре.";
        assert_eq!(
            answer_from_results(raw, "погода в москве"),
            "Поиск: не нашла прогноз погоды. Уточните город."
        );
    }

    #[test]
    fn does_not_recite_a_generic_weather_blurb() {
        let raw = "1. Погода\nhttps://example.test\nТемпература воздуха и воды, давление и влажность, скорость ветра.";
        assert_eq!(
            answer_from_results(raw, "какая погода"),
            "Поиск: не нашла прогноз погоды. Уточните город."
        );
    }

    #[test]
    fn truncates_a_long_snippet_at_a_sentence() {
        let long = format!(
            "{} Первое предложение. {}",
            "слово ".repeat(40),
            "хвост ".repeat(40)
        );
        let spoken = truncate_spoken(&long);
        assert!(spoken.ends_with('…'));
        assert!(spoken.chars().count() <= 242);
    }
}
