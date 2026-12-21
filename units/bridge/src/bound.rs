//! The workers bound to this host, and every worker or topic with a copy of a
//! session here. The document decides: a worker's notes are taken only while
//! its binding in force names this host.
use super::*;
use bindings::list;
use kit::hub::Seat;
use sha2::{Digest, Sha256};

/// One record per bound document in this process, so its writers take turns.
#[derive(Default)]
pub(super) struct Documents(Mutex<BTreeMap<String, Document>>);

impl Documents {
    pub fn open(&self, name: &str) -> Document {
        let mut open = self.0.lock().unwrap();
        open.entry(name.into())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(Record {
                    name: seat::document(name),
                    revision: None,
                    value: Value::Null,
                    writing: None,
                }))
            })
            .clone()
    }
}

pub(super) struct Bound {
    pub name: String,
    seat: Seat,
    pub doc: Document,
    /// The newest value this loop knows, and its revision.
    pub seen: Value,
    at: Revision,
    watch: kit::Revisions,
    /// Held, with the lock, only while a worker's binding in force is here.
    inbox: Option<kit::Deliveries>,
    _lock: Option<FileLock>,
    activity: Activity,
    pending: VecDeque<Delivery>,
    pub running: Option<RunningTurn>,
    replays: requests::Replays,
    pub chore: chores::Chore,
    said: Value,
}

pub(super) enum Step {
    Changed(Doc),
    Note(Box<Delivery>),
    Replayed,
}

/// The same event for the same fact. A copy that is on the hub stands, though
/// the rules that named the runtime and the family changed since.
pub(super) async fn state_once(
    bus: &Bus,
    what: &str,
    seat: &str,
    number: &Value,
    body: Value,
) -> Result<()> {
    bus.check("evt.bridge.seat.v1", &body)?;
    let id = format!("{what}-{:x}", Sha256::digest(format!("{seat}\0{number}")));
    if bus.hub.fetch(&id).await?.is_none() {
        bus.hub
            .publish(Draft::new("evt.bridge.seat", body).id(id))
            .await?;
    }
    Ok(())
}

/// The part of evt.bridge.seat that a binding gives.
pub(super) fn seat_event(name: &str, binding: &Value, rules: &Value, state: &str) -> Result<Value> {
    let seat = seat::parts(name)?;
    let role = match &seat {
        Seat::Worker { role, .. } => seat::role(role).into(),
        Seat::Topic { name, .. } | Seat::Control { name } => control_role(rules, name),
    };
    let mut body = json!({"host":binding["host"],"seat":seat,"role":role,"state":state,
        "task":seat::task(&seat)});
    if let (Some(account), Some(model)) = (binding["account"].as_str(), binding["model"].as_str()) {
        body["account"] = json!(account);
        body["model"] = json!(model);
        for (key, value) in [
            ("runtime", &rules["accounts"][account]["runtime"]),
            ("family", &rules["models"][model]["family"]),
        ] {
            if value.is_string() {
                body[key] = value.clone();
            }
        }
    }
    Ok(body)
}

fn control_role(rules: &Value, name: &str) -> Value {
    list(rules, "seat")
        .iter()
        .find(|row| row["name"] == name)
        .map_or(json!("designer"), |row| row["role"].clone())
}

async fn state_bound(bus: &Bus, name: &str, binding: &Value, rules: &Value) -> Result<()> {
    let mut body = seat_event(name, binding, rules, "bound")?;
    let mut bound = json!({"number":binding["number"],"host":binding["host"]});
    for (key, from) in [
        ("account", "account"),
        ("model", "model"),
        ("level", "level"),
        ("reason", "level_reason"),
    ] {
        if let Some(value) = binding.get(from) {
            bound[key] = value.clone();
        }
    }
    body["binding"] = bound;
    state_once(bus, "bound", name, &binding["number"], body).await
}

/// What stands in the way of a turn in a tree.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Tree {
    Free,
    /// Another worker owes a round end there, or waits on a build of it.
    Kept,
    /// A turn of another worker runs there.
    Busy,
}

impl Bound {
    async fn open(bus: &Bus, opts: &Options, name: &str) -> Result<Self> {
        let doc = bus.bound.open(name);
        let (seen, at) = {
            let mut doc = doc.lock().await;
            doc.reload(bus).await?;
            (doc.value.clone(), doc.revision.unwrap_or(Revision(0)))
        };
        let seat = seat::parts(name)?;
        ensure!(seen.is_null() || seen["seat"] == json!(seat), "wrong seat");
        let path = opts
            .data_dir
            .join("activity")
            .join(format!("{}.json", seat::file(name)));
        Ok(Self {
            name: name.into(),
            seat,
            doc,
            seen,
            at,
            watch: bus.hub.doc_watch(&seat::document(name)).await?,
            inbox: None,
            _lock: None,
            activity: Activity::load(path, bus.hub.clock().now()),
            pending: VecDeque::new(),
            running: None,
            replays: requests::Replays::new(),
            chore: Default::default(),
            said: Value::Null,
        })
    }

    pub fn here(&self, host: &str) -> bool {
        bindings::host(&self.seen) == Some(host)
    }

    pub fn serves(&self, host: &str) -> bool {
        self.inbox.is_some() && self.here(host)
    }

    fn over(&self) -> bool {
        self.seen["cleared"] == true || self.seen.get("ended").is_some()
    }

    /// Whether this host still has something to do for the seat.
    fn kept(&self, host: &str) -> bool {
        self.running.is_some()
            || (self.here(host) && (self.worker() || self.seen["cleared"] != true))
            || bindings::unreleased(&self.seen).any(|b| b["host"] == host)
            || (!self.over() && bindings::owing(&self.seen, host).next().is_some())
    }

    fn worker(&self) -> bool {
        matches!(self.seat, Seat::Worker { .. })
    }

    /// Take the worker's notes, after the turn that a restart cut short is over.
    async fn take(&mut self, bus: &Bus, opts: &Options, rules: &Value) -> Result<()> {
        let host = bus.host()?;
        if !self.worker() || !self.here(host) || self.inbox.is_some() || self.running.is_some() {
            return Ok(());
        }
        let file = seat::file(&self.name);
        let path = opts.data_dir.join("seats").join(format!("{file}.lock"));
        let Some(lock) = FileLock::try_exclusive(&path)? else {
            return Ok(());
        };
        if self.seen.get("turn").is_some() {
            self.activity.turn_ended(bus.hub.clock().now());
        }
        work::recover(bus, &self.doc).await?;
        self.look(bus).await?;
        let Some(binding) = bindings::in_force(&self.seen).filter(|b| b["host"] == host) else {
            return Ok(());
        };
        // The bridge can stop between the bind's write and its statement.
        if self.seen["cleared"] != true
            && !list(&self.seen, "turns")
                .iter()
                .any(|t| t["body"]["binding"] == binding["number"])
        {
            state_bound(bus, &self.name, binding, rules).await?;
        }
        let durable = format!("seat-{:x}", Sha256::digest(&self.name));
        let filters = self.seat.note_filters().map_err(anyhow::Error::msg)?;
        self.inbox = Some(bus.hub.consume(&durable, &filters).await?);
        self._lock = Some(lock);
        self.resume(bus).await
    }

    /// Read the document again after a write of this process.
    pub async fn look(&mut self, bus: &Bus) -> Result<()> {
        let mut doc = self.doc.lock().await;
        doc.reload(bus).await?;
        if let Some(at) = doc.revision.filter(|at| *at > self.at) {
            self.at = at;
            self.seen = doc.value.clone();
        }
        Ok(())
    }

    async fn changed(&mut self, host: &str, doc: Doc) -> Result<()> {
        if doc.revision > self.at {
            self.at = doc.revision;
            self.seen = doc.value;
        }
        if !self.here(host) && self.inbox.is_some() {
            // The next host's bridge reads the same inbox. Give it at once
            // what this one took and did not start.
            for d in self.pending.drain(..) {
                d.nak(std::time::Duration::ZERO).await?;
            }
            self.inbox = None;
            self._lock = None;
            self.replays.abort_all();
            self.said = Value::Null;
        }
        Ok(())
    }

    async fn resume(&mut self, bus: &Bus) -> Result<()> {
        if self.replays.is_empty() && self.serves(bus.host()?) && !self.over() {
            let running = self.running.as_ref().map(|r| r.id.as_str());
            requests::resume(bus, &self.name, &self.doc, running, &mut self.replays).await?;
        }
        Ok(())
    }

    async fn beat(&mut self, bus: &Bus) -> Result<()> {
        for d in self
            .pending
            .iter()
            .chain(self.running.as_ref().and_then(|r| r.delivery.as_ref()))
        {
            d.in_progress().await?;
        }
        self.chore.rested();
        if self.serves(bus.host()?) {
            self.activity.serving(bus.hub.clock().now());
            self.said = Value::Null;
            self.look(bus).await?;
            self.resume(bus).await?;
        }
        Ok(())
    }

    async fn on_delivery(&mut self, bus: &Bus, d: Delivery) -> Result<()> {
        let Ok(msg) = &d.message else {
            return Ok(d.term().await?);
        };
        if msg.env.recipient().as_ref() != Some(&self.seat) {
            return Ok(d.term().await?);
        }
        if let Some(run) = &mut self.running
            && let Some(old) = &mut run.delivery
            && old.place() == d.place()
        {
            *old = d;
            return Ok(());
        }
        if let Some(old) = self.pending.iter_mut().find(|p| p.place() == d.place()) {
            *old = d;
            return Ok(());
        }
        let note = bus.hub.doc_get(&dispatch::note_key(&msg.env.id)).await?;
        if let Some(end) = note.as_ref().and_then(|n| n.value.get("end")) {
            if end["kind"] == "drop" && end.get("cleared").is_some() {
                completion::dropped(bus, &self.name, msg).await?;
            }
            return Ok(d.ack().await?);
        }
        completion::taken(bus, &self.name, msg).await?;
        self.pending.push_back(d);
        Ok(())
    }

    pub async fn finish(&mut self, bus: &Bus, out: Result<TurnOut>) -> Result<()> {
        let run = self.running.take().context("no running turn")?;
        let out = out.unwrap_or_else(|error| {
            tracing::warn!("a turn of {} gave no result: {error}", self.name);
            TurnOut::failed("crashed")
        });
        if !work::finish(bus, &self.doc, &run.id, out).await? {
            tracing::warn!("a bind decided the end of {}", run.id);
        }
        self.activity.turn_ended(bus.hub.clock().now());
        self.look(bus).await?;
        // The note's end is durable, so a copy that comes again is only acked.
        if let Some(d) = run.delivery
            && let Err(error) = d.ack().await
        {
            tracing::warn!("ack of a finished note: {error}");
        }
        self.resume(bus).await
    }

    /// A cleared worker starts no turn. Each note that comes for it is dropped.
    async fn drop_notes(&mut self, bus: &Bus) -> Result<()> {
        if let Some(at) = self.seen["cleared_by"]["revision"].as_u64() {
            while let Some(d) = self.pending.front() {
                let msg = d.message.as_ref().unwrap();
                drop_note(bus, &self.name, at, msg).await?;
                d.ack().await?;
                self.pending.pop_front();
            }
        }
        Ok(())
    }

    async fn start_next(
        &mut self,
        bus: &Bus,
        state: &RunState,
        opts: &Options,
        turns: &mut Turns,
        tree: Tree,
    ) -> Result<()> {
        let host = bus.host()?;
        if self.running.is_some()
            || !self.serves(host)
            || self.over()
            || self.seen.get("turn").is_some()
            || tree == Tree::Busy
        {
            return Ok(());
        }
        let debt = bindings::owing(&self.seen, host)
            .next()
            .filter(|t| !bindings::attempted(&self.seen, &t["id"]));
        if debt.is_none() && (self.pending.is_empty() || tree != Tree::Free) {
            return Ok(());
        }
        let cfg = match work::config(&self.name, &self.seen, &state.rules, None) {
            Ok(cfg) => cfg,
            Err(error) => {
                tracing::warn!("{} starts no turn: {error}", self.name);
                return Ok(());
            }
        };
        if state.holding(&cfg, &seat::task(&self.seat)).is_some() {
            return Ok(());
        }
        let rules = state.revision;
        if debt.is_some() {
            let order = work::Order {
                cfg: &cfg,
                value: &self.seen,
                control: None,
                note: None,
                rules,
            };
            let job = order.job(bus).await?.context("no job")?;
            if matches!(
                work::begin(bus, &self.doc, &job, None, rules).await?,
                work::Begun::Started
            ) {
                let (doc, name) = (self.doc.clone(), self.name.clone());
                self.running = Some(work::run(bus, opts, cfg, doc, job, name, turns));
            }
            return self.look(bus).await;
        }
        let journal = dispatch::journal(bus, &seat::document(&self.name), &self.seen).await?;
        let asks = list(&self.seen, "asks");
        let mut i = 0;
        while let Some(d) = self.pending.get(i) {
            let msg = d.message.as_ref().unwrap();
            if dispatch::waits(asks, msg) || dispatch::publishing(&self.seen, &journal, msg) {
                i += 1;
                continue;
            }
            let order = work::Order {
                cfg: &cfg,
                value: &self.seen,
                control: None,
                note: Some((msg, d.delivered)),
                rules,
            };
            let Some(job) = order.job(bus).await? else {
                tracing::warn!("{} waits for the text of its task", self.name);
                return Ok(());
            };
            match work::begin(bus, &self.doc, &job, Some(msg), rules).await? {
                work::Begun::Started => {
                    let (doc, name) = (self.doc.clone(), self.name.clone());
                    let mut run = work::run(bus, opts, cfg, doc, job, name, turns);
                    run.delivery = self.pending.remove(i);
                    self.running = Some(run);
                    return self.look(bus).await;
                }
                work::Begun::Over => {
                    d.ack().await?;
                    self.pending.remove(i);
                }
                // The watch gives the write that came between.
                work::Begun::Not => i += 1,
            }
        }
        Ok(())
    }

    /// Published on a change, and with the bridge's own beat.
    async fn advertise(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        if !self.serves(bus.host()?) || self.over() {
            return Ok(());
        }
        let binding = bindings::in_force(&self.seen).context("no binding")?;
        let mut body = seat_event(&self.name, binding, &state.rules, "idle")?;
        body["activity"] = json!(self.activity.advertise());
        body["binding"] = json!({"number":binding["number"],"host":binding["host"]});
        let hold = work::config(&self.name, &self.seen, &state.rules, None)
            .ok()
            .and_then(|cfg| state.holding(&cfg, &seat::task(&self.seat)));
        let queued = self.pending.len();
        let status = if self.running.is_some() {
            body["turn"] = turn_event(&self.seen["turn"]);
            "busy"
        } else if state.stopped {
            "stopped"
        } else if state.invalid {
            body["held"] = json!({"reason":"the rules could not be read","queued":queued});
            "held"
        } else if let Some(h) = hold {
            body["held"] =
                json!({"id":h.id,"rules":state.revision,"reason":h.reason,"queued":queued});
            "held"
        } else if list(&self.seen, "asks").iter().any(dispatch::waiting) {
            "waiting"
        } else {
            "idle"
        };
        body["state"] = json!(status);
        if body["turn"].is_null() {
            body.as_object_mut().unwrap().remove("turn");
        }
        if body != self.said {
            bus.hub
                .publish(Draft::new("evt.bridge.seat", body.clone()))
                .await?;
            self.said = body;
        }
        Ok(())
    }
}

/// The contract's fields of a running turn, without the bridge's own.
pub(super) fn turn_event(turn: &Value) -> Value {
    if turn.is_null() {
        return Value::Null;
    }
    let mut event = json!({});
    for key in ["id", "started_at", "notes", "end_id", "binding", "task"] {
        if let Some(value) = turn.get(key) {
            event[key] = value.clone();
        }
    }
    event
}

/// A note of a cleared seat ends as a drop that names the clearing.
pub(super) async fn drop_note(bus: &Bus, name: &str, at: u64, msg: &Message) -> Result<()> {
    let key = dispatch::note_key(&msg.env.id);
    loop {
        let old = bus.hub.doc_get(&key).await?;
        let mut note = old.as_ref().map_or_else(
            || json!({"seat":msg.env.recipient(),"note":msg.env.id,"seq":msg.place.seq}),
            |d| d.value.clone(),
        );
        if note.get("end").is_some() {
            break;
        }
        note["end"] = json!({"kind":"drop","cleared":{"revision":at},
            "at":utc_stamp(bus.hub.clock().now())});
        bus.check("doc.bridge.note.v1", &note)?;
        match bus.put(&key, note, old.map(|d| d.revision)).await {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => {
                other?;
                break;
            }
        }
    }
    completion::dropped(bus, name, msg).await
}

pub(super) async fn next(bound: &mut BTreeMap<String, Bound>) -> (String, Result<Step>) {
    let mut next: FuturesUnordered<_> = bound
        .iter_mut()
        .map(|(name, b)| async move {
            let note = async {
                match &mut b.inbox {
                    Some(inbox) => inbox.next().await,
                    None => futures::future::pending().await,
                }
            };
            let step = tokio::select! {
                doc = b.watch.next() => doc
                    .context("seat watch ended")
                    .and_then(|d| Ok(Step::Changed(d?))),
                d = note => d
                    .context("inbox ended")
                    .and_then(|d| Ok(Step::Note(Box::new(d?)))),
                Some(done) = b.replays.join_next(), if !b.replays.is_empty() => match done {
                    Err(e) if e.is_cancelled() => Ok(Step::Replayed),
                    done => done
                        .context("replay ended")
                        .and_then(|r| r)
                        .map(|()| Step::Replayed),
                },
            };
            (name.clone(), step)
        })
        .collect();
    match next.next().await {
        Some(step) => step,
        None => futures::future::pending().await,
    }
}

impl Bridge {
    /// Every worker and topic that a document gives this host work for.
    pub(super) async fn find_bound(&mut self) -> Result<()> {
        for key in self.bus.hub.doc_keys(seat::SEATS).await? {
            let name = seat::name_of(&key);
            if seat::is_bound(name) {
                self.track(name).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn track(&mut self, name: &str) -> Result<()> {
        if !self.bound.contains_key(name) {
            let bound = Bound::open(&self.bus, &self.opts, name).await?;
            self.bound.insert(name.into(), bound);
        }
        let bound = self.bound.get_mut(name).unwrap();
        bound.look(&self.bus).await?;
        bound.take(&self.bus, &self.opts, &self.state.rules).await
    }

    pub(super) async fn beat_bound(&mut self) -> Result<()> {
        for bound in self.bound.values_mut() {
            bound.beat(&self.bus).await?;
            bound.take(&self.bus, &self.opts, &self.state.rules).await?;
        }
        Ok(())
    }

    pub(super) async fn step_bound(&mut self, name: &str, step: Step) -> Result<()> {
        let bound = self.bound.get_mut(name).context("no such worker")?;
        match step {
            Step::Replayed => Ok(()),
            Step::Note(d) => bound.on_delivery(&self.bus, *d).await,
            Step::Changed(doc) => {
                bound.changed(&self.opts.host, doc).await?;
                bound.take(&self.bus, &self.opts, &self.state.rules).await
            }
        }
    }

    /// Whether another worker's turn, debt or wait keeps this worker's tree.
    fn tree(&self, name: &str) -> Tree {
        let host = self.opts.host.as_str();
        let tree = |b: &Bound| seat::tree(&b.seat, host);
        let own = tree(&self.bound[name]);
        self.bound
            .values()
            .filter(|b| b.name != name && tree(b) == own)
            .map(|b| {
                let here = b.here(host);
                if b.running.is_some() || (here && b.seen.get("turn").is_some()) {
                    Tree::Busy
                } else if !b.over()
                    && (bindings::owing(&b.seen, host).next().is_some()
                        || (here && list(&b.seen, "asks").iter().any(dispatch::waiting)))
                {
                    Tree::Kept
                } else {
                    Tree::Free
                }
            })
            .fold(Tree::Free, |a, b| if b > a { b } else { a })
    }

    pub(super) async fn reconcile_bound(&mut self, start: bool) -> Result<()> {
        let host = self.opts.host.clone();
        let topics: Vec<_> = self
            .seats
            .values()
            .flat_map(|seat| seat.topics.keys().cloned())
            .filter(|name| !self.bound.contains_key(name))
            .collect();
        for name in topics {
            let bound = Bound::open(&self.bus, &self.opts, &name).await?;
            self.bound.insert(name, bound);
        }
        self.bound.retain(|_, b| b.kept(&host));
        let names: Vec<_> = self.bound.keys().cloned().collect();
        for name in names {
            let tree = self.tree(&name);
            let bound = self.bound.get_mut(&name).unwrap();
            bound.drop_notes(&self.bus).await?;
            if start {
                bound
                    .start_next(&self.bus, &self.state, &self.opts, &mut self.turns, tree)
                    .await?;
            }
            bound.advertise(&self.bus, &self.state).await?;
            self.start_chore(&name);
        }
        Ok(())
    }

    pub(super) fn bind_fits(&self, msg: &Message) -> std::result::Result<(), &'static str> {
        if msg.env.sender != "coordinator" {
            return Err("only the coordinator binds a worker");
        }
        if msg.env.v != 1 || self.bus.check("req.bridge.bind.v1", &msg.body).is_err() {
            return Err("invalid bind request");
        }
        // The hub gives a request to the host it names. Never answer for another.
        if msg.body["host"] != *msg.env.host.as_deref().unwrap_or(&self.opts.host) {
            return Err("the bind is for another host");
        }
        Ok(())
    }

    pub(super) async fn bind(&mut self, msg: &Message) -> Result<Reply> {
        if let Err(why) = self.bind_fits(msg) {
            return Ok(Reply::refused(why));
        }
        let body = &msg.body;
        let worker: Seat = serde_json::from_value(body["worker"].clone())?;
        let Ok(name) = seat::key(&worker) else {
            return Ok(Reply::refused("invalid worker"));
        };
        if !matches!(worker, Seat::Worker { .. }) {
            return Ok(Reply::refused("only a worker is bound"));
        }
        let host = body["host"].as_str().context("no host")?;
        let void = body["void"] == true;
        let now = self.bus.hub.clock().now();
        let record = self.bus.bound.open(&name);
        {
            let mut doc = record.lock().await;
            loop {
                doc.reload(&self.bus).await?;
                let old = doc.revision.is_some().then_some(&doc.value);
                match bindings::bind(old, body, &msg.env.id, host, now)? {
                    bindings::Bind::Done => break,
                    bindings::Bind::Refused(why) => return Ok(Reply::refused(why)),
                    bindings::Bind::Write(next) => {
                        if !void {
                            if self.state.invalid || self.state.rules.is_null() {
                                return Ok(Reply::refused("the rules could not be read"));
                            }
                            if let Err(why) = bindings::fits(&self.state.rules, body, host) {
                                return Ok(Reply::refused(why));
                            }
                        }
                        if doc.save_if_current(&self.bus, next).await? {
                            break;
                        }
                    }
                }
            }
            // An end that this write or an earlier bridge decided goes out first.
            work::publish_ends(&self.bus, &mut doc).await?;
            if !void
                && let Some(binding) = list(&doc.value, "bindings")
                    .iter()
                    .find(|b| b["step"] == body["step"])
            {
                state_bound(&self.bus, &name, binding, &self.state.rules).await?;
            }
        }
        if !void && host == self.opts.host {
            self.track(&name).await?;
        }
        Ok(Reply::done())
    }
}
