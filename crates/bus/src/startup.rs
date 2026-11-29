//! Track redeliveries of notes already outstanding when an inbox opens.

use std::collections::HashSet;

pub(crate) struct Startup {
    remaining: usize,
    floor: u64,
    seen: HashSet<u64>,
}

impl Startup {
    pub(crate) fn new(remaining: usize, floor: u64) -> Self {
        Self {
            remaining,
            floor,
            seen: HashSet::new(),
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    // Acknowledgment totals include later notes. Only an empty total or an
    // acknowledgment floor past the startup delivery floor proves all old notes settled.
    pub(crate) fn reconcile(&mut self, ack_floor: u64, total_pending: usize) {
        if total_pending == 0 || ack_floor >= self.floor {
            self.remaining = 0;
            self.seen.clear();
        }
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
    fn reconciliation_requires_server_proof() {
        let mut s = Startup::new(2, 10);
        s.reconcile(9, 1);
        assert_eq!(s.remaining(), 2);
        s.reconcile(10, 1);
        assert_eq!(s.remaining(), 0);
        let mut s = Startup::new(1, 10);
        s.reconcile(0, 0);
        assert_eq!(s.remaining(), 0);
    }

    #[test]
    fn newer_redeliveries_cannot_resolve_older_outstanding_notes() {
        let mut s = Startup::new(1, 10);
        s.observe(11, 2);
        assert_eq!(s.remaining(), 1);
        s.observe(10, 2);
        assert_eq!(s.remaining(), 0);
    }
}
