//! Which commit of `main` came before which, by what the landings say of it. Each one names
//! `main` before it and after it. Those are facts about the commits, so a copy of a landing,
//! its time and its place in the event stream change nothing here.
use super::*;

/// So many of the latest commits stay without a use: the next landing begins at one of them.
const LATEST: usize = 16;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Commit {
    // Commits that are known to come before this one. Those have their own.
    #[serde(skip_serializing_if = "Set::is_empty", default)]
    after: Set<String>,
    // The time of the last landing that names it. It only says what to keep.
    at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Line(Map<String, Commit>);

impl Line {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Take the `merge` of a landing. The owner's own can name no `main` before it. The
    /// result does not depend on the order in which landings come.
    pub(crate) fn link(&mut self, merge: &Value, at: i64) {
        let steps = ["previous_main", "merge_commit", "resulting_main"];
        let steps: Vec<_> = steps.iter().filter_map(|k| merge[*k].as_str()).collect();
        for commit in &steps {
            let commit = self.0.entry((*commit).into()).or_default();
            commit.at = at.max(commit.at);
        }
        for pair in steps.windows(2).filter(|pair| pair[0] != pair[1]) {
            let commit = self.0.entry(pair[1].into()).or_default();
            commit.after.insert(pair[0].into());
        }
    }

    /// One is known to come before the other. False says nothing about the reverse.
    pub(crate) fn before(&self, one: &str, other: &str) -> bool {
        let (mut seen, mut todo) = (Set::new(), vec![other]);
        while let Some(commit) = todo.pop() {
            for before in self.0.get(commit).into_iter().flat_map(|c| &c.after) {
                if before == one {
                    return true;
                }
                if seen.insert(before.as_str()) {
                    todo.push(before);
                }
            }
        }
        false
    }

    /// Drop what is not in use, and keep what it says of the others. An end of the line after
    /// one in use stays whatever its time: the next landing begins there, and no other commit
    /// would have what is known to come before it.
    pub(crate) fn prune(&mut self, used: &Set<String>) {
        let inner: Set<_> = self.0.values().flat_map(|c| &c.after).collect();
        let is_end =
            |id: &String| !inner.contains(id) && used.iter().any(|before| self.before(before, id));
        let mut rest: Vec<_> = self
            .0
            .iter()
            .filter(|(id, _)| !used.contains(*id) && !is_end(id))
            .collect();
        rest.sort_unstable_by_key(|(id, c)| std::cmp::Reverse((c.at, *id)));
        let old: Vec<_> = rest
            .into_iter()
            .skip(LATEST)
            .map(|(id, _)| id.clone())
            .collect();
        for id in old {
            let Some(gone) = self.0.remove(&id) else {
                continue;
            };
            for commit in self.0.values_mut() {
                if commit.after.remove(&id) {
                    commit.after.extend(gone.after.iter().cloned());
                }
            }
        }
        // One step is enough where a longer way says the same.
        let ids: Vec<_> = self.0.keys().cloned().collect();
        for id in ids {
            let after = self.0[&id].after.clone();
            for before in after.iter().filter(|_| after.len() > 1) {
                if after.iter().any(|b| b != before && self.before(before, b))
                    && let Some(commit) = self.0.get_mut(&id)
                {
                    commit.after.remove(before);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> String {
        format!("{n:040x}")
    }
    fn landing(from: usize, to: usize) -> Value {
        json!({"previous_main":id(from),"merge_commit":id(to),"resulting_main":id(to)})
    }

    #[test]
    fn landings_in_any_order_and_twice_give_one_line() {
        let mut line = Line::default();
        for to in [3, 1, 2, 1, 3] {
            line.link(&landing(to - 1, to), 0);
        }
        assert!(line.before(&id(0), &id(3)) && line.before(&id(1), &id(3)));
        assert!(!line.before(&id(3), &id(1)) && !line.before(&id(1), &id(1)));
    }

    #[test]
    fn a_merge_that_names_no_main_before_it_leaves_a_gap() {
        let mut line = Line::default();
        line.link(&landing(0, 1), 0);
        // By the owner's hand, told of after the next landing.
        line.link(&landing(2, 3), 0);
        let mut own = landing(1, 2);
        own["resulting_main"] = json!(id(3));
        own.as_object_mut().unwrap().remove("previous_main");
        line.link(&own, 0);
        assert!(line.before(&id(2), &id(3)));
        assert!(!line.before(&id(1), &id(3)) && !line.before(&id(3), &id(1)));
    }

    #[test]
    fn members_of_a_train_are_one_step() {
        let mut line = Line::default();
        for (from, merge) in [(0, 1), (1, 2)] {
            let mut member = landing(from, merge);
            member["resulting_main"] = json!(id(2));
            line.link(&member, 0);
            assert!(line.before(&id(from), &id(2)));
        }
        line.link(&landing(2, 3), 0);
        assert!(line.before(&id(0), &id(3)) && line.before(&id(1), &id(2)));
    }

    #[test]
    fn what_is_dropped_leaves_the_order_of_the_rest() {
        let mut line = Line::default();
        let used = Set::from([id(5), id(40)]);
        for to in 1..=500 {
            line.link(&landing(to - 1, to), i64::try_from(to).unwrap());
            if to % 7 == 0 {
                line.prune(&used);
            }
        }
        line.prune(&used);
        // An old one that is given again takes no place of a later one.
        line.link(&landing(99, 100), 100);
        line.prune(&used);
        // The end of the line stays beside them.
        assert_eq!(line.0.len(), LATEST + used.len() + 1);
        assert!(line.0.values().all(|c| c.after.len() <= 1));
        line.link(&landing(500, 501), 501);
        assert!(line.before(&id(5), &id(40)) && line.before(&id(40), &id(501)));
        assert!(!line.before(&id(40), &id(5)));
    }

    #[test]
    fn a_clock_that_was_put_back_does_not_cut_off_the_end() {
        let mut line = Line::default();
        let used = Set::from([id(1)]);
        for to in 1..=30 {
            line.link(&landing(to - 1, to), 1000);
        }
        for to in 31..=60 {
            line.link(&landing(to - 1, to), 10);
            line.prune(&used);
        }
        assert!(line.before(&id(1), &id(60)));
        assert!(line.0.len() <= LATEST + used.len() + 1);
    }
}
