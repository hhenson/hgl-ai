//! The v2 seat loop. A delivery stays in pending or in the running turn
//! until the result is durable. No inbox release index or host-local cursor.
use super::*;

pub(super) const CONTROL: &str = "doc.bridge.seat.control.";

impl Bridge {
    // Recover after startup or a claim that never opened a live seat.
    // Never open a consumer for these retired seats.
    pub(super) async fn recover_retired(&mut self) -> Result<()> {
        let bus = self.bus.waiting();
        for key in std::mem::take(&mut self.state.retiring_docs) {
            let name = &key[CONTROL.len()..];
            if self.seats.contains_key(name) {
                continue;
            }
            if self.state.unavailable.iter().any(|s| s.name == name) {
                // A reload can remove this seat before the next takeover.
                self.state.retiring_docs.push(key);
                continue;
            }
            self.state.unread.remove(name);
            if let Err(error) = self.recover_seat(&bus, &key).await {
                let error = seat::cause(&bus, name, error).await;
                self.hold_unread(error)?;
                self.state.retiring_docs.push(key);
            }
        }
        self.forget_left_behind().await
    }

    async fn recover_seat(&mut self, bus: &Bus, key: &str) -> Result<()> {
        let name = &key[CONTROL.len()..];
        // One that is no JSON does not say whose it is, so each host holds it.
        let old = bus.hub.doc_get(key).await;
        let old = old.map_err(|e| seat::Unread::undecoded(key, e))?;
        let Some(old) = old else {
            return Ok(());
        };
        let pending = old.value["events"]
            .as_array()
            .is_some_and(|events| !events.is_empty());
        self.left_behind(key, &old.value);
        // A stop between the last replay and the release leaves no holder and no event. The
        // journal alone says then who is to settle what they left open.
        let journal = if pending || deputy::open(&old.value) {
            recovery::read(bus, key).await?
        } else {
            recovery::Journal::default()
        };
        let host = self.opts.host.as_str();
        // A restart can leave our seal committed while the seat still
        // shows the previous holder. Finish that exact claim before
        // retiring the draft or allowing the drain to stop.
        let sealed = journal.claimant(old.revision) == Some(host);
        if !sealed && journal.owner(&old.value, Some(old.revision)) != Some(host) {
            return Ok(());
        }
        let locks = &self.bus.bound.locks;
        let Some(lock) = locks.serve(&self.opts.data_dir, name)? else {
            self.state.retiring_docs.push(key.to_owned());
            return Ok(());
        };
        // Another bridge of this host can have written it before it let the lock go.
        let live = bus.hub.doc_get(key).await;
        let live = live.map_err(|e| seat::Unread::undecoded(key, e))?;
        if live.is_none_or(|live| live.revision != old.revision) {
            self.state.retiring_docs.push(key.to_owned());
            return Ok(());
        }
        seat::check(bus, name, Some(old.revision), &old.value)?;
        let prepared = match completion::prepare(bus, &old.value).await {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!("retirement of {key} still pending: {error}");
                self.state.retiring_docs.push(key.to_owned());
                return Ok(());
            }
        };
        let mut doc = Record {
            name: key.to_owned(),
            revision: Some(old.revision),
            value: Value::Null,
            lease: None,
            writing: None,
        };
        // A retry with only events left can use this revision directly.
        // Retirement, replay and release all compare the seat revision.
        let only_events = old.value.get("turn").is_none()
            && !old.value["turns"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|end| end["published"] == false)
            && pending;
        if only_events && !sealed {
            doc.value = old.value;
        } else {
            let next = if sealed {
                recovery::claimed_value(&old.value, host)
            } else {
                old.value
            };
            if !doc.save_if_current(bus, next).await? {
                // A helper may have completed our sealed claim first.
                // Recheck the seat on the next pass.
                self.state.retiring_docs.push(key.to_owned());
                return Ok(());
            }
        }
        if !only_events {
            let mut activity = Activity::load(
                self.opts
                    .data_dir
                    .join("activity")
                    .join(format!("{name}.json")),
                bus.hub.clock().now(),
            );
            if !completion::recover(bus, &mut doc, None, &mut activity, prepared).await? {
                self.state.retiring_docs.push(key.to_owned());
                return Ok(());
            }
        }
        self.retire(Arc::new(tokio::sync::Mutex::new(doc)), lock)
            .await
    }

    // A retired seat has no inbox and may never have another holder.
    // Keep the lock through replay without making other seats wait for
    // a remote sender. Offer a handoff only when a successor can claim it.
    // A full seat replays without renewing its existing lease.
    pub(super) async fn retire(&mut self, record: Document, lock: Serving) -> Result<()> {
        let bus = self.bus.waiting();
        let mut doc = bus.record(&record).await?;
        let events = events::pending(&doc.value)?;
        if events.is_empty() {
            // An in-flight write may still commit after the retirement
            // read. Recheck ownership on the next beat if it won the CAS.
            if !doc.release(&bus).await? {
                self.state.retiring_docs.push(doc.name.clone());
            }
            return Ok(());
        }
        if doc.value.get("serving").is_some() {
            ensure!(
                doc.value.get("turn").is_none(),
                "retiring seat still has a turn"
            );
            let mut next = doc.value.clone();
            let fields = next.as_object_mut().unwrap();
            fields.remove("retired");
            fields.remove("retiring");
            // A legacy claimant adds its serving field back. Budget for the
            // longest hub host (32 ASCII bytes) and any resulting revision.
            next["serving"] = json!("a".repeat(32));
            if recovery::seat_write_fits(&next, Revision(u64::MAX))? {
                if let Err(error) = recovery::retire(&bus, &doc).await {
                    tracing::warn!("retirement of {} still pending: {error}", doc.name);
                    self.state.retiring_docs.push(doc.name.clone());
                    return Ok(());
                }
                next.as_object_mut().unwrap().remove("serving");
                if !doc.save_if_current(&bus, next).await? {
                    self.state.retiring_docs.push(doc.name.clone());
                    return Ok(());
                }
            }
        }
        let key = doc.name.clone();
        let seat = doc.value["seat"]["name"]
            .as_str()
            .context("missing seat")?
            .to_owned();
        drop(doc);
        let bus = bus.direct();
        self.state.retirements.spawn(async move {
            let _lock = lock;
            let result = async {
                let attempts = events
                    .iter()
                    .map(|event| event.replay_retired(&bus, &record, &seat));
                for result in futures::future::join_all(attempts).await {
                    result?;
                }
                ensure!(
                    bus.record(&record).await?.release(&bus).await?,
                    "seat changed"
                );
                Ok(())
            }
            .await;
            (key, result)
        });
        Ok(())
    }
}

impl Record {
    async fn release(&mut self, bus: &Bus) -> Result<bool> {
        ensure!(events::pending(&self.value)?.is_empty(), "unsettled events");
        // Its drafts are settled, and with them what they left open of a deputy's death.
        match deputy::settle(bus, self).await {
            Err(error) if lost(&error) => return Ok(false),
            settled => settled?,
        };
        let mut released = self.value.clone();
        let fields = released.as_object_mut().unwrap();
        fields.remove("serving");
        fields.remove("retired");
        fields.remove("retiring");
        self.save_if_current(bus, released).await
    }

    pub(super) async fn save_if_current(&mut self, bus: &Bus, value: Value) -> Result<bool> {
        match self.save(bus, value).await {
            Ok(()) => Ok(true),
            Err(e) if lost(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Whether a write failed as another one was first.
fn lost(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<kit::HubError>(),
        Some(kit::HubError::Conflict { .. })
    )
}

pub(super) fn task(msg: &Message) -> Value {
    if let Some(a) = &msg.env.about
        && let (Some(repo), Some(issue)) = (&a.repo, a.issue)
        && issue > 0
    {
        return json!({"repo":repo,"issue":issue});
    }
    Value::Null
}

pub(super) fn note_key(id: &str) -> String {
    format!("doc.bridge.note.{id}")
}

/// The task of an ask in the document `value`: the ask's own, else the one
/// that a worker or a topic is of. The contract's rows need not name it.
pub(super) fn ask_task(value: &Value, ask: &Value) -> Value {
    if ask["task"].is_object() {
        return ask["task"].clone();
    }
    match value["seat"]["kind"].as_str() {
        Some("worker" | "topic") => {
            json!({"repo":value["seat"]["repo"],"issue":value["seat"]["issue"]})
        }
        _ => Value::Null,
    }
}

pub(super) fn closes(value: &Value, ask: &Value, msg: &Message) -> bool {
    let of = ask_task(value, ask);
    matches!(msg.env.kind.as_str(), "note.landed" | "note.closed")
        && msg.env.sender == "coordinator"
        && of.is_object()
        && of == task(msg)
}

/// Whether `msg` is the coordinator's `assign` to the worker of `value`. Every
/// note of a worker is of its one task.
pub(super) fn assigns(value: &Value, msg: &Message) -> bool {
    value["seat"]["kind"] == "worker"
        && msg.env.kind == "note.assign"
        && msg.env.sender == "coordinator"
}

/// Whether `msg` may end `ask` of the document `value`: it closes its task, or
/// it is the reply that the row asks for. The reply's work is proven at the
/// note's admission ([`replies::prove`]).
pub(super) fn settles(by: &Senders, value: &Value, ask: &Value, msg: &Message) -> bool {
    replies::candidate(by, value, ask, msg) || closes(value, ask, msg)
}

pub(super) fn waiting(ask: &Value) -> bool {
    matches!(ask["kind"].as_str(), Some("build" | "test"))
}

/// Whether `msg` waits behind a build or a test run that the seat of `value`
/// awaits. Every note of a worker or a topic is of its one task.
pub(super) fn waits(by: &Senders, value: &Value, msg: &Message) -> bool {
    !releases(by, value, msg) && blocks(value, msg)
}

/// Which ordinary notes the waits hold back. A control seat can recover
/// this scope even for an older ask whose reply need not state a task.
fn blocks(value: &Value, msg: &Message) -> bool {
    let bound = matches!(value["seat"]["kind"].as_str(), Some("worker" | "topic"));
    bindings::list(value, "asks")
        .iter()
        .any(|a| waiting(a) && (bound || a["task"].is_null() || a["task"] == task(msg)))
}

// Once the sender has permission to publish, defer only the notes that
// could retire that publication. Replay completion wakes admission.
pub(super) fn publishing(
    by: &Senders,
    value: &Value,
    journal: &recovery::Journal,
    msg: &Message,
) -> bool {
    value["events"].as_array().into_iter().flatten().any(|e| {
        (e["publishing"] == true
            || e["id"]
                .as_str()
                .is_some_and(|id| journal.attempts.contains_key(id)))
            && value["asks"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|a| a["event_id"] == e["id"] && settles(by, value, a, msg))
    })
}

/// Whether the seat, in its own document or in a topic's, waits on a build.
async fn waits_on(own: &Value, topics: &BTreeMap<String, Document>) -> bool {
    let waits = |value: &Value| bindings::list(value, "asks").iter().any(waiting);
    if waits(own) {
        return true;
    }
    for topic in topics.values() {
        if waits(&topic.lock().await.value) {
            return true;
        }
    }
    false
}

/// The replay journal, read only where a draft can need it.
pub(super) async fn journal(bus: &Bus, seat: &str, value: &Value) -> Result<recovery::Journal> {
    if value["events"].as_array().is_none_or(Vec::is_empty) {
        return Ok(recovery::Journal::default());
    }
    recovery::read(bus, seat).await
}

fn ids(value: &Value, of: impl Fn(&Value) -> bool) -> Value {
    bindings::list(value, "asks")
        .iter()
        .filter(|a| of(a))
        .map(|a| a["id"].clone())
        .collect()
}

/// Whether `msg` replies to a wait of its task's own topic of the seat
/// `control`. Such a wait and an older one of the seat's own, for one task,
/// would each hold the other's reply.
async fn for_topic(bus: &Bus, control: &str, msg: &Message) -> Result<bool> {
    if !held::reply(msg) {
        return Ok(false);
    }
    let Some(name) = topics::name(control, msg)? else {
        return Ok(false);
    };
    let mut topic = Record::unknown(&name);
    seat::read(bus, &mut topic).await?;
    Ok(replies_to(&bus.senders, &topic.value, msg))
}

/// The ids of the asks of `value` that the closure `msg` ends.
pub(super) fn closed(value: &Value, msg: &Message) -> Value {
    ids(value, |a| closes(value, a, msg))
}

/// What a turn of a bridge from before `answers` ended: it was admitted under
/// that bridge's rules, so its note is judged by those alone.
pub(super) fn admitted_before(value: &Value, msg: &Message) -> Value {
    ids(value, |a| closes(value, a, msg) || answered_before(a, msg))
}

/// That bridge's rule: the ask and its task, and the note's sender and kind. A
/// note that only cites an ask ends none.
fn answered_before(ask: &Value, msg: &Message) -> bool {
    let Some(id) = msg.env.about.as_ref().and_then(|a| a.ask.as_deref()) else {
        return false;
    };
    if ask["id"] != id || (ask["task"].is_object() && ask["task"] != task(msg)) {
        return false;
    }
    if msg.env.kind == "note.report" {
        return msg
            .env
            .sender
            .strip_prefix("bridge.")
            .is_some_and(|host| kit::hub::is_seat(host) && !host.contains('_'))
            && matches!(
                (ask["kind"].as_str(), msg.env.role.as_deref()),
                (Some("debug"), Some("debugger")) | (Some("tests"), Some("test-writer"))
            );
    }
    matches!(
        (
            ask["kind"].as_str(),
            msg.env.kind.as_str(),
            msg.env.sender.as_str()
        ),
        (Some("build"), "note.build", "builder")
            | (Some("build" | "test"), "note.test", "tester")
            | (Some("question"), "note.answer", "owner")
    )
}

/// Whether `msg` is, by the row alone, the reply to a wait of `value`.
pub(super) fn replies_to(by: &Senders, value: &Value, msg: &Message) -> bool {
    bindings::list(value, "asks")
        .iter()
        .any(|a| waiting(a) && replies::candidate(by, value, a, msg))
}

/// The asks of `before` that an admission with the answers `ids` ended.
pub(super) fn taken_asks(before: &Value, ids: &Value) -> Vec<Value> {
    let ids = ids.as_array().map_or(&[][..], Vec::as_slice);
    let asks = bindings::list(before, "asks").iter();
    asks.filter(|ask| ids.contains(&ask["id"]))
        .cloned()
        .collect()
}

/// End the asks named in `ids`. None are where a turn saved none.
pub(super) fn clear(value: &mut Value, ids: &Value) {
    let ids = ids.as_array().map_or(&[][..], Vec::as_slice);
    // Recovery can repeat admission after this turn has sent its own asks.
    let turn = value["turn"]["id"].clone();
    retire(value, |a| {
        (!turn.is_string() || a["turn"] != turn) && ids.contains(&a["id"])
    });
}

/// End the asks that `over` takes, those of the turn that runs too.
pub(super) fn retire(value: &mut Value, over: impl Fn(&Value) -> bool) {
    let Some(asks) = value.get_mut("asks").and_then(Value::as_array_mut) else {
        return;
    };
    let cleared: Vec<_> = asks.extract_if(.., |a| over(a)).collect();
    // The original sender may still be offline when the task closes.
    // Retire its ask draft in the same revision, leaving withdrawals intact.
    if !cleared.is_empty()
        && let Some(events) = value.get_mut("events").and_then(Value::as_array_mut)
    {
        events.retain(|e| {
            let opens = e["kind"] == "evt.roles.asked" || e["body"]["type"] == "ask";
            !opens || !cleared.iter().any(|a| a["id"] == e["about"]["ask"])
        });
        if events.is_empty() {
            value.as_object_mut().unwrap().remove("events");
        }
    }
}

/// Whether `msg` answers or closes one of the asks awaited in `value`.
pub(super) fn releases(by: &Senders, value: &Value, msg: &Message) -> bool {
    bindings::list(value, "asks")
        .iter()
        .any(|a| waiting(a) && settles(by, value, a, msg))
}

/// Give up a wake that the seat of `cfg` does not take, and state that. False: it stays, as
/// its document cannot be read or names another seat.
async fn turn_away(bus: &Bus, cfg: &SeatConfig, d: &Delivery) -> Result<bool> {
    let msg = d.message.as_ref().ok().context("no message")?;
    let (id, name) = (&msg.env.id, &cfg.name);
    let seat = json!(ways::addressee(name, msg)?);
    let key = note_key(id);
    let why = "a wake is the notifier's, to the deputy alone";
    loop {
        let old = bus.hub.doc_get(&key).await?;
        let mut note = match &old {
            Some(doc)
                if !passed::readable(bus, id, &doc.value)
                    || !ways::ours(name, &doc.value["seat"]) =>
            {
                return Ok(false);
            }
            // It is over, and whoever wrote that states it.
            Some(doc) if doc.value.get("end").is_some() => {
                d.ack().await?;
                return Ok(true);
            }
            Some(doc) => doc.value.clone(),
            None => json!({"seat":seat,"note":id,"seq":msg.place.seq}),
        };
        // Decided before, and perhaps not stated yet.
        if note.get(passed::GIVEN_UP).is_some() {
            break;
        }
        ways::settle(&mut note, "refused");
        // Every later override finds this, and one that read the note before loses its
        // revision.
        note[passed::GIVEN_UP] = json!({"at":utc_stamp(bus.hub.clock().now()),"why":why});
        match bus.put(&key, note, old.map(|doc| doc.revision)).await {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => other?,
        };
        break;
    }
    tracing::warn!("{name} takes no wake {id} from {}: {why}", msg.env.sender);
    let of = format!("{name}\0{id}");
    completion::given_up(bus, (id, Some(msg)), &seat, &of, why).await?;
    d.term().await?;
    Ok(true)
}

impl SeatRt {
    pub async fn take_seat(opts: &Options, bus: &Bus, cfg: SeatConfig) -> Result<Option<Self>> {
        let Some(lock) = bus.bound.locks.serve(&opts.data_dir, &cfg.name)? else {
            return Ok(None);
        };
        let now = bus.hub.clock().now();
        let name = format!("doc.bridge.seat.control.{}", cfg.name);
        let old = bus.hub.doc_get(&name).await;
        let old = old.map_err(|e| seat::Unread::undecoded(&name, e))?;
        let value = old
            .as_ref()
            .map(|d| d.value.clone())
            .unwrap_or_else(|| json!({"seat":cfg.seat(),"asks":[],"topics":[],"turns":[]}));
        seat::check(bus, &cfg.name, old.as_ref().map(|d| d.revision), &value)?;
        // Local exclusion allows immediate same-host crash takeover. A new
        // host waits for retirement, release or expiry, then fences by revision.
        if let Some(d) = &old
            && value.get("serving").is_some()
            && value["serving"] != opts.host
            && now - d.created < opts.tuning.seat_lease()
        {
            return Ok(None);
        }
        let mut claimed = recovery::claimed_value(&value, &opts.host);
        if !recovery::seat_write_fits(
            &claimed,
            old.as_ref().map_or(Revision(0), |doc| doc.revision),
        )? {
            return Ok(None);
        }
        let prepared = match completion::prepare(bus, &value).await {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!("takeover of {name} still pending: {error}");
                return Ok(None);
            }
        };
        let mut claimant = opts.host.clone();
        if let Some(old) = &old
            && value["events"]
                .as_array()
                .is_some_and(|events| !events.is_empty())
        {
            let Some(host) = recovery::fence_claim(bus, old, &opts.host).await? else {
                return Ok(None);
            };
            if host != claimant {
                // Finish the original contender's claim if it stopped after
                // sealing replay. Its lease expires on the usual schedule.
                claimed = recovery::claimed_value(&value, &host);
                claimant = host;
            }
        }
        let mut record = Record {
            name,
            revision: old.map(|d| d.revision),
            value: Value::Null,
            lease: None,
            writing: None,
        };
        if claimant != opts.host {
            record.save_if_current(bus, claimed).await?;
            return Ok(None);
        }
        let Some(claimed_at) = record.claim(bus, claimed).await? else {
            return Ok(None);
        };
        let mut activity = Activity::load(
            opts.data_dir
                .join("activity")
                .join(format!("{}.json", cfg.name)),
            claimed_at,
        );
        if !completion::recover(bus, &mut record, Some(&cfg), &mut activity, prepared).await? {
            return Ok(None);
        }
        let inbox = bus
            .hub
            .expiring_control_inbox(
                &format!("control-{}", cfg.name),
                &cfg.name,
                opts.tuning.note_reader_idle(),
            )
            .await?;
        let Some(confirmed) = record.revalidate(bus, claimed_at).await? else {
            return Ok(None);
        };
        let owed = held::Owed::open(&inbox, bus.hub.clock().now());
        let gather = gather::Gather::open(bus.hub.clock().now(), inbox.opened_through);
        let inbox = inbox.deliveries;
        let mut seat = Self {
            cfg,
            _lock: lock,
            activity,
            said: None,
            doc: Arc::new(tokio::sync::Mutex::new(record)),
            topics: BTreeMap::new(),
            unread: BTreeMap::new(),
            ends: BTreeMap::new(),
            held: None,
            keeper: None,
            renewed: false,
            inbox,
            replays: requests::Replays::new(),
            owed,
            gather,
            pending: VecDeque::new(),
            known: Default::default(),
            desk: Default::default(),
            running: None,
            done: None,
            retiring: false,
        };
        seat.keep(bus, confirmed).await?;
        seat.open_topics(bus).await?;
        seat.resume_sends(bus).await?;
        Ok(Some(seat))
    }

    pub(super) async fn renew(&mut self, bus: &Bus) -> Result<()> {
        let mut doc = bus.record(&self.doc).await?;
        let next = doc.value.clone();
        doc.save(bus, next).await
    }

    pub async fn refresh(&mut self, bus: &Bus) -> Result<()> {
        let held = self.held.is_some();
        if !held && self.keeper.is_none() {
            self.renew(bus).await?;
        }
        for d in self
            .pending
            .iter()
            .chain(aside::kept(&self.running, &self.ends))
        {
            d.in_progress().await?;
        }
        if held {
            return Ok(());
        }
        let kept = aside::kept(&self.running, &self.ends);
        let name = &self.cfg.name;
        let look = self.known.look(bus, name, &mut self.pending, kept);
        let gone = look.await?;
        // A note that was moved ends the wait that it answers here too.
        let away = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        let away: Vec<_> = away.filter(|m| self.known.away(m)).cloned().collect();
        for msg in away {
            self.released(bus, &msg).await?;
        }
        for d in gone {
            let msg = d.message.as_ref().ok().context("no message")?;
            if self.known.away(msg) && !self.released(bus, &msg.clone()).await? {
                held::queue(&mut self.pending, d);
            } else {
                d.ack().await?;
            }
        }
        self.reopen_topics(bus).await
    }

    pub async fn on_delivery(&mut self, bus: &Bus, d: Delivery) -> Result<()> {
        if d.subject == gather::TICK {
            return self.ticked(bus, d).await;
        }
        self.owed.given(&d);
        self.gather.came(bus.hub.clock().now(), d.place().seq);
        let Ok(msg) = &d.message else {
            return Ok(d.term().await?);
        };
        use kit::hub::Seat;
        let addressed = match msg.env.recipient() {
            Some(Seat::Control { name } | Seat::Topic { name, .. }) => name == self.cfg.name,
            Some(Seat::Worker { .. }) => false,
            None => d.subject == format!("note.control.{}", self.cfg.name),
        };
        if !addressed || !msg.env.kind.starts_with("note.") {
            return Ok(d.term().await?);
        }
        match passed::arrived(bus, &self.cfg.name, &self.known, d).await? {
            Some((d, moved)) => self.take_in(bus, d, moved).await,
            None => Ok(()),
        }
    }

    /// Queue a note for this seat, or settle it by what its document says.
    /// `moved`: the place of the note that brought it from another seat.
    pub(super) async fn take_in(
        &mut self,
        bus: &Bus,
        d: Delivery,
        moved: Option<kit::Place>,
    ) -> Result<()> {
        let msg = d.message.as_ref().ok().context("no message")?;
        let to = ways::addressee(&self.cfg.name, msg)?;
        // Redelivery replaces the handle, even while the command is out.
        let running = self.running.iter_mut().flat_map(|r| r.deliveries_mut());
        let ends = self.ends.values_mut();
        let ends = ends.filter_map(|(run, _)| run.delivery.as_mut());
        let held = running.chain(&mut self.pending).chain(ends);
        if let Some(held) = held.into_iter().find(|p| p.place() == d.place()) {
            self.known.again(held, d, moved).await?;
        } else {
            let existing = bus.hub.doc_get(&note_key(&msg.env.id)).await?;
            let id = msg.env.id.clone();
            self.known.read(bus, &self.cfg.name, &id, existing.as_ref());
            self.known.came(&d, moved);
            // Its end is read only where its document can be.
            if let Some(existing) = existing {
                if !passed::readable(bus, &id, &existing.value) {
                    held::queue(&mut self.pending, d);
                    return Ok(());
                }
                if let Some(end) = existing.value.get("end") {
                    // Its turn died, and a stop came before the next one.
                    if end["kind"] == "turn" && self.runs_again(&id).await {
                        held::queue(&mut self.pending, d);
                        return Ok(());
                    }
                    let topic = self.topic_of(msg)?;
                    // A drop at a topic's clearing is stated before the note goes.
                    if end["kind"] == "drop"
                        && end.get("cleared").is_some()
                        && !self.known.away(msg)
                    {
                        let name = topic.as_deref().unwrap_or(&self.cfg.name);
                        completion::dropped(bus, name, msg).await?;
                    }
                    // A restart after a topic took the note: the seat's own
                    // asks that it answers are settled before it goes.
                    // So is the wait that a moved note answers.
                    let settled = if self.known.away(msg) {
                        self.released(bus, msg).await?
                    } else {
                        topic.is_none() || self.answered(bus, msg).await?
                    };
                    if !settled {
                        held::queue(&mut self.pending, d);
                        return Ok(());
                    }
                    return Ok(d.ack().await?);
                }
                if self.known.away(msg) {
                    held::queue(&mut self.pending, d);
                    return Ok(());
                }
            }
            completion::taken(bus, &seat::key(&to)?, msg).await?;
            held::queue(&mut self.pending, d);
        }
        Ok(())
    }

    /// State what the seat does now, if that changed or was last stated `seat_alive_s`
    /// ago. This runs at each pass of the loop, which any seat's work causes.
    pub async fn beat(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        let record = bus.record(&self.doc).await?;
        let mut body = json!({"seat":self.cfg.seat(),"role":self.cfg.role,
            "activity":self.activity.advertise()});
        self.bound().stamp_binding(&mut body);
        let queued = self.kept_back(state, &record.value);
        if let Some(profile) = self.cfg.binding.get("profile") {
            body["profile"] = profile.clone();
        }
        let status = if let Some(run) = &self.running {
            body["turn"] = match &run.topic {
                Some(topic) => bound::turn_event(&topic.lock().await.value["turn"]),
                None => record.value["turn"].clone(),
            };
            // Retry receipts are private to the relay, and the asks that the
            // turn's note ended to recovery.
            if let Some(turn) = body["turn"].as_object_mut() {
                turn.remove("question_receipts");
                turn.remove("answers");
                turn.remove("claim");
                // The deputy's, for what follows its turn.
                turn.remove("spoke");
                turn.remove("again");
                turn.remove("more");
                turn.remove(gather::ABOUTS);
                turn.remove(gather::ENDED_BY);
                give_back::hide(turn);
                // Private to the bridge, for evt.roles.run (hgl-ai#5247).
                turn.remove(accounts::TURN_ACCOUNT);
            }
            "busy"
        } else if self.retiring {
            "off"
        } else if state.stopped {
            "stopped"
        } else if state.invalid {
            body["held"] = json!({"reason":passed::UNREAD,"queued":queued});
            "held"
        } else if let Some(why) = self.barred(state) {
            body["held"] = json!({"reason":why,"queued":queued});
            "held"
        } else if deputy::is(&self.cfg) {
            let (status, held) = self.desk.status(state, &self.cfg, queued);
            if let Some(held) = held {
                body["held"] = held;
            }
            status
        } else if let Some(h) = state.holding(&self.cfg, &Value::Null).or_else(|| {
            self.pending
                .iter()
                .find_map(|d| state.holding(&self.cfg, &task(d.message.as_ref().ok()?)))
        }) {
            body["held"] =
                json!({"id":h.id,"rules":state.revision,"reason":h.reason,"queued":queued});
            "held"
        } else if let Some((status, held)) =
            state.login_status(&self.cfg, &Value::Null, queued, bus.hub.clock().now())
        {
            if !held.is_null() {
                body["held"] = held;
            }
            status
        } else if waits_on(&record.value, &self.topics).await {
            "waiting"
        } else {
            "idle"
        };
        body["state"] = json!(status);
        drop(record);
        // Of a turn, what its readers take: the rest of its row changes as it runs.
        let mut news = body.clone();
        if let Some(turn) = body.get("turn") {
            news["turn"] = bound::turn_event(turn);
        }
        let now = bus.hub.clock().now();
        // A clock that was set back gives an age under 0. The seat is stated then, and its
        // time counts from there.
        let recent = |at: Time| at <= now && now - at < state.tuning.seat_alive();
        if let Some((said, at)) = &self.said
            && *said == news
            && recent(*at)
        {
            return Ok(());
        }
        bus.hub.publish(Draft::new("evt.bridge.seat", body)).await?;
        self.said = Some((news, now));
        Ok(())
    }

    pub async fn start_next(
        &mut self,
        bus: &Bus,
        state: &RunState,
        opts: &Options,
        turns: &mut Turns,
        trees: &bound::Trees,
    ) -> Result<()> {
        // Not as a wake comes: the rules can give the deputy's name to another seat later.
        let mut i = 0;
        while let Some(d) = self.pending.get(i).filter(|_| !self.retiring) {
            let msg = d.message.as_ref();
            let astray =
                msg.is_ok_and(|msg| !deputy::takes(&self.cfg, msg) || self.known.given_up(msg));
            if astray && turn_away(bus, &self.cfg, d).await? {
                self.pending.remove(i);
            } else {
                i += 1;
            }
        }
        let deputy = deputy::is(&self.cfg);
        if deputy && !self.retiring {
            self.choose(bus, state).await?;
        }
        if !self.retiring {
            self.follow_ticks(bus, state).await?;
        }
        if self.retiring || self.running.is_some() || self.desk.forgetting {
            return Ok(());
        }
        // No place has room. A `deliver` passes a hold, and gives no room.
        if self.barred(state).is_some() {
            return Ok(());
        }
        if self.close_again(bus, state, opts, turns).await? {
            return Ok(());
        }
        if !deputy::is(&self.cfg) {
            self.reassemble(bus).await?;
            self.survey(bus, state).await?;
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        self.known.confirm(bus, &self.cfg.name).await?;
        let mut doc = bus.record(&self.doc).await?;
        let seat_journal = journal(bus, &doc.name, &doc.value).await?;
        let mut scoped = doc.value.clone();
        replies::scope_waits(bus, &mut scoped).await?;
        let due = gather::Due::of(&self.cfg.role, &state.rules, &doc.value);
        let due = due.through(self.gather.covers());
        let whole = self.gather.whole(bus.hub.clock().now());
        // Leave moved notes in place. Scan each delivery at most once so
        // it cannot block another task in the same admission pass.
        let mut i = 0;
        let mut stays = BTreeMap::new();
        // A note of the deputy waits, and those after it with it.
        let mut behind = false;
        let (key, old, note, found, account, kept) = loop {
            let Some(d) = self.pending.get(i) else {
                return Ok(());
            };
            let own = &doc.value;
            let msg = d.message.as_ref().unwrap();
            let topic = self.topic_of(msg)?;
            let offer = self.desk.offer(&msg.env.id);
            let (kept, admitted) = if deputy {
                (behind || !offer.free, offer.account)
            } else if topic.is_some() {
                (state.holding(&self.cfg, &task(msg)).is_some(), None)
            } else {
                // A `deliver` passes the wait for the tick as it passes a hold.
                let early = due.waits(msg) || (due.with_others(msg) && !whole);
                let held = early || state.holding(&self.cfg, &task(msg)).is_some();
                match state.admit(&self.cfg, &task(msg), bus.hub.clock().now()) {
                    Ok(account) => (held, account),
                    Err(_) => (true, state.logins.account(&self.cfg)),
                }
            };
            // A closure uses the task established by the request. Replies
            // still match the original selectors, which can omit the task.
            let selectors = if work::closes(msg) { &scoped } else { own };
            if (deputy && offer.cfg.is_none())
                || self.owed.holds(msg, bus.hub.clock().now())
                || self.known.stays(msg)
                || (kept && !self.known.delivers(msg))
                || publishing(&bus.senders, selectors, &seat_journal, msg)
            {
                // One that was moved is another seat's.
                behind |= !self.known.away(msg);
                i += 1;
                continue;
            }
            if !releases(&bus.senders, selectors, msg) && blocks(&scoped, msg) {
                // A topic that cannot be read is held. Whether the note is its reply is
                // asked again once a beat has opened it.
                let passes = match for_topic(bus, &self.cfg.name, msg).await {
                    Ok(replies) => replies,
                    Err(error) => {
                        topics::hold(&mut self.unread, error)?;
                        false
                    }
                };
                if !passes {
                    i += 1;
                    continue;
                }
            }
            if let Some(topic) = topic {
                let passes = self.known.delivers(msg);
                let stay = stays.get(&topic);
                if stay.is_some_and(|s: &topics::Stays| s.holds(&bus.senders, own, msg, passes)) {
                    i += 1;
                    continue;
                }
                // The topic's writes take this record in their turn.
                drop(doc);
                match self
                    .on_topic(bus, state, opts, turns, trees, (i, &topic, &mut stays))
                    .await?
                {
                    topics::Taken::Started => return Ok(()),
                    topics::Taken::Waits => i += 1,
                    topics::Taken::Over => {}
                }
                doc = bus.record(&self.doc).await?;
                scoped = doc.value.clone();
                replies::scope_waits(bus, &mut scoped).await?;
                continue;
            }
            let key = note_key(&msg.env.id);
            let old = bus.hub.doc_get(&key).await?;
            // The claim replaces this revision, so what lets the note past the
            // hold is read in it too.
            if kept && !old.as_ref().is_some_and(|old| ways::delivers(&old.value)) {
                behind = true;
                i += 1;
                continue;
            }
            if let Some(old) = &old {
                if !passed::readable(bus, &msg.env.id, &old.value) {
                    behind = true;
                    i += 1;
                    continue;
                }
                // Its statement failed. After the next beat's look it is stated and goes.
                if old.value.get(passed::GIVEN_UP).is_some() {
                    i += 1;
                    continue;
                }
                // Also with its end there: the wait that it answers here is ended
                // before it goes, at the next beat ([`SeatRt::refresh`]).
                if !ways::ours(&self.cfg.name, &old.value["seat"]) {
                    i += 1;
                    continue;
                }
                let again = deputy::owed(own, &msg.env.id).is_some();
                if old.value.get("end").is_some() && !again {
                    d.ack().await?;
                    self.pending.remove(i);
                    continue;
                }
                // A moved note can return to this seat while still queued.
                completion::taken(bus, &self.cfg.name, msg).await?;
            }
            // A reply that its work does not prove stays with its wait.
            let Some(found) = replies::admit(bus, (&doc.name, &doc.value), None, msg).await? else {
                i += 1;
                continue;
            };
            if !deputy && gather::is(msg) {
                let row = deputy::owed(own, &msg.env.id);
                let beside = row.map(|row| gather::beside(&self.pending, row, &msg.env.id));
                let (of, now) = ((msg, d.delivered), bus.hub.clock().now());
                let job = gather::job(&self.cfg, own, state, of, beside.transpose()?, now)?;
                if let Some(why) = gather::too_large(&job, row.is_some())? {
                    self.known.because(&msg.env.id, why);
                    i += 1;
                    continue;
                }
            }
            let (at, note) = match old {
                Some(old) => (Some(old.revision), old.value),
                None => (
                    None,
                    json!({"seat":self.cfg.seat(),"note":msg.env.id,"seq":msg.place.seq}),
                ),
            };
            break (key, at, note, found, admitted, kept);
        };
        let d = self.pending.remove(i).unwrap();
        let msg = d.message.as_ref().unwrap();
        let before = doc.value.clone();
        let mut next = before.clone();
        // The deputy has a binding for each turn, and no topics.
        let offered = self.desk.offer(&msg.env.id).cfg.filter(|_| deputy);
        let cfg = offered.unwrap_or_else(|| self.cfg.clone());
        let none = Value::Null;
        let topics = if deputy { &none } else { &before["topics"] };
        let now = bus.hub.clock().now();
        let mut job = if !deputy && gather::is(msg) {
            let row = deputy::owed(&before, &msg.env.id);
            let beside = row.map(|row| gather::beside(&self.pending, row, &msg.env.id));
            let of = (msg, d.delivered);
            gather::job(&cfg, &before, state, of, beside.transpose()?, now)?
        } else {
            Job::by_rules(&cfg, topics, state, msg, d.delivered, now)
        };
        job.with_account(account.as_deref());
        let thread = deputy::thread_of(msg).map(str::to_owned);
        let wake = deputy::Wake::of(msg);
        let mut again = false;
        if deputy {
            deputy::complete(bus, &mut job, msg, &before).await?;
            deputy::leaves(&mut next, &cfg.binding);
            again = deputy::pay(&mut next, &msg.env.id);
        }
        let mut more = Vec::new();
        if !deputy && gather::is(msg) {
            let row = deputy::owed(&before, &msg.env.id);
            // One that a `deliver` let past the tick or a hold goes alone.
            let first = due.scheduled() && !kept && gather::fits(bus, &self.cfg, msg);
            if row.is_some() || first {
                let (cfg, known, pending) = (&self.cfg, &self.known, &mut self.pending);
                more = gather::others(bus, cfg, known, pending, &mut job, &due, row).await?;
            }
            if let Some(row) = row {
                job.turn["again"] = row.clone();
                again = deputy::pay(&mut next, &msg.env.id);
                if let Some(left) = gather::left(&self.pending, row) {
                    deputy::owe(&mut next, left);
                }
            }
        }
        next["turn"] = job.turn.clone();
        next["turn"]["answers"] = replies::ends(&doc.name, &scoped, msg, found.as_ref());
        job.undo.asks = taken_asks(&before, &next["turn"]["answers"]);
        job.undo.again = deputy::owed(&before, &msg.env.id)
            .filter(|_| again)
            .cloned();
        if let Some(found) = &found {
            replies::claim(&doc.name, &mut next, &msg.env.id, old, found)?;
        }
        if bus.stopping() {
            gather::requeue(&mut self.pending, d, more);
            return Ok(());
        }
        doc.save(bus, next.clone()).await?;
        // A rule, the place, the login's allowance or the reply's work changed during admission.
        // Process it in watch order.
        let changed = !state.basis(&self.cfg.name).stands(bus).await?
            || accounts::unheard(bus, &cfg.binding["account"]).await?
            || match &found {
                Some(found) => {
                    !replies::stands(bus, (&doc.name, &doc.value), None, msg, found).await?
                }
                None => false,
            };
        if changed {
            doc.save(bus, before).await?;
            gather::requeue(&mut self.pending, d, more);
            return Ok(());
        }
        let first = gather::Claim { key, note, at: old };
        let (mut ours, mut lost) = (Vec::new(), Vec::new());
        for (d, claim) in std::iter::once((d, first)).chain(more) {
            if !again && let Ok(msg) = &d.message {
                job.undo.note(&msg.env.id, &claim.note);
            }
            // A note that runs again keeps the end that its first turn wrote.
            if again || claim.write(bus, &job.turn).await? {
                ours.push(d);
            } else {
                lost.push(d);
            }
        }
        if ours.is_empty() {
            doc.save(bus, before).await?;
            drop(doc);
            for d in lost {
                self.take_in(bus, d, None).await?;
            }
            return Ok(());
        }
        if !lost.is_empty() {
            let gone = lost.iter().filter_map(|d| d.message.as_ref().ok());
            let gone: Vec<_> = gone.map(|msg| msg.env.id.clone()).collect();
            gather::trim(&mut next["turn"], &gone);
            job.trim(&gone);
        }
        replies::commit(&doc.name, &mut next);
        if doc.value != next {
            doc.save(bus, next).await?;
        }
        doc.before_start(bus).await?;
        replies::matched(&mut job, &doc.value["turn"]);
        drop(doc);
        let (decision, rx) = mpsc::channel(4);
        let warning = Arc::new(Mutex::new(None));
        let mut relay = crate::note_send::Handler::new(
            bus.direct(),
            cfg.clone(),
            self.doc.clone(),
            (job.id.clone(), job.id.clone()),
            warning.clone(),
        );
        relay.thread = thread;
        relay.wake = wake;
        // Its start is stated once its command runs: a turn that waits for that, and is given
        // back at a stop, says nothing.
        relay.starts = Some(bus.clone());
        self.running = Some(RunningTurn {
            id: job.id.clone(),
            job: job.id.clone(),
            delivery: Some(ours.remove(0)),
            mend: None,
            more: ours,
            topic: None,
            claims: None,
            login: cfg.binding["account"].clone(),
            moved: false,
            decision,
            warning,
            ending: false,
        });
        self.desk.started(&cfg.binding);
        let name = self.cfg.name.clone();
        let program = accounts::Program::roles(opts);
        if let Some(link) = &bus.link {
            link.runs(true);
        }
        turns.spawn(async move { (name, role_service::turn(program, job, relay, rx).await) });
        // Dropped or moved as the turn started: their documents say what becomes of them.
        for d in lost {
            self.take_in(bus, d, None).await?;
        }
        Ok(())
    }
}

pub async fn current(bus: &Bus, revision: u64) -> Result<bool> {
    Ok(bus
        .hub
        .doc_get(RULES)
        .await?
        .is_some_and(|d| d.revision.0 == revision))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stale_retirement_state_cannot_displace_a_legacy_holder() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = Options {
            host: "third".into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let old = p.connect("bridge.first");
        let legacy = p.connect("bridge.second");
        let bus = Bus {
            hub: p.connect("bridge.third"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let mut cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({"host":"second","account":"login","runtime":"codex","family":"gpt","model":"model-a"}),
            text: String::new(),
        };
        let key = "doc.bridge.seat.control.desk";
        old.doc_create(
            key,
            json!({"seat":cfg.seat(),"serving":"first","retiring":true}),
        )
        .await
        .unwrap();
        p.clock.advance(activity::GAP);

        let old = legacy.doc_get(key).await.unwrap().unwrap();
        assert!(legacy.clock().now() - old.created >= activity::GAP);
        let mut claimed = old.value;
        claimed["serving"] = json!("second");
        let claim = legacy
            .doc_update(key, claimed.clone(), old.revision)
            .await
            .unwrap();
        p.hub
            .connect("coordinator")
            .send_note(
                "desk",
                Draft::new("note.assign", json!({"text":"work"})).id("work"),
            )
            .await
            .unwrap();
        let note = legacy.fetch("work").await.unwrap().unwrap();
        let job = Job::new(&cfg, &Value::Null, 1, &note, 1, legacy.clock().now());
        claimed["turn"] = job.turn;
        let running = legacy
            .doc_update(key, claimed.clone(), claim)
            .await
            .unwrap();
        legacy
            .doc_create(
                &note_key("work"),
                json!({"seat":cfg.seat(),"note":"work","seq":note.place.seq,
            "end":{"kind":"turn","turn":job.id,"at":claimed["turn"]["started_at"]}}),
            )
            .await
            .unwrap();
        let refreshed = legacy
            .doc_update(key, claimed.clone(), running)
            .await
            .unwrap();

        cfg.binding["host"] = json!("third");
        let taken = SeatRt::take_seat(&opts, &bus, cfg.clone()).await;
        assert!(taken.unwrap().is_none());
        // The host's own figure says how long it waits for the lease of another.
        opts.tuning.seat_lease_s = 180;
        p.clock.advance(chrono::Duration::seconds(179));
        assert!(SeatRt::take_seat(&opts, &bus, cfg).await.unwrap().is_none());
        let live = bus.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(live.revision, refreshed);
        assert_eq!(live.value, claimed);
    }

    /// Nobody may serve the seat again, so a release leaves nothing of a deputy's death
    /// open. The end of its turn was confirmed long ago, and is not stated again.
    #[tokio::test(start_paused = true)]
    async fn a_release_states_what_a_settled_draft_left_open() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect("bridge.first"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let id = "20261219T120000Z-first-deputy-1";
        let seat = json!({"kind":"control","name":"deputy"});
        let end = json!({"phase":"failed","id":id,"host":"first","seat":seat,
            "role":deputy::ROLE,"family":"gpt","can_write":false,"notes":[{"id":"one"}],
            "started_at":"20261219T120000Z","ended_at":"20261219T120000Z","duration_ms":0,
            "outcome":"failed","ending":{"kind":"restart"}});
        let notice = json!({"note":"one","seat":seat,"kind":"note.said","sender":"owner",
            "state":"ended","end":"turn","turn":id,"reason":"why"});
        let value = json!({"seat":seat,"serving":"first",
            "turns":[{"id":"end","body":end,"model_ran":false,"published":true}],
            "undecided":[{"note":"one","turn":id,"events":["sent"],"notice":notice}]});
        let name = seat::document("deputy");
        let revision = bus.hub.doc_create(&name, value.clone()).await.unwrap();
        let mut doc = Record {
            name: name.clone(),
            revision: Some(revision),
            value,
            lease: None,
            writing: None,
        };
        assert!(doc.release(&bus).await.unwrap());
        let stored = p.hub.stored();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].decode().unwrap().body, notice);
        let live = bus.hub.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(live["turns"][0]["died"], notice);
        for gone in ["serving", "undecided"] {
            assert!(live.get(gone).is_none(), "{gone}");
        }
        assert!(live["turns"][0].get("untold").is_none());
    }

    #[test]
    fn answering_a_question_does_not_bypass_a_build() {
        let task = json!({"repo":"demo","issue":1});
        let value = json!({"asks":[
            {"id":"question","kind":"question","task":task},
            {"id":"build","kind":"build","task":task},
        ]});
        let (env, body) = Draft::new("note.answer", json!({}))
            .about(kit::About {
                ask: Some("question".into()),
                repo: Some("demo".into()),
                issue: Some(1),
                ..Default::default()
            })
            .stamp("owner", &kit::ScriptedClock::at_epoch());
        let msg = Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        };
        let by = Senders::default();
        assert!(settles(&by, &value, &value["asks"][0], &msg));
        assert!(waits(&by, &value, &msg));
    }

    /// A turn from before `answers` is replayed under the rule that admitted
    /// it, so a note that only cites a question leaves it open.
    #[test]
    fn a_replayed_turn_ends_no_question_that_its_note_only_cites() {
        let value = json!({"seat":{"kind":"control","name":"desk"},
            "asks":[{"id":"q-0123abcd","kind":"question"}]});
        let note = |kind: &str, sender: &str| {
            let (env, body) = Draft::new(kind, json!({}))
                .about(kit::About {
                    ask: Some("q-0123abcd".into()),
                    ..Default::default()
                })
                .stamp(sender, &kit::ScriptedClock::at_epoch());
            Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            }
        };
        for (kind, sender) in [
            ("note.assign", "coordinator"),
            ("note.answer", "coordinator"),
        ] {
            assert_eq!(admitted_before(&value, &note(kind, sender)), json!([]));
        }
        let answer = note("note.answer", "owner");
        assert_eq!(admitted_before(&value, &answer), json!(["q-0123abcd"]));
    }

    /// The contract's rows name no task: a worker's asks are of its own.
    #[test]
    fn a_workers_ask_without_a_task_is_of_the_workers_task() {
        let note = |kind: &str, issue: Option<u64>| {
            let about = kit::About {
                repo: issue.map(|_| "demo".into()),
                issue,
                ..Default::default()
            };
            let (env, body) = Draft::new(kind, json!({}))
                .about(about)
                .stamp("coordinator", &kit::ScriptedClock::at_epoch());
            Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            }
        };
        let ask = json!({"id":"build","kind":"build","turn":"before"});
        let mut worker = json!({"asks":[ask],
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12}});
        let by = Senders::default();
        assert!(releases(&by, &worker, &note("note.landed", Some(12))));
        assert!(!releases(&by, &worker, &note("note.landed", Some(13))));
        let ids = closed(&worker, &note("note.landed", Some(12)));
        clear(&mut worker, &ids);
        assert_eq!(worker["asks"], json!([]));
        // Every note of a worker waits behind its build, one of no task too.
        worker["asks"] = json!([ask]);
        assert!(waits(&by, &worker, &note("note.assign", None)));
        worker["asks"][0]["task"] = json!({"repo":"demo","issue":12});
        assert!(waits(&by, &worker, &note("note.assign", None)));
        // A control seat has no task of its own.
        let desk = json!({"asks":[ask],"seat":{"kind":"control","name":"desk"}});
        assert!(!releases(&by, &desk, &note("note.landed", Some(12))));
    }

    #[test]
    fn only_the_matching_bridge_role_can_answer_a_report_ask() {
        let build = "20261218-000000-abcdef";
        let report = |sender: &str, role: &str, of: &str, to: &str| {
            let (mut env, body) =
                Draft::new("note.report", json!({"of":of,"ask":"asked","build":build}))
                    .from_seat("helper", role)
                    .about(kit::About {
                        ask: Some("asked".into()),
                        ..Default::default()
                    })
                    .stamp(sender, &kit::ScriptedClock::at_epoch());
            env.to = Some(to.into());
            Message {
                env,
                body,
                place: kit::Place::new("notes", 1),
            }
        };
        let by = Senders::default();
        let desk = json!({"seat":{"kind":"control","name":"desk"}});
        for (kind, role, other) in [
            ("debug", "debugger", "test-writer"),
            ("tests", "test-writer", "debugger"),
        ] {
            let ask = json!({"id":"asked","kind":kind,"ref":build,"ref_kind":"build"});
            let answers = |msg: Message| settles(&by, &desk, &ask, &msg);
            assert!(answers(report("bridge.local", role, kind, "desk")));
            assert!(!answers(report("coordinator", role, kind, "desk")));
            assert!(!answers(report("bridge.local", other, kind, "desk")));
            assert!(!answers(report("bridge.local", role, "other", "desk")));
            assert!(!answers(report("bridge.local", role, kind, "helpdesk")));
            let mut unrelated = ask.clone();
            unrelated["ref"] = json!("20261218-000000-fedcba");
            let msg = report("bridge.local", role, kind, "desk");
            assert!(!settles(&by, &desk, &unrelated, &msg));
        }
    }
}
