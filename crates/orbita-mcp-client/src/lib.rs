//! Minimal MCP client for orbita services.
//!
//! One long-lived streamable-HTTP session, tool calls by name, bearer token
//! from configuration. Reconnects once when a call fails fast, so a restarted
//! server does not need an adapter restart. A call that times out is never
//! repeated: the server may still be running it, and a second attempt would
//! duplicate the action and double the wait. Tool results are expected to be
//! JSON text (that is what the orbita MCP servers return); a non-JSON text
//! result is an error, not a silently empty value.

use std::{future::Future, time::Duration};

use anyhow::{Context, Result, anyhow};
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    service::RunningService,
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use tokio::sync::Mutex;

type Session = RunningService<RoleClient, ()>;

/// Outcome of one attempt: the call itself finished (with or without an
/// error), or the attempt deadline passed while it was still running.
enum Attempt<T> {
    Done(Result<T>),
    TimedOut,
}

pub struct McpClient {
    uri: String,
    token: Option<String>,
    call_timeout: Duration,
    session: Mutex<Option<Session>>,
}

impl McpClient {
    pub fn new(uri: impl Into<String>, token: Option<String>) -> Self {
        Self {
            uri: uri.into(),
            token: token.filter(|token| !token.trim().is_empty()),
            call_timeout: Duration::from_secs(3),
            session: Mutex::new(None),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// Call a tool and parse its text result as JSON. The first call performs
    /// the MCP handshake; later calls reuse the session.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        let mut session = self.session.lock().await;
        if session.is_none() {
            *session = Some(self.connect().await?);
        }
        let current = session.as_ref().expect("connected above");
        match self
            .attempt(tool, call_with(current, tool, &arguments))
            .await
        {
            Attempt::Done(Ok(value)) => Ok(value),
            Attempt::Done(Err(error)) => {
                tracing::warn!(%error, tool, "mcp call failed; reconnecting");
                *session = None;
                let fresh = self.connect().await?;
                let value = match self
                    .attempt(tool, call_with(&fresh, tool, &arguments))
                    .await
                {
                    Attempt::Done(result) => result?,
                    Attempt::TimedOut => return Err(self.timeout_error(tool)),
                };
                *session = Some(fresh);
                Ok(value)
            }
            Attempt::TimedOut => {
                // Do not repeat the call: the server may still be running it,
                // and the retry would double the wait past the caller's
                // deadline. Drop the session so the next call reconnects.
                *session = None;
                Err(self.timeout_error(tool))
            }
        }
    }

    /// Call a tool that returns plain text rather than JSON.
    pub async fn call_text(&self, tool: &str, arguments: Value) -> Result<String> {
        let mut session = self.session.lock().await;
        if session.is_none() {
            *session = Some(self.connect().await?);
        }
        let current = session.as_ref().expect("connected above");
        match self
            .attempt(tool, call_text_with(current, tool, &arguments))
            .await
        {
            Attempt::Done(Ok(value)) => Ok(value),
            Attempt::Done(Err(error)) => {
                tracing::warn!(%error, tool, "mcp text call failed; reconnecting");
                *session = None;
                let fresh = self.connect().await?;
                let value = match self
                    .attempt(tool, call_text_with(&fresh, tool, &arguments))
                    .await
                {
                    Attempt::Done(result) => result?,
                    Attempt::TimedOut => return Err(self.timeout_error(tool)),
                };
                *session = Some(fresh);
                Ok(value)
            }
            Attempt::TimedOut => {
                *session = None;
                Err(self.timeout_error(tool))
            }
        }
    }

    async fn attempt<T>(&self, tool: &str, call: impl Future<Output = Result<T>>) -> Attempt<T> {
        match tokio::time::timeout(self.call_timeout, call).await {
            Ok(result) => Attempt::Done(result),
            Err(_) => {
                tracing::warn!(tool, timeout = ?self.call_timeout, "mcp call timed out; not retrying");
                Attempt::TimedOut
            }
        }
    }

    fn timeout_error(&self, tool: &str) -> anyhow::Error {
        anyhow!("tool {tool} timed out after {:?}", self.call_timeout)
    }

    async fn connect(&self) -> Result<Session> {
        let mut config = StreamableHttpClientTransportConfig::with_uri(self.uri.clone());
        if let Some(token) = &self.token {
            // rmcp passes this value to reqwest's `bearer_auth`, which adds the
            // `Bearer ` prefix itself. A full header value here would be sent
            // as `Bearer Bearer <token>` and rejected with 401.
            config.auth_header = Some(token.clone());
        }
        // The handshake has its own timeout: a hung server must not hold a
        // station turn for the core timeout.
        let transport = StreamableHttpClientTransport::from_config(config);
        tokio::time::timeout(Duration::from_secs(5), ().serve(transport))
            .await
            .map_err(|_| anyhow!("mcp handshake with {} timed out", self.uri))?
            .context("mcp handshake")
    }
}

async fn call_with(session: &Session, tool: &str, arguments: &Value) -> Result<Value> {
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("arguments of {tool} must be a JSON object"))?;
    let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
    let result = session
        .call_tool(params)
        .await
        .with_context(|| format!("calling tool {tool}"))?;
    parse_result(tool, result)
}

async fn call_text_with(session: &Session, tool: &str, arguments: &Value) -> Result<String> {
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("arguments of {tool} must be a JSON object"))?;
    let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
    let result = session
        .call_tool(params)
        .await
        .with_context(|| format!("calling tool {tool}"))?;
    let text = result
        .content
        .iter()
        .find_map(|block| block.as_text())
        .map(|text| text.text.clone())
        .unwrap_or_default();
    if result.is_error == Some(true) {
        return Err(anyhow!(
            "tool {tool} failed: {}",
            if text.is_empty() { "<no text>" } else { &text }
        ));
    }
    Ok(text)
}

fn parse_result(tool: &str, result: CallToolResult) -> Result<Value> {
    let text = result
        .content
        .iter()
        .find_map(|block| block.as_text())
        .map(|text| text.text.clone())
        .unwrap_or_default();
    if result.is_error == Some(true) {
        return Err(anyhow!(
            "tool {tool} failed: {}",
            if text.is_empty() { "<no text>" } else { &text }
        ));
    }
    if let Some(value) = result.structured_content {
        return Ok(value);
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text)
        .with_context(|| format!("tool {tool} returned non-JSON text: {text}"))
}
