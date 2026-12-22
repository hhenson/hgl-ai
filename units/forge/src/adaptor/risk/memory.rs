//! `seen` of the risk document: each label that was seen on a subject and that
//! the history has not accounted for since. The contract's Memory.
use super::evidence::IssueRef;
use super::{MAX_DOC_BYTES, ROOM};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The most that a result takes, with all that is kept beside it.
pub(super) const LIMIT: usize = MAX_DOC_BYTES - ROOM;

/// A subject and a label of it, in lower case.
type Key = (IssueRef, String);

#[derive(Debug, Clone, PartialEq)]
struct Row {
    /// As the forge had it.
    label: String,
    from: Option<u64>,
}

pub(super) struct Memory {
    rows: BTreeMap<Key, Row>,
    whole: bool,
    /// What this attempt itself saw.
    saw: BTreeSet<Key>,
    /// The latest transition that the results of the document have: its id, and
    /// whether it added the label.
    latest: BTreeMap<Key, (u64, bool)>,
    /// Where the references of those results led.
    led: Vec<(IssueRef, IssueRef)>,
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
    let mut known = list(&doc["seen"]["labels"])
        .filter_map(issue)
        .collect::<BTreeSet<_>>();
    for part in ["read", "kept"] {
        known.extend(list(&doc[part]["subjects"]).filter_map(issue));
        known.extend(led(&doc[part]).flat_map(|(named, to)| [named, to]));
    }
    known
}

fn accounts(subject: &Value, label: &str, from: Option<u64>) -> bool {
    let is = |value: &Value| value.as_str().is_some_and(|l| l.to_lowercase() == label);
    subject["transitions"]["state"] == "known"
        && (list(&subject["labels"]["names"]).any(is)
            || list(&subject["transitions"]["latest"])
                .any(|t| is(&t["label"]) && t["id"].as_u64() >= Some(from.unwrap_or(1))))
}

impl Memory {
    /// What the next result has to account for, from the document it replaces.
    pub fn of(doc: &Value) -> Self {
        let mut memory = Self {
            rows: rows(&doc["seen"]),
            whole: whole(&doc["seen"]),
            saw: BTreeSet::new(),
            latest: BTreeMap::new(),
            led: Vec::new(),
        };
        for part in ["read", "kept"] {
            memory.led.extend(led(&doc[part]));
            for subject in list(&doc[part]["subjects"]) {
                let Some(who) = issue(subject) else { continue };
                for t in list(&subject["transitions"]["latest"]) {
                    if let (Some(label), Some(id)) = (t["label"].as_str(), t["id"].as_u64()) {
                        let at = (id, t["action"] == "added");
                        let last = memory
                            .latest
                            .entry((who.clone(), label.to_lowercase()))
                            .or_insert(at);
                        *last = at.max(*last);
                    }
                }
            }
        }
        for subject in list(&doc["read"]["subjects"]) {
            let Some(who) = issue(subject) else { continue };
            for name in list(&subject["labels"]["names"]).filter_map(Value::as_str) {
                memory.found(&who, name);
            }
            for t in list(&subject["transitions"]["latest"]) {
                let cleared = t["action"] == "removed" && t["actor"]["owner"] == true;
                if let Some(label) = t["label"].as_str()
                    && !cleared
                {
                    memory.add(&who, label, t["id"].as_u64());
                }
            }
        }
        memory
    }

    fn add(&mut self, who: &IssueRef, label: &str, from: Option<u64>) {
        merge(
            &mut self.rows,
            (who.clone(), label.to_lowercase()),
            Row {
                label: label.to_owned(),
                from,
            },
        );
    }

    // A label that a read finds after its removal on record was added since.
    fn found(&mut self, who: &IssueRef, label: &str) {
        let key = (who.clone(), label.to_lowercase());
        let from = self
            .latest
            .get(&key)
            .map(|(id, added)| if *added { *id } else { id + 1 });
        self.add(who, label, from);
    }

    /// The attempt read this label on the subject.
    pub fn see(&mut self, who: &IssueRef, label: &str) {
        self.found(who, label);
        self.saw.insert((who.clone(), label.to_lowercase()));
    }

    /// The subjects take the identities that the forge now answers with.
    pub fn moved(&mut self, now: &[(IssueRef, IssueRef)]) {
        let earlier = self.led.iter().flat_map(|(named, was)| {
            now.iter()
                .filter(move |(n, _)| n == named)
                .map(move |(_, to)| (was, to))
        });
        let map = now
            .iter()
            .map(|(named, to)| (named, to))
            .chain(earlier)
            // An issue that still answers as itself has not moved.
            .filter(|(from, _)| now.iter().all(|(_, to)| to != *from))
            .map(|(from, to)| (from.clone(), to.clone()))
            .collect::<BTreeMap<_, _>>();
        let to = |who: IssueRef| map.get(&who).cloned().unwrap_or(who);
        for ((who, label), row) in std::mem::take(&mut self.rows) {
            merge(&mut self.rows, (to(who), label), row);
        }
        for ((who, label), at) in std::mem::take(&mut self.latest) {
            let last = self.latest.entry((to(who), label)).or_insert(at);
            *last = at.max(*last);
        }
    }

    /// Whether this row of a result, whose history is known, accounts for every
    /// label that was seen on it.
    pub fn accounted(&self, who: &IssueRef, subject: &Value) -> bool {
        self.rows
            .iter()
            .filter(|((of, _), _)| of == who)
            .all(|((_, label), row)| accounts(subject, label, row.from))
    }

    /// Give the document with the new result its `seen`.
    pub fn commit(&self, value: &mut Value) {
        let mut rows = self.rows.clone();
        for subject in list(&value["read"]["subjects"]) {
            let Some(who) = issue(subject) else { continue };
            rows.retain(|(of, label), row| *of != who || !accounts(subject, label, row.from));
        }
        fit(value, &rows, self.whole);
    }

    /// What the attempt saw, for a document that gets no result of it.
    pub fn unread(self) -> Sighting {
        let saw = self.saw;
        Sighting(
            self.rows
                .into_iter()
                .filter(|(key, _)| saw.contains(key))
                .collect(),
        )
    }
}

/// Labels that were seen, with no result that accounts for them.
pub(super) struct Sighting(BTreeMap<Key, Row>);

impl Sighting {
    /// An event shows these labels. It can be late, so any record of one
    /// accounts for it.
    pub fn shown(who: &IssueRef, names: &[Value]) -> Self {
        let rows = names.iter().filter_map(Value::as_str).map(|label| {
            let row = Row {
                label: label.to_owned(),
                from: None,
            };
            ((who.clone(), label.to_lowercase()), row)
        });
        Self(rows.collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn write(&self, value: &mut Value) {
        let mut all = rows(&value["seen"]);
        for (key, row) in &self.0 {
            merge(&mut all, key.clone(), row.clone());
        }
        let whole = whole(&value["seen"]);
        fit(value, &all, whole);
    }
}

fn rows(seen: &Value) -> BTreeMap<Key, Row> {
    list(&seen["labels"])
        .filter_map(|row| {
            let label = row["label"].as_str()?;
            let key = (issue(row)?, label.to_lowercase());
            let from = row["from"].as_u64();
            let label = label.to_owned();
            Some((key, Row { label, from }))
        })
        .collect()
}

fn whole(seen: &Value) -> bool {
    seen["whole"] != false
}

fn merge(rows: &mut BTreeMap<Key, Row>, key: Key, row: Row) {
    rows.entry(key)
        .and_modify(|old| old.from = old.from.max(row.from))
        .or_insert(row);
}

// A row that would use the room of the next `refreshing` is left out.
fn fit(value: &mut Value, rows: &BTreeMap<Key, Row>, mut whole: bool) {
    let parts = value.as_object_mut().expect("a document is an object");
    parts.remove("seen");
    let refreshing = parts.remove("refreshing");
    let empty = json!({"labels":[],"whole":false}).to_string().len();
    let mut size = value.to_string().len() + r#","seen":"#.len() + empty;
    let mut labels = Vec::new();
    for ((who, _), row) in rows {
        let mut one = json!({"full_repo":who.full_repo,"number":who.number,"label":row.label});
        if let Some(from) = row.from {
            one["from"] = json!(from);
        }
        let more = one.to_string().len() + 1;
        if size + more > LIMIT {
            whole = false;
            continue;
        }
        size += more;
        labels.push(one);
    }
    if let Some(refreshing) = refreshing {
        value["refreshing"] = refreshing;
    }
    if !whole || !labels.is_empty() {
        value["seen"] = json!({"labels":labels,"whole":whole});
    }
}
