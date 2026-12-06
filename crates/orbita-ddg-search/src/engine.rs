//! The search-engine boundary: what the HTTP layer needs from DuckDuckGo, and
//! the error kinds that map onto HTTP statuses.

use std::fmt;

/// One organic search result, in the shape `orbita-mcp-search` consumes
/// (`title`, `url`, `content`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResult {
    pub title: String,
    pub url: String,
    pub content: String,
}

/// Why a search could not be served. The HTTP layer maps these onto statuses:
/// a DDG bot challenge (`202` or a challenge page) and an explicit refusal
/// (`403`/`429`) both become 503; transport failures and timeouts become 502.
/// No variant triggers a retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// DuckDuckGo answered with its bot challenge: HTTP 202, an
    /// `id="challenge-form"` page, or the `anomaly-modal` block. Solving or
    /// evading it is out of scope; the caller gets an honest 503.
    Challenge,
    /// DuckDuckGo refused the request (HTTP 403/429). Retrying would only
    /// deepen the block, so the request is not retried.
    Blocked(String),
    /// Transport, timeout or unexpected HTTP status.
    Upstream(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Challenge => write!(formatter, "DuckDuckGo issued a bot challenge"),
            Self::Blocked(detail) => write!(formatter, "DuckDuckGo blocked the request: {detail}"),
            Self::Upstream(detail) => write!(formatter, "DuckDuckGo request failed: {detail}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// The single dependency of the HTTP layer. `DdgEngine` is the real
/// implementation; tests use a scripted fake or a local HTTP server.
#[async_trait::async_trait]
pub trait SearchEngine: Send + Sync + 'static {
    /// Run one search. `limit` is the number of results the caller wants;
    /// an implementation may return fewer. Never retries by itself.
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RawResult>, EngineError>;
}
