//! Whole-text repository globs. Each state holds the positions reachable
//! after reading a prefix, including positions reachable by skipping stars.
use std::collections::BTreeSet;

fn closure(pattern: &[char], positions: &mut Vec<usize>) {
    let mut next = Vec::new();
    for &position in positions.iter() {
        if next.last().is_some_and(|&last| last >= position) {
            continue;
        }
        let mut end = position;
        while pattern.get(end) == Some(&'*') {
            end += 1;
        }
        next.extend(position..=end);
    }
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

/// A single budget is shared by all comparisons in one diagnostic pass.
pub struct Budget(usize);

impl Budget {
    pub fn new(work: usize) -> Self {
        Self(work)
    }

    pub fn spend(&mut self, work: usize) -> Option<()> {
        self.0 = self.0.checked_sub(work)?;
        Some(())
    }
}

/// True when every string matched by `later` is covered, false when there
/// is a counterexample, and None when the diagnostic budget runs out.
pub fn covers(earlier: &[&str], later: &str, budget: &mut Budget) -> Option<bool> {
    for &pattern in earlier {
        budget.spend(pattern.len() + later.len() + 1)?;
        if pattern == "*" || pattern == later {
            return Some(true);
        }
    }
    for &pattern in earlier {
        if includes(&[pattern], later, budget)? {
            return Some(true);
        }
    }
    if earlier.len() <= 1 {
        return Some(false);
    }
    includes(earlier, later, budget)
}

fn includes(earlier: &[&str], later: &str, budget: &mut Budget) -> Option<bool> {
    // Charge setup and every candidate transition by total pattern size.
    // This includes scans of all active positions and ordered-set operations.
    let width = earlier.iter().map(|p| p.len() + 1).sum::<usize>() + later.len() + 1;
    let cost = width.saturating_mul(16);
    budget.spend(cost)?;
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
        budget.spend(cost)?;
        let accepts = |i: usize| state[i].last() == Some(&patterns[i].len());
        if accepts(0) && !(1..patterns.len()).any(accepts) {
            return Some(false);
        }
        // Characters absent from all literals have the same transitions.
        for symbol in alphabet.iter().copied().map(Some).chain([None]) {
            budget.spend(cost)?;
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
                pending.push(next);
            }
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_coverage_uses_whole_text_and_the_union_of_patterns() {
        let covers =
            |earlier: &[&str], later| super::covers(earlier, later, &mut Budget::new(1_000_000));
        assert_eq!(covers(&["hgl-*"], "hgl-compiler*"), Some(true));
        assert_eq!(covers(&["hgl-?", "hgl-??*"], "hgl-?*"), Some(true));
        assert_eq!(covers(&["*é?"], "é界"), Some(true));
        assert_eq!(covers(&["hgl-?"], "hgl-*"), Some(false));
        assert_eq!(covers(&["compiler"], "hgl-compiler"), Some(false));
        assert_eq!(covers(&["hgl-**", "*a?????????????"], "hgl-*"), Some(true));
    }

    #[test]
    fn exhaustion_is_distinct_from_a_counterexample() {
        let mut budget = Budget::new(8);
        assert_eq!(covers(&["abc"], "abc", &mut budget), Some(true));
        assert_eq!(covers(&["abc"], "abc", &mut budget), None);
    }
}
