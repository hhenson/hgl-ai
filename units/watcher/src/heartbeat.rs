//! `scheduler_stale` without a tick: a stopped scheduler sends none, so the watcher keeps a
//! deadline of its own on `doc.scheduler.heartbeat`, armed again by each revision.
//!
//! It is a time-out on another part's heartbeat and no timed job, so it stays inside its
//! part and is no schedule (hgl-ai#999, Q3, option a). It needs no other unit's write.

use std::convert::Infallible;
use std::sync::Arc;

use chrono::TimeDelta;
use futures::StreamExt;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::Doc;
use hgl_ai_kit::{Hub, HubError, Time};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::checks::{SCHEDULER_MISSING, SCHEDULER_STALE, check_scheduler_stale};
use crate::ledger;
use crate::rules::{RULES_KEY, Rules};
use crate::schema;

pub const HEARTBEAT_KEY: &str = "doc.scheduler.heartbeat";

/// The wait before the watches are opened again after an error of the hub.
const REOPEN_AFTER: TimeDelta = TimeDelta::seconds(30);

/// The running deadline. It ends when this is dropped.
pub(crate) struct Deadline(JoinHandle<()>);

impl Drop for Deadline {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep the deadline on `hub`. `round` is held for each check, as for a tick's round.
pub(crate) fn keep(hub: Arc<dyn Hub>, round: Arc<Mutex<()>>) -> Deadline {
    Deadline(tokio::spawn(async move {
        let clock = hub.clock();
        loop {
            let Err(e) = follow(hub.as_ref(), &round).await;
            tracing::warn!("the scheduler's heartbeat is watched again after: {e}");
            clock.until(clock.now() + REOPEN_AFTER).await;
        }
    }))
}

/// The current heartbeat. One that does not pass its contract counts as none.
pub(crate) async fn read(hub: &dyn Hub) -> Result<Option<Value>, HubError> {
    let doc = hub.doc_get(HEARTBEAT_KEY).await?;
    Ok(doc
        .map(|d| d.value)
        .filter(|v| schema::accepts("doc.scheduler.heartbeat.v1", v)))
}

/// Check at once, on each revision of the heartbeat or the rules, and when the heartbeat
/// passes its limit. Ends only with an error.
async fn follow(hub: &dyn Hub, round: &Mutex<()>) -> Result<Infallible, HubError> {
    let mut beats = hub.doc_watch(HEARTBEAT_KEY).await?;
    let mut rules = hub.doc_watch(RULES_KEY).await?;
    let clock = hub.clock();
    loop {
        let due = {
            let _round = round.lock().await;
            check(hub).await?
        };
        let passed = async {
            match due {
                Some(due) => clock.until(due).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            beat = beats.next() => written(beat)?,
            rule = rules.next() => written(rule)?,
            () = passed => {}
        }
    }
}

/// A revision came, or the watch is over.
fn written(next: Option<Result<Doc, HubError>>) -> Result<(), HubError> {
    match next {
        Some(revision) => revision.map(drop),
        None => Err(HubError::Invalid("the watch ended".into())),
    }
}

/// Report or clear `scheduler_stale` alone, and publish what is still owed. Gives the time
/// at which the heartbeat passes its limit, if it is not written before.
async fn check(hub: &dyn Hub) -> Result<Option<Time>, HubError> {
    let Some(rules) = hub.doc_get(RULES_KEY).await? else {
        return Ok(None);
    };
    let limits = Rules::from_value(&rules.value)
        .map_err(HubError::Invalid)?
        .limits();
    let now = hub.clock().now();
    let heartbeat = read(hub).await?;
    let (mut ledger, revision) = ledger::load(hub).await?;
    let before = ledger.first_seen.clone();
    let stall = check_scheduler_stale(heartbeat.as_ref(), &limits, now, &mut ledger.first_seen);
    let from = match &heartbeat {
        Some(beat) => beat["at"].as_str().and_then(parse_stamp),
        None => ledger
            .first_seen
            .get(SCHEDULER_MISSING)
            .and_then(|at| parse_stamp(at)),
    };
    // Stale is past the limit, and a stamp is of whole seconds.
    let due = from
        .zip(limits.scheduler_stale)
        .and_then(|(from, limit)| from.checked_add_signed(limit))
        .and_then(|at| at.checked_add_signed(TimeDelta::seconds(1)))
        .filter(|due| now < *due);
    // A scheduler that never wrote one, as on a new hub, has the same limit to start in.
    // What a tick reported meanwhile stays as it is.
    let starting = heartbeat.is_none() && due.is_some();
    let stall = stall.filter(|_| !starting);
    let tracked = ledger.first_seen != before;
    ledger::publish_scoped(
        hub,
        &mut ledger,
        revision,
        stall.as_slice(),
        now,
        tracked,
        |key| !starting && key.starts_with(SCHEDULER_STALE),
    )
    .await?;
    Ok(due)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Clock;
    use hgl_ai_kit::clock::utc_stamp;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    /// The hub deletes a bucket and makes it again: the watch ends with an error, so it is
    /// opened anew, and the new one reports what the old one could not see.
    #[tokio::test]
    async fn a_watch_that_ends_is_given_up_and_a_new_one_reports() {
        let (mem, clock) = MemoryHub::scripted();
        let beat = || {
            json!({
                "instance": "host-1:42", "lease": 1, "at": utc_stamp(clock.now()),
                "schedules": 1, "armed": 1, "overdue": 0
            })
        };
        let scheduler = mem.connect("scheduler");
        mem.connect("rules")
            .doc_create(
                RULES_KEY,
                json!({ "stall_limits": { "scheduler_stale": "2m" } }),
            )
            .await
            .unwrap();
        scheduler.doc_create(HEARTBEAT_KEY, beat()).await.unwrap();
        let hub = mem.connect("watcher");
        let round = Mutex::new(());

        let checked = mem.gate(&format!("get:{HEARTBEAT_KEY}"));
        let (ended, ()) = tokio::join!(follow(&hub, &round), async {
            checked.reached().await;
            mem.remake_stream("KV_doc_scheduler");
            checked.open();
        });
        let Err(_) = ended;

        scheduler.doc_create(HEARTBEAT_KEY, beat()).await.unwrap();
        let stalls = |mem: &MemoryHub| {
            let stored = mem.stored();
            let ours = stored.iter().filter(|m| m.subject == "evt.watcher.stall");
            ours.count()
        };
        assert_eq!(stalls(&mem), 0);
        clock.advance(TimeDelta::seconds(121));
        tokio::select! {
            _ = follow(&hub, &round) => panic!("the new watch ended"),
            () = mem.until(|mem| stalls(mem) == 1) => {}
        }
    }
}
