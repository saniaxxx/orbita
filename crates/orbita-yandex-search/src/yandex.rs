//! The Yandex touch-endpoint client.
//!
//! The touch (mobile web) SERP is the interface the official Yandex app
//! itself uses. The request reproduces that app's shape — its user agent,
//! `Accept-Language: ru-RU`, the `X-Requested-With: ru.yandex.searchplugin`
//! and `X-Yandex-Flags` headers, the `ui=webmobileapp.yandex` page parameter
//! — and keeps the cookies the server issues. Two audited details matter:
//! over HTTP/2 Yandex answered every touch-page load with a captcha while
//! the same request over HTTP/1.1 was served the result page, so the client
//! is HTTP/1.1-only; and the request shape above is what Yandex serves the
//! touch pages for.
//!
//! A captcha challenge (`showcaptcha` redirect, the `X-Yandex-Captcha`
//! header, or a challenge page) and HTTP 403/429 are reported honestly as
//! errors. Nothing is retried, solved or evaded.

use std::time::Duration;

use anyhow::Context;
use reqwest::Client;

use crate::engine::{EngineError, RawResult, SearchEngine};
use crate::parse::{parse_serp, urlencode};

/// User agent of the official Yandex app (Yandex Start) web view, as
/// measured against the live service by the ZeroSearch_MCP audit.
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36";
const ACCEPT_LANGUAGE: &str = "ru-RU,ru;q=0.9";
const ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
/// Package name of the Yandex app; sent by the app's web view on every load.
const REQUESTED_WITH: &str = "ru.yandex.searchplugin";
/// The app's `X-Yandex-Flags` header value.
const YANDEX_FLAGS: &str = "appsearch-header=1;disable_intents=1;accept-api=1";
/// The `ui` parameter the app attaches to its search page loads.
const UI_PARAM: &str = "ui=webmobileapp.yandex";

/// The touch SERP endpoint.
pub const DEFAULT_BASE_URL: &str = "https://yandex.ru/search/touch/";

/// True when the response is a captcha challenge rather than a result page.
///
/// Detection runs on the final response after redirects: Yandex signals a
/// challenge with a 302 to `showcaptcha`, the `X-Yandex-Captcha: captcha`
/// header, or a challenge page whose form posts to `checkcaptcha*`. The
/// captured challenge page carries neither the `showcaptcha` string nor the
/// header, but its title is «Верификация» and its action is
/// `/checkcaptchafast`.
pub fn is_challenge(final_url: &str, captcha_header: Option<&str>, body: &str) -> bool {
    captcha_header == Some("captcha")
        || final_url.contains("showcaptcha")
        || body.contains("showcaptcha")
        || body.contains("checkcaptcha")
        || body.contains("Верификация")
}

pub struct YandexEngine {
    http: Client,
    base_url: String,
    lr: Option<String>,
}

impl YandexEngine {
    pub fn new(timeout: Duration, lr: Option<String>) -> anyhow::Result<Self> {
        let http = Client::builder()
            // HTTP/1.1 only: the audited working shape (see module docs).
            .http1_only()
            // The touch session lives in server-issued cookies.
            .cookie_store(true)
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(5))
            .user_agent(USER_AGENT)
            .build()
            .context("building the Yandex HTTP client")?;
        Ok(Self {
            http,
            base_url: DEFAULT_BASE_URL.to_owned(),
            lr,
        })
    }

    /// The search URL for `query`. `lr` is appended only when configured;
    /// the audited request shape omits it.
    fn search_url(&self, query: &str) -> String {
        let mut url = format!(
            "{}?text={}&{}",
            self.base_url,
            urlencode(query.trim()),
            UI_PARAM
        );
        if let Some(lr) = &self.lr {
            url.push_str("&lr=");
            url.push_str(&urlencode(lr));
        }
        url
    }
}

#[async_trait::async_trait]
impl SearchEngine for YandexEngine {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RawResult>, EngineError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let url = self.search_url(query);
        let response = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, ACCEPT)
            .header(reqwest::header::ACCEPT_LANGUAGE, ACCEPT_LANGUAGE)
            .header("X-Requested-With", REQUESTED_WITH)
            .header("X-Yandex-Flags", YANDEX_FLAGS)
            .send()
            .await
            .map_err(|error| EngineError::Upstream(format!("transport: {error}")))?;

        let status = response.status();
        // Refusals are deterministic for the caller's IP reputation; retrying
        // would only make the block worse.
        if status == reqwest::StatusCode::FORBIDDEN
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(EngineError::Blocked(format!("HTTP {status}")));
        }
        let captcha_header = response
            .headers()
            .get("x-yandex-captcha")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let final_url = response.url().as_str().to_owned();
        let body = response
            .text()
            .await
            .map_err(|error| EngineError::Upstream(format!("reading the body: {error}")))?;

        if is_challenge(&final_url, captcha_header.as_deref(), &body) {
            return Err(EngineError::Captcha);
        }
        if !status.is_success() {
            return Err(EngineError::Upstream(format!("HTTP {status}")));
        }
        Ok(parse_serp(&body, limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(lr: Option<&str>) -> YandexEngine {
        YandexEngine::new(Duration::from_secs(8), lr.map(str::to_owned)).expect("engine builds")
    }

    #[test]
    fn builds_the_audited_touch_url() {
        let engine = engine(None);
        assert_eq!(
            engine.search_url("погода в москве"),
            "https://yandex.ru/search/touch/?text=%D0%BF%D0%BE%D0%B3%D0%BE%D0%B4%D0%B0%20%D0%B2%20%D0%BC%D0%BE%D1%81%D0%BA%D0%B2%D0%B5&ui=webmobileapp.yandex"
        );
    }

    #[test]
    fn appends_lr_only_when_configured() {
        let engine = engine(Some("213"));
        assert_eq!(
            engine.search_url("тест"),
            "https://yandex.ru/search/touch/?text=%D1%82%D0%B5%D1%81%D1%82&ui=webmobileapp.yandex&lr=213"
        );
    }

    #[test]
    fn detects_challenges_by_url_header_and_body() {
        let captcha_page = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/captcha_showcaptcha.html"
        ))
        .expect("captcha fixture must exist");
        assert!(is_challenge(
            "https://yandex.ru/showcaptcha?…",
            None,
            "<html></html>"
        ));
        assert!(is_challenge(
            "https://yandex.ru/search/touch/?text=x",
            Some("captcha"),
            ""
        ));
        assert!(is_challenge(
            "https://yandex.ru/search/touch/?text=x",
            None,
            &captcha_page
        ));
        assert!(!is_challenge(
            "https://yandex.ru/search/touch/?text=x",
            None,
            "<html><title>Погода</title><div class=\"serp-item\"></div></html>"
        ));
    }
}
