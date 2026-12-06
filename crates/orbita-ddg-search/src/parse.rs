//! Parser for the DuckDuckGo no-JS HTML search result page.
//!
//! The page is a list of `<div id="links">` children. Each organic result is a
//! `div` whose class contains `web-result`; inside it the destination lives in
//! `a.result__a` (usually a `duckduckgo.com/l/?uddg=…` redirect) and the
//! snippet in `a.result__snippet`. Ad cards carry `result--ad` and are
//! skipped. The selectors match the ones SearXNG's `duckduckgo.py` engine
//! relies on; no SearXNG code is copied.
//!
//! Result URLs are unwrapped from the `uddg` query parameter, HTML entities are
//! decoded, and URLs are deduplicated. A page with no cards is a legitimate
//! empty result set, not an error. The parser never panics on any input.
//!
//! The entity decoder and whitespace helper are carried over from the Yandex
//! crate, where they were a port of `mouseos/ZeroSearch_MCP` (MIT).

use std::sync::LazyLock;

use regex::Regex;

use crate::engine::RawResult;

/// Any HTML/XML tag (`<...>`), for stripping markup.
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());

/// Opening tag of a result card. DuckDuckGo puts `web-result` among the
/// classes of every organic card.
static RESULT_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<div\b[^>]*class\s*=\s*["'][^"']*\bweb-result\b[^"']*["'][^>]*>"#).unwrap()
});

/// The result title anchor and its contents (`a.result__a`).
static RESULT_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<a\b([^>]*\bresult__a\b[^>]*)>(.*?)</a>"#).unwrap());

/// The snippet anchor and its contents (`a.result__snippet`).
static SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<a\b([^>]*\bresult__snippet\b[^>]*)>(.*?)</a>"#).unwrap());

/// An `href` attribute in either quote style.
static HREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\bhref\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

/// Parse organic results out of a saved or live DuckDuckGo HTML page.
///
/// Results keep page order, are deduplicated by unwrapped URL, and are capped
/// at `limit`. Ad cards and unresolved DuckDuckGo click redirects are skipped.
pub fn parse_serp(html: &str, limit: usize) -> Vec<RawResult> {
    if limit == 0 {
        return Vec::new();
    }
    let starts: Vec<(usize, &str)> = RESULT_START_RE
        .find_iter(html)
        .map(|matched| (matched.start(), matched.as_str()))
        .collect();

    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, &(start, opening)) in starts.iter().enumerate() {
        if results.len() >= limit {
            break;
        }
        // Ads (`result--ad`) and the "no results" card are not organic hits.
        if opening.contains("result--ad") || opening.contains("result--no-result") {
            continue;
        }
        let end = starts
            .get(index + 1)
            .map(|(next, _)| *next)
            .unwrap_or(html.len());
        let block = &html[start..end];

        let Some(link) = RESULT_LINK_RE.captures(block) else {
            continue;
        };
        let attrs = link.get(1).map(|matched| matched.as_str()).unwrap_or("");
        let inner = link.get(2).map(|matched| matched.as_str()).unwrap_or("");
        let Some(href) = href_value(attrs) else {
            continue;
        };
        let url = unwrap_redirect(&href);
        if !is_http_url(&url) || is_ad_link(&url) || is_ddg_redirect(&url) {
            continue;
        }
        let title = clean_text(inner);
        if title.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let content = SNIPPET_RE
            .captures(block)
            .and_then(|captures| captures.get(2))
            .map(|matched| clean_text(matched.as_str()))
            .unwrap_or_default();
        results.push(RawResult {
            title,
            url,
            content,
        });
    }
    results
}

/// Extract the `href` value from an opening tag or attribute list.
fn href_value(attrs: &str) -> Option<String> {
    HREF_RE.captures(attrs).and_then(|captures| {
        captures
            .get(1)
            .or_else(|| captures.get(2))
            .map(|matched| matched.as_str().to_owned())
    })
}

/// Unwrap a DuckDuckGo click redirect (`duckduckgo.com/l/?uddg=<url>`).
///
/// Protocol-relative links (`//duckduckgo.com/…`) become HTTPS. The `uddg`
/// value is percent-decoded (including `+` as space, as in form encoding).
/// Links that are not DDG redirects are returned unchanged.
pub fn unwrap_redirect(href: &str) -> String {
    let href = decode_entities(href);
    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href
    };
    if is_ddg_redirect(&absolute)
        && let Some(value) = query_param(&absolute, "uddg")
    {
        let decoded = percent_decode(value);
        if is_http_url(&decoded) {
            return decoded;
        }
    }
    absolute
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// A DuckDuckGo `/l/` click redirect.
fn is_ddg_redirect(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "duckduckgo.com" | "www.duckduckgo.com"
    ) && path.starts_with("l/")
}

/// Advertising plumbing, never a destination. Ad cards are skipped by class;
/// this is a second guard for redirects that leak through.
fn is_ad_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("ad_domain=")
        || lower.starts_with("https://duckduckgo.com/y.js")
        || lower.starts_with("http://duckduckgo.com/y.js")
        || lower.starts_with("https://www.duckduckgo.com/y.js")
}

/// The value of a query parameter, without percent-decoding. The fragment is
/// dropped.
fn query_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value.split('#').next().unwrap_or(value))
    })
}

/// Percent-decode a query/form value. Invalid escapes are kept verbatim.
pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        output.push(high << 4 | low);
                        index += 3;
                    }
                    _ => {
                        output.push(b'%');
                        index += 1;
                    }
                }
            }
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Strip tags, decode HTML entities, and collapse whitespace. Tags are removed
/// without inserting a space, matching how a browser concatenates the text
/// nodes inside an anchor (`<b>дня</b>.` must not become `дня .`).
pub fn clean_text(value: &str) -> String {
    let without_tags = TAG_RE.replace_all(value, "");
    decode_entities(&without_tags)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Named entities decoded by [`decode_entities`], other than `&amp;`.
const NAMED_ENTITIES: [(&str, &str); 16] = [
    ("&nbsp;", " "),
    ("&middot;", "·"),
    ("&hellip;", "…"),
    ("&mdash;", "—"),
    ("&ndash;", "–"),
    ("&laquo;", "«"),
    ("&raquo;", "»"),
    ("&lsquo;", "\u{2018}"),
    ("&rsquo;", "\u{2019}"),
    ("&ldquo;", "\u{201c}"),
    ("&rdquo;", "\u{201d}"),
    ("&quot;", "\""),
    ("&#39;", "'"),
    ("&apos;", "'"),
    ("&lt;", "<"),
    ("&gt;", ">"),
];

/// Output buffer that applies the final `&amp;` -> `&` substitution on the
/// fly, so `&amp;amp;` decodes one level only (to `&amp;`) and never
/// re-scans its own replacement.
struct AmpSink {
    output: String,
    /// Byte offset before which no `&amp;` match may start.
    floor: usize,
}

impl AmpSink {
    fn push_char(&mut self, character: char) {
        self.output.push(character);
        if character == ';' && self.output.len() >= self.floor + 5 && self.output.ends_with("&amp;")
        {
            let keep = self.output.len() - 4;
            self.output.truncate(keep);
            self.floor = keep;
        }
    }

    fn push_str(&mut self, value: &str) {
        for character in value.chars() {
            self.push_char(character);
        }
    }
}

/// Length of a numeric character reference `&#N;` / `&#xH;` at the start of
/// `value` and the character it names, if valid. The length is returned even
/// for invalid values so the caller keeps them verbatim.
fn numeric_entity(value: &str) -> Option<(usize, Option<char>)> {
    let rest = value.strip_prefix("&#")?;
    let (digits, radix, prefix) = match rest.strip_prefix('x') {
        Some(hex) => (hex, 16, 3),
        None => (rest, 10, 2),
    };
    let length = digits
        .bytes()
        .take_while(|byte| {
            if radix == 16 {
                byte.is_ascii_hexdigit()
            } else {
                byte.is_ascii_digit()
            }
        })
        .count();
    if length == 0 || digits.as_bytes().get(length) != Some(&b';') {
        return None;
    }
    let code = u32::from_str_radix(&digits[..length], radix)
        .ok()
        .and_then(char::from_u32);
    Some((prefix + length + 1, code))
}

/// Decode the HTML entities DuckDuckGo pages use: a fixed set of named
/// entities, decimal/hex numeric references (invalid ones are kept verbatim)
/// and, last, `&amp;`, so `&amp;lt;` becomes `&lt;` rather than `<`.
/// Unknown entities are left as they are. Single pass.
pub fn decode_entities(value: &str) -> String {
    let mut sink = AmpSink {
        output: String::with_capacity(value.len()),
        floor: 0,
    };
    let mut rest = value;
    while let Some(position) = rest.find('&') {
        sink.push_str(&rest[..position]);
        rest = &rest[position..];
        if let Some((name, replacement)) = NAMED_ENTITIES
            .iter()
            .find(|(name, _)| rest.starts_with(name))
        {
            sink.push_str(replacement);
            rest = &rest[name.len()..];
        } else if let Some((length, code)) = numeric_entity(rest) {
            match code {
                Some(character) => sink.push_char(character),
                None => sink.push_str(&rest[..length]),
            }
            rest = &rest[length..];
        } else {
            sink.push_char('&');
            rest = &rest[1..];
        }
    }
    sink.push_str(rest);
    sink.output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture must exist")
    }

    #[test]
    fn parses_organic_cards_in_page_order() {
        let html = fixture("ddg_serp.html");
        let results = parse_serp(&html, 10);
        assert_eq!(results.len(), 3, "ads and duplicate URLs are skipped");
        assert_eq!(results[0].title, "Первый результат & тест");
        assert_eq!(results[0].url, "https://example.com/page-one?a=1&b=2");
        assert_eq!(
            results[0].content,
            "Сниппет первого результата с \"кавычками\"."
        );
        assert_eq!(results[1].title, "Второй результат");
        assert_eq!(results[1].url, "https://news.example.org/story");
        assert_eq!(results[1].content, "Новость дня.");
        assert_eq!(results[2].title, "«Цитата»");
        assert_eq!(results[2].url, "https://example.net/quote?x=1&y=2");
        assert_eq!(results[2].content, "Третий & последний.");
    }

    #[test]
    fn skips_ad_cards_and_duplicate_urls() {
        let html = fixture("ddg_serp.html");
        let parsed = parse_serp(&html, 10);
        let urls: Vec<&str> = parsed.iter().map(|result| result.url.as_str()).collect();
        assert!(!urls.iter().any(|url| url.contains("ads.example.com")));
        let unique: std::collections::HashSet<&str> = urls.iter().copied().collect();
        assert_eq!(unique.len(), urls.len());
    }

    #[test]
    fn respects_the_limit() {
        let html = fixture("ddg_serp.html");
        assert_eq!(parse_serp(&html, 2).len(), 2);
        assert_eq!(parse_serp(&html, 0).len(), 0);
    }

    #[test]
    fn a_page_without_results_yields_nothing() {
        assert_eq!(parse_serp(&fixture("ddg_serp_empty.html"), 10), vec![]);
        assert_eq!(parse_serp("", 10), vec![]);
        assert_eq!(parse_serp("<html>garbage", 10), vec![]);
    }

    #[test]
    fn unwraps_uddg_redirects_in_both_forms() {
        assert_eq!(
            unwrap_redirect(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fx%3D1%26y%3D2&rut=x"
            ),
            "https://example.com/a?x=1&y=2"
        );
        assert_eq!(
            unwrap_redirect(
                "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fb&amp;rut=x"
            ),
            "https://example.org/b"
        );
        assert_eq!(
            unwrap_redirect("https://example.com/direct?q=1"),
            "https://example.com/direct?q=1"
        );
    }

    #[test]
    fn leaves_unresolved_or_non_http_redirects_in_place() {
        assert_eq!(
            unwrap_redirect("https://duckduckgo.com/l/?rut=x"),
            "https://duckduckgo.com/l/?rut=x"
        );
        assert_eq!(
            unwrap_redirect("//duckduckgo.com/l/?uddg=javascript%3Aalert(1)&rut=x"),
            "https://duckduckgo.com/l/?uddg=javascript%3Aalert(1)&rut=x"
        );
    }

    #[test]
    fn percent_decodes_utf8_and_keeps_invalid_escapes() {
        assert_eq!(percent_decode("%D1%82%D0%B5%D1%81%D1%82"), "тест");
        assert_eq!(percent_decode("a+b%20c"), "a b c");
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn cleans_tags_entities_and_whitespace() {
        assert_eq!(
            clean_text("<span class=\"X\">Текст <b>жирный</b> &amp; тест</span>"),
            "Текст жирный & тест"
        );
        assert_eq!(clean_text("a &amp;lt; b"), "a &lt; b");
        assert_eq!(clean_text(" a\u{00a0}b\tc\n"), "a b c");
    }

    #[test]
    fn decodes_named_numeric_and_single_level_amp_entities() {
        assert_eq!(decode_entities("&quot;x&quot;"), "\"x\"");
        assert_eq!(decode_entities("&#171;x&#187;"), "«x»");
        assert_eq!(decode_entities("&#x41;&#66;"), "AB");
        assert_eq!(decode_entities("&amp;amp;"), "&amp;");
        assert_eq!(decode_entities("&foo; &#; &#65"), "&foo; &#; &#65");
        assert_eq!(decode_entities("&#0;"), "\u{0}");
        assert_eq!(decode_entities("&#xD800;"), "&#xD800;");
    }
}
