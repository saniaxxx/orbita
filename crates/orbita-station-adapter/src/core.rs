//! The agent core as the adapter sees it.
//!
//! The Rust voice agent is the only core ([`crate::agent::AgentCore`]). The adapter keeps
//! the station protocol, sentence streaming and the deterministic intent
//! layer; the core receives only turns that the intent model could not route.
//!
//! D-26: time commitments are parsed and scheduled by the adapter's native
//! scheduler; the core never sees timers or reminders.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use orbita_contracts::{DeviceAction, InboundEvent};
use tokio::sync::mpsc;

/// What the core decided for one turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CoreTurn {
    pub text: String,
    /// Device actions for the interface to render (none are offered today).
    pub actions: Vec<DeviceAction>,
}

#[async_trait]
pub trait Core: Send + Sync {
    async fn turn(&self, event: &InboundEvent) -> Result<CoreTurn>;

    /// Like [`Core::turn`], but may send the first sentence to `first` as soon
    /// as it is ready (D-19). The returned text is still the whole reply and
    /// starts with what was sent. The default never streams.
    async fn turn_streaming(
        &self,
        event: &InboundEvent,
        first: mpsc::UnboundedSender<String>,
    ) -> Result<CoreTurn> {
        drop(first);
        self.turn(event).await
    }
}

/// Shortest first sentence worth sending early: it has to play long enough
/// to hide the synthesis of the rest (~0.9 s per new phrase on the stand).
pub const FIRST_PART_MIN_CHARS: usize = 25;

/// The user turn with the current Moscow time appended. The end of the
/// prompt changes every turn anyway, so the clock costs no cache.
pub fn voice_user_message(text: &str, now: DateTime<Utc>) -> String {
    format!("{text} [сейчас {}]", moscow(now).format("%H:%M"))
}

fn moscow(now: DateTime<Utc>) -> DateTime<chrono::FixedOffset> {
    now.with_timezone(&chrono::FixedOffset::east_opt(3 * 3600).expect("valid offset"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_message_carries_moscow_time() {
        let now = DateTime::parse_from_rfc3339("2026-11-08T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            voice_user_message("который час?", now),
            "который час? [сейчас 12:00]"
        );
    }
}
