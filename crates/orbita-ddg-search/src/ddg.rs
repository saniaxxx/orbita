//! The DuckDuckGo no-JS HTML client.
//!
//! DuckDuckGo has no free, key-based search API. The stable no-JavaScript
//! surface is the HTML form at `https://html.duckduckgo.com/html/`, the same
//! endpoint SearXNG uses. The request is a form POST (`q`, `b=""`, `kl`)
//! carrying the navigation headers a browser form submit would send:
//! `Referer`, `Accept-Language`, `Sec-Fetch-*`. Only the first result page is
//! requested, so no `vqd` continuation token is needed.
//!
//! DuckDuckGo answers a flagged IP with HTTP `202` and an `anomaly-modal` /
//! `challenge-form` page, and refusals with `403`/`429`. Those are reported as
//! [`EngineError::Challenge`] / [`EngineError::Blocked`]. Nothing is solved,
//! retried or evaded; a blocked egress IP cannot be fixed in this service.

use std::time::Duration;

use anyhow::Context;
use reqwest::Client;

use crate::engine::{EngineError, RawResult, SearchEngine};
use crate::parse::parse_serp;

/// Browser-shaped user agent. SearXNG notes that DDG filters obvious clients
/// such as `curl`; this is a generic desktop Firefox string, not a spoof of an
/// official DuckDuckGo application.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0";
const ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const ACCEPT_LANGUAGE: &str = "ru-RU,ru;q=0.9,en;q=0.5";
const REFERER: &str = "https://html.duckduckgo.com/";

/// The no-JS HTML endpoint. The client POSTs to this exact URL.
pub const DEFAULT_BASE_URL: &str = "https://html.duckduckgo.com/html/";

/// The default region: DuckDuckGo's "all regions" code.
pub const DEFAULT_KL: &str = "wt-wt";

/// True when a response is DuckDuckGo's bot challenge rather than a result
/// page. The live 202 response carries `id="challenge-form"` and an
/// `anomaly-modal`; SearXNG uses the same `challenge-form` check.
pub fn is_challenge(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::ACCEPTED
        || body.contains("challenge-form")
        || body.contains("anomaly-modal")
        || body.contains("Unfortunately, bots use DuckDuckGo too")
}

pub struct DdgEngine {
    http: Client,
    base_url: String,
    kl: String,
}

impl DdgEngine {
    pub fn new(timeout: Duration, kl: String) -> anyhow::Result<Self> {
        Self::with_base_url(DEFAULT_BASE_URL.to_owned(), timeout, kl)
    }

    /// Build an engine against an explicit base URL. Used by tests with a
    /// local HTTP server; production uses [`DdgEngine::new`].
    pub fn with_base_url(base_url: String, timeout: Duration, kl: String) -> anyhow::Result<Self> {
        let http = Client::builder()
            // A 303 is DDG's "no results" answer and must stay visible; the
            // default policy would follow it and hide the status.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(5))
            .user_agent(USER_AGENT)
            .build()
            .context("building the DuckDuckGo HTTP client")?;
        Ok(Self { http, base_url, kl })
    }
}

#[async_trait::async_trait]
impl SearchEngine for DdgEngine {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RawResult>, EngineError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let response = self
            .http
            .post(&self.base_url)
            .header(reqwest::header::ACCEPT, ACCEPT)
            .header(reqwest::header::ACCEPT_LANGUAGE, ACCEPT_LANGUAGE)
            .header(reqwest::header::REFERER, REFERER)
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "same-origin")
            .header("Sec-Fetch-User", "?1")
            .form(&[("q", query), ("b", ""), ("kl", self.kl.as_str())])
            .send()
            .await
            .map_err(|error| EngineError::Upstream(format!("transport: {error}")))?;

        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED {
            // 202 is DDG's challenge page. Do not read or retry it.
            return Err(EngineError::Challenge);
        }
        if status == reqwest::StatusCode::SEE_OTHER {
            // 303: the query returned no results, not an error.
            return Ok(Vec::new());
        }
        if status == reqwest::StatusCode::FORBIDDEN
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(EngineError::Blocked(format!("HTTP {status}")));
        }

        let body = response
            .text()
            .await
            .map_err(|error| EngineError::Upstream(format!("reading the body: {error}")))?;

        if is_challenge(status, &body) {
            return Err(EngineError::Challenge);
        }
        if !status.is_success() {
            return Err(EngineError::Upstream(format!("HTTP {status}")));
        }
        Ok(parse_serp(&body, limit))
    }
}
