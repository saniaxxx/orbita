//! When to save power: pure logic, no driver calls.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The driver picks the performance state.
    Auto,
    /// Forced P8: lowest clocks, memory contents kept.
    Saving,
}

pub struct IdlePolicy {
    quiet_polls_needed: u64,
    quiet_polls: u64,
    state: State,
}

impl IdlePolicy {
    pub fn new(quiet_polls_needed: u64) -> Self {
        Self {
            quiet_polls_needed: quiet_polls_needed.max(1),
            quiet_polls: 0,
            state: State::Auto,
        }
    }

    /// Takes one utilization reading; returns the new state when it changes.
    pub fn observe(&mut self, utilization_percent: u32) -> Option<State> {
        let next = if utilization_percent > 0 {
            self.quiet_polls = 0;
            State::Auto
        } else {
            self.quiet_polls = self.quiet_polls.saturating_add(1);
            if self.quiet_polls < self.quiet_polls_needed {
                return None;
            }
            State::Saving
        };
        if next == self.state {
            return None;
        }
        self.state = next;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_only_after_enough_quiet_polls() {
        let mut policy = IdlePolicy::new(3);
        assert_eq!(policy.observe(0), None);
        assert_eq!(policy.observe(0), None);
        assert_eq!(policy.observe(0), Some(State::Saving));
        assert_eq!(policy.observe(0), None);
    }

    #[test]
    fn any_load_wakes_at_once() {
        let mut policy = IdlePolicy::new(1);
        assert_eq!(policy.observe(0), Some(State::Saving));
        assert_eq!(policy.observe(1), Some(State::Auto));
        assert_eq!(policy.observe(90), None);
    }

    #[test]
    fn a_pause_inside_an_answer_restarts_the_count() {
        let mut policy = IdlePolicy::new(3);
        for reading in [0, 0, 50, 0, 0] {
            assert_eq!(policy.observe(reading), None);
        }
        assert_eq!(policy.observe(0), Some(State::Saving));
    }
}
