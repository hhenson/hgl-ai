//! What each message cost the unit: the time of its handler and the calls that the handler
//! made to the hub, for [`Status::worked`] and the row `handled` of `health` (hgl-ai#8561).

use std::sync::Arc;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{Ctx, Fence, Status};
use crate::hub::{Message, Place};
use crate::way::Check;

/// How many messages the row of `health` names.
const SLOWEST: usize = 5;

/// What one run of [`Unit::handle`](super::Unit::handle) took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    pub ms: u64,
    /// The calls to [`Ctx::hub`], the writes among them. One that reads many documents is one
    /// call. What the handler reads through a [`Held`](crate::Held) or a stream that it has
    /// is not counted, nor is a call that the kit refuses as its attempt is over.
    pub hub_calls: u32,
    /// The calls that publish, send, answer, or write or delete a document.
    pub writes: u32,
}

/// One run of the unit's handler: a message tried again has one for each try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worked {
    pub place: Place,
    pub id: String,
    pub kind: String,
    pub cost: Cost,
}

/// A run of the handler. However it ends, also where it is dropped, its fence is closed and
/// its cost is kept.
pub(super) struct Run {
    /// What the handler is given.
    pub ctx: Ctx,
    pub fence: Arc<Fence>,
    status: watch::Sender<Status>,
    keep: usize,
    began: Instant,
    of: Option<(Place, String, String)>,
}

impl Run {
    pub(super) fn new(
        unit: &str,
        fence: Fence,
        m: &Message,
        status: watch::Sender<Status>,
        keep: usize,
    ) -> Self {
        let fence = Arc::new(fence);
        Self {
            ctx: Ctx {
                unit: unit.to_owned(),
                hub: fence.clone(),
            },
            fence,
            status,
            keep,
            began: Instant::now(),
            of: Some((m.place.clone(), m.env.id.clone(), m.env.kind.clone())),
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.fence.close();
        let Some((place, id, kind)) = self.of.take() else {
            return;
        };
        let (hub_calls, writes) = self.fence.counted();
        let ms = self.began.elapsed().as_millis();
        let cost = Cost {
            ms: u64::try_from(ms).unwrap_or(u64::MAX),
            hub_calls,
            writes,
        };
        self.status.send_modify(|s| {
            s.worked.push(Worked {
                place,
                id,
                kind,
                cost,
            });
            s.trim(self.keep);
        });
    }
}

/// The slowest of the runs kept, the slowest first. It never warns.
pub(super) fn check(worked: &[Worked]) -> Check {
    if worked.is_empty() {
        return Check::ok("handled", "no message yet");
    }
    let mut slowest: Vec<&Worked> = worked.iter().collect();
    slowest.sort_by_key(|w| std::cmp::Reverse(w.cost.ms));
    let rows = slowest.iter().take(SLOWEST).map(|w| {
        let Cost {
            ms,
            hub_calls,
            writes,
        } = w.cost;
        format!(
            "{} {}: {ms} ms, {hub_calls} hub calls, {writes} writes",
            w.kind, w.id
        )
    });
    let rows = rows.collect::<Vec<_>>().join("; ");
    Check::ok(
        "handled",
        format!("the slowest of the last {}: {rows}", worked.len()),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::json;

    use super::super::{Handled, Service, Unit};
    use super::*;
    use crate::clock::Clock as _;
    use crate::hub::memory::MemoryHub;
    use crate::hub::{Draft, Hub};

    /// Reads twice, then writes a document and publishes, in 1500 ms. Its first try of a
    /// message stops after the reads, in no time.
    struct Scripted;

    #[async_trait]
    impl Unit for Scripted {
        async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
            let hub = &ctx.hub;
            let tried = hub.doc_get("doc.worker.tried").await.unwrap();
            hub.doc_keys("doc.worker.").await.unwrap();
            if tried.is_none() {
                return Handled::Stuck("not yet".into());
            }
            tokio::time::advance(Duration::from_millis(1500)).await;
            let name = format!("doc.worker.did.{}", m.env.id);
            hub.doc_create(&name, json!({})).await.unwrap();
            let said = Draft::new("evt.worker.said", json!({}));
            hub.publish(said).await.unwrap();
            Handled::Done
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_run_of_a_handler_is_kept_with_its_time_and_its_hub_calls() {
        let (hub, clock) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
        let mut running = Service::new("worker", "v1", hub.clone())
            .boot(clock.now(), None)
            .consume(&["evt.worker.x"])
            .history(2)
            .start(Scripted)
            .await
            .unwrap();
        let publish = async |id: &str| {
            let draft = Draft::new("evt.worker.x", json!({})).id(id);
            hub.publish(draft).await.unwrap().place
        };
        let run = |place: &Place, id: &str, ms, hub_calls, writes| Worked {
            place: place.clone(),
            id: id.into(),
            kind: "evt.worker.x".into(),
            cost: Cost {
                ms,
                hub_calls,
                writes,
            },
        };

        let first = publish("m1").await;
        let status = running.wait(|s| s.stuck.is_some()).await;
        assert_eq!(status.worked, [run(&first, "m1", 0, 2, 0)]);

        // Tried again through the fence of a retry, it is counted the same way.
        hub.doc_create("doc.worker.tried", json!({})).await.unwrap();
        clock.advance(chrono::Duration::seconds(30));
        let status = running.wait(|s| s.handled.len() == 1).await;
        let again = run(&first, "m1", 1500, 4, 2);
        assert_eq!(status.worked, [run(&first, "m1", 0, 2, 0), again.clone()]);

        // The list keeps the last `history` runs, and each run counts from zero.
        let second = publish("m2").await;
        let status = running.wait(|s| s.handled.len() == 2).await;
        assert_eq!(status.worked, [again, run(&second, "m2", 1500, 4, 2)]);
        running.stop().await.unwrap();
    }

    #[test]
    fn the_row_names_the_slowest_first() {
        assert_eq!(check(&[]), Check::ok("handled", "no message yet"));
        let worked: Vec<_> = (1..=7)
            .map(|n| Worked {
                place: Place::new("EVT", n),
                id: format!("m{n}"),
                kind: "evt.a.b".into(),
                cost: Cost {
                    ms: n * 10,
                    hub_calls: 3,
                    writes: 1,
                },
            })
            .collect();
        let row = |n: u64| format!("evt.a.b m{n}: {}0 ms, 3 hub calls, 1 writes", n);
        let rows = [7, 6, 5, 4, 3].map(row).join("; ");
        assert_eq!(
            check(&worked),
            Check::ok("handled", format!("the slowest of the last 7: {rows}"))
        );
    }
}
