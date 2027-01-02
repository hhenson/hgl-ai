//! A control seat's topics. A note that names a task runs in that task's own
//! session, with a document and bindings shaped as a worker's. The seat still
//! runs one turn at a time, and its lease decides who starts it.
use super::*;
use bindings::list;
use kit::hub::Seat;

/// What became of a note that names a task.
pub(super) enum Taken {
    Started,
    /// It waits. The loop looks at the next note.
    Waits,
    /// It is acknowledged and out of the queue.
    Over,
}

/// Why the notes of a topic wait, as one admission pass found it: the notes behind the
/// first are judged by it, with no read of the topic, the rules or the seat of their
/// own. A note that it does not hold is looked at in full, as the first was.
pub(super) struct Stays {
    value: Value,
    /// Held, or its login barred: only a note that a `deliver` names passes.
    kept: bool,
}

impl Stays {
    /// Whether `msg` waits as well. A reply or a closure can end a wait, so neither
    /// is judged here.
    pub fn holds(&self, by: &Senders, own: &Value, msg: &Message, passes: bool) -> bool {
        !held::reply(msg)
            && ((self.kept && !passes)
                || (dispatch::waits(by, &self.value, msg) && !dispatch::replies_to(by, own, msg)))
    }
}

/// The topic that a note opens or continues. None: it names no task.
pub(super) fn name(seat: &str, msg: &Message) -> Result<Option<String>> {
    let topic = match msg.env.recipient() {
        // One of another seat's topics came here by a move, for its task.
        Some(Seat::Topic { name, repo, issue }) if name == seat => {
            Seat::Topic { name, repo, issue }
        }
        _ => {
            let task = dispatch::task(msg);
            let (Some(repo), Some(issue)) = (task["repo"].as_str(), task["issue"].as_u64()) else {
                return Ok(None);
            };
            Seat::Topic {
                name: seat.into(),
                repo: repo.into(),
                issue,
            }
        }
    };
    Ok(Some(seat::key(&topic)?))
}

/// Whether each topic that the document of the control seat `control` lists is its own.
/// A start ends the turn of each as cut short, so another seat's must never be opened.
pub(super) fn own(control: &str, value: &Value) -> bool {
    list(value, "topics").iter().all(|topic| {
        serde_json::from_value::<Seat>(topic.clone()).is_ok_and(|seat| {
            matches!(&seat, Seat::Topic { name, .. } if name == control) && seat::key(&seat).is_ok()
        })
    })
}

/// The task's life that the binding of its implementor names, and whether that
/// worker's task still goes on. None: the first life, or no implementor is bound.
async fn task_life(bus: &Bus, topic: &Seat) -> Result<Option<(u64, bool)>> {
    let Seat::Topic { repo, issue, .. } = topic else {
        return Ok(None);
    };
    implementors_life(bus, repo, *issue).await
}

/// The same for the task `repo`#`issue`, whichever seat names it.
pub(super) async fn implementors_life(
    bus: &Bus,
    repo: &str,
    issue: u64,
) -> Result<Option<(u64, bool)>> {
    let worker = Seat::Worker {
        role: "impl".into(),
        repo: repo.into(),
        issue,
    };
    let Some(doc) = bound::readable(bus, &seat::key(&worker)?).await? else {
        return Ok(None);
    };
    let goes_on = doc.value["cleared"] != true && doc.value.get("ended").is_none();
    Ok(bindings::task_life(&doc.value).map(|life| (life, goes_on)))
}

/// Whether the note at `seq` opens the cleared topic again, for the task's `life`.
/// One from before the closure is of the life that ended.
fn opens(value: &Value, life: u64, seq: u64) -> bool {
    Some(life) > value["life"].as_u64() && Some(seq) > value["ended"]["seq"].as_u64()
}

/// The clearing that ended the life of the note at `seq`, where the topic was opened
/// again since.
fn outlived(value: &Value, seq: u64) -> Option<u64> {
    let before = &value["before"];
    (Some(seq) <= before["seq"].as_u64())
        .then(|| before["revision"].as_u64())
        .flatten()
}

/// Whether the topic's binding in force is of the place that `row` binds the seat to.
fn bound_as(value: &Value, row: &Value) -> bool {
    let bound = bindings::in_force(value);
    bound.is_some_and(|bound| place::same(bound, row))
}

/// Bind the topic as the control seat's row has it now. None: it is so already.
/// `life`: the task's, where it is known. A cleared topic starts a later one anew.
/// `cut`: what became of the turn that the document shows, whose bridge is gone.
fn follow(
    value: &Value,
    topic: &Seat,
    cfg: &SeatConfig,
    rules: u64,
    life: Option<u64>,
    cut: Option<&work::Cut>,
    now: Time,
) -> Result<Option<Value>> {
    let row = &cfg.binding;
    let later = life.filter(|life| Some(*life) > value["life"].as_u64());
    let again = later.is_some() && value["cleared"] == true;
    if later.is_none() && bound_as(value, row) && value.get("turn").is_none() {
        return Ok(None);
    }
    let mut next = if value.is_null() {
        let task = seat::task(topic);
        json!({"seat":topic,"repo":task["repo"],"issue":task["issue"],"bindings":[],"turns":[]})
    } else {
        value.clone()
    };
    if next.get("turn").is_some() {
        // This host holds the seat's lease, so the turn's bridge is gone.
        match cut.context("an unsettled turn")? {
            work::Cut::Admitted(turn) => {
                next["turn"] = turn.clone();
                replies::commit(&seat::document(&seat::key(topic)?), &mut next);
                next = work::ended(&next, &TurnOut::failed("restart"), None, true, now)?;
            }
            work::Cut::Not => {
                give_back::take(&mut next)?;
            }
        }
    }
    if let Some(life) = later {
        next["life"] = json!(life);
    }
    if again {
        // A note from before this closure can still wait, and is of no later life.
        next["before"] = json!({"seq":value["ended"]["seq"],
            "revision":value["cleared_by"]["revision"]});
        bindings::reopen(&mut next)?;
    } else if bound_as(&next, row) {
        return Ok(Some(next));
    }
    let mut binding = json!({"number":bindings::next_number(&next),"host":row["host"],
        "account":row["account"],"model":row["model"],"rules":{"revision":rules}});
    if again {
        binding["again"] = json!(true);
    }
    bindings::append(&mut next, binding)?;
    Ok(Some(next))
}

/// Mark the task's end where no last turn runs, and end what the topic
/// waited for. The clearing follows it.
fn close(value: &Value, msg: &Message, now: Time) -> Option<Value> {
    if value.get("ended").is_some() || value.get("turn").is_some() {
        return None;
    }
    let mut next = value.clone();
    dispatch::clear(&mut next, &dispatch::closed(value, msg));
    next["ended"] = json!({"seq":msg.place.seq,"ended_at":utc_stamp(now)});
    Some(next)
}

/// What became of the seat's own asks by a note.
#[derive(Debug, PartialEq)]
pub(super) enum Settled {
    /// Those that it ends are over.
    Done,
    /// Not known yet, or not the seat's to act on now.
    Later,
    /// The operator dropped the note, so it ends none.
    Dropped,
}

/// Whether the operator dropped the note, or moved it from `seat`, as its document
/// says now. A drop at a clearing is no such drop. One that was moved is `Later`,
/// whatever its end: the seat's next beat ends the wait that it answers there.
async fn overridden(bus: &Bus, seat: &str, msg: &Message) -> Result<Option<Settled>> {
    let id = &msg.env.id;
    let Some(note) = bus.hub.doc_get(&dispatch::note_key(id)).await? else {
        return Ok(None);
    };
    let (note, end) = (&note.value, &note.value["end"]);
    Ok(
        if !passed::readable(bus, id, note) || !ways::ours(seat, &note["seat"]) {
            Some(Settled::Later)
        } else {
            (end["kind"] == "drop" && end.get("cleared").is_none()).then_some(Settled::Dropped)
        },
    )
}

/// The bridge's own mark in a closure's document: the close of the task has begun
/// with the note, so no override drops it any more.
const CLOSES: &str = "closes";

pub(super) fn close_begun(note: &Value) -> bool {
    note[CLOSES] == true
}

/// Mark the closure `msg` at the revision at which nobody has dropped it: of a drop
/// and this, one write wins. `Done`: the close goes on.
async fn claim_close(bus: &Bus, seat: &str, msg: &Message) -> Result<Settled> {
    let key = dispatch::note_key(&msg.env.id);
    loop {
        // Read first: a change after it fails the write below.
        let old = bus.hub.doc_get(&key).await?;
        if let Some(over) = overridden(bus, seat, msg).await? {
            return Ok(over);
        }
        let (at, mut note) = match old {
            Some(old) => (Some(old.revision), old.value),
            None => {
                let to = ways::addressee(seat, msg)?;
                let note = json!({"seat":to,"note":msg.env.id,"seq":msg.place.seq});
                (None, note)
            }
        };
        if close_begun(&note) || note.get("end").is_some() {
            return Ok(Settled::Done);
        }
        note[CLOSES] = json!(true);
        bus.check("doc.bridge.note.v1", &note)?;
        match bus.put(&key, note, at).await {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => {
                other?;
                return Ok(Settled::Done);
            }
        }
    }
}

/// Retire the seat's own asks that the note closes or is proven to answer,
/// unless a send of one is being published. The caller holds the seat's record.
/// `closing`: the close of the topic follows, so the note is claimed for it first.
pub(super) async fn settle_parent(
    bus: &Bus,
    doc: &mut Record,
    msg: &Message,
    closing: bool,
) -> Result<Settled> {
    if let Some(over) = overridden(bus, seat::name_of(&doc.name), msg).await? {
        return Ok(over);
    }
    let journal = dispatch::journal(bus, &doc.name, &doc.value).await?;
    let mut scoped;
    let selectors = if work::closes(msg) {
        scoped = doc.value.clone();
        replies::scope_waits(bus, &mut scoped).await?;
        &scoped
    } else {
        &doc.value
    };
    if dispatch::publishing(&bus.senders, selectors, &journal, msg) {
        return Ok(Settled::Later);
    }
    let mut ids = dispatch::closed(selectors, msg);
    match replies::admit(bus, (&doc.name, &doc.value), None, msg).await? {
        Some(Some(found)) => {
            if let Some(ids) = ids.as_array_mut() {
                ids.push(found.ask["id"].clone());
            }
        }
        // The reply can still be proven. Its wait would stay for good otherwise.
        None if bus.bound.kin.awaits(&msg.env.id, false) => return Ok(Settled::Later),
        _ => {}
    }
    if closing {
        let claimed = claim_close(bus, seat::name_of(&doc.name), msg).await?;
        if claimed != Settled::Done {
            return Ok(claimed);
        }
    }
    let mut next = doc.value.clone();
    dispatch::clear(&mut next, &ids);
    if next != doc.value {
        doc.save(bus, next).await?;
    }
    Ok(Settled::Done)
}

/// The rules document, read once where a topic needs it.
async fn rules_doc<'a>(bus: &Bus, rules: &'a mut Option<Doc>) -> Result<&'a Doc> {
    if rules.is_none() {
        *rules = Some(bus.hub.doc_get(RULES).await?.context("no rules")?);
    }
    Ok(rules.as_ref().unwrap())
}

/// Put the topic whose document cannot be read, by `error`, with the held ones.
pub(super) fn hold(held: &mut BTreeMap<String, seat::Unread>, error: anyhow::Error) -> Result<()> {
    let unread = error.downcast::<seat::Unread>()?;
    if !seat::is_bound(&unread.name) {
        return Err(unread.into());
    }
    tracing::warn!("{} is held: {unread}", unread.name);
    held.insert(unread.name.clone(), unread);
    Ok(())
}

/// Finish a claim on a wait of the seat's own, from before its topics:
/// the note is proven, the topic keeps the snapshot, and then the seat's
/// row goes. Each write is made again after a restart until both are in.
async fn settle_claim(bus: &Bus, own: &Document, doc: &Document) -> Result<()> {
    let mut parent = bus.record(own).await?;
    let mut topic = doc.lock().await;
    seat::read(bus, &mut topic).await?;
    // A turn that is given back ended nothing here: the seat waits for that again, and only
    // once the topic says so can the note be open.
    if let Some(undo) = give_back::marked(&topic.value)? {
        if undo.parent.is_empty() {
            return Ok(());
        }
        let id = topic.value["turn"]["id"].clone();
        let mut next = parent.value.clone();
        give_back::wait_again(&mut next, &undo.parent);
        if next != parent.value {
            parent.save(bus, next).await?;
        }
        topic
            .amend(bus, &|value: &Value| {
                let mut next = value.clone();
                if value["turn"]["id"] == id {
                    give_back::parent_waits(&mut next);
                }
                Ok((next != *value).then_some(next))
            })
            .await?;
        return Ok(());
    }
    let claim = topic.value["turn"]["claim"].clone();
    if claim["source"] != parent.name.as_str() || !work::admitted(bus, &topic.value).await? {
        return Ok(());
    }
    let name = topic.name.clone();
    let id = topic.value["turn"]["id"].clone();
    topic
        .amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id {
                return Ok(None);
            }
            let mut next = value.clone();
            replies::commit(&name, &mut next);
            Ok((next != *value).then_some(next))
        })
        .await?;
    let mut next = parent.value.clone();
    dispatch::clear(&mut next, &json!([claim["match"]["id"]]));
    if next != parent.value {
        parent.save(bus, next).await?;
    }
    topic
        .amend(bus, &|value: &Value| {
            if value["turn"]["id"] != id {
                return Ok(None);
            }
            let mut next = value.clone();
            let turn = next["turn"].as_object_mut().context("no turn")?;
            Ok(turn.remove("claim").map(|_| next))
        })
        .await?;
    Ok(())
}

/// Write the topic's binding as [`follow`] has it, with what becomes of its turn. `own` and
/// `cfg`: the control seat's document and its row in the rules.
async fn settle_binding(
    bus: &Bus,
    (own, cfg): (&Document, &SeatConfig),
    doc: &Document,
    topic: &Seat,
    rules: &Doc,
    life: Option<u64>,
) -> Result<()> {
    let now = bus.hub.clock().now();
    loop {
        // At each try: what the turn took of the control seat goes back by the revision that
        // is settled here, and a stop can have marked it since the last look.
        settle_claim(bus, own, doc).await?;
        let value = {
            let mut doc = doc.lock().await;
            seat::read(bus, &mut doc).await?;
            doc.value.clone()
        };
        if give_back::marked(&value)?.is_some_and(|undo| !undo.parent.is_empty()) {
            continue;
        }
        let cut = work::cut(bus, &value, &rules.value, true).await?;
        let at = rules.revision.0;
        let Some(next) = follow(&value, topic, cfg, at, life, cut.as_ref(), now)? else {
            return Ok(());
        };
        let mut doc = doc.lock().await;
        if doc.value != value {
            continue;
        }
        if doc.save_if_current(bus, next).await? {
            return work::publish_ends(bus, &mut doc).await;
        }
    }
}

impl SeatRt {
    /// Open the topics that the seat's document lists, and settle what the
    /// bridge before this one left in them.
    pub(super) async fn open_topics(&mut self, bus: &Bus) -> Result<()> {
        let listed: Vec<Seat> = {
            let doc = bus.record(&self.doc).await?;
            list(&doc.value, "topics")
                .iter()
                .map(|t| Ok(serde_json::from_value(t.clone())?))
                .collect::<Result<_>>()?
        };
        let mut rules = None;
        for topic in listed {
            self.open_topic(bus, &topic, &mut rules).await?;
        }
        Ok(())
    }

    /// One whose document cannot be read stays listed, and starts nothing.
    async fn open_topic(&mut self, bus: &Bus, topic: &Seat, rules: &mut Option<Doc>) -> Result<()> {
        if let Err(error) = self.try_open(bus, topic, rules).await {
            self.hold_topic(error)?;
            let name = seat::key(topic)?;
            let doc = bus.bound.open(&name);
            self.topics.insert(name, doc);
        }
        Ok(())
    }

    /// Hold the topic whose document cannot be read, by the error of a step. Any other
    /// error is the control seat's.
    pub(super) fn hold_topic(&mut self, error: anyhow::Error) -> Result<()> {
        hold(&mut self.unread, error)
    }

    async fn try_open(&mut self, bus: &Bus, topic: &Seat, rules: &mut Option<Doc>) -> Result<()> {
        let name = seat::key(topic)?;
        let doc = bus.bound.open(&name);
        let Some(value) = self.read_topic(bus, &name, &doc).await? else {
            self.topics.insert(name, doc);
            return Ok(());
        };
        // A clearing that is not stated yet stays listed until it is.
        if value.is_null() || value.get("cleared_by").is_some() {
            return self.close_topic(bus, &name).await;
        }
        let here = bindings::host(&value) == Some(bus.host()?);
        if value["cleared"] == true {
            // Its clearing goes on here, by the binding's host or by the lease.
        } else if here {
            let rules = rules_doc(bus, rules).await?;
            settle_claim(bus, &self.doc, &doc).await?;
            work::recover(bus, &doc, &rules.value).await?;
        } else if value.get("turn").is_some()
            || value.get("events").is_some()
            || value.get("ended").is_some()
            || list(&value, "asks")
                .iter()
                .any(|a| a.get("request").is_some())
        {
            let rules = rules_doc(bus, rules).await?.clone();
            self.follow(bus, &doc, topic, &rules, None).await?;
        }
        self.topics.insert(name, doc);
        Ok(())
    }

    /// Write the ends that are kept, and open again, as at the start, the topics whose
    /// documents could not be read. An end is tried whatever became of its topic since, and
    /// also where the seat is to be let go: that waits for it.
    pub(super) async fn reopen_topics(&mut self, bus: &Bus) -> Result<()> {
        for name in self.ends.keys().cloned().collect::<Vec<_>>() {
            self.end_topic(bus, &name, true).await?;
        }
        if self.retiring {
            return Ok(());
        }
        let mut rules = None;
        for name in self.unread.keys().cloned().collect::<Vec<_>>() {
            self.open_again(bus, &name, &mut rules).await?;
        }
        Ok(())
    }

    /// Whether the turn of the topic runs here, or its result is kept.
    fn unended(&self, bus: &Bus, name: &str) -> bool {
        let runs = self.running.as_ref().and_then(|r| r.topic.as_ref());
        runs.is_some_and(|run| Arc::ptr_eq(run, &bus.bound.open(name)))
            || self.ends.contains_key(name)
    }

    /// Open a topic as at the start. One whose turn runs, or whose result is kept, is left
    /// until that has its end: the result is not a restart's to replace.
    async fn open_again(&mut self, bus: &Bus, name: &str, rules: &mut Option<Doc>) -> Result<()> {
        if self.unended(bus, name) {
            self.topics.insert(name.into(), bus.bound.open(name));
            return Ok(());
        }
        self.open_topic(bus, &seat::parts(name)?, rules).await
    }

    /// Follow the topics that the seat's document lists now: it was written by another
    /// hand while the seat was held.
    pub(super) async fn relist_topics(&mut self, bus: &Bus) -> Result<()> {
        let listed = {
            let doc = bus.record(&self.doc).await?;
            let topics = list(&doc.value, "topics").iter();
            topics
                .map(|t| seat::key(&serde_json::from_value(t.clone())?))
                .collect::<Result<std::collections::BTreeSet<_>>>()?
        };
        self.topics.retain(|name, _| listed.contains(name));
        for name in self.unread.keys().cloned().collect::<Vec<_>>() {
            if !listed.contains(&name) && !self.unended(bus, &name) {
                self.unread.remove(&name);
            }
        }
        let mut rules = None;
        for name in listed {
            if !self.topics.contains_key(&name) {
                self.open_again(bus, &name, &mut rules).await?;
            }
        }
        Ok(())
    }

    /// The live document of a topic, null where it has none yet. None: it cannot be
    /// read, which holds the topic and nothing else of the seat.
    pub(super) async fn read_topic(
        &mut self,
        bus: &Bus,
        name: &str,
        doc: &Document,
    ) -> Result<Option<Value>> {
        let mut doc = doc.lock().await;
        if let Err(error) = seat::read(bus, &mut doc).await {
            drop(doc);
            self.hold_topic(error)?;
            return Ok(None);
        }
        self.unread.remove(name);
        Ok(Some(doc.value.clone()))
    }

    async fn follow(
        &mut self,
        bus: &Bus,
        doc: &Document,
        topic: &Seat,
        rules: &Doc,
        life: Option<u64>,
    ) -> Result<()> {
        settle_binding(bus, (&self.doc, &self.cfg), doc, topic, rules, life).await
    }

    /// A cleared topic leaves the list that a new session is given.
    pub(super) async fn close_topic(&mut self, bus: &Bus, name: &str) -> Result<()> {
        let topic = json!(seat::parts(name)?);
        let mut doc = bus.record(&self.doc).await?;
        if list(&doc.value, "topics").contains(&topic) {
            let mut next = doc.value.clone();
            next["topics"]
                .as_array_mut()
                .unwrap()
                .retain(|t| *t != topic);
            doc.save(bus, next).await?;
        }
        // Only now: a removal that failed is made again.
        self.topics.remove(name);
        // The end of its turn still has to know that the document was not read.
        if !self.unended(bus, name) {
            self.unread.remove(name);
        }
        Ok(())
    }

    /// The seat's document names a topic before the topic has its own.
    async fn list_topic(&mut self, bus: &Bus, name: &str, topic: &Seat) -> Result<()> {
        let topic = json!(topic);
        let mut doc = bus.record(&self.doc).await?;
        if !list(&doc.value, "topics").contains(&topic) {
            let mut next = doc.value.clone();
            next.as_object_mut()
                .unwrap()
                .entry("topics")
                .or_insert(json!([]))
                .as_array_mut()
                .context("invalid topics")?
                .push(topic);
            doc.save(bus, next).await?;
        }
        self.topics.insert(name.into(), bus.bound.open(name));
        Ok(())
    }

    /// An ask from before the seat had topics is in its own document.
    /// False: a send of it that the note would retire is being published
    /// (a replay marks it under this lock); the note waits for it. A note that
    /// the operator dropped ends none.
    pub(super) async fn answered(&mut self, bus: &Bus, msg: &Message) -> Result<bool> {
        let mut doc = bus.record(&self.doc).await?;
        Ok(settle_parent(bus, &mut doc, msg, false).await? != Settled::Later)
    }

    /// The pending note `i` is over: it is acknowledged and out of the queue.
    async fn over(&mut self, i: usize) -> Result<Taken> {
        self.pending[i].ack().await?;
        self.pending.remove(i);
        Ok(Taken::Over)
    }

    /// End the seat's own wait that `msg`, which was moved to another seat, is
    /// proven to answer. False: that is not known yet, and is asked again.
    pub(super) async fn released(&mut self, bus: &Bus, msg: &Message) -> Result<bool> {
        let mut doc = bus.record(&self.doc).await?;
        Ok(
            match ways::release(bus, &doc.name, &doc.value, msg).await? {
                ways::Release::Nothing => true,
                ways::Release::Later => false,
                ways::Release::Ends(next, found) => {
                    let of = (doc.name.as_str(), &doc.value);
                    let stands = replies::stands(bus, of, None, msg, &found).await?;
                    if stands {
                        doc.save(bus, next).await?;
                    }
                    stands
                }
            },
        )
    }

    /// Take the pending note `i`, which names a task, to its topic. Where the topic's
    /// own state holds the note, `stays` keeps that for the rest of the pass.
    pub(super) async fn on_topic(
        &mut self,
        bus: &Bus,
        state: &RunState,
        opts: &Options,
        turns: &mut Turns,
        trees: &bound::Trees,
        (i, name, stays): (usize, &str, &mut BTreeMap<String, Stays>),
    ) -> Result<Taken> {
        // What this look finds or writes can end what an earlier note waited for.
        stays.remove(name);
        let topic = seat::parts(name)?;
        let delivery = &self.pending[i];
        let msg = delivery.message.as_ref().unwrap().clone();
        let delivered = delivery.delivered;
        let passes = self.known.delivers(&msg);
        ensure!(
            matches!(&topic, Seat::Topic { name, .. } if *name == self.cfg.name),
            "another seat's topic"
        );
        if work::foreign(&msg, &topic) {
            tracing::warn!("note {} to {name} names another task", msg.env.id);
            self.pending[i].term().await?;
            self.pending.remove(i);
            return Ok(Taken::Over);
        }
        // Held until a beat has opened it again.
        if self.unread.contains_key(name) {
            return Ok(Taken::Waits);
        }
        let doc = bus.bound.open(name);
        let Some(mut value) = self.read_topic(bus, name, &doc).await? else {
            return Ok(Taken::Waits);
        };
        let cleared = value["cleared"] == true;
        let last = work::ends_task(&msg, &topic);
        // A closure can be a late one, of the life before: it names none.
        let found = if last {
            Ok(None)
        } else {
            task_life(bus, &topic).await
        };
        let mut life = match found {
            Ok(life) => life,
            Err(error) if seat::Unread::of(&error).is_none() => return Err(error),
            // Whether to drop the note, or which place its turn takes, is not known.
            Err(error) if cleared || work::claims(&msg, &self.cfg.role, &topic) => {
                tracing::warn!("{name} starts no turn: {error:#}");
                self.known
                    .because(&msg.env.id, format!("{name} starts no turn: {error:#}"));
                return Ok(Taken::Waits);
            }
            // Any other turn takes no place.
            Err(_) => None,
        };
        let seq = msg.place.seq;
        if life.is_some_and(|(life, _)| Some(life) > value["life"].as_u64()) {
            // A hold can keep a closure of the life before until now.
            let closures: Vec<u64> = self
                .pending
                .iter()
                .filter_map(|d| d.message.as_ref().ok())
                .filter(|m| work::ends_task(m, &topic) && !self.known.stays(m))
                .map(|m| m.place.seq)
                .collect();
            if closures.iter().any(|closure| *closure < seq) {
                let why = format!("an earlier closure of the task waits for {name}");
                self.known.because(&msg.env.id, why);
                return Ok(Taken::Waits);
            }
            // The topic may still await the closure of the life before, and the note is
            // of the life that the closure behind it ends. A cleared topic had that
            // closure: the one behind is of the life that the note opens.
            if !cleared && !closures.is_empty() {
                life = None;
            }
        }
        let mut over = outlived(&value, seq);
        if cleared {
            let Some(at) = value["cleared_by"]["revision"].as_u64() else {
                return Ok(Taken::Waits);
            };
            let again = life.is_some_and(|(life, goes_on)| goes_on && opens(&value, life, seq));
            over = (!again).then_some(at);
        }
        if let Some(at) = over {
            if !self.answered(bus, &msg).await? {
                return Ok(Taken::Waits);
            }
            if !bound::drop_note(bus, name, at, &msg).await? {
                return Ok(Taken::Waits);
            }
            return self.over(i).await;
        }
        if cleared {
            // The task was opened again: the topic follows into its new life below.
            value = Value::Null;
        }
        if value.get("ended").is_some() {
            return Ok(Taken::Waits);
        }
        // A close that waits runs again with the note it kept, under this
        // seat's lease; the topic takes no other note until it is settled.
        if let Some(closing) = value.get("closing") {
            if closing["note"] == msg.env.id {
                if !self.answered(bus, &msg).await? {
                    return Ok(Taken::Waits);
                }
                return self.over(i).await;
            }
            return Ok(Taken::Waits);
        }
        let now = bus.hub.clock().now();
        let distils = list(&state.rules["context"], "distil").contains(&json!(self.cfg.role));
        if last {
            // Else a closure that was dropped would open a topic that none ends.
            match overridden(bus, &self.cfg.name, &msg).await? {
                Some(Settled::Dropped) => return self.over(i).await,
                Some(_) => return Ok(Taken::Waits),
                None => {}
            }
        }
        self.list_topic(bus, name, &topic).await?;
        let rules = bus.hub.doc_get(RULES).await?.context("no rules")?;
        let life = life.map(|(life, _)| life);
        self.follow(bus, &doc, &topic, &rules, life).await?;
        if last && !(distils && !list(&value, "turns").is_empty()) {
            // The topic ends with no turn. Its clearing drops this note. A
            // send of the topic that closure would retire is confirmed first,
            // checked again at the revision that the closing write replaces.
            // The seat's own asks are checked and retired under its record,
            // held across the closing write: a replay marks under it.
            let mut doc = doc.lock().await;
            loop {
                seat::read(bus, &mut doc).await?;
                let journal = dispatch::journal(bus, &seat::document(name), &doc.value).await?;
                if dispatch::publishing(&bus.senders, &doc.value, &journal, &msg) {
                    return Ok(Taken::Waits);
                }
                // The seat's asks go first: a restart between the two writes
                // then has no draft left for its replay to send.
                let mut parent = bus.record(&self.doc).await?;
                match settle_parent(bus, &mut parent, &msg, true).await? {
                    Settled::Done => {}
                    Settled::Later => return Ok(Taken::Waits),
                    Settled::Dropped => {
                        drop(parent);
                        return self.over(i).await;
                    }
                }
                let Some(next) = close(&doc.value, &msg, now) else {
                    break;
                };
                if doc.save_if_current(bus, next).await? {
                    break;
                }
            }
            return Ok(Taken::Waits);
        }
        value = {
            let mut doc = doc.lock().await;
            seat::read(bus, &mut doc).await?;
            doc.value.clone()
        };
        let cfg = match work::config(name, &value, &state.rules, Some(&self.cfg)) {
            Ok(cfg) => cfg,
            Err(error) => {
                tracing::warn!("{name} starts no turn: {error:#}");
                self.known
                    .because(&msg.env.id, format!("{name} starts no turn: {error:#}"));
                return Ok(Taken::Waits);
            }
        };
        let journal = dispatch::journal(bus, &seat::document(name), &value).await?;
        let own = bus.record(&self.doc).await?.value.clone();
        let task = seat::task(&topic);
        // Also a close: it has a turn only where the role distils, with a model.
        let (barred, account) = match state.admit(&cfg, &task, bus.hub.clock().now()) {
            Ok(account) => (false, account),
            Err(_) => (true, state.logins.account(&cfg)),
        };
        // A reply to the seat's own older ask passes the topic's waits, which
        // stay.
        // The control seat's hold is the topic's too, whose admission then asks for a
        // `deliver` that is still there.
        let kept = barred
            || state.holding(&self.cfg, &task).is_some()
            || state.holding(&cfg, &task).is_some();
        if (kept && !passes)
            || (dispatch::waits(&bus.senders, &value, &msg)
                && !dispatch::replies_to(&bus.senders, &own, &msg))
            || dispatch::publishing(&bus.senders, &value, &journal, &msg)
        {
            stays.insert(name.into(), Stays { value, kept });
            return Ok(Taken::Waits);
        }
        // A sign-off or a contract read waits, unspent, until nobody else has the
        // task's tree. A closure that ends busy runs again by itself (`closing`).
        let claims = work::claims(&msg, &self.cfg.role, &topic)
            .then(|| seat::task_tree(&seat::task(&topic), &opts.host))
            .flatten();
        let mine = [self.cfg.name.as_str(), name];
        let reads = claims.as_ref().filter(|_| !work::closes(&msg));
        if reads.is_some_and(|tree| {
            trees.others(tree, &mine) != bound::Tree::Free || !bus.bound.holders.known(tree, &topic)
        }) {
            return Ok(Taken::Waits);
        }
        let topics = own["topics"].clone();
        let order = work::Order {
            cfg: &cfg,
            value: &value,
            control: Some((&self.cfg, topics)),
            note: Some((&msg, delivered)),
            owing: None,
            ready: None,
            mend: None,
            again: false,
            rules: state.revision,
            document: &state.rules,
        };
        let Some(mut job) = order.job(bus).await? else {
            tracing::warn!("{name} waits for the inputs of its turn");
            self.known.because(&msg.env.id, work::no_inputs(name)?);
            return Ok(Taken::Waits);
        };
        job.with_account(account.as_deref());
        job.delivered = kept;
        // A closure ends the seat's own asks before the admission, and a
        // reply's wait goes once its note is claimed. Both under the seat's
        // record held through it: a replay marks under that record.
        let mut parent = bus.record(&self.doc).await?;
        if work::closes(&msg) {
            match settle_parent(bus, &mut parent, &msg, true).await? {
                Settled::Done => {}
                Settled::Later => return Ok(Taken::Waits),
                Settled::Dropped => {
                    drop(parent);
                    return self.over(i).await;
                }
            }
        } else {
            let journal = dispatch::journal(bus, &parent.name, &parent.value).await?;
            if dispatch::publishing(&bus.senders, &parent.value, &journal, &msg) {
                return Ok(Taken::Waits);
            }
        }
        // As a worker's admission: a wait on the tree that is written after
        // the look at the trees is seen here.
        let admission = match reads {
            Some(_) => trees.admission(&topic, &mine),
            None => Default::default(),
        };
        let Some(held) = admission.hold(bus).await else {
            return Ok(Taken::Waits);
        };
        job.tree = held.tree.clone();
        let asked = Some((parent.name.as_str(), &parent.value));
        let basis = state.basis(&self.cfg.name);
        let begun = work::begin(bus, &doc, &mut job, Some(&msg), basis, asked, &admission).await?;
        let waits = parent.value.clone();
        drop((held, parent));
        settle_claim(bus, &self.doc, &doc).await?;
        if job.turn["claim"]["source"] == seat::document(&self.cfg.name) {
            let id = &job.turn["claim"]["match"]["id"];
            job.undo.parent = dispatch::taken_asks(&waits, &json!([id]));
        }
        match begun {
            work::Begun::Not | work::Begun::Unproven => Ok(Taken::Waits),
            // The seat's own wait that the note answers is over before the note is.
            work::Begun::Over if !self.answered(bus, &msg).await? => Ok(Taken::Waits),
            work::Begun::Over => self.over(i).await,
            work::Begun::Started => {
                bus.record(&self.doc).await?.before_start(bus).await?;
                let control = self.cfg.name.clone();
                let job = (job.id.clone(), job);
                let mut run = work::run(bus, opts, cfg, doc.clone(), job, control, turns);
                run.delivery = self.pending.remove(i);
                run.topic = Some(doc);
                run.claims = claims;
                self.running = Some(run);
                self.desk.started(&self.cfg.binding);
                Ok(Taken::Started)
            }
        }
    }

    /// Run again the close of a topic that a restart or a busy end left
    /// waiting. True: a turn started.
    pub(super) async fn close_again(
        &mut self,
        bus: &Bus,
        state: &RunState,
        opts: &Options,
        turns: &mut Turns,
    ) -> Result<bool> {
        let now = bus.hub.clock().now();
        let topics: Vec<_> = self
            .topics
            .iter()
            .map(|(n, d)| (n.clone(), d.clone()))
            .collect();
        for (name, doc) in topics {
            if self.unread.contains_key(&name) {
                continue;
            }
            let due = |value: &Value| {
                let closing = value.get("closing");
                closing.is_some_and(|c| work::close_due(c, now, state.tuning.close_again()))
                    && value.get("turn").is_none()
                    && value.get("ended").is_none()
                    && value["cleared"] != true
            };
            let Some(mut value) = self.read_topic(bus, &name, &doc).await? else {
                continue;
            };
            if !due(&value) {
                continue;
            }
            let topic = seat::parts(&name)?;
            // The seat has moved since, and no other note takes the topic along: those
            // wait for this close.
            if !bound_as(&value, &self.cfg.binding) {
                let rules = bus.hub.doc_get(RULES).await?.context("no rules")?;
                self.follow(bus, &doc, &topic, &rules, None).await?;
                match self.read_topic(bus, &name, &doc).await? {
                    Some(followed) if due(&followed) => value = followed,
                    _ => continue,
                }
            }
            let closing = &value["closing"];
            let cfg = match work::config(&name, &value, &state.rules, Some(&self.cfg)) {
                Ok(cfg) => cfg,
                Err(error) => {
                    tracing::warn!("{name} starts no turn: {error:#}");
                    continue;
                }
            };
            // A hold of the control seat, or of its topic, holds the close.
            let task = seat::task(&topic);
            if state.holding(&self.cfg, &task).is_some() || state.holding(&cfg, &task).is_some() {
                continue;
            }
            let Ok(account) = state.admit(&cfg, &task, now) else {
                continue;
            };
            let Some(msg) = work::closing_note(bus, &name, closing).await? else {
                continue;
            };
            let topics = bus.record(&self.doc).await?.value["topics"].clone();
            let order = work::Order {
                cfg: &cfg,
                value: &value,
                control: Some((&self.cfg, topics)),
                note: Some((&msg, 1)),
                owing: None,
                ready: None,
                mend: None,
                again: true,
                rules: state.revision,
                document: &state.rules,
            };
            let Some(mut job) = order.job(bus).await? else {
                continue;
            };
            job.with_account(account.as_deref());
            if matches!(
                work::begin(
                    bus,
                    &doc,
                    &mut job,
                    None,
                    state.basis(&self.cfg.name),
                    None,
                    &Default::default()
                )
                .await?,
                work::Begun::Started
            ) {
                bus.record(&self.doc).await?.before_start(bus).await?;
                let control = self.cfg.name.clone();
                let job = (job.id.clone(), job);
                let mut run = work::run(bus, opts, cfg, doc.clone(), job, control, turns);
                run.topic = Some(doc);
                run.claims = seat::task_tree(&task, &opts.host);
                self.running = Some(run);
                self.desk.started(&self.cfg.binding);
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn finish_topic(
        &mut self,
        bus: &Bus,
        run: RunningTurn,
        out: TurnOut,
    ) -> Result<()> {
        self.activity.turn_ended(bus.hub.clock().now());
        self.desk.running = None;
        let doc = run.topic.clone().context("no topic")?;
        let name = seat::name_of(&doc.lock().await.name).to_owned();
        self.ends.insert(name.clone(), (run, out));
        let held = self.unread.contains_key(&name);
        self.end_topic(bus, &name, held).await
    }

    /// Write the end of the topic's last turn. While the topic's document cannot be
    /// read its result is kept, and the control seat goes on. `held`: the document could
    /// not be read since the turn began, so whoever wrote it may have decided the end.
    async fn end_topic(&mut self, bus: &Bus, name: &str, held: bool) -> Result<()> {
        let Some((run, out)) = self.ends.get(name) else {
            return Ok(());
        };
        self.desk.running = None;
        let doc = run.topic.clone().context("no topic")?;
        let ended = async {
            if let Some(undo) = &out.unstarted {
                give_back::decide(bus, &mut *doc.lock().await, &run.id, undo).await?;
                settle_claim(bus, &self.doc, &doc).await?;
            }
            let decided = work::finish(bus, &doc, (&run.id, &run.job), out, true).await?;
            if !decided && held {
                // The end that the document has instead is out before the note goes.
                let mut doc = doc.lock().await;
                work::publish_ends(bus, &mut doc).await?;
            } else {
                ensure!(decided, "lost turn");
            }
            Ok(decided && out.unstarted.is_some())
        };
        let back = match ended.await {
            Ok(back) => back,
            Err(error) => return self.hold_topic(error),
        };
        let Some((run, _)) = self.ends.remove(name) else {
            return Ok(());
        };
        // A close run again has no delivery of its own. A send of the seat's
        // own ask that admission found publishing settles before the note goes.
        if let Some(delivery) = run.delivery {
            match &delivery.message {
                Ok(_) if back => held::queue(&mut self.pending, delivery),
                Ok(msg) if !self.answered(bus, msg).await? => {
                    held::queue(&mut self.pending, delivery);
                }
                _ => delivery.ack().await?,
            }
        }
        self.resume_sends(bus).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIFE: u64 = 118204;

    fn topic() -> Seat {
        Seat::Topic {
            name: "desk".into(),
            repo: "demo".into(),
            issue: 12,
        }
    }

    fn followed(value: &Value, account: &str, life: Option<u64>) -> Option<Value> {
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({"host":"one","account":account,"model":"model-a"}),
            text: String::new(),
        };
        let now = kit::clock::parse_stamp("20261224T000000Z").unwrap();
        follow(value, &topic(), &cfg, 3, life, None, now).unwrap()
    }

    #[test]
    fn a_topic_keeps_the_life_of_its_task_through_a_new_binding() {
        let first = followed(&Value::Null, "login", None).unwrap();
        assert_eq!(bindings::task_life(&first), None);
        // It was opened before the implementor was bound in the new life.
        let named = followed(&first, "login", Some(LIFE)).unwrap();
        assert_eq!(bindings::task_life(&named), Some(LIFE));
        assert_eq!(named["bindings"], first["bindings"]);
        for life in [None, Some(LIFE - 1), Some(LIFE)] {
            assert!(followed(&named, "login", life).is_none(), "{life:?}");
        }
        let moved = followed(&named, "other", None).unwrap();
        assert_eq!(moved["bindings"][1]["number"], 2);
        assert_eq!(bindings::task_life(&moved), Some(LIFE));
        assert_eq!(bindings::life(&moved), 0);
    }

    #[test]
    fn a_cleared_topic_starts_only_a_later_life() {
        let mut over = followed(&Value::Null, "login", None).unwrap();
        over["ended"] = json!({"seq":9,"ended_at":"20261224T000000Z"});
        over["cleared"] = json!(true);
        over["cleared_by"] = json!({"revision":4});
        over["asks"] = json!([{"id":"q-1","kind":"question"}]);
        // A note from before the closure is of the life that ended.
        assert!(!opens(&over, LIFE, 8));
        assert!(opens(&over, LIFE, 10));
        let next = followed(&over, "login", Some(LIFE)).unwrap();
        for key in ["cleared", "cleared_by", "ended", "asks"] {
            assert!(next.get(key).is_none(), "{key}");
        }
        assert_eq!(next["bindings"][0], over["bindings"][0]);
        assert_eq!(bindings::life(&next), 2);
        assert_eq!(next["bindings"][1]["level_reason"], bindings::REOPENED);
        assert_eq!(bindings::task_life(&next), Some(LIFE));
        // What came before the closure stays of the life that it ended.
        assert_eq!(outlived(&over, 8), None);
        assert_eq!(outlived(&next, 8), Some(4));
        assert_eq!(outlived(&next, 9), Some(4));
        assert_eq!(outlived(&next, 10), None);
        // Cleared again, only a life after that one opens it.
        let mut over = next;
        over["ended"] = json!({"seq":20,"ended_at":"20261224T000000Z"});
        assert!(!opens(&over, LIFE, 21));
        assert!(opens(&over, LIFE + 1, 21));
    }

    /// A control seat that waits for nothing, a topic of it whose turn on the note `one` ended
    /// the wait `ask-a`, and what gives that back.
    struct Given {
        hub: kit::hub::memory::MemoryHub,
        bus: Bus,
        own: Document,
        doc: Document,
        undo: give_back::Undo,
    }

    const DESK: &str = "doc.bridge.seat.control.desk";
    const TOPIC: &str = "topic.desk.demo.12";
    const TURN: &str = "20261224T000000Z-one-desk-1";

    impl Given {
        async fn new() -> Self {
            let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
            let bus = Bus {
                hub: p.connect("bridge.one"),
                contracts: Arc::new(Mutex::new(p.contracts)),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            };
            let own = json!({"seat":{"kind":"control","name":"desk"},"serving":"one","asks":[]});
            let revision = bus.hub.doc_create(DESK, own.clone()).await.unwrap();
            let own = Arc::new(tokio::sync::Mutex::new(Record {
                name: DESK.into(),
                revision: Some(revision),
                value: own,
                lease: None,
                writing: None,
            }));
            let card = json!({"seat":topic(),"repo":"demo","issue":12,"asks":[],"turns":[],
                "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}],
                "turn":{"id":TURN,"started_at":"20261224T000000Z","notes":["one"],"answers":[],
                    "binding":1,"end_id":"end"}});
            let key = seat::document(TOPIC);
            bus.hub.doc_create(&key, card).await.unwrap();
            let note = json!({"seat":topic(),"note":"one","seq":1,
                "end":{"kind":"turn","turn":TURN,"at":"20261224T000000Z"}});
            let key = dispatch::note_key("one");
            bus.hub.doc_create(&key, note).await.unwrap();
            let mut undo = give_back::Undo {
                parent: vec![json!({"id":"ask-a","kind":"question"})],
                ..Default::default()
            };
            undo.note("one", &Value::Null);
            Self {
                hub: p.hub,
                bus,
                own,
                doc: Arc::new(tokio::sync::Mutex::new(Record::unknown(TOPIC))),
                undo,
            }
        }

        async fn live(&self, key: &str) -> Value {
            self.bus.hub.doc_get(key).await.unwrap().unwrap().value
        }

        /// As the turn's own bridge writes it, which has another copy of the document.
        async fn decide(&self) {
            let mut doc = Record::unknown(TOPIC);
            let there = give_back::decide(&self.bus, &mut doc, TURN, &self.undo).await;
            assert!(there.unwrap());
        }
    }

    /// hgl-ai#7576: a stop marks the turn between two steps of the bind that follows the seat:
    /// before the revision that it settles is read, or before its write.
    #[tokio::test(start_paused = true)]
    async fn a_turn_marked_while_its_topic_is_bound_leaves_the_seat_its_wait() {
        let key = seat::document(TOPIC);
        for (point, nth) in [("get", 2), ("put", 1)] {
            let g = Given::new().await;
            let rules = g.hub.connect("rules");
            rules.doc_create(RULES, json!({})).await.unwrap();
            let rules = g.bus.hub.doc_get(RULES).await.unwrap().unwrap();
            let cfg = SeatConfig {
                name: "desk".into(),
                role: "designer".into(),
                binding: json!({"host":"one","account":"other","model":"model-a"}),
                text: String::new(),
            };
            let gates: Vec<_> = (0..nth)
                .map(|_| g.hub.gate(&format!("{point}:{key}")))
                .collect();
            let topic = topic();
            let bound = settle_binding(&g.bus, (&g.own, &cfg), &g.doc, &topic, &rules, None);
            let mut bound = std::pin::pin!(bound);
            for (n, gate) in gates.iter().enumerate() {
                tokio::select! {
                    () = gate.reached() => {}
                    done = &mut bound => panic!("{point}: over before: {done:?}"),
                }
                if n + 1 == nth {
                    g.decide().await;
                }
                gate.open();
            }
            bound.await.unwrap();
            assert_eq!(g.live(DESK).await["asks"], json!(g.undo.parent), "{point}");
            let doc = g.live(&key).await;
            assert!(doc.get("turn").is_none(), "{point}");
            assert_eq!(doc["turns"], json!([]), "{point}");
            assert_eq!(doc["bindings"][1]["account"], "other", "{point}");
            let note = g.live(&dispatch::note_key("one")).await;
            assert!(note.get("end").is_none(), "{point}");
        }
    }

    /// The note stays shut until its control seat waits again. A move that takes it then ends
    /// that wait for good.
    #[tokio::test(start_paused = true)]
    async fn a_seat_waits_again_once_and_before_its_topics_note_is_open() {
        let g = Given::new().await;
        // Unmarked, the turn has what it took.
        settle_claim(&g.bus, &g.own, &g.doc).await.unwrap();
        assert_eq!(g.live(DESK).await["asks"], json!([]));
        g.decide().await;
        let marked = g.live(&seat::document(TOPIC)).await;
        assert!(give_back::reopen(&g.bus, &marked).await.is_err());
        let key = dispatch::note_key("one");
        assert!(g.live(&key).await.get("end").is_some());

        settle_claim(&g.bus, &g.own, &g.doc).await.unwrap();
        assert_eq!(g.live(DESK).await["asks"], json!(g.undo.parent));
        let marked = g.live(&seat::document(TOPIC)).await;
        give_back::reopen(&g.bus, &marked).await.unwrap();
        assert!(g.live(&key).await.get("end").is_none());
        let mut own = g.bus.record(&g.own).await.unwrap();
        let mut next = own.value.clone();
        next["asks"] = json!([]);
        own.save(&g.bus, next).await.unwrap();
        drop(own);
        settle_claim(&g.bus, &g.own, &g.doc).await.unwrap();
        assert_eq!(g.live(DESK).await["asks"], json!([]));
    }
}
