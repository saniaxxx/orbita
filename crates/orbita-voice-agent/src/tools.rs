//! One turn with tools. The model may ask for `search`; the station then
//! hears «Сейчас поищу.» at once and «Ещё ищу.» while the search runs, and the
//! model answers from the results in a second pass without tools.

use anyhow::Result;
use orbita_mcp_client::McpClient;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::{Config, SearchConfig};
use crate::llm::{self, Measurement, Piece, ToolCall};

/// Longest search result handed to the model: a few snippets, not a page.
const RESULT_CHARS: usize = 2500;
/// Tool calls served in one turn; more are answered with a refusal.
const MAX_CALLS: usize = 2;

pub struct SearchTool {
    config: SearchConfig,
    client: McpClient,
}

impl SearchTool {
    pub fn new(config: SearchConfig) -> Self {
        let client =
            McpClient::new(config.url.clone(), config.token.clone()).with_timeout(config.timeout);
        Self { config, client }
    }

    /// The OpenAI `tools` value offered to the model.
    pub fn schema() -> Value {
        json!([{
            "type": "function",
            "function": {
                "name": "search",
                "description": "Поиск в интернете свежих сведений: погода в любом городе, курс валют, новости, цены, расписания, восход и закат, события.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Поисковый запрос по-русски. Город не назван — не переспрашивай, ищи без города: домашний город подставится сам."}
                    },
                    "required": ["query"]
                }
            }
        }])
    }

    /// Run one search; say `wait_say` every `wait` while it is not done.
    async fn run(&self, query: &str, say: &mut Sayer<'_>) -> String {
        let call = self
            .client
            .call_text("search", json!({"query": query, "limit": 5}));
        tokio::pin!(call);
        let mut waits = 0;
        let result = loop {
            tokio::select! {
                result = &mut call => break result,
                _ = tokio::time::sleep(self.config.wait), if waits < self.config.wait_max => {
                    waits += 1;
                    say.say(&self.config.wait_say);
                }
            }
        };
        match result {
            Ok(text) => truncate(&text, RESULT_CHARS),
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "search failed");
                "Поиск не удался.".to_owned()
            }
        }
    }
}

/// The turn's result: `spoken` is everything sent to the station in order
/// (the model's words and the agent's own phrases), `answer` only the model's
/// words, which go to the history.
pub struct Turn {
    pub measurement: Measurement,
    pub spoken: String,
    pub answer: String,
}

/// Sends the agent's own phrases and keeps them in the spoken text.
struct Sayer<'a> {
    out: &'a mpsc::UnboundedSender<Piece>,
    spoken: String,
}

impl Sayer<'_> {
    fn say(&mut self, phrase: &str) {
        let phrase = format!("{} ", phrase.trim());
        self.spoken.push_str(&phrase);
        let _ = self.out.send(Piece::Say(phrase));
    }
}

pub async fn answer(
    config: &Config,
    search: Option<&SearchTool>,
    text: &str,
    history: &[(String, String)],
    out: &mpsc::UnboundedSender<Piece>,
) -> Result<Turn> {
    let mut messages = llm::messages(config, text, history);
    let tools = search.map(|_| SearchTool::schema());
    let first = llm::chat(config, &messages, tools.as_ref(), Some(out)).await?;
    let Some(search) = search.filter(|_| !first.tool_calls.is_empty()) else {
        return Ok(Turn {
            spoken: first.text.clone(),
            answer: first.text.clone(),
            measurement: first,
        });
    };

    let mut say = Sayer {
        out,
        spoken: first.text.clone(),
    };
    say.say(&search.config.say);
    messages.push(assistant_with_calls(&first.text, &first.tool_calls));
    for (index, call) in first.tool_calls.iter().enumerate() {
        let result = match query(call) {
            Some(query) if index < MAX_CALLS => {
                let query = with_city(&query, search.config.city.as_deref());
                tracing::info!(query = %query, "search");
                search.run(&query, &mut say).await
            }
            _ => "Этот инструмент недоступен.".to_owned(),
        };
        messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": result}));
    }

    let second = llm::chat(config, &messages, None, Some(out)).await?;
    let answer = format!("{}{}", first.text, second.text);
    let spoken = format!("{}{}", say.spoken, second.text);
    Ok(Turn {
        measurement: Measurement {
            prompt_tokens: second.prompt_tokens,
            completion_tokens: second.completion_tokens,
            ttft_ms: first.ttft_ms,
            total_ms: first.total_ms + second.total_ms,
            decode_tokens_per_second: second.decode_tokens_per_second,
            text: answer.clone(),
            tool_calls: first.tool_calls,
        },
        spoken,
        answer,
    })
}

fn query(call: &ToolCall) -> Option<String> {
    if call.name != "search" {
        return None;
    }
    let arguments: Value = serde_json::from_str(&call.arguments).ok()?;
    arguments
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_owned)
}

/// Words of a weather question: without a named city it is about home.
const WEATHER: &[&str] = &[
    "погод",
    "дожд",
    "снег",
    "температур",
    "прогноз",
    "осадк",
    "ветер",
    "ветр",
    "гроз",
    "мороз",
    "закат",
    "восход",
    "солнц",
];

/// «погода» → «погода Кострома»; a query naming a place (a capitalised word)
/// is left alone: «погода в Москве».
fn with_city(query: &str, city: Option<&str>) -> String {
    let Some(city) = city.map(str::trim).filter(|city| !city.is_empty()) else {
        return query.to_owned();
    };
    let lower = query.to_lowercase();
    let weather = WEATHER.iter().any(|stem| lower.contains(stem));
    let named = query
        .split_whitespace()
        .skip(1)
        .any(|word| word.chars().next().is_some_and(char::is_uppercase));
    if weather && !named {
        format!("{query} {city}")
    } else {
        query.to_owned()
    }
}

fn assistant_with_calls(text: &str, calls: &[ToolCall]) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": call.arguments},
            })
        })
        .collect();
    json!({"role": "assistant", "content": text, "tool_calls": calls})
}

fn truncate(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((end, _)) => text[..end].to_owned(),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    #[test]
    fn the_query_comes_from_the_arguments() {
        assert_eq!(
            query(&call("search", r#"{"query":" курс доллара "}"#)).as_deref(),
            Some("курс доллара")
        );
        assert_eq!(query(&call("search", r#"{"query":""}"#)), None);
        assert_eq!(query(&call("search", "не json")), None);
        assert_eq!(query(&call("weather", r#"{"query":"x"}"#)), None);
    }

    #[test]
    fn phrases_are_sent_at_once_and_kept_in_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut say = Sayer {
            out: &tx,
            spoken: String::new(),
        };
        say.say("Сейчас поищу.");
        say.say(" Ещё ищу. ");
        assert_eq!(say.spoken, "Сейчас поищу. Ещё ищу. ");
        assert_eq!(rx.try_recv().unwrap(), Piece::Say("Сейчас поищу. ".into()));
        assert_eq!(rx.try_recv().unwrap(), Piece::Say("Ещё ищу. ".into()));
    }

    #[test]
    fn weather_without_a_place_is_at_home() {
        let city = Some("Кострома");
        assert_eq!(with_city("погода", city), "погода Кострома");
        assert_eq!(with_city("Погода завтра", city), "Погода завтра Кострома");
        assert_eq!(
            with_city("время заката сегодня", city),
            "время заката сегодня Кострома"
        );
        assert_eq!(
            with_city("погода в Москве завтра", city),
            "погода в Москве завтра"
        );
        assert_eq!(with_city("курс доллара", city), "курс доллара");
        assert_eq!(with_city("погода", None), "погода");
    }

    #[test]
    fn long_results_are_cut_on_a_char_boundary() {
        assert_eq!(truncate("абвгд", 3), "абв");
        assert_eq!(truncate("аб", 3), "аб");
    }
}
