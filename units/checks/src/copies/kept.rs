//! Which lines of a file are the lines of its old text.

use std::collections::HashMap;

/// The largest table of the longest common part.
const TABLE: usize = 4_000_000;
/// The most lines that may come and go in a text that is too large for a table. With more,
/// the first of a line goes with the first, the second with the second, as far as their
/// order allows.
const EDITS: usize = 1_000;

/// The place in `old` of each line of `new` that stays, and `None` for one that is added.
pub(super) fn kept(old: &[u32], new: &[u32]) -> Vec<Option<usize>> {
    let mut kept = vec![None; new.len()];
    keep(old, new, 0, &mut kept);
    kept
}

/// Equal ends first, then between the lines that are in both once, then the longest common
/// part. `TABLE` and `EDITS` bound the work. `from` is the place of `old` in the whole text.
fn keep(mut old: &[u32], mut new: &[u32], mut from: usize, mut kept: &mut [Option<usize>]) {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    for (at, place) in kept[..head].iter_mut().enumerate() {
        *place = Some(from + at);
    }
    (old, new, kept) = (&old[head..], &new[head..], &mut kept[head..]);
    from += head;
    let tail = old.iter().rev().zip(new.iter().rev());
    let tail = tail.take_while(|(a, b)| a == b).count();
    let (old_end, new_end) = (old.len() - tail, new.len() - tail);
    for (at, place) in kept[new_end..].iter_mut().enumerate() {
        *place = Some(from + old_end + at);
    }
    (old, new, kept) = (&old[..old_end], &new[..new_end], &mut kept[..new_end]);
    if old.is_empty() || new.is_empty() {
        return;
    }
    let anchors = in_order(new, &once(old), &once(new));
    if anchors.is_empty() {
        if old.len().saturating_mul(new.len()) <= TABLE {
            keep_longest(old, new, from, kept);
        } else {
            let pairs =
                few_edits(old, new).unwrap_or_else(|| in_order(new, &each(old), &each(new)));
            for (at_old, at_new) in pairs {
                kept[at_new] = Some(from + at_old);
            }
        }
        return;
    }
    let (mut from_old, mut from_new) = (0, 0);
    for (at_old, at_new) in anchors.into_iter().chain([(old.len(), new.len())]) {
        keep(
            &old[from_old..at_old],
            &new[from_new..at_new],
            from + from_old,
            &mut kept[from_new..at_new],
        );
        if at_new < new.len() {
            kept[at_new] = Some(from + at_old);
        }
        (from_old, from_new) = (at_old + 1, at_new + 1);
    }
}

/// The places of each line's text.
type Places = HashMap<u32, Vec<usize>>;

fn each(lines: &[u32]) -> Places {
    let mut places = Places::new();
    for (at, &line) in lines.iter().enumerate() {
        places.entry(line).or_default().push(at);
    }
    places
}

fn once(lines: &[u32]) -> Places {
    let mut places = each(lines);
    places.retain(|_, places| places.len() == 1);
    places
}

/// The first place of a line on one side with its first on the other, and so on: as many
/// pairs as stand in the same order in both.
fn in_order(new: &[u32], in_old: &Places, in_new: &Places) -> Vec<(usize, usize)> {
    let mut pairs = vec![None; new.len()];
    for (line, places) in in_new {
        let old = in_old.get(line).into_iter().flatten();
        for (&at_new, &at_old) in places.iter().zip(old) {
            pairs[at_new] = Some((at_old, at_new));
        }
    }
    let pairs: Vec<(usize, usize)> = pairs.into_iter().flatten().collect();
    // The longest rising row: the last pair of the best row of each length, and what each
    // pair follows.
    let mut last: Vec<usize> = Vec::new();
    let mut follows = vec![None; pairs.len()];
    for (index, pair) in pairs.iter().enumerate() {
        let length = last.partition_point(|&end| pairs[end].0 < pair.0);
        follows[index] = length.checked_sub(1).map(|before| last[before]);
        if length == last.len() {
            last.push(index);
        } else {
            last[length] = index;
        }
    }
    let mut row: Vec<_> = std::iter::successors(last.last().copied(), |&at| follows[at])
        .map(|at| pairs[at])
        .collect();
    row.reverse();
    row
}

pub(super) fn keep_longest(old: &[u32], new: &[u32], from: usize, kept: &mut [Option<usize>]) {
    let width = new.len() + 1;
    let mut longest = vec![0_u32; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            longest[i * width + j] = if old[i] == new[j] {
                longest[(i + 1) * width + j + 1] + 1
            } else {
                longest[(i + 1) * width + j].max(longest[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            kept[j] = Some(from + i);
            (i, j) = (i + 1, j + 1);
        } else if longest[(i + 1) * width + j] >= longest[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

/// The lines that stay where at most `EDITS` lines come and go (Myers, "An O(ND) difference
/// algorithm"), or `None` where more do.
pub(super) fn few_edits(old: &[u32], new: &[u32]) -> Option<Vec<(usize, usize)>> {
    // Diagonal `k - edits` is at `k`: how many old lines the best way with so many edits has
    // passed there, where the new ones are that many less the diagonal.
    let mut ways: Vec<Vec<isize>> = Vec::new();
    let (old_end, new_end) = (old.len() as isize, new.len() as isize);
    // The best way without its last equal lines, and whether an old line went last.
    let step = |ways: &[Vec<isize>], edits: usize, k: usize| -> (isize, bool) {
        let Some(before) = edits.checked_sub(1).map(|before| &ways[before]) else {
            return (0, false);
        };
        let went = k.checked_sub(2).map(|k| before[k] + 1);
        let came = before.get(k).copied();
        match (went, came) {
            (Some(went), Some(came)) if went > came => (went, true),
            (_, Some(came)) => (came, false),
            (went, None) => (went.unwrap_or(0), true),
        }
    };
    for edits in 0..=EDITS {
        let mut way = vec![0; 2 * edits + 1];
        for k in (0..=2 * edits).step_by(2) {
            let diagonal = k as isize - edits as isize;
            let (mut at, _) = step(&ways, edits, k);
            while at < old_end
                && (0..new_end).contains(&(at - diagonal))
                && old[at as usize] == new[(at - diagonal) as usize]
            {
                at += 1;
            }
            way[k] = at;
            if at >= old_end && at - diagonal >= new_end {
                ways.push(way);
                return Some(way_back(&ways, k, step));
            }
        }
        ways.push(way);
    }
    None
}

/// The equal lines on the way that ends at `k`.
fn way_back(
    ways: &[Vec<isize>],
    mut k: usize,
    step: impl Fn(&[Vec<isize>], usize, usize) -> (isize, bool),
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for edits in (0..ways.len()).rev() {
        let diagonal = k as isize - edits as isize;
        let (from, went) = step(ways, edits, k);
        pairs.extend((from..ways[edits][k]).map(|at| (at as usize, (at - diagonal) as usize)));
        if went {
            k -= 2;
        }
    }
    pairs
}
