//! The hub keeps the last reply on each subject for the age of its stream, so pieces of
//! artifacts would fill it (hgl-ai#3940). A short answer takes the place of a piece once
//! its asker has it, or once the asker's wait and a grace period have ended.
//!
//! What is still to be freed is held in memory alone (hgl-ai#6604): a piece costs no
//! document. The few pieces that a builder leaves when it ends go with the stream's age.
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

/// A piece on the hub. Dropping it says that it was taken.
struct Kept {
    sender: String,
    id: String,
    until: watch::Sender<Time>,
}

#[derive(Clone)]
pub(crate) struct Replies {
    waits: crate::waits::Live,
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
    /// By reply subject.
    kept: Arc<Mutex<HashMap<String, Kept>>>,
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
            kept: Default::default(),
            freed: Default::default(),
        }
    }

    /// Answer `request`. For a piece, nothing but the reply itself is awaited.
    pub(crate) async fn answer(
        &self,
        hub: &Bus,
        request: &Message,
        reply: Reply,
    ) -> hub::Result<()> {
        let id = &request.env.id;
        if request.env.kind != "req.builder.artifact" {
            return hub.answer(request, reply.body(id)).await;
        }
        if let Some(taken) = request.body["taken"].as_str() {
            let sender = &request.env.sender;
            let mut kept = self.kept.lock().unwrap();
            kept.retain(|_, piece| piece.sender != *sender || piece.id != taken);
        }
        let piece = reply.state == State::Done
            && reply.value.as_ref().is_some_and(|v| v["data"].is_string());
        let Some(until) = request.env.until.filter(|_| piece) else {
            return hub.answer(request, reply.body(id)).await;
        };
        if until <= hub.clock().now() {
            return hub
                .answer_if_empty(request, Reply::refused(LATE).body(id))
                .await;
        }
        // Before it is sent: the hub may have a piece whose sending failed.
        self.keep(hub, request, until)?;
        // One that arrives after its short answer must not take the place of that.
        hub.answer_if_empty(request, reply.body(id)).await
    }

    fn keep(&self, hub: &Bus, request: &Message, until: Time) -> hub::Result<()> {
        let target = request.reply_target()?;
        let mut kept = self.kept.lock().unwrap();
        if let Some(piece) = kept.get(target.subject()) {
            // Delivered again, or asked again with a longer wait.
            piece.until.send_if_modified(|end| {
                let longer = until > *end;
                *end = until.max(*end);
                longer
            });
            return Ok(());
        }
        let (end, ends) = watch::channel(until);
        let piece = Kept {
            sender: request.env.sender.clone(),
            id: request.env.id.clone(),
            until: end,
        };
        kept.insert(target.subject().to_owned(), piece);
        let (replies, hub) = (self.clone(), hub.clone());
        tokio::spawn(async move {
            let free = async {
                replies.over(hub.as_ref(), target.subject(), ends).await;
                replies.free(hub.as_ref(), &target).await;
            };
            tokio::select! {
                () = replies.shutdown.clone() => {}
                () = free => {}
            }
        });
        Ok(())
    }

    /// Returns once the piece on `subject` was taken, or its time is over.
    async fn over(&self, hub: &dyn Hub, subject: &str, mut ends: watch::Receiver<Time>) {
        let clock = hub.clock();
        let mut waits = self.waits.changes();
        loop {
            let grace = waits.borrow_and_update().in_force.reply_kept;
            let end = *ends.borrow_and_update() + grace;
            tokio::select! {
                longer = ends.changed() => if longer.is_err() { return },
                changed = waits.changed() => changed.expect("the sender lives in self"),
                () = clock.until(end) => {
                    let mut kept = self.kept.lock().unwrap();
                    match ends.has_changed() {
                        Ok(true) => {}
                        Ok(false) => {
                            kept.remove(subject);
                            return;
                        }
                        // Taken just now. Its subject may have a later piece already.
                        Err(_) => return,
                    }
                }
            }
        }
    }

    async fn free(&self, hub: &dyn Hub, target: &ReplyTarget) {
        loop {
            let gone = Reply::refused(GONE).body(target.id());
            match hub.replace_reply(target, gone).await {
                Ok(()) => return self.freed.send_modify(|n| *n += 1),
                Err(error @ HubError::Unreachable { .. }) => {
                    tracing::warn!(%error, id = target.id(), "cannot yet free a piece on the hub");
                }
                // It goes with the stream's age.
                Err(error) => {
                    tracing::warn!(%error, id = target.id(), "cannot free a piece on the hub");
                    return;
                }
            }
            self.waits
                .pause(hub.clock().as_ref(), |w| w.result_retry)
                .await;
        }
    }
}
