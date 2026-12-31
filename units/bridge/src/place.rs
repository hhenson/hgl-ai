//! Where a standing role serves (hgl-ai#7336): the coordinator's `doc.coordinator.place`
//! goes before the seat's row in the rules (contracts/README.md, "The places of a standing
//! role"). It takes the row's part: what follows a changed row follows a move too.
use super::*;

pub(super) const PLACES: &str = "doc.coordinator.place.";
const CONTRACT: &str = "doc.coordinator.place.v1";

/// The name of the place document of the control seat `name`.
fn document(name: &str) -> Option<String> {
    let token = kit::hub::key_token(name).ok()?;
    Some(format!("{PLACES}{token}"))
}

/// A place document as it was last read.
struct Known {
    revision: Revision,
    /// The last value that can be gone by. Null: none was.
    value: Value,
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
            return self.0.remove(&doc.name).is_some();
        }
        let known = self.0.get(&doc.name);
        // A watch can give older revisions again.
        if known.is_some_and(|known| known.revision >= doc.revision) {
            return false;
        }
        let was = known.map_or(Value::Null, |known| known.value.clone());
        let wrong = wrong(bus, &was, doc);
        if let Some(why) = &wrong {
            tracing::warn!("{} at revision {} {why}", doc.name, doc.revision);
        }
        let value = match wrong {
            None => doc.value.clone(),
            Some(_) => was,
        };
        let known = Known {
            revision: doc.revision,
            value,
            wrong,
        };
        self.0.insert(doc.name.clone(), known);
        true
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
            return Some(format!("its place document {why}"));
        }
        waits(&known.value)
    }

    /// What a start of the seat `name` is decided by, with the rules at `rules`.
    pub fn basis(&self, name: &str, rules: u64) -> Basis {
        let place = document(name).map(|doc| {
            let at = self.0.get(&doc).map(|known| known.revision);
            (doc, at)
        });
        Basis { rules, place }
    }
}

/// Why the document `doc`, after the value `was`, cannot be gone by.
fn wrong(bus: &Bus, was: &Value, doc: &Doc) -> Option<String> {
    let value = &doc.value;
    if bus.check(CONTRACT, value).is_err() {
        return Some("is not by its contract".into());
    }
    let name = value["seat"].as_str().and_then(document);
    if name.as_ref() != Some(&doc.name) {
        return Some("is of another seat".into());
    }
    let (before, now) = (was["number"].as_u64(), value["number"].as_u64());
    (now < before).then(|| {
        let [before, now] = [before, now].map(Option::unwrap_or_default);
        format!("has the number {now} after {before}")
    })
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

impl Bridge {
    /// Read every place document before the first seat is taken. The watch is open by then.
    pub(super) async fn read_places(&mut self) -> Result<()> {
        for name in self.bus.hub.doc_keys(PLACES).await? {
            if let Some(doc) = self.bus.hub.doc_get(&name).await? {
                self.state.places.take(&self.bus, &doc);
            }
        }
        Ok(())
    }

    /// A place document changed: the seats are taken and let go as after a change of the
    /// rules. False: it says nothing new.
    pub(super) async fn moved(&mut self, doc: Doc) -> Result<bool> {
        if !self.state.places.take(&self.bus, &doc) {
            return Ok(false);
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
        // The first of a new row starts at 1.
        assert!(places.take(&bus, &doc("desk_b", 9, 1)));
        assert_eq!(places.bars("desk_b"), None);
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
