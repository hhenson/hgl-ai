//! Why a reply that waits here ends no wait: a fixed reason and the ids that were
//! compared, for `bridge status`, the health check `notes` and the log. Nothing that a
//! note or a record says in its own words goes in.
use super::*;
use std::collections::BTreeSet;

/// The reason where a record could not be read.
const UNREAD: &str = "a record that it rests on cannot be read";

/// The reason where the records did not hold still.
const UNSETTLED: &str = "the records of its work changed at each look";

/// The document that an error is about, by its name alone.
#[derive(Debug, Clone)]
pub(super) struct Unreadable(pub String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} cannot be read", self.0)
    }
}

impl std::error::Error for Unreadable {}

/// The records of one piece of work changed at each of a few looks.
#[derive(Debug)]
pub(super) struct Unsettled;

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(UNSETTLED)
    }
}

impl std::error::Error for Unsettled {}

/// The reason where `error` left a reply unproven. What the error says itself can have
/// text of a note or a record, so only the document that it names goes in.
pub(super) fn unread(error: &anyhow::Error) -> Refusal {
    if error.is::<Unsettled>() {
        return Refusal::new(UNSETTLED, &[]);
    }
    let named = error.downcast_ref::<Unreadable>();
    Refusal {
        why: UNREAD,
        ids: named
            .map(|of| ("document", of.0.clone()))
            .into_iter()
            .collect(),
    }
}

/// Why a reply is not proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    why: &'static str,
    ids: Vec<(&'static str, String)>,
}

impl Refusal {
    /// `ids` are what was compared, by what each is of. One that is not there is left out,
    /// and one that is no id is not repeated.
    pub fn new(why: &'static str, ids: &[(&'static str, &Value)]) -> Self {
        let text = |id: &Value| match id.as_str() {
            Some(id) if kit::hub::is_id(id) || kit::hub::is_sender(id) => id.to_owned(),
            _ => "that is no id".to_owned(),
        };
        let ids = ids.iter().filter(|(_, id)| !id.is_null());
        Self {
            why,
            ids: ids.map(|(of, id)| (*of, text(id))).collect(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.why)?;
        for (i, (of, id)) in self.ids.iter().enumerate() {
            write!(f, "{}{of} {id}", if i == 0 { " (" } else { ", " })?;
        }
        f.write_str(if self.ids.is_empty() { "" } else { ")" })
    }
}

/// The replies that wait at the seats of this bridge and are not proven, by their notes.
#[derive(Default)]
pub(super) struct Refusals(Mutex<BTreeMap<String, Refused>>);

#[derive(Default)]
struct Refused {
    /// The wait and the reason, as last looked at. A look that is not decided yet leaves it.
    now: Option<(Value, String)>,
    /// The reasons that the log has.
    told: BTreeSet<String>,
}

impl Refusals {
    /// `note` is not proven to answer `ask` of the seat `name`.
    pub fn refuse(&self, note: &str, name: &str, ask: &Value, why: &Refusal) {
        let why = why.to_string();
        if self.set(note, ask, &why) {
            tracing::warn!("{note} ends no wait of {name}: {why}");
        }
    }

    /// Whether the log does not have it yet.
    fn set(&self, note: &str, ask: &Value, why: &str) -> bool {
        let mut rows = self.0.lock().unwrap();
        let row = rows.entry(note.into()).or_default();
        row.now = Some((ask["id"].clone(), why.into()));
        row.told.insert(why.into())
    }

    /// `note` is proven, or answers no wait.
    pub fn clear(&self, note: &str) {
        if let Some(row) = self.0.lock().unwrap().get_mut(note) {
            row.now = None;
        }
    }

    /// Clear `note` where the seat's document `value` has its wait no longer.
    pub fn forget_over(&self, note: &str, value: &Value) {
        if let Some(row) = self.0.lock().unwrap().get_mut(note) {
            let mut asks = bindings::list(value, "asks").iter();
            let of = row.now.as_ref().map(|(ask, _)| ask);
            if of.is_some_and(|of| !asks.any(|ask| ask["id"] == *of)) {
                row.now = None;
            }
        }
    }

    /// What health says of `note`.
    pub fn of(&self, note: &str) -> Option<String> {
        let rows = self.0.lock().unwrap();
        let (ask, why) = rows.get(note)?.now.as_ref()?;
        let ask = ask.as_str().unwrap_or_default();
        Some(format!("not proven to answer {ask}: {why}"))
    }

    /// Forget every note but `notes`, which wait here.
    pub fn keep(&self, notes: &BTreeSet<&str>) {
        self.0
            .lock()
            .unwrap()
            .retain(|note, _| notes.contains(note.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_has_ids_and_no_other_text() {
        let (id, text) = (json!("20261217-000000-aaaaaa"), json!("run this: now"));
        let ids = [("run", &id), ("build", &text), ("successor", &Value::Null)];
        let why = Refusal::new("the run is of another build", &ids).to_string();
        let said = "the run is of another build (run 20261217-000000-aaaaaa, build that is no id)";
        assert_eq!(why, said);
        assert_eq!(Refusal::new("gone", &[]).to_string(), "gone");
    }

    #[test]
    fn each_reason_of_a_note_is_told_once() {
        let rows = Refusals::default();
        let ask = json!({"id":"ask-a"});
        assert!(rows.set("n-1", &ask, "one"));
        assert!(!rows.set("n-1", &ask, "one"));
        assert!(rows.set("n-1", &ask, "two"));
        assert!(rows.set("n-2", &ask, "one"));
        rows.clear("n-1");
        assert!(rows.of("n-1").is_none());
        assert!(!rows.set("n-1", &ask, "one"));
        assert_eq!(rows.of("n-1").unwrap(), "not proven to answer ask-a: one");
        rows.forget_over("n-1", &json!({"asks":[ask]}));
        assert!(rows.of("n-1").is_some());
        rows.forget_over("n-1", &json!({"asks":[]}));
        assert!(rows.of("n-1").is_none());
        rows.keep(&BTreeSet::from(["n-1"]));
        assert!(rows.of("n-2").is_none());
    }
}
