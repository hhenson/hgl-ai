//! The way `seat-renew` (override.bridge.v2): past a seat's document that cannot be
//! read. The raw document is kept whole first. Then each part of it that reads is written
//! again as it was, and the rest is dropped and named in the document's `renewed`.
use super::*;
use kit::hub::{
    is_host, is_id, key_token,
    nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
};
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
/// What the deputy says to a person.
const SAID: &str = "evt.roles.question";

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
    const REST: &str = "other";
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
        let mut names = raw.as_object().into_iter().flatten().map(|(name, _)| name);
        let named = names.find(|name| first.starts_with("other_") && part(name) == first);
        shown.push(match named {
            Some(name) if name != first => {
                let name: String = name.chars().take(64).collect();
                let name: String = json!(name).to_string().chars().take(160).collect();
                format!("{first} (the field {name})")
            }
            _ if first == "other" => "more fields, which the old document names".into(),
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
            let kinds = [TURN, DECISION, SAID].map(str::to_owned);
            self.feed = Some(feed::read(&*self.bus.hub, &kinds).await?);
        }
        Ok(())
    }

    /// Whether `msg` is a bridge's event on a turn of this seat.
    fn of_turn(&self, msg: &Message) -> bool {
        let from = msg.env.sender.strip_prefix("bridge.");
        msg.env.kind == TURN
            && msg.env.v == 2
            && from.is_some_and(is_host)
            && msg.body["seat"] == json!(self.seat)
            && self.bus.check("evt.bridge.turn.v2", &msg.body).is_ok()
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
        // One that nothing names is the document's turn where no other can be open: a worker's
        // or a topic's document keeps every end. A control seat's does not, so there the end
        // can be where the hub shows nothing.
        let ends = self.bound() && !dropped(&self.lost, "turns");
        let sure = |msg: &&Message| {
            let gaps = self
                .feed
                .as_ref()
                .map_or(&[][..], |feed| feed.gaps.as_slice());
            open(msg) && (ends || hidden(gaps, msg.place.seq) == 0)
        };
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
        for key in ["binding", "override"] {
            if let Some(value) = start.get(key) {
                turn[key] = value.clone();
            }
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
                    Ok(None) => {}
                    Err(error) if outage::away(&error) => return Err(error),
                    Err(error) => {
                        tracing::warn!("a reply to {} proves nothing: {error:#}", self.name)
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
        // no note: one that came after the start is of this turn, as one runs at a time.
        let events = self.feed.iter().flat_map(|feed| &feed.events);
        let out = events.filter(|m| {
            let own = m.env.from_seat().as_ref() == Some(self.seat)
                && m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
            m.env.kind == SAID
                && m.place.seq > began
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
        end["published"] = json!(true);
        end.as_object_mut().context("no end")?.remove("began");
        let done = self
            .stated(&["round-end-done"])
            .find(|msg| msg.body["from_turn"] == *id);
        if let (true, Some(done)) = (end["owed"].is_object(), done) {
            end["owed"]["done"] = json!({"id":done.env.id,"body":done.body,"published":true});
        }
        Ok(end)
    }

    /// Give `turn` its end: the one that the hub has, else that it failed by a restart.
    /// False: the document cannot be read with it.
    async fn end(&mut self, mut turn: Value) -> Result<bool> {
        if self.has_end(&turn["id"]) {
            return Ok(true);
        }
        let mut next = self.next.clone();
        let decided = if let Some(stated) = self.end_of(&turn["id"]) {
            let row = self.row_of(&turn, stated)?;
            push(&mut next, "turns", row).map(|()| next)
        } else {
            let id = turn["id"].as_str().context("no turn id")?.to_owned();
            let named = turn["end_id"].as_str().filter(|end| is_id(end));
            let named = named.map(str::to_owned);
            let own = format!("end-{:x}", Sha256::digest(&id));
            let mut end_id = new_id();
            for free in named.into_iter().chain([own]) {
                if free != id && !self.taken(&free).await? {
                    end_id = free;
                    break;
                }
            }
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
        self.read_events().await?;
        if reads {
            // Its binding is void, so no bridge would end it, and a bind waits for its end.
            let rules = self.bus.hub.doc_get(RULES).await?;
            let rules = rules.map_or(Value::Null, |rules| rules.value);
            match work::cut(self.bus, &with, &rules).await {
                Err(error) if outage::away(&error) => return Err(error),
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

    /// The highest binding number that is known to be used, and one that is above each that
    /// can have been. The events count in every case: a list that was cut short looks whole.
    async fn used(&mut self) -> Result<(u64, u64)> {
        self.read_events().await?;
        let feed = self.feed.as_ref().context("no events")?;
        let (mut top, mut last) = (0, 0);
        for msg in &feed.events {
            let binding = &msg.body["binding"];
            let (used, ended) = if msg.env.kind == DECISION {
                let to = serde_json::from_value::<Seat>(binding["worker"].clone());
                let ours = msg.env.sender == "coordinator" && to.is_ok_and(|to| to == *self.seat);
                (ours.then(|| number(&binding["number"])), false)
            } else {
                let used = self.of_turn(msg).then(|| number(binding));
                (used, msg.body["phase"] != "started")
            };
            // Numbers rise from one decision or start to the next. An end can be of an
            // earlier binding, and come late.
            if let Some(used) = used.flatten()
                && (used > top || (used == top && !ended))
            {
                (top, last) = (used, msg.place.seq);
            }
        }
        let known = highest(self.raw).max(top);
        // Each hidden place after that can have had one more.
        let above = known.saturating_add(hidden(&feed.gaps, last));
        Ok((known, above.min(u64::MAX - 1)))
    }

    /// No number up to `known` is given again: `voided` gets each that no binding has. With
    /// `list` false, or where they are too many, one void binding on `host` stands for them.
    /// It stands for the numbers up to `above` too, which only can have been used.
    fn void_unbound(
        next: &mut Value,
        (known, above): (u64, u64),
        host: &str,
        list_all: bool,
    ) -> Result<()> {
        let bindings = list(next, "bindings").iter();
        let kept: BTreeSet<_> = bindings.filter_map(|b| b["number"].as_u64()).collect();
        let mut voided = list(next, "voided").to_vec();
        let mut there = kept.clone();
        there.extend(voided.iter().filter_map(Value::as_u64));
        let missing = known - there.range(..=known).count() as u64;
        // Each takes two bytes or more.
        let listed = missing == 0 || (list_all && missing <= MAX_DOC_BYTES as u64 / 2);
        if listed {
            let unbound = (1..=known).filter(|n| !there.contains(n));
            voided.extend(unbound.map(|n| json!(n)));
        }
        if (above > known || !listed) && kept.last().is_none_or(|last| *last < above) {
            voided.retain(|n| *n != above);
            let row = json!({"number":above,"host":host,"void":true});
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
        let used = if bound { self.used().await? } else { (0, 0) };
        self.list_topics().await?;
        let whole = turn
            && self.raw.is_object()
            && !dropped(&self.lost, "turns")
            && !dropped(&self.lost, "renewed");
        let renewed = |whole: bool, lost: &[String]| json!({"request":request,"revision":at.0,"turns_whole":whole,"lost":lost});
        let host = self.bus.host()?;
        let fits = |next: &Value| recovery::seat_write_fits(next, at);
        for list_all in [true, false] {
            let mut next = self.next.clone();
            Self::void_unbound(&mut next, used, host, list_all)?;
            push(&mut next, "renewed", renewed(whole, &self.lost))?;
            if self.reads(&next) && fits(&next)? {
                return Ok(next);
            }
        }
        // Too large, or its parts do not read together: this always gets past.
        let raw = self.raw;
        let fields = raw.as_object().into_iter().flatten();
        let fields = fields.filter(|(f, _)| !matches!(f.as_str(), "seat" | "repo" | "issue"));
        // A field that is lost whole is named once, without its rows.
        let lost = std::mem::take(&mut self.lost).into_iter();
        let mut names: BTreeSet<_> = lost.filter(|part| !part.contains('[')).collect();
        names.extend(fields.map(|(field, _)| part(field)));
        self.lost = names.into_iter().collect();
        for list_all in [true, false] {
            let mut least = self.base.clone();
            Self::void_unbound(&mut least, used, host, list_all)?;
            let bare = least.clone();
            push(&mut least, "renewed", renewed(false, &self.lost))?;
            if fits(&least)? {
                return Ok(least);
            }
            least = bare;
            if !list_all {
                // The row without its names, and the header of the write.
                let row = renewed(false, &[]).to_string().len();
                let taken = least.to_string().len() + row + 256;
                let lost = trimmed(&self.lost, MAX_DOC_BYTES.saturating_sub(taken));
                push(&mut least, "renewed", renewed(false, &lost))?;
                return Ok(least);
            }
        }
        anyhow::bail!("no document fits")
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
        loop {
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
                return self
                    .renewed(req, &doc, &seat, (row, kept.value), wrote)
                    .await;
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
            let next = draw.finish(at, request).await?;
            self.bus.check("doc.bridge.seat.v2", &next)?;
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
        req: &Message,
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
                    self.bus.publish_once(TURN, 2, id, &end["body"]).await?;
                }
            }
        }
        let copy = format!("{BEFORE}{}", req.env.id);
        let lost: Vec<_> = list(row, "lost").iter().filter_map(Value::as_str).collect();
        let mut changed = Changed {
            set_aside: lines(seat, &lost, &before),
            before: Some(before),
            after: Some(json!({ "renewed": row })),
            revision: wrote.map(|revision| revision.0),
            ..Default::default()
        };
        // The record repeats the request, and has an envelope of its own.
        let fits = |changed: &Changed| {
            json!([changed, req.body]).to_string().len() + 2048 <= MAX_MESSAGE_BYTES
        };
        if !fits(&changed) {
            changed.before = None;
            changed.set_aside.push(format!(
                "the old document is too large for this record: {copy} has it whole"
            ));
        }
        if !fits(&changed) {
            changed.after = None;
            changed.set_aside.push(
                "the names of what was dropped are too many for this record: `renewed` in the \
                 seat's document has them"
                    .into(),
            );
        }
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
            let ways = Ways {
                bus,
                tree: Box::new(ScriptedTree(Arc::new(|_| (0, Value::Null)))),
                shown: Default::default(),
                waiting: Default::default(),
            };
            Self { p, ways }
        }

        async fn state(&self, id: &str, body: Value) -> kit::Place {
            let draft = Draft::new(TURN, body).v(2).id(id);
            self.ways.bus.hub.publish(draft).await.unwrap().place
        }

        async fn decide(&self, number: u64) -> kit::Place {
            let body = json!({"binding":{"worker":worker(),"number":number,"host":"one"}});
            let hub = self.p.hub.connect("coordinator");
            let draft = Draft::new(DECISION, body).v(2);
            hub.publish(draft).await.unwrap().place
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

    /// A worker's document with an ask that its contract refuses.
    fn bad() -> Value {
        json!({"seat":worker(),"repo":"demo","issue":12,"asks":[{"id":"q"}],
            "bindings":[{"number":1,"host":"one"}]})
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

    /// The decision for 2 is gone, and the list looks whole. An end of 1 came after it.
    #[tokio::test(start_paused = true)]
    async fn a_hidden_event_can_have_had_a_number() {
        let r = R::new();
        r.decide(1).await;
        let gone = r.decide(2).await;
        r.state("end-1", ended(T1)).await;
        r.p.hub.remove(&gone);
        let doc = r.renews(bad()).await;
        assert!(doc.get("voided").is_none());
        let row = json!({"number":2,"host":"one","void":true});
        assert_eq!(doc["bindings"], json!([bad()["bindings"][0], row]));
        assert_eq!(bindings::next_number(&doc), 3);
        assert_eq!(bindings::in_force(&doc).unwrap()["number"], 1);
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

    /// The hub lost an event of somebody else after the start.
    #[tokio::test(start_paused = true)]
    async fn a_gap_after_the_only_open_start_does_not_hide_the_turn() {
        let r = R::new();
        r.state(T1, began(T1)).await;
        let gone = r.state(T2, began(T2)).await;
        r.decide(1).await;
        r.p.hub.remove(&gone);
        let mut raw = bad();
        raw["asks"] = json!([]);
        raw["turn"] = json!({});
        let doc = r.renews(raw).await;
        assert_eq!(r.ends(T1).len(), 1);
        assert_eq!(doc["renewed"][0]["turns_whole"], true);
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

    /// An ask or a withdrawal of the deputy names no note, and is speech all the same.
    #[tokio::test(start_paused = true)]
    async fn a_deputy_that_only_asked_has_spoken() {
        for spoke in [false, true] {
            let r = R::new();
            let seat = Seat::from_key("control.deputy").unwrap();
            r.state(T1, of_desk(began(T1), &seat, deputy::ROLE)).await;
            if spoke {
                let ask = Draft::new(SAID, json!({"type":"withdraw"}));
                let ask = ask.from_seat("deputy", deputy::ROLE);
                r.ways.bus.hub.publish(ask).await.unwrap();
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
        assert!(changed.before.is_none());
        let said = changed.set_aside.last().unwrap();
        assert!(said.contains("too large"), "{said}");
        assert_eq!(
            r.doc().await,
            json!({"seat":worker(),"repo":"demo","issue":12,"bindings":[],"voided":[1,2],
                "renewed":[{"request":"r1","revision":at.0,"turns_whole":false,
                    "lost":["asks","bindings","pad","voided"]}]})
        );
        let hub = &r.ways.bus.hub;
        let copy = hub.doc_get("doc.bridge.before.r1").await.unwrap();
        assert_eq!(copy.unwrap().value, raw);
    }

    /// The names of what was lost are nearly as large as the document was.
    #[tokio::test(start_paused = true)]
    async fn the_least_document_fits_and_names_every_part() {
        let r = R::new();
        let mut raw = bad();
        raw["bindings"] = json!([{"number":10_000}]);
        let fields = raw.as_object_mut().unwrap();
        for n in 0..18_500 {
            fields.insert(format!("f{n:054}"), json!(0));
        }
        raw["pad"] = json!("");
        let room = MAX_DOC_BYTES - 60 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        let doc = r.renews(raw).await;
        assert!(recovery::seat_write_fits(&doc, Revision(u64::MAX)).unwrap());
        assert_eq!(bindings::next_number(&doc), 10_001);
        // Those, `asks`, `bindings` and `pad`.
        assert_eq!(list(&doc["renewed"][0], "lost").len(), 18_503);
    }
}
