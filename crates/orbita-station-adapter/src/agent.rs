//! Voice agent client.
//!
//! The bridge owns the long-lived agent gateway connection and exposes one
//! streamed `POST /turn` per station turn. The adapter keeps the station
//! protocol and sentence split here; no OpenAI-compatible endpoint is used.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::Utc;
use orbita_contracts::{DeviceAction, InboundEvent, InputKind};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::core::{Core, CoreTurn, voice_user_message};
use crate::speech::Sentences;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Voice bridge base, e.g. `http://192.168.250.106:8082`.
    pub base_url: String,
    pub timeout: Duration,
    /// Send the utterance as-is: the OpenAI-style prefix and clock are added
    /// by the custom core, not by this adapter.
    pub raw_text: bool,
    /// Shortest part sent to TTS: the reply is cut at the next punctuation
    /// mark once a part has this many characters (`STREAM_MIN_CHARS`).
    pub min_part_chars: usize,
}

pub struct AgentCore {
    config: AgentConfig,
    http: reqwest::Client,
}

impl AgentCore {
    pub fn new(config: AgentConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .context("building the voice agent HTTP client")?;
        Ok(Self { config, http })
    }

    async fn run(
        &self,
        event: &InboundEvent,
        first: Option<&mpsc::UnboundedSender<String>>,
    ) -> Result<CoreTurn> {
        let url = format!("{}/turn", self.config.base_url.trim_end_matches('/'));
        let text = if self.config.raw_text {
            event.text.clone()
        } else if event.input_kind == InputKind::Voice {
            format!(
                "Отвечай по-русски. Никогда не говори, что включила, выключила \
                 или иначе выполнила действие с устройством, если это не сделал \
                 инструмент; если нужного инструмента нет, честно скажи, что не \
                 можешь. {}",
                voice_user_message(&event.text, Utc::now())
            )
        } else {
            event.text.clone()
        };
        let mut response = self
            .http
            .post(&url)
            .json(&json!({"text": text, "session_key": event.session_key}))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("voice agent returned {status}: {}", truncate(&body, 300));
        }

        let mut splitter = Sentences::new(self.config.min_part_chars);
        let mut pending = Vec::new();
        let mut spoken = String::new();
        let mut final_text = None;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("reading the voice agent stream")?
        {
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let event: Value = match serde_json::from_str(line) {
                    Ok(event) => event,
                    Err(error) => {
                        tracing::warn!(%error, line = truncate(line, 200), "unparsable bridge line");
                        continue;
                    }
                };
                match event.get("type").and_then(Value::as_str) {
                    Some("delta") => {
                        let delta = event.get("text").and_then(Value::as_str).unwrap_or("");
                        if delta.is_empty() {
                            continue;
                        }
                        spoken.push_str(delta);
                        if let Some(sink) = first {
                            for sentence in splitter.push(delta) {
                                let _ = sink.send(sentence);
                            }
                        }
                    }
                    Some("say") => {
                        // The agent's own phrase («Сейчас поищу.»): at once,
                        // after whatever the splitter still holds.
                        let phrase = event.get("text").and_then(Value::as_str).unwrap_or("");
                        if phrase.trim().is_empty() {
                            continue;
                        }
                        spoken.push_str(phrase);
                        if let Some(sink) = first {
                            let held = splitter.take();
                            if !held.trim().is_empty() {
                                let _ = sink.send(held);
                            }
                            let _ = sink.send(phrase.to_owned());
                        }
                    }
                    Some("done") => {
                        final_text = event
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned);
                    }
                    Some("error") => {
                        let error = event
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("voice agent error");
                        bail!("{}", truncate(error, 500));
                    }
                    Some("timing") => {
                        tracing::debug!(
                            seconds = event.get("seconds").and_then(|value| value.as_f64()),
                            "voice agent turn timing"
                        );
                    }
                    other => tracing::debug!(?other, "ignoring bridge event"),
                }
            }
        }

        let text = final_text.unwrap_or(spoken);
        if text.trim().is_empty() {
            bail!("voice agent returned an empty reply");
        }
        Ok(CoreTurn {
            text: text.trim().to_owned(),
            actions: Vec::<DeviceAction>::new(),
        })
    }
}

#[async_trait]
impl Core for AgentCore {
    async fn turn(&self, event: &InboundEvent) -> Result<CoreTurn> {
        self.run(event, None).await
    }

    async fn turn_streaming(
        &self,
        event: &InboundEvent,
        first: mpsc::UnboundedSender<String>,
    ) -> Result<CoreTurn> {
        self.run(event, Some(&first)).await
    }
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}
