use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::Config;

/// What the agent streams to the adapter: model text, or a phrase of its own
/// («Сейчас поищу.») that must be spoken at once, not held for a sentence end.
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Delta(String),
    Say(String),
}

/// One tool call the model asked for; `arguments` is the raw JSON text.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Measurement {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_ms: Option<f64>,
    pub total_ms: f64,
    pub decode_tokens_per_second: Option<f64>,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Default)]
struct StreamState {
    text: String,
    tool_calls: Vec<ToolCall>,
    first_delta: Option<Instant>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

/// One streamed chat completion. Measures from request start to the first
/// content delta, then to the end of the stream.
pub async fn measure_once(config: &Config, text: &str) -> Result<Measurement> {
    measure_with(config, text, &[], None).await
}

/// Same as [`measure_once`], forwarding every content delta to `deltas` as it
/// arrives so the caller can speak before the answer is complete. `history`
/// holds the earlier (user, assistant) pairs of the session.
pub async fn measure_streaming(
    config: &Config,
    text: &str,
    history: &[(String, String)],
    deltas: &mpsc::UnboundedSender<Piece>,
) -> Result<Measurement> {
    measure_with(config, text, history, Some(deltas)).await
}

async fn measure_with(
    config: &Config,
    text: &str,
    history: &[(String, String)],
    deltas: Option<&mpsc::UnboundedSender<Piece>>,
) -> Result<Measurement> {
    chat(config, &messages(config, text, history), None, deltas).await
}

/// The system prompt, the earlier exchanges and the new phrase.
pub fn messages(config: &Config, text: &str, history: &[(String, String)]) -> Vec<Value> {
    let mut messages = Vec::new();
    if !config.system_prompt.trim().is_empty() {
        messages.push(json!({"role": "system", "content": config.system_prompt}));
    }
    for (user, assistant) in history {
        messages.push(json!({"role": "user", "content": user}));
        messages.push(json!({"role": "assistant", "content": assistant}));
    }
    messages.push(json!({"role": "user", "content": text}));
    messages
}

/// One streamed chat completion over `messages`, with `tools` offered when
/// given. Content deltas go to `deltas`; tool calls come back whole.
pub async fn chat(
    config: &Config,
    messages: &[Value],
    tools: Option<&Value>,
    deltas: Option<&mpsc::UnboundedSender<Piece>>,
) -> Result<Measurement> {
    let mut body = json!({
        "model": config.model,
        "messages": messages,
        "max_tokens": config.max_tokens,
        "temperature": config.temperature,
        // The model appends an offer to continue; stop before it instead of
        // hitting max_tokens mid-word. A blank line alone is not a stop:
        // stories have paragraphs.
        "stop": ["\n\nЕсли хочешь", "\n\nЕсли нужно", ". Если хочешь", ". Если нужно"],
        "stream": true,
        "stream_options": {"include_usage": true},
        "chat_template_kwargs": {"enable_thinking": config.enable_thinking},
    });
    if let Some(tools) = tools {
        body["tools"] = tools.clone();
    }

    let client = http_client()?;
    let started = Instant::now();
    let mut request = client.post(config.chat_url()).json(&body);
    if let Some(key) = config.api_key.as_deref() {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.context("POST chat/completions")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("backend returned {status}: {body}");
    }

    let mut state = StreamState::default();
    let mut stream = response.bytes_stream();
    let mut pending = Vec::new();
    while let Some(chunk) = stream.next().await {
        pending.extend_from_slice(&chunk.context("reading the SSE stream")?);
        while let Some((end, separator)) = sse_line_end(&pending) {
            let line: Vec<u8> = pending.drain(..end + separator).collect();
            if handle_sse_line(&line[..end], &mut state, deltas) {
                return Ok(finish(state, started));
            }
        }
    }
    if !pending.is_empty() && handle_sse_line(&pending, &mut state, deltas) {
        return Ok(finish(state, started));
    }
    Ok(finish(state, started))
}

const HTTP_TIMEOUT: Duration = Duration::from_secs(180);

/// One shared HTTP client: building a client per turn allocates a new
/// connection pool and TLS configuration every time.
fn http_client() -> Result<reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("building the HTTP client")?;
    let _ = CLIENT.set(built.clone());
    Ok(CLIENT.get().cloned().unwrap_or(built))
}

/// Finds the next SSE line terminator: `\n`, `\r\n` or `\r`. A trailing `\r`
/// is held until the next chunk so a `\r\n` split across chunks is one
/// separator.
fn sse_line_end(pending: &[u8]) -> Option<(usize, usize)> {
    for (index, byte) in pending.iter().enumerate() {
        match byte {
            b'\n' => return Some((index, 1)),
            b'\r' => {
                return match pending.get(index + 1) {
                    Some(b'\n') => Some((index, 2)),
                    Some(_) => Some((index, 1)),
                    None => None,
                };
            }
            _ => {}
        }
    }
    None
}

/// Handles one SSE line. Returns `true` for the `[DONE]` marker.
fn handle_sse_line(
    line: &[u8],
    state: &mut StreamState,
    deltas: Option<&mpsc::UnboundedSender<Piece>>,
) -> bool {
    let line = String::from_utf8_lossy(line);
    let Some(data) = line.trim().strip_prefix("data:") else {
        return false;
    };
    let data = data.trim();
    if data == "[DONE]" {
        return true;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return false;
    };
    let content = apply_chunk(&value, state);
    if let Some(deltas) = deltas
        && !content.is_empty()
    {
        let _ = deltas.send(Piece::Delta(content.to_owned()));
    }
    false
}

/// Applies one SSE payload and returns the content delta it carried.
fn apply_chunk<'a>(value: &'a Value, state: &mut StreamState) -> &'a str {
    if let Some(usage) = value.get("usage") {
        if let Some(tokens) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            state.prompt_tokens = Some(tokens);
        }
        if let Some(tokens) = usage.get("completion_tokens").and_then(Value::as_u64) {
            state.completion_tokens = Some(tokens);
        }
    }
    let Some(choices) = value.get("choices").and_then(Value::as_array) else {
        return "";
    };
    let choice = choices
        .iter()
        .find(|choice| choice.get("index").and_then(Value::as_u64) == Some(0))
        .or_else(|| choices.first());
    let Some(choice) = choice else {
        return "";
    };
    let Some(delta) = choice.pointer("/delta") else {
        return "";
    };
    let part = delta
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reasoning = delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !part.is_empty() || !reasoning.is_empty() {
        state.first_delta.get_or_insert_with(Instant::now);
    }
    for call in delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        if state.tool_calls.len() <= index {
            state.tool_calls.resize(index + 1, ToolCall::default());
        }
        let slot = &mut state.tool_calls[index];
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            slot.id = id.to_owned();
        }
        if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
            slot.name.push_str(name);
        }
        if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str) {
            slot.arguments.push_str(arguments);
        }
    }
    state.text.push_str(part);
    part
}

fn finish(state: StreamState, started: Instant) -> Measurement {
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let ttft_ms = state
        .first_delta
        .map(|first| first.duration_since(started).as_secs_f64() * 1000.0);
    let decode_tokens_per_second = match (state.completion_tokens, ttft_ms) {
        (Some(tokens), Some(ttft)) if total_ms > ttft => {
            Some(tokens as f64 / ((total_ms - ttft) / 1000.0))
        }
        _ => None,
    };
    Measurement {
        prompt_tokens: state.prompt_tokens,
        completion_tokens: state.completion_tokens,
        ttft_ms,
        total_ms,
        decode_tokens_per_second,
        text: state.text,
        tool_calls: state
            .tool_calls
            .into_iter()
            .filter(|call| !call.name.is_empty())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_delta_sets_ttft_and_usage_is_kept() {
        let mut state = StreamState::default();
        let chunk = json!({"choices": [{"delta": {"content": "При"}}]});
        let delta = apply_chunk(&chunk, &mut state);
        assert_eq!(delta, "При");
        assert!(state.first_delta.is_some());
        assert_eq!(state.text, "При");
        apply_chunk(
            &json!({"choices": [], "usage": {"prompt_tokens": 42, "completion_tokens": 3}}),
            &mut state,
        );
        assert_eq!(state.prompt_tokens, Some(42));
        assert_eq!(state.completion_tokens, Some(3));
    }

    #[test]
    fn sse_line_end_accepts_lf_crlf_and_cr() {
        assert_eq!(sse_line_end(b"data: x\nrest"), Some((7, 1)));
        assert_eq!(sse_line_end(b"data: x\r\nrest"), Some((7, 2)));
        assert_eq!(sse_line_end(b"data: x\rrest"), Some((7, 1)));
        assert_eq!(sse_line_end(b"data: x\r"), None);
    }

    #[test]
    fn only_choice_zero_is_applied() {
        let mut state = StreamState::default();
        let chunk = json!({"choices": [
            {"index": 0, "delta": {"content": "А"}},
            {"index": 1, "delta": {"content": "Б"}}
        ]});
        let delta = apply_chunk(&chunk, &mut state);
        assert_eq!(delta, "А");
        assert_eq!(state.text, "А");
    }

    #[test]
    fn streamed_tool_call_is_assembled() {
        let mut state = StreamState::default();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "search", "arguments": "{"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"query\":\"погода"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": " в Костроме\"}"}}]}}]}),
        ] {
            assert_eq!(apply_chunk(&chunk, &mut state), "");
        }
        let measurement = finish(state, Instant::now());
        assert_eq!(
            measurement.tool_calls,
            [ToolCall {
                id: "c1".into(),
                name: "search".into(),
                arguments: r#"{"query":"погода в Костроме"}"#.into(),
            }]
        );
    }

    #[test]
    fn reasoning_delta_counts_as_first_token() {
        let mut state = StreamState::default();
        apply_chunk(
            &json!({"choices": [{"delta": {"reasoning_content": "думаю"}}]}),
            &mut state,
        );
        assert!(state.first_delta.is_some());
        assert!(state.text.is_empty());
    }
}
