use std::time::Instant;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::Config;

#[derive(Debug, Clone, Serialize, Default)]
pub struct Measurement {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_ms: Option<f64>,
    pub total_ms: f64,
    pub decode_tokens_per_second: Option<f64>,
    pub text: String,
}

#[derive(Default)]
struct StreamState {
    text: String,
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
    deltas: &mpsc::UnboundedSender<String>,
) -> Result<Measurement> {
    measure_with(config, text, history, Some(deltas)).await
}

async fn measure_with(
    config: &Config,
    text: &str,
    history: &[(String, String)],
    deltas: Option<&mpsc::UnboundedSender<String>>,
) -> Result<Measurement> {
    let mut messages = Vec::new();
    if !config.system_prompt.trim().is_empty() {
        messages.push(json!({"role": "system", "content": config.system_prompt}));
    }
    for (user, assistant) in history {
        messages.push(json!({"role": "user", "content": user}));
        messages.push(json!({"role": "assistant", "content": assistant}));
    }
    messages.push(json!({"role": "user", "content": text}));
    let body = json!({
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

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .context("building the HTTP client")?;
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
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                return Ok(finish(state, started));
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let content = apply_chunk(&value, &mut state);
            if let Some(deltas) = deltas
                && !content.is_empty()
            {
                let _ = deltas.send(content.to_owned());
            }
        }
    }
    Ok(finish(state, started))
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
    let mut content = "";
    for choice in choices {
        let Some(delta) = choice.pointer("/delta") else {
            continue;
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
        state.text.push_str(part);
        content = part;
    }
    content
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
