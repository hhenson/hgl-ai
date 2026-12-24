//! `hgl-ai bridge status` (cmd.bridge.status.v1): the hosts with their seats, and each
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
    command::Done,
    hub::{EVENTS, Seat},
};
use std::collections::BTreeSet;

const FEED: [&str; 3] = ["evt.bridge.note", "evt.bridge.seat", "evt.bridge.up"];

/// How many documents are read at once.
const AHEAD: usize = 32;

/// A bridge is silent once its last sign is older than this many of its intervals (alive.v1).
const MISSED: i64 = 3;

/// The states of a row that the bridge alone can tell.
const STATED: [&str; 4] = ["held", "limited", "stopped", "off"];

async fn documents(hub: &dyn Hub, prefix: &str) -> Result<Vec<Doc>> {
    let names = hub.doc_keys(prefix).await?;
    let mut read = futures::stream::iter(names)
        .map(|name| async move { hub.doc_get(&name).await })
        .buffered(AHEAD);
    let mut found = Vec::new();
    while let Some(doc) = read.next().await {
        found.extend(doc?);
    }
    Ok(found)
}

/// The documents under `prefix` by the host that each names.
async fn by_host(hub: &dyn Hub, prefix: &str) -> Result<BTreeMap<String, Value>> {
    let docs = documents(hub, prefix).await?.into_iter();
    let named = |doc: Doc| Some((doc.value["host"].as_str()?.to_owned(), doc.value));
    Ok(docs.filter_map(named).collect())
}

/// What the hub says of the bridges and their seats.
struct View {
    now: Time,
    rules: Value,
    alive: BTreeMap<String, Value>,
    load: BTreeMap<String, Value>,
    up: BTreeMap<String, Value>,
    /// Each seat's document by the seat's name, and when it was written.
    seats: BTreeMap<String, (Value, Time)>,
    /// What was last stated of each seat.
    stated: BTreeMap<String, Value>,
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

/// The notes that wait, by their events in the hub's order.
fn waiting(events: &[Message]) -> Vec<Note> {
    let mut notes: BTreeMap<String, Note> = BTreeMap::new();
    for event in events.iter().filter(|e| e.env.kind == "evt.bridge.note") {
        let body = &event.body;
        let Some(id) = body["note"].as_str() else {
            continue;
        };
        let seat = match (body["state"].as_str(), body["end"].as_str()) {
            (Some("taken"), _) => &body["seat"],
            // It waits at the next seat, whose bridge may not have taken it.
            (_, Some("move")) => &body["moved_to"],
            _ => {
                notes.remove(id);
                continue;
            }
        };
        let note = Note {
            id: id.into(),
            seat: seat.clone(),
            kind: body["kind"].clone(),
            sender: body["sender"].clone(),
            task: body["task"].clone(),
        };
        notes.insert(id.into(), note);
    }
    notes.into_values().collect()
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

impl View {
    async fn read(hub: &dyn Hub, events: &[Message]) -> Result<Self> {
        let mut seats = BTreeMap::new();
        for doc in documents(hub, seat::SEATS).await? {
            let name = seat::name_of(&doc.name).to_owned();
            if seat::parts(&name).is_ok() {
                seats.insert(name, (doc.value, doc.created));
            }
        }
        let (mut stated, mut up) = (BTreeMap::new(), BTreeMap::new());
        for event in events {
            let body = event.body.clone();
            if event.env.kind == "evt.bridge.up" {
                if let Some(host) = body["host"].as_str().map(str::to_owned) {
                    up.insert(host, body);
                }
            } else if event.env.kind == "evt.bridge.seat"
                // What is stated once of a binding is not what the seat does now.
                && !matches!(body["state"].as_str(), Some("bound" | "cleared" | "released"))
                && let Some(name) = seat_of(&body["seat"]).and_then(|s| seat::key(&s).ok())
            {
                stated.insert(name, body);
            }
        }
        Ok(Self {
            now: hub.clock().now(),
            rules: hub.doc_get(RULES).await?.map_or(Value::Null, |d| d.value),
            alive: by_host(hub, "doc.bridge.alive.").await?,
            load: by_host(hub, "doc.bridge.load.").await?,
            up,
            seats,
            stated,
        })
    }

    fn value(&self, name: &str) -> &Value {
        self.seats
            .get(name)
            .map_or(&Value::Null, |(value, _)| value)
    }

    /// Since when the bridge of `host` gives no sign. None: it gives one.
    fn away(&self, host: &str) -> Option<String> {
        let Some(sign) = self.alive.get(host).or_else(|| self.load.get(host)) else {
            return Some("no sign of it is on the hub".into());
        };
        let at = sign["at"].as_str().unwrap_or_default();
        let every = sign["every_s"].as_i64().unwrap_or(0);
        let silent = parse_stamp(at)
            .is_none_or(|at| self.now - at > chrono::Duration::seconds(every * MISSED));
        silent.then(|| format!("last sign at {at}"))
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
        let row = ["profile", "effort", "activity"];
        let mut row = if let Some(binding) = bindings::in_force(value) {
            let mut row = picked(said, &row);
            let keys = [
                "seat", "role", "runtime", "family", "model", "account", "task",
            ];
            let bound = bound::seat_event(name, binding, &self.rules, "idle")?;
            merge(&mut row, picked(&bound, &keys));
            row["binding"] = binding["number"].clone();
            row
        } else {
            let keys = ["runtime", "family", "model", "account"];
            let mut row = picked(said, &[&row[..], &keys].concat());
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
            let host = bindings::holder(value).filter(|_| !is_over(value));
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

    /// Why `note` starts no turn at `seat`, and the way past it. `unread`: its document
    /// cannot be read. `at`: the revision that an override of it names.
    fn why(&self, note: &Note, seat: &Seat, unread: bool, at: &str) -> Result<Why> {
        let name = seat::key(seat)?;
        let id = &note.id;
        let way = |way: &str| {
            let words = if way == ways::MOVE { " SEAT" } else { "" };
            format!("`hgl-ai bridge override {way} {id}{words} --at {at} --reason REASON`")
        };
        let past = format!("{}, or {}", way(ways::MOVE), way(ways::DROP));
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
                _ => Why::new("away", format!("no bridge serves {served}: {past}")),
            });
        };
        if let Some(since) = self.away(host) {
            let away = format!("the bridge of {host} is away ({since}): start it, or {past}");
            return Ok(Why::new("away", away));
        }
        if unread {
            let drop = way(ways::DROP);
            let text = format!("its document cannot be read, and only a drop gets past it: {drop}");
            return Ok(Why::new("held", text));
        }
        let docs = BTreeSet::from([name.as_str(), served.as_str()]);
        for name in &docs {
            if let Some(turn) = self.turn(name)["id"].as_str() {
                let end = ways::end_turn(turn);
                let text = format!("{name} runs turn {turn}. If that does not end: {end}");
                return Ok(Why::new("busy", text));
            }
        }
        let said = self.said(&served);
        if said["state"] == "stopped" {
            let text = format!("{host} answered stopped: restart it, or {past}");
            return Ok(Why::new("stopped", text));
        }
        for name in &docs {
            let value = self.value(name);
            for ask in asks(value) {
                let of = match dispatch::ask_task(value, ask) {
                    Value::Null => note.task.clone(),
                    task => task,
                };
                if !of.is_object() || (!seat::is_bound(name) && of != note.task) {
                    continue;
                }
                let (kind, id) = (ask["kind"].as_str(), ask["id"].as_str());
                let (Some(kind), Some(id)) = (kind, id) else {
                    continue;
                };
                let end = ways::end_wait(name, &ask["id"], &of);
                let text = format!("{name} waits for its {kind} {id}. If no reply comes: {end}");
                let mut why = Why::new("wait", text);
                why.ask = Some((ask["id"].clone(), of));
                return Ok(why);
            }
        }
        let deliver = way(ways::DELIVER);
        match said["state"].as_str() {
            Some("held") => {
                let held = &said["held"];
                let reason = held["reason"].as_str().unwrap_or("no reason is given");
                let by = match held["id"].as_u64() {
                    Some(hold) => format!("held by hold {hold} ({reason}): `hgl-ai hold clear`"),
                    None => format!("held: {reason}. End that"),
                };
                return Ok(Why::new("held", format!("{served} is {by}, or {deliver}")));
            }
            Some("limited") => {
                let text = "is spent: it goes on at the reset, or";
                let text = format!("the login of {served} {text} {deliver}");
                return Ok(Why::new("limited", text));
            }
            Some("off") => {
                return Ok(Why::new("off", format!("{served} is off: {past}")));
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
            let of = seat::parts(other).ok()?;
            let uses = match &of {
                Seat::Worker { .. } => seat::tree(&of, host),
                Seat::Topic { .. } => seat::task_tree(&seat::task(&of), host),
                Seat::Control { .. } => None,
            };
            if uses.as_ref() != Some(&tree) || bindings::host(value) != Some(host) {
                continue;
            }
            let worker = matches!(of, Seat::Worker { .. });
            if let Some(turn) = value["turn"]["id"].as_str().filter(|_| worker) {
                let end = ways::end_turn(turn);
                let text = format!("{other} runs turn {turn} in {tree}. If it does not end: {end}");
                return Some(Why::new("tree", text));
            }
            if let Some(ask) = asks(value).next() {
                let end = ways::end_wait(other, &ask["id"], &Value::Null);
                let text = format!("{other} waits for a run of {tree}. If no reply comes: {end}");
                return Some(Why::new("tree", text));
            }
            if owes(value) {
                let text = format!("{other} owes a round end in {tree}: {again}");
                owed = Some(Why::new("owed", text));
            }
        }
        owed
    }
}

fn merge(row: &mut Value, more: Value) {
    if let (Some(row), Value::Object(more)) = (row.as_object_mut(), more) {
        row.extend(more);
    }
}

/// The row of a note. None: its document says that it is over.
async fn note_row(
    hub: &dyn Hub,
    view: &View,
    contracts: &mut Contracts,
    note: Note,
) -> Result<Option<Value>> {
    let doc = hub.doc_get(&dispatch::note_key(&note.id)).await?;
    let readable = doc.as_ref().map(|doc| {
        doc.value["note"] == note.id.as_str()
            && contracts
                .check_value("doc.bridge.note.v1", &doc.value)
                .is_empty()
    });
    let read = doc.as_ref().filter(|_| readable == Some(true));
    if read.is_some_and(|doc| doc.value.get("end").is_some()) {
        return Ok(None);
    }
    let to = read.map_or(&note.seat, |doc| &doc.value["seat"]);
    let Some(seat) = seat_of(to) else {
        return Ok(None);
    };
    let revision = doc.as_ref().map(|doc| doc.revision.0);
    let at = revision.map_or("none".into(), |at| at.to_string());
    let why = view.why(&note, &seat, readable == Some(false), &at)?;
    let mut row = json!({"note":note.id,"seat":seat,"revision":revision,"waits":why.waits,
        "text":why.text});
    if let Some(msg) = hub.fetch(&note.id).await? {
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
    Ok(Some(row))
}

/// Read the hub, and say what stands there.
pub(super) async fn look(hub: &dyn Hub, contracts: &mut Contracts) -> Result<Done> {
    let feed = feed::read(hub, &FEED.map(String::from)).await?;
    let view = View::read(hub, &feed.events).await?;
    let hosts = view.hosts()?;
    let mut notes = Vec::new();
    for note in waiting(&feed.events) {
        notes.extend(note_row(hub, &view, contracts, note).await?);
    }
    let text = text(&view, &hosts, &notes, &feed);
    Ok(Done::new(json!({"hosts":hosts,"notes":notes}), text))
}

fn name_of(seat: &Value) -> String {
    let name = seat_of(seat).and_then(|seat| seat::key(&seat).ok());
    name.unwrap_or_else(|| seat.to_string())
}

/// The same for a person, with the command that ends each wait.
fn text(view: &View, hosts: &[Value], notes: &[Value], feed: &feed::Feed) -> String {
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
    for (name, (value, _)) in view.seats.iter().filter(|(_, (value, _))| !is_over(value)) {
        for ask in asks(value) {
            let task = dispatch::ask_task(value, ask);
            lines.push(format!(
                "{name} waits for its {} {}. If no reply comes: {}",
                ask["kind"].as_str().unwrap_or_default(),
                ask["id"].as_str().unwrap_or_default(),
                ways::end_wait(name, &ask["id"], &task)
            ));
        }
    }
    for note in notes {
        let at = note["revision"].as_u64();
        lines.push(format!(
            "note {} --at {} for {}, {}: {}",
            note["note"].as_str().unwrap_or_default(),
            at.map_or("none".into(), |at| at.to_string()),
            name_of(&note["seat"]),
            note["waits"].as_str().unwrap_or_default(),
            note["text"].as_str().unwrap_or_default()
        ));
    }
    if notes.is_empty() {
        lines.push("no note that a bridge took waits".into());
    }
    lines.push("Not listed: a note that no bridge has taken yet.".into());
    if !feed.gaps.is_empty() {
        let gone: u64 = feed.gaps.iter().map(|(first, last)| last - first + 1).sum();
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

    const TURN: &str = "20261219T120000Z-one-review-demo-13-1";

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
            let hub = self.p.connect("operator");
            let done = look(&*hub, &mut self.contracts).await.unwrap();
            let record = json!({"args":["--json"],"exit":0,"result":done.value});
            let wrong = self.contracts.check_value("cmd.bridge.status.v1", &record);
            assert!(wrong.is_empty(), "{wrong:?}: {record}");
            done
        }
    }

    fn note<'a>(done: &'a Done, id: &str) -> &'a Value {
        let notes = list(&done.value, "notes");
        notes.iter().find(|n| n["note"] == id).expect(id)
    }

    /// The bridge of host two gave its last sign an hour ago. Its worker's note is listed
    /// with the revision that a drop takes, and one that was moved is with its next seat.
    #[tokio::test(start_paused = true)]
    async fn the_notes_of_a_seat_whose_bridge_is_away_are_listed_with_the_way_past_them() {
        let mut rig = Rig::new().await;
        rig.alive("two").await;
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

        let done = rig.look().await;
        assert_eq!(list(&done.value, "notes").len(), 2, "{}", done.value);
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
        assert_eq!(hosts[1]["down_since"], hosts[1]["updated_at"]);
        assert_eq!(hosts[1]["seats"][0]["account"], "login");
        assert!(done.text.contains("note none --at none"), "{}", done.text);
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
        let held = json!({"host":"one","seat":worker("impl", 14),"role":"implementor",
            "state":"held","task":task(14),
            "held":{"id":7,"rules":3,"reason":"maintenance","queued":1}});
        let event = Draft::new("evt.bridge.seat", held);
        rig.bridge.publish(event).await.unwrap();
        let topic = json!({"kind":"topic","name":"desk","repo":"demo","issue":15});
        for (id, seat) in [
            ("wait", worker("impl", 12)),
            ("busy", worker("review", 13)),
            ("tree", worker("impl", 13)),
            ("held", worker("impl", 14)),
            ("topic", topic),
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
            ("held", "held", "held by hold 7 (maintenance)"),
            ("topic", "wait", "end wait desk a-2 --task demo#15 --reason"),
        ] {
            let row = note(&done, id);
            assert_eq!(row["waits"], waits, "{row}");
            assert!(row["text"].as_str().unwrap().contains(part), "{row}");
        }
        assert_eq!(note(&done, "topic")["ask"], "a-2");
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
                ("worker.review.demo.13", "busy"),
            ]
        );
    }
}
