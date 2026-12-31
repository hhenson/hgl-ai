//! The text that two sides have in common, each line of either counted once.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::RUN;

/// The most places of one window in one file that are looked at in one go: a table may repeat
/// a line thousands of times.
pub(super) const MANY: usize = 64;

/// A text, and whether a piece may take the window that starts at each line.
pub(super) struct Side<'a> {
    pub(super) text: &'a [u32],
    pub(super) open: Vec<bool>,
}

impl<'a> Side<'a> {
    fn window(&self, start: usize) -> Option<&'a [u32]> {
        let open = self.open.get(start) == Some(&true);
        self.text.get(start..start + RUN).filter(|_| open)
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

/// Pieces of `RUN` lines or more, the longest first. No line is in two of them, so a text
/// that one side has once is no pair for two of the other. `one_text`: both sides are the
/// same text, and a piece takes its lines at both places.
pub(super) fn pieces(mut left: Side, mut right: Side, one_text: bool) -> Vec<Piece> {
    let mut taken: Vec<Piece> = Vec::new();
    // A pass looks at `MANY` places of a window. The next one sees those that are left.
    loop {
        let before = taken.len();
        for run in runs(&left, &right, one_text) {
            // In one text a piece ends where its other place begins.
            let most = if one_text {
                run.left.abs_diff(run.right)
            } else {
                run.lines
            };
            let mut start = 0;
            while start + RUN <= run.lines {
                let (l, r) = (run.left + start, run.right + start);
                if left.window(l).is_none() || right.window(r).is_none() {
                    start += 1;
                    continue;
                }
                let more = (1..=most.min(run.lines - start) - RUN)
                    .take_while(|&n| left.window(l + n).is_some() && right.window(r + n).is_some())
                    .count();
                let lines = RUN + more;
                left.close(l, lines);
                right.close(r, lines);
                if one_text {
                    left.close(r, lines);
                    right.close(l, lines);
                }
                taken.push(Piece {
                    left: l,
                    right: r,
                    lines,
                });
                start += lines;
            }
        }
        if taken.len() == before {
            return taken;
        }
    }
}

/// The runs that both sides have, as long as they stand, the longest first.
fn runs(left: &Side, right: &Side, one_text: bool) -> Vec<Piece> {
    let equal = |l: usize, r: usize| {
        (!one_text || l.abs_diff(r) >= RUN)
            && left
                .window(l)
                .is_some_and(|text| right.window(r) == Some(text))
    };
    let mut places: HashMap<&[u32], Vec<usize>> = HashMap::new();
    for start in 0..right.text.len() {
        if let Some(window) = right.window(start) {
            places.entry(window).or_default().push(start);
        }
    }
    let mut runs = Vec::new();
    let mut seen: HashMap<&[u32], usize> = HashMap::new();
    // By how far apart the places are, the last window of the run that was found there.
    let mut found: HashMap<isize, usize> = HashMap::new();
    for l in 0..left.text.len() {
        let Some(window) = left.window(l) else {
            continue;
        };
        let Some(places) = places.get(window) else {
            continue;
        };
        // The third of a window here goes first of all with the third there.
        let nth = seen.entry(window).or_default();
        let from = nth
            .saturating_sub(MANY / 2)
            .min(places.len().saturating_sub(MANY));
        *nth += 1;
        for &r in places[from..].iter().take(MANY) {
            let apart = r as isize - l as isize;
            if !equal(l, r) || found.get(&apart).is_some_and(|&last| l <= last) {
                continue;
            }
            let back = (1..=l.min(r)).take_while(|&n| equal(l - n, r - n)).count();
            let more = (1..).take_while(|&n| equal(l + n, r + n)).count();
            found.insert(apart, l + more);
            runs.push(Piece {
                left: l - back,
                right: r - back,
                lines: back + RUN + more,
            });
        }
    }
    runs.sort_by_key(|run| Reverse(run.lines));
    runs
}
