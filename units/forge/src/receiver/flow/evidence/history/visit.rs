//! Order observations of one pull request, in original delivery order.
//! Follows the lander's Told::visit. hgl-ai#7037 tracks moving these
//! transitions into the kit while each reader keeps its own evidence checks.
use std::collections::BTreeSet;

pub enum Change<'a> {
    Opened(&'a str),
    Pushed(&'a str, u64),
    Shown(&'a str),
    Closed,
    Merged,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Transition {
    Start,
    Supplement,
    Ignore,
    Closed,
    Merged,
}

#[derive(Default)]
pub struct Visit<'a> {
    head: Option<&'a str>,
    last: u64,
    left: BTreeSet<&'a str>,
    closed: bool,
}

impl<'a> Visit<'a> {
    /// The last observed head is still available after closing.
    pub fn head(&self) -> Option<&'a str> {
        self.head
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    pub fn push(&self) -> u64 {
        self.last
    }

    /// Only a newer push or reopening can return to a retired head.
    /// Callers stop on Merged and decide what evidence a supplement adds.
    pub fn observe(&mut self, change: Change<'a>) -> Transition {
        let (to, push) = match change {
            Change::Merged => return Transition::Merged,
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
