//! The way `seat-renew` (override.bridge.v2): past a seat's document that cannot be
//! read. The raw document is kept whole first. Then each part of it that reads is written
//! again as it was, and the rest is dropped and named in the document's `renewed`.
use super::*;
use crate::timeline::Line;
use kit::hub::{is_host, is_id, key_token, nats::MAX_DOC_BYTES};
use std::collections::BTreeSet;

/// The fields that are read row by row.
const ROWED: [&str; 5] = ["bindings", "turns", "asks", "topics", "events"];
/// Without one of these it is not known which binding is in force.
const FORCE: [&str; 5] = ["bindings", "voided", "ended", "closing", "cleared"];
/// The bounds that `override-record.v1` gives for what a way set aside.
const ENTRIES: usize = 64;
const ENTRY: usize = 256;

const TURN: &str = "evt.bridge.turn";
const DECISION: &str = "evt.coordinator.decision";
/// What the deputy says to a person: each is staged in its document, and counts as speech.
const SAID: [&str; 2] = ["evt.roles.question", "evt.roles.proposed"];
const STATED: &str = "evt.bridge.seat";
/// What a bridge states of a seat only while no turn of it runs.
const AT_REST: [&str; 6] = ["idle", "waiting", "limited", "held", "stopped", "off"];
/// The fields that the contract names, which are the first where not each name has room.
const NAMED: [&str; 13] = [
    "turn", "turns", "bindings", "voided", "ended", "closing", "cleared", "asks", "topics",
    "handoff", "events", "serving", "renewed",
];
/// How long the hub keeps an event (kit, README), and a second, as a stamp has no part of one.
const KEPT: chrono::TimeDelta = chrono::TimeDelta::seconds(14 * 86_400 + 1);
/// What stands for the names that have no room.
const REST: &str = "other";

/// The seat that the override names, by its key or its parts.
fn named(ov: &Override) -> std::result::Result<Seat, String> {
    match (&ov.item.id, ov.item.extra.get("seat")) {
        (Some(key), _) => Seat::from_key(key),
        (None, Some(parts)) => serde_json::from_value(parts.clone()).map_err(|e| e.to_string()),
        (None, None) => Err("it names no seat".into()),
    }
}

/// Whether the part `field`, or a row of it, was dropped.
fn dropped(lost: &[String], field: &str) -> bool {
    lost.iter().any(|part| {
        let row = part.strip_prefix(field);
        row.is_some_and(|row| row.is_empty() || row.starts_with('['))
    })
}

/// The name of a dropped field, as the contract takes it. One that it does not take has a
/// name of its own all the same: [`lines`] says which field that is.
fn part(field: &str) -> String {
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    let named = field.len() <= 64
        && field.starts_with(|c: char| c.is_ascii_lowercase())
        && field.chars().all(word);
    if named {
        return field.into();
    }
    let digest = format!("{:x}", Sha256::digest(field));
    format!("other_{}", &digest[..16])
}

/// A binding's number. The last of all is none: no bind could follow it.
fn number(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| (1..u64::MAX).contains(n))
}

/// Whether the bridge's readers can use a part that the contract leaves open.
fn usable(field: &str, value: &Value) -> bool {
    match field {
        "serving" => value.as_str().is_some_and(is_host),
        "closing" => value["seq"].is_u64() && value["note"].is_string(),
        "cleared_by" => value["revision"].is_u64(),
        "life" => value.is_u64(),
        "overrides" => value.is_array(),
        "bindings" => value
            .as_array()
            .is_none_or(|rows| rows.iter().all(|row| number(&row["number"]).is_some())),
        _ => true,
    }
}

/// The highest binding number that the raw document has.
fn highest(raw: &Value) -> u64 {
    let bindings = list(raw, "bindings").iter().map(|row| &row["number"]);
    let ends = list(raw, "turns").iter().map(|end| &end["body"]["binding"]);
    let all = bindings.chain(list(raw, "voided")).chain(ends);
    let all = all.chain([&raw["turn"]["binding"]]);
    all.filter_map(number).max().unwrap_or(0)
}

fn push_id(ids: &mut Value, id: &Value) {
    if let Some(ids) = ids.as_array_mut() {
        ids.push(id.clone());
    }
}

/// As many of these names as have room, and `other` for the rest.
fn trimmed(names: &[String], mut room: usize) -> Vec<String> {
    // Each has its quotes and a comma.
    let size = |name: &str| name.len() + 3;
    if names.iter().map(|name| size(name)).sum::<usize>() <= room {
        return names.to_vec();
    }
    room = room.saturating_sub(size(REST));
    let mut kept: Vec<String> = Vec::new();
    for name in names {
        if size(name) > room {
            break;
        }
        room -= size(name);
        kept.push(name.clone());
    }
    kept.push(REST.into());
    kept
}

/// The names of the raw document's fields, but for those that its key gives.
fn fields(raw: &Value) -> impl Iterator<Item = String> {
    let fields = raw.as_object().into_iter().flatten();
    let fields = fields.filter(|(f, _)| !matches!(f.as_str(), "seat" | "repo" | "issue"));
    fields.map(|(field, _)| part(field))
}

/// Each name once, those of the contract first.
fn ordered(names: impl Iterator<Item = String>) -> Vec<String> {
    let names: BTreeSet<_> = names.collect();
    let known = |name: &String| NAMED.contains(&name.as_str());
    let (mut first, rest): (Vec<_>, Vec<_>) = names.into_iter().partition(known);
    first.extend(rest);
    first
}

/// The last place of what aged out: of the gap that the stream begins with, up to the last
/// event of the task that is known to be older than the hub keeps any. Places rise with time,
/// so each one before it is older too. What comes after it can have been lost while young,
/// before state saw it.
fn aged(feed: &feed::Feed, line: &Line, now: Time) -> u64 {
    let old = line.rows.iter().filter(|row| now - row.at >= KEPT);
    let old = old.map(|row| row.place).max().unwrap_or(0);
    let mut aged = 0;
    for (first, last) in &feed.gaps {
        if *first != aged + 1 || feed.unread.contains(first) {
            break;
        }
        aged = *last;
    }
    aged.min(old)
}

/// How many places after `place` the hub does not show. Each can have had one number.
fn hidden(gaps: &[(u64, u64)], place: u64) -> u64 {
    let after = gaps.iter().filter(|(_, last)| *last > place);
    after
        .map(|(first, last)| last - (*first).max(place + 1) + 1)
        .fold(0, u64::saturating_add)
}

/// `what` and these parts, on as many lines as they need, but at most `room`. How many
/// parts are not there.
fn packed(what: &str, parts: &[String], room: usize) -> (Vec<String>, usize) {
    let mut lines: Vec<String> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if let Some(line) = lines.last_mut()
            && line.chars().count() + part.chars().count() + 2 <= ENTRY
        {
            line.push_str(", ");
            line.push_str(part);
            continue;
        }
        if lines.len() == room {
            return (lines, parts.len() - i);
        }
        lines.push(format!("{what}: {part}"));
    }
    (lines, 0)
}

/// The dropped parts for a reader: rows that follow each other as one stretch, and a field
/// whose name the contract does not take with that name.
fn shown(lost: &[&str], raw: &Value) -> Vec<String> {
    let row = |part: &str| {
        let (field, row) = part.strip_suffix(']')?.split_once('[')?;
        Some((field.to_owned(), row.parse::<usize>().ok()?))
    };
    let names = raw.as_object().into_iter().flatten().map(|(name, _)| name);
    let odd: BTreeMap<_, _> = names.map(|name| (part(name), name)).collect();
    let mut shown = Vec::new();
    let mut i = 0;
    while i < lost.len() {
        let first = lost[i];
        let mut last = i;
        if let Some((field, n)) = row(first) {
            let next = |at: usize| Some((field.clone(), n + at - i));
            while last + 1 < lost.len() && row(lost[last + 1]) == next(last + 1) {
                last += 1;
            }
        }
        if last > i + 1 {
            shown.push(format!("{first} to {}", lost[last]));
            i = last + 1;
            continue;
        }
        let named = odd.get(first);
        shown.push(match named {
            Some(name) if *name != first => {
                let name: String = name.chars().take(64).collect();
                let name: String = json!(name).to_string().chars().take(160).collect();
                format!("{first} (the field {name})")
            }
            _ if first == REST => "more fields, which the old document names".into(),
            _ => first.into(),
        });
        i += 1;
    }
    shown
}

/// What the rewrite set aside, for the record: what somebody has to act on is first. There
/// is room for two lines more.
fn lines(seat: &Seat, lost: &[&str], raw: &Value) -> Vec<String> {
    const UNNAMED: &str = "a host that its row does not name";
    let mut lines: Vec<String> = Vec::new();
    let names: Vec<String> = lost.iter().map(|part| (*part).to_owned()).collect();
    if FORCE.iter().any(|field| dropped(&names, field)) {
        match seat {
            Seat::Worker { .. } => lines.push(
                "the binding in force: the coordinator binds the worker again, or \
                 `hgl-ai coordinator override step` does"
                    .into(),
            ),
            Seat::Topic { .. } => lines
                .push("the binding in force: the bridge of its control seat binds it again".into()),
            Seat::Control { .. } => {}
        }
    }
    // The host of each dropped end, where the row still says it.
    let ends = list(raw, "turns");
    let mut hosts = BTreeSet::new();
    for part in lost {
        let Some(row) = part.strip_prefix("turns") else {
            continue;
        };
        let row = row.trim_matches(|c: char| matches!(c, '[' | ']'));
        let rows = match row.parse::<usize>() {
            Ok(at) => ends.get(at..=at).unwrap_or_default(),
            Err(_) => ends,
        };
        let host = |row: &Value| {
            let host = row["body"]["host"].as_str().filter(|host| is_host(host));
            host.unwrap_or(UNNAMED).to_owned()
        };
        hosts.extend(rows.iter().map(host));
        if rows.is_empty() {
            hosts.insert(UNNAMED.to_owned());
        }
    }
    let task = seat::task(seat);
    let tree = match (task["repo"].as_str(), task["issue"].as_u64()) {
        (Some(repo), Some(issue)) => format!("the tree of {repo}#{issue}"),
        _ => "a tree".into(),
    };
    let hosts: Vec<_> = hosts.into_iter().collect();
    let what = format!("{tree} may hold work that was not pushed, on");
    let (trees, more) = packed(&what, &hosts, ENTRIES / 2);
    lines.extend(trees);
    if more > 0 {
        lines.push(format!(
            "{tree} may hold such work on {more} more hosts: `turns` of the old document has them"
        ));
    }
    let room = ENTRIES - 3 - lines.len();
    let (parts, more) = packed("dropped", &shown(lost, raw), room);
    lines.extend(parts);
    if more > 0 {
        lines.push(format!(
            "dropped: {more} more parts: `renewed` in the seat's document, or the old one, has them"
        ));
    }
    lines
}

/// Every part of the raw document, for a reader: what a rewrite lost that names not each.
pub(in super::super) fn every_part(raw: &Value) -> Vec<String> {
    let names = ordered(fields(raw));
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    shown(&names, raw)
}

/// The rewritten document as it is made.
struct Draw<'a> {
    bus: &'a Bus,
    seat: &'a Seat,
    name: String,
    raw: &'a Value,
    /// What the key alone gives.
    base: Value,
    next: Value,
    lost: Vec<String>,
    /// The hub's events on turns and bindings, and the deputy's words, read once.
    feed: Option<feed::Feed>,
    /// Read with them, for a worker or a topic.
    line: Option<Line>,
    /// The turn got an end, and the hub can have had another.
    unsure: bool,
}

impl<'a> Draw<'a> {
    fn new(bus: &'a Bus, seat: &'a Seat, raw: &'a Value) -> Result<Self> {
        let name = seat::key(seat)?;
        let mut base = json!({ "seat": seat });
        if seat::is_bound(&name) {
            let task = seat::task(seat);
            base["repo"] = task["repo"].clone();
            base["issue"] = task["issue"].clone();
            base["bindings"] = json!([]);
        }
        Ok(Self {
            bus,
            seat,
            name,
            raw,
            next: base.clone(),
            base,
            lost: Vec::new(),
            feed: None,
            line: None,
            unsure: false,
        })
    }

    fn bound(&self) -> bool {
        seat::is_bound(&self.name)
    }

    fn reads(&self, value: &Value) -> bool {
        seat::check(self.bus, &self.name, None, value).is_ok()
    }

    /// Whether the contract and the bridge's own readers take this part alone.
    fn takes(&self, field: &str, value: Value) -> bool {
        if !usable(field, &value) {
            return false;
        }
        let mut alone = self.base.clone();
        alone[field] = value;
        self.reads(&alone)
    }

    /// Keep each part that reads, but for the turn, which is read with its binding.
    fn keep_parts(&mut self) {
        let raw = self.raw;
        let Some(fields) = raw.as_object() else {
            // Nothing says what was there.
            let rows = ROWED.iter().filter(|field| match **field {
                "bindings" => self.bound(),
                "topics" => !self.bound(),
                _ => true,
            });
            self.lost = rows.map(|field| (*field).to_owned()).collect();
            return;
        };
        if self.bound() && !fields.contains_key("bindings") {
            self.lose("bindings".into());
        }
        for (field, value) in fields {
            if matches!(field.as_str(), "seat" | "repo" | "issue" | "turn") {
                continue;
            }
            let rowed = ROWED.contains(&field.as_str()) && (self.bound() || field != "bindings");
            if let (true, Some(rows)) = (rowed, value.as_array()) {
                let mut kept = Vec::new();
                for (i, row) in rows.iter().enumerate() {
                    if self.takes(field, json!([row])) {
                        kept.push(row.clone());
                    } else {
                        self.lose(format!("{field}[{i}]"));
                    }
                }
                self.next[field] = json!(kept);
            } else if !rowed && self.takes(field, value.clone()) {
                self.next[field] = value.clone();
            } else {
                self.lose(part(field));
            }
        }
    }

    fn lose(&mut self, part: String) {
        if !self.lost.contains(&part) {
            self.lost.push(part);
        }
    }

    async fn read_events(&mut self) -> Result<()> {
        if self.feed.is_none() {
            let kinds = [[TURN, DECISION, STATED].as_slice(), &SAID].concat();
            let kinds: Vec<_> = kinds.into_iter().map(str::to_owned).collect();
            self.feed = Some(feed::read(&*self.bus.hub, &kinds).await?);
            self.line = Line::read(self.bus, &seat::task(self.seat)).await?;
        }
        Ok(())
    }

    /// Whether `msg` is a bridge's event on a turn of this seat.
    fn of_turn(&self, msg: &Message) -> bool {
        let from = msg.env.sender.strip_prefix("bridge.");
        let schema = match msg.env.v {
            2 => "evt.bridge.turn.v2",
            3 => "evt.bridge.turn.v3",
            _ => return false,
        };
        msg.env.kind == TURN
            && from.is_some_and(is_host)
            && msg.body["seat"] == json!(self.seat)
            && self.bus.check(schema, &msg.body).is_ok()
    }

    /// Whether the hub has a message under this id, or the document an end.
    async fn taken(&self, id: &str) -> Result<bool> {
        if list(&self.next, "turns").iter().any(|end| end["id"] == id) {
            return Ok(true);
        }
        match self.bus.hub.fetch(id).await {
            // Another unit's message.
            Err(HubError::Denied { .. }) => Ok(true),
            found => Ok(found?.is_some()),
        }
    }

    async fn note(&self, id: &str) -> Result<Option<Message>> {
        match self.bus.hub.fetch(id).await {
            Err(HubError::Denied { .. }) => Ok(None),
            found => Ok(found?.filter(|msg| msg.env.kind.starts_with("note."))),
        }
    }

    /// The published events on this seat's turns that are of one of these phases.
    fn stated(&self, phases: &'static [&'static str]) -> impl Iterator<Item = &Message> {
        let events = self.feed.iter().flat_map(|feed| &feed.events);
        events.filter(move |msg| {
            let phase = msg.body["phase"].as_str();
            phase.is_some_and(|phase| phases.contains(&phase)) && self.of_turn(msg)
        })
    }

    /// The published end of the turn `id`, under whatever id it went out.
    fn end_of(&self, id: &Value) -> Option<&Message> {
        self.stated(&["ended", "failed"])
            .find(|msg| msg.body["id"] == *id)
    }

    fn gaps(&self) -> &[(u64, u64)] {
        self.feed
            .as_ref()
            .map_or(&[][..], |feed| feed.gaps.as_slice())
    }

    /// How many events of these kinds there can have been on the task after `place` that the
    /// hub shows no more. State read what aged out while the hub had it, so there its timeline
    /// says which. Each other hidden place can have had one: state may not have seen it.
    fn unseen(&self, place: u64, kinds: &[&str]) -> u64 {
        let gaps = self.gaps();
        let (Some(feed), Some(line)) = (&self.feed, &self.line) else {
            return hidden(gaps, place);
        };
        let aged = aged(feed, line, self.bus.hub.clock().now());
        let rows = line.rows.iter().filter(|row| {
            row.place > place && row.place <= aged && kinds.contains(&row.kind.as_str())
        });
        let known = rows.count() as u64;
        known.saturating_add(hidden(gaps, place.max(aged)))
    }

    /// The seat's first start after `place`. The run alone of an owed round end can start before
    /// the end of the turn that owes it. It has no note, and names the end that it is for: it
    /// counts only where that is known to be another turn's. A close that runs again has no
    /// note either, and names none.
    fn next_start(&self, place: u64) -> Option<u64> {
        let known = |end: &Value| {
            let mut ends = list(&self.next, "turns").iter();
            ends.any(|row| row["id"] == *end)
                || self
                    .stated(&["ended", "failed"])
                    .any(|msg| *end == msg.env.id)
        };
        let mut starts = self.stated(&["started"]).filter(|msg| {
            let alone = list(&msg.body, "notes").is_empty()
                && msg.body.get("override").is_none()
                && msg.body.get("mend").is_none();
            !alone || msg.body.get("from_turn").is_none_or(known)
        });
        let next = starts.find(|msg| msg.place.seq > place);
        next.map(|msg| msg.place.seq)
    }

    /// The first place after the start `began` that shows that its turn was over: the seat's
    /// next start, or a statement that it is at rest or runs another turn. A bridge makes
    /// neither before the end is out, but for a turn that owes a round end after a restart:
    /// its seat can be stated at rest until the run alone of that.
    fn at_rest(&self, began: &Message) -> Option<u64> {
        let place = began.place.seq;
        let owes = work::round(&began.body);
        let mut events = self.feed.iter().flat_map(|feed| &feed.events);
        let stated = events.find(|msg| {
            let turn = &msg.body["turn"]["id"];
            let state = msg.body["state"].as_str().unwrap_or_default();
            msg.env.kind == STATED
                && msg.place.seq > place
                && msg.env.sender.strip_prefix("bridge.").is_some_and(is_host)
                && msg.body["seat"] == json!(self.seat)
                && ((AT_REST.contains(&state) && !owes)
                    || (state == "busy" && turn.is_string() && *turn != began.body["id"]))
        });
        let stated = stated.map(|msg| msg.place.seq);
        stated.into_iter().chain(self.next_start(place)).min()
    }

    /// Whether the turn that `start` began had an end that the hub shows no more. `end_id`:
    /// the end's own id, where the document has it. A gap alone does not say so: the document
    /// has the turn, which it loses as its end is decided.
    fn over(&self, start: &Message, end_id: Option<&str>) -> bool {
        let place = start.place.seq;
        let listed = |id: &str| {
            let mut rows = self.line.iter().flat_map(|line| &line.rows);
            rows.any(|row| row.place > place && row.id == id && row.kind == TURN)
        };
        let mut gaps = self.gaps().iter();
        end_id.is_some_and(listed)
            || self
                .at_rest(start)
                .is_some_and(|rest| gaps.any(|(first, last)| *last > place && *first < rest))
    }

    /// Whether the new document has the end of the turn `id`.
    fn has_end(&self, id: &Value) -> bool {
        let mut ends = list(&self.next, "turns").iter();
        ends.any(|end| end["body"]["id"] == *id)
    }

    /// The published start of the document's turn, which cannot be read. Its ids can be
    /// damaged too, so one with no end counts first: one that they name, else the last.
    fn started(&self) -> Option<&Message> {
        let turn = &self.raw["turn"];
        let named = |msg: &&Message| {
            let id = &msg.body["id"];
            *id == turn["id"] || *id == turn["start"]["id"]
        };
        let starts: Vec<_> = self.stated(&["started"]).collect();
        let open = |msg: &&Message| {
            let id = &msg.body["id"];
            !self.has_end(id) && self.end_of(id).is_none()
        };
        // The end of one that nothing names can be where the hub shows nothing. An id that
        // another event has is a damaged one.
        let mut events = self.feed.iter().flat_map(|feed| &feed.events);
        let end_id = turn["end_id"].as_str().filter(|id| is_id(id));
        let end_id = end_id.filter(|id| !events.any(|msg| msg.env.id == *id));
        let sure = |msg: &&Message| open(msg) && !self.over(msg, end_id);
        let all = || starts.iter().copied();
        all()
            .find(|msg| named(msg) && open(msg))
            .or_else(|| all().rev().find(sure))
            .or_else(|| all().find(named))
    }

    /// The turn that the event `began` states, with what else its end needs. The raw one is
    /// not to be trusted, so all of that is from what the hub has.
    async fn turn_of(&self, began: &Message) -> Result<Value> {
        let start = &began.body;
        let id = start["id"].as_str().context("no turn id")?;
        let notes = list(start, "notes").iter();
        let notes: Vec<_> = notes.map(|note| note["id"].clone()).collect();
        let mut turn = json!({"id":id,"started_at":start["started_at"],"notes":notes,
            "end_id":self.raw["turn"]["end_id"],"retained":true,"round":work::round(start),
            "start":start});
        for key in ["binding", "override", "mend"] {
            if let Some(value) = start.get(key) {
                turn[key] = value.clone();
            }
        }
        if let Some(about) = completion::turn_about(began, &start["task"]) {
            turn["about"] = json!(about);
        }
        let Some(note) = notes.first().and_then(Value::as_str) else {
            return Ok(turn);
        };
        let msg = self.note(note).await?;
        // What the note ended: as its statement says, by its closure of the task, and by the
        // proof that its admission would need.
        let mut answers = json!([]);
        if let Some(msg) = &msg {
            answers = dispatch::closed(&self.next, msg);
            for ask in list(&self.next, "asks") {
                match replies::prove(self.bus, &self.next, ask, msg).await {
                    Ok(Some(_)) => push_id(&mut answers, &ask["id"]),
                    Err(error) if error.is::<replies::Pending>() => {}
                    Ok(None) => {}
                    Err(error) if outage::away(&error) => return Err(error),
                    Err(error) => {
                        let why = refusals::unread(&error);
                        tracing::warn!("a reply to {} proves nothing: {why}", self.name)
                    }
                }
            }
        }
        let said = self.bus.hub.fetch(&completion::notice_id(id)).await?;
        let said = said.filter(|m| m.env.kind == "evt.bridge.note" && m.body["turn"] == id);
        if let Some(ask) = said.and_then(|m| m.env.about).and_then(|about| about.ask) {
            push_id(&mut answers, &json!(ask));
        }
        turn["answers"] = answers;
        if self.bound() {
            let first = &start["notes"][0];
            let closure = matches!(first["kind"].as_str(), Some("landed" | "closed"));
            match &msg {
                Some(msg) if work::ends_task(msg, self.seat) => {
                    turn["ends_task"] = json!(msg.place.seq);
                    turn["closing_note"] = msg.to_json();
                }
                None if closure && first["from"] == "coordinator" && first["seq"].is_u64() => {
                    turn["ends_task"] = first["seq"].clone();
                }
                _ => {}
            }
        }
        if start["role"] == deputy::ROLE {
            self.deputys(&mut turn, note, msg.as_ref(), began.place.seq)
                .await?;
        }
        Ok(turn)
    }

    /// What decides whether the note of a turn of the deputy runs again: whether that turn
    /// spoke, and whether it was the note's second.
    async fn deputys(
        &self,
        turn: &mut Value,
        note: &str,
        msg: Option<&Message>,
        began: u64,
    ) -> Result<()> {
        turn["notice"] = match msg {
            Some(msg) => completion::notice(&json!(self.seat), msg),
            None => json!({"note":note,"seat":self.seat,"state":"taken"}),
        };
        let key = dispatch::note_key(note);
        if let Some(doc) = self.bus.hub.doc_get(&key).await?
            && doc.value["end"]["kind"] == "turn"
            && doc.value["end"]["turn"] != turn["id"]
        {
            turn["again"] = json!({"note":note,"turn":doc.value["end"]["turn"]});
        }
        // The bridge names the note in each message of the deputy. An ask or a withdrawal has
        // no note: one that came before the next start is of this turn, as one runs at a time.
        let until = self.next_start(began).unwrap_or(u64::MAX);
        let events = self.feed.iter().flat_map(|feed| &feed.events);
        let out = events.filter(|m| {
            let own = m.env.from_seat().as_ref() == Some(self.seat)
                && m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
            SAID.contains(&m.env.kind.as_str())
                && (began..until).contains(&m.place.seq)
                && own
                && m.body.get("note").is_none_or(|of| of == note)
        });
        let mut spoke: Vec<_> = out.map(|m| json!(m.env.id)).collect();
        for draft in list(&self.next, "events") {
            if draft["turn"] == turn["id"] && !spoke.contains(&draft["id"]) {
                spoke.push(draft["id"].clone());
            }
        }
        turn["spoke"] = json!(spoke);
        Ok(())
    }

    /// The row of an end that the hub has already, and of its round end where that is done.
    fn row_of(&self, turn: &Value, stated: &Message) -> Result<Value> {
        let (id, body) = (&stated.env.id, stated.body.clone());
        let mut end = if self.bound() {
            let mut turn = turn.clone();
            turn["end_id"] = json!(id);
            work::row(&turn, body, false)
        } else {
            json!({"id":id,"body":body,"model_ran":false})
        };
        let fields = end.as_object_mut().context("no end")?;
        fields.remove("began");
        match completion::turn_about(stated, &stated.body["task"]) {
            Some(about) => {
                fields.insert("about".into(), json!(about));
            }
            None => {
                fields.remove("about");
            }
        }
        fields.insert("published".into(), json!(true));
        let done = self
            .stated(&["round-end-done"])
            .find(|msg| msg.body["from_turn"] == *id);
        if let (true, Some(done)) = (end["owed"].is_object(), done) {
            let mut row = json!({"id":done.env.id,"body":done.body,"published":true});
            if let Some(about) = completion::turn_about(done, &done.body["task"]) {
                row["about"] = json!(about);
            }
            end["owed"]["done"] = row;
        }
        Ok(end)
    }

    /// Give `turn` its end: the one that the hub has, else that it failed by a restart.
    /// False: the document cannot be read with it, or the hub had one that it shows no more,
    /// so that another would contradict it.
    async fn end(&mut self, mut turn: Value) -> Result<bool> {
        if self.has_end(&turn["id"]) {
            return Ok(true);
        }
        let mut next = self.next.clone();
        let mut unsure = false;
        let decided = if let Some(stated) = self.end_of(&turn["id"]) {
            let row = self.row_of(&turn, stated)?;
            push(&mut next, "turns", row).map(|()| next)
        } else {
            let id = turn["id"].as_str().context("no turn id")?.to_owned();
            let named = turn["end_id"].as_str();
            let mut named = named
                .filter(|end| is_id(end) && *end != id)
                .map(str::to_owned);
            if let Some(end) = &named
                && self.taken(end).await?
            {
                named = None;
            }
            let mut starts = self.stated(&["started"]);
            let start = starts.find(|msg| msg.body["id"] == *id);
            if start.is_some_and(|start| self.over(start, named.as_deref())) {
                return Ok(false);
            }
            // Then nothing shows an end, and nothing shows that there was none.
            unsure = start.is_some_and(|start| hidden(self.gaps(), start.place.seq) > 0);
            let end_id = match named {
                Some(end) => end,
                None => {
                    let own = format!("end-{:x}", Sha256::digest(&id));
                    if self.taken(&own).await? {
                        new_id()
                    } else {
                        own
                    }
                }
            };
            turn["end_id"] = json!(end_id);
            next["turn"] = turn;
            replies::commit(&seat::document(&self.name), &mut next);
            let out = TurnOut::failed("restart");
            if self.bound() {
                work::ended(&next, &out, None, true, self.bus.hub.clock().now())
            } else {
                // That takes out the ends that are marked, as the seat needs them no more.
                // Here each that reads stays.
                let mut ends = list(&next, "turns").to_vec();
                completion::decided(self.bus, next, &out).map(|mut next| {
                    ends.extend(list(&next, "turns").last().cloned());
                    next["turns"] = json!(ends);
                    next
                })
            }
        };
        let decided = decided.ok().filter(|next| self.reads(next));
        let done = decided.is_some();
        if let Some(next) = decided {
            self.next = next;
            self.unsure = unsure;
        }
        if unsure {
            self.lose("turn".into());
        }
        Ok(done)
    }

    /// Keep the turn, or give it its end. False: not every turn of the seat is in the new
    /// document as the hub or the old one has it.
    async fn settle_turn(&mut self, forced: bool) -> Result<bool> {
        let Some(turn) = self.raw.get("turn") else {
            return Ok(true);
        };
        let mut with = self.next.clone();
        with["turn"] = turn.clone();
        let reads = self.reads(&with);
        if reads && !forced {
            self.next = with;
            return Ok(true);
        }
        // It is given back, and ended nothing. What a topic's control seat waits for again is
        // that seat's to write, so there the turn stays for it.
        if let Some(undo) = give_back::marked(&with)?.filter(|_| reads) {
            if undo.parent.is_empty() {
                give_back::reopen(self.bus, &with).await?;
                give_back::take(&mut with)?;
            }
            self.next = with;
            return Ok(true);
        }
        self.read_events().await?;
        if reads {
            // Its binding is void, so no bridge would end it, and a bind waits for its end.
            // This bridge has the seat's lock, so it states the start too.
            let rules = self.bus.hub.doc_get(RULES).await?;
            let rules = rules.map_or(Value::Null, |rules| rules.value);
            match work::cut(self.bus, &with, &rules, true).await {
                Err(error) if outage::away(&error) => return Err(error),
                // The turn stays, so the document does too.
                Err(error) if seat::Unread::of(&error).is_some_and(|u| u.conflicts()) => {
                    return Err(error);
                }
                // It never ran, and its note starts another.
                Ok(Some(work::Cut::Not)) => {
                    self.lose("turn".into());
                    return Ok(false);
                }
                Ok(Some(work::Cut::Admitted(turn))) => {
                    // One that prepared nothing had no published start.
                    let whole = work::accepted(&turn);
                    if self.end(turn).await? {
                        if !whole {
                            self.lose("turn".into());
                        }
                        return Ok(whole);
                    }
                }
                Ok(None) | Err(_) => {}
            }
        }
        self.lose("turn".into());
        let Some(began) = self.started() else {
            return Ok(false);
        };
        let turn = self.turn_of(began).await?;
        self.end(turn).await
    }

    /// The highest binding number that was used, or can have been. The events count in every
    /// case: a list that was cut short looks whole.
    async fn highest(&mut self) -> Result<u64> {
        self.read_events().await?;
        let feed = self.feed.as_ref().context("no events")?;
        let mut known = highest(self.raw);
        let (mut top, mut last) = (0, 0);
        for msg in &feed.events {
            let binding = &msg.body["binding"];
            let (used, ended) = if msg.env.kind == DECISION {
                let to = serde_json::from_value::<Seat>(binding["worker"].clone());
                // A park that says what the task waits for binds nothing: every reader
                // refuses one with a binding, so its number was not used.
                let refused = msg.body["action"] == "park" && msg.body.get("for").is_some();
                let ours = msg.env.sender == "coordinator"
                    && !refused
                    && to.is_ok_and(|to| to == *self.seat);
                (ours.then(|| number(&binding["number"])), false)
            } else {
                let used = self.of_turn(msg).then(|| number(binding));
                (used, msg.body["phase"] != "started")
            };
            let Some(used) = used.flatten() else {
                continue;
            };
            known = known.max(used);
            // Numbers rise from one decision or start to the next. An end can be of an
            // earlier binding and come late, so it does not say how far they are.
            if !ended && used >= top {
                (top, last) = (used, msg.place.seq);
            }
        }
        // Each hidden event after that can have had one more.
        let above = known.saturating_add(self.unseen(last, &[DECISION, TURN]));
        Ok(above.min(u64::MAX - 1))
    }

    /// No number up to `highest` is given again: `voided` gets each that no binding has.
    /// Where the list has no room, which is what `list_all` false says, one void binding on
    /// `host`, the one that answers, stands for it. Its readers take only its number.
    fn void_unbound(next: &mut Value, highest: u64, host: &str, list_all: bool) -> Result<()> {
        let bindings = list(next, "bindings").iter();
        let kept: BTreeSet<_> = bindings.filter_map(|b| b["number"].as_u64()).collect();
        let mut voided = list(next, "voided").to_vec();
        let mut there = kept.clone();
        there.extend(voided.iter().filter_map(Value::as_u64));
        let missing = highest - there.range(..=highest).count() as u64;
        // Each takes two bytes or more.
        if missing == 0 || (list_all && missing <= MAX_DOC_BYTES as u64 / 2) {
            let unbound = (1..=highest).filter(|n| !there.contains(n));
            voided.extend(unbound.map(|n| json!(n)));
        } else if kept.last().is_none_or(|last| *last < highest) {
            voided.retain(|n| *n != highest);
            let row = json!({"number":highest,"host":host,"void":true});
            push(next, "bindings", row)?;
        }
        if !voided.is_empty() || next.get("voided").is_some() {
            next["voided"] = json!(voided);
        }
        Ok(())
    }

    /// The topics of a control seat are those whose documents are not cleared. The old list
    /// can have others.
    async fn list_topics(&mut self) -> Result<()> {
        let Seat::Control { name } = self.seat else {
            return Ok(());
        };
        let token = key_token(name).map_err(anyhow::Error::msg)?;
        let of = format!("{}topic.{token}.", seat::SEATS);
        let mut open = Vec::new();
        for key in self.bus.hub.doc_keys(&of).await? {
            let Ok(topic) = seat::parts(seat::name_of(&key)) else {
                continue;
            };
            let cleared = match self.bus.hub.doc_get(&key).await {
                // One that is no JSON is held, and stays listed.
                Err(HubError::Invalid(_)) => false,
                doc => doc?.is_none_or(|doc| doc.value["cleared"] == true),
            };
            if !cleared {
                open.push(topic);
            }
        }
        let had = self.next.get("topics").is_some();
        let mut topics = Vec::new();
        for (i, row) in list(self.raw, "topics").iter().enumerate() {
            let part = format!("topics[{i}]");
            // One that does not read is written anew.
            let topic = serde_json::from_value::<Seat>(row.clone()).ok();
            let topic = topic.filter(|_| !self.lost.contains(&part));
            match open.iter().position(|open| Some(open) == topic.as_ref()) {
                Some(at) => {
                    open.remove(at);
                    topics.push(row.clone());
                }
                None => self.lose(part),
            }
        }
        topics.extend(open.iter().map(|topic| json!(topic)));
        if had || !topics.is_empty() {
            self.next["topics"] = json!(topics);
        }
        Ok(())
    }

    /// The document that takes the place of the raw one, which was at `at`.
    async fn finish(mut self, at: Revision, request: &str) -> Result<Value> {
        self.keep_parts();
        let bound = self.bound();
        let forced = bound && FORCE.iter().any(|field| dropped(&self.lost, field));
        if forced {
            let rows = self.next["bindings"].as_array_mut();
            for binding in rows.into_iter().flatten() {
                binding["void"] = json!(true);
            }
        }
        let turn = self.settle_turn(forced).await?;
        let used = if bound { self.highest().await? } else { 0 };
        self.list_topics().await?;
        let whole = turn
            && !self.unsure
            && self.raw.is_object()
            && !dropped(&self.lost, "turns")
            && !dropped(&self.lost, "renewed");
        let renewed = |whole: bool, lost: &[String]| json!({"request":request,"revision":at.0,"turns_whole":whole,"lost":lost});
        let host = self.bus.host()?;
        let fits = |next: &Value| recovery::seat_write_fits(next, at);
        // No part that reads goes to make room for the list of numbers.
        for list_all in [true, false] {
            let mut next = self.next.clone();
            Self::void_unbound(&mut next, used, host, list_all)?;
            push(&mut next, "renewed", renewed(whole, &self.lost))?;
            if fits(&next)? && self.reads(&next) {
                return Ok(next);
            }
        }
        // Too large, or its parts do not read together: this always gets past.
        // A field that is lost whole is named once, without its rows.
        let lost = std::mem::take(&mut self.lost).into_iter();
        let lost = lost.filter(|part| !part.contains('['));
        let names = ordered(lost.chain(fields(self.raw)));
        for list_all in [true, false] {
            let mut least = self.base.clone();
            Self::void_unbound(&mut least, used, host, list_all)?;
            // As many names as have room beside the numbers, the row and the write's header.
            let row = renewed(false, &[]).to_string().len();
            let taken = least.to_string().len() + row + 256;
            let lost = trimmed(&names, MAX_DOC_BYTES.saturating_sub(taken));
            push(&mut least, "renewed", renewed(false, &lost))?;
            if fits(&least)? {
                return Ok(least);
            }
        }
        anyhow::bail!("the least document of {} does not fit", self.name)
    }
}

impl Ways {
    pub(super) async fn renew(&self, req: &Message, ov: &Override) -> Result<Option<WayOutcome>> {
        let own = self.bus.host()?;
        let request = req.env.id.as_str();
        let seat = match named(ov) {
            Ok(seat) => seat,
            Err(why) => return refused(format!("the item is no seat: {why}")),
        };
        let name = seat::key(&seat)?;
        let key = seat::document(&name);
        let host = ov.item.extra.get("host").and_then(Value::as_str);
        if host != Some(own) {
            return refused(format!(
                "the request names {}, and this is the bridge of {own}: \
                 `hgl-ai bridge override` asks the bridge of --host",
                host.unwrap_or("no host")
            ));
        }
        let copy = format!("{BEFORE}{request}");
        let mut wrote = None;
        // Another bridge of this host can have the seat, and run a turn of it that this one
        // does not know of. Only the one that has its lock writes: until that is this one, the
        // request is asked again. The document is read once the lock is held.
        let mut lock = None;
        loop {
            if lock.is_none() {
                let locks = &self.bus.bound.locks;
                lock = locks.share(&self.data, &seat::lock(&seat)?)?;
            }
            let live = match self.bus.hub.doc_get(&key).await {
                Err(error @ HubError::Invalid(_)) => {
                    let unread = seat::Unread::undecoded(&key, error);
                    return refused(format!("{unread}, so no way takes it"));
                }
                live => live?,
            };
            let Some(doc) = live else {
                return refused(format!("there is no {key}, so nothing to renew"));
            };
            let at = doc.revision;
            // The rewrite adds its row as the last, at a later revision than it names. Another
            // row can say the same. Only with the copy that went before it is it this one's.
            let mut rows = list(&doc.value, "renewed").iter().rev();
            let row = rows.find(|row| {
                let asked = row["revision"].as_u64().filter(|asked| *asked < at.0);
                row["request"] == request
                    && asked.is_some_and(|asked| ov.item.at == Some(At::Revision(asked)))
            });
            if let Some(row) = row
                && let Some(kept) = self.bus.hub.doc_get(&copy).await?
            {
                if lock.is_none() {
                    return Ok(None);
                }
                return self.renewed(&doc, &seat, (row, kept.value), wrote).await;
            }
            if seat::check(&self.bus, &name, Some(at), &doc.value).is_ok() {
                return refused(format!(
                    "this bridge can read {key}, at revision {}: nothing is renewed",
                    at.0
                ));
            }
            if ov.item.at != Some(At::Revision(at.0)) {
                return refused(format!(
                    "{key} changed since it was read: look again, it is now --at {}",
                    at.0
                ));
            }
            if lock.is_none() {
                return Ok(None);
            }
            if self.waiting.runs(&self.bus, &name).await {
                return refused(format!(
                    "a turn of {name} runs here: ask again after its end"
                ));
            }
            if matches!(seat, Seat::Control { .. })
                && self.bus.hub.clock().now() - doc.created < activity::GAP
            {
                let fields = doc.value.as_object();
                let serving = fields.map(|fields| fields.get("serving"));
                // No lease is nobody's. One that cannot be read may be another's.
                let elsewhere = serving.is_none_or(|s| s.is_some_and(|s| *s != *own));
                if elsewhere {
                    return refused(format!(
                        "the bridge of another host may still serve {name}: {key} was written \
                         less than {} s ago. Ask again after that",
                        activity::GAP.num_seconds()
                    ));
                }
            }
            // A try before this can have kept it: it had the same revision, so one value.
            self.keep(&copy, doc.value.clone()).await?;
            let draw = Draw::new(&self.bus, &seat, &doc.value)?;
            let next = match draw.finish(at, request).await {
                Err(error) if seat::Unread::of(&error).is_some() => {
                    return refused(format!("{error}, so nothing is renewed"));
                }
                next => next?,
            };
            self.bus.check("doc.bridge.seat.v3", &next)?;
            match self.bus.put(&key, next, Some(at)).await {
                Ok(revision) => wrote = Some(revision),
                // Read again: the revision that the operator named is gone.
                Err(HubError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// The document `doc` has the rewrite of this request, by its `row`. It is done once the
    /// ends that it has are out: with a void binding, or no lease, no bridge may state them.
    async fn renewed(
        &self,
        doc: &Doc,
        seat: &Seat,
        (row, before): (&Value, Value),
        wrote: Option<Revision>,
    ) -> Result<Option<WayOutcome>> {
        let name = seat::key(seat)?;
        if seat::is_bound(&name) {
            let record = self.bus.bound.open(&name);
            let mut record = record.lock().await;
            seat::read(&self.bus, &mut record).await?;
            work::publish_ends(&self.bus, &mut record).await?;
        } else {
            // The bridge with the lease is the one writer, so it marks them.
            for end in list(&doc.value, "turns") {
                if end["published"] == false {
                    let id = end["id"].as_str().context("no end id")?;
                    let about = completion::stored_about(end)?;
                    self.bus
                        .publish_about(TURN, 3, id, &end["body"], about.as_ref())
                        .await?;
                }
            }
        }
        let lost = list(row, "lost").iter().filter_map(Value::as_str);
        let mut lost: Vec<_> = lost.map(str::to_owned).collect();
        if lost.last().is_some_and(|last| last == REST) {
            // Not each had room there. Then every field was lost, and the copy has them.
            lost = ordered(fields(&before));
        }
        let lost: Vec<_> = lost.iter().map(String::as_str).collect();
        // Both whole: the kit keeps in parts what the record has no room for.
        let changed = Changed {
            set_aside: lines(seat, &lost, &before),
            before: Some(before),
            after: Some(json!({ "renewed": row })),
            revision: wrote.map(|revision| revision.0),
            ..Default::default()
        };
        done(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "doc.bridge.seat.worker.impl.demo.12";
    const T1: &str = "20261219T120000Z-one-1";
    const T2: &str = "20261219T120000Z-one-2";

    /// One bridge with a worker's document, and the coordinator.
    struct R {
        p: kit::testing::player::Player,
        data: tempfile::TempDir,
        ways: Ways,
    }

    impl R {
        fn new() -> Self {
            let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
            let contracts = Contracts::open(&["../../contracts".into()]).unwrap();
            let bus = Bus {
                hub: Arc::new(p.hub.connect("bridge.one")),
                contracts: Arc::new(Mutex::new(contracts)),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            };
            let data = tempfile::tempdir().unwrap();
            let ways = Ways {
                bus,
                data: data.path().into(),
                tree: Arc::new(ScriptedTree(Arc::new(|_| (0, Value::Null)))),
                shown: Default::default(),
                waiting: Default::default(),
            };
            Self { p, data, ways }
        }

        async fn state(&self, id: &str, body: Value) -> kit::Place {
            let draft = Draft::new(TURN, body).v(2).id(id);
            self.ways.bus.hub.publish(draft).await.unwrap().place
        }

        async fn decide(&self, number: u64) -> kit::Place {
            let body = decision(number);
            let bus = &self.ways.bus;
            bus.check("evt.coordinator.decision.v2", &body).unwrap();
            self.decided(body).await
        }

        async fn decided(&self, body: Value) -> kit::Place {
            let hub = self.p.hub.connect("coordinator");
            let draft = Draft::new(DECISION, body).v(2);
            hub.publish(draft).await.unwrap().place
        }

        /// State's timeline of the task, folded through the place `through`.
        async fn timeline(&self, rows: &[(u64, &str)], through: u64) {
            let at = utc_stamp(self.ways.bus.hub.clock().now());
            let row = |(place, kind): &(u64, &str)| {
                json!({"place":place,"id":format!("row-{place}"),"kind":kind,
                    "at":at,"state":"CODING"})
            };
            let rows: Vec<_> = rows.iter().map(row).collect();
            let doc = json!({"repo":"demo","issue":12,"rows":rows,
                "folded":{"place":through,"id":"last"}});
            let state = self.p.hub.connect("state");
            let key = "doc.state.timeline.demo.12";
            state.doc_create(key, doc).await.unwrap();
        }

        async fn write(&self, raw: &Value) -> Revision {
            let hub = &self.ways.bus.hub;
            hub.doc_create(KEY, raw.clone()).await.unwrap()
        }

        async fn go(&self, at: Revision) -> Option<WayOutcome> {
            let body = json!({"way":SEAT_RENEW,"reason":"it stands still",
                "item":{"id":"worker.impl.demo.12","at":at.0,"host":"one"}});
            let ov: Override = serde_json::from_value(body.clone()).unwrap();
            let draft = Draft::new("req.bridge.override", body).v(2).id("r1");
            let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
            let place = kit::Place::new("requests", 1);
            self.ways.go(&Message { env, body, place }, &ov).await
        }

        async fn doc(&self) -> Value {
            self.ways.bus.hub.doc_get(KEY).await.unwrap().unwrap().value
        }

        /// The document that takes the place of `raw`.
        async fn renews(&self, raw: Value) -> Value {
            let at = self.write(&raw).await;
            let outcome = self.go(at).await;
            assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
            self.doc().await
        }

        /// The published ends of the turn `id`.
        fn ends(&self, id: &str) -> Vec<Message> {
            let stored = self
                .p
                .hub
                .stored()
                .into_iter()
                .filter(|s| s.subject == TURN);
            let mut events: Vec<_> = stored.map(|s| s.decode().unwrap()).collect();
            events.retain(|m| m.body["id"] == id && m.body["phase"] != "started");
            events
        }
    }

    fn worker() -> Seat {
        Seat::from_key("worker.impl.demo.12").unwrap()
    }

    /// An assign that binds the worker.
    fn decision(number: u64) -> Value {
        json!({"trigger":0,"candidates":[],"state":"applied","to":null,"rule":"queue-assign",
            "action":"assign","reason":"first in the queue","binding":{"worker":worker(),
            "number":number,"host":"one","account":"login","model":"model-a"}})
    }

    /// A worker's document with an ask that its contract refuses.
    fn bad() -> Value {
        json!({"seat":worker(),"repo":"demo","issue":12,"asks":[{"id":"q"}],
            "bindings":[{"number":1,"host":"one"}]})
    }

    /// A bad document as large as one can be, with names that are nearly all of it.
    fn many() -> Value {
        let mut raw = bad();
        raw["bindings"] = json!([{"number":10_000}]);
        raw["turns"] = json!([{"id":"end-1","body":ended(T1),"model_ran":true,
            "published":true}]);
        let fields = raw.as_object_mut().unwrap();
        for n in 0..18_500 {
            fields.insert(format!("f{n:054}"), json!(0));
        }
        raw["pad"] = json!("");
        let room = MAX_DOC_BYTES - 60 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        raw
    }

    fn began(id: &str) -> Value {
        json!({"id":id,"started_at":"20261219T120000Z","seat":worker(),"phase":"started",
            "task":{"repo":"demo","issue":12},"notes":[{"id":"gone"}],"can_write":false,
            "host":"one","family":null,"binding":1})
    }

    fn ended(id: &str) -> Value {
        let mut end = began(id);
        end["phase"] = json!("ended");
        end["ended_at"] = json!("20261219T120100Z");
        end["duration_ms"] = json!(60000);
        end["outcome"] = json!("clean");
        end
    }

    #[test]
    fn the_highest_number_is_taken_from_wherever_the_document_has_one() {
        for (raw, found) in [
            (json!({"bindings":[]}), 0),
            (json!({"bindings":[{"number":1}],"voided":[2]}), 2),
            (json!({"bindings":[{"number":1},{"number":"2"}]}), 1),
            (json!({"bindings":[{"number":10_001}]}), 10_001),
            (json!({"bindings":[{"number":u64::MAX}],"voided":"2"}), 0),
            (json!({"bindings":[],"turn":{"binding":3}}), 3),
            (json!({"turns":[{"body":{"binding":4}}]}), 4),
            (json!("text"), 0),
        ] {
            assert_eq!(highest(&raw), found, "{raw}");
        }
    }

    #[test]
    fn names_that_have_no_room_are_other() {
        let names = ["aaa", "bbb", "ccc"].map(str::to_owned);
        assert_eq!(trimmed(&names, 18), names);
        assert_eq!(trimmed(&names, 17), ["aaa", "other"]);
        assert_eq!(trimmed(&names, 3), ["other"]);
    }

    #[test]
    fn only_the_hidden_places_after_the_last_number_count() {
        let gaps = [(1, 4), (6, 9), (12, 12)];
        for (place, places) in [(0, 9), (5, 5), (7, 3), (9, 1), (12, 0)] {
            assert_eq!(hidden(&gaps, place), places, "{place}");
        }
    }

    #[test]
    fn each_dropped_part_is_named_within_the_bounds_of_a_record() {
        let end = |host: &str| json!({"body":{"host":host}});
        let raw = json!({"turns":[end("host-b"),{"body":{}},end("host-a")],"Bad":1,"bad-key":2});
        let (first, second) = (part("Bad"), part("bad-key"));
        assert_ne!(first, second);
        let lost = ["turns[0]", "turns[1]", "turns[2]", &first, &second];
        let tree = "may hold work that was not pushed, on: a host that its row does not name, \
                    host-a, host-b";
        let dropped = format!(
            "dropped: turns[0] to turns[2], {first} (the field \"Bad\"), \
             {second} (the field \"bad-key\")"
        );
        let said = lines(&worker(), &lost, &raw);
        assert_eq!(
            said,
            [format!("the tree of demo#12 {tree}"), dropped.clone()]
        );
        let desk = Seat::from_key("control.desk").unwrap();
        let said = lines(&desk, &lost, &raw);
        assert_eq!(said, [format!("a tree {tree}"), dropped]);

        // Many hosts and parts: each kind has its lines, and the rest is counted.
        let ends: Vec<_> = (0..4000).map(|n| end(&format!("host-{n}"))).collect();
        let lost: Vec<_> = (0..2000)
            .flat_map(|n| [format!("turns[{n}]"), format!("asks[{}]", 2 * n)])
            .collect();
        let lost: Vec<_> = lost.iter().map(String::as_str).collect();
        let said = lines(&worker(), &lost, &json!({ "turns": ends }));
        assert!(said.len() < ENTRIES, "{}", said.len());
        assert!(said.iter().all(|line| line.chars().count() <= ENTRY));
        assert!(said.iter().any(|line| line.contains("more hosts")));
        assert!(said.last().unwrap().contains("more parts"));
    }

    #[test]
    fn a_dropped_field_has_a_name_that_the_contract_takes() {
        for field in ["handoff", "cleared_by"] {
            assert_eq!(part(field), field);
        }
        for field in ["Odd", "a-b", ""] {
            let name = part(field);
            assert!(name.starts_with("other_") && part(&name) == name, "{name}");
        }
        let lost = ["turns[2]".to_owned(), "turn".to_owned()];
        assert!(dropped(&lost, "turns") && dropped(&lost, "turn"));
        assert!(!dropped(&["turns[2]".into()], "turn"));
    }

    /// Who asks what runs waits until the seat loop has listed what it starts.
    #[tokio::test(start_paused = true)]
    async fn what_runs_is_said_only_after_the_pass_that_starts_it() {
        let r = R::new();
        let waiting = passed::Waiting::default();
        let pass = waiting.pass().await;
        let mut asked = std::pin::pin!(waiting.runs(&r.ways.bus, "worker.impl.demo.12"));
        assert!(futures::poll!(asked.as_mut()).is_pending());
        drop(pass);
        assert!(!asked.await);
    }

    /// The end of the list is gone, and what is left looks whole.
    #[tokio::test(start_paused = true)]
    async fn a_number_that_only_a_decision_has_is_not_given_again() {
        let r = R::new();
        r.decide(2).await;
        let doc = r.renews(bad()).await;
        assert_eq!(doc["voided"], json!([2]));
        assert!(doc["bindings"][0].get("void").is_none());
        assert_eq!(bindings::next_number(&doc), 3);
    }

    /// The decision for 2 is gone, and the list looks whole. An end of 1 came after it, which
    /// does not say how far the numbers are.
    #[tokio::test(start_paused = true)]
    async fn a_hidden_event_can_have_had_a_number() {
        for (both, voided) in [(false, json!([2])), (true, json!([2, 3]))] {
            let r = R::new();
            let first = r.decide(1).await;
            let second = r.decide(2).await;
            r.state("end-1", ended(T1)).await;
            r.p.hub.remove(&second);
            if both {
                r.p.hub.remove(&first);
            }
            let doc = r.renews(bad()).await;
            assert_eq!(doc["voided"], voided);
            assert_eq!(doc["bindings"], bad()["bindings"]);
        }
    }

    /// State refuses a park with `for` that binds. Without `for` its number counts.
    #[tokio::test(start_paused = true)]
    async fn a_refused_park_uses_no_number() {
        for (waits, voided) in [(true, Value::Null), (false, json!([2, 3, 4]))] {
            let r = R::new();
            r.decide(1).await;
            let mut park = decision(4);
            park["action"] = json!("park");
            if waits {
                park["for"] = json!("room");
            }
            r.decided(park).await;
            assert_eq!(r.renews(bad()).await["voided"], voided, "{waits}");
        }
    }

    /// What aged out is in the timeline, if it was on the task. Of any other gap the timeline
    /// says nothing, also of a loss at the start of a young stream: state may not have seen
    /// the event.
    #[tokio::test(start_paused = true)]
    async fn the_timeline_says_which_events_aged_out() {
        for (first, days, kind, voided) in [
            (true, 15, DECISION, json!([2])),
            (true, 15, "evt.forge.pr", Value::Null),
            (true, 13, "evt.forge.pr", json!([2])),
            (false, 15, "evt.forge.pr", json!([2])),
        ] {
            let r = R::new();
            if !first {
                r.decide(1).await;
            }
            let gone = r.decide(2).await;
            r.state("end-1", ended(T1)).await;
            r.timeline(&[(gone.seq, kind)], gone.seq).await;
            r.p.hub.remove(&gone);
            r.p.clock.advance(chrono::Duration::days(days));
            let doc = r.renews(bad()).await;
            assert_eq!(doc["voided"], voided, "{first} {days} {kind}");
        }
    }

    /// The decision was lost before state saw it. The timeline has a later event alone, which is
    /// as old as that, or it has none that is old enough.
    #[tokio::test(start_paused = true)]
    async fn a_loss_that_is_not_known_to_be_old_can_have_had_a_number() {
        for (days, rows) in [(13, true), (15, false)] {
            let r = R::new();
            let gone = r.decide(2).await;
            let last = r.state("end-1", ended(T1)).await;
            let row = [(last.seq, TURN)];
            r.timeline(&row[..usize::from(rows)], last.seq).await;
            r.p.hub.remove(&gone);
            r.p.clock.advance(chrono::Duration::days(days));
            assert_eq!(r.renews(bad()).await["voided"], json!([2]), "{days}");
        }
    }

    /// A start without a note shows that the turn before was over, but for the run alone of the
    /// round end that this one can owe.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_runs_again_shows_that_a_hidden_end_was_out() {
        for alone in [false, true] {
            let r = R::new();
            let mut first = began(T1);
            first["can_write"] = json!(true);
            r.state(T1, first).await;
            let gone = r.decide(1).await;
            let mut next = began(T2);
            next["notes"] = json!([]);
            if alone {
                next["from_turn"] = json!("end-1");
            }
            r.state(T2, next).await;
            r.p.hub.remove(&gone);
            let mut raw = bad();
            raw["turn"] = json!({ "id": T1 });
            r.renews(raw).await;
            assert_eq!(r.ends(T1).len(), usize::from(alone));
        }
    }

    /// The numbers alone would fit, and not with the row that names the renewal.
    #[tokio::test(start_paused = true)]
    async fn the_least_document_is_measured_whole() {
        let r = R::new();
        let mut raw = bad();
        raw["bindings"] = json!([{"number":175_000}]);
        raw["pad"] = json!("");
        let room = MAX_DOC_BYTES - 60 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        let doc = r.renews(raw).await;
        assert!(recovery::seat_write_fits(&doc, Revision(1)).unwrap());
        assert_eq!(doc["bindings"][0]["number"], 175_000);
        assert!(doc.get("pad").is_none());
    }

    /// The list of numbers would fit in the least document alone, without what reads.
    #[tokio::test(start_paused = true)]
    async fn no_part_that_reads_goes_to_make_room_for_the_numbers() {
        let r = R::new();
        let mut raw = bad();
        raw["asks"] = json!([{"id":"req-1","kind":"build","turn":T2}]);
        raw["turns"] = json!([{"id":"end-1","body":ended(T1),"model_ran":true,
            "published":true}]);
        raw["bindings"] = json!([{"number":1,"host":"one"},{"number":10_002}]);
        raw["pad"] = json!("");
        let room = MAX_DOC_BYTES - 2_000 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        let doc = r.renews(raw.clone()).await;
        for kept in ["asks", "turns", "pad"] {
            assert!(doc[kept] == raw[kept], "{kept}");
        }
        assert!(doc.get("voided").is_none());
        let row = json!({"number":10_002,"host":"one","void":true});
        assert_eq!(doc["bindings"][1], row);
        assert_eq!(bindings::next_number(&doc), 10_003);
        assert_eq!(doc["renewed"][0]["lost"], json!(["bindings[1]"]));
        assert_eq!(doc["renewed"][0]["turns_whole"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn each_missing_number_is_listed_as_long_as_that_fits() {
        for (highest, listed) in [(10_002_u64, true), (4_000_000_000, false)] {
            let r = R::new();
            let mut raw = bad();
            raw["bindings"] = json!([{"number":1,"host":"one"},{"number":highest}]);
            let doc = r.renews(raw).await;
            if listed {
                assert_eq!(doc["voided"], json!((2..=highest).collect::<Vec<_>>()));
                assert_eq!(doc["bindings"].as_array().unwrap().len(), 1);
            } else {
                assert!(doc.get("voided").is_none());
                let last = json!({"number":highest,"host":"one","void":true});
                assert_eq!(doc["bindings"][1], last);
            }
            assert_eq!(bindings::next_number(&doc), highest + 1);
            assert!(bindings::in_force(&doc).is_none());
        }
    }

    /// A row that says what this request's would, and is not of it.
    #[tokio::test(start_paused = true)]
    async fn the_row_of_the_rewrite_is_told_from_one_that_was_there() {
        let r = R::new();
        let mut raw = bad();
        // The first document of the hub has the first revision.
        raw["renewed"] = json!([{"request":"r1","revision":1,"turns_whole":true,
            "lost":["handoff"]}]);
        let at = r.write(&raw).await;
        assert_eq!(at.0, 1);
        let outcome = r.go(at).await;
        let Some(WayOutcome::Done(changed)) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(changed.set_aside, ["dropped: asks[0]"]);
        assert_eq!(list(&r.doc().await, "renewed").len(), 2);
    }

    /// Two bridges of one host: the one without the seat's lock writes nothing, and asks again.
    #[tokio::test(start_paused = true)]
    async fn a_renewal_is_left_to_the_bridge_that_has_the_seats_lock() {
        let r = R::new();
        let other = lock::SeatLocks::default();
        let name = seat::lock(&worker()).unwrap();
        let held = other.share(r.data.path(), &name).unwrap().expect("free");
        let at = r.write(&bad()).await;
        assert!(r.go(at).await.is_none());
        assert_eq!(r.doc().await, bad());
        let copy = r.ways.bus.hub.doc_get("doc.bridge.before.r1").await;
        assert!(copy.unwrap().is_none());
        drop(held);
        let outcome = r.go(at).await;
        assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
        assert!(other.share(r.data.path(), &name).unwrap().is_some());
    }

    /// The row names this request, and no copy went before it.
    #[tokio::test(start_paused = true)]
    async fn a_row_alone_is_no_proof_of_a_rewrite() {
        let r = R::new();
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["renewed"] = json!([{"request":"r1","revision":1,"turns_whole":true,"lost":[]}]);
        let at = r.write(&raw).await;
        let outcome = r.go(at).await;
        let Some(WayOutcome::Refused(why)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(why.contains("can read"), "{why}");
    }

    /// The turn's own fields are damaged in some way, and the hub has its start.
    #[tokio::test(start_paused = true)]
    async fn a_damaged_turn_is_known_by_its_published_start() {
        for turn in [
            json!({"id":"broken","start":{"id":T1}}),
            // The other turn started later, and has its end.
            json!({}),
            json!({"id":T1,"end_id":"end-2"}),
        ] {
            let r = R::new();
            r.state(T1, began(T1)).await;
            r.state(T2, began(T2)).await;
            r.state("end-2", ended(T2)).await;
            let mut raw = bad();
            raw["asks"] = json!([]);
            raw["turn"] = turn;
            // A row that says no more than an id is no end.
            raw["turns"] = json!([{"body":{"id":T1}}]);
            let doc = r.renews(raw).await;
            assert!(doc.get("turn").is_none());
            let ends = r.ends(T1);
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0].body["ending"], json!({"kind":"restart"}));
            assert_eq!(doc["turns"][0]["id"], ends[0].env.id);
            assert_eq!(doc["turns"][0]["published"], true);
            assert_eq!(doc["renewed"][0]["turns_whole"], false);
        }
    }

    /// Every binding would be void, so the way would end the turn: not where the hub has
    /// another start under its id.
    #[tokio::test(start_paused = true)]
    async fn a_turn_with_a_conflicting_start_is_not_renewed_away() {
        let r = R::new();
        let mut start = began(T2);
        start["binding"] = json!(2);
        r.state(T2, start).await;
        let end = json!({"kind":"turn","turn":T2,"at":"20261219T120000Z"});
        let note = json!({"seat":worker(),"note":"gone","end":end});
        let hub = &r.ways.bus.hub;
        hub.doc_create(&dispatch::note_key("gone"), note)
            .await
            .unwrap();
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["voided"] = json!("2");
        raw["turn"] = json!({"id":T2,"end_id":"end-2","notes":["gone"],"binding":1,
            "started_at":"20261219T120000Z"});
        let at = r.write(&raw).await;
        let outcome = r.go(at).await;
        let Some(WayOutcome::Refused(why)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(why.contains(T2), "{why}");
        assert_eq!(r.doc().await, raw);
        assert!(r.ends(T2).is_empty());
    }

    /// The document is older than the end of its turn, which went out.
    #[tokio::test(start_paused = true)]
    async fn a_turn_whose_end_is_out_has_no_second_one() {
        let r = R::new();
        r.state(T1, began(T1)).await;
        r.state("end-1", ended(T1)).await;
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["turn"] = json!({ "id": T1 });
        let doc = r.renews(raw).await;
        assert_eq!(r.ends(T1).len(), 1);
        assert_eq!(doc["turns"][0]["id"], "end-1");
        assert_eq!(doc["turns"][0]["body"]["phase"], "ended");
        assert_eq!(doc["renewed"][0]["turns_whole"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn a_damaged_turn_ends_no_ask_by_its_own_word() {
        let r = R::new();
        r.state(T1, began(T1)).await;
        let mut raw = bad();
        raw["asks"] = json!([{"id":"req-1","kind":"build","turn":T2}]);
        raw["turn"] = json!({"id":T1,"started_at":5,"answers":["req-1"]});
        let doc = r.renews(raw.clone()).await;
        assert_eq!(doc["asks"], raw["asks"]);
        assert_eq!(r.ends(T1).len(), 1);
    }

    /// The hub lost an event after the start. Only the seat's own statement that it is at rest
    /// shows that this was the turn's end.
    #[tokio::test(start_paused = true)]
    async fn a_gap_hides_an_end_only_where_the_seat_was_at_rest_after_it() {
        for turn in [json!({}), json!({ "id": T1 })] {
            for rests in [false, true] {
                let r = R::new();
                r.state(T1, began(T1)).await;
                let gone = r.state("end-1", ended(T1)).await;
                let state = if rests { "idle" } else { "busy" };
                let said = json!({"seat":worker(),"host":"one","state":state,"turn":{"id":T1}});
                let said = Draft::new(STATED, said);
                r.ways.bus.hub.publish(said).await.unwrap();
                r.p.hub.remove(&gone);
                let mut raw = bad();
                raw["asks"] = json!([]);
                raw["turn"] = turn.clone();
                raw["turns"] = json!([{"id":"bad"}]);
                let doc = r.renews(raw).await;
                assert_eq!(r.ends(T1).len(), usize::from(!rests), "{turn}");
                let renewed = &doc["renewed"][0];
                assert_eq!(renewed["lost"], json!(["turns[0]", "turn"]));
                assert_eq!(renewed["turns_whole"], false);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_ready_fence_after_a_gap_does_not_hide_an_overrides_missing_end() {
        let r = R::new();
        let mut start = began(T1);
        start["notes"] = json!([]);
        start["override"] = json!("operator");
        r.state(T1, start).await;
        let gone = r.decide(1).await;
        // Takeover stopped between closing the slot and saving the binding.
        let successor = Bus {
            hub: r.p.connect("bridge.second"),
            ..r.ways.bus.clone()
        };
        bound::fence_ready(&successor, T1, gone.seq).await.unwrap();
        r.p.hub.remove(&gone);
        let mut raw = bad();
        raw["turn"] = json!({"id":T1});
        r.renews(raw).await;
        assert_eq!(r.ends(T1).len(), 1);
    }

    /// A writer's bridge started again, and states the seat held while the turn still owes its
    /// round end. That is no word of an end.
    #[tokio::test(start_paused = true)]
    async fn a_writer_that_is_held_can_still_owe_its_round_end() {
        for writes in [false, true] {
            let r = R::new();
            let mut start = began(T1);
            start["can_write"] = json!(writes);
            r.state(T1, start).await;
            let gone = r.decide(1).await;
            let said = json!({"seat":worker(),"host":"one","state":"held"});
            let said = Draft::new(STATED, said);
            r.ways.bus.hub.publish(said).await.unwrap();
            r.p.hub.remove(&gone);
            let mut raw = bad();
            raw["turn"] = json!({ "id": T1 });
            let doc = r.renews(raw).await;
            assert_eq!(r.ends(T1).len(), usize::from(writes));
            assert_eq!(doc["turns"][0]["owed"].is_object(), writes);
        }
    }

    /// The document has the end's id. The timeline has that event, or it has none of it, or
    /// another event under the id.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_the_timeline_names_was_out() {
        for (end_id, kind, ends) in [
            ("end-1", TURN, 1),
            ("row-2", TURN, 0),
            ("row-2", "evt.forge.pr", 1),
        ] {
            let r = R::new();
            r.state(T1, began(T1)).await;
            let gone = r.state("gone-1", began(T2)).await;
            let last = r.decide(1).await;
            r.timeline(&[(gone.seq, kind)], last.seq).await;
            r.p.hub.remove(&gone);
            let mut raw = bad();
            raw["turn"] = json!({"id":T1,"end_id":end_id});
            let doc = r.renews(raw).await;
            assert_eq!(r.ends(T1).len(), ends);
            assert_eq!(doc["renewed"][0]["turns_whole"], false);
        }
    }

    /// The note cites a live wait, and is the reply to a build that this did not ask for.
    #[tokio::test(start_paused = true)]
    async fn a_note_that_only_cites_an_ask_does_not_end_it() {
        let r = R::new();
        let about = json!({"repo":"demo","issue":12,"ask":"req-1"});
        let note = Draft::new("note.build", json!({"id":"20261217-000000-000002"}))
            .id("gone")
            .about(serde_json::from_value(about).unwrap());
        let builder = r.p.hub.connect("builder.build-a");
        builder.send_note_to(&worker(), note).await.unwrap();
        r.state(T1, began(T1)).await;
        let mut raw = bad();
        raw["asks"] = json!([{"id":"req-1","kind":"build","turn":T2,
            "ref":"20261217-000000-000001","task":{"repo":"demo","issue":12}}]);
        raw["turn"] = json!({ "id": T1 });
        let doc = r.renews(raw.clone()).await;
        assert_eq!(doc["asks"], raw["asks"]);
        assert_eq!(r.ends(T1).len(), 1);
    }

    /// What a control seat's start or end says: it names no binding and no task.
    fn of_desk(mut body: Value, seat: &Seat, role: &str) -> Value {
        body["seat"] = json!(seat);
        body["role"] = json!(role);
        let fields = body.as_object_mut().unwrap();
        fields.remove("binding");
        fields.remove("task");
        body
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_seat_keeps_its_marked_end_beside_the_new_one() {
        let r = R::new();
        let desk = Seat::from_key("control.desk").unwrap();
        r.state(T2, of_desk(began(T2), &desk, "designer")).await;
        let old = json!({"id":"end-1","body":of_desk(ended(T1), &desk, "designer"),
            "model_ran":true,"published":true});
        let raw = json!({"seat":desk,"turns":[old],"turn":{"id":T2}});
        let draw = Draw::new(&r.ways.bus, &desk, &raw).unwrap();
        let next = draw.finish(Revision(5), "r1").await.unwrap();
        let ends = list(&next, "turns");
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[0], old);
        assert_eq!(ends[1]["body"]["id"], T2);
        assert_eq!(next["renewed"][0]["turns_whole"], true);
    }

    /// A gap alone does not end a control seat's turn. Its next start does: that one's end was
    /// out before, wherever it is now.
    #[tokio::test(start_paused = true)]
    async fn a_control_seats_next_start_shows_that_a_hidden_end_was_out() {
        let desk = Seat::from_key("control.desk").unwrap();
        for again in [false, true] {
            let r = R::new();
            r.state(T1, of_desk(began(T1), &desk, "designer")).await;
            let gone = r.decide(1).await;
            if again {
                r.state(T2, of_desk(began(T2), &desk, "designer")).await;
            }
            r.decide(2).await;
            r.p.hub.remove(&gone);
            let raw = json!({"seat":desk,"turn":{"id":T1}});
            let draw = Draw::new(&r.ways.bus, &desk, &raw).unwrap();
            let next = draw.finish(Revision(5), "r1").await.unwrap();
            assert_eq!(list(&next, "turns").len(), usize::from(!again));
            // Without it nothing shows whether an end was out.
            assert_eq!(next["renewed"][0]["turns_whole"], false);
        }
    }

    /// An ask or a withdrawal of the deputy names no note, and is speech all the same. So is a
    /// proposal, which names it.
    #[tokio::test(start_paused = true)]
    async fn a_deputy_that_only_asked_or_proposed_has_spoken() {
        let [question, proposed] = SAID;
        for said in [
            None,
            Some((question, json!({"type":"withdraw"}))),
            Some((proposed, json!({"note":"gone"}))),
        ] {
            let spoke = said.is_some();
            let r = R::new();
            let seat = Seat::from_key("control.deputy").unwrap();
            r.state(T1, of_desk(began(T1), &seat, deputy::ROLE)).await;
            if let Some((kind, body)) = said {
                let words = Draft::new(kind, body).from_seat("deputy", deputy::ROLE);
                r.ways.bus.hub.publish(words).await.unwrap();
            }
            let raw = json!({"seat":seat,"turn":{"id":T1}});
            let draw = Draw::new(&r.ways.bus, &seat, &raw).unwrap();
            let next = draw.finish(Revision(5), "r1").await.unwrap();
            assert_eq!(deputy::owed(&next, "gone").is_some(), !spoke);
            assert_eq!(next["turns"][0].get("died").is_some(), spoke);
        }
    }

    /// Another part makes the bindings void, and no note was admitted to the turn.
    #[tokio::test(start_paused = true)]
    async fn a_turn_that_is_taken_back_is_said_to_be_lost() {
        let r = R::new();
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["voided"] = json!("bad");
        raw["turn"] = json!({"id":T1,"started_at":"20261219T120000Z","notes":["gone"],
            "end_id":"end-1","binding":1});
        let doc = r.renews(raw).await;
        assert!(doc.get("turn").is_none() && doc.get("turns").is_none());
        assert_eq!(doc["bindings"][0]["void"], true);
        let renewed = &doc["renewed"][0];
        assert_eq!(renewed["lost"], json!(["voided", "turn"]));
        assert_eq!(renewed["turns_whole"], false);
    }

    /// The hub goes away between the rewrite and the end that it decided.
    #[tokio::test(start_paused = true)]
    async fn a_renewal_is_done_only_once_its_end_is_out() {
        let r = R::new();
        r.state(T1, began(T1)).await;
        let mut raw = bad();
        raw["turn"] = json!({ "id": T1 });
        let at = r.write(&raw).await;
        r.p.hub.cut(TURN, 0);
        assert!(r.go(at).await.is_none());
        assert_eq!(list(&r.doc().await, "renewed").len(), 1);
        assert!(r.ends(T1).is_empty());
        let outcome = r.go(at).await;
        assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
        assert_eq!(r.ends(T1).len(), 1);
        assert_eq!(list(&r.doc().await, "renewed").len(), 1);
    }

    /// What reads of it has no room for the word on what was lost.
    #[tokio::test(start_paused = true)]
    async fn a_document_that_is_too_large_leaves_the_seat_and_its_numbers() {
        let r = R::new();
        let mut raw = bad();
        raw["voided"] = json!([2]);
        raw["pad"] = json!("");
        let room = MAX_DOC_BYTES - 100 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        let at = r.write(&raw).await;
        let outcome = r.go(at).await;
        let Some(WayOutcome::Done(changed)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(changed.before.as_ref() == Some(&raw));
        assert_eq!(
            r.doc().await,
            json!({"seat":worker(),"repo":"demo","issue":12,"bindings":[],"voided":[1,2],
                "renewed":[{"request":"r1","revision":at.0,"turns_whole":false,
                    "lost":["asks","bindings","voided","pad"]}]})
        );
        let hub = &r.ways.bus.hub;
        let copy = hub.doc_get("doc.bridge.before.r1").await.unwrap();
        assert_eq!(copy.unwrap().value, raw);
    }

    #[test]
    fn every_part_of_an_old_document_has_its_own_name() {
        let raw = json!({"seat":worker(),"repo":"demo","issue":12,"turns":[],"alpha":1,"Bad":2});
        let odd = format!("{} (the field \"Bad\")", part("Bad"));
        assert_eq!(every_part(&raw), ["turns".to_owned(), "alpha".into(), odd]);
    }

    /// The names of what was lost are nearly as large as the document was.
    #[tokio::test(start_paused = true)]
    async fn the_least_document_has_each_number_and_the_names_that_fit() {
        let r = R::new();
        let raw = many();
        let at = r.write(&raw).await;
        let outcome = r.go(at).await;
        let Some(WayOutcome::Done(changed)) = outcome else {
            panic!("{outcome:?}")
        };
        let tree = "the tree of demo#12 may hold work that was not pushed, on: one";
        assert!(changed.set_aside.iter().any(|line| line == tree));
        assert!(changed.before.as_ref() == Some(&raw));
        let doc = r.doc().await;
        let row = &doc["renewed"][0];
        assert!(changed.after.as_ref() == Some(&json!({ "renewed": row })));
        assert!(recovery::seat_write_fits(&doc, Revision(u64::MAX)).unwrap());
        assert_eq!(doc["voided"].as_array().unwrap().len(), 10_000);
        assert_eq!(doc["bindings"], json!([]));
        let lost = list(&doc["renewed"][0], "lost");
        assert!(lost.len() > 17_000, "{}", lost.len());
        assert_eq!(
            lost[..3],
            [json!("asks"), json!("bindings"), json!("turns")]
        );
        assert_eq!(lost.last().unwrap(), "other");
    }

    /// The kit's service with this way alone.
    struct Renews(Ways);

    #[async_trait::async_trait]
    impl kit::Unit for Renews {
        async fn way_or_later(
            &self,
            _: &kit::Ctx,
            req: &Message,
            ov: &Override,
        ) -> Option<WayOutcome> {
            self.0.go(req, ov).await
        }
    }

    /// The record has room for neither value. Both are whole in its parts, and the command
    /// reads the row there, also once the seat's document has it no more.
    #[tokio::test(start_paused = true)]
    async fn a_renewals_record_in_parts_has_both_values_and_the_command_reports_them() {
        let R {
            p,
            data: _data,
            ways,
        } = R::new();
        let hub = ways.bus.hub.clone();
        let raw = many();
        let at = hub.doc_create(KEY, raw.clone()).await.unwrap();
        let boot = crate::service::Boot::new(hub.clock().now(), None);
        let running = crate::service::of_kit(hub.clone(), &boot, "one")
            .ways(&[SEAT_RENEW])
            .override_versions(&[1, 2])
            .start(Renews(ways))
            .await
            .unwrap();
        let words = format!(
            "seat renew worker.impl.demo.12 --at {} --host one --reason r --id r1",
            at.0
        );
        let words: Vec<_> = words.split(' ').collect();
        let mut contracts = Contracts::open(&["../../contracts".into()]).unwrap();
        let order = crate::command::parse(&words, &mut contracts).unwrap();
        let operator = p.connect("operator");
        let tuning = (Tuning::default(), None);
        let first = order.send(&*operator, &tuning).await.unwrap();

        let record = hub.doc_get("doc.bridge.override.r1").await.unwrap();
        let record: kit::way::Record = serde_json::from_value(record.unwrap().value).unwrap();
        assert!(record.changed.before.is_none() && record.changed.before_parts.is_some());
        assert!(record.changed.after.is_none() && record.changed.after_parts.is_some());
        let value = async |side| record.value(&*operator, "bridge", side).await.unwrap();
        assert!(value(kit::way::Side::Before).await == Some(raw.clone()));
        let doc = hub.doc_get(KEY).await.unwrap().unwrap();
        let row = doc.value["renewed"][0].clone();
        assert!(value(kit::way::Side::After).await == Some(json!({ "renewed": row })));

        let mut later = doc.value;
        later.as_object_mut().unwrap().remove("renewed");
        hub.doc_update(KEY, later, doc.revision).await.unwrap();
        let again = order.send(&*operator, &tuning).await.unwrap();
        for done in [first, again] {
            assert!(done.value["renewed"] == row);
            assert!(done.value["dropped"] == json!(every_part(&raw)));
            assert!(done.text.contains("  dropped parts: "));
        }
        running.stop().await.unwrap();
    }

    /// v3 turn events (including `refused` endings) are read, kept in `doc.bridge.seat.v3`,
    /// and published as v3 for both workers and control seats.
    #[tokio::test(start_paused = true)]
    async fn v3_turns_are_read_kept_and_published_as_v3() {
        let refused_of = |mut body: Value| {
            body["phase"] = json!("failed");
            body["ended_at"] = json!("20261219T120100Z");
            body["outcome"] = json!("failed");
            body["ending"] = json!({"kind":"refused","why":"flagged"});
            body
        };

        // Worker: a kept v3 `refused` end and a damaged turn whose v3 start is on the hub.
        let r = R::new();
        let start = Draft::new(TURN, began(T2)).v(3).id(T2);
        r.ways.bus.hub.publish(start).await.unwrap();
        let kept = json!({"id":"end-1","body":refused_of(began(T1)),"model_ran":true,
            "published":true});
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["turns"] = json!([kept]);
        raw["turn"] = json!({ "id": T2 });
        let doc = r.renews(raw).await;
        assert_eq!(doc["turns"].as_array().unwrap().len(), 2);
        assert_eq!(doc["turns"][0]["body"]["ending"]["kind"], "refused");
        assert_eq!(doc["turns"][1]["body"]["id"], T2);
        assert_eq!(doc["renewed"][0]["turns_whole"], true);
        let ends = r.ends(T2);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].env.v, 3);

        // Control seat: a pending v3 `refused` end is kept and published as v3.
        let r = R::new();
        let desk = Seat::from_key("control.desk").unwrap();
        let end = refused_of(of_desk(began(T1), &desk, "designer"));
        let row = json!({"id":"end-desk","body":end,"model_ran":true,"published":false});
        let raw = json!({"seat":desk,"serving":"one","asks":[{"id":"q"}],"turns":[row]});
        let key = "doc.bridge.seat.control.desk";
        let at = r.ways.bus.hub.doc_create(key, raw).await.unwrap();
        let body = json!({"way":SEAT_RENEW,"reason":"it stands still",
            "item":{"id":"control.desk","at":at.0,"host":"one"}});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let draft = Draft::new("req.bridge.override", body).v(2).id("r1");
        let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("requests", 1);
        let outcome = r.ways.go(&Message { env, body, place }, &ov).await;
        assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
        let ends = r.ends(T1);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].env.id, "end-desk");
        assert_eq!(ends[0].env.v, 3);
    }

    /// A renewed turn keeps the `about` of its published start, and a pending control end keeps
    /// its own `about`, so re-publishing matches the retained start and stamps the end.
    #[tokio::test(start_paused = true)]
    async fn a_renewed_turn_keeps_the_about_of_its_start_and_end() {
        let with_pr = About {
            repo: Some("demo".into()),
            issue: Some(12),
            pr: Some(44),
            ..Default::default()
        };
        let task_only = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        };

        // Worker: start on hub carries `about`; publishing the end also checks the start's `about`.
        let r = R::new();
        let start = Draft::new(TURN, began(T2))
            .v(3)
            .id(T2)
            .about(with_pr.clone());
        r.ways.bus.hub.publish(start).await.unwrap();
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["turn"] = json!({ "id": T2 });
        let doc = r.renews(raw).await;
        assert_eq!(doc["turns"][0]["about"], json!(with_pr));
        let ends = r.ends(T2);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].env.about.as_ref(), Some(&with_pr));

        // Control seat: both a pending kept end and a damaged turn preserve their `about`.
        let r = R::new();
        let desk = Seat::from_key("control.desk").unwrap();
        let start = Draft::new(TURN, of_desk(began(T2), &desk, "designer"))
            .v(3)
            .id(T2)
            .about(task_only.clone());
        r.ways.bus.hub.publish(start).await.unwrap();
        let kept = json!({"id":"end-desk","body":of_desk(ended(T1), &desk, "designer"),
            "about":with_pr,"model_ran":true,"published":false});
        let raw = json!({"seat":desk,"serving":"one","turns":[kept],"turn":{"id":T2}});
        let key = "doc.bridge.seat.control.desk";
        let at = r.ways.bus.hub.doc_create(key, raw).await.unwrap();
        let body = json!({"way":SEAT_RENEW,"reason":"it stands still",
            "item":{"id":"control.desk","at":at.0,"host":"one"}});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let draft = Draft::new("req.bridge.override", body).v(2).id("r1");
        let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("requests", 1);
        let outcome = r.ways.go(&Message { env, body, place }, &ov).await;
        assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
        let kept_ends = r.ends(T1);
        assert_eq!(kept_ends.len(), 1);
        assert_eq!(kept_ends[0].env.about.as_ref(), Some(&with_pr));
        let cut_ends = r.ends(T2);
        assert_eq!(cut_ends.len(), 1);
        assert_eq!(cut_ends[0].env.about.as_ref(), Some(&task_only));
        let doc = r.ways.bus.hub.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(doc["turns"][0]["about"], json!(with_pr));
        assert_eq!(doc["turns"][1]["about"], json!(task_only));

        // Control seat: an already-published end on the hub keeps its `about` on the stored row.
        let r = R::new();
        let start = Draft::new(TURN, of_desk(began(T2), &desk, "designer"))
            .v(3)
            .id(T2)
            .about(task_only.clone());
        r.ways.bus.hub.publish(start).await.unwrap();
        let published_end = Draft::new(TURN, of_desk(ended(T2), &desk, "designer"))
            .v(3)
            .id("end-t2")
            .about(task_only.clone());
        r.ways.bus.hub.publish(published_end).await.unwrap();
        let raw = json!({"seat":desk,"serving":"one","turn":{"id":T2}});
        let at = r.ways.bus.hub.doc_create(key, raw).await.unwrap();
        let body = json!({"way":SEAT_RENEW,"reason":"it stands still",
            "item":{"id":"control.desk","at":at.0,"host":"one"}});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let draft = Draft::new("req.bridge.override", body).v(2).id("r1");
        let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("requests", 1);
        let outcome = r.ways.go(&Message { env, body, place }, &ov).await;
        assert!(matches!(outcome, Some(WayOutcome::Done(_))), "{outcome:?}");
        assert_eq!(r.ends(T2).len(), 1);
        let doc = r.ways.bus.hub.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(doc["turns"][0]["id"], "end-t2");
        assert_eq!(doc["turns"][0]["published"], true);
        assert_eq!(doc["turns"][0]["about"], json!(task_only));
        assert_eq!(doc["renewed"][0]["turns_whole"], true);
    }
}
