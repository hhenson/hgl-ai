//! `seen` of the risk document: each label that was seen on a subject and that
//! the history has not accounted for since. The contract's Memory.
use super::evidence::IssueRef;
use super::{MAX_DOC_BYTES, ROOM};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The most that a result takes, with all that is kept beside it.
pub(super) const LIMIT: usize = MAX_DOC_BYTES - ROOM;

/// A subject and a label of it, in lower case as v2 compares them.
type Key = (IssueRef, String);

fn key(who: &IssueRef, label: &str) -> Key {
    (who.clone(), label.to_ascii_lowercase())
}

/// `from`: the smallest id of a record of this subject's own timeline that is
/// known to be later than the sighting. None: the order is not known, so no
/// record is. It says nothing of another timeline.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    /// As the forge had it.
    label: String,
    from: Option<u64>,
}

/// The rows, and the references that led to each subject.
#[derive(Debug, Clone, Default)]
struct Rows {
    of: BTreeMap<Key, Row>,
    names: BTreeMap<IssueRef, BTreeSet<IssueRef>>,
}

/// Whether every row is there. If not, the greatest `from` of those left out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Whole {
    Yes,
    No(Option<u64>),
}

fn later(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    Some(a?.max(b?))
}

impl Whole {
    fn without(self, from: Option<u64>) -> Self {
        match self {
            Self::Yes => Self::No(from),
            Self::No(old) => Self::No(later(old, from)),
        }
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn issue(value: &Value) -> Option<IssueRef> {
    IssueRef::deserialize(value).ok()
}

/// Each reference of a result that led to an issue, with that issue.
fn led(result: &Value) -> impl Iterator<Item = (IssueRef, IssueRef)> {
    std::iter::once(&result["task"])
        .chain(list(&result["closing"]["references"]))
        .filter_map(|r| Some((issue(&r["named"])?, issue(&r["to"])?)))
}

/// Every issue that the document's results and its memory name.
pub(super) fn known(doc: &Value) -> BTreeSet<IssueRef> {
    let mut known = BTreeSet::new();
    for row in list(&doc["seen"]["labels"]) {
        known.extend(issue(row));
        known.extend(list(&row["names"]).filter_map(issue));
    }
    for part in ["read", "kept"] {
        known.extend(list(&doc[part]["subjects"]).filter_map(issue));
        known.extend(led(&doc[part]).flat_map(|(named, to)| [named, to]));
    }
    known
}

impl Rows {
    fn read(seen: &Value) -> Self {
        let mut rows = Self::default();
        for row in list(&seen["labels"]) {
            let (Some(who), Some(label)) = (issue(row), row["label"].as_str()) else {
                continue;
            };
            for name in list(&row["names"]).filter_map(issue) {
                rows.name(name, &who);
            }
            rows.add(&who, label, row["from"].as_u64());
        }
        rows
    }

    fn name(&mut self, name: IssueRef, who: &IssueRef) {
        self.names.entry(who.clone()).or_default().insert(name);
    }

    fn add(&mut self, who: &IssueRef, label: &str, from: Option<u64>) {
        let row = Row {
            label: label.to_owned(),
            from,
        };
        self.merge(key(who, label), row);
    }

    fn merge(&mut self, key: Key, row: Row) {
        self.of
            .entry(key)
            .and_modify(|old| old.from = later(old.from, row.from))
            .or_insert(row);
    }

    // Give the document these rows. One that would use the room of the next
    // `refreshing` is left out.
    fn write(&self, value: &mut Value, mut whole: Whole) {
        let parts = value.as_object_mut().expect("a document is an object");
        parts.remove("seen");
        let refreshing = parts.remove("refreshing");
        let bare = json!({"labels":[],"whole":false,"from":u64::MAX});
        let mut size = value.to_string().len() + r#","seen":"#.len() + bare.to_string().len();
        let mut labels = Vec::new();
        for ((who, _), row) in &self.of {
            let mut one = json!({"full_repo":who.full_repo,"number":who.number,"label":row.label});
            if let Some(from) = row.from {
                one["from"] = json!(from);
            }
            if let Some(names) = self.names.get(who) {
                one["names"] = json!(names);
            }
            let more = one.to_string().len() + 1;
            if size + more > LIMIT {
                whole = whole.without(row.from);
                continue;
            }
            size += more;
            labels.push(one);
        }
        if let Some(refreshing) = refreshing {
            value["refreshing"] = refreshing;
        }
        match whole {
            Whole::Yes if labels.is_empty() => (),
            Whole::Yes => value["seen"] = json!({"labels":labels,"whole":true}),
            Whole::No(from) => {
                value["seen"] = json!({"labels":labels,"whole":false});
                if let Some(from) = from {
                    value["seen"]["from"] = json!(from);
                }
            }
        }
    }
}

fn whole(seen: &Value) -> Whole {
    match seen["whole"] == false {
        true => Whole::No(seen["from"].as_u64()),
        false => Whole::Yes,
    }
}

pub(super) struct Memory {
    rows: Rows,
    whole: Whole,
    /// What this attempt itself saw.
    saw: BTreeSet<Key>,
    /// The labels that a result of the document has a transition of.
    had: BTreeSet<Key>,
    /// The greatest id that a result of the document has for a subject.
    last: BTreeMap<IssueRef, u64>,
    /// Where each reference of the result that is replaced led.
    led: BTreeSet<(IssueRef, IssueRef)>,
    /// Subjects that a reference leads to since, with no timeline read yet. A
    /// row that was left out can have come along with it.
    unplaced: BTreeSet<IssueRef>,
}

impl Memory {
    /// What the next result has to account for, from the document it replaces.
    pub fn of(doc: &Value) -> Self {
        let mut memory = Self {
            rows: Rows::read(&doc["seen"]),
            whole: whole(&doc["seen"]),
            saw: BTreeSet::new(),
            had: BTreeSet::new(),
            last: BTreeMap::new(),
            led: led(&doc["read"]).collect(),
            unplaced: BTreeSet::new(),
        };
        for (named, to) in led(&doc["read"]) {
            memory.rows.name(named, &to);
        }
        // The last complete result is older: where it led counts only for a
        // reference that nothing newer names.
        for (named, to) in led(&doc["kept"]) {
            if !memory.rows.names.values().any(|n| n.contains(&named)) {
                memory.rows.name(named, &to);
            }
        }
        for part in ["read", "kept"] {
            for subject in list(&doc[part]["subjects"]) {
                let Some(who) = issue(subject) else { continue };
                let transitions = &subject["transitions"];
                let mut last = transitions["last"].as_u64().unwrap_or(0);
                for t in list(&transitions["latest"]) {
                    if let (Some(label), Some(id)) = (t["label"].as_str(), t["id"].as_u64()) {
                        memory.had.insert(key(&who, label));
                        last = last.max(id);
                    }
                }
                let most = memory.last.entry(who).or_default();
                *most = last.max(*most);
            }
        }
        for subject in list(&doc["read"]["subjects"]) {
            let Some(who) = issue(subject) else { continue };
            let transitions = &subject["transitions"];
            // Where they are unknown, the write of that result left the rows.
            if transitions["state"] != "known" {
                continue;
            }
            let from = transitions["last"].as_u64().map(|last| last + 1);
            for name in list(&subject["labels"]["names"]).filter_map(Value::as_str) {
                memory.rows.add(&who, name, from);
            }
            for t in list(&transitions["latest"]) {
                let cleared = t["action"] == "removed" && t["actor"]["owner"] == true;
                if let Some(label) = t["label"].as_str()
                    && !cleared
                {
                    memory.rows.add(&who, label, t["id"].as_u64());
                }
            }
        }
        memory
    }

    /// The attempt saw this label on the subject.
    pub fn see(&mut self, who: &IssueRef, label: &str) {
        self.rows.add(who, label, None);
        self.saw.insert(key(who, label));
    }

    /// The attempt read this transition, and it does not clear the label.
    pub fn transition(&mut self, who: &IssueRef, label: &str, id: u64) {
        self.rows.add(who, label, Some(id));
        self.saw.insert(key(who, label));
    }

    /// A timeline of the subject was read whole, up to `last`, and that read
    /// began after all that was seen on it so far. So a later record came after
    /// that too. This gives the `last` to state: a record that was deleted does
    /// not make it smaller.
    pub fn place(&mut self, who: &IssueRef, last: u64) -> u64 {
        let rows = || self.rows.of.iter().filter(|((of, _), _)| of == who);
        let known = rows().filter_map(|(_, row)| row.from).map(|from| from - 1);
        let known = known.chain(self.last.get(who).copied()).max();
        let last = last.max(known.unwrap_or(0));
        for (_, row) in self.rows.of.iter_mut().filter(|((of, _), _)| of == who) {
            row.from = row.from.or(Some(last + 1));
        }
        if self.unplaced.remove(who) {
            self.whole = match self.whole {
                Whole::Yes => Whole::Yes,
                Whole::No(from) => Whole::No(later(from, Some(last + 1))),
            };
        }
        last
    }

    /// The subjects of rows that are not among these.
    pub fn outside(&self, subjects: &BTreeSet<IssueRef>) -> BTreeSet<IssueRef> {
        let of = self.rows.of.keys().map(|(who, _)| who);
        of.filter(|who| !subjects.contains(who)).cloned().collect()
    }

    /// Where each of these leads now. What was seen on an issue that itself
    /// answers with another identity is that one's. Where only a reference
    /// leads elsewhere, it was seen on both. The order on the old timeline is
    /// none on the new one, so the next timeline read there gives it.
    pub fn moved(&mut self, now: &[(IssueRef, IssueRef)]) {
        for (old, to) in now.iter().filter(|(old, to)| old != to) {
            self.copy(old, to);
            self.rows.of.retain(|(who, _), _| who != old);
            for name in self.rows.names.remove(old).unwrap_or_default() {
                self.rows.name(name, to);
            }
        }
        for (named, to) in now {
            let names = self.rows.names.iter();
            let before = names.filter(|(who, names)| *who != to && names.contains(named));
            for old in before.map(|(who, _)| who.clone()).collect::<Vec<_>>() {
                self.copy(&old, to);
                // Once is enough: what `to` accounts for does not come back.
                if let Some(names) = self.rows.names.get_mut(&old) {
                    names.remove(named);
                }
            }
            self.rows.name(named.clone(), to);
            if !self.led.contains(&(named.clone(), to.clone())) {
                self.unplaced.insert(to.clone());
            }
        }
    }

    fn copy(&mut self, old: &IssueRef, to: &IssueRef) {
        // A row here can lose its `from` below. The next one is no smaller.
        let here = self.rows.of.iter().filter(|((who, _), _)| who == to);
        if let Some(from) = here.filter_map(|(_, row)| row.from).max() {
            let last = self.last.entry(to.clone()).or_default();
            *last = (from - 1).max(*last);
        }
        let rows = self.rows.of.iter().filter(|((who, _), _)| who == old);
        let rows = rows.map(|((_, label), row)| (label.clone(), row.label.clone()));
        for (key, label) in rows.collect::<Vec<_>>() {
            self.rows
                .merge((to.clone(), key), Row { label, from: None });
        }
        let had = self.had.iter().filter(|(who, _)| who == old);
        let had = had.map(|(_, label)| (to.clone(), label.clone()));
        let had = had.collect::<Vec<_>>();
        self.had.extend(had);
    }

    /// Whether this row of a result, whose history is known and agrees with its
    /// labels, accounts for every label that was seen on it.
    pub fn accounted(&self, who: &IssueRef, subject: &Value) -> bool {
        let names = list(&subject["labels"]["names"]).filter_map(Value::as_str);
        let present = names
            .map(str::to_ascii_lowercase)
            .collect::<BTreeSet<String>>();
        let mut latest = BTreeMap::new();
        for t in list(&subject["transitions"]["latest"]) {
            let (Some(label), Some(id)) = (t["label"].as_str(), t["id"].as_u64()) else {
                return false;
            };
            // What was left out can be any label.
            let owners = t["action"] == "removed" && t["actor"]["owner"] == true;
            if let Whole::No(from) = self.whole
                && owners
                && from.is_none_or(|from| id < from)
            {
                return false;
            }
            latest.insert(label.to_ascii_lowercase(), id);
        }
        let mut rows = self.rows.of.iter().filter(|((of, _), _)| of == who);
        rows.all(|(key, row)| match latest.get(&key.1) {
            Some(id) => present.contains(&key.1) || row.from.is_some_and(|from| *id >= from),
            // An imported issue has labels with no record. Where there was one,
            // the history has lost it.
            None => present.contains(&key.1) && !self.had.contains(key),
        })
    }

    /// Give the document with the new result its `seen`.
    pub fn commit(&self, value: &mut Value) {
        let known = list(&value["read"]["subjects"])
            .filter(|s| s["transitions"]["state"] == "known")
            .filter_map(issue)
            .collect::<BTreeSet<_>>();
        let mut rows = self.rows.clone();
        rows.of.retain(|(who, _), _| !known.contains(who));
        let unplaced = list(&value["read"]["subjects"])
            .filter_map(issue)
            .any(|who| self.unplaced.contains(&who));
        let whole = match self.whole {
            Whole::No(_) if unplaced => Whole::No(None),
            whole => whole,
        };
        rows.write(value, whole);
    }

    /// What the attempt saw, for a document that gets no result of it.
    pub fn unread(mut self) -> Sighting {
        self.rows.of.retain(|key, _| self.saw.contains(key));
        Sighting(self.rows)
    }
}

/// Labels that were seen, with no result that accounts for them.
pub(super) struct Sighting(Rows);

impl Sighting {
    /// An event shows these labels. It can be late, so it gives no order.
    pub fn shown(who: &IssueRef, names: &[Value]) -> Self {
        let mut rows = Rows::default();
        for label in names.iter().filter_map(Value::as_str) {
            rows.add(who, label, None);
        }
        Self(rows)
    }

    pub fn is_empty(&self) -> bool {
        self.0.of.is_empty()
    }

    pub fn write(&self, value: &mut Value) {
        let mut all = Rows::read(&value["seen"]);
        for (who, names) in &self.0.names {
            for name in names {
                all.name(name.clone(), who);
            }
        }
        for (key, row) in &self.0.of {
            all.merge(key.clone(), row.clone());
        }
        let whole = whole(&value["seen"]);
        all.write(value, whole);
    }
}
