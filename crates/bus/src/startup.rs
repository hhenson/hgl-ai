//! Track redeliveries of notes already outstanding when an inbox opens.

use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

/// Allow delivery and consumer-info updates to reach the bridge after the timer.
const STARTUP_MARGIN: Duration = Duration::from_millis(250);

pub(crate) struct Startup {
    remaining: usize,
    floor: u64,
    seen: HashSet<u64>,
    /// On the runtime's clock (hgl-ai#305): the unit tests drive it with paused
    /// Tokio time, and the running bridge's tokio clock is the wall clock.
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

    /// A barrier whose deadline is given: the tests pin both sides of it without waiting
    /// on wall-clock time (hgl-ai#305).
    #[cfg(test)]
    fn at(remaining: usize, floor: u64, deadline: Instant) -> Self {
        Self {
            remaining,
            floor,
            seen: HashSet::new(),
            deadline,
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
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn newer_redeliveries_cannot_resolve_older_outstanding_notes() {
        let mut s = Startup::new(1, 10, Duration::from_secs(30));
        s.observe(11, 2);
        assert_eq!(s.remaining(), 1);
        s.observe(10, 2);
        assert_eq!(s.remaining(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_barrier_expires_at_its_deadline_on_both_sides() {
        let open = Startup::at(1, 10, Instant::now() + Duration::from_secs(30));
        assert_eq!(
            open.remaining(),
            1,
            "outstanding notes wait before the deadline"
        );
        let left = open.time_left();
        assert!(left > Duration::ZERO);

        // The barrier runs down with the clock and expires at its deadline.
        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(open.remaining(), 1, "still waiting one second short");
        assert!(open.time_left() < left, "the remaining time runs down");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            open.remaining(),
            0,
            "the barrier lets delivery start past its deadline"
        );
        assert_eq!(open.time_left(), Duration::ZERO);

        let mut still = Startup::at(1, 10, Instant::now() + Duration::from_secs(30));
        still.observe(10, 2);
        assert_eq!(still.remaining(), 0, "observation still resolves it");
    }
}
