//! The search-engine boundary: what the HTTP layer needs from Yandex, and the
//! error kinds that map onto HTTP statuses.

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
/// captcha and blocked both become 503, transport failures become 502.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// Yandex answered with a captcha challenge (`showcaptcha` redirect, the
    /// `X-Yandex-Captcha` header, or a challenge page).
    Captcha,
    /// Yandex refused the request (HTTP 403/429). Retrying would only deepen
    /// the block, so the request is not retried.
    Blocked(String),
    /// Transport, timeout or unexpected HTTP status.
    Upstream(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Captcha => write!(formatter, "Yandex issued a captcha challenge"),
            Self::Blocked(detail) => write!(formatter, "Yandex blocked the request: {detail}"),
            Self::Upstream(detail) => write!(formatter, "Yandex request failed: {detail}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// The single dependency of the HTTP layer. `YandexEngine` is the real
/// implementation; tests use a scripted fake.
#[async_trait::async_trait]
pub trait SearchEngine: Send + Sync + 'static {
    /// Run one search. `limit` is the number of results the caller wants;
    /// an implementation may return fewer. Never retries by itself.
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RawResult>, EngineError>;
}
