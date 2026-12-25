//! Whether a Ready comes from its task's worker. The bridge writes
//! `doc.bridge.seat.<worker>` at the coordinator's bind only, before the first
//! turn of the worker there.
use super::{Attempt, Cause, Hub, Result, Seat, Stop, Work, read_doc, refuse};
use serde::Deserialize;
use std::collections::BTreeSet;

const SEATS: &str = "doc.bridge.seat.";

/// What is read of a worker's `doc.bridge.seat.v3`. What the contract requires has
/// no default: a record without it is not readable.
#[derive(Deserialize)]
struct Record {
    seat: Seat,
    repo: String,
    issue: u64,
    bindings: Vec<Binding>,
    #[serde(default)]
    voided: Vec<u64>,
    #[serde(default)]
    cleared: bool,
}

#[derive(Deserialize)]
struct Binding {
    number: u64,
    host: String,
    #[serde(default)]
    void: bool,
    /// The task's life: the place in EVT where its issue was opened again. None: the
    /// first, or a bind from before the coordinator sent it.
    life: Option<u64>,
    /// It took a cleared worker into a new life.
    #[serde(default)]
    again: bool,
}

/// The task's life now, as one worker's record has it.
pub(super) struct Life {
    /// Its place in EVT, 0 for the first. A Ready from before it is of an ended life.
    pub place: u64,
    /// The number of the binding that began it, where that names no place, else 0. It
    /// counts in this worker's record only.
    pub begun: u64,
}

impl Record {
    fn is_of(&self, worker: &Seat, work: &Work) -> bool {
        self.seat == *worker && self.repo == work.repo && self.issue == work.issue
    }

    /// The task's life now, and the number of its first binding. The bindings of the
    /// lives before stay in the record.
    fn life(&self) -> (Life, u64) {
        let place = self.bindings.iter().filter_map(|b| b.life).max();
        let named = self.bindings.iter().filter(|b| b.life == place);
        let named = place.and_then(|_| named.map(|b| b.number).min());
        let again = || self.bindings.iter().filter(|b| b.again);
        let begun = again().filter(|b| b.life.is_none());
        let begun = begun.map(|b| b.number).max();
        let begun = begun.filter(|&number| Some(number) > named);
        let first = named.max(again().map(|b| b.number).max());
        let life = Life {
            place: place.unwrap_or(0),
            begun: begun.unwrap_or(0),
        };
        (life, first.unwrap_or(0))
    }
}

/// The task's life now, if the worker of it sent the Ready. An earlier binding of
/// that life counts too: a Ready can wait while its task moves to another host.
/// Whether it is current is for the check of the live head. `place`: the Ready's in EVT.
pub(super) async fn check(
    hub: &dyn Hub,
    work: &Work,
    place: Option<u64>,
    attempt: Attempt,
) -> Result<Life> {
    let worker = Seat::Worker {
        role: work.worker.clone(),
        repo: work.repo.clone(),
        issue: work.issue,
    };
    let name = worker.written();
    let key = worker
        .key()
        .map_err(|_| refuse(Cause::Unbound, "the Ready names no valid task"))?;
    let saved = read_doc(hub, &format!("{SEATS}{key}"), attempt).await?;
    let Some(doc) = saved else {
        return Err(refuse(
            Cause::Unbound,
            format!("{name} has no binding: the coordinator must start the task"),
        ));
    };
    let record = serde_json::from_value::<Record>(doc.value).ok();
    let Some(record) = record.filter(|record| record.is_of(&worker, work)) else {
        // Nothing is known, so nothing is refused.
        return Err(Stop::Stuck(format!(
            "the bridge's record of {name} is not readable"
        )));
    };
    if record.cleared {
        return Err(refuse(
            Cause::Unbound,
            format!("{name} was cleared with its task: the coordinator must start the task again"),
        ));
    }
    let (life, first) = record.life();
    // Also from a host that has the task again.
    if place.is_some_and(|place| place < life.place) {
        return Err(refuse(
            Cause::Unbound,
            format!(
                "the Ready is from before {} was opened again: send a new Ready",
                work.task()
            ),
        ));
    }
    let void = |b: &Binding| b.void || record.voided.contains(&b.number);
    let host = work.host.as_str();
    let current = || record.bindings.iter().filter(move |b| b.number >= first);
    if current().any(|b| b.host == host && !void(b)) {
        return Ok(life);
    }
    let hosts = current().filter(|b| !void(b));
    let hosts = hosts.map(|b| b.host.as_str()).collect::<BTreeSet<_>>();
    let hosts = match hosts.into_iter().collect::<Vec<_>>() {
        none if none.is_empty() => "no host".to_owned(),
        some => some.join(", "),
    };
    let own = if current().any(|b| b.host == host) {
        "has only a void binding on"
    } else if record.bindings.iter().any(|b| b.host == host) {
        "has only a binding of an ended life of the task on"
    } else {
        "was never bound on"
    };
    Err(refuse(
        Cause::Unbound,
        format!("{name} {own} {host}, which sent the Ready: it is bound on {hosts}"),
    ))
}
