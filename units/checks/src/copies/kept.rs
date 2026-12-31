//! Which lines of a file are the lines of its old text.

use std::collections::HashMap;

/// The largest table of the longest common part. What is larger is divided.
const TABLE: usize = 4_000_000;

/// The place in `old` of each line of `new` that stays, and `None` for one that is added.
pub(super) fn kept(old: &[u32], new: &[u32]) -> Vec<Option<usize>> {
    let mut kept = vec![None; new.len()];
    keep(old, new, 0, &mut kept);
    kept
}

/// Equal ends first, then between the lines that are in both once, then the longest common
/// part. `from` is the place of `old` in the whole text.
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
    let anchors = anchors(old, new);
    if anchors.is_empty() {
        keep_longest(old, new, from, kept);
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

/// The lines that each side has once, as many as stand in the same order in both.
fn anchors(old: &[u32], new: &[u32]) -> Vec<(usize, usize)> {
    fn once(lines: &[u32]) -> HashMap<u32, Option<usize>> {
        let mut found = HashMap::new();
        for (at, &line) in lines.iter().enumerate() {
            found
                .entry(line)
                .and_modify(|place| *place = None)
                .or_insert(Some(at));
        }
        found
    }
    let (in_old, in_new) = (once(old), once(new));
    let pairs: Vec<(usize, usize)> = new
        .iter()
        .enumerate()
        .filter(|(_, line)| in_new[*line].is_some())
        .filter_map(|(at, line)| Some(((*in_old.get(line)?)?, at)))
        .collect();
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

fn keep_longest(old: &[u32], new: &[u32], from: usize, kept: &mut [Option<usize>]) {
    if old.len() > 1 && old.len().saturating_mul(new.len()) > TABLE {
        // Each half of the old text with the part of the new one that it has most of.
        let (first, second) = old.split_at(old.len() / 2);
        let before = common(first.iter(), new.iter());
        let after = common(second.iter().rev(), new.iter().rev());
        let cut = (0..=new.len())
            .max_by_key(|&cut| before[cut] + after[new.len() - cut])
            .unwrap_or(0);
        let (kept_first, kept_second) = kept.split_at_mut(cut);
        keep_longest(first, &new[..cut], from, kept_first);
        keep_longest(second, &new[cut..], from + first.len(), kept_second);
        return;
    }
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

/// How many lines `old` has in common, in order, with each beginning of `new`.
fn common<'a>(
    old: impl Iterator<Item = &'a u32>,
    new: impl ExactSizeIterator<Item = &'a u32> + Clone,
) -> Vec<u32> {
    let mut row = vec![0_u32; new.len() + 1];
    for line in old {
        let mut corner = 0;
        for (at, other) in new.clone().enumerate() {
            let above = row[at + 1];
            row[at + 1] = if line == other {
                corner + 1
            } else {
                above.max(row[at])
            };
            corner = above;
        }
    }
    row
}
