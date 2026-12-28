//! What a run waits for before it starts, as its own record states it. The
//! runs of one tester stand in one line, and each one writes only its own
//! place there. A run that waits for the result of another is not in the
//! line: it needs no place.
use super::*;

/// How the reason starts where the run waits for another one, whose id follows.
pub(super) const WAITS_FOR_RUN: &str = "waits for test run ";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum At {
    /// Every place of this host is taken.
    Place,
    Runs,
}

struct Entry {
    id: String,
    gate: bool,
    at: At,
}

/// Those that wait for a place are in the order in which they get one.
#[derive(Default)]
pub(super) struct Line {
    entries: Vec<Entry>,
    slots: u32,
    pub(super) draining: bool,
    pub(super) returned: BTreeSet<String>,
    pub(super) starts: u64,
}

impl Line {
    pub(super) fn new(slots: u32) -> Self {
        Self {
            entries: Vec::new(),
            slots,
            ..Self::default()
        }
    }

    pub(super) fn limit(&self) -> u64 {
        self.slots.into()
    }

    pub(super) fn resize(&mut self, slots: u32) -> bool {
        std::mem::replace(&mut self.slots, slots) != slots
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        let used = self.entries.iter().filter(|e| e.at == At::Runs).count();
        (used, self.entries.len() - used)
    }

    pub(super) fn running(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.at == At::Runs)
            .map(|e| e.id.as_str())
            .collect()
    }

    fn take(&mut self, id: &str) -> bool {
        if self.draining || self.counts().0 >= self.slots as usize {
            return false;
        }
        let Some(next) = self.entries.iter_mut().find(|e| e.at == At::Place) else {
            return false;
        };
        if next.id != id {
            return false;
        }
        next.at = At::Runs;
        true
    }

    fn insert(&mut self, entry: Entry) {
        // Keep arrival order within each class. A promoted leader joins the other gates.
        let at = self.entries.partition_point(|e| e.gate || !entry.gate);
        self.entries.insert(at, entry);
    }

    fn promote(&mut self, id: &str) -> bool {
        let Some(i) = self.entries.iter().position(|e| e.id == id && !e.gate) else {
            return false;
        };
        let mut leader = self.entries.remove(i);
        leader.gate = true;
        self.insert(leader);
        true
    }

    fn leave(&mut self, id: &str) {
        self.entries.retain(|e| e.id != id);
    }

    /// The position of a run that waits, from 1, and what it waits for.
    pub(super) fn of(&self, id: &str, host: &str, places: usize) -> Option<(usize, String)> {
        let own = self.entries.iter().find(|e| e.id == id)?;
        let ahead = |at| {
            let same = self.entries.iter().filter(move |e| e.at == at);
            same.take_while(|e| e.id != id).count()
        };
        match own.at {
            At::Runs => None,
            At::Place => {
                let runs = if places == 1 { "run" } else { "runs" };
                let why =
                    format!("waits for a free place: {host} has {places} test {runs} at a time");
                Some((ahead(At::Place) + 1, why))
            }
        }
    }
}

/// A run in the line, until it is dropped.
pub(super) struct Turn {
    // Holding a place does not mean the run has left the durable queue.
    pub(super) queued: bool,
    pool: Option<Arc<crate::driver::admission::Host>>,
    line: Arc<tokio::sync::watch::Sender<Line>>,
    id: String,
}

impl Turn {
    // The entry holds its place until Drop, even if the live limit falls below usage.
    pub(super) async fn acquire(&self, cancel: &Cancel) -> Result<()> {
        let mut changes = self.line.subscribe();
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            changes.mark_unchanged();
            if self.line.send_if_modified(|line| line.take(&self.id)) {
                return Ok(());
            }
            tokio::select! {
                _ = cancelled(cancel) => bail!("ended"),
                changed = changes.changed() => changed?,
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.line.send_modify(|line| {
            if line.draining && self.queued {
                line.returned.insert(self.id.clone());
            }
            line.leave(&self.id);
        });
        if let Some(pool) = &self.pool {
            pool.forget_gate(&self.id);
        }
    }
}

/// The outcome of `work`. `aside` runs beside it, and is dropped at its end.
pub(super) async fn beside<T>(work: impl Future<Output = T>, aside: impl Future<Output = ()>) -> T {
    tokio::pin!(work);
    tokio::select! {
        biased;
        done = &mut work => return done,
        _ = aside => {}
    }
    work.await
}

/// A run that starts or ends waits for nothing.
pub(super) fn clear(r: &mut Value) {
    if let Some(r) = r.as_object_mut() {
        r.remove("waiting_jobs");
        r.remove("held_jobs");
        r.remove("admission");
        r.remove("fetching");
        r.remove("queue_position");
        r.remove("reason");
    }
}

/// Write what a queued run waits for, once.
pub(super) async fn state(
    h: &dyn Hub,
    id: &str,
    claim: (&str, usize),
    at: Option<usize>,
    why: &str,
) -> Result<()> {
    amend(h, id, |r| {
        ensure!(rescue::claim(r) == claim, "claim changed");
        ensure!(r["status"] == "queued", "ended");
        clear(r);
        if let Some(at) = at {
            r["queue_position"] = at.into();
        }
        r["reason"] = why.into();
        Ok(true)
    })
    .await
    .map(drop)
}

impl Worker {
    pub(super) fn promote(&self, id: &str) {
        self.line.send_if_modified(|line| {
            if !line.promote(id) {
                return false;
            }
            if let Some(pool) = self.lane.pool() {
                pool.promote(id);
            }
            true
        });
    }

    #[cfg(test)]
    pub(super) fn enter(&self, id: &str) -> Turn {
        self.enter_run(id, false)
    }

    pub(super) fn enter_run(&self, id: &str, gate: bool) -> Turn {
        let id = id.to_owned();
        let entry = Entry {
            id: id.clone(),
            gate,
            at: At::Place,
        };
        self.line.send_modify(|line| line.insert(entry));
        Turn {
            queued: true,
            pool: self.lane.pool().cloned(),
            line: self.line.clone(),
            id,
        }
    }

    /// `acquire`, and until then the record states what the run waits for. A
    /// hub that does not take that holds up no run.
    pub(super) async fn wait_for_place(
        &self,
        h: &dyn Hub,
        turn: &Turn,
        cancel: &Cancel,
    ) -> Result<()> {
        beside(turn.acquire(cancel), self.keep_stated(h, &turn.id)).await
    }

    async fn keep_stated(&self, h: &dyn Hub, id: &str) {
        let mut line = self.line.subscribe();
        let mut stated = None;
        let now = |line: &tokio::sync::watch::Receiver<Line>| {
            let current = line.borrow();
            current.of(id, &self.lane.cfg.host, current.slots as usize)
        };
        loop {
            line.mark_unchanged();
            if now(&line) != stated {
                // A later attempt states what holds by then.
                let write = || async {
                    let said = now(&line);
                    if let Some((at, why)) = &said {
                        state(h, id, self.claim(), Some(*at), why).await?;
                    }
                    Ok(said)
                };
                match retry_unreachable(h, id, write).await {
                    Ok(said) => stated = said,
                    Err(e) => tracing::warn!(%id, %e, "could not state what the run waits for"),
                }
            }
            if line.changed().await.is_err() {
                return;
            }
        }
    }
}

#[test]
fn queue_times_with_and_without_the_task_lock() {
    // One task on one host, in arrival order. The old task permit had to
    // be acquired before joining the host line and lasted until completion.
    fn waits(slots: u32, trace: &[(u64, u64)], task_lock: bool) -> Vec<u64> {
        let mut line = Line::new(slots);
        let mut ends = HashMap::<String, u64>::new();
        let mut next_start = 0;
        let mut waits = Vec::new();
        for (n, &(arrival, duration)) in trace.iter().enumerate() {
            let id = n.to_string();
            let mut start = arrival.max(next_start);
            line.insert(Entry {
                id: id.clone(),
                gate: false,
                at: At::Place,
            });
            loop {
                ends.retain(|_, end| *end > start);
                let active = |e: &Entry| e.id == id || ends.contains_key(&e.id);
                line.entries.retain(active);
                if line.take(&id) {
                    break;
                }
                start = *ends.values().min().unwrap();
            }
            waits.push(start - arrival);
            let end = start + duration;
            ends.insert(id, end);
            // FIFO permits simultaneous starts, but once a completion has
            // freed places the next arrival cannot use them in the past.
            next_start = if task_lock { end } else { start };
        }
        waits
    }

    // Staggered arrivals, a short run freeing the second place, then a gap.
    let trace = [(0, 10), (2, 3), (3, 1), (20, 4)];
    assert_eq!(waits(2, &trace, true), [0, 8, 10, 0]);
    assert_eq!(waits(2, &trace, false), [0, 0, 2, 0]);
    assert_eq!(waits(1, &trace, true), waits(1, &trace, false));

    // Synthetic replay: thirteen distinct units arrive together and each
    // occupies a place for one tick. Compare at identical host capacity.
    let trace = [(0, 1); 13];
    for (slots, total) in [(1, 78), (2, 36), (13, 0)] {
        let before = waits(slots, &trace, true);
        let after = waits(slots, &trace, false);
        for (n, (&old, &new)) in before.iter().zip(&after).enumerate() {
            assert_eq!(old, n as u64);
            assert_eq!(new, n as u64 / u64::from(slots));
        }
        assert_eq!(before.iter().sum::<u64>(), 78);
        assert_eq!(after.iter().sum::<u64>(), total);
    }
}

#[test]
fn each_run_that_waits_has_its_own_position_and_reason() {
    let mut line = Line::new(1);
    for id in ["a", "b", "c"] {
        line.insert(Entry {
            id: id.into(),
            gate: false,
            at: At::Place,
        });
    }
    assert!(line.take("a"));
    let of = |line: &Line, id: &str| line.of(id, "test-a", 1);
    let place = "waits for a free place: test-a has 1 test run at a time";
    assert_eq!(of(&line, "a"), None);
    assert_eq!(of(&line, "b"), Some((1, place.into())));
    assert_eq!(of(&line, "c"), Some((2, place.into())));
    line.leave("a");
    assert!(!line.take("c"));
    assert!(line.take("b"));
    assert_eq!(of(&line, "c"), Some((1, place.into())));
    let two = line.of("c", "test-a", 2).unwrap().1;
    assert!(two.ends_with("test-a has 2 test runs at a time"), "{two}");
}

#[test]
fn a_promoted_gate_cannot_take_a_place_released_during_drain() {
    let mut line = Line::new(1);
    for id in ["active", "waiting"] {
        line.insert(Entry {
            id: id.into(),
            gate: false,
            at: At::Place,
        });
        if id == "active" {
            assert!(line.take(id));
        }
    }
    line.draining = true;
    assert!(line.promote("waiting"));
    line.leave("active");
    assert!(!line.take("waiting"));
    assert_eq!(line.counts(), (0, 1));
}

#[test]
fn gates_and_promoted_leaders_take_free_places_in_order() {
    let mut line = Line::new(1);
    for id in ["used", "ordinary", "gate", "leader", "other", "second"] {
        line.insert(Entry {
            id: id.into(),
            gate: matches!(id, "gate" | "second"),
            at: At::Place,
        });
        if id == "used" {
            assert!(line.take(id));
        }
    }
    assert!(line.promote("leader"));
    assert!(!line.promote("leader"));
    assert!(!line.take("gate"));
    assert_eq!(line.of("used", "test-a", 1), None);
    let order = ["gate", "second", "leader", "ordinary", "other"];
    for (i, id) in order.iter().enumerate() {
        assert_eq!(line.of(id, "test-a", 1).unwrap().0, i + 1);
    }
    line.leave("used");
    for id in order {
        assert!(line.take(id));
        line.leave(id);
    }
}

#[test]
fn promoting_a_running_leader_keeps_its_place() {
    let mut line = Line::new(2);
    for id in ["leader", "ordinary", "gate"] {
        line.insert(Entry {
            id: id.into(),
            gate: id == "gate",
            at: At::Place,
        });
        if id == "leader" {
            assert!(line.take(id));
        }
    }
    assert!(line.promote("leader"));
    assert_eq!(line.counts(), (1, 2));
    assert!(!line.take("ordinary"));
    assert!(line.take("gate"));
    assert!(!line.take("ordinary"));
    line.leave("leader");
    assert!(line.take("ordinary"));
}
