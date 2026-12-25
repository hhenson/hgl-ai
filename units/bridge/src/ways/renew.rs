//! The way `seat-renew` (override.bridge.v2): past a seat's document that cannot be
//! read. The raw document is kept whole first. Then each part of it that reads is written
//! again as it was, and the rest is dropped and named in the document's `renewed`.
use super::*;
use kit::hub::{is_host, is_id, key_token, nats::MAX_MESSAGE_BYTES};
use std::collections::BTreeSet;

/// The fields that are read row by row.
const ROWED: [&str; 5] = ["bindings", "turns", "asks", "topics", "events"];
/// Without one of these it is not known which binding is in force.
const FORCE: [&str; 5] = ["bindings", "voided", "ended", "closing", "cleared"];
/// No seat comes near this many bindings: a higher number is a damaged one, and every
/// number below the highest is written out.
const MOST_BINDINGS: u64 = 10_000;
/// The bounds that `override-record.v1` gives for what a way set aside.
const ENTRIES: usize = 64;
const ENTRY: usize = 256;

const TURN: &str = "evt.bridge.turn";
const DECISION: &str = "evt.coordinator.decision";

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

/// The name of a dropped field, as the contract takes it.
fn part(field: &str) -> String {
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    let named = field.len() <= 64
        && field.starts_with(|c: char| c.is_ascii_lowercase())
        && field.chars().all(word);
    let name = if named { field } else { "other" };
    name.into()
}

fn number(value: &Value) -> Option<u64> {
    let within = |n: &u64| (1..=MOST_BINDINGS).contains(n);
    value.as_u64().filter(within)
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

/// The highest binding number that the raw document has, and whether that is certain: each
/// number up to it is there.
fn numbers(raw: &Value) -> (u64, bool) {
    let mut all = BTreeSet::new();
    let mut shown = raw.is_object();
    for field in ["bindings", "voided"] {
        match raw.get(field) {
            None => shown &= field == "voided",
            Some(Value::Array(rows)) => {
                for row in rows {
                    let own = if field == "bindings" {
                        &row["number"]
                    } else {
                        row
                    };
                    shown &= number(own).is_some();
                    all.extend(number(own));
                }
            }
            Some(_) => shown = false,
        }
    }
    all.extend(number(&raw["turn"]["binding"]));
    let ends = list(raw, "turns").iter();
    all.extend(ends.filter_map(|end| number(&end["body"]["binding"])));
    let highest = all.last().copied().unwrap_or(0);
    (highest, shown && highest == all.len() as u64)
}

/// `what` and these parts, on as many lines as they need.
fn packed(what: &str, parts: &[&str]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for part in parts {
        match lines.last_mut() {
            Some(line) if line.chars().count() + part.len() + 2 <= ENTRY => {
                line.push_str(", ");
                line.push_str(part);
            }
            _ => lines.push(format!("{what}: {part}")),
        }
    }
    lines
}

/// What the rewrite set aside, for the record.
fn lines(seat: &Seat, lost: &[&str], raw: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let bound = !matches!(seat, Seat::Control { .. });
    if bound {
        // The host of each dropped end, where the row still says it.
        let mut hosts: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for part in lost {
            let Some(row) = part.strip_prefix("turns") else {
                continue;
            };
            let at = row
                .trim_matches(|c: char| matches!(c, '[' | ']'))
                .parse::<usize>()
                .ok();
            let host = at.and_then(|at| raw["turns"][at]["body"]["host"].as_str());
            let host = host.filter(|host| is_host(host)).unwrap_or("its host");
            hosts.entry(host).or_default().push(part);
        }
        let task = seat::task(seat);
        let task = format!(
            "{}#{}",
            task["repo"].as_str().unwrap_or_default(),
            task["issue"]
        );
        for (host, parts) in hosts {
            let what = format!("the tree of {task} on {host} may hold work that was not pushed");
            lines.extend(packed(&what, &parts));
        }
        let lost: Vec<String> = lost.iter().map(|part| (*part).to_owned()).collect();
        if FORCE.iter().any(|field| dropped(&lost, field)) {
            lines.push(match seat {
                Seat::Worker { .. } => "the binding in force: the coordinator binds the worker \
                     again, or `hgl-ai coordinator override step` does"
                    .into(),
                _ => "the binding in force: the bridge of its control seat binds it again".into(),
            });
        }
    }
    lines.extend(packed("dropped", lost));
    if lines.len() > ENTRIES {
        let more = lines.len() - (ENTRIES - 1);
        lines.truncate(ENTRIES - 1);
        lines.push(format!(
            "{more} more lines: `renewed` in the seat's document names every part"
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
    /// The hub's events on turns and bindings, read once where they are needed.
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
            let kinds = [TURN.to_owned(), DECISION.to_owned()];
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

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        match self.bus.hub.fetch(id).await {
            // Another unit's message, so none of a turn.
            Err(HubError::Denied { .. }) => Ok(None),
            found => Ok(found?),
        }
    }

    /// The published start of the document's turn, which cannot be read. Where it does not
    /// say its id, that is the seat's last start, if no end of it is known.
    async fn started(&mut self) -> Result<Option<Value>> {
        let raw = self.raw;
        if let Some(id) = raw["turn"]["id"].as_str().filter(|id| is_id(id)) {
            let found = self.fetch(id).await?.filter(|msg| {
                self.of_turn(msg) && msg.body["phase"] == "started" && msg.body["id"] == id
            });
            return Ok(found.map(|msg| msg.body));
        }
        self.read_events().await?;
        let feed = self.feed.as_ref().context("no events")?;
        let mut last: Option<&Value> = None;
        for msg in feed.events.iter().filter(|msg| self.of_turn(msg)) {
            match msg.body["phase"].as_str() {
                Some("started") => last = Some(&msg.body),
                Some("ended" | "failed") if last.is_some_and(|s| s["id"] == msg.body["id"]) => {
                    last = None;
                }
                _ => {}
            }
        }
        let decided = |start: &&Value| {
            let mut ends = list(raw, "turns").iter();
            !ends.any(|end| end["body"]["id"] == start["id"])
        };
        Ok(last.filter(decided).cloned())
    }

    /// The turn that `start` states, with what else its end needs of the raw one.
    fn turn_of(&self, start: Value) -> Result<Value> {
        let id = start["id"].as_str().context("no turn id")?;
        let old = &self.raw["turn"];
        let end = old["end_id"]
            .as_str()
            .filter(|end| is_id(end) && *end != id);
        let end = end.map_or_else(
            || format!("end-{:x}", Sha256::digest(id)),
            ToOwned::to_owned,
        );
        let notes: Vec<_> = list(&start, "notes")
            .iter()
            .map(|n| n["id"].clone())
            .collect();
        let mut turn = json!({"id":id,"started_at":start["started_at"],"notes":notes,
            "end_id":end,"retained":true,"round":work::round(&start)});
        if let Some(binding) = start.get("binding") {
            turn["binding"] = binding.clone();
        }
        for (key, fits) in [
            ("answers", old["answers"].is_array()),
            ("ends_task", old["ends_task"].is_u64()),
            ("closing_note", old["closing_note"].is_object()),
            ("override", old["override"].is_string()),
        ] {
            if fits {
                turn[key] = old[key].clone();
            }
        }
        turn["start"] = start;
        Ok(turn)
    }

    /// The document with the end of `turn`: failed, by a restart. None: it cannot be read so.
    async fn ended(&self, turn: Value) -> Result<Option<Value>> {
        let now = self.bus.hub.clock().now();
        let out = TurnOut::failed("restart");
        let end_id = turn["end_id"].as_str().context("no end id")?;
        // Only one that was in the document before this is out already.
        let stated = self.fetch(end_id).await?;
        let mut next = self.next.clone();
        next["turn"] = turn.clone();
        replies::commit(&seat::document(&self.name), &mut next);
        let decided = if let Some(stated) = stated {
            let own = self.of_turn(&stated)
                && matches!(stated.body["phase"].as_str(), Some("ended" | "failed"))
                && stated.body["id"] == turn["id"];
            if !own {
                return Ok(None);
            }
            let mut end = work::row(&turn, stated.body, false);
            end["published"] = json!(true);
            let fields = end.as_object_mut().context("no end")?;
            fields.remove("began");
            Self::add(&mut next, end)
        } else if self.bound() {
            work::ended(&next, &out, None, true, now)
        } else {
            out.end_event(&turn, now).and_then(|body| {
                let end = json!({"id":end_id,"body":body,"model_ran":false,"published":false});
                Self::add(&mut next, end)
            })
        };
        Ok(decided.ok().filter(|next| self.reads(next)))
    }

    fn add(next: &mut Value, end: Value) -> Result<Value> {
        let fields = next.as_object_mut().context("invalid seat")?;
        fields.remove("turn");
        push(next, "turns", end)?;
        Ok(next.clone())
    }

    /// Keep the turn, or give it its end. False: it could have neither.
    async fn settle_turn(&mut self, forced: bool) -> Result<bool> {
        let Some(turn) = self.raw.get("turn") else {
            return Ok(true);
        };
        let mut with = self.next.clone();
        with["turn"] = turn.clone();
        if self.reads(&with) {
            if !forced {
                self.next = with;
                return Ok(true);
            }
            // Its binding is void, so no bridge would end it, and a bind waits for its end.
            let rules = self.bus.hub.doc_get(RULES).await?;
            let rules = rules.map_or(Value::Null, |rules| rules.value);
            match work::cut(self.bus, &with, &rules).await {
                Err(error) if outage::away(&error) => return Err(error),
                // It never ran, and its note starts another.
                Ok(Some(work::Cut::Not)) => return Ok(true),
                Ok(Some(work::Cut::Admitted(turn))) => {
                    if let Some(next) = self.ended(turn).await? {
                        self.next = next;
                        return Ok(true);
                    }
                }
                Ok(None) | Err(_) => {}
            }
        }
        self.lose("turn".into());
        let Some(start) = self.started().await? else {
            return Ok(false);
        };
        let turn = self.turn_of(start)?;
        let ended = self.ended(turn).await?;
        let done = ended.is_some();
        self.next = ended.unwrap_or_else(|| self.next.clone());
        Ok(done)
    }

    /// The highest binding number that was used.
    async fn highest(&mut self) -> Result<u64> {
        let (mut highest, shown) = numbers(self.raw);
        if shown {
            return Ok(highest);
        }
        self.read_events().await?;
        let feed = self.feed.as_ref().context("no events")?;
        for msg in &feed.events {
            let binding = &msg.body["binding"];
            let used = if msg.env.kind == DECISION {
                let to = serde_json::from_value::<Seat>(binding["worker"].clone());
                let ours = msg.env.sender == "coordinator" && to.is_ok_and(|to| to == *self.seat);
                ours.then(|| number(&binding["number"]))
            } else {
                self.of_turn(msg).then(|| number(binding))
            };
            highest = highest.max(used.flatten().unwrap_or(0));
        }
        Ok(highest)
    }

    /// No number up to `highest` is given again.
    fn void_unbound(next: &mut Value, highest: u64) {
        let kept: BTreeSet<_> = list(next, "bindings")
            .iter()
            .filter_map(|b| b["number"].as_u64())
            .collect();
        let mut voided = list(next, "voided").to_vec();
        for n in (1..=highest).filter(|n| !kept.contains(n)) {
            if !voided.iter().any(|v| *v == n) {
                voided.push(json!(n));
            }
        }
        if !voided.is_empty() {
            next["voided"] = json!(voided);
        }
    }

    /// List every topic of the control seat whose document is not cleared.
    async fn list_topics(&mut self) -> Result<()> {
        let Seat::Control { name } = self.seat else {
            return Ok(());
        };
        let token = key_token(name).map_err(anyhow::Error::msg)?;
        let mut topics = list(&self.next, "topics").to_vec();
        for key in self
            .bus
            .hub
            .doc_keys(&format!("{}topic.{token}.", seat::SEATS))
            .await?
        {
            let Ok(topic) = seat::parts(seat::name_of(&key)) else {
                continue;
            };
            let cleared = match self.bus.hub.doc_get(&key).await {
                // One that is no JSON is held, and stays listed.
                Err(HubError::Invalid(_)) => false,
                doc => doc?.is_none_or(|doc| doc.value["cleared"] == true),
            };
            let topic = json!(topic);
            if !cleared && !topics.contains(&topic) {
                topics.push(topic);
            }
        }
        if !topics.is_empty() {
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
        let highest = if bound { self.highest().await? } else { 0 };
        self.list_topics().await?;
        let whole = turn
            && self.raw.is_object()
            && !dropped(&self.lost, "turns")
            && !dropped(&self.lost, "renewed");
        let renewed = |whole: bool, lost: &[String]| json!({"request":request,"revision":at.0,"turns_whole":whole,"lost":lost});
        let mut next = self.next.clone();
        Self::void_unbound(&mut next, highest);
        push(&mut next, "renewed", renewed(whole, &self.lost))?;
        if self.reads(&next) && recovery::seat_write_fits(&next, at)? {
            return Ok(next);
        }
        // Too large, or its parts do not read together: this always gets past.
        let mut least = self.base.clone();
        let raw = self.raw;
        let fields = raw.as_object().into_iter().flatten();
        for (field, _) in fields.filter(|(f, _)| !matches!(f.as_str(), "seat" | "repo" | "issue")) {
            self.lose(part(field));
        }
        // A field that is lost whole is named once, without its rows.
        self.lost.retain(|part| !part.contains('['));
        Self::void_unbound(&mut least, highest);
        push(&mut least, "renewed", renewed(false, &self.lost))?;
        Ok(least)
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
            let mut rows = list(&doc.value, "renewed").iter();
            if let Some(row) = rows.find(|row| row["request"] == request) {
                return self.renewed(req, ov, &seat, row, wrote).await;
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
            if self.waiting.runs(&self.bus, &name) {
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
            self.keep(&format!("{BEFORE}{request}"), doc.value.clone())
                .await?;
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

    /// The document has the rewrite of this request, by its `row`.
    async fn renewed(
        &self,
        req: &Message,
        ov: &Override,
        seat: &Seat,
        row: &Value,
        wrote: Option<Revision>,
    ) -> Result<Option<WayOutcome>> {
        let name = seat::key(seat)?;
        if seat::is_bound(&name) {
            // A binding that is void has no bridge that states the end of its turn.
            let record = self.bus.bound.open(&name);
            let mut record = record.lock().await;
            let stated = match seat::read(&self.bus, &mut record).await {
                Ok(()) => work::publish_ends(&self.bus, &mut record).await,
                Err(error) => Err(error),
            };
            if let Err(error) = stated {
                tracing::warn!("the next bridge of {name} states its ends: {error:#}");
            }
        }
        let copy = format!("{BEFORE}{}", req.env.id);
        let kept = self.bus.hub.doc_get(&copy).await?;
        let before = kept.map_or_else(|| json!(ov.item), |kept| kept.value);
        let lost: Vec<_> = list(row, "lost").iter().filter_map(Value::as_str).collect();
        let mut changed = Changed {
            set_aside: lines(seat, &lost, &before),
            before: Some(before),
            after: Some(json!({ "renewed": row })),
            revision: wrote.map(|revision| revision.0),
            ..Default::default()
        };
        // The record repeats the request, and has an envelope of its own.
        let size = json!([changed, req.body]).to_string().len() + 2048;
        if size > MAX_MESSAGE_BYTES {
            changed.before = None;
            changed.set_aside.truncate(ENTRIES - 1);
            changed.set_aside.push(format!(
                "the old document is too large for this record: {copy} has it whole"
            ));
        }
        done(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::hub::nats::MAX_DOC_BYTES;

    fn worker() -> Seat {
        Seat::from_key("worker.impl.demo.12").unwrap()
    }

    #[test]
    fn the_highest_number_is_certain_only_where_each_one_is_there() {
        for (raw, highest, shown) in [
            (json!({"bindings":[]}), 0, true),
            (json!({"bindings":[{"number":1}],"voided":[2]}), 2, true),
            // The row is bad, and still says its number.
            (json!({"bindings":[{"number":1},{"number":2}]}), 2, true),
            (json!({"bindings":[{"number":1},{"number":"2"}]}), 1, false),
            (json!({"bindings":[{"number":3}]}), 3, false),
            (json!({"bindings":[{"number":1}],"voided":"2"}), 1, false),
            (json!({"voided":[1]}), 1, false),
            (json!({"bindings":[{"number":u64::MAX}]}), 0, false),
            (
                json!({"bindings":[{"number":1}],"turn":{"binding":2}}),
                2,
                true,
            ),
            (json!("text"), 0, false),
        ] {
            assert_eq!(numbers(&raw), (highest, shown), "{raw}");
        }
    }

    #[test]
    fn each_dropped_part_is_named_within_the_bounds_of_a_record() {
        let raw =
            json!({"turns":[{"body":{"host":"host-a"}},{"body":{}},{"body":{"host":"host-a"}}]});
        let said = lines(&worker(), &["turns[0]", "turns[1]", "turns[2]"], &raw);
        let tree =
            |host: &str| format!("the tree of demo#12 on {host} may hold work that was not pushed");
        assert_eq!(
            said,
            [
                format!("{}: turns[0], turns[2]", tree("host-a")),
                format!("{}: turns[1]", tree("its host")),
                "dropped: turns[0], turns[1], turns[2]".into(),
            ]
        );
        let many: Vec<_> = (0..5000).map(|n| format!("asks[{n}]")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        let said = lines(&worker(), &many, &Value::Null);
        assert_eq!(said.len(), ENTRIES);
        assert!(said.iter().all(|line| line.chars().count() <= ENTRY));
        assert!(said[ENTRIES - 1].contains("more lines"));
    }

    #[test]
    fn a_dropped_field_has_a_name_that_the_contract_takes() {
        for (field, name) in [
            ("handoff", "handoff"),
            ("cleared_by", "cleared_by"),
            ("Odd", "other"),
            ("a-b", "other"),
            ("", "other"),
        ] {
            assert_eq!(part(field), name);
        }
        let lost = ["turns[2]".to_owned(), "turn".to_owned()];
        assert!(dropped(&lost, "turns") && dropped(&lost, "turn"));
        assert!(!dropped(&["turns[2]".into()], "turn"));
    }

    /// What reads of it has no room for the word on what was lost.
    #[tokio::test(start_paused = true)]
    async fn a_document_that_is_too_large_leaves_the_seat_and_its_numbers() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: Arc::new(p.hub.connect("bridge.one")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let mut raw = json!({"seat":worker(),"repo":"demo","issue":12,"asks":[{"id":"q"}],
            "bindings":[{"number":1,"host":"one"}],"voided":[2],"pad":""});
        let room = MAX_DOC_BYTES - 100 - raw.to_string().len();
        raw["pad"] = json!("x".repeat(room));
        let key = "doc.bridge.seat.worker.impl.demo.12";
        let at = bus.hub.doc_create(key, raw.clone()).await.unwrap();
        let ways = Ways {
            bus: bus.clone(),
            tree: Box::new(ScriptedTree(Arc::new(|_| (0, Value::Null)))),
            shown: Default::default(),
            waiting: Default::default(),
        };
        let body = json!({"way":SEAT_RENEW,"reason":"it stands still",
            "item":{"id":"worker.impl.demo.12","at":at.0,"host":"one"}});
        let ov: Override = serde_json::from_value(body.clone()).unwrap();
        let draft = Draft::new("req.bridge.override", body).v(2).id("r1");
        let (env, body) = draft.stamp("operator", &kit::ScriptedClock::at_epoch());
        let place = kit::Place::new("requests", 1);
        let outcome = ways.go(&Message { env, body, place }, &ov).await;
        let Some(WayOutcome::Done(changed)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(changed.before.is_none());
        let said = changed.set_aside.last().unwrap();
        assert!(said.contains("too large"), "{said}");
        let doc = bus.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(
            doc.value,
            json!({"seat":worker(),"repo":"demo","issue":12,"bindings":[],"voided":[1,2],
                "renewed":[{"request":"r1","revision":at.0,"turns_whole":false,
                    "lost":["asks","bindings","pad","voided"]}]})
        );
        let copy = bus.hub.doc_get("doc.bridge.before.r1").await.unwrap();
        assert_eq!(copy.unwrap().value, raw);
    }
}
