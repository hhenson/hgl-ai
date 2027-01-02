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
    /// Twice the number that remained after the last sweep.
    doubled_survivors: usize,
}

impl Pieces {
    fn take(&mut self, ask: Ask, now: Time, floor: usize) {
        let Some((until, _)) = self.kept.remove(&ask) else {
            return;
        };
        if self.taken.len() >= self.doubled_survivors.max(floor) {
            self.taken.retain(|_, until| *until > now);
            self.doubled_survivors = self.taken.len().saturating_mul(2);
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
    #[cfg(all(unix, test))]
    pub(crate) settled: Arc<watch::Sender<u64>>,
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
            #[cfg(all(unix, test))]
            settled: Default::default(),
        }
    }

    /// The answer to a request whose piece was taken, delivered again: the file is not read.
    pub(crate) fn taken(&self, hub: &dyn Hub, request: &Message) -> Option<Reply> {
        let ask = (request.env.sender.clone(), request.env.id.clone());
        let pieces = self.pieces.lock().unwrap();
        let until = pieces.taken.get(&ask)?;
        (*until > hub.clock().now()).then(|| Reply::refused(GONE))
    }

    #[cfg(all(unix, test))]
    pub(crate) fn tracked_taken(&self, sender: &str) -> Vec<String> {
        let pieces = self.pieces.lock().unwrap();
        let mut ids: Vec<_> = pieces
            .taken
            .keys()
            .filter(|(who, _)| who == sender)
            .map(|(_, id)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Answer `request`. For a piece, nothing but the reply itself is awaited.
    pub(crate) async fn answer(
        &self,
        hub: &Bus,
        request: &Message,
        mut reply: Reply,
    ) -> hub::Result<()> {
        let id = &request.env.id;
        if !matches!(
            request.env.kind.as_str(),
            "req.builder.artifact" | "req.builder.program"
        ) {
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
                self.free_later(hub, ask, until, request.reply_target()?);
            }
        }
        // The first answer stays. Another delivery may find the file removed, and a piece
        // may arrive after the short answer that takes its place.
        hub.answer_if_empty(request, reply.body(id)).await
    }

    fn free_later(&self, hub: &Bus, ask: Ask, until: Time, target: ReplyTarget) {
        let mut taken = {
            let kept = &mut self.pieces.lock().unwrap().kept;
            if kept.contains_key(&ask) {
                return;
            }
            let (sender, taken) = watch::channel(());
            kept.insert(ask.clone(), (until, sender));
            taken
        };
        let (replies, hub) = (self.clone(), hub.clone());
        tokio::spawn(async move {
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
                        if refusals >= replies.waits.get().reply_refusals {
                            tracing::warn!(%error, id = target.id(), "cannot free a piece on the hub");
                            return;
                        }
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
            #[cfg(all(unix, test))]
            replies.settled.send_modify(|n| *n += 1);
        });
    }
}
