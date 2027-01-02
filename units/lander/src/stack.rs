//! Which asks a gate stands on, and the order in which they are to land (hgl-ai#4864). A
//! change that depends on one ahead of it is gated on the `main` that it is to land on.
//! Whether one depends on another is for `past.rs` alone to say ([voided_by]).
use crate::{
    libs::LibUsers,
    past::{AskedOn, voided_by_with},
};
use std::collections::{BTreeMap, BTreeSet};

/// What an ask changes.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub unit: String,
    pub paths: BTreeSet<String>,
    /// Additional gated targets beyond `unit` (e.g. a library's transitive users, or a
    /// provider library whose `lib.toml` changed and its transitive users).
    pub extra_targets: BTreeSet<String>,
}

impl Change {
    fn independent(&self, other: &Change, libs: &LibUsers) -> bool {
        !self.depends_on(other, libs) && !other.depends_on(self, libs)
    }

    /// Whether the landing of the other would void a gate of this one.
    fn depends_on(&self, other: &Change, libs: &LibUsers) -> bool {
        std::iter::once(&self.unit)
            .chain(&self.extra_targets)
            .any(|target| voided_by_with(target, &other.paths, libs))
    }
}

/// An ask that is to land before each later one that is not independent of it
/// (hgl-ai#4843).
struct Waiter {
    pr: u64,
    /// `None`: no later ask lands before it.
    change: Option<Change>,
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
    below: Vec<Below>,
    /// The asks before the one looked at that wait for a gate, or for one of these.
    waiters: Vec<Waiter>,
    /// Transitive users of each shared library on `main`.
    libs: LibUsers,
}

impl Stack {
    pub fn new(most: u32) -> Self {
        Self::with_libs(most, LibUsers::new())
    }

    pub fn with_libs(most: u32, libs: LibUsers) -> Self {
        Self {
            most: most as usize,
            below: Vec::new(),
            waiters: Vec::new(),
            libs,
        }
    }

    pub fn set_libs(&mut self, libs: LibUsers) {
        self.libs = libs;
    }

    pub fn add(&mut self, request: &str, pr: u64, head: &str, change: &Change) {
        if self.most == 0 {
            return;
        }
        let mut under = BTreeSet::new();
        for target in std::iter::once(&change.unit).chain(&change.extra_targets) {
            under.extend(self.depends(target));
        }
        self.below.push(Below {
            request: request.into(),
            pr,
            head: head.into(),
            paths: change.paths.clone(),
            under,
        });
    }

    /// This ask waits for its gate, or for one before it. Without a change it holds up each
    /// later one.
    pub fn wait(&mut self, pr: u64, change: Option<Change>) {
        self.waiters.push(Waiter { pr, change });
    }

    pub fn has_waiters(&self) -> bool {
        !self.waiters.is_empty()
    }

    /// Why this change cannot land now, though it has its pass: the first of those that wait
    /// which it depends on, or which depends on it. One that passes the others voids no gate of
    /// theirs, so nobody is passed over without end.
    pub fn held_up(&self, change: Option<&Change>) -> Option<String> {
        self.waiters.iter().find_map(|waiter| {
            let pr = waiter.pr;
            match (&waiter.change, change) {
                (Some(first), Some(then)) => {
                    let one = !first.independent(then, &self.libs);
                    one.then(|| {
                        format!(
                            "#{pr} is ahead in the queue and still waits, and one of the two \
                             changes depends on the other"
                        )
                    })
                }
                _ => Some(format!(
                    "#{pr} is ahead in the queue, and its gate is asked for first"
                )),
            }
        })
    }

    /// A stack may pass only independent waiters outside its own membership.
    pub fn can_land(
        &self,
        members: &[&crate::queue::LandAsk],
        changes: &BTreeMap<String, Change>,
    ) -> bool {
        self.waiters.iter().all(|waiter| {
            members.iter().any(|ask| ask.pr == waiter.pr)
                || waiter.change.as_ref().is_some_and(|first| {
                    members.iter().all(|ask| {
                        let change = changes.get(&ask.request);
                        change.is_some_and(|then| first.independent(then, &self.libs))
                    })
                })
        })
    }

    /// Those that a change of this unit depends on, with those that these depend on.
    fn depends(&self, unit: &str) -> BTreeSet<usize> {
        let mut all = BTreeSet::new();
        for (at, below) in self.below.iter().enumerate() {
            if voided_by_with(unit, &below.paths, &self.libs) {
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
        if voided_by_with(unit, &BTreeSet::new(), &self.libs) {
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
#[cfg(test)]
pub(crate) fn order(
    asks: &[&str],
    gates: &[AskedOn],
    live: &BTreeSet<String>,
    changes: &BTreeMap<String, Change>,
) -> Vec<usize> {
    order_with(asks, gates, live, changes, &LibUsers::new())
}

pub(crate) fn order_with(
    asks: &[&str],
    gates: &[AskedOn],
    live: &BTreeSet<String>,
    changes: &BTreeMap<String, Change>,
    libs: &LibUsers,
) -> Vec<usize> {
    let on = |a: usize, b: usize| {
        let mut rows = gates.iter().filter(|row| row.request == asks[a]);
        rows.any(|row| row.on.iter().any(|request| request == asks[b]))
    };
    let needs = |a: usize, b: usize| match (changes.get(asks[a]), changes.get(asks[b])) {
        (Some(a), Some(b)) => a.depends_on(b, libs),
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
            extra_targets: BTreeSet::new(),
        }
    }

    fn lib_change(unit: &str, path: &str, users: &[&str]) -> Change {
        Change {
            unit: unit.into(),
            paths: [path.to_owned()].into(),
            extra_targets: users.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn lib_users() -> LibUsers {
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>()
        };
        LibUsers::from([
            ("recipe".into(), set(&["builder", "engine", "tester"])),
            ("engine".into(), set(&["builder", "tester"])),
        ])
    }

    fn stack(most: u32, changes: &[(&str, &str)]) -> Stack {
        let mut stack = Stack::with_libs(most, lib_users());
        for (pr, (unit, path)) in (1..).zip(changes) {
            stack.add(&format!("land-{pr}"), pr, "head", &change(unit, path));
        }
        stack
    }

    #[test]
    fn a_gate_stands_on_those_it_depends_on_and_on_theirs() {
        let ahead = [
            ("recipe", "libs/recipe/src/lib.rs"),
            ("tree", "units/tree/a"),
            ("repository", "docs/a"),
            ("builder", "units/builder/a"),
            ("tree", "units/tree/b"),
        ];
        let under = |most, ahead: &[_], unit: &str| -> Vec<u64> {
            let stack = stack(most, ahead);
            stack.under(unit).iter().map(|below| below.pr).collect()
        };
        assert_eq!(under(3, &ahead, "tree"), [2, 5]);
        assert_eq!(under(3, &ahead, "recipe"), [1]);
        // `builder` is a transitive user of `recipe`.
        assert_eq!(under(3, &ahead, "builder"), [1, 4]);
        // `cap` does not use `recipe`.
        assert!(under(3, &ahead, "cap").is_empty());
        // Its gate reads the whole tree.
        assert_eq!(under(3, &ahead, "checks"), [1, 2, 3, 4, 5]);
        // `tester` uses `engine`, which does not read `tester` in `under`.
        let engine = [("engine", "libs/engine/src/lib.rs")];
        assert_eq!(under(3, &engine, "tester"), [1]);
        let tester = [("tester", "units/tester/a")];
        assert!(under(3, &tester, "builder").is_empty());
        for exact in ["repository", "kit", "contracts", "release"] {
            assert!(under(3, &ahead, exact).is_empty(), "{exact}");
        }
        // A path that each unit can read, and what that change depends on itself.
        let root = [("tree", "units/tree/a"), ("repository", "ci/a")];
        assert_eq!(under(3, &root, "cap"), [1, 2]);
        let checks = [("tree", "units/tree/a"), ("checks", "units/checks/a")];
        assert!(under(3, &checks, "tree").is_empty());
        assert!(under(3, &checks, "checks").is_empty());
        assert!(under(0, &ahead, "tree").is_empty());

        // A library change with extra targets pulls in earlier changes to its users, so a
        // later user stands on both in landing order.
        let mut s = Stack::with_libs(3, lib_users());
        s.add("land-1", 1, "head", &change("builder", "units/builder/a"));
        s.add(
            "land-2",
            2,
            "head",
            &lib_change("engine", "libs/engine/src/lib.rs", &["builder", "tester"]),
        );
        let prs: Vec<u64> = s.under("tester").iter().map(|b| b.pr).collect();
        assert_eq!(prs, [1, 2]);
    }

    #[test]
    fn a_change_passes_only_those_that_wait_and_are_independent_of_it() {
        let held = |waiting: &[Change], then: &Change| {
            // No gate stands on another, and the order is the same.
            let mut stack = Stack::with_libs(0, lib_users());
            for (pr, c) in (1..).zip(waiting) {
                stack.wait(pr, Some(c.clone()));
            }
            let why = stack.held_up(Some(then));
            let pr = |why: String| why[1..].split(' ').next().unwrap().parse::<u64>().unwrap();
            why.map(pr)
        };
        let install = change("install", "units/install/a");
        let rules = change("rules", "units/rules/a");
        let tree = change("tree", "units/tree/a");
        let tree_b = change("tree", "units/tree/b");
        let cap = change("cap", "units/cap/a");
        let checks = change("checks", "units/checks/a");
        let builder = change("builder", "units/builder/a");
        let tester = change("tester", "units/tester/a");
        let recipe = lib_change(
            "recipe",
            "libs/recipe/src/lib.rs",
            &["builder", "engine", "tester"],
        );
        let engine = lib_change("engine", "libs/engine/src/lib.rs", &["builder", "tester"]);
        type Row<'a> = (&'a [Change], &'a Change, Option<u64>);
        let rows: [Row; 14] = [
            (&[], &tree, None),
            // Unrelated units pass each other.
            (std::slice::from_ref(&install), &rules, None),
            (std::slice::from_ref(&install), &cap, None),
            (std::slice::from_ref(&install), &checks, Some(1)),
            (std::slice::from_ref(&tree), &tree_b, Some(1)),
            // A library and its direct/transitive users depend on each other in either order.
            (std::slice::from_ref(&recipe), &builder, Some(1)),
            (std::slice::from_ref(&builder), &recipe, Some(1)),
            (std::slice::from_ref(&engine), &tester, Some(1)),
            (std::slice::from_ref(&tester), &engine, Some(1)),
            (std::slice::from_ref(&recipe), &engine, Some(1)),
            // A unit that does not use the library passes it freely.
            (std::slice::from_ref(&recipe), &tree, None),
            (std::slice::from_ref(&checks), &tree, Some(1)),
            // Each one that waits counts, not the first alone.
            (&[rules.clone(), tree.clone()], &tree_b, Some(2)),
            (&[rules.clone(), tree.clone()], &cap, None),
        ];
        for (waiting, then, by) in rows {
            assert_eq!(held(waiting, then), by, "{waiting:?} {then:?}");
        }
        // Their gates need the exact `main`.
        for exact in ["repository", "kit", "contracts", "release"] {
            let exact = change(exact, "docs/a");
            assert_eq!(
                held(std::slice::from_ref(&exact), &cap),
                Some(1),
                "{exact:?}"
            );
            assert_eq!(
                held(std::slice::from_ref(&cap), &exact),
                Some(1),
                "{exact:?}"
            );
        }
    }

    #[test]
    fn a_change_that_is_not_known_passes_none_and_none_passes_it() {
        let mut stack = Stack::new(0);
        assert!(!stack.has_waiters() && stack.held_up(None).is_none());
        stack.wait(1, Some(change("tree", "units/tree/a")));
        assert!(stack.has_waiters() && stack.held_up(None).is_some());
        let cap = change("cap", "units/cap/a");
        assert!(stack.held_up(Some(&cap)).is_none());
        stack.wait(2, None);
        assert!(stack.held_up(Some(&cap)).unwrap().starts_with("#2 "));
    }

    fn gate(request: &str, on: &[&str]) -> AskedOn {
        AskedOn {
            request: request.into(),
            unit: "tree".into(),
            platform: "linux-x86_64".into(),
            main: "a".repeat(40),
            on: on.iter().map(|s| s.to_string()).collect(),
            pending: false,
        }
    }

    /// The change of each ask, the saved gates, those that count, and the order.
    type Case<'a> = (
        &'a [(&'a str, &'a str, &'a str)],
        &'a [AskedOn],
        &'a [&'a str],
        [usize; 3],
    );

    #[test]
    fn a_late_ask_lands_after_the_gates_that_it_would_void() {
        let asks = ["a", "b", "c"];
        let same = [
            ("a", "tree", "units/tree/a"),
            ("b", "tree", "units/tree/b"),
            ("c", "tree", "units/tree/c"),
        ];
        let other = [
            ("a", "tree", "units/tree/a"),
            ("b", "cap", "units/cap/b"),
            ("c", "tree", "units/tree/c"),
        ];
        // `a` (`recipe`) is used by `c` (`builder`).
        let read = [
            ("a", "recipe", "libs/recipe/a"),
            ("b", "cap", "units/cap/b"),
            ("c", "builder", "units/builder/c"),
        ];
        // `a` (`builder`) uses `b` (`recipe`), which does not depend on `builder` here.
        let reads = [
            ("a", "builder", "units/builder/a"),
            ("b", "recipe", "libs/recipe/b"),
            ("c", "cap", "units/cap/c"),
        ];
        // `b` reads the whole tree.
        let whole = [
            ("a", "tree", "units/tree/a"),
            ("b", "checks", "units/checks/b"),
            ("c", "cap", "units/cap/c"),
        ];
        let libs = lib_users();
        let cases: [Case; 13] = [
            (&whole, &[gate("b", &[])], &["b"], [1, 0, 2]),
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
            let changes = units.iter().map(|(ask, unit, path): &(&str, &str, &str)| {
                (ask.to_string(), change(unit, path))
            });
            let live = live.iter().map(|s| s.to_string()).collect();
            assert_eq!(
                order_with(&asks, gates, &live, &changes.collect(), &libs),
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
