//! Wake each task whose `wait.v1` record is a `Retry` and whose `until` has come.
use std::convert::Infallible;

use anyhow::Result;
use hgl_ai_kit::{
    Hub, Time,
    clock::utc_stamp,
    wait::{self, Item, Then},
};

use crate::{
    Live, Task,
    watcher::{Look, Watcher},
};

use super::UNIT;

pub(crate) const PREFIX: &str = "doc.coordinator.wait.";
pub(crate) const RULE: &str = "wait-again";

/// Publish a `wait-again` decision for each `Retry` task record whose `until` has come.
/// Returns the earliest future `until` among remaining `Retry` task records.
pub(crate) async fn look(hub: &dyn Hub, reads: usize) -> Result<Option<Time>> {
    let now = hub.clock().now();
    let mut next: Option<Time> = None;
    for record in wait::list(hub, UNIT, reads).await? {
        if record.then != Then::Retry {
            continue;
        }
        let Item::Task { repo, issue } = record.item else {
            continue;
        };
        if record.until > now {
            next = Some(next.map_or(record.until, |at| at.min(record.until)));
            continue;
        }
        let task = Task { repo, issue };
        let id = format!(
            "wait-{}-{}",
            utc_stamp(record.until),
            crate::review::scope(&task)
        );
        let reason = format!("wait on {} is due again", record.on);
        crate::wake::once(hub, &task, id, 0, RULE, "again", reason).await?;
    }
    Ok(next)
}

/// Publish any due `Retry` wait wakes using the default document read concurrency.
pub(crate) async fn wakes(hub: &dyn Hub) -> Result<()> {
    let reads = crate::Tuning::default().document_reads;
    look(hub, reads).await?;
    Ok(())
}

/// Follow `doc.coordinator.wait.` and wake each `Retry` task record when its
/// `until` arrives.
pub(crate) async fn watch(hub: &dyn Hub, tuning: &Live) -> Infallible {
    let watcher = Watcher {
        hub,
        tuning,
        names: &[],
        prefixes: &[PREFIX],
        failed: "due waits could not be checked",
    };
    let check = || -> Look<'_> { Box::pin(look(hub, tuning.get().document_reads)) };
    watcher.run(check).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use hgl_ai_kit::{
        Clock,
        hub::memory::MemoryHub,
        wait::{Debtor, Wait},
    };

    fn task(issue: u64) -> Task {
        Task {
            repo: "demo".into(),
            issue,
        }
    }

    fn record(issue: u64, on: &str, until: Time, then: Then) -> Wait {
        Wait {
            item: Item::Task {
                repo: "demo".into(),
                issue,
            },
            on: on.into(),
            says: format!("Waiting on {on}."),
            owed_by: Debtor::Unit {
                name: UNIT.into(),
                host: None,
            },
            since: until - Duration::seconds(60),
            until,
            then,
            tries: 0,
            way: None,
        }
    }

    #[tokio::test]
    async fn look_wakes_only_due_retry_tasks_once_and_returns_next_retry_until() {
        let (bus, clock) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let t0 = clock.now();
        let t1 = t0 + Duration::seconds(60);
        let t2 = t0 + Duration::seconds(180);

        // Task 1: Retry due at t1; Task 2: Retry due at t2; Task 3: Alarm due at t1.
        wait::put(&hub, UNIT, &record(1, "room", t1, Then::Retry))
            .await
            .unwrap();
        wait::put(&hub, UNIT, &record(2, "landing", t2, Then::Retry))
            .await
            .unwrap();
        wait::put(&hub, UNIT, &record(3, "hold", t1, Then::Alarm))
            .await
            .unwrap();
        // Non-task Retry record is ignored.
        wait::put(
            &hub,
            UNIT,
            &Wait {
                item: Item::Pass {
                    repo: "demo".into(),
                },
                on: "triage".into(),
                says: "Retrying triage pass.".into(),
                owed_by: Debtor::Unit {
                    name: UNIT.into(),
                    host: None,
                },
                since: t0,
                until: t1,
                then: Then::Retry,
                tries: 0,
                way: None,
            },
        )
        .await
        .unwrap();

        // Before t1: nothing wakes, next due is t1.
        assert_eq!(look(&hub, 16).await.unwrap(), Some(t1));
        assert!(bus.stored().is_empty());

        // At t1: task 1 wakes with id wait-<until>-<scope> and rule wait-again;
        // alarm (task 3) and pass do not; next due is t2.
        clock.set(t1);
        assert_eq!(look(&hub, 16).await.unwrap(), Some(t2));
        // Repeated look at t1 publishes no duplicate.
        assert_eq!(look(&hub, 16).await.unwrap(), Some(t2));
        let sent: Vec<_> = bus
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .collect();
        assert_eq!(sent.len(), 1);
        let want_id = format!("wait-{}-{}", utc_stamp(t1), crate::review::scope(&task(1)));
        assert_eq!(sent[0].env.id, want_id);
        assert_eq!(sent[0].body["rule"], RULE);
        assert_eq!(sent[0].body["action"], "again");
        assert_eq!(sent[0].body["state"], "not-acted");
        assert_eq!(sent[0].env.about.as_ref().unwrap().issue, Some(1));

        // At t2: task 2 wakes; no further Retry waits remain.
        clock.set(t2);
        assert_eq!(look(&hub, 16).await.unwrap(), None);
        assert_eq!(bus.stored().len(), 2);
    }
}
