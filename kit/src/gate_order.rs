//! Repository priority for eligible work on one host.

use std::collections::BTreeMap;

/// Counts running gates by repository for one scheduling decision.
pub struct GateOrder<'a> {
    running: BTreeMap<&'a str, usize>,
}

impl<'a> GateOrder<'a> {
    /// Pass the repository of each running gate, once per gate.
    pub fn new(running_gates: impl IntoIterator<Item = &'a str>) -> Self {
        let mut running = BTreeMap::new();
        for repo in running_gates {
            *running.entry(repo).or_default() += 1;
        }
        Self { running }
    }

    /// Lower keys come first. Pass the repository for a gate and `None` for
    /// ordinary work. Keep candidates in arrival order and use a stable sort
    /// or take the first minimum to preserve ties.
    pub fn priority(&self, gate_repo: Option<&str>) -> (bool, usize) {
        match gate_repo {
            Some(repo) => (false, self.running.get(repo).copied().unwrap_or(0)),
            None => (true, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GateOrder;

    #[test]
    fn gates_run_first_in_ascending_repository_load() {
        let order = GateOrder::new(["busy", "light", "busy"]);
        let mut waiting = [None, Some("busy"), Some("light"), Some("idle")];
        waiting.sort_by_key(|&repo| order.priority(repo));
        assert_eq!(waiting, [Some("idle"), Some("light"), Some("busy"), None]);
    }

    #[test]
    fn ties_keep_arrival_order() {
        let order = GateOrder::new(["a", "b"]);
        let mut waiting = [
            ("ordinary first", None),
            ("b first", Some("b")),
            ("a first", Some("a")),
            ("b second", Some("b")),
            ("ordinary second", None),
        ];
        let first = waiting.iter().min_by_key(|(_, repo)| order.priority(*repo));
        assert_eq!(first, Some(&("b first", Some("b"))));
        waiting.sort_by_key(|(_, repo)| order.priority(*repo));
        assert_eq!(
            waiting.map(|(id, _)| id),
            [
                "b first",
                "a first",
                "b second",
                "ordinary first",
                "ordinary second"
            ],
        );
    }
}
