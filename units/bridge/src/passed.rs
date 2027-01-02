//! What an override did to a note that waits here ([`ways`]), as the loop of its
//! seat sees it: a `deliver` lets one note past a hold or a spent login, a
//! `drop` or a `move` ends its wait here, and a `moved` note brings the first
//! note of another seat. Each note's document says so. It is read as the note
//! comes and again at each beat, so a way needs no word to the seat's bridge.
use super::*;
use kit::Check;
use std::collections::BTreeSet;

/// Why a note waits whose document cannot be read.
pub(super) const NOTE_UNREAD: &str = "its document cannot be read, and only a drop gets past it";

/// In a note's document: its seat gave it up, with no turn and no override (`at`, `why`).
/// That is final, whatever seat the rules make of its addressee later. The contract's `end`
/// has no such kind.
pub(super) const GIVEN_UP: &str = "given_up";

/// Why every seat is held while the rules are not to be read.
pub(super) const UNREAD: &str = "the rules could not be read";

/// What the documents of a seat's waiting notes last said, by the notes' ids.
#[derive(Default)]
pub(super) struct Known {
    // The current pass owns a fixed set of note ids. Keep deliveries in
    // pending until that pass finishes, even if the beat interrupts a read.
    sweep: Option<BTreeSet<String>>,
    over: BTreeSet<String>,
    at: BTreeMap<String, u64>,
    delivers: BTreeSet<String>,
    /// Moved to another seat, which has not started its turn yet.
    away: BTreeSet<String>,
    unread: BTreeSet<String>,
    /// A seat gave it up, and nobody takes it any more ([`GIVEN_UP`]).
    given_up: BTreeSet<String>,
    /// The place of the `moved` note that brought each note that came by one.
    moved: BTreeMap<String, kit::Place>,
    /// Why a note's last try started no turn, where nobody else says so.
    why: BTreeMap<String, String>,
}

/// Whether a note's document is of the note `id` and by its contract.
pub(super) fn readable(bus: &Bus, id: &str, value: &Value) -> bool {
    bus.check("doc.bridge.note.v1", value).is_ok() && value["note"] == id
}

impl Known {
    pub fn read(&mut self, bus: &Bus, name: &str, id: &str, doc: Option<&Doc>) {
        self.over.remove(id);
        self.at.remove(id);
        self.delivers.remove(id);
        self.away.remove(id);
        self.unread.remove(id);
        self.given_up.remove(id);
        let Some(doc) = doc else {
            return;
        };
        self.at.insert(id.into(), doc.revision.0);
        if !readable(bus, id, &doc.value) {
            self.unread.insert(id.into());
        } else if doc.value.get(GIVEN_UP).is_some() {
            self.given_up.insert(id.into());
        } else if !ways::ours(name, &doc.value["seat"]) {
            self.away.insert(id.into());
        } else if ways::delivers(&doc.value) {
            self.delivers.insert(id.into());
        }
    }

    pub fn delivers(&self, msg: &Message) -> bool {
        self.delivers.contains(&msg.env.id)
    }

    /// No turn of this seat can take it now, whatever holds there are.
    pub fn stays(&self, msg: &Message) -> bool {
        self.away.contains(&msg.env.id) || self.unread.contains(&msg.env.id)
    }

    /// The cause of [`Self::because`] is over.
    pub fn forget_why(&mut self, id: &str) {
        self.why.remove(id);
    }

    /// The same, or its last look here said why not.
    pub fn stuck(&self, msg: &Message) -> bool {
        self.stays(msg) || self.why.contains_key(&msg.env.id)
    }

    /// Its document cannot be read. It is still this seat's as far as anybody knows.
    pub fn unread(&self, msg: &Message) -> bool {
        self.unread.contains(&msg.env.id)
    }

    pub fn given_up(&self, msg: &Message) -> bool {
        self.given_up.contains(&msg.env.id)
    }

    pub fn away(&self, msg: &Message) -> bool {
        self.away.contains(&msg.env.id)
    }

    pub fn because(&mut self, id: &str, why: String) {
        self.why.insert(id.into(), why);
    }

    /// Forget what is not in `ids`, the notes that are held here.
    fn keep(&mut self, ids: &BTreeSet<String>) {
        self.at.retain(|id, _| ids.contains(id));
        self.why.retain(|id, _| ids.contains(id));
        self.moved.retain(|id, _| ids.contains(id));
        for set in [
            &mut self.delivers,
            &mut self.away,
            &mut self.unread,
            &mut self.given_up,
        ] {
            set.retain(|id| ids.contains(id));
        }
    }
}

fn id_of(d: &Delivery) -> Option<&str> {
    d.message.as_ref().ok().map(|m| m.env.id.as_str())
}

/// A delivery for `name`, with the place of its `moved` note where it came by
/// one: the first note itself then stands in it, as the hub holds it, and the
/// `moved` note is what is acknowledged. None: it is settled.
pub(super) async fn arrived(
    bus: &Bus,
    name: &str,
    known: &Known,
    d: Delivery,
) -> Result<Option<(Delivery, Option<kit::Place>)>> {
    let Some(msg) = d
        .message
        .as_ref()
        .ok()
        .filter(|m| m.env.kind == ways::MOVED)
    else {
        return Ok(Some((d, None)));
    };
    let Some(first) = msg.env.about.as_ref().and_then(|a| a.note.clone()) else {
        d.term().await?;
        return Ok(None);
    };
    let place = d.place().clone();
    if known.moved.get(&first) != Some(&place) {
        // The document alone says whose the note is: a later move, a drop or a
        // turn leaves this one nothing to do.
        let doc = bus.hub.doc_get(&dispatch::note_key(&first)).await?;
        let ours = doc.filter(|doc| {
            readable(bus, &first, &doc.value) && ways::ours(name, &doc.value["seat"])
        });
        let end = ours.as_ref().map(|doc| &doc.value["end"]);
        if end.is_none_or(|end| !end.is_null()) {
            if end.is_some_and(|end| end["kind"] == "drop" && end.get("cleared").is_some()) {
                state_drop(bus, name, &first, msg).await?;
            }
            d.ack().await?;
            return Ok(None);
        }
    }
    let found = bus.hub.fetch(&first).await?;
    let Some(note) = found.filter(|m| m.env.kind.starts_with("note.")) else {
        tracing::warn!(
            "{first}, moved to {name}, is gone from the hub: \
             `hgl-ai bridge override drop {first}` gives it up"
        );
        d.term().await?;
        return Ok(None);
    };
    let (subject, delivered) = (d.subject.clone(), d.delivered);
    let d = Delivery::new(subject, Ok(note), delivered, d.into_acker());
    Ok(Some((d, Some(place))))
}

/// State the drop of the moved note `first` at the clearing of `name`, or of its
/// topic for the note's task: a bridge can have stopped between the two. `word` is
/// the `moved` note, which has the task too: the hub may hold `first` no longer.
async fn state_drop(bus: &Bus, name: &str, first: &str, word: &Message) -> Result<()> {
    let msg = bus.hub.fetch(first).await?;
    let topic = if seat::is_bound(name) {
        None
    } else {
        topics::name(name, msg.as_ref().unwrap_or(word))?
    };
    let name = topic.as_deref().unwrap_or(name);
    match &msg {
        Some(msg) => completion::dropped(bus, name, msg).await,
        None => completion::dropped_gone(bus, name, first, word).await,
    }
}

impl Known {
    /// Note how a delivery that is new here came.
    pub fn came(&mut self, d: &Delivery, moved: Option<kit::Place>) {
        if let (Some(id), Some(place)) = (id_of(d), moved) {
            self.moved.insert(id.into(), place);
        }
    }

    /// The sequence at which the hub still holds what brought `d` here: the note
    /// itself, or the `moved` note that it came by. Read after an inbox was opened,
    /// one that is there was there at the opening.
    pub fn stored(
        &self,
        bus: &Bus,
        d: &Delivery,
    ) -> futures::future::BoxFuture<'static, Result<Option<u64>>> {
        let source = id_of(d).map(|id| {
            (
                id.to_owned(),
                self.moved.get(id).unwrap_or_else(|| d.place()).clone(),
            )
        });
        let hub = bus.hub.clone();
        Box::pin(async move {
            let Some((id, place)) = source else {
                return Ok(None);
            };
            // A stream that was made again can have another record there.
            let found = hub.read_at(&place).await?.filter(|m| {
                let of = m.env.about.as_ref().and_then(|a| a.note.as_deref());
                m.env.id == id || (m.env.kind == ways::MOVED && of == Some(id.as_str()))
            });
            Ok(found.map(|_| place.seq))
        })
    }

    /// The note of `held` came again: by its own redelivery, which replaces the
    /// handle, or by another way, as a note that was moved away and back. One
    /// message on the hub is enough to keep it, so the other is settled: two
    /// that replaced each other would come again for ever.
    pub async fn again(
        &mut self,
        held: &mut Delivery,
        d: Delivery,
        moved: Option<kit::Place>,
    ) -> Result<()> {
        let id = id_of(held).context("no note")?.to_owned();
        let was = self.moved.get(&id).cloned();
        if was == moved {
            // Dropped, the old handle would have the hub give the note again at once.
            std::mem::replace(held, d).into_acker().superseded();
        } else if was.is_none() {
            d.ack().await?;
        } else {
            let old = std::mem::replace(held, d);
            match moved {
                Some(place) => self.moved.insert(id, place),
                None => self.moved.remove(&id),
            };
            old.ack().await?;
        }
        Ok(())
    }

    /// Read the documents of the notes that wait again. The ones that were dropped,
    /// or that another seat has a turn for, wait here no longer: they are taken out
    /// of `pending` for the caller to settle. `held` are the other notes that the
    /// seat has.
    pub async fn look(
        &mut self,
        bus: &Bus,
        name: &str,
        pending: &mut VecDeque<Delivery>,
        held: impl Iterator<Item = &Delivery>,
    ) -> Result<Vec<Delivery>> {
        let mut held_ids: BTreeSet<_> = held.filter_map(id_of).map(str::to_owned).collect();
        let ids: BTreeSet<_> = pending
            .iter()
            .filter_map(id_of)
            .map(str::to_owned)
            .collect();
        let remaining = self.sweep.get_or_insert_with(|| ids.clone());
        remaining.retain(|id| ids.contains(id));
        while let Some(id) = self.sweep.as_ref().and_then(|s| s.first()).cloned() {
            let doc = bus.hub.doc_get(&dispatch::note_key(&id)).await?;
            self.read(bus, name, &id, doc.as_ref());
            self.sweep.as_mut().unwrap().remove(&id);
            if !self.unread.contains(&id)
                && doc.is_some_and(|doc| {
                    doc.value.get("end").is_some_and(|end| {
                        self.away.contains(&id)
                            || (end["kind"] == "drop" && end.get("cleared").is_none())
                    })
                })
            {
                self.over.insert(id);
            }
        }
        self.sweep = None;
        let over = std::mem::take(&mut self.over);
        let mut gone = Vec::new();
        let mut i = 0;
        while let Some(d) = pending.get(i) {
            if id_of(d).is_some_and(|id| over.contains(id)) {
                gone.extend(pending.remove(i));
            } else {
                i += 1;
            }
        }
        held_ids.extend(ids);
        self.keep(&held_ids);
        Ok(gone)
    }

    /// Read again the documents that had a `deliver`, as a pass that would act on
    /// one begins: a move or a drop since the last beat refused it.
    pub async fn confirm(&mut self, bus: &Bus, name: &str) -> Result<()> {
        for id in self.delivers.clone() {
            let doc = bus.hub.doc_get(&dispatch::note_key(&id)).await?;
            self.read(bus, name, &id, doc.as_ref());
        }
        Ok(())
    }

    /// The bridge answered stopped: no `deliver` starts a turn in this boot.
    pub async fn refuse(&mut self, bus: &Bus) -> Result<()> {
        while let Some(id) = self.delivers.first().cloned() {
            let key = dispatch::note_key(&id);
            while let Some(doc) = bus.hub.doc_get(&key).await?
                && ways::delivers(&doc.value)
            {
                let mut next = doc.value;
                ways::settle(&mut next, "refused");
                match bus.put(&key, next, Some(doc.revision)).await {
                    Err(kit::HubError::Conflict { .. }) => continue,
                    other => {
                        self.at.insert(id.clone(), other?.0);
                    }
                }
            }
            self.delivers.remove(&id);
        }
        Ok(())
    }

    /// The notes that wait for a cause that needs somebody, each with its
    /// revision as an override takes it. `held` says why a note of a task waits.
    pub fn list(
        &self,
        name: &str,
        pending: &VecDeque<Delivery>,
        refusals: &refusals::Refusals,
        held: impl Fn(&Message) -> Option<String>,
    ) -> Vec<String> {
        let mut rows: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for msg in pending.iter().filter_map(|d| d.message.as_ref().ok()) {
            let id = &msg.env.id;
            if self.away.contains(id) {
                continue;
            }
            let why = if self.unread.contains(id) {
                Some(NOTE_UNREAD.into())
            } else {
                held(msg)
                    .or_else(|| self.why.get(id).cloned())
                    .or_else(|| refusals.of(id))
            };
            if let Some(why) = why {
                let at = self.at.get(id).map_or("none".into(), u64::to_string);
                rows.entry(why).or_default().push(format!("{id} --at {at}"));
            }
        }
        let row = |(why, notes): (String, Vec<_>)| format!("{name}: {why}: {}", notes.join(", "));
        rows.into_iter().map(row).collect()
    }
}

/// Why no turn of the seat may start for a note of `task`, for a person.
pub(super) fn held_back(
    state: &RunState,
    cfg: &SeatConfig,
    task: &Value,
    now: Time,
) -> Option<String> {
    if state.stopped {
        return Some("stopped until its host restarts".into());
    }
    if state.invalid {
        return Some(UNREAD.into());
    }
    if let Some(why) = state.places.bars(&cfg.name) {
        return Some(why);
    }
    if let Some(hold) = state.holding(cfg, task) {
        return Some(format!("held by hold {} ({})", hold.id, hold.reason));
    }
    match state.barred(cfg, task, now)? {
        accounts::Bar::Unread => None,
        accounts::Bar::Spent(why) | accounts::Bar::Not(why) => Some(why),
    }
}

/// For health: the notes that are kept back here, as last looked at, and the seats
/// that their documents hold. For the way past those: the turns that run here.
#[derive(Clone, Default)]
pub(super) struct Waiting(
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<seat::Unread>>>,
    Arc<Mutex<Runs>>,
    /// Held by the seat loop while it starts turns, until it has listed them.
    Arc<tokio::sync::Mutex<()>>,
    Arc<std::sync::atomic::AtomicUsize>,
);

/// The seats whose turns run: a topic by its record, any other by its name.
#[derive(Default)]
struct Runs {
    names: BTreeSet<String>,
    topics: Vec<Document>,
}

impl Waiting {
    pub fn set(&self, rows: Vec<String>) {
        *self.0.lock().unwrap() = rows;
    }

    /// The seat loop starts turns: nobody asks what runs until it has listed them.
    pub async fn pass(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.3.clone().lock_owned().await
    }

    /// Whether a turn of the seat `name` runs. Ask it after the read of a document that
    /// cannot be read: a turn starts by a write on one that can, so each that began before
    /// that read is listed once the loop's pass is over, and none begins after it.
    pub async fn runs(&self, bus: &Bus, name: &str) -> bool {
        let _pass = self.3.lock().await;
        let runs = self.2.lock().unwrap();
        let doc = bus.bound.open(name);
        runs.names.contains(name) || runs.topics.iter().any(|run| Arc::ptr_eq(run, &doc))
    }

    pub fn seat_count(&self) -> usize {
        self.4.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn check_seats(&self, host: &str) -> Check {
        seat::health(&self.1.lock().unwrap(), host)
    }

    pub fn check(&self) -> Check {
        let rows = self.0.lock().unwrap();
        if rows.is_empty() {
            return Check::ok("notes", "none is kept back");
        }
        Check::warn(
            "notes",
            rows.join("; "),
            "end the cause, or take one note past it: `hgl-ai bridge override \
             deliver|move|drop NOTE --at REVISION --reason REASON`. Where a reply of a \
             build or a test is not proven, `hgl-ai bridge status` names the command that ends \
             its wait. The wait for a helper's report ends by itself after `helper_report_s`",
        )
    }
}

impl Bridge {
    /// Look at the notes that are kept back, for health.
    pub(super) async fn list_waiting(&mut self) {
        let seats = self
            .bound
            .values()
            .filter(|seat| seat.worker_here(&self.opts.host))
            .count();
        self.waiting.4.store(
            self.seats.len() + self.desks_elsewhere().len() + seats,
            std::sync::atomic::Ordering::Relaxed,
        );
        let docs: Vec<_> = (self.seats.values())
            .map(|seat| (seat.cfg.clone(), seat.doc.clone()))
            .collect();
        let mut due = BTreeMap::new();
        for (cfg, doc) in docs {
            let doc = doc.lock().await;
            let of = gather::Due::of(&cfg.role, &self.state.rules, &doc.value);
            due.insert(cfg.name, of);
        }
        let (state, now) = (&self.state, self.bus.hub.clock().now());
        let refusals = &self.bus.bound.refusals;
        let pending = (self.seats.values().flat_map(|seat| &seat.pending))
            .chain(self.bound.values().flat_map(|bound| &bound.pending));
        refusals.keep(&pending.filter_map(id_of).collect());
        let mut rows = Vec::new();
        for (name, seat) in &self.seats {
            rows.extend(seat.known.list(name, &seat.pending, refusals, |msg| {
                // It waits for its tick, whatever else there is.
                if due.get(name).is_some_and(|due| due.waits(msg)) {
                    return None;
                }
                if deputy::is(&seat.cfg) && !state.stopped && !state.invalid {
                    return seat.desk.why(&msg.env.id);
                }
                let task = dispatch::task(msg);
                let own = held_back(state, &seat.cfg, &task, now);
                own.or_else(|| seat.barred(state)).or_else(|| {
                    // A hold can cover the note's topic alone. Its binding is the seat's.
                    let topic = topics::name(name, msg).ok()??;
                    let cfg = SeatConfig {
                        name: topic.clone(),
                        ..seat.cfg.clone()
                    };
                    let why = held_back(state, &cfg, &task, now)?;
                    Some(format!("{topic} is {why}"))
                })
            }));
        }
        for bound in self.bound.values() {
            rows.extend(bound.list_waiting(state, refusals, now));
        }
        self.waiting.set(rows);
    }

    /// Tell health which seats their documents hold.
    pub(super) fn list_unread(&self) {
        let mut rows: BTreeMap<&String, &seat::Unread> = self.state.unread.iter().collect();
        for (name, seat) in &self.seats {
            rows.extend(seat.held.as_ref().map(|u| (name, u)));
            rows.extend(seat.unread.iter());
        }
        for (name, bound) in &self.bound {
            rows.extend(bound.unread.as_ref().map(|u| (name, u)));
        }
        *self.waiting.1.lock().unwrap() = rows.into_values().cloned().collect();
        self.list_runs();
    }

    fn list_runs(&self) {
        let mut runs = Runs::default();
        for (name, seat) in self.seats.iter().filter(|(_, seat)| seat.done.is_none()) {
            let Some(run) = &seat.running else {
                continue;
            };
            match &run.topic {
                Some(topic) => runs.topics.push(topic.clone()),
                None => {
                    runs.names.insert(name.clone());
                }
            }
        }
        let bound = self.bound.iter().filter(|(_, bound)| bound.runs());
        runs.names.extend(bound.map(|(name, _)| name.clone()));
        *self.waiting.2.lock().unwrap() = runs;
        self.update_offer();
    }
}
