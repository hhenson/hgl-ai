//! The text that two sides have in common, each line of either counted once.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::RUN;

/// The most places of one window in one file that are looked at: a table may repeat a line
/// thousands of times.
pub(super) const MANY: usize = 64;

/// A text, and whether a piece may take the window that starts at each line.
pub(super) struct Side<'a> {
    pub(super) text: &'a [u32],
    pub(super) open: Vec<bool>,
}

impl Side<'_> {
    fn window(&self, start: usize) -> Option<&[u32]> {
        let open = self.open.get(start) == Some(&true);
        self.text.get(start..start + RUN).filter(|_| open)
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
pub(super) fn pieces(left: &Side, right: &Side, one_text: bool) -> Vec<Piece> {
    let equal = |l: usize, r: usize| {
        (!one_text || l.abs_diff(r) >= RUN)
            && left
                .window(l)
                .is_some_and(|text| right.window(r) == Some(text))
    };
    let mut places: HashMap<&[u32], Vec<usize>> = HashMap::new();
    for start in 0..right.text.len() {
        if let Some(window) = right.window(start) {
            let places = places.entry(window).or_default();
            if places.len() < MANY {
                places.push(start);
            }
        }
    }
    let mut runs = Vec::new();
    for l in 0..left.text.len() {
        let Some(found) = left.window(l).and_then(|window| places.get(window)) else {
            continue;
        };
        for &r in found {
            if l > 0 && r > 0 && equal(l - 1, r - 1) {
                continue;
            }
            let more = (1..).take_while(|&n| equal(l + n, r + n)).count();
            runs.push(Piece {
                left: l,
                right: r,
                lines: RUN + more,
            });
        }
    }
    runs.sort_by_key(|run| Reverse(run.lines));
    let mut used_left = vec![false; left.text.len()];
    let mut used_right = vec![false; right.text.len()];
    let mut taken = Vec::new();
    for run in runs {
        // In one text a piece ends where its other place begins.
        let most = if one_text {
            run.left.abs_diff(run.right)
        } else {
            run.lines
        };
        let mut start = 0;
        while start + RUN <= run.lines {
            let (l, r) = (run.left + start, run.right + start);
            let free = (0..most.min(run.lines - start))
                .take_while(|&n| {
                    let taken = used_left[l + n] || used_right[r + n];
                    !taken && !(one_text && (used_right[l + n] || used_left[r + n]))
                })
                .count();
            if free < RUN {
                start += free + 1;
                continue;
            }
            used_left[l..l + free].fill(true);
            used_right[r..r + free].fill(true);
            taken.push(Piece {
                left: l,
                right: r,
                lines: free,
            });
            start += free;
        }
    }
    taken
}
