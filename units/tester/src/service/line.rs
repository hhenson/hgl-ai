//! What a run waits for before it starts, as its own record states it. The
//! runs of one tester stand in one line, and each one writes only its own
//! place there. A run that waits for the result of another is not in the
//! line: it needs no place.
use super::*;

/// How the reason starts where the run waits for another one, whose id follows.
pub(super) const WAITS_FOR_RUN: &str = "waits for test run ";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum At {
    /// Another run of the same task goes first.
    Task,
    /// Every place of this host is taken.
    Place,
    Runs,
}

struct Entry {
    id: String,
    task: Option<String>,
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
        // Stable arrival order within each class, including a task becoming eligible.
        let at = self.entries.partition_point(|e| e.gate || !entry.gate);
        self.entries.insert(at, entry);
    }

    // A task and a slot are claimed under one watch write. An ordinary
    // waiter cannot hold the task ahead of a gate while slots are full.
    fn join(&mut self, mut entry: Entry) {
        if entry.task.is_some()
            && let Some(owner) = self
                .entries
                .iter()
                .position(|e| e.task == entry.task && e.at != At::Task)
        {
            if entry.gate && !self.entries[owner].gate && self.entries[owner].at == At::Place {
                // Leaving a task moves its next owner to the tail of the place
                // line. On demotion it still comes before all its task followers.
                let mut old = self.entries.remove(owner);
                old.at = At::Task;
                let first = self
                    .entries
                    .iter()
                    .position(|e| e.task == old.task)
                    .unwrap_or(self.entries.len());
                self.entries.insert(first, old);
            } else {
                entry.at = At::Task;
            }
        }
        self.insert(entry);
    }

    fn promote(&mut self, id: &str) -> bool {
        let Some(i) = self.entries.iter().position(|e| e.id == id && !e.gate) else {
            return false;
        };
        let mut leader = self.entries.remove(i);
        leader.gate = true;
        if leader.at == At::Runs {
            self.insert(leader);
        } else {
            leader.at = At::Place;
            self.join(leader);
        }
        true
    }

    fn leave(&mut self, id: &str) {
        let Some(i) = self.entries.iter().position(|e| e.id == id) else {
            return;
        };
        let old = self.entries.remove(i);
        if old.at != At::Task
            && old.task.is_some()
            && let Some(next) = self.entries.iter().position(|e| e.task == old.task)
        {
            let e = self.entries.remove(next);
            self.insert(Entry { at: At::Place, ..e });
        }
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
            // It joins the others only once its task is free.
            At::Task => {
                let mut others = self.entries.iter().filter(|e| e.task == own.task);
                let why = match others.find(|e| e.at != At::Task) {
                    Some(first) => format!("{WAITS_FOR_RUN}{} of the same task", first.id),
                    None => "waits for another test run of the same task".into(),
                };
                Some((ahead(At::Place) + ahead(At::Task) + 1, why))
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
        r.remove("queue_position");
        r.remove("reason");
    }
}

/// Write what a queued run waits for, once.
pub(super) async fn state(h: &dyn Hub, id: &str, at: Option<usize>, why: &str) -> Result<()> {
    amend(h, id, |r| {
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
    pub(super) fn enter(&self, id: &str, task: Option<String>) -> Turn {
        self.enter_run(id, task, false)
    }

    pub(super) fn enter_run(&self, id: &str, task: Option<String>, gate: bool) -> Turn {
        let at = At::Place;
        let id = id.to_owned();
        let entry = Entry {
            id: id.clone(),
            task,
            gate,
            at,
        };
        self.line.send_modify(|line| line.join(entry));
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
                        state(h, id, Some(*at), why).await?;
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
fn each_run_that_waits_has_its_own_position_and_reason() {
    let mut line = Line::default();
    let mut add = |id: &str, task: &str, at| {
        line.entries.push(Entry {
            id: id.into(),
            task: Some(task.into()),
            gate: false,
            at,
        })
    };
    add("a", "one", At::Runs);
    add("b", "one", At::Task);
    add("c", "two", At::Place);
    add("d", "three", At::Place);
    let of = |line: &Line, id: &str| line.of(id, "test-a", 1);
    let place = "waits for a free place: test-a has 1 test run at a time";
    assert_eq!(of(&line, "a"), None);
    let task = "waits for test run a of the same task";
    assert_eq!(of(&line, "b"), Some((3, task.into())));
    assert_eq!(of(&line, "c"), Some((1, place.into())));
    assert_eq!(of(&line, "d"), Some((2, place.into())));
    // Free of its task, a run goes behind those that waited for a place.
    line.leave("a");
    line.slots = 1;
    assert!(line.take("c"));
    assert_eq!(of(&line, "c"), None);
    assert_eq!(of(&line, "d"), Some((1, place.into())));
    assert_eq!(of(&line, "b"), Some((2, place.into())));
    let two = line.of("d", "test-a", 2).unwrap().1;
    assert!(two.ends_with("test-a has 2 test runs at a time"), "{two}");
}

#[test]
fn demoting_a_place_owner_keeps_the_task_fifo() {
    let mut line = Line::new(1);
    for id in ["a", "b", "c", "gate"] {
        if id == "gate" {
            line.leave("a");
        }
        line.join(Entry {
            id: id.into(),
            task: Some("same".into()),
            gate: id == "gate",
            at: At::Place,
        });
        if id == "a" {
            assert!(line.take("a"));
        }
    }
    for id in ["gate", "b", "c"] {
        assert!(line.take(id));
        line.leave(id);
    }
}

#[test]
fn a_promoted_gate_cannot_take_a_place_released_during_drain() {
    let mut line = Line::new(1);
    for id in ["active", "waiting"] {
        line.join(Entry {
            id: id.into(),
            task: Some("same".into()),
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
fn a_gate_takes_the_next_place_even_after_a_task_wait() {
    let mut line = Line::new(1);
    for (id, task, gate) in [
        ("used", "busy", false),
        ("ordinary", "same", false),
        ("gate", "busy", true),
        ("first", "same", true),
        ("other", "other", false),
    ] {
        line.join(Entry {
            id: id.into(),
            task: Some(task.into()),
            gate,
            at: At::Place,
        });
        if id == "used" {
            assert!(line.take(id));
        }
    }
    assert!(
        line.of("ordinary", "test-a", 1)
            .unwrap()
            .1
            .contains("first")
    );
    assert_eq!(line.of("other", "test-a", 1).unwrap().0, 2);
    assert!(!line.take("first"));
    line.leave("used");
    for id in ["first", "gate"] {
        assert!(!line.take("ordinary"));
        assert!(line.take(id));
        line.leave(id);
    }
    assert!(line.take("other"));
    line.leave("other");
    assert!(line.take("ordinary"));
}
