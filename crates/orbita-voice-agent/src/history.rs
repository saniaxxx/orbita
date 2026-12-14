//! Per-session dialog history for the voice agent.
//!
//! A session keeps every exchange in memory while the prompt fits the model
//! context; the size is the token count the backend reported for the last
//! turn. When the next turn would not fit, the older half is dropped at once:
//! that breaks the cached prompt prefix one time instead of on every turn.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Slack for the chat template and the rough estimate of the new phrase.
const RESERVE_TOKENS: usize = 512;

#[derive(Debug, Clone)]
struct Exchange {
    user: String,
    assistant: String,
}

#[derive(Debug)]
struct Session {
    exchanges: Vec<Exchange>,
    /// Prompt plus answer of the last turn, as counted by the backend.
    tokens: usize,
    last: Instant,
}

pub struct History {
    budget: usize,
    idle: Duration,
    max_sessions: usize,
    sessions: HashMap<String, Session>,
}

impl History {
    /// `context` is the model context, `answer` the longest reply: both the
    /// history and the answer have to fit.
    pub fn new(context: usize, answer: usize, idle: Duration) -> Self {
        Self {
            budget: context.saturating_sub(answer + RESERVE_TOKENS),
            idle,
            max_sessions: 64,
            sessions: HashMap::new(),
        }
    }

    /// The pairs to prepend to a request with the phrase `text`, oldest first.
    /// An idle session is dropped here.
    pub fn pairs(&mut self, key: &str, text: &str, now: Instant) -> Vec<(String, String)> {
        let Some(session) = self.sessions.get_mut(key) else {
            return Vec::new();
        };
        if now.duration_since(session.last) >= self.idle {
            self.sessions.remove(key);
            return Vec::new();
        }
        let incoming = estimate_tokens(text);
        while session.tokens + incoming > self.budget && !session.exchanges.is_empty() {
            let total = session.exchanges.len();
            let dropped = total.div_ceil(2);
            session.exchanges.drain(..dropped);
            session.tokens = session.tokens * (total - dropped) / total;
            tracing::info!(
                dropped,
                kept = total - dropped,
                "context full, oldest exchanges dropped"
            );
        }
        session
            .exchanges
            .iter()
            .map(|exchange| (exchange.user.clone(), exchange.assistant.clone()))
            .collect()
    }

    /// Records one exchange. `tokens` is the backend's prompt + answer count;
    /// without it the size is estimated.
    pub fn record(
        &mut self,
        key: &str,
        user: &str,
        assistant: &str,
        tokens: Option<usize>,
        now: Instant,
    ) {
        if assistant.trim().is_empty() {
            return;
        }
        if !self.sessions.contains_key(key) && self.sessions.len() >= self.max_sessions {
            self.drop_oldest();
        }
        let session = self
            .sessions
            .entry(key.to_owned())
            .or_insert_with(|| Session {
                exchanges: Vec::new(),
                tokens: 0,
                last: now,
            });
        session.last = now;
        session.tokens = tokens
            .unwrap_or_else(|| session.tokens + estimate_tokens(user) + estimate_tokens(assistant));
        session.exchanges.push(Exchange {
            user: user.to_owned(),
            assistant: assistant.to_owned(),
        });
    }

    fn drop_oldest(&mut self) {
        let oldest = self
            .sessions
            .iter()
            .min_by_key(|(_, session)| session.last)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.sessions.remove(&key);
        }
    }
}

/// Upper-side guess for Russian text (about three characters per token).
fn estimate_tokens(text: &str) -> usize {
    text.chars().count() / 2 + 16
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    #[test]
    fn every_exchange_is_kept_while_it_fits() {
        let mut history = History::new(65_536, 96, DAY);
        let now = Instant::now();
        for turn in 0..200 {
            history.record("s", &format!("q{turn}"), "a", Some(200 + turn * 100), now);
        }
        let pairs = history.pairs("s", "ещё", now);
        assert_eq!(pairs.len(), 200);
        assert_eq!(pairs[0].0, "q0");
        assert_eq!(pairs[199].0, "q199");
    }

    #[test]
    fn a_full_context_drops_the_older_half_and_keeps_the_latest() {
        let mut history = History::new(4096, 96, DAY);
        let now = Instant::now();
        for turn in 0..10 {
            history.record("s", &format!("q{turn}"), "a", Some(350 * (turn + 1)), now);
        }
        let pairs = history.pairs("s", "ещё", now);
        assert_eq!(pairs.len(), 5);
        assert_eq!(pairs[0].0, "q5");
        assert_eq!(pairs[4].0, "q9");
        // The next turn fits again: nothing more is dropped.
        assert_eq!(history.pairs("s", "ещё", now).len(), 5);
    }

    #[test]
    fn size_is_estimated_without_backend_usage() {
        let mut history = History::new(1200, 96, DAY);
        let now = Instant::now();
        for _ in 0..4 {
            history.record("s", &"я".repeat(200), &"я".repeat(200), None, now);
        }
        assert!(history.pairs("s", "ещё", now).len() < 4);
    }

    #[test]
    fn an_empty_answer_is_not_remembered() {
        let mut history = History::new(4096, 96, DAY);
        let now = Instant::now();
        history.record("s", "a", " ", Some(200), now);
        assert!(history.pairs("s", "ещё", now).is_empty());
    }

    #[test]
    fn idle_session_is_dropped() {
        let mut history = History::new(4096, 96, Duration::from_secs(60));
        let now = Instant::now();
        history.record("s", "a", "a1", Some(200), now);
        let later = now + Duration::from_secs(61);
        assert!(history.pairs("s", "ещё", later).is_empty());
    }

    #[test]
    fn sessions_are_separate() {
        let mut history = History::new(4096, 96, DAY);
        let now = Instant::now();
        history.record("one", "a", "a1", Some(200), now);
        history.record("two", "b", "b1", Some(200), now);
        assert_eq!(history.pairs("one", "x", now).len(), 1);
        assert_eq!(history.pairs("two", "x", now)[0].0, "b");
    }
}
