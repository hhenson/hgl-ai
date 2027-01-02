//! `hgl-ai bridge status` (cmd.bridge.status.v2): the hosts with their seats, and each
//! note that waits, with why and the way past it. It reads the hub alone, so it has the
//! seats and the notes of a bridge that is away too (hgl-ai#4379).
//!
//! The hub lists no seat's unacknowledged notes. A note waits here where a bridge has
//! stated that it took it (`evt.bridge.note`) and nothing has ended it. One that no
//! bridge has taken yet is not listed.
use super::*;
use accounts::picked;
use bindings::list;
use kit::{
    clock::parse_stamp,
    command::{Done, Usage},
    hub::{EVENTS, Seat},
};
use std::collections::BTreeSet;

const FEED: [&str; 3] = ["evt.bridge.note", "evt.bridge.seat", "evt.bridge.up"];

/// The states of a row that the bridge alone can tell.
const STATED: [&str; 4] = ["held", "limited", "stopped", "off"];

const USAGE: &str = "usage: hgl-ai bridge status [--host HOST] [--seat SEAT] [--waiting] [--json]
  --host HOST   include only HOST, its seats, and notes served by it
  --seat SEAT   include only SEAT and its waiting notes (control, worker, or topic seat key)
  --waiting     include only waiting notes and hosts that are away or have waiting or non-idle work";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{USAGE}")).into()
}

/// Filters for `hgl-ai bridge status`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Filter {
    pub host: Option<String>,
    pub seat: Option<Seat>,
    pub waiting: bool,
}

fn take_value<'a, 'b>(
    flag: &str,
    inline: Option<&'b str>,
    tail: &'a [&'b str],
) -> Result<(&'b str, &'a [&'b str])> {
    let (value, next) = match (inline, tail) {
        (Some(value), _) => (value, tail),
        (None, [value, next @ ..]) if !value.starts_with('-') => (*value, next),
        _ => return Err(usage(format!("{flag} needs a value"))),
    };
    if value.is_empty() {
        return Err(usage(format!("{flag} needs a value")));
    }
    Ok((value, next))
}

impl Filter {
    pub fn parse(args: &[&str]) -> Result<Self> {
        let mut filter = Self::default();
        let mut rest = args;
        while let [arg, tail @ ..] = rest {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((*arg, None), |(flag, value)| (flag, Some(value)));
            match flag {
                "--host" => {
                    let (value, next) = take_value(flag, inline, tail)?;
                    if value.starts_with('-') {
                        return Err(usage(format!("--host {value:?} is not a host")));
                    }
                    if filter.host.replace(value.to_owned()).is_some() {
                        return Err(usage("--host is given twice"));
                    }
                    rest = next;
                }
                "--seat" => {
                    let (value, next) = take_value(flag, inline, tail)?;
                    let seat = seat::parts(value)
                        .map_err(|why| usage(format!("--seat {value:?}: {why}")))?;
                    if filter.seat.replace(seat).is_some() {
                        return Err(usage("--seat is given twice"));
                    }
                    rest = next;
                }
                "--waiting" if inline.is_none() => {
                    if filter.waiting {
                        return Err(usage("--waiting is given twice"));
                    }
                    filter.waiting = true;
                    rest = tail;
                }
                _ => return Err(usage(format!("status takes no {arg:?}"))),
            }
        }
        Ok(filter)
    }
}

/// What ends the wait for a turn's end that its topic's document keeps out.
const UNENDED: &str = "the check `seat-documents` of `hgl-ai doctor` names the way past its topic";

/// The documents under `prefix` by the host that each names.
async fn by_host(hub: &dyn Hub, prefix: &str, ahead: usize) -> Result<BTreeMap<String, Value>> {
    let docs = documents(hub, prefix, ahead).await?.into_iter();
    let named = |doc: Doc| Some((doc.value["host"].as_str()?.to_owned(), doc.value));
    Ok(docs.filter_map(named).collect())
}

/// What the hub says of the bridges and their seats.
struct View {
    unknown_revisions: BTreeSet<String>,
    now: Time,
    rules: Value,
    alive: BTreeMap<String, Value>,
    load: BTreeMap<String, Value>,
    up: BTreeMap<String, Value>,
    /// Each seat's document by the seat's name, and when it was written.
    seats: BTreeMap<String, (Value, Time)>,
    /// The place document of each standing role, by the seat's name, and why it says
    /// nothing of that seat.
    places: BTreeMap<String, (Value, Option<String>)>,
    /// What was last stated of each seat.
    stated: BTreeMap<String, Value>,
    /// The notes here that end an ask, the one that goes first before the others, by the
    /// seat that waits and the ask's id.
    answers: BTreeMap<(String, String), Vec<Answer>>,
    /// The reports here that cite an open ask for a helper and are not proven, by their
    /// notes. They wait, and the ask keeps no other note back.
    reports: BTreeMap<String, Report>,
}

/// Why a helper's report is not proven to answer the ask that it cites.
struct Report {
    /// The document that has the ask.
    name: String,
    ask: Value,
    why: String,
}

/// A note that waits where the seat of an ask takes it, and that is the ask's reply by its
/// sender, address and scope, closes the ask's task, or gives the ask up.
struct Answer {
    note: String,
    /// Its revision, as an override of it names it.
    at: String,
    /// The seat whose turn takes it ([`Open::by`]).
    by: String,
    task: Value,
    means: Means,
    /// Why it is [`Means::Unproven`].
    unproven: Option<String>,
    /// The ask that has to end before an `assign` that gives up is taken: it needs every
    /// other wait to be over with no result ([`replies::given_up`]).
    after: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Means {
    /// The bridge ends the ask by it.
    Ends,
    /// An `assign`: the work of the ask is over with no result.
    GivesUp,
    /// The records do not show that the reply is of the work that was asked for, so the
    /// ask stays.
    Unproven,
}

impl Answer {
    fn proven(&self) -> bool {
        self.means != Means::Unproven
    }
}

/// Why a note waits.
struct Why {
    waits: &'static str,
    text: String,
    /// The ask that is waited for, and its task.
    ask: Option<(Value, Value)>,
}

impl Why {
    fn new(waits: &'static str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            waits,
            text,
            ask: None,
        }
    }
}

/// A note that a bridge took and nothing has ended.
struct Note {
    id: String,
    seat: Value,
    kind: Value,
    sender: Value,
    task: Value,
}

#[derive(Default)]
struct History {
    notes: BTreeMap<String, Note>,
    up: BTreeMap<String, Value>,
    stated: BTreeMap<String, Value>,
    gone: u64,
}

impl History {
    fn add(&mut self, event: Message) {
        if event.env.kind == "evt.bridge.note" {
            self.note(&event);
            return;
        }
        let body = event.body;
        if event.env.kind == "evt.bridge.up" {
            if let Some(host) = body["host"].as_str().map(str::to_owned) {
                self.up.insert(host, body);
            }
        } else if event.env.kind == "evt.bridge.seat"
                // What is stated once of a binding is not what the seat does now.
                && !matches!(body["state"].as_str(), Some("bound" | "cleared" | "released"))
                && let Some(name) = seat_of(&body["seat"]).and_then(|s| seat::key(&s).ok())
        {
            self.stated.insert(name, body);
        }
    }

    fn note(&mut self, event: &Message) {
        let body = &event.body;
        let Some(id) = body["note"].as_str() else {
            return;
        };
        let seat = match (body["state"].as_str(), body["end"].as_str()) {
            (Some("taken"), _) => &body["seat"],
            // It waits at the next seat, whose bridge may not have taken it.
            (_, Some("move")) => &body["moved_to"],
            _ => {
                self.notes.remove(id);
                return;
            }
        };
        let note = Note {
            id: id.into(),
            seat: seat.clone(),
            kind: body["kind"].clone(),
            sender: body["sender"].clone(),
            task: body["task"].clone(),
        };
        self.notes.insert(id.into(), note);
    }
}
fn seat_of(value: &Value) -> Option<Seat> {
    serde_json::from_value(value.clone()).ok()
}

/// No turn of the seat is to come, and none runs.
fn is_over(value: &Value) -> bool {
    value["cleared"] == true || (value.get("ended").is_some() && value.get("turn").is_none())
}

fn asks(value: &Value) -> impl Iterator<Item = &Value> {
    list(value, "asks").iter().filter(|a| dispatch::waiting(a))
}

/// A worker with a waiting note also needs the seats that can hold
/// its tree. A control seat can wait on any task. Only keep a desk
/// with a matching ask or one serving a topic on this task.
async fn blockers(
    bus: &Bus,
    worker: &Seat,
    docs: &mut Vec<Doc>,
    ahead: usize,
) -> Result<BTreeSet<String>> {
    let hub = &*bus.hub;
    let task = seat::task(worker);
    let keys = hub.doc_keys(seat::SEATS).await?;
    let mut desks = BTreeSet::new();
    let mut related = Vec::new();
    for key in keys {
        let Ok(other) = seat::parts(seat::name_of(&key)) else {
            continue;
        };
        if &other == worker {
            continue;
        }
        if let Seat::Control { .. } = other {
            related.push(key);
        } else if seat::task(&other) == task {
            if let Seat::Topic { name, .. } = other {
                desks.insert(name);
            }
            related.push(key);
        }
    }
    let mut read = futures::stream::iter(related)
        .map(|key| async move { hub.doc_get(&key).await })
        .buffered(ahead);
    while let Some(result) = read.next().await {
        let doc = match result {
            Ok(None) | Err(kit::HubError::Invalid(_)) => continue,
            Ok(Some(doc)) => doc,
            Err(error) => return Err(error.into()),
        };
        let name = seat::name_of(&doc.name);
        if seat::is_bound(name)
            || desks.contains(name)
            || asks(replies::scoped(bus, &doc.value).await?.as_ref())
                .any(|ask| dispatch::ask_task(&doc.value, ask) == task)
        {
            if !seat::is_bound(name) {
                desks.insert(name.to_owned());
            }
            docs.push(doc);
        }
    }
    Ok(desks)
}

impl View {
    async fn read(
        bus: &Bus,
        wanted: Option<&Seat>,
        history: &mut History,
        open: &[Open],
        rules: Value,
        ahead: usize,
    ) -> Result<Self> {
        let hub = &*bus.hub;
        let mut seats = BTreeMap::new();
        let mut places = Vec::new();
        let docs = if let Some(seat) = wanted {
            let key = seat::key(seat)?;
            let mut docs = Vec::new();
            docs.extend(hub.doc_get(&seat::document(&key)).await?);
            if matches!(seat, Seat::Worker { .. }) && open.iter().any(|o| &o.seat == seat) {
                for name in blockers(bus, seat, &mut docs, ahead).await? {
                    if let Some(key) = place::document(&name) {
                        places.extend(hub.doc_get(&key).await?);
                    }
                }
            }
            let desk = match seat {
                Seat::Control { name } => Some(name),
                Seat::Topic { name, .. } => {
                    docs.extend(hub.doc_get(&seat::document(name)).await?);
                    Some(name)
                }
                _ => None,
            };
            if let Some(key) = desk.and_then(|name| place::document(name)) {
                places.extend(hub.doc_get(&key).await?);
            }
            docs
        } else {
            places = documents(hub, place::PLACES, ahead).await?;
            documents(hub, seat::SEATS, ahead).await?
        };
        for doc in docs {
            let name = seat::name_of(&doc.name).to_owned();
            if seat::parts(&name).is_ok() {
                seats.insert(name, (doc.value, doc.created));
            }
        }
        let places = places.into_iter();
        let named = |doc: Doc| {
            let wrong = place::wrong(bus, &doc);
            Some((place::seat_of(&doc.name)?, (doc.value, wrong)))
        };
        let places = places.filter_map(named).collect();
        Ok(Self {
            now: hub.clock().now(),
            rules,
            alive: by_host(hub, "doc.bridge.alive.", ahead).await?,
            load: by_host(hub, "doc.bridge.load.", ahead).await?,
            up: std::mem::take(&mut history.up),
            seats,
            places,
            unknown_revisions: open
                .iter()
                .filter(|o| o.unread && o.revision.is_none())
                .map(|o| o.note.id.clone())
                .collect(),
            stated: std::mem::take(&mut history.stated),
            answers: BTreeMap::new(),
            reports: BTreeMap::new(),
        })
    }

    /// Find what the notes `open` answer, each only at a seat that takes it from where it
    /// waits, with the proof that its admission there needs.
    async fn answer(&mut self, bus: &Bus, open: &[Open]) -> Result<()> {
        for (name, (value, _)) in &mut self.seats {
            let scoped = replies::scoped(bus, value).await?;
            for (ask, of) in asks(value).zip(asks(&scoped)) {
                let Some(id) = ask["id"].as_str() else {
                    continue;
                };
                let mut found = Vec::new();
                for note in open.iter().filter(|o| !o.unread) {
                    let Some(msg) = &note.msg else {
                        continue;
                    };
                    if !note.docs(&self.rules)?.iter().any(|doc| doc == name) {
                        continue;
                    }
                    let selector = if work::closes(msg) { of } else { ask };
                    if let Some((means, unproven)) = answers(bus, value, selector, msg).await? {
                        found.push(Answer {
                            note: note.note.id.clone(),
                            at: note.at(),
                            by: note.by(&self.rules)?,
                            task: dispatch::task(msg),
                            means,
                            unproven,
                            after: None,
                        });
                    }
                }
                found.sort_by_key(|answer| answer.means);
                if !found.is_empty() {
                    self.answers.insert((name.clone(), id.into()), found);
                }
            }
            if let std::borrow::Cow::Owned(scoped) = scoped {
                *value = scoped;
            }
        }
        self.report(bus, open).await?;
        self.order_assigns();
        Ok(())
    }

    /// Find the reports of `open` that wait, as their admission holds them: only the
    /// documents that admission checks for the note (its selected topic, and its desk).
    async fn report(&mut self, bus: &Bus, open: &[Open]) -> Result<()> {
        for note in open.iter().filter(|o| !o.unread) {
            let Some(msg) = note.msg.as_ref().filter(|m| m.env.kind == "note.report") else {
                continue;
            };
            let mut kept = None;
            'seats: for name in note.docs(&self.rules)? {
                let Some((value, _)) = self.seats.get(&name) else {
                    continue;
                };
                for ask in list(value, "asks").iter().filter(|a| !dispatch::waiting(a)) {
                    match answers(bus, value, ask, msg).await? {
                        Some((Means::Unproven, Some(why))) => {
                            kept = Some(Report {
                                name: name.clone(),
                                ask: ask.clone(),
                                why,
                            });
                        }
                        Some(_) => {
                            kept = None;
                            break 'seats;
                        }
                        None => {}
                    }
                }
            }
            if let Some(kept) = kept {
                self.reports.insert(note.note.id.clone(), kept);
            }
        }
        Ok(())
    }

    /// An `assign` waits where an ask of its worker has a reply here, or may have one.
    fn order_assigns(&mut self) {
        let mut first = BTreeMap::new();
        for (name, (value, _)) in &self.seats {
            let keeps = asks(value).filter(|ask| {
                let means = self.answer_to(name, ask).map(|a| a.means);
                means != Some(Means::GivesUp)
            });
            // The one whose reply is here before one that has none.
            let replied = |ask: &&Value| self.answer_to(name, ask).is_none_or(|a| !a.proven());
            if let Some(id) = keeps.min_by_key(replied).and_then(|ask| ask["id"].as_str()) {
                first.insert(name.clone(), id.to_owned());
            }
        }
        for ((name, _), answers) in &mut self.answers {
            for answer in answers.iter_mut().filter(|a| a.means == Means::GivesUp) {
                answer.after = first.get(name).cloned();
            }
        }
    }

    fn answers_to(&self, name: &str, ask: &Value) -> &[Answer] {
        let id = ask["id"].as_str().unwrap_or_default();
        let found = self.answers.get(&(name.into(), id.into()));
        found.map_or(&[], Vec::as_slice)
    }

    /// The one that goes first.
    fn answer_to(&self, name: &str, ask: &Value) -> Option<&Answer> {
        self.answers_to(name, ask).first()
    }

    /// Each hold of the rules that keeps back a turn of `by` on `task`: a topic is held as
    /// its desk is, and by name too. The hold that a desk states can be of another task.
    fn holds(&self, by: &str, task: &Value) -> Vec<Hold> {
        self.covering(by, task).unwrap_or_default()
    }

    fn covering(&self, by: &str, task: &Value) -> Option<Vec<Hold>> {
        let holds = self.rules["dispatch_hold"]["holds"].clone();
        let holds: Vec<Hold> = serde_json::from_value(holds).ok()?;
        let seat = seat::parts(by).ok()?;
        let (desk, role, binding) = match &seat {
            Seat::Worker { role, .. } => {
                let binding = bindings::in_force(self.value(by))?.clone();
                (by, json!(seat::role(role)), binding)
            }
            Seat::Topic { name, .. } | Seat::Control { name } => {
                let mut rows = list(&self.rules, "seat").iter();
                let row = rows.find(|row| row["name"] == name.as_str());
                let account = dispatch_hold::login_of(row.unwrap_or(&Value::Null), name);
                let place = match (self.places.get(name), self.rejected(name)) {
                    (None, _) => &Value::Null,
                    (Some((value, _)), None) => &value["place"]["account"],
                    // It stays where it was, as its bridge states.
                    (Some(_), Some(_)) => &self.said(name)["account"],
                };
                let account = place.as_str().unwrap_or(account);
                let host = bindings::holder(self.value(name))?;
                let role = bound::control_role(&self.rules, name);
                let mut binding = json!({"host":host});
                // The deputy has a login for each turn: its document says why none is free.
                if role != deputy::ROLE {
                    binding["account"] = json!(account);
                }
                (name.as_str(), role, binding)
            }
        };
        let config = |name: &str| SeatConfig {
            name: name.into(),
            role: role.as_str().unwrap_or_default().into(),
            binding: binding.clone(),
            text: String::new(),
        };
        // The deputy's note is no work on the task that it names.
        let none = Value::Null;
        let task = if role == deputy::ROLE { &none } else { task };
        let seats = [config(desk), config(by)];
        let covers = |hold: &Hold| seats.iter().any(|seat| hold.covers(seat, task));
        Some(holds.into_iter().filter(covers).collect())
    }

    /// That `name` waits for `ask`, of the task `of`, and what ends that. A reply that is
    /// proven ends it by itself, and to end the wait would lose the reply. `own`: what the
    /// note that is told of is to the ask. Where it is refused, its own reason is given, also
    /// beside another note that ends the wait.
    fn waits_for(&self, name: &str, ask: &Value, of: &Value, own: Option<&Answer>) -> String {
        let (kind, id) = (ask["kind"].as_str(), ask["id"].as_str());
        let (kind, id) = (kind.unwrap_or_default(), id.unwrap_or_default());
        let wait = format!("{name} waits for its {kind} {id}");
        let end = ways::end_wait(name, &ask["id"], of);
        let refused = |answer: &Answer| {
            let why = answer.unproven.as_deref().unwrap_or("no reason is known");
            unproven(&answer.note, why)
        };
        let first = self.answer_to(name, ask);
        let own = own.filter(|own| !own.proven());
        let ends = match first {
            None => return format!("{wait}. If no reply comes: {end}"),
            Some(Answer {
                note,
                after: Some(after),
                ..
            }) => format!("{wait}, which note {note} gives up once the wait for {after} is over"),
            Some(answer) if answer.proven() => {
                let frees = self.frees(answer);
                format!(
                    "{wait}, which note {} ends once it is taken: {frees}",
                    answer.note
                )
            }
            Some(answer) => {
                let why = refused(own.unwrap_or(answer));
                return format!("{wait}. {why}. If that stays: {end}");
            }
        };
        match own {
            Some(own) => format!("{ends}. {}", refused(own)),
            None => ends,
        }
    }

    /// What lets the note of `answer` be taken.
    fn frees(&self, answer: &Answer) -> String {
        let desk = match seat::parts(&answer.by) {
            Ok(Seat::Topic { name, .. }) => name,
            _ => answer.by.clone(),
        };
        let deliver = format!(
            "`hgl-ai bridge override deliver {} --at {} --reason REASON`",
            answer.note, answer.at
        );
        let said = self.said(&desk);
        let holds = self.holds(&answer.by, &answer.task);
        match said["state"].as_str() {
            Some("stopped") => "restart its host".into(),
            Some("held") if said["held"]["reason"] == passed::UNREAD => {
                "correct the rules with `hgl-ai rules`".into()
            }
            _ if self.rejected(&desk).is_some() => {
                "the coordinator writes its place document again".into()
            }
            _ if self.no_room(&desk).is_some() => "a place of it needs room".into(),
            _ if self.unended(&desk).is_some() => UNENDED.into(),
            _ if !holds.is_empty() => format!("{}, or {deliver}", clear(&holds)),
            Some("held") if said["held"]["id"].is_null() => deliver,
            Some("limited") => deliver,
            _ => "nothing here holds it back".into(),
        }
    }

    /// That the standing role `name` waits for a place with room.
    fn no_room(&self, name: &str) -> Option<String> {
        place::waits(&self.places.get(name)?.0)
    }

    /// Why the place document of `name` is not gone by: no turn starts then.
    fn rejected(&self, name: &str) -> Option<String> {
        let (value, wrong) = self.places.get(name)?;
        let reason = self.said(name)["held"]["reason"].as_str();
        let refused = || place::refused(value, reason?).map(str::to_owned);
        wrong.clone().or_else(refused)
    }

    /// Why the bridge of `name` starts no turn at its place yet: one from before has no end.
    fn unended(&self, name: &str) -> Option<&str> {
        let reason = self.said(name)["held"]["reason"].as_str();
        reason.filter(|reason| place::unended(reason))
    }

    /// Whether no `deliver` gives `name` a turn: its place bars it.
    fn barred(&self, name: &str) -> bool {
        self.rejected(name).is_some()
            || self.no_room(name).is_some()
            || self.unended(name).is_some()
    }

    /// The model and the account of the turn that `name` runs, where the place `value` has
    /// others: that is of its next one.
    fn elsewhere(&self, name: &str, value: &Value) -> Option<String> {
        let (said, place) = (self.said(name), &value["place"]);
        let moved = said["state"] == "busy"
            && ["account", "model"]
                .iter()
                .any(|key| said[*key] != place[*key]);
        let text = |key: &str| said[key].as_str().unwrap_or("none");
        moved.then(|| format!("{}@{}", text("model"), text("account")))
    }

    /// Where the standing role `name` serves or is to serve, and why, for a person. None:
    /// `filter` leaves it out.
    fn placed(&self, name: &str, value: &Value, filter: &Filter) -> Option<String> {
        let seat = Seat::Control { name: name.into() };
        if filter.seat.as_ref().is_some_and(|wanted| *wanted != seat) {
            return None;
        }
        let rejected = self.rejected(name);
        let unended = self.unended(name);
        let waits = value.get("waits").is_some() || rejected.is_some() || unended.is_some();
        if filter.waiting && !waits {
            return None;
        }
        let has = bindings::holder(self.value(name));
        let on = value["place"]["host"]
            .as_str()
            .filter(|_| rejected.is_none());
        let host = filter.host.as_deref();
        if host.is_some() && host != has && host != on {
            return None;
        }
        if let Some(why) = rejected {
            return Some(format!(
                "{name} starts no turn, and stays where it was: its place document {why}"
            ));
        }
        let line = place::line(value);
        let away = on.and_then(|on| self.away(on));
        Some(match has {
            _ if away.is_some() => {
                let away = away.unwrap_or_default();
                format!("{name} is to serve at {line}. The bridge there is away ({away})")
            }
            Some(has) if on == Some(has) => match (self.elsewhere(name, value), unended) {
                (Some(at), _) => {
                    format!("{name} is to serve next at {line}. Its turn at {at} runs")
                }
                (_, Some(why)) => format!("{name} is to serve next at {line}. It is held: {why}"),
                _ => format!("{name} serves at {line}"),
            },
            Some(has) => format!("{name} is to serve at {line}. {has} still has it"),
            None => format!("{name} is to serve at {line}. No bridge has it yet"),
        })
    }

    fn value(&self, name: &str) -> &Value {
        self.seats
            .get(name)
            .map_or(&Value::Null, |(value, _)| value)
    }

    /// The host that holds or serves `seat`. A topic is served by its control seat's host.
    fn host_of(&self, seat: &Seat) -> Option<&str> {
        let served = match seat {
            Seat::Topic { name, .. } => name.clone(),
            _ => seat::key(seat).ok()?,
        };
        bindings::holder(self.value(&served))
    }

    /// Since when the bridge of `host` gives no sign. None: it gives one.
    fn away(&self, host: &str) -> Option<String> {
        let Some(sign) = self.alive.get(host).or_else(|| self.load.get(host)) else {
            return Some("no sign of it is on the hub".into());
        };
        let at = sign["at"].as_str().unwrap_or_default();
        self.silent(sign).then(|| format!("last sign at {at}"))
    }

    /// Whether what `sign` says is too old to be so now (alive.v1, doc.bridge.load.v1).
    fn silent(&self, sign: &Value) -> bool {
        let at = parse_stamp(sign["at"].as_str().unwrap_or_default());
        let every = sign["every_s"].as_u64().unwrap_or(0);
        let beats = sign["silent_after"].as_u64();
        let beats = beats.unwrap_or(kit::Alive::SILENT_AFTER);
        let lasts = i64::try_from(every.saturating_mul(beats)).ok();
        // None: longer than any time that has passed.
        let lasts = lasts.and_then(chrono::Duration::try_seconds);
        at.is_none_or(|at| lasts.is_some_and(|lasts| self.now - at > lasts))
    }

    /// What the seat's bridge last stated of it, on the host that has it now.
    fn said(&self, name: &str) -> &Value {
        let host = bindings::holder(self.value(name));
        let stated = self.stated.get(name);
        stated
            .filter(|s| s["host"].as_str() == host)
            .unwrap_or(&Value::Null)
    }

    /// The turn that the seat runs, a control seat's in one of its topics too.
    fn turn(&self, name: &str) -> &Value {
        let own = &self.value(name)["turn"];
        let said = self.said(name);
        if own.is_object() || seat::is_bound(name) || said["state"] != "busy" {
            return own;
        }
        &said["turn"]
    }

    /// The row of a seat that `host` has. None: it has nothing to do.
    fn seat(&self, name: &str, host: &str) -> Result<Option<Value>> {
        let value = self.value(name);
        let seat = seat::parts(name)?;
        if bindings::holder(value) != Some(host)
            || matches!(seat, Seat::Topic { .. })
            || is_over(value)
        {
            return Ok(None);
        }
        let said = self.said(name);
        let mut row = if let Some(binding) = bindings::in_force(value) {
            let mut row = picked(said, &["profile", "activity"]);
            let keys = [
                "seat", "role", "runtime", "family", "model", "account", "task", "effort",
            ];
            let bound = bound::seat_event(name, binding, &self.rules, "idle")?;
            merge(&mut row, picked(&bound, &keys));
            row["binding"] = binding["number"].clone();
            row
        } else {
            let mut row = picked(
                said,
                &[
                    "profile", "effort", "activity", "runtime", "family", "model", "account",
                ],
            );
            row["seat"] = json!(seat);
            row["role"] = match said.get("role") {
                Some(role) => role.clone(),
                None => bound::control_role(&self.rules, name),
            };
            row
        };
        let turn = self.turn(name);
        let stated = said["state"].as_str().filter(|s| STATED.contains(s));
        let stated = stated.filter(|s| *s != "held" || said["held"].is_object());
        let waits = || said["state"] == "waiting" && !seat::is_bound(name);
        let state = if turn.is_object() {
            row["turn"] = picked(turn, &["id", "started_at", "task"]);
            "busy"
        } else if let Some(state) = stated {
            if state == "held" {
                row["held"] = said["held"].clone();
            }
            state
        } else if asks(value).next().is_some() || waits() {
            "waiting"
        } else {
            "idle"
        };
        row["state"] = json!(state);
        Ok(Some(row))
    }

    fn hosts(&self) -> Result<Vec<Value>> {
        let holds = |(value, _): &(Value, Time)| {
            // An idle topic's binding can name a host that its desk has left.
            let own = value["seat"]["kind"] != "topic" && !is_over(value);
            let host = bindings::holder(value).filter(|_| own);
            host.map(str::to_owned)
        };
        let mut names: BTreeSet<String> = self.seats.values().filter_map(holds).collect();
        names.extend(self.alive.keys().chain(self.load.keys()).cloned());
        names.iter().map(|host| self.host(host)).collect()
    }

    fn host(&self, host: &str) -> Result<Value> {
        let mut seats = Vec::new();
        for name in self.seats.keys() {
            seats.extend(self.seat(name, host)?);
        }
        let now = self
            .load
            .get(host)
            .filter(|load| !self.silent(load))
            .map_or(&Value::Null, |load| &load["now"]);
        let [total, used] = ["disk_total_bytes", "disk_used_bytes"].map(|key| now[key].as_u64());
        let free = total
            .zip(used)
            .map(|(total, used)| total.saturating_sub(used));
        // v3 has no memory cap of a whole host (evt.bridge.host): 0 says none.
        let mut row = json!({"host":host,"seats":seats,"memcap_gb":0,
            "work_root_free_gb":free.unwrap_or(0) / 1_000_000_000,"free_measured":free.is_some()});
        let sign = self.alive.get(host).or_else(|| self.load.get(host));
        row["updated_at"] = match sign.and_then(|sign| sign["at"].as_str()) {
            Some(at) => json!(at),
            // Only its seats' documents name the host.
            None => {
                let here = self.seats.values();
                let here = here.filter(|(value, _)| bindings::holder(value) == Some(host));
                json!(utc_stamp(here.map(|(_, at)| *at).max().unwrap_or(self.now)))
            }
        };
        if self.away(host).is_some() {
            row["down_since"] = row["updated_at"].clone();
        }
        // The process that gave the last sign, and no earlier one.
        if let (Some(alive), Some(up)) = (self.alive.get(host), self.up.get(host))
            && alive["id"] == up["id"]
        {
            let keys = [
                "running_version",
                "running_commit",
                "started_at",
                "id",
                "pid",
            ];
            row["bridge"] = picked(up, &keys);
            row["bridge"]["upgrading"] = json!(false);
        }
        Ok(row)
    }

    /// Why `note` starts no turn at `seat`, and the way past it. `at`: the
    /// revision that an override of it names.
    fn why(&self, open: &Open, at: &str) -> Result<Why> {
        let (note, seat) = (&open.note, &open.seat);
        let name = seat::key(seat)?;
        let id = &note.id;
        let way = |way: &str| {
            let words = if way == ways::MOVE { " SEAT" } else { "" };
            format!("`hgl-ai bridge override {way} {id}{words} --at {at} --reason REASON`")
        };
        let past = format!("{}, or {}", way(ways::MOVE), way(ways::DROP));
        // What follows a cure. A closure of the coordinator's is not moved either.
        let else_past = match open.begun {
            true => format!(". The close of its task has begun with {id}, so it is not dropped"),
            false => format!(", or {past}"),
        };
        // A control seat's bridge takes its topics' notes.
        let served = match seat {
            Seat::Topic { name, .. } => name.clone(),
            _ => name.clone(),
        };
        let Some(host) = bindings::holder(self.value(&served)) else {
            return Ok(match seat {
                Seat::Worker { .. } => {
                    let bind = "has no binding in force: the coordinator binds it, or";
                    Why::new("unbound", format!("{name} {bind} {past}"))
                }
                _ if open.begun => {
                    let text = format!("no bridge serves {served}: serve it again{else_past}");
                    Why::new("away", text)
                }
                _ => Why::new("away", format!("no bridge serves {served}: {past}")),
            });
        };
        if let Some(since) = self.away(host) {
            let away = format!("the bridge of {host} is away ({since}): start it{else_past}");
            return Ok(Why::new("away", away));
        }
        if open.unread {
            let drop = way(ways::DROP);
            let text = format!("its document cannot be read, and only a drop gets past it: {drop}");
            return Ok(Why::new("held", text));
        }
        // A place that bars the seat bars that `deliver` too, and is told of below.
        let tick = self.gathers(open, &served);
        if let Some(wait) = tick.filter(|_| !self.barred(&served)) {
            let text = format!("{wait}. {} takes it alone now", way(ways::DELIVER));
            return Ok(Why::new("tick", text));
        }
        let by = open.by(&self.rules)?;
        let docs = BTreeSet::from([by.as_str(), served.as_str()]);
        for name in &docs {
            if let Some(turn) = self.turn(name)["id"].as_str() {
                let end = ways::end_turn(turn);
                let text = format!("{name} runs turn {turn}. If that does not end: {end}");
                return Ok(Why::new("busy", text));
            }
        }
        let said = self.said(&served);
        if said["state"] == "stopped" {
            let text = format!("{host} answered stopped: restart it{else_past}");
            return Ok(Why::new("stopped", text));
        }
        if let Some(why) = self.wait(note, &docs).or_else(|| self.reported(note)) {
            return Ok(why);
        }
        let deliver = way(ways::DELIVER);
        let task = match open.msg.as_ref().map(dispatch::task) {
            Some(task) if task.is_object() => task,
            _ => seat::task(&seat::parts(&by)?),
        };
        let holds = self.holds(&by, &task);
        let reason = said["held"]["reason"].as_str();
        let recorded = deputy::recorded(self.value(&served), id);
        match said["state"].as_str() {
            // No turn starts without them, for a `deliver` neither.
            Some("held") if reason == Some(passed::UNREAD) => {
                let text = format!("{served} is held: {}", passed::UNREAD);
                let text = format!("{text}. Correct them with `hgl-ai rules`{else_past}");
                return Ok(Why::new("held", text));
            }
            // Nor by a place document that is wrong, or without a place for the role.
            _ if self.rejected(&served).is_some() => {
                let why = self.rejected(&served).unwrap_or_default();
                let text = format!("{served} is held: its place document {why}");
                let text = format!("{text}. The coordinator writes it again{else_past}");
                return Ok(Why::new("held", text));
            }
            _ if self.no_room(&served).is_some() => {
                let why = self.no_room(&served).unwrap_or_default();
                let text = format!("{served} waits, and goes on by itself: {why}{else_past}");
                return Ok(Why::new("held", text));
            }
            _ if self.unended(&served).is_some() => {
                let reason = reason.unwrap_or_default();
                let text = format!("{served} is held: {reason}: {UNENDED}{else_past}");
                return Ok(Why::new("held", text));
            }
            _ if !holds.is_empty() => {
                let by_hold = holds
                    .iter()
                    .map(|h| format!("hold {} ({})", h.id, h.reason));
                let by_hold = by_hold.collect::<Vec<_>>().join(" and ");
                let clear = clear(&holds);
                let text = format!("{by} is held by {by_hold}: {clear}, or {deliver}");
                return Ok(Why::new("held", text));
            }
            _ if recorded.is_some() => {
                let (why, spent) = recorded.unwrap_or_default();
                let waits = if spent { "limited" } else { "held" };
                let text = format!("{id} waits at {served}: {why}. End that, or {deliver}");
                return Ok(Why::new(waits, text));
            }
            // Its login: a hold has an id.
            Some("held") if said["held"]["id"].is_null() => {
                let reason = reason.unwrap_or("no reason is given");
                let text = format!("{served} is held: {reason}. End that, or {deliver}");
                return Ok(Why::new("held", text));
            }
            Some("limited") => {
                let text = "is spent: it goes on at the reset, or";
                let text = format!("the login of {served} {text} {deliver}");
                return Ok(Why::new("limited", text));
            }
            Some("off") => {
                return Ok(Why::new(
                    "off",
                    format!("{served} is off: serve it again{else_past}"),
                ));
            }
            _ => {}
        }
        if let Some(why) = self.tree(&name, seat, host) {
            return Ok(why);
        }
        Ok(Why::new(
            "busy",
            format!(
                "nothing on the hub keeps it: its turn is about to start, or the check `notes` \
                 of `hgl-ai doctor` on {host} says why not"
            ),
        ))
    }

    /// That a worker's lines wait for the tick after which one turn takes them ([`gather`]).
    /// It is no stall. A control seat alone gathers: a worker or a topic that has such a note
    /// takes it as any other.
    fn gathers(&self, open: &Open, served: &str) -> Option<String> {
        if !matches!(open.seat, Seat::Control { .. }) {
            return None;
        }
        let msg = open.msg.as_ref().filter(|_| !open.delivers)?;
        let role = bound::control_role(&self.rules, served);
        let role = role.as_str().unwrap_or_default();
        if !gather::Due::of(role, &self.rules, self.value(served)).waits(msg) {
            return None;
        }
        let name = gather::SCHEDULE;
        let next = match cadence::next(&self.rules, name, self.now) {
            Some(at) => format!(", due at {}", utc_stamp(at)),
            None => String::new(),
        };
        let id = &msg.env.id;
        Some(format!(
            "{id} waits at {served} for the next tick of the schedule {name}{next}, and goes \
             into one turn with the others then"
        ))
    }

    /// The ask that keeps `note` back, of the documents `docs`: its worker's, or its
    /// topic's and its desk's.
    fn wait(&self, note: &Note, docs: &BTreeSet<&str>) -> Option<Why> {
        let mine = |name: &str, ask: &Value| {
            let mut answers = self.answers_to(name, ask).iter();
            answers.find(|a| a.note == note.id && a.after.is_none())
        };
        let ends = |name: &str, ask: &Value| mine(name, ask).is_some_and(Answer::proven);
        let mut all = Vec::new();
        for name in docs {
            let value = self.value(name);
            all.extend(asks(value).map(|ask| (*name, value, ask)));
        }
        let own = all.iter().any(|(name, _, ask)| ends(name, ask));
        // A reply to one wait of a control seat or a topic passes the others, also those of
        // the other document ([`dispatch::waits`]). A worker's passes those alone that a
        // note here ends.
        let passes = |name: &str, value: &Value, ask: &Value| {
            let proven = self.answer_to(name, ask).is_some_and(Answer::proven);
            own && (value["seat"]["kind"] != "worker" || proven)
        };
        let mut kept = Vec::new();
        for (name, value, ask) in all {
            if passes(name, value, ask) {
                continue;
            }
            let of = match dispatch::ask_task(value, ask) {
                Value::Null => note.task.clone(),
                task => task,
            };
            let ours = seat::is_bound(name) || of == note.task;
            if of.is_object() && ours && ask["id"].is_string() {
                kept.push((name, ask, of));
            }
        }
        // Its own ask, which it does not prove; then one whose reply goes first.
        let (name, ask, of) = kept.into_iter().min_by_key(|(name, ask, _)| {
            if mine(name, ask).is_some() {
                return 0;
            }
            match self.answer_to(name, ask).map(|a| a.means) {
                Some(Means::Ends) => 1,
                Some(Means::Unproven) | None => 2,
                Some(Means::GivesUp) => 3,
            }
        })?;
        let mut why = Why::new("wait", self.waits_for(name, ask, &of, mine(name, ask)));
        why.ask = Some((ask["id"].clone(), of));
        Some(why)
    }

    /// That `note` is a report which its ask for a helper keeps back.
    fn reported(&self, note: &Note) -> Option<Why> {
        let Report { name, ask, why } = self.reports.get(&note.id)?;
        let of = match dispatch::ask_task(self.value(name), ask) {
            Value::Null => note.task.clone(),
            task => task,
        };
        let (kind, id) = (ask["kind"].as_str(), ask["id"].as_str());
        let (kind, id) = (kind.unwrap_or_default(), id.unwrap_or_default());
        let why = unproven(&note.id, why);
        // `bridge end wait` is for builds and tests alone.
        let text = format!(
            "{name} waits for its {kind} {id}. {why}. A later report that is proven ends the \
             wait, or else the word of its bridge that none came, after `helper_report_s`"
        );
        let mut why = Why::new("wait", text);
        why.ask = of.is_object().then(|| (ask["id"].clone(), of));
        Some(why)
    }

    /// What keeps a worker's note from the tree of its task on `host`.
    fn tree(&self, name: &str, seat: &Seat, host: &str) -> Option<Why> {
        let tree = seat::tree(seat, host)?;
        let owes = |value: &Value| bindings::owing(value, host).next().is_some();
        let again = "it is tried again by itself";
        if owes(self.value(name)) {
            let text = format!("{name} owes a round end on {host}: {again}");
            return Some(Why::new("owed", text));
        }
        let mut owed = None;
        for (other, (value, _)) in self.seats.iter().filter(|(other, _)| *other != name) {
            let Ok(of) = seat::parts(other) else {
                continue;
            };
            let worker = matches!(of, Seat::Worker { .. });
            // The waits of a topic hold the tree on the host that serves its desk now
            // ([`Bridge::trees`]).
            let on = match &of {
                Seat::Topic { name, .. } => bindings::holder(self.value(name)),
                _ => bindings::holder(value),
            };
            if on != Some(host) || (worker && seat::tree(&of, host).as_ref() != Some(&tree)) {
                continue;
            }
            if let Some(turn) = value["turn"]["id"].as_str().filter(|_| worker) {
                let end = ways::end_turn(turn);
                let text = format!("{other} runs turn {turn} in {tree}. If it does not end: {end}");
                return Some(Why::new("tree", text));
            }
            for ask in asks(value) {
                let task = dispatch::ask_task(value, ask);
                // A worker's wait whose reply is here holds the tree no longer. That of a
                // control seat or a topic does until the reply is taken.
                let over = match worker {
                    true => self.answer_to(other, ask).is_some_and(Answer::proven),
                    false => seat::task_tree(&task, host).as_ref() != Some(&tree),
                };
                if over {
                    continue;
                }
                let text = format!(
                    "{tree} is kept: {}",
                    self.waits_for(other, ask, &task, None)
                );
                return Some(Why::new("tree", text));
            }
            if worker && owes(value) {
                let text = format!("{other} owes a round end in {tree}: {again}");
                owed = Some(Why::new("owed", text));
            }
        }
        owed
    }
}

/// That `note` is refused as the reply that is waited for, and why.
fn unproven(note: &str, why: &str) -> String {
    format!(
        "Note {note} answers it, but the records do not prove that it is of that work, so it \
         ends nothing: {why}"
    )
}

/// The command that clears `holds`.
fn clear(holds: &[Hold]) -> String {
    let ids: Vec<_> = holds.iter().map(|hold| hold.id.to_string()).collect();
    format!("`hgl-ai hold clear {}`", ids.join(" "))
}

fn merge(row: &mut Value, more: Value) {
    if let (Some(row), Value::Object(more)) = (row.as_object_mut(), more) {
        row.extend(more);
    }
}

/// Whether `msg`, which waits at the seat of `value`, ends `ask` there, as the seat's bridge
/// judges it ([`bound::Bound`]), and where its reply is not proven, why. None: it does not
/// speak of it.
async fn answers(
    bus: &Bus,
    value: &Value,
    ask: &Value,
    msg: &Message,
) -> Result<Option<(Means, Option<String>)>> {
    if dispatch::closes(value, ask, msg) {
        return Ok(Some((Means::Ends, None)));
    }
    if dispatch::assigns(value, msg) {
        let given_up = replies::fruitless(bus, value, ask).await;
        return Ok(given_up.then_some((Means::GivesUp, None)));
    }
    let why = match replies::weigh(bus, value, ask, msg).await {
        Ok(replies::Weighed::Proven(_)) => return Ok(Some((Means::Ends, None))),
        Ok(replies::Weighed::Unrelated) => return Ok(None),
        Ok(replies::Weighed::Refused(why)) => why.to_string(),
        Err(error) if outage::away(&error) => return Err(error),
        Err(error) if error.is::<replies::Pending>() => error.to_string(),
        // A record that cannot be read proves nothing.
        Err(error) => refusals::unread(&error).to_string(),
    };
    Ok(Some((Means::Unproven, Some(why))))
}

/// A note that waits, with what the hub holds of it.
struct Open {
    note: Note,
    /// Where it waits: its document says so before its events.
    seat: Seat,
    revision: Option<u64>,
    /// It has a document that cannot be read.
    unread: bool,
    /// The close of its task has begun with it, so no override drops it ([`topics`]).
    begun: bool,
    /// A `deliver` waits for its turn.
    delivers: bool,
    msg: Option<Message>,
}

impl Open {
    /// None: its document says that it is over.
    async fn read(bus: &Bus, note: Note) -> Result<Option<Self>> {
        let doc = bus.hub.doc_get(&dispatch::note_key(&note.id)).await;
        Self::resolve(bus, note, doc)
    }

    fn resolve(
        bus: &Bus,
        note: Note,
        result: kit::hub::Result<Option<Doc>>,
    ) -> Result<Option<Self>> {
        let (doc, invalid) = match result {
            Ok(doc) => (doc, false),
            Err(kit::HubError::Invalid(_)) => (None, true),
            Err(error) => return Err(error.into()),
        };
        let readable = |doc: &Doc| passed::readable(bus, &note.id, &doc.value);
        let unread = invalid || doc.as_ref().is_some_and(|doc| !readable(doc));
        let read = doc.as_ref().filter(|_| !unread);
        if read.is_some_and(|doc| doc.value.get("end").is_some()) {
            return Ok(None);
        }
        let to = read.map_or(&note.seat, |doc| &doc.value["seat"]);
        let Some(seat) = seat_of(to) else {
            return Ok(None);
        };
        Ok(Some(Self {
            seat,
            revision: doc.as_ref().map(|doc| doc.revision.0),
            unread,
            begun: read.is_some_and(|doc| topics::close_begun(&doc.value)),
            delivers: read.is_some_and(|doc| ways::delivers(&doc.value)),
            msg: None,
            note,
        }))
    }

    /// The seat whose turn takes it: a control seat's note that names a task is for the
    /// topic of that task. The deputy opens none.
    fn by(&self, rules: &Value) -> Result<String> {
        if let Seat::Control { name } = &self.seat
            && bound::control_role(rules, name) == deputy::ROLE
        {
            return seat::key(&self.seat);
        }
        if let (Seat::Control { name } | Seat::Topic { name, .. }, Some(msg)) =
            (&self.seat, &self.msg)
            && let Some(topic) = topics::name(name, msg)?
        {
            return Ok(topic);
        }
        seat::key(&self.seat)
    }

    /// The seat documents that admission checks for this note: its selected seat or topic,
    /// and its desk where that is a topic.
    fn docs(&self, rules: &Value) -> Result<Vec<String>> {
        let by = self.by(rules)?;
        let served = match &self.seat {
            Seat::Topic { name, .. } => name.clone(),
            _ => seat::key(&self.seat)?,
        };
        let mut docs = vec![by];
        if docs[0] != served {
            docs.push(served);
        }
        Ok(docs)
    }

    /// The revision that an override of it names.
    fn at(&self) -> String {
        let at = self.revision;
        at.map_or("none".into(), |at| at.to_string())
    }
}

fn note_row(view: &View, open: Open) -> Result<Value> {
    let why = if open.unread && open.revision.is_none() {
        Why::new(
            "held",
            "The note document cannot be decoded. Its revision is unknown. Restore the document before taking action.",
        )
    } else {
        view.why(&open, &open.at())?
    };
    let Open {
        note,
        seat,
        revision,
        msg,
        ..
    } = open;
    let mut row = json!({"note":note.id,"seat":seat,"revision":revision,"waits":why.waits,
        "text":why.text});
    if let Some(msg) = msg {
        row["seq"] = json!(msg.place.seq);
    }
    if let Some(kind) = note.kind.as_str() {
        row["kind"] = json!(kind.trim_start_matches("note."));
    }
    if note.sender.is_string() {
        row["sender"] = note.sender.clone();
    }
    let own = seat::task(&seat);
    if own.is_object() {
        row["task"] = own;
    } else if note.task.is_object() {
        row["task"] = note.task.clone();
    }
    if let Some((ask, task)) = why.ask {
        row["ask"] = ask;
        row["task"] = task;
    }
    Ok(row)
}

fn matches_seat(view: &View, filter: &Filter, seat: &Seat) -> bool {
    let by_host = filter
        .host
        .as_deref()
        .is_none_or(|host| view.host_of(seat) == Some(host));
    let by_seat = filter.seat.as_ref().is_none_or(|wanted| seat == wanted);
    by_host && by_seat
}

fn filter_results(
    view: &View,
    filter: &Filter,
    hosts: Vec<Value>,
    notes: Vec<Value>,
) -> (Vec<Value>, Vec<Value>) {
    let keep =
        |note: &Value| seat_of(&note["seat"]).is_some_and(|seat| matches_seat(view, filter, &seat));
    let notes: Vec<Value> = notes.into_iter().filter(keep).collect();
    let note_hosts: BTreeSet<String> = notes
        .iter()
        .filter_map(|note| {
            let seat = seat_of(&note["seat"])?;
            view.host_of(&seat).map(str::to_owned)
        })
        .collect();
    let active_hosts: BTreeSet<String> = view
        .seats
        .iter()
        .filter_map(|(name, (value, _))| {
            if is_over(value) || (!value["turn"].is_object() && asks(value).next().is_none()) {
                return None;
            }
            let seat = seat::parts(name).ok()?;
            if !matches_seat(view, filter, &seat) {
                return None;
            }
            view.host_of(&seat).map(str::to_owned)
        })
        .collect();
    let topic_host = filter
        .seat
        .as_ref()
        .filter(|seat| matches!(seat, Seat::Topic { .. }))
        .and_then(|seat| {
            let key = seat::key(seat).ok()?;
            let (doc, _) = view.seats.get(&key)?;
            if is_over(doc) {
                return None;
            }
            view.host_of(seat)
        });
    let hosts: Vec<Value> = hosts
        .into_iter()
        .filter_map(|mut host| {
            let name = host["host"].as_str().unwrap_or_default().to_owned();
            if filter.host.as_deref().is_some_and(|want| name != want) {
                return None;
            }
            if let Some(wanted) = &filter.seat {
                if let Some(seats) = host["seats"].as_array_mut() {
                    seats.retain(|row| seat_of(&row["seat"]).as_ref() == Some(wanted));
                }
                let has_seat = !list(&host, "seats").is_empty();
                let has_note = note_hosts.contains(&name);
                let serves_topic = topic_host == Some(name.as_str());
                if !has_seat && !has_note && !serves_topic {
                    return None;
                }
            }
            if filter.waiting {
                let away = view.away(&name).is_some();
                let has_note = note_hosts.contains(&name);
                let has_active = active_hosts.contains(&name);
                let non_idle = list(&host, "seats")
                    .iter()
                    .any(|row| row["state"].as_str() != Some("idle"));
                if !away && !has_note && !has_active && !non_idle {
                    return None;
                }
            }
            Some(host)
        })
        .collect();
    (hosts, notes)
}

/// Read the hub, and say what stands there.
pub(super) async fn look(
    hub: &Arc<dyn Hub>,
    contracts: Contracts,
    filter: &Filter,
    host: Option<&str>,
) -> Result<Done> {
    let bus = Bus {
        hub: hub.clone(),
        contracts: Arc::new(Mutex::new(contracts)),
        publications: Default::default(),
        bound: Default::default(),
        senders: Senders::built().map_err(anyhow::Error::msg)?,
        link: None,
    };
    let mut history = History::default();
    let wanted = filter.seat.as_ref();
    let tail = hub.events_tail().await?.seq;
    feed::pages(&**hub, &FEED.map(String::from), 0, tail, |page| {
        for (first, last) in page.gaps {
            history.gone += last - first + 1;
        }
        for event in page.events {
            history.add(event);
        }
    })
    .await?;
    // A move is durable before its event. Resolve destinations first,
    // then fetch messages only for the selection and its dependencies.
    let mut open = Vec::new();
    let notes = std::mem::take(&mut history.notes);
    let rules = hub
        .doc_get(RULES)
        .await?
        .map_or(Value::Null, |doc| doc.value);
    let ahead = host
        .filter(|_| bus.check("doc.rules.v2", &rules).is_ok())
        .and_then(|host| {
            tuning::number(
                &rules["bridge"]["document_reads"][host],
                "document_reads",
                1024,
            )
            .ok()
            .flatten()
        })
        .map_or(DOC_READS, |count| count as usize);
    replies::snapshot(&bus, ahead);
    let mut reads = futures::stream::iter(notes.into_values())
        .map(|note| Open::read(&bus, note))
        .buffered(ahead);
    while let Some(result) = reads.next().await {
        open.extend(result?);
    }
    let uncertain = open.iter().filter(|o| o.unread).count();
    let mut view = View::read(&bus, wanted, &mut history, &open, rules, ahead).await?;
    let hosts = view.hosts()?;
    open.retain(|o| {
        wanted.is_none_or(|seat| seat == &o.seat)
            || view
                .seats
                .keys()
                .any(|name| ways::ours(name, &json!(o.seat)))
    });
    for note in &mut open {
        note.msg = hub.fetch(&note.note.id).await?;
        if matches!(wanted, Some(Seat::Control { .. })) && wanted == Some(&note.seat) {
            let by = note.by(&view.rules)?;
            if !view.seats.contains_key(&by)
                && let Some(doc) = hub.doc_get(&seat::document(&by)).await?
            {
                view.seats.insert(by, (doc.value, doc.created));
            }
        }
    }
    view.answer(&bus, &open).await?;
    let rows = open
        .into_iter()
        .filter(|o| wanted.is_none_or(|seat| seat == &o.seat))
        .map(|open| note_row(&view, open));
    let notes = rows.collect::<Result<Vec<_>>>()?;
    let (hosts, notes) = filter_results(&view, filter, hosts, notes);
    let mut text = text(&view, &hosts, &notes, history.gone, filter);
    if uncertain > 0 {
        text.push_str(&format!("\nUnreadable note documents ({uncertain}). Destinations follow the last event and moves may be missing."));
    }
    Ok(Done::new(json!({"hosts":hosts,"notes":notes}), text))
}

fn name_of(seat: &Value) -> String {
    let name = seat_of(seat).and_then(|seat| seat::key(&seat).ok());
    name.unwrap_or_else(|| seat.to_string())
}

/// The same for a person, with the command that ends each wait.
fn text(view: &View, hosts: &[Value], notes: &[Value], gone: u64, filter: &Filter) -> String {
    let mut lines = Vec::new();
    for host in hosts {
        let name = host["host"].as_str().unwrap_or_default();
        lines.push(match view.away(name) {
            Some(since) => format!("{name}: its bridge is away ({since})"),
            None => format!("{name}: its bridge runs"),
        });
        for seat in list(host, "seats") {
            let state = seat["state"].as_str().unwrap_or_default();
            let mut line = format!("  {} {state}", name_of(&seat["seat"]));
            if let (Some(model), Some(account)) = (seat["model"].as_str(), seat["account"].as_str())
            {
                line += &format!(" {model}@{account}");
            }
            if let Some(turn) = seat["turn"]["id"].as_str() {
                line += &format!(", turn {turn}");
            }
            if let Some(reason) = seat["held"]["reason"].as_str() {
                line += &format!(", {reason}");
            }
            lines.push(line);
        }
    }
    for (name, (value, _)) in &view.places {
        lines.extend(view.placed(name, value, filter));
    }
    for (name, (value, _)) in view.seats.iter().filter(|(_, (value, _))| !is_over(value)) {
        if !seat::parts(name).is_ok_and(|seat| matches_seat(view, filter, &seat)) {
            continue;
        }
        for ask in asks(value) {
            let task = dispatch::ask_task(value, ask);
            lines.push(view.waits_for(name, ask, &task, None));
        }
    }
    for note in notes {
        let id = note["note"].as_str().unwrap_or_default();
        let at = match note["revision"].as_u64() {
            Some(at) => format!(" --at {at}"),
            None if view.unknown_revisions.contains(id) => String::new(),
            None => " --at none".into(),
        };
        lines.push(format!(
            "note {id}{at} for {}, {}: {}",
            name_of(&note["seat"]),
            note["waits"].as_str().unwrap_or_default(),
            note["text"].as_str().unwrap_or_default()
        ));
    }
    if notes.is_empty() {
        lines.push("no note that a bridge took waits".into());
    }
    lines.push("Not listed: a note that no bridge has taken yet.".into());
    if gone > 0 {
        lines.push(format!(
            "Not listed either: a note taken in an event that {EVENTS} holds no longer ({gone} \
             places)."
        ));
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::{Clock, testing::player::Player};
    use scripted::{Reads, Scripted, TURN};

    fn worker(role: &str, issue: u64) -> Value {
        json!({"kind":"worker","role":role,"repo":"demo","issue":issue})
    }

    fn task(issue: u64) -> Value {
        json!({"repo":"demo","issue":issue})
    }

    struct Rig {
        p: Player,
        contracts: Contracts,
        bridge: kit::hub::memory::MemoryClient,
    }

    impl Rig {
        async fn new() -> Self {
            let p = Player::new(&["../../contracts".into()]).unwrap();
            let bridge = p.hub.connect("bridge.one");
            let contracts = Contracts::open(&["../../contracts".into()]).unwrap();
            let rig = Self {
                p,
                contracts,
                bridge,
            };
            let rules = json!({"accounts":{"login":{"host":"one","runtime":"codex"}},
                "models":{"model-a":{"family":"gpt"}},
                "seat":[{"name":"desk","role":"designer"}]});
            let hub = rig.p.connect("rules");
            hub.doc_create(RULES, rules).await.unwrap();
            rig
        }

        async fn doc(&self, name: &str, value: Value) -> u64 {
            self.bridge.doc_create(name, value).await.unwrap().0
        }

        /// The bridge of `host` gave a sign now.
        async fn alive(&self, host: &str) {
            let at = utc_stamp(self.p.clock.now());
            let sign = json!({"unit":"bridge","host":host,"version":"1","id":"i","started_at":at,
                "at":at,"every_s":30});
            self.doc(&format!("doc.bridge.alive.{host}"), sign).await;
        }

        /// The worker `role` of demo#`issue`, bound to `host`.
        async fn bound(&self, role: &str, issue: u64, host: &str, more: Value) {
            let mut value = json!({"seat":worker(role, issue),"repo":"demo","issue":issue,
                "bindings":[{"number":1,"host":host,"account":"login","model":"model-a",
                    "level":"task-only","proven":true}]});
            merge(&mut value, more);
            let name = format!("{}worker.{role}.demo.{issue}", seat::SEATS);
            self.doc(&name, value).await;
        }

        async fn state(&self, body: Value) {
            let event = Draft::new("evt.bridge.note", body);
            self.bridge.publish(event).await.unwrap();
        }

        async fn taken(&self, id: &str, seat: &Value) {
            let mut body = json!({"note":id,"seat":seat,"kind":"note.build",
                "sender":"builder.build-a","state":"taken"});
            if seat["issue"].is_u64() {
                body["task"] = task(seat["issue"].as_u64().unwrap());
            }
            self.state(body).await;
        }

        async fn look(&mut self) -> Done {
            self.look_args(&[]).await
        }

        async fn look_at(&self, hub: Arc<dyn Hub>) -> Done {
            self.look_by(hub, &Filter::parse(&[]).unwrap()).await
        }

        async fn look_by(&self, hub: Arc<dyn Hub>, filter: &Filter) -> Done {
            self.try_look(hub, filter, None).await.unwrap()
        }

        async fn try_look(
            &self,
            hub: Arc<dyn Hub>,
            filter: &Filter,
            host: Option<&str>,
        ) -> Result<Done> {
            let contracts = Contracts::open(&["../../contracts".into()]).unwrap();
            look(&hub, contracts, filter, host).await
        }

        async fn look_args(&mut self, args: &[&str]) -> Done {
            let filter = Filter::parse(args).unwrap();
            let hub = self.p.connect("operator");
            let done = self.look_by(hub, &filter).await;
            let mut argv: Vec<&str> = args.to_vec();
            argv.push("--json");
            let record = json!({"args":argv,"exit":0,"result":done.value});
            let wrong = self.contracts.check_value("cmd.bridge.status.v2", &record);
            assert!(wrong.is_empty(), "{wrong:?}: {record}");
            done
        }
    }

    fn note<'a>(done: &'a Done, id: &str) -> &'a Value {
        let notes = list(&done.value, "notes");
        notes.iter().find(|n| n["note"] == id).expect(id)
    }

    #[tokio::test(start_paused = true)]
    async fn worker_status_uses_the_in_force_bindings_effort() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let name = "doc.bridge.seat.worker.review.demo.12";
        let mut worker = json!({"seat":worker("review", 12),"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":"one","account":"login","model":"model-a",
                "effort":"high","level":"task-only","proven":true}]});
        let revision = rig.doc(name, worker.clone()).await;
        let status = rig.look().await;
        assert_eq!(status.value["hosts"][0]["seats"][0]["effort"], "high");

        let idle = json!({"host":"one","seat":worker["seat"],"role":"reviewer",
            "task":task(12),"state":"idle","effort":"high"});
        rig.bridge
            .publish(Draft::new("evt.bridge.seat", idle))
            .await
            .unwrap();
        worker["bindings"].as_array_mut().unwrap().push(json!({
            "number":2,"host":"one","account":"login","model":"model-a",
            "level":"task-only","proven":true
        }));
        rig.bridge
            .doc_update(name, worker, Revision(revision))
            .await
            .unwrap();
        let status = rig.look().await;
        let seat = &status.value["hosts"][0]["seats"][0];
        assert_eq!(seat["binding"], 2);
        assert!(seat.get("effort").is_none());
    }

    /// A standing role is shown with its place and why it is there. While it waits for room
    /// its note says so, and no `deliver` is offered: it would start nothing.
    #[tokio::test(start_paused = true)]
    async fn a_standing_role_is_shown_with_its_place_and_its_wait() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let desk = json!({"kind":"control","name":"desk"});
        rig.doc(
            "doc.bridge.seat.control.desk",
            json!({"seat":desk,"serving":"one","asks":[]}),
        )
        .await;
        full_place(&rig).await;
        let held = json!({"host":"one","seat":desk,"role":"designer","state":"held",
            "held":{"reason":"no place has room","queued":1}});
        let held = Draft::new("evt.bridge.seat", held);
        rig.bridge.publish(held).await.unwrap();
        rig.taken("waits", &desk).await;
        let done = rig.look().await;
        let line = "desk serves at place 3: model-a@login (high) on one since \
                    20261219T110000Z, spent: other: 5h is spent; no place has room: both are \
                    spent; first model-b@other at 20261219T160000Z\n";
        assert!(done.text.contains(line), "{}", done.text);
        let note = note(&done, "waits");
        assert_eq!(note["waits"], "held");
        let why = note["text"].as_str().unwrap();
        assert!(
            why.contains("goes on by itself: no place has room"),
            "{why}"
        );
        assert!(!why.contains("override deliver"), "{why}");
        for (args, shown) in [(["--host", "one"], true), (["--host", "two"], false)] {
            let done = rig.look_args(&args).await;
            assert_eq!(done.text.contains("desk serves at"), shown, "{args:?}");
        }
    }

    async fn full_place(rig: &Rig) {
        let place = json!({"seat":"desk","role":"designer","number":3,
            "place":{"account":"login","model":"model-a","effort":"high","host":"one"},
            "cause":"spent","reason":"other: 5h is spent","since":"20261219T110000Z","rules":1,
            "wait":1,"waits":{"since":"20261219T113000Z","reason":"both are spent",
                "first":{"account":"other","model":"model-b","until":"20261219T160000Z"}}});
        let coordinator = rig.p.connect("coordinator");
        let name = "doc.coordinator.place.desk";
        coordinator.doc_create(name, place).await.unwrap();
    }

    fn placed(seat: &str, number: u64, host: &str) -> Value {
        json!({"seat":seat,"role":"designer","number":number,
            "place":{"account":"login","model":"model-a","host":host},"cause":"start",
            "reason":"the row's own place","since":"20261219T110000Z","rules":1})
    }

    /// A document that is not gone by is no place: another seat's value under the desk's key,
    /// and a number that its bridge refused. Neither is taken for what another seat does, and
    /// no `deliver` is offered for it.
    #[tokio::test(start_paused = true)]
    async fn a_place_document_that_is_not_gone_by_is_told_apart() {
        for (bad, why) in [
            (placed("other", 9, "two"), "is of another seat"),
            (json!({"seat":"desk"}), "is not by its contract"),
            (placed("desk", 1, "two"), "has the number 1 after 2"),
        ] {
            let mut rig = Rig::new().await;
            rig.alive("one").await;
            rig.alive("two").await;
            let desk = rig.desk(json!([])).await;
            let coordinator = rig.p.connect("coordinator");
            for (name, value) in [("desk", bad), ("other", placed("other", 1, "one"))] {
                let name = format!("{}{name}", place::PLACES);
                coordinator.doc_create(&name, value).await.unwrap();
            }
            let reason = format!("its place document {why}");
            rig.held(desk.clone(), json!({"reason":reason,"queued":1}))
                .await;
            rig.taken("waits", &desk).await;
            let done = rig.look().await;
            let line = format!("desk starts no turn, and stays where it was: {reason}\n");
            assert!(done.text.contains(&line), "{}", done.text);
            let other = "other is to serve at place 1: model-a@login on one since";
            assert!(done.text.contains(other), "{}", done.text);
            assert!(done.text.contains("No bridge has it yet"), "{}", done.text);
            let text = text_of(&done, "waits");
            assert!(text.contains(&reason), "{text}");
            assert!(!text.contains("override deliver"), "{text}");
            assert_eq!(note(&done, "waits")["waits"], "held");
        }
    }

    /// The desk is on its way: the host that has it still, and then one whose bridge is away.
    #[tokio::test(start_paused = true)]
    async fn a_role_that_is_not_there_yet_is_not_said_to_serve() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        rig.desk(json!([])).await;
        let coordinator = rig.p.connect("coordinator");
        let name = format!("{}desk", place::PLACES);
        coordinator
            .doc_create(&name, placed("desk", 2, "two"))
            .await
            .unwrap();
        let done = rig.look().await;
        assert!(done.text.contains("desk is to serve at"), "{}", done.text);
        assert!(done.text.contains("is away"), "{}", done.text);
        rig.alive("two").await;
        for args in [vec![], vec!["--host", "one"], vec!["--host", "two"]] {
            let done = rig.look_args(&args).await;
            assert!(done.text.contains("desk is to serve at"), "{}", done.text);
            assert!(done.text.contains("one still has it"), "{}", done.text);
        }
    }

    /// On one host the desk goes to another model. Its turn from before runs on, or its end is
    /// not on record: the place is of the next turn until then.
    #[tokio::test(start_paused = true)]
    async fn a_place_on_the_same_host_is_the_next_one_until_the_turn_before_has_ended() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let desk = rig.desk(json!([])).await;
        let coordinator = rig.p.connect("coordinator");
        let name = format!("{}desk", place::PLACES);
        let place = placed("desk", 2, "one");
        coordinator.doc_create(&name, place).await.unwrap();
        let busy = |model: &str| {
            let turn = json!({"id":TURN,"started_at":"20261219T120000Z"});
            let body = json!({"host":"one","seat":desk,"role":"designer","state":"busy",
                "account":"login","model":model,"turn":turn});
            Draft::new("evt.bridge.seat", body)
        };
        rig.bridge.publish(busy("model-b")).await.unwrap();
        let done = rig.look().await;
        let next = "desk is to serve next at place 2: model-a@login on one";
        assert!(done.text.contains(next), "{}", done.text);
        let runs = "Its turn at model-b@login runs";
        assert!(done.text.contains(runs), "{}", done.text);
        let reason = "its place before has no end on record of turn T";
        let held = json!({"reason":reason,"queued":0});
        rig.held(desk.clone(), held).await;
        let done = rig.look_args(&["--waiting"]).await;
        assert!(done.text.contains(next), "{}", done.text);
        assert!(done.text.contains(reason), "{}", done.text);
        rig.bridge.publish(busy("model-a")).await.unwrap();
        let done = rig.look().await;
        assert!(done.text.contains("desk serves at"), "{}", done.text);
    }

    /// The tick would not start them either while the role has no place.
    #[tokio::test(start_paused = true)]
    async fn a_workers_lines_name_the_place_that_they_wait_for_before_the_tick() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let desk = rig.desk(json!([])).await;
        rig.lines(&desk, &["lines"]).await;
        let done = rig.look().await;
        assert_eq!(note(&done, "lines")["waits"], "tick");
        // A turn from before the last move has no end on record.
        let reason = "its place before has no end on record of turn T";
        rig.held(desk.clone(), json!({"reason":reason,"queued":0}))
            .await;
        let done = rig.look().await;
        assert_eq!(note(&done, "lines")["waits"], "held");
        let text = text_of(&done, "lines");
        assert!(text.contains(reason), "{text}");
        assert!(!text.contains("override deliver"), "{text}");
        let mut full = placed("desk", 1, "one");
        full["wait"] = json!(1);
        full["waits"] = json!({"since":"20261219T113000Z","reason":"both are spent",
            "first":{"account":"login","model":"model-a"}});
        let coordinator = rig.p.connect("coordinator");
        let name = format!("{}desk", place::PLACES);
        coordinator.doc_create(&name, full).await.unwrap();
        let done = rig.look().await;
        assert_eq!(note(&done, "lines")["waits"], "held");
        let text = text_of(&done, "lines");
        assert!(text.contains("both are spent"), "{text}");
        assert!(!text.contains("override deliver"), "{text}");
    }

    /// The bridge of host two gave its last sign an hour ago. Its worker's note is listed
    /// with the revision that a drop takes, and one that was moved is with its next seat.
    #[tokio::test(start_paused = true)]
    async fn the_notes_of_a_seat_whose_bridge_is_away_are_listed_with_the_way_past_them() {
        let mut rig = Rig::new().await;
        rig.alive("two").await;
        // The bridge of host one runs, and its load is an hour old.
        let load = json!({"host":"one","at":utc_stamp(rig.p.clock.now()),"every_s":30,
            "now":{"disk_total_bytes":9_000_000_000_u64,"disk_used_bytes":1_000_000_000}});
        rig.doc("doc.bridge.load.one", load).await;
        rig.p.clock.advance(chrono::Duration::hours(1));
        rig.alive("one").await;
        let (away, unbound) = (worker("impl", 12), worker("impl", 14));
        rig.bound("impl", 12, "two", json!({})).await;
        for id in ["none", "over", "ran"] {
            rig.taken(id, &away).await;
        }
        rig.state(json!({"note":"ran","seat":away,"state":"ended","end":"turn","turn":TURN}))
            .await;
        // Its event is still to come.
        let end = json!({"kind":"drop","request":"r"});
        rig.doc(
            "doc.bridge.note.over",
            json!({"note":"over","seat":away,"end":end}),
        )
        .await;
        rig.taken("moved", &away).await;
        rig.state(
            json!({"note":"moved","seat":away,"state":"ended","end":"move",
            "moved_to":unbound,"kind":"note.build","sender":"builder.build-a"}),
        )
        .await;
        let doc = json!({"note":"moved","seat":unbound});
        let at = rig.doc("doc.bridge.note.moved", doc).await;
        // The close of a task has begun with this one, and its desk is served nowhere.
        let desk = json!({"kind":"control","name":"desk"});
        rig.taken("closure", &desk).await;
        let doc = json!({"note":"closure","seat":desk,"closes":true});
        rig.doc("doc.bridge.note.closure", doc).await;

        let done = rig.look().await;
        assert_eq!(list(&done.value, "notes").len(), 3, "{}", done.value);
        let text = text_of(&done, "closure");
        assert!(
            text.contains("no bridge serves desk: serve it again"),
            "{text}"
        );
        assert!(!text.contains("override drop"), "{text}");
        let none = note(&done, "none");
        assert_eq!(none["waits"], "away");
        assert_eq!(none["revision"], Value::Null);
        assert_eq!(none["kind"], "build");
        let text = none["text"].as_str().unwrap();
        let drop = "`hgl-ai bridge override drop none --at none --reason REASON`";
        assert!(
            text.contains("bridge of two is away") && text.contains(drop),
            "{text}"
        );
        let moved = note(&done, "moved");
        assert_eq!(moved["waits"], "unbound");
        assert_eq!(moved["seat"], unbound);
        assert_eq!(moved["revision"], at);
        let hosts = list(&done.value, "hosts");
        assert_eq!(hosts.len(), 2);
        assert!(hosts[0].get("down_since").is_none());
        assert_eq!(hosts[0]["free_measured"], false);
        assert_eq!(hosts[0]["work_root_free_gb"], 0);
        assert_eq!(hosts[1]["down_since"], hosts[1]["updated_at"]);
        assert_eq!(hosts[1]["seats"][0]["account"], "login");
        assert!(done.text.contains("note none --at none"), "{}", done.text);
    }

    /// A sign lasts for as many of its intervals as it states, and for 3 where it states none.
    #[tokio::test(start_paused = true)]
    async fn a_host_is_away_after_as_many_intervals_as_its_sign_states() {
        let mut rig = Rig::new().await;
        rig.alive("absent").await;
        let at = utc_stamp(rig.p.clock.now());
        let sign = json!({"unit":"bridge","host":"alive","version":"1","id":"i","started_at":at,
            "at":at,"every_s":30,"silent_after":5});
        rig.doc("doc.bridge.alive.alive", sign).await;
        let now = json!({"disk_total_bytes":9_000_000_000_u64,"disk_used_bytes":1_000_000_000});
        for (host, more) in [
            ("absent", json!({})),
            ("alive", json!({"silent_after":4})),
            ("load", json!({"silent_after":5})),
        ] {
            let mut load = json!({"host":host,"at":at,"every_s":30,"now":now});
            merge(&mut load, more);
            rig.doc(&format!("doc.bridge.load.{host}"), load).await;
        }
        // By host: whether it is there, and whether the figures of its load still count.
        let mut after = 0;
        for (seconds, rows) in [
            (90, [(true, true), (true, true), (true, true)]),
            (91, [(false, false), (true, true), (true, true)]),
            (121, [(false, false), (true, false), (true, true)]),
            (150, [(false, false), (true, false), (true, true)]),
            (151, [(false, false), (false, false), (false, false)]),
        ] {
            let step = chrono::Duration::seconds(seconds - after);
            rig.p.clock.advance(step);
            after = seconds;
            let done = rig.look().await;
            let hosts = list(&done.value, "hosts").iter();
            let is = hosts.map(|h| (h.get("down_since").is_none(), h["free_measured"] == true));
            assert_eq!(is.collect::<Vec<_>>(), rows, "{seconds}");
        }
    }

    /// Each note says what keeps it, and names the command that ends that.
    #[tokio::test(start_paused = true)]
    async fn a_note_names_the_turn_the_wait_or_the_hold_that_keeps_it() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let turn = json!({"id":TURN,"started_at":"20261219T120000Z","notes":[],"end_id":"e"});
        let asks = json!([{"id":"a-1","kind":"build"}]);
        rig.bound("impl", 12, "one", json!({ "asks": asks })).await;
        rig.bound("review", 13, "one", json!({ "turn": turn }))
            .await;
        rig.bound("impl", 13, "one", json!({})).await;
        rig.bound("impl", 14, "one", json!({})).await;
        let desk = json!({"kind":"control","name":"desk"});
        let asks = json!([{"id":"a-2","kind":"test","task":task(15)}]);
        let doc = json!({"seat":desk,"serving":"one","asks":asks});
        rig.doc("doc.bridge.seat.control.desk", doc).await;
        let hold = json!({"id":7,"rules":3,"reason":"maintenance","queued":1});
        rig.held(worker("impl", 14), hold).await;
        // The desk's wait keeps the tree of demo#15 from its worker.
        rig.bound("impl", 15, "one", json!({})).await;
        // So does that of a topic whose desk moved here since its last note.
        rig.bound("impl", 17, "one", json!({})).await;
        let doc = json!({"seat":{"kind":"topic","name":"desk","repo":"demo","issue":17},
            "repo":"demo","issue":17,"asks":[{"id":"a-4","kind":"test"}],
            "bindings":[{"number":1,"host":"two","account":"login","model":"model-a"}]});
        rig.doc("doc.bridge.seat.topic.desk.demo.17", doc).await;
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":15});
        for (id, seat) in [
            ("wait", worker("impl", 12)),
            ("busy", worker("review", 13)),
            ("tree", worker("impl", 13)),
            ("held", worker("impl", 14)),
            ("topic", topic),
            ("desks", worker("impl", 15)),
            ("topics", worker("impl", 17)),
        ] {
            rig.taken(id, &seat).await;
        }

        let done = rig.look().await;
        for (id, waits, part) in [
            (
                "wait",
                "wait",
                "bridge end wait worker.impl.demo.12 a-1 --reason",
            ),
            ("busy", "busy", TURN),
            ("tree", "tree", "worker.review.demo.13 runs turn"),
            ("held", "held", "`hgl-ai hold clear 7`"),
            ("desks", "tree", "end wait desk a-2 --task demo#15 --reason"),
            ("topics", "tree", "end wait topic.desk.demo.17 a-4 --reason"),
            ("topic", "wait", "end wait desk a-2 --task demo#15 --reason"),
        ] {
            let row = note(&done, id);
            assert_eq!(row["waits"], waits, "{row}");
            assert!(row["text"].as_str().unwrap().contains(part), "{row}");
        }
        assert_eq!(note(&done, "topic")["ask"], "a-2");
        for id in ["tree", "desks", "topics", "topic"] {
            let row = note(&done, id);
            let key = name_of(&row["seat"]);
            let single = rig.look_args(&["--seat", &key]).await;
            assert_eq!(note(&single, id), row);
        }
        let seats = list(&done.value["hosts"][0], "seats");
        let states: Vec<_> = seats
            .iter()
            .map(|s| (name_of(&s["seat"]), s["state"].as_str().unwrap()))
            .collect();
        let states: Vec<_> = states.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        assert_eq!(
            states,
            [
                ("desk", "waiting"),
                ("worker.impl.demo.12", "waiting"),
                ("worker.impl.demo.13", "idle"),
                ("worker.impl.demo.14", "held"),
                ("worker.impl.demo.15", "idle"),
                ("worker.impl.demo.17", "idle"),
                ("worker.review.demo.13", "busy"),
            ]
        );
    }

    const BUILD: &str = "20261217-000000-000001";

    impl Rig {
        /// `seat` states `held`, and the rules have the hold that it names.
        async fn held(&self, seat: Value, held: Value) {
            if held["id"].is_u64() {
                let covers = json!({"kind":"seat","seat":seat});
                self.holds(json!([{"id":held["id"],"reason":held["reason"],"covers":covers}]))
                    .await;
            }
            let role = ["designer", "implementor"][usize::from(seat["kind"] == "worker")];
            let mut body = json!({"host":"one","seat":seat,"role":role,"state":"held"});
            body["held"] = held;
            let event = Draft::new("evt.bridge.seat", body);
            self.bridge.publish(event).await.unwrap();
        }

        /// A note of `sender` about demo#`issue` waits at `seat`.
        async fn sent(&self, sender: &str, seat: Value, id: &str, about: Value, note: Draft) {
            let note = note.id(id).about(serde_json::from_value(about).unwrap());
            let to = seat_of(&seat).unwrap();
            let hub = self.p.hub.connect(sender);
            hub.send_note_to(&to, note).await.unwrap();
            self.taken(id, &seat).await;
        }

        /// The builder's note `id` to `seat` says what `summary` does.
        async fn replied(&self, seat: &Value, ask: &str, id: &str, summary: Value) {
            let mut about = task(seat["issue"].as_u64().unwrap());
            about["ask"] = json!(ask);
            let note = Draft::new("note.build", summary);
            self.sent("builder.build-a", seat.clone(), id, about, note)
                .await;
        }

        async fn recorded(&self, record: Value) {
            let name = format!("doc.builder.build.{}", record["id"].as_str().unwrap());
            let builder = self.p.hub.connect("builder.build-a");
            builder.doc_create(&name, record).await.unwrap();
        }

        /// The rules have these holds, and no other.
        async fn holds(&self, holds: Value) {
            let hub = self.p.connect("rules");
            let live = hub.doc_get(RULES).await.unwrap().unwrap();
            let mut rules = live.value;
            rules["dispatch_hold"] = json!({ "holds": holds });
            hub.doc_update(RULES, rules, live.revision).await.unwrap();
        }

        async fn desk(&self, asks: Value) -> Value {
            let desk = json!({"kind":"control","name":"desk"});
            let doc = json!({"seat":desk,"serving":"one","asks":asks});
            self.doc("doc.bridge.seat.control.desk", doc).await;
            desk
        }

        /// The workers' lines `ids` wait at `desk` for the next tick, whose time it gives.
        async fn lines(&self, desk: &Value, ids: &[&str]) -> String {
            let hub = self.p.connect("rules");
            let live = hub.doc_get(RULES).await.unwrap().unwrap();
            let mut rules = live.value;
            rules["schedules"]["distil"]["spec"]["schedule"] =
                json!({"every":{"period":86400,"offset":7200}});
            let due = cadence::next(&rules, "distil", self.p.clock.now()).unwrap();
            hub.doc_update(RULES, rules, live.revision).await.unwrap();
            for id in ids {
                let note = Draft::new("note.distil", json!({})).id(*id);
                self.bridge.send_note("desk", note).await.unwrap();
                let taken = json!({"note":id,"seat":desk,"kind":"note.distil",
                    "sender":"bridge.one","state":"taken"});
                self.state(taken).await;
            }
            utc_stamp(due)
        }

        /// The desk's topic of demo#`issue`.
        async fn topic(&self, issue: u64, asks: Value) -> Value {
            let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":issue});
            let doc = json!({"seat":topic,"repo":"demo","issue":issue,"asks":asks,
                "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}]});
            let name = format!("doc.bridge.seat.topic.desk.demo.{issue}");
            self.doc(&name, doc).await;
            topic
        }
    }

    fn text_of<'a>(done: &'a Done, id: &str) -> &'a str {
        note(done, id)["text"].as_str().unwrap()
    }

    /// The reply of the held worker of demo#16 is proven: nothing advises to end its wait.
    /// That of demo#18 has no record of its own, so the wait stays, and the way to end it is
    /// named.
    #[tokio::test(start_paused = true)]
    async fn only_a_reply_that_the_records_prove_takes_the_place_of_ending_a_wait() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let seat = worker("impl", 16);
        let (row, summary, record) = scripted::build(&seat, "a-3", BUILD);
        rig.bound("impl", 16, "one", json!({ "asks": [row] })).await;
        rig.replied(&seat, "a-3", "reply", summary).await;
        rig.recorded(record).await;
        let unread = json!({"reason":passed::UNREAD,"queued":1});
        rig.held(worker("impl", 16), unread).await;
        rig.taken("behind", &worker("impl", 16)).await;
        let seat = worker("impl", 18);
        let (row, summary, _) = scripted::build(&seat, "a-5", BUILD);
        rig.bound("impl", 18, "one", json!({ "asks": [row] })).await;
        rig.replied(&seat, "a-5", "unproven", summary).await;

        let done = rig.look().await;
        assert_eq!(note(&done, "reply")["waits"], "held");
        assert!(text_of(&done, "reply").contains("Correct them with `hgl-ai rules`"));
        assert_eq!(note(&done, "behind")["ask"], "a-3");
        assert!(text_of(&done, "behind").contains("which note reply ends"));
        let end = "`hgl-ai bridge end wait worker.impl.demo.16";
        assert!(!done.text.contains(end), "{}", done.text);

        assert_eq!(note(&done, "unproven")["waits"], "wait");
        assert_eq!(note(&done, "unproven")["ask"], "a-5");
        let text = text_of(&done, "unproven");
        let end = "`hgl-ai bridge end wait worker.impl.demo.18 a-5 --reason REASON`";
        assert!(text.contains("do not prove"), "{text}");
        assert!(text.contains(end), "{text}");
    }

    /// The reviewer of demo#12 has its closure and the implementor has none, whose wait goes
    /// on. The desk has that of demo#19 under a hold, and keeps the tree until it takes it.
    #[tokio::test(start_paused = true)]
    async fn a_closure_ends_the_waits_of_the_seat_that_takes_it_alone() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let asks = json!([{"id":"a-1","kind":"build"}]);
        rig.bound("impl", 12, "one", json!({ "asks": asks })).await;
        rig.bound("review", 12, "one", json!({})).await;
        rig.bound("impl", 19, "one", json!({})).await;
        let desk = rig
            .desk(json!([{"id":"a-6","kind":"test","task":task(19)}]))
            .await;
        let hold = json!({"id":9,"rules":3,"reason":"maintenance","queued":1});
        rig.held(desk.clone(), hold).await;
        let closed = || Draft::new("note.closed", json!({}));
        let review = worker("review", 12);
        rig.sent("coordinator", review, "ours", task(12), closed())
            .await;
        rig.sent("coordinator", desk, "desks", task(19), closed())
            .await;
        rig.taken("wait", &worker("impl", 12)).await;
        rig.taken("tree", &worker("impl", 19)).await;

        let done = rig.look().await;
        let end = "`hgl-ai bridge end wait worker.impl.demo.12 a-1 --reason REASON`";
        assert!(text_of(&done, "wait").contains(end), "{}", done.text);
        assert_eq!(note(&done, "tree")["waits"], "tree");
        let text = text_of(&done, "tree");
        for part in [
            "desk waits for its test a-6, which note desks ends",
            "`hgl-ai hold clear 9`",
            "`hgl-ai bridge override deliver desks --at none --reason REASON`",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!done.text.contains("end wait desk"), "{}", done.text);
        assert_eq!(note(&done, "desks")["waits"], "held");
    }

    /// A hold of one topic keeps its reply, and the desk states no hold. The worker's note
    /// waits for the tree, and is told what lets the reply go.
    #[tokio::test(start_paused = true)]
    async fn a_topics_own_hold_is_named_where_its_reply_keeps_the_tree() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        rig.desk(json!([])).await;
        let seat = json!({"kind":"topic","name":"desk","repo":"demo","issue":21});
        let (row, summary, record) = scripted::build(&seat, "a-7", BUILD);
        rig.topic(21, json!([row])).await;
        rig.replied(&seat, "a-7", "reply", summary).await;
        rig.recorded(record).await;
        rig.bound("impl", 21, "one", json!({})).await;
        rig.taken("tree", &worker("impl", 21)).await;
        let covers = json!({"kind":"seat","seat":seat});
        rig.holds(json!([{"id":11,"reason":"maintenance","covers":covers}]))
            .await;

        let done = rig.look().await;
        assert_eq!(note(&done, "tree")["waits"], "tree");
        assert_eq!(note(&done, "reply")["waits"], "held");
        let deliver = "`hgl-ai bridge override deliver reply --at none --reason REASON`";
        let selected = rig.look_args(&["--seat", "worker.impl.demo.21"]).await;
        assert_eq!(note(&selected, "tree"), note(&done, "tree"));
        for id in ["tree", "reply"] {
            let text = text_of(&done, id);
            assert!(text.contains("`hgl-ai hold clear 11`"), "{text}");
            assert!(text.contains(deliver), "{text}");
        }
        full_place(&rig).await;
        let done = rig.look().await;
        let selected = rig.look_args(&["--seat", "worker.impl.demo.21"]).await;
        assert!(text_of(&done, "tree").contains("a place of it needs room"));
        assert_eq!(note(&selected, "tree"), note(&done, "tree"));
    }

    /// The desk has an older ask of the task. The topic's reply passes it, and another note
    /// to the desk about the task waits for both.
    #[tokio::test(start_paused = true)]
    async fn a_topics_reply_does_not_wait_for_an_ask_of_its_desk() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let old = json!([{"id":"a-8","kind":"test","task":task(22)}]);
        let desk = rig.desk(old).await;
        let seat = json!({"kind":"topic","name":"desk","repo":"demo","issue":22});
        let (row, summary, record) = scripted::build(&seat, "a-9", BUILD);
        rig.topic(22, json!([row])).await;
        rig.replied(&seat, "a-9", "reply", summary).await;
        rig.recorded(record).await;
        // The topic of demo#23 waits, and its desk does not.
        rig.topic(23, json!([{"id":"a-10","kind":"test"}])).await;
        let said = Draft::new("note.said", json!({"text":"work"}));
        rig.sent("builder.build-a", desk, "said", task(23), said)
            .await;

        let done = rig.look().await;
        assert_ne!(note(&done, "reply")["waits"], "wait");
        assert!(!text_of(&done, "reply").contains("end wait"));
        assert_eq!(note(&done, "said")["waits"], "wait");
        assert_eq!(note(&done, "said")["ask"], "a-10");
        let selected = rig.look_args(&["--seat", "desk"]).await;
        assert_eq!(note(&selected, "said"), note(&done, "said"));
    }

    /// The `assign` gives up the build that was stopped, but not before the reply to the
    /// other one is taken. So nobody is told to deliver it first.
    #[tokio::test(start_paused = true)]
    async fn an_assign_goes_after_the_reply_to_another_wait() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let seat = worker("impl", 24);
        let (row, summary, record) = scripted::build(&seat, "a-11", BUILD);
        let (stopped, _, mut over) = scripted::build(&seat, "a-12", "20261217-000000-000002");
        over["status"] = json!("stopped");
        rig.bound("impl", 24, "one", json!({ "asks": [stopped, row] }))
            .await;
        rig.recorded(record).await;
        rig.recorded(over).await;
        rig.replied(&seat, "a-11", "reply", summary).await;
        let assign = Draft::new("note.assign", json!({"text":"work"}));
        rig.sent("coordinator", seat.clone(), "assign", task(24), assign)
            .await;
        let hold = json!({"id":9,"rules":3,"reason":"maintenance","queued":2});
        rig.held(seat, hold).await;

        let done = rig.look().await;
        assert_eq!(note(&done, "reply")["waits"], "held");
        assert_eq!(note(&done, "assign")["ask"], "a-11");
        let text = text_of(&done, "assign");
        assert!(text.contains("which note reply ends"), "{text}");
        assert!(!done.text.contains("deliver assign"), "{}", done.text);
        let after = "which note assign gives up once the wait for a-11 is over";
        assert!(done.text.contains(after), "{}", done.text);
    }

    /// The desk states the hold of demo#31, whose note waits there. The reply of its topic of
    /// demo#32 is under another: to clear the first would let go what the second does not
    /// keep, and not the reply.
    #[tokio::test(start_paused = true)]
    async fn of_two_holds_at_one_desk_each_note_names_its_own() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let desk = rig.desk(json!([])).await;
        let seat = json!({"kind":"topic","name":"desk","repo":"demo","issue":32});
        let (row, summary, record) = scripted::build(&seat, "a-13", BUILD);
        rig.topic(32, json!([row])).await;
        rig.replied(&seat, "a-13", "reply", summary).await;
        rig.recorded(record).await;
        rig.bound("impl", 32, "one", json!({})).await;
        rig.taken("tree", &worker("impl", 32)).await;
        let said = Draft::new("note.said", json!({"text":"work"}));
        rig.sent("builder.build-a", desk.clone(), "other", task(31), said)
            .await;
        let stated = json!({"id":7,"rules":3,"reason":"maintenance","queued":2});
        rig.held(desk, stated).await;
        rig.holds(json!([
            {"id":7,"reason":"task","covers":{"kind":"task","task":task(31)}},
            {"id":11,"reason":"topic","covers":{"kind":"seat","seat":seat}}]))
            .await;

        let done = rig.look().await;
        for (id, waits, hold) in [
            ("reply", "held", "`hgl-ai hold clear 11`"),
            ("tree", "tree", "`hgl-ai hold clear 11`"),
            ("other", "held", "`hgl-ai hold clear 7`"),
        ] {
            assert_eq!(note(&done, id)["waits"], waits, "{id}");
            let text = text_of(&done, id);
            assert!(text.contains(hold), "{text}");
            assert_eq!(text.matches("hold clear").count(), 1, "{text}");
        }
    }

    /// The deputy has a section in place of a row. Neither a hold of the fleet nor one of the
    /// task that its note names keeps the note, nor one of a login that has its name. Its
    /// document says for what each note waits.
    #[tokio::test(start_paused = true)]
    async fn a_note_of_the_deputy_waits_for_what_its_seat_states() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let hub = rig.p.connect("rules");
        let live = hub.doc_get(RULES).await.unwrap().unwrap();
        let mut rules = live.value;
        rules["deputy"] = json!({"host":"one","default":"quick",
            "models":{"quick":{"model":"model-a","accounts":["login"]}}});
        hub.doc_update(RULES, rules, live.revision).await.unwrap();
        let seat = json!({"kind":"control","name":"deputy"});
        let waits = json!([{"model":"quick","notes":["said"],"for":"login login: not signed in"},
            {"model":"deep","notes":["next"],"for":"login x: spent","until":"20261225T000000Z",
                "spent":true}]);
        let doc = json!({"seat":seat,"serving":"one","asks":[],"waits":waits});
        rig.doc("doc.bridge.seat.control.deputy", doc).await;
        let said = Draft::new("note.said", json!({"text":"Go on?"}));
        for id in ["said", "next"] {
            rig.sent("owner", seat.clone(), id, task(31), said.clone())
                .await;
        }
        let stated = json!({"reason":"login login: not signed in","queued":2});
        rig.held(seat, stated).await;
        rig.holds(json!([
            {"id":7,"reason":"fleet","covers":{"kind":"fleet"}},
            {"id":8,"reason":"task","covers":{"kind":"task","task":task(31)}},
            {"id":9,"reason":"login","covers":{"kind":"account","account":"deputy"}}]))
            .await;

        let done = rig.look().await;
        for (id, waits, why) in [
            (
                "said",
                "held",
                "waits at deputy: login login: not signed in.",
            ),
            ("next", "limited", "login x: spent, until 20261225T000000Z."),
        ] {
            assert_eq!(note(&done, id)["waits"], waits);
            let text = text_of(&done, id);
            assert!(text.contains(why), "{text}");
            assert!(!text.contains("hold clear"), "{text}");
        }
    }

    /// Every login of the one note is spent, so its seat states `limited`, and so is the note.
    #[tokio::test(start_paused = true)]
    async fn a_note_of_the_deputy_whose_logins_are_spent_is_limited() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let hub = rig.p.connect("rules");
        let live = hub.doc_get(RULES).await.unwrap().unwrap();
        let mut rules = live.value;
        rules["deputy"] = json!({"host":"one","default":"quick",
            "models":{"quick":{"model":"model-a","accounts":["login"]}}});
        hub.doc_update(RULES, rules, live.revision).await.unwrap();
        let seat = json!({"kind":"control","name":"deputy"});
        let waits = json!([{"model":"quick","notes":["said"],"for":"login login: spent",
            "until":"20261225T000000Z","spent":true}]);
        let doc = json!({"seat":seat,"serving":"one","asks":[],"waits":waits});
        rig.doc("doc.bridge.seat.control.deputy", doc).await;
        let said = Draft::new("note.said", json!({"text":"Go on?"}));
        rig.sent("owner", seat.clone(), "said", task(31), said)
            .await;
        let body = json!({"host":"one","seat":seat,"role":deputy::ROLE,"state":"limited"});
        let event = Draft::new("evt.bridge.seat", body);
        rig.bridge.publish(event).await.unwrap();

        let done = rig.look().await;
        assert_eq!(note(&done, "said")["waits"], "limited");
        let text = text_of(&done, "said");
        let why = "login login: spent, until 20261225T000000Z.";
        assert!(text.contains(why), "{text}");
        assert_eq!(done.value["hosts"][0]["seats"][0]["state"], "limited");
    }

    /// The fleet table places the desk, so its row names no account: a hold of its profile's
    /// login, or without one of its own name, keeps its topic's reply.
    #[tokio::test(start_paused = true)]
    async fn a_hold_of_the_login_of_a_desk_that_the_fleet_places_is_named() {
        for (profile, login) in [(Some("shared"), "shared"), (None, "desk")] {
            let mut rig = Rig::new().await;
            rig.alive("one").await;
            let desk = rig.desk(json!([])).await;
            let seat = json!({"kind":"topic","name":"desk","repo":"demo","issue":33});
            let (row, summary, record) = scripted::build(&seat, "a-14", BUILD);
            rig.topic(33, json!([row])).await;
            rig.replied(&seat, "a-14", "reply", summary).await;
            rig.recorded(record).await;
            rig.bound("impl", 33, "one", json!({})).await;
            rig.taken("tree", &worker("impl", 33)).await;
            let stated = json!({"id":12,"rules":3,"reason":"maintenance","queued":1});
            rig.held(desk, stated).await;
            rig.holds(json!([{"id":12,"reason":"maintenance",
                "covers":{"kind":"account","account":login}}]))
                .await;
            let hub = rig.p.connect("rules");
            let live = hub.doc_get(RULES).await.unwrap().unwrap();
            let mut rules = live.value;
            rules["fleet"] = json!({"bridge_hosts":{"one":["desk"]}});
            if let Some(profile) = profile {
                rules["seat"][0]["profile"] = json!(profile);
            }
            hub.doc_update(RULES, rules, live.revision).await.unwrap();

            let done = rig.look().await;
            for (id, waits) in [("reply", "held"), ("tree", "tree")] {
                assert_eq!(note(&done, id)["waits"], waits, "{login} {id}");
                let text = text_of(&done, id);
                assert!(text.contains("`hgl-ai hold clear 12`"), "{login}: {text}");
            }
        }
    }

    /// A worker's lines wait for the tick, whatever the seat does. Once that has come, or a
    /// `deliver` was asked for, something else keeps them.
    #[tokio::test(start_paused = true)]
    async fn a_workers_lines_name_the_tick_that_they_wait_for() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let desk = rig.desk(json!([])).await;
        let hub = rig.p.connect("rules");
        let due = rig.lines(&desk, &["lines", "asked"]).await;
        let asked = json!({"note":"asked","seat":desk,
            "overrides":[{"request":"r1","way":"deliver"}]});
        rig.doc("doc.bridge.note.asked", asked).await;
        // One that was sent to a worker waits for no tick.
        rig.bound("impl", 12, "one", json!({})).await;
        let to = worker("impl", 12);
        let sent = Draft::new("note.distil", json!({})).id("sent");
        let seat = seat_of(&to).unwrap();
        rig.bridge.send_note_to(&seat, sent).await.unwrap();
        let taken = json!({"note":"sent","seat":to,"kind":"note.distil",
            "sender":"bridge.one","state":"taken"});
        rig.state(taken).await;

        let done = rig.look().await;
        assert_eq!(note(&done, "sent")["waits"], "busy");
        assert!(!text_of(&done, "sent").contains("next tick"));
        assert_eq!(note(&done, "lines")["waits"], "tick");
        assert_eq!(note(&done, "lines")["kind"], "distil");
        assert_ne!(note(&done, "asked")["waits"], "tick");
        let text = text_of(&done, "lines").to_owned();
        for part in [
            format!("the next tick of the schedule distil, due at {due}"),
            "`hgl-ai bridge override deliver lines --at none --reason REASON`".into(),
        ] {
            assert!(text.contains(&part), "{text}");
        }
        assert!(!text_of(&done, "asked").contains("next tick"));

        // Two adjoining spans keep the window open all week. There is no
        // tick to announce at their join or at the next local midnight.
        let live = hub.doc_get(RULES).await.unwrap().unwrap();
        let mut rules = live.value;
        rules["schedules"]["distil"]["spec"]["schedule"] = json!({"window":{
            "tz":"UTC","spans":[{"days":127,"start":0,"end":720},
                                {"days":127,"start":720,"end":1440}]}});
        hub.doc_update(RULES, rules, live.revision).await.unwrap();
        let done = rig.look().await;
        let waiting = text_of(&done, "lines");
        assert!(
            waiting.contains("next tick of the schedule distil"),
            "{waiting}"
        );
        assert!(!waiting.contains("due at"), "{waiting}");
        assert_eq!(note(&done, "lines")["waits"], "tick");

        let name = "doc.bridge.seat.control.desk";
        let live = rig.bridge.doc_get(name).await.unwrap().unwrap();
        let mut value = live.value;
        value["gathered"] = json!({"tick":"t","at":"2099-01-01T00:00:00Z"});
        let at = live.revision;
        rig.bridge.doc_update(name, value, at).await.unwrap();
        let done = rig.look().await;
        assert!(!text_of(&done, "lines").contains("next tick"));
        assert_eq!(note(&done, "lines")["waits"], "busy");
    }

    #[test]
    fn filter_parse_accepts_flags_and_rejects_bad_usage() {
        assert_eq!(Filter::parse(&[]).unwrap(), Filter::default());
        assert_eq!(
            Filter::parse(&["--host", "one"]).unwrap(),
            Filter::parse(&["--host=one"]).unwrap()
        );
        assert_eq!(
            Filter::parse(&["--seat", "desk"]).unwrap(),
            Filter::parse(&["--seat=control.desk"]).unwrap()
        );
        let args = ["--waiting", "--host=one", "--seat=worker.impl.demo.12"];
        let combined = Filter::parse(&args).unwrap();
        assert_eq!(
            combined,
            Filter {
                host: Some("one".into()),
                seat: Some(Seat::Worker {
                    role: "impl".into(),
                    repo: "demo".into(),
                    issue: 12,
                }),
                waiting: true,
            }
        );
        assert_eq!(
            Filter::parse(&["--seat=topic.desk.demo.15"]).unwrap().seat,
            Some(Seat::Topic {
                name: "desk".into(),
                repo: "demo".into(),
                issue: 15,
            })
        );

        for bad in [
            &["--host"][..],
            &["--host="][..],
            &["--host", ""][..],
            &["--host", "--waiting"][..],
            &["--host=-one"][..],
            &["--host", "one", "--host=two"][..],
            &["--seat"][..],
            &["--seat="][..],
            &["--seat", ""][..],
            &["--seat", "--waiting"][..],
            &["--seat", "not.a.seat"][..],
            &["--seat", "worker.impl.demo"][..],
            &["--seat", "desk", "--seat=control.desk"][..],
            &["--waiting=true"][..],
            &["--waiting", "--waiting"][..],
            &["--unknown"][..],
            &["--json=1"][..],
            &["extra"][..],
        ] {
            let error = Filter::parse(bad).unwrap_err();
            assert!(error.is::<Usage>(), "{bad:?}: {error:#}");
        }
    }

    fn host_names(done: &Done) -> Vec<String> {
        list(&done.value, "hosts")
            .iter()
            .map(|h| h["host"].as_str().unwrap().to_owned())
            .collect()
    }

    fn seat_names(done: &Done, host: &str) -> Vec<String> {
        let host = list(&done.value, "hosts")
            .iter()
            .find(|h| h["host"] == host)
            .expect(host);
        list(host, "seats")
            .iter()
            .map(|s| name_of(&s["seat"]))
            .collect()
    }

    fn note_ids(done: &Done) -> Vec<String> {
        list(&done.value, "notes")
            .iter()
            .map(|n| n["note"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_bad_note_leaves_the_selection_visible_and_moves_uncertain() {
        let mut rig = Rig::new().await;
        rig.taken("bad", &worker("impl", 13)).await;
        rig.taken("good", &worker("impl", 12)).await;
        rig.doc("doc.bridge.note.bad", json!({})).await;
        let selected = rig.look_args(&["--seat", "worker.impl.demo.12"]).await;
        assert_eq!(note_ids(&selected), ["good"]);
        assert!(selected.text.contains("moves may be missing"));
        let bus = Bus::test_bus();
        let note = Note {
            id: "bad".into(),
            seat: worker("impl", 13),
            kind: Value::Null,
            sender: Value::Null,
            task: task(13),
        };
        let invalid = Err(kit::HubError::Invalid("invalid JSON".into()));
        let open = Open::resolve(&bus, note, invalid).unwrap().unwrap();
        assert!(open.unread && open.revision.is_none());
        let bus = Bus {
            hub: rig.p.connect("operator"),
            ..bus
        };
        let mut history = History::default();
        let view = View::read(
            &bus,
            None,
            &mut history,
            std::slice::from_ref(&open),
            Value::Null,
            DOC_READS,
        )
        .await
        .unwrap();
        let row = note_row(&view, open).unwrap();
        let rendered = text(
            &view,
            &[],
            std::slice::from_ref(&row),
            0,
            &Filter::default(),
        );
        assert!(rendered.contains("note bad for "));
        assert!(!rendered.contains("--at"));
        let text = row["text"].as_str().unwrap();
        assert!(text.contains("revision is unknown"));
        assert!(!text.contains("override"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_move_before_its_event_is_visible_at_the_new_seat_only() {
        let mut rig = Rig::new().await;
        rig.taken("moving", &worker("impl", 12)).await;
        rig.doc(
            "doc.bridge.note.moving",
            json!({"note":"moving","seat":worker("review",12)}),
        )
        .await;
        let old = rig.look_args(&["--seat", "worker.impl.demo.12"]).await;
        assert!(note_ids(&old).is_empty());
        let new = rig.look_args(&["--seat", "worker.review.demo.12"]).await;
        assert_eq!(note_ids(&new), ["moving"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_siblings_proven_reply_releases_the_selected_tree() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let sibling = worker("impl", 21);
        let (row, summary, record) = scripted::build(&sibling, "a-7", BUILD);
        rig.bound("impl", 21, "one", json!({"asks":[row]})).await;
        rig.recorded(record).await;
        rig.replied(&sibling, "a-7", "reply", summary).await;
        rig.bound("review", 21, "one", json!({})).await;
        rig.taken("tree", &worker("review", 21)).await;
        let all = rig.look().await;
        let selected = rig.look_args(&["--seat", "worker.review.demo.21"]).await;
        assert_ne!(note(&all, "tree")["waits"], "tree");
        assert_eq!(note(&selected, "tree"), note(&all, "tree"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_legacy_desk_wait_is_scoped_before_selecting_tree_blockers() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let (mut row, _, mut record) = scripted::build(&worker("impl", 21), "a-7", BUILD);
        row.as_object_mut().unwrap().remove("task");
        let desk = rig.desk(json!([row])).await;
        record.as_object_mut().unwrap().remove("notify_parts");
        record["notify"] = desk["name"].clone();
        let env = &mut record["asked"]["request"]["env"];
        env.as_object_mut().unwrap().remove("seat_parts");
        env["seat"] = desk["name"].clone();
        env["role"] = json!("designer");
        rig.recorded(record).await;
        rig.bound("impl", 21, "one", json!({})).await;
        rig.taken("tree", &worker("impl", 21)).await;
        let selected = rig.look_args(&["--seat", "worker.impl.demo.21"]).await;
        assert_eq!(note(&selected, "tree")["waits"], "tree");
        assert!(text_of(&selected, "tree").contains("a-7"));
    }

    #[tokio::test(start_paused = true)]
    async fn one_worker_does_not_read_an_unrelated_worker() {
        let mut rig = Rig::new().await;
        rig.bound("impl", 12, "one", json!({})).await;
        rig.bound("impl", 13, "two", json!({})).await;
        rig.taken("other", &worker("impl", 13)).await;
        let gate = rig.p.hub.gate("get:doc.bridge.seat.worker.impl.demo.13");
        let done = tokio::select! { ()=gate.reached()=>panic!("unrelated read"), done=rig.look_args(&["--seat","worker.impl.demo.12"])=>done };
        assert_eq!(host_names(&done), ["one"]);
        assert!(note_ids(&done).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn status_filters_by_host_seat_and_waiting() {
        let mut rig = Rig::new().await;
        rig.alive("three").await;
        rig.p.clock.advance(chrono::Duration::hours(1));
        for host in ["one", "two", "four", "five"] {
            rig.alive(host).await;
        }
        let turn = json!({"id":TURN,"started_at":"20261219T120000Z","notes":[],"end_id":"e"});
        let asks = json!([{"id":"a-2","kind":"test","task":task(15)}]);
        rig.desk(asks).await;
        let asks = json!([{"id":"a-1","kind":"build"}]);
        rig.bound("impl", 12, "one", json!({ "asks": asks })).await;
        rig.bound("impl", 13, "one", json!({})).await;
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":15});
        let doc = json!({"seat":topic,"repo":"demo","issue":15,
            "asks":[{"id":"a-4","kind":"test"}],
            "bindings":[{"number":1,"host":"two","account":"login","model":"model-a"}]});
        rig.doc("doc.bridge.seat.topic.desk.demo.15", doc).await;
        rig.bound("impl", 20, "two", json!({})).await;
        rig.bound("impl", 30, "three", json!({})).await;
        rig.bound("impl", 40, "four", json!({})).await;
        rig.bound("review", 50, "five", json!({"turn":turn})).await;

        rig.taken("w1", &worker("impl", 12)).await;
        rig.taken("t1", &topic).await;
        rig.taken("n4", &worker("impl", 40)).await;
        rig.taken("unbound", &worker("impl", 99)).await;

        let all = rig.look().await;
        assert_eq!(host_names(&all), ["five", "four", "one", "three", "two"]);
        assert_eq!(note_ids(&all), ["n4", "t1", "unbound", "w1"]);

        for args in [&["--host", "one"][..], &["--host=one"][..]] {
            let done = rig.look_args(args).await;
            assert_eq!(host_names(&done), ["one"]);
            assert_eq!(
                seat_names(&done, "one"),
                ["desk", "worker.impl.demo.12", "worker.impl.demo.13"]
            );
            assert_eq!(note_ids(&done), ["t1", "w1"]);
            for part in ["one: its bridge runs", "a-1", "a-2", "a-4"] {
                assert!(done.text.contains(part), "{args:?}: {}", done.text);
            }
            for absent in ["two:", "three:", "four:", "five:", "n4", "unbound"] {
                assert!(!done.text.contains(absent), "{args:?}: {}", done.text);
            }
        }

        let missing = rig.look_args(&["--host", "missing"]).await;
        assert!(host_names(&missing).is_empty());
        assert!(note_ids(&missing).is_empty());

        for args in [
            &["--seat", "worker.impl.demo.12"][..],
            &["--seat=worker.impl.demo.12"][..],
        ] {
            let done = rig.look_args(args).await;
            assert_eq!(host_names(&done), ["one"]);
            assert_eq!(seat_names(&done, "one"), ["worker.impl.demo.12"]);
            assert_eq!(note_ids(&done), ["w1"]);
            assert!(done.text.contains("a-1"), "{}", done.text);
            assert!(!done.text.contains("a-2"), "{}", done.text);
            assert!(!done.text.contains("a-4"), "{}", done.text);
        }

        for args in [&["--seat", "desk"][..], &["--seat=control.desk"][..]] {
            let done = rig.look_args(args).await;
            assert_eq!(host_names(&done), ["one"]);
            assert_eq!(seat_names(&done, "one"), ["desk"]);
            assert!(note_ids(&done).is_empty());
            assert!(done.text.contains("a-2"), "{}", done.text);
            assert!(!done.text.contains("a-1"), "{}", done.text);
            assert!(!done.text.contains("a-4"), "{}", done.text);
        }

        let by_topic = rig.look_args(&["--seat=topic.desk.demo.15"]).await;
        assert_eq!(host_names(&by_topic), ["one"]);
        assert!(seat_names(&by_topic, "one").is_empty());
        assert_eq!(note_ids(&by_topic), ["t1"]);
        assert!(by_topic.text.contains("a-4"), "{}", by_topic.text);
        assert!(by_topic.text.contains("note t1"), "{}", by_topic.text);
        assert!(!by_topic.text.contains("a-1"), "{}", by_topic.text);
        assert!(!by_topic.text.contains("\ndesk waits"), "{}", by_topic.text);

        let unbound = rig.look_args(&["--seat", "worker.impl.demo.99"]).await;
        assert!(host_names(&unbound).is_empty());
        assert_eq!(note_ids(&unbound), ["unbound"]);

        let waiting = rig.look_args(&["--waiting"]).await;
        assert_eq!(host_names(&waiting), ["five", "four", "one", "three"]);
        assert_eq!(note_ids(&waiting), ["n4", "t1", "unbound", "w1"]);

        let idle_host = rig.look_args(&["--host", "two", "--waiting"]).await;
        assert!(host_names(&idle_host).is_empty());
        assert!(note_ids(&idle_host).is_empty());

        let away_host = rig.look_args(&["--host=three", "--waiting"]).await;
        assert_eq!(host_names(&away_host), ["three"]);
        assert!(note_ids(&away_host).is_empty());

        let idle_seat = rig
            .look_args(&["--host=one", "--seat=worker.impl.demo.13", "--waiting"])
            .await;
        assert!(host_names(&idle_seat).is_empty());
        assert!(note_ids(&idle_seat).is_empty());

        let active_seat = rig
            .look_args(&["--host=one", "--seat=worker.impl.demo.12", "--waiting"])
            .await;
        assert_eq!(host_names(&active_seat), ["one"]);
        assert_eq!(seat_names(&active_seat, "one"), ["worker.impl.demo.12"]);
        assert_eq!(note_ids(&active_seat), ["w1"]);

        let idle_with_note = rig
            .look_args(&["--host=four", "--seat=worker.impl.demo.40", "--waiting"])
            .await;
        assert_eq!(host_names(&idle_with_note), ["four"]);
        assert_eq!(seat_names(&idle_with_note, "four"), ["worker.impl.demo.40"]);
        assert_eq!(note_ids(&idle_with_note), ["n4"]);

        let mismatched = rig
            .look_args(&["--host", "two", "--seat", "worker.impl.demo.12"])
            .await;
        assert!(host_names(&mismatched).is_empty());
        assert!(note_ids(&mismatched).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_filter_keeps_host_of_topic_with_outstanding_ask() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        rig.desk(json!([])).await;
        rig.topic(23, json!([{"id":"a-10","kind":"test"}])).await;
        rig.topic(24, json!([])).await;

        let waiting_topic = rig
            .look_args(&["--seat=topic.desk.demo.23", "--waiting"])
            .await;
        assert_eq!(host_names(&waiting_topic), ["one"]);
        assert!(seat_names(&waiting_topic, "one").is_empty());
        assert!(note_ids(&waiting_topic).is_empty());
        assert!(waiting_topic.text.contains("one: its bridge runs"));
        assert!(
            waiting_topic.text.contains("a-10"),
            "{}",
            waiting_topic.text
        );

        let idle_topic = rig
            .look_args(&["--seat=topic.desk.demo.24", "--waiting"])
            .await;
        assert!(host_names(&idle_topic).is_empty());
        assert!(note_ids(&idle_topic).is_empty());

        let all_topic = rig.look_args(&["--seat=topic.desk.demo.24"]).await;
        assert_eq!(host_names(&all_topic), ["one"]);
        assert!(seat_names(&all_topic, "one").is_empty());

        let fleet_waiting = rig.look_args(&["--waiting"]).await;
        assert_eq!(host_names(&fleet_waiting), ["one"]);
        assert_eq!(seat_names(&fleet_waiting, "one"), ["desk"]);
        assert!(
            fleet_waiting.text.contains("a-10"),
            "{}",
            fleet_waiting.text
        );
    }

    type StateHook =
        Box<dyn FnMut(&str) -> futures::future::BoxFuture<'static, kit::hub::Result<()>> + Send>;

    /// The hub of `inner`, which counts what is asked of it, cannot read `unread`, and is
    /// away when the documents under `away` are listed.
    struct Counted {
        inner: Arc<dyn Hub>,
        unread: Vec<String>,
        away: Option<&'static str>,
        /// The lists by prefix, and the reads by document.
        lists: Mutex<Vec<String>>,
        gets: Mutex<BTreeMap<String, usize>>,
        /// The reads of documents under way, and the most there were.
        now: Mutex<(usize, usize)>,
        /// Optional hook run before `stream_state`.
        on_state: Mutex<Option<StateHook>>,
    }

    impl Counted {
        fn new(inner: Arc<dyn Hub>, unread: Vec<String>) -> Arc<Scripted<Self>> {
            Self::with(inner, unread, None)
        }

        fn with(
            inner: Arc<dyn Hub>,
            unread: Vec<String>,
            away: Option<&'static str>,
        ) -> Arc<Scripted<Self>> {
            Arc::new(Scripted(Self {
                inner,
                unread,
                away,
                lists: Default::default(),
                gets: Default::default(),
                now: Default::default(),
                on_state: Default::default(),
            }))
        }

        fn on_stream_state(&self, hook: StateHook) {
            *self.on_state.lock().unwrap() = Some(hook);
        }

        /// The most reads of documents that were under way at once.
        fn most(&self) -> usize {
            self.now.lock().unwrap().1
        }

        fn lists_of(&self, prefix: &str) -> usize {
            let lists = self.lists.lock().unwrap();
            lists.iter().filter(|of| *of == prefix).count()
        }

        fn gets_of(&self, name: &str) -> usize {
            self.gets.lock().unwrap().get(name).copied().unwrap_or(0)
        }
    }

    #[async_trait::async_trait]
    impl Reads for Counted {
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn host(&self) -> Option<&str> {
            self.inner.host()
        }
        fn clock(&self) -> Arc<dyn Clock> {
            self.inner.clock()
        }
        async fn fetch(&self, id: &str) -> kit::hub::Result<Option<Message>> {
            self.inner.fetch(id).await
        }
        async fn events_tail(&self) -> kit::hub::Result<kit::Place> {
            self.inner.events_tail().await
        }
        async fn stream_state(&self, of: &str) -> kit::hub::Result<kit::hub::StreamState> {
            let fut = self.on_state.lock().unwrap().as_mut().map(|hook| hook(of));
            if let Some(fut) = fut {
                fut.await?;
            }
            self.inner.stream_state(of).await
        }
        async fn event_next(
            &self,
            filters: &[String],
            after: &kit::Place,
            through: &kit::Place,
        ) -> kit::hub::Result<kit::EventStep> {
            self.inner.event_next(filters, after, through).await
        }
        async fn doc_keys(&self, prefix: &str) -> kit::hub::Result<Vec<String>> {
            self.lists.lock().unwrap().push(prefix.into());
            if self.away == Some(prefix) {
                return Err(kit::HubError::Unreachable {
                    url: "nats://one".into(),
                    reason: "closed".into(),
                });
            }
            self.inner.doc_keys(prefix).await
        }
        async fn doc_get(&self, name: &str) -> kit::hub::Result<Option<Doc>> {
            *self.gets.lock().unwrap().entry(name.into()).or_default() += 1;
            {
                let mut now = self.now.lock().unwrap();
                now.0 += 1;
                now.1 = now.1.max(now.0);
            }
            tokio::task::yield_now().await;
            let doc = self.inner.doc_get(name).await;
            self.now.lock().unwrap().0 -= 1;
            if self.unread.iter().any(|unread| unread == name) {
                return Err(kit::HubError::Invalid("private text".into()));
            }
            doc
        }
    }

    const BUILDS: &str = "doc.builder.build.";

    /// As many authors as waited in hgl-ai#8325, each with an `assign` behind a build that
    /// was stopped, beside a long history: the history is listed and read once for all.
    #[tokio::test(start_paused = true)]
    async fn many_waits_share_one_bounded_read_of_the_records() {
        const AUTHORS: u64 = 25;
        const HISTORY: u64 = 200;
        let rig = Rig::new().await;
        rig.alive("one").await;
        for issue in 1..=AUTHORS {
            let seat = worker("impl", issue);
            let (ask, id) = (format!("a-{issue}"), format!("20261217-000000-{issue:06}"));
            let (row, _, mut record) = scripted::build(&seat, &ask, &id);
            record["status"] = json!("stopped");
            rig.recorded(record).await;
            rig.bound("impl", issue, "one", json!({ "asks": [row] }))
                .await;
            let assign = Draft::new("note.assign", json!({"text":"work"}));
            let note = format!("assign-{issue}");
            rig.sent("coordinator", seat, &note, task(issue), assign)
                .await;
        }
        let old = |n: u64| format!("20261216-000000-{n:06}");
        for n in 0..HISTORY {
            let (_, _, record) = scripted::build(&worker("impl", 99), &format!("old-{n}"), &old(n));
            rig.recorded(record).await;
        }
        let hub = Counted::new(rig.p.connect("operator"), Vec::new());
        let done = rig.look_at(hub.clone()).await;
        for issue in 1..=AUTHORS {
            // No wait keeps the `assign`: its own ends the last one.
            assert_ne!(note(&done, &format!("assign-{issue}"))["waits"], "wait");
        }
        assert_eq!(hub.0.lists_of(BUILDS), 1);
        for n in 0..HISTORY {
            assert_eq!(hub.0.gets_of(&format!("{BUILDS}{}", old(n))), 1, "{n}");
        }
        let most = hub.0.most();
        assert!((2..=DOC_READS).contains(&most), "{most}");

        // One of them that cannot be read proves nothing of any wait, and is not asked for
        // again at each.
        let bad = format!("{BUILDS}{}", old(7));
        let hub = Counted::new(rig.p.connect("operator"), vec![bad.clone()]);
        let done = rig.look_at(hub.clone()).await;
        for issue in 1..=AUTHORS {
            assert_eq!(note(&done, &format!("assign-{issue}"))["waits"], "wait");
        }
        assert_eq!((hub.0.lists_of(BUILDS), hub.0.gets_of(&bad)), (2, 2));
        assert!(!done.text.contains("private text"), "{}", done.text);
    }

    /// Each wait says why its own reply is refused, also where the record cannot be read,
    /// and no longer once the reply is proven.
    #[tokio::test(start_paused = true)]
    async fn a_wait_says_why_its_reply_is_not_proven() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let (gone, other, unread) = (BUILD, "20261217-000000-000002", "20261217-000000-000003");
        let mut late = Value::Null;
        for (issue, ask, id) in [(41, "a-1", gone), (42, "a-2", other), (43, "a-3", unread)] {
            let seat = worker("impl", issue);
            let (row, summary, mut record) = scripted::build(&seat, ask, id);
            rig.bound("impl", issue, "one", json!({ "asks": [row] }))
                .await;
            rig.replied(&seat, ask, &format!("reply-{issue}"), summary)
                .await;
            if issue == 41 {
                late = record;
                continue;
            }
            if issue == 42 {
                record["host"] = json!("build-b");
            }
            rig.recorded(record).await;
        }
        let bad = format!("{BUILDS}{unread}");
        let hub = Counted::new(rig.p.connect("operator"), vec![bad.clone()]);
        let done = rig.look_at(hub).await;
        for (id, why) in [
            (
                "reply-41",
                format!("so it ends nothing: the build has no valid record (build {gone})."),
            ),
            (
                "reply-42",
                format!("the note differs from the build's record (build {other})."),
            ),
            (
                "reply-43",
                format!("a record that it rests on cannot be read (document {bad})."),
            ),
        ] {
            let text = text_of(&done, id);
            assert!(text.contains(&why), "{text}");
            assert!(text.contains("bridge end wait"), "{text}");
        }
        assert!(!done.text.contains("private text"), "{}", done.text);

        rig.recorded(late).await;
        let done = rig.look().await;
        assert_ne!(note(&done, "reply-41")["waits"], "wait");
        assert!(!done.text.contains("has no valid record"), "{}", done.text);
    }

    /// The limit of the host that looks holds for the batch, and for the reads one by one
    /// where the batch has a record that cannot be read.
    #[tokio::test(start_paused = true)]
    async fn the_records_are_read_within_the_limit_of_the_host() {
        let rig = Rig::new().await;
        rig.alive("one").await;
        let rules = rig.p.connect("rules");
        let live = rules.doc_get(RULES).await.unwrap().unwrap();
        let mut value = live.value;
        value["bridge"]["document_reads"] = json!({"one":1,"two":3});
        // The limit counts in rules that are by their contract alone.
        value["accounts"]["login"]["user"] = json!("worker");
        value["seat"] = json!([]);
        rules.doc_update(RULES, value, live.revision).await.unwrap();
        let id = |n: u64| format!("20261216-000000-{n:06}");
        for n in 0..20 {
            let seat = worker("impl", 41);
            let (row, _, mut record) = scripted::build(&seat, &format!("a-{n}"), &id(n));
            if n == 0 {
                record["status"] = json!("stopped");
                rig.bound("impl", 41, "one", json!({ "asks": [row] })).await;
                let assign = Draft::new("note.assign", json!({"text":"work"}));
                rig.sent("coordinator", seat, "assign-41", task(41), assign)
                    .await;
            }
            rig.recorded(record).await;
        }
        let all = Filter::parse(&[]).unwrap();
        let bad: Vec<_> = (7..15).map(|n| format!("{BUILDS}{}", id(n))).collect();
        for unread in [Vec::new(), bad] {
            for (host, limit) in [("one", 1), ("two", 3)] {
                let hub = Counted::new(rig.p.connect("operator"), unread.clone());
                let done = rig.try_look(hub.clone(), &all, Some(host)).await;
                done.unwrap();
                // Each that the batch could not read is read once more.
                let gets = hub.0.gets_of(&format!("{BUILDS}{}", id(9)));
                assert_eq!(gets, 1 + usize::from(!unread.is_empty()));
                assert_eq!(hub.0.most(), limit, "{host} {unread:?}");
            }
        }
    }

    /// The look at an `assign` passes over a hub that is away. A later look at the same
    /// records is told so too, and the whole view fails as for any read.
    #[tokio::test(start_paused = true)]
    async fn a_list_that_the_hub_did_not_give_is_no_unreadable_record() {
        let rig = Rig::new().await;
        rig.alive("one").await;
        let again = "20261217-010000-000042";
        for (issue, ask, id) in [(41, "a-1", BUILD), (42, "a-2", "20261217-000000-000042")] {
            let seat = worker("impl", issue);
            let (row, summary, mut record) = scripted::build(&seat, ask, id);
            record["status"] = json!("stopped");
            rig.recorded(record.clone()).await;
            rig.bound("impl", issue, "one", json!({ "asks": [row] }))
                .await;
            if issue == 41 {
                let assign = Draft::new("note.assign", json!({"text":"work"}));
                rig.sent("coordinator", seat, "assign-41", task(41), assign)
                    .await;
                continue;
            }
            // Its retry passed, which the list alone shows to be the only one.
            let (mut summary, mut retry) = (summary, record);
            for of in [&mut summary, &mut retry] {
                of["id"] = json!(again);
                of["status"] = json!("pass");
            }
            rig.recorded(retry).await;
            rig.replied(&seat, ask, "reply-42", summary).await;
        }
        let all = Filter::parse(&[]).unwrap();
        let hub = Counted::with(rig.p.connect("operator"), Vec::new(), Some(BUILDS));
        let error = rig.try_look(hub.clone(), &all, None).await.err().unwrap();
        assert!(outage::away(&error), "{error:#}");
        assert!(hub.0.lists_of(BUILDS) > 1);

        let done = rig.look_at(rig.p.connect("operator")).await;
        for id in ["assign-41", "reply-42"] {
            assert_ne!(note(&done, id)["waits"], "wait", "{id}");
        }
    }

    /// Two notes that one ask refuses have a reason each, also beside the one that ends it.
    #[tokio::test(start_paused = true)]
    async fn each_refused_note_has_its_own_reason() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let seat = worker("impl", 41);
        let (row, summary, record) = scripted::build(&seat, "a-1", BUILD);
        rig.recorded(record).await;
        rig.bound("impl", 41, "one", json!({ "asks": [row] })).await;
        let (mut moved, mut other) = (summary.clone(), summary.clone());
        moved["host"] = json!("build-b");
        let stray = "20261217-000000-00000c";
        other["id"] = json!(stray);
        let whys = [
            (
                "reply-1",
                format!("the note differs from the build's record (build {BUILD})"),
            ),
            (
                "reply-2",
                format!("the build has no valid record (build {stray})"),
            ),
        ];
        for ((id, _), body) in whys.iter().zip([moved, other]) {
            rig.replied(&seat, "a-1", id, body).await;
        }
        let refused = |done: &Done| {
            for (id, why) in &whys {
                let text = text_of(done, id);
                assert!(text.contains(&format!("Note {id} answers it")), "{text}");
                assert!(text.contains(why.as_str()), "{text}");
                for (other, not) in whys.iter().filter(|(other, _)| other != id) {
                    assert!(!text.contains(not.as_str()), "{other}: {text}");
                }
            }
        };
        refused(&rig.look().await);

        rig.replied(&seat, "a-1", "reply-3", summary).await;
        let done = rig.look().await;
        refused(&done);
        for (id, _) in &whys {
            let text = text_of(&done, id);
            assert!(
                text.contains("which note reply-3 ends once it is taken"),
                "{text}"
            );
        }
    }

    /// A report that its ask for a helper refuses says why it waits. The ask keeps no other
    /// note back.
    #[tokio::test(start_paused = true)]
    async fn a_report_says_why_its_ask_keeps_it() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let (run, stray) = ("20261218-170500-9c2e41", "20261218-170500-aa0000");
        let seat = worker("impl", 41);
        let row = json!({"id":"a-1","kind":"debug","ref":run,"ref_kind":"run","turn":TURN,
            "task":task(41)});
        rig.bound("impl", 41, "one", json!({ "asks": [row] })).await;
        let mut about = task(41);
        about["ask"] = json!("a-1");
        for (id, of) in [("report-1", stray), ("report-2", run)] {
            let body = json!({"of":"debug","ask":"a-1","run":of,"text":"private text"});
            let from = serde_json::from_value(worker("debug", 41)).unwrap();
            let report = Draft::new("note.report", body).from_parts(from, "debugger");
            rig.sent("bridge.one", seat.clone(), id, about.clone(), report)
                .await;
        }
        let assign = Draft::new("note.assign", json!({"text":"work"}));
        rig.sent("coordinator", seat, "assign-41", task(41), assign)
            .await;
        let done = rig.look().await;
        assert_eq!(note(&done, "report-1")["waits"], "wait");
        let text = text_of(&done, "report-1");
        for part in [
            "waits for its debug a-1. Note report-1 answers it",
            &format!(
                "the report does not fit the ask that it cites (ask a-1, asked work {run}, \
                 reported run {stray})"
            ),
            "after `helper_report_s`",
        ] {
            assert!(text.contains(part), "{text}");
        }
        // The service refuses that way for a helper's ask.
        assert!(!text.contains("bridge end wait"), "{text}");
        for id in ["report-2", "assign-41"] {
            assert_ne!(note(&done, id)["waits"], "wait", "{id}");
        }
        assert!(!done.text.contains("private text"), "{}", done.text);
    }

    /// A report addressed to a desk for demo#13 that cites a debug ask on demo#12 is not
    /// held by demo#12's topic, nor reassigned to demo#12; full and filtered status agree.
    #[tokio::test(start_paused = true)]
    async fn a_report_for_one_topic_is_not_held_by_another_topics_ask() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let run = "20261218-170500-9c2e41";
        let stray = "20261218-170500-aa0000";
        let desk = rig.desk(json!([])).await;
        let topic_12 = json!({"kind":"topic","name":"desk","repo":"demo","issue":12});
        let ask = json!({"id":"a-1","kind":"debug","ref":run,"ref_kind":"run","turn":TURN,
            "task":task(12)});
        rig.doc(
            &format!("{}topic.desk.demo.12", seat::SEATS),
            json!({"seat":topic_12,"repo":"demo","issue":12,
                "bindings":[{"number":1,"host":"one","account":"login","model":"model-a"}],
                "asks":[ask]}),
        )
        .await;
        let body = json!({"of":"debug","ask":"a-1","run":stray,"text":"findings"});
        for (id, issue) in [("report-13", 13), ("report-12", 12)] {
            let mut about = task(issue);
            about["ask"] = json!("a-1");
            let from = serde_json::from_value(worker("debug", issue)).unwrap();
            let report = Draft::new("note.report", body.clone())
                .from_parts(from, "debugger")
                .id(id)
                .about(serde_json::from_value(about).unwrap());
            rig.p
                .hub
                .connect("bridge.one")
                .send_note_to(&seat_of(&desk).unwrap(), report)
                .await
                .unwrap();
            rig.state(json!({"note":id,"seat":desk,"kind":"note.report",
                "sender":"bridge.one","task":task(issue),"state":"taken"}))
                .await;
        }

        for args in [&[][..], &["--seat=desk"][..]] {
            let done = rig.look_args(args).await;
            let row_13 = note(&done, "report-13");
            assert_ne!(row_13["waits"], "wait", "{args:?}: {row_13}");
            assert_eq!(row_13["task"], task(13), "{args:?}: {row_13}");
            assert!(row_13.get("ask").is_none(), "{args:?}: {row_13}");

            let row_12 = note(&done, "report-12");
            assert_eq!(row_12["waits"], "wait", "{args:?}: {row_12}");
            assert_eq!(row_12["task"], task(12), "{args:?}: {row_12}");
            assert_eq!(row_12["ask"], "a-1", "{args:?}: {row_12}");
        }
    }

    /// A bucket remade during status can reuse a key from an earlier ask for a running
    /// retry of another ask; status must drop the old index and see the running retry.
    #[tokio::test(start_paused = true)]
    async fn a_rebuilt_bucket_does_not_hide_a_running_retry_from_status() {
        let rig = Rig::new().await;
        rig.alive("one").await;
        let reused = "20261217-000000-000099";
        let first_a = "20261217-000000-000041";
        let first_b = "20261217-000000-000042";

        let seat_a = worker("impl", 41);
        let (row_a, _, mut rec_a) = scripted::build(&seat_a, "a-1", first_a);
        rec_a["status"] = json!("stopped");
        let mut reused_a = rec_a.clone();
        reused_a["id"] = json!(reused);
        rig.recorded(rec_a).await;
        rig.recorded(reused_a).await;
        rig.bound("impl", 41, "one", json!({ "asks": [row_a] }))
            .await;
        rig.sent(
            "coordinator",
            seat_a,
            "assign-41",
            task(41),
            Draft::new("note.assign", json!({"text":"work"})),
        )
        .await;

        let seat_b = worker("impl", 42);
        let (row_b, _, mut rec_b) = scripted::build(&seat_b, "a-2", first_b);
        rec_b["status"] = json!("stopped");
        let mut retry_b = rec_b.clone();
        retry_b["id"] = json!(reused);
        retry_b["status"] = json!("running");
        rig.recorded(rec_b.clone()).await;
        rig.bound("impl", 42, "one", json!({ "asks": [row_b] }))
            .await;
        rig.sent(
            "coordinator",
            seat_b.clone(),
            "assign-42",
            task(42),
            Draft::new("note.assign", json!({"text":"work"})),
        )
        .await;
        rig.sent(
            "coordinator",
            seat_b,
            "other-42",
            task(42),
            Draft::new("note.wakeup", json!({"text":"ping"})),
        )
        .await;

        let hub = Counted::new(rig.p.connect("operator"), Vec::new());
        let first_b_key = format!("{BUILDS}{first_b}");
        let reused_key = format!("{BUILDS}{reused}");
        // Gate 0 fires during A's initial listing; gate 1 fires when B reads first_b for
        // its origin, after A has indexed and read the reused key under ask a-1.
        let gates = [(); 2].map(|()| rig.p.hub.gate(&format!("get:{first_b_key}")));
        let look = rig.look_at(hub.clone());
        tokio::pin!(look);
        let mut gates = gates.into_iter();
        let first_gate = gates.next().unwrap();
        tokio::select! {
            _ = &mut look => panic!("missed first_b read during A's listing"),
            () = first_gate.reached() => {}
        }
        first_gate.open();
        let second_gate = gates.next().unwrap();
        tokio::select! {
            _ = &mut look => panic!("missed first_b read for B's origin"),
            () = second_gate.reached() => {}
        }
        assert_eq!(
            hub.0.gets_of(&reused_key),
            2,
            "reused key must be indexed and read under a-1 before rebuild"
        );
        rig.p.hub.remake_stream("KV_doc_builder");
        rig.recorded(rec_b).await;
        rig.recorded(retry_b).await;
        second_gate.open();

        let done = look.await;
        assert!(hub.0.lists_of(BUILDS) >= 2);
        assert!(
            hub.0.gets_of(&reused_key) >= 3,
            "reused key must be re-read after rebuild"
        );
        assert_eq!(note(&done, "assign-42")["waits"], "wait");
        assert_eq!(note(&done, "other-42")["waits"], "wait");
        let text = text_of(&done, "other-42");
        assert!(
            !text.contains("which note assign-42 ends"),
            "running retry hidden by stale key map: {text}"
        );
        assert!(text.contains("If no reply comes"), "{text}");
    }

    /// An ordinary write forces `settled` to relist; a bucket restore between `settled`'s
    /// first mark and `listed`'s mark can place a running attempt under the same key and ask.
    /// `settled` must compare the relisted generation with the read generation and retry.
    #[tokio::test(start_paused = true)]
    async fn a_bucket_restored_between_settled_and_relist_retries_same_key() {
        let rig = Rig::new().await;
        rig.alive("one").await;
        let first_b = "20261217-000000-000042";
        let stray = "20261217-000000-000098";
        let seat_b = worker("impl", 42);
        let (row_b, _, mut stopped_b) = scripted::build(&seat_b, "a-2", first_b);
        stopped_b["status"] = json!("stopped");
        let mut running_b = stopped_b.clone();
        running_b["status"] = json!("running");
        let (_, _, stray_rec) = scripted::build(&worker("impl", 99), "a-stray", stray);
        rig.recorded(stopped_b).await;
        rig.bound("impl", 42, "one", json!({ "asks": [row_b] }))
            .await;
        rig.sent(
            "coordinator",
            seat_b.clone(),
            "assign-42",
            task(42),
            Draft::new("note.assign", json!({"text":"work"})),
        )
        .await;
        rig.sent(
            "coordinator",
            seat_b,
            "other-42",
            task(42),
            Draft::new("note.wakeup", json!({"text":"ping"})),
        )
        .await;

        let hub = Counted::new(rig.p.connect("operator"), Vec::new());
        let mem = rig.p.hub.clone();
        let builder = rig.p.connect(&rig.p.identity("builder"));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_hook = calls.clone();
        let first_b_key = format!("{BUILDS}{first_b}");
        let stray_key = format!("{BUILDS}{stray}");
        hub.0.on_stream_state(Box::new(move |of| {
            let n = if of == format!("{BUILDS}>") {
                calls_hook.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
            } else {
                0
            };
            let mem = mem.clone();
            let builder = builder.clone();
            let first_b_key = first_b_key.clone();
            let stray_key = stray_key.clone();
            let stray_rec = stray_rec.clone();
            let running_b = running_b.clone();
            Box::pin(async move {
                match n {
                    // Before settled's first mark: ordinary write in the same bucket generation.
                    2 => {
                        builder.doc_create(&stray_key, stray_rec).await?;
                    }
                    // Before listed's mark during relist: restore bucket with running attempt
                    // under the exact same key and ask.
                    3 => {
                        mem.remake_stream("KV_doc_builder");
                        builder.doc_create(&first_b_key, running_b).await?;
                    }
                    _ => {}
                }
                Ok(())
            })
        }));

        let done = rig.look_at(hub.clone()).await;
        assert!(calls.load(std::sync::atomic::Ordering::Relaxed) >= 4);
        assert_eq!(note(&done, "assign-42")["waits"], "wait");
        assert_eq!(note(&done, "other-42")["waits"], "wait");
        let text = text_of(&done, "other-42");
        assert!(
            !text.contains("which note assign-42 ends"),
            "stale stopped record reused across restore: {text}"
        );
        assert!(text.contains("If no reply comes"), "{text}");
    }

    /// A Ready release pass without an envelope head says why it is refused instead of
    /// "If no reply comes".
    #[tokio::test(start_paused = true)]
    async fn a_ready_pass_without_envelope_head_says_why_it_waits() {
        let mut rig = Rig::new().await;
        rig.alive("one").await;
        let run_id = "20261217-010000-000002";
        let seat = worker("impl", 41);
        let (mut row, _, mut build) = scripted::build(&seat, "a-1", BUILD);
        let head = build["head"].clone();
        row["purpose"] = json!("ready");
        row["expected"] = json!("release");
        row["head"] = head.clone();
        build["purpose"] = json!("ready");
        build["test"] = json!({"release":true});
        build["asked"]["request"]["body"]["purpose"] = json!("ready");
        build["asked"]["request"]["body"]["test"] = json!({"release":true});
        rig.recorded(build).await;
        let run = json!({
            "v": 1, "id": run_id, "repo": "demo", "head": head,
            "host": "tester-a", "platform": "linux", "arch": "x86_64",
            "executor": "local", "status": "pass",
            "steps": [{"name": "unit", "status": "pass", "exit": 0}],
            "tests": {"passed": 1, "failed": 0, "skipped": 0},
            "started_at": "20261217T000000Z", "log_dir": "",
            "build": BUILD, "kind": "release", "purpose": "ready",
            "builder": "build-a", "unit": "demo", "notify_parts": seat,
            "asked": {"event": {"kind": "evt.builder.built", "id": "built-1",
                "build": BUILD, "purpose": "ready", "unit": "demo", "ask": "a-1",
                "worktree_trigger": "full", "notify_parts": seat}}
        });
        rig.p
            .connect(&rig.p.identity("tester"))
            .doc_create(&format!("doc.tester.run.{run_id}"), run.clone())
            .await
            .unwrap();
        rig.bound("impl", 41, "one", json!({ "asks": [row] })).await;
        let mut summary = run;
        summary.as_object_mut().unwrap().remove("asked");
        let mut about = task(41);
        about["ask"] = json!("a-1");
        rig.sent(
            "tester.tester-a",
            seat,
            "pass-41",
            about,
            Draft::new("note.test", summary),
        )
        .await;
        let done = rig.look().await;
        assert_eq!(note(&done, "pass-41")["waits"], "wait");
        let text = text_of(&done, "pass-41");
        assert!(
            text.contains("the note states no head in its envelope"),
            "{text}"
        );
        assert!(!text.contains("If no reply comes"), "{text}");
    }
}
