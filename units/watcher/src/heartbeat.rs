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
use crate::rules::{RULES_KEY, Rules, WatcherRules};
use crate::schema;

pub const HEARTBEAT_KEY: &str = "doc.scheduler.heartbeat";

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
        let mut reopen_after = WatcherRules::default().reopen_after;
        loop {
            let Err(e) = follow(hub.as_ref(), &round, &mut reopen_after).await;
            tracing::warn!("the scheduler's heartbeat is watched again after: {e}");
            wait_to_reopen(hub.as_ref(), &mut reopen_after).await;
        }
    }))
}

/// Recompute the deadline from the original failure time when the rules change.
async fn wait_to_reopen(hub: &dyn Hub, reopen_after: &mut u32) {
    let clock = hub.clock();
    let failed_at = clock.now();
    let mut updates = None;
    loop {
        let until = failed_at + TimeDelta::seconds((*reopen_after).into());
        let refresh = async {
            if updates.is_none() {
                updates = hub.doc_watch(RULES_KEY).await.ok();
            }
            // Read after subscribing so changes during the read also wake the wait.
            hub.doc_get(RULES_KEY).await
        };
        let rules = tokio::select! {
            biased;
            () = clock.until(until) => return,
            result = refresh => result,
        };
        match rules {
            Ok(Some(doc)) => {
                if let Ok(rules) = Rules::from_value(&doc.value) {
                    *reopen_after = rules.watcher.reopen_after;
                }
            }
            Ok(None) if updates.is_some() => *reopen_after = WatcherRules::default().reopen_after,
            Ok(None) | Err(_) => {}
        }
        let until = failed_at + TimeDelta::seconds((*reopen_after).into());
        let now = clock.now();
        if now >= until {
            return;
        }
        if let Some(watch) = updates.as_mut() {
            tokio::select! {
                biased;
                () = clock.until(until) => return,
                revision = watch.next() => {
                    if written(revision).is_ok() {
                        continue;
                    }
                    updates = None;
                }
            }
        }
        // Throttle failed subscriptions without extending the heartbeat backoff.
        clock
            .until(until.min(clock.now() + TimeDelta::seconds(1)))
            .await;
        if clock.now() >= until {
            return;
        }
    }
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
async fn follow(
    hub: &dyn Hub,
    round: &Mutex<()>,
    reopen_after: &mut u32,
) -> Result<Infallible, HubError> {
    let mut beats = hub.doc_watch(HEARTBEAT_KEY).await?;
    let mut rules = hub.doc_watch(RULES_KEY).await?;
    let clock = hub.clock();
    loop {
        let due = {
            let _round = round.lock().await;
            loop {
                match check(hub, reopen_after).await {
                    // Another instance wrote the ledger first: again, from what it wrote.
                    Err(HubError::Conflict { .. }) => continue,
                    done => break done?,
                }
            }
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

/// Publish what is still owed, then report or clear `scheduler_stale` alone. Gives the time
/// at which the heartbeat passes its limit, if it is not written before.
async fn check(hub: &dyn Hub, reopen_after: &mut u32) -> Result<Option<Time>, HubError> {
    // What is owed needs no rules.
    let (mut ledger, revision) = ledger::open(hub).await?;
    let Some(rules) = hub.doc_get(RULES_KEY).await? else {
        *reopen_after = WatcherRules::default().reopen_after;
        return Ok(None);
    };
    let rules = Rules::from_value(&rules.value).map_err(HubError::Invalid)?;
    *reopen_after = rules.watcher.reopen_after;
    let limits = rules.limits();
    let now = hub.clock().now();
    let heartbeat = read(hub).await?;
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
    let tracked = ledger.first_seen != before;
    ledger::publish_scoped(
        hub,
        &mut ledger,
        revision,
        stall.as_slice(),
        now,
        tracked,
        |key| key.starts_with(SCHEDULER_STALE),
    )
    .await?;
    Ok(due)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hgl_ai_kit::Clock;
    use hgl_ai_kit::clock::{ScriptedClock, utc_stamp};
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;
    use tokio::sync::watch;

    /// A scripted clock that tells which time is waited for.
    struct Waits {
        clock: ScriptedClock,
        until: watch::Sender<Option<Time>>,
    }

    #[async_trait]
    impl Clock for Waits {
        fn now(&self) -> Time {
            self.clock.now()
        }

        async fn until(&self, time: Time) {
            self.until.send_replace(Some(time));
            self.clock.until(time).await;
        }
    }

    #[tokio::test]
    async fn heartbeat_reopens_when_a_rules_resubscription_is_still_refreshing() {
        let clock = ScriptedClock::at_epoch();
        let start = clock.now();
        let (until, mut waited) = watch::channel(None);
        let mem = MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            until,
        }));
        let rules = mem.connect("rules");
        rules
            .doc_create(RULES_KEY, json!({"watcher": {"reopen_after": 2}}))
            .await
            .unwrap();

        let wait = tokio::spawn({
            let hub = mem.connect("watcher");
            async move {
                let mut reopen_after = 2;
                wait_to_reopen(&hub, &mut reopen_after).await;
                reopen_after
            }
        });
        let deadline = start + TimeDelta::seconds(2);
        waited.wait_for(|t| *t == Some(deadline)).await.unwrap();
        mem.remake_stream("KV_doc_rules");
        let resubscribe = start + TimeDelta::seconds(1);
        waited.wait_for(|t| *t == Some(resubscribe)).await.unwrap();

        let refresh = mem.gate(&format!("get:{RULES_KEY}"));
        clock.set(resubscribe);
        refresh.reached().await;
        clock.set(deadline);
        assert_eq!(wait.await.unwrap(), 2);
        refresh.open();
    }

    /// The hub deletes a bucket and makes it again: the watch ends with an error, so it is
    /// opened anew after the wait, and the new one reports what the old one could not see.
    #[tokio::test]
    async fn removing_the_reopen_override_after_a_rules_watch_failure_shortens_the_retry() {
        let clock = ScriptedClock::at_epoch();
        let start = clock.now();
        let (until, mut waited) = watch::channel(None);
        let mem = MemoryHub::new(Arc::new(Waits {
            clock: clock.clone(),
            until,
        }));
        let beat = json!({
            "instance": "host-1:42", "lease": 1, "at": utc_stamp(start),
            "schedules": 1, "armed": 1, "overdue": 0
        });
        let scheduler = mem.connect("scheduler");
        let rules = mem.connect("rules");
        let original = json!({
            "stall_limits": { "scheduler_stale": "2m" }, "watcher": { "reopen_after": 86400 }
        });
        rules.doc_create(RULES_KEY, original.clone()).await.unwrap();
        scheduler
            .doc_create(HEARTBEAT_KEY, beat.clone())
            .await
            .unwrap();

        let checked = mem.gate(&format!("get:{HEARTBEAT_KEY}"));
        let _deadline = keep(Arc::new(mem.connect("watcher")), Arc::default());
        checked.reached().await;
        mem.remake_stream("KV_doc_scheduler");
        checked.open();
        let overridden = start + TimeDelta::days(1);
        waited.wait_for(|t| *t == Some(overridden)).await.unwrap();
        mem.remake_stream("KV_doc_rules");
        let retry_watch = start + TimeDelta::seconds(1);
        waited.wait_for(|t| *t == Some(retry_watch)).await.unwrap();
        let revision = rules.doc_create(RULES_KEY, original).await.unwrap();
        clock.set(retry_watch);
        waited.wait_for(|t| *t == Some(overridden)).await.unwrap();
        rules
            .doc_update(
                RULES_KEY,
                json!({"stall_limits": {"scheduler_stale": "2m"}}),
                revision,
            )
            .await
            .unwrap();
        let reopened = start + TimeDelta::seconds(30);
        waited.wait_for(|t| *t == Some(reopened)).await.unwrap();

        scheduler.doc_create(HEARTBEAT_KEY, beat).await.unwrap();
        clock.set(reopened);
        let due = start + TimeDelta::seconds(121);
        waited.wait_for(|t| *t == Some(due)).await.unwrap();
        let stalls = |mem: &MemoryHub| {
            let stored = mem.stored();
            let ours = stored.iter().filter(|m| m.subject == "evt.watcher.stall");
            ours.count()
        };
        assert_eq!(stalls(&mem), 0);
        clock.set(due);
        mem.until(|mem| stalls(mem) == 1).await;
    }
}
