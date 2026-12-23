//! A reply with a piece of an artifact is large, and the hub keeps each reply for the age
//! of its stream. The hub keeps one message on a reply subject, so a short second answer
//! takes the first one's place there (hgl-ai#3940). It is sent once the asker says that it
//! has the piece (`taken`), and else once the asker's wait has ended.
use super::*;
use hgl_ai_kit::Time;

const GONE: &str = "this piece was taken, or its asker's wait has ended: ask with a new id";

struct Piece {
    hub: Bus,
    request: Message,
    /// Where the asker's own wait ends.
    until: Time,
    taken: bool,
}

#[derive(Default)]
struct Pieces {
    by_id: HashMap<String, Piece>,
    /// A task looks after them. It ends when none is left.
    swept: bool,
}

#[derive(Default)]
pub(super) struct Replies {
    pieces: Mutex<Pieces>,
    changed: tokio::sync::Notify,
    /// How many were freed.
    pub(super) freed: tokio::sync::watch::Sender<u64>,
}

impl Worker {
    /// Before the request `m` for a piece is answered: free the one that it says was
    /// taken, and remember this one.
    pub(super) fn piece_asked(&self, h: &Bus, m: &Message) {
        let mut pieces = self.replies.pieces.lock().unwrap();
        if let Some(last) = m.body["taken"].as_str()
            && let Some(piece) = pieces.by_id.get_mut(last)
            // Nobody frees what another asker still waits for.
            && piece.request.env.sender == m.env.sender
        {
            piece.taken = true;
            self.replies.changed.notify_one();
        }
        // Without them there is no reply, or no end of the wait for it.
        if let (Some(until), Some(_)) = (m.env.until, &m.env.reply) {
            let piece = Piece {
                hub: h.clone(),
                request: m.clone(),
                until,
                taken: false,
            };
            pieces.by_id.insert(m.env.id.clone(), piece);
            if !std::mem::replace(&mut pieces.swept, true) {
                tokio::spawn(sweep(self.clone(), h.clock()));
            }
        }
    }
}

async fn sweep(worker: Worker, clock: Arc<dyn hgl_ai_kit::Clock>) {
    let (replies, waits) = (&worker.replies, &worker.lane.cfg.waits);
    let mut shown = waits.changes();
    loop {
        let after = shown.borrow_and_update().in_force.reply_kept;
        let (due, next) = {
            let mut pieces = replies.pieces.lock().unwrap();
            let now = clock.now();
            let end = |p: &Piece| p.until + after;
            let due = pieces.by_id.values().find(|p| p.taken || end(p) <= now);
            let due = due.map(|p| (p.hub.clone(), p.request.clone()));
            let next = pieces.by_id.values().map(end).min();
            if next.is_none() {
                pieces.swept = false;
                return;
            }
            (due, next.unwrap())
        };
        let Some((hub, request)) = due else {
            tokio::select! {
                () = clock.until(next) => {}
                () = replies.changed.notified() => {}
                changed = shown.changed() => changed.expect("the worker has the sender"),
            }
            continue;
        };
        let id = &request.env.id;
        match hub.answer(&request, Reply::refused(GONE).body(id)).await {
            // The hub is full or away. The piece stays there until it takes this.
            Err(error @ HubError::Unreachable { .. }) => {
                tracing::warn!(%id, %error, "a taken reply stays on the hub until the next try");
                worker.result_pause(hub.as_ref()).await;
                continue;
            }
            Err(error) => tracing::warn!(%id, %error, "a taken reply stays for its age"),
            Ok(()) => replies.freed.send_modify(|n| *n += 1),
        }
        replies.pieces.lock().unwrap().by_id.remove(id);
    }
}
