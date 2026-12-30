//! Order observations of one pull request, in original delivery order.
use std::collections::BTreeSet;

/// One decoded observation of the same pull request.
pub enum Change<'a> {
    Opened(&'a str),
    Pushed(&'a str, u64),
    /// A comparison, edit or other observation without a push number.
    Shown(&'a str),
    Closed,
    Merged,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Transition {
    /// Discard prior evidence, even when a newer push names the same head.
    Start,
    /// The observation belongs to the current visit.
    Supplement,
    Ignore,
    Closed,
    Merged,
}

#[derive(Default)]
/// Replay one pull request in delivery order, after duplicate handling.
pub struct Visit<'a> {
    head: Option<&'a str>,
    last: u64,
    left: BTreeSet<&'a str>,
    closed: bool,
    merged: bool,
}

impl<'a> Visit<'a> {
    /// The last observed head is still available after closing.
    pub fn head(&self) -> Option<&'a str> {
        self.head
    }

    /// True after a close until reopening, and permanently after a merge.
    pub fn closed(&self) -> bool {
        self.closed || self.merged
    }

    /// Last accepted push number, retained across closes and reopenings.
    pub fn push(&self) -> u64 {
        self.last
    }

    /// Only a newer push or reopening can return to a retired head.
    /// Merge is terminal. Later observations cannot change the last head.
    pub fn observe(&mut self, change: Change<'a>) -> Transition {
        if self.merged {
            return Transition::Ignore;
        }
        let (to, push) = match change {
            Change::Merged => {
                self.merged = true;
                return Transition::Merged;
            }
            Change::Closed => {
                self.closed = true;
                return Transition::Closed;
            }
            Change::Opened(to) if self.closed => {
                self.closed = false;
                self.move_to(to);
                return Transition::Start;
            }
            _ if self.closed => return Transition::Ignore,
            Change::Opened(to) | Change::Shown(to) => (to, None),
            Change::Pushed(to, n) => (to, Some(n)),
        };
        let moves = self.head != Some(to);
        if push.is_some_and(|n| n < self.last || (moves && n == self.last))
            || (push.is_none() && moves && self.left.contains(to))
        {
            return Transition::Ignore;
        }
        if moves {
            self.move_to(to);
        }
        let starts = moves || push.is_some_and(|n| n > self.last);
        self.last = push.unwrap_or(self.last);
        if starts {
            Transition::Start
        } else {
            Transition::Supplement
        }
    }

    fn move_to(&mut self, to: &'a str) {
        self.left.extend(self.head);
        self.left.remove(to);
        self.head = Some(to);
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, Transition, Visit};
    use Change::{Opened, Pushed, Shown};
    use Transition::{Ignore, Start, Supplement};

    #[test]
    fn only_current_evidence_supplements_a_visit() {
        let mut visit = Visit::default();
        assert_eq!(visit.head(), None);
        assert_eq!(visit.observe(Opened("a")), Start);
        assert_eq!(visit.observe(Pushed("b", 11)), Start);
        for late in [
            Pushed("a", 10),
            Pushed("a", 11),
            Pushed("b", 10),
            Opened("a"),
            Shown("a"),
        ] {
            assert_eq!(visit.observe(late), Ignore);
            assert_eq!(visit.head(), Some("b"));
            assert_eq!(visit.push(), 11);
        }
        assert_eq!(visit.observe(Shown("b")), Supplement);
        assert_eq!(visit.observe(Pushed("b", 11)), Supplement);
        assert_eq!(visit.observe(Pushed("b", 12)), Start);
        assert_eq!(visit.push(), 12);
        assert_eq!(visit.observe(Shown("c")), Start);
        assert_eq!(visit.observe(Shown("b")), Ignore);
        assert_eq!(visit.observe(Pushed("a", 13)), Start);
        assert_eq!(visit.head(), Some("a"));
    }

    #[test]
    fn reopening_starts_fresh_but_preserves_push_order_and_retired_heads() {
        let mut visit = Visit::default();
        assert_eq!(visit.observe(Pushed("a", 10)), Start);
        assert_eq!(visit.observe(Pushed("b", 11)), Start);
        assert_eq!(visit.observe(Change::Closed), Transition::Closed);
        assert!(visit.closed());
        assert_eq!(visit.observe(Shown("c")), Ignore);
        assert_eq!(visit.observe(Pushed("c", 12)), Ignore);
        assert_eq!(visit.head(), Some("b"));
        assert_eq!(visit.observe(Opened("b")), Start);
        assert!(!visit.closed());
        assert_eq!(visit.observe(Shown("a")), Ignore);
        assert_eq!(visit.observe(Change::Closed), Transition::Closed);
        assert_eq!(visit.observe(Opened("a")), Start);
        assert_eq!(visit.observe(Shown("b")), Ignore);
        assert_eq!(visit.observe(Pushed("b", 11)), Ignore);
        assert_eq!(visit.observe(Change::Merged), Transition::Merged);
        for later in [Change::Closed, Opened("b"), Pushed("c", 12), Shown("d")] {
            assert_eq!(visit.observe(later), Ignore);
        }
        assert!(visit.closed());
        assert_eq!(visit.head(), Some("a"));
        assert_eq!(visit.push(), 11);
    }
}
