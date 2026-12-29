//! The hub keeps the last reply on each subject for the age of its stream, so pieces of
//! artifacts would fill it (hgl-ai#3940). A short answer takes the place of a piece once
//! its asker has it, or once the asker's wait and a grace period have ended.
//!
//! This only makes room. A transfer is right because its asker asks again with a new ID
//! for a piece that it did not get, and checks the whole file at the end. So what is still
//! to be freed is held in memory alone (hgl-ai#6604), and is not recovered at a start.
use hgl_ai_kit::{
    Hub, HubError, Message, Reply, State, Time,
    hub::{self, ReplyTarget},
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

const GONE: &str = "this piece was taken, or its asker's wait has ended: ask with a new id";
const LATE: &str = "late: received after its until";

type Bus = Arc<dyn Hub>;
/// The sender and the ID of a request.
type Ask = (String, String);

#[derive(Default)]
struct Pieces {
    /// Those that nobody has taken yet, with the end of the asker's wait. Dropping a sender
    /// says that its piece was taken.
    kept: HashMap<Ask, (Time, watch::Sender<()>)>,
    /// Those that were taken, until the same end: their requests may be delivered again.
    taken: HashMap<Ask, Time>,
    /// How many of these there are when the ended ones are next dropped.
    sweep_at: usize,
}

impl Pieces {
    fn take(&mut self, ask: Ask, now: Time, floor: usize) {
        let Some((until, _)) = self.kept.remove(&ask) else {
            return;
        };
        if self.taken.len() >= self.sweep_at {
            self.taken.retain(|_, until| *until > now);
            self.sweep_at = self.taken.len().saturating_mul(2).max(floor);
        }
        self.taken.insert(ask, until);
    }
}

#[derive(Clone)]
pub(crate) struct Replies {
    waits: crate::waits::Live,
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
    pieces: Arc<Mutex<Pieces>>,
    /// Counts the pieces that made room.
    pub(crate) freed: Arc<watch::Sender<u64>>,
}

impl Replies {
    pub(crate) fn new(
        waits: crate::waits::Live,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        use futures::FutureExt;
        Self {
            waits,
            shutdown: shutdown.boxed().shared(),
            pieces: Default::default(),
            freed: Default::default(),
        }
    }

    /// The answer to a request whose piece was taken, delivered again: the file is not read.
    pub(crate) fn taken(&self, hub: &dyn Hub, request: &Message) -> Option<Reply> {
        let ask = (request.env.sender.clone(), request.env.id.clone());
        let pieces = self.pieces.lock().unwrap();
        let until = pieces.taken.get(&ask)?;
        (*until > hub.clock().now()).then(|| Reply::refused(GONE))
    }

    /// Answer `request`. For a piece, nothing but the reply itself is awaited.
    pub(crate) async fn answer(
        &self,
        hub: &Bus,
        request: &Message,
        mut reply: Reply,
    ) -> hub::Result<()> {
        let id = &request.env.id;
        if request.env.kind != "req.builder.artifact" {
            return hub.answer(request, reply.body(id)).await;
        }
        let sender = &request.env.sender;
        if let Some(taken) = request.body["taken"].as_str() {
            let taken = (sender.clone(), taken.to_owned());
            let now = hub.clock().now();
            self.pieces
                .lock()
                .unwrap()
                .take(taken, now, self.waits.get().reply_sweep_floor);
        }
        if reply.state == State::Done
            && let Some(until) = request.env.until
        {
            if until <= hub.clock().now() {
                reply = Reply::refused(LATE);
            } else if let Some(gone) = self.taken(hub.as_ref(), request) {
                reply = gone;
            } else if reply.value.as_ref().is_some_and(|v| v["data"].is_string()) {
                // Before it is sent: the hub may have a piece whose sending failed.
                let ask = (sender.clone(), id.clone());
                drop(self.free_later(hub, ask, until, request.reply_target()?));
            }
        }
        // The first answer stays. Another delivery may find the file removed, and a piece
        // may arrive after the short answer that takes its place.
        hub.answer_if_empty(request, reply.body(id)).await
    }

    fn free_later(
        &self,
        hub: &Bus,
        ask: Ask,
        until: Time,
        target: ReplyTarget,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut taken = {
            let kept = &mut self.pieces.lock().unwrap().kept;
            if kept.contains_key(&ask) {
                return None;
            }
            let (sender, taken) = watch::channel(());
            kept.insert(ask.clone(), (until, sender));
            taken
        };
        let (replies, hub) = (self.clone(), hub.clone());
        Some(tokio::spawn(async move {
            let clock = hub.clock();
            let over = async {
                clock.until(until).await;
                replies.waits.pause(clock.as_ref(), |w| w.reply_kept).await;
            };
            let free = async {
                tokio::select! {
                    _ = taken.changed() => {}
                    () = over => drop(replies.pieces.lock().unwrap().kept.remove(&ask)),
                }
                // Also after a refusal: the piece itself may still be on its way.
                let mut refusals = 0;
                while let Err(error) = hub
                    .replace_reply(&target, Reply::refused(GONE).body(target.id()))
                    .await
                {
                    if !matches!(error, HubError::Unreachable { .. }) {
                        refusals += 1;
                    }
                    if refusals >= replies.waits.get().reply_refusals {
                        tracing::warn!(%error, id = target.id(), "cannot free a piece on the hub");
                        return;
                    }
                    tracing::warn!(%error, id = target.id(), "cannot yet free a piece on the hub");
                    replies
                        .waits
                        .pause(clock.as_ref(), |w| w.result_retry)
                        .await;
                }
                replies.freed.send_modify(|n| *n += 1);
            };
            tokio::select! {
                () = replies.shutdown.clone() => {}
                () = free => {}
            }
        }))
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use crate::service::{Fault, Faulty, tests::Waits};
    use chrono::Duration;
    use futures::FutureExt;
    use hgl_ai_kit::{Clock, Draft, clock::ScriptedClock, hub::memory::MemoryHub};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn taking_a_piece_sweeps_expired_entries_at_the_configured_floor() {
        let mut pieces = Pieces::default();
        let zero = ScriptedClock::at_epoch().now();
        let ask = |id: &str| ("tester".to_owned(), id.to_owned());
        for (id, at, expires) in [("a", 0, 1), ("b", 0, 10), ("c", 2, 10)] {
            pieces.kept.insert(
                ask(id),
                (zero + Duration::seconds(expires), watch::channel(()).0),
            );
            pieces.take(ask(id), zero + Duration::seconds(at), 2);
        }
        assert!(!pieces.taken.contains_key(&ask("a")));
        assert!(pieces.taken.contains_key(&ask("b")));
        assert!(pieces.taken.contains_key(&ask("c")));
        pieces.kept.insert(
            ask("d"),
            (zero + Duration::seconds(10), watch::channel(()).0),
        );
        pieces.take(ask("d"), zero + Duration::seconds(2), 2);
        assert_eq!(pieces.sweep_at, 4);
    }

    #[tokio::test]
    async fn freeing_a_taken_piece_counts_refusals_without_counting_outages() {
        for (limit, attempts, freed) in [(2, 3, 0), (5, 4, 1)] {
            let clock = ScriptedClock::at_epoch();
            let (sender, mut armed) = tokio::sync::mpsc::unbounded_channel();
            let memory = MemoryHub::new(Arc::new(Waits {
                clock: clock.clone(),
                armed: sender,
            }));
            memory.only("req.builder.artifact", &["operator"]);
            let operator = memory.connect("operator");
            let builder: Bus = Arc::new(memory.connect("builder"));
            let until = clock.now() + Duration::minutes(1);
            let mut request = Box::pin(operator.request(
                Draft::new("req.builder.artifact", json!({})).id("piece"),
                until,
            ));
            assert!(request.as_mut().now_or_never().is_none());
            let request = memory.stored()[0].decode().unwrap();
            builder
                .answer(&request, Reply::value(json!({"data":"YQ=="})).body("piece"))
                .await
                .unwrap();

            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let faulty = Faulty::picked(&builder, move |call, id, _| {
                assert_eq!((call, id), ("answer", "piece"));
                match counter.fetch_add(1, Ordering::SeqCst) {
                    0 => Fault::Away,
                    1 | 2 => Fault::Invalid,
                    _ => Fault::No,
                }
            });
            let waits = crate::waits::Live::default();
            waits.set(crate::waits::Waits {
                reply_refusals: limit,
                ..Default::default()
            });
            let replies = Replies::new(waits, std::future::pending());
            let ask = ("operator".to_owned(), "piece".to_owned());
            let cleanup = replies
                .free_later(&faulty, ask.clone(), until, request.reply_target().unwrap())
                .unwrap();
            replies.pieces.lock().unwrap().take(ask, clock.now(), 1000);

            let retry = Duration::seconds(15);
            for _ in 1..attempts {
                while armed.recv().await.unwrap() != retry {}
                clock.advance(retry);
            }
            cleanup.await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), attempts);
            assert_eq!(*replies.freed.borrow(), freed);
        }
    }
}
