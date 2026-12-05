//! Parser for the Yandex touch (mobile web) search result page.
//!
//! The touch SERP is server-rendered HTML: one result is one
//! `<div class="serp-item">` card. An organic result carries
//! `a.OrganicTitle-Link` (destination in `href`, title inside
//! `h2.OrganicTitle-LinkText`) and a `div.OrganicText` snippet. Cards with a
//! `data-fast-name` (the AI-answer card, ad blocks) and labelled ads
//! (`Organic_withAdvLabel`) are not organic results and are skipped, as are
//! links to Yandex click counters instead of destination pages.
//!
//! The selectors and the entity/text helpers are a port of the audited
//! approach in `mouseos/ZeroSearch_MCP` (`crates/providers/yandex`, MIT).
//! The web SERP carries no `data-state` JSON (verified against that
//! project's captured 1 MiB page); `data-state` parsing there covers the
//! image vertical only, so HTML card parsing is the only source for web.

use std::sync::LazyLock;

use regex::Regex;

use crate::engine::RawResult;

/// Any HTML/XML tag (`<...>`), for stripping markup.
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());

/// The destination link of an organic card. In real markup the class
/// attribute precedes `href`; the pattern is the audited one from
/// ZeroSearch (`OrganicTitle-Link` in `class="... OrganicTitle-Link ..."`,
/// then `href="..."` in the same tag).
static TITLE_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"OrganicTitle-Link[^>]*href="([^"]+)""#).unwrap());

/// The visible title: the contents of `h2.OrganicTitle-LinkText`.
static TITLE_TEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)OrganicTitle-LinkText[^>]*>(.*?)</h2>").unwrap());

/// The snippet: the contents of `div.OrganicText` up to its first closing
/// `</div>`. The audited pattern trusts the snippet markup not to nest
/// `div`s before its text.
static SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)OrganicText[^>]*>(.*?)</div>").unwrap());

/// Parse organic results out of a saved or live touch SERP page.
///
/// Results keep page order, are deduplicated by URL, and are capped at
/// `limit`. A page with no cards yields an empty vector (a legitimate "no
/// results" page is not an error). The function never panics on any input.
pub fn parse_serp(html: &str, limit: usize) -> Vec<RawResult> {
    if limit == 0 {
        return Vec::new();
    }
    let starts: Vec<usize> = html
        .match_indices("<div class=\"serp-item")
        .map(|(index, _)| index)
        .collect();

    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, &start) in starts.iter().enumerate() {
        if results.len() >= limit {
            break;
        }
        let end = starts.get(index + 1).copied().unwrap_or(html.len());
        let block = &html[start..end];

        // Special cards (AI answer, ad blocks) carry `data-fast-name` on the
        // opening tag of the card; labelled ads carry `Organic_withAdvLabel`.
        let tag_end = block.find('>').unwrap_or(block.len());
        if block[..tag_end].contains("data-fast-name") || block.contains("Organic_withAdvLabel") {
            continue;
        }

        let Some(href) = TITLE_LINK_RE
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|matched| decode_entities(matched.as_str()))
        else {
            continue;
        };
        if !(href.starts_with("http://") || href.starts_with("https://")) || is_counter_url(&href) {
            continue;
        }
        let Some(title) = TITLE_TEXT_RE
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|matched| clean_text(matched.as_str()))
            .filter(|title| !title.is_empty())
        else {
            continue;
        };
        if !seen.insert(href.clone()) {
            continue;
        }
        let content = SNIPPET_RE
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|matched| clean_text(matched.as_str()))
            .unwrap_or_default();
        results.push(RawResult {
            title,
            url: href,
            content,
        });
    }
    results
}

/// Links to Yandex click counters are advertising plumbing, never
/// destinations. The path check is bound to Yandex hosts so a third-party
/// page that happens to contain `/an/count/` is not dropped.
fn is_counter_url(url: &str) -> bool {
    let yandex_host = url.starts_with("https://yandex.") || url.starts_with("http://yandex.");
    (yandex_host && url.contains("/an/count/")) || url.contains("yabs.yandex.ru/count")
}

/// Strip tags and the `\u{7}` (BEL) markers Yandex embeds in highlighted
/// text, decode HTML entities, and trim.
pub fn clean_text(value: &str) -> String {
    let without_tags = TAG_RE.replace_all(value, "");
    let without_markers = without_tags.replace('\u{7}', "");
    decode_entities(&without_markers).trim().to_string()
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
/// re-scans its own replacement. Same semantics as the reference
/// implementation.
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

/// Decode the HTML entities the search pages use: a fixed set of named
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

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Percent-encode a query value (RFC 3986 unreserved set kept, every other
/// byte as `%XX`).
pub fn urlencode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len() * 3);
    for &byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX_UPPER[(byte >> 4) as usize] as char);
                encoded.push(HEX_UPPER[(byte & 0x0f) as usize] as char);
            }
        }
    }
    encoded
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
        let html = fixture("touch_serp.html");
        let results = parse_serp(&html, 10);
        assert_eq!(
            results.len(),
            3,
            "three organic cards, ads/counters/dupes skipped"
        );
        assert_eq!(results[0].title, "Первый результат & тест");
        assert_eq!(results[0].url, "https://example.com/page-one?a=1&b=2");
        assert_eq!(
            results[0].content,
            "Сниппет первого результата с \"кавычками\"."
        );
        assert_eq!(results[1].title, "Второй результат");
        assert_eq!(results[1].url, "https://news.example.org/story");
        assert_eq!(results[1].content, "");
        assert_eq!(results[2].title, "«Цитата»");
        assert_eq!(results[2].url, "https://example.net/quote");
    }

    #[test]
    fn skips_special_cards_ads_and_click_counters() {
        let html = fixture("touch_serp.html");
        let parsed = parse_serp(&html, 10);
        let urls: Vec<&str> = parsed.iter().map(|result| result.url.as_str()).collect();
        assert!(!urls.iter().any(|url| url.contains("neuro")));
        assert!(!urls.iter().any(|url| url.contains("yabs.yandex.ru")));
        assert!(!urls.iter().any(|url| url.contains("/an/count/")));
    }

    #[test]
    fn deduplicates_by_url() {
        let html = fixture("touch_serp.html");
        let results = parse_serp(&html, 10);
        let unique: std::collections::HashSet<&str> =
            results.iter().map(|result| result.url.as_str()).collect();
        assert_eq!(unique.len(), results.len());
    }

    #[test]
    fn respects_the_limit() {
        let html = fixture("touch_serp.html");
        assert_eq!(parse_serp(&html, 2).len(), 2);
        assert_eq!(parse_serp(&html, 0).len(), 0);
    }

    #[test]
    fn a_page_without_results_yields_nothing() {
        assert_eq!(parse_serp(&fixture("touch_serp_empty.html"), 10), vec![]);
        assert_eq!(parse_serp("", 10), vec![]);
        assert_eq!(parse_serp("<html>garbage", 10), vec![]);
    }

    #[test]
    fn strips_tags_and_entities_from_titles_and_snippets() {
        let title = clean_text("<span class=\"X\">Текст <b>жирный</b> &amp; тест</span>");
        assert_eq!(title, "Текст жирный & тест");
        assert_eq!(clean_text("a &amp;lt; b"), "a &lt; b");
        assert_eq!(clean_text("\u{7}[Тест\u{7}] на IQ"), "[Тест] на IQ");
        assert_eq!(clean_text("тест &middot; страница"), "тест · страница");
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

    #[test]
    fn urlencodes_multibyte_queries() {
        assert_eq!(urlencode("тест"), "%D1%82%D0%B5%D1%81%D1%82");
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
        assert_eq!(urlencode(""), "");
    }

    #[test]
    fn recognizes_counter_links() {
        assert!(is_counter_url("https://yandex.ru/an/count/abc"));
        assert!(is_counter_url("https://yabs.yandex.ru/count/abc"));
        assert!(!is_counter_url("https://example.com/an/count/page"));
    }
}
