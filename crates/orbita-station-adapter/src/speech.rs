//! Spoken-reply helpers for streaming (D-19).
//!
//! The station hears a reply as TTS streams, one per part. A part goes out at
//! any punctuation mark once it is long enough to be worth a synthesis (~25
//! characters), so the first sound does not wait for a whole sentence.

fn is_terminator(char: char) -> bool {
    matches!(char, '.' | '!' | '?' | '…' | ',' | ':' | ';' | '—')
}

/// Cuts the reply at punctuation off a token stream.
///
/// Returns the raw slices (with their trailing whitespace), so the caller can
/// concatenate them back and cut the unspoken tail off the finished text
/// without guessing where spaces were. A part below `min_chars` waits for the
/// next punctuation mark; a decimal point does not cut (no whitespace after).
#[derive(Debug, Clone)]
pub struct Sentences {
    buffer: String,
    min_chars: usize,
}

impl Sentences {
    pub fn new(min_chars: usize) -> Self {
        Self {
            buffer: String::new(),
            min_chars,
        }
    }

    /// Feed a delta; returns every part that is complete now.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.buffer.push_str(delta);
        let mut parts = Vec::new();
        loop {
            let mut cut = None;
            let mut count = 0;
            let mut chars = self.buffer.char_indices().peekable();
            while let Some((index, char)) = chars.next() {
                count += 1;
                let Some(&(_, next)) = chars.peek() else {
                    break;
                };
                if count >= self.min_chars && is_terminator(char) && next.is_whitespace() {
                    // Keep the whitespace after the terminator: the parts
                    // concatenate back to the exact prefix of the reply.
                    cut = Some(index + char.len_utf8() + next.len_utf8());
                    break;
                }
            }
            let Some(end) = cut else {
                break;
            };
            parts.push(self.buffer.drain(..end).collect());
        }
        parts
    }
}

/// The reply without the part already spoken. `None` when `full` does not
/// start with `first`, so the caller never repeats or loses words silently.
pub fn remainder<'a>(full: &'a str, first: &str) -> Option<&'a str> {
    full.trim().strip_prefix(first.trim()).map(str::trim)
}

/// The reply ends with a question, so the station should listen for the
/// answer ("Хочешь ещё сказку?").
pub fn asks(text: &str) -> bool {
    text.trim_end_matches(|char: char| {
        char.is_whitespace() || matches!(char, '"' | '»' | ')' | '*')
    })
    .ends_with('?')
}

/// Strip markup a small model still emits despite the voice instructions;
/// TTS would read it out or stumble on it.
pub fn spoken(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|char| !matches!(char, '*' | '#' | '`'))
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_are_cut_at_each_boundary() {
        let mut splitter = Sentences::new(10);
        assert_eq!(
            splitter.push("Первое предложение. Второе"),
            ["Первое предложение. "]
        );
        assert_eq!(
            splitter.push(" предложение. Хвост"),
            ["Второе предложение. "]
        );
        assert!(splitter.push(" без точки").is_empty());
    }

    #[test]
    fn long_clauses_cut_at_a_comma() {
        let mut splitter = Sentences::new(25);
        assert_eq!(
            splitter.push("Кошка и собака отличаются поведением, у кошек больше независимости"),
            ["Кошка и собака отличаются поведением, "]
        );
    }

    #[test]
    fn short_sentences_and_decimals_do_not_cut() {
        let mut splitter = Sentences::new(20);
        assert!(splitter.push("Привет! ").is_empty());
        assert!(splitter.push("Сейчас +2.5 градуса").is_empty());
        // A decimal point does not cut, a comma does.
        assert_eq!(
            splitter.push(", облачно. Ветер"),
            ["Привет! Сейчас +2.5 градуса, "]
        );
    }

    #[test]
    fn a_boundary_needs_the_following_whitespace() {
        let mut splitter = Sentences::new(5);
        // The stream may end right after the dot: that is the whole reply,
        // not an early part.
        assert!(splitter.push("Это весь ответ.").is_empty());
        assert_eq!(splitter.push(" "), ["Это весь ответ. "]);
    }

    #[test]
    fn remainder_is_the_unspoken_tail() {
        assert_eq!(
            remainder(" Первое предложение. Второе. ", "Первое предложение."),
            Some("Второе.")
        );
        assert_eq!(remainder("Только одно.", "Только одно."), Some(""));
        assert_eq!(remainder("Другой текст.", "Первое."), None);
    }

    #[test]
    fn a_closing_question_keeps_listening() {
        assert!(asks("Жили-были кот и пёс. Хочешь ещё сказку?"));
        assert!(asks("Включить свет в детской?» "));
        assert!(!asks("Почему небо голубое? Из-за рассеяния света."));
        assert!(!asks("Свет в кладовке включён."));
    }

    #[test]
    fn markup_is_not_spoken() {
        assert_eq!(
            spoken("Горит **остров** и\n`столовая` #1"),
            "Горит остров и столовая 1"
        );
    }
}
