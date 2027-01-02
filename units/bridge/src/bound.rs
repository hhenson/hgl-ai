//! The workers bound to this host, and every worker or topic with a copy of a
//! session here. The document decides: a worker's notes are taken only while
//! its binding in force names this host. A seat whose step fails is set aside
//! until the next beat; the host's other seats go on.
use super::*;
use bindings::list;
use kit::hub::Seat;
use sha2::{Digest, Sha256};
use std::sync::Weak;

/// The repository part of the key under which a reservation holds every
/// tree of this host.
const ANY_TREE: &str = "*";

/// One record per bound document in this process, so its writers take turns.
/// A record lives as long as a seat or a task holds it.
#[derive(Default)]
pub(super) struct Documents {
    pub turns: routing::Index,
    pub sessions: chores::Sessions,
    open: Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<Record>>>>,
    /// The claims on trees that a recovery found, for the next pass of the loop to free.
    pub left: Mutex<Vec<claims::Claim>>,
    /// Whose trees a start asks for while no listing has told.
    pub holders: claims::Holders,
    /// Which seats, control seats too, this process may write for.
    pub locks: lock::SeatLocks,
    /// Held by a direct reader update until the hub answers, even
    /// if its caller is cancelled. The sweep is joined separately.
    pub retiring_reader: Arc<tokio::sync::Mutex<()>>,
    /// What the builder's and the tester's records are of, for the replies to asks.
    pub kin: replies::Kin,
    /// Why the replies that wait here are not proven.
    pub refusals: refusals::Refusals,
    /// Refresh under the turn's tree reservation, including after restart.
    pub conflicts: tokio::sync::OnceCell<kit::Held>,
}

impl Documents {
    pub fn open(&self, name: &str) -> Document {
        let mut open = self.open.lock().unwrap();
        if let Some(doc) = open.get(name).and_then(Weak::upgrade) {
            return doc;
        }
        open.retain(|_, doc| doc.strong_count() > 0);
        let doc = Arc::new(tokio::sync::Mutex::new(Record {
            name: seat::document(name),
            revision: None,
            value: Value::Null,
            lease: None,
            writing: None,
        }));
        open.insert(name.into(), Arc::downgrade(&doc));
        doc
    }
}

/// The next step to retry if a beat ends during a worker check.
/// Steps that can act on a binding read it again under the seat lock.
#[derive(Default, Clone, Copy, PartialEq)]
enum Maintenance {
    #[default]
    Beat,
    Notes,
    Refresh,
    Observe,
    Settle,
    Statements,
    Recover,
    Open,
    Resume,
}

type Verdict = (Vec<Value>, Vec<Value>);
type Checked = (Verdict, replies::Reads);

/// Only the loop polls this future. A beat can interrupt a proof between
/// any two reads without losing its place or starting a background task.
pub(super) struct Judgment {
    at: Revision,
    key: String,
    notes: Arc<Vec<Message>>,
    work: futures::future::BoxFuture<'static, Checked>,
    paused: bool,
    checking: bool,
}

impl Judgment {
    pub(super) fn new<'a>(
        bus: &Bus,
        name: &str,
        at: Revision,
        value: &Value,
        messages: impl Iterator<Item = &'a Message>,
    ) -> Self {
        let notes = Arc::new(messages.cloned().collect::<Vec<_>>());
        let snapshot = notes.clone();
        let key = seat::document(name);
        let (bus, name, value) = (bus.clone(), name.to_owned(), value.clone());
        let work =
            Box::pin(
                async move { replies::tracked(Self::judge(&bus, &name, &value, &snapshot)).await },
            );
        Self {
            at,
            key,
            notes,
            work,
            paused: false,
            checking: false,
        }
    }

    pub(super) async fn finish(&mut self, bus: &Bus, until: Option<Time>) -> Option<Verdict> {
        loop {
            let (verdict, mut reads) = if let Some(until) = until {
                let clock = bus.hub.clock();
                tokio::select! {
                    biased;
                    ()=clock.until(until)=>{self.paused=true;return None;}
                    result=&mut self.work=>result,
                }
            } else {
                (&mut self.work).await
            };
            if self.checking || !self.paused || verdict.0.is_empty() {
                return Some(verdict);
            }
            // Check both the seat and the records behind a resumed proof.
            // Admission still checks the reply again before claiming it.
            reads.remember(self.key.clone(), self.at);
            let bus = bus.clone();
            self.checking = true;
            self.work = Box::pin(async move {
                let current = reads.current(&bus).await;
                (
                    if current { verdict } else { Verdict::default() },
                    replies::Reads::default(),
                )
            });
        }
    }

    async fn judge(bus: &Bus, name: &str, value: &Value, messages: &[Message]) -> Verdict {
        let (mut ended, mut given_up) = (Vec::new(), Vec::new());
        // Whether the work is over is the same for each of them, however many wait. The
        // admission asks for its own.
        let assign = messages.iter().find(|msg| dispatch::assigns(value, msg));
        let refusals = &bus.bound.refusals;
        for msg in messages {
            refusals.forget_over(&msg.env.id, value);
        }
        for ask in list(value, "asks").iter().filter(|a| dispatch::waiting(a)) {
            for msg in messages {
                let note = &msg.env.id;
                let proven = match replies::weigh(bus, value, ask, msg).await {
                    Ok(replies::Weighed::Proven(_)) => {
                        refusals.clear(note);
                        true
                    }
                    Ok(replies::Weighed::Unrelated) => false,
                    Ok(replies::Weighed::Refused(why)) => {
                        refusals.refuse(note, name, ask, &why);
                        false
                    }
                    Err(error) if error.is::<replies::Pending>() => false,
                    Err(error) => {
                        refusals.refuse(note, name, ask, &refusals::unread(&error));
                        false
                    }
                };
                if proven || dispatch::closes(value, ask, msg) {
                    ended.push(ask["id"].clone());
                    break;
                }
            }
            if ended.contains(&ask["id"]) {
                continue;
            }
            if let Some(msg) = assign
                && replies::gives_up(bus, value, ask, msg).await
            {
                ended.push(ask["id"].clone());
                given_up.push(ask["id"].clone());
            }
        }
        (ended, given_up)
    }
}

struct Statement {
    at: Revision,
    number: u64,
    send: futures::future::BoxFuture<'static, Result<()>>,
}

// Keep the durable snapshot and its outstanding reads together. No delivery
// can enter through this reader until the opening count has been reconciled.
struct Opening {
    inbox: kit::Deliveries,
    owed: held::Owed,
    checks: VecDeque<futures::future::BoxFuture<'static, Result<Option<u64>>>>,
}

pub(super) struct Bound {
    // A parked recover future could hold the document mutex against the
    // seat loop. Let it run under the seat lock until this worker joins it.
    recovery: tokio::task::JoinSet<Result<()>>,
    creating: Option<futures::future::BoxFuture<'static, kit::hub::Result<kit::hub::NoteInbox>>>,
    opening: Option<Opening>,
    pub(super) reports: unreported::Lookups,
    statement: Option<Statement>,
    maintenance: Maintenance,
    pub name: String,
    seat: Seat,
    pub doc: Document,
    /// The newest value this loop knows, and its revision.
    pub seen: Value,
    at: Revision,
    watch: Option<kit::Revisions>,
    /// Held only while a worker's binding in force is here.
    inbox: Option<kit::Deliveries>,
    /// Without it this bridge only reads the seat: another one of this host may act for
    /// it. It is held through each step that writes or publishes, and as long as
    /// something of the seat is here.
    lock: Option<Arc<SeatLock>>,
    /// Another bridge of this host had the lock at the last try.
    elsewhere: bool,
    activity: Activity,
    /// Its file is to be read: nothing is of it yet, or another bridge wrote it since.
    unloaded: bool,
    /// What the open inbox had given before it opened.
    owed: held::Owed,
    /// Its inbox was closed by a failure, or never opened for one: notes can have come
    /// meanwhile that are not here.
    aside: bool,
    pub(super) pending: VecDeque<Delivery>,
    /// Wrong-branch Ready refusals waiting for a no-model mend turn.
    pub(super) mends: VecDeque<Delivery>,
    verification: resume::Verification,
    known: passed::Known,
    /// Why the seat was set aside, for health, until a step of it goes well.
    wrong: Option<String>,
    /// Its document cannot be read: `seen` is the last one that could.
    pub unread: Option<seat::Unread>,
    /// The waits that a note taken here ends, as last judged.
    ended: Vec<Value>,
    judgment: Option<Judgment>,
    /// Those of them that an `assign` ends, their work being over with no result.
    given_up: Vec<Value>,
    /// Notes held until what became of them is known and out: each with the
    /// turn that admitted it, or none while its document is not read yet. A
    /// failed read or acknowledgement leaves it here.
    settling: Vec<(Option<Value>, Delivery)>,
    pub running: Option<RunningTurn>,
    /// The result of the running turn, whose end is still to be written.
    done: Option<TurnOut>,
    replays: requests::Replays,
    pub chore: chores::Chore,
    said: Value,
    /// The beats since it was stated.
    unchanged: u32,
    /// The binding whose statement as bound is on the hub.
    /// The bindings whose statement this bridge has made or found.
    stated: std::collections::BTreeSet<u64>,
    /// Beats since a cleared worker's last note.
    quiet: u32,
    /// The bridge was told to stop: no inbox opens here again ([`leaving`]).
    leaving: bool,
}

pub(super) enum Step {
    Changed(Doc),
    Note(Box<Delivery>),
    Replayed,
    Verified,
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
    state_at(bus, what, seat, number, body, None).await
}

async fn state_at(
    bus: &Bus,
    what: &str,
    seat: &str,
    number: &Value,
    body: Value,
    at: Option<Revision>,
) -> Result<()> {
    bus.check("evt.bridge.seat.v1", &body)?;
    let id = format!("{what}-{:x}", Sha256::digest(format!("{seat}\0{number}")));
    if bus.hub.fetch(&id).await?.is_none() {
        if let Some(at) = at {
            let live = bus
                .hub
                .doc_get(&seat::document(seat))
                .await?
                .context("worker disappeared")?;
            ensure!(
                live.revision == at && bindings::host(&live.value) == Some(bus.host()?),
                "worker changed before binding statement"
            );
        }
        bus.hub
            .publish(Draft::new("evt.bridge.seat", body).id(id))
            .await?;
    }
    Ok(())
}

/// Whether the end of turn `id` is not yet shown published: only an end in
/// the document, marked published, lets its note go. A snapshot from before
/// the turn's admission shows neither, so it holds the note too.
fn unsettled(value: &Value, id: &Value) -> bool {
    !list(value, "turns")
        .iter()
        .any(|t| t["body"]["id"] == *id && t["published"] == true)
}

/// Replace a held mend delivery with its redelivery without acking or naking the old handle.
fn replace_mend(held: &mut Delivery, d: Delivery) {
    // Dropped, the old handle would have the hub give the refusal again at once.
    std::mem::replace(held, d).into_acker().superseded();
}

/// Whether a turn could run under the worker's binding in force. A pin
/// worker's binding is of its host alone, and a model worker's names its
/// login, whether or not the rules are read; with the rules, the turn's
/// whole configuration is checked.
fn runnable(name: &str, value: &Value, rules: &Value) -> Result<()> {
    let binding = bindings::in_force(value).context("no binding")?;
    let Seat::Worker { role, .. } = seat::parts(name)? else {
        anyhow::bail!("not a worker");
    };
    let login = ["account", "model", "effort", "session"].map(|key| binding.get(key).is_some());
    if role == "pin" {
        ensure!(
            !login.iter().any(|named| *named),
            "a pin worker's binding is of its host alone"
        );
    } else {
        ensure!(login[0] && login[1], "the binding has no account or model");
    }
    if !rules.is_null() {
        work::config(name, value, rules, None)?;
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
            ("effort", &binding["effort"]),
        ] {
            if value.is_string() {
                body[key] = value.clone();
            }
        }
    }
    Ok(body)
}

pub(super) fn control_role(rules: &Value, name: &str) -> Value {
    let mut rows = list(rules, "seat").iter();
    match rows.find(|row| row["name"] == name) {
        Some(row) => row["role"].clone(),
        // It has a section of its own in place of a row.
        None if deputy::name_in(rules) == Some(name) => json!(deputy::ROLE),
        None => json!("designer"),
    }
}

fn bound_body(name: &str, binding: &Value, rules: &Value) -> Result<Value> {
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
    Ok(body)
}

async fn state_bound(bus: &Bus, name: &str, binding: &Value, rules: &Value) -> Result<()> {
    state_once(
        bus,
        "bound",
        name,
        &binding["number"],
        bound_body(name, binding, rules)?,
    )
    .await
}

/// What stands in the way of a turn in a tree.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub(super) enum Tree {
    Free,
    /// Another worker owes a round end there: only round ends run.
    Kept,
    /// A turn of another worker runs there, or a build or test run of it is
    /// awaited: nothing changes it.
    Busy,
}

/// Renewal during a worker claim uses the same control records, including
/// those already locked by the claim. Only a completed pass moves the cutoff.
pub(super) struct Leases {
    next: Mutex<Time>,
    expiry: Mutex<Time>,
    /// Start and completion of the latest renewal inside a step.
    renewal: Mutex<Option<(Time, Time)>>,
}

impl Leases {
    pub(super) fn cutoff(beat: Time) -> Time {
        beat + chrono::Duration::seconds(60)
    }
    pub(super) fn new(next: Time, expiry: Time) -> Self {
        Self {
            next: Mutex::new(next),
            expiry: Mutex::new(expiry),
            renewal: Mutex::new(None),
        }
    }
    pub(super) fn renewed(&self, beat: Time) {
        *self.next.lock().unwrap() = beat;
        *self.expiry.lock().unwrap() = Self::cutoff(beat);
    }
    pub(super) fn due(&self) -> Time {
        *self.next.lock().unwrap()
    }
    pub(super) fn expiry(&self) -> Time {
        *self.expiry.lock().unwrap()
    }
}

type Locked = tokio::sync::Mutex<tokio::sync::OwnedMutexGuard<Record>>;

impl Admission {
    #[cfg(test)]
    pub(super) fn with_control(doc: Document) -> Self {
        Self {
            seats: vec![doc],
            ..Default::default()
        }
    }

    /// Poll the admission in place, without releasing any claim or
    /// rerunning a proof. Desks with independent keepers are excluded.
    pub(super) async fn during<T>(
        &self,
        bus: &Bus,
        leases: &Leases,
        controls: &[(String, Document)],
        work: impl Future<Output = T>,
    ) -> std::result::Result<T, (String, anyhow::Error)> {
        let clock = bus.hub.clock();
        tokio::pin!(work);
        loop {
            let next = *leases.next.lock().unwrap();
            tokio::select! {
                biased;
                ()=clock.until(next)=>{},
                result=&mut work=>return Ok(result),
            }
            if bus.stopping() {
                return Ok(work.await);
            }
            let start = clock.now();
            let waiting = bus.waiting();
            let mut writes = Vec::with_capacity(controls.len());
            for (name, doc) in controls {
                let held = self
                    .locked
                    .lock()
                    .unwrap()
                    .get(name)
                    .and_then(Weak::upgrade);
                let bus = &waiting;
                writes.push(async move {
                    let renewed = if let Some(held) = held {
                        held.lock().await.renew(bus).await
                    } else {
                        doc.lock().await.renew(bus).await
                    };
                    renewed.map_err(|error| (name.clone(), error))
                });
            }
            futures::future::try_join_all(writes).await?;
            let beat = start + tuning::beat();
            leases.renewed(beat);
            *leases.renewal.lock().unwrap() = Some((start, clock.now()));
            // An overdue beat must not win every select against ready work.
            if clock.now() >= beat {
                tokio::task::yield_now().await;
                if let std::task::Poll::Ready(result) = futures::poll!(&mut work) {
                    return Ok(result);
                }
            }
        }
    }
}

/// Where a wait on a worker's tree is written: the records of the topics of
/// its task and of the control seats. A turn of the worker is admitted with
/// them held, so an ask is either seen there or written after the turn
/// (review 12329 item 7).
#[derive(Default)]
pub(super) struct Admission {
    locked: Mutex<BTreeMap<String, Weak<Locked>>>,
    seats: Vec<Document>,
    topics: Vec<Document>,
    /// The control seats of this host that another bridge of it may serve. Their
    /// documents, and those of their topics, are read as they are.
    elsewhere: Vec<String>,
    host: String,
    task: Value,
    /// The seat whose turn it is, for its user in the tree.
    seat: Value,
    /// Has the lock of the tree. None where no loop serves (tests).
    data: Option<std::path::PathBuf>,
}

/// What an admission holds.
pub(super) struct Held {
    _records: Vec<Arc<Locked>>,
    /// For the turn to keep while its command runs: no bridge of this host frees a claim
    /// there then with a lock of roles that the turn can need.
    pub tree: Option<Arc<TurnLock>>,
}

impl Admission {
    /// The records held, seats before topics as a seat's own pass takes
    /// them, each as the hub has it; none where one of them now waits on the
    /// tree, or cannot be read, for this pass. None too while a claim on the tree is
    /// being freed.
    pub(super) async fn hold(&self, bus: &Bus) -> Option<Held> {
        let mut held = Vec::new();
        let task = |a: &Value| {
            a["task"]["repo"] == self.task["repo"] && a["task"]["issue"] == self.task["issue"]
        };
        for (doc, all) in self
            .seats
            .iter()
            .map(|d| (d, false))
            .chain(self.topics.iter().map(|d| (d, true)))
        {
            // Never queue ahead of renewal or suspend with an unregistered
            // control guard. Renewal reconciles any interrupted save before
            // the next admission. Topics have no control lease.
            let mut record = if all {
                doc.clone().lock_owned().await
            } else {
                let guard = doc.clone().try_lock_owned().ok()?;
                if guard.writing.is_some() {
                    return None;
                }
                guard
            };
            // An idle topic follows its desk at its next note only: until
            // then another host holds it, and its waits count as they are.
            if all && let Err(error) = seat::read(bus, &mut record).await {
                tracing::warn!("{} is not read for an admission: {error:#}", record.name);
                return None;
            }
            let value = record.value.clone();
            let name = seat::name_of(&record.name).to_owned();
            let record = Arc::new(tokio::sync::Mutex::new(record));
            if !all {
                self.locked
                    .lock()
                    .unwrap()
                    .insert(name, Arc::downgrade(&record));
            }
            let scoped = replies::scoped(bus, &value).await.ok()?;
            if list(&scoped, "asks")
                .iter()
                .any(|a| dispatch::waiting(a) && (all || task(a)))
            {
                return None;
            }
            held.push(record);
        }
        if !self.free_elsewhere(bus).await {
            return None;
        }
        let mut tree = None;
        if let Some(data) = &self.data
            && let Some(key) = seat::task_tree(&self.task, &self.host)
        {
            let user = claims::of(&key, &self.seat);
            match bus.bound.locks.turn(data, &key, &user) {
                Ok(Some(lock)) => tree = Some(Arc::new(lock)),
                Ok(None) => return None,
                Err(error) => {
                    tracing::warn!("the lock of {key} is not taken for an admission: {error}");
                    return None;
                }
            }
        }
        Some(Held {
            _records: held,
            tree,
        })
    }

    /// Whether no control seat that another bridge of this host may serve waits on the
    /// tree. Nothing here holds those documents, so a start asks again once its turn is
    /// written: a wait is either seen then, or written after the turn.
    pub(super) async fn free_elsewhere(&self, bus: &Bus) -> bool {
        for desk in &self.elsewhere {
            match self.waits_at(bus, desk).await {
                Ok(false) => {}
                Ok(true) => return false,
                Err(error) => {
                    tracing::warn!("{desk} is not read for an admission: {error:#}");
                    return false;
                }
            }
        }
        true
    }

    /// Whether a control seat that is not served by this bridge, or its topic of the task,
    /// waits on the tree. What of the desk's document cannot be read holds no worker, as
    /// where the desk is held here (hgl-ai#4393). A hub that does not answer is an error,
    /// and so is a document of the task's own topic that is no JSON.
    async fn waits_at(&self, bus: &Bus, desk: &str) -> Result<bool> {
        let of =
            |task: &Value| task["repo"] == self.task["repo"] && task["issue"] == self.task["issue"];
        let doc = match bus.hub.doc_get(&seat::document(desk)).await {
            Ok(Some(doc)) => doc,
            Ok(None) | Err(kit::HubError::Invalid(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        // The desk of another host waits on that host's tree.
        let serving = doc.value["serving"].as_str();
        if serving.is_some_and(|host| host != self.host) {
            return Ok(false);
        }
        let mut scoped = doc.value;
        replies::scope_waits(bus, &mut scoped).await?;
        let mut asks = list(&scoped, "asks").iter();
        if asks.any(|a| dispatch::waiting(a) && of(&a["task"])) {
            return Ok(true);
        }
        for topic in list(&scoped, "topics") {
            let Ok(topic) = serde_json::from_value::<Seat>(topic.clone()) else {
                continue;
            };
            let Ok(key) = seat::key(&topic) else {
                continue;
            };
            if !matches!(topic, Seat::Topic { .. }) || !of(&seat::task(&topic)) {
                continue;
            }
            let topic = bus.hub.doc_get(&seat::document(&key)).await?;
            if topic.is_some_and(|d| list(&d.value, "asks").iter().any(dispatch::waiting)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The trees of this host in one pass: who does what to each, and the records
/// where a wait on one is written.
#[derive(Default)]
pub(super) struct Trees {
    host: String,
    uses: BTreeMap<String, Vec<(String, Tree)>>,
    seats: Vec<(String, Document)>,
    topics: Vec<(String, Value, Document)>,
    /// As in [`Admission`].
    elsewhere: Vec<String>,
    data: Option<std::path::PathBuf>,
}

impl Trees {
    fn add(&mut self, tree: String, name: &str, does: Tree) {
        self.uses.entry(tree).or_default().push((name.into(), does));
    }

    /// What the seats other than `mine` do to `tree`.
    pub fn others(&self, tree: &str, mine: &[&str]) -> Tree {
        [tree, &format!("{}={ANY_TREE}=0", self.host)]
            .into_iter()
            .filter_map(|tree| self.uses.get(tree))
            .flatten()
            .filter(|(name, _)| !mine.contains(&name.as_str()))
            .map(|(_, does)| *does)
            .fold(Tree::Free, |a, b| if b > a { b } else { a })
    }

    /// For a turn of `seat`: the records where a wait on the tree of its task is written,
    /// but for those of `mine`, whose waits its own rules hold.
    pub fn admission(&self, seat: &Seat, mine: &[&str]) -> Admission {
        let task = &seat::task(seat);
        let other = |name: &String| !mine.contains(&name.as_str());
        let seats = self.seats.iter().filter(|(name, _)| other(name));
        let topics = self
            .topics
            .iter()
            .filter(|(name, of, _)| of == task && other(name));
        Admission {
            locked: Default::default(),
            seats: seats.map(|(_, doc)| doc.clone()).collect(),
            topics: topics.map(|(_, _, doc)| doc.clone()).collect(),
            elsewhere: self.elsewhere.clone(),
            host: self.host.clone(),
            task: task.clone(),
            seat: json!(seat),
            data: self.data.clone(),
        }
    }
}

/// Whether a topic waits on a build or a test run, as the record that this
/// bridge writes says or as the watch last saw. A record being written now
/// may be admitting one.
fn topic_waits(doc: &Document, seen: Option<&Value>) -> bool {
    let waits = |value: &Value| list(value, "asks").iter().any(dispatch::waiting);
    doc.try_lock().map_or(true, |doc| waits(&doc.value)) || seen.is_some_and(waits)
}

/// Whether the document of a worker, or of a topic, gives `host` something to do.
fn concerns(value: &Value, worker: bool, host: &str) -> bool {
    let here = bindings::host(value) == Some(host);
    (here && worker && !drained(value))
        || (here && !worker && value.get("cleared_by").is_none())
        || bindings::unreleased(value).any(|b| b["host"] == host)
        || (value["cleared"] != true
            && (bindings::owing(value, host).next().is_some() || bindings::unstated(value, host)))
}

/// The host-local durable name of a worker inbox.
pub(super) fn durable(name: &str) -> String {
    format!("seat-{:x}", Sha256::digest(name))
}

/// Recognize only the exact durable and filters generated by this bridge.
pub(super) fn reader_seat(reader: &str, filters: &[String]) -> Option<Seat> {
    if let [filter] = filters {
        let name = filter.strip_prefix("note.")?;
        let parts = Seat::from_key(name).ok()?;
        return (matches!(parts, Seat::Worker { .. })
            && reader == durable(name)
            && parts.note_filters().ok()?.as_slice() == filters)
            .then_some(parts);
    }

    let name = reader.strip_prefix("control-")?;
    let parts = Seat::Control { name: name.into() };
    let expected = kit::hub::control_inbox_filters(name).ok()?;
    (expected.len() == filters.len() && expected.iter().all(|filter| filters.contains(filter)))
        .then_some(parts)
}

const RETIRE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) async fn sweep_readers(
    bus: &Bus,
    data: &std::path::Path,
    shown: &tuning::Shown,
    mut stop: tokio::sync::watch::Receiver<()>,
) {
    let clock = bus.hub.clock();
    loop {
        yield_to_renewals(bus, &stop).await;
        let listed = tokio::select! {
            biased;
            _ = stop.changed() => return,
            listed = bus.hub.note_readers() => listed,
        };
        match listed {
            Ok(readers) => {
                let mut readers = readers.into_iter().peekable();
                while readers.peek().is_some() {
                    let limit = shown.limits().note_readers_per_minute;
                    sweep_batch(bus, data, readers.by_ref().take(limit), &stop).await;
                    if readers.peek().is_some() {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            () = clock.until(clock.now() + chrono::Duration::minutes(1)) => {}
                        }
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "could not list note readers for the sweep"),
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            () = clock.until(clock.now() + chrono::Duration::days(1)) => {}
        }
    }
}

async fn yield_to_renewals(bus: &Bus, stop: &tokio::sync::watch::Receiver<()>) {
    if let Some(link) = &bus.link {
        let mut active = link.renewals().subscribe();
        let mut stop = stop.clone();
        tokio::select! {
            _ = stop.changed() => {}
            _ = active.wait_for(|count| *count == 0) => {}
        }
    }
}

async fn sweep_batch(
    bus: &Bus,
    data: &std::path::Path,
    readers: impl IntoIterator<Item = (String, Vec<String>)>,
    stop: &tokio::sync::watch::Receiver<()>,
) {
    for (reader, filters) in readers {
        yield_to_renewals(bus, stop).await;
        if stop.has_changed().is_err() {
            break;
        }
        let Some(parts) = reader_seat(&reader, &filters) else {
            continue;
        };
        if let Err(error) = sweep_reader(bus, data, &parts, &reader, stop.clone()).await {
            tracing::warn!(reader, %error, "could not inspect a note reader");
        }
    }
}

async fn sweep_reader(
    bus: &Bus,
    data: &std::path::Path,
    parts: &Seat,
    reader: &str,
    mut stop: tokio::sync::watch::Receiver<()>,
) -> Result<()> {
    let host = bus.host()?;
    let name = seat::key(parts)?;
    let Some(_lock) = bus.bound.locks.sole(data, &seat::lock(parts)?)? else {
        return Ok(());
    };
    let key = seat::document(&name);
    // A read can be cancelled. Once the update by name starts, keep
    // the lock until the hub answers, even on a second signal.
    let doc = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        doc = bus.hub.doc_get(&key) => doc?,
    };
    let mut empty_only = true;
    if let Some(doc) = doc {
        seat::check(bus, &name, Some(doc.revision), &doc.value)?;
        if seat::is_bound(&name) {
            let assigned = bindings::host(&doc.value);
            if assigned == Some(host) && !drained(&doc.value) {
                return Ok(());
            }
            empty_only = !drained(&doc.value);
        } else if doc.value["serving"] == host {
            return Ok(());
        }
    }
    if bus
        .hub
        .retire_note_reader(reader, RETIRE_AFTER, empty_only)
        .await?
    {
        tracing::info!(seat = name, reader, "retired a note reader");
    }
    Ok(())
}

/// A reader update addresses only its name. Neither a failed renewal
/// nor a forced stop can retract it once sent. Give the update its own
/// hold on the seat and let shutdown wait for it even if the step ends.
pub(super) async fn retire_reader(
    bus: &Bus,
    seat: &str,
    reader: String,
    empty_only: bool,
    lock: Arc<impl Send + Sync + 'static>,
) {
    let updating = bus.bound.retiring_reader.clone().lock_owned().await;
    let hub = bus.direct().hub;
    let name = seat.to_owned();
    let update = tokio::spawn(async move {
        match hub
            .retire_note_reader(&reader, RETIRE_AFTER, empty_only)
            .await
        {
            Ok(true) => tracing::info!(seat = name, reader, "retired a note reader"),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(seat = name, reader, %error, "could not retire a note reader")
            }
        }
        drop(lock);
        drop(updating);
    });
    if let Err(error) = update.await {
        tracing::warn!(seat, %error, "reader retirement stopped");
    }
}

/// Whether the worker finished draining its inbox after clearing.
fn drained(value: &Value) -> bool {
    value["cleared_by"]["drained"] == true
}

/// A cancelled begin can leave a durable end. Keep the delivery where
/// recovery checks its document until a definite result comes back.
async fn admitting(
    pending: &mut VecDeque<Delivery>,
    settling: &mut Vec<(Option<Value>, Delivery)>,
    index: usize,
    begin: impl Future<Output = Result<work::Begun>>,
) -> Result<work::Begun> {
    settling.push((None, pending.remove(index).unwrap()));
    let begun = begin.await?;
    if !matches!(begun, work::Begun::Over) {
        pending.insert(index, settling.pop().unwrap().1);
    }
    Ok(begun)
}

impl Bound {
    pub(super) fn open(bus: &Bus, name: &str, seen: Value, at: Revision) -> Self {
        let seat = seat::parts(name).expect("a checked seat name");
        Self {
            name: name.into(),
            seat,
            maintenance: Maintenance::Beat,
            statement: None,
            doc: bus.bound.open(name),
            seen,
            at,
            watch: None,
            inbox: None,
            recovery: Default::default(),
            creating: None,
            opening: None,
            reports: Default::default(),
            lock: None,
            elsewhere: false,
            activity: Activity::default(),
            unloaded: true,
            owed: Default::default(),
            aside: false,
            pending: VecDeque::new(),
            mends: VecDeque::new(),
            verification: Default::default(),
            known: Default::default(),
            wrong: None,
            unread: None,
            settling: Vec::new(),
            ended: Vec::new(),
            judgment: None,
            given_up: Vec::new(),
            running: None,
            done: None,
            replays: requests::Replays::new(),
            chore: Default::default(),
            said: Value::Null,
            unchanged: 0,
            stated: Default::default(),
            quiet: 0,
            leaving: false,
        }
    }

    pub fn here(&self, host: &str) -> bool {
        bindings::host(&self.seen) == Some(host)
    }

    pub(super) fn worker_here(&self, host: &str) -> bool {
        self.worker() && self.here(host) && !drained(&self.seen)
    }

    pub fn serves(&self, host: &str) -> bool {
        self.inbox.is_some() && self.here(host)
    }

    pub(super) fn verifying(&self) -> bool {
        self.maintenance != Maintenance::Beat
    }

    pub fn idle_for_follow(&self, now: Time) -> bool {
        !self.verifying()
            && !self.notes_wait(now)
            && !self.unresolved()
            && self.mends.is_empty()
            && ways::readies(&self.seen).is_none()
    }

    /// Whether this bridge speaks for the worker: it serves it, or it leaves and has its
    /// last turn here.
    pub fn attends(&self, host: &str) -> bool {
        self.serves(host) || (self.leaving && self.running.is_some() && self.here(host))
    }

    /// Whether a bridge that leaves still has something to do for the seat. A turn's
    /// result that no document takes waits for nobody: the next bridge ends that turn as
    /// cut short.
    pub fn stays(&self) -> bool {
        let lost = self.unread.is_some() && self.done.is_some();
        (self.running.is_some() && !lost) || self.chore == chores::Chore::Runs
    }

    /// Have the notes given before restart or while set aside arrived here?
    pub(super) fn asks_here(&self, host: &str, now: Time) -> bool {
        self.worker() && self.serves(host) && self.owed.current(now)
    }

    fn cleared(&self) -> bool {
        self.seen["cleared"] == true
    }

    /// No turn of the seat starts again. A debt of a task that is over is
    /// still paid by a run alone.
    fn over(&self) -> bool {
        self.cleared() || self.seen.get("ended").is_some()
    }

    /// Whether this host still has something to do for the seat.
    fn kept(&self, host: &str) -> bool {
        let here = self.here(host);
        self.running.is_some()
            || self.unread.is_some()
            // Each host's durable has its own copy of a note: this one's is
            // acknowledged here, once the turn's end is out.
            || !self.settling.is_empty()
            || (here && (!self.pending.is_empty() || !self.mends.is_empty()))
            || (self.lock.is_some() && self.unresolved())
            || concerns(&self.seen, self.worker(), host)
    }

    /// Whether a write of the document may still land, or one is on its way.
    fn unresolved(&self) -> bool {
        self.doc.try_lock().map_or(true, |d| d.writing.is_some())
    }

    /// Whether the command of its turn has not ended.
    pub fn runs(&self) -> bool {
        self.running.is_some() && self.done.is_none()
    }

    fn worker(&self) -> bool {
        matches!(self.seat, Seat::Worker { .. })
    }

    /// Take the seat's lock, or keep it. False: another bridge of this host has it, and
    /// each beat tries again.
    pub(super) fn hold(&mut self, bus: &Bus, opts: &Options) -> Result<bool> {
        if self.lock.is_some() {
            return Ok(true);
        }
        let name = seat::lock(&self.seat)?;
        self.lock = bus.bound.locks.share(&opts.data_dir, &name)?;
        self.elsewhere = self.lock.is_none();
        if self.elsewhere {
            self.unloaded = true;
        } else if std::mem::take(&mut self.unloaded) {
            let file = format!("{}.json", seat::file(&self.name));
            let path = opts.data_dir.join("activity").join(file);
            self.activity = Activity::load(path, bus.hub.clock().now());
        }
        Ok(!self.elsewhere)
    }

    /// Let the lock go where nothing of the seat is here any more.
    pub(super) fn loosen(&mut self) {
        if !self.verifying()
            && self.inbox.is_none()
            && self.running.is_none()
            && self.pending.is_empty()
            && self.mends.is_empty()
            && self.settling.is_empty()
            && self.chore != chores::Chore::Runs
            && !self.unresolved()
        {
            self.lock = None;
        }
    }

    /// Take a mend refusal for this worker: ack only when cleared, over, or already published;
    /// hold in `settling` while active or awaiting publication; otherwise queue in `mends`.
    async fn accept_mend(&mut self, d: Delivery, refusal_id: &Value) {
        if self.cleared() || ways::over(&self.seen) || mend::settled(&self.seen, refusal_id) {
            let _ = d.ack().await;
            return;
        }
        if let Some(turn_id) = mend::pending_turn(&self.seen, refusal_id) {
            self.settling.push((Some(turn_id), d));
            return;
        }
        self.mends.push_back(d);
    }

    /// Set the seat aside after a failed step: the next beat opens it again. It
    /// keeps the notes that wait, and its lock for them, as the hub can have
    /// dropped its own copy (hgl-ai#3539). A running turn goes on, and the
    /// notes of turns that ran are held on: this host may take none again.
    async fn set_aside(&mut self, error: &anyhow::Error) {
        tracing::warn!("{} is set aside until the next beat: {error:#}", self.name);
        self.maintenance = Maintenance::Beat;
        self.statement = None;
        self.wrong = Some(format!("{error:#}"));
        if let Some(unread) = seat::Unread::of(error) {
            self.unread = Some(unread.clone());
        }
        self.cancel_open();
        self.reports.clear();
        self.inbox = None;
        self.aside = true;
        self.watch = None;
        self.loosen();
        self.replays.abort_all();
        self.said = Value::Null;
    }

    /// Settle the held notes, each by its own document: one whose turn's end
    /// is out, or that a drop ended, is acknowledged, and one with no end is
    /// queued. Each is held through a failure on the way.
    async fn ack_settled(&mut self, bus: &Bus) -> Result<()> {
        let mut i = 0;
        while let Some((turn, d)) = self.settling.get(i) {
            let Ok(msg) = &d.message else {
                d.ack().await?;
                self.settling.remove(i);
                continue;
            };
            let turn = match turn {
                Some(turn) => turn.clone(),
                None => {
                    let note = bus.hub.doc_get(&dispatch::note_key(&msg.env.id)).await?;
                    self.known.read(bus, &self.name, &msg.env.id, note.as_ref());
                    let note = note.filter(|n| passed::readable(bus, &msg.env.id, &n.value));
                    match note.as_ref().and_then(|n| n.value.get("end")) {
                        // Of the seat that it was moved to, whose end is durable.
                        Some(_) if self.known.away(msg) => {
                            d.ack().await?;
                            self.settling.remove(i);
                            continue;
                        }
                        Some(end) if end["kind"] == "turn" => end["turn"].clone(),
                        Some(end) => {
                            if end["kind"] == "drop" && end.get("cleared").is_some() {
                                completion::dropped(bus, &self.name, msg).await?;
                            }
                            d.ack().await?;
                            self.settling.remove(i);
                            continue;
                        }
                        // Also while the seat is set aside: it keeps what it took.
                        None if self.worker() && self.here(bus.host()?) => {
                            if !self.known.stays(msg) {
                                completion::taken(bus, &self.name, msg).await?;
                            }
                            let (_, d) = self.settling.remove(i);
                            held::queue(&mut self.pending, d);
                            continue;
                        }
                        // Another host's now, whose own inbox gives it.
                        None => {
                            d.nak(std::time::Duration::ZERO).await?;
                            self.settling.remove(i);
                            continue;
                        }
                    }
                }
            };
            if unsettled(&self.seen, &turn) {
                self.settling[i].0 = Some(turn);
                i += 1;
            } else {
                d.ack().await?;
                self.settling.remove(i);
            }
        }
        Ok(())
    }

    async fn statement(&mut self, bus: &Bus, binding: &Value, rules: &Value) -> Result<()> {
        let number = binding["number"]
            .as_u64()
            .context("missing binding number")?;
        if self
            .statement
            .as_ref()
            .is_none_or(|s| s.at != self.at || s.number != number)
        {
            let body = bound_body(&self.name, binding, rules)?;
            let (bus, name, at) = (bus.clone(), self.name.clone(), self.at);
            let send = Box::pin(async move {
                state_at(&bus, "bound", &name, &json!(number), body, Some(at)).await
            });
            self.statement = Some(Statement { at, number, send });
        }
        let result = (&mut self.statement.as_mut().unwrap().send).await;
        self.statement = None;
        result
    }

    /// What a bind or a bridge before this one left unstated: decided ends,
    /// and the binding that this host now has.
    async fn settle(&mut self, bus: &Bus, rules: &Value) -> Result<()> {
        let host = bus.host()?;
        if !self.here(host) {
            return self.ack_settled(bus).await;
        }
        if self.maintenance == Maintenance::Settle {
            let mut doc = self.doc.lock().await;
            seat::read(bus, &mut doc).await?;
            if bindings::host(&doc.value) == Some(host) {
                work::publish_ends(bus, &mut doc).await?;
            }
            // A later beat rechecks ownership before stating any binding.
            self.maintenance = Maintenance::Statements;
        }
        if self.statement.is_none() {
            self.look(bus).await?;
            self.ack_settled(bus).await?;
        }
        if !self.here(host) {
            return self.leave(bus).await;
        }
        // A binding that no turn could run under is neither stated nor
        // served: the seat stays aside. Unread rules hold every seat instead.
        if self.worker() {
            runnable(&self.name, &self.seen, rules).context("the binding in force cannot run")?;
        }
        // The bridge can stop between a bind's write and its statement, and
        // another bind, also to another host, can follow before the retry:
        // the binding's host states each, in order, under its one id.
        // Those of a life that is over were its own to state.
        let life = bindings::life(&self.seen);
        let unstated: Vec<_> = list(&self.seen, "bindings")
            .iter()
            .filter(|b| b.get("step").is_some() && b["number"].as_u64() >= Some(life))
            .filter(|b| {
                b["number"]
                    .as_u64()
                    .is_some_and(|n| !self.stated.contains(&n))
            })
            .cloned()
            .collect();
        for binding in unstated {
            let ran = list(&self.seen, "turns")
                .iter()
                .any(|t| t["body"]["binding"] == binding["number"]);
            // Each is checked as if in force: a later bind voids it. Its bind
            // accepted it under the rules then; only the invariant that no
            // rules change (a pin's host alone) is checked again.
            let mut alone = binding.clone();
            alone.as_object_mut().map(|b| b.remove("void"));
            let fits = runnable(&self.name, &json!({"bindings":[alone]}), &Value::Null).is_ok();
            if !self.cleared() && !ran && fits {
                self.statement(bus, &binding, rules).await?;
            }
            self.stated.insert(binding["number"].as_u64().unwrap());
        }
        Ok(())
    }

    /// Take the worker's notes, after the turn that a restart cut short is settled.
    async fn take(&mut self, bus: &Bus, opts: &Options, rules: &Value) -> Result<()> {
        self.maintenance = Maintenance::Observe;
        self.continue_take(bus, opts, rules).await
    }

    async fn continue_take(&mut self, bus: &Bus, opts: &Options, rules: &Value) -> Result<()> {
        let result = self.take_steps(bus, opts, rules).await;
        self.maintenance = Maintenance::Beat;
        self.loosen();
        result
    }

    async fn take_steps(&mut self, bus: &Bus, opts: &Options, rules: &Value) -> Result<()> {
        let host = bus.host()?;
        if self.lock.is_none() {
            self.maintenance = Maintenance::Observe;
        }
        if self.maintenance == Maintenance::Observe {
            self.cancel_open();
            self.statement = None;
            if self.watch.is_none() {
                self.watch = Some(bus.hub.doc_watch(&seat::document(&self.name)).await?);
            }
            if self.lock.is_some() {
                self.look(bus).await?;
            } else {
                self.observe(bus).await?;
            }
            if !self.here(host) && self.settling.is_empty() {
                return self.leave(bus).await;
            }
            if !self.hold(bus, opts)? {
                return Ok(());
            }
            self.maintenance = Maintenance::Settle;
        }
        if matches!(
            self.maintenance,
            Maintenance::Settle | Maintenance::Statements
        ) {
            self.settle(bus, rules).await?;
            if !self.here(host) {
                return self.leave(bus).await;
            }
            if !self.worker()
                || self.inbox.is_some()
                || self.running.is_some()
                || self.leaving
                || drained(&self.seen)
            {
                return Ok(());
            }
            if self.seen.get("turn").is_some() {
                self.activity.turn_ended(bus.hub.clock().now());
            }
            self.maintenance = Maintenance::Recover;
        }
        if self.maintenance == Maintenance::Recover {
            if self.recovery.is_empty() {
                let bus = bus.clone();
                let doc = self.doc.clone();
                let lock = self.lock.clone().context("recovery without a seat lock")?;
                let rules = rules.clone();
                self.recovery.spawn(async move {
                    let _seat = lock;
                    work::recover(&bus, &doc, &rules).await
                });
            }
            let done = self
                .recovery
                .join_next()
                .await
                .context("missing worker recovery")?;
            done.context("worker recovery task failed")??;
            self.maintenance = Maintenance::Open;
        }
        if self.maintenance == Maintenance::Open {
            self.look(bus).await?;
            if !self.here(host) {
                return self.leave(bus).await;
            }
            if self.leaving || drained(&self.seen) || self.running.is_some() {
                return Ok(());
            }
            runnable(&self.name, &self.seen, rules).context("the binding in force cannot run")?;
            self.open_inbox(bus, opts.tuning.note_reader_idle()).await?;
            self.maintenance = Maintenance::Resume;
        }
        self.resume(bus).await
    }

    fn cancel_open(&mut self) {
        self.recovery = Default::default();
        self.creating = None;
        self.opening = None;
    }

    async fn open_inbox(&mut self, bus: &Bus, idle: std::time::Duration) -> Result<()> {
        // The durable is scoped to this host's identity: a new host reads the
        // notes again, and each one's document says whether it is over.
        if self.opening.is_none() {
            let create = self.creating.get_or_insert_with(|| {
                let durable = durable(&self.name);
                let hub = bus.hub.clone();
                let seat = self.seat.clone();
                Box::pin(async move { hub.expiring_note_inbox(&durable, &seat, idle).await })
            });
            let inbox = create.await;
            self.creating = None;
            let inbox = inbox?;
            let owed = held::Owed::open(&inbox, bus.hub.clock().now());
            let settling = self.settling.iter().map(|(_, d)| d);
            let checks = self
                .pending
                .iter()
                .chain(settling)
                .map(|d| self.known.stored(bus, d))
                .collect();
            self.opening = Some(Opening {
                inbox: inbox.deliveries,
                owed,
                checks,
            });
        }
        let opening = self.opening.as_mut().unwrap();
        // A held delivery the hub dropped must not hide another still to come.
        while opening.owed.out(bus.hub.clock().now())
            && let Some(read) = opening.checks.front_mut()
        {
            if let Some(seq) = read.await? {
                opening.owed.here(seq);
            }
            opening.checks.pop_front();
        }
        let opening = self.opening.take().unwrap();
        self.owed = opening.owed;
        if std::mem::take(&mut self.aside) {
            self.owed.resumed(bus.hub.clock().now());
        }
        self.inbox = Some(opening.inbox);
        self.quiet = 0;
        Ok(())
    }

    /// Read the document without the seat's lock: nothing is written.
    async fn observe(&mut self, bus: &Bus) -> Result<()> {
        let live = self.doc.lock().await.observe(bus).await?;
        if let Some(live) = live.filter(|live| live.revision > self.at) {
            seat::check(bus, &self.name, Some(live.revision), &live.value)?;
            self.at = live.revision;
            self.seen = live.value;
        }
        self.unread = None;
        Ok(())
    }

    /// Read the document again after a write of this process. It settles a write whose
    /// outcome is not known, so the seat's lock is held.
    pub async fn look(&mut self, bus: &Bus) -> Result<()> {
        let mut doc = self.doc.lock().await;
        doc.reload(bus).await?;
        if let Some(at) = doc.revision.filter(|at| *at > self.at) {
            seat::check(bus, &self.name, Some(at), &doc.value)?;
            self.at = at;
            self.seen = doc.value.clone();
        }
        self.unread = None;
        Ok(())
    }

    async fn changed(&mut self, bus: &Bus, host: &str, doc: Doc) -> Result<()> {
        if doc.revision > self.at {
            seat::check(bus, &self.name, Some(doc.revision), &doc.value)?;
            self.at = doc.revision;
            self.seen = doc.value;
        }
        // A bind took the turn over or back. Its result decides nothing, so
        // it ends now and gives up the tree and the copy. A change can be
        // older than the turn's start: the live document decides.
        if let Some(run) = &mut self.running
            && self.seen["turn"]["id"] != run.id.as_str()
        {
            let live = bus.hub.doc_get(&seat::document(&self.name)).await?;
            if live.is_none_or(|d| d.value["turn"]["id"] != run.id.as_str()) {
                let end = json!({"decision":{"action":"end"},"reason":"the seat moved"});
                run.answer(&end, bus.hub.identity());
            }
        }
        if !self.here(host) {
            self.leave(bus).await?;
        }
        Ok(())
    }

    /// The next host's bridge reads the same notes. Give it at once what this
    /// one took and did not start.
    async fn leave(&mut self, bus: &Bus) -> Result<()> {
        self.cancel_open();
        self.reports.clear();
        self.verification = Default::default();
        for d in self.pending.drain(..) {
            d.nak(std::time::Duration::ZERO).await?;
        }
        for d in self.mends.drain(..) {
            d.ack().await?;
        }
        if self.inbox.take().is_some() {
            self.replays.abort_all();
            self.said = Value::Null;
        }
        if self.running.is_none() && self.settling.is_empty() {
            self.retire_reader(bus, true).await;
        }
        self.loosen();
        Ok(())
    }

    pub(super) async fn retire_reader(&mut self, bus: &Bus, empty_only: bool) {
        if self.worker()
            && let Some(lock) = &self.lock
        {
            retire_reader(
                bus,
                &self.name,
                durable(&self.name),
                empty_only,
                lock.clone(),
            )
            .await;
        }
    }

    async fn resume(&mut self, bus: &Bus) -> Result<()> {
        if !self.replays.is_empty() || self.cleared() {
            return Ok(());
        }
        self.look(bus).await?;
        let host = bus.host()?;
        if !self.here(host) {
            return self.leave(bus).await;
        }
        if !self.serves(host) {
            return Ok(());
        }
        let running = self.running.as_ref().map(|r| r.id.as_str());
        requests::resume(bus, &self.name, &self.doc, running, &mut self.replays).await
    }

    /// Read the documents of the notes that wait again, and settle those that
    /// have their end elsewhere.
    async fn look_at_notes(&mut self, bus: &Bus) -> Result<()> {
        let running = self.running.as_ref().and_then(|r| r.delivery.as_ref());
        let held = self.settling.iter().map(|(_, d)| d).chain(running);
        let look = self.known.look(bus, &self.name, &mut self.pending, held);
        for d in look.await? {
            d.ack().await?;
        }
        Ok(())
    }

    async fn beat(&mut self, bus: &Bus, tuning: &Tuning) -> Result<()> {
        self.chore.rested();
        // The end of a turn waits for no document of another note.
        if self.done.is_some() {
            self.end(bus).await?;
        }
        for d in self
            .pending
            .iter()
            .chain(self.mends.iter())
            .chain(self.settling.iter().map(|(_, d)| d))
            .chain(self.running.as_ref().and_then(|r| r.delivery.as_ref()))
            .chain(self.running.as_ref().and_then(|r| r.mend.as_ref()))
        {
            d.in_progress().await?;
        }
        if self.maintenance != Maintenance::Refresh {
            self.maintenance = Maintenance::Notes;
            self.look_at_notes(bus).await?;
            self.maintenance = Maintenance::Refresh;
        }
        if self.attends(bus.host()?) {
            self.activity.serving(bus.hub.clock().now());
            self.unchanged += 1;
            if self.unchanged >= tuning.state_beats {
                self.said = Value::Null;
            }
        }
        if self.serves(bus.host()?) {
            self.resume(bus).await?;
            self.close_drained(bus, tuning.quiet_beats).await?;
        }
        Ok(())
    }

    /// A cleared worker's inbox closes once no note came for it for `quiet`
    /// beats. The host's late inbox drops what comes after.
    async fn close_drained(&mut self, bus: &Bus, quiet: u32) -> Result<()> {
        if self.seen.get("cleared_by").is_none()
            || self.running.is_some()
            || !self.settling.is_empty()
            || !self.pending.is_empty()
            || !self.mends.is_empty()
            || self.owed.out(bus.hub.clock().now())
        {
            return Ok(());
        }
        self.quiet += 1;
        if self.quiet < quiet {
            return Ok(());
        }
        let mut doc = self.doc.lock().await;
        doc.amend(bus, &|value: &Value| {
            if value.get("cleared_by").is_none() || drained(value) {
                return Ok(None);
            }
            let mut next = value.clone();
            next["cleared_by"]["drained"] = json!(true);
            Ok(Some(next))
        })
        .await?;
        drop(doc);
        self.look(bus).await?;
        self.cancel_open();
        self.reports.clear();
        self.inbox = None;
        self.retire_reader(bus, false).await;
        self.loosen();
        Ok(())
    }

    async fn on_delivery(&mut self, bus: &Bus, d: Delivery) -> Result<()> {
        let Ok(msg) = &d.message else {
            return Ok(d.term().await?);
        };
        if msg.env.recipient().as_ref() != Some(&self.seat) {
            return Ok(d.term().await?);
        }
        if work::foreign(msg, &self.seat) {
            tracing::warn!("note {} to {} names another task", msg.env.id, self.name);
            return Ok(d.term().await?);
        }
        if msg.env.kind == deputy::WAKE {
            tracing::warn!(
                "note {} to {} is for the deputy alone",
                msg.env.id,
                self.name
            );
            return Ok(d.term().await?);
        }
        self.quiet = 0;
        self.owed.given(&d);
        let Some((d, moved)) = passed::arrived(bus, &self.name, &self.known, d).await? else {
            return Ok(());
        };
        let running = self.running.as_mut().and_then(|r| r.delivery.as_mut());
        let mut held = running.into_iter().chain(&mut self.pending);
        if let Some(old) = held.find(|p| p.place() == d.place()) {
            return self.known.again(old, d, moved).await;
        }
        if let Some((_, old)) = self
            .settling
            .iter_mut()
            .find(|(_, s)| s.place() == d.place())
        {
            self.known.again(old, d, moved).await?;
            return self.ack_settled(bus).await;
        }
        self.known.came(&d, moved);
        // It may have an end, of a turn that is not over: a restart under a
        // hold, or with its run alone still to come.
        self.settling.push((None, d));
        self.ack_settled(bus).await
    }

    /// Close the inbox for a stop, and give the deliveries that no running turn has.
    pub fn close(&mut self) -> Vec<Delivery> {
        self.leaving = true;
        self.cancel_open();
        self.reports.clear();
        self.inbox = None;
        let settling = self.settling.drain(..).map(|(_, d)| d);
        self.pending
            .drain(..)
            .chain(self.mends.drain(..))
            .chain(settling)
            .collect()
    }

    /// The same with that of the running turn: every delivery that is held.
    pub fn give_up(&mut self) -> Vec<Delivery> {
        let mut held = self.close();
        held.extend(self.running.as_mut().and_then(|r| r.delivery.take()));
        held.extend(self.running.as_mut().and_then(|r| r.mend.take()));
        held
    }

    /// End the replays, and give every delivery that is held. The seat's lock goes as
    /// this is dropped.
    pub async fn release(&mut self) -> Vec<Delivery> {
        self.replays.shutdown().await;
        self.give_up()
    }

    pub async fn finish(&mut self, bus: &Bus, out: Result<TurnOut>) -> Result<()> {
        let out = out.unwrap_or_else(|error| {
            tracing::warn!("a turn of {} gave no result: {error}", self.name);
            TurnOut::crashed(&error)
        });
        self.done = Some(out);
        self.end(bus).await
    }

    /// The notes that wait for a turn of this seat.
    fn waiting_here(&self) -> impl Iterator<Item = &Message> {
        let notes = self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        notes.filter(|msg| !self.known.away(msg))
    }

    /// What health lists of this seat.
    pub(super) fn list_waiting(
        &self,
        state: &RunState,
        refusals: &refusals::Refusals,
        now: Time,
    ) -> Vec<String> {
        let task = seat::task(&self.seat);
        let cfg = work::config(&self.name, &self.seen, &state.rules, None);
        let held = cfg
            .ok()
            .and_then(|cfg| passed::held_back(state, &cfg, &task, now));
        let (known, pending) = (&self.known, &self.pending);
        let mut rows = known.list(&self.name, pending, refusals, |_| held.clone());
        if self.worker() && !self.over() {
            // The check of the seats' documents names one that cannot be read.
            let wrong = self.wrong.as_ref().filter(|_| self.unread.is_none());
            rows.extend(wrong.map(|why| format!("{}: {why}", self.name)));
        }
        rows
    }

    /// No `deliver` and no `ready` starts a turn after a stopped answer in this boot.
    pub(super) async fn refuse_ways(&mut self, bus: &Bus, opts: &Options) {
        if let Err(error) = self.known.refuse(bus).await {
            tracing::warn!("a deliver to {} is refused later: {error:#}", self.name);
        }
        if let Err(error) = self.refuse_ready(bus, opts, ways::STOPPED).await {
            tracing::warn!("a ready of {} is refused later: {error:#}", self.name);
        }
    }

    async fn refuse_ready(&mut self, bus: &Bus, opts: &Options, why: &str) -> Result<()> {
        let host = bus.host()?;
        if !self.here(host) || ways::readies(&self.seen).is_none() || !self.hold(bus, opts)? {
            return Ok(());
        }
        let refused = self.write_refusal(bus, host, why).await;
        self.loosen();
        refused
    }

    async fn write_refusal(&mut self, bus: &Bus, host: &str, why: &str) -> Result<()> {
        let mut doc = self.doc.lock().await;
        doc.amend(bus, &|value: &Value| {
            let mut next = value.clone();
            let here = bindings::host(value) == Some(host);
            Ok((here && ways::refuse_ready(&mut next, why)).then_some(next))
        })
        .await?;
        drop(doc);
        self.look(bus).await
    }

    /// Whether a note for the worker waits here, or may: a closed inbox gives
    /// none that came since, one just opened has not had them all again, and a held
    /// one is not read yet.
    fn notes_wait(&self, now: Time) -> bool {
        self.inbox.is_none()
            || self.owed.out(now)
            || self.waiting_here().next().is_some()
            || self.settling.iter().any(|(turn, _)| turn.is_none())
    }

    /// Write the end of the turn that finished. Kept, and written again at the
    /// next beat, until it is.
    async fn end(&mut self, bus: &Bus) -> Result<()> {
        let (Some(run), Some(out)) = (&self.running, &self.done) else {
            return Ok(());
        };
        let waits = self.notes_wait(bus.hub.clock().now());
        let decided = work::finish(bus, &self.doc, (&run.id, &run.job), out, waits).await;
        match decided {
            Ok(true) => {}
            Ok(false) => tracing::warn!("a bind decided the end of {}", run.id),
            Err(error) => {
                // Where the document cannot be read, that is why.
                self.look(bus).await?;
                return Err(error);
            }
        }
        let run = self.running.take().unwrap();
        let undo = self.done.take().and_then(|out| out.unstarted);
        let unstarted = matches!(decided, Ok(true)) && undo.is_some();
        let open = unstarted && undo.as_ref().is_some_and(|undo| !undo.notes.is_empty());
        self.activity.turn_ended(bus.hub.clock().now());
        // The note's end is durable, so a copy that comes again is only acked,
        // once the end is out: a bind's displacement may not be yet. It is
        // held before the read, which can fail.
        // One that was given back has no end: it goes back to the hub as this bridge leaves.
        if let Some(d) = run.delivery {
            if open {
                held::queue(&mut self.pending, d);
            } else {
                self.settling.push((Some(json!(run.id)), d));
            }
        }
        if let Some(d) = run.mend {
            if unstarted {
                self.mends.push_front(d);
            } else {
                self.settling.push((Some(json!(run.id)), d));
            }
        }
        self.look(bus).await?;
        if let Err(error) = self.ack_settled(bus).await {
            tracing::warn!("ack of a finished note: {error}");
        }
        if !self.here(bus.host()?) {
            return self.leave(bus).await;
        }
        self.loosen();
        self.resume(bus).await
    }

    /// A cleared worker starts no turn. Each note that comes for it is dropped.
    /// The live document says so: a bind on any host can have opened its next
    /// life before a note that is for that.
    async fn drop_notes(&mut self, bus: &Bus) -> Result<()> {
        if !self.pending.is_empty() && self.seen.get("cleared_by").is_some() {
            self.look(bus).await?;
        }
        if let Some(at) = self.seen["cleared_by"]["revision"].as_u64() {
            let mut i = 0;
            while let Some(d) = self.pending.get(i) {
                let msg = d.message.as_ref().unwrap();
                if drop_note(bus, &self.name, at, msg).await? {
                    d.ack().await?;
                    self.pending.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        if self.cleared() || ways::over(&self.seen) {
            for d in self.mends.drain(..) {
                d.ack().await?;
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
        admission: &Admission,
    ) -> Result<()> {
        let host = bus.host()?;
        if self.verifying()
            || self.running.is_some()
            || !self.serves(host)
            || self.cleared()
            || tree == Tree::Busy
        {
            return Ok(());
        }
        let now = bus.hub.clock().now();
        let cut = self.seen.get("turn").is_some();
        // Except for a waived Ready, the worker's waits hold its tree: no
        // round end runs, and no answered wait's note starts one, while
        // another build or test run of it is awaited. Once the answer of each
        // or the task's closure is here the waits are over. An ask stays
        // until its note's admission, so every other note waits behind it.
        // judge_bound ran before this pass. A deferred proof leaves its wait in force.
        // A closure waits for every round end owed here: removing the place
        // would lose that work (roles, close). Its debt is tried each hour.
        let closes = |d: &Delivery| {
            d.message
                .as_ref()
                .is_ok_and(|m| work::ends_task(m, &self.seat))
        };
        let closing = self.seen.get("closing").is_some() || self.pending.iter().any(closes);
        let waived = if self.awaits() {
            if closing || cut || tree != Tree::Free {
                return Ok(());
            }
            let Some(row) = ways::waiver(bus, &self.seen, &state.rules["waivers"]).await? else {
                return Ok(());
            };
            Some(row)
        } else {
            None
        };
        // A `ready` comes after neither: it would pass a hold that keeps them back, or
        // wait for them behind it.
        if ways::readies(&self.seen).is_some() {
            let ends = |m: &Message| work::ends_task(m, &self.seat);
            let why = if ways::over(&self.seen) || self.waiting_here().any(ends) {
                Some(ways::OVER)
            } else {
                let mut owes = bindings::owing(&self.seen, host);
                owes.next().map(|_| ways::OWES)
            };
            if let Some(why) = why {
                self.refuse_ready(bus, opts, why).await?;
            }
        }
        // A note that a `deliver` names passes the hold, and so does the round
        // end that must run before it.
        self.known.confirm(bus, &self.name).await?;
        // So does the turn of a `ready`, which runs no model.
        let mut ready = ways::readies(&self.seen)
            .or(waived.as_ref())
            .filter(|_| !cut && tree == Tree::Free);
        // Let the conflict reach the note loop even if an override is queued.
        // Recheck under the tree reservation after preparing the override.
        if ready.is_some() && follow::blocked(bus, &self.seat, None).await? {
            if waived.is_some() {
                return Ok(());
            }
            ready = None;
        }
        let passes = ready.is_some() || self.waiting_here().any(|msg| self.known.delivers(msg));
        let debt = bindings::due(&self.seen, host, now, closing, state.tuning.debt_retry());
        let owes = bindings::owing(&self.seen, host).next().is_some();
        let again = self.seen.get("closing").filter(|c| {
            !owes && tree == Tree::Free && work::close_due(c, now, state.tuning.close_again())
        });
        let notes = self.waiting_here().next().is_some()
            && tree == Tree::Free
            && !self.over()
            && self.seen.get("closing").is_none();
        let mut mends = !self.mends.is_empty()
            && tree == Tree::Free
            && !ways::over(&self.seen)
            && !owes
            && !closing
            && list(&self.seen, "asks")
                .iter()
                .all(|a| !dispatch::waiting(a));
        if mends && follow::blocked(bus, &self.seat, None).await? {
            mends = false;
        }
        if (cut && self.seen["turn"]["round"] != true)
            || (!cut && debt.is_none() && !notes && again.is_none() && ready.is_none() && !mends)
        {
            return Ok(());
        }
        let cfg = match work::config(&self.name, &self.seen, &state.rules, None) {
            Ok(cfg) => cfg,
            Err(error) => {
                tracing::warn!("{} starts no turn: {error}", self.name);
                self.wrong = Some(format!("it starts no turn: {error}"));
                return Ok(());
            }
        };
        // Under a hold a run alone waits too, also that of a turn cut short.
        let held = state.holding(&cfg, &seat::task(&self.seat)).is_some();
        if held && !passes {
            return Ok(());
        }
        // A turn that no document names may have the tree: the loop asks tree for this one.
        if let Some(key) = seat::tree(&self.seat, host)
            && !bus.bound.holders.known(&key, &self.seat)
        {
            return Ok(());
        }
        let rules = state.revision;
        if cut {
            let Some(held) = admission.hold(bus).await else {
                return Ok(());
            };
            let first = work::first(bus, &self.doc, &cfg, rules, admission).await?;
            if let Some((id, mut job)) = first {
                job.tree = held.tree.clone();
                let (doc, name) = (self.doc.clone(), self.name.clone());
                let job = (id, job);
                self.running = Some(work::run(bus, opts, cfg, doc, job, name, turns));
            }
            return self.look(bus).await;
        }
        if debt.is_some() || ready.is_some() {
            let order = work::Order {
                cfg: &cfg,
                value: &self.seen,
                control: None,
                note: None,
                owing: debt,
                ready,
                mend: None,
                again: false,
                rules,
                document: &state.rules,
            };
            let mut job = order.job(bus).await?.context("no job")?;
            if !self.verification.ready(bus, opts, state, self.at, &job)? {
                return Ok(());
            }
            let Some(held) = admission.hold(bus).await else {
                return Ok(());
            };
            if ready.is_some() && follow::blocked(bus, &self.seat, None).await? {
                return Ok(());
            }
            job.tree = held.tree.clone();
            if matches!(
                work::begin(bus, &self.doc, &mut job, None, rules, None, admission).await?,
                work::Begun::Started
            ) {
                let (doc, name) = (self.doc.clone(), self.name.clone());
                let job = (job.id.clone(), job);
                self.running = Some(work::run(bus, opts, cfg, doc, job, name, turns));
            }
            return self.look(bus).await;
        }
        if let Some(closing) = again {
            // The close runs again with the note that it ran for.
            let Some(msg) = work::closing_note(bus, &self.name, closing).await? else {
                return Ok(());
            };
            let order = work::Order {
                cfg: &cfg,
                value: &self.seen,
                control: None,
                note: Some((&msg, 1)),
                owing: None,
                ready: None,
                mend: None,
                again: true,
                rules,
                document: &state.rules,
            };
            let Some(mut job) = order.job(bus).await? else {
                return Ok(());
            };
            let Some(held) = admission.hold(bus).await else {
                return Ok(());
            };
            job.tree = held.tree.clone();
            if matches!(
                work::begin(bus, &self.doc, &mut job, None, rules, None, admission).await?,
                work::Begun::Started
            ) {
                let (doc, name) = (self.doc.clone(), self.name.clone());
                let job = (job.id.clone(), job);
                self.running = Some(work::run(bus, opts, cfg, doc, job, name, turns));
            }
            return self.look(bus).await;
        }
        if !held && mends {
            while let Some(d) = self.mends.front() {
                let Ok(msg) = &d.message else {
                    self.mends.pop_front().unwrap().ack().await?;
                    continue;
                };
                let prepared = match mend::prepare(bus, &self.seen, msg).await? {
                    mend::Prepared::Ready(order) => order,
                    mend::Prepared::Pending(turn_id) => {
                        let d = self.mends.pop_front().unwrap();
                        self.settling.push((Some(turn_id), d));
                        continue;
                    }
                    mend::Prepared::Drop(why) => {
                        tracing::debug!(
                            "{}: skipping refused Ready {}: {why}",
                            self.name,
                            msg.env.id
                        );
                        self.mends.pop_front().unwrap().ack().await?;
                        continue;
                    }
                };
                let order = work::Order {
                    cfg: &cfg,
                    value: &self.seen,
                    control: None,
                    note: None,
                    owing: None,
                    ready: None,
                    mend: Some(&prepared),
                    again: false,
                    rules,
                    document: &state.rules,
                };
                let Some(mut job) = order.job(bus).await? else {
                    break;
                };
                if !self.verification.ready(bus, opts, state, self.at, &job)? {
                    return Ok(());
                }
                let Some(held) = admission.hold(bus).await else {
                    return Ok(());
                };
                if follow::blocked(bus, &self.seat, None).await? {
                    break;
                }
                job.tree = held.tree.clone();
                let begun =
                    work::begin(bus, &self.doc, &mut job, None, rules, None, admission).await?;
                drop(held);
                if matches!(begun, work::Begun::Started) {
                    let (doc, name) = (self.doc.clone(), self.name.clone());
                    let job = (job.id.clone(), job);
                    let mut run = work::run(bus, opts, cfg, doc, job, name, turns);
                    run.mend = self.mends.pop_front();
                    self.running = Some(run);
                    return self.look(bus).await;
                }
                self.look(bus).await?;
                if !self.serves(host)
                    || self.over()
                    || self.seen.get("closing").is_some()
                    || self.seen.get("turn").is_some()
                    || self.awaits()
                {
                    return Ok(());
                }
                break;
            }
        }
        if !notes {
            return Ok(());
        }
        let journal = dispatch::journal(bus, &seat::document(&self.name), &self.seen).await?;
        let owing = bindings::owing(&self.seen, host).last();
        let owes = owing.is_some();
        let (barred, account) = match state.admit(&cfg, &seat::task(&self.seat), now) {
            Ok(account) => (false, account),
            Err(_) => (true, state.logins.account(&cfg)),
        };
        let mut i = 0;
        // An `assign` is not known to end the waits yet: the later ones wait behind it.
        let mut unproven = false;
        while let Some(d) = self.pending.get(i) {
            let msg = d.message.as_ref().unwrap();
            let passes = self.known.delivers(msg);
            if self.owed.holds(msg, now)
                || (unproven && dispatch::assigns(&self.seen, msg))
                || self.known.stays(msg)
                || (held && !passes)
                || (dispatch::waits(&bus.senders, &self.seen, msg) && !self.gives_up(msg))
                || dispatch::publishing(&bus.senders, &self.seen, &journal, msg)
            {
                i += 1;
                continue;
            }
            let last = work::ends_task(msg, &self.seat);
            // Only a note that ends the task, and the pass that makes Ready, run no
            // model.
            let ready = !last && barred && !passes && {
                let of = (self.name.as_str(), &self.seen);
                let found = replies::admit(bus, of, None, msg).await?;
                replies::makes_ready(msg, found.flatten().as_ref())
            };
            if (last && owes) || (!last && barred && !passes && !ready) {
                i += 1;
                continue;
            }
            let whole = msg.clone();
            let (msg, delivered) = (&whole, d.delivered);
            let order = work::Order {
                cfg: &cfg,
                value: &self.seen,
                control: None,
                note: Some((msg, delivered)),
                owing: if last { None } else { owing },
                ready: None,
                mend: None,
                again: false,
                rules,
                document: &state.rules,
            };
            let Some(mut job) = order.job(bus).await? else {
                tracing::warn!("{} waits for the inputs of its turn", self.name);
                let why = work::no_inputs(&self.name)?;
                let id = msg.env.id.clone();
                self.known.because(&id, why);
                return Ok(());
            };
            // Each verification wakes a new scan from the front. An unproven
            // reply must not displace the result for a later proven reply.
            // A Ready pass was checked above. begin rechecks under the lock.
            if job.request["target"].get("resume_head").is_some()
                && !ready
                && replies::admit(bus, (&self.name, &self.seen), None, msg)
                    .await?
                    .is_none()
            {
                i += 1;
                continue;
            }
            if !self.verification.ready(bus, opts, state, self.at, &job)? {
                return Ok(());
            }
            job.with_account(account.as_deref());
            job.delivered = held || (barred && !last && !ready);
            job.ready = ready;
            // Decided with the waits' records held: a topic's ask written
            // after the scan is seen here.
            let Some(held) = admission.hold(bus).await else {
                return Ok(());
            };
            if !held::reply(msg) && follow::blocked(bus, &self.seat, Some(&msg.env.id)).await? {
                return Ok(());
            }
            job.tree = held.tree.clone();
            let begun = admitting(
                &mut self.pending,
                &mut self.settling,
                i,
                work::begin(bus, &self.doc, &mut job, Some(msg), rules, None, admission),
            )
            .await?;
            drop(held);
            match begun {
                work::Begun::Started => {
                    let (doc, name) = (self.doc.clone(), self.name.clone());
                    let job = (job.id.clone(), job);
                    let mut run = work::run(bus, opts, cfg, doc, job, name, turns);
                    run.delivery = self.pending.remove(i);
                    self.running = Some(run);
                    return self.look(bus).await;
                }
                work::Begun::Over => {
                    // A bind decided the end of the turn this note began:
                    // acknowledged once that end is out. The next note waits
                    // for the next pass.
                    self.look(bus).await?;
                    return self.ack_settled(bus).await;
                }
                // The watch gives the write that came between.
                work::Begun::Not => i += 1,
                work::Begun::Unproven => {
                    unproven |= dispatch::assigns(&self.seen, &whole);
                    i += 1;
                }
            }
        }
        Ok(())
    }

    /// Note the waits that a note taken here ends: one that closes its task, a
    /// reply that the records of its work prove, or an `assign` where they show
    /// that no reply comes. A record that cannot be read proves nothing.
    async fn judge_until(&mut self, bus: &Bus, until: Option<Time>) -> bool {
        self.ended.clear();
        self.given_up.clear();
        if until.is_some_and(|end| bus.hub.clock().now() >= end) {
            return false;
        }
        let messages = || self.pending.iter().filter_map(|d| d.message.as_ref().ok());
        if self.judgment.as_ref().is_none_or(|j| {
            // New deliveries can wait for the next pass. A note that
            // vanished or was replaced cannot support this proof.
            j.at != self.at || !j.notes.iter().eq(messages().take(j.notes.len()))
        }) {
            self.judgment = Some(Judgment::new(
                bus,
                &self.name,
                self.at,
                &self.seen,
                messages(),
            ));
        }
        let Some((ended, given_up)) = self.judgment.as_mut().unwrap().finish(bus, until).await
        else {
            return false;
        };
        self.judgment = None;
        self.ended = ended;
        self.given_up = given_up;
        true
    }

    /// Whether `msg` is an `assign` that ends every wait of the worker, as
    /// [`Self::judge_until`] found. Its admission looks again.
    fn gives_up(&self, msg: &Message) -> bool {
        dispatch::assigns(&self.seen, msg)
            && list(&self.seen, "asks")
                .iter()
                .all(|a| !dispatch::waiting(a) || self.given_up.contains(&a["id"]))
    }

    /// Whether a build or a test run of the worker is still awaited: for one
    /// of them no note taken here ends it ([`Self::judge_until`]), and its task is
    /// not over.
    fn awaits(&self) -> bool {
        let value = &self.seen;
        let over = value.get("ended").is_some()
            || value.get("closing").is_some()
            || value["turn"].get("ends_task").is_some();
        !over
            && list(value, "asks")
                .iter()
                .any(|a| dispatch::waiting(a) && !self.ended.contains(&a["id"]))
    }

    /// Published on a change, and again after `state_beats` without one.
    pub(super) async fn advertise(&mut self, bus: &Bus, state: &RunState) -> Result<()> {
        if !self.attends(bus.host()?) || self.cleared() {
            return Ok(());
        }
        if self.seen.get("ended").is_some()
            && self.running.is_none()
            && bindings::owing(&self.seen, bus.host()?).next().is_none()
        {
            return Ok(());
        }
        let binding = bindings::in_force(&self.seen).context("no binding")?;
        let cfg = work::config(&self.name, &self.seen, &state.rules, None);
        if self.worker() && self.running.is_none() {
            let rules = if state.invalid {
                &Value::Null
            } else {
                &state.rules
            };
            runnable(&self.name, &self.seen, rules).context("the binding in force cannot run")?;
        }
        let mut body = seat_event(&self.name, binding, &state.rules, "idle")?;
        body["activity"] = json!(self.activity.advertise());
        body["binding"] = json!({"number":binding["number"],"host":binding["host"]});
        let queued = self.pending.len();
        let task = seat::task(&self.seat);
        let hold = cfg.as_ref().ok().and_then(|cfg| state.holding(cfg, &task));
        let login = cfg
            .as_ref()
            .ok()
            .and_then(|cfg| state.login_status(cfg, &task, queued, bus.hub.clock().now()));
        let status = if self.running.is_some() {
            body["turn"] = turn_event(&self.seen["turn"]);
            "busy"
        } else if state.stopped {
            "stopped"
        } else if state.invalid {
            body["held"] = json!({"reason":passed::UNREAD,"queued":queued});
            "held"
        } else if let Some(h) = hold {
            body["held"] =
                json!({"id":h.id,"rules":state.revision,"reason":h.reason,"queued":queued});
            "held"
        } else if let Some((status, held)) = login {
            if !held.is_null() {
                body["held"] = held;
            }
            status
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
            self.unchanged = 0;
        }
        Ok(())
    }

    /// Whether the drain may count this worker stopped: it is held, with no turn.
    pub(super) fn listed(&self, host: &str) -> bool {
        self.serves(host) && !self.over()
    }

    /// Whether the drain may answer for this worker: it has nothing here,
    /// its binding can run nothing, or it serves and its held statement is out.
    pub(super) fn settled_for_drain(&self, host: &str, rules: &Value) -> bool {
        !self.here(host)
            || self.over()
            || (self.running.is_none() && self.unread.is_some())
            || (self.running.is_none()
                && !rules.is_null()
                && work::config(&self.name, &self.seen, rules, None).is_err())
            || (self.serves(host) && self.said["state"] == "held")
    }

    /// What this worker does to the tree of its task on this host. A wait
    /// whose answer is here holds it no longer, also while another worker's
    /// turn keeps that answer from its own. An end or a done that is not on
    /// the hub keeps the tree as the debt did: no other work starts before
    /// the task's readers can know what it stands on.
    fn tree_state(&self, host: &str) -> Tree {
        let here = self.here(host);
        let waits = here && self.awaits();
        if self.verifying()
            || self.running.is_some()
            || self.unread.is_some()
            || (here && self.seen.get("turn").is_some())
            || (!self.cleared() && waits)
        {
            Tree::Busy
        } else if !self.cleared()
            && (bindings::owing(&self.seen, host).next().is_some()
                || bindings::unstated(&self.seen, host)
                || (here && !bindings::published(&self.seen)))
        {
            Tree::Kept
        } else {
            Tree::Free
        }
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

/// A note of a cleared seat ends as a drop that names the clearing of `name`.
/// False: it is not the seat's to end, as it was moved to another, or its
/// document cannot be read.
pub(super) async fn drop_note(bus: &Bus, name: &str, at: u64, msg: &Message) -> Result<bool> {
    let key = dispatch::note_key(&msg.env.id);
    let dropped = loop {
        let old = bus.hub.doc_get(&key).await?;
        let mut note = match &old {
            Some(d) => d.value.clone(),
            // The seat whose document the revision is of.
            None => json!({"seat":seat::parts(name)?,"note":msg.env.id,"seq":msg.place.seq}),
        };
        if old.is_some() && !passed::readable(bus, &msg.env.id, &note) {
            return Ok(false);
        }
        // An end that a turn wrote is that turn's: there is no drop to state.
        if let Some(end) = note.get("end") {
            break end["kind"] == "drop"
                && end.get("cleared").is_some()
                && ways::ours(name, &note["seat"]);
        }
        if !ways::ours(name, &note["seat"]) {
            return Ok(false);
        }
        ways::settle(&mut note, "refused");
        note["end"] = json!({"kind":"drop","cleared":{"revision":at},
            "at":utc_stamp(bus.hub.clock().now())});
        bus.check("doc.bridge.note.v1", &note)?;
        match bus.put(&key, note, old.map(|d| d.revision)).await {
            Err(kit::HubError::Conflict { .. }) => continue,
            other => {
                other?;
                break true;
            }
        }
    };
    if dropped {
        completion::dropped(bus, name, msg).await?;
    }
    Ok(true)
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
            let watch = async {
                match &mut b.watch {
                    Some(watch) => watch.next().await,
                    None => futures::future::pending().await,
                }
            };
            let step = tokio::select! {
                verified = b.verification.next() => verified.map(|()| Step::Verified),
                doc = watch => doc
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

/// The live document of the seat `name`, where it can be read.
pub(super) async fn readable(bus: &Bus, name: &str) -> Result<Option<Doc>> {
    let key = seat::document(name);
    let live = bus.hub.doc_get(&key).await;
    let live = live.map_err(|e| seat::Unread::undecoded(&key, e))?;
    if let Some(doc) = &live {
        seat::check(bus, name, Some(doc.revision), &doc.value)?;
    }
    Ok(live)
}

/// A note for a worker that this host cleared after the worker's own inbox
/// closed is dropped. Every other note is its worker's own inbox's: this
/// inbox ends it for itself alone. `again`: when to look once more at one
/// whose clearing is not marked yet.
pub(super) async fn late(
    bus: &Bus,
    data: &std::path::Path,
    d: Delivery,
    again: std::time::Duration,
) -> Result<()> {
    let Ok(msg) = &d.message else {
        return Ok(d.term().await?);
    };
    if let Some(seat @ Seat::Worker { .. }) = msg.env.recipient() {
        let name = seat::key(&seat)?;
        let live = match readable(bus, &name).await {
            Ok(live) => live,
            // Only a document that can be read says that the worker is cleared.
            Err(error) if seat::Unread::of(&error).is_some() => {
                d.nak(again).await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if let Some(doc) = live
            && bindings::host(&doc.value) == Some(bus.host()?)
            && doc.value["cleared"] == true
        {
            let at = doc.value["cleared_by"]["revision"].as_u64();
            let Some(at) = at.filter(|_| drained(&doc.value)) else {
                // The clearing is not marked yet, or the worker's own inbox
                // may take it or close first: this inbox looks again after
                // the drain could have come.
                return Ok(d.nak(again).await?);
            };
            // Another bridge of this host may still act for the worker.
            let locks = &bus.bound.locks;
            let Some(_lock) = locks.share(data, &seat::lock(&seat)?)? else {
                return Ok(d.nak(again).await?);
            };
            // The clearing is of the note itself, not of the word that it was moved.
            let Some((d, _)) = passed::arrived(bus, &name, &Default::default(), d).await? else {
                return Ok(());
            };
            let msg = d.message.as_ref().ok().context("no message")?;
            if !drop_note(bus, &name, at, msg).await? {
                return Ok(d.nak(again).await?);
            }
            return Ok(d.ack().await?);
        }
    }
    Ok(d.term().await?)
}

/// Consume only the place reserved for Ready. This says nothing about the
/// turn's lifetime or whether the subsequent binding write succeeds. In
/// particular, a fresh start would cancel an escalation and mislead renewal.
pub(super) async fn fence_ready(bus: &Bus, turn: &str, tail: u64) -> Result<()> {
    let body = json!({"turn":turn,"tail":tail});
    bus.check("evt.bridge.fence.v1", &body)?;
    let fence = Draft::new("evt.bridge.fence", body).expected_events_tail(tail);
    let through = match bus.hub.publish(fence).await {
        Ok(receipt) => receipt.place.seq,
        Err(kit::HubError::Conflict { .. }) => bus.hub.events_tail().await?.seq,
        Err(error) => return Err(error.into()),
    };
    ensure!(through > tail, "Ready slot still open after {tail}");
    Ok(())
}

/// A Ready in flight can only take the place immediately after its saved tail.
pub(super) async fn close_ready_slot(bus: &Bus, turn: &Value) -> Result<()> {
    if let Some(tail) = turn["ready_tail"].as_u64()
        && bus.hub.events_tail().await?.seq <= tail
    {
        ensure!(completion::startable(bus, turn), "invalid Ready turn start");
        let id = turn["id"].as_str().context("missing Ready turn id")?;
        fence_ready(bus, id, tail).await?;
    }
    Ok(())
}

/// A new reservation invalidates the seat write. Neither host's disk report is needed.
pub(super) async fn save_binding(bus: &Bus, doc: &mut Record, next: Value) -> Result<bool> {
    if next.get("turn").is_none() {
        close_ready_slot(bus, &doc.value["turn"]).await?;
    }
    doc.save_if_current(bus, next).await
}

impl Bridge {
    /// Inventory before acquiring leases. A held copy only selects candidates.
    /// The live read, watch and lock in track still decide ownership.
    pub(super) async fn find_bound(&mut self) -> Result<Vec<String>> {
        self.discover(true).await
    }

    async fn discover(&mut self, before_leases: bool) -> Result<Vec<String>> {
        if self.state.workers.is_none() {
            self.state.workers = self.bus.hub.doc_hold(seat::SEATS).await.ok();
        }
        if let Some(held) = &self.state.workers {
            match held.newest().await {
                Ok(docs) => {
                    return Ok(docs
                        .values()
                        .filter(|doc| self.candidate(doc))
                        .map(|doc| seat::name_of(&doc.name).to_owned())
                        .collect());
                }
                Err(kit::HubError::Invalid(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if before_leases {
            self.inventory_by_key().await
        } else {
            self.keys_for_discovery().await
        }
    }

    // On a beat let the ordinary maintenance queue reserve and read the
    // keys. A damaged row must not force a serial scan on every retry.
    pub(super) async fn keys_for_discovery(&mut self) -> Result<Vec<String>> {
        Ok(self
            .bus
            .hub
            .doc_keys(seat::SEATS)
            .await?
            .iter()
            .map(|key| seat::name_of(key).to_owned())
            .collect())
    }

    fn candidate(&self, doc: &Doc) -> bool {
        let host = &self.opts.host;
        let name = seat::name_of(&doc.name);
        if !seat::is_bound(name) {
            return false;
        }
        let worker = matches!(seat::parts(name), Ok(Seat::Worker { .. }));
        let value = &doc.value;
        // A damaged worker without a clear remote owner may have run here.
        concerns(value, worker, host)
            || (worker
                && bindings::host(value).is_none_or(|h| h == host)
                && seat::check(&self.bus, name, Some(doc.revision), value).is_err())
    }

    /// Isolate non-JSON rows before taking leases too. Only candidates
    /// and failed reads need another live look after control seats open.
    pub(super) async fn inventory_by_key(&mut self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for key in self.bus.hub.doc_keys(seat::SEATS).await? {
            let name = seat::name_of(&key);
            if !seat::is_bound(name) {
                continue;
            }
            match self.bus.hub.doc_get(&key).await {
                Ok(None) => continue,
                Ok(Some(doc)) if !self.candidate(&doc) => continue,
                _ => names.push(name.to_owned()),
            }
        }
        Ok(names)
    }

    pub(super) async fn track_inventory(&mut self, names: Vec<String>) {
        let mut listed = self.listed();
        listed.extend(names);
        for name in listed {
            self.track(&name).await;
        }
    }

    /// Follow a seat whose document gives this host something to do. One that
    /// cannot be read now is looked at again at the next beat.
    pub(super) async fn track(&mut self, name: &str) {
        // Preserve the previous failure through a cancelled read.
        let result = self.try_track(name).await;
        self.astray.remove(name);
        self.state.unread.remove(name);
        if let Err(error) = result {
            tracing::warn!("{name} is looked at again at the next beat: {error:#}");
            self.astray.insert(name.to_owned());
            if let Some(bound) = self.bound.get_mut(name) {
                bound.set_aside(&error).await;
            } else if let Some(unread) = seat::Unread::of(&error) {
                self.state.unread.insert(name.into(), unread.clone());
            }
        }
    }

    /// Look at a seat that nobody follows here, where `error` says that its document
    /// cannot be read: health then names it.
    pub(super) async fn track_unread(&mut self, error: &anyhow::Error) {
        if let Some(unread) = seat::Unread::of(error)
            && !self.bound.contains_key(&unread.name)
            && !self.astray.contains(&unread.name)
        {
            self.track(&unread.name).await;
        }
    }

    async fn try_track(&mut self, name: &str) -> Result<()> {
        // Each failed look leaves the name there, whatever its error was.
        let failed = self.astray.contains(name);
        if !self.bound.contains_key(name) {
            let worker = matches!(seat::parts(name)?, Seat::Worker { .. });
            let key = seat::document(name);
            let doc = self.bus.hub.doc_get(&key).await;
            let doc = doc.map_err(|e| seat::Unread::undecoded(&key, e))?;
            let read = doc.as_ref().map_or(Ok(()), |d| {
                seat::check(&self.bus, name, Some(d.revision), &d.value)
            });
            let (seen, at) = doc.map_or((Value::Null, Revision(0)), |d| (d.value, d.revision));
            // A worker whose document does not say whose it is may have run here, and
            // one of this host is held whatever else it says. A topic is its control
            // seat's.
            let ours = bindings::host(&seen).is_none_or(|host| host == self.opts.host);
            let held = worker && read.is_err() && ours;
            let mut bound = Bound::open(&self.bus, name, seen, at);
            bound.aside = failed;
            if !held && !bound.kept(&self.opts.host) && !self.listed().contains(name) {
                return Ok(());
            }
            read?;
            self.bound.insert(name.into(), bound);
        }
        let bound = self.bound.get_mut(name).unwrap();
        bound.take(&self.bus, &self.opts, &self.state.rules).await
    }

    /// The topics that a seat served here lists.
    fn listed(&self) -> std::collections::BTreeSet<String> {
        self.seats
            .values()
            .flat_map(|seat| seat.topics.keys().cloned())
            .collect()
    }

    /// Leave a hub retry for other work before the next beat where
    /// possible, and always before the supplied cutoff.
    pub(super) fn worker_deadline(&self, beat: Time, expiry: Time) -> Time {
        let retry = self.state.tuning.hub_retry();
        let end = if retry < tuning::beat() {
            beat - retry
        } else {
            beat
        };
        end.min(expiry - retry)
    }

    /// A full seat pass also reads pending notes. If those took a beat,
    /// renew the leases alone before budgeting work from the new writes.
    pub(super) async fn refresh_for_workers(
        &mut self,
        bus: &Bus,
        beat: Time,
        leases: &Leases,
    ) -> Result<Time> {
        self.beat_seats(bus).await?;
        let now = bus.hub.clock().now();
        if !self.has_inline_renewal() {
            let next = now + tuning::beat();
            leases.renewed(next);
            return Ok(self.worker_deadline(next, leases.expiry()));
        }
        leases.renewed(beat);
        if now >= beat {
            self.renew_due(Some(leases)).await?;
            return Ok(self.after_refresh(now + tuning::beat(), leases.expiry()));
        }
        Ok(self.after_refresh(beat, leases.expiry()))
    }

    /// The scheduled beat can already be past. Give the queues up to
    /// one beat from completion, reserving the observed refresh cost
    /// for the next pass when renewal is inline.
    pub(super) fn after_refresh(&self, beat: Time, expiry: Time) -> Time {
        self.worker_window(beat - tuning::beat(), self.bus.hub.clock().now(), expiry)
    }

    fn worker_window(&self, start: Time, finished: Time, expiry: Time) -> Time {
        let latest = Leases::cutoff(start + tuning::beat()) - (finished - start);
        self.worker_deadline(finished + tuning::beat(), expiry.min(latest))
    }

    // When two serial control writes leave no worker allowance, poll the
    // queue alongside the next write. Keepers enforce their own cutoff.
    pub(super) async fn worker_pass(
        &mut self,
        leases: &Leases,
        until: Time,
        proofs: bool,
    ) -> Result<()> {
        let now = self.bus.hub.clock().now();
        let parallel = now >= leases.due()
            && until < self.worker_deadline(now + tuning::beat(), leases.expiry());
        let end = if parallel {
            self.worker_deadline(now + tuning::beat(), leases.expiry())
        } else {
            until
        };
        self.state.worker_until = Some(end);
        let controls = if parallel {
            self.controls_to_renew()
        } else {
            Vec::new()
        };
        let bus = self.bus.clone();
        let queue = async {
            if proofs {
                self.judge_bound().await;
            } else {
                self.beat_bound(end).await;
            }
        };
        if !controls.is_empty() {
            let admission = Admission::default();
            let write = admission.during(&bus, leases, &controls, std::future::ready(()));
            let (renewed, ()) = tokio::join!(write, queue);
            if let Err(error) = renewed {
                self.renewal_failed(error).await?;
            }
        } else {
            queue.await;
        }
        Ok(())
    }

    /// A renewal during reconciliation can consume the proof allowance.
    /// Measure the replacement from the write, so intervening work still counts.
    pub(super) async fn judge_after_renewal(&mut self, leases: Option<&Leases>) -> Result<()> {
        self.renew_due(leases).await?;
        if let Some(leases) = leases
            && let Some((start, finished)) = *leases.renewal.lock().unwrap()
        {
            self.state.worker_until = Some(self.worker_window(start, finished, leases.expiry()));
        }
        if leases.is_some() && self.state.proof_turn && !self.has_inline_renewal() {
            // A slow rules read can consume the entire maintenance window.
            // Independent keepers leave the dedicated proof pass a full beat.
            let next = self.bus.hub.clock().now() + tuning::beat();
            self.state.worker_until = Some(self.worker_deadline(next, Leases::cutoff(next)));
        }
        if let (Some(leases), Some(until)) = (leases, self.state.worker_until) {
            self.worker_pass(leases, until, true).await?;
        } else {
            self.judge_bound().await;
        }
        self.renew_due(leases).await
    }

    /// One round may span several beats. Pop before waiting so even a
    /// permanently blocked first worker gives its successors a turn.
    pub(super) async fn beat_bound(&mut self, until: Time) {
        let clock = self.bus.hub.clock();
        if self.state.maintenance.is_empty() {
            let names: std::collections::BTreeSet<_> = self
                .astray
                .iter()
                .chain(self.bound.keys())
                .cloned()
                .collect();
            self.state.maintenance.extend(names);
            if !self.state.leaving {
                self.state.discovering = true;
                let found = tokio::select! {
                    biased;
                    ()=clock.until(until)=>return,
                    found=self.discover(false)=>found,
                };
                match found {
                    Ok(names) => {
                        self.state.discovering = false;
                        for name in names {
                            if matches!(seat::parts(&name), Ok(Seat::Worker { .. }))
                                && !self.bound.contains_key(&name)
                                && !self.astray.contains(&name)
                            {
                                self.state.maintenance.push_back(name);
                            }
                        }
                    }
                    Err(error) => tracing::warn!("worker discovery deferred: {error}"),
                }
            }
        }
        let mut first = true;
        while clock.now() < until {
            let Some(name) = self.state.maintenance.pop_front() else {
                break;
            };
            let completed = tokio::select! {
                biased;
                () = clock.until(until) => false,
                () = self.maintain(&name) => true,
            };
            if !completed {
                if !self.bound.contains_key(&name) {
                    self.astray.insert(name.clone());
                }
                // A check that only got the tail of a beat gets a full
                // chance next time. A stuck first check waits a round.
                if !first {
                    self.state.maintenance.push_front(name);
                }
                break;
            }
            first = false;
        }
    }

    async fn maintain(&mut self, name: &str) {
        if !self.bound.contains_key(name) {
            if !self.state.leaving {
                self.track(name).await;
            }
        } else {
            let bound = self.bound.get_mut(name).unwrap();
            let step = async {
                if matches!(
                    bound.maintenance,
                    Maintenance::Beat | Maintenance::Notes | Maintenance::Refresh
                ) {
                    bound.beat(&self.bus, &self.state.tuning).await?;
                    bound.maintenance = Maintenance::Observe;
                }
                bound
                    .continue_take(&self.bus, &self.opts, &self.state.rules)
                    .await
            };
            if let Err(error) = step.await {
                bound.set_aside(&error).await;
                return;
            }
            self.astray.remove(name);
            self.state.unread.remove(name);
        }
        if !self.state.leaving && self.bound.contains_key(name) {
            self.tell_worker(name).await;
        }
    }

    pub(super) async fn step_bound(&mut self, name: &str, step: Result<Step>) {
        let (bus, opts, rules) = (&self.bus, &self.opts, &self.state.rules);
        let Some(bound) = self.bound.get_mut(name) else {
            return;
        };
        let done = async {
            match step? {
                Step::Replayed | Step::Verified => Ok(()),
                Step::Note(d) => bound.on_delivery(bus, *d).await,
                Step::Changed(doc) => {
                    let newer = doc.revision > bound.at;
                    bound.changed(bus, &opts.host, doc).await?;
                    if bound.maintenance != Maintenance::Beat {
                        if newer
                            && (bound.maintenance != Maintenance::Recover
                                || !bound.here(&opts.host))
                        {
                            bound.maintenance = Maintenance::Observe;
                        }
                        return Ok(());
                    }
                    bound.take(bus, opts, rules).await
                }
            }
        };
        if let Err(error) = done.await {
            bound.set_aside(&error).await;
        }
    }

    pub(super) async fn finish_bound(&mut self, name: &str, out: Result<TurnOut>) {
        let Some(bound) = self.bound.get_mut(name) else {
            return;
        };
        if let Err(error) = bound.finish(&self.bus, out).await {
            bound.set_aside(&error).await;
        }
    }

    /// Every topic that a seat served here lists, with its task and its
    /// record: also one that is not tracked, as its first read failed.
    fn topics(&self) -> impl Iterator<Item = (&String, Value, &Document)> {
        self.seats
            .values()
            .flat_map(|seat| &seat.topics)
            .filter_map(|(name, doc)| Some((name, seat::task(&seat::parts(name).ok()?), doc)))
    }

    /// The control seats of this host that another bridge of it may serve: those that
    /// this one could not take, and those that left the rules while the other has them.
    pub(super) fn desks_elsewhere(&self) -> Vec<String> {
        let state = &self.state;
        let theirs = |name: &&str| {
            let had = self.bus.bound.locks.elsewhere(&self.opts.data_dir, name);
            had.unwrap_or(true)
        };
        let retiring = state.retiring_docs.iter().map(|key| seat::name_of(key));
        let names: std::collections::BTreeSet<&str> = (state.unavailable.iter())
            .map(|cfg| cfg.name.as_str())
            .chain(retiring.filter(theirs))
            .filter(|name| !self.seats.contains_key(*name) && !state.unread.contains_key(*name))
            .collect();
        names.into_iter().map(str::to_owned).collect()
    }

    /// The tree of each worker here and what the others do to it, in one pass.
    pub(super) async fn trees(&mut self) -> Trees {
        let host = self.opts.host.as_str();
        let seats = self.seats.iter();
        let topics = self.topics();
        let mut trees = Trees {
            host: host.into(),
            uses: BTreeMap::new(),
            seats: seats.map(|(n, s)| (n.clone(), s.doc.clone())).collect(),
            topics: topics
                .map(|(n, of, d)| (n.clone(), of, d.clone()))
                .collect(),
            elsewhere: self.desks_elsewhere(),
            data: Some(self.opts.data_dir.clone()),
        };
        for b in self.bound.values() {
            if let Some(tree) = seat::tree(&b.seat, host) {
                trees.add(tree, &b.name, b.tree_state(host));
            }
        }
        // A topic or a control seat that waits on a build or a test run of a
        // task holds that task's tree: no worker's turn, nor a round end,
        // changes it meanwhile. The record written here is read, not the
        // watch's copy, which can lag an admission.
        for (name, task, doc) in self.topics() {
            if topic_waits(doc, self.bound.get(name).map(|b| &b.seen))
                && let Some(tree) = seat::task_tree(&task, host)
            {
                trees.add(tree, name, Tree::Busy);
            }
        }
        // So does a topic of a control seat that another bridge of this host serves.
        for b in self.bound.values().filter(|b| b.elsewhere && !b.worker()) {
            if list(&b.seen, "asks").iter().any(dispatch::waiting)
                && let Some(tree) = seat::task_tree(&seat::task(&b.seat), host)
            {
                trees.add(tree, &b.name, Tree::Busy);
            }
        }
        for (name, seat) in &self.seats {
            // A sign-off, a contract read or a close of one of its topics runs there.
            let runs = seat
                .running
                .iter()
                .chain(seat.ends.values().map(|(run, _)| run));
            for tree in runs.filter_map(|run| run.claims.clone()) {
                trees.add(tree, name, Tree::Busy);
            }
        }
        for (name, record) in trees.seats.clone() {
            let name = name.as_str();
            match record.try_lock() {
                Ok(doc) => {
                    let scoped = match replies::scoped(&self.bus, &doc.value).await {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::warn!("cannot read waits of {name}: {error:#}");
                            trees.add(format!("{host}={ANY_TREE}=0"), name, Tree::Busy);
                            continue;
                        }
                    };
                    for ask in list(&scoped, "asks")
                        .iter()
                        .filter(|a| dispatch::waiting(a))
                    {
                        if let Some(tree) = seat::task_tree(&ask["task"], host) {
                            trees.add(tree, name, Tree::Busy);
                        }
                    }
                }
                // Being written now, for any task: every tree waits a pass.
                Err(_) => trees.add(format!("{host}={ANY_TREE}=0"), name, Tree::Busy),
            }
        }
        // A turn cut short may still have it for tree, or a run of it may go on there.
        for tree in self.claims.held() {
            trees.add(tree.clone(), "", Tree::Busy);
        }
        // A seat whose document could not be read may run or owe there: its
        // tree is reserved until the next beat reads it.
        for name in self.astray.iter().chain(&self.state.maintenance) {
            if !self.bound.contains_key(name)
                && let Ok(seat) = seat::parts(name)
                && let Some(tree) = seat::tree(&seat, host)
            {
                trees.add(tree, name, Tree::Busy);
            }
        }
        trees
    }

    /// Judge the waits of every worker here, before anyone looks at the trees.
    pub(super) async fn judge_bound(&mut self) {
        let mut names: Vec<_> = self.bound.keys().cloned().collect();
        if let Some(after) = self.state.proof_after.take() {
            let start = names.partition_point(|n| n <= &after);
            names.rotate_left(start);
        }
        let mut previous = names.last().cloned();
        let mut tried = false;
        for name in names {
            let worker = self.bound.get_mut(&name).unwrap();
            let needed = !worker.pending.is_empty()
                && list(&worker.seen, "asks").iter().any(dispatch::waiting);
            if !needed {
                worker.judgment = None;
            }
            if !needed || self.state.proof_after.is_some() {
                worker.ended.clear();
                worker.given_up.clear();
                continue;
            }
            let out = self
                .state
                .worker_until
                .is_some_and(|end| self.bus.hub.clock().now() >= end);
            if !worker.judge_until(&self.bus, self.state.worker_until).await {
                // Retry a partial allowance first. Rotate past a worker
                // that exhausted a full allowance on its own.
                self.state.proof_after = if tried || out {
                    previous.take()
                } else {
                    Some(name)
                };
            } else {
                tried = true;
                previous = Some(name);
            }
        }
    }

    pub(super) async fn renewal_failed(
        &mut self,
        (name, error): (String, anyhow::Error),
    ) -> Result<()> {
        self.seats
            .get_mut(&name)
            .context("missing control seat")?
            .failed(&self.bus.waiting(), error)
            .await
    }

    // Served desks renew independently. Only desks without a keeper
    // need an inline write while a worker holds their record.
    fn inline_controls(&self) -> impl Iterator<Item = (&String, &SeatRt)> {
        self.seats
            .iter()
            .filter(|(_, s)| s.held.is_none() && s.keeper.is_none())
    }

    pub(super) fn has_inline_renewal(&self) -> bool {
        self.inline_controls().next().is_some()
    }

    fn controls_to_renew(&self) -> Vec<(String, Document)> {
        self.inline_controls()
            .map(|(n, s)| (n.clone(), s.doc.clone()))
            .collect()
    }

    /// Only for work that holds no control document. If one seat becomes
    /// unreadable, keep the same future and renew the remaining seats.
    pub(super) async fn with_renewals<T>(
        &mut self,
        leases: Option<&Leases>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let Some(leases) = leases else {
            return work.await;
        };
        let admission = Admission::default();
        tokio::pin!(work);
        loop {
            let controls = self.controls_to_renew();
            if controls.is_empty() {
                return work.await;
            }
            match admission
                .during(&self.bus, leases, &controls, &mut work)
                .await
            {
                Ok(done) => return done,
                Err(failure) => self.renewal_failed(failure).await?,
            }
        }
    }

    pub(super) async fn renew_due(&mut self, leases: Option<&Leases>) -> Result<()> {
        let Some(leases) = leases else { return Ok(()) };
        let next = *leases.next.lock().unwrap();
        if self.bus.hub.clock().now() >= next {
            self.with_renewals(Some(leases), std::future::ready(Ok(())))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn on_refused(&mut self, d: Delivery) {
        let Ok(msg) = &d.message else {
            let _ = d.ack().await;
            return;
        };
        let Some(target) = mend::target(&self.bus, msg) else {
            let _ = d.ack().await;
            return;
        };
        if let Some(old) = self
            .unrouted_mends
            .iter_mut()
            .find(|old| old.place() == d.place())
        {
            replace_mend(old, d);
            return;
        }
        let host = self.opts.host.clone();
        let refusal_id = json!(target.refusal_id);
        if let Some(bound) = self.bound.get_mut(&target.key) {
            if let Some(old) = bound.mends.iter_mut().find(|old| old.place() == d.place()) {
                replace_mend(old, d);
                return;
            }
            if let Some(old) = bound
                .running
                .as_mut()
                .and_then(|r| r.mend.as_mut())
                .filter(|old| old.place() == d.place())
            {
                replace_mend(old, d);
                return;
            }
            if let Some((_, old)) = bound
                .settling
                .iter_mut()
                .find(|(_, old)| old.place() == d.place())
            {
                replace_mend(old, d);
                if let Err(error) = bound.ack_settled(&self.bus).await {
                    tracing::warn!("ack of a redelivered refused Ready: {error}");
                }
                return;
            }
            if bound.here(&host) {
                bound.accept_mend(d, &refusal_id).await;
                return;
            }
        }
        match self.bus.hub.doc_get(&seat::document(&target.key)).await {
            Ok(Some(doc))
                if (bindings::host(&doc.value) == Some(host.as_str())
                    || (concerns(&doc.value, true, &host)
                        && mend::pending_turn(&doc.value, &refusal_id).is_some()))
                    && !ways::over(&doc.value)
                    && !mend::settled(&doc.value, &refusal_id) =>
            {
                self.track(&target.key).await;
                if let Some(bound) = self.bound.get_mut(&target.key) {
                    if bound.here(&host) {
                        bound.accept_mend(d, &refusal_id).await;
                    } else if let Some(turn_id) = mend::pending_turn(&bound.seen, &refusal_id) {
                        bound.settling.push((Some(turn_id), d));
                    } else {
                        self.unrouted_mends.push_back(d);
                    }
                } else {
                    self.unrouted_mends.push_back(d);
                }
            }
            Ok(_) => {
                let _ = d.ack().await;
            }
            Err(error) => {
                tracing::warn!(
                    "could not route refused Ready {} for {}: {error:#}",
                    target.refusal_id,
                    target.key
                );
                self.unrouted_mends.push_back(d);
            }
        }
    }

    pub(super) async fn route_mends(&mut self) {
        for d in std::mem::take(&mut self.unrouted_mends) {
            self.on_refused(d).await;
        }
        for d in &self.unrouted_mends {
            if let Err(error) = d.in_progress().await {
                tracing::warn!("could not extend refused Ready delivery: {error:#}");
            }
        }
    }

    pub(super) async fn reconcile_bound(
        &mut self,
        start: bool,
        leases: Option<&Leases>,
    ) -> Result<()> {
        let controls = self.controls_to_renew();
        let host = self.opts.host.clone();
        let listed = self.listed();
        for name in &listed {
            // One that cannot be read is looked at again at the next beat.
            if !self.bound.contains_key(name) && !self.state.unread.contains_key(name) {
                self.track(name).await;
            }
        }
        self.bound
            .retain(|name, b| b.kept(&host) || listed.contains(name));
        let mut trees = self.trees().await;
        let names: Vec<_> = self.bound.keys().cloned().collect();
        for name in names {
            let (bus, opts, state) = (&self.bus, &self.opts, &self.state);
            let bound = self.bound.get_mut(&name).unwrap();
            let tree = seat::tree(&bound.seat, &host);
            let admission = match &tree {
                Some(_) => trees.admission(&bound.seat, &[&name]),
                None => Admission::default(),
            };
            let others = tree
                .as_ref()
                .map_or(Tree::Free, |t| trees.others(t, &[&name]));
            let turns = &mut self.turns;
            let was = bound.wrong.take();
            let step = async {
                bound.drop_notes(bus).await?;
                if start && !bus.stopping() {
                    bound
                        .start_next(bus, state, opts, turns, others, &admission)
                        .await?;
                }
                bound.advertise(bus, state).await
            };
            let done = match leases {
                Some(leases) if !controls.is_empty() => {
                    match admission.during(bus, leases, &controls, step).await {
                        Ok(done) => done,
                        Err(failure) => {
                            // The tree snapshot is no longer safe for admissions.
                            bound.set_aside(&failure.1).await;
                            return self.renewal_failed(failure).await;
                        }
                    }
                }
                _ => step.await,
            };
            if let Err(error) = done {
                bound.set_aside(&error).await;
            }
            // One that is not served yet stays wrong until it is.
            if bound.wrong.is_none() && !bound.serves(&host) {
                bound.wrong = was;
            }
            // A turn that started holds the tree for the workers after it.
            let now = bound.tree_state(&host);
            if let Some(entry) = tree
                .and_then(|t| trees.uses.get_mut(&t))
                .and_then(|v| v.iter_mut().find(|(n, _)| *n == name))
            {
                entry.1 = now;
            }
            let read = bound.unread.is_none();
            if read && !self.state.stopped && !self.bus.stopping() {
                self.start_chore(&name);
            }
        }
        Ok(())
    }

    pub(super) async fn advertise_bound(&mut self) {
        let (bus, state) = (&self.bus, &self.state);
        for bound in self.bound.values_mut() {
            if let Err(error) = bound.advertise(bus, state).await {
                bound.set_aside(&error).await;
            }
        }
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

    /// Decide a bind. An error leaves its outcome unknown: the caller asks the
    /// document again, and only a write that is there is done.
    pub(super) async fn bind(&mut self, msg: &Message) -> Result<Reply> {
        let decided = self.try_bind(msg).await;
        // The worker is held here, also where nothing of it was followed yet.
        if let Some(unread) = decided.as_ref().err().and_then(seat::Unread::of)
            && !self.bound.contains_key(&unread.name)
        {
            let (name, unread) = (unread.name.clone(), unread.clone());
            self.astray.insert(name.clone());
            self.state.unread.insert(name, unread);
        }
        decided
    }

    async fn try_bind(&mut self, msg: &Message) -> Result<Reply> {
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
        // Without the worker's lock only its document is written, by its revision. What
        // is to be published then is left in it for the bridge that has the lock.
        let locks = &self.bus.bound.locks;
        let lock = locks.share(&self.opts.data_dir, &seat::lock(&worker)?)?;
        let ours = lock.is_some();
        if body["again"] == true && ours {
            // What is left of the life before goes first: its clearing is
            // stated, and the notes that came for it here are dropped.
            {
                let mut doc = record.lock().await;
                seat::read(&self.bus, &mut doc).await?;
                let rules = &self.state.rules;
                chores::state_clearing(&self.bus, &name, &mut doc, rules).await?;
            }
            if let Some(bound) = self.bound.get_mut(&name) {
                bound.look(&self.bus).await?;
                bound.drop_notes(&self.bus).await?;
            }
        }
        {
            let mut doc = record.lock().await;
            loop {
                seat::read(&self.bus, &mut doc).await?;
                // A new life would hide a clearing that is not stated yet: whoever has the
                // worker states it first. Looked at in the value that the write replaces.
                ensure!(
                    body["again"] != true
                        || doc.value["cleared"] != true
                        || doc.value.get("cleared_by").is_some(),
                    "the clearing of {name} is still to be stated"
                );
                let mut old = doc.revision.is_some().then(|| doc.value.clone());
                // A turn that `--over` writes over is settled first: its note
                // is fenced, and the start of one that ran is published.
                // Whether it would write at all builds no end: that needs the
                // turn's start, which the cut may have to rebuild.
                let mut decision =
                    bindings::bind(old.as_ref(), body, &msg.env.id, host, false, now)?;
                if !void && matches!(decision, bindings::Bind::Write(_)) {
                    if self.state.invalid || self.state.rules.is_null() {
                        return Ok(Reply::refused("the rules could not be read"));
                    }
                    if let Err(why) = bindings::fits(&self.state.rules, body, host) {
                        return Ok(Reply::refused(why));
                    }
                }
                // A void number leaves the turn as it is, for the bridge that runs it.
                if !void
                    && matches!(decision, bindings::Bind::Write(_))
                    && let Some(value) = &mut old
                    && value.get("turn").is_some()
                {
                    match work::cut(&self.bus, value, &self.state.rules, ours).await? {
                        Some(work::Cut::Admitted(turn)) => {
                            // The note ran: what it answered is settled here,
                            // and not what its turn asked since.
                            value["turn"] = turn;
                            replies::commit(&seat::document(&name), value);
                            decision =
                                bindings::bind(Some(value), body, &msg.env.id, host, true, now)?;
                        }
                        Some(work::Cut::Not) | None => {}
                    }
                }
                match decision {
                    bindings::Bind::Done => break,
                    bindings::Bind::Refused(why) => return Ok(Reply::refused(why)),
                    bindings::Bind::Write(next) => {
                        if save_binding(&self.bus, &mut doc, next).await? {
                            break;
                        }
                    }
                }
            }
            if host != self.opts.host && ours {
                // Only a played host answers for another. Its bridge settles the rest.
                if let Err(error) = work::publish_ends(&self.bus, &mut doc).await {
                    tracing::warn!("the ends of {name} are stated later: {error:#}");
                }
                if !void
                    && let Some(binding) = list(&doc.value, "bindings")
                        .iter()
                        .find(|b| b["step"] == body["step"])
                    && let Err(error) =
                        state_bound(&self.bus, &name, binding, &self.state.rules).await
                {
                    tracing::warn!("the binding of {name} is stated later: {error:#}");
                }
            }
        }
        // From the write on, the rest is the seat's, and retried at each beat.
        if host == self.opts.host {
            self.track(&name).await;
        }
        Ok(Reply::done())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn admission_defers_to_a_control_writer_or_its_unsettled_save() {
        let bus = Bus::test_bus();
        let doc = bus.bound.open("desk");
        let admission = Admission::with_control(doc.clone());
        let mut writer = doc.lock().await;
        assert!(matches!(
            futures::poll!(Box::pin(admission.hold(&bus))),
            std::task::Poll::Ready(None)
        ));
        writer.writing = Some(PendingWrite {
            value: Value::Null,
            fence_pending: false,
        });
        drop(writer);
        assert!(admission.hold(&bus).await.is_none());
        assert!(doc.try_lock().unwrap().writing.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn workers_get_a_pass_after_control_renewal_overruns_a_beat() {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let start = p.clock.now();
        let beat = start + tuning::beat();
        let expiry = Leases::cutoff(beat);
        for _ in 0..4 {
            p.clock.advance(chrono::Duration::seconds(8));
        }
        let until = bridge.after_refresh(beat, expiry);
        assert!(until > p.clock.now());
        assert!(until + (p.clock.now() - start) < expiry);
        let name = "worker.impl.demo.1";
        bridge.astray.insert(name.into());
        bridge.beat_bound(until).await;
        assert!(!bridge.state.discovering);
        assert!(!bridge.astray.contains(name));
        let mut worker = Bound::open(
            &bridge.bus,
            name,
            json!({"asks":[{"kind":"build","id":"ask"}]}),
            Revision(1),
        );
        worker
            .pending
            .push_back(Delivery::detached(note("pending")));
        bridge.bound.insert(name.into(), worker);
        bridge.state.worker_until = Some(until);
        bridge.judge_bound().await;
        assert!(bridge.state.proof_after.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_keeper_write_does_not_require_an_inline_renewal() {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        service::tests::install_keeper(&mut bridge).await;
        let gate = p.hub.gate(&format!("put:{}", seat::document("desk")));
        p.clock.advance(tuning::beat());
        gate.reached().await;
        let beat = p.clock.now();
        let leases = Leases::new(beat, Leases::cutoff(beat));
        assert!(bridge.controls_to_renew().is_empty());
        bridge.renew_due(Some(&leases)).await.unwrap();
        bridge.state.proof_turn = true;
        bridge.state.worker_until = Some(beat);
        bridge.judge_after_renewal(Some(&leases)).await.unwrap();
        assert!(bridge.state.worker_until.unwrap() > beat);
        gate.open();
    }

    fn pending_build_closure(bridge: &mut Bridge, name: &str) {
        let seen = json!({"seat":seat::parts(name).unwrap(),
            "bindings":[{"number":1,"host":bridge.opts.host}],
            "asks":[{"kind":"build","id":"ask"}]});
        let mut worker = Bound::open(&bridge.bus, name, seen, Revision(1));
        let (env, body) = Draft::new("note.closed", json!({}))
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(1),
                ..Default::default()
            })
            .stamp("coordinator", &*bridge.bus.hub.clock());
        worker.pending.push_back(Delivery::detached(Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        }));
        bridge.bound.insert(name.into(), worker);
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_and_proofs_run_during_repeated_slow_writes() {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        let desk = service::tests::control(&bridge, "desk").await;
        bridge.seats.insert("desk".into(), desk);
        let name = "worker.impl.demo.1";
        bridge.astray.insert(name.into());
        let beat = p.clock.now() + tuning::beat();
        let leases = Leases::new(beat, Leases::cutoff(beat));
        let write = chrono::Duration::seconds(44);
        p.clock.advance(write);
        for proofs in [false, true] {
            let until = bridge.after_refresh(leases.due(), leases.expiry());
            assert!(until <= p.clock.now());
            let gate = p.hub.gate(&format!("put:{}", seat::document("desk")));
            {
                let pass = bridge.worker_pass(&leases, until, proofs);
                tokio::pin!(pass);
                tokio::select! {
                    ()=gate.reached()=>{},
                    _=&mut pass=>panic!("missed slow renewal"),
                }
                p.clock.advance(write);
                gate.open();
                pass.await.unwrap();
            }
            if !proofs {
                assert!(!bridge.state.discovering && !bridge.astray.contains(name));
                pending_build_closure(&mut bridge, name);
                bridge.state.proof_after = Some(name.into());
            }
        }
        assert!(bridge.state.proof_after.is_none());
        assert_eq!(bridge.bound[name].ended, [json!("ask")]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proof_turn_survives_a_renewal_during_the_rules_read() {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        let desk = service::tests::control(&bridge, "desk").await;
        bridge.seats.insert("desk".into(), desk);
        let name = "worker.impl.demo.1";
        pending_build_closure(&mut bridge, name);
        bridge.state.proof_turn = true;
        bridge.state.proof_after = Some(name.into());
        // The previous renewal just took 29 seconds of a beat.
        let write = chrono::Duration::seconds(29);
        let beat = p.clock.now() + tuning::beat();
        let leases = Leases::new(beat, Leases::cutoff(beat));
        p.clock.advance(write);
        bridge.state.worker_until = Some(bridge.after_refresh(beat, leases.expiry()));
        let rules = p.hub.gate(&format!("get:{RULES}"));
        let renewal = p.hub.gate(&format!("put:{}", seat::document("desk")));
        let mut check = service::RulesCheck::default();
        {
            let pass = bridge.reconcile_with(Some(&leases), &mut check);
            tokio::pin!(pass);
            tokio::select! {
                () = rules.reached() => {},
                _ = &mut pass => panic!("missed rules read"),
            }
            p.clock.set(beat);
            tokio::select! {
                () = renewal.reached() => {},
                _ = &mut pass => panic!("missed renewal"),
            }
            p.clock.advance(chrono::Duration::seconds(1));
            rules.open();
            p.clock.set(beat + write);
            renewal.open();
            pass.await.unwrap();
        }
        assert!(bridge.state.proof_after.is_none());
        assert_eq!(bridge.bound[name].ended, [json!("ask")]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_sweep_cannot_reuse_an_old_proof() {
        let bus = Bus::test_bus();
        let mut worker = Bound::open(&bus, "worker.impl.demo.1", json!({}), Revision(1));
        worker.ended.push(json!("old"));
        worker.given_up.push(json!("old"));
        let now = bus.hub.clock().now();
        assert!(!worker.judge_until(&bus, Some(now)).await);
        assert!(worker.ended.is_empty() && worker.given_up.is_empty());
        assert!(worker.judge_until(&bus, Some(now + tuning::beat())).await);
    }

    /// Health names the kept reply and its reason until the records prove it, or its wait is
    /// over.
    #[tokio::test(start_paused = true)]
    async fn health_says_why_a_reply_is_kept_until_it_is_proven() {
        const BUILD: &str = "20261217-000000-aaaaaa";
        let (bus, _, memory) = Bus::test_hub();
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let (row, summary, record) = scripted::build(&seat, "ask-a", BUILD);
        let env = json!({"id":"reply-1","kind":"note.build","v":1,"time":"20261218T000000Z",
            "sender":"builder","to_parts":seat,
            "about":{"repo":"demo","issue":12,"ask":"ask-a"}});
        let bytes = serde_json::to_vec(&json!({"env":env,"body":summary})).unwrap();
        let reply = Message::decode(&bytes, kit::Place::new("notes", 1)).unwrap();
        let waits = json!({"seat":seat,"repo":"demo","issue":12,"asks":[row]});
        let mut worker = Bound::open(&bus, "worker.impl.demo.12", waits.clone(), Revision(1));
        worker.pending.push_back(Delivery::detached(reply));
        let health = |worker: &Bound| {
            let now = bus.hub.clock().now();
            worker.list_waiting(&RunState::default(), &bus.bound.refusals, now)
        };
        let why = format!(
            "worker.impl.demo.12: not proven to answer ask-a: the build has no valid record \
             (build {BUILD}): reply-1 --at none"
        );
        assert!(worker.judge_until(&bus, None).await);
        assert!(health(&worker).contains(&why), "{:?}", health(&worker));

        // An operator ended the wait.
        worker.seen["asks"] = json!([]);
        assert!(worker.judge_until(&bus, None).await);
        assert!(!health(&worker).contains(&why));

        worker.seen = waits;
        assert!(worker.judge_until(&bus, None).await);
        assert!(health(&worker).contains(&why));

        let builder = memory.connect("builder.build-a");
        let name = format!("doc.builder.build.{BUILD}");
        builder.doc_create(&name, record).await.unwrap();
        assert!(worker.judge_until(&bus, None).await);
        assert_eq!(worker.ended, [json!("ask-a")]);
        assert!(!health(&worker).contains(&why));
    }

    #[tokio::test(start_paused = true)]
    async fn a_binding_statement_can_span_beats_and_checks_ownership_before_publish() {
        let (bus, _, hub) = Bus::test_hub();
        let name = "worker.impl.demo.12";
        let key = seat::document(name);
        let host = bus.host().unwrap();
        let binding =
            json!({"number":1,"step":"bind-1","host":host,"account":"login","model":"model-a"});
        let value = json!({"seat":seat::parts(name).unwrap(),"repo":"demo","issue":12,"bindings":[binding]});
        let at = bus.hub.doc_create(&key, value.clone()).await.unwrap();
        let mut worker = Bound::open(&bus, name, value.clone(), at);
        let rules = json!({"accounts":{"login":{"host":host,"runtime":"codex"}},"models":{"model-a":{"family":"gpt"}}});
        let gate = hub.gate("publish:evt.bridge.seat");
        tokio::select! {
            ()=gate.reached()=>{},
            result=worker.statement(&bus,&binding,&rules)=>panic!("missed publish {result:?}"),
        }
        let repeated = hub.gate(&format!("get:{key}"));
        gate.open();
        tokio::select! {
            ()=repeated.reached()=>panic!("restarted a pending publication"),
            result=worker.statement(&bus,&binding,&rules)=>result.unwrap(),
        }
        repeated.open();
        let mut moved = value;
        moved["bindings"][0]["host"] = json!("elsewhere");
        bus.hub.doc_update(&key, moved, at).await.unwrap();
        let mut other = binding;
        other["number"] = json!(2);
        assert!(worker.statement(&bus, &other, &rules).await.is_err());
        assert_eq!(hub.stored().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_admission_settles_the_committed_note_without_readmission() {
        let bus = Bus::test_bus();
        let name = "worker.impl.demo.12";
        let seat = seat::parts(name).unwrap();
        let mut worker = Bound::open(&bus, name, json!({"seat":seat}), Revision(1));
        let turn = "20261218T000000Z-one-impl-demo-12-1";
        worker.pending.push_back(Delivery::detached(note("ran")));
        let end = json!({"seat":seat,"note":"ran","seq":3,
            "end":{"kind":"turn","turn":turn,"at":"20261218T000000Z"}});
        let gate = tokio::sync::Notify::new();
        {
            let begin = async {
                bus.hub.doc_create("doc.bridge.note.ran", end).await?;
                gate.notify_one();
                std::future::pending().await
            };
            tokio::select! {
                ()=gate.notified()=>{},
                _=admitting(&mut worker.pending,&mut worker.settling,0,begin)=>panic!("admission returned"),
            }
        }
        assert!(worker.pending.is_empty());
        worker.ack_settled(&bus).await.unwrap();
        assert_eq!(worker.settling[0].0, Some(json!(turn)));
        worker.seen["turns"] = json!([{"body":{"id":turn},"published":true}]);
        worker.ack_settled(&bus).await.unwrap();
        assert!(worker.settling.is_empty() && worker.pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_note_sweep_resumes_after_the_last_completed_read() {
        let (bus, _, hub) = Bus::test_hub();
        let mut worker = Bound::open(&bus, "worker.impl.demo.12", json!({}), Revision(1));
        for id in ["first", "second", "third"] {
            worker.pending.push_back(Delivery::detached(note(id)));
        }
        let gate = hub.gate(&format!("get:{}", dispatch::note_key("third")));
        tokio::select! {
            ()=gate.reached()=>{},
            result=worker.look_at_notes(&bus)=>panic!("missed third read {result:?}"),
        }
        gate.open();
        let repeated = hub.gate(&format!("get:{}", dispatch::note_key("first")));
        tokio::select! {
            ()=repeated.reached()=>panic!("restarted from the first note"),
            result=worker.look_at_notes(&bus)=>result.unwrap(),
        }
        assert_eq!(worker.pending.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn control_seats_repeat_after_seconds_and_workers_after_beats() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let clock = p.clock.clone();
        let hub = p.hub.clone();
        let bus = bus_of(p);
        let dir = tempfile::tempdir().unwrap();
        let opts: Options = serde_json::from_value(json!({
            "host":"one","roles":"roles","data_dir":dir.path()
        }))
        .unwrap();
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            binding: json!({"host":"one"}),
            text: String::new(),
        };
        let mut control = SeatRt::take_seat(&opts, &bus, cfg).await.unwrap().unwrap();

        let name = "worker.pin.demo.12";
        let value = json!({
            "seat":{"kind":"worker","role":"pin","repo":"demo","issue":12},
            "repo":"demo",
            "issue":12,
            "bindings":[{"number":1,"host":"one","proven":true,"step":"dec-pin"}]
        });
        let at = bus
            .hub
            .doc_create(&seat::document(name), value.clone())
            .await
            .unwrap();
        let mut worker = Bound::open(&bus, name, value, at);
        worker.inbox = Some(Box::pin(futures::stream::empty()));
        let mut state = RunState {
            invalid: true,
            tuning: Tuning {
                seat_alive_s: 64,
                state_beats: 2,
                ..Tuning::default()
            },
            ..RunState::default()
        };
        let statements = |kind: &str| {
            hub.stored()
                .iter()
                .filter_map(|stored| stored.decode().ok())
                .filter(|event| {
                    event.env.kind == "evt.bridge.seat" && event.body["seat"]["kind"] == kind
                })
                .map(|event| event.body["state"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };

        control.beat(&bus, &state).await.unwrap();
        worker.advertise(&bus, &state).await.unwrap();
        assert_eq!(statements("control"), ["held"]);
        assert_eq!(statements("worker"), ["held"]);
        for expected in [1, 2] {
            clock.advance(chrono::Duration::seconds(30));
            control.beat(&bus, &state).await.unwrap();
            worker.beat(&bus, &state.tuning).await.unwrap();
            worker.advertise(&bus, &state).await.unwrap();
            assert_eq!(statements("control"), ["held"]);
            assert_eq!(statements("worker").len(), expected);
        }
        clock.advance(chrono::Duration::seconds(3));
        control.beat(&bus, &state).await.unwrap();
        assert_eq!(statements("control"), ["held"]);
        clock.advance(chrono::Duration::seconds(1));
        control.beat(&bus, &state).await.unwrap();
        worker.advertise(&bus, &state).await.unwrap();
        assert_eq!(statements("control"), ["held", "held"]);
        assert_eq!(statements("worker"), ["held", "held"]);

        state.stopped = true;
        control.beat(&bus, &state).await.unwrap();
        assert_eq!(statements("control"), ["held", "held", "stopped"]);
    }

    #[tokio::test(start_paused = true)]
    async fn sweep_keeps_waiting_and_locked_readers_and_retires_moved_and_drained_workers() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let data = tempfile::tempdir().unwrap();
        let sender = p.connect("coordinator");
        let clock = p.clock.clone();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let host = bus.host().unwrap();
        let mut names = Vec::new();
        for (issue, assigned, over) in [
            (12, host, false),
            (13, "another-host", false),
            (14, host, true),
            (15, "another-host", false),
        ] {
            let name = format!("worker.impl.demo.{issue}");
            let seat = seat::parts(&name).unwrap();
            let mut record = json!({"seat":seat,"repo":"demo","issue":issue,
                "bindings":[{"number":1,"host":assigned,"account":"login","model":"model-a"}]});
            if over {
                record["cleared_by"] = json!({"revision":1,"drained":true});
            }
            bus.hub
                .doc_create(&seat::document(&name), record)
                .await
                .unwrap();
            drop(bus.hub.note_inbox(&durable(&name), &seat).await.unwrap());
            names.push(name);
        }
        drop(
            bus.hub
                .note_inbox("another-reader", &seat::parts(&names[1]).unwrap())
                .await
                .unwrap(),
        );
        drop(
            bus.hub
                .control_inbox("control-missing", "missing")
                .await
                .unwrap(),
        );
        sender
            .send_note(
                "missing",
                Draft::new("note.assign", json!({"text":"wait"})).id("control-wait"),
            )
            .await
            .unwrap();
        let seat = seat::parts(&names[0]).unwrap();
        sender
            .send_note_to(
                &seat,
                Draft::new("note.assign", json!({"text":"work"})).id("waiting"),
            )
            .await
            .unwrap();
        clock.advance(chrono::Duration::days(3));
        let lock_name = seat::lock(&seat::parts(&names[3]).unwrap()).unwrap();
        let sibling = lock::alone(data.path(), &lock_name).unwrap().unwrap();
        let (_stop, stopped) = tokio::sync::watch::channel(());
        sweep_batch(
            &bus,
            data.path(),
            bus.hub.note_readers().await.unwrap(),
            &stopped,
        )
        .await;
        clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
        let present = |readers: Vec<(String, Vec<String>)>| {
            readers
                .into_iter()
                .map(|(durable, _)| durable)
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            present(bus.hub.note_readers().await.unwrap()),
            [
                durable(&names[0]),
                durable(&names[3]),
                "another-reader".into(),
                "control-missing".into()
            ]
            .into_iter()
            .collect()
        );
        let resumed = &names[3];
        let resumed_seat = seat::parts(resumed).unwrap();
        let idle = Tuning::default().note_reader_idle();
        assert!(
            bus.hub
                .retire_note_reader(&durable(resumed), RETIRE_AFTER, true)
                .await
                .unwrap()
        );
        drop(
            bus.hub
                .expiring_note_inbox(&durable(resumed), &resumed_seat, idle)
                .await
                .unwrap(),
        );
        clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
        assert!(present(bus.hub.note_readers().await.unwrap()).contains(&durable(resumed)));
        drop(sibling);
        sweep_batch(
            &bus,
            data.path(),
            bus.hub.note_readers().await.unwrap(),
            &stopped,
        )
        .await;
        clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
        assert_eq!(
            present(bus.hub.note_readers().await.unwrap()),
            [
                durable(&names[0]),
                "another-reader".into(),
                "control-missing".into()
            ]
            .into_iter()
            .collect()
        );
        let mut inbox = bus
            .hub
            .note_inbox(&durable(&names[0]), &seat)
            .await
            .unwrap();
        let note = inbox.deliveries.next().await.unwrap().unwrap();
        assert_eq!(note.message.as_ref().unwrap().env.id, "waiting");
        let settled = json!({"note":"waiting","seat":seat,"seq":note.place().seq,
            "end":{"kind":"drop","request":"drop-waiting","at":"20261221T000000Z"}});
        bus.hub
            .doc_create(&dispatch::note_key("waiting"), settled)
            .await
            .unwrap();
        note.ack().await.unwrap();
        drop(inbox);

        let reader = durable(&names[0]);
        assert!(
            bus.hub
                .retire_note_reader(&reader, RETIRE_AFTER, true)
                .await
                .unwrap()
        );
        clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
        sender
            .send_note_to(
                &seat,
                Draft::new("note.assign", json!({"text":"work"})).id("new"),
            )
            .await
            .unwrap();
        let mut inbox = bus.hub.note_inbox(&reader, &seat).await.unwrap();
        let doc = bus
            .hub
            .doc_get(&seat::document(&names[0]))
            .await
            .unwrap()
            .unwrap();
        let mut worker = Bound::open(&bus, &names[0], doc.value, doc.revision);
        let replayed = inbox.deliveries.next().await.unwrap().unwrap();
        assert_eq!(replayed.message.as_ref().unwrap().env.id, "waiting");
        worker.on_delivery(&bus, replayed).await.unwrap();
        assert!(worker.pending.is_empty());
        let new = inbox.deliveries.next().await.unwrap().unwrap();
        worker.on_delivery(&bus, new).await.unwrap();
        assert_eq!(worker.pending.len(), 1);
        assert_eq!(worker.pending[0].message.as_ref().unwrap().env.id, "new");
    }

    #[tokio::test(start_paused = true)]
    async fn the_sweep_spreads_readers_across_minutes_and_reloads_the_limit() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let shown = tuning::Shown::default();
        shown.set_sweep_for_test(1);
        let clock = p.clock.clone();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        for issue in 1..=3 {
            let name = format!("worker.impl.demo.{issue}");
            let parts = seat::parts(&name).unwrap();
            drop(bus.hub.note_inbox(&durable(&name), &parts).await.unwrap());
        }
        let (_stop, stopped) = tokio::sync::watch::channel(());
        let sweep = sweep_readers(&bus, dir.path(), &shown, stopped);
        tokio::pin!(sweep);
        assert!(futures::poll!(&mut sweep).is_pending());
        clock.advance(chrono::Duration::seconds(59));
        assert!(futures::poll!(&mut sweep).is_pending());
        assert_eq!(bus.hub.note_readers().await.unwrap().len(), 2);
        shown.set_sweep_for_test(2);
        clock.advance(chrono::Duration::seconds(1));
        assert!(futures::poll!(&mut sweep).is_pending());
        clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
        assert!(bus.hub.note_readers().await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_retires_its_reader_when_it_drains_or_moves() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let clock = p.clock.clone();
        let sender = p.connect("coordinator");
        let bus = bus_of(p);
        let dir = tempfile::tempdir().unwrap();
        let opts: Options = serde_json::from_value(json!({
            "host":"one","roles":"roles","data_dir":dir.path()
        }))
        .unwrap();
        let rules = json!({"models":{"model-a":{"family":"gpt"}},
            "accounts":{"login":{"host":"one","runtime":"codex"}}});
        for (issue, clears, waiting) in [(12, true, false), (13, false, false), (14, false, true)] {
            let name = format!("worker.impl.demo.{issue}");
            let key = seat::document(&name);
            let parts = seat::parts(&name).unwrap();
            let mut record = json!({"seat":parts,"repo":"demo","issue":issue,
                "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
            let rev = bus.hub.doc_create(&key, record.clone()).await.unwrap();
            let mut worker = Bound::open(&bus, &name, record.clone(), rev);
            worker.take(&bus, &opts, &rules).await.unwrap();
            assert!(worker.serves("one"));
            if waiting {
                sender
                    .send_note_to(
                        &parts,
                        Draft::new("note.assign", json!({"text":"work"})).id("move-waiting"),
                    )
                    .await
                    .unwrap();
            }
            if clears {
                record["cleared_by"] = json!({"revision":rev.0});
                bus.hub.doc_update(&key, record, rev).await.unwrap();
                worker.look(&bus).await.unwrap();
                worker.close_drained(&bus, 1).await.unwrap();
                assert!(drained(
                    &bus.hub.doc_get(&key).await.unwrap().unwrap().value
                ));
            } else {
                record["bindings"].as_array_mut().unwrap().push(
                    json!({"number":2,"host":"another-host","account":"login","model":"model-a"}),
                );
                bus.hub.doc_update(&key, record, rev).await.unwrap();
                let changed = bus.hub.doc_get(&key).await.unwrap().unwrap();
                worker.changed(&bus, "one", changed).await.unwrap();
            }
            assert!(worker.inbox.is_none());
            clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
            let present = |readers: Vec<(String, Vec<String>)>| {
                readers.iter().any(|(reader, _)| *reader == durable(&name))
            };
            assert_eq!(present(bus.hub.note_readers().await.unwrap()), waiting);
            if waiting {
                let (_stop, stopped) = tokio::sync::watch::channel(());
                sweep_reader(&bus, dir.path(), &parts, &durable(&name), stopped)
                    .await
                    .unwrap();
                clock.advance(chrono::Duration::from_std(RETIRE_AFTER).unwrap());
                assert!(present(bus.hub.note_readers().await.unwrap()));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn worker_recovery_survives_the_note_read_crossing_a_beat() -> Result<()> {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir()?;
        bridge.opts.data_dir = dir.path().into();
        let bus = &bridge.bus;
        let name = "worker.impl.demo.12";
        let mut value: Value = serde_json::from_str(include_str!(
            "../../../contracts/bridge/doc.bridge.seat.v2.examples/ok/worker-running.json"
        ))?;
        value["bindings"][0]["host"] = json!(bridge.opts.host);
        value["asks"] = json!([]);
        value.as_object_mut().unwrap().remove("handoff");
        let key = seat::document(name);
        let at = bus.hub.doc_create(&key, value.clone()).await?;
        let turn = &value["turn"];
        let id = turn["notes"][0].as_str().unwrap();
        let note = dispatch::note_key(id);
        bus.hub
            .doc_create(
                &note,
                json!({"seat":value["seat"],"note":id,
            "end":{"kind":"turn","turn":turn["id"],"at":turn["started_at"]}}),
            )
            .await?;
        let mut worker = Bound::open(bus, name, value, at);
        assert!(worker.hold(bus, &bridge.opts)?);
        worker.maintenance = Maintenance::Recover;
        bridge.bound.insert(name.into(), worker);
        let read = p.hub.gate(&format!("get:{key}"));
        let admitted = p.hub.gate(&format!("get:{note}"));
        let until = p.clock.now() + tuning::beat();
        {
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            tokio::select! { ()=read.reached()=>{}, ()=&mut pass=>panic!("missing recovery read") }
            p.clock.advance(chrono::Duration::seconds(10));
            read.open();
            tokio::select! { ()=admitted.reached()=>{}, ()=&mut pass=>panic!("missing note check") }
            p.clock.set(until);
            pass.await;
        }
        assert!(!bridge.bound[name].recovery.is_empty());
        admitted.open();
        bridge.beat_bound(p.clock.now() + tuning::beat()).await;
        let worker = &bridge.bound[name];
        assert!(worker.serves(&bridge.opts.host), "{:?}", worker.wrong);
        assert!(!worker.verifying());
        assert!(worker.seen.get("turn").is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_inbox_open_resumes_after_rechecking_ownership() -> Result<()> {
        use kit::Clock;
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir()?;
        bridge.opts.data_dir = dir.path().into();
        let name = "worker.pin.demo.12";
        let seat = seat::parts(name)?;
        let key = seat::document(name);
        let value = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":bridge.opts.host,"proven":true,"step":"dec-pin"}]});
        let hub = bridge.bus.hub.clone();
        let at = hub.doc_create(&key, value.clone()).await?;
        let mut worker = Bound::open(&bridge.bus, name, value, at);
        assert!(worker.hold(&bridge.bus, &bridge.opts)?);
        worker.maintenance = Maintenance::Open;
        let idle = bridge.opts.tuning.note_reader_idle();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        worker.creating = Some(Box::pin(async move {
            started.send(()).unwrap();
            resume.await.unwrap();
            hub.expiring_note_inbox(&durable(name), &seat, idle).await
        }));
        bridge.bound.insert(name.into(), worker);
        let read = p.hub.gate(&format!("get:{key}"));
        let beat = p.clock.now() + tuning::beat();
        let until = bridge.worker_deadline(beat, Leases::cutoff(beat));
        {
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            tokio::select! { ()=read.reached()=>{}, ()=&mut pass=>panic!("missing ownership read") }
            p.clock.advance(chrono::Duration::seconds(15));
            read.open();
            tokio::select! { result=waiting=>result?, ()=&mut pass=>panic!("missing inbox open") }
            p.clock.set(until);
            pass.await;
        }
        p.clock.set(beat);
        release.send(()).unwrap();
        bridge.beat_bound(beat + tuning::beat()).await;
        assert!(bridge.bound[name].serves(&bridge.opts.host));
        Ok(())
    }

    /// A reader that was open before the live limit came keeps the one that it has.
    #[tokio::test(start_paused = true)]
    async fn a_reader_has_the_live_limit_of_when_it_was_opened() -> Result<()> {
        let (mut bridge, p) = service::tests::maintenance().await;
        let dir = tempfile::tempdir()?;
        bridge.opts.data_dir = dir.path().into();
        let host = bridge.opts.host.clone();
        let hub = bridge.bus.hub.clone();
        let (old, new) = ("worker.pin.demo.12", "worker.pin.demo.13");
        for (name, issue) in [(old, 12), (new, 13)] {
            let doc = json!({"seat":seat::parts(name)?,"repo":"demo","issue":issue,
                "bindings":[{"number":1,"host":host,"proven":true,"step":"dec-pin"}]});
            hub.doc_create(&seat::document(name), doc).await?;
            bridge.beat_bound(hub.clock().now() + tuning::beat()).await;
            assert!(bridge.bound[name].inbox.is_some(), "{name}");
            let value = json!({"bridge":{"note_reader_idle_s":{&host:28 * 86_400}}});
            let (name, revision, created) = (RULES.into(), Revision(issue), hub.clock().now());
            let rules = Doc {
                name,
                value,
                revision,
                created,
            };
            bridge.reload(rules).await?;
        }
        // Nothing pulls from either any more.
        bridge.bound.clear();
        for (days, left) in [(13, vec![old, new]), (2, vec![new]), (14, vec![])] {
            p.clock.advance(chrono::Duration::days(days));
            let readers = hub.note_readers().await?;
            let readers: std::collections::BTreeSet<_> =
                readers.into_iter().map(|(name, _)| name).collect();
            assert_eq!(readers, left.into_iter().map(durable).collect());
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn reopening_keeps_the_same_debt_and_the_partial_read_across_beats() {
        use futures::FutureExt;
        use kit::Clock;
        let (bridge, p) = service::tests::maintenance().await;
        let mut worker = Bound::open(&bridge.bus, "worker.impl.demo.12", json!({}), Revision(1));
        let inbox = kit::hub::NoteInbox {
            opened_pending: 3,
            opened_through: 3,
            deliveries: futures::stream::pending().boxed(),
        };
        let owed = held::Owed::open(&inbox, p.clock.now());
        let mut checks = VecDeque::new();
        for seq in 1..=3 {
            let mut message = note(&format!("held-{seq}"));
            message.place = kit::Place::new("notes", seq);
            worker.pending.push_back(Delivery::detached(message));
            let clock = p.clock.clone();
            checks.push_back(
                async move {
                    clock
                        .until(clock.now() + chrono::Duration::seconds(10))
                        .await;
                    Ok(Some(seq))
                }
                .boxed(),
            );
        }
        worker.opening = Some(Opening {
            inbox: inbox.deliveries,
            owed,
            checks,
        });
        let idle = bridge.opts.tuning.note_reader_idle();
        {
            let open = worker.open_inbox(&bridge.bus, idle);
            tokio::pin!(open);
            for seconds in [10, 10, 8] {
                assert!(futures::poll!(&mut open).is_pending());
                p.clock.advance(chrono::Duration::seconds(seconds));
            }
            assert!(futures::poll!(&mut open).is_pending());
        }
        assert!(worker.inbox.is_none());
        assert_eq!(worker.opening.as_ref().unwrap().checks.len(), 1);
        p.clock.advance(chrono::Duration::seconds(2));
        {
            let open = worker.open_inbox(&bridge.bus, idle);
            tokio::pin!(open);
            assert!(matches!(
                futures::poll!(&mut open),
                std::task::Poll::Ready(Ok(()))
            ));
        }
        assert!(worker.inbox.is_some());
        assert!(worker.owed.current(p.clock.now()));
    }

    fn note(id: &str) -> Message {
        let (env, body) = Draft::new("note.assign", json!({"text":"work"}))
            .id(id)
            .stamp("coordinator", &kit::ScriptedClock::at_epoch());
        Message {
            env,
            body,
            place: kit::Place::new("notes", 3),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_drop_is_stated_only_for_a_note_that_a_drop_ended() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let name = "worker.impl.demo.12";
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let ran = json!({"seat":seat,"note":"ran","seq":2,
            "end":{"kind":"turn","turn":"20261218T000000Z-one-impl-demo-12-1","at":"20261218T000000Z"}});
        bus.hub
            .doc_create("doc.bridge.note.ran", ran)
            .await
            .unwrap();
        drop_note(&bus, name, 7, &note("ran")).await.unwrap();
        assert!(p.hub.stored().is_empty());
        let end = &bus
            .hub
            .doc_get("doc.bridge.note.ran")
            .await
            .unwrap()
            .unwrap()
            .value["end"];
        assert_eq!(end["kind"], "turn");
        // A note with no end gets the drop, stated once however often.
        for _ in 0..2 {
            drop_note(&bus, name, 7, &note("late")).await.unwrap();
        }
        let doc = bus
            .hub
            .doc_get("doc.bridge.note.late")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(doc.value["end"]["cleared"]["revision"], 7);
        let stated = p.hub.stored();
        assert_eq!(stated.len(), 1);
        assert_eq!(stated[0].decode().unwrap().body["note"], "late");
    }

    #[tokio::test(start_paused = true)]
    async fn a_topics_wait_is_read_from_its_record_before_the_watch_has_it() {
        let seen = json!({"seat":{"kind":"topic","name":"desk","repo":"demo","issue":12}});
        let record = Documents::default().open("topic.desk.demo.12");
        assert!(!topic_waits(&record, Some(&seen)));
        // Admission wrote the build's ask here; the watch has not seen it, or
        // the topic's first read failed and there is no watch.
        let wait = json!([{"id":"req-0104-7c1e","kind":"build","task":{"repo":"demo","issue":12}}]);
        record.lock().await.value = json!({"asks":wait});
        assert!(topic_waits(&record, Some(&seen)));
        assert!(topic_waits(&record, None));
        // Being written now, it holds the tree too.
        let mut doc = record.lock().await;
        doc.value = seen.clone();
        assert!(topic_waits(&record, Some(&seen)));
        drop(doc);
        assert!(!topic_waits(&record, Some(&seen)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sign_off_is_kept_from_the_tree_by_every_wait_but_its_own() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let task = json!({"repo":"demo","issue":12});
        let tree = seat::task_tree(&task, "one").unwrap();
        let name = "topic.desk.demo.12";
        // Written after the look at the trees, which are free.
        let trees = Trees {
            host: "one".into(),
            topics: vec![(name.into(), task.clone(), bus.bound.open(name))],
            ..Default::default()
        };
        let wait = json!([{"id":"req-0104-7c1e","kind":"build","task":task}]);
        bus.hub
            .doc_create(&seat::document(name), json!({"asks":wait}))
            .await
            .unwrap();
        assert!(trees.others(&tree, &[]) == Tree::Free);
        assert!(
            trees
                .admission(&seat::author(&task), &[])
                .hold(&bus)
                .await
                .is_none()
        );
        assert!(
            trees
                .admission(&seat::author(&task), &[name])
                .hold(&bus)
                .await
                .is_some()
        );
        // Seen by the look, a use of the tree or of every tree.
        for used in [tree.clone(), format!("one={ANY_TREE}=0")] {
            let mut trees = Trees {
                host: "one".into(),
                ..Default::default()
            };
            trees.add(used, name, Tree::Busy);
            assert!(trees.others(&tree, &[]) == Tree::Busy);
            assert!(trees.others(&tree, &[name]) == Tree::Free);
        }
    }

    fn bus_of(p: kit::testing::player::Player) -> Bus {
        Bus {
            hub: p.connect("bridge.one"),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_legacy_wait_reserves_only_the_proven_tree_on_either_bridge() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let build: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.build.v2.examples/ok/v2-protocol-summary.json"
        ))
        .unwrap();
        let request = &build["asked"]["request"]["env"];
        let wait = json!({"kind":"build","id":request["id"],"ref":build["id"]});
        let task = request["about"].clone();
        let name = "seat-a";
        let value = json!({"seat":{"kind":"control","name":name},"serving":"one","asks":[wait]});
        let key = format!("doc.builder.build.{}", build["id"].as_str().unwrap());
        p.hub
            .connect("builder.lab1")
            .doc_create(&key, build)
            .await
            .unwrap();
        let bus = bus_of(p);
        let doc = bus.bound.open(name);
        bus.hub
            .doc_create(&seat::document(name), value.clone())
            .await
            .unwrap();
        seat::read(&bus, &mut *doc.lock().await).await.unwrap();
        for local in [true, false] {
            let mut trees = Trees {
                host: "one".into(),
                ..Default::default()
            };
            if local {
                trees.seats.push((name.into(), doc.clone()));
            } else {
                trees.elsewhere.push(name.into());
            }
            assert!(
                trees
                    .admission(&seat::author(&task), &[])
                    .hold(&bus)
                    .await
                    .is_none()
            );
            let other = json!({"repo":task["repo"],"issue":13});
            assert!(
                trees
                    .admission(&seat::author(&other), &[])
                    .hold(&bus)
                    .await
                    .is_some()
            );
            assert_eq!(doc.lock().await.value, value);
        }
    }

    /// The other bridge of this host serves the desk: its waits are in its documents alone.
    #[tokio::test(start_paused = true)]
    async fn a_desk_at_the_other_bridge_keeps_the_tree_that_it_or_its_topic_waits_on() {
        let task = json!({"repo":"demo","issue":12});
        let wait = json!([{"id":"req-0104-7c1e","kind":"build","task":task}]);
        let other = json!([{"id":"req-0104-7c1e","kind":"build",
            "task":{"repo":"demo","issue":13}}]);
        let topic = json!([{"kind":"topic","name":"desk","repo":"demo","issue":12}]);
        for (desk, asks, free) in [
            (json!({"serving":"one","asks":wait}), json!([]), false),
            (json!({"serving":"one","topics":topic}), wait.clone(), false),
            (json!({"serving":"one","topics":topic}), json!([]), true),
            (json!({"serving":"one","asks":other}), wait.clone(), true),
            (json!({"serving":"two","asks":wait}), wait.clone(), true),
            // An entry that cannot be read hides neither the others nor any other task.
            (
                json!({"serving":"one","topics":[{"kind":"none"}]}),
                wait.clone(),
                true,
            ),
            (
                json!({"serving":"one","topics":[{"kind":"none"},topic[0]]}),
                wait.clone(),
                false,
            ),
        ] {
            let contracts = std::path::PathBuf::from("../../contracts");
            let p = kit::testing::player::Player::new(&[contracts]).unwrap();
            let bus = bus_of(p);
            for (name, value) in [("desk", desk), ("topic.desk.demo.12", json!({"asks":asks}))] {
                let key = seat::document(name);
                bus.hub.doc_create(&key, value).await.unwrap();
            }
            let trees = Trees {
                host: "one".into(),
                elsewhere: vec!["desk".into()],
                ..Default::default()
            };
            let held = trees.admission(&seat::author(&task), &[]).hold(&bus).await;
            assert_eq!(held.is_some(), free);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_admission_keeps_out_what_frees_a_claim_of_its_own_user() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let bus = bus_of(kit::testing::player::Player::new(&[contracts]).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let trees = Trees {
            host: "one".into(),
            data: Some(dir.path().into()),
            ..Default::default()
        };
        let tree = "one=demo=12";
        let worker = |role: &str| json!({"kind":"worker","role":role,"repo":"demo","issue":12});
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        let seats = [
            worker("impl"),
            worker("review"),
            worker("review-final"),
            topic,
        ];
        for seat in &seats {
            let of: Seat = serde_json::from_value(seat.clone()).unwrap();
            let held = trees.admission(&of, &[]).hold(&bus).await.unwrap();
            for other in &seats {
                let free = lock::free(dir.path(), tree, &claims::of(tree, other));
                assert_eq!(free.unwrap().is_some(), other != seat, "{seat} {other}");
            }
            drop(held);
            assert!(lock::alone(dir.path(), tree).unwrap().is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_may_still_land_is_settled_under_the_lock_alone() {
        let contracts = std::path::PathBuf::from("../../contracts");
        let bus = bus_of(kit::testing::player::Player::new(&[contracts]).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let name = "worker.impl.demo.12";
        let value = json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
            "repo":"demo","issue":12,
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
        let key = seat::document(name);
        let at = bus.hub.doc_create(&key, value.clone()).await.unwrap();
        let mut bound = Bound::open(&bus, name, Value::Null, Revision(0));
        bound.observe(&bus).await.unwrap();
        assert_eq!(bound.seen, value);
        bound.lock = bus.bound.locks.share(dir.path(), name).unwrap();
        bound.doc.lock().await.writing = Some(PendingWrite {
            value,
            fence_pending: false,
        });
        // The seat's lock stays for it, and what only reads leaves it.
        bound.loosen();
        assert!(bound.lock.is_some());
        bound.observe(&bus).await.unwrap();
        assert!(bound.doc.lock().await.writing.is_some());
        let live = bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(live.revision, at);
        bound.look(&bus).await.unwrap();
        let live = bus.hub.doc_get(&key).await.unwrap().unwrap();
        assert!(live.revision > at);
        bound.loosen();
        assert!(bound.lock.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_note_waits_through_a_clearing_not_yet_marked() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let coordinator = p.connect("coordinator");
        let builder = p.connect(&p.identity("builder"));
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let host = bus.host().unwrap().to_owned();
        let seat = Seat::Worker {
            role: "impl".into(),
            repo: "demo".into(),
            issue: 12,
        };
        let name = seat::key(&seat).unwrap();
        // Cleared, and stopped before it marked the clearing.
        let value = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":host}],"cleared":true});
        let at = bus
            .hub
            .doc_create(&seat::document(&name), value.clone())
            .await
            .unwrap();
        let note = Draft::new("note.assign", json!({"text":"work"}))
            .id("late")
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                ..Default::default()
            });
        let place = coordinator.send_note_to(&seat, note).await.unwrap().place;
        let filters = kit::hub::SeatKind::Worker.note_filters();
        let mut late_inbox = bus.hub.consume("late-notes", &filters).await.unwrap();
        let again = Tuning::default().late_note();
        let d = late_inbox.next().await.unwrap().unwrap();
        late(&bus, dir.path(), d, again).await.unwrap();
        let events = p.hub.events(&place);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, kit::hub::memory::Ev::Nak(_))),
            "{events:?}"
        );
        assert!(!events.contains(&kit::hub::memory::Ev::Term));
        // Marked and drained, it is dropped.
        let mut marked = value;
        marked["cleared_by"] = json!({"revision":at.0,"drained":true});
        bus.hub
            .doc_update(&seat::document(&name), marked, at)
            .await
            .unwrap();
        p.clock.advance(chrono::Duration::seconds(31));
        let d = late_inbox.next().await.unwrap().unwrap();
        late(&bus, dir.path(), d, again).await.unwrap();
        assert!(p.hub.events(&place).contains(&kit::hub::memory::Ev::Ack));
        let end = &bus
            .hub
            .doc_get("doc.bridge.note.late")
            .await
            .unwrap()
            .unwrap()
            .value["end"];
        assert_eq!(end["kind"], "drop");
        // A note that was moved here ends itself, and not the word of its move.
        let first = Draft::new("note.assign", json!({"text":"work"})).id("first");
        let first = builder.send_note("desk", first).await.unwrap();
        let moved = json!({"note":"first","seat":seat,"seq":first.place.seq});
        let key = "doc.bridge.note.first";
        bus.hub.doc_create(key, moved).await.unwrap();
        let word = Draft::new(ways::MOVED, Value::Null)
            .id("word")
            .about(kit::About {
                note: Some("first".into()),
                ..Default::default()
            });
        let place = bus.hub.send_note_to(&seat, word).await.unwrap().place;
        let d = late_inbox.next().await.unwrap().unwrap();
        late(&bus, dir.path(), d, again).await.unwrap();
        assert!(p.hub.events(&place).contains(&kit::hub::memory::Ev::Ack));
        let end = &bus.hub.doc_get(key).await.unwrap().unwrap().value["end"];
        assert_eq!(end["cleared"]["revision"], at.0);
        let word = bus.hub.doc_get("doc.bridge.note.word").await.unwrap();
        assert!(word.is_none());
    }

    /// A bridge wrote the drop of a moved note and stopped before it stated it. The
    /// `moved` note comes again, to a drained worker or to a control seat.
    #[tokio::test(start_paused = true)]
    async fn a_moved_notes_drop_is_stated_when_its_word_comes_again() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let contracts = std::path::PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let builder = p.connect(&p.identity("builder"));
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let worker = Seat::Worker {
            role: "impl".into(),
            repo: "demo".into(),
            issue: 12,
        };
        let desk = Seat::Control {
            name: "desk".into(),
        };
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        let cleared = json!({"seat":worker,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":bus.host().unwrap()}],"cleared":true,
            "cleared_by":{"revision":7,"drained":true}});
        let key = seat::document(&seat::key(&worker).unwrap());
        bus.hub.doc_create(&key, cleared).await.unwrap();
        let about = |note: Option<&str>| kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            note: note.map(str::to_owned),
            ..Default::default()
        };
        use kit::hub::SeatKind::{Control, Worker};
        // `gone`: the hub holds the first note no longer as its word comes.
        for (to, kind, first, stated, gone) in [
            (&worker, Worker, "one", json!(worker), false),
            (&desk, Control, "two", topic.clone(), false),
            (&worker, Worker, "three", json!(worker), true),
            (&desk, Control, "four", topic, true),
        ] {
            let note = Draft::new("note.assign", json!({"text":"work"}))
                .id(first)
                .about(about(None));
            let sent = builder.send_note("elsewhere", note).await.unwrap();
            let ended = json!({"note":first,"seat":to,"seq":sent.place.seq,
                "end":{"kind":"drop","cleared":{"revision":7},"at":"20261218T000000Z"}});
            let key = dispatch::note_key(first);
            bus.hub.doc_create(&key, ended).await.unwrap();
            let mut inbox = bus
                .hub
                .consume(&format!("again-{first}"), &kind.note_filters())
                .await
                .unwrap();
            // However often it comes, the drop is stated once.
            for time in ["a", "b"] {
                // The second time it is gone in each case: what was stated stands.
                if gone || time == "b" {
                    p.hub.remove(&sent.place);
                }
                let word = Draft::new(ways::MOVED, Value::Null)
                    .id(format!("word-{first}-{time}"))
                    .about(about(Some(first)));
                let place = bus.hub.send_note_to(to, word).await.unwrap().place;
                let d = loop {
                    let d = inbox.next().await.unwrap().unwrap();
                    if *d.place() == place {
                        break d;
                    }
                    d.ack().await.unwrap();
                };
                if *to == worker {
                    let again = Tuning::default().late_note();
                    late(&bus, dir.path(), d, again).await.unwrap();
                } else {
                    let came = passed::arrived(&bus, "desk", &Default::default(), d).await;
                    assert!(came.unwrap().is_none());
                }
                if !gone && time == "a" {
                    let original = bus.hub.fetch(first).await.unwrap().unwrap();
                    let source = "worker.review.demo.12";
                    assert!(drop_note(&bus, source, 99, &original).await.unwrap());
                    let doc = bus.hub.doc_get(&key).await.unwrap().unwrap();
                    assert_eq!(doc.value["end"]["cleared"]["revision"], 7);
                }
                let acked = p.hub.events(&place).contains(&kit::hub::memory::Ev::Ack);
                assert!(acked, "{first}");
                let stored = p.hub.stored().into_iter();
                let drops: Vec<_> = stored
                    .filter(|s| s.subject == "evt.bridge.note")
                    .map(|s| s.decode().unwrap().body)
                    .filter(|b| b["note"] == first)
                    .collect();
                assert_eq!(drops.len(), 1, "{first}");
                assert_eq!(drops[0]["end"], "drop");
                assert_eq!(drops[0]["reason"], "cleared");
                assert_eq!(drops[0]["seat"], stated);
                assert_eq!(drops[0]["task"], json!({"repo":"demo","issue":12}));
                assert_eq!(drops[0].get("kind").is_none(), gone, "{first}");
                assert_eq!(drops[0].get("sender").is_none(), gone, "{first}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mend_deliveries_keep_lock_extend_progress_and_supersede_redeliveries() {
        use futures::StreamExt;
        use kit::hub::memory::Ev;
        let dir = tempfile::tempdir().unwrap();
        let (bus, _, hub) = Bus::test_hub();
        let host = bus.host().unwrap().to_owned();
        let name = "worker.impl.demo.12";
        let key = seat::document(name);
        let seat_doc = json!({
            "seat": seat::parts(name).unwrap(),
            "repo": "demo",
            "issue": 12,
            "bindings": [{"number": 1, "host": host, "account": "login", "model": "model-a"}],
            "turns": []
        });
        let rev = bus.hub.doc_create(&key, seat_doc.clone()).await.unwrap();
        let forge = hub.connect("forge");
        let refusal_draft = |id: &str| {
            Draft::new(
                "evt.forge.refused",
                json!({
                    "ready": "ready-1",
                    "cause": "branch",
                    "expected_branch": "v3/q12-task",
                    "to": "worker",
                    "line": "wrong branch"
                }),
            )
            .id(id)
            .about(kit::About {
                repo: Some("demo".into()),
                issue: Some(12),
                head: Some("7d1f3b5a9c2e4f60718293a4b5c6d7e8f9012a3b".into()),
                ..Default::default()
            })
        };
        let mut inbox = bus
            .hub
            .consume("refused-ready", &[mend::REFUSED.to_owned()])
            .await
            .unwrap();
        let place = forge
            .publish(refusal_draft("ref-hb-1"))
            .await
            .unwrap()
            .place;
        let d1 = inbox.next().await.unwrap().unwrap();
        assert_eq!(d1.place(), &place);

        // Finding 3: held mend keeps the seat in `kept()` and holds the seat lock across `loosen()`.
        let opts: Options = serde_json::from_value(json!({
            "host": host,
            "roles": "roles",
            "data_dir": dir.path()
        }))
        .unwrap();
        let mut worker = Bound::open(&bus, name, seat_doc.clone(), rev);
        assert!(worker.hold(&bus, &opts).unwrap());
        assert!(worker.lock.is_some());
        worker.mends.push_back(d1);
        assert!(worker.kept(&host));
        worker.loosen();
        assert!(worker.lock.is_some());

        // Finding 2: `Bound::beat` extends `in_progress()` for `mends`.
        let before = hub.progress_count(&place);
        worker.beat(&bus, &Tuning::default()).await.unwrap();
        assert_eq!(hub.progress_count(&place), before + 1);

        // Finding 2: `Bridge::on_refused` supersedes redeliveries in `mends` without ack/nak.
        let boot = service::Boot::new(bus.hub.clock().now(), None);
        let mut bridge = service::tests::empty_bridge(bus.clone(), opts, boot).await;
        bridge.bound.insert(name.into(), worker);
        hub.redeliver(&place);
        let d2 = inbox.next().await.unwrap().unwrap();
        assert_eq!(d2.place(), &place);
        bridge.on_refused(d2).await;
        assert!(hub.events(&place).is_empty(), "{:?}", hub.events(&place));

        // Finding 2: `Bound::beat` extends `in_progress()` for `running.mend`, and redelivery
        // while in `running.mend` supersedes without ack/nak.
        let (tx, _rx) = mpsc::channel(1);
        let w = bridge.bound.get_mut(name).unwrap();
        let held = w.mends.pop_front().unwrap();
        let mut run = RunningTurn::played("turn-mend-1", tx);
        run.mend = Some(held);
        w.running = Some(run);
        let run_before = hub.progress_count(&place);
        w.beat(&bus, &Tuning::default()).await.unwrap();
        assert_eq!(hub.progress_count(&place), run_before + 1);
        hub.redeliver(&place);
        let d_run = inbox.next().await.unwrap().unwrap();
        bridge.on_refused(d_run).await;
        assert!(hub.events(&place).is_empty(), "{:?}", hub.events(&place));

        // Redelivery while unpublished end exists in `turns` moves into `settling` without acking,
        // and only acks once `published == true`.
        let w = bridge.bound.get_mut(name).unwrap();
        let running = w.running.take().unwrap();
        running.mend.unwrap().into_acker().superseded();
        w.maintenance = Maintenance::Beat;
        w.loosen();
        assert!(w.lock.is_none());
        w.seen["turns"] = json!([{
            "id": "end-1",
            "body": {"id": "turn-mend-1", "mend": "ref-hb-1"},
            "published": false
        }]);
        hub.redeliver(&place);
        let d3 = inbox.next().await.unwrap().unwrap();
        bridge.on_refused(d3).await;
        assert!(hub.events(&place).is_empty(), "{:?}", hub.events(&place));
        assert_eq!(bridge.bound[name].settling.len(), 1);
        assert_eq!(bridge.bound[name].settling[0].0, Some(json!("turn-mend-1")));

        // Redelivery while already in `settling` replaces handle via superseded(), still no ack.
        hub.redeliver(&place);
        let d4 = inbox.next().await.unwrap().unwrap();
        bridge.on_refused(d4).await;
        assert!(hub.events(&place).is_empty(), "{:?}", hub.events(&place));

        // Once `published == true`, `ack_settled` acks it.
        let w = bridge.bound.get_mut(name).unwrap();
        w.seen["turns"][0]["published"] = json!(true);
        w.ack_settled(&bus).await.unwrap();
        assert!(w.settling.is_empty());
        assert_eq!(hub.events(&place), vec![Ev::Ack]);

        // Finding 2: `route_mends` extends `in_progress()` on `unrouted_mends`, and redelivery
        // while in `unrouted_mends` supersedes cleanly without ack/nak.
        let place_u = forge
            .publish(refusal_draft("ref-unrouted-1"))
            .await
            .unwrap()
            .place;
        let u1 = inbox.next().await.unwrap().unwrap();
        bridge.bound.clear();
        bridge.unrouted_mends.push_back(u1);
        hub.redeliver(&place_u);
        let u2 = inbox.next().await.unwrap().unwrap();
        bridge.on_refused(u2).await;
        assert!(
            hub.events(&place_u).is_empty(),
            "{:?}",
            hub.events(&place_u)
        );
        // Make `track()` refuse the seat doc (invalid contract) so `route_mends` keeps it
        // in `unrouted_mends` and extends its `in_progress()` heartbeat.
        let bad_rev = bus.hub.doc_get(&key).await.unwrap().unwrap().revision;
        let mut bad_doc = seat_doc.clone();
        bad_doc["repo"] = json!(123);
        bus.hub.doc_update(&key, bad_doc, bad_rev).await.unwrap();
        let u_before = hub.progress_count(&place_u);
        bridge.route_mends().await;
        assert_eq!(bridge.unrouted_mends.len(), 1);
        assert_eq!(hub.progress_count(&place_u), u_before + 1);
        assert!(
            hub.events(&place_u).is_empty(),
            "{:?}",
            hub.events(&place_u)
        );
        bridge
            .unrouted_mends
            .pop_front()
            .unwrap()
            .ack()
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_mend_does_not_starve_pending_notes_on_ask_debt_closing_or_follow() {
        let dir = tempfile::tempdir().unwrap();
        let (bus, state_hub, hub) = Bus::test_hub();
        let host = bus.host().unwrap().to_owned();
        let name = "worker.impl.demo.12";
        let seat = seat::parts(name).unwrap();
        let key = seat::document(name);
        let head = "7d1f3b5a9c2e4f60718293a4b5c6d7e8f9012a3b";
        state_hub
            .doc_create(
                "doc.state.thread.demo.12",
                json!({
                    "repo": "demo",
                    "issue": 12,
                    "folded": {"id": "fold-1", "place": 1},
                    "issue_text": {
                        "title": "Fix branch mend",
                        "body": "Body",
                        "author": "user",
                        "at": "2027-01-02T09:00:00Z"
                    },
                    "comments": []
                }),
            )
            .await
            .unwrap();
        let base_doc = json!({
            "seat": seat,
            "repo": "demo",
            "issue": 12,
            "bindings": [{"number": 1, "host": host, "account": "login", "model": "model-a"}],
            "turns": []
        });
        let rules = json!({
            "accounts": {"login": {"host": host, "runtime": "codex", "user": "worker"}},
            "models": {"model-a": {"family": "gpt"}},
            "mix": [{"role": "impl", "class": "standard", "models": [{"model": "model-a", "accounts": ["login"]}]}]
        });
        let rules_rev = hub
            .connect("rules")
            .doc_create(RULES, rules.clone())
            .await
            .unwrap();
        let state = RunState {
            rules,
            revision: rules_rev.0,
            ..Default::default()
        };
        state
            .logins
            .allow_for_test("login", "codex", "worker", bus.hub.clock().now());
        let mut opts: Options = serde_json::from_value(json!({
            "host": host,
            "roles": "roles",
            "data_dir": dir.path()
        }))
        .unwrap();
        opts.played_command = Some(Arc::new(|_, _| Err(std::io::ErrorKind::NotFound.into())));
        let refusal_msg = || {
            let env = json!({
                "id": "ref-starve-1",
                "kind": "evt.forge.refused",
                "v": 1,
                "time": "20270102T100000Z",
                "sender": "forge",
                "about": {"repo": "demo", "issue": 12, "head": head}
            });
            let body = json!({
                "ready": "ready-1",
                "cause": "branch",
                "expected_branch": "v3/q12-task",
                "to": "worker",
                "line": "wrong branch"
            });
            let bytes = serde_json::to_vec(&json!({"env": env, "body": body})).unwrap();
            Message::decode(&bytes, kit::Place::new("events", 1)).unwrap()
        };
        let mut rev = bus.hub.doc_create(&key, base_doc.clone()).await.unwrap();

        let run_case =
            |label: &'static str, doc: Value, rev: Revision, msg: Message, judge: bool| {
                let bus = bus.clone();
                let key = key.clone();
                let state = &state;
                let opts = &opts;
                let refusal = refusal_msg();
                async move {
                    let mut worker = Bound::open(&bus, name, doc, rev);
                    worker.inbox = Some(
                        bus.hub
                            .consume(&format!("test-{label}"), &["note.none".to_owned()])
                            .await
                            .unwrap(),
                    );
                    worker.pending.push_back(Delivery::detached(msg));
                    worker.mends.push_back(Delivery::detached(refusal));
                    if judge {
                        assert!(worker.judge_until(&bus, None).await, "{label}");
                        assert!(!worker.awaits(), "{label}");
                    }
                    let mut turns = Turns::new();
                    let admission = Admission::default();
                    worker
                        .start_next(&bus, state, opts, &mut turns, Tree::Free, &admission)
                        .await
                        .unwrap();
                    let run = worker
                        .running
                        .as_ref()
                        .unwrap_or_else(|| panic!("{label}: pending note should start"));
                    assert!(run.delivery.is_some(), "{label}");
                    assert!(run.mend.is_none(), "{label}");
                    assert_eq!(worker.mends.len(), 1, "{label}");
                    bus.hub.doc_get(&key).await.unwrap().unwrap().revision
                }
            };

        // Case 1: waiting ask judged in `ended` + reply note in `pending` + queued mend.
        const BUILD: &str = "20270102-000000-aaaaaa";
        let (ask_row, summary, record) = scripted::build(&json!(seat), "ask-1", BUILD);
        hub.connect("builder.build-a")
            .doc_create(&format!("doc.builder.build.{BUILD}"), record)
            .await
            .unwrap();
        let mut ask_doc = base_doc.clone();
        ask_doc["asks"] = json!([ask_row]);
        rev = bus
            .hub
            .doc_update(&key, ask_doc.clone(), rev)
            .await
            .unwrap();
        let reply = Message::decode(
            &serde_json::to_vec(&json!({
                "env": {
                    "id": "reply-ask-1",
                    "kind": "note.build",
                    "v": 1,
                    "time": "20270102T100000Z",
                    "sender": "builder",
                    "to_parts": seat,
                    "about": {"repo": "demo", "issue": 12, "ask": "ask-1"}
                },
                "body": summary
            }))
            .unwrap(),
            kit::Place::new("notes", 1),
        )
        .unwrap();
        rev = run_case("ask", ask_doc, rev, reply, true).await;

        // Case 2: already-attempted unpaid debt (`owes && debt.is_none()`) + pending note + queued mend.
        let now_str = utc_stamp(bus.hub.clock().now());
        let mut owed_doc = base_doc.clone();
        let mut owed_body = json!({
            "id": format!("{now_str}-owed"),
            "phase": "ended",
            "started_at": now_str,
            "ended_at": now_str,
            "duration_ms": 0,
            "notes": [],
            "seat": seat,
            "role": "implementor",
            "task": {"repo": "demo", "issue": 12},
            "binding": 1,
            "host": host,
            "family": "gpt",
            "can_write": true,
            "outcome": "clean",
            "end_head": head,
            "forge_has": false,
            "owed_host": host
        });
        let mut try_body = owed_body.clone();
        try_body["id"] = json!(format!("{now_str}-try"));
        try_body["phase"] = json!("failed");
        try_body["family"] = Value::Null;
        try_body["can_write"] = json!(false);
        try_body["outcome"] = json!("failed");
        try_body["from_turn"] = json!("end-owed");
        try_body["ending"] = json!({"kind": "crashed", "why": "origin down"});
        for k in ["duration_ms", "end_head", "forge_has", "owed_host"] {
            try_body.as_object_mut().unwrap().remove(k);
        }
        owed_body["runtime"] = json!("codex");
        owed_doc["turns"] = json!([
            {
                "id": "end-owed",
                "model_ran": true,
                "published": true,
                "body": owed_body,
                "owed": {"host": host, "committed": head}
            },
            {
                "id": "end-try",
                "model_ran": false,
                "published": true,
                "body": try_body
            }
        ]);
        rev = bus
            .hub
            .doc_update(&key, owed_doc.clone(), rev)
            .await
            .unwrap();
        rev = run_case("owed", owed_doc, rev, note("work-owed"), false).await;

        // Case 3: `follow::blocked` + pending conflict note + queued mend -> falls through to pending note.
        rev = bus
            .hub
            .doc_update(&key, base_doc.clone(), rev)
            .await
            .unwrap();
        hub.connect("coordinator")
            .send_note_to(
                &seat,
                Draft::new("note.assign", json!({"text": "resolve conflict"}))
                    .id("follow-conflict-1"),
            )
            .await
            .unwrap();
        let follow_key = "doc.bridge.follow.demo.40";
        let f_rev = bus
            .hub
            .doc_create(
                follow_key,
                json!({
                    "issue": 12,
                    "head": head,
                    "main": head,
                    "priority": ["follow-conflict-1"]
                }),
            )
            .await
            .unwrap();
        let follow_msg = bus.hub.fetch("follow-conflict-1").await.unwrap().unwrap();
        rev = run_case("follow", base_doc.clone(), rev, follow_msg, false).await;
        bus.hub.doc_delete(follow_key, f_rev).await.unwrap();

        // Case 4: closing note in `pending` + queued mend.
        rev = bus
            .hub
            .doc_update(&key, base_doc.clone(), rev)
            .await
            .unwrap();
        let close_msg = Message::decode(
            &serde_json::to_vec(&json!({
                "env": {
                    "id": "close-1",
                    "kind": "note.closed",
                    "v": 1,
                    "time": "20270102T100000Z",
                    "sender": "coordinator",
                    "to_parts": seat,
                    "about": {"repo": "demo", "issue": 12}
                },
                "body": {"reason": "closed"}
            }))
            .unwrap(),
            kit::Place::new("notes", 2),
        )
        .unwrap();
        let _ = run_case("close", base_doc, rev, close_msg, false).await;
    }
}
