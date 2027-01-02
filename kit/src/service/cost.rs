//! What each message cost the unit: the time of its handler and the calls that the handler
//! made to the hub, for [`Status::worked`] and the row `handled` of `health` (hgl-ai#8561).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{Ctx, Fence, Handled, Status, Unit};
use crate::hub::{Message, Place};
use crate::journal::{Cause, Lane};
use crate::way::Check;

/// How many messages the row of an ordinary `health` names.
const SLOWEST: usize = 5;

/// What one run of [`Unit::handle`](super::Unit::handle) took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    /// From its first step to its end, without the time that the kit held it still.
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
/// its cost is kept. One that never began has none.
pub(super) struct Run {
    ctx: Ctx,
    pub fence: Arc<Fence>,
    status: watch::Sender<Status>,
    keep: usize,
    time: Mutex<Option<Ran>>,
    of: Option<(Place, String, String)>,
}

/// The time of a handler that has begun: what it ran before, and since when it runs again.
#[derive(Default)]
struct Ran {
    before: Duration,
    since: Option<Instant>,
}

impl Ran {
    fn pause(&mut self) {
        if let Some(since) = self.since.take() {
            self.before += since.elapsed();
        }
    }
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
            time: Mutex::default(),
            of: Some((m.place.clone(), m.env.id.clone(), m.env.kind.clone())),
        }
    }

    pub(super) fn new_step(
        unit: &str,
        fence: Fence,
        cause: &Cause,
        status: watch::Sender<Status>,
        keep: usize,
    ) -> Self {
        let fence = Arc::new(fence);
        let of = match cause {
            Cause::Message(m) => Some((m.place.clone(), m.env.id.clone(), m.env.kind.clone())),
            _ => None,
        };
        Self {
            ctx: Ctx {
                unit: unit.to_owned(),
                hub: fence.clone(),
            },
            fence,
            status,
            keep,
            time: Mutex::default(),
            of,
        }
    }

    /// The unit's handler, whose run begins as this is first polled.
    pub(super) async fn handle(&self, unit: &impl Unit, m: &Message) -> Handled {
        *self.time() = Some(Ran {
            since: Some(Instant::now()),
            ..Ran::default()
        });
        unit.handle(&self.ctx, m).await
    }

    /// One lane step, whose run begins as this is first polled.
    pub(super) async fn step(&self, unit: &impl Unit, lane: &Lane, cause: &Cause) -> Handled {
        *self.time() = Some(Ran {
            since: Some(Instant::now()),
            ..Ran::default()
        });
        unit.step(&self.ctx, lane, cause).await
    }

    /// The kit does not poll the handler from here to [`Self::resume`].
    pub(super) fn pause(&self) {
        if let Some(ran) = self.time().as_mut() {
            ran.pause();
        }
    }

    pub(super) fn resume(&self) {
        if let Some(ran) = self.time().as_mut() {
            ran.since.get_or_insert_with(Instant::now);
        }
    }

    fn time(&self) -> MutexGuard<'_, Option<Ran>> {
        self.time.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.fence.close();
        let ran = self.time().take();
        let (Some(mut ran), Some((place, id, kind))) = (ran, self.of.take()) else {
            return;
        };
        ran.pause();
        let (hub_calls, writes) = self.fence.counted();
        let cost = Cost {
            ms: u64::try_from(ran.before.as_millis()).unwrap_or(u64::MAX),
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

/// The slowest of the runs kept, the slowest first; with `all` each of them, the newest
/// first, on a line of its own. It never warns.
pub(super) fn check(worked: &[Worked], all: bool) -> Check {
    if worked.is_empty() {
        return Check::ok("handled", "no message yet");
    }
    let row = |w: &Worked| {
        let Cost {
            ms,
            hub_calls,
            writes,
        } = w.cost;
        format!(
            "{} {}: {ms} ms, {hub_calls} hub calls, {writes} writes",
            w.kind, w.id
        )
    };
    if all {
        let rows: Vec<_> = worked.iter().rev().map(row).collect();
        let (n, rows) = (worked.len(), rows.join("\n"));
        return Check::ok(
            "handled",
            format!("the last {n}, the newest first:\n{rows}"),
        );
    }
    let mut slowest: Vec<&Worked> = worked.iter().collect();
    slowest.sort_by_key(|w| std::cmp::Reverse(w.cost.ms));
    let rows: Vec<_> = slowest.into_iter().take(SLOWEST).map(row).collect();
    let rows = rows.join("; ");
    Check::ok(
        "handled",
        format!("the slowest of the last {}: {rows}", worked.len()),
    )
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;

    use super::super::Service;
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

    /// Stuck at its first try. Then it waits to be let go, and is done in 1500 ms.
    #[derive(Clone, Default)]
    struct Waiting {
        tried: Arc<std::sync::atomic::AtomicBool>,
        began: Arc<tokio::sync::Notify>,
        go: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Unit for Waiting {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            if !self.tried.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Handled::Stuck("not yet".into());
            }
            self.began.notify_one();
            self.go.notified().await;
            tokio::time::advance(Duration::from_millis(1500)).await;
            Handled::Done
        }
    }

    /// A retry taken too late never runs the handler, so it is no run; and the time that the
    /// kit's renewal of a retry takes is none of the handler's.
    #[tokio::test(start_paused = true)]
    async fn a_run_is_only_what_the_handler_ran() {
        let (memory, clock) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("worker"));
        let unit = Waiting::default();
        let mut running = Service::new("worker", "v1", hub.clone())
            .boot(clock.now(), None)
            .consume(&["evt.worker.x"])
            .start(unit.clone())
            .await
            .unwrap();
        let draft = Draft::new("evt.worker.x", json!({})).id("m1");
        hub.publish(draft).await.unwrap();
        running.wait(|s| s.stuck.is_some()).await;
        let held = "doc.worker.stuck.m1";

        // The hub answers the take once its window is over.
        let take = memory.gate(&format!("wrote:{held}"));
        clock.advance(chrono::Duration::seconds(30));
        take.reached().await;
        clock.advance(chrono::Duration::hours(1));
        take.open();
        let status = running.wait(|s| s.stuck.is_none()).await;
        assert_eq!(status.worked.len(), 1, "{status:?}");

        // Given again, it runs, and its renewal takes the hub 5 s.
        clock.advance(chrono::Duration::seconds(30));
        unit.began.notified().await;
        let renewal = memory.gate(&format!("put:{held}"));
        clock.advance(chrono::Duration::seconds(150));
        renewal.reached().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        renewal.open();
        unit.go.notify_one();
        let status = running.wait(|s| s.handled.len() == 1).await;
        let ms: Vec<_> = status.worked.iter().map(|w| w.cost.ms).collect();
        assert_eq!(ms, [0, 1500]);
        running.stop().await.unwrap();
    }

    #[test]
    fn the_row_names_the_slowest_first() {
        assert_eq!(check(&[], false), Check::ok("handled", "no message yet"));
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
            check(&worked, false),
            Check::ok("handled", format!("the slowest of the last 7: {rows}"))
        );
    }
}
