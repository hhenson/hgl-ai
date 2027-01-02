//! Where a standing role serves (hgl-ai#7336): the coordinator's `doc.coordinator.place`
//! goes before the seat's row in the rules (contracts/README.md, "The places of a standing
//! role"). It takes the row's part: what follows a changed row follows a move too.
use super::*;

pub(super) const PLACES: &str = "doc.coordinator.place.";
const CONTRACT: &str = "doc.coordinator.place.v1";

/// The name of the place document of the control seat `name`.
pub(super) fn document(name: &str) -> Option<String> {
    let token = kit::hub::key_token(name).ok()?;
    Some(format!("{PLACES}{token}"))
}

/// What the held seat of a document that cannot be gone by gives as its reason.
const REJECTED: &str = "its place document ";
/// The same where a turn from the place before has no end on record.
const UNENDED: &str = "its place before has no end on record of turn ";

/// The name of the seat whose place document is `name`.
pub(super) fn seat_of(name: &str) -> Option<String> {
    kit::hub::read_key_token(name.strip_prefix(PLACES)?).ok()
}

/// A place document as it was last read.
#[derive(Default)]
struct Known {
    /// None: it was deleted, and the row says where the seat serves.
    revision: Option<Revision>,
    /// The last value that can be gone by. Null: none was.
    value: Value,
    /// The number of the last such value. It outlives a deletion: it never falls.
    number: Option<u64>,
    /// Why the document at `revision` cannot be gone by.
    wrong: Option<String>,
}

/// The place documents, by their names.
#[derive(Default)]
pub(super) struct Places(BTreeMap<String, Known>);

impl Places {
    /// Take a document as the hub has it. False: it says nothing new.
    pub fn take(&mut self, bus: &Bus, doc: &Doc) -> bool {
        if doc.is_deleted() {
            let known = self.0.get_mut(&doc.name);
            let Some(known) = known.filter(|known| known.revision.is_some()) else {
                return false;
            };
            *known = Known {
                number: known.number,
                ..Known::default()
            };
            return true;
        }
        let known = self.0.entry(doc.name.clone()).or_default();
        // A watch can give older revisions again.
        if known.revision >= Some(doc.revision) {
            return false;
        }
        known.revision = Some(doc.revision);
        let number = doc.value["number"].as_u64();
        known.wrong = wrong(bus, doc).or_else(|| {
            let (before, now) = (known.number?, number?);
            (now < before).then(|| format!("{}{before}", lower(now)))
        });
        if let Some(why) = &known.wrong {
            tracing::warn!("{} at revision {} {why}", doc.name, doc.revision);
        } else {
            known.value = doc.value.clone();
            known.number = number;
        }
        true
    }

    /// Forget the numbers of the seats that have neither a document nor a row in `rules`:
    /// a new row starts at 1.
    pub fn forget(&mut self, rules: &Value) {
        let rows = bindings::list(rules, "seat").iter();
        let rows: Vec<_> = rows
            .filter_map(|row| document(row["name"].as_str()?))
            .collect();
        self.0
            .retain(|name, known| known.revision.is_some() || rows.contains(name));
    }

    /// The number of the last document `name` that could be gone by.
    fn number(&self, name: &str) -> Option<u64> {
        self.0.get(name)?.number
    }

    fn known(&self, name: &str) -> Option<&Known> {
        self.0.get(&document(name)?)
    }

    /// The place of the next turn of the seat `name`. None: its row says it.
    pub fn of(&self, name: &str) -> Option<&Value> {
        self.known(name)?.value.get("place")
    }

    /// Why no turn of the seat `name` may start, a `deliver` or not.
    pub fn bars(&self, name: &str) -> Option<String> {
        let known = self.known(name)?;
        if let Some(why) = &known.wrong {
            return Some(format!("{REJECTED}{why}"));
        }
        waits(&known.value)
    }

    /// What a start of the seat `name` is decided by, with the rules at `rules`.
    pub fn basis(&self, name: &str, rules: u64) -> Basis {
        let place = document(name).map(|doc| {
            let at = self.0.get(&doc).and_then(|known| known.revision);
            (doc, at)
        });
        Basis { rules, place }
    }
}

/// Why the document `doc` says nothing of its seat, whatever was there before.
pub(super) fn wrong(bus: &Bus, doc: &Doc) -> Option<String> {
    let value = &doc.value;
    if bus.check(CONTRACT, value).is_err() {
        return Some("is not by its contract".into());
    }
    let name = value["seat"].as_str().and_then(document);
    (name.as_ref() != Some(&doc.name)).then(|| "is of another seat".into())
}

fn lower(number: u64) -> String {
    format!("has the number {number} after ")
}

/// Why a bridge that states `reason` does not go by the document `value`: only it knows the
/// numbers from before. A reason that it had with another document is none.
pub(super) fn refused<'a>(value: &Value, reason: &'a str) -> Option<&'a str> {
    let why = reason.strip_prefix(REJECTED)?;
    why.starts_with(&lower(value["number"].as_u64()?))
        .then_some(why)
}

/// Whether `reason` is of a turn from the place before: no `deliver` passes it.
pub(super) fn unended(reason: &str) -> bool {
    reason.starts_with(UNENDED)
}

/// That the role of the place document `value` waits for room, and for which.
pub(super) fn waits(value: &Value) -> Option<String> {
    let waits = value.get("waits")?;
    let first = &waits["first"];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut why = format!("no place has room: {}", text(&waits["reason"]));
    if let (Some(model), Some(account)) = (first["model"].as_str(), first["account"].as_str()) {
        why += &format!("; first {model}@{account}");
        if let Some(until) = first["until"].as_str() {
            why += &format!(" at {until}");
        }
    }
    Some(why)
}

/// Where the role of the place document `value` serves and why, for a person.
pub(super) fn line(value: &Value) -> String {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let place = &value["place"];
    let mut line = format!(
        "place {}: {}@{}",
        value["number"],
        text(&place["model"]),
        text(&place["account"])
    );
    if let Some(effort) = place["effort"].as_str().filter(|effort| !effort.is_empty()) {
        line += &format!(" ({effort})");
    }
    line += &format!(
        " on {} since {}, {}: {}",
        text(&place["host"]),
        text(&value["since"]),
        text(&value["cause"]),
        text(&value["reason"])
    );
    if let Some(pin) = value.get("pin") {
        line += &format!(
            "; pinned to {}@{}",
            text(&pin["model"]),
            text(&pin["account"])
        );
    }
    if let Some(why) = waits(value) {
        line += &format!("; {why}");
    }
    line
}

/// Whether two bindings are of one place. Another effort alone is no move.
pub(super) fn same(one: &Value, other: &Value) -> bool {
    let mut keys = ["host", "account", "model"].iter();
    keys.all(|key| one[*key] == other[*key])
}

/// The row of a seat with the account, the model and the effort of its place.
pub(super) fn placed(row: &Value, place: &Value) -> Value {
    let mut row = row.clone();
    if let Some(fields) = row.as_object_mut() {
        for key in ["account", "model", "effort"] {
            match place.get(key) {
                Some(value) => fields.insert(key.into(), value.clone()),
                None => fields.remove(key),
            };
        }
    }
    row
}

/// The revisions that a start is decided by. They are read again once it is written: one
/// that changed takes the turn back.
#[derive(Clone)]
pub(super) struct Basis {
    rules: u64,
    /// The place document of a control seat, and its revision. None: there is none.
    place: Option<(String, Option<Revision>)>,
}

/// A worker's start goes by the rules alone.
impl From<u64> for Basis {
    fn from(rules: u64) -> Self {
        Self { rules, place: None }
    }
}

impl Basis {
    pub async fn stands(&self, bus: &Bus) -> Result<bool> {
        if !dispatch::current(bus, self.rules).await? {
            return Ok(false);
        }
        let Some((name, at)) = &self.place else {
            return Ok(true);
        };
        let live = bus.hub.doc_get(name).await?;
        Ok(live.map(|doc| doc.revision) == *at)
    }
}

impl RunState {
    pub fn basis(&self, name: &str) -> Basis {
        self.places.basis(name, self.revision)
    }
}

impl SeatRt {
    /// The seat is moved: each turn that has no end on record yet is of the place before,
    /// wherever the seat goes on from there.
    pub(super) fn leaves(&mut self) {
        let ends = self.ends.values_mut().map(|(run, _)| run);
        for run in self.running.iter_mut().chain(ends) {
            run.moved = true;
        }
    }

    /// Why no turn of the seat may start, a `deliver` or not. The end of a topic's turn can
    /// be kept from its document while the seat goes on, but not once the seat was moved.
    pub(super) fn barred(&self, state: &RunState) -> Option<String> {
        let mut ends = self.ends.values().map(|(run, _)| run);
        let before = ends.find(|run| run.moved);
        let why = state.places.bars(&self.cfg.name);
        why.or_else(|| before.map(|run| format!("{UNENDED}{}", run.id)))
    }
}

impl Bridge {
    /// Read every place document before the first seat is taken. The watch is open by then.
    pub(super) async fn read_places(&mut self) -> Result<()> {
        for doc in documents(&*self.bus.hub, PLACES, DOC_READS).await? {
            self.state.places.take(&self.bus, &doc);
        }
        Ok(())
    }

    /// A place document changed: the seats are taken and let go as after a change of the
    /// rules. False: it says nothing new.
    pub(super) async fn moved(&mut self, doc: Doc) -> Result<bool> {
        let before = self.state.places.number(&doc.name);
        if !self.state.places.take(&self.bus, &doc) {
            return Ok(false);
        }
        // The watch can skip the moves between: only the number tells of a way there and back.
        if before.is_some()
            && self.state.places.number(&doc.name) != before
            && let Some(seat) = seat_of(&doc.name).and_then(|name| self.seats.get_mut(&name))
        {
            seat.leaves();
        }
        if !self.state.invalid && !self.state.rules.is_null() {
            let (seats, _) = self.read_rules(&self.state.rules)?;
            self.assign(seats).await?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, revision: u64, number: u64) -> Doc {
        let value = json!({"seat":name,"role":"designer","number":number,
            "place":{"account":"login","model":"model-a","host":"one"},"cause":"start",
            "reason":"the row's own place","since":"20261219T120000Z","rules":1});
        Doc {
            name: document(name).unwrap(),
            value,
            revision: Revision(revision),
            created: kit::clock::parse_stamp("20261219T120000Z").unwrap(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_reads_places_together_even_without_batch_support() {
        let (mut bridge, player) = service::tests::maintenance().await;
        let coordinator = player.connect("coordinator");
        let first = doc("a", 1, 1);
        let second = doc("b", 2, 2);
        for place in [&first, &second] {
            coordinator
                .doc_create(&place.name, place.value.clone())
                .await
                .unwrap();
        }
        let gate = player.hub.gate(&format!("get:{}", first.name));
        let other = player.hub.gate(&format!("get:{}", second.name));
        {
            let read = bridge.read_places();
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            let both = futures::future::join(gate.reached(), other.reached());
            tokio::pin!(both);
            assert!(futures::poll!(&mut both).is_ready());
            gate.open();
            other.open();
            read.await.unwrap();
        }
        assert_eq!(bridge.state.places.number(&first.name), Some(1));
        assert_eq!(bridge.state.places.number(&second.name), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn startup_skips_a_place_deleted_after_listing() {
        let (mut bridge, player) = service::tests::maintenance().await;
        let coordinator = player.connect("coordinator");
        let gone = doc("a", 1, 1);
        let kept = doc("b", 2, 2);
        let at = coordinator
            .doc_create(&gone.name, gone.value)
            .await
            .unwrap();
        coordinator
            .doc_create(&kept.name, kept.value)
            .await
            .unwrap();
        let listed = player.hub.gate(&format!("keys:{PLACES}"));
        {
            let read = bridge.read_places();
            tokio::pin!(read);
            tokio::select! {
                () = listed.reached() => {}
                _ = &mut read => panic!("missed the place listing"),
            }
            coordinator.doc_delete(&gone.name, at).await.unwrap();
            listed.open();
            read.await.unwrap();
        }
        assert!(bridge.state.places.of("a").is_none());
        assert_eq!(bridge.state.places.number(&kept.name), Some(2));
    }

    /// The key of a document is the seat's token. An older revision, as a watch can give
    /// again, changes nothing, and a deletion leaves the seat to its row.
    #[test]
    fn a_seat_goes_by_the_newest_revision_of_its_own_document() {
        let bus = Bus::test_bus();
        let mut places = Places::default();
        let newest = doc("desk_b", 7, 3);
        assert_eq!(newest.name, "doc.coordinator.place.desk_5fb");
        assert!(places.take(&bus, &newest));
        assert!(!places.take(&bus, &newest));
        assert!(!places.take(&bus, &doc("desk_b", 5, 2)));
        assert_eq!(places.of("desk_b").unwrap()["host"], "one");
        assert_eq!(places.bars("desk_b"), None);
        assert!(places.of("desk").is_none());
        // Another seat's value under this key bars the seat, which stays where it was.
        let mut other = doc("desk", 8, 4);
        other.name = newest.name.clone();
        assert!(places.take(&bus, &other));
        assert!(places.bars("desk_b").unwrap().contains("another seat"));
        assert_eq!(places.of("desk_b").unwrap()["host"], "one");
        let gone = Doc {
            value: Value::Null,
            revision: Revision(0),
            ..newest
        };
        assert!(places.take(&bus, &gone));
        assert!(!places.take(&bus, &gone));
        assert!(places.of("desk_b").is_none() && places.bars("desk_b").is_none());
    }

    /// The row holds while there is no document, but the number still never falls. Only a
    /// row that went away starts at 1 again.
    #[test]
    fn a_deletion_keeps_the_number_while_the_row_is_there() {
        let bus = Bus::test_bus();
        let mut places = Places::default();
        assert!(places.take(&bus, &doc("desk", 7, 3)));
        let gone = |places: &mut Places| {
            let mut gone = doc("desk", 0, 1);
            gone.value = Value::Null;
            places.take(&bus, &gone)
        };
        assert!(gone(&mut places) && !gone(&mut places));
        assert!(places.of("desk").is_none() && places.bars("desk").is_none());
        places.forget(&json!({"seat":[{"name":"desk"}]}));
        assert!(places.take(&bus, &doc("desk", 9, 1)));
        let why = places.bars("desk").unwrap();
        assert_eq!(why, "its place document has the number 1 after 3");
        assert_eq!(
            refused(&doc("desk", 9, 1).value, &why),
            why.strip_prefix(REJECTED)
        );
        assert_eq!(refused(&doc("desk", 9, 4).value, &why), None);
        assert!(places.of("desk").is_none());
        assert!(places.take(&bus, &doc("desk", 10, 3)));
        assert_eq!(places.bars("desk"), None);
        // Not while the document is there.
        places.forget(&json!({"seat":[]}));
        assert!(places.of("desk").is_some());
        assert!(gone(&mut places));
        places.forget(&json!({"seat":[]}));
        assert!(places.take(&bus, &doc("desk", 12, 1)));
        assert_eq!(places.bars("desk"), None);
    }

    /// The place's effort alone counts: without one the runtime's default holds.
    #[test]
    fn a_place_goes_before_the_row_in_all_its_parts() {
        let row = json!({"name":"desk","role":"designer","account":"a","model":"m",
            "effort":"high"});
        let place = json!({"account":"b","model":"n","host":"two"});
        assert_eq!(
            placed(&row, &place),
            json!({"name":"desk","role":"designer","account":"b","model":"n"})
        );
    }
}
