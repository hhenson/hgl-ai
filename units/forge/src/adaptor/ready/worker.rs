//! Whether a Ready comes from its task's worker. The bridge writes
//! `doc.bridge.seat.<worker>` at the coordinator's bind only, before the first
//! turn of the worker there.
use super::{Attempt, Cause, Hub, Result, Seat, Stop, Work, read_doc, refuse};
use serde::Deserialize;
use std::collections::BTreeSet;

const SEATS: &str = "doc.bridge.seat.";

/// What is read of `doc.bridge.seat.v2`.
#[derive(Deserialize)]
struct Record {
    seat: Seat,
    #[serde(default)]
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
}

/// An earlier binding counts too: a Ready can wait while its task moves to
/// another host. Whether it is current is for the check of the live head.
pub(super) async fn check(hub: &dyn Hub, work: &Work, attempt: Attempt) -> Result<()> {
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
    let Some(record) = record.filter(|record| record.seat == worker) else {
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
    let void = |b: &Binding| b.void || record.voided.contains(&b.number);
    let host = work.host.as_str();
    if record.bindings.iter().any(|b| b.host == host && !void(b)) {
        return Ok(());
    }
    let hosts = record.bindings.iter().filter(|b| !void(b));
    let hosts = hosts.map(|b| b.host.as_str()).collect::<BTreeSet<_>>();
    let hosts = match hosts.into_iter().collect::<Vec<_>>() {
        none if none.is_empty() => "no host".to_owned(),
        some => some.join(", "),
    };
    let own = if record.bindings.iter().any(|b| b.host == host) {
        "has only a void binding on"
    } else {
        "was never bound on"
    };
    Err(refuse(
        Cause::Unbound,
        format!("{name} {own} {host}, which sent the Ready: it is bound on {hosts}"),
    ))
}
