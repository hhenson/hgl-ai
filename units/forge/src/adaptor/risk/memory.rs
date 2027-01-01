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

/// The rows, the references that led to each subject, and the greatest id that
/// was ever read of each one's timeline.
#[derive(Debug, Clone, Default)]
struct Rows {
    of: BTreeMap<Key, Row>,
    names: BTreeMap<IssueRef, BTreeSet<IssueRef>>,
    last: BTreeMap<IssueRef, u64>,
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

/// The greatest id of each timeline that a result states.
fn stated(result: &Value) -> impl Iterator<Item = (IssueRef, u64)> {
    list(&result["subjects"]).filter_map(|subject| {
        let transitions = &subject["transitions"];
        let ids = list(&transitions["latest"]).map(|t| &t["id"]);
        let ids = ids.chain([&transitions["last"]]).filter_map(Value::as_u64);
        Some((issue(subject)?, ids.max()?))
    })
}

impl Rows {
    fn read(seen: &Value) -> Self {
        let mut rows = Self::default();
        for row in list(&seen["timelines"]) {
            if let (Some(who), Some(last)) = (issue(row), row["last"].as_u64()) {
                rows.reached(&who, last);
            }
        }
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

    /// The timeline of this subject was read up to here. Never less.
    fn reached(&mut self, who: &IssueRef, last: u64) {
        let old = self.last.entry(who.clone()).or_default();
        *old = last.max(*old);
    }

    fn add(&mut self, who: &IssueRef, label: &str, from: Option<u64>) {
        let row = Row {
            label: label.to_owned(),
            from,
        };
        self.merge(key(who, label), row);
    }

    // A later sighting with no order takes the `from` of an earlier one. What
    // that says of the timeline stays.
    fn merge(&mut self, key: Key, row: Row) {
        if let Some(from) = row.from {
            self.reached(&key.0, from - 1);
        }
        self.of
            .entry(key)
            .and_modify(|old| old.from = later(old.from, row.from))
            .or_insert(row);
    }

    // Give the document these rows, up to so many bytes in all. One that does
    // not fit is left out.
    fn write(&self, value: &mut Value, mut whole: Whole, most: usize) {
        let parts = value.as_object_mut().expect("a document is an object");
        parts.remove("seen");
        let refreshing = parts.remove("refreshing");
        let bare = json!({"labels":[],"timelines":[],"whole":false,"from":u64::MAX});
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
            if size + more > most {
                whole = whole.without(row.from);
                continue;
            }
            size += more;
            labels.push(one);
        }
        // What a result beside it states is not repeated.
        let mut known = BTreeMap::new();
        for (who, last) in ["read", "kept"].iter().flat_map(|p| stated(&value[p])) {
            let most = known.entry(who).or_insert(last);
            *most = last.max(*most);
        }
        let mut timelines = Vec::new();
        for (who, last) in &self.last {
            if *last <= known.get(who).copied().unwrap_or(0) {
                continue;
            }
            let one = json!({"full_repo":who.full_repo,"number":who.number,"last":last});
            let more = one.to_string().len() + 1;
            if size + more > most {
                whole = whole.without(Some(last + 1));
                continue;
            }
            size += more;
            timelines.push(one);
        }
        if let Some(refreshing) = refreshing {
            value["refreshing"] = refreshing;
        }
        match whole {
            Whole::Yes if labels.is_empty() && timelines.is_empty() => return,
            Whole::Yes => value["seen"] = json!({"labels":labels,"whole":true}),
            Whole::No(from) => {
                value["seen"] = json!({"labels":labels,"whole":false});
                if let Some(from) = from {
                    value["seen"]["from"] = json!(from);
                }
            }
        }
        if !timelines.is_empty() {
            value["seen"]["timelines"] = json!(timelines);
        }
    }
}

fn whole(seen: &Value) -> Whole {
    match seen["whole"] == false {
        true => Whole::No(seen["from"].as_u64()),
        false => Whole::Yes,
    }
}

/// The places of the subjects in a result that state a removal by the owner from
/// before the greatest order that its `seen` left out. Such a one proves nothing.
pub(super) fn doubted(value: &Value) -> Vec<usize> {
    let Whole::No(from) = whole(&value["seen"]) else {
        return Vec::new();
    };
    let early = |t: &Value| {
        let owners = t["action"] == "removed" && t["actor"]["owner"] == true;
        owners && from.is_none_or(|from| t["id"].as_u64().is_none_or(|id| id < from))
    };
    let subjects = list(&value["read"]["subjects"]).enumerate();
    subjects
        .filter(|(_, s)| list(&s["transitions"]["latest"]).any(early))
        .map(|(at, _)| at)
        .collect()
}

pub(super) struct Memory {
    rows: Rows,
    whole: Whole,
    /// First label the subject's otherwise consistent history cannot explain.
    missing: Option<Key>,
    /// The rows that the document had when this attempt began.
    began: BTreeSet<Key>,
    /// The rows that took the id of a removal as `from`, with that id and the
    /// `from` that they have without it.
    removed: BTreeMap<Key, (u64, u64)>,
    /// What this attempt itself saw.
    saw: BTreeSet<Key>,
    /// The rows that are on their subject only since a reference came to lead there.
    carried: BTreeSet<Key>,
    /// The subjects whose timeline this attempt read further than any before.
    reached: BTreeSet<IssueRef>,
    /// The labels that a result of the document has a transition of.
    had: BTreeSet<Key>,
    /// Where each reference of the result that is replaced led.
    led: BTreeSet<(IssueRef, IssueRef)>,
    /// Subjects that a reference leads to since, with no timeline read yet. A
    /// row that was left out can have come along with it.
    unplaced: BTreeSet<IssueRef>,
}

impl Memory {
    /// What the next result has to account for, from the document it replaces.
    pub fn of(doc: &Value) -> Self {
        let rows = Rows::read(&doc["seen"]);
        let mut memory = Self {
            began: rows.of.keys().cloned().collect(),
            removed: BTreeMap::new(),
            rows,
            whole: whole(&doc["seen"]),
            missing: None,
            saw: BTreeSet::new(),
            carried: BTreeSet::new(),
            reached: BTreeSet::new(),
            had: BTreeSet::new(),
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
                let latest = list(&subject["transitions"]["latest"]);
                for label in latest.filter_map(|t| t["label"].as_str()) {
                    memory.had.insert(key(&who, label));
                }
            }
            for (who, last) in stated(&doc[part]) {
                memory.rows.reached(&who, last);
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
        self.carried.remove(&key(who, label));
        self.saw.insert(key(who, label));
    }

    /// The attempt read this transition, and it does not clear the label.
    pub fn transition(&mut self, who: &IssueRef, label: &str, id: u64) {
        self.rows.add(who, label, Some(id));
        self.carried.remove(&key(who, label));
        self.saw.insert(key(who, label));
    }

    /// A record with this id was read on the subject's timeline. That gives no
    /// sighting its order.
    pub fn reach(&mut self, who: &IssueRef, last: u64) {
        if last > self.rows.last.get(who).copied().unwrap_or(0) {
            self.rows.reached(who, last);
            self.reached.insert(who.clone());
        }
    }

    /// A label disappeared between the two name reads, and the whole timeline
    /// between them, up to `last`, has its removal. Only one beyond everything
    /// read before that timeline can explain it, and beyond `bound`, as in
    /// [`Self::place`]. Call this before that one.
    pub fn removed_between(&mut self, who: &IssueRef, label: &str, id: u64, last: u64, bound: u64) {
        let key = key(who, label);
        if id > self.rows.last.get(who).copied().unwrap_or(0).max(bound)
            && let Some(row) = self.rows.of.get_mut(&key)
        {
            // Never less than it was: each earlier `from` less one was read.
            row.from = Some(id);
            self.removed.insert(key, (id, last + 1));
        }
    }

    /// A timeline of the subject was read whole, up to `last`, and that read
    /// began after all that was seen on it so far. So a later record came after
    /// that too. This gives the `last` to state: a record that was deleted, or
    /// that this read did not show, does not make it smaller.
    ///
    /// `bound` is the greatest id of a timeline that was read before for a reference
    /// to this subject, and that can be this one or another. What was seen here is
    /// placed after it too. What came along with a reference is not: an order on
    /// another timeline is none here.
    pub fn place(&mut self, who: &IssueRef, last: u64, bound: u64) -> u64 {
        self.reach(who, last);
        let last = self.rows.last.get(who).copied().unwrap_or(0);
        let most = last.max(bound);
        for (key, row) in self.rows.of.iter_mut().filter(|((of, _), _)| of == who) {
            let after = if self.carried.contains(key) {
                last
            } else {
                most
            };
            row.from = row.from.or(Some(after + 1));
        }
        if self.unplaced.remove(who) {
            self.whole = match self.whole {
                Whole::Yes => Whole::Yes,
                Whole::No(from) => Whole::No(later(from, Some(most + 1))),
            };
        }
        self.reach(who, bound);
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
        let rows = self.rows.of.iter().filter(|((who, _), _)| who == old);
        let rows = rows.map(|((_, label), row)| (label.clone(), row.label.clone()));
        for (key, label) in rows.collect::<Vec<_>>() {
            let key = (to.clone(), key);
            if !self.rows.of.contains_key(&key) {
                self.carried.insert(key.clone());
            }
            self.rows.merge(key, Row { label, from: None });
        }
        let had = self.had.iter().filter(|(who, _)| who == old);
        let had = had.map(|(_, label)| (to.clone(), label.clone()));
        let had = had.collect::<Vec<_>>();
        self.had.extend(had);
    }

    /// Whether this row of a result, whose history is known and agrees with its
    /// labels, accounts for every label that was seen on it.
    pub fn accounted(&mut self, who: &IssueRef, subject: &Value) -> Result<(), &'static str> {
        const UNKNOWN: &str = "a label was seen here, and the history does not account for it";
        let names = list(&subject["labels"]["names"]).filter_map(Value::as_str);
        let present = names
            .map(str::to_ascii_lowercase)
            .collect::<BTreeSet<String>>();
        let mut latest = BTreeMap::new();
        let mut doubted = false;
        for t in list(&subject["transitions"]["latest"]) {
            let (Some(label), Some(id)) = (t["label"].as_str(), t["id"].as_u64()) else {
                return Err(UNKNOWN);
            };
            // What was left out can be any label.
            let owners = t["action"] == "removed" && t["actor"]["owner"] == true;
            if let Whole::No(from) = self.whole {
                doubted |= owners && from.is_none_or(|from| id < from);
            }
            latest.insert(label.to_ascii_lowercase(), id);
        }
        let mut rows = self.rows.of.iter().filter(|((of, _), _)| of == who);
        let missing = rows.find(|(key, row)| !match latest.get(&key.1) {
            Some(id) => present.contains(&key.1) || row.from.is_some_and(|from| *id >= from),
            // An imported issue has labels with no record. Where there was one,
            // the history has lost it.
            None => present.contains(&key.1) && !self.had.contains(key),
        });
        if let Some((key, _)) = missing {
            if self.missing.is_none() {
                self.missing = Some(key.clone());
                return Err(super::UNACCOUNTED);
            }
            return Err(UNKNOWN);
        }
        // After the rows that are there: those can be named.
        if doubted {
            return Err(UNKNOWN);
        }
        Ok(())
    }

    /// Give the document with the new result its `seen`, up to so many bytes in all.
    pub fn commit(&self, value: &mut Value, most: usize) {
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
        rows.write(value, whole, most);
        let Some((who, label)) = &self.missing else {
            return;
        };
        // Only the presence of this particular row matters. Other rows
        // may have been left out, even on a much earlier write.
        if let Some(labels) = value["seen"]["labels"].as_array_mut() {
            let mut own = labels
                .iter()
                .enumerate()
                .filter(|(_, r)| r["full_repo"] == who.full_repo && r["number"] == who.number)
                .map(|(at, _)| at)
                .peekable();
            if let Some(&first) = own.peek()
                && let Some(at) = own.find(|&at| {
                    labels[at]["label"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(label))
                })
            {
                labels.swap(first, at);
                return;
            }
        }
        // The row itself did not fit. Never point at a different label.
        if let Some(subject) = value["read"]["subjects"]
            .as_array_mut()
            .and_then(|subjects| {
                subjects
                    .iter_mut()
                    .find(|s| s["transitions"]["reason"] == super::UNACCOUNTED)
            })
        {
            subject["transitions"]["reason"] = json!("the unexplained label did not fit in seen");
        }
    }

    /// What the attempt saw, for a document that gets no result of it. Only where
    /// the pull request `moved` does a removal between the two name reads still
    /// give its order, and only to a row that was there when the attempt began.
    pub fn unread(mut self, moved: bool) -> Sighting {
        let mut removed = BTreeMap::new();
        for (key, (id, ordinary)) in self.removed {
            // A later sighting or record has changed any other.
            if let Some(row) = self.rows.of.get_mut(&key)
                && row.from == Some(id)
            {
                row.from = Some(ordinary);
                if moved && self.began.contains(&key) {
                    removed.insert(key, id);
                }
            }
        }
        self.rows.of.retain(|key, _| self.saw.contains(key));
        let read = |who: &IssueRef| self.reached.contains(who);
        self.rows.last.retain(|who, _| read(who));
        Sighting {
            rows: self.rows,
            removed,
        }
    }
}

/// Labels that were seen, and how far timelines were read, with no result that
/// accounts for them.
pub(super) struct Sighting {
    rows: Rows,
    /// The rows that take the id of a removal as `from`, if the document is
    /// still the one that the attempt began.
    removed: BTreeMap<Key, u64>,
}

impl Sighting {
    /// An event shows these labels. It can be late, so it gives no order.
    pub fn shown(who: &IssueRef, names: &[Value]) -> Self {
        let mut rows = Rows::default();
        for label in names.iter().filter_map(Value::as_str) {
            rows.add(who, label, None);
        }
        Self {
            rows,
            removed: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.of.is_empty() && self.rows.last.is_empty()
    }

    /// `unchanged`: the document is still at the revision of the attempt's begin.
    pub fn write(&self, value: &mut Value, unchanged: bool) {
        let mut all = Rows::read(&value["seen"]);
        for (who, names) in &self.rows.names {
            for name in names {
                all.name(name.clone(), who);
            }
        }
        for (who, last) in &self.rows.last {
            all.reached(who, *last);
        }
        for (key, row) in &self.rows.of {
            all.merge(key.clone(), row.clone());
            if unchanged
                && let Some(id) = self.removed.get(key)
                && let Some(row) = all.of.get_mut(key)
            {
                row.from = Some(*id);
            }
        }
        let whole = whole(&value["seen"]);
        all.write(value, whole, LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_concurrent_sighting_keeps_its_unknown_order_on_retry() {
        let who = IssueRef::new("owner/demo", 40);
        let mut doc = json!({});
        let event = Sighting::shown(&who, &[json!("tier-2")]);
        event.write(&mut doc, false);
        let retry = removed(&doc, &who).unread(true);
        event.write(&mut doc, false);
        retry.write(&mut doc, false);
        assert!(doc["seen"]["labels"][0].get("from").is_none());
        assert_eq!(doc["seen"]["timelines"][0]["last"], 243259);
    }

    /// An attempt that reads the label, its removal and then no label.
    fn removed(doc: &Value, who: &IssueRef) -> Memory {
        let mut memory = Memory::of(doc);
        memory.see(who, "tier-2");
        memory.removed_between(who, "tier-2", 243259, 243259, 0);
        memory.place(who, 243259, 0);
        memory
    }

    #[test]
    fn a_discarded_attempt_orders_only_a_row_of_its_own_begin() {
        let who = IssueRef::new("owner/demo", 40);
        let from = |doc: &Value| doc["seen"]["labels"][0]["from"].as_u64();
        let mut began = json!({});
        Sighting::shown(&who, &[json!("tier-2")]).write(&mut began, false);
        // The pull request moved, and the document is the attempt's own.
        let mut doc = began.clone();
        let retry = removed(&began, &who).unread(true);
        retry.write(&mut doc, true);
        assert_eq!(from(&doc), Some(243259));
        // It ended for another reason.
        let mut doc = began.clone();
        removed(&began, &who).unread(false).write(&mut doc, true);
        assert_eq!(from(&doc), None);
        // The label had no row yet.
        let mut doc = json!({});
        let retry = removed(&doc, &who).unread(true);
        retry.write(&mut doc, true);
        assert_eq!(from(&doc), Some(243260));
        // At a newer revision an ordered row gets the ordinary order, also one
        // whose order is the id of the removal by chance.
        for old in [7, 243259] {
            let mut doc = json!({"seen":{"whole":true,"labels":[
                {"full_repo":"owner/demo","number":40,"label":"tier-2","from":old}]}});
            let retry = removed(&doc, &who).unread(true);
            retry.write(&mut doc, false);
            assert_eq!(from(&doc), Some(243260));
        }
    }
}
