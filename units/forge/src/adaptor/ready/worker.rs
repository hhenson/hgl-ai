//! Whether a Ready comes from its task's worker. The bridge writes
//! `doc.bridge.seat.<worker>` at the coordinator's bind only, before the first
//! turn of the worker there.
use super::{Attempt, Cause, EVENTS, Hub, Intent, Result, Seat, Stop, Work};
use super::{hub_away, read_doc, refuse};
use crate::adaptor::{
    read::{backoff, transient_lookup},
    record, tiers,
};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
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
    /// The id of the coordinator's decision, which it publishes after the bind and
    /// before it gives the worker anything to do.
    step: Option<String>,
}

/// The task's life now, as one worker's record has it.
pub(super) struct Life {
    /// Its place in EVT, 0 for the first.
    pub place: u64,
    /// Whether a bind that names no life began one after that.
    pub unnamed: bool,
    /// What opened it for this worker. None: the first life, where the claim asks for none.
    pub opening: Option<Begun>,
}

/// The binding that opened a life for a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Begun {
    /// Its number, which counts in this worker's record only.
    pub binding: u64,
    /// The place in EVT of its decision. The worker's Readies of this life come later.
    pub place: u64,
}

/// What a claim is to the life of a Ready's worker.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Standing {
    /// Of that life.
    Same,
    /// The worker's life is a later one.
    Later,
    /// The worker's life has ended, and its bridge has not cleared it yet.
    Ended,
}

struct Opened {
    place: u64,
    unnamed: bool,
    /// The number of the worker's first binding of this life.
    first: u64,
}

impl Record {
    fn is_of(&self, worker: &Seat, work: &Work) -> bool {
        self.seat == *worker && self.repo == work.repo && self.issue == work.issue
    }

    fn is_void(&self, binding: &Binding) -> bool {
        binding.void || self.voided.contains(&binding.number)
    }

    /// The bindings of the lives before stay in the record.
    fn opened(&self) -> Opened {
        let place = self.bindings.iter().filter_map(|b| b.life).max();
        let named = self.bindings.iter().filter(|b| b.life == place);
        let named = place.and_then(|_| named.map(|b| b.number).min());
        let again = || self.bindings.iter().filter(|b| b.again);
        let unnamed = again().filter(|b| b.life.is_none());
        let unnamed = unnamed.map(|b| b.number).max() > named;
        let first = named.max(again().map(|b| b.number).max());
        let first = first.or_else(|| self.bindings.iter().map(|b| b.number).min());
        Opened {
            place: place.unwrap_or(0),
            unnamed,
            first: first.unwrap_or(0),
        }
    }

    /// The binding whose decision opened that life for the worker. That of a void one
    /// can have stayed away.
    fn opening(&self, opened: &Opened) -> Option<&Binding> {
        let bindings = self.bindings.iter().filter(|b| b.number >= opened.first);
        let bindings = bindings.filter(|b| !self.is_void(b));
        bindings.min_by_key(|b| b.number)
    }
}

fn seat(role: &str, work: &Work) -> Seat {
    Seat::Worker {
        role: role.to_owned(),
        repo: work.repo.clone(),
        issue: work.issue,
    }
}

async fn read(
    hub: &dyn Hub,
    worker: &Seat,
    work: &Work,
    attempt: Attempt,
) -> Result<Option<Record>> {
    let key = worker
        .key()
        .map_err(|_| refuse(Cause::Unbound, "the Ready names no valid task"))?;
    let Some(doc) = read_doc(hub, &format!("{SEATS}{key}"), attempt).await? else {
        return Ok(None);
    };
    let record = serde_json::from_value::<Record>(doc.value).ok();
    let record = record.filter(|record| record.is_of(worker, work));
    // Nothing is known, so nothing is refused.
    let unreadable = || {
        Stop::Stuck(format!(
            "the bridge's record of {} is not readable",
            worker.written()
        ))
    };
    record.map(Some).ok_or_else(unreadable)
}

/// The place in EVT of the decision for this binding of `name`. The place of the opening
/// does not stand in for it, also once EVT has dropped both: a queued Ready is kept for
/// longer, and can be from between the two.
async fn decided(hub: &dyn Hub, binding: &Binding, name: &str, attempt: Attempt) -> Result<u64> {
    let mut decision = None;
    if let Some(step) = binding.step.as_deref() {
        decision = loop {
            match hub.fetch(step).await {
                Ok(decision) => break decision,
                Err(e) if attempt == Attempt::Unskip && transient_lookup(&e) => backoff(hub).await,
                Err(_) => return Err(hub_away()),
            }
        };
    }
    let decision = decision.filter(|m| m.env.kind == tiers::SUBJECT && m.place.stream == EVENTS);
    if let Some(decision) = decision {
        return Ok(decision.place.seq);
    }
    // Without it an old Ready is like a new one, so none is taken.
    Err(Stop::Stuck(format!(
        "{name} was bound as binding {}, and the hub does not have the coordinator's decision for it: nothing says whether the Ready is from after it",
        binding.number
    )))
}

/// The task's life now, if the worker of it sent the Ready. An earlier binding of
/// that life counts too: a Ready can wait while its task moves to another host.
/// Whether it is current is for the check of the live head. `place`: the Ready's in EVT.
pub(super) async fn check(
    hub: &dyn Hub,
    work: &Work,
    place: Option<u64>,
    claim: Option<&Intent>,
    attempt: Attempt,
) -> Result<Life> {
    let worker = seat(&work.worker, work);
    let name = worker.written();
    let Some(record) = read(hub, &worker, work, attempt).await? else {
        return Err(refuse(
            Cause::Unbound,
            format!("{name} has no binding: the coordinator must start the task"),
        ));
    };
    if record.cleared {
        return Err(refuse(
            Cause::Unbound,
            format!("{name} was cleared with its task: the coordinator must start the task again"),
        ));
    }
    let opened = record.opened();
    // Also from a host that has the task again.
    let after = |from: u64| {
        if from == 0 || place.is_some_and(|place| place >= from) {
            return Ok(());
        }
        Err(refuse(
            Cause::Unbound,
            format!(
                "the Ready is from before {} was opened again: send a new Ready",
                work.task()
            ),
        ))
    };
    after(opened.place)?;
    let void = |b: &Binding| record.is_void(b);
    let host = work.host.as_str();
    let current = || {
        let first = opened.first;
        record.bindings.iter().filter(move |b| b.number >= first)
    };
    if current().any(|b| b.host == host && !void(b)) {
        // A turn of the life before can send one after the opening too, until its worker
        // is cleared. A claim of a life with no place is compared by the decisions.
        let compared = claim.is_some_and(|c| c.life == opened.place && !c.begun.is_empty());
        let asked = opened.place > 0 || opened.unnamed || compared;
        let known = claim.and_then(|claim| claim.since.get(&work.worker));
        let known = known.filter(|known| known.binding == opened.first);
        let opening = match (known, record.opening(&opened)) {
            _ if !asked => None,
            (Some(known), _) => Some(*known),
            (None, Some(binding)) => Some(Begun {
                binding: opened.first,
                place: decided(hub, binding, &name, attempt).await?,
            }),
            (None, None) => None,
        };
        after(opening.map_or(0, |opening| opening.place))?;
        return Ok(Life {
            place: opened.place,
            unnamed: opened.unnamed,
            opening,
        });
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

/// Each worker has its own record. Where the lives have no place, those of two workers
/// are told apart by the decisions that opened them, by where the issue was last opened,
/// and by whether a worker of the claim's life still has it. Where these do not say, the
/// Ready waits.
pub(super) async fn standing(
    hub: &dyn Hub,
    work: &Work,
    claim: &Intent,
    life: &Life,
    attempt: Attempt,
) -> Result<Standing> {
    if claim.life != life.place {
        return Ok(if claim.life < life.place {
            Standing::Later
        } else {
            Standing::Ended
        });
    }
    let Some(start) = claim.begun.values().map(|begun| begun.place).min() else {
        return Ok(if life.unnamed {
            Standing::Later
        } else {
            Standing::Same
        });
    };
    let Some(opening) = life.opening else {
        return Ok(Standing::Same);
    };
    if let Some(own) = claim.begun.get(&work.worker) {
        return Ok(if own.binding < opening.binding {
            Standing::Later
        } else {
            Standing::Same
        });
    }
    // A worker that was bound since the issue was last opened or closed is of the life
    // now. Before that it can be too: a read that is asked for states the issue anew.
    let stated = loop {
        match record::issue_stated(hub, &work.repo, work.issue).await {
            Ok(stated) => break stated,
            Err(StatusCode::SERVICE_UNAVAILABLE) if attempt == Attempt::Unskip => {
                backoff(hub).await;
            }
            Err(_) => return Err(hub_away()),
        }
    };
    let since = |place: u64| stated.is_some_and(|stated| place > stated);
    if since(opening.place) && since(start) {
        return Ok(Standing::Same);
    }
    if opening.place > start {
        for (role, begun) in &claim.begun {
            let record = read(hub, &seat(role, work), work, attempt).await?;
            if record.is_some_and(|r| !r.cleared && r.opened().first == begun.binding) {
                return Ok(Standing::Same);
            }
        }
        if since(opening.place) {
            return Ok(Standing::Later);
        }
    }
    Err(Stop::Stuck(format!(
        "nothing says whether {} was bound in the life of {} that has its pull request: its bridge clears it if its own has ended",
        seat(&work.worker, work).written(),
        work.task()
    )))
}
