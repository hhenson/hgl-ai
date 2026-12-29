//! Whole-text repository globs. Each state holds the positions reachable
//! after reading a prefix, including positions reachable by skipping stars.
use std::collections::BTreeSet;

fn closure(pattern: &[char], positions: &mut Vec<usize>) {
    let mut next = Vec::new();
    for &position in positions.iter() {
        let mut end = position;
        while pattern.get(end) == Some(&'*') {
            end += 1;
        }
        next.extend(position..=end);
    }
    next.sort_unstable();
    next.dedup();
    *positions = next;
}

fn advance(pattern: &[char], positions: &[usize], input: Option<char>) -> Vec<usize> {
    let mut next = Vec::new();
    for &position in positions {
        match pattern.get(position) {
            Some('*') => next.push(position),
            Some('?') => next.push(position + 1),
            Some(&literal) if Some(literal) == input => next.push(position + 1),
            _ => {}
        }
    }
    closure(pattern, &mut next);
    next
}

/// Is every string matched by `later` accepted by the earlier list?
pub fn covers(earlier: &[&str], later: &str) -> bool {
    if earlier.contains(&"*") || earlier.contains(&later) {
        return true;
    }
    let patterns: Vec<Vec<char>> = std::iter::once(later)
        .chain(earlier.iter().copied())
        .map(|pattern| pattern.chars().collect())
        .collect();
    let alphabet: BTreeSet<_> = patterns
        .iter()
        .flatten()
        .copied()
        .filter(|c| !matches!(c, '*' | '?'))
        .collect();
    let mut initial = Vec::new();
    for pattern in &patterns {
        let mut positions = vec![0];
        closure(pattern, &mut positions);
        initial.push(positions);
    }
    let mut pending = vec![initial.clone()];
    let mut seen = BTreeSet::from([initial]);
    while let Some(state) = pending.pop() {
        let accepts = |i: usize| state[i].last() == Some(&patterns[i].len());
        if accepts(0) && !(1..patterns.len()).any(accepts) {
            return false;
        }
        // Characters absent from all literals have the same transitions.
        for symbol in alphabet.iter().copied().map(Some).chain([None]) {
            let narrower = advance(&patterns[0], &state[0], symbol);
            if narrower.is_empty() {
                continue;
            }
            let next: Vec<_> = std::iter::once(narrower)
                .chain(
                    patterns[1..]
                        .iter()
                        .zip(&state[1..])
                        .map(|(p, s)| advance(p, s, symbol)),
                )
                .collect();
            if seen.insert(next.clone()) {
                // Bound the work of a warning for adversarial patterns.
                if seen.len() > 4096 {
                    return false;
                }
                pending.push(next);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_coverage_uses_whole_text_and_the_union_of_patterns() {
        assert!(covers(&["hgl-*"], "hgl-compiler*"));
        assert!(covers(&["hgl-?", "hgl-??*"], "hgl-?*"));
        assert!(covers(&["*é?"], "é界"));
        assert!(!covers(&["hgl-?"], "hgl-*"));
        assert!(!covers(&["compiler"], "hgl-compiler"));
    }
}
