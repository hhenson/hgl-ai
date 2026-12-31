//! The text that two sides have in common, each line of either counted once.

use std::collections::{HashMap, VecDeque};

use super::RUN;

/// A text, and whether a piece may take the window of `RUN` lines that starts at each line.
pub(super) struct Side<'a> {
    pub(super) text: &'a [u32],
    pub(super) open: Vec<bool>,
}

impl Side<'_> {
    /// How many lines a piece may take from each line on.
    fn reach(&self) -> Vec<usize> {
        let mut reach = vec![0; self.text.len()];
        let mut windows = 0;
        for start in (0..self.text.len()).rev() {
            let whole = start + RUN <= self.text.len();
            let open = whole && self.open.get(start) == Some(&true);
            windows = if open { windows + 1 } else { 0 };
            reach[start] = if open { windows + RUN - 1 } else { 0 };
        }
        reach
    }

    fn is_open(&self, start: usize, lines: usize) -> bool {
        self.open[start..=start + lines - RUN]
            .iter()
            .all(|&open| open)
    }

    /// Take lines away: no window that has one of them is open.
    fn close(&mut self, start: usize, lines: usize) {
        let end = (start + lines).min(self.open.len());
        self.open[start.saturating_sub(RUN - 1).min(end)..end].fill(false);
    }
}

/// `lines` lines from `left` on that stand from `right` on too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Piece {
    pub(super) left: usize,
    pub(super) right: usize,
    pub(super) lines: usize,
}

/// One number for each different text of 1, 2, 4 and more lines, at each place of both sides,
/// the right one after the left. Two such texts that overlap tell a text of any length.
struct Ranks(Vec<Vec<u32>>);

impl Ranks {
    fn of(left: &[u32], right: &[u32], longest: usize) -> Self {
        let mut ranks = vec![[left, right].concat()];
        let mut half = 1;
        while 2 * half <= longest {
            let last = &ranks[ranks.len() - 1];
            let mut numbers = HashMap::new();
            let pairs = last.iter().zip(&last[half..]);
            let next = pairs.map(|pair| {
                let next = u32::try_from(numbers.len()).expect("fewer texts than u32 holds");
                *numbers.entry(pair).or_insert(next)
            });
            let next = next.collect();
            ranks.push(next);
            half *= 2;
        }
        Self(ranks)
    }

    fn text(&self, start: usize, lines: usize) -> (u32, u32) {
        let level = lines.ilog2();
        let ranks = &self.0[level as usize];
        (ranks[start], ranks[start + lines - (1 << level)])
    }
}

/// Pieces of `RUN` lines or more. The longest that both sides have goes first, then the
/// longest of what is left, so no shorter one spoils it. No line is in two of them: a text
/// that one side has once is no pair for two of the other. `one_text`: both sides are the
/// same text, and a piece takes its lines at both places, which share none.
pub(super) fn pieces(mut left: Side, mut right: Side, one_text: bool) -> Vec<Piece> {
    let longest = |side: &Side| side.reach().into_iter().max().unwrap_or(0);
    let mut most = longest(&left).min(longest(&right));
    let mut taken = Vec::new();
    if most < RUN {
        return taken;
    }
    let ranks = Ranks::of(left.text, right.text, most);
    let offset = left.text.len();
    loop {
        let (reach_left, reach_right) = (left.reach(), right.reach());
        let starts = |reach: &[usize], lines: usize| -> Vec<usize> {
            (0..reach.len()).filter(|&at| reach[at] >= lines).collect()
        };
        // Where the right side has each text of so many lines.
        let places = |lines: usize| {
            let mut places: HashMap<(u32, u32), VecDeque<usize>> = HashMap::new();
            for r in starts(&reach_right, lines) {
                let text = ranks.text(offset + r, lines);
                places.entry(text).or_default().push_back(r);
            }
            places
        };
        // The first of a text goes with the first, unless they share lines of one text.
        let pick = |places: &VecDeque<usize>, l: usize, lines: usize| -> Option<usize> {
            let mut ends = [places.front()?, places.back()?].into_iter().copied();
            ends.find(|r| !one_text || l.abs_diff(*r) >= lines)
        };
        let both_have = |lines: usize| {
            let places = places(lines);
            starts(&reach_left, lines).into_iter().any(|l| {
                let found = places.get(&ranks.text(l, lines));
                found.is_some_and(|found| pick(found, l, lines).is_some())
            })
        };
        if !both_have(RUN) {
            return taken;
        }
        // Both have each shorter part of a text that they have.
        let (mut has, mut beyond) = (RUN, most + 1);
        while beyond - has > 1 {
            let lines = has.midpoint(beyond);
            if both_have(lines) {
                has = lines;
            } else {
                beyond = lines;
            }
        }
        most = has;
        let mut places = places(most);
        for l in starts(&reach_left, most) {
            let Some(found) = places.get_mut(&ranks.text(l, most)) else {
                continue;
            };
            if !left.is_open(l, most) {
                continue;
            }
            while found.front().is_some_and(|&r| !right.is_open(r, most)) {
                found.pop_front();
            }
            while found.back().is_some_and(|&r| !right.is_open(r, most)) {
                found.pop_back();
            }
            let Some(r) = pick(found, l, most) else {
                continue;
            };
            left.close(l, most);
            right.close(r, most);
            if one_text {
                left.close(r, most);
                right.close(l, most);
            }
            taken.push(Piece {
                left: l,
                right: r,
                lines: most,
            });
        }
    }
}
