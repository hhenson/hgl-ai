//! The hub keeps the last reply on each subject for the age of its stream, so pieces of
//! artifacts would fill it (hgl-ai#3940). A short answer takes the place of a piece once
//! its asker has it, or once the asker's wait and a grace period have ended.
//!
//! This only makes room. A transfer is right because its asker asks again with a new ID
//! for a piece that it did not get, and checks the whole file at the end. So what is still
//! to be freed is held in memory alone (hgl-ai#6604), and is not recovered at a start.
use hgl_ai_kit::{
    Hub, Message, Reply, State, Time,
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

#[derive(Clone)]
pub(crate) struct Replies {
    waits: crate::waits::Live,
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
    /// The pieces that nobody has taken yet. Dropping a sender says that its piece was.
    kept: Arc<Mutex<HashMap<Ask, watch::Sender<()>>>>,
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
        mut reply: Reply,
    ) -> hub::Result<()> {
        let id = &request.env.id;
        if request.env.kind != "req.builder.artifact" {
            return hub.answer(request, reply.body(id)).await;
        }
        let sender = &request.env.sender;
        if let Some(taken) = request.body["taken"].as_str() {
            let taken = (sender.clone(), taken.to_owned());
            self.kept.lock().unwrap().remove(&taken);
        }
        if reply.state == State::Done
            && let Some(until) = request.env.until
        {
            if until <= hub.clock().now() {
                reply = Reply::refused(LATE);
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
            let mut kept = self.kept.lock().unwrap();
            if kept.contains_key(&ask) {
                return;
            }
            let (sender, taken) = watch::channel(());
            kept.insert(ask.clone(), sender);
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
                    () = over => drop(replies.kept.lock().unwrap().remove(&ask)),
                }
                // After any error: the piece itself may still be on its way.
                while let Err(error) = hub
                    .replace_reply(&target, Reply::refused(GONE).body(target.id()))
                    .await
                {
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
        });
    }
}
