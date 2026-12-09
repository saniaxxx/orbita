//! Per-session dialog history for the voice agent.
//!
//! The agent stays stateless on disk: a session keeps the last `turns`
//! exchanges in memory and is dropped after `idle`. The window never evicts
//! older pairs — once full, new pairs are not added until the session is
//! reset, so the cached prompt prefix stays intact.

use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Exchange {
    user: String,
    assistant: String,
}

#[derive(Debug)]
struct Session {
    exchanges: Vec<Exchange>,
    last: Instant,
}

pub struct History {
    turns: usize,
    idle: Duration,
    max_sessions: usize,
    sessions: HashMap<String, Session>,
}

impl History {
    pub fn new(turns: usize, idle: Duration) -> Self {
        Self {
            turns,
            idle,
            max_sessions: 64,
            sessions: HashMap::new(),
        }
    }

    /// The pairs to prepend to the request, oldest first. An idle session is
    /// dropped here.
    pub fn pairs(&mut self, key: &str, now: Instant) -> Vec<(String, String)> {
        let Some(session) = self.sessions.get(key) else {
            return Vec::new();
        };
        if now.duration_since(session.last) >= self.idle {
            self.sessions.remove(key);
            return Vec::new();
        }
        session
            .exchanges
            .iter()
            .map(|exchange| (exchange.user.clone(), exchange.assistant.clone()))
            .collect()
    }

    /// Records one exchange. A full window keeps its old pairs and drops the
    /// new one, so the prefix that the backend cached does not shift.
    pub fn record(&mut self, key: &str, user: &str, assistant: &str, now: Instant) {
        if self.turns == 0 {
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
                last: now,
            });
        session.last = now;
        if session.exchanges.len() < self.turns {
            session.exchanges.push(Exchange {
                user: user.to_owned(),
                assistant: assistant.to_owned(),
            });
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_keeps_old_pairs_and_stops_growing() {
        let mut history = History::new(2, Duration::from_secs(300));
        let now = Instant::now();
        history.record("s", "a", "a1", now);
        history.record("s", "b", "b1", now);
        history.record("s", "c", "c1", now);
        assert_eq!(
            history.pairs("s", now),
            vec![
                ("a".to_owned(), "a1".to_owned()),
                ("b".to_owned(), "b1".to_owned())
            ]
        );
    }

    #[test]
    fn idle_session_is_dropped() {
        let mut history = History::new(4, Duration::from_secs(60));
        let now = Instant::now();
        history.record("s", "a", "a1", now);
        assert_eq!(history.pairs("s", now + Duration::from_secs(61)), vec![]);
    }

    #[test]
    fn sessions_are_separate() {
        let mut history = History::new(4, Duration::from_secs(60));
        let now = Instant::now();
        history.record("one", "a", "a1", now);
        history.record("two", "b", "b1", now);
        assert_eq!(history.pairs("one", now).len(), 1);
        assert_eq!(history.pairs("two", now)[0].0, "b");
    }
}
