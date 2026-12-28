//! The hub keeps the last reply on each subject for the age of its stream, so pieces of
//! artifacts would fill it (hgl-ai#3940). A short answer takes the place of a piece once
//! its asker has it, or once the asker's wait and a grace period have ended.
//!
//! What is still to be freed is held in memory, so a piece costs no document
//! (hgl-ai#6604). One document of the host has the pieces that wait for longer than
//! [`SAVE_EVERY`], and all of them once the builder stops: its successor frees those.
use hgl_ai_kit::{
    Hub, HubError, Message, Reply, State, Time,
    hub::{self, ReplyTarget},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};

const GONE: &str = "this piece was taken, or its asker's wait has ended: ask with a new id";
const LATE: &str = "late: received after its until";
/// A builder that is killed leaves at most the pieces of two such periods unsaved.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// What fits in a document with room to spare. The rest goes with the stream's age.
const MOST_SAVED: usize = 1000;

type Bus = Arc<dyn Hub>;
/// By reply subject.
type Saved = BTreeMap<String, Piece>;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Piece {
    sender: String,
    until: Time,
    target: ReplyTarget,
}

struct Kept {
    piece: Piece,
    since: Time,
    /// The end of the asker's wait; `None` once the piece is to be freed.
    end: watch::Sender<Option<Time>>,
}

#[derive(Default)]
struct Pieces {
    /// By reply subject, until the hub has the short answer.
    kept: HashMap<String, Kept>,
    saving: bool,
}

/// What this process has put into the document.
#[derive(Default)]
struct Own {
    pieces: Saved,
    closed: bool,
}

#[derive(Clone)]
pub(crate) struct Replies {
    document: String,
    waits: crate::waits::Live,
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
    pieces: Arc<Mutex<Pieces>>,
    own: Arc<tokio::sync::Mutex<Own>>,
    /// Counts the pieces that made room.
    pub(crate) freed: Arc<watch::Sender<u64>>,
}

impl Replies {
    pub(crate) fn new(
        host: &str,
        waits: crate::waits::Live,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        use futures::FutureExt;
        Self {
            document: format!("doc.builder.pieces.{host}"),
            waits,
            shutdown: shutdown.boxed().shared(),
            pieces: Default::default(),
            own: Default::default(),
            freed: Default::default(),
        }
    }

    /// Answer `request`. For a piece, nothing but the reply itself is awaited. The first
    /// answer to a request for one stays: another delivery may find the file removed, and
    /// data that arrives after its short answer must not take the place of that.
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
        if let Some(taken) = request.body["taken"].as_str() {
            for kept in self.pieces.lock().unwrap().kept.values() {
                if kept.piece.sender == request.env.sender && kept.piece.target.id() == taken {
                    kept.end.send_replace(None);
                }
            }
        }
        if reply.state == State::Done
            && let Some(until) = request.env.until
        {
            let now = hub.clock().now();
            let data = reply.value.as_ref().is_some_and(|v| v["data"].is_string());
            if until <= now {
                reply = Reply::refused(LATE);
            } else if data {
                let piece = Piece {
                    sender: request.env.sender.clone(),
                    until,
                    target: request.reply_target()?,
                };
                // Before it is sent: the hub may have a piece whose sending failed.
                if !self.keep(hub, piece, now) {
                    reply = Reply::refused(GONE);
                }
            }
        }
        hub.answer_if_empty(request, reply.body(id)).await
    }

    /// Free `piece` in its time. `false`: one on its subject is being freed just now, and
    /// that short answer could still replace this one.
    fn keep(&self, hub: &Bus, piece: Piece, since: Time) -> bool {
        let target = piece.target.clone();
        let mut pieces = self.pieces.lock().unwrap();
        if let Some(kept) = pieces.kept.get_mut(target.subject()) {
            // Delivered again, or asked again with a longer wait.
            let end = *kept.end.borrow();
            if end.is_some_and(|end| piece.until > end) {
                kept.end.send_replace(Some(piece.until));
                kept.piece = piece;
            }
            return end.is_some();
        }
        let (end, ends) = watch::channel(Some(piece.until));
        let kept = Kept { piece, since, end };
        pieces.kept.insert(target.subject().to_owned(), kept);
        let save = !std::mem::replace(&mut pieces.saving, true);
        drop(pieces);
        let (replies, own_hub) = (self.clone(), hub.clone());
        self.until_shutdown(async move {
            let subject = target.subject();
            replies.over(own_hub.as_ref(), subject, ends).await;
            replies.free(own_hub.as_ref(), &target).await;
            replies.pieces.lock().unwrap().kept.remove(subject);
        });
        if save {
            let (replies, hub) = (self.clone(), hub.clone());
            self.until_shutdown(async move { replies.save_on(hub.as_ref()).await });
        }
        true
    }

    fn until_shutdown(&self, work: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = shutdown => {}
                () = work => {}
            }
        })
    }

    /// Returns once the piece on `subject` was taken, or its time is over.
    async fn over(&self, hub: &dyn Hub, subject: &str, mut ends: watch::Receiver<Option<Time>>) {
        let clock = hub.clock();
        let mut waits = self.waits.changes();
        loop {
            let grace = waits.borrow_and_update().in_force.reply_kept;
            let Some(until) = *ends.borrow_and_update() else {
                return;
            };
            tokio::select! {
                changed = ends.changed() => changed.expect("only its own job removes a piece"),
                changed = waits.changed() => changed.expect("the sender lives in self"),
                () = clock.until(until + grace) => {
                    let pieces = self.pieces.lock().unwrap();
                    // Unless its wait was made longer just now.
                    pieces.kept[subject].end.send_if_modified(|end| {
                        let over = *end == Some(until);
                        if over {
                            *end = None;
                        }
                        over
                    });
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
            self.pause(hub).await;
        }
    }

    async fn pause(&self, hub: &dyn Hub) {
        let clock = hub.clock();
        self.waits.pause(clock.as_ref(), |w| w.result_retry).await;
    }

    /// Keep the document up to date while there is a piece to free.
    async fn save_on(&self, hub: &dyn Hub) {
        let clock = hub.clock();
        loop {
            clock.until(clock.now() + SAVE_EVERY).await;
            if let Err(error) = self.save(hub, false).await {
                tracing::warn!(%error, "cannot yet save which pieces are to be freed");
            }
            let own = self.own.lock().await;
            let mut pieces = self.pieces.lock().unwrap();
            if own.closed || (own.pieces.is_empty() && pieces.kept.is_empty()) {
                pieces.saving = false;
                return;
            }
        }
    }

    /// Save the pieces that have waited for a while, or with `last` all of them.
    async fn save(&self, hub: &dyn Hub, last: bool) -> hub::Result<()> {
        let mut own = self.own.lock().await;
        if own.closed {
            return Ok(());
        }
        let old = hub.clock().now() - SAVE_EVERY;
        let now: Saved = {
            let pieces = self.pieces.lock().unwrap();
            let waiting = pieces.kept.iter().filter(|(_, k)| last || k.since <= old);
            let saved = waiting.map(|(subject, k)| (subject.clone(), k.piece.clone()));
            saved.take(MOST_SAVED).collect()
        };
        while now != own.pieces {
            let doc = hub.doc_get(&self.document).await?;
            // Another process of this host may have pieces of its own there.
            let mut all = doc
                .as_ref()
                .map_or_else(Saved::new, |d| self.read(&d.value));
            all.retain(|subject, _| !own.pieces.contains_key(subject));
            all.extend(now.clone());
            let value = serde_json::to_value(all).expect("the pieces are JSON");
            let written = match doc {
                Some(doc) => hub.doc_update(&self.document, value, doc.revision).await,
                None => hub.doc_create(&self.document, value).await,
            };
            match written {
                Ok(_) => own.pieces = now.clone(),
                Err(HubError::Conflict { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        own.closed = last;
        Ok(())
    }

    fn read(&self, value: &serde_json::Value) -> Saved {
        Saved::deserialize(value).unwrap_or_else(|error| {
            tracing::warn!(%error, name = %self.document, "cannot read which pieces are to be freed");
            Saved::new()
        })
    }

    /// Leave the pieces to the next builder of this host. After the last answer.
    pub(crate) async fn close(&self, hub: &dyn Hub) {
        if let Err(error) = self.save(hub, true).await {
            tracing::warn!(%error, "some pieces stay on the hub for the age of its stream");
        }
    }

    /// Free what an earlier builder of this host has left. Its task ends once that is
    /// taken over; a piece named as taken before that goes at its time.
    pub(crate) fn resume(&self, hub: Bus) -> JoinHandle<()> {
        let replies = self.clone();
        self.until_shutdown(async move {
            // No save of this process comes between the reading and the taking over.
            let (mut own, saved) = loop {
                let own = replies.own.lock().await;
                match hub.doc_get(&replies.document).await {
                    Ok(None) => return,
                    Ok(Some(doc)) => break (own, replies.read(&doc.value)),
                    Err(error) => {
                        tracing::warn!(%error, "cannot yet read which pieces are to be freed");
                    }
                }
                drop(own);
                replies.pause(hub.as_ref()).await;
            };
            let old = hub.clock().now() - SAVE_EVERY;
            for (subject, piece) in saved {
                replies.keep(&hub, piece.clone(), old);
                own.pieces.insert(subject, piece);
            }
        })
    }
}
