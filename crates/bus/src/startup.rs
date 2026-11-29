//! Track redeliveries of notes already outstanding when an inbox opens.

use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Allow delivery and consumer-info updates to reach the bridge after the timer.
const STARTUP_MARGIN: Duration = Duration::from_millis(250);

pub(crate) struct Startup {
    remaining: usize,
    floor: u64,
    seen: HashSet<u64>,
    deadline: Instant,
}

impl Startup {
    pub(crate) fn new(remaining: usize, floor: u64, ack_wait: Duration) -> Self {
        Self {
            remaining,
            floor,
            seen: HashSet::new(),
            deadline: Instant::now() + ack_wait.saturating_add(STARTUP_MARGIN),
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        if Instant::now() >= self.deadline {
            0
        } else {
            self.remaining
        }
    }

    pub(crate) fn time_left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn observe(&mut self, seq: u64, delivered: i64) {
        if self.remaining > 0 && seq <= self.floor && self.seen.insert(seq) && delivered > 1 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.seen.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Startup;

    #[test]
    fn newer_redeliveries_cannot_resolve_older_outstanding_notes() {
        let mut s = Startup::new(1, 10, std::time::Duration::from_secs(30));
        s.observe(11, 2);
        assert_eq!(s.remaining(), 1);
        s.observe(10, 2);
        assert_eq!(s.remaining(), 0);
    }
}
