//! Which asks a gate stands on, and the order in which they are to land (hgl-ai#4864). A
//! change that depends on one ahead of it is gated on the `main` that it is to land on.
//! Whether one depends on another is for `past.rs` alone to say ([voided_by]).
use crate::past::{AskedOn, voided_by};
use std::collections::{BTreeMap, BTreeSet};

/// What an ask changes.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub unit: String,
    pub paths: BTreeSet<String>,
}

/// One ask of this round that has its pass, or lacks its gate alone.
#[derive(Debug)]
pub(crate) struct Below {
    pub request: String,
    pub pr: u64,
    pub head: String,
    paths: BTreeSet<String>,
    /// The places of those under it.
    under: BTreeSet<usize>,
}

/// The asks of one round that later ones can stand on, in the order of landing.
#[derive(Default)]
pub(crate) struct Stack {
    /// `figures.stack_ahead`. With 0 no ask is ever added.
    pub most: usize,
    /// The gate of one before the ask looked at is under way, so that ask cannot land now.
    pub busy: bool,
    below: Vec<Below>,
}

impl Stack {
    pub fn new(most: u32) -> Self {
        Self {
            most: most as usize,
            busy: false,
            below: Vec::new(),
        }
    }

    pub fn add(&mut self, request: &str, pr: u64, head: &str, change: &Change) {
        if self.most == 0 {
            return;
        }
        let under = self.depends(&change.unit);
        self.below.push(Below {
            request: request.into(),
            pr,
            head: head.into(),
            paths: change.paths.clone(),
            under,
        });
    }

    /// Those that a change of this unit depends on, with those that these depend on.
    fn depends(&self, unit: &str) -> BTreeSet<usize> {
        let mut all = BTreeSet::new();
        for (at, below) in self.below.iter().enumerate() {
            if voided_by(unit, &below.paths) {
                all.insert(at);
                all.extend(&below.under);
            }
        }
        all
    }

    /// What the gate of this unit stands on beside `main`, in the order of landing. A
    /// target that needs the exact `main` stands on nothing, nor does a gate above a change
    /// of `units/checks`: the builder judges by the landed one.
    pub fn under(&self, unit: &str) -> Vec<&Below> {
        // Every path voids the gate of such a target.
        if voided_by(unit, &BTreeSet::new()) {
            return Vec::new();
        }
        let under = self.depends(unit).into_iter();
        let under: Vec<_> = under.map(|at| &self.below[at]).collect();
        let checks = |path: &String| path.starts_with("units/checks/");
        match under.iter().any(|below| below.paths.iter().any(checks)) {
            true => Vec::new(),
            false => under,
        }
    }
}

/// The places of these requests, which are in queue order, in the order of landing. That is
/// queue order, but for an ask that is late: one that depends on it has an older gate, so
/// the late one goes after that and voids nothing. `gates` has the saved gates in the order
/// asked for, and `live` the requests whose gates still count. A change that is not known
/// is taken to depend on each other.
pub(crate) fn order(
    asks: &[&str],
    gates: &[AskedOn],
    live: &BTreeSet<String>,
    changes: &BTreeMap<String, Change>,
) -> Vec<usize> {
    let on = |a: usize, b: usize| {
        let mut rows = gates.iter().filter(|row| row.request == asks[a]);
        rows.any(|row| row.on.iter().any(|request| request == asks[b]))
    };
    let needs = |a: usize, b: usize| match (changes.get(asks[a]), changes.get(asks[b])) {
        (Some(a), Some(b)) => voided_by(&a.unit, &b.paths),
        _ => true,
    };
    let asked = |a: usize| {
        let at = gates.iter().position(|row| row.request == asks[a]);
        at.filter(|_| live.contains(asks[a]))
    };
    // Whether `a` has to land before `b`.
    let before = |a: usize, b: usize| {
        if on(b, a) || on(a, b) {
            return on(b, a);
        }
        match (asked(a), asked(b)) {
            (Some(first), Some(then)) => first < then && needs(a, b),
            (Some(_), None) => a > b && needs(a, b),
            _ => false,
        }
    };
    let mut left: Vec<usize> = (0..asks.len()).collect();
    let mut order = Vec::new();
    while !left.is_empty() {
        let free = |b: &usize| !left.iter().any(|a| a != b && before(*a, *b));
        // Gates in a circle leave none free. Then the queue decides.
        let next = left.iter().position(free).unwrap_or(0);
        order.push(left.remove(next));
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(unit: &str, path: &str) -> Change {
        Change {
            unit: unit.into(),
            paths: [path.to_owned()].into(),
        }
    }

    fn stack(most: u32, changes: &[(&str, &str)]) -> Stack {
        let mut stack = Stack::new(most);
        for (pr, (unit, path)) in (1..).zip(changes) {
            stack.add(&format!("land-{pr}"), pr, "head", &change(unit, path));
        }
        stack
    }

    #[test]
    fn a_gate_stands_on_those_it_depends_on_and_on_theirs() {
        let ahead = [
            ("rules", "units/rules/a"),
            ("tree", "units/tree/a"),
            ("repository", "docs/a"),
            ("install", "units/install/a"),
            ("tree", "units/tree/b"),
        ];
        let under = |most, ahead: &[_], unit: &str| -> Vec<u64> {
            let stack = stack(most, ahead);
            stack.under(unit).iter().map(|below| below.pr).collect()
        };
        assert_eq!(under(3, &ahead, "tree"), [2, 5]);
        assert_eq!(under(3, &ahead, "rules"), [1]);
        // It reads `rules`.
        assert_eq!(under(3, &ahead, "install"), [1, 4]);
        assert!(under(3, &ahead, "cap").is_empty());
        for exact in ["repository", "kit", "contracts", "release"] {
            assert!(under(3, &ahead, exact).is_empty(), "{exact}");
        }
        // A path that each unit can read, and what that change depends on itself.
        let root = [("tree", "units/tree/a"), ("repository", "ci/a")];
        assert_eq!(under(3, &root, "cap"), [1, 2]);
        let checks = [("tree", "units/tree/a"), ("checks", "units/checks/a")];
        assert!(under(3, &checks, "tree").is_empty());
        assert!(under(0, &ahead, "tree").is_empty());
    }

    fn gate(request: &str, on: &[&str]) -> AskedOn {
        AskedOn {
            request: request.into(),
            unit: "tree".into(),
            platform: "linux-x86_64".into(),
            main: "a".repeat(40),
            on: on.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The unit of each ask, the saved gates, those that count, and the order.
    type Case<'a> = (
        &'a [(&'a str, &'a str)],
        &'a [AskedOn],
        &'a [&'a str],
        [usize; 3],
    );

    #[test]
    fn a_late_ask_lands_after_the_gates_that_it_would_void() {
        let asks = ["a", "b", "c"];
        let same = [("a", "tree"), ("b", "tree"), ("c", "tree")];
        let other = [("a", "tree"), ("b", "cap"), ("c", "tree")];
        // `a` is read by `c`, and does not read it.
        let read = [("a", "rules"), ("b", "cap"), ("c", "install")];
        // `a` reads `b`, which does not read it.
        let reads = [("a", "install"), ("b", "rules"), ("c", "cap")];
        let cases: [Case; 12] = [
            (&reads, &[gate("b", &[])], &["b"], [0, 1, 2]),
            // The same once `a` has its gate too.
            (
                &reads,
                &[gate("b", &[]), gate("a", &[])],
                &["a", "b"],
                [0, 1, 2],
            ),
            (&same, &[], &[], [0, 1, 2]),
            (&same, &[gate("b", &[])], &["b"], [1, 0, 2]),
            (&same, &[gate("c", &[])], &["c"], [2, 0, 1]),
            (&other, &[gate("c", &[])], &["c"], [1, 2, 0]),
            (&other, &[gate("b", &[])], &["b"], [0, 1, 2]),
            (&read, &[gate("c", &[])], &["c"], [1, 2, 0]),
            // The gate of `c` came first, and that of `a` stands on nothing.
            (
                &read,
                &[gate("c", &[]), gate("a", &[])],
                &["a", "c"],
                [1, 2, 0],
            ),
            // Its gate counts no more, so nothing is lost.
            (&same, &[gate("b", &[])], &[], [0, 1, 2]),
            // It stays on top, whatever was asked for again since.
            (
                &same,
                &[gate("a", &["b"]), gate("b", &[])],
                &["a", "b"],
                [1, 0, 2],
            ),
            // No change is known.
            (&[], &[gate("b", &[])], &["b"], [1, 0, 2]),
        ];
        for (n, (units, gates, live, wanted)) in cases.into_iter().enumerate() {
            let changes = units.iter().map(|(ask, unit): &(&str, &str)| {
                let path = format!("units/{unit}/{ask}");
                (ask.to_string(), change(unit, &path))
            });
            let live = live.iter().map(|s| s.to_string()).collect();
            assert_eq!(
                order(&asks, gates, &live, &changes.collect()),
                wanted,
                "{n}"
            );
        }
    }

    #[test]
    fn gates_in_a_circle_leave_the_order_to_the_queue() {
        let gates = [gate("a", &["b"]), gate("b", &["a"])];
        let order = order(&["a", "b"], &gates, &BTreeSet::new(), &BTreeMap::new());
        assert_eq!(order.len(), 2);
    }
}
