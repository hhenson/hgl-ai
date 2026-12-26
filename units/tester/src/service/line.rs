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
    at: At,
}

/// Those that wait for a place are in the order in which they get one.
#[derive(Default)]
pub(super) struct Line(Vec<Entry>);

impl Line {
    fn step(&mut self, id: &str, at: At) {
        if let Some(i) = self.0.iter().position(|e| e.id == id) {
            let e = self.0.remove(i);
            self.0.push(Entry { at, ..e });
        }
    }

    /// The position of a run that waits, from 1, and what it waits for.
    fn of(&self, id: &str, host: &str, places: usize) -> Option<(usize, String)> {
        let own = self.0.iter().find(|e| e.id == id)?;
        let ahead = |at| {
            let same = self.0.iter().filter(move |e| e.at == at);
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
                let mut others = self.0.iter().filter(|e| e.task == own.task);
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
    line: Arc<tokio::sync::watch::Sender<Line>>,
    id: String,
}

impl Turn {
    pub fn step(&self, at: At) {
        self.line.send_modify(|line| line.step(&self.id, at));
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.line
            .send_modify(|line| line.0.retain(|e| e.id != self.id));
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
    pub(super) fn enter(&self, id: &str, task: Option<String>) -> Turn {
        let at = if task.is_some() { At::Task } else { At::Place };
        let id = id.to_owned();
        let entry = Entry {
            id: id.clone(),
            task,
            at,
        };
        self.line.send_modify(|line| line.0.push(entry));
        Turn {
            line: self.line.clone(),
            id,
        }
    }

    /// `acquire`, and until then the record states what the run waits for. A
    /// hub that does not take that holds up no run.
    pub(super) async fn wait_for<'a>(
        &self,
        h: &dyn Hub,
        id: &str,
        permits: &'a tokio::sync::Semaphore,
        cancel: &Cancel,
    ) -> Result<tokio::sync::SemaphorePermit<'a>> {
        beside(acquire(permits, cancel), self.keep_stated(h, id)).await
    }

    async fn keep_stated(&self, h: &dyn Hub, id: &str) {
        let mut line = self.line.subscribe();
        let mut stated = None;
        let now = |line: &tokio::sync::watch::Receiver<Line>| {
            let places = self.lane.cfg.resources.concurrency.max(1) as usize;
            line.borrow().of(id, &self.lane.cfg.host, places)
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
        line.0.push(Entry {
            id: id.into(),
            task: Some(task.into()),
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
    line.0.retain(|e| e.id != "a");
    line.step("c", At::Runs);
    line.step("b", At::Place);
    assert_eq!(of(&line, "c"), None);
    assert_eq!(of(&line, "d"), Some((1, place.into())));
    assert_eq!(of(&line, "b"), Some((2, place.into())));
    let two = line.of("d", "test-a", 2).unwrap().1;
    assert!(two.ends_with("test-a has 2 test runs at a time"), "{two}");
}
